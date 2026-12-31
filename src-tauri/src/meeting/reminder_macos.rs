//! Opt-in macOS meeting-activity monitor.
//!
//! ScreenCaptureKit is filtered to one known meeting application. Audio
//! samples are reduced to RMS energy in memory and are never persisted.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::{after, bounded, unbounded, Receiver, Sender};
use objc2_app_kit::NSWorkspace;
use screencapturekit::cm::{CMSampleBuffer, CMTime};
use screencapturekit::prelude::{
    SCContentFilter, SCDisplay, SCRunningApplication, SCShareableContent, SCStream,
    SCStreamConfiguration, SCStreamOutputType, SCWindow,
};
use tauri::AppHandle;

use super::capture_macos::AudioInputMonitor;
use super::reminder::{
    claim_reminded_key, is_key_reminded, unclaim_reminded_key, CalendarReminderMeeting,
};

const POLL_INTERVAL: Duration = Duration::from_secs(8);
const CALENDAR_SCK_MAX_BACKOFF: Duration = Duration::from_secs(30);
const ACTIVE_PROBE_REFRESH_INTERVAL: Duration = Duration::from_secs(60);
const IDLE_WAIT: Duration = Duration::from_secs(60);
const COOLDOWN: Duration = Duration::from_secs(10 * 60);
const ERROR_LOG_INTERVAL: Duration = Duration::from_secs(5 * 60);
const AUDIO_SAMPLE_RATE: f64 = 16_000.0;
const AUDIO_RMS_THRESHOLD: f64 = 0.002;
const ACTIVE_AUDIO_TRIGGER_SECONDS: f64 = 3.0;

pub(crate) struct ReminderControl {
    sender: Sender<ReminderCommand>,
}

impl ReminderControl {
    pub(crate) fn start(
        app: AppHandle,
        reminded_meetings: Arc<Mutex<HashSet<String>>>,
    ) -> Self {
        let (sender, receiver) = unbounded();
        std::thread::Builder::new()
            .name("snack-meeting-reminder".to_string())
            .spawn(move || run_monitor(app, receiver, reminded_meetings))
            .expect("failed to start recording reminder monitor");
        Self { sender }
    }

    pub(crate) fn set_enabled(&self, enabled: bool) {
        let _ = self.sender.send(ReminderCommand::SetEnabled(enabled));
    }

    pub(crate) fn set_recording_active(&self, active: bool) {
        let _ = self
            .sender
            .send(ReminderCommand::SetRecordingActive(active));
    }

    pub(crate) fn sync_calendar_state(
        &self,
        calendar_connected: bool,
        active_meeting: Option<CalendarReminderMeeting>,
    ) {
        let _ = self.sender.send(ReminderCommand::SyncCalendarState {
            calendar_connected,
            active_meeting,
        });
    }
}

enum ReminderCommand {
    SetEnabled(bool),
    SetRecordingActive(bool),
    SyncCalendarState {
        calendar_connected: bool,
        active_meeting: Option<CalendarReminderMeeting>,
    },
}

struct ReminderRuntime {
    app: AppHandle,
    enabled: bool,
    recording_active: bool,
    calendar_connected: bool,
    calendar_meeting: Option<CalendarReminderMeeting>,
    reminded_meetings: Arc<Mutex<HashSet<String>>>,
    audio_input_monitor: Option<AudioInputMonitor>,
    probe: Option<AudioProbe>,
    next_probe_refresh: Instant,
    sck_poll_interval: Duration,
    active_audio_seconds: f64,
    cooldown_until: Option<Instant>,
    next_poll: Instant,
    last_error_log: Option<Instant>,
}

struct AudioProbe {
    stream: SCStream,
    bundle_identifier: String,
    application_name: String,
}

struct MeetingTarget {
    application: SCRunningApplication,
    display: SCDisplay,
    bundle_identifier: String,
    application_name: String,
}

#[derive(Debug, Clone, Copy)]
struct AudioSignal {
    rms: f64,
    duration_seconds: f64,
}

