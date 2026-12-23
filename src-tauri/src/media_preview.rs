use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use futures_util::StreamExt;
use reqwest::header::{COOKIE, LOCATION};
use serde::{Deserialize, Serialize};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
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
const MAX_MEDIA_DIMENSION: u32 = 65_535;
const MAX_GALLERY_ITEMS: usize = 200;
#[cfg(not(target_os = "macos"))]
const MEDIA_PREVIEW_TOOLBAR_HEIGHT: u32 = 44;

static PREVIEW_FOLDER_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum MediaKind {
    Image,
    Video,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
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
    /// 原图内容 BLAKE3，用于命中消息多媒体缓存（msg-media/<scope>/<kind>/<blake3>）。
    #[serde(default)]
    blake3: Option<String>,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
    #[serde(default)]
    items: Vec<MediaPreviewItem>,
    #[serde(default)]
    initial_index: usize,
    #[serde(default)]
    can_add_custom_emoji: bool,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MediaPreviewItem {
    url: String,
    filename: String,
    kind: MediaKind,
    #[serde(default)]
    mime_type: Option<String>,
    #[serde(default)]
    original_url: Option<String>,
    #[serde(default)]
    preview_url: Option<String>,
    #[serde(default)]
    original_state: Option<String>,
    #[serde(default)]
    local_path: Option<String>,
    /// 原图内容 BLAKE3，用于命中消息多媒体缓存（msg-media/<scope>/<kind>/<blake3>）。
    #[serde(default)]
    blake3: Option<String>,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
}

impl MediaPreviewItem {
    fn into_request(self, items: Vec<Self>, initial_index: usize) -> MediaPreviewRequest {
        MediaPreviewRequest {
            url: self.url,
            filename: self.filename,
            kind: self.kind,
            mime_type: self.mime_type,
            original_url: self.original_url,
            preview_url: self.preview_url,
            original_state: self.original_state,
            local_path: self.local_path,
            blake3: self.blake3,
            width: self.width,
            height: self.height,
            items,
            initial_index,
            can_add_custom_emoji: false,
        }
    }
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
    load_failed: &'static str,
    previous: &'static str,
    next: &'static str,
    add_custom_emoji: &'static str,
    add_custom_emoji_success: &'static str,
    add_custom_emoji_duplicated: &'static str,
    add_custom_emoji_failed: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(target_os = "macos", allow(dead_code))]
enum MediaLoadStatus {
    Loading,
    Ready,
    Error(String),
}

#[derive(Clone)]
struct ActiveMediaItem {
    path: PathBuf,
    filename: String,
    mime: String,
    is_video: bool,
    version: u64,
    request_id: u64,
    status: MediaLoadStatus,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    hint_size: Option<(u32, u32)>,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    resized_for_actual: bool,
    opened_externally: bool,
    /// true：path 位于本次预览专属临时目录，可随预览清理；false：path 指向共享缓存文件，严禁删除其父目录。
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    owned_temp: bool,
    /// 前端停靠事件使用的预览 id；缓存命中时 path 不在预览目录下，不能再从 path.parent() 推导。
    preview_id: String,
    source_label: String,
}

pub(crate) struct MediaPreviewState {
    active: Mutex<Option<ActiveMediaItem>>,
    gallery: Mutex<Option<Vec<MediaPreviewItem>>>,
    gallery_index: Mutex<usize>,
    session_preview_id: Mutex<Option<String>>,
    active_request_id: AtomicU64,
    next_request_id: AtomicU64,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    next_version: Mutex<u64>,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    window_generation: AtomicU64,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    window_closing: AtomicBool,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    programmatic_move: Arc<AtomicBool>,
    can_add_custom_emoji: AtomicBool,
}

impl Default for MediaPreviewState {
    fn default() -> Self {
        Self {
            active: Mutex::new(None),
            gallery: Mutex::new(None),
            gallery_index: Mutex::new(0),
            session_preview_id: Mutex::new(None),
            active_request_id: AtomicU64::new(0),
            next_request_id: AtomicU64::new(1),
            next_version: Mutex::new(0),
            window_generation: AtomicU64::new(0),
            window_closing: AtomicBool::new(false),
            programmatic_move: Arc::new(AtomicBool::new(false)),
            can_add_custom_emoji: AtomicBool::new(false),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MediaPreviewWindowState {
    status: &'static str,
    request_id: u64,
    media_url: Option<String>,
    error_message: Option<String>,
    is_video: bool,
    can_add_custom_emoji: bool,
    gallery_index: usize,
    gallery_length: usize,
    labels: MediaPreviewLabels,
}

enum MediaLoadSource {
    LocalFile {
        source_path: PathBuf,
    },
    DataUrl {
        raw_url: String,
    },
    RemoteUrl {
        url: tauri::Url,
        fallback_url: Option<tauri::Url>,
        token: String,
        current_url: tauri::Url,
        limit: u64,
        /// 下载的是原图且带 blake3 时，成功后导入消息多媒体缓存。
        cache_import: Option<(String, &'static str)>,
    },
    /// 已就绪（从缓存硬链接到预览目录），无需后台加载。
    Prepared,
}

pub(crate) fn initialize(app: &AppHandle) {
    app.manage(MediaPreviewState::default());
    #[cfg(target_os = "macos")]
    {
        *MAC_APP_HANDLE.lock().unwrap_or_else(|e| e.into_inner()) = Some(app.clone());
    }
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
            load_failed: "加载失败",
            previous: "上一项",
            next: "下一项",
            add_custom_emoji: "添加到表情",
            add_custom_emoji_success: "已添加到自定义表情",
            add_custom_emoji_duplicated: "该表情已存在",
            add_custom_emoji_failed: "添加表情失败，请重试",
        },
        Locale::En => MediaPreviewLabels {
            open_external: "Open with System App",
            download: "Download",
            dock: "Dock to right sidebar",
            zoom_in: "Zoom In",
            zoom_out: "Zoom Out",
            zoom_reset: "Reset Zoom",
            load_failed: "Failed to load",
            previous: "Previous",
            next: "Next",
            add_custom_emoji: "Add to emojis",
            add_custom_emoji_success: "Added to custom emojis",
            add_custom_emoji_duplicated: "Already in custom emojis",
            add_custom_emoji_failed: "Failed to add emoji",
        },
    }
}

fn normalize_hint_size(width: Option<u32>, height: Option<u32>) -> Option<(u32, u32)> {
    match (width, height) {
        (Some(w), Some(h))
            if w > 0 && h > 0 && w <= MAX_MEDIA_DIMENSION && h <= MAX_MEDIA_DIMENSION =>
        {
            Some((w, h))
        }
        _ => None,
    }
}

fn is_request_current(app: &AppHandle, request_id: u64) -> bool {
    app.try_state::<MediaPreviewState>()
        .is_some_and(|state| state.active_request_id.load(Ordering::SeqCst) == request_id)
}

fn invalidate_request_id(app: &AppHandle, request_id: u64) {
    if let Some(state) = app.try_state::<MediaPreviewState>() {
        if state
            .active_request_id
            .compare_exchange(request_id, 0, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            *state
                .session_preview_id
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
        }
    }
}

fn next_gallery_index(current: usize, direction: i32, length: usize) -> Option<usize> {
    let next = current as isize + direction.signum() as isize;
    (next >= 0 && next < length as isize).then_some(next as usize)
}

fn should_remove_preview_folder(owned_temp: bool, opened_externally: bool) -> bool {
    owned_temp && !opened_externally
}

/// 兜底纠偏：当上游误把图片项标成 video（例如首项点视频打开混排集合时），按 MIME 与图片后缀还原为 Image。
fn normalize_media_kind(kind: MediaKind, filename: &str, mime_type: Option<&str>) -> MediaKind {
    if kind != MediaKind::Video {
        return kind;
    }
    let mime = mime_type
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if mime.starts_with("image/") {
        return MediaKind::Image;
    }
    if mime.starts_with("video/") {
        return MediaKind::Video;
    }
    let ext = Path::new(filename.trim())
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "heic" | "heif" | "bmp" | "tiff" | "tif"
        | "avif" => MediaKind::Image,
        _ => MediaKind::Video,
    }
}

fn current_gallery_index(app: &AppHandle) -> Option<usize> {
    let state = app.try_state::<MediaPreviewState>()?;
    let has_gallery = state
        .gallery
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|items| !items.is_empty());
    if !has_gallery {
        return None;
    }
    let index = *state.gallery_index.lock().unwrap_or_else(|e| e.into_inner());
    Some(index)
}

/// Slice an oversized gallery around `initial_index` so long conversations with
/// more than `MAX_GALLERY_ITEMS` images/videos always open reliably.
fn slice_gallery_window(
    mut items: Vec<MediaPreviewItem>,
    initial_index: usize,
    max_len: usize,
) -> (Vec<MediaPreviewItem>, usize) {
    if items.is_empty() {
        return (items, 0);
    }
    let clamped = initial_index.min(items.len() - 1);
    if items.len() <= max_len {
        return (items, clamped);
    }
    let half = max_len / 2;
    let start = clamped.saturating_sub(half).min(items.len() - max_len);
    let end = start + max_len;
    let sliced = items.drain(start..end).collect();
    (sliced, clamped - start)
}

/// Immediately open the native preview container in a loading state with the target size/position,
/// then download/decode the media in the background and transition to the ready state.
pub(crate) async fn preview(
    app: AppHandle,
    window: WebviewWindow,
    request: MediaPreviewRequest,
) -> Result<MediaPreviewResult, String> {
    if let Some(state) = app.try_state::<MediaPreviewState>() {
        state
            .can_add_custom_emoji
            .store(request.can_add_custom_emoji, Ordering::SeqCst);
    }
    let prefetch_items = if request.items.len() > 1 {
        let (mut items, idx) =
            slice_gallery_window(request.items.clone(), request.initial_index, MAX_GALLERY_ITEMS);
        for item in &mut items {
            item.kind = normalize_media_kind(item.kind, &item.filename, item.mime_type.as_deref());
        }
        Some((items, idx))
    } else {
        None
    };
    let result = match preview_with_resize(app.clone(), window.clone(), request, true, None).await {
        Ok(res) => res,
        Err(error) => {
            crate::logging::write_app_log(
                &app,
                "warn",
                "media-preview",
                "Failed to open native media preview",
                Some(&serde_json::json!({ "error": error })),
            );
            return Err(error);
        }
    };
    if let Some((items, idx)) = prefetch_items {
        prefetch_neighbors(&app, &window, &items, idx);
    }
    Ok(result)
}

async fn preview_with_resize(
    app: AppHandle,
    window: WebviewWindow,
    request: MediaPreviewRequest,
    resize_for_media: bool,
    preview_id_override: Option<String>,
) -> Result<MediaPreviewResult, String> {
    let is_navigation = preview_id_override.is_some();
    let mut request = request;
    if !request.items.is_empty() {
        let (mut items, index) =
            slice_gallery_window(request.items.clone(), request.initial_index, MAX_GALLERY_ITEMS);
        for item in &mut items {
            item.kind = normalize_media_kind(item.kind, &item.filename, item.mime_type.as_deref());
        }
        request = items[index].clone().into_request(items, index);
    } else {
        request.kind =
            normalize_media_kind(request.kind, &request.filename, request.mime_type.as_deref());
    }
    let current_url = window.url().map_err(|_| "PREVIEW_WINDOW_UNAVAILABLE")?;
    let folder = create_preview_folder(&app)?;
    let is_video = request.kind == MediaKind::Video;
    let hint_size = normalize_hint_size(request.width, request.height);
    let sanitized_name = sanitize_filename(&request.filename).unwrap_or_else(|_| {
        if is_video {
            "video.mp4".to_string()
        } else {
            "image.png".to_string()
        }
    });

    let (primary_url, fallback_url) = resolve_preferred_preview_url(&request);

    let cache_kind: &'static str = if is_video { "video" } else { "image" };
    let cache_hash = request
        .blake3
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(str::to_owned);
    // 缓存文件经 blake3 校验即原图，命中时无论本次 URL 指向哪个版本都可直接展示。
    let cached_path = match cache_hash.as_deref() {
        Some(hash) => lookup_preview_cache(&app, hash, cache_kind).await,
        None => None,
    };
    let cache_import = cache_hash
        .filter(|_| targets_original_content(&request, primary_url))
        .map(|hash| (hash, cache_kind));

    let mut owned_temp = true;
    let (file, mime, source) =
        if let Some(cache_path) = cached_path {
            let ext = infer_extension(&sanitized_name, request.mime_type.as_deref(), is_video);
            let mime = infer_mime(ext, request.mime_type.as_deref(), is_video);
            // 直接引用缓存文件：不链接、不拷贝（跨卷时硬链接失败会退化为整份拷贝，大视频即卡在"载入中"）。
            // owned_temp = false 保证预览清理不会删到缓存文件；本次预览目录用不上，立即删除。
            owned_temp = false;
            let _ = std::fs::remove_dir(&folder);
            (cache_path, mime, MediaLoadSource::Prepared)
        } else if let Some(local_source) = resolve_safe_local_path(request.local_path.as_deref()) {
            let ext = infer_extension(&sanitized_name, request.mime_type.as_deref(), is_video);
            let mime = infer_mime(ext, request.mime_type.as_deref(), is_video);
            let file = build_preview_file_path(&folder, &sanitized_name, ext);
            (
                file,
                mime,
                MediaLoadSource::LocalFile {
                    source_path: local_source,
                },
            )
        } else if primary_url.starts_with("data:") {
            if is_video {
                let _ = tokio::fs::remove_dir_all(&folder).await;
                return Err("UNSUPPORTED_PREVIEW_TYPE".into());
            }
            let (ext, mime) = match parse_data_image_header(primary_url) {
                Ok(parsed) => parsed,
                Err(error) => {
                    let _ = tokio::fs::remove_dir_all(&folder).await;
                    return Err(error);
                }
            };
            let file = build_preview_file_path(&folder, &sanitized_name, ext);
            (
                file,
                mime,
                MediaLoadSource::DataUrl {
                    raw_url: primary_url.to_string(),
                },
            )
        } else {
            let url = match resolve_snack_file_url(&current_url, primary_url) {
                Ok(url) => url,
                Err(error) => {
                    let _ = tokio::fs::remove_dir_all(&folder).await;
                    return Err(error);
                }
            };
            if url.origin() != current_url.origin() {
                let _ = tokio::fs::remove_dir_all(&folder).await;
                return Err("INVALID_PREVIEW_ORIGIN".into());
            }
            if let Err(error) = ensure_supported_file_endpoint(&url) {
                let _ = tokio::fs::remove_dir_all(&folder).await;
                return Err(error);
            }
            let token = match read_auth_token_cookie(&window, url.clone()) {
                Ok(token) => token,
                Err(error) => {
                    let _ = tokio::fs::remove_dir_all(&folder).await;
                    return Err(error);
                }
            };
            let resolved_fallback_url = fallback_url
                .and_then(|fb| resolve_snack_file_url(&current_url, fb).ok())
                .filter(|fb_url| {
                    fb_url.origin() == current_url.origin()
                        && ensure_supported_file_endpoint(fb_url).is_ok()
                });
            let ext = infer_extension(&sanitized_name, request.mime_type.as_deref(), is_video);
            let mime = infer_mime(ext, request.mime_type.as_deref(), is_video);
            let file = build_preview_file_path(&folder, &sanitized_name, ext);
            let limit = if is_video {
                MAX_VIDEO_BYTES
            } else {
                MAX_IMAGE_BYTES
            };
            (
                file,
                mime,
                MediaLoadSource::RemoteUrl {
                    url,
                    fallback_url: resolved_fallback_url,
                    token,
                    current_url,
                    limit,
                    cache_import,
                },
            )
        };

    let labels = labels_for_locale(crate::i18n::snapshot(&app).locale);
    let preview_id = preview_id_override.unwrap_or_else(|| {
        folder
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    });

    let (request_id, previous_gallery_index) = {
        let state = app.state::<MediaPreviewState>();
        let prev_index = *state
            .gallery_index
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if request.items.is_empty() {
            *state.gallery.lock().unwrap_or_else(|error| error.into_inner()) = None;
            *state.gallery_index.lock().unwrap_or_else(|error| error.into_inner()) = 0;
        } else {
            *state.gallery.lock().unwrap_or_else(|error| error.into_inner()) =
                Some(request.items.clone());
            *state.gallery_index.lock().unwrap_or_else(|error| error.into_inner()) =
                request.initial_index;
        }
        *state
            .session_preview_id
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(preview_id.clone());
        let id = state.next_request_id.fetch_add(1, Ordering::SeqCst);
        state.active_request_id.store(id, Ordering::SeqCst);
        (id, prev_index)
    };

    let initial_ready = matches!(source, MediaLoadSource::Prepared);
    if let Err(error) = begin_native_viewer(
        app.clone(),
        window.clone(),
        request_id,
        file.clone(),
        sanitized_name,
        mime,
        is_video,
        hint_size,
        resize_for_media,
        owned_temp,
        initial_ready,
        labels.clone(),
        preview_id.clone(),
    )
    .await
    {
        invalidate_request_id(&app, request_id);
        if let Some(state) = app.try_state::<MediaPreviewState>() {
            if is_navigation {
                *state
                    .gallery_index
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner()) = previous_gallery_index;
                *state
                    .session_preview_id
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner()) = Some(preview_id);
            } else {
                *state.gallery.lock().unwrap_or_else(|poison| poison.into_inner()) = None;
                *state.gallery_index.lock().unwrap_or_else(|poison| poison.into_inner()) = 0;
            }
        }
        let _ = tokio::fs::remove_dir_all(&folder).await;
        return Err(error);
    }

    #[cfg(not(target_os = "macos"))]
    if initial_ready {
        return Ok(MediaPreviewResult {
            status: "opened",
            preview_id,
        });
    }

    let bg_app = app.clone();
    let bg_window = window.clone();
    let bg_file = file.clone();
    let bg_folder = folder.clone();
    let load_failed_label = labels.load_failed;
    tauri::async_runtime::spawn(async move {
        let session_token = match source {
            MediaLoadSource::LocalFile { source_path } => {
                if tokio::fs::copy(&source_path, &bg_file).await.is_err() {
                    if is_request_current(&bg_app, request_id) {
                        fail_native_viewer(&bg_app, request_id, load_failed_label);
                    }
                    let _ = tokio::fs::remove_dir_all(&bg_folder).await;
                    return;
                }
                None
            }
            MediaLoadSource::DataUrl { raw_url } => {
                let decode_result = tokio::task::spawn_blocking(move || decode_data_image_url(&raw_url))
                    .await
                    .map_err(|_| "PREVIEW_DOWNLOAD_FAILED".to_string())
                    .and_then(|res| res);
                let bytes = match decode_result {
                    Ok((_, _, bytes)) => bytes,
                    Err(_) => {
                        if is_request_current(&bg_app, request_id) {
                            fail_native_viewer(&bg_app, request_id, load_failed_label);
                        }
                        let _ = tokio::fs::remove_dir_all(&bg_folder).await;
                        return;
                    }
                };
                if !is_request_current(&bg_app, request_id) {
                    let _ = tokio::fs::remove_dir_all(&bg_folder).await;
                    return;
                }
                if write_bytes(&bg_file, &bytes).await.is_err() {
                    if is_request_current(&bg_app, request_id) {
                        fail_native_viewer(&bg_app, request_id, load_failed_label);
                    }
                    let _ = tokio::fs::remove_dir_all(&bg_folder).await;
                    return;
                }
                None
            }
            MediaLoadSource::RemoteUrl {
                url,
                fallback_url,
                token,
                current_url,
                limit,
                cache_import,
            } => {
                let mut used_primary = true;
                if download(&bg_file, url, &token, limit, &bg_app, request_id)
                    .await
                    .is_err()
                {
                    used_primary = false;
                    let recovered = if let Some(fb_url) = fallback_url {
                        is_request_current(&bg_app, request_id)
                            && download(&bg_file, fb_url, &token, limit, &bg_app, request_id)
                                .await
                                .is_ok()
                    } else {
                        false
                    };
                    if !recovered {
                        if is_request_current(&bg_app, request_id) {
                            fail_native_viewer(&bg_app, request_id, load_failed_label);
                        }
                        let _ = tokio::fs::remove_dir_all(&bg_folder).await;
                        return;
                    }
                }
                if !is_request_current(&bg_app, request_id) {
                    let _ = tokio::fs::remove_dir_all(&bg_folder).await;
                    return;
                }
                let same_session = bg_window.url().ok().is_some_and(|u| {
                    u.origin() == current_url.origin()
                        && read_auth_token_cookie(&bg_window, u).ok().as_deref()
                            == Some(token.as_str())
                });
                if !same_session {
                    if is_request_current(&bg_app, request_id) {
                        close_all(&bg_app);
                    }
                    let _ = tokio::fs::remove_dir_all(&bg_folder).await;
                    return;
                }
                if used_primary {
                    if let Some((hash, kind)) = cache_import {
                        import_preview_into_cache(&bg_app, &hash, kind, &bg_file).await;
                    }
                }
                Some(token)
            }
            MediaLoadSource::Prepared => None,
        };

        if !is_request_current(&bg_app, request_id) {
            let _ = tokio::fs::remove_dir_all(&bg_folder).await;
            return;
        }

        let shown = finish_native_viewer(
            bg_app.clone(),
            request_id,
            bg_file.clone(),
            is_video,
            resize_for_media,
            owned_temp,
        )
            .await
            .unwrap_or(false);
        if !shown {
            let _ = tokio::fs::remove_dir_all(&bg_folder).await;
            return;
        }

        if let Some(token) = session_token {
            watch_session(bg_app, bg_window, token, bg_file);
        }
    });

    Ok(MediaPreviewResult {
        status: "opened",
        preview_id,
    })
}

