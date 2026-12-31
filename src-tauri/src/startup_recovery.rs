use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::Duration;

use futures_util::future::{select, Either};
use rfd::{AsyncMessageDialog, MessageButtons, MessageDialogResult, MessageLevel};
use serde::Deserialize;
use tauri::{
    utils::config::{BuildConfig, FrontendDist},
    webview::{PageLoadEvent, PageLoadPayload},
    AppHandle, Url, WebviewUrl, WebviewWindow,
};
use tokio::sync::{watch, Notify};
use tokio::time::{sleep, timeout, timeout_at, Instant};

use crate::{
    i18n, logging,
    network_monitor::{NetworkSnapshot, NetworkStatus},
};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(12);
const PROBE_INTERVAL: Duration = Duration::from_secs(2);
const ONLINE_FAILURE_RETRY_DELAY: Duration = Duration::from_secs(3);
const MAX_AUTOMATIC_RETRIES: u32 = 1;
const ONLINE_SETTLE_DEBOUNCE: Duration = Duration::from_millis(600);
const ONLINE_ROUTE_CHANGE_COOLDOWN: Duration = Duration::from_secs(10);
const CRASH_RELOAD_WINDOW: Duration = Duration::from_secs(60);
const MAX_CRASH_RELOADS_IN_WINDOW: usize = 3;

// Return only the page's state. Text and URLs from the page stay inside the WebView.
const PROBE_SCRIPT: &str = r#"
(function (expectedOrigin) {
  if (location.protocol === "snack-fallback:" || location.hostname === "snack-fallback.localhost") {
    return "fallback";
  }
  if (!/^https?:$/.test(location.protocol)) return "blank";
  if (location.origin !== expectedOrigin) return "other-origin";
  if (document.readyState === "loading") return "loading";
  var body = document.body;
  if (body && body.getClientRects().length && getComputedStyle(body).opacity !== "0") {
    var fallbackBar = document.getElementById("__snack_emergency_titlebar__");
    if (getComputedStyle(body).visibility === "visible") {
      var text = body.innerText || "";
      if (fallbackBar && fallbackBar.innerText) {
        text = text.replace(fallbackBar.innerText, "");
      }
      if (text.trim()) return "rendered";
    }
    var graphics = body.querySelectorAll("img, svg, canvas, video");
    for (var i = 0; i < graphics.length; i++) {
      var element = graphics[i];
      if (fallbackBar && fallbackBar.contains(element)) continue;
      var bounds = element.getBoundingClientRect();
      var style = getComputedStyle(element);
      if (bounds.width && bounds.height && style.visibility === "visible" && style.opacity !== "0") {
        return "rendered";
      }
    }
  }
  return window.__SNACK_PENDING_WEB_RUNTIME_FAILURE__ ? "chunk-failure" : "blank";
})(__EXPECTED_ORIGIN__);
"#;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
enum PageState {
    Rendered,
    OtherOrigin,
    Fallback,
    Blank,
    Loading,
    ChunkFailure,
    NoResponse,
}

