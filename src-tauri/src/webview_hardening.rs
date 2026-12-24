use tauri::WebviewWindow;

/// Applies native platform WebView settings so the main desktop window feels
/// like a native desktop application instead of an embedded browser tab.
pub(crate) fn apply_main_webview_hardening(window: &WebviewWindow, devtools_enabled: bool) {
    let _ = window.with_webview(move |platform_webview| {
        #[cfg(windows)]
        {
            let controller = platform_webview.controller();
            unsafe {
                if let Ok(core) = controller.CoreWebView2() {
                    if let Ok(settings) = core.Settings() {
                        // Hide the bottom-left browser URL hover status bar and zoom controls.
                        let _ = settings.SetIsStatusBarEnabled(false);
                        let _ = settings.SetIsZoomControlEnabled(false);
                        let _ = settings.SetAreDevToolsEnabled(devtools_enabled);
                    }
                }
            }
        }

        #[cfg(target_os = "macos")]
        {
            use objc2::{
                msg_send,
                runtime::{AnyObject, Bool},
            };

            let _ = devtools_enabled;
            let wk_webview = platform_webview.inner().cast::<AnyObject>();
            if !wk_webview.is_null() {
                unsafe {
                    let _: () =
                        msg_send![wk_webview, setAllowsBackForwardNavigationGestures: Bool::NO];
                    let _: () = msg_send![wk_webview, setAllowsMagnification: Bool::NO];
                    let _: () = msg_send![wk_webview, setAllowsLinkPreview: Bool::NO];
                }
            }
        }

        #[cfg(not(any(windows, target_os = "macos")))]
        {
            let _ = (&platform_webview, devtools_enabled);
        }
    });
}
