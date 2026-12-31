//! Local meeting recording: orchestration, commands, state persistence and
//! crash recovery.
//!
//! Owns the resource state machine (local model install) and the meeting task
//! state machine (recording → local transcription → Snack chat handoff), plus
//! the native recording overlay.

mod audio;
mod audio_usage;
pub(crate) mod audio_read;
mod capture;
#[cfg(target_os = "macos")]
mod capture_macos;
#[cfg(target_os = "windows")]
mod capture_windows;
mod catalog;
mod install;
mod notifications;
mod note_notifications;
pub(crate) mod note_overlay;
mod note_overlay_lifecycle;
pub(crate) mod overlay;
pub(crate) mod overlay_locale;
mod permissions;
mod python_process;
mod python_runtime;
mod record_history;
pub(crate) mod quick_access;
pub(crate) mod reminder;
#[cfg(target_os = "macos")]
mod reminder_macos;
pub(crate) mod shortcut_policy;
mod state;
mod transcribe;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::LazyLock;
use std::sync::{Arc, Mutex};

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, WebviewWindow};

use capture::{check_capture_permissions, LiveCaptureStatus, Recorder};
use catalog::{catalog, platform_label, CatalogModel};
use install::InstallManager;
use permissions::PermissionAccess;
#[cfg(target_os = "macos")]
use permissions::request_mac_permissions;
use state::{
    normalize_transcript_file_name, now_rfc3339, unix_millis, MeetingSettings, MeetingStore,
    MeetingTask, ResourceState, ResourceStatus, TaskState, Transcript, TranscriptAssetState,
};

const STATE_EVENT: &str = "meeting-state";
const TRANSCRIPTION_PROGRESS_EVENT: &str = "meeting-transcription-progress";
const MIN_RECORDING_DISK_BYTES: u64 = 200 * 1024 * 1024; // 200 MB headroom

const LOW_DISK_FINGERPRINT_THRESHOLD_BYTES: u64 = 500 * 1024 * 1024;

struct SnapshotRequest {
    app: AppHandle,
    known_version: Option<u64>,
    reply: tokio::sync::oneshot::Sender<Option<MeetingSnapshot>>,
}

pub(crate) struct SnapshotWorker {
    tx: std::sync::mpsc::Sender<SnapshotRequest>,
}

impl SnapshotWorker {
    fn start(store: MeetingStore) -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<SnapshotRequest>();
        std::thread::Builder::new()
            .name("snack-meeting-snapshot".to_string())
            .spawn(move || {
                while let Ok(request) = rx.recv() {
                    let result =
                        resolve_snapshot_if_changed(&request.app, &store, request.known_version);
                    let _ = request.reply.send(result);
                }
            })
            .expect("failed to start meeting snapshot worker");
        Self { tx }
    }

    async fn query(
        &self,
        app: AppHandle,
        known_version: Option<u64>,
    ) -> Result<Option<MeetingSnapshot>, String> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(SnapshotRequest {
                app,
                known_version,
                reply: reply_tx,
            })
            .map_err(|_| "meeting snapshot worker unavailable".to_string())?;
        reply_rx
            .await
            .map_err(|_| "meeting snapshot worker dropped response".to_string())
    }
}

pub(crate) struct MeetingManagerState {
    pub(crate) store: MeetingStore,
    pub(crate) manager: Arc<InstallManager>,
    pub(crate) recorder: Mutex<Option<Recorder>>,
    recording_task_update: Mutex<()>,
    recording_projects: Mutex<Vec<overlay::RecordingProjectOption>>,
    recording_overlay_enabled: AtomicBool,
    inline_recording_mode: AtomicBool,
    pub(crate) reminder: reminder::RecordingReminderMonitor,
    background_notes_active: AtomicBool,
    snapshot_worker: SnapshotWorker,
}

static RECORDING_ID_COUNTER: AtomicU64 = AtomicU64::new(0);
static ACTIVE_TRANSCRIPTIONS: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));
static PENDING_TRANSCRIPTION_RESTARTS: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));
/// Stop handle per running worker so a command can terminate the Python child
/// immediately instead of waiting for the next progress heartbeat.
static TRANSCRIPTION_CONTROLS: LazyLock<Mutex<HashMap<String, Arc<transcribe::TranscriptionControl>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static TRANSCRIPTION_GATE: Mutex<()> = Mutex::new(());

// ---------------------------------------------------------------------------
// Snapshot
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CatalogInfo {
    key: &'static str,
    display_name: &'static str,
    size_bytes: u64,
    installed_size_bytes: u64,
    languages: &'static str,
    capabilities: &'static str,
    default: bool,
}

