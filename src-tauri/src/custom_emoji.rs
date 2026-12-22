//! Custom emoji image inspection, lossy compression (<= 1MB), and animated WebP -> APNG transcoding.
//!
//! Uses bundled `ffmpeg` (`resources/chat-video/ffmpeg`) for animated transcoding/compression
//! and `xcap::image` fallback for static image resizing when ffmpeg is unavailable.

use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use reqwest::header::{CONTENT_TYPE, COOKIE};
use serde::{Deserialize, Serialize};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tauri::{AppHandle, Emitter, Manager, WebviewWindow};
use tempfile::TempDir;

use crate::download::{read_auth_token_cookie, resolve_snack_file_url};

pub(crate) const CUSTOM_EMOJI_MAX_BYTES: usize = 1024 * 1024;
pub(crate) const CUSTOM_EMOJI_ADDED_EVENT: &str = "snack-custom-emoji-added";
const MAX_SOURCE_IMAGE_BYTES: usize = 25 * 1024 * 1024;
const STATIC_MAX_SIDE: u32 = 360;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SniffedImageFormat {
    StaticPng,
    Apng,
    StaticJpeg,
    Gif,
    StaticWebp,
    AnimatedWebp,
    Unknown,
}

impl SniffedImageFormat {
    pub(crate) fn mime_type(self) -> &'static str {
        match self {
            Self::StaticPng => "image/png",
            Self::Apng => "image/apng",
            Self::StaticJpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::StaticWebp => "image/webp",
            Self::AnimatedWebp => "image/webp",
            Self::Unknown => "application/octet-stream",
        }
    }

    pub(crate) fn extension(self) -> &'static str {
        match self {
            Self::StaticPng | Self::Apng => "png",
            Self::StaticJpeg => "jpg",
            Self::Gif => "gif",
            Self::StaticWebp | Self::AnimatedWebp => "webp",
            Self::Unknown => "bin",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PrepareCustomEmojiRequest {
    #[serde(default)]
    pub(crate) url: Option<String>,
    #[serde(default)]
    pub(crate) filename: Option<String>,
    #[serde(default)]
    pub(crate) blake3: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PreparedCustomEmojiPayload {
    pub(crate) base64: String,
    pub(crate) mime_type: String,
    pub(crate) filename: String,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) size_bytes: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct PreparedEmojiBytes {
    pub(crate) bytes: Vec<u8>,
    pub(crate) mime_type: &'static str,
    pub(crate) filename: String,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UploadCustomEmojiResult {
    pub(crate) duplicated: bool,
}

pub(crate) fn sniff_image_format(bytes: &[u8]) -> SniffedImageFormat {
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        return if is_apng(bytes) {
            SniffedImageFormat::Apng
        } else {
            SniffedImageFormat::StaticPng
        };
    }
    if bytes.len() >= 3 && bytes[0] == 0xff && bytes[1] == 0xd8 && bytes[2] == 0xff {
        return SniffedImageFormat::StaticJpeg;
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return SniffedImageFormat::Gif;
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return if is_animated_webp(bytes) {
            SniffedImageFormat::AnimatedWebp
        } else {
            SniffedImageFormat::StaticWebp
        };
    }
    SniffedImageFormat::Unknown
}

fn is_apng(bytes: &[u8]) -> bool {
    let mut offset = 8usize;
    while offset + 8 <= bytes.len() {
        let len = u32::from_be_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ]) as usize;
        let chunk_type = &bytes[offset + 4..offset + 8];
        if chunk_type == b"acTL" {
            return true;
        }
        if chunk_type == b"IDAT" || chunk_type == b"IEND" {
            return false;
        }
        match offset.checked_add(12).and_then(|v| v.checked_add(len)) {
            Some(next) if next > offset => offset = next,
            _ => break,
        }
    }
    false
}

