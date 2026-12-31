use std::{
    collections::VecDeque,
    ffi::{c_char, c_void, CStr, CString},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

use serde::Deserialize;
use tauri::{AppHandle, Manager, Url, Webview};

type Completion = Box<dyn FnOnce(Result<isize, String>) + Send>;
type OpenAction = Box<dyn FnOnce() + Send>;
type NativeCompletion = extern "C" fn(*mut c_void, *const c_char, isize);

const SUBMIT_FAILURE_LOG_COOLDOWN: Duration = Duration::from_secs(10 * 60);

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);
static OPEN_ACTIONS: Mutex<VecDeque<(u64, OpenAction)>> = Mutex::new(VecDeque::new());
static SUBMIT_FAILURE_LOG: Mutex<SubmitFailureLogState> = Mutex::new(SubmitFailureLogState::new());

struct SubmitFailureLogState {
    last_error: Option<String>,
    last_logged_at: Option<Instant>,
    suppressed_count: u64,
}

enum SubmitFailureLogDecision {
    Log { suppressed_count: u64 },
    Suppress,
}

struct SubmitRecoveryInfo {
    previous_error: String,
    suppressed_count: u64,
}

impl SubmitFailureLogState {
    const fn new() -> Self {
        Self {
            last_error: None,
            last_logged_at: None,
            suppressed_count: 0,
        }
    }

    fn record_failure(&mut self, error: &str, now: Instant) -> SubmitFailureLogDecision {
        let same_error = self.last_error.as_deref() == Some(error);
        if same_error {
            if let Some(last_logged_at) = self.last_logged_at {
                if now.saturating_duration_since(last_logged_at) < SUBMIT_FAILURE_LOG_COOLDOWN {
                    self.suppressed_count = self.suppressed_count.saturating_add(1);
                    return SubmitFailureLogDecision::Suppress;
                }
            }
        }
        let suppressed_count = if same_error {
            self.suppressed_count
        } else {
            0
        };
        self.last_error = Some(error.to_string());
        self.last_logged_at = Some(now);
        self.suppressed_count = 0;
        SubmitFailureLogDecision::Log { suppressed_count }
    }

    fn record_success(&mut self) -> Option<SubmitRecoveryInfo> {
        let previous_error = self.last_error.take()?;
        let suppressed_count = self.suppressed_count;
        self.last_logged_at = None;
        self.suppressed_count = 0;
        Some(SubmitRecoveryInfo {
            previous_error,
            suppressed_count,
        })
    }
}

extern "C" {
    fn snack_notification_initialize();
    fn snack_notification_request(context: *mut c_void, completion: NativeCompletion);
    fn snack_notification_submit(
        title: *const c_char,
        body: *const c_char,
        group: *const c_char,
        action: *const c_char,
        token: u64,
        context: *mut c_void,
        completion: NativeCompletion,
    );
}

extern "C" fn complete(context: *mut c_void, domain: *const c_char, code: isize) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if context.is_null() {
            return;
        }
        // Objective-C invokes the completion once and keeps the error domain live during the call.
        let completion = unsafe { Box::from_raw(context.cast::<Completion>()) };
        let result = if domain.is_null() {
            Ok(code)
        } else {
            let domain = unsafe { CStr::from_ptr(domain) }.to_string_lossy();
            Err(format!("{domain} ({code})"))
        };
        completion(result);
    }));
}

fn remove_action(token: u64) -> Option<OpenAction> {
    let mut actions = OPEN_ACTIONS.lock().ok()?;
    let index = actions.iter().position(|(id, _)| *id == token)?;
    actions.remove(index).map(|(_, action)| action)
}

#[no_mangle]
extern "C" fn snack_notification_open(token: u64, dismissed: bool) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let action = remove_action(token);
        if !dismissed {
            if let Some(action) = action {
                action();
            }
        }
    }));
}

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
    let strings = [
        notification.title,
        notification.body,
        notification.group,
        notification.action,
    ]
    .map(|value| CString::new(value.replace('\0', "")).expect("NUL removed"));
    static START_TOKEN: OnceLock<u64> = OnceLock::new();
    let start_token = START_TOKEN.get_or_init(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64
    });
    let token = start_token.wrapping_add(NEXT_TOKEN.fetch_add(1, Ordering::Relaxed));
    let app_handle = app.clone();
    app.run_on_main_thread(move || {
        if let Some(open) = open {
            if let Ok(mut actions) = OPEN_ACTIONS.lock() {
                if actions.len() >= 256 {
                    actions.pop_front();
                }
                actions.push_back((token, open));
            }
        }
        let completion: Completion = Box::new(move |result| {
            match &result {
                Err(error) => {
                    remove_action(token);
                    let decision = SUBMIT_FAILURE_LOG
                        .lock()
                        .map(|mut state| state.record_failure(error, Instant::now()))
                        .unwrap_or(SubmitFailureLogDecision::Log {
                            suppressed_count: 0,
                        });
                    if let SubmitFailureLogDecision::Log { suppressed_count } = decision {
                        crate::logging::write_app_log(
                            &app_handle,
                            "warn",
                            "desktop-notification",
                            "macos.submit_failed",
                            Some(&serde_json::json!({
                                "error": error,
                                "suppressedCount": suppressed_count,
                            })),
                        );
                    }
                }
                Ok(_) => {
                    if let Ok(mut state) = SUBMIT_FAILURE_LOG.lock() {
                        if let Some(recovery) = state.record_success() {
                            crate::logging::write_app_log(
                                &app_handle,
                                "info",
                                "desktop-notification",
                                "macos.submit_recovered",
                                Some(&serde_json::json!({
                                    "previousError": recovery.previous_error,
                                    "suppressedCount": recovery.suppressed_count,
                                })),
                            );
                        }
                    }
                }
            }
            completion(result.map(|_| ()));
        });
        unsafe {
            snack_notification_submit(
                strings[0].as_ptr(),
                strings[1].as_ptr(),
                strings[2].as_ptr(),
                strings[3].as_ptr(),
                token,
                Box::into_raw(Box::new(completion)).cast(),
                complete,
            );
        }
    })
    .map_err(|error| error.to_string())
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
            "macos.notify_rejected",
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
    let open = target.map(|url| {
        let app = app.clone();
        Box::new(move || open_web_notification(app, url)) as OpenAction
    });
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
    await_completion(receive).await
}

