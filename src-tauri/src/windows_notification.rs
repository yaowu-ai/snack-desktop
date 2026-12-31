use std::sync::Mutex;

use serde::Deserialize;
use tauri::{AppHandle, Manager, Url, Webview};

type OpenAction = Box<dyn FnOnce() + Send>;

pub(crate) struct Notification<'a> {
    pub title: &'a str,
    pub body: &'a str,
    pub group: &'a str,
    pub action: &'a str,
}

pub(crate) fn submit(
    app: &AppHandle,
    notification: Notification<'_>,
    open: Option<OpenAction>,
    completion: impl FnOnce(Result<(), String>) + Send + 'static,
) -> Result<(), String> {
    let app_handle = app.clone();
    let identifier = app.config().identifier.clone();
    let title = notification.title.to_string();
    let body = notification.body.to_string();
    let _group = notification.group.to_string();
    let _action = notification.action.to_string();

    tauri::async_runtime::spawn_blocking(move || {
        let icon_path = crate::notification_permission::register_windows_identity(&app_handle);
        let result = show_windows_toast(
            &identifier,
            &title,
            &body,
            icon_path.as_deref(),
            open,
        );
        if let Err(error) = &result {
            crate::logging::write_app_log(
                &app_handle,
                "warn",
                "desktop-notification",
                "windows.submit_failed",
                Some(&serde_json::json!({ "error": error })),
            );
        }
        completion(result);
    });

    Ok(())
}

fn show_windows_toast(
    identifier: &str,
    title: &str,
    body: &str,
    icon_path: Option<&str>,
    open: Option<OpenAction>,
) -> Result<(), String> {
    use windows::core::{HSTRING, IInspectable};
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::Foundation::TypedEventHandler;
    use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
    use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
    use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

    // Keep WinRT MTA initialized on the blocking worker instead of calling RoUninitialize:
    // tearing down the process MTA on transient worker threads can invalidate cached static
    // IActivationFactory pointers in `windows-core` (see `msgdb/ocr_windows.rs`).
    if let Err(error) = unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
        if error.code() != RPC_E_CHANGED_MODE {
            return Err(error.to_string());
        }
    }

    let xml_source = build_toast_xml(title, body, icon_path);
    let xml = XmlDocument::new().map_err(|error| error.to_string())?;
    xml.LoadXml(&HSTRING::from(xml_source))
        .map_err(|error| error.to_string())?;

    let toast =
        ToastNotification::CreateToastNotification(&xml).map_err(|error| error.to_string())?;

    if let Some(open) = open {
        let action = Mutex::new(Some(open));
        let handler = TypedEventHandler::<ToastNotification, IInspectable>::new(move |_, _| {
            if let Some(callback) = action.lock().ok().and_then(|mut guard| guard.take()) {
                callback();
            }
            Ok(())
        });
        toast
            .Activated(&handler)
            .map_err(|error| error.to_string())?;
    }

    let notifier = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(identifier))
        .map_err(|error| error.to_string())?;
    notifier.Show(&toast).map_err(|error| error.to_string())
}

fn build_toast_xml(title: &str, body: &str, icon_path: Option<&str>) -> String {
    let escaped_title = escape_xml(title);
    let escaped_body = escape_xml(body);
    let logo = icon_path
        .map(|path| {
            format!(
                "<image placement=\"appLogoOverride\" hint-crop=\"none\" src=\"{}\"/>",
                escape_xml(&file_uri(path))
            )
        })
        .unwrap_or_default();
    if body.is_empty() {
        format!(
            "<toast><visual><binding template=\"ToastGeneric\">{logo}<text>{escaped_title}</text></binding></visual></toast>"
        )
    } else {
        format!(
            "<toast><visual><binding template=\"ToastGeneric\">{logo}<text>{escaped_title}</text><text>{escaped_body}</text></binding></visual></toast>"
        )
    }
}

fn file_uri(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    if normalized.starts_with('/') {
        format!("file://{normalized}")
    } else {
        format!("file:///{normalized}")
    }
}

fn escape_xml(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            '\0' => {}
            other => escaped.push(other),
        }
    }
    escaped
}

#[derive(Deserialize)]
struct WebNotification {
    title: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    group: Option<String>,
    #[serde(default)]
    extra: Option<WebNotificationExtra>,
}

#[derive(Default, Deserialize)]
struct WebNotificationExtra {
    url: Option<String>,
}

#[tauri::command]
async fn notify(app: AppHandle, webview: Webview, options: WebNotification) -> Result<(), String> {
    let source = webview.url().map_err(|error| error.to_string())?;
    if webview.label() != "main" || !crate::web::is_allowed_web_origin(&source) {
        crate::logging::write_app_log(
            &app,
            "warn",
            "desktop-notification",
            "windows.notify_rejected",
            Some(&serde_json::json!({
                "label": webview.label(),
                "origin": source.origin().ascii_serialization(),
            })),
        );
        return Err("notification source is not allowed".into());
    }
    let target = options
        .extra
        .as_ref()
        .and_then(|extra| extra.url.as_deref())
        .and_then(|url| source.join(url).ok())
        .filter(|url| url.origin() == source.origin() && crate::web::is_allowed_web_origin(url));
    let open = {
        let app = app.clone();
        Some(Box::new(move || open_web_notification(app, target)) as OpenAction)
    };
    let (send, receive) = tokio::sync::oneshot::channel();
    submit(
        &app,
        Notification {
            title: &options.title,
            body: options.body.as_deref().unwrap_or(""),
            group: options.group.as_deref().unwrap_or(""),
            action: "",
        },
        open,
        move |result| {
            let _ = send.send(result);
        },
    )?;
    tokio::time::timeout(std::time::Duration::from_secs(5), receive)
        .await
        .map_err(|_| "notification API timed out".to_string())?
        .map_err(|_| "notification API callback cancelled".to_string())?
}

fn open_web_notification(app: AppHandle, url: Option<Url>) {
    let dispatcher = app.clone();
    let _ = dispatcher.run_on_main_thread(move || {
        let Some(window) = app.get_webview_window("main") else {
            return;
        };
        let _ = window.show();
        let _ = window.unminimize();
        crate::window_state::recover_if_unreachable(&window);
        let _ = window.set_focus();
        let Some(url) = url else {
            return;
        };
        if !window.url().is_ok_and(|current| current.origin() == url.origin()) {
            return;
        }
        if window.url().is_ok_and(|current| current == url) {
            let _ = window.eval(
                "window.dispatchEvent(new CustomEvent('snack-notification-target', { detail: { url: window.location.href } }))",
            );
        } else {
            let _ = window.navigate(url);
        }
    });
}

#[tauri::command]
async fn is_permission_granted(app: AppHandle) -> Result<Option<bool>, String> {
    Ok(match crate::notification_permission::current(&app).await? {
        "granted" => Some(true),
        "denied" => Some(false),
        _ => None,
    })
}

#[tauri::command]
async fn request_permission(app: AppHandle) -> Result<&'static str, String> {
    crate::notification_permission::register_windows_identity(&app);
    Ok(match crate::notification_permission::current(&app).await? {
        "denied" => "denied",
        _ => "granted",
    })
}

pub(crate) fn plugin() -> tauri::plugin::TauriPlugin<tauri::Wry> {
    tauri::plugin::Builder::<tauri::Wry>::new("notification")
        .invoke_handler(tauri::generate_handler![
            notify,
            is_permission_granted,
            request_permission
        ])
        .js_init_script(include_str!("macos_notification.js"))
        .setup(|app, _| {
            crate::notification_permission::register_windows_identity(app);
            Ok(())
        })
        .build()
}
