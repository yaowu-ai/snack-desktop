use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use futures_util::future::{select, Either};
use futures_util::StreamExt;
use minisign_verify::{PublicKey, Signature};
use reqwest::header::{HeaderValue, ACCEPT};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_updater::{Update, UpdaterExt};
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::sync::{watch, Notify};

use super::protocol::{
    BridgeUpdateProgress, BridgeUpdateSnapshot, BridgeUpdateStage, BRIDGE_UPDATE_PROGRESS_EVENT,
};

/// After all blockers clear, wait briefly so chained tasks (e.g. recording ->
/// transcription -> automatic notes or asset upload) can claim the queue before
/// the app restarts.
const QUIET_SETTLE_DURATION: Duration = Duration::from_millis(1500);
const SETTLE_POLL_INTERVAL: Duration = Duration::from_millis(250);
const QUEUE_POLL_INTERVAL: Duration = Duration::from_secs(1);

const DEFAULT_PREFETCH_RATE_LIMIT_BPS: u64 = 512 * 1024;
const MIN_PREFETCH_RATE_LIMIT_BPS: u64 = 32 * 1024;
const RATE_LIMIT_WINDOW_RESET: Duration = Duration::from_secs(2);
const PREFETCH_BLOCKER_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const DOWNLOAD_PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(100);
const STAGING_WRITE_BUFFER_BYTES: usize = 256 * 1024;
const VERIFY_STREAM_BUFFER_BYTES: usize = 64 * 1024;
/// Upper bound on an update package read into memory for `tauri_plugin_updater::Update::install`.
const MAX_UPDATE_PACKAGE_BYTES: u64 = 1024 * 1024 * 1024;
const UPDATER_USER_AGENT: &str = concat!("snack-desktop-updater/", env!("CARGO_PKG_VERSION"));

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PrefetchUpdateRequest {
    #[serde(default)]
    pub(crate) version: Option<String>,
    #[serde(default)]
    pub(crate) rate_limit_bytes_per_sec: Option<u64>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PrefetchUpdateResponse {
    pub(crate) status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdaterPluginConfig {
    #[serde(default)]
    pubkey: String,
    #[serde(default)]
    dangerous_accept_invalid_certs: bool,
    #[serde(default)]
    dangerous_accept_invalid_hostnames: bool,
}

enum StagedPayload {
    File(tempfile::NamedTempFile),
}

impl StagedPayload {
    async fn read_bytes(&self) -> Result<Vec<u8>, String> {
        match self {
            Self::File(file) => {
                let metadata = tokio::fs::metadata(file.path())
                    .await
                    .map_err(|error| format!("failed to stat staged update file: {error}"))?;
                validate_update_package_size(metadata.len())?;
                tokio::fs::read(file.path())
                    .await
                    .map_err(|error| format!("failed to read staged update file: {error}"))
            }
        }
    }
}

struct StagedUpdate {
    update: Update,
    payload: StagedPayload,
}

/// Shared runtime controls for an in-flight download, allowing a silent,
/// rate-limited background prefetch to be seamlessly promoted to an
/// unthrottled foreground update without restarting the HTTP stream.
struct DownloadControl {
    /// 0 = unlimited (full speed); > 0 = max bytes/sec.
    rate_limit_bps: AtomicU64,
    /// Whether progress events should be emitted to the Web UI.
    emit_progress: AtomicBool,
    /// Set once the user explicitly clicks update; prevents aborting on blockers.
    promoted: AtomicBool,
    downloaded_bytes: AtomicU64,
    /// 0 = unknown content length.
    total_bytes: AtomicU64,
    verifying: AtomicBool,
    wake: Notify,
}

impl DownloadControl {
    fn new_prefetch(rate_limit_bps: u64) -> Self {
        Self {
            rate_limit_bps: AtomicU64::new(normalize_prefetch_rate_limit(rate_limit_bps)),
            emit_progress: AtomicBool::new(false),
            promoted: AtomicBool::new(false),
            downloaded_bytes: AtomicU64::new(0),
            total_bytes: AtomicU64::new(0),
            verifying: AtomicBool::new(false),
            wake: Notify::new(),
        }
    }

    fn new_foreground() -> Self {
        Self {
            rate_limit_bps: AtomicU64::new(0),
            emit_progress: AtomicBool::new(true),
            promoted: AtomicBool::new(true),
            downloaded_bytes: AtomicU64::new(0),
            total_bytes: AtomicU64::new(0),
            verifying: AtomicBool::new(false),
            wake: Notify::new(),
        }
    }

    fn promote_to_foreground(&self) {
        self.promoted.store(true, Ordering::Release);
        self.rate_limit_bps.store(0, Ordering::Release);
        self.emit_progress.store(true, Ordering::Release);
        self.wake.notify_waiters();
    }

    fn unthrottle_silently(&self) {
        self.promoted.store(true, Ordering::Release);
        self.rate_limit_bps.store(0, Ordering::Release);
        self.wake.notify_waiters();
    }

    fn rate_limit_bps(&self) -> u64 {
        self.rate_limit_bps.load(Ordering::Acquire)
    }

    fn should_emit_progress(&self) -> bool {
        self.emit_progress.load(Ordering::Acquire)
    }

    fn is_promoted(&self) -> bool {
        self.promoted.load(Ordering::Acquire)
    }

    fn is_verifying(&self) -> bool {
        self.verifying.load(Ordering::Acquire)
    }

    fn progress_snapshot(&self) -> (u64, Option<u64>) {
        let downloaded = self.downloaded_bytes.load(Ordering::Acquire);
        let total = self.total_bytes.load(Ordering::Acquire);
        (downloaded, (total > 0).then_some(total))
    }
}

struct BlockerCheckThrottle {
    interval: Duration,
    last_checked: Option<Instant>,
}

impl BlockerCheckThrottle {
    fn new(interval: Duration) -> Self {
        Self {
            interval,
            last_checked: None,
        }
    }

    fn should_check_at(&mut self, now: Instant) -> bool {
        match self.last_checked {
            Some(previous) if now.saturating_duration_since(previous) < self.interval => false,
            _ => {
                self.last_checked = Some(now);
                true
            }
        }
    }
}

struct RateLimiter {
    window_start: Instant,
    bytes_in_window: u64,
}

impl RateLimiter {
    fn new() -> Self {
        Self {
            window_start: Instant::now(),
            bytes_in_window: 0,
        }
    }

    async fn throttle(&mut self, chunk_len: usize, control: &DownloadControl) {
        let limit = control.rate_limit_bps();
        if limit == 0 || chunk_len == 0 {
            return;
        }

        self.bytes_in_window = self.bytes_in_window.saturating_add(chunk_len as u64);
        let expected = Duration::from_secs_f64(self.bytes_in_window as f64 / limit as f64);
        let elapsed = self.window_start.elapsed();

        if expected > elapsed {
            let delay = expected - elapsed;
            let notified = control.wake.notified();
            if control.rate_limit_bps() == 0 {
                return;
            }
            let _ = tokio::time::timeout(delay, notified).await;
        } else if elapsed >= RATE_LIMIT_WINDOW_RESET {
            self.window_start = Instant::now();
            self.bytes_in_window = 0;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PrefetchOutcome {
    Staged(String),
    NoUpdate,
    Aborted,
    Failed(String),
}

struct ActivePrefetch {
    version: Option<String>,
    control: Arc<DownloadControl>,
    done_rx: watch::Receiver<Option<PrefetchOutcome>>,
}

struct CoordinatorInner {
    snapshot: BridgeUpdateSnapshot,
    worker_running: bool,
    staged_update: Option<StagedUpdate>,
    active_prefetch: Option<ActivePrefetch>,
}

pub(crate) struct BridgeUpdateCoordinator {
    inner: Mutex<CoordinatorInner>,
    notify: Arc<Notify>,
}

pub(crate) enum StartUpdateResult {
    Updating(Option<String>),
    Queued {
        version: Option<String>,
        message: String,
    },
    Unsupported,
    #[allow(dead_code)]
    Busy(String),
    Failed(String),
}

enum EnqueueAction {
    AlreadyUpdating(Option<String>),
    AlreadyQueued {
        version: Option<String>,
        message: String,
        message_changed: bool,
    },
    SpawnQueuedWorker {
        version: Option<String>,
        message: String,
    },
    InstallStaged {
        version: Option<String>,
    },
    AttachPrefetch {
        version: Option<String>,
        control: Arc<DownloadControl>,
        done_rx: watch::Receiver<Option<PrefetchOutcome>>,
    },
    CheckNow,
}

enum PrefetchAction {
    Busy,
    AlreadyReady(String),
    AlreadyDownloading(Option<String>),
    Start {
        control: Arc<DownloadControl>,
        done_tx: watch::Sender<Option<PrefetchOutcome>>,
    },
}

enum WorkerStart {
    InitialUpdate(Update),
    AttachPrefetch {
        control: Arc<DownloadControl>,
        done_rx: watch::Receiver<Option<PrefetchOutcome>>,
    },
    QueuedOrStaged,
}

enum InstallOutcome {
    Deferred(StagedUpdate, String),
    Failed(String),
}

enum DownloadOutcome {
    Completed(StagedPayload),
    Aborted,
    Failed(String),
}

struct WorkerGuard {
    app: AppHandle,
}

impl WorkerGuard {
    fn new(app: AppHandle) -> Self {
        Self { app }
    }
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        if let Some(coordinator) = self.app.try_state::<BridgeUpdateCoordinator>() {
            coordinator.mark_worker_stopped();
        }
    }
}

struct PrefetchGuard {
    app: AppHandle,
    done_tx: Option<watch::Sender<Option<PrefetchOutcome>>>,
}

impl PrefetchGuard {
    fn new(app: AppHandle, done_tx: watch::Sender<Option<PrefetchOutcome>>) -> Self {
        Self {
            app,
            done_tx: Some(done_tx),
        }
    }

    fn finish(&mut self, outcome: PrefetchOutcome) {
        if let Some(coordinator) = self.app.try_state::<BridgeUpdateCoordinator>() {
            coordinator.clear_active_prefetch();
        }
        if let Some(tx) = self.done_tx.take() {
            let _ = tx.send(Some(outcome));
        }
    }
}

impl Drop for PrefetchGuard {
    fn drop(&mut self) {
        if let Some(coordinator) = self.app.try_state::<BridgeUpdateCoordinator>() {
            coordinator.clear_active_prefetch();
        }
        if let Some(tx) = self.done_tx.take() {
            let _ = tx.send(Some(PrefetchOutcome::Aborted));
        }
    }
}

impl BridgeUpdateCoordinator {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(CoordinatorInner {
                snapshot: idle_snapshot(),
                worker_running: false,
                staged_update: None,
                active_prefetch: None,
            }),
            notify: Arc::new(Notify::new()),
        }
    }

    pub(crate) fn snapshot(&self) -> BridgeUpdateSnapshot {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .snapshot
            .clone()
    }

    pub(crate) fn notify(&self) {
        self.notify.notify_one();
    }

    fn notifier(&self) -> Arc<Notify> {
        Arc::clone(&self.notify)
    }

    fn begin_prefetch(&self, expected_version: Option<&str>, rate_limit_bps: u64) -> PrefetchAction {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let stage = inner.snapshot.stage;

        if is_actively_updating(stage) || stage == BridgeUpdateStage::Queued || inner.worker_running
        {
            return PrefetchAction::Busy;
        }

        if let Some(staged) = inner.staged_update.as_ref() {
            let version_matches = expected_version
                .map(|expected| expected == staged.update.version)
                .unwrap_or(true);
            if version_matches {
                return PrefetchAction::AlreadyReady(staged.update.version.clone());
            }
            // Server announced a newer/different version than what we staged earlier.
            inner.staged_update = None;
        }

        if let Some(active) = inner.active_prefetch.as_ref() {
            return PrefetchAction::AlreadyDownloading(active.version.clone());
        }

        let control = Arc::new(DownloadControl::new_prefetch(rate_limit_bps));
        let (done_tx, done_rx) = watch::channel(None);
        inner.active_prefetch = Some(ActivePrefetch {
            version: expected_version.map(str::to_string),
            control: Arc::clone(&control),
            done_rx,
        });

        PrefetchAction::Start { control, done_tx }
    }

    fn set_prefetch_version(&self, version: &str) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(active) = inner.active_prefetch.as_mut() {
            active.version = Some(version.to_string());
        }
    }

    fn staged_version(&self) -> Option<String> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .staged_update
            .as_ref()
            .map(|staged| staged.update.version.clone())
    }

    fn store_staged_silent(&self, staged: StagedUpdate) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.staged_update = Some(staged);
    }

    fn clear_active_prefetch(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.active_prefetch = None;
    }

    fn attach_active_prefetch(
        &self,
    ) -> Option<(
        Option<String>,
        Arc<DownloadControl>,
        watch::Receiver<Option<PrefetchOutcome>>,
    )> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.active_prefetch.as_ref().map(|active| {
            (
                active.version.clone(),
                Arc::clone(&active.control),
                active.done_rx.clone(),
            )
        })
    }

    fn enqueue(&self, blocker: Option<String>) -> EnqueueAction {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let stage = inner.snapshot.stage;

        if is_actively_updating(stage) {
            return EnqueueAction::AlreadyUpdating(inner.snapshot.version.clone());
        }

        if stage == BridgeUpdateStage::Queued {
            if let Some(reason) = blocker {
                let message_changed = inner.snapshot.message.as_deref() != Some(reason.as_str());
                inner.snapshot.message = Some(reason.clone());
                let version = inner.snapshot.version.clone();
                if let Some(active) = inner.active_prefetch.as_ref() {
                    active.control.unthrottle_silently();
                }
                if !inner.worker_running {
                    inner.worker_running = true;
                    return EnqueueAction::SpawnQueuedWorker {
                        version,
                        message: reason,
                    };
                }
                return EnqueueAction::AlreadyQueued {
                    version,
                    message: reason,
                    message_changed,
                };
            }
            let version = inner.snapshot.version.clone();
            if inner.worker_running {
                return EnqueueAction::AlreadyUpdating(version);
            }
            inner.worker_running = true;
            if inner.staged_update.is_some() {
                inner.snapshot = stage_snapshot(BridgeUpdateStage::Installing, version.clone(), None);
                return EnqueueAction::InstallStaged { version };
            }
            if let Some(active) = inner.active_prefetch.as_ref() {
                let prefetch_version = active.version.clone().or(version);
                let control = Arc::clone(&active.control);
                let done_rx = active.done_rx.clone();
                control.promote_to_foreground();
                let initial_stage = initial_stage_for_prefetch(&control, prefetch_version.is_some());
                inner.snapshot = stage_snapshot(initial_stage, prefetch_version.clone(), None);
                return EnqueueAction::AttachPrefetch {
                    version: prefetch_version,
                    control,
                    done_rx,
                };
            }
            inner.snapshot = stage_snapshot(BridgeUpdateStage::Checking, None, None);
            return EnqueueAction::CheckNow;
        }

        // Idle or Error: start fresh, attach to an in-flight prefetch, install staged, or enter the idempotent queue.
        if let Some(reason) = blocker {
            if let Some(active) = inner.active_prefetch.as_ref() {
                active.control.unthrottle_silently();
            }
            let version = inner
                .staged_update
                .as_ref()
                .map(|staged| staged.update.version.clone())
                .or_else(|| {
                    inner
                        .active_prefetch
                        .as_ref()
                        .and_then(|active| active.version.clone())
                });
            inner.snapshot =
                stage_snapshot(BridgeUpdateStage::Queued, version.clone(), Some(reason.clone()));
            inner.worker_running = true;
            return EnqueueAction::SpawnQueuedWorker {
                version,
                message: reason,
            };
        }

        inner.worker_running = true;
        if let Some(staged) = inner.staged_update.as_ref() {
            let version = Some(staged.update.version.clone());
            inner.snapshot = stage_snapshot(BridgeUpdateStage::Installing, version.clone(), None);
            return EnqueueAction::InstallStaged { version };
        }
        if let Some(active) = inner.active_prefetch.as_ref() {
            let version = active.version.clone();
            let control = Arc::clone(&active.control);
            let done_rx = active.done_rx.clone();
            control.promote_to_foreground();
            let initial_stage = initial_stage_for_prefetch(&control, version.is_some());
            inner.snapshot = stage_snapshot(initial_stage, version.clone(), None);
            return EnqueueAction::AttachPrefetch {
                version,
                control,
                done_rx,
            };
        }
        inner.snapshot = stage_snapshot(BridgeUpdateStage::Checking, None, None);
        EnqueueAction::CheckNow
    }

    fn set_stage(
        &self,
        stage: BridgeUpdateStage,
        version: Option<String>,
        message: Option<String>,
    ) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.snapshot = stage_snapshot(stage, version, message);
    }

    fn set_error(&self, version: Option<String>, error: String) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.snapshot = BridgeUpdateSnapshot {
            stage: BridgeUpdateStage::Error,
            version,
            error: Some(error),
            message: None,
        };
    }

    fn update_queued_message(&self, reason: &str) -> Option<BridgeUpdateSnapshot> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.snapshot.stage != BridgeUpdateStage::Queued {
            return None;
        }
        if inner.snapshot.message.as_deref() == Some(reason) {
            return None;
        }
        inner.snapshot.message = Some(reason.to_string());
        Some(inner.snapshot.clone())
    }

    fn store_staged_and_queue(
        &self,
        staged: StagedUpdate,
        reason: String,
    ) -> BridgeUpdateSnapshot {
        let version = Some(staged.update.version.clone());
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.staged_update = Some(staged);
        inner.snapshot = stage_snapshot(BridgeUpdateStage::Queued, version, Some(reason));
        inner.snapshot.clone()
    }

    fn take_staged_update(&self) -> Option<StagedUpdate> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .staged_update
            .take()
    }

    fn mark_worker_stopped(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.worker_running = false;
    }
}

