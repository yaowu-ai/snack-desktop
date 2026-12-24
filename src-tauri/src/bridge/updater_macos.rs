use std::ffi::{CStr, CString};
use std::io::{Cursor, ErrorKind};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use flate2::read::GzDecoder;
use tauri::{AppHandle, Manager};

const APP_TRANSLOCATION_SEGMENT: &str = "/AppTranslocation/";
const DEFAULT_BUNDLE_DIR_MODE: u32 = 0o755;

pub(crate) const MACOS_APP_TRANSLOCATION_ERROR: &str =
    "macOS update blocked: app is running from App Translocation (read-only quarantine path). Move Snack.app to /Applications and relaunch before updating.";
pub(crate) const MACOS_READ_ONLY_VOLUME_ERROR: &str =
    "macOS update blocked: app is running from a read-only volume (such as a mounted DMG). Move Snack.app to /Applications and relaunch before updating.";
const MACOS_AUTH_CANCELED_ERROR: &str = "macOS administrator authorization was canceled";

#[derive(Debug, Clone)]
struct StatFsInfo {
    is_read_only: bool,
    mount_point: Option<String>,
    fs_type: Option<String>,
}

#[derive(Debug, Clone)]
struct MacosAppLocation {
    app_bundle_path: PathBuf,
    parent_dir: PathBuf,
    temp_dir: PathBuf,
    app_dev: Option<u64>,
    parent_dev: Option<u64>,
    temp_dev: Option<u64>,
    is_translocated: bool,
    is_read_only_volume: bool,
    mount_point: Option<String>,
    fs_type: Option<String>,
}

impl MacosAppLocation {
    fn diagnostics_json(&self, version: &str) -> serde_json::Value {
        serde_json::json!({
            "version": version,
            "appPath": sanitize_path_for_log(&self.app_bundle_path),
            "parentDir": sanitize_path_for_log(&self.parent_dir),
            "tempDir": sanitize_path_for_log(&self.temp_dir),
            "appDev": self.app_dev,
            "parentDev": self.parent_dev,
            "tempDev": self.temp_dev,
            "sameDeviceAsTemp": self.app_dev.zip(self.temp_dev).map(|(a, b)| a == b),
            "isTranslocated": self.is_translocated,
            "isReadOnlyVolume": self.is_read_only_volume,
            "mountPoint": self.mount_point.as_deref().map(sanitize_str_for_log),
            "fsType": self.fs_type,
        })
    }
}

pub(crate) fn install_verified_archive(
    app: &AppHandle,
    version: &str,
    bytes: &[u8],
) -> Result<(), String> {
    let executable = tauri::process::current_binary(&app.env())
        .or_else(|_| std::env::current_exe())
        .map_err(|error| format!("failed to resolve current executable: {error}"))?;

    let app_bundle_path = resolve_app_bundle_path(&executable)?;
    let location = inspect_app_location(&app_bundle_path)?;

    crate::logging::write_app_log(
        app,
        "info",
        "bridge.updater",
        "Installing macOS desktop update",
        Some(&location.diagnostics_json(version)),
    );

    if location.is_translocated {
        return Err(MACOS_APP_TRANSLOCATION_ERROR.to_string());
    }
    if location.is_read_only_volume {
        return Err(MACOS_READ_ONLY_VOLUME_ERROR.to_string());
    }

    install_archive_into_bundle(&location.app_bundle_path, &location.parent_dir, bytes)
}

fn resolve_app_bundle_path(executable_path: &Path) -> Result<PathBuf, String> {
    if let Some(macos_dir) = executable_path.parent() {
        if macos_dir.file_name().and_then(|name| name.to_str()) == Some("MacOS") {
            if let Some(contents_dir) = macos_dir.parent() {
                if contents_dir.file_name().and_then(|name| name.to_str()) == Some("Contents") {
                    if let Some(bundle_dir) = contents_dir.parent() {
                        return Ok(bundle_dir.to_path_buf());
                    }
                }
            }
        }
    }

    for ancestor in executable_path.ancestors() {
        if ancestor
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
        {
            return Ok(ancestor.to_path_buf());
        }
    }

    Err(format!(
        "failed to determine macOS .app bundle path from executable: {}",
        sanitize_path_for_log(executable_path)
    ))
}