fn is_animated_webp(bytes: &[u8]) -> bool {
    let mut offset = 12usize;
    while offset + 8 <= bytes.len() {
        let chunk_type = &bytes[offset..offset + 4];
        let chunk_size = u32::from_le_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]) as usize;
        if chunk_type == b"ANIM" {
            return true;
        }
        if chunk_type == b"VP8X" && offset + 9 <= bytes.len() && (bytes[offset + 8] & 0x02) != 0 {
            return true;
        }
        let padded = chunk_size.saturating_add(chunk_size % 2);
        match offset.checked_add(8).and_then(|v| v.checked_add(padded)) {
            Some(next) if next > offset => offset = next,
            _ => break,
        }
    }
    false
}

fn probe_dimensions_from_bytes(bytes: &[u8]) -> Option<(u32, u32)> {
    if let Ok(reader) = xcap::image::ImageReader::new(Cursor::new(bytes)).with_guessed_format() {
        if let Ok((w, h)) = reader.into_dimensions() {
            if w > 0 && h > 0 {
                return Some((w, h));
            }
        }
    }
    // Fast PNG IHDR fallback
    if bytes.len() >= 24 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" && &bytes[12..16] == b"IHDR" {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    // Fast GIF logical screen descriptor fallback
    if bytes.len() >= 10 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        let w = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
        let h = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    None
}

fn resolve_ffmpeg_binary(app: &AppHandle) -> Option<PathBuf> {
    let exe_name = format!("ffmpeg{}", std::env::consts::EXE_SUFFIX);
    if let Ok(resource_dir) = app.path().resource_dir() {
        let bundled = resource_dir.join("chat-video").join(&exe_name);
        if bundled.is_file() {
            return Some(bundled);
        }
    }
    // Dev fallback: look for ffmpeg in PATH
    Some(PathBuf::from(exe_name))
}

