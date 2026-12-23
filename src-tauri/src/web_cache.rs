use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

const PENDING_RESET_FILE: &str = "pending-webview-cache-reset.json";
const REMOVE_RETRY_ATTEMPTS: usize = 5;
const REMOVE_RETRY_DELAY: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum ClearCacheMode {
    #[default]
    All,
    PreserveLogin,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct PendingWebCacheReset {
    requested_at_ms: u64,
    reason: String,
    #[serde(default)]
    mode: ClearCacheMode,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct CacheResetReport {
    removed: Vec<PathBuf>,
    missing: Vec<PathBuf>,
    failed: Vec<(PathBuf, String)>,
}

pub(crate) fn schedule_reset(
    app: &AppHandle,
    reason: &str,
    mode: ClearCacheMode,
) -> Result<PathBuf, String> {
    let path = pending_reset_path(app)?;
    write_pending_reset(&path, reason, mode)?;
    crate::logging::write_app_log(
        app,
        "info",
        "web-cache",
        "Scheduled web cache reset for next launch",
        Some(&serde_json::json!({
            "reason": reason,
            "mode": mode,
            "markerPath": path.to_string_lossy(),
        })),
    );
    Ok(path)
}

/// Consume any pending cache-reset marker and remove WebView cache directories before the
/// main WebView or local cache subsystems initialize.
pub(crate) fn apply_pending_reset(app: &AppHandle) {
    let Ok(marker_path) = pending_reset_path(app) else {
        return;
    };
    let Some(pending) = consume_pending_reset(&marker_path) else {
        return;
    };

    let targets = resolve_cache_targets(app, pending.mode);
    let report = clear_directories(&targets, REMOVE_RETRY_ATTEMPTS, REMOVE_RETRY_DELAY);
    let level = if report.failed.is_empty() {
        "info"
    } else {
        "warn"
    };
    crate::logging::write_app_log(
        app,
        level,
        "web-cache",
        "Applied pending web cache reset on startup",
        Some(&serde_json::json!({
            "reason": pending.reason,
            "mode": pending.mode,
            "requestedAtMs": pending.requested_at_ms,
            "removed": report.removed.iter().map(|path| path.to_string_lossy().into_owned()).collect::<Vec<_>>(),
            "missing": report.missing.iter().map(|path| path.to_string_lossy().into_owned()).collect::<Vec<_>>(),
            "failed": report.failed.iter().map(|(path, error)| serde_json::json!({
                "path": path.to_string_lossy(),
                "error": error,
            })).collect::<Vec<_>>(),
        })),
    );
}

fn pending_reset_path(app: &AppHandle) -> Result<PathBuf, String> {
    app.path()
        .app_data_dir()
        .map(|directory| directory.join(PENDING_RESET_FILE))
        .map_err(|error| error.to_string())
}

fn write_pending_reset(path: &Path, reason: &str, mode: ClearCacheMode) -> Result<(), String> {
    let parent = path.parent().ok_or("缓存重置标记路径无效")?;
    fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let payload = PendingWebCacheReset {
        requested_at_ms: now_millis(),
        reason: reason.to_string(),
        mode,
    };
    let bytes = serde_json::to_vec(&payload).map_err(|error| error.to_string())?;
    let temporary_path = path.with_extension("json.tmp");
    fs::write(&temporary_path, bytes).map_err(|error| error.to_string())?;
    fs::rename(&temporary_path, path).map_err(|error| error.to_string())
}

fn consume_pending_reset(path: &Path) -> Option<PendingWebCacheReset> {
    let bytes = fs::read(path).ok()?;
    // Remove the marker before clearing directories so any failure cannot loop on startup.
    let _ = fs::remove_file(path);
    serde_json::from_slice::<PendingWebCacheReset>(&bytes).ok().or_else(|| {
        Some(PendingWebCacheReset {
            requested_at_ms: 0,
            reason: "unreadable-marker".to_string(),
            mode: ClearCacheMode::All,
        })
    })
}

fn resolve_cache_targets(app: &AppHandle, mode: ClearCacheMode) -> Vec<PathBuf> {
    let identifier = app.config().identifier.as_str();
    let home_dir = app.path().home_dir().ok();
    let cache_dir = app.path().app_cache_dir().ok();
    let local_data_dir = app.path().app_local_data_dir().ok();
    collect_platform_targets(
        identifier,
        home_dir.as_deref(),
        cache_dir.as_deref(),
        local_data_dir.as_deref(),
        mode,
    )
}

fn collect_platform_targets(
    identifier: &str,
    home_dir: Option<&Path>,
    cache_dir: Option<&Path>,
    local_data_dir: Option<&Path>,
    mode: ClearCacheMode,
) -> Vec<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let _ = local_data_dir;
        macos_cache_targets(identifier, home_dir, cache_dir, mode)
    }
    #[cfg(windows)]
    {
        let _ = (identifier, home_dir);
        windows_cache_targets(local_data_dir, cache_dir, mode)
    }
    #[cfg(all(not(target_os = "macos"), not(windows)))]
    {
        let _ = (identifier, home_dir, local_data_dir, mode);
        other_cache_targets(cache_dir)
    }
}