pub(crate) fn desktop_update_block_reason(app: &AppHandle) -> Option<String> {
    if let Some(queue) = app.try_state::<crate::task_queue::TaskQueue>() {
        return queue.current_blocker();
    }
    if let Some(reason) = crate::meeting::desktop_update_block_reason(app) {
        return Some(reason);
    }
    if crate::download::has_active_downloads() {
        return Some(crate::task_queue::DOWNLOAD_BLOCK_REASON.to_string());
    }
    if crate::chat_video::has_active_job() {
        return Some(crate::task_queue::CHAT_VIDEO_BLOCK_REASON.to_string());
    }
    None
}

pub(crate) fn start_prefetch(
    app: &AppHandle,
    request: PrefetchUpdateRequest,
) -> PrefetchUpdateResponse {
    let expected_version = request
        .version
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);

    if let Some(reason) = desktop_update_block_reason(app) {
        return PrefetchUpdateResponse {
            status: "deferred",
            version: expected_version,
            reason: Some(reason),
        };
    }

    let rate_limit_bps = normalize_prefetch_rate_limit(
        request
            .rate_limit_bytes_per_sec
            .unwrap_or(DEFAULT_PREFETCH_RATE_LIMIT_BPS),
    );
    let coordinator = app.state::<BridgeUpdateCoordinator>();

    match coordinator.begin_prefetch(expected_version.as_deref(), rate_limit_bps) {
        PrefetchAction::Busy => PrefetchUpdateResponse {
            status: "busy",
            version: expected_version,
            reason: None,
        },
        PrefetchAction::AlreadyReady(version) => PrefetchUpdateResponse {
            status: "ready",
            version: Some(version),
            reason: None,
        },
        PrefetchAction::AlreadyDownloading(version) => PrefetchUpdateResponse {
            status: "downloading",
            version: version.or(expected_version),
            reason: None,
        },
        PrefetchAction::Start { control, done_tx } => {
            crate::logging::write_app_log(
                app,
                "info",
                "bridge.updater",
                "Starting background throttled update prefetch",
                Some(&serde_json::json!({
                    "expectedVersion": expected_version,
                    "rateLimitBytesPerSec": rate_limit_bps,
                })),
            );
            let task_app = app.clone();
            tauri::async_runtime::spawn(async move {
                run_prefetch_worker(task_app, control, done_tx).await;
            });
            PrefetchUpdateResponse {
                status: "started",
                version: expected_version,
                reason: None,
            }
        }
    }
}

