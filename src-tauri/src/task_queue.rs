//! Centralized event-driven task queue and long-running activity hub.
//!
//! Subsystems report active long-running work (recording, transcription, downloads,
//! video conversion) via RAII [`TaskLease`]s or declarative source updates rather
//! than being polled. Deferred/background jobs (such as desktop updates) are
//! submitted to a persistent Tokio event loop that executes sequentially by default
//! (`max_concurrency = 1`), while reserving priority scheduling ([`TaskPriority`])
//! and bounded parallel execution ([`ExecutionMode::Parallel`]) for future workloads.

use std::cmp::Ordering as CmpOrdering;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::{select, Either};
use tauri::{AppHandle, Manager};
use tokio::sync::{mpsc, watch};

pub(crate) const DOWNLOAD_BLOCK_REASON: &str = "文件正在下载中，下载完成后将自动更新桌面端";
pub(crate) const CHAT_VIDEO_BLOCK_REASON: &str = "视频正在本地处理中，完成后将自动更新桌面端";

/// Priority-ordered activity sources that can block exclusive/deferred tasks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum TaskSource {
    Meeting = 0,
    Download = 1,
    InlineDownload = 2,
    ChatVideo = 3,
}

/// Scheduling priority for queued jobs. Higher priority runs first; equal
/// priority preserves FIFO order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[allow(dead_code)]
pub(crate) enum TaskPriority {
    Low = 0,
    #[default]
    Normal = 1,
    High = 2,
    Critical = 3,
}

/// Execution concurrency policy for a queued job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(dead_code)]
pub(crate) enum ExecutionMode {
    /// Runs exclusively: waits for all in-flight jobs to finish and blocks
    /// subsequent jobs until completion (default).
    #[default]
    Sequential,
    /// May run concurrently with other `Parallel` jobs up to `max_concurrency`.
    Parallel,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct TaskQueueConfig {
    pub(crate) max_concurrency: usize,
}

impl Default for TaskQueueConfig {
    fn default() -> Self {
        Self { max_concurrency: 1 }
    }
}

pub(crate) type BoxedTaskFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;
pub(crate) type TaskRunner = Box<dyn FnOnce() -> BoxedTaskFuture + Send + 'static>;
pub(crate) type BlockerCallback = Box<dyn Fn(&str) + Send + Sync + 'static>;

pub(crate) struct QueuedTask {
    pub(crate) key: String,
    pub(crate) priority: TaskPriority,
    pub(crate) mode: ExecutionMode,
    pub(crate) wait_until_idle: bool,
    pub(crate) settle_duration: Duration,
    pub(crate) on_blocked: Option<BlockerCallback>,
    pub(crate) run: TaskRunner,
}

impl QueuedTask {
    pub(crate) fn new<F, Fut>(key: impl Into<String>, run: F) -> Self
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        Self {
            key: key.into(),
            priority: TaskPriority::Normal,
            mode: ExecutionMode::Sequential,
            wait_until_idle: false,
            settle_duration: Duration::ZERO,
            on_blocked: None,
            run: Box::new(move || Box::pin(run())),
        }
    }

    #[allow(dead_code)]
    pub(crate) fn with_priority(mut self, priority: TaskPriority) -> Self {
        self.priority = priority;
        self
    }

    #[allow(dead_code)]
    pub(crate) fn with_mode(mut self, mode: ExecutionMode) -> Self {
        self.mode = mode;
        self
    }

    #[allow(dead_code)]
    pub(crate) fn wait_until_idle(mut self, settle_duration: Duration) -> Self {
        self.wait_until_idle = true;
        self.settle_duration = settle_duration;
        self
    }

    #[allow(dead_code)]
    pub(crate) fn on_blocked<F>(mut self, callback: F) -> Self
    where
        F: Fn(&str) + Send + Sync + 'static,
    {
        self.on_blocked = Some(Box::new(callback));
        self
    }
}

