use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering as AtomicOrdering},
        mpsc::{self, RecvTimeoutError, SyncSender, TrySendError},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

use serde::{Deserialize, Serialize};
use tauri::{
    AppHandle, LogicalSize, Manager, Monitor, PhysicalPosition, PhysicalSize,
    WebviewWindow, WindowEvent,
};
#[cfg(target_os = "macos")]
use tauri::LogicalPosition;

use crate::logging;

const STATE_FILE_NAME: &str = "window-state.json";
const PREVIEW_STATE_FILE_NAME: &str = "image-preview-window-state.json";
const MEDIA_PREVIEW_STATE_FILE_NAME: &str = "media-preview-window-state.json";
const MEDIA_PREVIEW_CENTER_VERSION: u8 = 2;
const MEDIA_PREVIEW_MIN_WIDTH: f64 = 360.0;
const MEDIA_PREVIEW_MIN_HEIGHT: f64 = 260.0;
const MEDIA_PREVIEW_LONG_SIDE_RATIO: f64 = 0.88;
const MEDIA_PREVIEW_FALLBACK_MAX_WIDTH: f64 = 640.0;
const MEDIA_PREVIEW_FALLBACK_MAX_HEIGHT: f64 = 480.0;
const MEDIA_PREVIEW_FALLBACK_SCREEN_RATIO: f64 = 0.6;
const PREVIEW_MIN_SIZE: (u32, u32) = (1, 1);
const STATE_VERSION: u8 = 2;
const WRITE_DEBOUNCE: Duration = Duration::from_millis(300);
const MONITOR_DETECTION_TIMEOUT: Duration = Duration::from_millis(150);
const MIN_WIDTH: u32 = 960;
const MIN_HEIGHT: u32 = 640;
const MAX_DIMENSION: u32 = 32_768;
const MAX_COORDINATE: i32 = 1_000_000;
const MIN_REACHABLE_TITLE_WIDTH: i64 = 120;
const MIN_REACHABLE_TITLE_HEIGHT: i64 = 24;
const TITLE_BAR_HEIGHT: u32 = 48;
const MIN_SCALE_FACTOR: f64 = 0.5;
const MAX_SCALE_FACTOR: f64 = 8.0;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct WindowBounds {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct PersistedWindowState {
    version: u8,
    bounds: WindowBounds,
    #[serde(default)]
    scale_factor: f64,
}

#[derive(Clone, Copy, Debug)]
struct TrackedWindowState {
    bounds: WindowBounds,
    scale_factor: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct WorkArea {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    scale_factor: f64,
}

#[derive(Debug)]
struct MonitorSnapshot {
    work_areas: Vec<WorkArea>,
    primary: Option<WorkArea>,
}

impl From<&Monitor> for WorkArea {
    fn from(monitor: &Monitor) -> Self {
        let area = monitor.work_area();
        Self {
            x: area.position.x,
            y: area.position.y,
            width: area.size.width,
            height: area.size.height,
            scale_factor: monitor.scale_factor(),
        }
    }
}

enum PersistSignal {
    Changed,
    Shutdown,
}

pub(crate) fn restore_track_and_show(app: &AppHandle, window: &WebviewWindow) {
    let path = state_path(app, STATE_FILE_NAME);
    let saved_state = match load(&path) {
        Ok(Some(saved)) if saved.version == STATE_VERSION => Some(saved),
        Ok(Some(_)) => {
            logging::write_app_log(
                app,
                "warn",
                "window-state",
                "Ignoring unsupported window state version",
                None,
            );
            None
        }
        Ok(None) => None,
        Err(error) => {
            logging::write_app_log(
                app,
                "warn",
                "window-state",
                "Ignoring invalid saved window state",
                Some(&serde_json::json!({ "error": error })),
            );
            None
        }
    };

    let worker_app = app.clone();
    let worker_window = window.clone();
    let detection_window = window.clone();
    let (detection_sender, detection_receiver) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let _ = detection_sender.send(detect_monitors(&detection_window));
    });
    thread::spawn(move || {
        let should_maximize = match detection_receiver.recv_timeout(MONITOR_DETECTION_TIMEOUT) {
            Ok(Ok(snapshot)) => {
                apply_initial_bounds(&worker_app, &worker_window, saved_state, snapshot)
            }
            Err(RecvTimeoutError::Timeout) => {
                logging::write_app_log(
                    &worker_app,
                    "warn",
                    "window-state",
                    "Display detection timed out; using the default maximized window",
                    Some(&serde_json::json!({
                        "timeoutMs": MONITOR_DETECTION_TIMEOUT.as_millis()
                    })),
                );
                true
            }
            Ok(Err(error)) => {
                logging::write_app_log(
                    &worker_app,
                    "warn",
                    "window-state",
                    "Failed to detect displays; using the default maximized window",
                    Some(&serde_json::json!({ "error": error.to_string() })),
                );
                true
            }
            Err(RecvTimeoutError::Disconnected) => true,
        };

        if let Err(error) = worker_window.show() {
            logging::write_app_log(
                &worker_app,
                "error",
                "window-state",
                "Failed to show the main window",
                Some(&serde_json::json!({ "error": error.to_string() })),
            );
        }
        if should_maximize {
            maximize_without_fullscreen(&worker_app, &worker_window);
        }
        #[cfg(target_os = "macos")]
        crate::desktop_chrome::sync_macos_traffic_lights(&worker_window);
        track(&worker_app, &worker_window, path, (MIN_WIDTH, MIN_HEIGHT));
    });
}