pub(crate) async fn start_update(app: &AppHandle) -> StartUpdateResult {
    let blocker = desktop_update_block_reason(app);
    let coordinator = app.state::<BridgeUpdateCoordinator>();

    match coordinator.enqueue(blocker) {
        EnqueueAction::AlreadyUpdating(version) => {
            coordinator.notify();
            StartUpdateResult::Updating(version)
        }
        EnqueueAction::AlreadyQueued {
            version,
            message,
            message_changed,
        } => {
            if message_changed {
                emit_queued_progress(app, version.as_deref(), &message);
            }
            coordinator.notify();
            StartUpdateResult::Queued { version, message }
        }
        EnqueueAction::SpawnQueuedWorker { version, message } => {
            crate::logging::write_app_log(
                app,
                "info",
                "bridge.updater",
                "Desktop update queued behind active work",
                Some(&serde_json::json!({
                    "version": version,
                    "reason": message,
                })),
            );
            emit_queued_progress(app, version.as_deref(), &message);
            let guard = WorkerGuard::new(app.clone());
            schedule_update_worker(app, WorkerStart::QueuedOrStaged, guard);
            StartUpdateResult::Queued { version, message }
        }
        EnqueueAction::InstallStaged { version } => {
            crate::logging::write_app_log(
                app,
                "info",
                "bridge.updater",
                "Installing already-prefetched desktop update",
                Some(&serde_json::json!({ "version": version })),
            );
            let guard = WorkerGuard::new(app.clone());
            schedule_update_worker(app, WorkerStart::QueuedOrStaged, guard);
            StartUpdateResult::Updating(version)
        }
        EnqueueAction::AttachPrefetch {
            version,
            control,
            done_rx,
        } => {
            let (downloaded, total) = control.progress_snapshot();
            crate::logging::write_app_log(
                app,
                "info",
                "bridge.updater",
                "Promoted background update prefetch to unthrottled foreground download",
                Some(&serde_json::json!({
                    "version": version,
                    "downloadedBytes": downloaded,
                    "totalBytes": total,
                })),
            );
            emit_attached_prefetch_progress(app, version.as_deref(), &control);
            let guard = WorkerGuard::new(app.clone());
            schedule_update_worker(app, WorkerStart::AttachPrefetch { control, done_rx }, guard);
            StartUpdateResult::Updating(version)
        }
        EnqueueAction::CheckNow => {
            let guard = WorkerGuard::new(app.clone());
            match check_for_update(app).await {
                Ok(Some(update)) => start_install(app, update, guard),
                Ok(None) => {
                    coordinator.set_stage(BridgeUpdateStage::Idle, None, None);
                    StartUpdateResult::Unsupported
                }
                Err(error) => {
                    coordinator.set_error(None, error.clone());
                    StartUpdateResult::Failed(error)
                }
            }
        }
    }
}