#[cfg(any(target_os = "macos", test))]
fn macos_cache_targets(
    identifier: &str,
    home_dir: Option<&Path>,
    cache_dir: Option<&Path>,
    mode: ClearCacheMode,
) -> Vec<PathBuf> {
    let mut targets = Vec::new();
    if is_safe_bundle_identifier(identifier) {
        if let Some(home) = home_dir {
            let library = home.join("Library");
            push_unique_path(&mut targets, library.join("WebKit").join(identifier));
            push_unique_path(&mut targets, library.join("Caches").join(identifier));
            if mode == ClearCacheMode::All {
                push_unique_path(&mut targets, library.join("HTTPStorages").join(identifier));
            }
        }
    }
    if let Some(cache) = cache_dir {
        push_unique_path(&mut targets, cache.to_path_buf());
    }
    targets
}

#[cfg(any(windows, test))]
const WINDOWS_PRESERVE_LOGIN_EBWEBVIEW_SUBDIRS: &[&[&str]] = &[
    &["Default", "Cache"],
    &["Default", "Code Cache"],
    &["Default", "GPUCache"],
    &["Default", "DawnCache"],
    &["Default", "DawnGraphiteCache"],
    &["Default", "DawnWebGPUCache"],
    &["Default", "Service Worker"],
    &["Default", "IndexedDB"],
    &["Default", "Local Storage"],
    &["Default", "Session Storage"],
    &["Default", "Storage"],
    &["Default", "Shared Dictionary"],
    &["Default", "Blob Storage"],
    &["GrShaderCache"],
    &["GraphiteDawnCache"],
    &["ShaderCache"],
];

#[cfg(any(windows, test))]
fn windows_cache_targets(
    local_data_dir: Option<&Path>,
    cache_dir: Option<&Path>,
    mode: ClearCacheMode,
) -> Vec<PathBuf> {
    let mut targets = Vec::new();
    if let Some(local_data) = local_data_dir {
        // Tauri defaults WebView2 data_directory to app_local_data_dir(); WebView2 stores its
        // profile under the EBWebView subdirectory. Avoid touching sibling files in local_data.
        let ebwebview = local_data.join("EBWebView");
        match mode {
            ClearCacheMode::All => {
                push_unique_path(&mut targets, ebwebview);
            }
            ClearCacheMode::PreserveLogin => {
                // Keep EBWebView/Local State (DPAPI key) and Default/Network/Cookies intact
                // so WebView2 preserves auth cookies across restart.
                for segments in WINDOWS_PRESERVE_LOGIN_EBWEBVIEW_SUBDIRS {
                    let mut path = ebwebview.clone();
                    for segment in *segments {
                        path.push(segment);
                    }
                    push_unique_path(&mut targets, path);
                }
            }
        }
    }
    if let Some(cache) = cache_dir {
        push_unique_path(&mut targets, cache.to_path_buf());
    }
    targets
}

#[cfg(any(all(not(target_os = "macos"), not(windows)), test))]
fn other_cache_targets(cache_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut targets = Vec::new();
    if let Some(cache) = cache_dir {
        push_unique_path(&mut targets, cache.to_path_buf());
    }
    targets
}

#[cfg(any(target_os = "macos", test))]
fn is_safe_bundle_identifier(identifier: &str) -> bool {
    !identifier.is_empty()
        && identifier != "."
        && identifier != ".."
        && !identifier.contains("..")
        && identifier
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'))
}