#[derive(Default)]
struct ActivityState {
    /// Counted leases per source (for concurrent work such as file downloads).
    leases: HashMap<TaskSource, (usize, String)>,
    /// Declarative state-machine reasons per source (e.g. meeting, chat_video).
    declarative: BTreeMap<TaskSource, String>,
}

impl ActivityState {
    fn highest_priority_reason(&self) -> Option<String> {
        let mut combined: BTreeMap<TaskSource, &str> = BTreeMap::new();
        for (&source, reason) in &self.declarative {
            combined.insert(source, reason.as_str());
        }
        for (&source, (count, reason)) in &self.leases {
            if *count > 0 {
                combined.entry(source).or_insert(reason.as_str());
            }
        }
        combined
            .into_iter()
            .next()
            .map(|(_, reason)| reason.to_string())
    }
}

struct ActivityHub {
    state: Mutex<ActivityState>,
    blocker_tx: watch::Sender<Option<String>>,
}

impl ActivityHub {
    fn new() -> Self {
        let (blocker_tx, _) = watch::channel(None);
        Self {
            state: Mutex::new(ActivityState::default()),
            blocker_tx,
        }
    }

    fn publish_locked(&self, state: &ActivityState) {
        let next = state.highest_priority_reason();
        self.blocker_tx.send_if_modified(|current| {
            if *current == next {
                false
            } else {
                *current = next;
                true
            }
        });
    }

    fn set_source_reason(&self, source: TaskSource, reason: Option<String>) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match reason {
            Some(reason) => {
                state.declarative.insert(source, reason);
            }
            None => {
                state.declarative.remove(&source);
            }
        }
        self.publish_locked(&state);
    }

    fn acquire_lease(self: &Arc<Self>, source: TaskSource, reason: impl Into<String>) -> TaskLease {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let reason = reason.into();
        state
            .leases
            .entry(source)
            .and_modify(|(count, existing_reason)| {
                *count = count.saturating_add(1);
                if existing_reason.is_empty() {
                    *existing_reason = reason.clone();
                }
            })
            .or_insert((1, reason));
        self.publish_locked(&state);
        TaskLease {
            hub: Arc::clone(self),
            source,
        }
    }

    fn release_lease(&self, source: TaskSource) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let remove = if let Some((count, _)) = state.leases.get_mut(&source) {
            *count = count.saturating_sub(1);
            *count == 0
        } else {
            false
        };
        if remove {
            state.leases.remove(&source);
        }
        self.publish_locked(&state);
    }

    fn current_blocker(&self) -> Option<String> {
        self.blocker_tx.borrow().clone()
    }

    fn subscribe_blockers(&self) -> watch::Receiver<Option<String>> {
        self.blocker_tx.subscribe()
    }
}

/// RAII guard representing an active long-running task. Dropping the lease
/// automatically notifies the event loop without polling.
pub(crate) struct TaskLease {
    hub: Arc<ActivityHub>,
    source: TaskSource,
}

impl Drop for TaskLease {
    fn drop(&mut self) {
        self.hub.release_lease(self.source);
    }
}

struct HeapEntry {
    seq: u64,
    task: QueuedTask,
}

impl PartialEq for HeapEntry {
    fn eq(&self, other: &Self) -> bool {
        self.task.priority == other.task.priority && self.seq == other.seq
    }
}

impl Eq for HeapEntry {}

impl PartialOrd for HeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapEntry {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        self.task
            .priority
            .cmp(&other.task.priority)
            .then_with(|| other.seq.cmp(&self.seq))
    }
}

enum QueueEvent {
    Enqueue(QueuedTask),
    Finished { key: String, exclusive: bool },
}

pub(crate) struct TaskQueue {
    hub: Arc<ActivityHub>,
    event_tx: mpsc::UnboundedSender<QueueEvent>,
    seq: AtomicU64,
}