fn inspect_app_location(app_bundle_path: &Path) -> Result<MacosAppLocation, String> {
    let parent_dir = app_bundle_path
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| {
            format!(
                "failed to determine parent directory for app bundle: {}",
                sanitize_path_for_log(app_bundle_path)
            )
        })?;
    let temp_dir = std::env::temp_dir();

    let app_dev = std::fs::metadata(app_bundle_path).ok().map(|meta| meta.dev());
    let parent_dev = std::fs::metadata(&parent_dir).ok().map(|meta| meta.dev());
    let temp_dev = std::fs::metadata(&temp_dir).ok().map(|meta| meta.dev());
    let is_translocated = is_app_translocated_path(app_bundle_path);
    let statfs_info = query_statfs(app_bundle_path);

    Ok(MacosAppLocation {
        app_bundle_path: app_bundle_path.to_path_buf(),
        parent_dir,
        temp_dir,
        app_dev,
        parent_dev,
        temp_dev,
        is_translocated,
        is_read_only_volume: statfs_info
            .as_ref()
            .is_some_and(|info| info.is_read_only),
        mount_point: statfs_info.as_ref().and_then(|info| info.mount_point.clone()),
        fs_type: statfs_info.and_then(|info| info.fs_type),
    })
}

fn is_app_translocated_path(path: &Path) -> bool {
    path.to_string_lossy().contains(APP_TRANSLOCATION_SEGMENT)
}

fn query_statfs(path: &Path) -> Option<StatFsInfo> {
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return None;
    }

    let is_read_only = (stat.f_flags & (libc::MNT_RDONLY as u32)) != 0;
    let fs_type = unsafe { CStr::from_ptr(stat.f_fstypename.as_ptr()) }
        .to_str()
        .ok()
        .map(str::to_string);
    let mount_point = unsafe { CStr::from_ptr(stat.f_mntonname.as_ptr()) }
        .to_str()
        .ok()
        .map(str::to_string);

    Some(StatFsInfo {
        is_read_only,
        mount_point,
        fs_type,
    })
}

fn install_archive_into_bundle(
    app_bundle_path: &Path,
    parent_dir: &Path,
    bytes: &[u8],
) -> Result<(), String> {
    // Stage inside `parent_dir` first so every `rename` stays on the exact same
    // filesystem/mount/firmlink side as `app_bundle_path` and never hits EXDEV.
    match create_same_volume_staging_dirs(parent_dir) {
        Ok((extract_dir, backup_dir)) => {
            extract_app_bundle_archive(bytes, extract_dir.path())?;
            replace_bundle_same_volume(app_bundle_path, parent_dir, extract_dir, backup_dir)
        }
        Err(error) if is_permission_denied(&error) => {
            let extract_dir = tempfile::Builder::new()
                .prefix("snack-update-new-")
                .tempdir()
                .map_err(|err| format!("failed to create update extraction directory: {err}"))?;
            extract_app_bundle_archive(bytes, extract_dir.path())?;
            replace_bundle_with_admin_privileges(extract_dir.path(), app_bundle_path, parent_dir)
        }
        Err(error) if is_read_only_fs(&error) => Err(MACOS_READ_ONLY_VOLUME_ERROR.to_string()),
        Err(error) => Err(format!(
            "failed to prepare update directory beside app bundle: {error}"
        )),
    }
}

fn create_same_volume_staging_dirs(
    parent_dir: &Path,
) -> std::io::Result<(tempfile::TempDir, tempfile::TempDir)> {
    let extract_dir = tempfile::Builder::new()
        .prefix(".snack-update-new-")
        .tempdir_in(parent_dir)?;
    let backup_dir = tempfile::Builder::new()
        .prefix(".snack-update-backup-")
        .tempdir_in(parent_dir)?;
    Ok((extract_dir, backup_dir))
}