fn run_monitor(
    app: AppHandle,
    command_rx: Receiver<ReminderCommand>,
    reminded_meetings: Arc<Mutex<HashSet<String>>>,
) {
    let (audio_tx, audio_rx) = bounded(64);
    let (input_tx, input_rx) = bounded(16);
    let mut runtime = ReminderRuntime::new(app, reminded_meetings);
    loop {
        let wait = runtime.wait_duration();
        let poll_timer = after(wait);
        crossbeam_channel::select! {
            recv(command_rx) -> command => {
                let Ok(command) = command else { break };
                runtime.handle_command(command, &input_tx);
            }
            recv(input_rx) -> active => {
                if let Ok(active) = active { runtime.handle_audio_input_change(active); }
            }
            recv(audio_rx) -> signal => {
                if let Ok(signal) = signal { runtime.handle_audio(signal); }
            }
            recv(poll_timer) -> _ => runtime.poll(&audio_tx),
        }
    }
    runtime.stop_audio_input_monitor();
    runtime.stop_probe();
}

impl ReminderRuntime {
    fn new(app: AppHandle, reminded_meetings: Arc<Mutex<HashSet<String>>>) -> Self {
        let now = Instant::now();
        Self {
            app,
            enabled: false,
            recording_active: false,
            calendar_connected: false,
            calendar_meeting: None,
            reminded_meetings,
            audio_input_monitor: None,
            probe: None,
            next_probe_refresh: now,
            sck_poll_interval: POLL_INTERVAL,
            active_audio_seconds: 0.0,
            cooldown_until: None,
            next_poll: now,
            last_error_log: None,
        }
    }

    fn active_calendar_meeting_pending(&self) -> Option<&CalendarReminderMeeting> {
        if !self.calendar_connected || self.recording_active {
            return None;
        }
        let meeting = self.calendar_meeting.as_ref()?;
        if is_key_reminded(&self.reminded_meetings, &meeting.meeting_key) {
            return None;
        }
        Some(meeting)
    }

    fn wait_duration(&self) -> Duration {
        if self.recording_active {
            return IDLE_WAIT;
        }
        if self.calendar_connected {
            if self.active_calendar_meeting_pending().is_none() {
                return IDLE_WAIT;
            }
            return self.next_poll.saturating_duration_since(Instant::now());
        }
        if !self.enabled {
            return IDLE_WAIT;
        }
        self.next_poll.saturating_duration_since(Instant::now())
    }

    fn handle_command(&mut self, command: ReminderCommand, input_tx: &Sender<bool>) {
        match command {
            ReminderCommand::SetEnabled(enabled) => self.set_enabled(enabled),
            ReminderCommand::SetRecordingActive(active) => self.set_recording_active(active),
            ReminderCommand::SyncCalendarState {
                calendar_connected,
                active_meeting,
            } => self.sync_calendar_state(calendar_connected, active_meeting, input_tx),
        }
    }

    fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        self.sck_poll_interval = POLL_INTERVAL;
        self.next_poll = Instant::now();
        if enabled || self.calendar_connected {
            return;
        }
        self.stop_probe();
        super::overlay::hide_recording_reminder(&self.app);
    }

    fn set_recording_active(&mut self, active: bool) {
        self.recording_active = active;
        self.sck_poll_interval = POLL_INTERVAL;
        self.next_poll = Instant::now();
        if active {
            self.stop_audio_input_monitor();
            self.stop_probe();
            super::overlay::hide_recording_reminder(&self.app);
        }
    }

    fn sync_calendar_state(
        &mut self,
        calendar_connected: bool,
        active_meeting: Option<CalendarReminderMeeting>,
        input_tx: &Sender<bool>,
    ) {
        let previous_connected = self.calendar_connected;
        let previous_key = self
            .calendar_meeting
            .as_ref()
            .map(|meeting| meeting.meeting_key.clone());
        let next_key = active_meeting
            .as_ref()
            .map(|meeting| meeting.meeting_key.clone());

        self.calendar_connected = calendar_connected;
        self.calendar_meeting = if calendar_connected {
            active_meeting
        } else {
            None
        };
        self.sck_poll_interval = POLL_INTERVAL;
        self.next_poll = Instant::now();

        if !calendar_connected {
            self.stop_audio_input_monitor();
            if previous_connected {
                self.stop_probe();
                super::overlay::hide_calendar_recording_reminder(&self.app, None);
            }
            return;
        }

        if !previous_connected {
            // Switching into calendar-driven mode suppresses the standalone audio monitor.
            self.stop_probe();
        }
        if let Some(prev) = previous_key {
            if next_key.as_deref() != Some(prev.as_str()) {
                self.stop_probe();
                super::overlay::hide_calendar_recording_reminder(&self.app, Some(&prev));
            }
        } else if next_key.is_none() {
            self.stop_probe();
        }

        if self.active_calendar_meeting_pending().is_some() {
            self.ensure_audio_input_monitor(input_tx);
            if super::capture_macos::audio_input_active() {
                if let Some(meeting) = self.active_calendar_meeting_pending().cloned() {
                    self.trigger_calendar_reminder(meeting);
                }
            }
        } else {
            self.stop_audio_input_monitor();
        }
    }

    fn ensure_audio_input_monitor(&mut self, input_tx: &Sender<bool>) {
        if self.audio_input_monitor.is_none() {
            self.audio_input_monitor = AudioInputMonitor::start(input_tx.clone());
        }
    }

    fn stop_audio_input_monitor(&mut self) {
        self.audio_input_monitor = None;
    }

    fn handle_audio_input_change(&mut self, active: bool) {
        if !active {
            return;
        }
        if let Some(meeting) = self.active_calendar_meeting_pending().cloned() {
            self.trigger_calendar_reminder(meeting);
        }
    }

    fn poll(&mut self, audio_tx: &Sender<AudioSignal>) {
        if self.calendar_connected {
            self.poll_calendar(audio_tx);
            return;
        }
        self.next_poll = Instant::now() + POLL_INTERVAL;
        if !self.should_probe() {
            return;
        }
        self.ensure_sck_probe(audio_tx);
    }

    fn poll_calendar(&mut self, audio_tx: &Sender<AudioSignal>) {
        let Some(meeting) = self.active_calendar_meeting_pending().cloned() else {
            self.stop_audio_input_monitor();
            self.stop_probe();
            return;
        };
        // Signal 1: microphone in use (primarily event-driven via Core Audio property listener;
        // also checked here as a lightweight safety fallback).
        if super::capture_macos::audio_input_active() {
            self.trigger_calendar_reminder(meeting);
            return;
        }
        // Signal 2: known meeting app playing audio (ScreenCaptureKit, only if already authorized).
        if !core_graphics::access::ScreenCaptureAccess.preflight() {
            self.stop_probe();
            self.next_poll = Instant::now() + self.sck_poll_interval;
            self.sck_poll_interval = next_sck_backoff(self.sck_poll_interval);
            return;
        }
        self.ensure_sck_probe(audio_tx);
        if self.probe.is_some() {
            self.sck_poll_interval = POLL_INTERVAL;
            self.next_poll = Instant::now() + POLL_INTERVAL;
        } else {
            self.next_poll = Instant::now() + self.sck_poll_interval;
            self.sck_poll_interval = next_sck_backoff(self.sck_poll_interval);
        }
    }

    fn ensure_sck_probe(&mut self, audio_tx: &Sender<AudioSignal>) {
        let current_probe = self
            .probe
            .as_ref()
            .map(|probe| probe.bundle_identifier.as_str());
        let frontmost_bundle = frontmost_bundle_identifier();
        let now = Instant::now();
        if !should_enumerate_shareable_content(
            current_probe,
            frontmost_bundle.as_deref(),
            now >= self.next_probe_refresh,
        ) {
            return;
        }
        let content = match shareable_content() {
            Ok(content) => content,
            Err(error) => {
                self.log_probe_error(&format!("无法检查会议应用: {error}"));
                self.stop_probe();
                return;
            }
        };
        self.next_probe_refresh = now + ACTIVE_PROBE_REFRESH_INTERVAL;
        let preferred = choose_preferred_bundle(frontmost_bundle.as_deref(), current_probe);
        let Some(target) = select_meeting_target(&content, preferred) else {
            self.stop_probe();
            return;
        };
        if !probe_target_changed(current_probe, &target.bundle_identifier) {
            return;
        }
        self.stop_probe();
        if let Err(error) = self.start_probe(target, audio_tx.clone()) {
            self.log_probe_error(&error);
        }
    }

    fn should_probe(&mut self) -> bool {
        // This optional legacy monitor must never request screen access in the
        // background. Meeting recording itself now uses a Core Audio tap.
        if !core_graphics::access::ScreenCaptureAccess.preflight() {
            return false;
        }
        if self.calendar_connected || !self.enabled || self.recording_active {
            return false;
        }
        if self
            .cooldown_until
            .is_some_and(|deadline| deadline > Instant::now())
        {
            return false;
        }
        self.cooldown_until = None;
        true
    }

    fn start_probe(
        &mut self,
        target: MeetingTarget,
        audio_tx: Sender<AudioSignal>,
    ) -> Result<(), String> {
        let filter = SCContentFilter::create()
            .with_display(&target.display)
            .with_including_applications(&[&target.application], &[])
            .build();
        let frame_interval = CMTime::new(1, 1);
        let config = SCStreamConfiguration::new()
            .with_captures_audio(true)
            .with_excludes_current_process_audio(true)
            .with_sample_rate(AUDIO_SAMPLE_RATE as i32)
            .with_channel_count(1)
            .with_width(2)
            .with_height(2)
            .with_minimum_frame_interval(&frame_interval)
            .with_queue_depth(1);
        let mut stream = SCStream::new(&filter, &config);
        let handler = stream.add_output_handler(
            move |sample: CMSampleBuffer, output_type| {
                if output_type != SCStreamOutputType::Audio {
                    return;
                }
                if let Some(signal) = audio_signal(&sample) {
                    let _ = audio_tx.try_send(signal);
                }
            },
            SCStreamOutputType::Audio,
        );
        if handler.is_none() {
            return Err("无法监听会议应用音频".to_string());
        }
        stream
            .start_capture()
            .map_err(|error| format!("会议应用音频探测启动失败: {error}"))?;
        self.active_audio_seconds = 0.0;
        self.probe = Some(AudioProbe {
            stream,
            bundle_identifier: target.bundle_identifier,
            application_name: target.application_name,
        });
        Ok(())
    }

    fn handle_audio(&mut self, signal: AudioSignal) {
        if self.recording_active || self.probe.is_none() {
            return;
        }
        if self.calendar_connected {
            let Some(meeting) = self.active_calendar_meeting_pending().cloned() else {
                self.stop_probe();
                return;
            };
            self.active_audio_seconds = next_active_audio_seconds(
                self.active_audio_seconds,
                signal.rms,
                signal.duration_seconds,
            );
            if self.active_audio_seconds >= ACTIVE_AUDIO_TRIGGER_SECONDS {
                self.trigger_calendar_reminder(meeting);
            }
            return;
        }
        if !self.enabled {
            return;
        }
        self.active_audio_seconds = next_active_audio_seconds(
            self.active_audio_seconds,
            signal.rms,
            signal.duration_seconds,
        );
        if self.active_audio_seconds < ACTIVE_AUDIO_TRIGGER_SECONDS {
            return;
        }
        let application_name = self
            .probe
            .as_ref()
            .map(|probe| probe.application_name.clone())
            .unwrap_or_else(|| "会议应用".to_string());
        self.stop_probe();
        self.cooldown_until = Some(Instant::now() + COOLDOWN);
        if let Err(error) = super::overlay::show_recording_reminder(&self.app, &application_name) {
            self.log_probe_error(&error);
        }
    }

    fn trigger_calendar_reminder(&mut self, meeting: CalendarReminderMeeting) {
        self.stop_probe();
        if !claim_reminded_key(&self.reminded_meetings, &meeting.meeting_key) {
            self.stop_audio_input_monitor();
            self.calendar_meeting = None;
            return;
        }
        if let Err(error) = super::overlay::show_calendar_recording_reminder(
            &self.app,
            meeting.meeting_key.clone(),
            meeting.title.clone(),
            true,
        ) {
            unclaim_reminded_key(&self.reminded_meetings, &meeting.meeting_key);
            self.log_probe_error(&error);
            return;
        }
        self.stop_audio_input_monitor();
        self.calendar_meeting = None;
    }

    fn stop_probe(&mut self) {
        if let Some(probe) = self.probe.take() {
            let _ = probe.stream.stop_capture();
        }
        self.active_audio_seconds = 0.0;
    }

    fn log_probe_error(&mut self, error: &str) {
        let now = Instant::now();
        if self
            .last_error_log
            .is_some_and(|last| now.duration_since(last) < ERROR_LOG_INTERVAL)
        {
            return;
        }
        self.last_error_log = Some(now);
        crate::logging::write_app_log(
            &self.app,
            "warn",
            "meeting-reminder",
            "meeting reminder probe failed",
            Some(&serde_json::json!({ "error": error })),
        );
    }
}

