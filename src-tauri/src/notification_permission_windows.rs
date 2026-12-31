#[cfg(target_os = "windows")]
pub(crate) struct WinRtMtaGuard(bool);

#[cfg(target_os = "windows")]
impl Drop for WinRtMtaGuard {
    fn drop(&mut self) {
        if self.0 {
            // Balance the per-thread RoInitialize reference acquired by `acquire_winrt_mta`.
            // Because `CoIncrementMTAUsage` pins the process MTA once for the lifetime of the
            // process, uninitializing here never tears down the process MTA or invalidates
            // `windows-core`'s cached static `IActivationFactory` pointers.
            unsafe { windows::Win32::System::WinRT::RoUninitialize() };
        }
    }
}

/// Pin the process MTA once via `CoIncrementMTAUsage` and acquire a balanced
/// per-thread `RoInitialize(RO_INIT_MULTITHREADED)` guard for the current call.
#[cfg(target_os = "windows")]
pub(crate) fn acquire_winrt_mta() -> Result<WinRtMtaGuard, String> {
    use std::sync::OnceLock;
    use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
    use windows::Win32::System::Com::CoIncrementMTAUsage;
    use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

    static PROCESS_MTA_PINNED: OnceLock<Result<(), String>> = OnceLock::new();
    let pinned = PROCESS_MTA_PINNED.get_or_init(|| {
        unsafe { CoIncrementMTAUsage() }
            .map(|_cookie| ())
            .map_err(|error| error.to_string())
    });
    if let Err(error) = pinned {
        return Err(error.clone());
    }

    // A blocking-pool thread may already use another COM apartment (STA).
    // Only uninitialize on drop when this call actually incremented the refcount.
    match unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
        Ok(()) => Ok(WinRtMtaGuard(true)),
        Err(error) if error.code() == RPC_E_CHANGED_MODE => Ok(WinRtMtaGuard(false)),
        Err(error) => Err(error.to_string()),
    }
}

#[cfg(target_os = "windows")]
pub(super) fn current(identifier: &str) -> Result<&'static str, String> {
    use windows::core::HSTRING;
    use windows::UI::Notifications::ToastNotificationManager;

    let _winrt = acquire_winrt_mta()?;

    // Desktop apps must use the same AppUserModelID as their notification sender.
    let notifier = match ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(identifier)) {
        Ok(notifier) => notifier,
        // An unpackaged first launch can have no registered AUMID yet. Treat
        // that state as promptable so the account page does not claim that the
        // desktop shell is unavailable.
        Err(_) => return Ok(registry_permission(identifier)),
    };
    let setting = match notifier.Setting() {
        Ok(setting) => setting,
        // `Setting()` returns E_NOT_FOUND (0x80070490) before Windows creates a
        // notification settings entry for this AUMID; fall back to the registry check.
        Err(_) => return Ok(registry_permission(identifier)),
    };
    Ok(match permission_from_setting(setting.0) {
        "unsupported" => registry_permission(identifier),
        permission => permission,
    })
}

#[cfg(target_os = "windows")]
fn registry_permission(identifier: &str) -> &'static str {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;
    let path = format!("Software\\Microsoft\\Windows\\CurrentVersion\\Notifications\\Settings\\{identifier}");
    let Ok(key) = RegKey::predef(HKEY_CURRENT_USER).open_subkey(path) else {
        // Windows enables toast notifications by default unless explicitly disabled.
        return "granted";
    };
    match key.get_value::<u32, _>("Enabled") {
        Ok(0) => "denied",
        _ => "granted",
    }
}

/// Publish the desktop app identity so Windows can associate toast settings
/// and the application icon before the first notification is displayed.
#[cfg(target_os = "windows")]
pub(super) fn register_app_identity(
    identifier: &str,
    display_name: &str,
    icon_uri: Option<&str>,
) -> Result<(), String> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let classes = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags("Software\\Classes", winreg::enums::KEY_WRITE)
        .map_err(|error| error.to_string())?;
    let (key, _) = classes
        .create_subkey(format!("AppUserModelId\\{identifier}"))
        .map_err(|error| error.to_string())?;
    key.set_value("DisplayName", &display_name)
        .map_err(|error| error.to_string())?;
    if let Some(icon_uri) = icon_uri {
        key.set_value("IconUri", &icon_uri)
            .map_err(|error| error.to_string())?;
        key.set_value("IconBackgroundColor", &"0")
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn permission_from_setting(setting: i32) -> &'static str {
    match setting {
        0 => "granted",
        // Disabled for this application, user, group policy, or manifest.
        1..=4 => "denied",
        _ => "unsupported",
    }
}

#[cfg(test)]
mod tests {
    use super::permission_from_setting;

    #[test]
    fn only_enabled_windows_notifications_are_granted() {
        assert_eq!(permission_from_setting(0), "granted");
        for disabled_setting in 1..=4 {
            assert_eq!(permission_from_setting(disabled_setting), "denied");
        }
    }

    #[test]
    fn unknown_windows_notification_settings_are_not_granted() {
        assert_eq!(permission_from_setting(-1), "unsupported");
        assert_eq!(permission_from_setting(5), "unsupported");
    }
}
