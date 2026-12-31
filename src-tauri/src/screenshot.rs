//! Desktop screen capture and annotation overlay.
//!
//! Captures the active monitor using `xcap`, opens a frameless fullscreen overlay window
//! (`screenshot_overlay.html`) for selection & annotation (rect, arrow, brush, mosaic),
//! writes confirmed PNG bytes to the system clipboard, and returns the PNG back to the
//! main webview through the revisioned Tauri bridge.

use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
use std::io::Cursor;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use tauri::{AppHandle, LogicalPosition, LogicalSize, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use tokio::sync::oneshot;

use crate::i18n::Locale;

pub(crate) const SCREENSHOT_OVERLAY_SCHEME: &str = "snack-screenshot-overlay";
pub(crate) const SCREENSHOT_OVERLAY_WINDOW_LABEL: &str = "screenshot_overlay";

const MAX_CONFIRMED_PNG_BYTES: usize = 32 * 1024 * 1024;
const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ScreenshotCaptureResponse {
    pub(crate) status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) png_base64: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) filename: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ScreenshotOverlayLabels {
    hint: &'static str,
    confirm: &'static str,
    undo: &'static str,
    cancel: &'static str,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ScreenshotOverlayStatePayload {
    image_url: String,
    version: u64,
    labels: ScreenshotOverlayLabels,
}

struct ActiveScreenshotSession {
    version: u64,
    png_bytes: Vec<u8>,
    labels: ScreenshotOverlayLabels,
    responder: Option<oneshot::Sender<ScreenshotCaptureResponse>>,
}

pub(crate) struct ScreenshotState {
    next_version: AtomicU64,
    session: Mutex<Option<ActiveScreenshotSession>>,
}

impl ScreenshotState {
    pub(crate) fn new() -> Self {
        Self {
            next_version: AtomicU64::new(1),
            session: Mutex::new(None),
        }
    }
}

pub(crate) fn initialize(app: &AppHandle) {
    app.manage(ScreenshotState::new());
}

