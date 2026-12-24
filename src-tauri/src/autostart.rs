use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

const AUTOSTART_PREFERENCE_FILE: &str = "autostart-preference.json";
const DEFAULT_AUTOSTART_ENABLED: bool = true;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AutoStartPreference {
    enabled: bool,
}

impl Default for AutoStartPreference {
    fn default() -> Self {
        Self {
            enabled: DEFAULT_AUTOSTART_ENABLED,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AutoStartState {
    pub(crate) enabled: bool,
    pub(crate) supported: bool,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SetAutoStartRequest {
    pub(crate) enabled: bool,
}

pub(crate) fn initialize(app: &AppHandle) {
    let pref_path = match preference_path(app) {
        Ok(path) => path,
        Err(error) => {
            crate::logging::write_app_log(
                app,
                "warn",
                "autostart",
                "Unable to resolve autostart preference path",
                Some(&serde_json::json!({ "error": error })),
            );
            return;
        }
    };

    let (enabled, existed) = match read_preference_file(&pref_path) {
        Some(pref) => (pref.enabled, true),
        None => (DEFAULT_AUTOSTART_ENABLED, false),
    };

    if !existed {
        if let Err(error) = write_preference_file(&pref_path, enabled) {
            crate::logging::write_app_log(
                app,
                "warn",
                "autostart",
                "Failed to persist default autostart preference",
                Some(&serde_json::json!({ "enabled": enabled, "error": error })),
            );
        }
    }

    if let Err(error) = apply_os_autostart(app, enabled) {
        crate::logging::write_app_log(
            app,
            "warn",
            "autostart",
            "Failed to reconcile OS autostart state during startup",
            Some(&serde_json::json!({ "enabled": enabled, "error": error })),
        );
    }
}

pub(crate) fn get_state(app: &AppHandle) -> Result<AutoStartState, String> {
    let enabled = preference_path(app)
        .ok()
        .and_then(|path| read_preference_file(&path))
        .map(|pref| pref.enabled)
        .unwrap_or(DEFAULT_AUTOSTART_ENABLED);

    Ok(AutoStartState {
        enabled,
        supported: is_supported(),
    })
}

pub(crate) fn set_enabled(app: &AppHandle, enabled: bool) -> Result<AutoStartState, String> {
    apply_os_autostart(app, enabled)?;
    let pref_path = preference_path(app)?;
    write_preference_file(&pref_path, enabled)?;
    crate::logging::write_app_log(
        app,
        "info",
        "autostart",
        "Updated desktop autostart preference",
        Some(&serde_json::json!({ "enabled": enabled })),
    );
    Ok(AutoStartState {
        enabled,
        supported: is_supported(),
    })
}

fn is_supported() -> bool {
    cfg!(any(
        target_os = "windows",
        target_os = "macos",
        target_os = "linux"
    ))
}

fn preference_path(app: &AppHandle) -> Result<PathBuf, String> {
    app.path()
        .app_data_dir()
        .map(|dir| dir.join(AUTOSTART_PREFERENCE_FILE))
        .map_err(|error| error.to_string())
}

fn read_preference_file(path: &Path) -> Option<AutoStartPreference> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str::<AutoStartPreference>(&raw).ok()
}

fn write_preference_file(path: &Path, enabled: bool) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "invalid autostart preference path".to_string())?;
    fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let content =
        serde_json::to_string(&AutoStartPreference { enabled }).map_err(|e| e.to_string())?;
    fs::write(path, content).map_err(|error| error.to_string())
}

fn current_executable_path() -> Result<PathBuf, String> {
    std::env::current_exe().map_err(|error| format!("failed to resolve executable path: {error}"))
}

#[cfg(target_os = "windows")]
fn apply_os_autostart(app: &AppHandle, enabled: bool) -> Result<(), String> {
    use winreg::enums::{HKEY_CURRENT_USER, KEY_WRITE};
    use winreg::RegKey;

    const RUN_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
    let app_name = app.package_info().name.as_str();
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);

    if enabled {
        let exe_path = current_executable_path()?;
        let command = format_windows_run_command(&exe_path);
        let (run_key, _) = hkcu
            .create_subkey(RUN_SUBKEY)
            .map_err(|error| format!("failed to open Windows startup registry key: {error}"))?;
        run_key
            .set_value(app_name, &command)
            .map_err(|error| format!("failed to write Windows startup registry value: {error}"))?;
    } else {
        match hkcu.open_subkey_with_flags(RUN_SUBKEY, KEY_WRITE) {
            Ok(run_key) => match run_key.delete_value(app_name) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!(
                        "failed to remove Windows startup registry value: {error}"
                    ))
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "failed to open Windows startup registry key: {error}"
                ))
            }
        }
    }

    Ok(())
}