fn shareable_content() -> Result<SCShareableContent, String> {
    SCShareableContent::create()
        .with_exclude_desktop_windows(true)
        .with_on_screen_windows_only(false)
        .get()
        .map_err(|error| error.to_string())
}

fn select_meeting_target(
    content: &SCShareableContent,
    preferred_bundle: Option<&str>,
) -> Option<MeetingTarget> {
    let applications = content.applications();
    let windows = content.windows();
    let selected_window = select_meeting_window(&windows, preferred_bundle);
    let selected_bundle = selected_window
        .as_ref()
        .and_then(window_bundle_identifier)
        .or_else(|| select_dedicated_application(&applications, preferred_bundle))?;
    let application = applications
        .iter()
        .find(|application| application.bundle_identifier() == selected_bundle)?
        .clone();
    let displays = content.displays();
    let display = select_display(&displays, selected_window.as_ref())?;
    Some(MeetingTarget {
        application,
        display,
        application_name: meeting_application_name(&selected_bundle)?.to_string(),
        bundle_identifier: selected_bundle,
    })
}

fn select_meeting_window(windows: &[SCWindow], preferred: Option<&str>) -> Option<SCWindow> {
    windows
        .iter()
        .find(|window| {
            window_bundle_identifier(window).as_deref() == preferred
                && window_suggests_meeting(window)
        })
        .or_else(|| {
            windows
                .iter()
                .find(|window| window_title_explicitly_suggests_meeting(window))
        })
        .or_else(|| {
            windows
                .iter()
                .find(|window| window_suggests_meeting(window))
        })
        .cloned()
}