async fn run_prefetch_worker(
    app: AppHandle,
    control: Arc<DownloadControl>,
    done_tx: watch::Sender<Option<PrefetchOutcome>>,
) {
    let mut guard = PrefetchGuard::new(app.clone(), done_tx);
    let coordinator = app.state::<BridgeUpdateCoordinator>();

    if !control.is_promoted() && desktop_update_block_reason(&app).is_some() {
        guard.finish(PrefetchOutcome::Aborted);
        return;
    }

    let update = match check_for_update(&app).await {
        Ok(Some(update)) => update,
        Ok(None) => {
            guard.finish(PrefetchOutcome::NoUpdate);
            return;
        }
        Err(error) => {
            crate::logging::write_app_log(
                &app,
                "warn",
                "bridge.updater",
                "Background update prefetch check failed",
                Some(&serde_json::json!({ "error": error })),
            );
            guard.finish(PrefetchOutcome::Failed(error));
            return;
        }
    };

    let version = update.version.clone();
    coordinator.set_prefetch_version(&version);

    if coordinator.staged_version().as_deref() == Some(version.as_str()) {
        guard.finish(PrefetchOutcome::Staged(version));
        return;
    }

    if control.should_emit_progress() {
        set_stage_and_emit(&app, BridgeUpdateStage::Downloading, &version, 0, None, None);
    }

    match download_update_with_control(&app, &update, &control).await {
        DownloadOutcome::Completed(payload) => {
            coordinator.store_staged_silent(StagedUpdate { update, payload });
            crate::logging::write_app_log(
                &app,
                "info",
                "bridge.updater",
                "Background update prefetch completed and verified",
                Some(&serde_json::json!({
                    "version": version,
                    "promoted": control.is_promoted(),
                })),
            );
            guard.finish(PrefetchOutcome::Staged(version));
            coordinator.notify();
        }
        DownloadOutcome::Aborted => {
            crate::logging::write_app_log(
                &app,
                "info",
                "bridge.updater",
                "Background update prefetch aborted because active work started",
                Some(&serde_json::json!({ "version": version })),
            );
            guard.finish(PrefetchOutcome::Aborted);
        }
        DownloadOutcome::Failed(error) => {
            crate::logging::write_app_log(
                &app,
                "warn",
                "bridge.updater",
                "Background update prefetch download failed",
                Some(&serde_json::json!({ "version": version, "error": error })),
            );
            guard.finish(PrefetchOutcome::Failed(error));
        }
    }
}

async fn check_for_update(app: &AppHandle) -> Result<Option<Update>, String> {
    app.updater()
        .map_err(|error| error.to_string())?
        .check()
        .await
        .map_err(|error| error.to_string())
}

fn schedule_update_worker(app: &AppHandle, start: WorkerStart, guard: WorkerGuard) {
    let task_app = app.clone();
    let job = crate::task_queue::QueuedTask::new("desktop-update", move || async move {
        run_update_worker(task_app, start, guard).await;
    })
    .with_priority(crate::task_queue::TaskPriority::Normal)
    .with_mode(crate::task_queue::ExecutionMode::Sequential);

    if let Some(queue) = app.try_state::<crate::task_queue::TaskQueue>() {
        let _ = queue.enqueue(job);
    } else {
        tauri::async_runtime::spawn((job.run)());
    }
}

fn start_install(app: &AppHandle, update: Update, guard: WorkerGuard) -> StartUpdateResult {
    let version = update.version.clone();
    set_stage_and_emit(app, BridgeUpdateStage::Downloading, &version, 0, None, None);
    schedule_update_worker(app, WorkerStart::InitialUpdate(update), guard);
    StartUpdateResult::Updating(Some(version))
}

async fn run_update_worker(app: AppHandle, start: WorkerStart, _guard: WorkerGuard) {
    let coordinator = app.state::<BridgeUpdateCoordinator>();
    let notify = coordinator.notifier();
    let mut initial_update = None;
    let mut attached_prefetch = None;

    match start {
        WorkerStart::InitialUpdate(update) => initial_update = Some(update),
        WorkerStart::AttachPrefetch { control, done_rx } => {
            attached_prefetch = Some((control, done_rx));
        }
        WorkerStart::QueuedOrStaged => {}
    }

    loop {
        if let Some((_control, done_rx)) = attached_prefetch.take() {
            match await_prefetch_outcome(done_rx).await {
                PrefetchOutcome::Staged(_) => {
                    if let Some(staged) = coordinator.take_staged_update() {
                        match install_staged_or_defer(&app, staged).await {
                            InstallOutcome::Deferred(staged, reason) => {
                                requeue_staged(&app, &coordinator, staged, reason);
                                continue;
                            }
                            InstallOutcome::Failed(error) => {
                                fail_update(&app, error);
                                return;
                            }
                        }
                    }
                }
                PrefetchOutcome::NoUpdate => {
                    coordinator.set_stage(BridgeUpdateStage::Idle, None, None);
                    emit_progress(&app, progress(BridgeUpdateStage::Idle, "", 0, None, None));
                    return;
                }
                PrefetchOutcome::Failed(error) => {
                    fail_update(&app, error);
                    return;
                }
                PrefetchOutcome::Aborted => {
                    // Fall through to fresh check + unthrottled download.
                }
            }
        }

        if let Some(update) = initial_update.take() {
            match download_and_try_install(&app, update).await {
                InstallOutcome::Deferred(staged, reason) => {
                    requeue_staged(&app, &coordinator, staged, reason);
                    continue;
                }
                InstallOutcome::Failed(error) => {
                    fail_update(&app, error);
                    return;
                }
            }
        }

        if let Some(queue) = app.try_state::<crate::task_queue::TaskQueue>() {
            let mut blocker_rx = queue.subscribe_blockers();
            crate::task_queue::await_idle_on_watch(
                &mut blocker_rx,
                QUIET_SETTLE_DURATION,
                |reason| {
                    if let Some(snapshot) = coordinator.update_queued_message(reason) {
                        emit_queued_progress(&app, snapshot.version.as_deref(), reason);
                    }
                },
            )
            .await;
        } else {
            wait_until_blockers_clear(
                &notify,
                || desktop_update_block_reason(&app),
                |reason| {
                    if let Some(snapshot) = coordinator.update_queued_message(reason) {
                        emit_queued_progress(&app, snapshot.version.as_deref(), reason);
                    }
                },
                QUIET_SETTLE_DURATION,
                QUEUE_POLL_INTERVAL,
            )
            .await;
        }

        if let Some((version, control, done_rx)) = coordinator.attach_active_prefetch() {
            control.promote_to_foreground();
            emit_attached_prefetch_progress(&app, version.as_deref(), &control);
            attached_prefetch = Some((control, done_rx));
            continue;
        }

        if let Some(staged) = coordinator.take_staged_update() {
            match install_staged_or_defer(&app, staged).await {
                InstallOutcome::Deferred(staged, reason) => {
                    requeue_staged(&app, &coordinator, staged, reason);
                    continue;
                }
                InstallOutcome::Failed(error) => {
                    fail_update(&app, error);
                    return;
                }
            }
        }

        set_stage_and_emit(&app, BridgeUpdateStage::Checking, "", 0, None, None);
        let update = match check_for_update(&app).await {
            Ok(Some(update)) => update,
            Ok(None) => {
                coordinator.set_stage(BridgeUpdateStage::Idle, None, None);
                emit_progress(&app, progress(BridgeUpdateStage::Idle, "", 0, None, None));
                return;
            }
            Err(error) => {
                fail_update(&app, error);
                return;
            }
        };

        let version = update.version.clone();
        set_stage_and_emit(&app, BridgeUpdateStage::Downloading, &version, 0, None, None);
        match download_and_try_install(&app, update).await {
            InstallOutcome::Deferred(staged, reason) => {
                requeue_staged(&app, &coordinator, staged, reason);
            }
            InstallOutcome::Failed(error) => {
                fail_update(&app, error);
                return;
            }
        }
    }
}