pub(crate) fn close_all(app: &AppHandle) {
    if let Some(state) = app.try_state::<MediaPreviewState>() {
        state.active_request_id.store(0, Ordering::SeqCst);
        *state
            .session_preview_id
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }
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

fn build_dock_event_script(id: &str, gallery_index: Option<usize>) -> Result<String, String> {
    if id.is_empty() {
        return Err("invalid preview id".into());
    }
    let detail = serde_json::to_string(id).map_err(|_| "invalid preview id")?;
    Ok(match gallery_index {
        Some(index) => format!(
            "(()=>{{const e=new CustomEvent('snackMediaPreviewDock',{{detail:{detail}}});e.galleryIndex={index};window.dispatchEvent(e);}})()"
        ),
        None => format!(
            "window.dispatchEvent(new CustomEvent('snackMediaPreviewDock', {{detail:{detail}}}))"
        ),
    })
}

fn dock_to_source(
    source: &WebviewWindow,
    id: &str,
    gallery_index: Option<usize>,
) -> Result<(), String> {
    let script = build_dock_event_script(id, gallery_index)?;
    source.eval(script).map_err(|_| "source unavailable")?;
    let _ = source.unminimize();
    let _ = source.set_focus();
    Ok(())
}

#[cfg(target_os = "macos")]
static MAC_DOCK_TARGET: Mutex<Option<(WebviewWindow, String)>> = Mutex::new(None);

#[cfg(target_os = "macos")]
static MAC_APP_HANDLE: Mutex<Option<AppHandle>> = Mutex::new(None);

#[cfg(target_os = "macos")]
extern "C" fn dock_mac_preview() -> bool {
    let target = MAC_DOCK_TARGET
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let gallery_index = MAC_APP_HANDLE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(current_gallery_index);
    target.is_some_and(|(window, id)| dock_to_source(&window, &id, gallery_index).is_ok())
}

#[cfg(target_os = "macos")]
extern "C" fn on_mac_preview_closed(request_id: u64) {
    if let Some(app) = MAC_APP_HANDLE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    {
        invalidate_request_id(&app, request_id);
    }
}

#[cfg(target_os = "macos")]
extern "C" fn navigate_mac_preview(direction: i32) -> bool {
    let Some(app) = MAC_APP_HANDLE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    else {
        return false;
    };
    let source_label = MAC_DOCK_TARGET
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|(window, _)| window.label().to_owned());
    let Some(source_label) = source_label else {
        return false;
    };
    tauri::async_runtime::spawn(async move {
        let _ = navigate_gallery(&app, direction, Some(source_label)).await;
    });
    true
}

