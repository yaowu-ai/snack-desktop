use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use tauri::{AppHandle, Manager};

const PROBE_INTERVAL: Duration = Duration::from_secs(3);
const POLL_STEP: Duration = Duration::from_millis(500);
const STALL_THRESHOLD: Duration = Duration::from_secs(5);
const SLOW_SPAN_THRESHOLD_MS: u64 = 500;
const STALL_REPORT_SCHEDULE_SECS: &[u64] = &[5, 15, 30, 60];
const STALL_REPEAT_INTERVAL_SECS: u64 = 60;

static WATCHDOG_STARTED: OnceLock<()> = OnceLock::new();
static SPAN_STATE: OnceLock<Mutex<MainThreadSpanState>> = OnceLock::new();

#[derive(Clone, Debug)]
struct ActiveSpanEntry {
    name: &'static str,
    started_at: Instant,
}

#[derive(Default)]
struct MainThreadSpanState {
    stack: Vec<ActiveSpanEntry>,
    last_completed: Option<(&'static str, u64)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SpanSnapshot {
    active_span: Option<&'static str>,
    active_span_ms: Option<u64>,
    active_stack: Vec<&'static str>,
    last_completed_span: Option<&'static str>,
    last_completed_ms: Option<u64>,
}

fn span_state() -> &'static Mutex<MainThreadSpanState> {
    SPAN_STATE.get_or_init(|| Mutex::new(MainThreadSpanState::default()))
}

fn capture_span_snapshot(now: Instant) -> SpanSnapshot {
    let Ok(guard) = span_state().lock() else {
        return SpanSnapshot {
            active_span: None,
            active_span_ms: None,
            active_stack: Vec::new(),
            last_completed_span: None,
            last_completed_ms: None,
        };
    };
    let active = guard.stack.last();
    SpanSnapshot {
        active_span: active.map(|entry| entry.name),
        active_span_ms: active.map(|entry| now.saturating_duration_since(entry.started_at).as_millis() as u64),
        active_stack: guard.stack.iter().map(|entry| entry.name).collect(),
        last_completed_span: guard.last_completed.map(|(name, _)| name),
        last_completed_ms: guard.last_completed.map(|(_, ms)| ms),
    }
}

pub(crate) struct MainThreadSpan {
    app: Option<AppHandle>,
    name: &'static str,
    started_at: Instant,
}

/// Records an active operation running on (or blocking) the UI main thread so the
/// watchdog can report the exact call site if the main thread becomes unresponsive.
/// Also emits a warning log when the span completes slower than `SLOW_SPAN_THRESHOLD_MS`.
pub(crate) fn enter_span(app: Option<&AppHandle>, name: &'static str) -> MainThreadSpan {
    let started_at = Instant::now();
    if let Ok(mut guard) = span_state().lock() {
        guard.stack.push(ActiveSpanEntry { name, started_at });
    }
    MainThreadSpan {
        app: app.cloned(),
        name,
        started_at,
    }
}

impl Drop for MainThreadSpan {
    fn drop(&mut self) {
        let elapsed_ms = self.started_at.elapsed().as_millis() as u64;
        if let Ok(mut guard) = span_state().lock() {
            if let Some(pos) = guard.stack.iter().rposition(|entry| entry.name == self.name) {
                guard.stack.remove(pos);
            }
            guard.last_completed = Some((self.name, elapsed_ms));
        }
        if elapsed_ms >= SLOW_SPAN_THRESHOLD_MS {
            if let Some(app) = self.app.as_ref() {
                crate::logging::write_app_log(
                    app,
                    "warn",
                    "ui-watchdog",
                    "Slow main-thread operation",
                    Some(&serde_json::json!({
                        "pid": std::process::id(),
                        "span": self.name,
                        "durationMs": elapsed_ms,
                    })),
                );
            }
        }
    }
}

fn next_stall_report_secs(report_count: usize) -> u64 {
    if let Some(&secs) = STALL_REPORT_SCHEDULE_SECS.get(report_count) {
        return secs;
    }
    let last_scheduled = *STALL_REPORT_SCHEDULE_SECS.last().unwrap_or(&60);
    let extra = (report_count - STALL_REPORT_SCHEDULE_SECS.len() + 1) as u64;
    last_scheduled.saturating_add(extra.saturating_mul(STALL_REPEAT_INTERVAL_SECS))
}