async fn await_prefetch_outcome(
    mut done_rx: watch::Receiver<Option<PrefetchOutcome>>,
) -> PrefetchOutcome {
    loop {
        if let Some(outcome) = done_rx.borrow().clone() {
            return outcome;
        }
        if done_rx.changed().await.is_err() {
            return done_rx
                .borrow()
                .clone()
                .unwrap_or(PrefetchOutcome::Aborted);
        }
    }
}

async fn download_and_try_install(app: &AppHandle, update: Update) -> InstallOutcome {
    let control = DownloadControl::new_foreground();
    match download_update_with_control(app, &update, &control).await {
        DownloadOutcome::Completed(payload) => {
            install_staged_or_defer(app, StagedUpdate { update, payload }).await
        }
        DownloadOutcome::Aborted => {
            InstallOutcome::Failed("desktop update download was interrupted".to_string())
        }
        DownloadOutcome::Failed(error) => InstallOutcome::Failed(error),
    }
}

async fn download_update_with_control(
    app: &AppHandle,
    update: &Update,
    control: &DownloadControl,
) -> DownloadOutcome {
    let plugin_config = read_updater_plugin_config(app);
    let client = match build_updater_http_client(update, &plugin_config) {
        Ok(client) => client,
        Err(error) => return DownloadOutcome::Failed(error),
    };

    let mut headers = update.headers.clone();
    if !headers.contains_key(ACCEPT) {
        headers.insert(ACCEPT, HeaderValue::from_static("application/octet-stream"));
    }

    let response = match client
        .get(update.download_url.clone())
        .headers(headers)
        .send()
        .await
    {
        Ok(response) => response,
        Err(error) => return DownloadOutcome::Failed(error.to_string()),
    };

    if !response.status().is_success() {
        return DownloadOutcome::Failed(format!(
            "Download request failed with status: {}",
            response.status()
        ));
    }

    let total_bytes = response.content_length();
    if let Some(total) = total_bytes {
        if let Err(error) = validate_update_package_size(total) {
            return DownloadOutcome::Failed(error);
        }
        control.total_bytes.store(total, Ordering::Release);
    }

    let staging_dir = resolve_staging_dir(app);
    let mut temp_file = match create_staging_tempfile(&staging_dir) {
        Ok(file) => file,
        Err(error) => return DownloadOutcome::Failed(error),
    };
    let mut async_file = match temp_file
        .reopen()
        .map(tokio::fs::File::from_std)
        .map(|file| BufWriter::with_capacity(STAGING_WRITE_BUFFER_BYTES, file))
        .map_err(|error| format!("failed to open staging file: {error}"))
    {
        Ok(file) => file,
        Err(error) => return DownloadOutcome::Failed(error),
    };

    let version = update.version.clone();
    let mut stream = response.bytes_stream();
    let mut downloaded_bytes = 0_u64;
    let mut rate_limiter = RateLimiter::new();
    let mut blocker_rx = app
        .try_state::<crate::task_queue::TaskQueue>()
        .map(|queue| queue.subscribe_blockers());
    let mut blocker_throttle = BlockerCheckThrottle::new(PREFETCH_BLOCKER_CHECK_INTERVAL);
    let mut last_emit = Instant::now()
        .checked_sub(DOWNLOAD_PROGRESS_EMIT_INTERVAL)
        .unwrap_or_else(Instant::now);

    loop {
        let maybe_chunk = match blocker_rx.as_mut() {
            Some(rx) if !control.is_promoted() => {
                if rx.borrow_and_update().is_some() {
                    return DownloadOutcome::Aborted;
                }
                let outcome = {
                    let next_chunk = std::pin::pin!(stream.next());
                    let changed = std::pin::pin!(rx.changed());
                    match select(next_chunk, changed).await {
                        Either::Left((chunk, _)) => Ok(chunk),
                        Either::Right((res, _)) => Err(res.is_ok()),
                    }
                };
                match outcome {
                    Ok(chunk) => chunk,
                    Err(changed_ok) => {
                        if changed_ok && !control.is_promoted() && rx.borrow().is_some() {
                            return DownloadOutcome::Aborted;
                        }
                        continue;
                    }
                }
            }
            _ => {
                if blocker_rx.is_none()
                    && !control.is_promoted()
                    && blocker_throttle.should_check_at(Instant::now())
                    && desktop_update_block_reason(app).is_some()
                {
                    return DownloadOutcome::Aborted;
                }
                stream.next().await
            }
        };

        let Some(chunk_result) = maybe_chunk else {
            break;
        };

        let chunk = match chunk_result {
            Ok(chunk) => chunk,
            Err(error) => return DownloadOutcome::Failed(error.to_string()),
        };

        let next_downloaded = downloaded_bytes.saturating_add(chunk.len() as u64);
        if let Err(error) = validate_update_package_size(next_downloaded) {
            return DownloadOutcome::Failed(error);
        }

        if let Err(error) = async_file.write_all(&chunk).await {
            return DownloadOutcome::Failed(format!("failed to write staged update: {error}"));
        }

        downloaded_bytes = next_downloaded;
        control
            .downloaded_bytes
            .store(downloaded_bytes, Ordering::Release);

        if control.should_emit_progress() && last_emit.elapsed() >= DOWNLOAD_PROGRESS_EMIT_INTERVAL
        {
            emit_download(app, &version, downloaded_bytes, total_bytes);
            last_emit = Instant::now();
        }

        match blocker_rx.as_mut() {
            Some(rx) if !control.is_promoted() => {
                let blocker_changed = {
                    let throttle = std::pin::pin!(rate_limiter.throttle(chunk.len(), control));
                    let changed = std::pin::pin!(rx.changed());
                    matches!(select(throttle, changed).await, Either::Right((Ok(()), _)))
                };
                if blocker_changed && !control.is_promoted() && rx.borrow().is_some() {
                    return DownloadOutcome::Aborted;
                }
            }
            _ => {
                rate_limiter.throttle(chunk.len(), control).await;
            }
        }
    }

    if let Err(error) = async_file.flush().await {
        return DownloadOutcome::Failed(format!("failed to flush staged update: {error}"));
    }
    drop(async_file);

    if control.should_emit_progress() {
        emit_download(app, &version, downloaded_bytes, total_bytes);
    }

    control.verifying.store(true, Ordering::Release);
    if control.should_emit_progress() {
        set_stage_and_emit(app, BridgeUpdateStage::Verifying, &version, 0, None, None);
    }

    let file_path = temp_file.path().to_path_buf();
    let signature = update.signature.clone();
    let pubkey = plugin_config.pubkey;
    let verify_result =
        tokio::task::spawn_blocking(move || verify_file_signature(&file_path, &signature, &pubkey))
            .await
            .map_err(|error| format!("signature verification task failed: {error}"))
            .and_then(|inner| inner);

    if let Err(error) = verify_result {
        return DownloadOutcome::Failed(error);
    }

    // Keep the verified NamedTempFile on disk (zero resident RAM while waiting for user click).
    let _ = &mut temp_file;
    DownloadOutcome::Completed(StagedPayload::File(temp_file))
}