#[cfg(target_os = "macos")]
async fn begin_native_viewer(
    app: AppHandle,
    main_window: WebviewWindow,
    request_id: u64,
    file: PathBuf,
    filename: String,
    _mime: String,
    is_video: bool,
    hint_size: Option<(u32, u32)>,
    resize_for_media: bool,
    _owned_temp: bool,
    _initial_ready: bool,
    labels: MediaPreviewLabels,
    preview_id: String,
) -> Result<(), String> {
    use std::ffi::{c_void, CString};
    let _ = file;
    extern "C" {
        fn snack_begin_media_preview(
            request_id: u64,
            filename: *const std::ffi::c_char,
            state_path: *const std::ffi::c_char,
            is_video: bool,
            hint_width: u32,
            hint_height: u32,
            resize_for_media: bool,
            host_ns_window: *mut c_void,
            open_external_label: *const std::ffi::c_char,
            download_label: *const std::ffi::c_char,
            zoom_in_label: *const std::ffi::c_char,
            zoom_out_label: *const std::ffi::c_char,
            zoom_reset_label: *const std::ffi::c_char,
            dock_label: *const std::ffi::c_char,
            load_failed_label: *const std::ffi::c_char,
            previous_label: *const std::ffi::c_char,
            next_label: *const std::ffi::c_char,
            gallery_length: u32,
            gallery_index: u32,
            dock: extern "C" fn() -> bool,
            navigate: extern "C" fn(i32) -> bool,
            close_callback: extern "C" fn(u64),
        ) -> bool;
    }

    let state_path = crate::window_state::media_preview_state_path(&app);
    let c_name = CString::new(filename.as_bytes()).map_err(|_| "PREVIEW_PATH_INVALID")?;
    let c_state = CString::new(state_path.to_string_lossy().as_bytes())
        .map_err(|_| "PREVIEW_PATH_INVALID")?;
    let c_open = CString::new(labels.open_external).map_err(|_| "PREVIEW_PATH_INVALID")?;
    let c_dock = CString::new(labels.dock).map_err(|_| "invalid label")?;
    let c_download = CString::new(labels.download).map_err(|_| "PREVIEW_PATH_INVALID")?;
    let c_zoom_in = CString::new(labels.zoom_in).map_err(|_| "PREVIEW_PATH_INVALID")?;
    let c_zoom_out = CString::new(labels.zoom_out).map_err(|_| "PREVIEW_PATH_INVALID")?;
    let c_zoom_reset = CString::new(labels.zoom_reset).map_err(|_| "PREVIEW_PATH_INVALID")?;
    let c_load_failed = CString::new(labels.load_failed).map_err(|_| "PREVIEW_PATH_INVALID")?;
    let c_previous = CString::new(labels.previous).map_err(|_| "PREVIEW_PATH_INVALID")?;
    let c_next = CString::new(labels.next).map_err(|_| "PREVIEW_PATH_INVALID")?;
    let (hint_width, hint_height) = hint_size.unwrap_or((0, 0));
    let gallery_length = request_gallery_length(&app);
    let gallery_index = request_gallery_index(&app);

    let (sender, receiver) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || {
        let host_ns_window = main_window
            .ns_window()
            .unwrap_or(std::ptr::null_mut());
        let ok = unsafe {
            snack_begin_media_preview(
                request_id,
                c_name.as_ptr(),
                c_state.as_ptr(),
                is_video,
                hint_width,
                hint_height,
                resize_for_media,
                host_ns_window,
                c_open.as_ptr(),
                c_download.as_ptr(),
                c_zoom_in.as_ptr(),
                c_zoom_out.as_ptr(),
                c_zoom_reset.as_ptr(),
                c_dock.as_ptr(),
                c_load_failed.as_ptr(),
                c_previous.as_ptr(),
                c_next.as_ptr(),
                gallery_length,
                gallery_index,
                dock_mac_preview,
                navigate_mac_preview,
                on_mac_preview_closed,
            )
        };
        if ok {
            *MAC_DOCK_TARGET.lock().unwrap_or_else(|e| e.into_inner()) = Some((main_window, preview_id));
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

#[cfg(target_os = "macos")]
fn request_gallery_length(app: &AppHandle) -> u32 {
    app.try_state::<MediaPreviewState>()
        .and_then(|state| {
            state
                .gallery
                .lock()
                .ok()
                .and_then(|gallery| gallery.as_ref().map(|items| items.len() as u32))
        })
        .unwrap_or(0)
}

#[cfg(target_os = "macos")]
fn request_gallery_index(app: &AppHandle) -> u32 {
    app.try_state::<MediaPreviewState>()
        .and_then(|state| {
            state
                .gallery_index
                .lock()
                .ok()
                .map(|index| *index as u32)
        })
        .unwrap_or(0)
}

#[cfg(target_os = "macos")]
async fn finish_native_viewer(
    app: AppHandle,
    request_id: u64,
    file: PathBuf,
    is_video: bool,
    resize_for_media: bool,
    owned_temp: bool,
) -> Result<bool, String> {
    use std::ffi::CString;
    extern "C" {
        fn snack_finish_media_preview(
            request_id: u64,
            file_path: *const std::ffi::c_char,
            is_video: bool,
            resize_for_media: bool,
            owned: bool,
        ) -> bool;
    }

    let c_file =
        CString::new(file.to_string_lossy().as_bytes()).map_err(|_| "PREVIEW_PATH_INVALID")?;
    let (sender, receiver) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || {
        let ok = unsafe {
            snack_finish_media_preview(
                request_id,
                c_file.as_ptr(),
                is_video,
                resize_for_media,
                owned_temp,
            )
        };
        let _ = sender.send(ok);
    })
    .map_err(|_| "PREVIEW_WINDOW_UNAVAILABLE")?;
    Ok(receiver.await.unwrap_or(false))
}

#[cfg(target_os = "macos")]
fn fail_native_viewer(app: &AppHandle, request_id: u64, message: &'static str) {
    use std::ffi::CString;
    extern "C" {
        fn snack_fail_media_preview(request_id: u64, message: *const std::ffi::c_char);
    }
    if let Ok(c_msg) = CString::new(message) {
        let _ = app.run_on_main_thread(move || unsafe {
            snack_fail_media_preview(request_id, c_msg.as_ptr());
        });
    }
}

#[cfg(not(target_os = "macos"))]
fn with_toolbar_height(size: Option<(u32, u32)>) -> Option<(u32, u32)> {
    size.map(|(w, h)| (w, h.saturating_add(MEDIA_PREVIEW_TOOLBAR_HEIGHT)))
}

#[cfg(not(target_os = "macos"))]
async fn begin_native_viewer(
    app: AppHandle,
    main_window: WebviewWindow,
    request_id: u64,
    file: PathBuf,
    filename: String,
    mime: String,
    is_video: bool,
    hint_size: Option<(u32, u32)>,
    resize_for_media: bool,
    owned_temp: bool,
    initial_ready: bool,
    _labels: MediaPreviewLabels,
    preview_id: String,
) -> Result<(), String> {
    let (previous, programmatic_move, is_closing) = {
        let state = app.state::<MediaPreviewState>();
        let version = {
            let mut next = state.next_version.lock().unwrap_or_else(|e| e.into_inner());
            *next = next.saturating_add(1);
            *next
        };
        let mut active = state.active.lock().unwrap_or_else(|e| e.into_inner());
        let prev = active.replace(ActiveMediaItem {
            path: file,
            filename,
            mime,
            is_video,
            version,
            request_id,
            status: if initial_ready {
                MediaLoadStatus::Ready
            } else {
                MediaLoadStatus::Loading
            },
            hint_size,
            resized_for_actual: !resize_for_media,
            opened_externally: false,
            owned_temp,
            preview_id,
            source_label: main_window.label().to_owned(),
        });
        (
            prev,
            Arc::clone(&state.programmatic_move),
            state.window_closing.load(Ordering::SeqCst),
        )
    };

    if let Some(prev) = previous {
        if should_remove_preview_folder(prev.owned_temp, prev.opened_externally) {
            if let Some(folder) = prev.path.parent() {
                let _ = tokio::fs::remove_dir_all(folder).await;
            }
        }
    }

    let frame_hint = with_toolbar_height(hint_size);

    if let Some(existing) = app.get_webview_window(MEDIA_PREVIEW_WINDOW_LABEL) {
        if !is_closing {
            if resize_for_media {
                crate::window_state::media_preview_resize_keeping_center(
                    &app,
                    &existing,
                    Some(&main_window),
                    frame_hint,
                    &programmatic_move,
                );
            }
            let _ = existing.unminimize();
            crate::window_state::recover_if_unreachable(&existing);
            let _ = existing
                .eval("window.__SNACK_MEDIA_REFRESH__ && window.__SNACK_MEDIA_REFRESH__();");
            let _ = existing.show();
            let _ = existing.set_focus();
            return Ok(());
        }
        // Previous preview window is mid-close; ensure it finishes tearing down
        // before building a fresh window with the same label.
        let _ = existing.destroy();
        for _ in 0..10 {
            if app.get_webview_window(MEDIA_PREVIEW_WINDOW_LABEL).is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    let frame = crate::window_state::media_preview_frame_for_open(&app, &main_window, frame_hint);
    let size = frame.map_or(tauri::LogicalSize::new(640., 524.), |f| f.logical_size);
    let url = tauri::Url::parse(&format!("{MEDIA_PREVIEW_SCHEME}://localhost/index.html"))
        .map_err(|_| "PREVIEW_URL_INVALID")?;

    let state = app.state::<MediaPreviewState>();
    let generation = state.window_generation.fetch_add(1, Ordering::SeqCst) + 1;
    state.window_closing.store(false, Ordering::SeqCst);

    let window = tauri::WebviewWindowBuilder::new(
        &app,
        MEDIA_PREVIEW_WINDOW_LABEL,
        tauri::WebviewUrl::CustomProtocol(url),
    )
    .title("")
    .inner_size(size.width, size.height)
    .min_inner_size(360., 304.)
    .visible(false)
    .on_new_window(|_, _| tauri::webview::NewWindowResponse::Deny)
    .build()
    .map_err(|error| {
        crate::logging::write_app_log(
            &app,
            "warn",
            "media-preview",
            "WebviewWindowBuilder::build failed for media_preview",
            Some(&serde_json::json!({ "error": error.to_string() })),
        );
        "PREVIEW_WINDOW_UNAVAILABLE"
    })?;

    if let Some(frame) = frame {
        crate::window_state::apply_media_preview_frame(&window, frame, &programmatic_move);
    } else {
        let _ = window.center();
    }
    crate::window_state::track_media_preview_center(&app, &window, programmatic_move);

    let cleanup_app = app.clone();
    window.on_window_event(move |event| match event {
        tauri::WindowEvent::CloseRequested { .. } => {
            if let Some(state) = cleanup_app.try_state::<MediaPreviewState>() {
                if state.window_generation.load(Ordering::SeqCst) == generation {
                    state.window_closing.store(true, Ordering::SeqCst);
                }
            }
        }
        tauri::WindowEvent::Destroyed => {
            if let Some(state) = cleanup_app.try_state::<MediaPreviewState>() {
                // Only clear active state when this destroyed window is still the current generation.
                if state.window_generation.load(Ordering::SeqCst) != generation {
                    return;
                }
                state.window_closing.store(false, Ordering::SeqCst);
                state.active_request_id.store(0, Ordering::SeqCst);
                *state
                    .session_preview_id
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = None;
            }
            cleanup_active_state(&cleanup_app, None);
        }
        _ => {}
    });

    let _ = window.show();
    let _ = window.set_focus();
    Ok(())
}

#[cfg(not(target_os = "macos"))]
async fn finish_native_viewer(
    app: AppHandle,
    request_id: u64,
    _file: PathBuf,
    _is_video: bool,
    _resize_for_media: bool,
    _owned_temp: bool,
) -> Result<bool, String> {
    let Some(win) = app.get_webview_window(MEDIA_PREVIEW_WINDOW_LABEL) else {
        return Ok(false);
    };
    let updated = {
        let state = app.state::<MediaPreviewState>();
        let mut active = state.active.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(item) = active.as_mut() {
            if item.request_id == request_id {
                item.status = MediaLoadStatus::Ready;
                true
            } else {
                false
            }
        } else {
            false
        }
    };
    if !updated {
        return Ok(false);
    }
    let _ = win.eval("window.__SNACK_MEDIA_REFRESH__ && window.__SNACK_MEDIA_REFRESH__();");
    Ok(true)
}

#[cfg(not(target_os = "macos"))]
fn fail_native_viewer(app: &AppHandle, request_id: u64, message: &'static str) {
    crate::logging::write_app_log(
        app,
        "warn",
        "media-preview",
        "Native media preview transitioned to error state",
        Some(&serde_json::json!({ "requestId": request_id, "message": message })),
    );
    let updated = {
        let Some(state) = app.try_state::<MediaPreviewState>() else {
            return;
        };
        let mut active = state.active.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(item) = active.as_mut() {
            if item.request_id == request_id {
                item.status = MediaLoadStatus::Error(message.to_string());
                true
            } else {
                false
            }
        } else {
            false
        }
    };
    if updated {
        if let Some(win) = app.get_webview_window(MEDIA_PREVIEW_WINDOW_LABEL) {
            let _ = win.eval("window.__SNACK_MEDIA_REFRESH__ && window.__SNACK_MEDIA_REFRESH__();");
        }
    }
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
        if should_remove_preview_folder(item.owned_temp, item.opened_externally) {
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
    if item.status != MediaLoadStatus::Ready {
        return text_response(404, "not found");
    }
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
    let (gallery_index, gallery_length) = app
        .try_state::<MediaPreviewState>()
        .map(|state| {
            let index = *state.gallery_index.lock().unwrap_or_else(|error| error.into_inner());
            let length = state
                .gallery
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .as_ref()
                .map_or(1, Vec::len);
            (index, length)
        })
        .unwrap_or((0, 0));
    let can_add_custom_emoji = app
        .try_state::<MediaPreviewState>()
        .is_some_and(|state| state.can_add_custom_emoji.load(Ordering::SeqCst));
    let item = app
        .try_state::<MediaPreviewState>()
        .and_then(|state| state.active.lock().ok().and_then(|guard| guard.clone()));
    Ok(match item {
        Some(item) => match item.status {
            MediaLoadStatus::Loading => MediaPreviewWindowState {
                status: "loading",
                request_id: item.request_id,
                media_url: None,
                error_message: None,
                is_video: item.is_video,
                can_add_custom_emoji: can_add_custom_emoji && !item.is_video,
                gallery_index,
                gallery_length,
                labels,
            },
            MediaLoadStatus::Ready => MediaPreviewWindowState {
                status: "ready",
                request_id: item.request_id,
                media_url: Some(media_url_for_version(item.version)),
                error_message: None,
                is_video: item.is_video,
                can_add_custom_emoji: can_add_custom_emoji && !item.is_video,
                gallery_index,
                gallery_length,
                labels,
            },
            MediaLoadStatus::Error(message) => MediaPreviewWindowState {
                status: "error",
                request_id: item.request_id,
                media_url: None,
                error_message: Some(message),
                is_video: item.is_video,
                can_add_custom_emoji: false,
                gallery_index,
                gallery_length,
                labels,
            },
        },
        None => MediaPreviewWindowState {
            status: "error",
            request_id: 0,
            media_url: None,
            error_message: None,
            is_video: false,
            can_add_custom_emoji: false,
            gallery_index: 0,
            gallery_length: 0,
            labels,
        },
    })
}

#[tauri::command]
pub(crate) async fn media_preview_navigate(
    app: AppHandle,
    window: WebviewWindow,
    direction: i32,
) -> Result<(), String> {
    if window.label() != MEDIA_PREVIEW_WINDOW_LABEL {
        return Err("unauthorized".into());
    }
    navigate_gallery(&app, direction, None).await
}

async fn navigate_gallery(
    app: &AppHandle,
    direction: i32,
    source_label_override: Option<String>,
) -> Result<(), String> {
    let (items, next_index, source_label, preview_id) = {
        let state = app.state::<MediaPreviewState>();
        let items = state
            .gallery
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .ok_or("gallery unavailable")?;
        let current = *state
            .gallery_index
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(next) = next_gallery_index(current, direction, items.len()) else {
            return Ok(());
        };
        let source_label = source_label_override
            .or_else(|| {
                state
                    .active
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .as_ref()
                    .map(|item| item.source_label.clone())
            })
            .ok_or("preview unavailable")?;
        let preview_id = state
            .session_preview_id
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        (items, next, source_label, preview_id)
    };
    let source_window = app
        .get_webview_window(&source_label)
        .ok_or("source window unavailable")?;
    let request = items[next_index]
        .clone()
        .into_request(items.clone(), next_index);
    preview_with_resize(
        app.clone(),
        source_window.clone(),
        request,
        false,
        preview_id,
    )
    .await?;
    prefetch_neighbors(&app, &source_window, &items, next_index);
    Ok(())
}

#[tauri::command]
pub(crate) fn media_preview_report_dimensions(
    app: AppHandle,
    window: WebviewWindow,
    request_id: u64,
    width: u32,
    height: u32,
) -> Result<(), String> {
    if window.label() != MEDIA_PREVIEW_WINDOW_LABEL {
        return Err("unauthorized".into());
    }
    let Some(actual) = normalize_hint_size(Some(width), Some(height)) else {
        return Ok(());
    };
    #[cfg(not(target_os = "macos"))]
    {
        let (should_resize, source_label, programmatic_move) = {
            let state = app.state::<MediaPreviewState>();
            let mut active = state.active.lock().unwrap_or_else(|e| e.into_inner());
            let Some(item) = active.as_mut() else {
                return Ok(());
            };
            if item.request_id != request_id || item.resized_for_actual {
                return Ok(());
            }
            let matches_hint = item.hint_size.is_some_and(|(hw, hh)| {
                hw.abs_diff(actual.0) <= 2 && hh.abs_diff(actual.1) <= 2
            });
            item.resized_for_actual = true;
            (
                !matches_hint,
                item.source_label.clone(),
                Arc::clone(&state.programmatic_move),
            )
        };
        if should_resize {
            let source = app.get_webview_window(&source_label);
            crate::window_state::media_preview_resize_keeping_center(
                &app,
                &window,
                source.as_ref(),
                with_toolbar_height(Some(actual)),
                &programmatic_move,
            );
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = (app, request_id, actual);
    }
    Ok(())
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
    if item.status != MediaLoadStatus::Ready {
        return Err("media not ready".into());
    }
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
        if item.status != MediaLoadStatus::Ready {
            return Err("media not ready".into());
        }
        item.opened_externally = true;
        item.path.clone()
    };
    crate::platform::open_path(&path)
}

#[tauri::command]
pub(crate) async fn media_preview_add_custom_emoji(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<crate::custom_emoji::UploadCustomEmojiResult, String> {
    if window.label() != MEDIA_PREVIEW_WINDOW_LABEL {
        return Err("unauthorized".into());
    }
    let (item, allowed) = {
        let state = app.state::<MediaPreviewState>();
        let allowed = state.can_add_custom_emoji.load(Ordering::SeqCst);
        let item = state
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        (item, allowed)
    };
    if !allowed {
        return Err("forbidden".into());
    }
    let item = item.ok_or("no active media")?;
    if item.is_video || item.status != MediaLoadStatus::Ready {
        return Err("image not ready".into());
    }
    let source = app
        .get_webview_window(&item.source_label)
        .ok_or("source unavailable")?;
    crate::custom_emoji::add_custom_emoji_from_local_path(&app, &source, item.path, item.filename)
        .await
}

#[tauri::command]
pub(crate) fn media_preview_close(
    app: AppHandle,
    window: WebviewWindow,
    dock: Option<bool>,
) -> Result<(), String> {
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
        dock_to_source(&source, &item.preview_id, current_gallery_index(&app))?;
    }
    window.close().map_err(|_| "failed to close preview".into())
}

fn parse_data_image_header(raw: &str) -> Result<(&'static str, String), String> {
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
    Ok((ext, mime))
}

fn decode_data_image_url(raw: &str) -> Result<(&'static str, String, Vec<u8>), String> {
    let (ext, mime) = parse_data_image_header(raw)?;
    let (_, payload) = raw
        .strip_prefix("data:")
        .and_then(|rest| rest.split_once(','))
        .ok_or("INVALID_PREVIEW_DATA_URL")?;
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
    let seq = PREVIEW_FOLDER_SEQ.fetch_add(1, Ordering::Relaxed);
    let folder = root.join(format!("{}-{id}-{seq}", std::process::id()));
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

/// 本次加载的 URL 是否就是 blake3 对应的原图（只有这种情况才能把下载结果按该 hash 入缓存）。
fn targets_original_content(request: &MediaPreviewRequest, primary_url: &str) -> bool {
    let non_empty = |v: &Option<String>| {
        v.as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    match non_empty(&request.original_url) {
        Some(original) => original == primary_url,
        None => non_empty(&request.preview_url).is_none() && primary_url == request.url.trim(),
    }
}

/// 后台预取相邻图片原图进消息多媒体缓存（视频体积大，不预取）；已缓存时 resolve_media 直接命中返回。
fn prefetch_neighbors(
    app: &AppHandle,
    window: &WebviewWindow,
    items: &[MediaPreviewItem],
    index: usize,
) {
    let Ok(current_url) = window.url() else {
        return;
    };
    for neighbor in [index.checked_sub(1), index.checked_add(1)].into_iter().flatten() {
        let Some(item) = items.get(neighbor) else {
            continue;
        };
        if item.kind != MediaKind::Image {
            continue;
        }
        let Some(hash) = item
            .blake3
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .map(str::to_owned)
        else {
            continue;
        };
        let req = item.clone().into_request(Vec::new(), 0);
        let (primary, _) = resolve_preferred_preview_url(&req);
        if primary.starts_with("data:") || !targets_original_content(&req, primary) {
            continue;
        }
        let Ok(abs) = resolve_snack_file_url(&current_url, primary) else {
            continue;
        };
        if abs.origin() != current_url.origin() || ensure_supported_file_endpoint(&abs).is_err() {
            continue;
        }
        let Ok((resolved_url, cookie_token)) =
            crate::msgdb::media::resolve_remote_download_auth(window, abs.as_str())
        else {
            continue;
        };
        let mime = req.mime_type.clone();
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            let (Some(cache), Some(db)) = (
                app.try_state::<crate::msgdb::media::MediaCacheManager>(),
                app.try_state::<crate::msgdb::MsgDbManager>(),
            ) else {
                return;
            };
            let Some(scope) = cache.active_scope() else {
                return;
            };
            let _ = cache
                .resolve_media(&db, &scope, &hash, "image", &resolved_url, mime.as_deref(), cookie_token)
                .await;
        });
    }
}

async fn lookup_preview_cache(app: &AppHandle, hash: &str, kind: &str) -> Option<PathBuf> {
    let cache = app.try_state::<crate::msgdb::media::MediaCacheManager>()?;
    let db = app.try_state::<crate::msgdb::MsgDbManager>()?;
    let scope = cache.active_scope()?;
    cache.lookup_cached_path(&db, &scope, hash, kind).await
}

async fn import_preview_into_cache(app: &AppHandle, hash: &str, kind: &str, file: &Path) {
    let (Some(cache), Some(db)) = (
        app.try_state::<crate::msgdb::media::MediaCacheManager>(),
        app.try_state::<crate::msgdb::MsgDbManager>(),
    ) else {
        return;
    };
    let (Some(scope), Some(path)) = (cache.active_scope(), file.to_str()) else {
        return;
    };
    let _ = cache.import_local(&db, &scope, hash, kind, path, None).await;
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
            blake3: None,
            width: None,
            height: None,
            items: Vec::new(),
            initial_index: 0,
            can_add_custom_emoji: false,
        }
    }

    #[test]
    fn cache_import_only_when_loading_original_content() {
        // 原图就绪：primary 为 original_url → 可按 blake3 入缓存
        let r = req("/u", Some("/orig"), Some("/prev"), Some("ready"));
        let (primary, _) = resolve_preferred_preview_url(&r);
        assert!(targets_original_content(&r, primary));
        // 原图未就绪：primary 为预览图 → 禁止入缓存
        let r = req("/u", Some("/orig"), Some("/prev"), Some("pending"));
        let (primary, _) = resolve_preferred_preview_url(&r);
        assert!(!targets_original_content(&r, primary));
        // 无 original/preview：url 即原图
        let r = req("/u", None, None, None);
        let (primary, _) = resolve_preferred_preview_url(&r);
        assert!(targets_original_content(&r, primary));
        // 仅有 preview_url：不能确认是原图
        let r = req("/u", None, Some("/prev"), None);
        let (primary, _) = resolve_preferred_preview_url(&r);
        assert!(!targets_original_content(&r, primary));
    }

    #[test]
    fn gallery_item_blake3_survives_into_request() {
        let payload = serde_json::json!({
            "url": "/a", "filename": "a.png", "kind": "image",
            "items": [
                { "kind": "image", "url": "/a", "filename": "a.png", "blake3": "h1" },
                { "kind": "image", "url": "/b", "filename": "b.png", "blake3": "h2" }
            ],
            "initialIndex": 1
        });
        let request: MediaPreviewRequest = serde_json::from_value(payload).unwrap();
        let items = request.items.clone();
        let active = items[1].clone().into_request(items, 1);
        assert_eq!(active.blake3.as_deref(), Some("h2"));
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

async fn download(
    path: &Path,
    url: tauri::Url,
    token: &str,
    limit: u64,
    app: &AppHandle,
    request_id: u64,
) -> Result<(), String> {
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
    if !is_request_current(app, request_id) {
        return Err("PREVIEW_CANCELLED".into());
    }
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
        if !is_request_current(app, request_id) {
            return Err("PREVIEW_CANCELLED".into());
        }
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
    fn gallery_navigation_stops_at_both_ends_and_moves_one_item() {
        assert_eq!(next_gallery_index(0, -1, 3), None);
        assert_eq!(next_gallery_index(0, 1, 3), Some(1));
        assert_eq!(next_gallery_index(2, 1, 3), None);
        assert_eq!(next_gallery_index(2, -1, 3), Some(1));
        assert_eq!(next_gallery_index(0, 1, 0), None);
    }

    #[test]
    fn normalizes_image_items_mislabeled_as_video() {
        assert_eq!(
            normalize_media_kind(MediaKind::Video, "photo.png", Some("image/png")),
            MediaKind::Image
        );
        assert_eq!(
            normalize_media_kind(MediaKind::Video, "photo.JPG", None),
            MediaKind::Image
        );
        assert_eq!(
            normalize_media_kind(MediaKind::Video, "raw", Some("image/webp; charset=utf-8")),
            MediaKind::Image
        );
        assert_eq!(
            normalize_media_kind(MediaKind::Video, "clip.mp4", Some("video/mp4")),
            MediaKind::Video
        );
        assert_eq!(
            normalize_media_kind(MediaKind::Video, "clip.mov", None),
            MediaKind::Video
        );
        assert_eq!(
            normalize_media_kind(MediaKind::Image, "photo.png", Some("image/png")),
            MediaKind::Image
        );
    }

    #[test]
    fn builds_dock_event_script_preserving_string_detail_and_optional_gallery_index() {
        let single = build_dock_event_script("preview-1", None).unwrap();
        assert!(single.contains("detail:\"preview-1\""));
        assert!(!single.contains("galleryIndex"));

        let gallery = build_dock_event_script("preview-1", Some(2)).unwrap();
        assert!(gallery.contains("detail:\"preview-1\""));
        assert!(gallery.contains("e.galleryIndex=2"));

        assert!(build_dock_event_script("", None).is_err());
    }

    #[test]
    fn cached_preview_files_are_never_removed_with_preview_folders() {
        assert!(should_remove_preview_folder(true, false));
        assert!(!should_remove_preview_folder(false, false));
        assert!(!should_remove_preview_folder(true, true));
        assert!(!should_remove_preview_folder(false, true));
    }

    #[test]
    fn deserializes_media_preview_request_with_and_without_dimensions() {
        let legacy: MediaPreviewRequest = serde_json::from_value(serde_json::json!({
            "url": "/api/snack/files/1/content",
            "filename": "photo.png",
            "kind": "image"
        }))
        .unwrap();
        assert_eq!(legacy.width, None);
        assert_eq!(legacy.height, None);
        assert_eq!(normalize_hint_size(legacy.width, legacy.height), None);

        let sized: MediaPreviewRequest = serde_json::from_value(serde_json::json!({
            "url": "/api/snack/files/2/content",
            "filename": "clip.mp4",
            "kind": "video",
            "width": 1920,
            "height": 1080
        }))
        .unwrap();
        assert_eq!(
            normalize_hint_size(sized.width, sized.height),
            Some((1920, 1080))
        );
        assert_eq!(normalize_hint_size(Some(0), Some(1080)), None);
        assert_eq!(normalize_hint_size(Some(70_000), Some(1080)), None);
    }

    #[test]
    fn deserializes_mixed_gallery_payload_and_clamps_initial_index_at_dispatch() {
        let request: MediaPreviewRequest = serde_json::from_value(serde_json::json!({
            "url": "/api/snack/files/2/content",
            "filename": "clip.mp4",
            "kind": "video",
            "initialIndex": 1,
            "items": [
                { "kind": "image", "url": "/api/snack/files/1/content", "filename": "photo.png", "thumbnailUrl": "/thumb", "blake3": "hash" },
                { "kind": "video", "url": "/api/snack/files/2/content", "filename": "clip.mp4", "posterUrl": "/poster" }
            ]
        }))
        .unwrap();
        assert_eq!(request.items.len(), 2);
        assert_eq!(request.initial_index, 1);
        assert_eq!(request.items[0].kind, MediaKind::Image);
        assert_eq!(request.items[1].kind, MediaKind::Video);
    }

    #[test]
    fn slices_oversized_gallery_around_initial_index() {
        let make_item = |i: usize| MediaPreviewItem {
            url: format!("/api/snack/files/{i}/content"),
            filename: format!("img-{i}.png"),
            kind: MediaKind::Image,
            mime_type: None,
            original_url: None,
            preview_url: None,
            original_state: None,
            local_path: None,
            blake3: None,
            width: None,
            height: None,
        };
        let items: Vec<_> = (0..260).map(make_item).collect();
        let (sliced, idx) = slice_gallery_window(items, 210, 200);
        assert_eq!(sliced.len(), 200);
        assert_eq!(sliced[idx].filename, "img-210.png");

        let items_start: Vec<_> = (0..260).map(make_item).collect();
        let (sliced_start, idx_start) = slice_gallery_window(items_start, 5, 200);
        assert_eq!(sliced_start.len(), 200);
        assert_eq!(idx_start, 5);
        assert_eq!(sliced_start[idx_start].filename, "img-5.png");
    }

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
            request_id: 1,
            status: MediaLoadStatus::Ready,
            hint_size: None,
            resized_for_actual: false,
            opened_externally: false,
            owned_temp: true,
            preview_id: "test-preview".into(),
            source_label: "main".into(),
        };
        let second_item = ActiveMediaItem {
            path: second.path().to_path_buf(),
            filename: "second.mp4".into(),
            mime: "video/mp4".into(),
            is_video: true,
            version: 2,
            request_id: 2,
            status: MediaLoadStatus::Ready,
            hint_size: None,
            resized_for_actual: false,
            opened_externally: false,
            owned_temp: true,
            preview_id: "test-preview".into(),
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

        let v1_ok = serve_media_request(Some(&first_item), &make_range_request("/media?v=1"));
        assert_eq!(v1_ok.status(), 206);
        assert_eq!(v1_ok.body().as_slice(), b"FIRST");

        let stale_v1 = serve_media_request(Some(&second_item), &make_range_request("/media?v=1"));
        assert_eq!(stale_v1.status(), 404);

        let missing_version = serve_media_request(Some(&second_item), &make_range_request("/media"));
        assert_eq!(missing_version.status(), 404);
        let invalid_version =
            serve_media_request(Some(&second_item), &make_range_request("/media?v=abc"));
        assert_eq!(invalid_version.status(), 404);

        let v2_ok = serve_media_request(Some(&second_item), &make_range_request("/media?v=2"));
        assert_eq!(v2_ok.status(), 206);
        assert_eq!(v2_ok.body().as_slice(), b"SECON");
    }
}
