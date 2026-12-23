use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::Duration;

use rfd::{AsyncMessageDialog, MessageButtons, MessageDialogResult, MessageLevel};
use serde::Deserialize;
use tauri::{
    webview::{PageLoadEvent, PageLoadPayload},
    AppHandle, Url, WebviewUrl, WebviewWindow,
};
use tokio::time::{sleep_until, timeout, Instant};

use crate::{i18n, logging};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(15);
const PROBE_INTERVAL: Duration = Duration::from_secs(2);

// Return only the page's state. Text and URLs from the page stay inside the WebView.
const PROBE_SCRIPT: &str = r#"
(function (expectedOrigin) {
  if (!/^https?:$/.test(location.protocol)) return "blank";
  if (location.origin !== expectedOrigin) return "other-origin";
  if (document.readyState === "loading") return "loading";
  var body = document.body;
  if (body && body.getClientRects().length && getComputedStyle(body).opacity !== "0") {
    if (getComputedStyle(body).visibility === "visible" && body.innerText.trim()) return "rendered";
    var graphics = body.querySelectorAll("img, svg, canvas, video");
    for (var i = 0; i < graphics.length; i++) {
      var element = graphics[i];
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

pub(crate) struct StartupRecovery {
    entry_url: Url,
    active: AtomicBool,
    committed_url: Mutex<Option<Url>>,
}

impl StartupRecovery {
    pub(crate) fn for_url(url: &WebviewUrl) -> Option<Arc<Self>> {
        let WebviewUrl::External(entry_url) = url else {
            return None;
        };
        crate::web::is_allowed_web_origin(entry_url).then(|| {
            Arc::new(Self {
                entry_url: entry_url.clone(),
                active: AtomicBool::new(true),
                committed_url: Mutex::new(None),
            })
        })
    }

    pub(crate) fn log_navigation(&self, app: &AppHandle, payload: &PageLoadPayload<'_>) {
        if self.active.load(Ordering::Relaxed) {
            if payload.event() == PageLoadEvent::Started {
                *self.committed_url.lock().expect("startup navigation lock") =
                    Some(payload.url().clone());
            }
            logging::write_app_log(
                app,
                "info",
                "startup",
                "Main webview navigation",
                Some(&serde_json::json!({
                    "stage": format!("{:?}", payload.event()),
                    "expectedOrigin": payload.url().origin() == self.entry_url.origin(),
                })),
            );
        }
    }

    pub(crate) fn start(self: Arc<Self>, app: AppHandle, window: WebviewWindow) {
        tauri::async_runtime::spawn(async move {
            self.monitor(&app, &window).await;
            self.active.store(false, Ordering::Relaxed);
        });
    }

    async fn monitor(&self, app: &AppHandle, window: &WebviewWindow) {
        let mut attempt = 1;
        loop {
            let state = self.wait_for_page(window).await;
            logging::write_app_log(
                app,
                if state.needs_retry() { "warn" } else { "info" },
                "startup",
                "Main webview startup result",
                Some(&serde_json::json!({ "attempt": attempt, "state": format!("{state:?}") })),
            );
            if !state.needs_retry() {
                return;
            }

            if attempt > 1 {
                let current_url = self
                    .committed_url
                    .lock()
                    .expect("startup navigation lock")
                    .clone();
                let retry_target = recovery_url(&self.entry_url, current_url)
                    .map(|u| u.to_string())
                    .unwrap_or_else(|| self.entry_url.to_string());
                if let Ok(fallback) = Url::parse(&crate::desktop_chrome::fallback_offline_url(&retry_target)) {
                    let _ = window.navigate(fallback);
                    return;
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
                    return;
                }
                if !self.probe(window).await.needs_retry() {
                    return;
                }
            }

            let current_url = self
                .committed_url
                .lock()
                .expect("startup navigation lock")
                .clone();
            let Some(url) = recovery_url(&self.entry_url, current_url) else {
                return;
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
            attempt += 1;
        }
    }

    async fn wait_for_page(&self, window: &WebviewWindow) -> PageState {
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        loop {
            let next_check = (Instant::now() + PROBE_INTERVAL).min(deadline);
            sleep_until(next_check).await;
            let state = self.probe(window).await;
            if !state.needs_retry() || Instant::now() >= deadline {
                return state;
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
    fn retries_blank_or_unresponsive_pages_and_accepts_rendered_content() {
        for state in [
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
}