fn push_unique_path(paths: &mut Vec<PathBuf>, candidate: PathBuf) {
    if !paths.iter().any(|existing| existing == &candidate) {
        paths.push(candidate);
    }
}

fn clear_directories(
    targets: &[PathBuf],
    attempts: usize,
    retry_delay: Duration,
) -> CacheResetReport {
    let mut report = CacheResetReport::default();
    let max_attempts = attempts.max(1);
    for path in targets {
        match fs::symlink_metadata(path) {
            Err(error) if error.kind() == ErrorKind::NotFound => {
                report.missing.push(path.clone());
                continue;
            }
            Err(error) => {
                report.failed.push((path.clone(), error.to_string()));
                continue;
            }
            Ok(metadata) if metadata.file_type().is_symlink() => {
                report.failed.push((
                    path.clone(),
                    "refused to remove symlink cache directory".to_string(),
                ));
                continue;
            }
            Ok(_) => {}
        }

        let mut last_error = None;
        for attempt in 0..max_attempts {
            match remove_directory_best_effort(path) {
                Ok(()) => {
                    last_error = None;
                    break;
                }
                Err(error) => {
                    last_error = Some(error);
                    if attempt + 1 < max_attempts && !retry_delay.is_zero() {
                        thread::sleep(retry_delay);
                    }
                }
            }
        }
        if let Some(error) = last_error {
            report.failed.push((path.clone(), error));
        } else {
            report.removed.push(path.clone());
        }
    }
    report
}