fn build_watchdog_details(
    app: &AppHandle,
    probe_id: u64,
    stalled_ms: u64,
    report_index: usize,
    snapshot: &SpanSnapshot,
) -> serde_json::Value {
    let mut window_labels: Vec<String> = app.webview_windows().keys().cloned().collect();
    window_labels.sort();
    serde_json::json!({
        "pid": std::process::id(),
        "probeId": probe_id,
        "stalledMs": stalled_ms,
        "reportIndex": report_index,
        "activeSpan": snapshot.active_span,
        "activeSpanMs": snapshot.active_span_ms,
        "activeStack": snapshot.active_stack,
        "lastCompletedSpan": snapshot.last_completed_span,
        "lastCompletedMs": snapshot.last_completed_ms,
        "windowLabels": window_labels,
    })
}

/// Starts a lightweight background thread that periodically probes the UI main thread
/// via `run_on_main_thread`. Produces zero logs while healthy; logs stall & recovery
/// diagnostics immediately if the UI thread stops processing events.
pub(crate) fn start(app: AppHandle) {
    if WATCHDOG_STARTED.set(()).is_err() {
        return;
    }

    let _ = std::thread::Builder::new()
        .name("snack-ui-watchdog".to_string())
        .spawn(move || {
            let ack = Arc::new(AtomicU64::new(0));
            let mut probe_id: u64 = 0;

            loop {
                std::thread::sleep(PROBE_INTERVAL);
                probe_id = probe_id.wrapping_add(1).max(1);
                let sent_at = Instant::now();
                let ack_for_main = Arc::clone(&ack);

                if let Err(error) = app.run_on_main_thread(move || {
                    ack_for_main.store(probe_id, Ordering::Release);
                }) {
                    crate::logging::write_app_log(
                        &app,
                        "warn",
                        "ui-watchdog",
                        "Failed to dispatch main-thread watchdog probe",
                        Some(&serde_json::json!({
                            "pid": std::process::id(),
                            "probeId": probe_id,
                            "error": error.to_string(),
                        })),
                    );
                    crate::logging::flush();
                    break;
                }

                let mut report_count: usize = 0;
                loop {
                    if ack.load(Ordering::Acquire) == probe_id {
                        if report_count > 0 {
                            let stalled_ms = sent_at.elapsed().as_millis() as u64;
                            let snapshot = capture_span_snapshot(Instant::now());
                            crate::logging::write_app_log(
                                &app,
                                "info",
                                "ui-watchdog",
                                "Main thread recovered",
                                Some(&build_watchdog_details(
                                    &app,
                                    probe_id,
                                    stalled_ms,
                                    report_count,
                                    &snapshot,
                                )),
                            );
                            crate::logging::flush();
                        }
                        break;
                    }

                    let elapsed = sent_at.elapsed();
                    let next_secs = next_stall_report_secs(report_count);
                    if elapsed >= STALL_THRESHOLD && elapsed.as_secs() >= next_secs {
                        report_count += 1;
                        let stalled_ms = elapsed.as_millis() as u64;
                        let snapshot = capture_span_snapshot(Instant::now());
                        crate::logging::write_app_log(
                            &app,
                            "warn",
                            "ui-watchdog",
                            "Main thread unresponsive",
                            Some(&build_watchdog_details(
                                &app,
                                probe_id,
                                stalled_ms,
                                report_count,
                                &snapshot,
                            )),
                        );
                        crate::logging::flush();
                    }

                    std::thread::sleep(POLL_STEP);
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stall_report_schedule_backs_off_then_repeats_every_minute() {
        assert_eq!(next_stall_report_secs(0), 5);
        assert_eq!(next_stall_report_secs(1), 15);
        assert_eq!(next_stall_report_secs(2), 30);
        assert_eq!(next_stall_report_secs(3), 60);
        assert_eq!(next_stall_report_secs(4), 120);
        assert_eq!(next_stall_report_secs(5), 180);
    }

    #[test]
    fn nested_spans_track_active_stack_and_last_completed() {
        let outer = enter_span(None, "test.outer");
        {
            let _inner = enter_span(None, "test.inner");
            let snap = capture_span_snapshot(Instant::now());
            assert_eq!(snap.active_span, Some("test.inner"));
            assert!(snap.active_stack.ends_with(&["test.outer", "test.inner"]));
        }
        let after_inner = capture_span_snapshot(Instant::now());
        assert_eq!(after_inner.active_span, Some("test.outer"));
        assert_eq!(after_inner.last_completed_span, Some("test.inner"));
        drop(outer);
        let after_outer = capture_span_snapshot(Instant::now());
        assert_eq!(after_outer.last_completed_span, Some("test.outer"));
    }
}
