use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use futures_util::StreamExt;
use reqwest::header::{COOKIE, LOCATION};
use serde::{Deserialize, Serialize};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Manager, WebviewWindow};
use tokio::io::AsyncWriteExt;

use crate::download::{
    ensure_supported_file_endpoint, read_auth_token_cookie, resolve_snack_file_url,
    sanitize_filename,
};
use crate::i18n::Locale;

pub(crate) const MEDIA_PREVIEW_SCHEME: &str = "snack-media-preview";
pub(crate) const MEDIA_PREVIEW_WINDOW_LABEL: &str = "media_preview";

const MAX_IMAGE_BYTES: u64 = 100 * 1024 * 1024;
const MAX_VIDEO_BYTES: u64 = 2048 * 1024 * 1024;
const MAX_DATA_URL_IMAGE_BYTES: usize = 50 * 1024 * 1024;
const MAX_MEDIA_CHUNK_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum MediaKind {
    Image,
    Video,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct MediaPreviewRequest {
    url: String,
    filename: String,
    kind: MediaKind,
    mime_type: Option<String>,
    #[serde(default)]
    original_url: Option<String>,
    #[serde(default)]
    preview_url: Option<String>,
    #[serde(default)]
    original_state: Option<String>,
    #[serde(default)]
    local_path: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct MediaPreviewResult {
    status: &'static str,
    #[serde(rename = "previewId")]
    preview_id: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MediaPreviewLabels {
    open_external: &'static str,
    download: &'static str,
    dock: &'static str,
    zoom_in: &'static str,
    zoom_out: &'static str,
    zoom_reset: &'static str,
}

#[derive(Clone)]
struct ActiveMediaItem {
    path: PathBuf,
    filename: String,
    mime: String,
    is_video: bool,
    version: u64,
    opened_externally: bool,
    source_label: String,
}

#[derive(Default)]
pub(crate) struct MediaPreviewState {
    active: Mutex<Option<ActiveMediaItem>>,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    next_version: Mutex<u64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MediaPreviewWindowState {
    media_url: Option<String>,
    is_video: bool,
    labels: MediaPreviewLabels,
}

pub(crate) fn initialize(app: &AppHandle) {
    app.manage(MediaPreviewState::default());
}

fn labels_for_locale(locale: Locale) -> MediaPreviewLabels {
    match locale {
        Locale::Zh => MediaPreviewLabels {
            open_external: "使用系统应用打开",
            download: "下载",
            dock: "停靠到右侧",
            zoom_in: "放大",
            zoom_out: "缩小",
            zoom_reset: "重置缩放",
        },
        Locale::En => MediaPreviewLabels {
            open_external: "Open with System App",
            download: "Download",
            dock: "Dock to right sidebar",
            zoom_in: "Zoom In",
            zoom_out: "Zoom Out",
            zoom_reset: "Reset Zoom",
        },
    }
}

/// Authenticate using the main WebView, download/decode media to a private cache directory,
/// and show it in a pure native preview window (macOS AppKit/AVKit; Windows lightweight shell).
pub(crate) async fn preview(
    app: AppHandle,
    window: WebviewWindow,
    request: MediaPreviewRequest,
) -> Result<MediaPreviewResult, String> {
    let current_url = window.url().map_err(|_| "PREVIEW_WINDOW_UNAVAILABLE")?;
    let folder = create_preview_folder(&app)?;
    let is_video = request.kind == MediaKind::Video;
    let sanitized_name = sanitize_filename(&request.filename).unwrap_or_else(|_| {
        if is_video {
            "video.mp4".to_string()
        } else {
            "image.png".to_string()
        }
    });

    let (primary_url, fallback_url) = resolve_preferred_preview_url(&request);

    let (file, mime, session_token) = if let Some(local_source) = resolve_safe_local_path(request.local_path.as_deref()) {
        let ext = infer_extension(&sanitized_name, request.mime_type.as_deref(), is_video);
        let mime = infer_mime(ext, request.mime_type.as_deref(), is_video);
        let file = build_preview_file_path(&folder, &sanitized_name, ext);
        if let Err(err) = tokio::fs::copy(&local_source, &file).await {
            let _ = tokio::fs::remove_dir_all(&folder).await;
            return Err(format!("LOCAL_PREVIEW_COPY_FAILED: {err}"));
        }
        (file, mime, None)
    } else if primary_url.starts_with("data:") {
        if is_video {
            let _ = tokio::fs::remove_dir_all(&folder).await;
            return Err("UNSUPPORTED_PREVIEW_TYPE".into());
        }
        let (ext, mime, bytes) = decode_data_image_url(primary_url)?;
        let file = build_preview_file_path(&folder, &sanitized_name, ext);
        if let Err(err) = write_bytes(&file, &bytes).await {
            let _ = tokio::fs::remove_dir_all(&folder).await;
            return Err(err);
        }
        (file, mime, None)
    } else {
        let url = resolve_snack_file_url(&current_url, primary_url)?;
        if url.origin() != current_url.origin() {
            let _ = tokio::fs::remove_dir_all(&folder).await;
            return Err("INVALID_PREVIEW_ORIGIN".into());
        }
        ensure_supported_file_endpoint(&url)?;
        let token = read_auth_token_cookie(&window, url.clone())?;
        let ext = infer_extension(&sanitized_name, request.mime_type.as_deref(), is_video);
        let mime = infer_mime(ext, request.mime_type.as_deref(), is_video);
        let file = build_preview_file_path(&folder, &sanitized_name, ext);
        let limit = if is_video {
            MAX_VIDEO_BYTES
        } else {
            MAX_IMAGE_BYTES
        };
        if let Err(error) = download(&file, url, &token, limit).await {
            // Smooth fallback to preview URL if original download fails
            let mut recovered = false;
            if let Some(fb) = fallback_url {
                if let Ok(fb_url) = resolve_snack_file_url(&current_url, fb) {
                    if fb_url.origin() == current_url.origin()
                        && ensure_supported_file_endpoint(&fb_url).is_ok()
                        && download(&file, fb_url, &token, limit).await.is_ok()
                    {
                        recovered = true;
                    }
                }
            }
            if !recovered {
                let _ = tokio::fs::remove_dir_all(&folder).await;
                return Err(error);
            }
        }
        let same_session = window.url().ok().is_some_and(|u| {
            u.origin() == current_url.origin()
                && read_auth_token_cookie(&window, u).ok().as_deref() == Some(token.as_str())
        });
        if !same_session {
            let _ = tokio::fs::remove_dir_all(&folder).await;
            return Err("PREVIEW_SESSION_CHANGED".into());
        }
        (file, mime, Some(token))
    };

    let labels = labels_for_locale(crate::i18n::snapshot(&app).locale);
    let opened = open_native_viewer(
        app.clone(),
        window.clone(),
        file.clone(),
        sanitized_name,
        mime,
        is_video,
        labels,
    )
    .await;

    if let Err(error) = opened {
        let _ = tokio::fs::remove_dir_all(&folder).await;
        return Err(error);
    }

    if let Some(token) = session_token {
        watch_session(app, window, token, file);
    }
    Ok(MediaPreviewResult {
        status: "opened",
        preview_id: folder
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
    })
}

pub(crate) fn close_all(app: &AppHandle) {
    #[cfg(target_os = "macos")]
    {
        extern "C" {
            fn snack_close_media_preview(file_path: *const std::ffi::c_char);
        }
        let _ = app.run_on_main_thread(|| unsafe {
            snack_close_media_preview(std::ptr::null());
        });
    }
    #[cfg(not(target_os = "macos"))]
    {
        if let Some(win) = app.get_webview_window(MEDIA_PREVIEW_WINDOW_LABEL) {
            let _ = win.destroy();
        }
        cleanup_active_state(app, None);
    }
}

fn watch_session(app: AppHandle, window: WebviewWindow, token: String, file: PathBuf) {
    let original_origin = window.url().ok().map(|url| url.origin());
    tauri::async_runtime::spawn(async move {
        while file.exists() {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let current = window.url().ok();
            let authenticated = current.as_ref().is_some_and(|url| {
                Some(url.origin()) == original_origin
                    && read_auth_token_cookie(&window, url.clone()).ok().as_deref()
                        == Some(token.as_str())
            });
            if authenticated {
                continue;
            }
            close_matching(&app, &file);
            if let Some(folder) = file.parent() {
                let _ = tokio::fs::remove_dir_all(folder).await;
            }
            break;
        }
    });
}

#[cfg(target_os = "macos")]
fn close_matching(app: &AppHandle, path: &Path) {
    use std::ffi::CString;
    extern "C" {
        fn snack_close_media_preview(file_path: *const std::ffi::c_char);
    }
    if let Ok(c_path) = CString::new(path.to_string_lossy().as_bytes()) {
        let _ = app.run_on_main_thread(move || unsafe {
            snack_close_media_preview(c_path.as_ptr());
        });
    }
}

#[cfg(not(target_os = "macos"))]
fn close_matching(app: &AppHandle, path: &Path) {
    let should_close = app
        .try_state::<MediaPreviewState>()
        .and_then(|state| state.active.lock().ok().and_then(|guard| guard.clone()))
        .is_some_and(|item| item.path == path);
    if should_close {
        if let Some(win) = app.get_webview_window(MEDIA_PREVIEW_WINDOW_LABEL) {
            let _ = win.destroy();
        }
        cleanup_active_state(app, Some(path));
    }
}

fn dock_to_source(source: &WebviewWindow, file: &Path) -> Result<(), String> {
    let id = file
        .parent()
        .and_then(Path::file_name)
        .and_then(|s| s.to_str())
        .ok_or("invalid preview id")?;
    let detail = serde_json::to_string(id).map_err(|_| "invalid preview id")?;
    source
        .eval(format!(
            "window.dispatchEvent(new CustomEvent('snackMediaPreviewDock', {{detail:{detail}}}))"
        ))
        .map_err(|_| "source unavailable")?;
    let _ = source.unminimize();
    let _ = source.set_focus();
    Ok(())
}

#[cfg(target_os = "macos")]
static MAC_DOCK_TARGET: Mutex<Option<(WebviewWindow, PathBuf)>> = Mutex::new(None);

#[cfg(target_os = "macos")]
extern "C" fn dock_mac_preview() -> bool {
    let target = MAC_DOCK_TARGET
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    target.is_some_and(|(window, file)| dock_to_source(&window, &file).is_ok())
}

#[cfg(target_os = "macos")]
async fn open_native_viewer(
    app: AppHandle,
    main_window: WebviewWindow,
    file: PathBuf,
    filename: String,
    _mime: String,
    is_video: bool,
    labels: MediaPreviewLabels,
) -> Result<(), String> {
    use std::ffi::CString;
    extern "C" {
        fn snack_open_media_preview(
            file_path: *const std::ffi::c_char,
            filename: *const std::ffi::c_char,
            state_path: *const std::ffi::c_char,
            is_video: bool,
            open_external_label: *const std::ffi::c_char,
            download_label: *const std::ffi::c_char,
            zoom_in_label: *const std::ffi::c_char,
            zoom_out_label: *const std::ffi::c_char,
            zoom_reset_label: *const std::ffi::c_char,
            dock_label: *const std::ffi::c_char,
            dock: extern "C" fn() -> bool,
        ) -> bool;
    }

    let state_path = crate::window_state::media_preview_state_path(&app);
    let c_file =
        CString::new(file.to_string_lossy().as_bytes()).map_err(|_| "PREVIEW_PATH_INVALID")?;
    let c_name = CString::new(filename.as_bytes()).map_err(|_| "PREVIEW_PATH_INVALID")?;
    let c_state = CString::new(state_path.to_string_lossy().as_bytes())
        .map_err(|_| "PREVIEW_PATH_INVALID")?;
    let c_open = CString::new(labels.open_external).map_err(|_| "PREVIEW_PATH_INVALID")?;
    let c_dock = CString::new(labels.dock).map_err(|_| "invalid label")?;
    let c_download = CString::new(labels.download).map_err(|_| "PREVIEW_PATH_INVALID")?;
    let c_zoom_in = CString::new(labels.zoom_in).map_err(|_| "PREVIEW_PATH_INVALID")?;
    let c_zoom_out = CString::new(labels.zoom_out).map_err(|_| "PREVIEW_PATH_INVALID")?;
    let c_zoom_reset = CString::new(labels.zoom_reset).map_err(|_| "PREVIEW_PATH_INVALID")?;

    let (sender, receiver) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || {
        let ok = unsafe {
            snack_open_media_preview(
                c_file.as_ptr(),
                c_name.as_ptr(),
                c_state.as_ptr(),
                is_video,
                c_open.as_ptr(),
                c_download.as_ptr(),
                c_zoom_in.as_ptr(),
                c_zoom_out.as_ptr(),
                c_zoom_reset.as_ptr(),
                c_dock.as_ptr(),
                dock_mac_preview,
            )
        };
        if ok {
            *MAC_DOCK_TARGET.lock().unwrap_or_else(|e| e.into_inner()) = Some((main_window, file));
        }
        let _ = sender.send(ok);
    })
    .map_err(|_| "PREVIEW_WINDOW_UNAVAILABLE")?;

    if receiver.await.unwrap_or(false) {
        Ok(())
    } else {
        Err("PREVIEW_UNAVAILABLE".into())
    }
}

#[cfg(not(target_os = "macos"))]
async fn open_native_viewer(
    app: AppHandle,
    main_window: WebviewWindow,
    file: PathBuf,
    filename: String,
    mime: String,
    is_video: bool,
    _labels: MediaPreviewLabels,
) -> Result<(), String> {
    let previous = {
        let state = app.state::<MediaPreviewState>();
        let version = {
            let mut next = state.next_version.lock().unwrap_or_else(|e| e.into_inner());
            *next = next.saturating_add(1);
            *next
        };
        let mut active = state.active.lock().unwrap_or_else(|e| e.into_inner());
        active.replace(ActiveMediaItem {
            path: file,
            filename,
            mime,
            is_video,
            version,
            opened_externally: false,
            source_label: main_window.label().to_owned(),
        })
    };

    if let Some(prev) = previous {
        if !prev.opened_externally {
            if let Some(folder) = prev.path.parent() {
                let _ = tokio::fs::remove_dir_all(folder).await;
            }
        }
    }

    if let Some(existing) = app.get_webview_window(MEDIA_PREVIEW_WINDOW_LABEL) {
        let _ =
            existing.eval("window.__SNACK_MEDIA_REFRESH__ && window.__SNACK_MEDIA_REFRESH__();");
        let _ = existing.show();
        let _ = existing.set_focus();
        return Ok(());
    }

    let geometry = crate::window_state::image_preview_geometry(&app, &main_window);
    let size = geometry.map_or(tauri::LogicalSize::new(960., 720.), |g| g.size);
    let url = tauri::Url::parse(&format!("{MEDIA_PREVIEW_SCHEME}://localhost/index.html"))
        .map_err(|_| "PREVIEW_URL_INVALID")?;

    let window = tauri::WebviewWindowBuilder::new(
        &app,
        MEDIA_PREVIEW_WINDOW_LABEL,
        tauri::WebviewUrl::CustomProtocol(url),
    )
    .title("")
    .inner_size(size.width, size.height)
    .min_inner_size(360., 260.)
    .center()
    .visible(false)
    .on_new_window(|_, _| tauri::webview::NewWindowResponse::Deny)
    .build()
    .map_err(|_| "PREVIEW_WINDOW_UNAVAILABLE")?;

    if let Some(geometry) = geometry {
        geometry.apply_position(&window);
    }
    crate::window_state::track_image_preview(&app, &window);

    let cleanup_app = app.clone();
    window.on_window_event(move |event| {
        if matches!(event, tauri::WindowEvent::Destroyed) {
            cleanup_active_state(&cleanup_app, None);
        }
    });

    let _ = window.show();
    let _ = window.set_focus();
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn cleanup_active_state(app: &AppHandle, only_path: Option<&Path>) {
    let Some(state) = app.try_state::<MediaPreviewState>() else {
        return;
    };
    let removed = {
        let mut active = state.active.lock().unwrap_or_else(|e| e.into_inner());
        let matches = match (active.as_ref(), only_path) {
            (Some(item), Some(path)) => item.path == path,
            (Some(_), None) => true,
            (None, _) => false,
        };
        if matches {
            active.take()
        } else {
            None
        }
    };
    if let Some(item) = removed {
        if !item.opened_externally {
            if let Some(folder) = item.path.parent() {
                let _ = std::fs::remove_dir_all(folder);
            }
        }
    }
}

pub(crate) fn handle_protocol_request(
    app: &AppHandle,
    webview_label: &str,
    request: tauri::http::Request<Vec<u8>>,
) -> tauri::http::Response<Vec<u8>> {
    if webview_label != MEDIA_PREVIEW_WINDOW_LABEL {
        return text_response(403, "forbidden");
    }
    let path = request.uri().path();
    if path == "/" || path == "/index.html" {
        return tauri::http::Response::builder()
            .status(200)
            .header("Content-Type", "text/html; charset=utf-8")
            .header("Cache-Control", "no-store")
            .body(include_bytes!("media_preview.html").to_vec())
            .unwrap_or_else(|_| text_response(500, "error"));
    }
    if path == "/media" {
        let item = app
            .try_state::<MediaPreviewState>()
            .and_then(|state| state.active.lock().ok().and_then(|guard| guard.clone()));
        return serve_media_request(item.as_ref(), &request);
    }
    text_response(404, "not found")
}

fn parse_media_version(query: Option<&str>) -> Option<u64> {
    let mut version = None;
    for pair in query?.split('&') {
        if let Some((key, value)) = pair.split_once('=') {
            if key == "v" {
                if version.is_some() {
                    return None;
                }
                version = Some(value.parse::<u64>().ok()?);
            }
        }
    }
    version
}

fn serve_media_request(
    active: Option<&ActiveMediaItem>,
    request: &tauri::http::Request<Vec<u8>>,
) -> tauri::http::Response<Vec<u8>> {
    let Some(item) = active else {
        return text_response(404, "not found");
    };
    let Some(requested_version) = parse_media_version(request.uri().query()) else {
        return text_response(404, "not found");
    };
    if requested_version != item.version {
        return text_response(404, "not found");
    }
    let range_header = match request.headers().get("range") {
        Some(value) => match value.to_str() {
            Ok(raw) => Some(Ok(raw)),
            Err(_) => Some(Err(())),
        },
        None => None,
    };
    serve_media_file(
        &item.path,
        &item.mime,
        item.is_video,
        request.method(),
        range_header,
    )
}

#[derive(Debug, PartialEq, Eq)]
enum ParsedRange {
    Satisfiable(u64, u64),
    Unsatisfiable,
}

fn serve_media_file(
    path: &Path,
    mime: &str,
    is_video: bool,
    method: &tauri::http::Method,
    range_header: Option<Result<&str, ()>>,
) -> tauri::http::Response<Vec<u8>> {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return text_response(404, "not found"),
    };
    let Ok(metadata) = file.metadata() else {
        return text_response(404, "not found");
    };
    let total = metadata.len();

    if method == tauri::http::Method::HEAD {
        return tauri::http::Response::builder()
            .status(200)
            .header("Content-Type", mime)
            .header("Accept-Ranges", "bytes")
            .header("Content-Length", total.to_string())
            .header("Cache-Control", "no-store")
            .body(Vec::new())
            .unwrap_or_else(|_| text_response(500, "error"));
    }

    if let Some(raw_range) = range_header {
        let Ok(raw_range) = raw_range else {
            return range_not_satisfiable(total);
        };
        let ParsedRange::Satisfiable(start, end) =
            parse_byte_range(raw_range, total, MAX_MEDIA_CHUNK_BYTES)
        else {
            return range_not_satisfiable(total);
        };
        return partial_media_response(&mut file, mime, total, start, end);
    }

    if total == 0 {
        return tauri::http::Response::builder()
            .status(200)
            .header("Content-Type", mime)
            .header("Accept-Ranges", "bytes")
            .header("Content-Length", "0")
            .header("Cache-Control", "no-store")
            .body(Vec::new())
            .unwrap_or_else(|_| text_response(500, "error"));
    }

    // Never buffer large videos (or unexpectedly oversized files) into memory at once.
    let full_response_limit = if is_video {
        MAX_MEDIA_CHUNK_BYTES
    } else {
        MAX_IMAGE_BYTES
    };
    if total > full_response_limit {
        let end = (total - 1).min(MAX_MEDIA_CHUNK_BYTES - 1);
        return partial_media_response(&mut file, mime, total, 0, end);
    }

    let Ok(len) = usize::try_from(total) else {
        let end = (total - 1).min(MAX_MEDIA_CHUNK_BYTES - 1);
        return partial_media_response(&mut file, mime, total, 0, end);
    };
    let Ok(bytes) = read_file_range(&mut file, 0, len) else {
        return text_response(500, "error");
    };
    tauri::http::Response::builder()
        .status(200)
        .header("Content-Type", mime)
        .header("Accept-Ranges", "bytes")
        .header("Content-Length", bytes.len().to_string())
        .header("Cache-Control", "no-store")
        .body(bytes)
        .unwrap_or_else(|_| text_response(500, "error"))
}

fn partial_media_response(
    file: &mut std::fs::File,
    mime: &str,
    total: u64,
    start: u64,
    end: u64,
) -> tauri::http::Response<Vec<u8>> {
    let Ok(requested_len) = usize::try_from(end - start + 1) else {
        return text_response(500, "error");
    };
    let Ok(slice) = read_file_range(file, start, requested_len) else {
        return text_response(500, "error");
    };
    if slice.is_empty() {
        return range_not_satisfiable(total);
    }
    let actual_end = start + slice.len() as u64 - 1;
    tauri::http::Response::builder()
        .status(206)
        .header("Content-Type", mime)
        .header("Accept-Ranges", "bytes")
        .header("Content-Range", format!("bytes {start}-{actual_end}/{total}"))
        .header("Content-Length", slice.len().to_string())
        .header("Cache-Control", "no-store")
        .body(slice)
        .unwrap_or_else(|_| text_response(500, "error"))
}

fn read_file_range(file: &mut std::fs::File, start: u64, len: usize) -> std::io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::with_capacity(len);
    file.take(len as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

fn range_not_satisfiable(total: u64) -> tauri::http::Response<Vec<u8>> {
    tauri::http::Response::builder()
        .status(416)
        .header("Content-Range", format!("bytes */{total}"))
        .header("Accept-Ranges", "bytes")
        .header("Cache-Control", "no-store")
        .body(Vec::new())
        .unwrap_or_else(|_| text_response(500, "error"))
}

fn parse_byte_range(header: &str, total: u64, max_chunk_bytes: u64) -> ParsedRange {
    if total == 0 || max_chunk_bytes == 0 {
        return ParsedRange::Unsatisfiable;
    }
    let Some(spec) = header.trim().strip_prefix("bytes=") else {
        return ParsedRange::Unsatisfiable;
    };
    let Some(first_range) = spec.split(',').next() else {
        return ParsedRange::Unsatisfiable;
    };
    let Some((start_str, end_str)) = first_range.split_once('-') else {
        return ParsedRange::Unsatisfiable;
    };
    let start_str = start_str.trim();
    let end_str = end_str.trim();

    if start_str.is_empty() {
        let Ok(suffix) = end_str.parse::<u64>() else {
            return ParsedRange::Unsatisfiable;
        };
        if suffix == 0 {
            return ParsedRange::Unsatisfiable;
        }
        let start = total.saturating_sub(suffix);
        let end = (total - 1).min(start.saturating_add(max_chunk_bytes - 1));
        return ParsedRange::Satisfiable(start, end);
    }

    let Ok(start) = start_str.parse::<u64>() else {
        return ParsedRange::Unsatisfiable;
    };
    if start >= total {
        return ParsedRange::Unsatisfiable;
    }
    let requested_end = if end_str.is_empty() {
        total - 1
    } else {
        let Ok(parsed_end) = end_str.parse::<u64>() else {
            return ParsedRange::Unsatisfiable;
        };
        if parsed_end < start {
            return ParsedRange::Unsatisfiable;
        }
        parsed_end.min(total - 1)
    };
    let end = requested_end.min(start.saturating_add(max_chunk_bytes - 1));
    ParsedRange::Satisfiable(start, end)
}

fn text_response(status: u16, body: &str) -> tauri::http::Response<Vec<u8>> {
    tauri::http::Response::builder()
        .status(status)
        .header("Content-Type", "text/plain; charset=utf-8")
        .body(body.as_bytes().to_vec())
        .expect("valid plain text response")
}

fn media_url_for_version(version: u64) -> String {
    format!("/media?v={version}")
}

#[tauri::command]
pub(crate) fn media_preview_get_state(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<MediaPreviewWindowState, String> {
    if window.label() != MEDIA_PREVIEW_WINDOW_LABEL {
        return Err("unauthorized".into());
    }
    let labels = labels_for_locale(crate::i18n::snapshot(&app).locale);
    let item = app
        .try_state::<MediaPreviewState>()
        .and_then(|state| state.active.lock().ok().and_then(|guard| guard.clone()));
    Ok(match item {
        Some(item) => MediaPreviewWindowState {
            media_url: Some(media_url_for_version(item.version)),
            is_video: item.is_video,
            labels,
        },
        None => MediaPreviewWindowState {
            media_url: None,
            is_video: false,
            labels,
        },
    })
}

#[tauri::command]
pub(crate) async fn media_preview_download(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<(), String> {
    if window.label() != MEDIA_PREVIEW_WINDOW_LABEL {
        return Err("unauthorized".into());
    }
    let item = app
        .try_state::<MediaPreviewState>()
        .and_then(|state| state.active.lock().ok().and_then(|guard| guard.clone()))
        .ok_or("no active media")?;
    let target = rfd::AsyncFileDialog::new()
        .set_file_name(&item.filename)
        .save_file()
        .await;
    if let Some(handle) = target {
        tokio::fs::copy(&item.path, handle.path())
            .await
            .map_err(|_| "failed to save file")?;
    }
    Ok(())
}

#[tauri::command]
pub(crate) fn media_preview_open_external(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<(), String> {
    if window.label() != MEDIA_PREVIEW_WINDOW_LABEL {
        return Err("unauthorized".into());
    }
    let path = {
        let state = app.state::<MediaPreviewState>();
        let mut active = state.active.lock().unwrap_or_else(|e| e.into_inner());
        let item = active.as_mut().ok_or("no active media")?;
        item.opened_externally = true;
        item.path.clone()
    };
    crate::platform::open_path(&path)
}

#[tauri::command]
pub(crate) fn media_preview_close(window: WebviewWindow, dock: Option<bool>) -> Result<(), String> {
    if window.label() != MEDIA_PREVIEW_WINDOW_LABEL {
        return Err("unauthorized".into());
    }
    if dock == Some(true) {
        let state = window.state::<MediaPreviewState>();
        let item = state
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or("no active media")?;
        let source = window
            .get_webview_window(&item.source_label)
            .ok_or("source unavailable")?;
        dock_to_source(&source, &item.path)?;
    }
    window.close().map_err(|_| "failed to close preview".into())
}

fn decode_data_image_url(raw: &str) -> Result<(&'static str, String, Vec<u8>), String> {
    let rest = raw
        .strip_prefix("data:")
        .ok_or("INVALID_PREVIEW_DATA_URL")?;
    let (meta, payload) = rest.split_once(',').ok_or("INVALID_PREVIEW_DATA_URL")?;
    let mut parts = meta.split(';');
    let mime = parts.next().unwrap_or("").trim().to_ascii_lowercase();
    let is_base64 = parts.any(|p| p.eq_ignore_ascii_case("base64"));
    if !is_base64 {
        return Err("INVALID_PREVIEW_DATA_URL".into());
    }
    let ext = match mime.as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/heic" => "heic",
        "image/heif" => "heif",
        "image/bmp" => "bmp",
        _ => return Err("UNSUPPORTED_PREVIEW_TYPE".into()),
    };
    if payload.len() > MAX_DATA_URL_IMAGE_BYTES.saturating_mul(4) / 3 + 4 {
        return Err("PREVIEW_TOO_LARGE".into());
    }
    let bytes = BASE64_STANDARD
        .decode(payload)
        .map_err(|_| "INVALID_PREVIEW_DATA_URL")?;
    if bytes.is_empty() {
        return Err("PREVIEW_EMPTY_FILE".into());
    }
    if bytes.len() > MAX_DATA_URL_IMAGE_BYTES {
        return Err("PREVIEW_TOO_LARGE".into());
    }
    Ok((ext, mime, bytes))
}

fn infer_extension(filename: &str, mime_type: Option<&str>, is_video: bool) -> &'static str {
    let ext = Path::new(filename.trim())
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let mime = mime_type
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    if is_video {
        return match (ext.as_str(), mime.as_str()) {
            ("mov", _) | (_, "video/quicktime") => "mov",
            ("webm", _) | (_, "video/webm") => "webm",
            ("m4v", _) | (_, "video/x-m4v") => "m4v",
            _ => "mp4",
        };
    }

    match (ext.as_str(), mime.as_str()) {
        ("png", _) | (_, "image/png") => "png",
        ("jpg", _) | ("jpeg", _) | (_, "image/jpeg") => "jpg",
        ("gif", _) | (_, "image/gif") => "gif",
        ("webp", _) | (_, "image/webp") => "webp",
        ("heic", _) | (_, "image/heic") => "heic",
        ("heif", _) | (_, "image/heif") => "heif",
        ("bmp", _) | (_, "image/bmp") => "bmp",
        ("tiff", _) | ("tif", _) | (_, "image/tiff") => "tiff",
        ("avif", _) | (_, "image/avif") => "avif",
        _ => "png",
    }
}

fn infer_mime(ext: &str, mime_type: Option<&str>, is_video: bool) -> String {
    if let Some(raw) = mime_type {
        let base = raw.split(';').next().unwrap_or("").trim();
        if base.starts_with("image/") || base.starts_with("video/") {
            return base.to_ascii_lowercase();
        }
    }
    match ext {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" => "image/heic",
        "heif" => "image/heif",
        "bmp" => "image/bmp",
        "tiff" => "image/tiff",
        "avif" => "image/avif",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "m4v" => "video/x-m4v",
        _ if is_video => "video/mp4",
        _ => "image/png",
    }
    .to_string()
}

fn build_preview_file_path(folder: &Path, filename: &str, ext: &str) -> PathBuf {
    let stem: String = Path::new(filename)
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("media")
        .chars()
        .take(60)
        .collect();
    let stem = if stem.trim().is_empty() {
        "media".to_string()
    } else {
        stem
    };
    folder.join(format!("{stem}.{ext}"))
}

fn create_preview_folder(app: &AppHandle) -> Result<PathBuf, String> {
    let root = app
        .path()
        .app_cache_dir()
        .map_err(|_| "PREVIEW_CACHE_UNAVAILABLE")?
        .join("media-previews");
    std::fs::create_dir_all(&root).map_err(|_| "PREVIEW_CACHE_UNAVAILABLE")?;
    for entry in std::fs::read_dir(&root)
        .map_err(|_| "PREVIEW_CACHE_UNAVAILABLE")?
        .take(100)
        .flatten()
    {
        if entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > Duration::from_secs(86400))
        {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
    let id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "PREVIEW_CLOCK_ERROR")?
        .as_nanos();
    let folder = root.join(format!("{}-{id}", std::process::id()));
    std::fs::create_dir(&folder).map_err(|_| "PREVIEW_CACHE_UNAVAILABLE")?;
    Ok(folder)
}

/// Prefer `original_url` when `original_state == "ready"` (with `preview_url`/`url` as smooth fallback);
/// otherwise open `preview_url` (or `url`) immediately without blocking on background original upload.
fn resolve_preferred_preview_url(request: &MediaPreviewRequest) -> (&str, Option<&str>) {
    let preview = request
        .preview_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(request.url.as_str());
    let original = request
        .original_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let ready = request.original_state.as_deref() == Some("ready")
        || (request.original_state.is_none() && original.is_some());
    if ready {
        if let Some(orig) = original {
            let fallback = if orig != preview { Some(preview) } else { None };
            return (orig, fallback);
        }
    }
    (preview, None)
}

fn resolve_safe_local_path(raw: Option<&str>) -> Option<PathBuf> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    let normalized = trimmed.strip_prefix("file://").unwrap_or(trimmed);
    let path = PathBuf::from(normalized);
    if path.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return None;
    }
    if path.is_file() {
        Some(path)
    } else {
        None
    }
}

#[cfg(test)]
mod progressive_preview_tests {
    use super::*;

    fn req(
        url: &str,
        original_url: Option<&str>,
        preview_url: Option<&str>,
        original_state: Option<&str>,
    ) -> MediaPreviewRequest {
        MediaPreviewRequest {
            url: url.to_string(),
            filename: "photo.jpg".to_string(),
            kind: MediaKind::Image,
            mime_type: Some("image/jpeg".to_string()),
            original_url: original_url.map(str::to_string),
            preview_url: preview_url.map(str::to_string),
            original_state: original_state.map(str::to_string),
            local_path: None,
        }
    }

    #[test]
    fn prefers_original_url_when_ready_with_preview_fallback() {
        let r = req(
            "/api/snack/files/101/content",
            Some("/api/snack/files/201/content"),
            Some("/api/snack/files/101/content"),
            Some("ready"),
        );
        assert_eq!(
            resolve_preferred_preview_url(&r),
            ("/api/snack/files/201/content", Some("/api/snack/files/101/content"))
        );
    }

    #[test]
    fn falls_back_to_preview_when_original_uploading_or_degraded() {
        let uploading = req(
            "/api/snack/files/101/content",
            Some("/api/snack/files/201/content"),
            Some("/api/snack/files/101/content"),
            Some("uploading"),
        );
        assert_eq!(
            resolve_preferred_preview_url(&uploading),
            ("/api/snack/files/101/content", None)
        );

        let degraded = req(
            "/api/snack/files/101/content",
            None,
            Some("/api/snack/files/101/content"),
            Some("degraded"),
        );
        assert_eq!(
            resolve_preferred_preview_url(&degraded),
            ("/api/snack/files/101/content", None)
        );
    }

    #[test]
    fn rejects_parent_traversal_in_local_path() {
        assert!(resolve_safe_local_path(Some("../secret.jpg")).is_none());
        assert!(resolve_safe_local_path(Some("file:///tmp/../secret.jpg")).is_none());
    }
}

async fn write_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut file = tokio::fs::File::create(path)
        .await
        .map_err(|_| "PREVIEW_CACHE_UNAVAILABLE")?;
    file.write_all(bytes)
        .await
        .map_err(|_| "PREVIEW_CACHE_UNAVAILABLE")?;
    file.flush()
        .await
        .map_err(|_| "PREVIEW_CACHE_UNAVAILABLE".into())
}

async fn download(path: &Path, url: tauri::Url, token: &str, limit: u64) -> Result<(), String> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(60))
        .build()
        .map_err(|_| "PREVIEW_DOWNLOAD_FAILED")?;
    let first = client
        .get(url.clone())
        .header(COOKIE, format!("auth_token={token}"))
        .send()
        .await
        .map_err(|_| "PREVIEW_DOWNLOAD_FAILED")?;
    let response = if first.status().is_redirection() {
        let location = first
            .headers()
            .get(LOCATION)
            .and_then(|value| value.to_str().ok())
            .ok_or("PREVIEW_REDIRECT_INVALID")?;
        let signed = url.join(location).map_err(|_| "PREVIEW_REDIRECT_INVALID")?;
        if signed.scheme() != "https"
            || !signed.username().is_empty()
            || signed.password().is_some()
        {
            return Err("PREVIEW_REDIRECT_INVALID".into());
        }
        client
            .get(signed)
            .send()
            .await
            .map_err(|_| "PREVIEW_DOWNLOAD_FAILED")?
    } else {
        first
    };
    if response.status() != reqwest::StatusCode::OK {
        return Err("PREVIEW_DOWNLOAD_FAILED".into());
    }
    if response.content_length().is_some_and(|size| size > limit) {
        return Err("PREVIEW_TOO_LARGE".into());
    }
    let mut file = tokio::fs::File::create(path)
        .await
        .map_err(|_| "PREVIEW_CACHE_UNAVAILABLE")?;
    let mut stream = response.bytes_stream();
    let mut size = 0_u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| "PREVIEW_DOWNLOAD_FAILED")?;
        size += chunk.len() as u64;
        if size > limit {
            return Err("PREVIEW_TOO_LARGE".into());
        }
        file.write_all(&chunk)
            .await
            .map_err(|_| "PREVIEW_CACHE_UNAVAILABLE")?;
    }
    if size == 0 {
        return Err("PREVIEW_EMPTY_FILE".into());
    }
    file.flush()
        .await
        .map_err(|_| "PREVIEW_CACHE_UNAVAILABLE".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_relative_media_url_for_custom_protocol_origin() {
        assert_eq!(media_url_for_version(1), "/media?v=1");
        assert_eq!(media_url_for_version(42), "/media?v=42");
    }

    #[test]
    fn decodes_valid_base64_image_data_url() {
        let url = "data:image/png;base64,iVBORw0KGgo=";
        let (ext, mime, bytes) = decode_data_image_url(url).unwrap();
        assert_eq!(ext, "png");
        assert_eq!(mime, "image/png");
        assert!(!bytes.is_empty());
    }

    #[test]
    fn rejects_non_image_or_non_base64_data_urls() {
        assert!(decode_data_image_url("data:text/html;base64,PGgxPkhpPC9oMT4=").is_err());
        assert!(decode_data_image_url("data:image/png,raw").is_err());
    }

    #[test]
    fn parses_http_byte_ranges_for_video_seeking() {
        assert_eq!(
            parse_byte_range("bytes=0-99", 500, 1024),
            ParsedRange::Satisfiable(0, 99)
        );
        assert_eq!(
            parse_byte_range("bytes=100-", 500, 1024),
            ParsedRange::Satisfiable(100, 499)
        );
        assert_eq!(
            parse_byte_range("bytes=0-", 10_000, 1024),
            ParsedRange::Satisfiable(0, 1023)
        );
        assert_eq!(
            parse_byte_range("bytes=0-5000", 10_000, 1024),
            ParsedRange::Satisfiable(0, 1023)
        );
        assert_eq!(
            parse_byte_range("bytes=-64", 500, 1024),
            ParsedRange::Satisfiable(436, 499)
        );
        assert_eq!(
            parse_byte_range("bytes=600-700", 500, 1024),
            ParsedRange::Unsatisfiable
        );
        assert_eq!(
            parse_byte_range("bytes=200-100", 500, 1024),
            ParsedRange::Unsatisfiable
        );
        assert_eq!(
            parse_byte_range("bytes=-0", 500, 1024),
            ParsedRange::Unsatisfiable
        );
    }

    #[test]
    fn serves_media_ranges_without_reading_entire_file() {
        use std::io::Write;

        let mut temp = tempfile::NamedTempFile::new().unwrap();
        let data: Vec<u8> = (0..1024).map(|i| (i % 251) as u8).collect();
        temp.write_all(&data).unwrap();
        temp.flush().unwrap();

        let head = serve_media_file(
            temp.path(),
            "video/mp4",
            true,
            &tauri::http::Method::HEAD,
            None,
        );
        assert_eq!(head.status(), 200);
        assert_eq!(head.headers().get("content-length").unwrap(), "1024");
        assert!(head.body().is_empty());

        let partial = serve_media_file(
            temp.path(),
            "video/mp4",
            true,
            &tauri::http::Method::GET,
            Some(Ok("bytes=10-29")),
        );
        assert_eq!(partial.status(), 206);
        assert_eq!(
            partial.headers().get("content-range").unwrap(),
            "bytes 10-29/1024"
        );
        assert_eq!(partial.headers().get("content-length").unwrap(), "20");
        assert_eq!(partial.body().as_slice(), &data[10..=29]);

        let suffix = serve_media_file(
            temp.path(),
            "video/mp4",
            true,
            &tauri::http::Method::GET,
            Some(Ok("bytes=-16")),
        );
        assert_eq!(suffix.status(), 206);
        assert_eq!(
            suffix.headers().get("content-range").unwrap(),
            "bytes 1008-1023/1024"
        );
        assert_eq!(suffix.body().as_slice(), &data[1008..1024]);

        let invalid = serve_media_file(
            temp.path(),
            "video/mp4",
            true,
            &tauri::http::Method::GET,
            Some(Ok("bytes=2000-3000")),
        );
        assert_eq!(invalid.status(), 416);
        assert_eq!(invalid.headers().get("content-range").unwrap(), "bytes */1024");
        assert!(invalid.body().is_empty());
    }

    #[test]
    fn caps_large_video_responses_to_max_chunk_size() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        let total = MAX_MEDIA_CHUNK_BYTES + 1024;
        temp.as_file().set_len(total).unwrap();

        // Open-ended Range request on a large video must be capped to MAX_MEDIA_CHUNK_BYTES.
        let open_range = serve_media_file(
            temp.path(),
            "video/mp4",
            true,
            &tauri::http::Method::GET,
            Some(Ok("bytes=0-")),
        );
        assert_eq!(open_range.status(), 206);
        assert_eq!(open_range.body().len() as u64, MAX_MEDIA_CHUNK_BYTES);
        assert_eq!(
            open_range.headers().get("content-range").unwrap(),
            format!("bytes 0-{}/{total}", MAX_MEDIA_CHUNK_BYTES - 1).as_str()
        );

        // Even without a Range header, a large video must respond with a bounded 206 chunk.
        let no_range = serve_media_file(
            temp.path(),
            "video/mp4",
            true,
            &tauri::http::Method::GET,
            None,
        );
        assert_eq!(no_range.status(), 206);
        assert_eq!(no_range.body().len() as u64, MAX_MEDIA_CHUNK_BYTES);
        assert_eq!(
            no_range.headers().get("content-range").unwrap(),
            format!("bytes 0-{}/{total}", MAX_MEDIA_CHUNK_BYTES - 1).as_str()
        );
    }

    #[test]
    fn parses_media_version_from_query() {
        assert_eq!(parse_media_version(Some("v=1")), Some(1));
        assert_eq!(parse_media_version(Some("foo=bar&v=42&baz=1")), Some(42));
        assert_eq!(parse_media_version(None), None);
        assert_eq!(parse_media_version(Some("")), None);
        assert_eq!(parse_media_version(Some("v=")), None);
        assert_eq!(parse_media_version(Some("v=abc")), None);
        assert_eq!(parse_media_version(Some("v=1&v=2")), None);
    }

    #[test]
    fn isolates_media_requests_across_version_switches() {
        use std::io::Write;

        let mut first = tempfile::NamedTempFile::new().unwrap();
        first.write_all(b"FIRST-VIDEO-BYTES").unwrap();
        first.flush().unwrap();

        let mut second = tempfile::NamedTempFile::new().unwrap();
        second.write_all(b"SECOND-VIDEO-BYTES").unwrap();
        second.flush().unwrap();

        let first_item = ActiveMediaItem {
            path: first.path().to_path_buf(),
            filename: "first.mp4".into(),
            mime: "video/mp4".into(),
            is_video: true,
            version: 1,
            opened_externally: false,
            source_label: "main".into(),
        };
        let second_item = ActiveMediaItem {
            path: second.path().to_path_buf(),
            filename: "second.mp4".into(),
            mime: "video/mp4".into(),
            is_video: true,
            version: 2,
            opened_externally: false,
            source_label: "main".into(),
        };

        let make_range_request = |uri: &str| {
            tauri::http::Request::builder()
                .method("GET")
                .uri(uri)
                .header("range", "bytes=0-4")
                .body(Vec::new())
                .unwrap()
        };

        // Active v1 serves v1 range request normally.
        let v1_ok = serve_media_request(Some(&first_item), &make_range_request("/media?v=1"));
        assert_eq!(v1_ok.status(), 206);
        assert_eq!(v1_ok.body().as_slice(), b"FIRST");

        // After switching to v2, an in-flight v1 range request must be rejected.
        let stale_v1 = serve_media_request(Some(&second_item), &make_range_request("/media?v=1"));
        assert_eq!(stale_v1.status(), 404);

        // Missing or malformed version query must also be rejected.
        let missing_version = serve_media_request(Some(&second_item), &make_range_request("/media"));
        assert_eq!(missing_version.status(), 404);
        let invalid_version =
            serve_media_request(Some(&second_item), &make_range_request("/media?v=abc"));
        assert_eq!(invalid_version.status(), 404);

        // Active v2 serves v2 range request normally.
        let v2_ok = serve_media_request(Some(&second_item), &make_range_request("/media?v=2"));
        assert_eq!(v2_ok.status(), 206);
        assert_eq!(v2_ok.body().as_slice(), b"SECON");
    }
}
