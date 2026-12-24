use std::path::{Path, PathBuf};

use tauri::{AppHandle, Manager, WebviewWindow};

pub(crate) const DEVTOOLS_MARKER_FILENAME: &str = "enable-devtools";

/// Determines whether desktop DevTools should be enabled for the current launch.
/// - Debug builds always enable DevTools.
/// - Release builds enable DevTools only when an `enable-devtools` marker file is
///   present in the user's app data directory (or next to the executable on Windows).
pub(crate) fn is_enabled(app: &AppHandle) -> bool {
    if cfg!(debug_assertions) {
        return true;
    }
    has_marker_in_dirs(&candidate_marker_dirs(app))
}

/// Exposes a read-only runtime flag so the embedded web shell knows whether
/// DevTools shortcuts / Shift+Right-Click inspection should be allowed.
pub(crate) fn initialization_script(enabled: bool) -> String {
    let flag = if enabled { "true" } else { "false" };
    format!(
        r#"(function () {{
  try {{
    Object.defineProperty(window, '__SNACK_DESKTOP_DEVTOOLS__', {{
      value: {flag},
      configurable: true
    }});
  }} catch (_) {{}}
}})();"#
    )
}

#[tauri::command]
pub(crate) fn open_desktop_devtools(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<(), String> {
    if window.label() != "main" || !is_enabled(&app) {
        return Err("devtools disabled".into());
    }
    window.open_devtools();
    Ok(())
}

fn candidate_marker_dirs(app: &AppHandle) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(app_data) = app.path().app_data_dir() {
        dirs.push(app_data);
    }
    #[cfg(windows)]
    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(exe_dir) = exe_path.parent() {
            dirs.push(exe_dir.to_path_buf());
        }
    }
    dirs
}

fn has_marker_in_dirs(dirs: &[PathBuf]) -> bool {
    dirs.iter()
        .any(|dir| is_marker_file(&dir.join(DEVTOOLS_MARKER_FILENAME)))
}

fn is_marker_file(path: &Path) -> bool {
    path.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_enable_devtools_marker_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        assert!(!has_marker_in_dirs(&[dir.path().to_path_buf()]));

        std::fs::write(dir.path().join(DEVTOOLS_MARKER_FILENAME), b"1").expect("write marker");
        assert!(has_marker_in_dirs(&[dir.path().to_path_buf()]));
    }

    #[test]
    fn renders_expected_devtools_initialization_flag() {
        assert!(initialization_script(true).contains("value: true"));
        assert!(initialization_script(false).contains("value: false"));
    }
}