async fn install_staged_or_defer(app: &AppHandle, staged: StagedUpdate) -> InstallOutcome {
    if let Some(reason) = desktop_update_block_reason(app) {
        return InstallOutcome::Deferred(staged, reason);
    }
    let version = staged.update.version.clone();
    set_stage_and_emit(app, BridgeUpdateStage::Installing, &version, 0, None, None);

    let bytes = match staged.payload.read_bytes().await {
        Ok(bytes) => bytes,
        Err(error) => return InstallOutcome::Failed(error),
    };

    let pubkey = read_updater_plugin_config(app).pubkey;
    let signature = staged.update.signature.clone();
    let verify_bytes = bytes;
    let verified = tokio::task::spawn_blocking(move || {
        verify_signature(&verify_bytes, &signature, &pubkey)?;
        Ok::<Vec<u8>, String>(verify_bytes)
    })
    .await
    .map_err(|error| format!("install verification task failed: {error}"))
    .and_then(|inner| inner);

    let bytes = match verified {
        Ok(bytes) => bytes,
        Err(error) => return InstallOutcome::Failed(error),
    };

    #[cfg(target_os = "macos")]
    let install_result = {
        let install_app = app.clone();
        let install_version = version.clone();
        tokio::task::spawn_blocking(move || {
            super::updater_macos::install_verified_archive(&install_app, &install_version, &bytes)
        })
        .await
        .map_err(|error| format!("macOS update installation task failed: {error}"))
        .and_then(|inner| inner)
    };

    #[cfg(not(target_os = "macos"))]
    let install_result = staged
        .update
        .install(&bytes)
        .map_err(|error| error.to_string());

    if let Err(error) = install_result {
        return InstallOutcome::Failed(error);
    }
    set_stage_and_emit(app, BridgeUpdateStage::Relaunching, &version, 0, None, None);
    app.restart();
}

fn read_updater_plugin_config(app: &AppHandle) -> UpdaterPluginConfig {
    app.config()
        .plugins
        .0
        .get("updater")
        .and_then(|value| serde_json::from_value::<UpdaterPluginConfig>(value.clone()).ok())
        .unwrap_or_default()
}

fn build_updater_http_client(
    update: &Update,
    plugin_config: &UpdaterPluginConfig,
) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder().user_agent(UPDATER_USER_AGENT);
    if plugin_config.dangerous_accept_invalid_certs {
        builder = builder.danger_accept_invalid_certs(true);
    }
    if plugin_config.dangerous_accept_invalid_hostnames {
        builder = builder.danger_accept_invalid_hostnames(true);
    }
    if let Some(timeout) = update.timeout {
        builder = builder.timeout(timeout);
    }
    if update.no_proxy {
        builder = builder.no_proxy();
    } else if let Some(ref proxy_url) = update.proxy {
        let proxy = reqwest::Proxy::all(proxy_url.as_str()).map_err(|error| error.to_string())?;
        builder = builder.proxy(proxy);
    }
    builder.build().map_err(|error| error.to_string())
}

fn resolve_staging_dir(app: &AppHandle) -> PathBuf {
    app.path()
        .app_cache_dir()
        .map(|dir| dir.join("updater-staging"))
        .unwrap_or_else(|_| std::env::temp_dir().join("snack-updater-staging"))
}

fn create_staging_tempfile(dir: &std::path::Path) -> Result<tempfile::NamedTempFile, String> {
    std::fs::create_dir_all(dir)
        .map_err(|error| format!("failed to create updater staging dir: {error}"))?;
    tempfile::Builder::new()
        .prefix("snack-update-")
        .tempfile_in(dir)
        .map_err(|error| format!("failed to create updater staging file: {error}"))
}

fn validate_update_package_size(bytes: u64) -> Result<(), String> {
    if bytes > MAX_UPDATE_PACKAGE_BYTES {
        return Err(format!(
            "update package size ({bytes} bytes) exceeds safety limit ({MAX_UPDATE_PACKAGE_BYTES} bytes)"
        ));
    }
    Ok(())
}

fn decode_pubkey_and_signature(
    release_signature: &str,
    pub_key: &str,
) -> Result<(PublicKey, Signature), String> {
    if pub_key.trim().is_empty() {
        return Err("updater public key is missing".to_string());
    }
    let pub_key_decoded = base64_to_string(pub_key)?;
    let public_key =
        PublicKey::decode(&pub_key_decoded).map_err(|error| format!("invalid pubkey: {error}"))?;
    let signature_decoded = base64_to_string(release_signature)?;
    let signature = Signature::decode(&signature_decoded)
        .map_err(|error| format!("invalid signature: {error}"))?;
    Ok((public_key, signature))
}

fn verify_file_signature(
    file_path: &Path,
    release_signature: &str,
    pub_key: &str,
) -> Result<(), String> {
    let (public_key, signature) = decode_pubkey_and_signature(release_signature, pub_key)?;
    let metadata = std::fs::metadata(file_path)
        .map_err(|error| format!("failed to stat staged update for verification: {error}"))?;
    validate_update_package_size(metadata.len())?;

    match public_key.verify_stream(&signature) {
        Ok(mut verifier) => {
            let mut file = std::fs::File::open(file_path).map_err(|error| {
                format!("failed to open staged update for verification: {error}")
            })?;
            let mut buffer = vec![0_u8; VERIFY_STREAM_BUFFER_BYTES];
            loop {
                let read = file.read(&mut buffer).map_err(|error| {
                    format!("failed to read staged update for verification: {error}")
                })?;
                if read == 0 {
                    break;
                }
                verifier.update(&buffer[..read]);
            }
            verifier
                .finalize()
                .map_err(|error| format!("signature verification failed: {error}"))
        }
        Err(minisign_verify::Error::UnsupportedLegacyMode) => {
            let bytes = std::fs::read(file_path).map_err(|error| {
                format!("failed to read staged update for verification: {error}")
            })?;
            public_key
                .verify(&bytes, &signature, true)
                .map_err(|error| format!("signature verification failed: {error}"))
        }
        Err(error) => Err(format!("signature verification failed: {error}")),
    }
}

fn verify_signature(data: &[u8], release_signature: &str, pub_key: &str) -> Result<(), String> {
    let (public_key, signature) = decode_pubkey_and_signature(release_signature, pub_key)?;
    public_key
        .verify(data, &signature, true)
        .map_err(|error| format!("signature verification failed: {error}"))
}

fn base64_to_string(base64_string: &str) -> Result<String, String> {
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(base64_string)
        .map_err(|error| format!("failed to decode base64: {error}"))?;
    String::from_utf8(decoded).map_err(|error| format!("decoded base64 is not UTF-8: {error}"))
}

fn normalize_prefetch_rate_limit(bytes_per_sec: u64) -> u64 {
    if bytes_per_sec == 0 {
        return DEFAULT_PREFETCH_RATE_LIMIT_BPS;
    }
    bytes_per_sec.max(MIN_PREFETCH_RATE_LIMIT_BPS)
}

fn initial_stage_for_prefetch(control: &DownloadControl, has_version: bool) -> BridgeUpdateStage {
    if control.is_verifying() {
        BridgeUpdateStage::Verifying
    } else if has_version {
        BridgeUpdateStage::Downloading
    } else {
        BridgeUpdateStage::Checking
    }
}

fn emit_attached_prefetch_progress(
    app: &AppHandle,
    version: Option<&str>,
    control: &DownloadControl,
) {
    let version_str = version.unwrap_or_default();
    if control.is_verifying() {
        set_stage_and_emit(
            app,
            BridgeUpdateStage::Verifying,
            version_str,
            0,
            None,
            None,
        );
        return;
    }
    let (downloaded, total) = control.progress_snapshot();
    if !version_str.is_empty() {
        app.state::<BridgeUpdateCoordinator>().set_stage(
            BridgeUpdateStage::Downloading,
            Some(version_str.to_string()),
            None,
        );
        emit_download(app, version_str, downloaded, total);
    } else {
        set_stage_and_emit(app, BridgeUpdateStage::Checking, "", 0, None, None);
    }
}

fn requeue_staged(
    app: &AppHandle,
    coordinator: &BridgeUpdateCoordinator,
    staged: StagedUpdate,
    reason: String,
) {
    let snapshot = coordinator.store_staged_and_queue(staged, reason.clone());
    crate::logging::write_app_log(
        app,
        "info",
        "bridge.updater",
        "Desktop update install deferred behind active work",
        Some(&serde_json::json!({
            "version": snapshot.version,
            "reason": reason,
        })),
    );
    emit_queued_progress(app, snapshot.version.as_deref(), &reason);
}