impl TaskQueue {
    pub(crate) fn start(config: TaskQueueConfig) -> Self {
        let hub = Arc::new(ActivityHub::new());
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let loop_tx = event_tx.clone();
        let loop_hub = Arc::clone(&hub);
        let max_concurrency = config.max_concurrency.max(1);

        tauri::async_runtime::spawn(async move {
            run_event_loop(loop_hub, event_rx, loop_tx, max_concurrency).await;
        });

        Self {
            hub,
            event_tx,
            seq: AtomicU64::new(0),
        }
    }

    /// Start on the currently active Tokio runtime (useful for unit tests).
    #[cfg(test)]
    fn start_on_current_runtime(config: TaskQueueConfig) -> Self {
        let hub = Arc::new(ActivityHub::new());
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let loop_tx = event_tx.clone();
        let loop_hub = Arc::clone(&hub);
        let max_concurrency = config.max_concurrency.max(1);

        tokio::spawn(async move {
            run_event_loop(loop_hub, event_rx, loop_tx, max_concurrency).await;
        });

        Self {
            hub,
            event_tx,
            seq: AtomicU64::new(0),
        }
    }

    pub(crate) fn enqueue(&self, task: QueuedTask) -> bool {
        let _ = self.seq.fetch_add(1, Ordering::Relaxed);
        self.event_tx.send(QueueEvent::Enqueue(task)).is_ok()
    }

    pub(crate) fn acquire_lease(&self, source: TaskSource, reason: impl Into<String>) -> TaskLease {
        self.hub.acquire_lease(source, reason)
    }

    pub(crate) fn set_source_reason(&self, source: TaskSource, reason: Option<String>) {
        self.hub.set_source_reason(source, reason);
    }

    pub(crate) fn current_blocker(&self) -> Option<String> {
        self.hub.current_blocker()
    }

    pub(crate) fn subscribe_blockers(&self) -> watch::Receiver<Option<String>> {
        self.hub.subscribe_blockers()
    }
}

