use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_updater::{Update, UpdaterExt};
use tokio::sync::Notify;

use super::protocol::{
    BridgeUpdateProgress, BridgeUpdateSnapshot, BridgeUpdateStage, BRIDGE_UPDATE_PROGRESS_EVENT,
};

/// After all blockers clear, wait briefly so chained tasks (e.g. recording ->
/// transcription -> automatic notes or asset upload) can claim the queue before
/// the app restarts.
const QUIET_SETTLE_DURATION: Duration = Duration::from_millis(1500);
const SETTLE_POLL_INTERVAL: Duration = Duration::from_millis(250);
const QUEUE_POLL_INTERVAL: Duration = Duration::from_secs(1);

struct StagedUpdate {
    update: Update,
    bytes: Vec<u8>,
}

struct CoordinatorInner {
    snapshot: BridgeUpdateSnapshot,
    worker_running: bool,
    staged_update: Option<StagedUpdate>,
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
    CheckNow,
}

enum InstallOutcome {
    Deferred(StagedUpdate, String),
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

impl BridgeUpdateCoordinator {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(CoordinatorInner {
                snapshot: idle_snapshot(),
                worker_running: false,
                staged_update: None,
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
            inner.snapshot = stage_snapshot(BridgeUpdateStage::Checking, None, None);
            return EnqueueAction::CheckNow;
        }

        // Idle or Error: start fresh or enter the idempotent queue.
        if let Some(reason) = blocker {
            let version = inner
                .staged_update
                .as_ref()
                .map(|staged| staged.update.version.clone());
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
    if let Some(reason) = crate::meeting::desktop_update_block_reason(app) {
        return Some(reason);
    }
    if crate::download::has_active_downloads() {
        return Some("文件正在下载中，下载完成后将自动更新桌面端".to_string());
    }
    if crate::chat_video::has_active_job() {
        return Some("视频正在本地处理中，完成后将自动更新桌面端".to_string());
    }
    None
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
            let task_app = app.clone();
            let guard = WorkerGuard::new(task_app.clone());
            tauri::async_runtime::spawn(async move {
                run_update_worker(task_app, None, guard).await;
            });
            StartUpdateResult::Queued { version, message }
        }
        EnqueueAction::InstallStaged { version } => {
            let task_app = app.clone();
            let guard = WorkerGuard::new(task_app.clone());
            tauri::async_runtime::spawn(async move {
                run_update_worker(task_app, None, guard).await;
            });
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

async fn check_for_update(app: &AppHandle) -> Result<Option<Update>, String> {
    app.updater()
        .map_err(|error| error.to_string())?
        .check()
        .await
        .map_err(|error| error.to_string())
}

fn start_install(app: &AppHandle, update: Update, guard: WorkerGuard) -> StartUpdateResult {
    let version = update.version.clone();
    set_stage_and_emit(app, BridgeUpdateStage::Downloading, &version, 0, None, None);
    let task_app = app.clone();
    tauri::async_runtime::spawn(async move {
        run_update_worker(task_app, Some(update), guard).await;
    });
    StartUpdateResult::Updating(Some(version))
}

async fn run_update_worker(
    app: AppHandle,
    mut initial_update: Option<Update>,
    _guard: WorkerGuard,
) {
    let coordinator = app.state::<BridgeUpdateCoordinator>();
    let notify = coordinator.notifier();

    loop {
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

async fn download_and_try_install(app: &AppHandle, update: Update) -> InstallOutcome {
    match download_update_bytes(app, &update).await {
        Ok(bytes) => install_staged_or_defer(app, StagedUpdate { update, bytes }).await,
        Err(error) => InstallOutcome::Failed(error),
    }
}

async fn download_update_bytes(app: &AppHandle, update: &Update) -> Result<Vec<u8>, String> {
    let version = update.version.clone();
    let download_version = version.clone();
    let verify_version = version;
    let download_app = app.clone();
    let verify_app = app.clone();
    let mut downloaded_bytes = 0_u64;
    update
        .download(
            move |chunk_length, total_bytes| {
                downloaded_bytes = downloaded_bytes.saturating_add(chunk_length as u64);
                emit_download(
                    &download_app,
                    &download_version,
                    downloaded_bytes,
                    total_bytes,
                );
            },
            move || {
                set_stage_and_emit(
                    &verify_app,
                    BridgeUpdateStage::Verifying,
                    &verify_version,
                    0,
                    None,
                    None,
                )
            },
        )
        .await
        .map_err(|error| error.to_string())
}

async fn install_staged_or_defer(app: &AppHandle, staged: StagedUpdate) -> InstallOutcome {
    if let Some(reason) = desktop_update_block_reason(app) {
        return InstallOutcome::Deferred(staged, reason);
    }
    let version = staged.update.version.clone();
    set_stage_and_emit(app, BridgeUpdateStage::Installing, &version, 0, None, None);
    if let Err(error) = staged.update.install(&staged.bytes) {
        return InstallOutcome::Failed(error.to_string());
    }
    set_stage_and_emit(app, BridgeUpdateStage::Relaunching, &version, 0, None, None);
    app.restart();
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