fn replace_bundle_same_volume(
    app_bundle_path: &Path,
    parent_dir: &Path,
    extract_dir: tempfile::TempDir,
    backup_dir: tempfile::TempDir,
) -> Result<(), String> {
    let backup_app_path = backup_dir.path().join("previous_app");

    if let Err(error) = std::fs::rename(app_bundle_path, &backup_app_path) {
        if is_permission_denied(&error) {
            drop(backup_dir);
            return replace_bundle_with_admin_privileges(
                extract_dir.path(),
                app_bundle_path,
                parent_dir,
            );
        }
        if is_read_only_fs(&error) {
            return Err(MACOS_READ_ONLY_VOLUME_ERROR.to_string());
        }
        return Err(format!("failed to back up current app bundle: {error}"));
    }

    if let Err(replace_error) = std::fs::rename(extract_dir.path(), app_bundle_path) {
        let rollback_result = std::fs::rename(&backup_app_path, app_bundle_path);
        return match rollback_result {
            Ok(()) => Err(format!(
                "failed to move updated app bundle into place (restored previous version): {replace_error}"
            )),
            Err(rollback_error) => Err(format!(
                "failed to move updated app bundle into place ({replace_error}) and failed to restore backup ({rollback_error})"
            )),
        };
    }

    // `extract_dir` has been atomically renamed to `app_bundle_path`; disarm its TempDir cleanup.
    let _ = extract_dir.keep();
    let _ = backup_dir.close();
    let _ = crate::process::command("/usr/bin/touch")
        .arg(app_bundle_path)
        .status();
    Ok(())
}

fn replace_bundle_with_admin_privileges(
    extracted_dir: &Path,
    app_bundle_path: &Path,
    parent_dir: &Path,
) -> Result<(), String> {
    let shell_script = build_privileged_replace_shell_script(extracted_dir, app_bundle_path, parent_dir);
    let apple_script = format!(
        "do shell script \"{}\" with administrator privileges",
        escape_applescript_string(&shell_script)
    );

    let output = crate::process::command("/usr/bin/osascript")
        .arg("-e")
        .arg(&apple_script)
        .output()
        .map_err(|error| format!("failed to launch administrator authorization prompt: {error}"))?;

    if output.status.success() {
        return Ok(());
    }

    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if stderr.contains("User canceled") || stderr.contains("(-128)") {
        return Err(MACOS_AUTH_CANCELED_ERROR.to_string());
    }

    if stderr.is_empty() {
        Err("failed to replace app bundle with administrator privileges".to_string())
    } else {
        Err(format!(
            "failed to replace app bundle with administrator privileges: {stderr}"
        ))
    }
}

fn build_privileged_replace_shell_script(
    extracted_dir: &Path,
    app_bundle_path: &Path,
    parent_dir: &Path,
) -> String {
    let src = shell_single_quote(&extracted_dir.to_string_lossy());
    let target = shell_single_quote(&app_bundle_path.to_string_lossy());
    let parent = shell_single_quote(&parent_dir.to_string_lossy());

    // Copy across volumes with `ditto` into a hidden staging directory inside `parent`,
    // then swap atomically on the target volume with automatic rollback on failure.
    format!(
        "set -eu; \
TARGET={target}; \
SRC={src}; \
PARENT={parent}; \
STAGE=$(/usr/bin/mktemp -d \"$PARENT/.snack-update-stage.XXXXXX\"); \
BACKUP=$(/usr/bin/mktemp -d \"$PARENT/.snack-update-backup.XXXXXX\"); \
cleanup() {{ /bin/rm -rf \"$STAGE\" \"$BACKUP\" 2>/dev/null || true; }}; \
trap cleanup EXIT; \
/usr/bin/ditto \"$SRC\" \"$STAGE/new_app\"; \
/bin/chmod 755 \"$STAGE/new_app\"; \
/bin/mv \"$TARGET\" \"$BACKUP/old_app\"; \
if ! /bin/mv \"$STAGE/new_app\" \"$TARGET\"; then \
  /bin/mv \"$BACKUP/old_app\" \"$TARGET\" 2>/dev/null || true; \
  exit 1; \
fi; \
/usr/bin/touch \"$TARGET\" 2>/dev/null || true"
    )
}

