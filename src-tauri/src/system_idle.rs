//! Cross-platform OS-level input idle time and screen-lock / sleep state queries.

use std::sync::atomic::{AtomicU8, Ordering};

use serde::Serialize;

const FLAG_SCREEN_ASLEEP: u8 = 1 << 0;
const FLAG_SYSTEM_ASLEEP: u8 = 1 << 1;
const FLAG_SESSION_INACTIVE: u8 = 1 << 2;
const FLAG_SCREEN_LOCKED: u8 = 1 << 3;

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SystemIdleSnapshot {
    pub(crate) idle_seconds: u64,
    pub(crate) locked_or_asleep: bool,
}

struct LockSleepState(AtomicU8);

impl LockSleepState {
    const fn new() -> Self {
        Self(AtomicU8::new(0))
    }

    #[allow(dead_code)]
    fn on_screen_sleep(&self) {
        self.0.fetch_or(FLAG_SCREEN_ASLEEP, Ordering::Relaxed);
    }

    #[allow(dead_code)]
    fn on_screen_wake(&self) {
        self.0
            .fetch_and(!(FLAG_SCREEN_ASLEEP | FLAG_SYSTEM_ASLEEP), Ordering::Relaxed);
    }

    #[allow(dead_code)]
    fn on_system_sleep(&self) {
        self.0.fetch_or(FLAG_SYSTEM_ASLEEP, Ordering::Relaxed);
    }

    #[allow(dead_code)]
    fn on_system_wake(&self) {
        self.0.fetch_and(!FLAG_SYSTEM_ASLEEP, Ordering::Relaxed);
    }

    #[allow(dead_code)]
    fn on_session_resign(&self) {
        self.0.fetch_or(FLAG_SESSION_INACTIVE, Ordering::Relaxed);
    }

    #[allow(dead_code)]
    fn on_session_become_active(&self) {
        self.0.fetch_and(
            !(FLAG_SESSION_INACTIVE | FLAG_SYSTEM_ASLEEP | FLAG_SCREEN_ASLEEP),
            Ordering::Relaxed,
        );
    }

    #[allow(dead_code)]
    fn on_screen_lock(&self) {
        self.0.fetch_or(FLAG_SCREEN_LOCKED, Ordering::Relaxed);
    }

    #[allow(dead_code)]
    fn on_screen_unlock(&self) {
        self.0.fetch_and(
            !(FLAG_SCREEN_LOCKED | FLAG_SYSTEM_ASLEEP | FLAG_SCREEN_ASLEEP),
            Ordering::Relaxed,
        );
    }

    fn is_locked_or_asleep(&self) -> bool {
        self.0.load(Ordering::Relaxed) != 0
    }
}

static LOCK_SLEEP_STATE: LockSleepState = LockSleepState::new();

pub(crate) fn initialize(app: &tauri::AppHandle) {
    #[cfg(target_os = "macos")]
    macos::initialize(app);

    #[cfg(target_os = "windows")]
    windows_platform::initialize(app);

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let _ = app;
}

pub(crate) fn current_idle_snapshot() -> Result<SystemIdleSnapshot, String> {
    let idle_seconds = platform_idle_seconds()?;
    Ok(SystemIdleSnapshot {
        idle_seconds,
        locked_or_asleep: LOCK_SLEEP_STATE.is_locked_or_asleep(),
    })
}

#[cfg(target_os = "macos")]
fn platform_idle_seconds() -> Result<u64, String> {
    macos::idle_seconds()
}