fn window_title_explicitly_suggests_meeting(window: &SCWindow) -> bool {
    window_bundle_identifier(window)
        .is_some_and(|bundle| meeting_application_name(&bundle).is_some())
        && title_suggests_meeting(window.title().as_deref())
}

fn frontmost_bundle_identifier() -> Option<String> {
    NSWorkspace::sharedWorkspace()
        .frontmostApplication()
        .and_then(|application| application.bundleIdentifier())
        .map(|bundle| bundle.to_string())
}

fn choose_preferred_bundle<'a>(
    frontmost_bundle: Option<&'a str>,
    current_probe: Option<&'a str>,
) -> Option<&'a str> {
    frontmost_bundle
        .filter(|bundle| meeting_application_name(bundle).is_some())
        .or(current_probe)
}

fn probe_target_changed(current_probe: Option<&str>, selected_bundle: &str) -> bool {
    current_probe != Some(selected_bundle)
}

fn next_sck_backoff(current: Duration) -> Duration {
    current.saturating_mul(2).min(CALENDAR_SCK_MAX_BACKOFF)
}

fn should_enumerate_shareable_content(
    current_probe: Option<&str>,
    frontmost_bundle: Option<&str>,
    refresh_due: bool,
) -> bool {
    let Some(active_bundle) = current_probe else {
        return true;
    };
    if refresh_due {
        return true;
    }
    frontmost_bundle
        .is_some_and(|bundle| bundle != active_bundle && meeting_application_name(bundle).is_some())
}

fn select_dedicated_application(
    applications: &[SCRunningApplication],
    preferred: Option<&str>,
) -> Option<String> {
    applications
        .iter()
        .find(|application| {
            let bundle = application.bundle_identifier();
            Some(bundle.as_str()) == preferred && is_dedicated_meeting_bundle(&bundle)
        })
        .or_else(|| {
            applications
                .iter()
                .find(|application| is_dedicated_meeting_bundle(&application.bundle_identifier()))
        })
        .map(SCRunningApplication::bundle_identifier)
}

fn window_suggests_meeting(window: &SCWindow) -> bool {
    let Some(bundle) = window_bundle_identifier(window) else {
        return false;
    };
    window_values_suggest_meeting(
        &bundle,
        window.title().as_deref(),
        window.frame().width,
        window.frame().height,
    )
}

fn window_values_suggest_meeting(
    bundle: &str,
    title: Option<&str>,
    width: f64,
    height: f64,
) -> bool {
    if meeting_application_name(bundle).is_none() {
        return false;
    }
    if title_suggests_meeting(title) {
        return true;
    }
    is_dedicated_meeting_bundle(bundle) && width >= 160.0 && height >= 100.0
}

fn title_suggests_meeting(title: Option<&str>) -> bool {
    let title = title.unwrap_or_default().to_lowercase();
    ["会议", "通话", "meeting", "call", "conference", "zoom"]
        .iter()
        .any(|keyword| title.contains(keyword))
}

