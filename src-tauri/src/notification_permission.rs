//! Read current OS authorization, not the notification plugin's persisted WebView choice.

#[cfg(any(target_os = "windows", test))]
#[path = "notification_permission_windows.rs"]
mod windows_permission;

#[cfg(target_os = "windows")]
pub(crate) use windows_permission::acquire_winrt_mta;

#[cfg(target_os = "macos")]
#[link(name = "UserNotifications", kind = "framework")]
extern "C" {}

#[cfg(target_os = "macos")]
const MACOS_PERMISSION_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(5);

#[cfg(target_os = "macos")]
static MACOS_PERMISSION_CACHE: std::sync::Mutex<Option<(&'static str, std::time::Instant)>> =
    std::sync::Mutex::new(None);

#[cfg(target_os = "macos")]
pub(crate) fn invalidate_cache() {
    if let Ok(mut cache) = MACOS_PERMISSION_CACHE.lock() {
        *cache = None;
    }
}

#[cfg(target_os = "macos")]
fn cached_macos_permission(now: std::time::Instant) -> Option<&'static str> {
    let cache = MACOS_PERMISSION_CACHE.lock().ok()?;
    let (status, cached_at) = (*cache)?;
    if now.saturating_duration_since(cached_at) < MACOS_PERMISSION_CACHE_TTL {
        Some(status)
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
fn store_macos_permission(status: &'static str, now: std::time::Instant) {
    if let Ok(mut cache) = MACOS_PERMISSION_CACHE.lock() {
        *cache = Some((status, now));
    }
}

#[cfg(target_os = "macos")]
pub(crate) async fn current(app: &tauri::AppHandle) -> Result<&'static str, String> {
    if let Some(cached) = cached_macos_permission(std::time::Instant::now()) {
        return Ok(cached);
    }
    let (sender, receiver) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || read_macos_settings(sender))
        .map_err(|error| error.to_string())?;
    let status = tokio::time::timeout(std::time::Duration::from_secs(5), receiver)
        .await
        .map_err(|_| crate::i18n::t(app, "desktop.permissionTimeout"))?
        .map_err(|_| crate::i18n::t(app, "desktop.permissionCancelled"))?;
    store_macos_permission(status, std::time::Instant::now());
    Ok(status)
}

#[cfg(target_os = "windows")]
const WINDOWS_NOTIFICATION_ICON: &[u8] = include_bytes!("../icons/128x128.png");

#[cfg(target_os = "windows")]
pub(crate) fn register_windows_identity(app: &tauri::AppHandle) -> Option<String> {
    let identifier = app.config().identifier.clone();
    let display_name = app
        .config()
        .product_name
        .clone()
        .unwrap_or_else(|| app.package_info().name.clone());
    let icon_path = ensure_windows_notification_icon(app);
    let _ = windows_permission::register_app_identity(
        &identifier,
        &display_name,
        icon_path.as_deref(),
    );
    icon_path
}

#[cfg(target_os = "windows")]
fn ensure_windows_notification_icon(app: &tauri::AppHandle) -> Option<String> {
    use tauri::Manager;

    let base_dir = app
        .path()
        .app_local_data_dir()
        .or_else(|_| app.path().app_data_dir())
        .ok()?;
    std::fs::create_dir_all(&base_dir).ok()?;
    let icon_path = base_dir.join("notification-icon.png");
    let needs_write = std::fs::read(&icon_path)
        .map(|existing| existing != WINDOWS_NOTIFICATION_ICON)
        .unwrap_or(true);
    if needs_write {
        std::fs::write(&icon_path, WINDOWS_NOTIFICATION_ICON).ok()?;
    }
    Some(icon_path.to_string_lossy().into_owned())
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

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_permission_cache_respects_ttl_and_invalidation() {
        let now = std::time::Instant::now();
        super::invalidate_cache();
        assert_eq!(super::cached_macos_permission(now), None);

        super::store_macos_permission("denied", now);
        assert_eq!(
            super::cached_macos_permission(now + std::time::Duration::from_secs(2)),
            Some("denied")
        );
        assert_eq!(
            super::cached_macos_permission(now + super::MACOS_PERMISSION_CACHE_TTL),
            None
        );

        super::invalidate_cache();
        assert_eq!(super::cached_macos_permission(now), None);
    }
}