#[cfg(target_os = "windows")]
fn platform_idle_seconds() -> Result<u64, String> {
    windows_platform::idle_seconds()
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn platform_idle_seconds() -> Result<u64, String> {
    Ok(0)
}

#[allow(dead_code)]
fn elapsed_seconds_from_u32_ticks(now_tick: u32, last_input_tick: u32) -> u64 {
    u64::from(now_tick.wrapping_sub(last_input_tick) / 1000)
}

#[allow(dead_code)]
fn clamp_idle_seconds(seconds: f64) -> u64 {
    if !seconds.is_finite() || seconds <= 0.0 {
        return 0;
    }
    let floored = seconds.floor();
    if floored >= u64::MAX as f64 {
        u64::MAX
    } else {
        floored as u64
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicBool, Ordering};

    use block2::RcBlock;
    use objc2::{class, msg_send, rc::Retained, runtime::AnyObject};
    use objc2_app_kit::NSWorkspace;
    use objc2_foundation::NSString;

    use super::{clamp_idle_seconds, LOCK_SLEEP_STATE};

    const CG_EVENT_SOURCE_STATE_COMBINED_SESSION_STATE: i32 = 0;
    const CG_ANY_INPUT_EVENT_TYPE: u32 = u32::MAX;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGEventSourceSecondsSinceLastEventType(state_id: i32, event_type: u32) -> f64;
    }

    static INITIALIZED: AtomicBool = AtomicBool::new(false);

    thread_local! {
        static OBSERVER_TOKENS: RefCell<Vec<Retained<AnyObject>>> =
            const { RefCell::new(Vec::new()) };
    }

    pub(super) fn initialize(app: &tauri::AppHandle) {
        if INITIALIZED.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = app.run_on_main_thread(register_observers);
    }

    pub(super) fn idle_seconds() -> Result<u64, String> {
        let seconds = unsafe {
            CGEventSourceSecondsSinceLastEventType(
                CG_EVENT_SOURCE_STATE_COMBINED_SESSION_STATE,
                CG_ANY_INPUT_EVENT_TYPE,
            )
        };
        Ok(clamp_idle_seconds(seconds))
    }

    fn register_observers() {
        let workspace = NSWorkspace::sharedWorkspace();
        let workspace_center: *mut AnyObject =
            unsafe { msg_send![&*workspace, notificationCenter] };
        if !workspace_center.is_null() {
            add_observer(
                workspace_center,
                "NSWorkspaceScreensDidSleepNotification",
                || LOCK_SLEEP_STATE.on_screen_sleep(),
            );
            add_observer(
                workspace_center,
                "NSWorkspaceScreensDidWakeNotification",
                || LOCK_SLEEP_STATE.on_screen_wake(),
            );
            add_observer(
                workspace_center,
                "NSWorkspaceWillSleepNotification",
                || LOCK_SLEEP_STATE.on_system_sleep(),
            );
            add_observer(
                workspace_center,
                "NSWorkspaceDidWakeNotification",
                || LOCK_SLEEP_STATE.on_system_wake(),
            );
            add_observer(
                workspace_center,
                "NSWorkspaceSessionDidResignActiveNotification",
                || LOCK_SLEEP_STATE.on_session_resign(),
            );
            add_observer(
                workspace_center,
                "NSWorkspaceSessionDidBecomeActiveNotification",
                || LOCK_SLEEP_STATE.on_session_become_active(),
            );
        }

        let distributed_center: *mut AnyObject =
            unsafe { msg_send![class!(NSDistributedNotificationCenter), defaultCenter] };
        if !distributed_center.is_null() {
            add_observer(distributed_center, "com.apple.screenIsLocked", || {
                LOCK_SLEEP_STATE.on_screen_lock();
            });
            add_observer(distributed_center, "com.apple.screenIsUnlocked", || {
                LOCK_SLEEP_STATE.on_screen_unlock();
            });
        }
    }

    fn add_observer(
        center: *mut AnyObject,
        notification_name: &str,
        handler: impl Fn() + 'static,
    ) {
        let name = NSString::from_str(notification_name);
        let block = RcBlock::new(move |_notification: *mut AnyObject| {
            handler();
        });
        let null_object: *const AnyObject = std::ptr::null();
        let null_queue: *const AnyObject = std::ptr::null();
        let token: *mut AnyObject = unsafe {
            msg_send![
                center,
                addObserverForName: &*name,
                object: null_object,
                queue: null_queue,
                usingBlock: &*block
            ]
        };
        if let Some(retained) = unsafe { Retained::retain(token) } {
            OBSERVER_TOKENS.with(|tokens| tokens.borrow_mut().push(retained));
        }
    }
}

