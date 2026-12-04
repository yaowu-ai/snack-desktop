//! Read current OS authorization, not the notification plugin's persisted WebView choice.

#[cfg(any(target_os = "windows", test))]
#[path = "notification_permission_windows.rs"]
mod windows_permission;

#[cfg(target_os = "macos")]
#[link(name = "UserNotifications", kind = "framework")]
extern "C" {}

#[cfg(target_os = "macos")]
pub(crate) async fn current(app: &tauri::AppHandle) -> Result<&'static str, String> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || read_macos_settings(sender))
        .map_err(|error| error.to_string())?;
    tokio::time::timeout(std::time::Duration::from_secs(5), receiver)
        .await
        .map_err(|_| crate::i18n::t(app, "desktop.permissionTimeout"))?
        .map_err(|_| crate::i18n::t(app, "desktop.permissionCancelled"))
}

#[cfg(target_os = "windows")]
pub(crate) fn register_windows_identity(app: &tauri::AppHandle) {
    let identifier = app.config().identifier.clone();
    let display_name = app.package_info().name.clone();
    let _ = windows_permission::register_app_identity(&identifier, &display_name);
}

#[cfg(target_os = "macos")]
fn read_macos_settings(sender: tokio::sync::oneshot::Sender<&'static str>) {
    use block2::RcBlock;
    use objc2::{class, msg_send, runtime::AnyObject};
    use objc2_foundation::NSBundle;
    use std::sync::Mutex;

    // UNUserNotificationCenter raises an exception for an unbundled command-line process.
    if NSBundle::mainBundle().bundleIdentifier().is_none() {
        let _ = sender.send("unsupported");
        return;
    }
    let sender = Mutex::new(Some(sender));
    let completion = RcBlock::new(move |settings: *mut AnyObject| {
        // Apple's completion supplies a non-null UNNotificationSettings for this application.
        let status: isize = unsafe { msg_send![settings, authorizationStatus] };
        if let Some(sender) = sender.lock().ok().and_then(|mut value| value.take()) {
            let _ = sender.send(permission_from_status(status));
        }
    });
    unsafe {
        let center: *mut AnyObject =
            msg_send![class!(UNUserNotificationCenter), currentNotificationCenter];
        let _: () = msg_send![center, getNotificationSettingsWithCompletionHandler: &*completion];
    }
}

#[cfg(any(target_os = "macos", test))]
fn permission_from_status(status: isize) -> &'static str {
    match status {
        0 => "default",
        1 => "denied",
        2..=4 => "granted",
        _ => "unsupported",
    }
}

#[cfg(target_os = "windows")]
pub(crate) async fn current(app: &tauri::AppHandle) -> Result<&'static str, String> {
    let identifier = app.config().identifier.clone();
    tauri::async_runtime::spawn_blocking(move || windows_permission::current(&identifier))
        .await
        .map_err(|error| error.to_string())?
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub(crate) async fn current(_app: &tauri::AppHandle) -> Result<&'static str, String> {
    Ok("unsupported")
}

#[cfg(test)]
mod tests {
    use super::permission_from_status;

    #[test]
    fn maps_os_authorization_without_treating_denial_as_granted() {
        assert_eq!(permission_from_status(0), "default");
        assert_eq!(permission_from_status(1), "denied");
        for status in 2..=4 {
            assert_eq!(permission_from_status(status), "granted");
        }
        assert_eq!(permission_from_status(99), "unsupported");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn unbundled_process_does_not_access_the_notification_center() {
        use objc2_foundation::NSBundle;

        assert!(NSBundle::mainBundle().bundleIdentifier().is_none());
        let (sender, mut receiver) = tokio::sync::oneshot::channel();
        super::read_macos_settings(sender);
        assert_eq!(receiver.try_recv().unwrap(), "unsupported");
    }
}
