//! Custom emoji image inspection, lossy compression (<= 1MB), and animated WebP -> APNG transcoding.
//!
//! Runs completely in-process via the `image` (`png`, `jpeg`, `gif`, `webp`) and `png` crates
//! so macOS and Windows builds do not depend on image codecs inside the minimal video-only
//! bundled `ffmpeg` runtime.

use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use image::codecs::gif::{GifDecoder, GifEncoder, Repeat};
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngDecoder;
use image::codecs::webp::WebPDecoder;
use image::imageops::FilterType;
use image::{AnimationDecoder, Delay, DynamicImage, Frame, ImageFormat, ImageReader, RgbaImage};
use reqwest::header::{CONTENT_TYPE, COOKIE};
use serde::{Deserialize, Serialize};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Emitter, Manager, WebviewWindow};

use crate::download::{read_auth_token_cookie, resolve_snack_file_url};

pub(crate) const CUSTOM_EMOJI_MAX_BYTES: usize = 1024 * 1024;
pub(crate) const CUSTOM_EMOJI_ADDED_EVENT: &str = "snack-custom-emoji-added";
const MAX_SOURCE_IMAGE_BYTES: usize = 25 * 1024 * 1024;
const STATIC_MAX_SIDE: u32 = 360;
const SERVER_MAX_EMOJI_SIDE: u32 = 4096;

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

    fn as_label(self) -> &'static str {
        match self {
            Self::StaticPng => "png",
            Self::Apng => "apng",
            Self::StaticJpeg => "jpeg",
            Self::Gif => "gif",
            Self::StaticWebp => "webp",
            Self::AnimatedWebp => "animated_webp",
            Self::Unknown => "unknown",
        }
    }

    fn is_server_uploadable(self) -> bool {
        matches!(
            self,
            Self::StaticPng | Self::Apng | Self::StaticJpeg | Self::Gif | Self::StaticWebp
        )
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
    if let Ok(reader) = ImageReader::new(Cursor::new(bytes)).with_guessed_format() {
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

fn replace_extension(filename: &str, ext: &str) -> String {
    let stem = Path::new(filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("emoji");
    format!("{stem}.{ext}")
}

fn image_has_transparency(img: &DynamicImage) -> bool {
    if !img.color().has_alpha() {
        return false;
    }
    let rgba = img.to_rgba8();
    rgba.pixels().any(|p| p.0[3] < 255)
}

fn encode_png(img: &DynamicImage) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .map_err(|e| format!("Failed to encode PNG: {e}"))?;
    Ok(out)
}

fn encode_jpeg(img: &DynamicImage, quality: u8) -> Result<Vec<u8>, String> {
    let rgb = img.to_rgb8();
    let mut out = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut out, quality);
    encoder
        .encode_image(&rgb)
        .map_err(|e| format!("Failed to encode JPEG: {e}"))?;
    Ok(out)
}

fn compress_static_image(
    raw_bytes: &[u8],
    format: SniffedImageFormat,
    base_filename: &str,
) -> Result<PreparedEmojiBytes, String> {
    let decoded = image::load_from_memory(raw_bytes)
        .map_err(|e| format!("Failed to decode static image ({}): {e}", format.as_label()))?;
    let has_transparency = image_has_transparency(&decoded);
    let prefer_png = has_transparency || matches!(format, SniffedImageFormat::StaticPng);
    let sides = [STATIC_MAX_SIDE, 300, 240, 180, 128];
    let mut last_error: Option<String> = None;

    for max_side in sides {
        let resized = if decoded.width() > max_side || decoded.height() > max_side {
            decoded.resize(max_side, max_side, FilterType::Lanczos3)
        } else {
            decoded.clone()
        };

        let png_candidate = if prefer_png {
            match encode_png(&resized) {
                Ok(bytes) if !bytes.is_empty() && bytes.len() <= CUSTOM_EMOJI_MAX_BYTES => {
                    Some(bytes)
                }
                Ok(_) => None,
                Err(e) => {
                    last_error = Some(e);
                    None
                }
            }
        } else {
            None
        };

        // Transparent images keep PNG whenever it fits under 1MB.
        if has_transparency {
            if let Some(bytes) = png_candidate {
                return Ok(PreparedEmojiBytes {
                    bytes,
                    mime_type: "image/png",
                    filename: replace_extension(base_filename, "png"),
                    width: resized.width(),
                    height: resized.height(),
                });
            }
        }

        // Opaque images try JPEG quality ladder; if source was PNG and PNG is smaller, keep PNG.
        for quality in [85u8, 75, 65, 50] {
            match encode_jpeg(&resized, quality) {
                Ok(jpeg_bytes) if !jpeg_bytes.is_empty() && jpeg_bytes.len() <= CUSTOM_EMOJI_MAX_BYTES => {
                    if let Some(ref png_bytes) = png_candidate {
                        if png_bytes.len() <= jpeg_bytes.len() {
                            return Ok(PreparedEmojiBytes {
                                bytes: png_bytes.clone(),
                                mime_type: "image/png",
                                filename: replace_extension(base_filename, "png"),
                                width: resized.width(),
                                height: resized.height(),
                            });
                        }
                    }
                    return Ok(PreparedEmojiBytes {
                        bytes: jpeg_bytes,
                        mime_type: "image/jpeg",
                        filename: replace_extension(base_filename, "jpg"),
                        width: resized.width(),
                        height: resized.height(),
                    });
                }
                Ok(_) => {}
                Err(e) => {
                    last_error = Some(e);
                }
            }
        }

        if let Some(png_bytes) = png_candidate {
            return Ok(PreparedEmojiBytes {
                bytes: png_bytes,
                mime_type: "image/png",
                filename: replace_extension(base_filename, "png"),
                width: resized.width(),
                height: resized.height(),
            });
        }
    }

    if let Some(err) = last_error {
        return Err(err);
    }
    Err("Static emoji exceeds 1MB after compression".to_string())
}

fn frame_delay_ms(frame: &Frame) -> u32 {
    let (numer, denom) = frame.delay().numer_denom_ms();
    if numer == 0 {
        return 100;
    }
    (numer / denom.max(1)).clamp(20, 60_000)
}

fn scaled_dimensions(width: u32, height: u32, max_side: u32) -> (u32, u32) {
    let w = width.max(1);
    let h = height.max(1);
    if w <= max_side && h <= max_side {
        return (w, h);
    }
    if w >= h {
        let new_h = ((u64::from(h) * u64::from(max_side)) / u64::from(w)).max(1) as u32;
        (max_side, new_h)
    } else {
        let new_w = ((u64::from(w) * u64::from(max_side)) / u64::from(h)).max(1) as u32;
        (new_w, max_side)
    }
}

fn downsample_and_resize_frames(
    frames: &[(RgbaImage, u32)],
    max_side: u32,
    max_fps: u32,
) -> (u32, u32, Vec<(RgbaImage, u32)>) {
    let (src_w, src_h) = frames
        .first()
        .map(|(img, _)| (img.width(), img.height()))
        .unwrap_or((1, 1));
    let (target_w, target_h) = scaled_dimensions(src_w, src_h, max_side);
    let min_interval_ms = (1000 / max_fps.max(1)).max(20);

    let mut out: Vec<(RgbaImage, u32)> = Vec::with_capacity(frames.len());
    for (idx, (img, delay_ms)) in frames.iter().enumerate() {
        if idx > 0 {
            if let Some(prev) = out.last_mut() {
                if prev.1 < min_interval_ms {
                    prev.1 = prev.1.saturating_add(*delay_ms).min(60_000);
                    continue;
                }
            }
        }
        let resized = if img.width() == target_w && img.height() == target_h {
            img.clone()
        } else {
            image::imageops::resize(img, target_w, target_h, FilterType::Triangle)
        };
        out.push((resized, *delay_ms));
    }

    (target_w, target_h, out)
}

fn encode_apng_frames(
    width: u32,
    height: u32,
    frames: &[(RgbaImage, u32)],
) -> Result<Vec<u8>, String> {
    if frames.is_empty() {
        return Err("Animated image contains no frames".to_string());
    }
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Balanced);
        if frames.len() > 1 {
            encoder
                .set_animated(frames.len() as u32, 0)
                .map_err(|e| format!("Failed to configure APNG animation: {e}"))?;
            encoder
                .set_dispose_op(png::DisposeOp::Background)
                .map_err(|e| format!("Failed to configure APNG dispose op: {e}"))?;
            encoder
                .set_blend_op(png::BlendOp::Source)
                .map_err(|e| format!("Failed to configure APNG blend op: {e}"))?;
        }
        let mut writer = encoder
            .write_header()
            .map_err(|e| format!("Failed to write APNG header: {e}"))?;
        for (rgba, delay_ms) in frames {
            if frames.len() > 1 {
                let clamped_delay = (*delay_ms).clamp(20, u16::MAX as u32) as u16;
                writer
                    .set_frame_delay(clamped_delay, 1000)
                    .map_err(|e| format!("Failed to set APNG frame delay: {e}"))?;
            }
            writer
                .write_image_data(rgba.as_raw())
                .map_err(|e| format!("Failed to write APNG frame data: {e}"))?;
        }
        writer
            .finish()
            .map_err(|e| format!("Failed to finalize APNG: {e}"))?;
    }
    Ok(out)
}