fn labels_for(locale: Locale) -> ScreenshotOverlayLabels {
    match locale {
        Locale::Zh => ScreenshotOverlayLabels {
            hint: "拖拽框选截图区域 · Esc 取消 · Enter 确认",
            confirm: "完成",
            undo: "撤销 (Ctrl/Cmd+Z)",
            cancel: "取消 (Esc)",
        },
        Locale::En => ScreenshotOverlayLabels {
            hint: "Drag to select region · Esc to cancel · Enter to confirm",
            confirm: "Done",
            undo: "Undo (Ctrl/Cmd+Z)",
            cancel: "Cancel (Esc)",
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct MonitorGeometry {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    scale_factor: f32,
    is_primary: bool,
}

fn select_target_monitor_index(
    monitors: &[MonitorGeometry],
    window_center: Option<(i32, i32)>,
) -> Option<usize> {
    if monitors.is_empty() {
        return None;
    }
    if let Some((cx, cy)) = window_center {
        if let Some(index) = monitors.iter().position(|m| {
            cx >= m.x
                && cx < m.x.saturating_add(m.width as i32)
                && cy >= m.y
                && cy < m.y.saturating_add(m.height as i32)
        }) {
            return Some(index);
        }
    }
    monitors
        .iter()
        .position(|m| m.is_primary)
        .or(Some(0))
}

/// Check macOS screen recording permission before attempting capture.
#[cfg(target_os = "macos")]
fn ensure_screen_capture_permission() -> Result<(), (&'static str, String)> {
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGPreflightScreenCaptureAccess() -> bool;
        fn CGRequestScreenCaptureAccess() -> bool;
    }
    let granted = unsafe { CGPreflightScreenCaptureAccess() };
    if granted {
        return Ok(());
    }
    let _ = unsafe { CGRequestScreenCaptureAccess() };
    Err((
        "SCREENSHOT_PERMISSION_DENIED",
        "Screen recording permission is required to capture screenshots".to_string(),
    ))
}

#[cfg(not(target_os = "macos"))]
fn ensure_screen_capture_permission() -> Result<(), (&'static str, String)> {
    Ok(())
}

struct CapturedScreen {
    png_bytes: Vec<u8>,
    logical_x: f64,
    logical_y: f64,
    logical_w: f64,
    logical_h: f64,
}

fn capture_active_monitor(window_center: Option<(i32, i32)>) -> Result<CapturedScreen, String> {
    let monitors = xcap::Monitor::all().map_err(|e| format!("Failed to enumerate monitors: {e}"))?;
    if monitors.is_empty() {
        return Err("No monitors detected".to_string());
    }
    let geometries: Vec<MonitorGeometry> = monitors
        .iter()
        .map(|m| MonitorGeometry {
            x: m.x().unwrap_or(0),
            y: m.y().unwrap_or(0),
            width: m.width().unwrap_or(1920),
            height: m.height().unwrap_or(1080),
            scale_factor: m.scale_factor().unwrap_or(1.0).max(0.5),
            is_primary: m.is_primary().unwrap_or(false),
        })
        .collect();
    let idx = select_target_monitor_index(&geometries, window_center).unwrap_or(0);
    let monitor = &monitors[idx];
    let geom = geometries[idx];
    let rgba = monitor
        .capture_image()
        .map_err(|e| format!("Screen capture failed: {e}"))?;

    let mut png_bytes = Vec::new();
    rgba.write_to(&mut Cursor::new(&mut png_bytes), xcap::image::ImageFormat::Png)
        .map_err(|e| format!("PNG encoding failed: {e}"))?;

    let scale = f64::from(geom.scale_factor).max(1.0);
    // On macOS, xcap reports logical points; on Windows, xcap reports physical pixels.
    let (logical_x, logical_y, logical_w, logical_h) = if cfg!(target_os = "macos") {
        (
            f64::from(geom.x),
            f64::from(geom.y),
            f64::from(geom.width),
            f64::from(geom.height),
        )
    } else {
        (
            f64::from(geom.x) / scale,
            f64::from(geom.y) / scale,
            f64::from(geom.width) / scale,
            f64::from(geom.height) / scale,
        )
    };

    Ok(CapturedScreen {
        png_bytes,
        logical_x,
        logical_y,
        logical_w: logical_w.max(320.0),
        logical_h: logical_h.max(240.0),
    })
}

fn resolve_window_center(window: &WebviewWindow) -> Option<(i32, i32)> {
    let pos = window.outer_position().ok()?;
    let size = window.outer_size().ok()?;
    Some((
        pos.x.saturating_add((size.width / 2) as i32),
        pos.y.saturating_add((size.height / 2) as i32),
    ))
}

fn close_overlay_window(app: &AppHandle) {
    if let Some(overlay) = app.get_webview_window(SCREENSHOT_OVERLAY_WINDOW_LABEL) {
        let _ = overlay.close();
    }
}

fn focus_main_window(app: &AppHandle) {
    if let Some(main) = app.get_webview_window("main") {
        let _ = main.unminimize();
        let _ = main.show();
        let _ = main.set_focus();
    }
}

fn cancel_pending_session(app: &AppHandle) {
    if let Some(state) = app.try_state::<ScreenshotState>() {
        let removed = state
            .session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(mut session) = removed {
            if let Some(sender) = session.responder.take() {
                let _ = sender.send(ScreenshotCaptureResponse {
                    status: "cancelled",
                    png_base64: None,
                    width: None,
                    height: None,
                    filename: None,
                });
            }
        }
    }
}

fn validate_and_decode_confirmed_png(png_base64: &str) -> Result<Vec<u8>, String> {
    let trimmed = png_base64.trim();
    if trimmed.is_empty() {
        return Err("Empty screenshot payload".to_string());
    }
    let bytes = BASE64_STANDARD
        .decode(trimmed)
        .map_err(|_| "Invalid base64 PNG payload".to_string())?;
    if bytes.len() < PNG_MAGIC.len() || bytes.len() > MAX_CONFIRMED_PNG_BYTES {
        return Err("Screenshot PNG size out of range".to_string());
    }
    if &bytes[..PNG_MAGIC.len()] != PNG_MAGIC {
        return Err("Invalid PNG header".to_string());
    }
    Ok(bytes)
}

#[cfg(target_os = "macos")]
pub(crate) fn write_png_to_clipboard(png_bytes: &[u8]) -> Result<(), String> {
    use objc2_app_kit::{NSPasteboard, NSPasteboardTypePNG};
    use objc2_foundation::NSData;

    let pasteboard = NSPasteboard::generalPasteboard();
    pasteboard.clearContents();
    let data = NSData::with_bytes(png_bytes);
    let ok = pasteboard.setData_forType(Some(&data), unsafe { NSPasteboardTypePNG });
    if ok {
        Ok(())
    } else {
        Err("Failed to write PNG to macOS pasteboard".to_string())
    }
}

#[cfg(target_os = "windows")]
fn encode_png_as_cf_dib(png_bytes: &[u8]) -> Option<Vec<u8>> {
    let rgba = image::load_from_memory(png_bytes).ok()?.to_rgba8();
    let (width, height) = rgba.dimensions();
    if width == 0 || height == 0 {
        return None;
    }
    let pixel_bytes = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    let mut dib = Vec::with_capacity(40 + pixel_bytes);
    dib.extend_from_slice(&40u32.to_le_bytes()); // biSize
    dib.extend_from_slice(&(width as i32).to_le_bytes()); // biWidth
    dib.extend_from_slice(&(height as i32).to_le_bytes()); // biHeight (bottom-up)
    dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    dib.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    dib.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    dib.extend_from_slice(&(pixel_bytes as u32).to_le_bytes()); // biSizeImage
    dib.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    dib.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant
    for y in (0..height).rev() {
        for x in 0..width {
            let p = rgba.get_pixel(x, y).0;
            // Composite alpha over white for legacy Win32 apps reading CF_DIB;
            // modern apps still receive full alpha via the "PNG" format.
            let a = u16::from(p[3]);
            let inv = 255 - a;
            let r = ((u16::from(p[0]) * a + 255 * inv) / 255) as u8;
            let g = ((u16::from(p[1]) * a + 255 * inv) / 255) as u8;
            let b = ((u16::from(p[2]) * a + 255 * inv) / 255) as u8;
            dib.extend_from_slice(&[b, g, r, 255]);
        }
    }
    Some(dib)
}

#[cfg(target_os = "windows")]
unsafe fn set_windows_clipboard_bytes(format: u32, bytes: &[u8]) -> Result<(), String> {
    use windows_sys::Win32::{
        Foundation,
        System::{DataExchange, Memory},
    };

    let hmem = Memory::GlobalAlloc(Memory::GMEM_MOVEABLE, bytes.len());
    if hmem.is_null() {
        return Err("GlobalAlloc failed for clipboard data".to_string());
    }
    let ptr = Memory::GlobalLock(hmem) as *mut u8;
    if ptr.is_null() {
        let _ = Foundation::GlobalFree(hmem);
        return Err("GlobalLock failed for clipboard data".to_string());
    }
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
    Memory::GlobalUnlock(hmem);
    if DataExchange::SetClipboardData(format, hmem as _).is_null() {
        let _ = Foundation::GlobalFree(hmem);
        return Err("SetClipboardData failed".to_string());
    }
    Ok(())
}

#[cfg(target_os = "windows")]
pub(crate) fn write_png_to_clipboard(png_bytes: &[u8]) -> Result<(), String> {
    use windows_sys::Win32::System::DataExchange;

    const CF_DIB: u32 = 8;
    let dib_bytes = encode_png_as_cf_dib(png_bytes);

    unsafe {
        if DataExchange::OpenClipboard(std::ptr::null_mut()) == 0 {
            return Err("Failed to open Windows clipboard".to_string());
        }
        let result = (|| -> Result<(), String> {
            let _ = DataExchange::EmptyClipboard();
            let format_name: Vec<u16> = "PNG\0".encode_utf16().collect();
            let png_format = DataExchange::RegisterClipboardFormatW(format_name.as_ptr());
            if png_format == 0 {
                return Err("Failed to register PNG clipboard format".to_string());
            }
            set_windows_clipboard_bytes(png_format, png_bytes)?;
            if let Some(dib) = dib_bytes.as_deref() {
                let _ = set_windows_clipboard_bytes(CF_DIB, dib);
            }
            Ok(())
        })();
        DataExchange::CloseClipboard();
        result
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub(crate) fn write_png_to_clipboard(_png_bytes: &[u8]) -> Result<(), String> {
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CopyImageClipboardRequest {
    #[serde(default)]
    pub(crate) url: Option<String>,
    #[serde(default)]
    pub(crate) blake3: Option<String>,
}

fn ensure_png_bytes(raw_bytes: &[u8]) -> Result<Vec<u8>, String> {
    if raw_bytes.len() >= PNG_MAGIC.len() && &raw_bytes[..PNG_MAGIC.len()] == PNG_MAGIC {
        return Ok(raw_bytes.to_vec());
    }
    let decoded = image::load_from_memory(raw_bytes)
        .map_err(|e| format!("Failed to decode image for clipboard: {e}"))?;
    let mut out = Vec::new();
    decoded
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .map_err(|e| format!("Failed to encode clipboard PNG: {e}"))?;
    Ok(out)
}

/// Bridge entry point: download/resolve an image attachment and write it to the system clipboard.
pub(crate) async fn copy_image_to_clipboard(
    app: AppHandle,
    window: WebviewWindow,
    request: CopyImageClipboardRequest,
) -> Result<(), String> {
    let raw_bytes = crate::custom_emoji::load_source_image_bytes(
        &app,
        &window,
        &crate::custom_emoji::PrepareCustomEmojiRequest {
            url: request.url,
            filename: None,
            blake3: request.blake3,
        },
    )
    .await?;
    tauri::async_runtime::spawn_blocking(move || {
        let png_bytes = ensure_png_bytes(&raw_bytes)?;
        write_png_to_clipboard(&png_bytes)
    })
    .await
    .map_err(|_| "Clipboard worker panicked".to_string())?
}

/// Bridge entry point: capture screen and wait for user annotation confirm/cancel.
pub(crate) async fn capture(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<ScreenshotCaptureResponse, (&'static str, String)> {
    crate::logging::write_app_log(&app, "info", "screenshot", "Screenshot capture started", None);
    ensure_screen_capture_permission()?;

    // Cancel any stale capture overlay first.
    cancel_pending_session(&app);
    close_overlay_window(&app);

    let window_center = resolve_window_center(&window);
    let captured = tauri::async_runtime::spawn_blocking(move || capture_active_monitor(window_center))
        .await
        .map_err(|_| ("SCREENSHOT_CAPTURE_FAILED", "Screenshot worker panicked".to_string()))?
        .map_err(|message| {
            crate::logging::write_app_log(
                &app,
                "warn",
                "screenshot",
                "Screenshot monitor capture failed",
                Some(&serde_json::json!({ "error": message })),
            );
            ("SCREENSHOT_CAPTURE_FAILED", message)
        })?;

    let state = app.state::<ScreenshotState>();
    let version = state.next_version.fetch_add(1, Ordering::SeqCst);
    let labels = labels_for(crate::i18n::snapshot(&app).locale);
    let (tx, rx) = oneshot::channel();
    {
        let mut guard = state.session.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(ActiveScreenshotSession {
            version,
            png_bytes: captured.png_bytes,
            labels,
            responder: Some(tx),
        });
    }

    let overlay_url = format!("{SCREENSHOT_OVERLAY_SCHEME}://localhost/")
        .parse::<tauri::Url>()
        .map_err(|e| ("SCREENSHOT_OVERLAY_FAILED", format!("Invalid overlay URL: {e}")))?;

    let builder = WebviewWindowBuilder::new(
        &app,
        SCREENSHOT_OVERLAY_WINDOW_LABEL,
        WebviewUrl::CustomProtocol(overlay_url),
    )
    .title("Snack Screenshot")
    .decorations(false)
    .transparent(true)
    .always_on_top(true)
    .resizable(false)
    .skip_taskbar(true)
    .shadow(false)
    .position(captured.logical_x, captured.logical_y)
    .inner_size(captured.logical_w, captured.logical_h);

    let overlay = builder.build().map_err(|e| {
        cancel_pending_session(&app);
        crate::logging::write_app_log(
            &app,
            "warn",
            "screenshot",
            "Failed to create screenshot overlay",
            Some(&serde_json::json!({ "error": e.to_string(), "version": version })),
        );
        ("SCREENSHOT_OVERLAY_FAILED", format!("Failed to create screenshot overlay: {e}"))
    })?;

    crate::logging::write_app_log(
        &app,
        "info",
        "screenshot",
        "Screenshot overlay created",
        Some(&serde_json::json!({
            "version": version,
            "logicalWidth": captured.logical_w,
            "logicalHeight": captured.logical_h,
        })),
    );

    let _ = overlay.set_position(LogicalPosition::new(captured.logical_x, captured.logical_y));
    let _ = overlay.set_size(LogicalSize::new(captured.logical_w, captured.logical_h));
    let _ = overlay.show();
    let _ = overlay.set_focus();

    let app_for_close = app.clone();
    overlay.on_window_event(move |event| {
        if matches!(event, tauri::WindowEvent::Destroyed | tauri::WindowEvent::CloseRequested { .. }) {
            cancel_pending_session(&app_for_close);
        }
    });

    match rx.await {
        Ok(response) => Ok(response),
        Err(_) => Ok(ScreenshotCaptureResponse {
            status: "cancelled",
            png_base64: None,
            width: None,
            height: None,
            filename: None,
        }),
    }
}

fn capture_image_url(version: u64) -> String {
    format!("/capture.png?v={version}")
}

#[tauri::command]
pub(crate) fn screenshot_get_state(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<Option<ScreenshotOverlayStatePayload>, String> {
    if window.label() != SCREENSHOT_OVERLAY_WINDOW_LABEL {
        return Err("FORBIDDEN".to_string());
    }
    let state = app.state::<ScreenshotState>();
    let guard = state.session.lock().unwrap_or_else(|e| e.into_inner());
    Ok(guard.as_ref().map(|session| ScreenshotOverlayStatePayload {
        image_url: capture_image_url(session.version),
        version: session.version,
        labels: session.labels.clone(),
    }))
}

#[tauri::command]
pub(crate) async fn screenshot_confirm(
    app: AppHandle,
    window: WebviewWindow,
    png_base64: String,
    width: u32,
    height: u32,
) -> Result<(), String> {
    if window.label() != SCREENSHOT_OVERLAY_WINDOW_LABEL {
        return Err("FORBIDDEN".to_string());
    }
    crate::logging::write_app_log(
        &app,
        "info",
        "screenshot",
        "Screenshot confirm started",
        Some(&serde_json::json!({ "width": width, "height": height })),
    );
    let png_base64_for_worker = png_base64.clone();
    tauri::async_runtime::spawn_blocking(move || -> Result<(), String> {
        let png_bytes = validate_and_decode_confirmed_png(&png_base64_for_worker)?;
        // Best-effort system clipboard write so users can also paste anywhere.
        let _ = write_png_to_clipboard(&png_bytes);
        Ok(())
    })
    .await
    .map_err(|_| "Screenshot confirm worker panicked".to_string())??;

    let ts = chrono::Local::now().format("%Y%m%d_%H%M%S");
    let filename = format!("screenshot_{ts}.png");
    let response = ScreenshotCaptureResponse {
        status: "captured",
        png_base64: Some(png_base64),
        width: Some(width),
        height: Some(height),
        filename: Some(filename),
    };

    if let Some(state) = app.try_state::<ScreenshotState>() {
        if let Some(mut session) = state.session.lock().unwrap_or_else(|e| e.into_inner()).take() {
            if let Some(sender) = session.responder.take() {
                let _ = sender.send(response);
            }
        }
    }
    close_overlay_window(&app);
    focus_main_window(&app);
    Ok(())
}

#[tauri::command]
pub(crate) fn screenshot_cancel(app: AppHandle, window: WebviewWindow) -> Result<(), String> {
    if window.label() != SCREENSHOT_OVERLAY_WINDOW_LABEL {
        return Err("FORBIDDEN".to_string());
    }
    let _span = crate::ui_watchdog::enter_span(Some(&app), "screenshot.cancel");
    crate::logging::write_app_log(&app, "info", "screenshot", "Screenshot cancelled", None);
    cancel_pending_session(&app);
    close_overlay_window(&app);
    focus_main_window(&app);
    Ok(())
}

fn text_response(status: u16, body: &str) -> tauri::http::Response<Vec<u8>> {
    tauri::http::Response::builder()
        .status(status)
        .header("Content-Type", "text/plain; charset=utf-8")
        .header("Cache-Control", "no-store")
        .body(body.as_bytes().to_vec())
        .unwrap_or_else(|_| tauri::http::Response::new(Vec::new()))
}

fn parse_version_query(query: Option<&str>) -> Option<u64> {
    for pair in query?.split('&') {
        if let Some((key, value)) = pair.split_once('=') {
            if key == "v" {
                return value.parse::<u64>().ok();
            }
        }
    }
    None
}

pub(crate) fn handle_protocol_request(
    app: &AppHandle,
    webview_label: &str,
    request: tauri::http::Request<Vec<u8>>,
) -> tauri::http::Response<Vec<u8>> {
    if webview_label != SCREENSHOT_OVERLAY_WINDOW_LABEL {
        return text_response(403, "forbidden");
    }
    let path = request.uri().path();
    if path == "/" || path == "/index.html" {
        return tauri::http::Response::builder()
            .status(200)
            .header("Content-Type", "text/html; charset=utf-8")
            .header("Cache-Control", "no-store")
            .body(include_bytes!("screenshot_overlay.html").to_vec())
            .unwrap_or_else(|_| text_response(500, "error"));
    }
    if path == "/capture.png" {
        let Some(requested_version) = parse_version_query(request.uri().query()) else {
            return text_response(404, "not found");
        };
        let bytes = app
            .try_state::<ScreenshotState>()
            .and_then(|state| {
                let guard = state.session.lock().ok()?;
                let session = guard.as_ref()?;
                if session.version == requested_version {
                    Some(session.png_bytes.clone())
                } else {
                    None
                }
            });
        if let Some(png_bytes) = bytes {
            return tauri::http::Response::builder()
                .status(200)
                .header("Content-Type", "image/png")
                .header("Cache-Control", "no-store")
                .body(png_bytes)
                .unwrap_or_else(|_| text_response(500, "error"));
        }
        return text_response(404, "not found");
    }
    text_response(404, "not found")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_monitor_containing_window_center_or_falls_back_to_primary() {
        let monitors = vec![
            MonitorGeometry { x: 0, y: 0, width: 1920, height: 1080, scale_factor: 1.0, is_primary: true },
            MonitorGeometry { x: 1920, y: 0, width: 2560, height: 1440, scale_factor: 2.0, is_primary: false },
        ];
        assert_eq!(select_target_monitor_index(&monitors, Some((2500, 500))), Some(1));
        assert_eq!(select_target_monitor_index(&monitors, Some((100, 100))), Some(0));
        assert_eq!(select_target_monitor_index(&monitors, Some((-500, -500))), Some(0));
        assert_eq!(select_target_monitor_index(&monitors, None), Some(0));
        assert_eq!(select_target_monitor_index(&[], None), None);
    }

    #[test]
    fn validates_confirmed_png_magic_and_rejects_non_png() {
        let mut valid_png = PNG_MAGIC.to_vec();
        valid_png.extend_from_slice(&[0u8; 32]);
        let encoded = BASE64_STANDARD.encode(&valid_png);
        assert_eq!(validate_and_decode_confirmed_png(&encoded).unwrap(), valid_png);

        let invalid = BASE64_STANDARD.encode(b"not-a-png-file-header");
        assert!(validate_and_decode_confirmed_png(&invalid).is_err());
        assert!(validate_and_decode_confirmed_png("").is_err());
    }

    #[test]
    fn parses_capture_version_query() {
        assert_eq!(parse_version_query(Some("v=42")), Some(42));
        assert_eq!(parse_version_query(Some("foo=1&v=7")), Some(7));
        assert_eq!(parse_version_query(Some("v=abc")), None);
        assert_eq!(parse_version_query(None), None);
    }

    #[test]
    fn capture_image_url_is_same_origin_relative_path() {
        assert_eq!(capture_image_url(1), "/capture.png?v=1");
        assert_eq!(capture_image_url(42), "/capture.png?v=42");
    }
}
