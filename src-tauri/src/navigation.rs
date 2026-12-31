use tauri::webview::NewWindowResponse;
use tauri::{AppHandle, Manager, Url, WebviewWindow};

use crate::platform::open_external_url;
use crate::web::is_allowed_web_origin;

pub(crate) fn handle_new_window_request(
    app: &AppHandle,
    url: Url,
    features: tauri::webview::NewWindowFeatures,
) -> NewWindowResponse<tauri::Wry> {
    if let Some(id) = image_preview_id(&url) {
        let Some(label) = preview_label(id) else {
            return NewWindowResponse::Deny;
        };
        let target = Url::parse(&format!("about:blank#snack-image-preview-{id}"))
            .expect("validated image preview URL");
        // Only an empty, opener-related view. Never grant it native command permissions.
        let Some(main) = app
            .get_webview_window("main")
            .filter(|window| window.url().is_ok_and(|url| is_allowed_web_origin(&url)))
        else {
            #[cfg(debug_assertions)]
            eprintln!(
                "[image-preview] id={id} denied: main window origin is unavailable or untrusted"
            );
            return NewWindowResponse::Deny;
        };
        let geometry = crate::window_state::image_preview_geometry(app, &main);
        let size = geometry.map_or(tauri::LogicalSize::new(960., 720.), |g| g.size);
        let _span = crate::ui_watchdog::enter_span(Some(app), "navigation.create_image_preview");
        crate::logging::write_app_log(
            app,
            "info",
            "navigation",
            "Creating image preview window",
            Some(&serde_json::json!({ "label": label })),
        );
        #[cfg(debug_assertions)]
        eprintln!("[image-preview] id={id} creating window");
        let result = tauri::WebviewWindowBuilder::new(
            app,
            label,
            tauri::WebviewUrl::External(target.clone()),
        )
        .window_features(features)
        .title("Snack")
        .inner_size(size.width, size.height)
        .center()
        .visible(false)
        .on_navigation(move |u| u.as_str() == "about:blank" || u == &target)
        .on_new_window(|_, _| NewWindowResponse::Deny)
        .build();
        match &result {
            Ok(window) => {
                crate::logging::write_app_log(
                    app,
                    "info",
                    "navigation",
                    "Image preview window created",
                    Some(&serde_json::json!({ "label": window.label() })),
                );
                #[cfg(debug_assertions)]
                eprintln!("[image-preview] label={} created", window.label());
            }
            Err(error) => {
                crate::logging::write_app_log(
                    app,
                    "warn",
                    "navigation",
                    "Image preview window create failed",
                    Some(&serde_json::json!({ "error": error.to_string() })),
                );
                #[cfg(debug_assertions)]
                eprintln!("[image-preview] create failed: {error}");
            }
        }
        return result
            .map(|window| {
                if let Some(geometry) = geometry {
                    geometry.apply_position(&window);
                }
                crate::window_state::track_image_preview(app, &window);
                let _ = window.show();
                NewWindowResponse::Create { window }
            })
            .unwrap_or(NewWindowResponse::Deny);
    }
    if is_allowed_web_origin(&url) {
        if let Some(window) = app.get_webview_window("main") {
            let _ = window.navigate(url);
        }
    } else if is_supported_external_web_url(&url) {
        let _ = open_external_url(&url);
    }

    NewWindowResponse::Deny
}

/// A reload or site change invalidates the opener, even if JS teardown didn't run.
pub(crate) fn close_image_previews(app: &AppHandle) {
    for (label, window) in app.webview_windows() {
        if label.starts_with("chat_image_") {
            let _ = window.destroy();
        }
    }
}

fn image_preview_id(url: &Url) -> Option<&str> {
    // WKWebView can pass the fragment delimiter percent-encoded in the about URL.
    url.as_str()
        .strip_prefix("about:blank#snack-image-preview-")
        .or_else(|| {
            url.as_str()
                .strip_prefix("about:blank%23snack-image-preview-")
        })
}

fn preview_label(id: &str) -> Option<String> {
    (id.len() == 36 && id.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-'))
        .then(|| format!("chat_image_{id}"))
}

#[tauri::command]
pub(crate) async fn close_image_preview_window(
    app: AppHandle,
    window: WebviewWindow,
    id: String,
) -> Result<(), String> {
    if window.label() != "main" || !window.url().is_ok_and(|url| is_allowed_web_origin(&url)) {
        return Err("untrusted preview owner".into());
    }
    let label = preview_label(&id).ok_or("invalid preview id")?;
    if let Some(child) = app.get_webview_window(&label) {
        child.destroy().map_err(|_| "unable to close preview")?;
    }
    Ok(())
}

fn is_supported_external_web_url(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
}

pub(crate) fn navigate_back(window: &WebviewWindow) {
    let _ = window.eval("window.history.back();");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_image_preview_id_from_webkit_encoded_delimiter() {
        let id = "01672c7b-17c8-4630-8883-1e4c8b2736da";
        for delimiter in ["#", "%23"] {
            let url =
                Url::parse(&format!("about:blank{delimiter}snack-image-preview-{id}")).unwrap();
            assert_eq!(image_preview_id(&url), Some(id));
        }
        let blank = Url::parse("about:blank").unwrap();
        assert_eq!(image_preview_id(&blank), None);
    }
}