fn run_ffmpeg(ffmpeg: &Path, args: &[String]) -> Result<(), String> {
    let mut cmd = Command::new(ffmpeg);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let output = cmd
        .output()
        .map_err(|e| format!("Failed to launch ffmpeg: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(format!("ffmpeg exited with error: {}", stderr.trim()))
    }
}

fn replace_extension(filename: &str, ext: &str) -> String {
    let stem = Path::new(filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("emoji");
    format!("{stem}.{ext}")
}

fn try_encode_apng_ladder(
    ffmpeg: &Path,
    input_path: &Path,
    temp_dir: &Path,
    base_filename: &str,
) -> Result<PreparedEmojiBytes, String> {
    let ladder: &[(u32, u32)] = &[
        (320, 15),
        (240, 12),
        (200, 10),
        (160, 8),
        (128, 6),
        (96, 5),
    ];
    for (idx, (max_side, fps)) in ladder.iter().enumerate() {
        let out_path = temp_dir.join(format!("out_apng_{idx}.png"));
        let vf = format!(
            "scale='min({max_side},iw)':'min({max_side},ih)':force_original_aspect_ratio=decrease,fps={fps}"
        );
        let args = vec![
            "-y".to_string(),
            "-i".to_string(),
            input_path.to_string_lossy().into_owned(),
            "-vf".to_string(),
            vf,
            "-f".to_string(),
            "apng".to_string(),
            "-plays".to_string(),
            "0".to_string(),
            out_path.to_string_lossy().into_owned(),
        ];
        if run_ffmpeg(ffmpeg, &args).is_ok() {
            if let Ok(bytes) = std::fs::read(&out_path) {
                if !bytes.is_empty() && bytes.len() <= CUSTOM_EMOJI_MAX_BYTES {
                    let (w, h) = probe_dimensions_from_bytes(&bytes).unwrap_or((*max_side, *max_side));
                    let mime = match sniff_image_format(&bytes) {
                        SniffedImageFormat::Apng => "image/apng",
                        _ => "image/png",
                    };
                    return Ok(PreparedEmojiBytes {
                        bytes,
                        mime_type: mime,
                        filename: replace_extension(base_filename, "png"),
                        width: w,
                        height: h,
                    });
                }
            }
        }
    }
    Err("Animated emoji exceeds 1MB after stepped compression".to_string())
}

fn try_encode_gif_ladder(
    ffmpeg: &Path,
    input_path: &Path,
    temp_dir: &Path,
    base_filename: &str,
) -> Result<PreparedEmojiBytes, String> {
    let ladder: &[(u32, u32)] = &[
        (320, 15),
        (240, 12),
        (200, 10),
        (160, 8),
        (128, 6),
        (96, 5),
    ];
    for (idx, (max_side, fps)) in ladder.iter().enumerate() {
        let out_path = temp_dir.join(format!("out_gif_{idx}.gif"));
        let vf = format!(
            "scale='min({max_side},iw)':'min({max_side},ih)':force_original_aspect_ratio=decrease,fps={fps},split[s0][s1];[s0]palettegen=max_colors=128[p];[s1][p]paletteuse=dither=bayer"
        );
        let args = vec![
            "-y".to_string(),
            "-i".to_string(),
            input_path.to_string_lossy().into_owned(),
            "-vf".to_string(),
            vf,
            out_path.to_string_lossy().into_owned(),
        ];
        if run_ffmpeg(ffmpeg, &args).is_ok() {
            if let Ok(bytes) = std::fs::read(&out_path) {
                if !bytes.is_empty() && bytes.len() <= CUSTOM_EMOJI_MAX_BYTES {
                    let (w, h) = probe_dimensions_from_bytes(&bytes).unwrap_or((*max_side, *max_side));
                    return Ok(PreparedEmojiBytes {
                        bytes,
                        mime_type: "image/gif",
                        filename: replace_extension(base_filename, "gif"),
                        width: w,
                        height: h,
                    });
                }
            }
        }
    }
    Err("GIF emoji exceeds 1MB after stepped compression".to_string())
}

fn compress_static_with_image_crate(
    raw_bytes: &[u8],
    base_filename: &str,
) -> Result<PreparedEmojiBytes, String> {
    let decoded = xcap::image::load_from_memory(raw_bytes)
        .map_err(|e| format!("Failed to decode static image: {e}"))?;
    let has_alpha = decoded.color().has_alpha();
    let sides = [STATIC_MAX_SIDE, 300, 240, 180, 128];

    for max_side in sides {
        let resized = if decoded.width() > max_side || decoded.height() > max_side {
            decoded.resize(max_side, max_side, xcap::image::imageops::FilterType::Lanczos3)
        } else {
            decoded.clone()
        };
        if has_alpha {
            let mut png_out = Vec::new();
            if resized
                .write_to(&mut Cursor::new(&mut png_out), xcap::image::ImageFormat::Png)
                .is_ok()
                && !png_out.is_empty()
                && png_out.len() <= CUSTOM_EMOJI_MAX_BYTES
            {
                return Ok(PreparedEmojiBytes {
                    bytes: png_out,
                    mime_type: "image/png",
                    filename: replace_extension(base_filename, "png"),
                    width: resized.width(),
                    height: resized.height(),
                });
            }
        }
        let mut jpeg_out = Vec::new();
        let rgb = resized.to_rgb8();
        if rgb
            .write_to(&mut Cursor::new(&mut jpeg_out), xcap::image::ImageFormat::Jpeg)
            .is_ok()
            && !jpeg_out.is_empty()
            && jpeg_out.len() <= CUSTOM_EMOJI_MAX_BYTES
        {
            return Ok(PreparedEmojiBytes {
                bytes: jpeg_out,
                mime_type: "image/jpeg",
                filename: replace_extension(base_filename, "jpg"),
                width: resized.width(),
                height: resized.height(),
            });
        }
    }
    Err("Static emoji exceeds 1MB after compression".to_string())
}

fn try_compress_static_with_ffmpeg(
    ffmpeg: &Path,
    input_path: &Path,
    temp_dir: &Path,
    base_filename: &str,
    prefer_png: bool,
) -> Result<PreparedEmojiBytes, String> {
    let sides = [STATIC_MAX_SIDE, 300, 240, 180, 128];
    for (idx, max_side) in sides.iter().enumerate() {
        let vf = format!(
            "scale='min({max_side},iw)':'min({max_side},ih)':force_original_aspect_ratio=decrease"
        );
        if prefer_png {
            let out_png = temp_dir.join(format!("static_{idx}.png"));
            let args = vec![
                "-y".to_string(),
                "-i".to_string(),
                input_path.to_string_lossy().into_owned(),
                "-frames:v".to_string(),
                "1".to_string(),
                "-vf".to_string(),
                vf.clone(),
                out_png.to_string_lossy().into_owned(),
            ];
            if run_ffmpeg(ffmpeg, &args).is_ok() {
                if let Ok(bytes) = std::fs::read(&out_png) {
                    if !bytes.is_empty() && bytes.len() <= CUSTOM_EMOJI_MAX_BYTES {
                        let (w, h) = probe_dimensions_from_bytes(&bytes).unwrap_or((*max_side, *max_side));
                        return Ok(PreparedEmojiBytes {
                            bytes,
                            mime_type: "image/png",
                            filename: replace_extension(base_filename, "png"),
                            width: w,
                            height: h,
                        });
                    }
                }
            }
        }
        for q in [5u8, 8, 12, 18] {
            let out_jpg = temp_dir.join(format!("static_{idx}_q{q}.jpg"));
            let args = vec![
                "-y".to_string(),
                "-i".to_string(),
                input_path.to_string_lossy().into_owned(),
                "-frames:v".to_string(),
                "1".to_string(),
                "-vf".to_string(),
                vf.clone(),
                "-q:v".to_string(),
                q.to_string(),
                out_jpg.to_string_lossy().into_owned(),
            ];
            if run_ffmpeg(ffmpeg, &args).is_ok() {
                if let Ok(bytes) = std::fs::read(&out_jpg) {
                    if !bytes.is_empty() && bytes.len() <= CUSTOM_EMOJI_MAX_BYTES {
                        let (w, h) = probe_dimensions_from_bytes(&bytes).unwrap_or((*max_side, *max_side));
                        return Ok(PreparedEmojiBytes {
                            bytes,
                            mime_type: "image/jpeg",
                            filename: replace_extension(base_filename, "jpg"),
                            width: w,
                            height: h,
                        });
                    }
                }
            }
        }
    }
    Err("Static emoji exceeds 1MB after ffmpeg compression".to_string())
}

/// Core compression & WebP->APNG transcoding pipeline (testable without Tauri runtime).
pub(crate) fn prepare_custom_emoji_bytes(
    ffmpeg: Option<&Path>,
    raw_bytes: &[u8],
    original_filename: &str,
) -> Result<PreparedEmojiBytes, String> {
    if raw_bytes.is_empty() {
        return Err("Empty image data".to_string());
    }
    if raw_bytes.len() > MAX_SOURCE_IMAGE_BYTES {
        return Err("Source image is too large".to_string());
    }

    let format = sniff_image_format(raw_bytes);
    let dims = probe_dimensions_from_bytes(raw_bytes);

    // Passthrough when already valid format (NOT animated WebP), <= 1MB, and <= 360px.
    let fits_directly = matches!(
        format,
        SniffedImageFormat::StaticPng
            | SniffedImageFormat::StaticJpeg
            | SniffedImageFormat::StaticWebp
            | SniffedImageFormat::Apng
            | SniffedImageFormat::Gif
    ) && raw_bytes.len() <= CUSTOM_EMOJI_MAX_BYTES
        && dims.is_some_and(|(w, h)| w <= STATIC_MAX_SIDE && h <= STATIC_MAX_SIDE);

    if fits_directly {
        let (w, h) = dims.unwrap_or((128, 128));
        return Ok(PreparedEmojiBytes {
            bytes: raw_bytes.to_vec(),
            mime_type: format.mime_type(),
            filename: replace_extension(original_filename, format.extension()),
            width: w,
            height: h,
        });
    }

    let temp_dir = TempDir::new().map_err(|e| format!("Failed to create temp dir: {e}"))?;
    let input_path = temp_dir
        .path()
        .join(format!("source.{}", format.extension()));
    std::fs::write(&input_path, raw_bytes)
        .map_err(|e| format!("Failed to write source image: {e}"))?;

    match format {
        SniffedImageFormat::AnimatedWebp => {
            let ffmpeg = ffmpeg.ok_or_else(|| "FFMPEG_UNAVAILABLE".to_string())?;
            try_encode_apng_ladder(ffmpeg, &input_path, temp_dir.path(), original_filename)
        }
        SniffedImageFormat::Apng => {
            let ffmpeg = ffmpeg.ok_or_else(|| "FFMPEG_UNAVAILABLE".to_string())?;
            try_encode_apng_ladder(ffmpeg, &input_path, temp_dir.path(), original_filename)
        }
        SniffedImageFormat::Gif => {
            let ffmpeg = ffmpeg.ok_or_else(|| "FFMPEG_UNAVAILABLE".to_string())?;
            try_encode_gif_ladder(ffmpeg, &input_path, temp_dir.path(), original_filename)
        }
        SniffedImageFormat::StaticPng
        | SniffedImageFormat::StaticJpeg
        | SniffedImageFormat::StaticWebp
        | SniffedImageFormat::Unknown => {
            // Try fast in-process resize/compress first, then fall back to ffmpeg.
            if let Ok(prepared) = compress_static_with_image_crate(raw_bytes, original_filename) {
                return Ok(prepared);
            }
            if let Some(ffmpeg) = ffmpeg {
                let prefer_png = matches!(format, SniffedImageFormat::StaticPng | SniffedImageFormat::StaticWebp);
                return try_compress_static_with_ffmpeg(
                    ffmpeg,
                    &input_path,
                    temp_dir.path(),
                    original_filename,
                    prefer_png,
                );
            }
            Err("Unable to compress static image".to_string())
        }
    }
}

fn decode_data_image_url(raw: &str) -> Result<Vec<u8>, String> {
    let rest = raw
        .strip_prefix("data:")
        .ok_or_else(|| "Not a data URL".to_string())?;
    let (meta, payload) = rest
        .split_once(',')
        .ok_or_else(|| "Malformed data URL".to_string())?;
    if !meta.to_ascii_lowercase().contains(";base64") {
        return Err("Only base64 image data URLs are supported".to_string());
    }
    let bytes = BASE64_STANDARD
        .decode(payload.trim())
        .map_err(|_| "Invalid base64 data URL".to_string())?;
    if bytes.len() > MAX_SOURCE_IMAGE_BYTES {
        return Err("Source image exceeds size limit".to_string());
    }
    Ok(bytes)
}

async fn load_source_image_bytes(
    app: &AppHandle,
    window: &WebviewWindow,
    request: &PrepareCustomEmojiRequest,
) -> Result<Vec<u8>, String> {
    if let Some(blake3) = request.blake3.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
        if let (Some(cache), Some(db)) = (
            app.try_state::<crate::msgdb::media::MediaCacheManager>(),
            app.try_state::<crate::msgdb::MsgDbManager>(),
        ) {
            if let Some(scope) = cache.active_scope() {
                if let Some(path) = cache.lookup_cached_path(&db, &scope, blake3, "image").await {
                    if let Ok(bytes) = tokio::fs::read(&path).await {
                        if !bytes.is_empty() && bytes.len() <= MAX_SOURCE_IMAGE_BYTES {
                            return Ok(bytes);
                        }
                    }
                }
            }
        }
    }
    let raw_url = request
        .url
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| "Missing image URL".to_string())?;
    if raw_url.starts_with("data:") {
        return decode_data_image_url(raw_url);
    }

    let current_url = window.url().map_err(|_| "WINDOW_URL_UNAVAILABLE".to_string())?;
    let target_url = resolve_snack_file_url(&current_url, raw_url)?;
    let auth_cookie = read_auth_token_cookie(window, current_url).ok();

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;
    let mut req = client.get(target_url);
    if let Some(token) = auth_cookie {
        req = req.header(COOKIE, format!("auth_token={token}"));
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("Failed to fetch image: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("Image fetch failed with status {}", resp.status()));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("Failed to read image body: {e}"))?;
    if bytes.len() > MAX_SOURCE_IMAGE_BYTES {
        return Err("Source image exceeds size limit".to_string());
    }
    Ok(bytes.to_vec())
}

/// Bridge handler: load image, compress/transcode to <= 1MB (WebP anim -> APNG), return base64.
pub(crate) async fn prepare_for_bridge(
    app: AppHandle,
    window: WebviewWindow,
    request: PrepareCustomEmojiRequest,
) -> Result<PreparedCustomEmojiPayload, String> {
    let raw_bytes = load_source_image_bytes(&app, &window, &request).await?;
    let filename = request
        .filename
        .clone()
        .unwrap_or_else(|| "emoji.png".to_string());
    let ffmpeg = resolve_ffmpeg_binary(&app);
    let prepared = tauri::async_runtime::spawn_blocking(move || {
        prepare_custom_emoji_bytes(ffmpeg.as_deref(), &raw_bytes, &filename)
    })
    .await
    .map_err(|_| "EMOJI_WORKER_FAILED".to_string())??;

    Ok(PreparedCustomEmojiPayload {
        size_bytes: prepared.bytes.len(),
        base64: BASE64_STANDARD.encode(&prepared.bytes),
        mime_type: prepared.mime_type.to_string(),
        filename: prepared.filename,
        width: prepared.width,
        height: prepared.height,
    })
}

/// Build a standard RFC 7578 multipart/form-data body without extra reqwest crate features.
fn build_multipart_body(
    boundary: &str,
    field_name: &str,
    filename: &str,
    content_type: &str,
    file_bytes: &[u8],
) -> Vec<u8> {
    let safe_filename = filename.replace('"', "_").replace(['\r', '\n'], "");
    let mut body = Vec::with_capacity(file_bytes.len() + 256);
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"{field_name}\"; filename=\"{safe_filename}\"\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(format!("Content-Type: {content_type}\r\n\r\n").as_bytes());
    body.extend_from_slice(file_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

/// Prepare a local image file and upload directly to `POST /api/snack/emojis/mine`,
/// then notify the main window to refresh its custom emoji panel.
pub(crate) async fn add_custom_emoji_from_local_path(
    app: &AppHandle,
    main_window: &WebviewWindow,
    file_path: PathBuf,
    original_filename: String,
) -> Result<UploadCustomEmojiResult, String> {
    let raw_bytes = tokio::fs::read(&file_path)
        .await
        .map_err(|e| format!("Failed to read image file: {e}"))?;
    let ffmpeg = resolve_ffmpeg_binary(app);
    let prepared = tauri::async_runtime::spawn_blocking(move || {
        prepare_custom_emoji_bytes(ffmpeg.as_deref(), &raw_bytes, &original_filename)
    })
    .await
    .map_err(|_| "EMOJI_WORKER_FAILED".to_string())??;

    let current_url = main_window
        .url()
        .map_err(|_| "WINDOW_URL_UNAVAILABLE".to_string())?;
    let auth_token = read_auth_token_cookie(main_window, current_url.clone())?;
    let upload_url = current_url
        .join("/api/snack/emojis/mine")
        .map_err(|e| format!("Invalid upload URL: {e}"))?;

    let boundary = format!("----SnackEmojiBoundary{}", rand::random::<u64>());
    let body = build_multipart_body(
        &boundary,
        "file",
        &prepared.filename,
        prepared.mime_type,
        &prepared.bytes,
    );

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;

    let response = client
        .post(upload_url)
        .header(COOKIE, format!("auth_token={auth_token}"))
        .header(CONTENT_TYPE, format!("multipart/form-data; boundary={boundary}"))
        .body(body)
        .send()
        .await
        .map_err(|e| format!("Upload request failed: {e}"))?;

    let status = response.status();
    let json: serde_json::Value = response
        .json()
        .await
        .unwrap_or_else(|_| serde_json::json!({}));

    if !status.is_success() || !json.get("success").and_then(|v| v.as_bool()).unwrap_or(false) {
        let desc = json
            .get("desc")
            .and_then(|v| v.as_str())
            .unwrap_or("添加表情失败");
        return Err(desc.to_string());
    }

    let duplicated = json
        .pointer("/data/duplicated")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let _ = main_window.emit(
        CUSTOM_EMOJI_ADDED_EVENT,
        serde_json::json!({ "duplicated": duplicated }),
    );

    Ok(UploadCustomEmojiResult { duplicated })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs_png_apng_jpeg_gif_and_webp_variants() {
        // Static PNG
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend_from_slice(&0u32.to_be_bytes());
        png.extend_from_slice(b"IDAT");
        png.extend_from_slice(&[0u8; 4]);
        assert_eq!(sniff_image_format(&png), SniffedImageFormat::StaticPng);

        // APNG (acTL before IDAT)
        let mut apng = b"\x89PNG\r\n\x1a\n".to_vec();
        apng.extend_from_slice(&8u32.to_be_bytes());
        apng.extend_from_slice(b"acTL");
        apng.extend_from_slice(&[0u8; 12]);
        assert_eq!(sniff_image_format(&apng), SniffedImageFormat::Apng);

        // JPEG
        assert_eq!(
            sniff_image_format(&[0xff, 0xd8, 0xff, 0xe0]),
            SniffedImageFormat::StaticJpeg
        );

        // GIF
        assert_eq!(sniff_image_format(b"GIF89a\x01\x00\x01\x00"), SniffedImageFormat::Gif);

        // Static WebP (VP8X without animation bit)
        let mut static_webp = b"RIFF\x1e\x00\x00\x00WEBPVP8X".to_vec();
        static_webp.extend_from_slice(&10u32.to_le_bytes());
        static_webp.push(0x00); // flags without 0x02
        static_webp.extend_from_slice(&[0u8; 9]);
        assert_eq!(sniff_image_format(&static_webp), SniffedImageFormat::StaticWebp);

        // Animated WebP (VP8X animation bit = 0x02)
        let mut anim_webp = b"RIFF\x1e\x00\x00\x00WEBPVP8X".to_vec();
        anim_webp.extend_from_slice(&10u32.to_le_bytes());
        anim_webp.push(0x02);
        anim_webp.extend_from_slice(&[0u8; 9]);
        assert_eq!(sniff_image_format(&anim_webp), SniffedImageFormat::AnimatedWebp);
    }

    #[test]
    fn resizes_oversized_static_png_to_under_limit() {
        // Generate an 800x600 RGBA image and encode as PNG
        let img = xcap::image::RgbaImage::from_fn(800, 600, |x, y| {
            xcap::image::Rgba([(x % 256) as u8, (y % 256) as u8, 128, 255])
        });
        let mut raw = Vec::new();
        img.write_to(&mut Cursor::new(&mut raw), xcap::image::ImageFormat::Png)
            .unwrap();

        let prepared = prepare_custom_emoji_bytes(None, &raw, "large.png").unwrap();
        assert!(prepared.bytes.len() <= CUSTOM_EMOJI_MAX_BYTES);
        assert!(prepared.width <= STATIC_MAX_SIDE);
        assert!(prepared.height <= STATIC_MAX_SIDE);
        assert_eq!(prepared.filename, "large.png");
    }

    #[test]
    fn builds_valid_multipart_body() {
        let body = build_multipart_body("BOUND", "file", "a\"b.png", "image/png", b"PNGDATA");
        let text = String::from_utf8(body).unwrap();
        assert!(text.contains("--BOUND\r\n"));
        assert!(text.contains("filename=\"a_b.png\""));
        assert!(text.contains("Content-Type: image/png\r\n\r\nPNGDATA\r\n--BOUND--\r\n"));
    }
}