fn encode_frames_to_apng_ladder(
    frames: &[(RgbaImage, u32)],
    base_filename: &str,
) -> Result<PreparedEmojiBytes, String> {
    if frames.is_empty() {
        return Err("Animated image contains no frames".to_string());
    }
    let ladder: &[(u32, u32)] = &[
        (320, 15),
        (240, 12),
        (200, 10),
        (160, 8),
        (128, 6),
        (96, 5),
        (72, 4),
    ];
    let mut last_error: Option<String> = None;

    for &(max_side, max_fps) in ladder {
        let (w, h, scaled) = downsample_and_resize_frames(frames, max_side, max_fps);
        match encode_apng_frames(w, h, &scaled) {
            Ok(bytes) if !bytes.is_empty() && bytes.len() <= CUSTOM_EMOJI_MAX_BYTES => {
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
            Ok(_) => {}
            Err(e) => {
                last_error = Some(e);
            }
        }
    }

    if let Some(err) = last_error {
        return Err(err);
    }
    Err("Animated emoji exceeds 1MB after stepped compression".to_string())
}

fn encode_frames_to_gif_ladder(
    frames: &[(RgbaImage, u32)],
    base_filename: &str,
) -> Result<PreparedEmojiBytes, String> {
    if frames.is_empty() {
        return Err("GIF image contains no frames".to_string());
    }
    let ladder: &[(u32, u32)] = &[
        (320, 15),
        (240, 12),
        (200, 10),
        (160, 8),
        (128, 6),
        (96, 5),
        (72, 4),
    ];
    let mut last_error: Option<String> = None;

    for &(max_side, max_fps) in ladder {
        let (w, h, scaled) = downsample_and_resize_frames(frames, max_side, max_fps);
        let mut out = Vec::new();
        let encode_result = (|| -> Result<(), String> {
            let mut encoder = GifEncoder::new_with_speed(&mut out, 10);
            encoder
                .set_repeat(Repeat::Infinite)
                .map_err(|e| format!("Failed to set GIF repeat: {e}"))?;
            let gif_frames = scaled.into_iter().map(|(rgba, delay_ms)| {
                Frame::from_parts(rgba, 0, 0, Delay::from_numer_denom_ms(delay_ms, 1))
            });
            encoder
                .encode_frames(gif_frames)
                .map_err(|e| format!("Failed to encode GIF frames: {e}"))?;
            Ok(())
        })();
        match encode_result {
            Ok(()) if !out.is_empty() && out.len() <= CUSTOM_EMOJI_MAX_BYTES => {
                return Ok(PreparedEmojiBytes {
                    bytes: out,
                    mime_type: "image/gif",
                    filename: replace_extension(base_filename, "gif"),
                    width: w,
                    height: h,
                });
            }
            Ok(()) => {}
            Err(e) => {
                last_error = Some(e);
            }
        }
    }

    if let Some(err) = last_error {
        return Err(err);
    }
    Err("GIF emoji exceeds 1MB after stepped compression".to_string())
}

fn decode_animated_webp_frames(raw_bytes: &[u8]) -> Result<Vec<(RgbaImage, u32)>, String> {
    let decoder = WebPDecoder::new(Cursor::new(raw_bytes))
        .map_err(|e| format!("Failed to decode WebP: {e}"))?;
    let frames = decoder
        .into_frames()
        .collect_frames()
        .map_err(|e| format!("Failed to decode animated WebP frames: {e}"))?;
    Ok(frames
        .into_iter()
        .map(|frame| {
            let delay = frame_delay_ms(&frame);
            (frame.into_buffer(), delay)
        })
        .collect())
}

fn decode_apng_frames(raw_bytes: &[u8]) -> Result<Vec<(RgbaImage, u32)>, String> {
    let decoder = PngDecoder::new(Cursor::new(raw_bytes))
        .map_err(|e| format!("Failed to decode PNG: {e}"))?;
    let apng = decoder
        .apng()
        .map_err(|e| format!("Failed to read APNG stream: {e}"))?;
    let frames = apng
        .into_frames()
        .collect_frames()
        .map_err(|e| format!("Failed to decode APNG frames: {e}"))?;
    Ok(frames
        .into_iter()
        .map(|frame| {
            let delay = frame_delay_ms(&frame);
            (frame.into_buffer(), delay)
        })
        .collect())
}

fn decode_gif_frames(raw_bytes: &[u8]) -> Result<Vec<(RgbaImage, u32)>, String> {
    let decoder = GifDecoder::new(Cursor::new(raw_bytes))
        .map_err(|e| format!("Failed to decode GIF: {e}"))?;
    let frames = decoder
        .into_frames()
        .collect_frames()
        .map_err(|e| format!("Failed to decode GIF frames: {e}"))?;
    Ok(frames
        .into_iter()
        .map(|frame| {
            let delay = frame_delay_ms(&frame);
            (frame.into_buffer(), delay)
        })
        .collect())
}

fn passthrough_original(
    raw_bytes: &[u8],
    format: SniffedImageFormat,
    dims: (u32, u32),
    original_filename: &str,
) -> PreparedEmojiBytes {
    PreparedEmojiBytes {
        bytes: raw_bytes.to_vec(),
        mime_type: format.mime_type(),
        filename: replace_extension(original_filename, format.extension()),
        width: dims.0,
        height: dims.1,
    }
}

/// Core compression & WebP->APNG transcoding pipeline (testable without Tauri runtime).
pub(crate) fn prepare_custom_emoji_bytes(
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

    // Static formats passthrough when <= 1MB and <= 360px.
    let fits_static_directly = matches!(
        format,
        SniffedImageFormat::StaticPng
            | SniffedImageFormat::StaticJpeg
            | SniffedImageFormat::StaticWebp
    ) && raw_bytes.len() <= CUSTOM_EMOJI_MAX_BYTES
        && dims.is_some_and(|(w, h)| w <= STATIC_MAX_SIDE && h <= STATIC_MAX_SIDE);

    if fits_static_directly {
        return Ok(passthrough_original(
            raw_bytes,
            format,
            dims.unwrap_or((128, 128)),
            original_filename,
        ));
    }

    // Animated GIF / APNG passthrough when already <= 1MB and within server side limit (4096px),
    // avoiding unnecessary lossy re-encoding of small animated stickers.
    let fits_animated_directly = matches!(format, SniffedImageFormat::Apng | SniffedImageFormat::Gif)
        && raw_bytes.len() <= CUSTOM_EMOJI_MAX_BYTES
        && dims.is_some_and(|(w, h)| w <= SERVER_MAX_EMOJI_SIDE && h <= SERVER_MAX_EMOJI_SIDE);

    if fits_animated_directly {
        return Ok(passthrough_original(
            raw_bytes,
            format,
            dims.unwrap_or((128, 128)),
            original_filename,
        ));
    }

    let result = match format {
        SniffedImageFormat::AnimatedWebp => {
            let frames = decode_animated_webp_frames(raw_bytes)?;
            if frames.len() <= 1 {
                compress_static_image(raw_bytes, SniffedImageFormat::StaticWebp, original_filename)
            } else {
                encode_frames_to_apng_ladder(&frames, original_filename)
            }
        }
        SniffedImageFormat::Apng => {
            let frames = decode_apng_frames(raw_bytes)?;
            encode_frames_to_apng_ladder(&frames, original_filename)
        }
        SniffedImageFormat::Gif => {
            let frames = decode_gif_frames(raw_bytes)?;
            encode_frames_to_gif_ladder(&frames, original_filename)
        }
        SniffedImageFormat::StaticPng
        | SniffedImageFormat::StaticJpeg
        | SniffedImageFormat::StaticWebp
        | SniffedImageFormat::Unknown => {
            compress_static_image(raw_bytes, format, original_filename)
        }
    };

    // Safety fallback: if the source is already an uploadable format <= 1MB and <= 4096px
    // (e.g., an 8KB >360px static image), never fail with an oversized/re-encode error.
    if result.is_err()
        && format.is_server_uploadable()
        && raw_bytes.len() <= CUSTOM_EMOJI_MAX_BYTES
    {
        if let Some((w, h)) = dims.filter(|&(w, h)| w <= SERVER_MAX_EMOJI_SIDE && h <= SERVER_MAX_EMOJI_SIDE) {
            return Ok(passthrough_original(
                raw_bytes,
                format,
                (w, h),
                original_filename,
            ));
        }
    }

    result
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

pub(crate) async fn load_source_image_bytes(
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
    let raw_bytes = match load_source_image_bytes(&app, &window, &request).await {
        Ok(bytes) => bytes,
        Err(err) => {
            crate::logging::write_app_log(
                &app,
                "error",
                "custom-emoji",
                "Failed to load source image for custom emoji",
                Some(&serde_json::json!({
                    "filename": request.filename,
                    "hasBlake3": request.blake3.is_some(),
                    "error": err,
                })),
            );
            return Err(err);
        }
    };
    let raw_len = raw_bytes.len();
    let format = sniff_image_format(&raw_bytes);
    let dims = probe_dimensions_from_bytes(&raw_bytes);
    let filename = request
        .filename
        .clone()
        .unwrap_or_else(|| "emoji.png".to_string());
    let filename_for_log = filename.clone();

    let prepared = match tauri::async_runtime::spawn_blocking(move || {
        prepare_custom_emoji_bytes(&raw_bytes, &filename)
    })
    .await
    .map_err(|_| "EMOJI_WORKER_FAILED".to_string())
    .and_then(|res| res)
    {
        Ok(prepared) => prepared,
        Err(err) => {
            crate::logging::write_app_log(
                &app,
                "error",
                "custom-emoji",
                "Failed to prepare custom emoji",
                Some(&serde_json::json!({
                    "filename": filename_for_log,
                    "rawBytes": raw_len,
                    "format": format.as_label(),
                    "dimensions": dims,
                    "error": err,
                })),
            );
            return Err(err);
        }
    };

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
    let raw_len = raw_bytes.len();
    let format = sniff_image_format(&raw_bytes);
    let dims = probe_dimensions_from_bytes(&raw_bytes);
    let filename_for_log = original_filename.clone();

    let prepared = match tauri::async_runtime::spawn_blocking(move || {
        prepare_custom_emoji_bytes(&raw_bytes, &original_filename)
    })
    .await
    .map_err(|_| "EMOJI_WORKER_FAILED".to_string())
    .and_then(|res| res)
    {
        Ok(prepared) => prepared,
        Err(err) => {
            crate::logging::write_app_log(
                app,
                "error",
                "custom-emoji",
                "Failed to prepare custom emoji from local preview",
                Some(&serde_json::json!({
                    "filename": filename_for_log,
                    "rawBytes": raw_len,
                    "format": format.as_label(),
                    "dimensions": dims,
                    "error": err,
                })),
            );
            return Err(err);
        }
    };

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
        crate::logging::write_app_log(
            app,
            "error",
            "custom-emoji",
            "Failed to upload custom emoji",
            Some(&serde_json::json!({
                "status": status.as_u16(),
                "preparedBytes": prepared.bytes.len(),
                "mimeType": prepared.mime_type,
                "error": desc,
            })),
        );
        return Err(desc.to_string());
    }

    let duplicated = json
        .pointer("/data/duplicated")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let item = json.pointer("/data/item").cloned();

    let mut payload = serde_json::json!({
        "duplicated": duplicated,
        "localBase64": BASE64_STANDARD.encode(&prepared.bytes),
        "mimeType": prepared.mime_type,
    });
    if let Some(item_value) = item {
        payload["item"] = item_value;
    }

    let _ = main_window.emit(CUSTOM_EMOJI_ADDED_EVENT, payload);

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
        assert_eq!(
            sniff_image_format(b"GIF89a\x01\x00\x01\x00"),
            SniffedImageFormat::Gif
        );

        // Static WebP (VP8X without animation bit)
        let mut static_webp = b"RIFF\x1e\x00\x00\x00WEBPVP8X".to_vec();
        static_webp.extend_from_slice(&10u32.to_le_bytes());
        static_webp.push(0x00); // flags without 0x02
        static_webp.extend_from_slice(&[0u8; 9]);
        assert_eq!(
            sniff_image_format(&static_webp),
            SniffedImageFormat::StaticWebp
        );

        // Animated WebP (VP8X animation bit = 0x02)
        let mut anim_webp = b"RIFF\x1e\x00\x00\x00WEBPVP8X".to_vec();
        anim_webp.extend_from_slice(&10u32.to_le_bytes());
        anim_webp.push(0x02);
        anim_webp.extend_from_slice(&[0u8; 9]);
        assert_eq!(
            sniff_image_format(&anim_webp),
            SniffedImageFormat::AnimatedWebp
        );
    }

    #[test]
    fn resizes_oversized_transparent_png_to_under_limit() {
        let img = RgbaImage::from_fn(800, 600, |x, y| {
            image::Rgba([(x % 256) as u8, (y % 256) as u8, 128, if x < 10 { 0 } else { 255 }])
        });
        let mut raw = Vec::new();
        img.write_to(&mut Cursor::new(&mut raw), ImageFormat::Png)
            .unwrap();

        let prepared = prepare_custom_emoji_bytes(&raw, "large.png").unwrap();
        assert!(prepared.bytes.len() <= CUSTOM_EMOJI_MAX_BYTES);
        assert!(prepared.width <= STATIC_MAX_SIDE);
        assert!(prepared.height <= STATIC_MAX_SIDE);
        assert_eq!(prepared.mime_type, "image/png");
        assert_eq!(prepared.filename, "large.png");
    }

    #[test]
    fn handles_opaque_rgb_png_above_360px_without_ffmpeg() {
        // Regression test: an opaque 800x600 RGB PNG (typical small screenshot) previously failed
        // because xcap::image lacked the jpeg feature and bundled ffmpeg had no image codecs.
        let img = image::RgbImage::from_fn(800, 600, |x, y| {
            image::Rgb([if x % 32 < 16 { 240 } else { 20 }, (y % 256) as u8, 100])
        });
        let mut raw = Vec::new();
        img.write_to(&mut Cursor::new(&mut raw), ImageFormat::Png)
            .unwrap();

        let prepared = prepare_custom_emoji_bytes(&raw, "screenshot.png").unwrap();
        assert!(prepared.bytes.len() <= CUSTOM_EMOJI_MAX_BYTES);
        assert!(prepared.width <= STATIC_MAX_SIDE);
        assert!(prepared.height <= STATIC_MAX_SIDE);
    }

    #[test]
    fn handles_small_and_large_jpeg_images() {
        let small = image::RgbImage::from_fn(200, 150, |x, y| {
            image::Rgb([(x % 255) as u8, (y % 255) as u8, 64])
        });
        let mut small_raw = Vec::new();
        small
            .write_to(&mut Cursor::new(&mut small_raw), ImageFormat::Jpeg)
            .unwrap();
        let passthrough = prepare_custom_emoji_bytes(&small_raw, "small.jpg").unwrap();
        assert_eq!(passthrough.bytes, small_raw);
        assert_eq!(passthrough.mime_type, "image/jpeg");
        assert_eq!((passthrough.width, passthrough.height), (200, 150));

        let large = image::RgbImage::from_fn(800, 600, |x, y| {
            image::Rgb([(x % 255) as u8, (y % 255) as u8, 192])
        });
        let mut large_raw = Vec::new();
        large
            .write_to(&mut Cursor::new(&mut large_raw), ImageFormat::Jpeg)
            .unwrap();
        let resized = prepare_custom_emoji_bytes(&large_raw, "large.jpg").unwrap();
        assert!(resized.bytes.len() <= CUSTOM_EMOJI_MAX_BYTES);
        assert!(resized.width <= STATIC_MAX_SIDE);
        assert!(resized.height <= STATIC_MAX_SIDE);
        assert_eq!(resized.mime_type, "image/jpeg");
    }

    #[test]
    fn handles_small_and_large_static_webp_images() {
        let small = RgbaImage::from_fn(200, 200, |x, y| {
            image::Rgba([(x % 255) as u8, (y % 255) as u8, 100, 255])
        });
        let mut small_raw = Vec::new();
        small
            .write_to(&mut Cursor::new(&mut small_raw), ImageFormat::WebP)
            .unwrap();
        let passthrough = prepare_custom_emoji_bytes(&small_raw, "small.webp").unwrap();
        assert_eq!(passthrough.bytes, small_raw);
        assert_eq!(passthrough.mime_type, "image/webp");
        assert_eq!((passthrough.width, passthrough.height), (200, 200));

        let large = RgbaImage::from_fn(640, 480, |x, y| {
            image::Rgba([(x % 255) as u8, (y % 255) as u8, 100, 255])
        });
        let mut large_raw = Vec::new();
        large
            .write_to(&mut Cursor::new(&mut large_raw), ImageFormat::WebP)
            .unwrap();
        let resized = prepare_custom_emoji_bytes(&large_raw, "large.webp").unwrap();
        assert!(resized.bytes.len() <= CUSTOM_EMOJI_MAX_BYTES);
        assert!(resized.width <= STATIC_MAX_SIDE);
        assert!(resized.height <= STATIC_MAX_SIDE);
    }

    #[test]
    fn passes_through_small_gif_even_above_360px() {
        let mut raw = Vec::new();
        {
            let mut encoder = GifEncoder::new(&mut raw);
            encoder.set_repeat(Repeat::Infinite).unwrap();
            let f1 = RgbaImage::from_pixel(480, 480, image::Rgba([255, 0, 0, 255]));
            let f2 = RgbaImage::from_pixel(480, 480, image::Rgba([0, 255, 0, 255]));
            encoder
                .encode_frames([
                    Frame::from_parts(f1, 0, 0, Delay::from_numer_denom_ms(100, 1)),
                    Frame::from_parts(f2, 0, 0, Delay::from_numer_denom_ms(100, 1)),
                ])
                .unwrap();
        }
        assert!(raw.len() < CUSTOM_EMOJI_MAX_BYTES);

        let prepared = prepare_custom_emoji_bytes(&raw, "anim.gif").unwrap();
        assert_eq!(prepared.bytes, raw);
        assert_eq!(prepared.mime_type, "image/gif");
        assert_eq!((prepared.width, prepared.height), (480, 480));
    }

    #[test]
    fn encodes_multi_frame_apng_with_actl_chunk() {
        let f1 = RgbaImage::from_pixel(120, 120, image::Rgba([255, 0, 0, 255]));
        let f2 = RgbaImage::from_pixel(120, 120, image::Rgba([0, 0, 255, 180]));
        let prepared =
            encode_frames_to_apng_ladder(&[(f1, 100), (f2, 120)], "sticker.webp").unwrap();
        assert_eq!(prepared.mime_type, "image/apng");
        assert_eq!(prepared.filename, "sticker.png");
        assert_eq!(sniff_image_format(&prepared.bytes), SniffedImageFormat::Apng);
        assert!(prepared.bytes.len() <= CUSTOM_EMOJI_MAX_BYTES);
    }

    #[test]
    fn reports_decode_error_instead_of_fake_1mb_error_on_invalid_bytes() {
        let err = prepare_custom_emoji_bytes(b"<html>not an image</html>", "bad.png").unwrap_err();
        assert!(
            !err.contains("1MB"),
            "unexpected misleading size error: {err}"
        );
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