fn remove_directory_best_effort(path: &Path) -> Result<(), String> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(initial_error) => {
            // Fall back to removing individual entries so one locked file does not prevent
            // clearing the rest of the cache directory.
            if let Ok(entries) = fs::read_dir(path) {
                for entry in entries.flatten() {
                    let entry_path = entry.path();
                    let _ = if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                        fs::remove_dir_all(&entry_path)
                    } else {
                        fs::remove_file(&entry_path)
                    };
                }
            }
            match fs::remove_dir_all(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
                Err(_) => Err(initial_error.to_string()),
            }
        }
    }
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn marker_is_written_and_consumed_once() {
        let dir = TempDir::new().unwrap();
        let marker = dir.path().join(PENDING_RESET_FILE);
        write_pending_reset(&marker, "menu", ClearCacheMode::PreserveLogin).unwrap();
        assert!(marker.exists());

        let first = consume_pending_reset(&marker).expect("marker should be consumed");
        assert_eq!(first.reason, "menu");
        assert_eq!(first.mode, ClearCacheMode::PreserveLogin);
        assert!(!marker.exists());
        assert!(consume_pending_reset(&marker).is_none());
    }

    #[test]
    fn legacy_marker_without_mode_defaults_to_clear_all() {
        let dir = TempDir::new().unwrap();
        let marker = dir.path().join(PENDING_RESET_FILE);
        fs::write(&marker, br#"{"requestedAtMs":123,"reason":"help-menu"}"#).unwrap();

        let consumed = consume_pending_reset(&marker).expect("legacy marker should parse");
        assert_eq!(consumed.mode, ClearCacheMode::All);
    }

    #[test]
    fn macos_targets_include_webkit_caches_and_http_storages_without_duplicates() {
        let home = Path::new("/Users/tester");
        let cache = Path::new("/Users/tester/Library/Caches/cn.yaowutech.snack");
        let targets = macos_cache_targets(
            "cn.yaowutech.snack",
            Some(home),
            Some(cache),
            ClearCacheMode::All,
        );
        assert_eq!(
            targets,
            vec![
                PathBuf::from("/Users/tester/Library/WebKit/cn.yaowutech.snack"),
                PathBuf::from("/Users/tester/Library/Caches/cn.yaowutech.snack"),
                PathBuf::from("/Users/tester/Library/HTTPStorages/cn.yaowutech.snack"),
            ]
        );
    }

    #[test]
    fn macos_preserve_login_omits_http_storages() {
        let home = Path::new("/Users/tester");
        let cache = Path::new("/Users/tester/Library/Caches/cn.yaowutech.snack");
        let targets = macos_cache_targets(
            "cn.yaowutech.snack",
            Some(home),
            Some(cache),
            ClearCacheMode::PreserveLogin,
        );
        assert_eq!(
            targets,
            vec![
                PathBuf::from("/Users/tester/Library/WebKit/cn.yaowutech.snack"),
                PathBuf::from("/Users/tester/Library/Caches/cn.yaowutech.snack"),
            ]
        );
    }

    #[test]
    fn macos_targets_reject_unsafe_bundle_identifier() {
        let home = Path::new("/Users/tester");
        assert!(macos_cache_targets("../evil", Some(home), None, ClearCacheMode::All).is_empty());
        assert!(macos_cache_targets("", Some(home), None, ClearCacheMode::All).is_empty());
        assert!(macos_cache_targets("a/b", Some(home), None, ClearCacheMode::PreserveLogin).is_empty());
    }

    #[test]
    fn windows_targets_only_clear_ebwebview_and_cache_dir() {
        let local = Path::new("C:\\Users\\tester\\AppData\\Local\\cn.yaowutech.snack");
        let cache = Path::new("C:\\Users\\tester\\AppData\\Local\\cn.yaowutech.snack\\cache");
        let targets = windows_cache_targets(Some(local), Some(cache), ClearCacheMode::All);
        assert_eq!(
            targets,
            vec![
                local.join("EBWebView"),
                cache.to_path_buf(),
            ]
        );
    }

    #[test]
    fn windows_preserve_login_keeps_local_state_and_cookies() {
        let root = TempDir::new().unwrap();
        let local = root.path().join("local");
        let cache = local.join("cache");
        let ebwebview = local.join("EBWebView");
        let cookies = ebwebview.join("Default").join("Network").join("Cookies");
        let local_state = ebwebview.join("Local State");
        let http_cache = ebwebview.join("Default").join("Cache");
        let sw_cache = ebwebview.join("Default").join("Service Worker");

        fs::create_dir_all(cookies.parent().unwrap()).unwrap();
        fs::write(&cookies, b"auth_token=secret").unwrap();
        fs::write(&local_state, b"{\"os_crypt\":{}}").unwrap();
        fs::create_dir_all(&http_cache).unwrap();
        fs::write(http_cache.join("data_0"), b"cached").unwrap();
        fs::create_dir_all(&sw_cache).unwrap();
        fs::write(sw_cache.join("sw.db"), b"sw").unwrap();
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join("tmp"), b"tmp").unwrap();

        let targets = windows_cache_targets(Some(&local), Some(&cache), ClearCacheMode::PreserveLogin);
        assert!(!targets.contains(&ebwebview));
        let report = clear_directories(&targets, 2, Duration::ZERO);
        assert!(report.failed.is_empty());
        assert!(cookies.exists());
        assert!(local_state.exists());
        assert!(!http_cache.exists());
        assert!(!sw_cache.exists());
        assert!(!cache.exists());
    }

    #[test]
    fn other_platform_targets_only_clear_cache_dir() {
        let cache = Path::new("/home/tester/.cache/cn.yaowutech.snack");
        assert_eq!(other_cache_targets(Some(cache)), vec![cache.to_path_buf()]);
        assert!(other_cache_targets(None).is_empty());
    }

    #[test]
    fn clearing_removes_cache_directories_and_preserves_sibling_app_data() {
        let root = TempDir::new().unwrap();
        let webkit = root.path().join("WebKit/cn.yaowutech.snack");
        let caches = root.path().join("Caches/cn.yaowutech.snack");
        let http = root.path().join("HTTPStorages/cn.yaowutech.snack");
        let app_data = root.path().join("Application Support/cn.yaowutech.snack");

        fs::create_dir_all(webkit.join("WebsiteData")).unwrap();
        fs::write(webkit.join("WebsiteData/cache.db"), b"corrupt").unwrap();
        fs::create_dir_all(&caches).unwrap();
        fs::write(caches.join("Cache.db"), b"corrupt").unwrap();
        fs::create_dir_all(&app_data).unwrap();
        fs::write(app_data.join("site-preference.json"), b"{\"site\":\"yaowu\"}").unwrap();

        let report = clear_directories(&[webkit.clone(), caches.clone(), http.clone()], 2, Duration::ZERO);
        assert_eq!(report.removed, vec![webkit.clone(), caches.clone()]);
        assert_eq!(report.missing, vec![http]);
        assert!(report.failed.is_empty());
        assert!(!webkit.exists());
        assert!(!caches.exists());
        assert!(app_data.join("site-preference.json").exists());
    }
}