impl PageState {
    fn needs_retry(self) -> bool {
        !matches!(self, Self::Rendered | Self::OtherOrigin)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum WaitOutcome {
    Ready(PageState),
    SystemOffline,
    NetworkRestored,
    NavigationFailed(String),
    TimedOut(PageState),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FallbackOutcome {
    AlreadyRendered,
    RetryNow,
}

struct CrashRecoveryGuard {
    recent_crashes: Mutex<Vec<Instant>>,
}

impl CrashRecoveryGuard {
    fn new() -> Self {
        Self {
            recent_crashes: Mutex::new(Vec::new()),
        }
    }

    fn record_and_should_reload(&self, now: Instant) -> (bool, usize) {
        let mut crashes = self.recent_crashes.lock().expect("crash recovery lock");
        crashes.retain(|at| now.saturating_duration_since(*at) <= CRASH_RELOAD_WINDOW);
        if crashes.len() >= MAX_CRASH_RELOADS_IN_WINDOW {
            return (false, crashes.len());
        }
        crashes.push(now);
        (true, crashes.len())
    }
}

pub(crate) struct StartupRecovery {
    entry_url: Url,
    active: AtomicBool,
    committed_url: Mutex<Option<Url>>,
    last_navigation_error: Mutex<Option<String>>,
    navigation_failed: Notify,
    page_finished: Notify,
    crash_guard: CrashRecoveryGuard,
}

impl StartupRecovery {
    pub(crate) fn for_config(url: &WebviewUrl, build: &BuildConfig) -> Option<Arc<Self>> {
        let entry_url = resolve_entry_url(url, build, tauri::is_dev())?;
        crate::web::is_allowed_web_origin(&entry_url).then(|| {
            Arc::new(Self {
                entry_url,
                active: AtomicBool::new(true),
                committed_url: Mutex::new(None),
                last_navigation_error: Mutex::new(None),
                navigation_failed: Notify::new(),
                page_finished: Notify::new(),
                crash_guard: CrashRecoveryGuard::new(),
            })
        })
    }

    fn record_navigation_failure(&self, reason: String) {
        if !self.active.load(Ordering::Relaxed) {
            return;
        }
        *self
            .last_navigation_error
            .lock()
            .expect("startup nav error lock") = Some(reason);
        self.navigation_failed.notify_one();
    }

    fn handle_renderer_terminated(&self, app: &AppHandle, window: &WebviewWindow, reason: &str) {
        let (should_reload, crash_count) = self.crash_guard.record_and_should_reload(Instant::now());
        if should_reload {
            logging::write_app_log(
                app,
                "warn",
                "startup",
                "Main webview renderer process terminated; reloading",
                Some(&serde_json::json!({
                    "reason": reason,
                    "crashCountInWindow": crash_count,
                })),
            );
            if let Err(error) = window.reload() {
                logging::write_app_log(
                    app,
                    "warn",
                    "startup",
                    "Could not reload main webview after renderer crash; navigating to recovery URL",
                    Some(&serde_json::json!({ "error": error.to_string() })),
                );
                let _ = self.navigate_to_recovery_target(app, window);
            }
            return;
        }

        logging::write_app_log(
            app,
            "error",
            "startup",
            "Main webview renderer process crashed repeatedly; showing fallback page",
            Some(&serde_json::json!({
                "reason": reason,
                "crashCountInWindow": crash_count,
            })),
        );
        let current_url = self
            .committed_url
            .lock()
            .expect("startup navigation lock")
            .clone();
        let retry_target = recovery_url(&self.entry_url, current_url)
            .map(|u| u.to_string())
            .unwrap_or_else(|| self.entry_url.to_string());
        if let Ok(fallback) =
            Url::parse(&crate::desktop_chrome::fallback_offline_url(&retry_target, "unreachable"))
        {
            let _ = window.navigate(fallback);
        }
    }

    /// Hooks platform-native navigation failure & renderer process crash callbacks so recovery
    /// reacts in milliseconds on both Windows (WebView2) and macOS (WKWebView).
    pub(crate) fn install_native_hooks(
        self: &Arc<Self>,
        app: &AppHandle,
        window: &WebviewWindow,
    ) {
        #[cfg(windows)]
        {
            use webview2_com::Microsoft::Web::WebView2::Win32::{
                ICoreWebView2NavigationCompletedEventArgs, ICoreWebView2ProcessFailedEventArgs,
                COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED,
                COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED,
                COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE,
                COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED,
            };
            use webview2_com::{NavigationCompletedEventHandler, ProcessFailedEventHandler};

            let nav_recovery = Arc::clone(self);
            let crash_recovery = Arc::clone(self);
            let crash_app = app.clone();
            let crash_window = window.clone();

            let _ = window.with_webview(move |platform_webview| {
                let controller = platform_webview.controller();
                unsafe {
                    let Ok(core) = controller.CoreWebView2() else {
                        return;
                    };
                    let nav_handler = NavigationCompletedEventHandler::create(Box::new(
                        move |_sender, args: Option<ICoreWebView2NavigationCompletedEventArgs>| {
                            let Some(args) = args else {
                                return Ok(());
                            };
                            let mut is_success = windows_core::BOOL(1);
                            let _ = args.IsSuccess(&mut is_success);
                            if !is_success.as_bool() {
                                let mut status = Default::default();
                                let _ = args.WebErrorStatus(&mut status);
                                if status != COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED {
                                    nav_recovery
                                        .record_navigation_failure(format!("webview2_error_{}", status.0));
                                }
                            }
                            Ok(())
                        },
                    ));
                    let mut nav_token = 0i64;
                    let _ = core.add_NavigationCompleted(&nav_handler, &mut nav_token);

                    let process_handler = ProcessFailedEventHandler::create(Box::new(
                        move |_sender, args: Option<ICoreWebView2ProcessFailedEventArgs>| {
                            let Some(args) = args else {
                                return Ok(());
                            };
                            let mut kind = Default::default();
                            let _ = args.ProcessFailedKind(&mut kind);
                            if matches!(
                                kind,
                                COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED
                                    | COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE
                                    | COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED
                            ) {
                                crash_recovery.handle_renderer_terminated(
                                    &crash_app,
                                    &crash_window,
                                    &format!("webview2_process_failed_{}", kind.0),
                                );
                            }
                            Ok(())
                        },
                    ));
                    let mut process_token = 0i64;
                    let _ = core.add_ProcessFailed(&process_handler, &mut process_token);
                }
            });
        }

        #[cfg(target_os = "macos")]
        {
            struct MacosWebviewHookContext {
                recovery: Arc<StartupRecovery>,
                app: AppHandle,
                window: WebviewWindow,
            }

            extern "C" {
                fn snack_install_macos_webview_recovery(
                    wk_webview_ptr: *mut std::ffi::c_void,
                    on_failed: extern "C" fn(isize, *mut std::ffi::c_void),
                    on_terminated: extern "C" fn(*mut std::ffi::c_void),
                    context: *mut std::ffi::c_void,
                );
            }

            extern "C" fn macos_on_navigation_failed(
                error_code: isize,
                context: *mut std::ffi::c_void,
            ) {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if context.is_null() {
                        return;
                    }
                    let ctx = unsafe { &*(context as *const MacosWebviewHookContext) };
                    ctx.recovery
                        .record_navigation_failure(format!("wkwebview_error_{error_code}"));
                }));
            }

            extern "C" fn macos_on_process_terminated(context: *mut std::ffi::c_void) {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if context.is_null() {
                        return;
                    }
                    let ctx = unsafe { &*(context as *const MacosWebviewHookContext) };
                    ctx.recovery.handle_renderer_terminated(
                        &ctx.app,
                        &ctx.window,
                        "wkwebview_process_terminated",
                    );
                }));
            }

            let hook_ctx = Box::into_raw(Box::new(MacosWebviewHookContext {
                recovery: Arc::clone(self),
                app: app.clone(),
                window: window.clone(),
            })) as *mut std::ffi::c_void;
            // `with_webview` requires a `Send` closure. The context remains owned by the
            // native delegate for the WebView lifetime, so capture its address as an integer
            // and restore the pointer only inside the WebView closure.
            let hook_ctx_address = hook_ctx as usize;

            let _ = window.with_webview(move |platform_webview| {
                let wk_webview = platform_webview.inner();
                unsafe {
                    snack_install_macos_webview_recovery(
                        wk_webview,
                        macos_on_navigation_failed,
                        macos_on_process_terminated,
                        hook_ctx_address as *mut std::ffi::c_void,
                    );
                }
            });
        }

        #[cfg(not(any(windows, target_os = "macos")))]
        {
            let _ = (app, window);
        }
    }

    pub(crate) fn log_navigation(&self, app: &AppHandle, payload: &PageLoadPayload<'_>) {
        if !self.active.load(Ordering::Relaxed) {
            return;
        }
        let is_fallback = crate::desktop_chrome::is_fallback_url(payload.url());
        let expected_origin = payload.url().origin() == self.entry_url.origin();
        if payload.event() == PageLoadEvent::Started && !is_fallback {
            *self.committed_url.lock().expect("startup navigation lock") =
                Some(payload.url().clone());
        }
        if payload.event() == PageLoadEvent::Finished && !is_fallback && expected_origin {
            self.page_finished.notify_one();
        }
        logging::write_app_log(
            app,
            "info",
            "startup",
            "Main webview navigation",
            Some(&serde_json::json!({
                "stage": format!("{:?}", payload.event()),
                "expectedOrigin": expected_origin,
                "fallback": is_fallback,
            })),
        );
    }

    pub(crate) fn start(
        self: Arc<Self>,
        app: AppHandle,
        window: WebviewWindow,
        net_rx: watch::Receiver<NetworkSnapshot>,
    ) {
        tauri::async_runtime::spawn(async move {
            self.monitor(&app, &window, net_rx).await;
            self.active.store(false, Ordering::Relaxed);
        });
    }

    async fn monitor(
        &self,
        app: &AppHandle,
        window: &WebviewWindow,
        mut net_rx: watch::Receiver<NetworkSnapshot>,
    ) {
        let check_system_offline = !is_loopback_url(&self.entry_url);
        let mut attempt: u32 = 1;

        loop {
            match self
                .wait_for_page(window, &mut net_rx, check_system_offline)
                .await
            {
                WaitOutcome::Ready(state) => {
                    logging::write_app_log(
                        app,
                        "info",
                        "startup",
                        "Main webview startup result",
                        Some(&serde_json::json!({
                            "attempt": attempt,
                            "state": format!("{state:?}"),
                            "networkStatus": format!("{:?}", net_rx.borrow().status),
                        })),
                    );
                    return;
                }
                WaitOutcome::SystemOffline => {
                    logging::write_app_log(
                        app,
                        "warn",
                        "startup",
                        "System network is offline; showing offline fallback page immediately",
                        Some(&serde_json::json!({ "attempt": attempt })),
                    );
                    if !self.navigate_to_fallback(app, window, "offline").await {
                        return;
                    }
                    match self.wait_while_on_fallback(app, window, &mut net_rx).await {
                        FallbackOutcome::AlreadyRendered => return,
                        FallbackOutcome::RetryNow => {
                            if !self.navigate_to_recovery_target(app, window) {
                                return;
                            }
                            attempt = 1;
                        }
                    }
                }
                WaitOutcome::NetworkRestored => {
                    logging::write_app_log(
                        app,
                        "info",
                        "startup",
                        "System network became online during startup; retrying immediately",
                        Some(&serde_json::json!({ "attempt": attempt })),
                    );
                    if !self.navigate_to_recovery_target(app, window) {
                        return;
                    }
                    attempt = 1;
                }
                WaitOutcome::NavigationFailed(reason) => {
                    let net_status = net_rx.borrow().status;
                    logging::write_app_log(
                        app,
                        "warn",
                        "startup",
                        "Main webview navigation failed",
                        Some(&serde_json::json!({
                            "attempt": attempt,
                            "reason": reason,
                            "networkStatus": format!("{net_status:?}"),
                        })),
                    );
                    if check_system_offline && net_status == NetworkStatus::Offline {
                        if !self.navigate_to_fallback(app, window, "offline").await {
                            return;
                        }
                        match self.wait_while_on_fallback(app, window, &mut net_rx).await {
                            FallbackOutcome::AlreadyRendered => return,
                            FallbackOutcome::RetryNow => {
                                if !self.navigate_to_recovery_target(app, window) {
                                    return;
                                }
                                attempt = 1;
                                continue;
                            }
                        }
                    }
                    if attempt > MAX_AUTOMATIC_RETRIES {
                        if !self.navigate_to_fallback(app, window, "unreachable").await {
                            return;
                        }
                        match self.wait_while_on_fallback(app, window, &mut net_rx).await {
                            FallbackOutcome::AlreadyRendered => return,
                            FallbackOutcome::RetryNow => {
                                if !self.navigate_to_recovery_target(app, window) {
                                    return;
                                }
                                attempt = 1;
                                continue;
                            }
                        }
                    }
                    // Online (or unknown) but navigation failed: brief backoff, interruptible if OS goes offline.
                    let retry_at = Instant::now() + ONLINE_FAILURE_RETRY_DELAY;
                    if let Ok(Ok(())) = timeout_at(retry_at, net_rx.changed()).await {
                        if check_system_offline && net_rx.borrow().status == NetworkStatus::Offline
                        {
                            continue;
                        }
                    }
                    if !self.probe(window).await.needs_retry() {
                        return;
                    }
                    if !self.navigate_to_recovery_target(app, window) {
                        return;
                    }
                    attempt += 1;
                }
                WaitOutcome::TimedOut(state) => {
                    logging::write_app_log(
                        app,
                        "warn",
                        "startup",
                        "Main webview startup result",
                        Some(&serde_json::json!({
                            "attempt": attempt,
                            "state": format!("{state:?}"),
                            "networkStatus": format!("{:?}", net_rx.borrow().status),
                        })),
                    );

                    if attempt > MAX_AUTOMATIC_RETRIES {
                        let fallback_reason = if check_system_offline
                            && net_rx.borrow().status == NetworkStatus::Offline
                        {
                            "offline"
                        } else {
                            "unreachable"
                        };
                        logging::write_app_log(
                            app,
                            "warn",
                            "startup",
                            "Showing offline fallback page after startup retries failed",
                            Some(&serde_json::json!({
                                "attempt": attempt,
                                "state": format!("{state:?}"),
                                "reason": fallback_reason,
                            })),
                        );
                        if !self
                            .navigate_to_fallback(app, window, fallback_reason)
                            .await
                        {
                            return;
                        }
                        match self.wait_while_on_fallback(app, window, &mut net_rx).await {
                            FallbackOutcome::AlreadyRendered => return,
                            FallbackOutcome::RetryNow => {
                                if !self.navigate_to_recovery_target(app, window) {
                                    return;
                                }
                                attempt = 1;
                                continue;
                            }
                        }
                    }

                    if !self.navigate_to_recovery_target(app, window) {
                        return;
                    }
                    attempt += 1;
                }
            }
        }
    }

    async fn navigate_to_fallback(
        &self,
        app: &AppHandle,
        window: &WebviewWindow,
        reason: &str,
    ) -> bool {
        let current_url = self
            .committed_url
            .lock()
            .expect("startup navigation lock")
            .clone();
        let retry_target = recovery_url(&self.entry_url, current_url)
            .map(|u| u.to_string())
            .unwrap_or_else(|| self.entry_url.to_string());
        if let Ok(fallback) =
            Url::parse(&crate::desktop_chrome::fallback_offline_url(&retry_target, reason))
        {
            // Clear any stale error/finished flags before entering the fallback wait state.
            *self
                .last_navigation_error
                .lock()
                .expect("startup nav error lock") = None;
            if let Err(error) = window.navigate(fallback) {
                logging::write_app_log(
                    app,
                    "error",
                    "startup",
                    "Could not navigate to offline fallback page",
                    Some(&serde_json::json!({ "error": error.to_string() })),
                );
            }
            return true;
        }
        let retry = i18n::t(app, "common.retry");
        let response = AsyncMessageDialog::new()
            .set_title("Snack")
            .set_description(i18n::t(app, "common.unavailable"))
            .set_level(MessageLevel::Warning)
            .set_buttons(MessageButtons::OkCancelCustom(
                retry.clone(),
                i18n::t(app, "common.cancel"),
            ))
            .set_parent(window)
            .show()
            .await;
        if response != MessageDialogResult::Custom(retry) {
            return false;
        }
        self.probe(window).await.needs_retry()
    }

    fn navigate_to_recovery_target(&self, app: &AppHandle, window: &WebviewWindow) -> bool {
        *self
            .last_navigation_error
            .lock()
            .expect("startup nav error lock") = None;
        let current_url = self
            .committed_url
            .lock()
            .expect("startup navigation lock")
            .clone();
        let Some(url) = recovery_url(&self.entry_url, current_url) else {
            return false;
        };
        if let Err(error) = window.navigate(url) {
            logging::write_app_log(
                app,
                "error",
                "startup",
                "Could not request main webview navigation",
                Some(&serde_json::json!({ "error": error.to_string() })),
            );
        }
        true
    }

    fn take_navigation_error(&self) -> Option<String> {
        self.last_navigation_error
            .lock()
            .expect("startup nav error lock")
            .take()
    }

    async fn wait_for_page(
        &self,
        window: &WebviewWindow,
        net_rx: &mut watch::Receiver<NetworkSnapshot>,
        check_system_offline: bool,
    ) -> WaitOutcome {
        let mut saw_offline = net_rx.borrow().status == NetworkStatus::Offline;
        if check_system_offline && saw_offline && self.probe(window).await.needs_retry() {
            return WaitOutcome::SystemOffline;
        }
        if let Some(reason) = self.take_navigation_error() {
            if check_system_offline && net_rx.borrow().status == NetworkStatus::Offline {
                return WaitOutcome::SystemOffline;
            }
            return WaitOutcome::NavigationFailed(reason);
        }

        let deadline = Instant::now() + STARTUP_TIMEOUT;
        loop {
            let next_check = (Instant::now() + PROBE_INTERVAL).min(deadline);
            let event = {
                let net_fut = std::pin::pin!(net_rx.changed());
                let fail_fut = std::pin::pin!(self.navigation_failed.notified());
                match timeout_at(next_check, select(net_fut, fail_fut)).await {
                    Err(_) => Err(()),
                    Ok(Either::Left((changed, _))) => Ok(Either::Left(changed)),
                    Ok(Either::Right(((), _))) => Ok(Either::Right(())),
                }
            };

            match event {
                Err(()) => {
                    let state = self.probe(window).await;
                    if !state.needs_retry() {
                        return WaitOutcome::Ready(state);
                    }
                    if check_system_offline && net_rx.borrow().status == NetworkStatus::Offline {
                        return WaitOutcome::SystemOffline;
                    }
                    if Instant::now() >= deadline {
                        return WaitOutcome::TimedOut(state);
                    }
                }
                Ok(Either::Right(())) => {
                    // Ignore stale stored Notify permits whose error was already cleared before
                    // starting a fresh navigation (e.g., recovering from the offline fallback page).
                    let Some(reason) = self.take_navigation_error() else {
                        continue;
                    };
                    if check_system_offline && net_rx.borrow().status == NetworkStatus::Offline {
                        return WaitOutcome::SystemOffline;
                    }
                    if !self.probe(window).await.needs_retry() {
                        return WaitOutcome::Ready(PageState::Rendered);
                    }
                    return WaitOutcome::NavigationFailed(reason);
                }
                Ok(Either::Left(Err(_))) => {
                    sleep(next_check.saturating_duration_since(Instant::now())).await;
                }
                Ok(Either::Left(Ok(()))) => {
                    let status = net_rx.borrow().status;
                    match status {
                        NetworkStatus::Offline if check_system_offline => {
                            saw_offline = true;
                            if self.probe(window).await.needs_retry() {
                                return WaitOutcome::SystemOffline;
                            }
                        }
                        NetworkStatus::Online if saw_offline => {
                            saw_offline = false;
                            sleep(ONLINE_SETTLE_DEBOUNCE).await;
                            if net_rx.borrow().status != NetworkStatus::Online {
                                continue;
                            }
                            let state = self.probe(window).await;
                            if !state.needs_retry() {
                                return WaitOutcome::Ready(state);
                            }
                            return WaitOutcome::NetworkRestored;
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    async fn wait_while_on_fallback(
        &self,
        app: &AppHandle,
        window: &WebviewWindow,
        net_rx: &mut watch::Receiver<NetworkSnapshot>,
    ) -> FallbackOutcome {
        let mut last_status = net_rx.borrow().status;
        let entered_fallback_at = Instant::now();

        loop {
            let outcome = {
                let page_fut = std::pin::pin!(self.page_finished.notified());
                let net_fut = std::pin::pin!(net_rx.changed());
                match select(page_fut, net_fut).await {
                    Either::Left(((), _)) => Either::Left(()),
                    Either::Right((changed, _)) => Either::Right(changed),
                }
            };

            match outcome {
                Either::Left(()) => {
                    if !self.probe(window).await.needs_retry() {
                        return FallbackOutcome::AlreadyRendered;
                    }
                }
                Either::Right(Err(_)) => return FallbackOutcome::AlreadyRendered,
                Either::Right(Ok(())) => {
                    let next_status = net_rx.borrow().status;
                    let prev_status = last_status;
                    last_status = next_status;
                    if !should_retry_from_fallback(
                        prev_status,
                        next_status,
                        entered_fallback_at.elapsed(),
                    ) {
                        continue;
                    }
                    sleep(ONLINE_SETTLE_DEBOUNCE).await;
                    if net_rx.borrow().status != NetworkStatus::Online {
                        last_status = net_rx.borrow().status;
                        continue;
                    }
                    if !self.probe(window).await.needs_retry() {
                        return FallbackOutcome::AlreadyRendered;
                    }
                    logging::write_app_log(
                        app,
                        "info",
                        "startup",
                        "System network recovered while on offline fallback page; retrying immediately",
                        Some(&serde_json::json!({
                            "previousStatus": format!("{prev_status:?}"),
                            "status": format!("{next_status:?}"),
                        })),
                    );
                    return FallbackOutcome::RetryNow;
                }
            }
        }
    }

    async fn probe(&self, window: &WebviewWindow) -> PageState {
        if self
            .committed_url
            .lock()
            .expect("startup navigation lock")
            .is_none()
        {
            return PageState::NoResponse;
        }
        let origin = serde_json::to_string(&self.entry_url.origin().ascii_serialization())
            .expect("WebView origin must serialize");
        let script = PROBE_SCRIPT.replace("__EXPECTED_ORIGIN__", &origin);
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        if window
            .eval_with_callback(script, move |value| {
                let _ = sender.try_send(value);
            })
            .is_err()
        {
            return PageState::NoResponse;
        }
        match timeout(PROBE_INTERVAL, receiver.recv()).await {
            Ok(Some(value)) => serde_json::from_str(&value).unwrap_or(PageState::NoResponse),
            _ => PageState::NoResponse,
        }
    }
}

fn resolve_entry_url(url: &WebviewUrl, build: &BuildConfig, is_dev: bool) -> Option<Url> {
    match url {
        WebviewUrl::External(entry_url) => Some(entry_url.clone()),
        WebviewUrl::App(_) => {
            let dist_url = match build.frontend_dist.as_ref() {
                Some(FrontendDist::Url(url)) => Some(url),
                _ => None,
            };
            let dev_url = build.dev_url.as_ref();
            if is_dev {
                dev_url.or(dist_url).cloned()
            } else {
                dist_url.or(dev_url).cloned()
            }
        }
        _ => None,
    }
}

fn is_loopback_url(url: &Url) -> bool {
    matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "::1"))
}

fn should_retry_from_fallback(
    prev: NetworkStatus,
    next: NetworkStatus,
    elapsed_since_last_retry: Duration,
) -> bool {
    if next != NetworkStatus::Online {
        return false;
    }
    if prev != NetworkStatus::Online {
        return true;
    }
    elapsed_since_last_retry >= ONLINE_ROUTE_CHANGE_COOLDOWN
}

fn recovery_url(entry_url: &Url, current_url: Option<Url>) -> Option<Url> {
    match current_url {
        Some(url) if url.origin() == entry_url.origin() => Some(url),
        Some(url) if matches!(url.scheme(), "http" | "https") => None,
        _ => Some(entry_url.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_the_configured_entry_when_navigation_did_not_commit() {
        let entry = Url::parse("https://snack.mechlabs.cn/").unwrap();

        assert_eq!(recovery_url(&entry, None), Some(entry.clone()));
        assert_eq!(
            recovery_url(&entry, Some(Url::parse("about:blank").unwrap())),
            Some(entry)
        );
    }

    #[test]
    fn keeps_the_current_snack_route_and_leaves_external_redirects_alone() {
        let entry = Url::parse("https://snack.mechlabs.cn/").unwrap();
        let route = entry.join("zh/login?next=%2Fzh").unwrap();

        assert_eq!(recovery_url(&entry, Some(route.clone())), Some(route));
        assert_eq!(
            recovery_url(&entry, Some(Url::parse("https://example.com/").unwrap())),
            None
        );
    }

    #[test]
    fn retries_blank_fallback_or_unresponsive_pages_and_accepts_rendered_content() {
        for state in [
            PageState::Fallback,
            PageState::Blank,
            PageState::Loading,
            PageState::ChunkFailure,
            PageState::NoResponse,
        ] {
            assert!(state.needs_retry());
        }
        assert!(!PageState::Rendered.needs_retry());
        assert!(!PageState::OtherOrigin.needs_retry());
    }

    #[test]
    fn resolves_entry_url_from_build_config_when_window_uses_default_app_url() {
        let prod_url = Url::parse("https://snack.mechlabs.cn/").unwrap();
        let qa_url = Url::parse("https://qasnack.mechlabs.cn/").unwrap();
        let build = BuildConfig {
            dev_url: Some(qa_url.clone()),
            frontend_dist: Some(FrontendDist::Url(prod_url.clone())),
            ..Default::default()
        };
        let default_app = WebviewUrl::App("index.html".into());

        assert_eq!(
            resolve_entry_url(&default_app, &build, false),
            Some(prod_url.clone())
        );
        assert_eq!(
            resolve_entry_url(&default_app, &build, true),
            Some(qa_url.clone())
        );

        let external = WebviewUrl::External(qa_url.clone());
        assert_eq!(
            resolve_entry_url(&external, &build, false),
            Some(qa_url.clone())
        );

        let recovery = StartupRecovery::for_config(&default_app, &build)
            .expect("startup recovery should activate for build URL");
        let expected = if tauri::is_dev() { qa_url } else { prod_url };
        assert_eq!(recovery.entry_url, expected);
    }

    #[test]
    fn skips_startup_recovery_for_disallowed_origins_or_local_dist_directories() {
        let disallowed = BuildConfig {
            frontend_dist: Some(FrontendDist::Url(
                Url::parse("https://example.com/").unwrap(),
            )),
            ..Default::default()
        };
        let default_app = WebviewUrl::App("index.html".into());
        assert!(StartupRecovery::for_config(&default_app, &disallowed).is_none());

        let local_dist = BuildConfig {
            frontend_dist: Some(FrontendDist::Directory("dist".into())),
            ..Default::default()
        };
        assert!(StartupRecovery::for_config(&default_app, &local_dist).is_none());
    }

    #[test]
    fn retries_immediately_on_offline_to_online_and_throttles_online_route_churn() {
        assert!(should_retry_from_fallback(
            NetworkStatus::Offline,
            NetworkStatus::Online,
            Duration::ZERO,
        ));
        assert!(should_retry_from_fallback(
            NetworkStatus::Unknown,
            NetworkStatus::Online,
            Duration::ZERO,
        ));
        assert!(!should_retry_from_fallback(
            NetworkStatus::Online,
            NetworkStatus::Online,
            Duration::from_secs(2),
        ));
        assert!(should_retry_from_fallback(
            NetworkStatus::Online,
            NetworkStatus::Online,
            ONLINE_ROUTE_CHANGE_COOLDOWN,
        ));
        assert!(!should_retry_from_fallback(
            NetworkStatus::Online,
            NetworkStatus::Offline,
            ONLINE_ROUTE_CHANGE_COOLDOWN,
        ));
    }

    #[test]
    fn detects_loopback_urls_so_offline_shortcut_does_not_block_local_dev() {
        assert!(is_loopback_url(&Url::parse("http://localhost:3000/").unwrap()));
        assert!(is_loopback_url(&Url::parse("http://127.0.0.1:3000/").unwrap()));
        assert!(!is_loopback_url(
            &Url::parse("https://snack.mechlabs.cn/").unwrap()
        ));
    }

    #[test]
    fn crash_recovery_guard_limits_reloads_within_window_and_recovers_after_window() {
        let guard = CrashRecoveryGuard::new();
        let t0 = Instant::now();

        assert_eq!(guard.record_and_should_reload(t0), (true, 1));
        assert_eq!(
            guard.record_and_should_reload(t0 + Duration::from_secs(5)),
            (true, 2)
        );
        assert_eq!(
            guard.record_and_should_reload(t0 + Duration::from_secs(10)),
            (true, 3)
        );
        // 4th crash inside 60s window must stop reloading to avoid crash loop.
        assert_eq!(
            guard.record_and_should_reload(t0 + Duration::from_secs(15)),
            (false, 3)
        );
        // After the 60s sliding window expires, auto-reload is allowed again.
        assert_eq!(
            guard.record_and_should_reload(t0 + CRASH_RELOAD_WINDOW + Duration::from_secs(20)),
            (true, 1)
        );
    }
}