fn extract_app_bundle_archive(bytes: &[u8], dest_dir: &Path) -> Result<(), String> {
    let decoder = GzDecoder::new(Cursor::new(bytes));
    let mut archive = tar::Archive::new(decoder);
    let mut root_mode: Option<u32> = None;

    let entries = archive
        .entries()
        .map_err(|error| format!("failed to read macOS update archive: {error}"))?;

    for entry_result in entries {
        let mut entry =
            entry_result.map_err(|error| format!("failed to read update archive entry: {error}"))?;
        let entry_path = entry
            .path()
            .map_err(|error| format!("invalid path in update archive: {error}"))?
            .into_owned();

        let Some(relative_path) = strip_bundle_root(&entry_path)? else {
            if let Ok(mode) = entry.header().mode() {
                root_mode = Some(mode & 0o777);
            }
            continue;
        };

        let extraction_path = dest_dir.join(&relative_path);
        if let Some(parent) = extraction_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("failed to create update extraction parent dir: {error}"))?;
        }

        if entry.header().entry_type().is_dir() {
            std::fs::create_dir_all(&extraction_path)
                .map_err(|error| format!("failed to create extracted directory: {error}"))?;
            if let Ok(mode) = entry.header().mode() {
                let perms = std::fs::Permissions::from_mode(mode & 0o777);
                let _ = std::fs::set_permissions(&extraction_path, perms);
            }
        } else if entry.header().entry_type().is_hard_link() {
            let link_name = entry
                .link_name()
                .map_err(|error| format!("invalid hard link in update archive: {error}"))?
                .ok_or_else(|| "missing target for hard link in update archive".to_string())?;
            let link_relative = strip_bundle_root(&link_name)?.ok_or_else(|| {
                "hard link target cannot point to bundle root in update archive".to_string()
            })?;
            let link_target = dest_dir.join(link_relative);
            std::fs::hard_link(&link_target, &extraction_path)
                .map_err(|error| format!("failed to extract hard link entry: {error}"))?;
        } else {
            entry
                .unpack(&extraction_path)
                .map_err(|error| format!("failed to extract update archive entry: {error}"))?;
        }
    }

    let final_mode = root_mode
        .map(|mode| mode | 0o700)
        .unwrap_or(DEFAULT_BUNDLE_DIR_MODE);
    std::fs::set_permissions(dest_dir, std::fs::Permissions::from_mode(final_mode))
        .map_err(|error| format!("failed to set extracted app bundle permissions: {error}"))?;

    let info_plist = dest_dir.join("Contents").join("Info.plist");
    if !info_plist.is_file() {
        return Err("extracted macOS update archive is missing Contents/Info.plist".to_string());
    }

    Ok(())
}

fn strip_bundle_root(entry_path: &Path) -> Result<Option<PathBuf>, String> {
    let mut components = entry_path.components().peekable();
    while matches!(components.peek(), Some(Component::CurDir)) {
        components.next();
    }

    match components.next() {
        Some(Component::Normal(_)) => {}
        None => return Ok(None),
        Some(_) => {
            return Err(format!(
                "unsafe path in macOS update archive: {}",
                entry_path.display()
            ));
        }
    }

    let mut relative = PathBuf::new();
    for component in components {
        match component {
            Component::Normal(part) => relative.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "unsafe path in macOS update archive: {}",
                    entry_path.display()
                ));
            }
        }
    }

    if relative.as_os_str().is_empty() {
        Ok(None)
    } else {
        Ok(Some(relative))
    }
}

fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn escape_applescript_string(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\r', " ")
        .replace('\n', " ")
}

fn is_permission_denied(error: &std::io::Error) -> bool {
    error.kind() == ErrorKind::PermissionDenied
        || matches!(error.raw_os_error(), Some(libc::EACCES | libc::EPERM))
}