async fn wait_until_blockers_clear<FCheck, FReason>(
    notify: &Notify,
    mut check_blocker: FCheck,
    mut on_reason_changed: FReason,
    settle_duration: Duration,
    poll_interval: Duration,
) where
    FCheck: FnMut() -> Option<String>,
    FReason: FnMut(&str),
{
    let mut saw_blocker = false;
    let mut cleared_since: Option<Instant> = None;

    loop {
        // Register the wake future before checking so concurrent notifications are never missed.
        let notified = notify.notified();
        if let Some(reason) = check_blocker() {
            saw_blocker = true;
            cleared_since = None;
            on_reason_changed(&reason);
            let _ = tokio::time::timeout(poll_interval, notified).await;
            continue;
        }

        if !saw_blocker || settle_duration.is_zero() {
            return;
        }

        let start = *cleared_since.get_or_insert_with(Instant::now);
        let Some(remaining) = settle_duration.checked_sub(start.elapsed()) else {
            return;
        };
        if remaining.is_zero() {
            return;
        }
        let step = remaining.min(SETTLE_POLL_INTERVAL);
        let _ = tokio::time::timeout(step, notified).await;
    }
}

fn emit_download(app: &AppHandle, version: &str, downloaded: u64, total: Option<u64>) {
    let percent = total.and_then(|size| calculate_percent(downloaded, size));
    emit_progress(
        app,
        BridgeUpdateProgress {
            stage: BridgeUpdateStage::Downloading,
            version: version.to_string(),
            downloaded_bytes: Some(downloaded),
            total_bytes: total,
            percent,
            error: None,
            message: None,
        },
    );
}

fn emit_queued_progress(app: &AppHandle, version: Option<&str>, message: &str) {
    emit_progress(
        app,
        progress(
            BridgeUpdateStage::Queued,
            version.unwrap_or_default(),
            0,
            None,
            Some(message.to_string()),
        ),
    );
}

fn set_stage_and_emit(
    app: &AppHandle,
    stage: BridgeUpdateStage,
    version: &str,
    downloaded_bytes: u64,
    total_bytes: Option<u64>,
    message: Option<String>,
) {
    let stored_version = (!version.is_empty()).then(|| version.to_string());
    app.state::<BridgeUpdateCoordinator>()
        .set_stage(stage, stored_version, message.clone());
    emit_progress(
        app,
        progress(stage, version, downloaded_bytes, total_bytes, message),
    );
}

fn fail_update(app: &AppHandle, error: String) {
    let coordinator = app.state::<BridgeUpdateCoordinator>();
    let version = coordinator.snapshot().version;
    coordinator.set_error(version.clone(), error.clone());
    crate::logging::write_app_log(
        app,
        "error",
        "bridge.updater",
        "Bridge-triggered desktop update failed",
        Some(&serde_json::json!({ "error": error, "version": version.clone() })),
    );
    let mut payload = progress(
        BridgeUpdateStage::Error,
        version.as_deref().unwrap_or_default(),
        0,
        None,
        None,
    );
    payload.error = Some(error);
    emit_progress(app, payload);
}

fn emit_progress(app: &AppHandle, payload: BridgeUpdateProgress) {
    let _ = app.emit(BRIDGE_UPDATE_PROGRESS_EVENT, payload);
}

fn progress(
    stage: BridgeUpdateStage,
    version: &str,
    downloaded_bytes: u64,
    total_bytes: Option<u64>,
    message: Option<String>,
) -> BridgeUpdateProgress {
    BridgeUpdateProgress {
        stage,
        version: version.to_string(),
        downloaded_bytes: (downloaded_bytes > 0).then_some(downloaded_bytes),
        total_bytes,
        percent: total_bytes.and_then(|total| calculate_percent(downloaded_bytes, total)),
        error: None,
        message,
    }
}

fn calculate_percent(downloaded: u64, total: u64) -> Option<u8> {
    if total == 0 {
        return None;
    }
    Some(((downloaded.saturating_mul(100) / total).min(100)) as u8)
}

fn idle_snapshot() -> BridgeUpdateSnapshot {
    stage_snapshot(BridgeUpdateStage::Idle, None, None)
}

fn stage_snapshot(
    stage: BridgeUpdateStage,
    version: Option<String>,
    message: Option<String>,
) -> BridgeUpdateSnapshot {
    BridgeUpdateSnapshot {
        stage,
        version,
        error: None,
        message,
    }
}