fn window_bundle_identifier(window: &SCWindow) -> Option<String> {
    window
        .owning_application()
        .map(|application| application.bundle_identifier())
}

fn select_display(displays: &[SCDisplay], window: Option<&SCWindow>) -> Option<SCDisplay> {
    let preferred = window.and_then(|window| {
        let center = window.frame().center();
        displays.iter().find(|display| {
            let frame = display.frame();
            center.x >= frame.min_x()
                && center.x <= frame.max_x()
                && center.y >= frame.min_y()
                && center.y <= frame.max_y()
        })
    });
    preferred.or_else(|| displays.first()).cloned()
}

fn meeting_application_name(bundle: &str) -> Option<&'static str> {
    match bundle {
        "com.tencent.wwmapp" => Some("企业微信·会议"),
        "com.electron.lark" | "com.bytedance.ee.lark" => Some("飞书会议"),
        "com.tencent.meeting" | "com.tencent.wemeet" => Some("腾讯会议"),
        "us.zoom.xos" => Some("Zoom"),
        _ => None,
    }
}

fn is_dedicated_meeting_bundle(bundle: &str) -> bool {
    matches!(
        bundle,
        "com.tencent.wwmapp" | "com.tencent.meeting" | "com.tencent.wemeet" | "us.zoom.xos"
    )
}

fn audio_signal(sample: &CMSampleBuffer) -> Option<AudioSignal> {
    let samples = sample_buffer_to_f32_mono(sample)?;
    if samples.is_empty() {
        return None;
    }
    let squared_sum = samples
        .iter()
        .map(|sample| f64::from(*sample) * f64::from(*sample))
        .sum::<f64>();
    Some(AudioSignal {
        rms: (squared_sum / samples.len() as f64).sqrt(),
        duration_seconds: samples.len() as f64 / AUDIO_SAMPLE_RATE,
    })
}