#[cfg(target_os = "windows")]
mod windows_platform {
    use std::sync::atomic::{AtomicBool, Ordering};

    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Power::{
        RegisterPowerSettingNotification, POWERBROADCAST_SETTING,
    };
    use windows::Win32::System::RemoteDesktop::{
        WTSRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
    };
    use windows::Win32::System::SystemInformation::GetTickCount;
    use windows::Win32::System::SystemServices::GUID_CONSOLE_DISPLAY_STATE;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, RegisterClassExW,
        DEVICE_NOTIFY_WINDOW_HANDLE, MSG, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND,
        PBT_APMSUSPEND, PBT_POWERSETTINGCHANGE, WINDOW_EX_STYLE, WINDOW_STYLE,
        WM_POWERBROADCAST, WM_WTSSESSION_CHANGE, WNDCLASSEXW, WTS_CONSOLE_CONNECT,
        WTS_CONSOLE_DISCONNECT, WTS_REMOTE_CONNECT, WTS_REMOTE_DISCONNECT, WTS_SESSION_LOCK,
        WTS_SESSION_UNLOCK,
    };

    use super::{elapsed_seconds_from_u32_ticks, LOCK_SLEEP_STATE};

    static INITIALIZED: AtomicBool = AtomicBool::new(false);

    pub(super) fn initialize(app: &tauri::AppHandle) {
        if INITIALIZED.swap(true, Ordering::SeqCst) {
            return;
        }
        let app_handle = app.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("snack-windows-idle-monitor".to_string())
            .spawn(move || {
                if let Err(message) = run_session_power_listener() {
                    crate::logging::write_app_log(
                        &app_handle,
                        "warn",
                        "system-idle",
                        "windows.idle_monitor_unavailable",
                        Some(&serde_json::json!({ "error": message })),
                    );
                }
            })
        {
            crate::logging::write_app_log(
                app,
                "warn",
                "system-idle",
                "windows.idle_monitor_spawn_failed",
                Some(&serde_json::json!({ "error": error.to_string() })),
            );
        }
    }

    pub(super) fn idle_seconds() -> Result<u64, String> {
        let mut info = LASTINPUTINFO {
            cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        let ok = unsafe { GetLastInputInfo(&mut info) };
        if !ok.as_bool() {
            return Err("failed to query Windows last input info".to_string());
        }
        let now_tick = unsafe { GetTickCount() };
        Ok(elapsed_seconds_from_u32_ticks(now_tick, info.dwTime))
    }

    fn run_session_power_listener() -> Result<(), String> {
        let class_name = w!("SnackSystemIdleMonitorWindow");
        let module = unsafe { GetModuleHandleW(None) }.map_err(|error| error.to_string())?;
        let hinstance = HINSTANCE(module.0);

        let window_class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(idle_window_proc),
            hInstance: hinstance,
            lpszClassName: class_name,
            ..Default::default()
        };
        if unsafe { RegisterClassExW(&window_class) } == 0 {
            return Err("failed to register idle monitor window class".to_string());
        }

        // Use a hidden top-level window (not HWND_MESSAGE) so both WM_WTSSESSION_CHANGE
        // and broadcast WM_POWERBROADCAST messages are delivered.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class_name,
                PCWSTR::null(),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinstance),
                None,
            )
        }
        .map_err(|error| error.to_string())?;

        let _ = unsafe { WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) };
        let _ = unsafe {
            RegisterPowerSettingNotification(
                HANDLE(hwnd.0),
                &GUID_CONSOLE_DISPLAY_STATE,
                DEVICE_NOTIFY_WINDOW_HANDLE,
            )
        };

        let mut msg = MSG::default();
        while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
            unsafe {
                DispatchMessageW(&msg);
            }
        }
        Ok(())
    }

    unsafe extern "system" fn idle_window_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_WTSSESSION_CHANGE => {
                handle_wts_session_change(wparam.0 as u32);
                LRESULT(0)
            }
            WM_POWERBROADCAST => {
                handle_power_broadcast(wparam.0 as u32, lparam);
                LRESULT(1)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    fn handle_wts_session_change(event: u32) {
        match event {
            WTS_SESSION_LOCK => LOCK_SLEEP_STATE.on_screen_lock(),
            WTS_SESSION_UNLOCK => LOCK_SLEEP_STATE.on_screen_unlock(),
            WTS_CONSOLE_DISCONNECT | WTS_REMOTE_DISCONNECT => LOCK_SLEEP_STATE.on_session_resign(),
            WTS_CONSOLE_CONNECT | WTS_REMOTE_CONNECT => {
                LOCK_SLEEP_STATE.on_session_become_active()
            }
            _ => {}
        }
    }

    unsafe fn handle_power_broadcast(event: u32, lparam: LPARAM) {
        match event {
            PBT_APMSUSPEND => LOCK_SLEEP_STATE.on_system_sleep(),
            PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => LOCK_SLEEP_STATE.on_system_wake(),
            PBT_POWERSETTINGCHANGE if lparam.0 != 0 => {
                let setting = &*(lparam.0 as *const POWERBROADCAST_SETTING);
                if setting.PowerSetting == GUID_CONSOLE_DISPLAY_STATE && setting.DataLength >= 4 {
                    let display_state =
                        std::ptr::read_unaligned(setting.Data.as_ptr().cast::<u32>());
                    if display_state == 0 {
                        LOCK_SLEEP_STATE.on_screen_sleep();
                    } else {
                        LOCK_SLEEP_STATE.on_screen_wake();
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elapsed_seconds_handles_normal_and_u32_wraparound_ticks() {
        assert_eq!(elapsed_seconds_from_u32_ticks(15_500, 3_000), 12);
        assert_eq!(elapsed_seconds_from_u32_ticks(1_000, 1_000), 0);
        assert_eq!(elapsed_seconds_from_u32_ticks(1_999, 1_000), 0);

        // Simulate 49.7-day 32-bit tick counter wraparound across u32::MAX -> 0.
        let last_input = u32::MAX - 5_000;
        let now = 7_500;
        assert_eq!(elapsed_seconds_from_u32_ticks(now, last_input), 12);

        // Exact boundary: last input at u32::MAX, now at 999 -> 1000ms = 1s.
        assert_eq!(elapsed_seconds_from_u32_ticks(999, u32::MAX), 1);
        assert_eq!(elapsed_seconds_from_u32_ticks(998, u32::MAX), 0);
    }

    #[test]
    fn clamp_idle_seconds_floors_and_guards_non_finite_or_negative_values() {
        assert_eq!(clamp_idle_seconds(f64::NAN), 0);
        assert_eq!(clamp_idle_seconds(f64::INFINITY), 0);
        assert_eq!(clamp_idle_seconds(f64::NEG_INFINITY), 0);
        assert_eq!(clamp_idle_seconds(-3.5), 0);
        assert_eq!(clamp_idle_seconds(-0.0), 0);
        assert_eq!(clamp_idle_seconds(0.99), 0);
        assert_eq!(clamp_idle_seconds(12.9), 12);
        assert_eq!(clamp_idle_seconds(900.0), 900);
        assert_eq!(clamp_idle_seconds(1e30), u64::MAX);
    }

    #[test]
    fn lock_sleep_state_preserves_lock_across_screen_wake_and_clears_on_unlock() {
        let state = LockSleepState::new();
        assert!(!state.is_locked_or_asleep());

        // Lock screen, then display turns off, then user moves mouse at lock screen.
        state.on_screen_lock();
        assert!(state.is_locked_or_asleep());
        state.on_screen_sleep();
        assert!(state.is_locked_or_asleep());
        state.on_screen_wake();
        assert!(state.is_locked_or_asleep());

        // Unlocking clears lock and any residual sleep bits.
        state.on_screen_unlock();
        assert!(!state.is_locked_or_asleep());

        // System sleep / wake round-trip.
        state.on_system_sleep();
        assert!(state.is_locked_or_asleep());
        state.on_system_wake();
        assert!(!state.is_locked_or_asleep());

        // Fast user switch / remote session disconnect round-trip.
        state.on_session_resign();
        assert!(state.is_locked_or_asleep());
        state.on_session_become_active();
        assert!(!state.is_locked_or_asleep());
    }

    #[test]
    fn snapshot_serializes_with_camel_case_bridge_contract_fields() {
        let snapshot = SystemIdleSnapshot {
            idle_seconds: 12,
            locked_or_asleep: false,
        };
        assert_eq!(
            serde_json::to_value(snapshot).unwrap(),
            serde_json::json!({
                "idleSeconds": 12,
                "lockedOrAsleep": false
            })
        );
    }

    #[test]
    fn current_idle_snapshot_succeeds_on_host_platform() {
        let snapshot = current_idle_snapshot().expect("host idle snapshot should succeed");
        assert!(!snapshot.locked_or_asleep);
    }
}
