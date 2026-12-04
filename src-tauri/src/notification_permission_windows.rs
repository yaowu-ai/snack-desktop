#[cfg(target_os = "windows")]
pub(super) fn current(identifier: &str) -> Result<&'static str, String> {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
    use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};
    use windows::UI::Notifications::ToastNotificationManager;

    struct RuntimeInitialization(bool);

    impl Drop for RuntimeInitialization {
        fn drop(&mut self) {
            if self.0 {
                // Balance successful initialization, including an already initialized MTA.
                unsafe { RoUninitialize() };
            }
        }
    }

    // A blocking-pool thread may already use another COM apartment. It can still
    // read the notifier; only uninitialize when this call acquired a reference.
    let initialized = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
    let should_uninitialize = initialized.is_ok();
    if let Err(error) = initialized {
        if error.code() != RPC_E_CHANGED_MODE {
            return Err(error.to_string());
        }
    }
    let _runtime = RuntimeInitialization(should_uninitialize);

    // Desktop apps must use the same AppUserModelID as their notification sender.
    let notifier = match ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(identifier)) {
        Ok(notifier) => notifier,
        // An unpackaged first launch can have no registered AUMID yet. Treat
        // that state as promptable so the account page does not claim that the
        // desktop shell is unavailable.
        Err(_) => return Ok(registry_permission(identifier)),
    };
    let setting = notifier.Setting().map_err(|error| error.to_string())?;
    Ok(match permission_from_setting(setting.0) {
        "unsupported" => "default",
        permission => permission,
    })
}

fn registry_permission(identifier: &str) -> &'static str {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;
    let path = format!("Software\\Microsoft\\Windows\\CurrentVersion\\Notifications\\Settings\\{identifier}");
    let Ok(key) = RegKey::predef(HKEY_CURRENT_USER).open_subkey(path) else {
        return "default";
    };
    match key.get_value::<u32, _>("Enabled") {
        Ok(0) => "denied",
        Ok(_) => "granted",
        Err(_) => "default",
    }
}

/// Publish the desktop app identity so Windows can associate toast settings
/// with the installed application before the first notification is displayed.
pub(super) fn register_app_identity(identifier: &str, display_name: &str) -> Result<(), String> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let classes = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags("Software\\Classes", winreg::enums::KEY_WRITE)
        .map_err(|error| error.to_string())?;
    let (key, _) = classes
        .create_subkey(format!("AppUserModelId\\{identifier}"))
        .map_err(|error| error.to_string())?;
    key.set_value("DisplayName", &display_name)
        .map_err(|error| error.to_string())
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