fn is_read_only_fs(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(libc::EROFS)
}

fn sanitize_path_for_log(path: &Path) -> String {
    sanitize_str_for_log(&path.to_string_lossy())
}

fn sanitize_str_for_log(value: &str) -> String {
    if let Some(rest) = value.strip_prefix("/Users/") {
        if let Some(slash_index) = rest.find('/') {
            return format!("/Users/[USER]{}", &rest[slash_index..]);
        }
        return "/Users/[USER]".to_string();
    }
    value.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write as _;

    fn build_sample_app_archive(version: &str) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        {
            let mut builder = tar::Builder::new(&mut encoder);

            let mut root_header = tar::Header::new_gnu();
            root_header.set_entry_type(tar::EntryType::Directory);
            root_header.set_size(0);
            root_header.set_mode(0o755);
            root_header.set_cksum();
            builder.append_data(&mut root_header, "Snack.app", std::io::empty()).unwrap();

            let plist = format!("<plist><string>{version}</string></plist>");
            let mut plist_header = tar::Header::new_gnu();
            plist_header.set_size(plist.len() as u64);
            plist_header.set_mode(0o644);
            plist_header.set_cksum();
            builder
                .append_data(
                    &mut plist_header,
                    "Snack.app/Contents/Info.plist",
                    plist.as_bytes(),
                )
                .unwrap();

            let binary = format!("#!/bin/sh\necho {version}\n");
            let mut bin_header = tar::Header::new_gnu();
            bin_header.set_size(binary.len() as u64);
            bin_header.set_mode(0o755);
            bin_header.set_cksum();
            builder
                .append_data(
                    &mut bin_header,
                    "Snack.app/Contents/MacOS/Snack",
                    binary.as_bytes(),
                )
                .unwrap();

            let mut link_header = tar::Header::new_gnu();
            link_header.set_entry_type(tar::EntryType::Symlink);
            link_header.set_size(0);
            link_header.set_mode(0o777);
            builder
                .append_link(
                    &mut link_header,
                    "Snack.app/Contents/MacOS/SnackLink",
                    "Snack",
                )
                .unwrap();

            builder.finish().unwrap();
        }
        encoder.finish().unwrap()
    }

    #[test]
    fn resolves_standard_and_translocated_bundle_paths() {
        let normal = Path::new("/Applications/Snack.app/Contents/MacOS/Snack");
        assert_eq!(
            resolve_app_bundle_path(normal).unwrap(),
            PathBuf::from("/Applications/Snack.app")
        );

        let external = Path::new("/Volumes/WorkDisk/Apps/Snack.app/Contents/MacOS/Snack");
        assert_eq!(
            resolve_app_bundle_path(external).unwrap(),
            PathBuf::from("/Volumes/WorkDisk/Apps/Snack.app")
        );

        let translocated = Path::new(
            "/private/var/folders/ab/cd/T/AppTranslocation/1234-5678/d/Snack.app/Contents/MacOS/Snack",
        );
        let resolved = resolve_app_bundle_path(translocated).unwrap();
        assert!(is_app_translocated_path(&resolved));
    }

    #[test]
    fn strip_bundle_root_handles_curdir_and_rejects_traversal() {
        assert_eq!(
            strip_bundle_root(Path::new("Snack.app")).unwrap(),
            None
        );
        assert_eq!(
            strip_bundle_root(Path::new("./Snack.app/Contents/Info.plist")).unwrap(),
            Some(PathBuf::from("Contents/Info.plist"))
        );
        assert!(strip_bundle_root(Path::new("Snack.app/Contents/../../etc/passwd")).is_err());
        assert!(strip_bundle_root(Path::new("/etc/passwd")).is_err());
    }

    #[test]
    fn installs_archive_into_bundle_same_volume_preserving_mode_and_symlinks() {
        let workspace = tempfile::tempdir().unwrap();
        let app_dir = workspace.path().join("Snack.app");
        std::fs::create_dir_all(app_dir.join("Contents/MacOS")).unwrap();
        std::fs::write(app_dir.join("Contents/Info.plist"), "old-1.6.1").unwrap();
        std::fs::write(app_dir.join("Contents/old-only.txt"), "stale").unwrap();

        let archive = build_sample_app_archive("1.6.2");
        install_archive_into_bundle(&app_dir, workspace.path(), &archive).unwrap();

        let plist = std::fs::read_to_string(app_dir.join("Contents/Info.plist")).unwrap();
        assert!(plist.contains("1.6.2"));
        assert!(!app_dir.join("Contents/old-only.txt").exists());

        let app_mode = std::fs::metadata(&app_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(app_mode, 0o755);

        let bin_mode = std::fs::metadata(app_dir.join("Contents/MacOS/Snack"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(bin_mode, 0o755);

        let link_target =
            std::fs::read_link(app_dir.join("Contents/MacOS/SnackLink")).unwrap();
        assert_eq!(link_target, PathBuf::from("Snack"));

        // Temporary staging and backup dirs should be cleaned up.
        let remaining: Vec<_> = std::fs::read_dir(workspace.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(remaining, vec!["Snack.app".to_string()]);
    }

    #[test]
    fn rejects_archive_missing_info_plist_without_modifying_existing_app() {
        let workspace = tempfile::tempdir().unwrap();
        let app_dir = workspace.path().join("Snack.app");
        std::fs::create_dir_all(app_dir.join("Contents")).unwrap();
        std::fs::write(app_dir.join("Contents/Info.plist"), "keep-1.6.1").unwrap();

        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        {
            let mut builder = tar::Builder::new(&mut encoder);
            let mut header = tar::Header::new_gnu();
            header.set_size(4);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "Snack.app/Contents/README.txt", &b"test"[..])
                .unwrap();
            builder.finish().unwrap();
        }
        let invalid_archive = encoder.finish().unwrap();

        let err = install_archive_into_bundle(&app_dir, workspace.path(), &invalid_archive)
            .unwrap_err();
        assert!(err.contains("Contents/Info.plist"));
        assert_eq!(
            std::fs::read_to_string(app_dir.join("Contents/Info.plist")).unwrap(),
            "keep-1.6.1"
        );
    }

    #[test]
    fn escapes_paths_with_spaces_and_quotes_in_privileged_script() {
        let script = build_privileged_replace_shell_script(
            Path::new("/tmp/extract dir/it's new"),
            Path::new("/Volumes/My \"Disk\"/Alice's Apps/Snack.app"),
            Path::new("/Volumes/My \"Disk\"/Alice's Apps"),
        );
        assert!(script.contains("'\\''"));
        assert!(script.contains("/usr/bin/ditto"));
        assert!(script.contains("/bin/mv \"$BACKUP/old_app\" \"$TARGET\""));

        let escaped = escape_applescript_string(&script);
        assert!(escaped.contains("\\\""));
        assert!(!escaped.contains('\n'));
    }

    #[test]
    fn sanitizes_user_home_paths_for_logging() {
        assert_eq!(
            sanitize_path_for_log(Path::new("/Users/alice/Downloads/Snack.app")),
            "/Users/[USER]/Downloads/Snack.app"
        );
        assert_eq!(
            sanitize_path_for_log(Path::new("/Applications/Snack.app")),
            "/Applications/Snack.app"
        );
        assert_eq!(
            sanitize_path_for_log(Path::new("/Volumes/Snack/Snack.app")),
            "/Volumes/Snack/Snack.app"
        );
    }

    #[test]
    fn rejects_invalid_gzip_bytes_cleanly() {
        let workspace = tempfile::tempdir().unwrap();
        let app_dir = workspace.path().join("Snack.app");
        std::fs::create_dir_all(&app_dir).unwrap();
        let mut bad = Vec::new();
        bad.write_all(b"not a gzip").unwrap();
        assert!(install_archive_into_bundle(&app_dir, workspace.path(), &bad).is_err());
    }
}