impl From<&CatalogModel> for CatalogInfo {
    fn from(model: &CatalogModel) -> Self {
        Self {
            key: model.key.as_str(),
            display_name: model.display_name,
            size_bytes: model.size_bytes,
            installed_size_bytes: model.installed_size_bytes(),
            languages: model.languages,
            capabilities: model.capabilities,
            default: model.key == catalog::ModelKey::DEFAULT,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PermissionStatus {
    microphone: &'static str,
    system_audio: &'static str,
}

fn permission_status(
    microphone: PermissionAccess,
    system_audio: PermissionAccess,
) -> PermissionStatus {
    PermissionStatus {
        microphone: microphone.as_str(),
        system_audio: system_audio.as_str(),
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MeetingSnapshot {
    snapshot_version: u64,
    history_revision: u64,
    available: bool,
    supported_platform: bool,
    recording_reminder_supported: bool,
    capabilities: MeetingCapabilities,
    platform: String,
    resource: ResourceStatus,
    task: Option<MeetingTask>,
    tasks: Vec<MeetingTask>,
    settings: MeetingSettings,
    shortcut_policy: Option<shortcut_policy::PolicySnapshot>,
    catalog: Vec<CatalogInfo>,
    permissions: Option<PermissionStatus>,
    disk_free_bytes: Option<u64>,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
struct MeetingCapabilities {
    audio_retention: bool,
    persistent_record_history: bool,
    record_note_binding: bool,
    transcript_project_assets: bool,
    transcription_task_controls: bool,
    transcription_stop: bool,
    inline_recording: bool,
    deferred_transcription: bool,
    local_audio_retention: bool,
    shortcut_policy_migration: bool,
}

impl MeetingCapabilities {
    fn current() -> Self {
        Self {
            audio_retention: true,
            persistent_record_history: true,
            record_note_binding: true,
            transcript_project_assets: true,
            transcription_task_controls: true,
            transcription_stop: true,
            inline_recording: true,
            deferred_transcription: true,
            local_audio_retention: true,
            shortcut_policy_migration: true,
        }
    }
}

fn disk_free_bucket(disk_free_bytes: Option<u64>) -> u64 {
    match disk_free_bytes {
        None => 0,
        Some(bytes) if bytes >= LOW_DISK_FINGERPRINT_THRESHOLD_BYTES => u64::MAX,
        Some(bytes) => (bytes / (1024 * 1024)).max(1),
    }
}

fn compute_snapshot_version(store: &MeetingStore, disk_free_bytes: Option<u64>) -> u64 {
    let account_key = shortcut_policy::account_key();
    store.snapshot_fingerprint(account_key.as_deref(), disk_free_bucket(disk_free_bytes))
}

fn build_snapshot_for_disk(
    store: &MeetingStore,
    disk_free_bytes: Option<u64>,
) -> MeetingSnapshot {
    let resource = store.load_resource();
    let mut tasks = store.load_task_records();
    let history_revision =
        store.decorate_record_history(&mut tasks, shortcut_policy::account_key().as_deref());
    let snapshot_version = compute_snapshot_version(store, disk_free_bytes);
    // Permissions are NOT probed here: the ScreenCaptureKit probe can trigger
    // the system permission prompt, and snapshots are emitted frequently
    // (and polled). Explicit checks only (meeting_check_permissions /
    // start_recording).
    MeetingSnapshot {
        snapshot_version,
        history_revision,
        available: true,
        supported_platform: cfg!(any(target_os = "macos", target_os = "windows")),
        recording_reminder_supported: reminder::supported(),
        capabilities: MeetingCapabilities::current(),
        platform: platform_label(),
        resource,
        task: store.load_task(),
        tasks,
        settings: store.load_settings(),
        shortcut_policy: shortcut_policy::snapshot(store),
        catalog: catalog().iter().map(CatalogInfo::from).collect(),
        permissions: None,
        disk_free_bytes,
    }
}

pub(crate) fn build_snapshot(store: &MeetingStore) -> MeetingSnapshot {
    let disk_free_bytes = install::free_disk_bytes(store).ok();
    build_snapshot_for_disk(store, disk_free_bytes)
}

fn resolve_snapshot_for_store(
    store: &MeetingStore,
    known_version: Option<u64>,
) -> Option<MeetingSnapshot> {
    let disk_free_bytes = install::free_disk_bytes(store).ok();
    let snapshot_version = compute_snapshot_version(store, disk_free_bytes);
    if known_version == Some(snapshot_version) {
        return None;
    }
    Some(build_snapshot_for_disk(store, disk_free_bytes))
}

fn resolve_snapshot_if_changed(
    app: &AppHandle,
    store: &MeetingStore,
    known_version: Option<u64>,
) -> Option<MeetingSnapshot> {
    let snapshot = resolve_snapshot_for_store(store, known_version)?;
    allow_recording_audio(app, &snapshot);
    Some(snapshot)
}

pub(crate) fn emit_state(app: &AppHandle, store: &MeetingStore) {
    let snapshot = build_snapshot(store);
    allow_recording_audio(app, &snapshot);
    sync_meeting_blocker_from_snapshot(app, &snapshot);
    let _ = app.emit(STATE_EVENT, snapshot);
    crate::bridge::notify_update_queue(app);
}

fn sync_meeting_blocker_from_snapshot(app: &AppHandle, snapshot: &MeetingSnapshot) {
    let Some(state) = app.try_state::<MeetingManagerState>() else {
        return;
    };
    let recorder_active = state.recorder.lock().expect("recorder poisoned").is_some();
    let background_notes_active = state.background_notes_active.load(Ordering::Relaxed);
    let reason = desktop_update_block_reason_from_state(
        recorder_active,
        background_notes_active,
        snapshot.task.as_ref(),
        &snapshot.tasks,
        snapshot.resource.state,
    );
    crate::task_queue::set_meeting_blocker(app, reason);
}

fn sync_meeting_blocker(app: &AppHandle) {
    let reason = desktop_update_block_reason(app);
    crate::task_queue::set_meeting_blocker(app, reason);
}

// Grant only concrete audio files already known to the native recording store.
// An empty static asset scope keeps other local files inaccessible; Tauri supplies
// byte-range responses for playback and full responses for cloud upload.
static ALLOWED_RECORDING_AUDIO_PATHS: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

fn allow_recording_audio(app: &AppHandle, snapshot: &MeetingSnapshot) {
    let scope = app.asset_protocol_scope();
    let mut allowed = ALLOWED_RECORDING_AUDIO_PATHS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    for task in snapshot.tasks.iter().chain(snapshot.task.iter()) {
        if let Some(path) = &task.audio_path {
            if allowed.contains(path) {
                continue;
            }
            if std::path::Path::new(path).is_file() && scope.allow_file(path).is_ok() {
                allowed.insert(path.clone());
            }
        }
    }
}

pub(crate) fn desktop_update_block_reason(app: &AppHandle) -> Option<String> {
    let state = app.try_state::<MeetingManagerState>()?;
    let recorder_active = state.recorder.lock().expect("recorder poisoned").is_some();
    let background_notes_active = state.background_notes_active.load(Ordering::Relaxed);
    let current = state.store.load_task();
    let records = state.store.load_task_records();
    let resource_state = state.store.load_resource().state;
    desktop_update_block_reason_from_state(
        recorder_active,
        background_notes_active,
        current.as_ref(),
        &records,
        resource_state,
    )
}

fn desktop_update_block_reason_from_state(
    recorder_active: bool,
    background_notes_active: bool,
    current: Option<&MeetingTask>,
    records: &[MeetingTask],
    resource_state: ResourceState,
) -> Option<String> {
    let any_task = |predicate: fn(&MeetingTask) -> bool| {
        records.iter().any(predicate) || current.is_some_and(predicate)
    };
    if recorder_active || any_task(|task| task.state.blocks_recording()) {
        return Some("正在录音，结束录音并处理完成后将自动更新桌面端".to_string());
    }
    if any_task(|task| task.state == TaskState::TranscribingLocal) {
        return Some("音频正在转写中，完成后将自动更新桌面端".to_string());
    }
    if background_notes_active
        || any_task(|task| {
            task.state == TaskState::GeneratingNotes
                || task.transcript_asset_state == TranscriptAssetState::Uploading
        })
    {
        return Some("会议纪要或转写文件正在处理中，完成后将自动更新桌面端".to_string());
    }
    // TranscriptionPaused terminates the native worker and persists a resumable
    // task, so restarting for an update while paused is safe.
    if !resource_state.is_idle() {
        return Some(
            if resource_state == ResourceState::Paused {
                "本地模型安装已暂停，继续完成或取消安装后将自动更新桌面端"
            } else {
                "本地模型资源正在安装，完成后将自动更新桌面端"
            }
            .to_string(),
        );
    }
    None
}

/// Pausing terminates the native worker and persists a resumable task, so it
/// is safe to restart the desktop app for an update while that task is paused.
fn task_blocks_desktop_update(task: &MeetingTask) -> bool {
    task.state.is_active() && task.state != TaskState::TranscriptionPaused
}

fn has_desktop_update_blocking_task(store: &MeetingStore) -> bool {
    has_desktop_update_blocking_state(store.load_task(), store.load_task_records())
}

fn has_desktop_update_blocking_state(
    current: Option<MeetingTask>,
    records: Vec<MeetingTask>,
) -> bool {
    records.iter().any(task_blocks_desktop_update)
        || current.as_ref().is_some_and(task_blocks_desktop_update)
}

pub(crate) fn site_switch_block_reason(app: &AppHandle) -> Option<String> {
    let state = app.try_state::<MeetingManagerState>()?;
    if state.recorder.lock().expect("recorder poisoned").is_some() {
        return Some("正在录音，结束录音后再切换站点".to_string());
    }
    if has_site_switch_blocking_task(&state.store) {
        return Some("会议内容仍在处理中，完成后再切换站点".to_string());
    }
    if state.background_notes_active.load(Ordering::Relaxed) {
        return Some("会议纪要正在生成，完成后再切换站点".to_string());
    }
    None
}

pub(crate) fn cache_reset_block_reason(app: &AppHandle) -> Option<String> {
    let state = app.try_state::<MeetingManagerState>()?;
    if state.recorder.lock().expect("recorder poisoned").is_some() {
        return Some(crate::i18n::t(app, "desktop.clearCacheRecordingBlocked"));
    }
    if has_desktop_update_blocking_task(&state.store) {
        return Some(crate::i18n::t(app, "desktop.clearCacheTaskBlocked"));
    }
    if !state.store.load_resource().state.is_idle() {
        return Some(crate::i18n::t(app, "desktop.clearCacheResourceBlocked"));
    }
    if state.background_notes_active.load(Ordering::Relaxed) {
        return Some(crate::i18n::t(app, "desktop.clearCacheNotesBlocked"));
    }
    None
}

fn has_site_switch_blocking_task(store: &MeetingStore) -> bool {
    has_site_switch_blocking_state(store.load_task(), store.load_task_records())
}

fn has_site_switch_blocking_state(current: Option<MeetingTask>, records: Vec<MeetingTask>) -> bool {
    records
        .into_iter()
        .any(|task| task_blocks_site_switch(&task))
        || current.is_some_and(|task| task_blocks_site_switch(&task))
}

fn task_blocks_site_switch(task: &MeetingTask) -> bool {
    task.state.blocks_site_switch() || task.transcript_asset_state.is_active()
}

#[cfg(test)]
fn task_with_state(state: TaskState) -> MeetingTask {
    MeetingTask::new("site-switch-test".to_string(), "zh".to_string()).with_state(state)
}

#[cfg(test)]
fn site_switch_is_blocked_by_state(state: TaskState) -> bool {
    has_site_switch_blocking_state(None, vec![task_with_state(state)])
}

// ---------------------------------------------------------------------------
// Initialization & crash recovery
// ---------------------------------------------------------------------------

pub(crate) fn initialize(app: &AppHandle) -> Result<(), String> {
    let store = MeetingStore::open(app)?;
    if let Err(error) = shortcut_policy::initialize(&store) {
        crate::logging::write_app_log(
            app,
            "warn",
            "meeting",
            "shortcut policy unavailable; preserving settings",
            Some(&serde_json::json!({ "error": error })),
        );
    }
    let manager = Arc::new(InstallManager::new());
    let reminder_enabled = store.load_settings().recording_reminder_enabled;
    let reminder = reminder::RecordingReminderMonitor::new(app.clone());
    let snapshot_worker = SnapshotWorker::start(store.clone_for_task());
    app.manage(MeetingManagerState {
        store: store.clone_for_task(),
        manager: Arc::clone(&manager),
        recorder: Mutex::new(None),
        recording_task_update: Mutex::new(()),
        recording_projects: Mutex::new(Vec::new()),
        recording_overlay_enabled: AtomicBool::new(true),
        inline_recording_mode: AtomicBool::new(false),
        reminder,
        background_notes_active: AtomicBool::new(false),
        snapshot_worker,
    });
    note_overlay::initialize(app);

    // Resource reconciliation (downloads/verification never survive a crash).
    let resource = install::reconcile_resource(&store, &manager);
    if resource.state == ResourceState::Ready && install::installed_needs_update(&store, &resource)
    {
        let mut resource = store.load_resource();
        resource = resource.with_state(ResourceState::UpdateRequired);
        resource.error = Some("本地模型有可用的新版本，请确认后更新".to_string());
        let _ = store.save_resource(&resource);
    }
    emit_state(app, &store);

    // Task reconciliation.
    reconcile_tasks(app, &store);
    app.state::<MeetingManagerState>()
        .reminder
        .set_enabled(reminder_enabled);
    if let Err(error) = quick_access::register_saved_shortcut(app, &store) {
        crate::logging::write_app_log(
            app,
            "warn",
            "meeting",
            "meeting shortcut registration failed",
            Some(&serde_json::json!({ "error": error })),
        );
    }

    crate::logging::write_app_log(
        app,
        "info",
        "meeting",
        "meeting feature initialized",
        Some(&serde_json::json!({
            "resourceState": store.load_resource().state,
        })),
    );
    Ok(())
}

fn reconcile_tasks(app: &AppHandle, store: &MeetingStore) {
    if let Some(mut task) = store.load_task() {
        if normalize_retained_task(&mut task) {
            let _ = store.save_task(&task);
        }
        let _ = store.save_task_record(&task);
    }
    for mut task in store.load_task_records() {
        if normalize_retained_task(&mut task) {
            let _ = store.save_task_progress(&task);
        }
    }
    reconcile_current_task(app, store);
    settle_interrupted_captures(app, store);
    let current_task_id = store.load_task().map(|task| task.recording_id);
    for task in store.load_task_records() {
        if task.state == TaskState::TranscribingLocal
            && current_task_id.as_deref() != Some(task.recording_id.as_str())
        {
            spawn_transcription(
                app.clone(),
                store.clone_for_task(),
                task.recording_id.clone(),
            );
        }
    }
    if let Err(error) = store.prune_recording_audio(10) {
        crate::logging::write_app_log(
            app,
            "warn",
            "meeting",
            "old meeting audio could not be pruned",
            Some(&serde_json::json!({ "error": error })),
        );
    }
}

/// Settle saved tasks that still claim to be capturing.
///
/// A restart can never resume a capture, so a task left in `checking`,
/// `recording` or `finalizing` is interrupted by definition. Without this sweep
/// such a record keeps `is_active()` true forever and permanently blocks the
/// desktop update — even when its audio file no longer exists.
fn settle_interrupted_captures(app: &AppHandle, store: &MeetingStore) {
    let mut changed = false;
    for mut task in store.load_task_records() {
        if !task.state.blocks_recording() {
            continue;
        }
        recover_interrupted_capture(store, &mut task);
        if store.save_task_progress(&task).is_ok() {
            changed = true;
            crate::logging::write_app_log(
                app,
                "info",
                "meeting",
                "interrupted capture settled",
                Some(&serde_json::json!({
                    "recordingId": task.recording_id.as_str(),
                    "state": task.state,
                    "audioPath": task.audio_path.as_deref(),
                })),
            );
        }
    }
    if changed {
        emit_state(app, store);
    }
}

/// Recover the WAV of an interrupted capture, or mark the task failed when the
/// recording is gone.
fn recover_interrupted_capture(store: &MeetingStore, task: &mut MeetingTask) {
    let now = now_rfc3339();
    task.updated_at = now.clone();
    let path = task.audio_path.as_deref().map(PathBuf::from).or_else(|| {
        // Capture may have created the WAV before its path was persisted.
        (task.audio_file_owned && validate_record_key(&task.recording_id).is_ok())
            .then(|| store.audio_path(&task.recording_id))
    });
    let existing = path
        .as_deref()
        .and_then(|path| path.try_exists().ok().filter(|exists| *exists).map(|_| path));
    let Some(path) = existing else {
        task.state = TaskState::CaptureFailed;
        task.audio_capture_issue = None;
        task.ended_at.get_or_insert(now);
        task.error = Some("录音已中断，找不到可恢复的录音文件".to_string());
        return;
    };
    match recover_recording_state(path, task.defer_transcription) {
        Ok((recovered_state, duration_ms, audio_capture_issue)) => {
            task.audio_path = Some(path.to_string_lossy().into_owned());
            task.duration_ms = Some(duration_ms);
            task.ended_at.get_or_insert(now);
            task.audio_bytes = fs::metadata(path).ok().map(|meta| meta.len());
            task.state = recovered_state;
            task.audio_capture_issue = audio_capture_issue;
            // Recovery cannot reconstruct authorization at the interrupted capture's end.
            task.microphone_permission_at_end
                .get_or_insert(PermissionAccess::Unknown);
            task.error = Some("应用在上次录音中退出，已自动恢复录音文件".to_string());
        }
        Err(message) => {
            task.state = TaskState::CaptureFailed;
            task.audio_capture_issue = None;
            task.error = Some(format!("录音文件无法恢复: {message}"));
        }
    }
}

fn normalize_retained_task(task: &mut MeetingTask) -> bool {
    let chat_changed = normalize_chat_handoff_state(task);
    let asset_changed = normalize_transcript_asset_upload_state(task);
    chat_changed || asset_changed
}

fn normalize_transcript_asset_upload_state(task: &mut MeetingTask) -> bool {
    if task.transcript_asset_state != TranscriptAssetState::Uploading {
        return false;
    }
    task.transcript_asset_state = TranscriptAssetState::Pending;
    task.transcript_asset_error = None;
    task.updated_at = now_rfc3339();
    true
}

/// Meeting notes are now produced by handing the local transcript to Snack
/// chat. Normalize retained tasks left in legacy server-submission states.
fn normalize_chat_handoff_state(task: &mut MeetingTask) -> bool {
    if task.transcript.is_none()
        || !matches!(
            task.state,
            TaskState::WaitingForNetwork
                | TaskState::GeneratingNotes
                | TaskState::Ready
                | TaskState::NotesFailed
        )
    {
        return false;
    }
    task.state = TaskState::TranscriptReady;
    task.error = None;
    task.next_retry_at = None;
    task.submission.last_error = None;
    task.updated_at = now_rfc3339();
    true
}

fn reconcile_current_task(app: &AppHandle, store: &MeetingStore) {
    let Some(mut task) = store.load_task() else {
        return;
    };
    match task.state {
        TaskState::Recording | TaskState::Finalizing | TaskState::Checking => {
            let audio_path = task.audio_path.clone().map(PathBuf::from);
            match audio_path {
                Some(path) if path.exists() => {
                    // The app crashed mid-recording: recover the on-disk WAV
                    // (header repair) without bypassing the user's transcription policy.
                    match recover_recording_state(&path, task.defer_transcription) {
                        Ok((recovered_state, duration_ms, audio_capture_issue)) => {
                            let now = now_rfc3339();
                            task.duration_ms = Some(duration_ms);
                            task.ended_at.get_or_insert_with(|| now.clone());
                            task.audio_bytes = fs::metadata(&path).ok().map(|meta| meta.len());
                            task.state = recovered_state;
                            task.audio_capture_issue = audio_capture_issue;
                            // Recovery cannot reconstruct authorization at the interrupted capture's end.
                            task.microphone_permission_at_end.get_or_insert(PermissionAccess::Unknown);
                            task.error =
                                Some("应用在上次录音中退出，已自动恢复录音文件".to_string());
                            task.updated_at = now;
                            let _ = store.save_task(&task);
                            emit_state(app, store);
                            if recovered_state == TaskState::TranscribingLocal {
                                spawn_transcription(app.clone(), store.clone_for_task(), task.recording_id.clone());
                            }
                        }
                        Err(message) => {
                            task.state = TaskState::CaptureFailed;
                            task.error = Some(format!("录音文件无法恢复: {message}"));
                            task.updated_at = now_rfc3339();
                            let _ = store.save_task(&task);
                            emit_state(app, store);
                        }
                    }
                }
                _ => {
                    // Nothing was recorded; drop the empty task.
                    store.delete_task_file();
                    emit_state(app, store);
                }
            }
        }
        TaskState::TranscribingLocal => {
            task.error = Some("应用在转写中退出，已自动恢复转写".to_string());
            task.updated_at = now_rfc3339();
            let _ = store.save_task(&task);
            emit_state(app, store);
            spawn_transcription(
                app.clone(),
                store.clone_for_task(),
                task.recording_id.clone(),
            );
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

#[tauri::command]
pub(crate) async fn meeting_get_snapshot(
    app: AppHandle,
    window: WebviewWindow,
    known_version: Option<u64>,
) -> Result<Option<MeetingSnapshot>, String> {
    require_allowed_window(&window)?;
    let state = app.state::<MeetingManagerState>();
    state.snapshot_worker.query(app.clone(), known_version).await
}

#[tauri::command]
pub(crate) fn meeting_clear_task_records(
    app: AppHandle,
    window: WebviewWindow,
    recording_ids: Option<Vec<String>>,
) -> Result<serde_json::Value, String> {
    require_allowed_window(&window)?;
    let state = app.state::<MeetingManagerState>();
    let ids = recording_ids.ok_or("请更新页面后清空已结束记录")?;
    if ids.len() > 10_000 { return Err("本次清理记录过多，请分批重试".into()); }
    for id in &ids { validate_record_key(id)?; }
    let _guard = state.recording_task_update.lock().expect("recording task update poisoned");
    let current = state.store.load_task().map(|task| task.recording_id);
    let result = state.store.clear_record_history(&ids, shortcut_policy::account_key().as_deref(), &state.recorder)?;
    if current.is_some_and(|id| result.cleared_ids.contains(&id)) && state.store.load_task().is_none() {
        state.reminder.set_recording_active(false);
        overlay::hide_overlay(&app);
    }
    emit_state(&app, &state.store);
    Ok(serde_json::json!({ "result": result, "snapshot": build_snapshot(&state.store) }))
}

#[tauri::command]
pub(crate) fn meeting_bind_record_note(app: AppHandle, window: WebviewWindow, recording_id: String, binding: record_history::NoteBinding) -> Result<(), String> {
    require_allowed_window(&window)?;
    require_record_account(&binding.account_key)?;
    validate_record_key(&recording_id)?;
    validate_record_key(&binding.note_key)?;
    validate_record_site(&binding.site_origin)?;
    app.state::<MeetingManagerState>().store.bind_record_note(&recording_id, binding)
}

#[tauri::command]
pub(crate) fn meeting_read_record_note(app: AppHandle, window: WebviewWindow, recording_id: String, account_key: String, site_origin: String) -> Result<Option<String>, String> {
    require_allowed_window(&window)?;
    validate_record_key(&recording_id)?;
    require_record_account(&account_key)?;
    validate_record_site(&site_origin)?;
    app.state::<MeetingManagerState>().store.read_record_note(&recording_id, &account_key, &site_origin)
}

fn require_record_account(account: &str) -> Result<(), String> {
    if shortcut_policy::account_key().as_deref() != Some(account) { return Err("账号信息未就绪或已切换，请重新打开页面".into()); }
    Ok(())
}

fn validate_record_key(value: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > 120 || !value.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return Err("无效的录音或笔记标识".into());
    }
    Ok(())
}

fn validate_record_site(site: &str) -> Result<(), String> {
    let url = tauri::Url::parse(site).map_err(|_| "无效的站点标识")?;
    if !matches!(url.scheme(), "http" | "https") || url.origin().ascii_serialization() != site { return Err("无效的站点标识".into()); }
    Ok(())
}

#[tauri::command]
pub(crate) fn meeting_prune_recording_audio(app: AppHandle, window: WebviewWindow) -> Result<usize, String> {
    require_allowed_window(&window)?;
    let store = &app.state::<MeetingManagerState>().store;
    let removed = store.prune_recording_audio(10)?;
    if removed > 0 { emit_state(&app, store); }
    Ok(removed)
}

#[tauri::command]
pub(crate) fn meeting_set_record_audio_in_use(app: AppHandle, window: WebviewWindow, recording_id: String, lease_id: String, in_use: bool) -> Result<(), String> {
    require_allowed_window(&window)?;
    validate_record_key(&recording_id)?;
    if lease_id.is_empty() || lease_id.len() > 128 { return Err("无效的音频读取标识".into()); }
    let store = &app.state::<MeetingManagerState>().store;
    let task = store.load_task_record(&recording_id).ok_or("没有找到本地录音")?;
    if let Some(owner) = task.recording_account_key {
        if !shortcut_policy::account_key().is_some_and(|current| record_history::same_account(&owner, &current)) { return Err("这条录音属于其他账号".into()); }
    }
    audio_usage::update(recording_id, lease_id, in_use);
    if !in_use { let _ = store.prune_recording_audio(10); }
    Ok(())
}

#[tauri::command]
pub(crate) async fn meeting_choose_storage_directory(
    window: WebviewWindow,
) -> Result<Option<String>, String> {
    require_allowed_window(&window)?;
    Ok(rfd::AsyncFileDialog::new()
        .set_title("选择 Snack 会议录音保存位置")
        .pick_folder()
        .await
        .map(|folder| folder.path().to_string_lossy().to_string()))
}

#[tauri::command]
pub(crate) async fn meeting_import_audio(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<Option<String>, String> {
    require_allowed_window(&window)?;
    let state = app.state::<MeetingManagerState>();
    let store = state.store.clone_for_task();
    if store.load_resource().state != ResourceState::Ready {
        return Err("请先在录音设置中下载并安装本地模型".to_string());
    }
    let Some(source) = pick_import_audio().await else {
        return Ok(None);
    };
    let task = imported_audio_task(&source)?;
    let recording_id = task.recording_id.clone();
    store.save_task_record(&task)?;
    emit_state(&app, &store);
    spawn_transcription(app, store, recording_id.clone());
    Ok(Some(recording_id))
}

async fn pick_import_audio() -> Option<PathBuf> {
    rfd::AsyncFileDialog::new()
        .set_title("选择需要本地转写的音频")
        .add_filter(
            "音频文件",
            &["wav", "mp3", "m4a", "aac", "flac", "ogg", "opus", "wma"],
        )
        .pick_file()
        .await
        .map(|file| file.path().to_path_buf())
}

fn imported_audio_task(source: &std::path::Path) -> Result<MeetingTask, String> {
    let source = source
        .canonicalize()
        .map_err(|error| format!("无法读取所选音频: {error}"))?;
    let source_bytes = validate_imported_audio(&source)?;
    let recording_id = generate_recording_id();
    let now = now_rfc3339();
    let mut task = MeetingTask::new(recording_id, "zh".to_string());
    task.display_name = imported_display_name(&source);
    task.state = TaskState::TranscribingLocal;
    task.started_at = Some(now.clone());
    task.ended_at = Some(now);
    task.audio_path = Some(source.to_string_lossy().into_owned());
    task.audio_bytes = Some(source_bytes);
    task.audio_file_owned = false;
    Ok(task)
}

fn validate_imported_audio(source: &std::path::Path) -> Result<u64, String> {
    source
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase)
        .filter(|value| state::is_supported_audio_extension(value))
        .ok_or_else(|| "请选择 WAV、MP3、M4A、AAC、FLAC、OGG、OPUS 或 WMA 音频文件".to_string())?;
    let metadata = fs::metadata(source).map_err(|error| format!("无法读取所选音频: {error}"))?;
    if !metadata.is_file() {
        return Err("请选择有效的音频文件".to_string());
    }
    Ok(metadata.len())
}

fn imported_display_name(source: &std::path::Path) -> Option<String> {
    source
        .file_stem()
        .and_then(|name| normalize_transcript_file_name(&name.to_string_lossy()).ok())
}

#[tauri::command]
pub(crate) fn meeting_update_settings(
    app: AppHandle,
    window: WebviewWindow,
    settings: MeetingSettings,
    shortcut_explicit: Option<bool>,
) -> Result<(), String> {
    require_allowed_window(&window)?;
    let state = app.state::<MeetingManagerState>();
    state.store.prepare_settings(&settings)?;
    shortcut_policy::save_user_settings(&app, &state.store, &settings, shortcut_explicit)?;
    state
        .reminder
        .set_enabled(settings.recording_reminder_enabled);
    emit_state(&app, &state.store);
    Ok(())
}

#[tauri::command]
pub(crate) fn meeting_install_model(app: AppHandle, window: WebviewWindow) -> Result<(), String> {
    require_allowed_window(&window)?;
    let (store, manager) = {
        let state = app.state::<MeetingManagerState>();
        (state.store.clone_for_task(), Arc::clone(&state.manager))
    };
    install::start_install(app, store, manager, catalog::ModelKey::DEFAULT)
}

#[tauri::command]
pub(crate) fn meeting_pause_install(app: AppHandle, window: WebviewWindow) -> Result<(), String> {
    require_allowed_window(&window)?;
    let state = app.state::<MeetingManagerState>();
    install::pause_install(&state.store, &state.manager)?;
    emit_state(&app, &state.store);
    Ok(())
}

#[tauri::command]
pub(crate) fn meeting_resume_install(app: AppHandle, window: WebviewWindow) -> Result<(), String> {
    require_allowed_window(&window)?;
    let state = app.state::<MeetingManagerState>();
    install::resume_install(&state.store, &state.manager)?;
    emit_state(&app, &state.store);
    Ok(())
}

#[tauri::command]
pub(crate) fn meeting_cancel_install(app: AppHandle, window: WebviewWindow) -> Result<(), String> {
    require_allowed_window(&window)?;
    let state = app.state::<MeetingManagerState>();
    install::cancel_install(&state.store, &state.manager)?;
    emit_state(&app, &state.store);
    Ok(())
}

#[tauri::command]
pub(crate) fn meeting_uninstall_model(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<serde_json::Value, String> {
    require_allowed_window(&window)?;
    let state = app.state::<MeetingManagerState>();
    let store = &state.store;

    // The model must stay in place while any capture or local transcription is active.
    if store.load_task_records().iter().any(|task| {
        matches!(
            task.state,
            TaskState::Checking
                | TaskState::Recording
                | TaskState::Finalizing
                | TaskState::TranscribingLocal
        )
    }) {
        return Err("录音或转写进行中，无法卸载模型".to_string());
    }

    let resource = store.load_resource();
    if resource.state != ResourceState::Ready && resource.state != ResourceState::UpdateRequired {
        return Err("当前没有已安装的模型".to_string());
    }
    let freed = install::uninstall_model(store, &resource)?;
    emit_state(&app, store);
    Ok(serde_json::json!({ "freedBytes": freed }))
}

#[tauri::command]
pub(crate) async fn meeting_check_permissions(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<PermissionStatus, String> {
    require_allowed_window(&window)?;
    #[cfg(target_os = "macos")]
    let (microphone, system_audio) = {
        let _ = &app;
        permissions::check_mac_permission_statuses()
    };
    #[cfg(not(target_os = "macos"))]
    let (microphone, system_audio) = {
        let started_at = std::time::Instant::now();
        let (microphone, system_audio) =
            tauri::async_runtime::spawn_blocking(check_capture_permissions)
                .await
                .map_err(|_| "检查录音权限失败".to_string())??;
        let elapsed_ms = started_at.elapsed().as_millis() as u64;
        if elapsed_ms >= 500 {
            crate::logging::write_app_log(
                &app,
                "warn",
                "meeting",
                "Slow Windows audio permission probe",
                Some(&serde_json::json!({
                    "durationMs": elapsed_ms,
                    "microphone": microphone,
                })),
            );
        }
        (
            PermissionAccess::from_granted(microphone),
            PermissionAccess::from_granted(system_audio),
        )
    };
    Ok(permission_status(microphone, system_audio))
}

// Legacy direct Tauri command retained for one compatibility cycle so cached/older web
// clients still calling `meeting_audio_input_active` continue to work; new clients use
// bridge method `meeting.audioInputActive` (contract v20).
#[tauri::command]
pub(crate) fn meeting_audio_input_active(window: WebviewWindow) -> Result<bool, String> {
    require_allowed_window(&window)?;
    #[cfg(target_os = "macos")]
    {
        Ok(capture_macos::audio_input_active())
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(false)
    }
}

fn validate_calendar_meeting_key(value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > 200 {
        return Err("无效的日程标识".into());
    }
    Ok(trimmed.to_owned())
}

fn normalize_calendar_meeting_title(value: &str) -> String {
    value.trim().chars().take(200).collect()
}

pub(crate) fn meeting_sync_calendar_reminder_state(
    app: AppHandle,
    window: WebviewWindow,
    calendar_connected: bool,
    active_meeting: Option<reminder::CalendarReminderMeeting>,
) -> Result<(), String> {
    require_allowed_window(&window)?;
    let meeting = match active_meeting {
        Some(item) => Some(reminder::CalendarReminderMeeting {
            meeting_key: validate_calendar_meeting_key(&item.meeting_key)?,
            title: normalize_calendar_meeting_title(&item.title),
        }),
        None => None,
    };
    app.state::<MeetingManagerState>()
        .reminder
        .sync_calendar_state(calendar_connected, meeting);
    Ok(())
}

pub(crate) async fn meeting_show_calendar_reminder(
    app: AppHandle,
    window: WebviewWindow,
    meeting_key: String,
    title: String,
    live: bool,
) -> Result<bool, String> {
    require_allowed_window(&window)?;
    let meeting_key = validate_calendar_meeting_key(&meeting_key)?;
    let title = normalize_calendar_meeting_title(&title);
    let state = app.state::<MeetingManagerState>();
    let recording_active = state.recorder.lock().expect("recorder poisoned").is_some()
        || state
            .store
            .load_task()
            .is_some_and(|task| task.state.blocks_recording());
    if recording_active {
        return Ok(false);
    }
    if !state.reminder.claim_meeting_reminder(&meeting_key) {
        return Ok(false);
    }
    if let Err(error) =
        overlay::show_calendar_recording_reminder(&app, meeting_key.clone(), title, live)
    {
        state.reminder.unclaim_meeting_reminder(&meeting_key);
        return Err(error);
    }
    Ok(true)
}

pub(crate) fn meeting_hide_calendar_reminder(
    app: AppHandle,
    window: WebviewWindow,
    meeting_key: Option<String>,
) -> Result<(), String> {
    require_allowed_window(&window)?;
    let key = match meeting_key {
        Some(value) => Some(validate_calendar_meeting_key(&value)?),
        None => None,
    };
    overlay::hide_calendar_recording_reminder(&app, key.as_deref());
    Ok(())
}

pub(crate) fn meeting_mark_calendar_reminder_handled(
    app: AppHandle,
    window: WebviewWindow,
    meeting_key: String,
) -> Result<(), String> {
    require_allowed_window(&window)?;
    let meeting_key = validate_calendar_meeting_key(&meeting_key)?;
    app.state::<MeetingManagerState>()
        .reminder
        .mark_meeting_reminded(&meeting_key);
    overlay::hide_calendar_recording_reminder(&app, Some(&meeting_key));
    Ok(())
}

pub(crate) fn meeting_reveal_main_window(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<(), String> {
    require_allowed_window(&window)?;
    crate::app_menu::show_main_window(&app);
    Ok(())
}

#[tauri::command]
pub(crate) async fn meeting_request_quick_recording(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<(), String> {
    require_allowed_window(&window)?;
    quick_access::request_quick_recording_and_wait(app).await
}

#[tauri::command]
pub(crate) async fn meeting_request_permissions(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<PermissionStatus, String> {
    require_allowed_window(&window)?;
    let (microphone, system_audio) = request_capture_permissions(&app).await?;
    Ok(permission_status(microphone, system_audio))
}

#[tauri::command]
pub(crate) fn meeting_open_permission_settings(
    app: AppHandle,
    _window: WebviewWindow,
    permission: String,
) -> Result<(), String> {
    open_permission_settings(&app, &permission)
}

#[tauri::command]
pub(crate) async fn meeting_start_recording(
    app: AppHandle,
    window: WebviewWindow,
    language: Option<String>,
    consented: bool,
    show_overlay: Option<bool>,
    defer_transcription: Option<bool>,
) -> Result<(), String> {
    require_allowed_window(&window)?;
    let inline = app.state::<MeetingManagerState>().inline_recording_mode.load(Ordering::SeqCst);
    start_recording(app, language, consented, recording_overlay_presentation(inline, show_overlay), defer_transcription.unwrap_or(false))
}

/// Inline presentation wins over legacy callers requesting a floating overlay.
fn recording_overlay_presentation(inline: bool, requested: Option<bool>) -> bool {
    !inline && requested.unwrap_or(true)
}

/// The authenticated Web shell owns tenant presentation; this flag is not an authorization grant.
#[tauri::command]
pub(crate) fn meeting_set_inline_recording(app: AppHandle, window: WebviewWindow, enabled: bool) -> Result<(), String> {
    require_allowed_window(&window)?;
    app.state::<MeetingManagerState>().inline_recording_mode.store(enabled, Ordering::SeqCst);
    Ok(())
}

pub(crate) async fn start_quick_recording(app: AppHandle) -> Result<(), String> {
    if app.state::<MeetingManagerState>().inline_recording_mode.load(Ordering::SeqCst) {
        crate::app_menu::show_main_window(&app);
        return app.emit("meeting-note-entry", ()).map_err(|error| error.to_string());
    }
    let (current_microphone, current_system_audio) = current_permission_statuses()?;
    if can_attempt_recording_without_permission_request(current_microphone, current_system_audio) {
        return start_recording(app, Some("zh".to_string()), true, true, false);
    }

    let (microphone, system_audio) = request_capture_permissions(&app).await?;
    ensure_quick_recording_permissions(&app, microphone, system_audio)?;
    start_recording(app, Some("zh".to_string()), true, true, false)
}

fn current_permission_statuses() -> Result<(PermissionAccess, PermissionAccess), String> {
    #[cfg(target_os = "macos")]
    {
        Ok(permissions::check_mac_permission_statuses())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let (microphone, system_audio) = check_capture_permissions()?;
        Ok((
            PermissionAccess::from_granted(microphone),
            PermissionAccess::from_granted(system_audio),
        ))
    }
}

fn can_attempt_recording_without_permission_request(
    microphone: PermissionAccess,
    system_audio: PermissionAccess,
) -> bool {
    microphone == PermissionAccess::Granted && system_audio == PermissionAccess::Granted
}

async fn request_capture_permissions(
    _app: &AppHandle,
) -> Result<(PermissionAccess, PermissionAccess), String> {
    #[cfg(target_os = "macos")]
    {
        request_mac_permissions(_app).await
    }
    #[cfg(not(target_os = "macos"))]
    {
        let (microphone, system_audio) =
            check_capture_permissions().map_err(|error| error.to_string())?;
        Ok((
            PermissionAccess::from_granted(microphone),
            PermissionAccess::from_granted(system_audio),
        ))
    }
}

fn ensure_quick_recording_permissions(
    _app: &AppHandle,
    microphone: PermissionAccess,
    system_audio: PermissionAccess,
) -> Result<(), String> {
    if microphone != PermissionAccess::Granted {
        return Err("请在系统设置中允许 Snack 使用麦克风".to_string());
    }
    if !cfg!(target_os = "macos") && system_audio != PermissionAccess::Granted {
        return Err("请在系统设置中允许 Snack 录制屏幕与系统音频".to_string());
    }
    Ok(())
}

fn start_recording(
    app: AppHandle,
    language: Option<String>,
    consented: bool,
    show_overlay: bool,
    defer_transcription: bool,
) -> Result<(), String> {
    if !consented {
        return Err("请先确认已获得参会者同意".to_string());
    }
    let state = app.state::<MeetingManagerState>();
    let _guard = state.recording_task_update.lock().expect("recording task update poisoned");
    let store = &state.store;

    // 1. Manual-transcription recordings need only capture permissions and disk space.
    let resource = store.load_resource();
    validate_recording_resource(resource.state, defer_transcription)?;

    // 2. Clicking record again while a recording is active restores a minimized overlay.
    if let Some(task) = store.load_task() {
        if task.state == TaskState::Recording
            && state.recorder.lock().expect("recorder poisoned").is_some()
        {
            if state.recording_overlay_enabled.load(Ordering::SeqCst) {
                overlay::restore_overlay(&app)?;
            }
            return Ok(());
        }
        if task.state.blocks_recording() {
            return Err("存在未完成的会议任务".to_string());
        }
    }

    // 3. No active recorder.
    if state.recorder.lock().expect("recorder poisoned").is_some() {
        return Err("已有录音在进行中".to_string());
    }

    // 4. Permissions.
    let (mic, sys) = check_capture_permissions().map_err(|error| error.to_string())?;
    if !mic && !cfg!(target_os = "macos") {
        return Err("麦克风权限未授权，请在系统设置中允许后重试".to_string());
    }
    if !sys && !cfg!(target_os = "macos") {
        return Err("系统音频权限未授权，请在系统设置中允许后重试".to_string());
    }

    // 5. Disk space.
    match install::free_disk_bytes(store) {
        Ok(free) if free < MIN_RECORDING_DISK_BYTES => {
            return Err("磁盘空间不足，无法开始录音".to_string());
        }
        Err(message) => return Err(format!("无法检查磁盘空间: {message}")),
        _ => {}
    }

    let language = language.unwrap_or_else(|| "zh".to_string());
    let recording_id = generate_recording_id();
    let mut task = MeetingTask::new(recording_id.clone(), language);
    task.state = TaskState::Checking;
    task.started_at = Some(now_rfc3339());
    task.defer_transcription = defer_transcription;
    task.auto_generate_notes_enabled = Some(!defer_transcription && store.load_settings().auto_generate_notes_enabled);
    store.save_task(&task)?;
    emit_state(&app, store);

    let audio_path = store.audio_path(&recording_id);
    let started_millis = unix_millis();
    let recording_account = shortcut_policy::account_key();
    state.reminder.set_recording_active(true);
    match capture::start_recording(audio_path.clone(), started_millis) {
        Ok(recorder) => {
            *state.recorder.lock().expect("recorder poisoned") = Some(recorder);
            if let Err(error) = shortcut_policy::mark_started(store, recording_account.as_deref()) {
                crate::logging::write_app_log(
                    &app,
                    "warn",
                    "meeting",
                    "recording usage persistence failed",
                    Some(&serde_json::json!({ "error": error })),
                );
            }
            let mut task = store.load_task().ok_or("任务丢失")?;
            task.state = TaskState::Recording;
            task.recording_account_key = recording_account;
            task.audio_path = Some(audio_path.to_string_lossy().to_string());
            store.save_task(&task)?;
            state.recording_overlay_enabled.store(show_overlay, Ordering::SeqCst);
            emit_state(&app, store);
            if show_overlay {
                let status = current_live_capture_status(&state)?;
                overlay::show_overlay(&app, build_overlay_state(&state, &task, status))?;
                spawn_overlay_updater(app.clone(), recording_id);
            } else {
                overlay::hide_overlay(&app);
            }
            Ok(())
        }
        Err(error) => {
            state.reminder.set_recording_active(false);
            let mut task = store.load_task().ok_or("任务丢失")?;
            task.state = if error.kind == capture::CaptureErrorKind::PermissionDenied {
                TaskState::PermissionDenied
            } else {
                TaskState::CaptureFailed
            };
            task.error = Some(error.message.clone());
            store.save_task(&task)?;
            emit_state(&app, store);
            Err(error.message)
        }
    }
}

fn current_live_capture_status(state: &MeetingManagerState) -> Result<LiveCaptureStatus, String> {
    state
        .recorder
        .lock()
        .expect("recorder poisoned")
        .as_ref()
        .map(|recorder| LiveCaptureStatus::from_shared(&recorder.shared))
        .ok_or_else(|| "录音状态异常".to_string())
}

fn build_overlay_state(
    state: &MeetingManagerState,
    task: &MeetingTask,
    status: LiveCaptureStatus,
) -> overlay::OverlayState {
    overlay::OverlayState::recording(overlay::RecordingOverlayState {
        audio_level_db: status.audio_level_db,
        recording_id: task.recording_id.clone(),
        elapsed_ms: status.elapsed_ms,
        mic_active: status.mic_active,
        system_audio_active: status.system_audio_active,
        paused: status.paused,
        display_name: state.store.transcript_display_stem(task),
        auto_generate_notes_enabled: task.auto_generate_notes_enabled.unwrap_or(false),
        notes_project_id: task.notes_project_id.clone(),
        notes_project_name: task.notes_project_name.clone(),
        transcript_project_id: task.transcript_project_id.clone(),
        transcript_project_name: task.transcript_project_name.clone(),
        projects: state
            .recording_projects
            .lock()
            .expect("recording projects poisoned")
            .clone(),
    })
}

#[tauri::command]
pub(crate) fn meeting_set_recording_paused(
    app: AppHandle,
    window: WebviewWindow,
    paused: bool,
) -> Result<(), String> {
    if !overlay::is_overlay_window(&window) {
        require_allowed_window(&window)?;
    }
    let state = app.state::<MeetingManagerState>();
    let guard = state.recorder.lock().expect("recorder poisoned");
    let recorder = guard.as_ref().ok_or("当前没有进行中的录音")?;
    if paused {
        recorder.pause();
    } else {
        recorder.resume();
    }
    Ok(())
}

#[tauri::command]
pub(crate) fn meeting_set_recording_file_name(
    app: AppHandle,
    window: WebviewWindow,
    display_name: String,
) -> Result<(), String> {
    meeting_set_transcript_file_title(app, window, display_name)
}

#[tauri::command]
pub(crate) fn meeting_set_transcript_file_title(
    app: AppHandle,
    window: WebviewWindow,
    display_name: String,
) -> Result<(), String> {
    require_recording_overlay(&window)?;
    update_current_recording_task(&app, |task| {
        task.display_name = normalize_recording_display_name(&display_name)?;
        Ok(())
    })
}

#[tauri::command]
pub(crate) fn meeting_set_recording_auto_notes(
    app: AppHandle,
    window: WebviewWindow,
    enabled: bool,
) -> Result<(), String> {
    require_recording_overlay(&window)?;
    update_current_recording_task(&app, |task| {
        task.auto_generate_notes_enabled = Some(enabled);
        Ok(())
    })
}

#[tauri::command]
pub(crate) fn meeting_request_recording_project(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<(), String> {
    require_recording_overlay(&window)?;
    let recording_id = current_recording_task(&app)?.recording_id;
    app.emit(
        "meeting-recording-project-requested",
        serde_json::json!({ "recordingId": recording_id }),
    )
    .map_err(|error| error.to_string())
}

#[tauri::command]
pub(crate) fn meeting_set_recording_projects(
    app: AppHandle,
    window: WebviewWindow,
    projects: Vec<overlay::RecordingProjectOption>,
) -> Result<(), String> {
    require_allowed_window(&window)?;
    let state = app.state::<MeetingManagerState>();
    let projects = normalize_recording_projects(projects)?;
    *state
        .recording_projects
        .lock()
        .expect("recording projects poisoned") = projects;
    clear_missing_recording_project(&app)?;
    refresh_recording_overlay(&app);
    Ok(())
}

#[tauri::command]
pub(crate) fn meeting_set_recording_project(
    app: AppHandle,
    window: WebviewWindow,
    recording_id: String,
    project_id: Option<String>,
    project_name: Option<String>,
) -> Result<(), String> {
    if !overlay::is_overlay_window(&window) {
        require_allowed_window(&window)?;
    }
    update_current_recording_task(&app, |task| {
        if task.recording_id != recording_id {
            return Err("录音任务已发生变化，请重新选择".to_string());
        }
        let project_id = project_id
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        if project_id
            .as_deref()
            .is_some_and(|value| !value.chars().all(|character| character.is_ascii_digit()))
        {
            return Err("项目 ID 无效".to_string());
        }
        task.notes_project_name = project_id.as_ref().and_then(|_| {
            project_name
                .map(|value| value.trim().chars().take(100).collect::<String>())
                .filter(|value| !value.is_empty())
        });
        task.notes_project_id = project_id;
        Ok(())
    })
}

#[tauri::command]
pub(crate) fn meeting_set_transcript_project(
    app: AppHandle,
    window: WebviewWindow,
    recording_id: String,
    project_id: Option<String>,
    project_name: Option<String>,
) -> Result<(), String> {
    require_main_or_recording_overlay(&window)?;
    let project = normalize_transcript_project(project_id, project_name)?;
    update_task_record(&app, &recording_id, move |task| {
        apply_transcript_project(task, project)
    })
}

#[tauri::command]
pub(crate) fn meeting_claim_transcript_asset_upload(
    app: AppHandle,
    window: WebviewWindow,
    recording_id: String,
    project_id: String,
) -> Result<bool, String> {
    require_allowed_window(&window)?;
    let project_id = normalize_numeric_id(&project_id, "项目 ID")?;
    let mut claimed = false;
    update_task_record(&app, &recording_id, |task| {
        claimed = claim_transcript_asset_upload(task, &project_id)?;
        Ok(())
    })?;
    Ok(claimed)
}

#[tauri::command]
pub(crate) fn meeting_mark_transcript_asset_file_uploaded(
    app: AppHandle,
    window: WebviewWindow,
    recording_id: String,
    project_id: String,
    file_id: String,
) -> Result<(), String> {
    require_allowed_window(&window)?;
    let project_id = normalize_numeric_id(&project_id, "项目 ID")?;
    let file_id = normalize_numeric_id(&file_id, "文件 ID")?;
    update_task_record(&app, &recording_id, move |task| {
        require_active_asset_upload(task, &project_id)?;
        task.transcript_asset_file_id = Some(file_id);
        Ok(())
    })
}

#[tauri::command]
pub(crate) fn meeting_complete_transcript_asset_upload(
    app: AppHandle,
    window: WebviewWindow,
    recording_id: String,
    project_id: String,
    file_id: String,
    asset_id: String,
) -> Result<(), String> {
    require_allowed_window(&window)?;
    let identifiers = normalize_asset_identifiers(project_id, file_id, asset_id)?;
    update_task_record(&app, &recording_id, move |task| {
        complete_transcript_asset_upload(task, identifiers)
    })
}

#[tauri::command]
pub(crate) fn meeting_fail_transcript_asset_upload(
    app: AppHandle,
    window: WebviewWindow,
    recording_id: String,
    project_id: String,
    error: String,
) -> Result<(), String> {
    require_allowed_window(&window)?;
    let project_id = normalize_numeric_id(&project_id, "项目 ID")?;
    update_task_record(&app, &recording_id, move |task| {
        require_active_asset_upload(task, &project_id)?;
        task.transcript_asset_state = TranscriptAssetState::Failed;
        task.transcript_asset_error = normalize_asset_error(&error);
        Ok(())
    })
}

fn require_main_or_recording_overlay(window: &WebviewWindow) -> Result<(), String> {
    if overlay::is_overlay_window(window) {
        return Ok(());
    }
    require_allowed_window(window)
}

fn normalize_transcript_project(
    project_id: Option<String>,
    project_name: Option<String>,
) -> Result<Option<(String, String)>, String> {
    let Some(project_id) = project_id.filter(|value| !value.trim().is_empty()) else {
        return Ok(None);
    };
    let project_id = normalize_numeric_id(&project_id, "项目 ID")?;
    let project_name: String = project_name
        .unwrap_or_default()
        .trim()
        .chars()
        .take(100)
        .collect();
    if project_name.is_empty() {
        return Err("项目名称不能为空".to_string());
    }
    Ok(Some((project_id, project_name)))
}

fn apply_transcript_project(
    task: &mut MeetingTask,
    project: Option<(String, String)>,
) -> Result<(), String> {
    if task.transcript_asset_state == TranscriptAssetState::Saved {
        return Err("转写文件已经保存到项目".to_string());
    }
    let (project_id, project_name) = project.unzip();
    task.transcript_project_id = project_id;
    task.transcript_project_name = project_name;
    task.transcript_asset_state = if task.transcript_project_id.is_some() {
        TranscriptAssetState::Pending
    } else {
        TranscriptAssetState::NotSelected
    };
    task.transcript_asset_file_id = None;
    task.transcript_asset_id = None;
    task.transcript_asset_error = None;
    Ok(())
}

fn claim_transcript_asset_upload(task: &mut MeetingTask, project_id: &str) -> Result<bool, String> {
    require_asset_project(task, project_id)?;
    if task.transcript.is_none() || task.transcript_asset_state == TranscriptAssetState::Saved {
        return Ok(false);
    }
    if task.transcript_asset_state == TranscriptAssetState::NotSelected {
        return Ok(false);
    }
    task.transcript_asset_state = TranscriptAssetState::Uploading;
    task.transcript_asset_error = None;
    Ok(true)
}

fn require_active_asset_upload(task: &MeetingTask, project_id: &str) -> Result<(), String> {
    require_asset_project(task, project_id)?;
    if task.transcript_asset_state != TranscriptAssetState::Uploading {
        return Err("转写资产上传状态已发生变化".to_string());
    }
    Ok(())
}

fn require_asset_project(task: &MeetingTask, project_id: &str) -> Result<(), String> {
    if task.transcript_project_id.as_deref() == Some(project_id) {
        return Ok(());
    }
    Err("转写保存项目已发生变化".to_string())
}

fn normalize_numeric_id(value: &str, label: &str) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() || !value.chars().all(|character| character.is_ascii_digit()) {
        return Err(format!("{label} 无效"));
    }
    Ok(value.to_string())
}

type AssetIdentifiers = (String, String, String);

fn normalize_asset_identifiers(
    project_id: String,
    file_id: String,
    asset_id: String,
) -> Result<AssetIdentifiers, String> {
    Ok((
        normalize_numeric_id(&project_id, "项目 ID")?,
        normalize_numeric_id(&file_id, "文件 ID")?,
        normalize_numeric_id(&asset_id, "资产 ID")?,
    ))
}

fn complete_transcript_asset_upload(
    task: &mut MeetingTask,
    identifiers: AssetIdentifiers,
) -> Result<(), String> {
    let (project_id, file_id, asset_id) = identifiers;
    require_active_asset_upload(task, &project_id)?;
    task.transcript_asset_state = TranscriptAssetState::Saved;
    task.transcript_asset_file_id = Some(file_id);
    task.transcript_asset_id = Some(asset_id);
    task.transcript_asset_error = None;
    Ok(())
}

fn normalize_asset_error(error: &str) -> Option<String> {
    let error = error.trim().chars().take(240).collect::<String>();
    (!error.is_empty()).then_some(error)
}

fn update_task_record(
    app: &AppHandle,
    recording_id: &str,
    update: impl FnOnce(&mut MeetingTask) -> Result<(), String>,
) -> Result<(), String> {
    let state = app.state::<MeetingManagerState>();
    let _guard = state
        .recording_task_update
        .lock()
        .expect("recording task update poisoned");
    let transcript_guard = state::lock_transcript_file_changes();
    let mut task = state
        .store
        .load_task_record(recording_id)
        .ok_or("没有找到本地转写记录")?;
    update(&mut task)?;
    task.updated_at = now_rfc3339();
    state.store.save_task_progress(&task)?;
    drop(transcript_guard);
    emit_state(app, &state.store);
    refresh_recording_overlay(app);
    Ok(())
}

fn require_recording_overlay(window: &WebviewWindow) -> Result<(), String> {
    if overlay::is_overlay_window(window) {
        Ok(())
    } else {
        Err("只有录音浮窗可以执行此操作".to_string())
    }
}

fn normalize_recording_display_name(value: &str) -> Result<Option<String>, String> {
    if value.trim().is_empty() {
        return Ok(None);
    }
    normalize_transcript_file_name(value).map(Some)
}

fn normalize_recording_projects(
    projects: Vec<overlay::RecordingProjectOption>,
) -> Result<Vec<overlay::RecordingProjectOption>, String> {
    let mut normalized = Vec::with_capacity(projects.len());
    for project in projects {
        let project = normalize_recording_project(project)?;
        if normalized
            .iter()
            .any(|item: &overlay::RecordingProjectOption| item.project_id == project.project_id)
        {
            continue;
        }
        normalized.push(project);
    }
    Ok(normalized)
}

fn normalize_recording_project(
    project: overlay::RecordingProjectOption,
) -> Result<overlay::RecordingProjectOption, String> {
    let project_id = project.project_id.trim().to_string();
    let project_name = project
        .project_name
        .trim()
        .chars()
        .take(100)
        .collect::<String>();
    if project_id.is_empty() || !project_id.chars().all(|value| value.is_ascii_digit()) {
        return Err("项目 ID 无效".to_string());
    }
    if project_name.is_empty() {
        return Err("项目名称不能为空".to_string());
    }
    Ok(overlay::RecordingProjectOption {
        project_id,
        project_name,
    })
}

fn clear_missing_recording_project(app: &AppHandle) -> Result<(), String> {
    let state = app.state::<MeetingManagerState>();
    let Some(task) = state.store.load_task() else {
        return Ok(());
    };
    if task.state != TaskState::Recording {
        return Ok(());
    }
    let projects = state
        .recording_projects
        .lock()
        .expect("recording projects poisoned");
    let project_is_missing = |project_id: Option<&str>| {
        project_id.is_some_and(|project_id| {
            !projects
                .iter()
                .any(|project| project.project_id == project_id)
        })
    };
    let notes_project_missing = project_is_missing(task.notes_project_id.as_deref());
    let transcript_project_missing = project_is_missing(task.transcript_project_id.as_deref());
    drop(projects);
    if !notes_project_missing && !transcript_project_missing {
        return Ok(());
    }
    update_current_recording_task(app, |task| {
        if notes_project_missing {
            task.notes_project_id = None;
            task.notes_project_name = None;
        }
        if transcript_project_missing {
            apply_transcript_project(task, None)?;
        }
        Ok(())
    })
}

fn refresh_recording_overlay(app: &AppHandle) {
    if !app.state::<MeetingManagerState>().recording_overlay_enabled.load(Ordering::SeqCst) {
        return;
    }
    let Some(window) = app.get_webview_window(overlay::OVERLAY_LABEL) else {
        return;
    };
    let state = app.state::<MeetingManagerState>();
    let Some(task) = state.store.load_task() else {
        return;
    };
    let Ok(status) = current_live_capture_status(&state) else {
        return;
    };
    overlay::update_overlay(&window, build_overlay_state(&state, &task, status));
}

fn current_recording_task(app: &AppHandle) -> Result<MeetingTask, String> {
    app.state::<MeetingManagerState>()
        .store
        .load_task()
        .filter(|task| task.state == TaskState::Recording)
        .ok_or_else(|| "当前没有进行中的录音".to_string())
}

fn update_current_recording_task(
    app: &AppHandle,
    update: impl FnOnce(&mut MeetingTask) -> Result<(), String>,
) -> Result<(), String> {
    let state = app.state::<MeetingManagerState>();
    let _update_guard = state
        .recording_task_update
        .lock()
        .expect("recording task update poisoned");
    let mut task = current_recording_task(app)?;
    update(&mut task)?;
    task.updated_at = now_rfc3339();
    state.store.save_task(&task)?;
    emit_state(app, &state.store);
    Ok(())
}

#[tauri::command]
pub(crate) fn meeting_stop_recording(app: AppHandle, window: WebviewWindow) -> Result<(), String> {
    let _span = crate::ui_watchdog::enter_span(Some(&app), "meeting.stop_recording");
    // The overlay is a local window; the main webview must pass origin checks.
    if !overlay::is_overlay_window(&window) {
        require_allowed_window(&window)?;
    }
    stop_recording(app, window.label())
}

pub(crate) fn stop_recording_from_overlay(app: AppHandle) -> Result<(), String> {
    stop_recording(app, overlay::OVERLAY_LABEL)
}

fn stop_recording(app: AppHandle, source: &str) -> Result<(), String> {
    let state = app.state::<MeetingManagerState>();
    let _guard = state.recording_task_update.lock().expect("recording task update poisoned");
    let store = state.store.clone_for_task();
    let recorder = state.recorder.lock().expect("recorder poisoned").take();
    let Some(recorder) = recorder else {
        if stop_was_already_requested(&store) {
            return Ok(());
        }
        return Err("当前没有进行中的录音".to_string());
    };
    crate::logging::write_app_log(
        &app,
        "info",
        "meeting-finalize",
        "stop recording command received",
        Some(&serde_json::json!({ "window": source })),
    );

    let mut task = store.load_task().ok_or("任务丢失")?;
    if task.state != TaskState::Recording {
        *state.recorder.lock().expect("recorder poisoned") = Some(recorder);
        return Err("录音状态异常".to_string());
    }
    task.state = TaskState::Finalizing;
    store.save_task(&task)?;
    state.reminder.set_recording_active(false);
    emit_state(&app, &store);
    overlay::hide_overlay(&app);

    crate::logging::write_app_log(
        &app,
        "info",
        "meeting-finalize",
        "recording moved to background finalization",
        Some(&serde_json::json!({ "recordingId": task.recording_id })),
    );

    drop(_guard);
    tauri::async_runtime::spawn_blocking(move || finalize_recording(app, store, recorder));
    Ok(())
}

fn stop_was_already_requested(store: &MeetingStore) -> bool {
    store.load_task().is_some_and(|task| {
        matches!(
            task.state,
            TaskState::Finalizing | TaskState::TranscribingLocal | TaskState::TranscriptReady
        )
    })
}

fn finalize_recording(app: AppHandle, store: MeetingStore, recorder: Recorder) {
    // Stop capture, drain, finalize and validate the WAV.
    if let Err(message) = recorder.stop() {
        fail_finalize(&app, &store, message);
        return;
    }

    let Some(mut task) = store.load_task() else {
        return;
    };
    let Some(audio_path) = task.audio_path.clone().map(PathBuf::from) else {
        fail_finalize(&app, &store, "音频路径丢失".to_string());
        return;
    };
    let (samples, duration_ms) = match audio::read_wav_i16(&audio_path) {
        Ok(decoded) => decoded,
        Err(message) => {
            fail_finalize(&app, &store, format!("录音文件校验失败: {message}"));
            return;
        }
    };

    let has_audio = audio::has_audio_signal_i16(&samples);
    task.state = finalized_recording_state(task.defer_transcription, has_audio);
    task.audio_capture_issue = (!has_audio).then_some(state::AudioCaptureIssue::NoAudio);
    task.microphone_permission_at_end = Some(permissions::microphone_permission_at_recording_end());
    drop(samples);
    task.duration_ms = Some(duration_ms);
    task.ended_at = Some(now_rfc3339());
    task.audio_bytes = fs::metadata(&audio_path).ok().map(|meta| meta.len());
    task.error = None;
    if let Err(message) = store.save_task_record(&task) {
        fail_finalize(&app, &store, message);
        return;
    }
    store.delete_task_file();
    if let Err(message) = store.prune_recording_audio(10) {
        crate::logging::write_app_log(
            &app,
            "warn",
            "meeting-finalize",
            "old meeting audio could not be pruned",
            Some(&serde_json::json!({ "error": message })),
        );
    }
    emit_state(&app, &store);
    crate::logging::write_app_log(
        &app,
        "info",
        "meeting-finalize",
        "recording finalized",
        Some(&serde_json::json!({ "recordingId": task.recording_id })),
    );
    if !task.defer_transcription {
        spawn_transcription(app, store, task.recording_id);
    }
}

fn validate_recording_resource(resource: ResourceState, deferred: bool) -> Result<(), String> {
    if !deferred && resource != ResourceState::Ready {
        return Err("本地模型未就绪，无法开始录音".to_string());
    }
    Ok(())
}

fn finalized_recording_state(deferred: bool, has_audio: bool) -> TaskState {
    if !deferred {
        TaskState::TranscribingLocal
    } else if has_audio {
        TaskState::AwaitingTranscription
    } else {
        TaskState::NoAudioDetected
    }
}

fn recover_recording_state(
    path: &std::path::Path,
    deferred: bool,
) -> Result<(TaskState, u64, Option<state::AudioCaptureIssue>), String> {
    audio::repair_wav_header(path)?;
    let (samples, duration_ms) = audio::read_wav_i16(path)?;
    let has_audio = audio::has_audio_signal_i16(&samples);
    Ok((
        finalized_recording_state(deferred, has_audio),
        duration_ms,
        (!has_audio).then_some(state::AudioCaptureIssue::NoAudio),
    ))
}

fn fail_finalize(app: &AppHandle, store: &MeetingStore, message: String) {
    let Some(mut task) = store.load_task() else {
        crate::logging::write_app_log(app, "error", "meeting-finalize", &message, None);
        return;
    };
    let recording_id = task.recording_id.clone();
    crate::logging::write_app_log(
        app,
        "error",
        "meeting-finalize",
        "recording finalization failed",
        Some(&serde_json::json!({
            "recordingId": recording_id,
            "audioFileExists": task.audio_path.as_deref().is_some_and(|path| PathBuf::from(path).is_file()),
            "reason": message,
        })),
    );
    task.state = TaskState::FinalizeFailed;
    task.error = Some(message);
    let _ = store.save_task(&task);
    emit_state(app, store);
    notifications::notify_recording_save_failed(app, &recording_id);
}

#[tauri::command]
pub(crate) fn meeting_get_recording_status(
    app: AppHandle,
    window: WebviewWindow,
    recording_id: Option<String>,
) -> Result<Option<LiveCaptureStatus>, String> {
    let _span = crate::ui_watchdog::enter_span(Some(&app), "meeting.get_recording_status");
    if !overlay::is_overlay_window(&window) {
        require_allowed_window(&window)?;
    }
    let state = app.state::<MeetingManagerState>();
    if recording_id.as_ref().is_some_and(|expected| {
        !state.store.load_task().is_some_and(|task| task.recording_id == *expected)
    }) {
        return Ok(None);
    }
    let guard = state.recorder.lock().expect("recorder poisoned");
    Ok(guard
        .as_ref()
        .map(|recorder| LiveCaptureStatus::from_shared(&recorder.shared)))
}

#[tauri::command]
pub(crate) fn meeting_get_recording_overlay_state(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<overlay::OverlayState, String> {
    require_recording_overlay(&window)?;
    let state = app.state::<MeetingManagerState>();
    let task = current_recording_task(&app)?;
    let status = current_live_capture_status(&state)?;
    Ok(build_overlay_state(&state, &task, status))
}

/// Retry the local pipeline after a finalize/transcription failure.
/// The raw audio is retained on failure, so no re-recording is needed.
#[tauri::command]
pub(crate) fn meeting_retry_pipeline(app: AppHandle, window: WebviewWindow) -> Result<(), String> {
    require_allowed_window(&window)?;
    let state = app.state::<MeetingManagerState>();
    let store = state.store.clone_for_task();
    let mut task = store
        .load_task()
        .ok_or_else(|| "没有会议任务".to_string())?;
    match task.state {
        TaskState::FinalizeFailed => {
            let audio_path = task
                .audio_path
                .clone()
                .map(PathBuf::from)
                .ok_or_else(|| "音频文件丢失".to_string())?;
            if !audio_path.exists() {
                return Err("音频文件不存在".to_string());
            }
            let (_, duration_ms) = audio::read_wav_i16(&audio_path)
                .map_err(|message| format!("录音文件无法恢复: {message}"))?;
            task.state = TaskState::TranscribingLocal;
            task.duration_ms = Some(duration_ms);
            task.error = None;
            store.save_task(&task)?;
            emit_state(&app, &store);
            spawn_transcription(app, store, task.recording_id);
            Ok(())
        }
        TaskState::TranscriptionFailed => {
            task.state = TaskState::TranscribingLocal;
            task.error = None;
            store.save_task(&task)?;
            emit_state(&app, &store);
            spawn_transcription(app, store, task.recording_id);
            Ok(())
        }
        _ => Err("当前状态不允许重试".to_string()),
    }
}

#[tauri::command]
pub(crate) fn meeting_retry_submit(app: AppHandle, window: WebviewWindow) -> Result<(), String> {
    require_allowed_window(&window)?;
    let state = app.state::<MeetingManagerState>();
    let store = state.store.clone_for_task();
    let task = store
        .load_task()
        .ok_or_else(|| "没有会议任务".to_string())?;
    generate_notes(app, store, task.recording_id)
}

#[tauri::command]
pub(crate) fn meeting_generate_notes(
    app: AppHandle,
    window: WebviewWindow,
    recording_id: String,
) -> Result<(), String> {
    require_allowed_window(&window)?;
    let state = app.state::<MeetingManagerState>();
    generate_notes(app.clone(), state.store.clone_for_task(), recording_id)
}

#[tauri::command]
pub(crate) fn meeting_open_notes_in_chat(
    app: AppHandle,
    window: WebviewWindow,
    recording_id: String,
) -> Result<(), String> {
    require_allowed_window(&window)?;
    open_notes_in_chat(&app, &recording_id, false)
}

#[tauri::command]
pub(crate) fn meeting_notify_notes_completed(
    app: AppHandle,
    window: WebviewWindow,
    session_id: String,
) -> Result<(), String> {
    require_allowed_window(&window)?;
    if !is_valid_session_id(&session_id) {
        return Err("无效的会话 ID".to_string());
    }
    notifications::notify_completed_session(&app, &session_id);
    Ok(())
}

#[tauri::command]
pub(crate) fn meeting_set_note_notification_handler(window: WebviewWindow, enabled: bool, handler_id: String) -> Result<(), String> {
    require_allowed_window(&window)?;
    if handler_id.is_empty() || handler_id.len() > 200 { return Err("invalid notification handler".into()); }
    note_notifications::set_handler_ready(enabled, handler_id);
    Ok(())
}

pub(crate) fn reset_note_notification_handler() {
    note_notifications::reset_handler();
}

#[tauri::command]
pub(crate) fn meeting_notify_note_result(app: AppHandle, window: WebviewWindow, target: note_notifications::NoteNotificationTarget) -> Result<(), String> {
    require_allowed_window(&window)?;
    note_notifications::show(app, target)
}

#[tauri::command]
pub(crate) fn meeting_set_notes_activity(
    app: AppHandle,
    window: WebviewWindow,
    active: bool,
) -> Result<(), String> {
    let _span = crate::ui_watchdog::enter_span(Some(&app), "meeting.set_notes_activity");
    require_allowed_window(&window)?;
    app.state::<MeetingManagerState>()
        .background_notes_active
        .store(active, Ordering::Relaxed);
    sync_meeting_blocker(&app);
    if !active {
        crate::bridge::notify_update_queue(&app);
    }
    Ok(())
}

fn is_valid_session_id(session_id: &str) -> bool {
    !session_id.is_empty()
        && session_id.len() <= 20
        && session_id.bytes().all(|byte| byte.is_ascii_digit())
}

fn handoff_completed_transcript(app: &AppHandle, recording_id: &str) {
    notifications::notify_transcript_ready(app, recording_id);
    let manager = app.state::<MeetingManagerState>();
    let settings = manager.store.load_settings();
    let task = manager.store.load_task_record(recording_id);
    let enabled = task
        .as_ref()
        .and_then(|task| task.auto_generate_notes_enabled)
        .unwrap_or_else(|| should_automatically_generate_notes(&settings));
    if !enabled {
        log_automatic_notes_skipped(app, recording_id);
        return;
    }
    match open_notes_in_chat(app, recording_id, true) {
        Ok(()) => crate::logging::write_app_log(
            app,
            "info",
            "meeting-notes-handoff",
            "transcript queued for background notes generation",
            Some(&serde_json::json!({ "recordingId": recording_id })),
        ),
        Err(error) => {
            crate::logging::write_app_log(
                app,
                "warn",
                "meeting-notes-handoff",
                "automatic notes handoff failed; transcript remains available in meeting tasks",
                Some(&serde_json::json!({ "recordingId": recording_id, "reason": error })),
            );
        }
    }
    sync_meeting_blocker(app);
    crate::bridge::notify_update_queue(app);
}

fn should_automatically_generate_notes(settings: &MeetingSettings) -> bool {
    settings.auto_generate_notes_enabled
}

fn log_automatic_notes_skipped(app: &AppHandle, recording_id: &str) {
    crate::logging::write_app_log(
        app,
        "info",
        "meeting-notes-handoff",
        "automatic notes handoff skipped by user preference",
        Some(&serde_json::json!({ "recordingId": recording_id })),
    );
}

fn open_notes_in_chat(
    app: &AppHandle,
    recording_id: &str,
    auto_submit: bool,
) -> Result<(), String> {
    let state = app.state::<MeetingManagerState>();
    let task = state.store.load_task_record(recording_id).ok_or_else(|| {
        if auto_submit {
            "没有找到本地转写记录"
        } else {
            "未检测到本地文件"
        }
        .to_string()
    })?;
    let settings = state.store.load_settings();
    let transcript_name = task
        .transcript_path
        .as_deref()
        .and_then(|path| {
            PathBuf::from(path)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| format!("Snack会议-{}.txt", task.recording_id));
    let transcript_text = if auto_submit {
        let transcript = task
            .transcript
            .as_ref()
            .ok_or_else(|| "本地转写尚未完成".to_string())?;
        state::transcript_text(transcript)
    } else {
        read_manual_notes_transcript(task.transcript_path.as_deref())?
    };
    if auto_submit {
        crate::record_import::queue_background_with_attachment(
            app,
            settings.notes_prompt,
            transcript_name,
            transcript_text,
            task.notes_project_id.clone(),
            task.notes_project_name.clone(),
        )?;
    } else {
        crate::record_import::open_prefill_with_attachment(
            app,
            settings.notes_prompt,
            transcript_name,
            transcript_text,
            false,
            task.notes_project_id.clone(),
            task.notes_project_name.clone(),
        )?;
    }
    overlay::hide_overlay(app);
    Ok(())
}

/// A manual chat import must use the current TXT, never a stale in-memory transcript.
fn read_manual_notes_transcript(path: Option<&str>) -> Result<String, String> {
    path.and_then(|value| {
        let path = std::path::Path::new(value);
        if !path.is_absolute() || !path.is_file() {
            return None;
        }
        std::fs::read_to_string(path).ok()
    })
    .filter(|text| !text.trim().is_empty())
    .ok_or_else(|| "未检测到本地文件".to_string())
}

#[cfg(test)]
mod manual_notes_file_tests {
    #[test]
    fn reads_the_actual_text_file_and_rejects_missing_or_invalid_files() {
        let directory =
            std::env::temp_dir().join(format!("snack-manual-notes-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("transcript.txt");
        std::fs::write(&path, "最新的本地转写文本").unwrap();
        assert_eq!(
            super::read_manual_notes_transcript(path.to_str()).unwrap(),
            "最新的本地转写文本"
        );
        std::fs::write(&path, "  \n").unwrap();
        assert!(super::read_manual_notes_transcript(path.to_str()).is_err());
        std::fs::write(&path, [0xff, 0xfe]).unwrap();
        assert_eq!(
            super::read_manual_notes_transcript(path.to_str()).unwrap_err(),
            "未检测到本地文件"
        );
        std::fs::remove_file(&path).unwrap();
        assert!(super::read_manual_notes_transcript(path.to_str()).is_err());
        assert!(super::read_manual_notes_transcript(directory.to_str()).is_err());
        assert!(super::read_manual_notes_transcript(Some("relative.txt")).is_err());
        assert!(super::read_manual_notes_transcript(None).is_err());
        std::fs::remove_dir_all(directory).unwrap();
    }
}

#[tauri::command]
pub(crate) fn meeting_open_local_file(
    app: AppHandle,
    window: WebviewWindow,
    recording_id: String,
    kind: String,
) -> Result<(), String> {
    require_allowed_window(&window)?;
    let state = app.state::<MeetingManagerState>();
    let task = state
        .store
        .load_task_record(&recording_id)
        .ok_or_else(|| "没有找到本地录音".to_string())?;
    let path = match kind.as_str() {
        "transcript" => task.transcript_path.map(PathBuf::from),
        "audio" | "audio_folder" => task.audio_path.map(PathBuf::from),
        _ => return Err("不支持的本地文件类型".to_string()),
    }
    .ok_or_else(|| "本地文件不存在".to_string())?;
    if !path.exists() {
        return Err("本地文件不存在".to_string());
    }
    if kind == "transcript" || kind == "audio_folder" {
        crate::platform::reveal_path(&path)
    } else {
        crate::platform::open_path(&path)
    }
}

#[tauri::command]
pub(crate) fn meeting_rename_task_record(
    app: AppHandle,
    window: WebviewWindow,
    recording_id: String,
    display_name: String,
) -> Result<(), String> {
    require_allowed_window(&window)?;
    let state = app.state::<MeetingManagerState>();
    let store = state.store.clone_for_task();
    let guard = state::lock_transcript_file_changes();
    let mut task = store
        .load_task_record(&recording_id)
        .ok_or_else(|| "没有找到本地转写记录".to_string())?;
    let display_name = normalize_transcript_file_name(&display_name)?;
    rename_transcript_text_file(&mut task, &display_name)?;
    task.display_name = Some(display_name);
    task.updated_at = now_rfc3339();
    store.save_task_progress(&task)?;
    drop(guard);
    emit_state(&app, &store);
    Ok(())
}

fn rename_transcript_text_file(task: &mut MeetingTask, display_name: &str) -> Result<(), String> {
    let Some(current_path) = task.transcript_path.as_deref().map(PathBuf::from) else {
        return Ok(());
    };
    let next_path = current_path.with_file_name(display_name);
    if next_path == current_path {
        return Ok(());
    }
    if next_path.exists() {
        return Err("同名转写文件已存在，请换一个名称".to_string());
    }
    fs::rename(&current_path, &next_path)
        .map_err(|error| format!("无法重命名本地转写文件: {error}"))?;
    task.transcript_path = Some(next_path.to_string_lossy().into_owned());
    Ok(())
}

#[tauri::command]
pub(crate) fn meeting_set_transcription_paused(
    app: AppHandle,
    window: WebviewWindow,
    recording_id: String,
    paused: bool,
) -> Result<(), String> {
    require_allowed_window(&window)?;
    let state = app.state::<MeetingManagerState>();
    let store = state.store.clone_for_task();
    let mut task = store
        .load_task_record(&recording_id)
        .ok_or_else(|| "没有找到本地转写任务".to_string())?;
    task.state = next_transcription_pause_state(task.state, paused)?;
    task.error = None;
    task.updated_at = now_rfc3339();
    store.save_task_progress(&task)?;
    emit_state(&app, &store);
    if paused {
        // Pausing must release the CPU and the update block immediately: stop
        // the running worker instead of waiting for its next progress message.
        cancel_transcription_worker(&recording_id);
    } else {
        spawn_transcription(app, store, recording_id);
    }
    Ok(())
}

/// Permanently finish the current transcription for a recording.
///
/// The recording file and the history card are kept so the user can transcribe
/// again later; only the in-flight worker and its partial output are discarded.
#[tauri::command]
pub(crate) fn meeting_stop_transcription(
    app: AppHandle,
    window: WebviewWindow,
    recording_id: String,
) -> Result<(), String> {
    require_allowed_window(&window)?;
    let state = app.state::<MeetingManagerState>();
    let store = state.store.clone_for_task();
    let mut task = store
        .load_task_record(&recording_id)
        .ok_or_else(|| "没有找到本地转写任务".to_string())?;
    if !matches!(
        task.state,
        TaskState::TranscribingLocal | TaskState::TranscriptionPaused
    ) {
        return Err("当前任务不在转写中，无需停止".to_string());
    }
    // Settle the task first: the worker's failure path leaves any state other
    // than `transcribing_local` untouched, so it cannot overwrite the stop.
    task.state = TaskState::TranscriptionStopped;
    task.error = None;
    task.updated_at = now_rfc3339();
    store.save_task_progress(&task)?;
    cancel_transcription_worker(&recording_id);
    emit_state(&app, &store);
    crate::logging::write_app_log(
        &app,
        "info",
        "meeting-transcribe",
        "local transcription stopped by user",
        Some(&serde_json::json!({ "recordingId": recording_id.as_str() })),
    );
    Ok(())
}

/// Terminate the Python worker for one recording, if it is still running.
fn cancel_transcription_worker(recording_id: &str) {
    let control = TRANSCRIPTION_CONTROLS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(recording_id)
        .cloned();
    if let Some(control) = control {
        control.cancel();
    }
}

fn next_transcription_pause_state(state: TaskState, paused: bool) -> Result<TaskState, String> {
    match (state, paused) {
        (TaskState::TranscribingLocal, true) => Ok(TaskState::TranscriptionPaused),
        (TaskState::TranscriptionPaused, false) => Ok(TaskState::TranscribingLocal),
        (TaskState::TranscriptionPaused, true) | (TaskState::TranscribingLocal, false) => Ok(state),
        _ => Err("当前任务不能切换转写状态".to_string()),
    }
}

#[tauri::command]
pub(crate) fn meeting_delete_transcription_task(
    app: AppHandle,
    window: WebviewWindow,
    recording_id: String,
) -> Result<(), String> {
    require_allowed_window(&window)?;
    let state = app.state::<MeetingManagerState>();
    let task = state
        .store
        .load_task_record(&recording_id)
        .ok_or_else(|| "没有找到本地转写任务".to_string())?;
    if !matches!(
        task.state,
        TaskState::TranscribingLocal
            | TaskState::TranscriptionPaused
            | TaskState::TranscriptionStopped
    ) {
        return Err("只能移除进行中、已暂停或已停止的转写任务".to_string());
    }
    cancel_transcription_worker(&recording_id);
    state.store.delete_task_record(&recording_id)?;
    emit_state(&app, &state.store);
    Ok(())
}

#[tauri::command]
pub(crate) fn meeting_retranscribe(
    app: AppHandle,
    window: WebviewWindow,
    recording_id: String,
) -> Result<(), String> {
    require_allowed_window(&window)?;
    let state = app.state::<MeetingManagerState>();
    let store = state.store.clone_for_task();
    let transcript_guard = state::lock_transcript_file_changes();
    let mut task = store
        .load_task_record(&recording_id)
        .ok_or_else(|| "没有找到本地录音".to_string())?;
    if task.state.blocks_recording() {
        return Err("请先结束录音并等待文件保存完成".to_string());
    }
    if task.state == TaskState::TranscribingLocal { return Ok(()); }
    if store.load_resource().state != ResourceState::Ready {
        return Err("请先下载并安装本地转写模型".to_string());
    }
    let audio_path = task
        .audio_path
        .as_deref()
        .map(PathBuf::from)
        .filter(|path| path.exists())
        .ok_or_else(|| "源录音文件不存在".to_string())?;
    let duration_ms = if audio_path
        .extension()
        .and_then(|value| value.to_str())
        .is_some_and(|value| value.eq_ignore_ascii_case("wav"))
    {
        Some(
            audio::read_wav_i16(&audio_path)
                .map_err(|message| format!("源录音文件无法读取: {message}"))?
                .1,
        )
    } else {
        task.duration_ms
    };
    task.state = TaskState::TranscribingLocal;
    task.duration_ms = duration_ms;
    task.error = None;
    task.updated_at = now_rfc3339();
    store.show_record_history(&recording_id)?;
    store.save_task_progress(&task)?;
    drop(transcript_guard);
    emit_state(&app, &store);
    spawn_transcription(app, store, recording_id);
    Ok(())
}

// ---------------------------------------------------------------------------
// Transcription orchestration
// ---------------------------------------------------------------------------

fn spawn_transcription(app: AppHandle, store: MeetingStore, recording_id: String) {
    let Some(control) = register_transcription(&recording_id) else {
        crate::logging::write_app_log(
            &app,
            "info",
            "meeting-transcribe",
            "transcription already active; restart queued",
            Some(&serde_json::json!({ "recordingId": recording_id.as_str() })),
        );
        return;
    };
    crate::logging::write_app_log(
        &app,
        "info",
        "meeting-transcribe",
        "transcription worker queued",
        Some(&serde_json::json!({ "recordingId": recording_id.as_str() })),
    );
    let failure_app = app.clone();
    let failure_store = store.clone_for_task();
    let failure_recording_id = recording_id.clone();
    if let Err(error) = std::thread::Builder::new()
        .name("snack-transcribe".to_string())
        .spawn(move || {
            let _registration = TranscriptionRegistration::new(
                app.clone(),
                store.clone_for_task(),
                recording_id.clone(),
            );
            let _gate = TRANSCRIPTION_GATE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            crate::logging::write_app_log(
                &app,
                "info",
                "meeting-transcribe",
                "transcription worker started",
                Some(&serde_json::json!({ "recordingId": recording_id.as_str() })),
            );
            if !store
                .load_task_record(&recording_id)
                .is_some_and(|task| task.state == TaskState::TranscribingLocal)
            {
                return;
            }
            let resource = store.load_resource();
            let model_key = match resource
                .model_key
                .as_deref()
                .and_then(catalog::ModelKey::parse)
            {
                Some(key) => key,
                None => {
                    fail_transcription_task(
                        &app,
                        &store,
                        &recording_id,
                        "本地模型未安装".to_string(),
                    );
                    return;
                }
            };
            let model_path = match install::installed_model_path(&store, &resource) {
                Ok(path) => path,
                Err(message) => {
                    fail_transcription_task(&app, &store, &recording_id, message);
                    return;
                }
            };
            let Some(model_dir) = model_path.parent().map(PathBuf::from) else {
                fail_transcription_task(
                    &app,
                    &store,
                    &recording_id,
                    "本地模型路径无效".to_string(),
                );
                return;
            };

            let Some(mut task) = store.load_task_record(&recording_id) else {
                return;
            };
            if let Err(message) = store.ensure_transcript_output_directory(&task) {
                let message = format!("无法创建当天转写目录: {message}");
                fail_transcription_task(&app, &store, &recording_id, message);
                return;
            }
            let wav_path = match prepare_transcription_audio(&store, &mut task) {
                Ok(path) => path,
                Err(message) => {
                    fail_transcription_task(&app, &store, &recording_id, message);
                    return;
                }
            };
            let language = task.language.clone();
            drop(task);

            let app_for_progress = app.clone();
            let store_for_progress = store.clone_for_task();
            let recording_id_for_progress = recording_id.clone();
            let runtime_dir = model_dir.join("runtime");
            let ensure_runtime = || {
                let announced_setup = std::cell::Cell::new(false);
                let on_stage = |stage| {
                    crate::logging::write_app_log(
                        &app,
                        "info",
                        "meeting-transcribe",
                        "local Python runtime stage",
                        Some(&serde_json::json!({
                            "recordingId": recording_id.as_str(),
                            "stage": format!("{stage:?}"),
                        })),
                    );
                    let progress_text = match stage {
                        python_runtime::RuntimeSetupStage::Checking => None,
                        python_runtime::RuntimeSetupStage::CreatingEnvironment => {
                            announced_setup.set(true);
                            Some("正在初始化本地转写运行环境…")
                        }
                        python_runtime::RuntimeSetupStage::InstallingDependencies => {
                            announced_setup.set(true);
                            Some("正在安装本地转写依赖（首次或版本升级后需要几分钟）…")
                        }
                        python_runtime::RuntimeSetupStage::Ready => {
                            announced_setup.replace(false).then_some("")
                        }
                    };
                    if let Some(current_text) = progress_text {
                        let _ = app.emit(
                            TRANSCRIPTION_PROGRESS_EVENT,
                            serde_json::json!({
                                "recordingId": recording_id.as_str(),
                                "percent": 2,
                                "remainingSeconds": serde_json::Value::Null,
                                "currentText": current_text,
                                "segmentCount": 0,
                            }),
                        );
                    }
                };
                python_runtime::ensure_ready(python_runtime::RuntimeSetup {
                    app: &app,
                    runtime_dir: &runtime_dir,
                    on_stage: &on_stage,
                })
                .map(drop)
            };
            crate::logging::write_app_log(
                &app,
                "info",
                "meeting-transcribe",
                "starting FunASR worker",
                Some(&serde_json::json!({
                    "recordingId": recording_id.as_str(),
                    "model": model_key.as_str(),
                    "language": language.as_str(),
                })),
            );
            let mut last_progress_log_at = std::time::Instant::now()
                .checked_sub(std::time::Duration::from_secs(15))
                .unwrap_or_else(std::time::Instant::now);
            let outcome = transcribe::transcribe_file(
                transcribe::TranscriptionRequest {
                    model_key,
                    model_dir: &model_dir,
                    wav_path: &wav_path,
                    language: &language,
                },
                control.as_ref(),
                ensure_runtime,
                move |progress| {
                    if last_progress_log_at.elapsed() >= std::time::Duration::from_secs(15)
                        || progress.percent >= 100
                    {
                        crate::logging::write_app_log(
                            &app_for_progress,
                            "info",
                            "meeting-transcribe",
                            "transcription progress",
                            Some(&serde_json::json!({
                                "recordingId": recording_id_for_progress,
                                "percent": progress.percent,
                                "remainingSeconds": progress.remaining_seconds,
                                "segmentCount": progress.segment_count,
                            })),
                        );
                        last_progress_log_at = std::time::Instant::now();
                    }
                    let _ = app_for_progress.emit(
                        TRANSCRIPTION_PROGRESS_EVENT,
                        serde_json::json!({
                            "recordingId": recording_id_for_progress,
                            "percent": progress.percent,
                            "remainingSeconds": progress.remaining_seconds,
                            "currentText": progress.current_text,
                            "segmentCount": progress.segment_count,
                        }),
                    );
                    // Abort if the task is no longer in transcribing state.
                    store_for_progress
                        .load_task_record(&recording_id_for_progress)
                        .map(|task| task.state == TaskState::TranscribingLocal)
                        .unwrap_or(false)
                },
            );

            let transcript = match outcome {
                Ok(transcribe::TranscriptionOutcome::NoAudioDetected { silent_input }) => {
                    crate::logging::write_app_log(
                        &app,
                        "info",
                        "meeting-transcribe",
                        "transcription finished without valid audio",
                        Some(&serde_json::json!({
                            "recordingId": recording_id.as_str(),
                            "silentInput": silent_input,
                        })),
                    );
                    finish_without_audio(&app, &store, &recording_id, silent_input);
                    return;
                }
                Ok(transcribe::TranscriptionOutcome::Detected {
                    segments,
                    text,
                    language,
                }) => Transcript {
                    text,
                    language,
                    segments,
                    model_key: model_key.as_str().to_string(),
                    engine: format!("FunASR ModelScope {}", env!("CARGO_PKG_VERSION")),
                    generated_at: now_rfc3339(),
                },
                Err(message) => {
                    crate::logging::write_app_log(
                        &app,
                        "error",
                        "meeting-transcribe",
                        "transcription worker returned an error",
                        Some(&serde_json::json!({
                            "recordingId": recording_id.as_str(),
                            "reason": message,
                        })),
                    );
                    fail_transcription_task(&app, &store, &recording_id, message);
                    return;
                }
            };

            crate::logging::write_app_log(
                &app,
                "info",
                "meeting-transcribe",
                "transcription worker produced a result",
                Some(&serde_json::json!({ "recordingId": recording_id.as_str() })),
            );

            // Atomically persist the transcript and retain the user-owned audio.
            let mut task = match store.load_task_record(&recording_id) {
                Some(task) if task.state == TaskState::TranscribingLocal => task,
                None => return,
                Some(_) => return,
            };
            if let Err(message) = persist_transcript(&store, &mut task, transcript) {
                task.state = TaskState::TranscriptionFailed;
                task.error = Some(message.clone());
                let _ = store.save_task_progress(&task);
                emit_state(&app, &store);
                notifications::notify_transcript_failed(&app, &recording_id);
                return;
            }
            task.state = TaskState::TranscriptReady;
            task.compact_completed_transcript();
            if task.duration_ms.is_none() {
                task.duration_ms = task
                    .transcript
                    .as_ref()
                    .and_then(|value| value.segments.iter().map(|segment| segment.end_ms).max());
            }
            task.error = None;
            task.updated_at = now_rfc3339();
            let _ = store.save_task_progress(&task);
            prune_finished_audio(&app, &store);
            emit_state(&app, &store);
            handoff_completed_transcript(&app, &recording_id);
        })
    {
        ACTIVE_TRANSCRIPTIONS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&failure_recording_id);
        PENDING_TRANSCRIPTION_RESTARTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&failure_recording_id);
        forget_transcription_control(&failure_recording_id);
        fail_transcription_task(
            &failure_app,
            &failure_store,
            &failure_recording_id,
            format!("无法启动本地转写线程: {error}"),
        );
    }
}

/// Persist the native transcript and its plain-text export for the Web handoff.
fn persist_transcript(
    store: &MeetingStore,
    task: &mut MeetingTask,
    transcript: Transcript,
) -> Result<(), String> {
    state::persist_json_atomic(&store.transcript_path(&task.recording_id), &transcript)?;
    let text_path = store.available_transcript_text_path(task);
    if let Some(parent) = text_path.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    fs::write(&text_path, state::transcript_text(&transcript))
        .map_err(|error| error.to_string())?;
    task.transcript = Some(transcript);
    task.transcript_path = Some(text_path.to_string_lossy().into_owned());
    Ok(())
}

fn fail_transcription_task(
    app: &AppHandle,
    store: &MeetingStore,
    recording_id: &str,
    message: String,
) {
    let Some(mut task) = store.load_task_record(recording_id) else {
        return;
    };
    if task.state != TaskState::TranscribingLocal {
        return;
    }
    task.state = TaskState::TranscriptionFailed;
    task.error = Some(message.clone());
    let _ = store.save_task_progress(&task);
    prune_finished_audio(app, store);
    emit_state(app, store);
    notifications::notify_transcript_failed(app, recording_id);
    crate::logging::write_app_log(
        app,
        "error",
        "meeting-transcribe",
        "local transcription failed",
        Some(&serde_json::json!({ "recordingId": recording_id, "reason": message })),
    );
}

fn register_transcription(recording_id: &str) -> Option<Arc<transcribe::TranscriptionControl>> {
    let inserted = ACTIVE_TRANSCRIPTIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(recording_id.to_string());
    if !inserted {
        PENDING_TRANSCRIPTION_RESTARTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(recording_id.to_string());
        return None;
    }
    let control = transcribe::TranscriptionControl::new();
    TRANSCRIPTION_CONTROLS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(recording_id.to_string(), control.clone());
    Some(control)
}

fn forget_transcription_control(recording_id: &str) {
    TRANSCRIPTION_CONTROLS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(recording_id);
}

struct TranscriptionRegistration {
    app: AppHandle,
    recording_id: String,
    store: MeetingStore,
}

impl TranscriptionRegistration {
    fn new(app: AppHandle, store: MeetingStore, recording_id: String) -> Self {
        Self {
            app,
            recording_id,
            store,
        }
    }
}

impl Drop for TranscriptionRegistration {
    fn drop(&mut self) {
        ACTIVE_TRANSCRIPTIONS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.recording_id);
        forget_transcription_control(&self.recording_id);
        let should_restart = PENDING_TRANSCRIPTION_RESTARTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.recording_id)
            && self
                .store
                .load_task_record(&self.recording_id)
                .is_some_and(|task| task.state == TaskState::TranscribingLocal);
        if should_restart {
            spawn_transcription(
                self.app.clone(),
                self.store.clone_for_task(),
                self.recording_id.clone(),
            );
        }
    }
}

fn prepare_transcription_audio(
    store: &MeetingStore,
    task: &mut MeetingTask,
) -> Result<PathBuf, String> {
    let source = task
        .audio_path
        .as_deref()
        .map(PathBuf::from)
        .filter(|path| path.is_file())
        .ok_or_else(|| "录音文件缺失，无法转写".to_string())?;
    if !has_txt_extension(&source) {
        return Ok(source);
    }
    let (recovered, duration_ms, audio_bytes) =
        recover_txt_audio_file(&source, &task.recording_id)?;
    if !store
        .load_task_record(&task.recording_id)
        .is_some_and(|current| current.state == TaskState::TranscribingLocal)
    {
        fs::remove_file(&recovered).ok();
        return Err("本地转写已停止".to_string());
    }
    task.audio_path = Some(recovered.to_string_lossy().into_owned());
    task.audio_bytes = Some(audio_bytes);
    task.duration_ms = Some(duration_ms);
    task.updated_at = now_rfc3339();
    store.save_task_progress(task)?;
    if task.audio_file_owned {
        fs::remove_file(&source).map_err(|error| format!("无法移除错误的 TXT 录音: {error}"))?;
    }
    Ok(recovered)
}

fn recover_txt_audio_file(
    source: &std::path::Path,
    recording_id: &str,
) -> Result<(PathBuf, u64, u64), String> {
    let (_, duration_ms) = audio::read_wav_i16(source)
        .map_err(|message| format!("TXT 录音无法恢复为 WAV: {message}"))?;
    let recovered = available_recovered_wav_path(source, recording_id);
    let audio_bytes =
        fs::copy(source, &recovered).map_err(|error| format!("无法恢复 WAV 录音: {error}"))?;
    Ok((recovered, duration_ms, audio_bytes))
}

fn has_txt_extension(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .is_some_and(|value| value.eq_ignore_ascii_case("txt"))
}

fn available_recovered_wav_path(source: &std::path::Path, recording_id: &str) -> PathBuf {
    let preferred = source.with_extension("wav");
    if !preferred.exists() {
        return preferred;
    }
    let recovered = source.with_file_name(format!("{recording_id}-recovered.wav"));
    if !recovered.exists() {
        return recovered;
    }
    for index in 2..=10_000 {
        let candidate = source.with_file_name(format!("{recording_id}-recovered-{index}.wav"));
        if !candidate.exists() {
            return candidate;
        }
    }
    source.with_file_name(format!("{recording_id}-recovered-{}.wav", unix_millis()))
}

/// Retention runs after work ends; failures remain retryable on foreground/startup.
fn prune_finished_audio(app: &AppHandle, store: &MeetingStore) {
    if let Err(error) = store.prune_recording_audio(10) {
        crate::logging::write_app_log(app, "warn", "meeting", "audio retention deferred", Some(&serde_json::json!({ "error": error })));
    }
}

fn finish_without_audio(
    app: &AppHandle,
    store: &MeetingStore,
    recording_id: &str,
    silent_input: bool,
) {
    let Some(mut task) = store.load_task_record(recording_id) else {
        return;
    };
    if task.state != TaskState::TranscribingLocal {
        return;
    }
    task.state = TaskState::NoAudioDetected;
    // Only the PCM silence check supplies evidence about capture.
    if silent_input {
        task.audio_capture_issue = Some(state::AudioCaptureIssue::NoAudio);
    }
    task.transcript = None;
    task.transcript_path = None;
    task.error = None;
    task.updated_at = now_rfc3339();
    if let Err(message) = store.save_task_progress(&task) {
        crate::logging::write_app_log(
            app,
            "error",
            "meeting-transcribe",
            "no-audio state could not be persisted; notification skipped",
            Some(&serde_json::json!({ "recordingId": recording_id, "reason": message })),
        );
        return;
    }
    prune_finished_audio(app, store);
    emit_state(app, store);
    crate::logging::write_app_log(
        app,
        "info",
        "meeting-transcribe",
        "no audio detected; transcription notification skipped",
        Some(&serde_json::json!({ "recordingId": recording_id })),
    );
}

fn generate_notes(app: AppHandle, store: MeetingStore, recording_id: String) -> Result<(), String> {
    let mut task = store
        .load_task_record(&recording_id)
        .ok_or_else(|| "没有找到本地转写记录".to_string())?;
    if !matches!(
        task.state,
        TaskState::TranscriptReady | TaskState::WaitingForNetwork | TaskState::NotesFailed
    ) {
        return Err("当前记录不能生成会议纪要".to_string());
    }
    // Keep note generation in the authenticated Web flow; the native client only owns capture and transcription.
    open_notes_in_chat(&app, &recording_id, true)?;
    task.state = TaskState::TranscriptReady;
    task.error = None;
    task.next_retry_at = None;
    task.submission.last_error = None;
    task.updated_at = now_rfc3339();
    store.save_task_progress(&task)?;
    emit_state(&app, &store);
    Ok(())
}

fn spawn_overlay_updater(app: AppHandle, recording_id: String) {
    tauri::async_runtime::spawn(async move {
        loop {
            let Some(window) = app.get_webview_window(overlay::OVERLAY_LABEL) else {
                return;
            };
            let status = {
                let state = app.state::<MeetingManagerState>();
                let guard = state.recorder.lock().expect("recorder poisoned");
                match guard.as_ref() {
                    Some(recorder) => LiveCaptureStatus::from_shared(&recorder.shared),
                    None => return,
                }
            };
            let state = app.state::<MeetingManagerState>();
            if !state.recording_overlay_enabled.load(Ordering::SeqCst) { return; }
            if !state.store.load_task().is_some_and(|task| {
                task.recording_id == recording_id && task.state == TaskState::Recording
            }) {
                return;
            }
            let Some(task) = state.store.load_task() else {
                return;
            };
            overlay::update_overlay(&window, build_overlay_state(&state, &task, status));
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    });
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn require_allowed_window(window: &WebviewWindow) -> Result<(), String> {
    if overlay::is_overlay_window(window) {
        return Ok(());
    }
    let url = window.url().map_err(|error| error.to_string())?;
    if crate::web::is_allowed_web_origin(&url) {
        Ok(())
    } else {
        Err("origin is not allowed to access meeting features".to_string())
    }
}

fn generate_recording_id() -> String {
    let counter = RECORDING_ID_COUNTER.fetch_add(1, Ordering::SeqCst);
    let process = std::process::id();
    format!("rec-{}-{}-{}", unix_millis(), process, counter)
}

fn open_permission_settings(app: &AppHandle, permission: &str) -> Result<(), String> {
    let url = permission_settings_url(app, permission)?;
    let parsed = url
        .parse::<tauri::Url>()
        .map_err(|_| "无法打开系统设置".to_string())?;
    crate::platform::open_system_settings_url(&parsed)
}

fn permission_settings_url(app: &AppHandle, permission: &str) -> Result<String, String> {
    match permission {
        "microphone" => {
            if cfg!(target_os = "macos") {
                Ok(
                    "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone"
                        .into(),
                )
            } else {
                Ok("ms-settings:privacy-microphone".into())
            }
        }
        "notifications" => {
            if cfg!(target_os = "macos") {
                Ok(notification_settings_url(&app.config().identifier))
            } else {
                Ok("ms-settings:notifications".into())
            }
        }
        "system_audio" => {
            if cfg!(target_os = "macos") {
                Ok(
                    "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
                        .into(),
                )
            } else {
                Ok("ms-settings:sound".into())
            }
        }
        _ => Err("未知的权限类型".to_string()),
    }
}

fn notification_settings_url(identifier: &str) -> String {
    format!("x-apple.systempreferences:com.apple.Notifications-Settings.extension?id={identifier}")
}

#[cfg(test)]
mod tests {
    use super::permissions::PermissionAccess;
    use super::{validate_recording_resource, finalized_recording_state, ResourceState};
    use super::{
        apply_transcript_project, can_attempt_recording_without_permission_request,
        claim_transcript_asset_upload, complete_transcript_asset_upload,
        has_desktop_update_blocking_state, has_site_switch_blocking_state, imported_audio_task,
        is_valid_session_id, next_transcription_pause_state, normalize_chat_handoff_state,
        normalize_recording_projects, normalize_transcript_asset_upload_state,
        notification_settings_url, recover_txt_audio_file, rename_transcript_text_file,
        should_automatically_generate_notes, site_switch_is_blocked_by_state, task_with_state,
        MeetingCapabilities, MeetingSettings, MeetingTask, TaskState, Transcript,
        TranscriptAssetState,
    };
    use crate::meeting::audio::WavWriter;
    use std::fs;

    #[test]
    fn recovered_recording_keeps_manual_transcription_policy() {
        let root = std::env::temp_dir().join(format!("snack-recovery-{}-{}", std::process::id(), super::unix_millis()));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("recovered.wav");
        for (deferred, samples, expected, capture_issue) in [
            (true, vec![100; 160], TaskState::AwaitingTranscription, None),
            (true, vec![0; 160], TaskState::NoAudioDetected, Some(super::state::AudioCaptureIssue::NoAudio)),
            (false, vec![100; 160], TaskState::TranscribingLocal, None),
            (false, vec![0; 160], TaskState::TranscribingLocal, Some(super::state::AudioCaptureIssue::NoAudio)),
        ] {
            let mut writer = WavWriter::create(&path).unwrap();
            writer.write_samples(&samples).unwrap();
            drop(writer);
            assert_eq!(super::recover_recording_state(&path, deferred).unwrap(), (expected, 10, capture_issue));
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn deferred_recording_needs_no_model_and_waits_after_finalize() {
        assert!(validate_recording_resource(ResourceState::NotInstalled, true).is_ok());
        assert!(validate_recording_resource(ResourceState::Downloading, true).is_ok());
        assert!(validate_recording_resource(ResourceState::NotInstalled, false).is_err());
        assert!(validate_recording_resource(ResourceState::Ready, false).is_ok());
        assert_eq!(
            finalized_recording_state(true, true),
            TaskState::AwaitingTranscription
        );
        assert_eq!(
            finalized_recording_state(false, true),
            TaskState::TranscribingLocal
        );
        assert!(!TaskState::AwaitingTranscription.blocks_recording());
    }

    #[test]
    fn deferred_silence_is_detected_at_finalize_regardless_of_duration() {
        for seconds in [0, 1, 10, 11, 30] {
            let silence = vec![0; super::audio::TARGET_SAMPLE_RATE as usize * seconds];
            let has_audio = super::audio::has_audio_signal_i16(&silence);
            assert!(!has_audio);
            assert_eq!(
                finalized_recording_state(true, has_audio),
                TaskState::NoAudioDetected
            );
            assert_eq!(
                finalized_recording_state(false, has_audio),
                TaskState::TranscribingLocal
            );
        }
    }

    #[test]
    fn deferred_policy_survives_task_storage_and_legacy_defaults() {
        let mut task = MeetingTask::new("deferred-test".into(), "zh".into());
        task.defer_transcription = true;
        task.state = TaskState::AwaitingTranscription;
        let mut value = serde_json::to_value(&task).unwrap();
        let restored: MeetingTask = serde_json::from_value(value.clone()).unwrap();
        assert!(restored.defer_transcription);
        assert_eq!(restored.state, TaskState::AwaitingTranscription);
        value.as_object_mut().unwrap().remove("deferTranscription");
        assert!(!serde_json::from_value::<MeetingTask>(value).unwrap().defer_transcription);
        assert_eq!(serde_json::to_value(MeetingCapabilities::current()).unwrap()["deferredTranscription"], true);
        assert_eq!(serde_json::to_value(MeetingCapabilities::current()).unwrap()["localAudioRetention"], true);
    }

    #[test]
    fn inline_tenant_never_opens_an_overlay_and_legacy_entry_keeps_its_default() {
        assert!(!super::recording_overlay_presentation(true, None));
        assert!(!super::recording_overlay_presentation(true, Some(true)));
        assert!(!super::recording_overlay_presentation(true, Some(false)));
        assert!(super::recording_overlay_presentation(false, None));
        assert!(super::recording_overlay_presentation(false, Some(true)));
        assert!(!super::recording_overlay_presentation(false, Some(false)));
    }

    #[test]
    fn snapshot_capabilities_are_explicit_even_for_local_versioned_builds() {
        let value = serde_json::to_value(MeetingCapabilities::current()).unwrap();

        assert_eq!(value["transcriptionTaskControls"], true);
        // The web gates "停止转写" on this flag, so an older shell without the
        // native command never renders the button.
        assert_eq!(value["transcriptionStop"], true);
        assert_eq!(value["transcriptProjectAssets"], true);
        assert_eq!(value["inlineRecording"], true);
    }

    #[test]
    fn notification_settings_target_the_current_app_identifier() {
        assert_eq!(
            notification_settings_url("cn.yaowutech.snack"),
            "x-apple.systempreferences:com.apple.Notifications-Settings.extension?id=cn.yaowutech.snack"
        );
    }

    #[test]
    fn quick_recording_requests_any_permission_that_is_not_preflight_granted() {
        assert!(can_attempt_recording_without_permission_request(
            PermissionAccess::Granted,
            PermissionAccess::Granted
        ));
        assert!(!can_attempt_recording_without_permission_request(
            PermissionAccess::Granted,
            PermissionAccess::Unknown
        ));
        assert!(!can_attempt_recording_without_permission_request(
            PermissionAccess::Unknown,
            PermissionAccess::Granted
        ));
        assert!(!can_attempt_recording_without_permission_request(
            PermissionAccess::Granted,
            PermissionAccess::Denied
        ));
    }

    #[test]
    fn legacy_server_states_return_to_local_transcript_ready() {
        for state in [
            TaskState::WaitingForNetwork,
            TaskState::GeneratingNotes,
            TaskState::Ready,
            TaskState::NotesFailed,
        ] {
            let mut task = MeetingTask::new("recording-1".to_string(), "zh".to_string());
            task.state = state;
            task.error = Some("legacy server error".to_string());
            task.next_retry_at = Some("2026-08-04T14:00:00+08:00".to_string());
            task.submission.last_error = Some("database unavailable".to_string());
            task.transcript = Some(Transcript {
                text: "会议转写".to_string(),
                language: "zh".to_string(),
                segments: Vec::new(),
                model_key: "small".to_string(),
                engine: "whisper.cpp".to_string(),
                generated_at: "2026-08-04T14:00:00+08:00".to_string(),
            });

            assert!(normalize_chat_handoff_state(&mut task));
            assert_eq!(task.state, TaskState::TranscriptReady);
            assert!(task.error.is_none());
            assert!(task.next_retry_at.is_none());
            assert!(task.submission.last_error.is_none());
        }
    }

    #[test]
    fn active_local_task_is_not_rewritten() {
        let mut task = MeetingTask::new("recording-1".to_string(), "zh".to_string());
        task.state = TaskState::TranscribingLocal;
        assert!(!normalize_chat_handoff_state(&mut task));
        assert_eq!(task.state, TaskState::TranscribingLocal);
    }

    #[test]
    fn transcript_project_upload_progress_is_persistable_and_idempotent() {
        let mut task = task_with_transcript();
        apply_transcript_project(&mut task, Some(("101".to_string(), "桌面迭代".to_string())))
            .unwrap();
        assert_eq!(task.transcript_asset_state, TranscriptAssetState::Pending);
        assert!(claim_transcript_asset_upload(&mut task, "101").unwrap());
        complete_transcript_asset_upload(
            &mut task,
            ("101".to_string(), "201".to_string(), "301".to_string()),
        )
        .unwrap();
        assert_eq!(task.transcript_asset_state, TranscriptAssetState::Saved);
        assert_eq!(task.transcript_asset_file_id.as_deref(), Some("201"));
        assert!(!claim_transcript_asset_upload(&mut task, "101").unwrap());
    }

    #[test]
    fn interrupted_transcript_asset_upload_returns_to_pending() {
        let mut task = task_with_transcript();
        task.transcript_asset_state = TranscriptAssetState::Uploading;
        assert!(normalize_transcript_asset_upload_state(&mut task));
        assert_eq!(task.transcript_asset_state, TranscriptAssetState::Pending);
    }

    fn task_with_transcript() -> MeetingTask {
        let mut task = MeetingTask::new("recording-asset".to_string(), "zh".to_string());
        task.transcript = Some(Transcript {
            text: "会议转写".to_string(),
            language: "zh".to_string(),
            segments: Vec::new(),
            model_key: "small".to_string(),
            engine: "FunASR".to_string(),
            generated_at: "2026-08-24T10:00:00+08:00".to_string(),
        });
        task
    }

    #[test]
    fn automatic_notes_handoff_respects_the_saved_preference() {
        let mut settings = MeetingSettings::default();
        assert!(!should_automatically_generate_notes(&settings));

        settings.auto_generate_notes_enabled = true;
        assert!(should_automatically_generate_notes(&settings));
    }

    #[test]
    fn stopped_transcription_releases_the_desktop_update_block() {
        assert!(has_desktop_update_blocking_state(
            None,
            vec![task_with_state(TaskState::TranscribingLocal)]
        ));
        assert!(!has_desktop_update_blocking_state(
            None,
            vec![task_with_state(TaskState::TranscriptionStopped)]
        ));
        assert!(!has_desktop_update_blocking_state(
            Some(task_with_state(TaskState::TranscriptionStopped)),
            Vec::new()
        ));
    }

    #[test]
    fn paused_transcription_releases_the_desktop_update_block() {
        assert!(!has_desktop_update_blocking_state(
            None,
            vec![task_with_state(TaskState::TranscriptionPaused)]
        ));
        assert!(!has_desktop_update_blocking_state(
            Some(task_with_state(TaskState::TranscriptionPaused)),
            Vec::new()
        ));
        assert!(has_desktop_update_blocking_state(
            None,
            vec![task_with_state(TaskState::TranscribingLocal)]
        ));
    }

    #[test]
    fn interrupted_capture_state_no_longer_blocks_updates() {
        // The stale `recording` record is what blocks updates on a restarted app;
        // settling it as a failed capture is what releases them.
        assert!(has_desktop_update_blocking_state(
            None,
            vec![task_with_state(TaskState::Recording)]
        ));
        assert!(!has_desktop_update_blocking_state(
            None,
            vec![task_with_state(TaskState::CaptureFailed)]
        ));
    }

    #[test]
    fn site_switch_guard_allows_local_transcription_but_blocks_recording_and_notes() {
        for state in [
            TaskState::Checking,
            TaskState::Recording,
            TaskState::Finalizing,
            TaskState::GeneratingNotes,
        ] {
            assert!(site_switch_is_blocked_by_state(state));
        }
        assert!(!site_switch_is_blocked_by_state(
            TaskState::TranscribingLocal
        ));
        assert!(!site_switch_is_blocked_by_state(TaskState::TranscriptReady));
        assert!(!site_switch_is_blocked_by_state(TaskState::Ready));

        let mut asset_upload = task_with_state(TaskState::TranscriptReady);
        asset_upload.transcript_asset_state = TranscriptAssetState::Pending;
        assert!(has_site_switch_blocking_state(None, vec![asset_upload]));
    }

    #[test]
    fn desktop_update_guard_blocks_background_task_records() {
        assert!(has_desktop_update_blocking_state(
            None,
            vec![task_with_state(TaskState::TranscribingLocal)],
        ));
        assert!(!has_desktop_update_blocking_state(
            None,
            vec![task_with_state(TaskState::TranscriptReady)],
        ));
    }

    #[test]
    fn desktop_update_block_reason_covers_all_active_meeting_states() {
        use super::desktop_update_block_reason_from_state;

        assert_eq!(
            desktop_update_block_reason_from_state(false, false, None, &[], ResourceState::Ready),
            None
        );
        assert!(desktop_update_block_reason_from_state(
            true,
            false,
            None,
            &[],
            ResourceState::Ready
        )
        .unwrap()
        .contains("正在录音"));
        assert!(desktop_update_block_reason_from_state(
            false,
            false,
            Some(&task_with_state(TaskState::Finalizing)),
            &[],
            ResourceState::Ready
        )
        .unwrap()
        .contains("正在录音"));
        assert!(desktop_update_block_reason_from_state(
            false,
            false,
            None,
            &[task_with_state(TaskState::TranscribingLocal)],
            ResourceState::Ready
        )
        .unwrap()
        .contains("音频正在转写中"));
        assert!(desktop_update_block_reason_from_state(
            false,
            true,
            None,
            &[],
            ResourceState::Ready
        )
        .unwrap()
        .contains("会议纪要或转写文件正在处理中"));

        let mut uploading_asset = task_with_state(TaskState::TranscriptReady);
        uploading_asset.transcript_asset_state = TranscriptAssetState::Uploading;
        assert!(desktop_update_block_reason_from_state(
            false,
            false,
            None,
            &[uploading_asset],
            ResourceState::Ready
        )
        .unwrap()
        .contains("会议纪要或转写文件正在处理中"));

        // Failed or pending project asset uploads survive restart and must not deadlock the queue.
        let mut failed_asset = task_with_state(TaskState::TranscriptReady);
        failed_asset.transcript_asset_state = TranscriptAssetState::Failed;
        assert_eq!(
            desktop_update_block_reason_from_state(
                false,
                false,
                None,
                &[failed_asset],
                ResourceState::Ready
            ),
            None
        );

        // Paused transcription terminates the worker and persists a resumable task,
        // so it must not block or stall desktop updates.
        assert_eq!(
            desktop_update_block_reason_from_state(
                false,
                false,
                None,
                &[task_with_state(TaskState::TranscriptionPaused)],
                ResourceState::Ready
            ),
            None
        );

        assert!(desktop_update_block_reason_from_state(
            false,
            false,
            None,
            &[],
            ResourceState::Downloading
        )
        .unwrap()
        .contains("本地模型资源正在安装"));
        assert!(desktop_update_block_reason_from_state(
            false,
            false,
            None,
            &[],
            ResourceState::Paused
        )
        .unwrap()
        .contains("本地模型安装已暂停"));
    }

    #[test]
    fn imported_audio_task_references_the_selected_file_without_copying_it() {
        let root = std::env::temp_dir().join(format!(
            "snack-meeting-reference-import-{}",
            super::unix_millis()
        ));
        fs::create_dir_all(&root).unwrap();
        let source = root.join("产品周会.mp3");
        fs::write(&source, b"audio-data").unwrap();

        let task = imported_audio_task(&source).unwrap();
        let files = fs::read_dir(&root).unwrap().collect::<Vec<_>>();

        assert_eq!(
            task.audio_path.as_deref(),
            source.canonicalize().unwrap().to_str()
        );
        assert_eq!(task.audio_bytes, Some(10));
        assert!(!task.audio_file_owned);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].as_ref().unwrap().path(), source);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn transcript_title_rename_never_renames_the_audio_file() {
        let root =
            std::env::temp_dir().join(format!("snack-transcript-title-{}", super::unix_millis()));
        fs::create_dir_all(&root).unwrap();
        let audio_path = root.join("recording.wav");
        let transcript_path = root.join("before.txt");
        let store = super::MeetingStore::for_test(root.join("state"), root.clone());
        fs::write(&audio_path, b"audio").unwrap();
        fs::write(&transcript_path, b"transcript").unwrap();
        let mut task = MeetingTask::new("rec-title".to_string(), "zh".to_string());
        task.state = TaskState::TranscriptReady;
        task.audio_path = Some(audio_path.to_string_lossy().into_owned());
        task.transcript_path = Some(transcript_path.to_string_lossy().into_owned());
        store.save_task(&task).unwrap();

        let guard = super::state::lock_transcript_file_changes();
        rename_transcript_text_file(&mut task, "after.txt").unwrap();
        // A concurrent history poll must wait until the new path is persisted.
        let scanner = store.clone_for_task();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (finished_tx, finished_rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            finished_tx.send(scanner.load_task_records()).unwrap();
        });
        started_rx.recv().unwrap();
        assert!(matches!(finished_rx.recv_timeout(std::time::Duration::from_millis(20)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)));
        store.save_task_progress(&task).unwrap();
        drop(guard);
        let records = finished_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
        reader.join().unwrap();

        assert_eq!(records.len(), 1);
        assert_eq!(records[0].transcript_path, task.transcript_path);
        assert_eq!(store.load_task().unwrap().transcript_path, task.transcript_path);
        assert_eq!(fs::read(&audio_path).unwrap(), b"audio");
        assert!(!transcript_path.exists());
        assert_eq!(fs::read(root.join("after.txt")).unwrap(), b"transcript");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn snapshot_removes_deleted_transcript_history_and_current_pointer_together() {
        let root = std::env::temp_dir().join(format!(
            "snack-deleted-transcript-snapshot-{}", super::unix_millis()
        ));
        let store = super::MeetingStore::for_test(root.join("state"), root.join("recordings"));
        let mut task = MeetingTask::new("deleted".into(), "zh".into());
        task.state = TaskState::TranscriptReady;
        task.transcript_path = Some(root.join("missing.txt").to_string_lossy().into_owned());
        store.save_task(&task).unwrap();

        let snapshot = super::build_snapshot(&store);

        assert!(snapshot.tasks.is_empty());
        assert!(snapshot.task.is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn mislabeled_txt_recording_is_recovered_as_wav() {
        let root =
            std::env::temp_dir().join(format!("snack-txt-audio-recovery-{}", super::unix_millis()));
        fs::create_dir_all(&root).unwrap();
        let source = root.join("产品周会.txt");
        let mut writer = WavWriter::create(&source).unwrap();
        writer.write_samples(&vec![120; 16_000]).unwrap();
        writer.finalize().unwrap();

        let (recovered, duration_ms, audio_bytes) =
            recover_txt_audio_file(&source, "rec-recovered").unwrap();

        assert_eq!(recovered, root.join("产品周会.wav"));
        assert_eq!(duration_ms, 1_000);
        assert_eq!(audio_bytes, fs::metadata(&recovered).unwrap().len());
        assert!(crate::meeting::audio::read_wav_i16(&recovered).is_ok());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn transcription_can_pause_resume_and_reject_completed_tasks() {
        assert_eq!(
            next_transcription_pause_state(TaskState::TranscribingLocal, true).unwrap(),
            TaskState::TranscriptionPaused
        );
        assert_eq!(
            next_transcription_pause_state(TaskState::TranscriptionPaused, false).unwrap(),
            TaskState::TranscribingLocal
        );
        assert!(next_transcription_pause_state(TaskState::TranscriptReady, true).is_err());
    }

    #[test]
    fn meeting_notification_accepts_only_numeric_session_ids() {
        assert!(is_valid_session_id("343806935252082688"));
        assert!(!is_valid_session_id(""));
        assert!(!is_valid_session_id("session-1"));
        assert!(!is_valid_session_id("123456789012345678901"));
    }

    #[test]
    fn recording_projects_are_trimmed_and_deduplicated() {
        let projects = normalize_recording_projects(vec![
            super::overlay::RecordingProjectOption {
                project_id: " 101 ".to_string(),
                project_name: " 产品项目 ".to_string(),
            },
            super::overlay::RecordingProjectOption {
                project_id: "101".to_string(),
                project_name: "重复项目".to_string(),
            },
        ])
        .unwrap();

        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].project_id, "101");
        assert_eq!(projects[0].project_name, "产品项目");
    }

    #[test]
    fn recording_projects_accept_an_empty_list() {
        assert!(normalize_recording_projects(Vec::new()).unwrap().is_empty());
    }

    #[test]
    fn recording_projects_reject_invalid_identity_or_name() {
        let invalid_id = vec![super::overlay::RecordingProjectOption {
            project_id: "project-1".to_string(),
            project_name: "产品项目".to_string(),
        }];
        let missing_name = vec![super::overlay::RecordingProjectOption {
            project_id: "101".to_string(),
            project_name: "  ".to_string(),
        }];

        assert!(normalize_recording_projects(invalid_id).is_err());
        assert!(normalize_recording_projects(missing_name).is_err());
    }

    #[test]
    fn known_version_polling_cleans_up_record_after_external_transcript_deletion() {
        let root = std::env::temp_dir().join(format!(
            "snack-meeting-poll-delete-{}",
            super::unix_millis()
        ));
        let state_root = root.join("state");
        let recordings_root = root.join("recordings");
        fs::create_dir_all(&state_root).unwrap();
        fs::create_dir_all(&recordings_root).unwrap();
        let store = super::MeetingStore::for_test(state_root, recordings_root.clone());

        let transcript_file = recordings_root.join("meeting-transcript.txt");
        fs::write(&transcript_file, "meeting transcript body").unwrap();

        let mut task = MeetingTask::new("poll-del-rec".to_string(), "zh".to_string());
        task.state = TaskState::TranscriptReady;
        task.transcript_path = Some(transcript_file.to_string_lossy().into_owned());
        store.save_task(&task).unwrap();

        // Initial poll returns the task and its snapshot version.
        let initial = super::resolve_snapshot_for_store(&store, None).expect("initial snapshot");
        assert_eq!(initial.tasks.len(), 1);
        assert_eq!(initial.tasks[0].recording_id, "poll-del-rec");

        // Subsequent poll with known_version short-circuits when unchanged.
        assert!(
            super::resolve_snapshot_for_store(&store, Some(initial.snapshot_version)).is_none()
        );

        // User deletes the exported transcript file in Finder/Explorer.
        fs::remove_file(&transcript_file).unwrap();

        // Next poll with the same known_version must detect the deletion,
        // clean up the stale record, and return a fresh snapshot version.
        let after_delete =
            super::resolve_snapshot_for_store(&store, Some(initial.snapshot_version))
                .expect("poll must refresh after external transcript deletion");
        assert!(after_delete.tasks.is_empty());
        assert!(after_delete.task.is_none());
        assert_ne!(after_delete.snapshot_version, initial.snapshot_version);

        // Following poll with the updated version settles cleanly with None.
        assert!(
            super::resolve_snapshot_for_store(&store, Some(after_delete.snapshot_version))
                .is_none()
        );

        fs::remove_dir_all(root).unwrap();
    }
}