async fn run_event_loop(
    hub: Arc<ActivityHub>,
    mut event_rx: mpsc::UnboundedReceiver<QueueEvent>,
    event_tx: mpsc::UnboundedSender<QueueEvent>,
    max_concurrency: usize,
) {
    let mut pending: BinaryHeap<HeapEntry> = BinaryHeap::new();
    let mut known_keys: HashSet<String> = HashSet::new();
    let mut running_count: usize = 0;
    let mut exclusive_running = false;
    let mut next_seq: u64 = 0;

    let mut blocker_rx = hub.subscribe_blockers();
    let mut saw_blocker_for_head = false;
    let mut last_notified_reason: Option<String> = None;
    let mut settle_sleep: Option<Pin<Box<tokio::time::Sleep>>> = None;

    loop {
        // Attempt to dispatch as many ready tasks as concurrency and idle rules allow.
        loop {
            if exclusive_running || running_count >= max_concurrency {
                break;
            }
            let Some(head) = pending.peek() else {
                saw_blocker_for_head = false;
                last_notified_reason = None;
                settle_sleep = None;
                break;
            };

            if head.task.mode == ExecutionMode::Sequential && running_count > 0 {
                break;
            }

            if head.task.wait_until_idle {
                let current_blocker = blocker_rx.borrow().clone();
                if let Some(reason) = current_blocker {
                    saw_blocker_for_head = true;
                    settle_sleep = None;
                    if last_notified_reason.as_deref() != Some(reason.as_str()) {
                        if let Some(ref callback) = head.task.on_blocked {
                            callback(&reason);
                        }
                        last_notified_reason = Some(reason);
                    }
                    break;
                }

                if saw_blocker_for_head && !head.task.settle_duration.is_zero() {
                    if settle_sleep.is_none() {
                        settle_sleep = Some(Box::pin(tokio::time::sleep(head.task.settle_duration)));
                    }
                    break;
                }
            }

            let entry = pending.pop().expect("peeked entry must exist");
            saw_blocker_for_head = false;
            last_notified_reason = None;
            settle_sleep = None;

            let task = entry.task;
            let key = task.key.clone();
            let exclusive = task.mode == ExecutionMode::Sequential;
            running_count += 1;
            if exclusive {
                exclusive_running = true;
            }

            let finish_tx = event_tx.clone();
            let future = (task.run)();
            tokio::spawn(async move {
                future.await;
                let _ = finish_tx.send(QueueEvent::Finished { key, exclusive });
            });
        }

        // Sleep reactively until a queue event, a blocker change, or a settle timer fires.
        let outcome = {
            let recv_fut = std::pin::pin!(event_rx.recv());
            let wake_fut =
                std::pin::pin!(wait_blocker_or_settle(&mut blocker_rx, &mut settle_sleep));
            match select(recv_fut, wake_fut).await {
                Either::Left((maybe_event, _)) => LoopOutcome::Event(maybe_event),
                Either::Right((signal, _)) => LoopOutcome::Wake(signal),
            }
        };
        match outcome {
            LoopOutcome::Event(maybe_event) => {
                let Some(event) = maybe_event else {
                    break;
                };
                match event {
                    QueueEvent::Enqueue(task) => {
                        if known_keys.insert(task.key.clone()) {
                            next_seq = next_seq.wrapping_add(1);
                            pending.push(HeapEntry { seq: next_seq, task });
                        }
                    }
                    QueueEvent::Finished { key, exclusive } => {
                        known_keys.remove(&key);
                        running_count = running_count.saturating_sub(1);
                        if exclusive {
                            exclusive_running = false;
                        }
                    }
                }
            }
            LoopOutcome::Wake(WakeSignal::BlockerChanged(ok)) => {
                if !ok {
                    break;
                }
                if blocker_rx.borrow().is_some() {
                    settle_sleep = None;
                }
            }
            LoopOutcome::Wake(WakeSignal::SettleElapsed) => {
                // Settle window elapsed without any new blocker arriving.
                settle_sleep = None;
                saw_blocker_for_head = false;
            }
        }
    }
}

enum LoopOutcome {
    Event(Option<QueueEvent>),
    Wake(WakeSignal),
}

enum WakeSignal {
    BlockerChanged(bool),
    SettleElapsed,
}

async fn wait_blocker_or_settle(
    blocker_rx: &mut watch::Receiver<Option<String>>,
    settle_sleep: &mut Option<Pin<Box<tokio::time::Sleep>>>,
) -> WakeSignal {
    match settle_sleep.as_mut() {
        Some(sleep) => {
            let changed = std::pin::pin!(blocker_rx.changed());
            match select(changed, sleep.as_mut()).await {
                Either::Left((res, _)) => WakeSignal::BlockerChanged(res.is_ok()),
                Either::Right(((), _)) => WakeSignal::SettleElapsed,
            }
        }
        None => WakeSignal::BlockerChanged(blocker_rx.changed().await.is_ok()),
    }
}

/// Purely event-driven wait until `blocker_rx` observes `None` and stays idle
/// for `settle_duration` (if any blocker was observed). Zero polling.
pub(crate) async fn await_idle_on_watch<FReason>(
    blocker_rx: &mut watch::Receiver<Option<String>>,
    settle_duration: Duration,
    mut on_reason_changed: FReason,
) where
    FReason: FnMut(&str),
{
    let mut saw_blocker = false;
    let mut last_reason: Option<String> = None;

    loop {
        let current = blocker_rx.borrow_and_update().clone();
        if let Some(reason) = current {
            saw_blocker = true;
            if last_reason.as_deref() != Some(reason.as_str()) {
                on_reason_changed(&reason);
                last_reason = Some(reason);
            }
            if blocker_rx.changed().await.is_err() {
                return;
            }
            continue;
        }

        if !saw_blocker || settle_duration.is_zero() {
            return;
        }

        let settled = {
            let sleep = std::pin::pin!(tokio::time::sleep(settle_duration));
            let changed = std::pin::pin!(blocker_rx.changed());
            match select(sleep, changed).await {
                Either::Left(((), _)) => Some(true),
                Either::Right((Ok(()), _)) => Some(false),
                Either::Right((Err(_), _)) => None,
            }
        };
        match settled {
            Some(true) => {
                if blocker_rx.borrow().is_none() {
                    return;
                }
            }
            Some(false) => {}
            None => return,
        }
    }
}