fn is_actively_updating(stage: BridgeUpdateStage) -> bool {
    matches!(
        stage,
        BridgeUpdateStage::Checking
            | BridgeUpdateStage::Downloading
            | BridgeUpdateStage::Verifying
            | BridgeUpdateStage::Installing
            | BridgeUpdateStage::Relaunching
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn coordinator_is_single_flight_and_retryable_after_error() {
        let coordinator = BridgeUpdateCoordinator::new();
        assert!(matches!(coordinator.enqueue(None), EnqueueAction::CheckNow));
        assert!(matches!(
            coordinator.enqueue(None),
            EnqueueAction::AlreadyUpdating(None)
        ));
        coordinator.set_error(None, "network".to_string());
        coordinator.mark_worker_stopped();
        assert!(matches!(coordinator.enqueue(None), EnqueueAction::CheckNow));
    }

    #[test]
    fn queued_requests_are_idempotent_and_refresh_wait_reason() {
        let coordinator = BridgeUpdateCoordinator::new();

        let first = coordinator.enqueue(Some("正在录音".to_string()));
        assert!(matches!(
            first,
            EnqueueAction::SpawnQueuedWorker {
                version: None,
                ref message
            } if message == "正在录音"
        ));
        assert_eq!(coordinator.snapshot().stage, BridgeUpdateStage::Queued);
        assert_eq!(
            coordinator.snapshot().message.as_deref(),
            Some("正在录音")
        );

        // Repeated click while the same blocker is active does not spawn a second worker.
        let second = coordinator.enqueue(Some("正在录音".to_string()));
        assert!(matches!(
            second,
            EnqueueAction::AlreadyQueued {
                message_changed: false,
                ref message,
                ..
            } if message == "正在录音"
        ));

        // Repeated click after blocker transitions updates the message without duplicating workers.
        let third = coordinator.enqueue(Some("音频正在转写中".to_string()));
        assert!(matches!(
            third,
            EnqueueAction::AlreadyQueued {
                message_changed: true,
                ref message,
                ..
            } if message == "音频正在转写中"
        ));
        assert_eq!(
            coordinator.snapshot().message.as_deref(),
            Some("音频正在转写中")
        );

        // Once blockers clear while the single worker is active, clicking stays idempotent.
        assert!(matches!(
            coordinator.enqueue(None),
            EnqueueAction::AlreadyUpdating(None)
        ));
    }

    #[test]
    fn queued_message_updates_only_when_queued_and_changed() {
        let coordinator = BridgeUpdateCoordinator::new();
        assert!(coordinator.update_queued_message("正在录音").is_none());

        let _ = coordinator.enqueue(Some("正在录音".to_string()));
        assert!(coordinator.update_queued_message("正在录音").is_none());
        let updated = coordinator.update_queued_message("音频正在转写中").unwrap();
        assert_eq!(updated.stage, BridgeUpdateStage::Queued);
        assert_eq!(updated.message.as_deref(), Some("音频正在转写中"));
    }

    #[test]
    fn percent_is_bounded_and_handles_unknown_sizes() {
        assert_eq!(calculate_percent(20, 100), Some(20));
        assert_eq!(calculate_percent(200, 100), Some(100));
        assert_eq!(calculate_percent(1, 0), None);
    }

    #[test]
    fn prefetch_is_silent_idempotent_and_promotes_to_unthrottled_on_user_click() {
        let coordinator = BridgeUpdateCoordinator::new();

        let control = match coordinator.begin_prefetch(Some("1.6.0"), 256 * 1024) {
            PrefetchAction::Start { control, .. } => control,
            _ => panic!("expected prefetch to start"),
        };

        // Background prefetch keeps snapshot Idle and starts throttled + silent.
        assert_eq!(coordinator.snapshot().stage, BridgeUpdateStage::Idle);
        assert_eq!(control.rate_limit_bps(), 256 * 1024);
        assert!(!control.should_emit_progress());
        assert!(!control.is_promoted());

        // Duplicate prefetch call while downloading is idempotent.
        assert!(matches!(
            coordinator.begin_prefetch(Some("1.6.0"), 256 * 1024),
            PrefetchAction::AlreadyDownloading(Some(ref version)) if version == "1.6.0"
        ));

        // User actively clicks update with no blocker -> attaches to in-flight prefetch and unthrottles!
        match coordinator.enqueue(None) {
            EnqueueAction::AttachPrefetch {
                version,
                control: attached,
                ..
            } => {
                assert_eq!(version.as_deref(), Some("1.6.0"));
                assert_eq!(attached.rate_limit_bps(), 0);
                assert!(attached.should_emit_progress());
                assert!(attached.is_promoted());
            }
            _ => panic!("expected enqueue to attach to active prefetch"),
        }
        assert_eq!(coordinator.snapshot().stage, BridgeUpdateStage::Downloading);
        assert!(matches!(
            coordinator.begin_prefetch(Some("1.6.0"), 256 * 1024),
            PrefetchAction::Busy
        ));
    }

    #[test]
    fn queued_click_during_prefetch_unthrottles_silently_without_overwriting_queued_ui() {
        let coordinator = BridgeUpdateCoordinator::new();
        let control = match coordinator.begin_prefetch(Some("1.6.0"), 512 * 1024) {
            PrefetchAction::Start { control, .. } => control,
            _ => panic!("expected prefetch to start"),
        };

        let action = coordinator.enqueue(Some("正在录音".to_string()));
        assert!(matches!(
            action,
            EnqueueAction::SpawnQueuedWorker {
                version: Some(ref v),
                ref message
            } if v == "1.6.0" && message == "正在录音"
        ));
        assert_eq!(coordinator.snapshot().stage, BridgeUpdateStage::Queued);
        assert_eq!(control.rate_limit_bps(), 0);
        assert!(control.is_promoted());
        assert!(!control.should_emit_progress());
    }

    #[test]
    fn rate_limiter_throttles_and_wakes_immediately_when_promoted() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let control = Arc::new(DownloadControl::new_prefetch(MIN_PREFETCH_RATE_LIMIT_BPS));
            let mut limiter = RateLimiter::new();

            // Requesting 1 second worth of bytes at MIN_PREFETCH_RATE_LIMIT_BPS would sleep ~1s.
            // Promoting after 30ms must wake the limiter immediately instead of waiting 1s.
            let promoter = Arc::clone(&control);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(30)).await;
                promoter.promote_to_foreground();
            });

            let started = Instant::now();
            limiter
                .throttle(MIN_PREFETCH_RATE_LIMIT_BPS as usize, &control)
                .await;
            let elapsed = started.elapsed();

            assert!(
                elapsed < Duration::from_millis(300),
                "expected immediate wake on promote, took {elapsed:?}"
            );
            assert_eq!(control.rate_limit_bps(), 0);

            // Subsequent chunks after promotion do not sleep at all.
            let after_promote = Instant::now();
            limiter
                .throttle(MIN_PREFETCH_RATE_LIMIT_BPS as usize, &control)
                .await;
            assert!(after_promote.elapsed() < Duration::from_millis(20));
        });
    }

    #[test]
    fn normalize_prefetch_rate_limit_applies_default_and_floor() {
        assert_eq!(
            normalize_prefetch_rate_limit(0),
            DEFAULT_PREFETCH_RATE_LIMIT_BPS
        );
        assert_eq!(
            normalize_prefetch_rate_limit(1024),
            MIN_PREFETCH_RATE_LIMIT_BPS
        );
        assert_eq!(normalize_prefetch_rate_limit(256 * 1024), 256 * 1024);
    }

    #[test]
    fn verify_signature_rejects_missing_pubkey() {
        let err = verify_signature(b"payload", "c2ln", "").unwrap_err();
        assert!(err.contains("public key is missing"));
    }

    #[test]
    fn blocker_check_throttle_limits_checks_to_interval() {
        let mut throttle = BlockerCheckThrottle::new(Duration::from_secs(1));
        let t0 = Instant::now();
        assert!(throttle.should_check_at(t0));
        assert!(!throttle.should_check_at(t0 + Duration::from_millis(10)));
        assert!(!throttle.should_check_at(t0 + Duration::from_millis(999)));
        assert!(throttle.should_check_at(t0 + Duration::from_secs(1)));
        assert!(!throttle.should_check_at(t0 + Duration::from_millis(1500)));
        assert!(throttle.should_check_at(t0 + Duration::from_secs(2)));
    }

    #[test]
    fn validate_update_package_size_enforces_safety_ceiling() {
        assert!(validate_update_package_size(0).is_ok());
        assert!(validate_update_package_size(MAX_UPDATE_PACKAGE_BYTES).is_ok());
        let err = validate_update_package_size(MAX_UPDATE_PACKAGE_BYTES + 1).unwrap_err();
        assert!(err.contains("exceeds safety limit"));
    }

    #[test]
    fn verify_file_signature_rejects_missing_pubkey() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(temp.path(), b"payload").unwrap();
        let err = verify_file_signature(temp.path(), "c2ln", "").unwrap_err();
        assert!(err.contains("public key is missing"));
    }

    #[test]
    fn wait_until_blockers_clear_handles_chained_blockers_and_settle_window() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let notify = Arc::new(Notify::new());
            let step = Arc::new(AtomicUsize::new(0));
            let mut observed_reasons = Vec::new();

            let check_step = Arc::clone(&step);
            let wake = Arc::clone(&notify);
            let driver = tokio::spawn(async move {
                // Step 0: recording -> Step 1: transcribing -> Step 2: brief gap ->
                // Step 3: chained notes generation -> Step 4: all done.
                tokio::time::sleep(Duration::from_millis(20)).await;
                check_step.store(1, Ordering::SeqCst);
                wake.notify_one();

                tokio::time::sleep(Duration::from_millis(20)).await;
                check_step.store(2, Ordering::SeqCst);
                wake.notify_one();

                // Before the 60ms settle window expires, a chained blocker appears.
                tokio::time::sleep(Duration::from_millis(20)).await;
                check_step.store(3, Ordering::SeqCst);
                wake.notify_one();

                tokio::time::sleep(Duration::from_millis(20)).await;
                check_step.store(4, Ordering::SeqCst);
                wake.notify_one();
            });

            wait_until_blockers_clear(
                &notify,
                || match step.load(Ordering::SeqCst) {
                    0 => Some("正在录音".to_string()),
                    1 => Some("音频正在转写中".to_string()),
                    2 => None,
                    3 => Some("会议纪要正在处理中".to_string()),
                    _ => None,
                },
                |reason| {
                    if observed_reasons.last().map(String::as_str) != Some(reason) {
                        observed_reasons.push(reason.to_string());
                    }
                },
                Duration::from_millis(60),
                Duration::from_millis(200),
            )
            .await;

            driver.await.unwrap();
            assert_eq!(step.load(Ordering::SeqCst), 4);
            assert_eq!(
                observed_reasons,
                vec![
                    "正在录音".to_string(),
                    "音频正在转写中".to_string(),
                    "会议纪要正在处理中".to_string(),
                ]
            );
        });
    }
}