pub(crate) fn media_preview_state_path(app: &AppHandle) -> PathBuf {
    state_path(app, MEDIA_PREVIEW_STATE_FILE_NAME)
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct PersistedMediaPreviewCenter {
    version: u8,
    center_x: f64,
    center_y: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct MediaPreviewFrame {
    pub(crate) position: PhysicalPosition<i32>,
    pub(crate) logical_size: LogicalSize<f64>,
    pub(crate) physical_size: PhysicalSize<u32>,
}

/// Compute target logical window size for media preview:
/// - 1:1 wrap when media long side <= screen short side;
/// - scale down to 88% of screen short side when media long side > screen short side;
/// - enforce minimum window size (360x260) and never exceed visible work area.
pub(crate) fn compute_media_preview_logical_size(
    media_size: Option<(u32, u32)>,
    visible_width: f64,
    visible_height: f64,
) -> (f64, f64) {
    let vw = visible_width.max(1.0);
    let vh = visible_height.max(1.0);
    let min_w = MEDIA_PREVIEW_MIN_WIDTH.min(vw);
    let min_h = MEDIA_PREVIEW_MIN_HEIGHT.min(vh);

    match media_size {
        Some((w, h)) if w > 0 && h > 0 => {
            let mw = f64::from(w);
            let mh = f64::from(h);
            let screen_short = vw.min(vh);
            let media_long = mw.max(mh);
            let (target_w, target_h) = if media_long > screen_short {
                let scale = (screen_short * MEDIA_PREVIEW_LONG_SIDE_RATIO) / media_long;
                ((mw * scale).round(), (mh * scale).round())
            } else {
                (mw, mh)
            };
            (target_w.clamp(min_w, vw), target_h.clamp(min_h, vh))
        }
        _ => {
            let w = (vw * MEDIA_PREVIEW_FALLBACK_SCREEN_RATIO)
                .round()
                .min(MEDIA_PREVIEW_FALLBACK_MAX_WIDTH)
                .clamp(min_w, vw);
            let h = (vh * MEDIA_PREVIEW_FALLBACK_SCREEN_RATIO)
                .round()
                .min(MEDIA_PREVIEW_FALLBACK_MAX_HEIGHT)
                .clamp(min_h, vh);
            (w, h)
        }
    }
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn compute_media_preview_frame_in_work_areas(
    saved_center: Option<(f64, f64)>,
    work_areas: &[WorkArea],
    host_area: Option<WorkArea>,
    primary: Option<WorkArea>,
    media_size: Option<(u32, u32)>,
) -> Option<MediaPreviewFrame> {
    let fallback_area = host_area.or(primary).or_else(|| work_areas.first().copied())?;

    let (target_area, anchor_center) = match saved_center {
        Some((cx, cy)) if cx.is_finite() && cy.is_finite() => {
            if let Some(matched) = work_areas.iter().copied().find(|area| {
                let left = f64::from(area.x);
                let top = f64::from(area.y);
                let right = left + f64::from(area.width);
                let bottom = top + f64::from(area.height);
                cx >= left && cx <= right && cy >= top && cy <= bottom
            }) {
                (matched, Some((cx, cy)))
            } else {
                // Saved display disconnected -> center on current host display.
                (fallback_area, None)
            }
        }
        _ => (fallback_area, None),
    };

    let scale = if is_valid_scale_factor(target_area.scale_factor) {
        target_area.scale_factor
    } else {
        1.0
    };
    let visible_logical_w = f64::from(target_area.width) / scale;
    let visible_logical_h = f64::from(target_area.height) / scale;
    let (logical_w, logical_h) =
        compute_media_preview_logical_size(media_size, visible_logical_w, visible_logical_h);

    let phys_w = ((logical_w * scale).round() as u32)
        .max(1)
        .min(target_area.width.max(1));
    let phys_h = ((logical_h * scale).round() as u32)
        .max(1)
        .min(target_area.height.max(1));

    let area_left = f64::from(target_area.x);
    let area_top = f64::from(target_area.y);
    let area_right = area_left + f64::from(target_area.width);
    let area_bottom = area_top + f64::from(target_area.height);

    let (raw_x, raw_y) = match anchor_center {
        Some((cx, cy)) => (cx - f64::from(phys_w) * 0.5, cy - f64::from(phys_h) * 0.5),
        None => (
            area_left + (f64::from(target_area.width) - f64::from(phys_w)) * 0.5,
            area_top + (f64::from(target_area.height) - f64::from(phys_h)) * 0.5,
        ),
    };

    let max_x = (area_right - f64::from(phys_w)).max(area_left);
    let max_y = (area_bottom - f64::from(phys_h)).max(area_top);
    let clamped_x = raw_x.clamp(area_left, max_x).round() as i32;
    let clamped_y = raw_y.clamp(area_top, max_y).round() as i32;

    Some(MediaPreviewFrame {
        position: PhysicalPosition::new(clamped_x, clamped_y),
        logical_size: LogicalSize::new(logical_w, logical_h),
        physical_size: PhysicalSize::new(phys_w, phys_h),
    })
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn load_media_preview_center(path: &Path) -> Option<(f64, f64)> {
    let bytes = fs::read(path).ok()?;
    let saved: PersistedMediaPreviewCenter = serde_json::from_slice(&bytes).ok()?;
    if saved.version != MEDIA_PREVIEW_CENTER_VERSION
        || !saved.center_x.is_finite()
        || !saved.center_y.is_finite()
        || saved.center_x.abs() > f64::from(MAX_COORDINATE)
        || saved.center_y.abs() > f64::from(MAX_COORDINATE)
    {
        return None;
    }
    Some((saved.center_x, saved.center_y))
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn persist_media_preview_center(path: &Path, center_x: f64, center_y: f64) -> Result<(), String> {
    let directory = path
        .parent()
        .ok_or_else(|| "window state path has no parent".to_string())?;
    fs::create_dir_all(directory).map_err(|error| error.to_string())?;
    let payload = PersistedMediaPreviewCenter {
        version: MEDIA_PREVIEW_CENTER_VERSION,
        center_x,
        center_y,
    };
    let bytes = serde_json::to_vec(&payload).map_err(|error| error.to_string())?;
    fs::write(path, bytes).map_err(|error| error.to_string())
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) fn media_preview_frame_for_open(
    app: &AppHandle,
    main_window: &WebviewWindow,
    media_size: Option<(u32, u32)>,
) -> Option<MediaPreviewFrame> {
    let snapshot = detect_monitors(main_window).ok()?;
    let host_area = main_window
        .current_monitor()
        .ok()
        .flatten()
        .map(|monitor| WorkArea::from(&monitor));
    let saved_center = load_media_preview_center(&media_preview_state_path(app));
    compute_media_preview_frame_in_work_areas(
        saved_center,
        &snapshot.work_areas,
        host_area,
        snapshot.primary,
        media_size,
    )
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) fn apply_media_preview_frame(
    window: &WebviewWindow,
    frame: MediaPreviewFrame,
    programmatic: &AtomicBool,
) {
    programmatic.store(true, AtomicOrdering::SeqCst);
    let _ = window.set_size(frame.logical_size);
    let _ = window.set_position(frame.position);
    programmatic.store(false, AtomicOrdering::SeqCst);
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) fn media_preview_resize_keeping_center(
    app: &AppHandle,
    preview_window: &WebviewWindow,
    main_window: Option<&WebviewWindow>,
    media_size: Option<(u32, u32)>,
    programmatic: &AtomicBool,
) {
    let probe_window = main_window.unwrap_or(preview_window);
    let Ok(snapshot) = detect_monitors(probe_window) else {
        return;
    };
    let host_area = main_window
        .and_then(|w| w.current_monitor().ok().flatten())
        .or_else(|| preview_window.current_monitor().ok().flatten())
        .map(|monitor| WorkArea::from(&monitor));

    // Prefer saved user-dragged center; otherwise keep current window center if already open.
    let anchor_center = load_media_preview_center(&media_preview_state_path(app)).or_else(|| {
        let pos = preview_window.outer_position().ok()?;
        let size = preview_window.outer_size().ok()?;
        if size.width == 0 || size.height == 0 {
            return None;
        }
        Some((
            f64::from(pos.x) + f64::from(size.width) * 0.5,
            f64::from(pos.y) + f64::from(size.height) * 0.5,
        ))
    });

    if let Some(frame) = compute_media_preview_frame_in_work_areas(
        anchor_center,
        &snapshot.work_areas,
        host_area,
        snapshot.primary,
        media_size,
    ) {
        apply_media_preview_frame(preview_window, frame, programmatic);
    }
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) fn track_media_preview_center(
    app: &AppHandle,
    window: &WebviewWindow,
    programmatic: Arc<AtomicBool>,
) {
    let path = media_preview_state_path(app);
    let center_state: Arc<Mutex<Option<(f64, f64)>>> = Arc::new(Mutex::new(None));
    let (sender, receiver) = mpsc::sync_channel(1);
    let worker_state = Arc::clone(&center_state);
    let worker_app = app.clone();

    thread::spawn(move || loop {
        match receiver.recv() {
            Ok(PersistSignal::Changed) => loop {
                match receiver.recv_timeout(WRITE_DEBOUNCE) {
                    Ok(PersistSignal::Changed) => {}
                    Ok(PersistSignal::Shutdown) | Err(RecvTimeoutError::Disconnected) => {
                        if let Some((cx, cy)) =
                            *worker_state.lock().unwrap_or_else(|e| e.into_inner())
                        {
                            let _ = persist_media_preview_center(&path, cx, cy);
                        }
                        return;
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        if let Some((cx, cy)) =
                            *worker_state.lock().unwrap_or_else(|e| e.into_inner())
                        {
                            if let Err(error) = persist_media_preview_center(&path, cx, cy) {
                                logging::write_app_log(
                                    &worker_app,
                                    "warn",
                                    "window-state",
                                    "Failed to persist media preview center",
                                    Some(&serde_json::json!({ "error": error })),
                                );
                            }
                        }
                        break;
                    }
                }
            },
            Ok(PersistSignal::Shutdown) | Err(_) => {
                if let Some((cx, cy)) = *worker_state.lock().unwrap_or_else(|e| e.into_inner()) {
                    let _ = persist_media_preview_center(&path, cx, cy);
                }
                return;
            }
        }
    });

    let event_window = window.clone();
    window.on_window_event(move |event| match event {
        WindowEvent::Moved(position)
            if !programmatic.load(AtomicOrdering::SeqCst) && is_normal_window(&event_window) =>
        {
            if let Ok(size) = event_window.outer_size() {
                if size.width > 0 && size.height > 0 {
                    let cx = f64::from(position.x) + f64::from(size.width) * 0.5;
                    let cy = f64::from(position.y) + f64::from(size.height) * 0.5;
                    *center_state.lock().unwrap_or_else(|e| e.into_inner()) = Some((cx, cy));
                    signal_change(&sender);
                }
            }
        }
        WindowEvent::Destroyed => {
            let _ = sender.send(PersistSignal::Shutdown);
        }
        _ => {}
    });
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct RestoredPreviewGeometry {
    position: tauri::Position,
    pub(crate) size: LogicalSize<f64>,
}

impl RestoredPreviewGeometry {
    pub(crate) fn apply_position(&self, window: &WebviewWindow) {
        let _ = window.set_position(self.position);
    }
}

pub(crate) fn image_preview_geometry(
    app: &AppHandle,
    main: &WebviewWindow,
) -> Option<RestoredPreviewGeometry> {
    let saved = load(&state_path(app, PREVIEW_STATE_FILE_NAME)).ok()??;
    if saved.version != STATE_VERSION {
        return None;
    }
    let snapshot = detect_monitors(main).ok()?;
    #[cfg(target_os = "macos")]
    {
        let logical = restored_logical_bounds(
            &saved,
            &snapshot.work_areas,
            snapshot.primary,
            PREVIEW_MIN_SIZE,
        )?;
        return Some(RestoredPreviewGeometry {
            position: tauri::Position::Logical(LogicalPosition::new(
                f64::from(logical.x),
                f64::from(logical.y),
            )),
            size: LogicalSize::new(f64::from(logical.width), f64::from(logical.height)),
        });
    }
    #[cfg(not(target_os = "macos"))]
    {
        let (bounds, scale) = restored_geometry(
            &saved,
            &snapshot.work_areas,
            snapshot.primary,
            PREVIEW_MIN_SIZE,
        )?;
        Some(RestoredPreviewGeometry {
            position: tauri::Position::Physical(PhysicalPosition::new(bounds.x, bounds.y)),
            size: PhysicalSize::new(bounds.width, bounds.height).to_logical(scale),
        })
    }
}

pub(crate) fn track_image_preview(app: &AppHandle, window: &WebviewWindow) {
    track(
        app,
        window,
        state_path(app, PREVIEW_STATE_FILE_NAME),
        PREVIEW_MIN_SIZE,
    );
}

pub(crate) fn recover_if_unreachable(window: &WebviewWindow) {
    let (Ok(position), Ok(size), Ok(monitors)) = (
        window.outer_position(),
        window.outer_size(),
        window.available_monitors(),
    ) else {
        return;
    };

    let current = WindowBounds {
        x: position.x,
        y: position.y,
        width: size.width,
        height: size.height,
    };
    let work_areas = monitors.iter().map(WorkArea::from).collect::<Vec<_>>();
    if has_reachable_title_bar(current, &work_areas) {
        return;
    }

    let Ok(Some(primary)) = window.primary_monitor() else {
        return;
    };
    let recovered = centered_bounds(current, WorkArea::from(&primary));
    let _ = window.set_position(PhysicalPosition::new(recovered.x, recovered.y));
}

fn apply_initial_bounds(
    app: &AppHandle,
    window: &WebviewWindow,
    saved: Option<PersistedWindowState>,
    snapshot: MonitorSnapshot,
) -> bool {
    let Some(_primary) = snapshot.primary else {
        logging::write_app_log(
            app,
            "warn",
            "window-state",
            "No primary monitor found; using the default maximized window",
            None,
        );
        return true;
    };

    if let Some(saved) = saved {
        #[cfg(target_os = "macos")]
        let restored = restored_logical_bounds(
            &saved,
            &snapshot.work_areas,
            snapshot.primary,
            (MIN_WIDTH, MIN_HEIGHT),
        );
        #[cfg(not(target_os = "macos"))]
        let restored = restored_bounds(&saved, &snapshot.work_areas, snapshot.primary);

        match restored {
            Some(bounds) => {
                #[cfg(target_os = "macos")]
                set_logical_bounds(app, window, bounds, "restore");
                #[cfg(not(target_os = "macos"))]
                set_bounds(app, window, bounds, "restore");
                return false;
            }
            None => {
                logging::write_app_log(
                    app,
                    "warn",
                    "window-state",
                    "Ignoring implausible saved window bounds",
                    Some(&serde_json::json!({
                        "bounds": saved.bounds,
                        "scaleFactor": saved.scale_factor,
                    })),
                );
            }
        }
    }

    true
}

fn maximize_without_fullscreen(app: &AppHandle, window: &WebviewWindow) {
    // A maximized window uses the current display work area. Fullscreen is a
    // separate macOS mode that hides the title bar and moves the app to a
    // dedicated Space, so explicitly leave it before requesting maximize.
    if matches!(window.is_fullscreen(), Ok(true)) {
        if let Err(error) = window.set_fullscreen(false) {
            logging::write_app_log(
                app,
                "warn",
                "window-state",
                "Failed to leave fullscreen before maximizing the main window",
                Some(&serde_json::json!({ "error": error.to_string() })),
            );
        }
    }

    if let Err(error) = window.maximize() {
        logging::write_app_log(
            app,
            "warn",
            "window-state",
            "Failed to maximize the main window",
            Some(&serde_json::json!({ "error": error.to_string() })),
        );
    }
}

fn detect_monitors(window: &WebviewWindow) -> tauri::Result<MonitorSnapshot> {
    let monitors = window.available_monitors()?;
    let primary = window.primary_monitor()?;
    Ok(MonitorSnapshot {
        work_areas: monitors.iter().map(WorkArea::from).collect(),
        primary: primary.as_ref().map(WorkArea::from),
    })
}

#[cfg(test)]
fn screen_bounds(area: WorkArea) -> WindowBounds {
    WindowBounds {
        x: area.x,
        y: area.y,
        width: area.width,
        height: area.height,
    }
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn set_bounds(app: &AppHandle, window: &WebviewWindow, bounds: WindowBounds, action: &str) {
    if let Err(error) = window.set_size(PhysicalSize::new(bounds.width, bounds.height)) {
        logging::write_app_log(
            app,
            "warn",
            "window-state",
            "Failed to apply window size",
            Some(&serde_json::json!({ "action": action, "error": error.to_string() })),
        );
    }
    if let Err(error) = window.set_position(PhysicalPosition::new(bounds.x, bounds.y)) {
        logging::write_app_log(
            app,
            "warn",
            "window-state",
            "Failed to apply window position",
            Some(&serde_json::json!({ "action": action, "error": error.to_string() })),
        );
    }
}

#[cfg(target_os = "macos")]
fn set_logical_bounds(app: &AppHandle, window: &WebviewWindow, bounds: WindowBounds, action: &str) {
    if let Err(error) = window.set_size(LogicalSize::new(
        f64::from(bounds.width),
        f64::from(bounds.height),
    )) {
        logging::write_app_log(
            app,
            "warn",
            "window-state",
            "Failed to apply window size",
            Some(&serde_json::json!({ "action": action, "error": error.to_string() })),
        );
    }
    if let Err(error) = window.set_position(LogicalPosition::new(
        f64::from(bounds.x),
        f64::from(bounds.y),
    )) {
        logging::write_app_log(
            app,
            "warn",
            "window-state",
            "Failed to apply window position",
            Some(&serde_json::json!({ "action": action, "error": error.to_string() })),
        );
    }
}

fn track(app: &AppHandle, window: &WebviewWindow, path: PathBuf, minimum: (u32, u32)) {
    let (Ok(position), Ok(size), Ok(scale_factor)) = (
        window.outer_position(),
        window.inner_size(),
        window.scale_factor(),
    ) else {
        return;
    };
    let state = Arc::new(Mutex::new(TrackedWindowState {
        bounds: WindowBounds {
            x: position.x,
            y: position.y,
            width: size.width,
            height: size.height,
        },
        scale_factor,
    }));
    let (sender, receiver) = mpsc::sync_channel(1);
    let worker_state = Arc::clone(&state);
    let worker_app = app.clone();

    thread::spawn(move || loop {
        match receiver.recv() {
            Ok(PersistSignal::Changed) => loop {
                match receiver.recv_timeout(WRITE_DEBOUNCE) {
                    Ok(PersistSignal::Changed) => {}
                    Ok(PersistSignal::Shutdown) | Err(RecvTimeoutError::Disconnected) => {
                        persist_latest(&worker_app, &path, &worker_state, minimum);
                        return;
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        persist_latest(&worker_app, &path, &worker_state, minimum);
                        break;
                    }
                }
            },
            Ok(PersistSignal::Shutdown) | Err(_) => {
                persist_latest(&worker_app, &path, &worker_state, minimum);
                return;
            }
        }
    });

    let event_window = window.clone();
    window.on_window_event(move |event| match event {
        WindowEvent::Resized(size) if is_normal_window(&event_window) => {
            update_size(&state, *size);
            signal_change(&sender);
        }
        WindowEvent::Moved(position) if is_normal_window(&event_window) => {
            update_position(&state, *position);
            signal_change(&sender);
        }
        WindowEvent::ScaleFactorChanged {
            scale_factor,
            new_inner_size,
            ..
        } if is_normal_window(&event_window) => {
            update_scale(&state, *new_inner_size, *scale_factor);
            signal_change(&sender);
        }
        WindowEvent::Destroyed => {
            let _ = sender.send(PersistSignal::Shutdown);
        }
        _ => {}
    });
}

fn is_normal_window(window: &WebviewWindow) -> bool {
    matches!(window.is_minimized(), Ok(false))
        && matches!(window.is_maximized(), Ok(false))
        && matches!(window.is_fullscreen(), Ok(false))
}

fn update_position(state: &Mutex<TrackedWindowState>, position: PhysicalPosition<i32>) {
    let mut state = state.lock().unwrap_or_else(|error| error.into_inner());
    state.bounds.x = position.x;
    state.bounds.y = position.y;
}

fn update_size(state: &Mutex<TrackedWindowState>, size: PhysicalSize<u32>) {
    let mut state = state.lock().unwrap_or_else(|error| error.into_inner());
    state.bounds.width = size.width;
    state.bounds.height = size.height;
}

fn update_scale(state: &Mutex<TrackedWindowState>, size: PhysicalSize<u32>, scale_factor: f64) {
    let mut state = state.lock().unwrap_or_else(|error| error.into_inner());
    state.bounds.width = size.width;
    state.bounds.height = size.height;
    state.scale_factor = scale_factor;
}

fn signal_change(sender: &SyncSender<PersistSignal>) {
    match sender.try_send(PersistSignal::Changed) {
        Ok(()) | Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {}
    }
}

fn persist_latest(
    app: &AppHandle,
    path: &Path,
    state: &Mutex<TrackedWindowState>,
    minimum: (u32, u32),
) {
    let state = *state.lock().unwrap_or_else(|error| error.into_inner());
    if !is_plausible(state.bounds, minimum) || !is_valid_scale_factor(state.scale_factor) {
        return;
    }
    let state = PersistedWindowState {
        version: STATE_VERSION,
        bounds: state.bounds,
        scale_factor: state.scale_factor,
    };
    if let Err(error) = persist(path, &state) {
        logging::write_app_log(
            app,
            "warn",
            "window-state",
            "Failed to persist window state",
            Some(&serde_json::json!({ "error": error })),
        );
    }
}

fn state_path(app: &AppHandle, filename: &str) -> PathBuf {
    app.path()
        .app_data_dir()
        .unwrap_or_else(|_| std::env::temp_dir().join("snack"))
        .join(filename)
}

fn load(path: &Path) -> Result<Option<PersistedWindowState>, String> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn persist(path: &Path, state: &PersistedWindowState) -> Result<(), String> {
    let directory = path
        .parent()
        .ok_or_else(|| "window state path has no parent".to_string())?;
    fs::create_dir_all(directory).map_err(|error| error.to_string())?;
    let bytes = serde_json::to_vec(state).map_err(|error| error.to_string())?;
    fs::write(path, bytes).map_err(|error| error.to_string())
}

#[cfg(test)]
fn safe_restored_bounds(
    saved: WindowBounds,
    work_areas: &[WorkArea],
    primary: Option<WorkArea>,
) -> Option<WindowBounds> {
    safe_restored_bounds_with_minimum(saved, work_areas, primary, (MIN_WIDTH, MIN_HEIGHT))
}

fn safe_restored_bounds_with_minimum(
    saved: WindowBounds,
    work_areas: &[WorkArea],
    primary: Option<WorkArea>,
    minimum: (u32, u32),
) -> Option<WindowBounds> {
    if !is_plausible(saved, minimum) {
        return None;
    }

    if let Some(area) = work_areas.iter().copied().find(|area| {
        title_bar_intersection(saved, *area).0 >= MIN_REACHABLE_TITLE_WIDTH
            && title_bar_intersection(saved, *area).1 >= MIN_REACHABLE_TITLE_HEIGHT
    }) {
        return Some(fit_oversized_window(saved, area));
    }

    primary.map(|area| centered_bounds(saved, area))
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn restored_bounds(
    saved: &PersistedWindowState,
    work_areas: &[WorkArea],
    primary: Option<WorkArea>,
) -> Option<WindowBounds> {
    restored_bounds_with_minimum(saved, work_areas, primary, (MIN_WIDTH, MIN_HEIGHT))
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn restored_bounds_with_minimum(
    saved: &PersistedWindowState,
    work_areas: &[WorkArea],
    primary: Option<WorkArea>,
    minimum: (u32, u32),
) -> Option<WindowBounds> {
    restored_geometry(saved, work_areas, primary, minimum).map(|(bounds, _)| bounds)
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn restored_geometry(
    saved: &PersistedWindowState,
    work_areas: &[WorkArea],
    primary: Option<WorkArea>,
    minimum: (u32, u32),
) -> Option<(WindowBounds, f64)> {
    if !is_valid_scale_factor(saved.scale_factor) {
        return None;
    }
    let target = work_areas
        .iter()
        .copied()
        .find(|area| has_reachable_title_bar(saved.bounds, &[*area]))
        .or(primary)?;
    let bounds = rescale_size(saved.bounds, saved.scale_factor, target.scale_factor)?;
    safe_restored_bounds_with_minimum(bounds, work_areas, primary, minimum)
        .map(|bounds| (bounds, target.scale_factor))
}

/// Normalize physical bounds and work areas into unified logical points so mixed-DPI
/// multi-monitor setups (e.g. 2x Retina primary + 1x external display) don't misplace windows.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn restored_logical_bounds(
    saved: &PersistedWindowState,
    work_areas: &[WorkArea],
    primary: Option<WorkArea>,
    minimum: (u32, u32),
) -> Option<WindowBounds> {
    if !is_valid_scale_factor(saved.scale_factor) {
        return None;
    }
    let logical_saved = to_logical_bounds(saved.bounds, saved.scale_factor)?;
    let logical_areas = work_areas
        .iter()
        .copied()
        .filter_map(to_logical_work_area)
        .collect::<Vec<_>>();
    let logical_primary = primary.and_then(to_logical_work_area);
    safe_restored_bounds_with_minimum(logical_saved, &logical_areas, logical_primary, minimum)
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn to_logical_bounds(bounds: WindowBounds, scale_factor: f64) -> Option<WindowBounds> {
    if !is_valid_scale_factor(scale_factor) {
        return None;
    }
    Some(WindowBounds {
        x: (f64::from(bounds.x) / scale_factor).round() as i32,
        y: (f64::from(bounds.y) / scale_factor).round() as i32,
        width: (f64::from(bounds.width) / scale_factor).round() as u32,
        height: (f64::from(bounds.height) / scale_factor).round() as u32,
    })
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn to_logical_work_area(area: WorkArea) -> Option<WorkArea> {
    if !is_valid_scale_factor(area.scale_factor) {
        return None;
    }
    Some(WorkArea {
        x: (f64::from(area.x) / area.scale_factor).round() as i32,
        y: (f64::from(area.y) / area.scale_factor).round() as i32,
        width: (f64::from(area.width) / area.scale_factor).round() as u32,
        height: (f64::from(area.height) / area.scale_factor).round() as u32,
        scale_factor: 1.0,
    })
}

fn rescale_size(
    mut bounds: WindowBounds,
    saved_scale_factor: f64,
    target_scale_factor: f64,
) -> Option<WindowBounds> {
    if !is_valid_scale_factor(saved_scale_factor) || !is_valid_scale_factor(target_scale_factor) {
        return None;
    }
    let ratio = target_scale_factor / saved_scale_factor;
    bounds.width = (f64::from(bounds.width) * ratio).round() as u32;
    bounds.height = (f64::from(bounds.height) * ratio).round() as u32;
    Some(bounds)
}

fn is_valid_scale_factor(scale_factor: f64) -> bool {
    scale_factor.is_finite() && (MIN_SCALE_FACTOR..=MAX_SCALE_FACTOR).contains(&scale_factor)
}

fn is_plausible(bounds: WindowBounds, minimum: (u32, u32)) -> bool {
    bounds.width >= minimum.0
        && bounds.height >= minimum.1
        && bounds.width <= MAX_DIMENSION
        && bounds.height <= MAX_DIMENSION
        && bounds.x.unsigned_abs() <= MAX_COORDINATE as u32
        && bounds.y.unsigned_abs() <= MAX_COORDINATE as u32
}

fn has_reachable_title_bar(bounds: WindowBounds, work_areas: &[WorkArea]) -> bool {
    work_areas.iter().any(|area| {
        let (width, height) = title_bar_intersection(bounds, *area);
        width >= MIN_REACHABLE_TITLE_WIDTH && height >= MIN_REACHABLE_TITLE_HEIGHT
    })
}

fn title_bar_intersection(bounds: WindowBounds, area: WorkArea) -> (i64, i64) {
    let title_right = i64::from(bounds.x) + i64::from(bounds.width);
    let title_bottom = i64::from(bounds.y) + i64::from(TITLE_BAR_HEIGHT.min(bounds.height));
    let area_right = i64::from(area.x) + i64::from(area.width);
    let area_bottom = i64::from(area.y) + i64::from(area.height);
    let width = (title_right.min(area_right) - i64::from(bounds.x).max(i64::from(area.x))).max(0);
    let height =
        (title_bottom.min(area_bottom) - i64::from(bounds.y).max(i64::from(area.y))).max(0);
    (width, height)
}

fn fit_oversized_window(mut bounds: WindowBounds, area: WorkArea) -> WindowBounds {
    if bounds.width > area.width {
        bounds.width = area.width;
        bounds.x = area.x;
    }
    if bounds.height > area.height {
        bounds.height = area.height;
        bounds.y = area.y;
    }
    bounds
}

fn centered_bounds(mut bounds: WindowBounds, area: WorkArea) -> WindowBounds {
    bounds.width = bounds.width.min(area.width);
    bounds.height = bounds.height.min(area.height);
    bounds.x =
        i64_to_i32(i64::from(area.x) + (i64::from(area.width) - i64::from(bounds.width)) / 2);
    bounds.y =
        i64_to_i32(i64::from(area.y) + (i64::from(area.height) - i64::from(bounds.height)) / 2);
    bounds
}

fn i64_to_i32(value: i64) -> i32 {
    value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{
        has_reachable_title_bar, load, persist, restored_bounds, safe_restored_bounds,
        screen_bounds, PersistedWindowState, WindowBounds, WorkArea, MIN_HEIGHT, MIN_WIDTH,
        STATE_VERSION,
    };

    static TEMP_FILE_SEQUENCE: AtomicUsize = AtomicUsize::new(0);

    const PRIMARY: WorkArea = WorkArea {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
        scale_factor: 1.0,
    };

    #[test]
    fn preview_restores_compact_bounds_on_external_display_and_recovers_when_disconnected() {
        let external = WorkArea {
            x: -2560,
            y: 0,
            width: 2560,
            height: 1440,
            scale_factor: 2.0,
        };
        let saved = PersistedWindowState {
            version: STATE_VERSION,
            bounds: WindowBounds {
                x: -2100,
                y: 130,
                width: 800,
                height: 600,
            },
            scale_factor: 2.0,
        };
        let restore = |areas: &[WorkArea]| {
            super::restored_bounds_with_minimum(
                &saved,
                areas,
                Some(PRIMARY),
                super::PREVIEW_MIN_SIZE,
            )
        };

        assert_eq!(restore(&[PRIMARY, external]), Some(saved.bounds));
        assert_eq!(
            restore(&[PRIMARY]),
            Some(WindowBounds {
                x: 760,
                y: 390,
                width: 400,
                height: 300
            })
        );
    }

    #[test]
    fn startup_bounds_match_the_current_screen_work_area() {
        assert_eq!(
            screen_bounds(PRIMARY),
            WindowBounds {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            }
        );
    }

    #[test]
    fn preserves_reachable_bounds() {
        let saved = WindowBounds {
            x: 100,
            y: 80,
            width: 1280,
            height: 800,
        };

        assert_eq!(
            safe_restored_bounds(saved, &[PRIMARY], Some(PRIMARY)),
            Some(saved)
        );
    }

    #[test]
    fn preserves_saved_full_work_area_bounds() {
        let saved = PersistedWindowState {
            version: STATE_VERSION,
            bounds: screen_bounds(PRIMARY),
            scale_factor: PRIMARY.scale_factor,
        };

        assert_eq!(
            restored_bounds(&saved, &[PRIMARY], Some(PRIMARY)),
            Some(screen_bounds(PRIMARY))
        );
    }

    #[test]
    fn recenters_a_window_with_only_a_corner_visible() {
        let saved = WindowBounds {
            x: 1880,
            y: 1040,
            width: 1280,
            height: 800,
        };

        assert_eq!(
            safe_restored_bounds(saved, &[PRIMARY], Some(PRIMARY)),
            Some(WindowBounds {
                x: 320,
                y: 140,
                width: 1280,
                height: 800,
            })
        );
    }

    #[test]
    fn accepts_negative_coordinates_on_a_secondary_monitor() {
        let secondary = WorkArea {
            x: -1920,
            y: 0,
            width: 1920,
            height: 1080,
            scale_factor: 1.0,
        };
        let saved = WindowBounds {
            x: -1700,
            y: 100,
            width: 1280,
            height: 800,
        };

        assert_eq!(
            safe_restored_bounds(saved, &[PRIMARY, secondary], Some(PRIMARY)),
            Some(saved)
        );
    }

    #[test]
    fn rejects_corrupt_or_too_small_dimensions() {
        let saved = WindowBounds {
            x: 0,
            y: 0,
            width: MIN_WIDTH - 1,
            height: MIN_HEIGHT - 1,
        };

        assert_eq!(safe_restored_bounds(saved, &[PRIMARY], Some(PRIMARY)), None);
    }

    #[test]
    fn rescales_saved_size_for_the_current_display() {
        let saved = PersistedWindowState {
            version: STATE_VERSION,
            bounds: WindowBounds {
                x: 100,
                y: 80,
                width: 2560,
                height: 1720,
            },
            scale_factor: 2.0,
        };

        assert_eq!(
            restored_bounds(&saved, &[PRIMARY], Some(PRIMARY)),
            Some(WindowBounds {
                x: 100,
                y: 80,
                width: 1280,
                height: 860,
            })
        );
    }

    #[test]
    fn uses_the_saved_windows_target_display_scale() {
        let secondary = WorkArea {
            x: 1920,
            y: 0,
            width: 3840,
            height: 2160,
            scale_factor: 2.0,
        };
        let saved = PersistedWindowState {
            version: STATE_VERSION,
            bounds: WindowBounds {
                x: 2100,
                y: 100,
                width: 1280,
                height: 800,
            },
            scale_factor: 1.0,
        };

        assert_eq!(
            restored_bounds(&saved, &[PRIMARY, secondary], Some(PRIMARY)),
            Some(WindowBounds {
                x: 2100,
                y: 100,
                width: 2560,
                height: 1600,
            })
        );
    }

    #[test]
    fn rejects_an_invalid_saved_scale_factor() {
        let saved = PersistedWindowState {
            version: STATE_VERSION,
            bounds: WindowBounds {
                x: 100,
                y: 80,
                width: 1280,
                height: 800,
            },
            scale_factor: 0.0,
        };

        assert_eq!(restored_bounds(&saved, &[PRIMARY], Some(PRIMARY)), None);
    }

    #[test]
    fn title_bar_must_be_reachable_not_just_the_window_body() {
        let bounds = WindowBounds {
            x: 200,
            y: -500,
            width: 1280,
            height: 800,
        };

        assert!(!has_reachable_title_bar(bounds, &[PRIMARY]));
    }

    #[test]
    fn persists_and_loads_window_state() {
        let sequence = TEMP_FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "snack-window-state-{}-{sequence}.json",
            std::process::id()
        ));
        let expected = WindowBounds {
            x: -1200,
            y: 50,
            width: 1280,
            height: 800,
        };

        persist(
            &path,
            &PersistedWindowState {
                version: STATE_VERSION,
                bounds: expected,
                scale_factor: 1.25,
            },
        )
        .unwrap();
        let loaded = load(&path).unwrap().unwrap();
        let _ = std::fs::remove_file(path);

        assert_eq!(loaded.version, STATE_VERSION);
        assert_eq!(loaded.bounds, expected);
        assert_eq!(loaded.scale_factor, 1.25);
    }

    #[test]
    fn restores_logical_bounds_accurately_across_mixed_dpi_extended_displays() {
        // Primary: 1440x900 logical @ 2.0x -> physical (0, 0, 2880, 1800)
        let retina_primary = WorkArea {
            x: 0,
            y: 0,
            width: 2880,
            height: 1800,
            scale_factor: 2.0,
        };
        // External on right: 1920x1080 logical @ 1.0x -> physical (1440, 0, 1920, 1080)
        let external_1x = WorkArea {
            x: 1440,
            y: 0,
            width: 1920,
            height: 1080,
            scale_factor: 1.0,
        };
        // Saved on external 1.0x display at logical (1600, 120, 960, 720)
        let saved = PersistedWindowState {
            version: STATE_VERSION,
            bounds: WindowBounds {
                x: 1600,
                y: 120,
                width: 960,
                height: 720,
            },
            scale_factor: 1.0,
        };

        assert_eq!(
            super::restored_logical_bounds(
                &saved,
                &[retina_primary, external_1x],
                Some(retina_primary),
                super::PREVIEW_MIN_SIZE,
            ),
            Some(WindowBounds {
                x: 1600,
                y: 120,
                width: 960,
                height: 720,
            })
        );

        // When external display is disconnected, center on the 1440x900 logical primary.
        assert_eq!(
            super::restored_logical_bounds(
                &saved,
                &[retina_primary],
                Some(retina_primary),
                super::PREVIEW_MIN_SIZE,
            ),
            Some(WindowBounds {
                x: 240,
                y: 90,
                width: 960,
                height: 720,
            })
        );
    }

    #[test]
    fn rejects_the_minimum_signed_coordinate_without_overflowing() {
        let bounds = WindowBounds {
            x: i32::MIN,
            y: i32::MIN,
            width: 1280,
            height: 800,
        };

        assert_eq!(
            safe_restored_bounds(bounds, &[PRIMARY], Some(PRIMARY)),
            None
        );
    }

    #[test]
    fn computes_media_preview_size_with_1_to_1_and_88_percent_short_side_cap() {
        // 1920x1080 screen -> short side = 1080, 88% cap = 950.4
        // 1. Small/normal image (800x600): long side 800 <= 1080 -> 1:1
        assert_eq!(
            super::compute_media_preview_logical_size(Some((800, 600)), 1920.0, 1080.0),
            (800.0, 600.0)
        );
        // 2. Large landscape (2400x1600): long side 2400 > 1080 -> scale = 950.4 / 2400 = 0.396 -> 950 x 634
        assert_eq!(
            super::compute_media_preview_logical_size(Some((2400, 1600)), 1920.0, 1080.0),
            (950.0, 634.0)
        );
        // 3. Tall portrait (750x3000): long side 3000 > 1080 -> scale = 950.4 / 3000 = 0.3168 -> 238 x 950 -> width clamped to min 360
        assert_eq!(
            super::compute_media_preview_logical_size(Some((750, 3000)), 1920.0, 1080.0),
            (360.0, 950.0)
        );
        // 4. Tiny image (100x80): clamped to min window 360x260
        assert_eq!(
            super::compute_media_preview_logical_size(Some((100, 80)), 1920.0, 1080.0),
            (360.0, 260.0)
        );
        // 5. Unknown dimensions -> fallback 640x480
        assert_eq!(
            super::compute_media_preview_logical_size(None, 1920.0, 1080.0),
            (640.0, 480.0)
        );
    }

    #[test]
    fn centers_media_preview_on_extended_host_screen_and_remembers_center() {
        let external = WorkArea {
            x: 1920,
            y: 0,
            width: 2560,
            height: 1440,
            scale_factor: 1.0,
        };
        // Default: no saved center, main window is on external display -> center on external display
        let frame = super::compute_media_preview_frame_in_work_areas(
            None,
            &[PRIMARY, external],
            Some(external),
            Some(PRIMARY),
            Some((800, 600)),
        )
        .unwrap();
        assert_eq!(frame.position, tauri::PhysicalPosition::new(1920 + (2560 - 800) / 2, (1440 - 600) / 2));
        assert_eq!(frame.logical_size, tauri::LogicalSize::new(800.0, 600.0));

        // Saved center on external display -> preserve center with new media size
        let saved_center = (2400.0, 700.0);
        let moved = super::compute_media_preview_frame_in_work_areas(
            Some(saved_center),
            &[PRIMARY, external],
            Some(PRIMARY),
            Some(PRIMARY),
            Some((600, 400)),
        )
        .unwrap();
        assert_eq!(moved.position, tauri::PhysicalPosition::new(2100, 500));
        assert_eq!(moved.logical_size, tauri::LogicalSize::new(600.0, 400.0));

        // External display disconnected -> fall back to centering on current host/primary display
        let recovered = super::compute_media_preview_frame_in_work_areas(
            Some(saved_center),
            &[PRIMARY],
            Some(PRIMARY),
            Some(PRIMARY),
            Some((600, 400)),
        )
        .unwrap();
        assert_eq!(recovered.position, tauri::PhysicalPosition::new((1920 - 600) / 2, (1080 - 400) / 2));

        // Near-edge saved center with larger media -> clamped inside visible work area
        let clamped = super::compute_media_preview_frame_in_work_areas(
            Some((100.0, 100.0)),
            &[PRIMARY],
            Some(PRIMARY),
            Some(PRIMARY),
            Some((800, 600)),
        )
        .unwrap();
        assert_eq!(clamped.position, tauri::PhysicalPosition::new(0, 0));
    }

    #[test]
    fn persists_and_loads_media_preview_center_v2() {
        let sequence = TEMP_FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "snack-media-center-{}-{sequence}.json",
            std::process::id()
        ));
        super::persist_media_preview_center(&path, 1234.5, 678.5).unwrap();
        assert_eq!(super::load_media_preview_center(&path), Some((1234.5, 678.5)));
        let _ = std::fs::remove_file(path);
    }
}