pub(crate) fn initialize(app: &AppHandle) {
    app.manage(TaskQueue::start(TaskQueueConfig::default()));
}

pub(crate) fn acquire_download_lease(app: &AppHandle) -> Option<TaskLease> {
    app.try_state::<TaskQueue>()
        .map(|queue| queue.acquire_lease(TaskSource::Download, DOWNLOAD_BLOCK_REASON))
}

pub(crate) fn set_inline_download_active(app: &AppHandle, active: bool) {
    if let Some(queue) = app.try_state::<TaskQueue>() {
        queue.set_source_reason(
            TaskSource::InlineDownload,
            active.then(|| DOWNLOAD_BLOCK_REASON.to_string()),
        );
    }
}

pub(crate) fn set_chat_video_active(app: &AppHandle, active: bool) {
    if let Some(queue) = app.try_state::<TaskQueue>() {
        queue.set_source_reason(
            TaskSource::ChatVideo,
            active.then(|| CHAT_VIDEO_BLOCK_REASON.to_string()),
        );
    }
}

pub(crate) fn set_meeting_blocker(app: &AppHandle, reason: Option<String>) {
    if let Some(queue) = app.try_state::<TaskQueue>() {
        queue.set_source_reason(TaskSource::Meeting, reason);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn default_queue_executes_sequentially_in_priority_and_fifo_order() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let queue = TaskQueue::start_on_current_runtime(TaskQueueConfig::default());
            let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
            let gate = Arc::new(tokio::sync::Notify::new());
            let (done_tx, mut done_rx) = mpsc::unbounded_channel();

            // Hold the single worker slot with an initial task so queued tasks
            // can accumulate and be ordered by priority + FIFO.
            let gate_first = Arc::clone(&gate);
            let order_first = Arc::clone(&order);
            let done_first = done_tx.clone();
            queue.enqueue(QueuedTask::new("first", move || async move {
                gate_first.notified().await;
                order_first.lock().unwrap().push("first");
                let _ = done_first.send("first");
            }));

            // Yield once so "first" is popped and running.
            tokio::task::yield_now().await;

            for (key, priority, label) in [
                ("low", TaskPriority::Low, "low"),
                ("normal-1", TaskPriority::Normal, "normal-1"),
                ("high", TaskPriority::High, "high"),
                ("normal-2", TaskPriority::Normal, "normal-2"),
            ] {
                let order = Arc::clone(&order);
                let done = done_tx.clone();
                queue.enqueue(
                    QueuedTask::new(key, move || async move {
                        order.lock().unwrap().push(label);
                        let _ = done.send(label);
                    })
                    .with_priority(priority),
                );
            }

            // Duplicate key while queued is deduplicated.
            let order_dup = Arc::clone(&order);
            queue.enqueue(
                QueuedTask::new("high", move || async move {
                    order_dup.lock().unwrap().push("dup");
                })
                .with_priority(TaskPriority::Critical),
            );

            gate.notify_one();

            for _ in 0..5 {
                tokio::time::timeout(Duration::from_secs(2), done_rx.recv())
                    .await
                    .expect("timed out waiting for queued task")
                    .unwrap();
            }

            assert_eq!(
                *order.lock().unwrap(),
                vec!["first", "high", "normal-1", "normal-2", "low"]
            );
        });
    }

    #[test]
    fn parallel_mode_runs_concurrently_up_to_configured_limit() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let queue = TaskQueue::start_on_current_runtime(TaskQueueConfig { max_concurrency: 2 });
            let active = Arc::new(AtomicUsize::new(0));
            let peak = Arc::new(AtomicUsize::new(0));
            let (done_tx, mut done_rx) = mpsc::unbounded_channel();

            for idx in 0..4 {
                let active = Arc::clone(&active);
                let peak = Arc::clone(&peak);
                let done = done_tx.clone();
                queue.enqueue(
                    QueuedTask::new(format!("job-{idx}"), move || async move {
                        let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(current, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(25)).await;
                        active.fetch_sub(1, Ordering::SeqCst);
                        let _ = done.send(idx);
                    })
                    .with_mode(ExecutionMode::Parallel),
                );
            }

            for _ in 0..4 {
                tokio::time::timeout(Duration::from_secs(2), done_rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
            }

            assert_eq!(peak.load(Ordering::SeqCst), 2);
        });
    }

    #[test]
    fn activity_hub_respects_source_priority_and_wakes_waiters_without_polling() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let queue = TaskQueue::start_on_current_runtime(TaskQueueConfig::default());
            let lease_a = queue.acquire_lease(TaskSource::Download, DOWNLOAD_BLOCK_REASON);
            let lease_b = queue.acquire_lease(TaskSource::Download, DOWNLOAD_BLOCK_REASON);
            queue.set_source_reason(TaskSource::Meeting, Some("正在录音".to_string()));
            assert_eq!(queue.current_blocker().as_deref(), Some("正在录音"));

            let reasons = Arc::new(Mutex::new(Vec::<String>::new()));
            let reasons_cb = Arc::clone(&reasons);
            let (done_tx, done_rx) = tokio::sync::oneshot::channel();

            queue.enqueue(
                QueuedTask::new("deferred-update", move || async move {
                    let _ = done_tx.send(());
                })
                .wait_until_idle(Duration::from_millis(40))
                .on_blocked(move |reason| {
                    reasons_cb.lock().unwrap().push(reason.to_string());
                }),
            );

            tokio::time::sleep(Duration::from_millis(15)).await;
            // Clear meeting -> Download lease still active.
            queue.set_source_reason(TaskSource::Meeting, None);
            tokio::time::sleep(Duration::from_millis(15)).await;
            assert_eq!(queue.current_blocker().as_deref(), Some(DOWNLOAD_BLOCK_REASON));

            // Dropping only one download lease keeps Download active.
            drop(lease_a);
            assert_eq!(queue.current_blocker().as_deref(), Some(DOWNLOAD_BLOCK_REASON));

            // Dropping the last lease clears all blockers -> settle window elapses -> job runs.
            drop(lease_b);
            tokio::time::timeout(Duration::from_secs(2), done_rx)
                .await
                .expect("deferred job must run after blockers clear")
                .unwrap();

            assert_eq!(
                *reasons.lock().unwrap(),
                vec!["正在录音".to_string(), DOWNLOAD_BLOCK_REASON.to_string()]
            );
        });
    }

    #[test]
    fn await_idle_on_watch_resets_settle_window_on_chained_blocker() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (tx, mut rx) = watch::channel(Some("正在录音".to_string()));
            let mut observed = Vec::new();

            let driver = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(15)).await;
                let _ = tx.send(None);
                // Chained task starts before the 50ms settle window expires.
                tokio::time::sleep(Duration::from_millis(15)).await;
                let _ = tx.send(Some("音频正在转写中".to_string()));
                tokio::time::sleep(Duration::from_millis(15)).await;
                let _ = tx.send(None);
            });

            await_idle_on_watch(&mut rx, Duration::from_millis(50), |reason| {
                observed.push(reason.to_string());
            })
            .await;

            driver.await.unwrap();
            assert_eq!(
                observed,
                vec!["正在录音".to_string(), "音频正在转写中".to_string()]
            );
        });
    }
}