fn next_active_audio_seconds(current: f64, rms: f64, duration: f64) -> f64 {
    if rms >= AUDIO_RMS_THRESHOLD {
        current + duration.max(0.0)
    } else {
        (current - duration.max(0.0) * 0.5).max(0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_meeting_apps_match_the_reference_set() {
        assert_eq!(
            meeting_application_name("com.electron.lark"),
            Some("飞书会议")
        );
        assert_eq!(
            meeting_application_name("com.tencent.wwmapp"),
            Some("企业微信·会议")
        );
        assert_eq!(meeting_application_name("com.tencent.WeWorkMac"), None);
        assert_eq!(
            meeting_application_name("com.tencent.meeting"),
            Some("腾讯会议")
        );
        assert_eq!(meeting_application_name("us.zoom.xos"), Some("Zoom"));
        assert_eq!(meeting_application_name("com.example.other"), None);
    }

    #[test]
    fn collaboration_apps_require_a_meeting_like_window_title() {
        assert!(window_values_suggest_meeting(
            "com.electron.lark",
            Some("产品会议"),
            900.0,
            700.0,
        ));
        assert!(!window_values_suggest_meeting(
            "com.electron.lark",
            Some("飞书消息"),
            900.0,
            700.0,
        ));
        assert!(!window_values_suggest_meeting(
            "com.tencent.WeWorkMac",
            Some("项目会议通话"),
            900.0,
            700.0,
        ));
    }

    #[test]
    fn dedicated_meeting_apps_accept_a_meaningful_window() {
        assert!(is_dedicated_meeting_bundle("com.tencent.wwmapp"));
        assert!(!is_dedicated_meeting_bundle("com.tencent.WeWorkMac"));
        assert!(!is_dedicated_meeting_bundle("com.electron.lark"));
        assert!(is_dedicated_meeting_bundle("com.tencent.meeting"));
        assert!(is_dedicated_meeting_bundle("us.zoom.xos"));
        assert!(window_values_suggest_meeting(
            "com.tencent.meeting",
            None,
            640.0,
            480.0,
        ));
        assert!(!window_values_suggest_meeting(
            "com.tencent.meeting",
            None,
            120.0,
            80.0,
        ));
    }

    #[test]
    fn explicit_meeting_titles_are_recognized_across_clients() {
        assert!(title_suggests_meeting(Some("腾讯会议")));
        assert!(title_suggests_meeting(Some("Weekly Product Call")));
        assert!(!title_suggests_meeting(Some("企业微信")));
    }

    #[test]
    fn frontmost_meeting_app_outranks_the_current_background_probe() {
        assert_eq!(
            choose_preferred_bundle(Some("com.tencent.meeting"), Some("com.tencent.wwmapp")),
            Some("com.tencent.meeting")
        );
        assert_eq!(
            choose_preferred_bundle(Some("cn.yaowutech.snack"), Some("com.tencent.wwmapp")),
            Some("com.tencent.wwmapp")
        );
        assert!(probe_target_changed(
            Some("com.tencent.wwmapp"),
            "com.tencent.meeting"
        ));
        assert!(!probe_target_changed(
            Some("com.tencent.meeting"),
            "com.tencent.meeting"
        ));
    }

    #[test]
    fn audio_activity_accumulates_and_quiet_periods_decay() {
        let active = next_active_audio_seconds(2.5, AUDIO_RMS_THRESHOLD, 0.75);
        assert!(active >= ACTIVE_AUDIO_TRIGGER_SECONDS);
        assert_eq!(next_active_audio_seconds(1.0, 0.0, 1.0), 0.5);
        assert_eq!(next_active_audio_seconds(0.2, 0.0, 1.0), 0.0);
    }

    #[test]
    fn timing_and_thresholds_match_the_reference_behavior() {
        assert_eq!(POLL_INTERVAL, Duration::from_secs(8));
        assert_eq!(CALENDAR_SCK_MAX_BACKOFF, Duration::from_secs(30));
        assert_eq!(ACTIVE_PROBE_REFRESH_INTERVAL, Duration::from_secs(60));
        assert_eq!(COOLDOWN, Duration::from_secs(10 * 60));
        assert_eq!(AUDIO_RMS_THRESHOLD, 0.002);
        assert_eq!(ACTIVE_AUDIO_TRIGGER_SECONDS, 3.0);
    }

    #[test]
    fn sck_enumeration_skips_when_probe_is_active_unless_switching_meeting_apps_or_refresh_due() {
        assert!(should_enumerate_shareable_content(None, None, false));
        assert!(!should_enumerate_shareable_content(
            Some("us.zoom.xos"),
            Some("us.zoom.xos"),
            false
        ));
        assert!(!should_enumerate_shareable_content(
            Some("us.zoom.xos"),
            Some("cn.yaowutech.snack"),
            false
        ));
        assert!(should_enumerate_shareable_content(
            Some("us.zoom.xos"),
            Some("com.tencent.meeting"),
            false
        ));
        assert!(should_enumerate_shareable_content(
            Some("us.zoom.xos"),
            Some("cn.yaowutech.snack"),
            true
        ));
        assert_eq!(next_sck_backoff(Duration::from_secs(8)), Duration::from_secs(16));
        assert_eq!(next_sck_backoff(Duration::from_secs(16)), Duration::from_secs(30));
        assert_eq!(next_sck_backoff(Duration::from_secs(30)), Duration::from_secs(30));
    }
}

/// Extract f32 mono samples from an SCK audio sample buffer.
fn sample_buffer_to_f32_mono(sample: &CMSampleBuffer) -> Option<Vec<f32>> {
    let num_samples = usize::try_from(sample.num_samples()).ok()?;
    if num_samples == 0 {
        return None;
    }
    let list = sample.audio_buffer_list()?;
    let mut mono = Vec::with_capacity(num_samples);
    for index in 0..list.num_buffers() {
        let buffer = list.get(index)?;
        let data = buffer.data();
        if data.is_empty() {
            continue;
        }
        let bytes_per_sample = data.len() / num_samples;
        if bytes_per_sample == 0 {
            continue;
        }
        mono.extend(super::capture::pcm_bytes_to_f32_mono(data, bytes_per_sample));
    }
    if mono.is_empty() {
        return None;
    }
    // With channel_count = 1 the OS delivers deinterleaved mono float32; if
    // more buffers arrive, average them frame-wise.
    let channels = list.num_buffers().max(1);
    if channels > 1 {
        let frames = mono.len() / channels;
        let mut mixed = Vec::with_capacity(frames);
        for frame in 0..frames {
            let mut sum = 0.0f32;
            for channel in 0..channels {
                sum += mono[frame * channels + channel];
            }
            mixed.push(sum / channels as f32);
        }
        Some(mixed)
    } else {
        Some(mono)
    }
}