fn open_web_notification(app: AppHandle, url: Url) {
    let dispatcher = app.clone();
    let _ = dispatcher.run_on_main_thread(move || {
        let Some(window) = app.get_webview_window("main") else { return };
        if !window.url().is_ok_and(|current| current.origin() == url.origin()) {
            return;
        }
        let _ = window.show();
        let _ = window.unminimize();
        crate::window_state::recover_if_unreachable(&window);
        let _ = window.set_focus();
        if window.url().is_ok_and(|current| current == url) {
            let _ = window.eval("window.dispatchEvent(new CustomEvent('snack-notification-target', { detail: { url: window.location.href } }))");
        } else {
            let _ = window.navigate(url);
        }
    });
}

async fn await_completion<T>(
    receive: tokio::sync::oneshot::Receiver<Result<T, String>>,
) -> Result<T, String> {
    tokio::time::timeout(std::time::Duration::from_secs(5), receive)
        .await
        .map_err(|_| "notification API timed out".to_string())?
        .map_err(|_| "notification API callback cancelled".to_string())?
}

async fn await_permission_completion<T>(
    receive: tokio::sync::oneshot::Receiver<Result<T, String>>,
) -> Result<T, String> {
    receive
        .await
        .map_err(|_| "notification API callback cancelled".to_string())?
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
    crate::notification_permission::invalidate_cache();
    let (send, receive) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || {
        let completion: Completion = Box::new(move |result| {
            let _ = send.send(result);
        });
        unsafe { snack_notification_request(Box::into_raw(Box::new(completion)).cast(), complete) }
    })
    .map_err(|error| error.to_string())?;
    let granted = await_permission_completion(receive).await? == 1;
    crate::notification_permission::invalidate_cache();
    Ok(if granted { "granted" } else { "denied" })
}

pub(crate) fn plugin() -> tauri::plugin::TauriPlugin<tauri::Wry> {
    tauri::plugin::Builder::new("notification")
        .invoke_handler(tauri::generate_handler![
            notify,
            is_permission_granted,
            request_permission
        ])
        .js_init_script(include_str!("macos_notification.js"))
        .setup(|_, _| {
            unsafe { snack_notification_initialize() }
            Ok(())
        })
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_completion_resolves_and_reports_cancellation() {
        let (send, receive) = tokio::sync::oneshot::channel();
        let _ = send.send(Ok(1_isize));
        assert_eq!(
            tauri::async_runtime::block_on(await_permission_completion(receive)),
            Ok(1)
        );

        let (send, receive) = tokio::sync::oneshot::channel::<Result<isize, String>>();
        drop(send);
        assert_eq!(
            tauri::async_runtime::block_on(await_permission_completion(receive)),
            Err("notification API callback cancelled".to_string())
        );
    }

    #[test]
    fn web_notification_accepts_missing_and_null_optional_fields() {
        let parsed: WebNotification = serde_json::from_value(serde_json::json!({
            "title": "Snack",
            "body": null,
            "group": null,
            "extra": null
        }))
        .expect("nullable optional fields should deserialize");
        assert_eq!(parsed.title, "Snack");
        assert_eq!(parsed.body, None);
        assert_eq!(parsed.group, None);
        assert!(parsed.extra.is_none());
    }

    #[test]
    fn rate_limits_repeated_submit_failures_and_reports_recovery() {
        let mut state = SubmitFailureLogState::new();
        let start = Instant::now();

        assert!(matches!(
            state.record_failure("NSCocoaErrorDomain (4099)", start),
            SubmitFailureLogDecision::Log {
                suppressed_count: 0
            }
        ));
        assert!(matches!(
            state.record_failure("NSCocoaErrorDomain (4099)", start + Duration::from_secs(5)),
            SubmitFailureLogDecision::Suppress
        ));
        assert!(matches!(
            state.record_failure("NSCocoaErrorDomain (4099)", start + Duration::from_secs(30)),
            SubmitFailureLogDecision::Suppress
        ));
        assert!(matches!(
            state.record_failure(
                "NSCocoaErrorDomain (4099)",
                start + SUBMIT_FAILURE_LOG_COOLDOWN + Duration::from_secs(1)
            ),
            SubmitFailureLogDecision::Log {
                suppressed_count: 2
            }
        ));

        let recovery = state
            .record_success()
            .expect("recovery should be reported after previous failure");
        assert_eq!(recovery.previous_error, "NSCocoaErrorDomain (4099)");
        assert_eq!(recovery.suppressed_count, 0);
        assert!(state.record_success().is_none());
    }
}