#[cfg(target_os = "macos")]
fn apply_os_autostart(app: &AppHandle, enabled: bool) -> Result<(), String> {
    let identifier = app.config().identifier.as_str();
    let plist_path = macos_launch_agent_path(identifier)?;

    if enabled {
        let exe_path = current_executable_path()?;
        let parent = plist_path
            .parent()
            .ok_or_else(|| "invalid macOS LaunchAgents path".to_string())?;
        fs::create_dir_all(parent)
            .map_err(|error| format!("failed to create LaunchAgents directory: {error}"))?;
        let plist = render_macos_launch_agent_plist(identifier, &exe_path);
        fs::write(&plist_path, plist)
            .map_err(|error| format!("failed to write LaunchAgent plist: {error}"))?;
    } else {
        match fs::remove_file(&plist_path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!("failed to remove LaunchAgent plist: {error}"));
            }
        }
    }

    Ok(())
}

#[cfg(target_os = "linux")]
fn apply_os_autostart(app: &AppHandle, enabled: bool) -> Result<(), String> {
    let identifier = app.config().identifier.as_str();
    let desktop_path = linux_autostart_desktop_path(identifier)?;

    if enabled {
        let exe_path = current_executable_path()?;
        let parent = desktop_path
            .parent()
            .ok_or_else(|| "invalid Linux autostart path".to_string())?;
        fs::create_dir_all(parent)
            .map_err(|error| format!("failed to create autostart directory: {error}"))?;
        let entry = render_linux_desktop_entry(app.package_info().name.as_str(), &exe_path);
        fs::write(&desktop_path, entry)
            .map_err(|error| format!("failed to write autostart desktop entry: {error}"))?;
    } else {
        match fs::remove_file(&desktop_path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!("failed to remove autostart desktop entry: {error}"));
            }
        }
    }

    Ok(())
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn apply_os_autostart(_app: &AppHandle, _enabled: bool) -> Result<(), String> {
    Err("autostart is not supported on this platform".to_string())
}

#[allow(dead_code)]
fn format_windows_run_command(exe_path: &Path) -> String {
    format!("\"{}\"", exe_path.to_string_lossy())
}

#[cfg(target_os = "macos")]
fn macos_launch_agent_path(identifier: &str) -> Result<PathBuf, String> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "HOME environment variable is not set".to_string())?;
    Ok(home
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{identifier}.plist")))
}

#[cfg(target_os = "linux")]
fn linux_autostart_desktop_path(identifier: &str) -> Result<PathBuf, String> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .ok_or_else(|| "HOME environment variable is not set".to_string())?;
    Ok(base.join("autostart").join(format!("{identifier}.desktop")))
}

#[allow(dead_code)]
fn render_macos_launch_agent_plist(identifier: &str, exe_path: &Path) -> String {
    let escaped_label = escape_xml(identifier);
    let escaped_exe = escape_xml(&exe_path.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{escaped_label}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{escaped_exe}</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
</dict>
</plist>
"#
    )
}

#[allow(dead_code)]
fn render_linux_desktop_entry(app_name: &str, exe_path: &Path) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nVersion=1.0\nName={app_name}\nExec=\"{}\"\nTerminal=false\nX-GNOME-Autostart-enabled=true\n",
        exe_path.to_string_lossy()
    )
}

#[allow(dead_code)]
fn escape_xml(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn preference_defaults_to_enabled_when_missing() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(AUTOSTART_PREFERENCE_FILE);
        assert_eq!(read_preference_file(&path), None);
        assert!(AutoStartPreference::default().enabled);
    }

    #[test]
    fn preference_round_trips_locally() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("nested").join(AUTOSTART_PREFERENCE_FILE);

        write_preference_file(&path, false).unwrap();
        assert_eq!(
            read_preference_file(&path),
            Some(AutoStartPreference { enabled: false })
        );

        write_preference_file(&path, true).unwrap();
        assert_eq!(
            read_preference_file(&path),
            Some(AutoStartPreference { enabled: true })
        );
    }

    #[test]
    fn windows_run_command_quotes_executable_path() {
        let command = format_windows_run_command(Path::new(r"C:\Users\Test User\AppData\Local\Snack\Snack.exe"));
        assert_eq!(
            command,
            r#""C:\Users\Test User\AppData\Local\Snack\Snack.exe""#
        );
    }

    #[test]
    fn macos_launch_agent_plist_escapes_special_characters() {
        let plist = render_macos_launch_agent_plist(
            "cn.yaowutech.snack",
            Path::new("/Applications/Snack & Friends.app/Contents/MacOS/Snack"),
        );
        assert!(plist.contains("<string>cn.yaowutech.snack</string>"));
        assert!(plist.contains(
            "<string>/Applications/Snack &amp; Friends.app/Contents/MacOS/Snack</string>"
        ));
        assert!(plist.contains("<key>RunAtLoad</key>\n  <true/>"));
    }

    #[test]
    fn linux_desktop_entry_contains_exec_and_autostart_flag() {
        let entry = render_linux_desktop_entry("Snack", Path::new("/usr/bin/snack"));
        assert!(entry.contains("Name=Snack\n"));
        assert!(entry.contains("Exec=\"/usr/bin/snack\"\n"));
        assert!(entry.contains("X-GNOME-Autostart-enabled=true\n"));
    }
}
