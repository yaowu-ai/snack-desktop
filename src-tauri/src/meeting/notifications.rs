#[cfg(not(any(target_os = "macos", target_os = "windows")))]
use notify_rust::Notification;
use tauri::{AppHandle, Manager, Url};

const MEETING_SETTINGS_PATH: &str = "/meeting/settings";
const MEETING_RECORDS_PATH: &str = "/meeting";

/// Notify after the user-initiated local transcription resource install finishes.
pub(crate) fn notify_model_ready(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || show_model_ready_notification(app));
}

/// Notify after a local transcript is persisted successfully.
/// Clicking it opens the audio transcription task list without duplicating the
/// automatic meeting-notes handoff.
pub(crate) fn notify_transcript_ready(app: &AppHandle, recording_id: &str) {
    if super::note_notifications::request_owned_result(app, recording_id, "success") {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || show_transcript_ready_notification(app));
}

/// Notify after the legacy server-side meeting-notes pipeline reaches `ready`.
/// Clicking it opens the local meeting task list where the completed record lives.
#[allow(dead_code)]
pub(crate) fn notify_notes_ready(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        show_notes_ready_notification(app, MEETING_RECORDS_PATH.to_string())
    });
}

/// Notify after the background meeting-notes conversation reaches completion.
/// The native notification handle provides a reliable desktop click callback.
pub(crate) fn notify_completed_session(app: &AppHandle, session_id: &str) {
    let app = app.clone();
    let target_path = format!("/sessions/{session_id}");
    tauri::async_runtime::spawn_blocking(move || show_notes_ready_notification(app, target_path));
}

/// Notify only after the local pipeline has reached a terminal failure.
/// Clicking the notification opens the audio transcription task list.
pub(crate) fn notify_transcript_failed(app: &AppHandle, recording_id: &str) {
    if super::note_notifications::request_owned_result(app, recording_id, "failure") {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || show_transcript_failed_notification(app, false));
}

pub(crate) fn notify_recording_save_failed(app: &AppHandle, recording_id: &str) {
    if super::note_notifications::request_owned_result(app, recording_id, "save_failed") {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || show_transcript_failed_notification(app, true));
}

fn show_model_ready_notification(app: AppHandle) {
    show_meeting_notification(
        app,
        "modelReady",
        "modelReadyBody",
        "finishSetup",
        MEETING_SETTINGS_PATH.into(),
    );
}

fn show_transcript_ready_notification(app: AppHandle) {
    show_meeting_notification(
        app,
        "transcriptReady",
        "transcriptReadyBody",
        "viewTask",
        MEETING_RECORDS_PATH.into(),
    );
}

fn show_notes_ready_notification(app: AppHandle, target_path: String) {
    show_meeting_notification(
        app,
        "notesReady",
        "notesReadyBody",
        "viewNotes",
        target_path,
    );
}

fn show_transcript_failed_notification(app: AppHandle, save_failed: bool) {
    let (title, body) = if save_failed {
        ("saveFailed", "saveFailedBody")
    } else {
        ("transcriptFailed", "transcriptFailedBody")
    };
    show_meeting_notification(app, title, body, "viewTask", MEETING_RECORDS_PATH.into());
}

fn show_meeting_notification(
    app: AppHandle,
    title: &str,
    body: &str,
    action: &str,
    target: String,
) {
    let translate = |key| crate::i18n::t(&app, &format!("desktop.notifications.{key}"));
    let click_app = app.clone();
    let log_app = app.clone();
    show_notification(
        &app,
        &translate(title),
        &translate(body),
        &translate(action),
        move || {
            if let Err(error) = open_meeting_path(&click_app, &target) {
                log_notification_error(&click_app, &error);
            }
        },
        move |result| {
            if let Err(error) = result {
                log_notification_error(&log_app, &error);
            }
        },
    );
}

pub(super) fn show_notification(
    app: &AppHandle,
    title: &str,
    body: &str,
    action: &str,
    open: impl FnOnce() + Send + 'static,
    completed: impl FnOnce(Result<(), String>) + Send + 'static,
) {
    #[cfg(target_os = "macos")]
    {
        let completed = std::sync::Arc::new(std::sync::Mutex::new(Some(completed)));
        let callback = completed.clone();
        let notification = crate::macos_notification::Notification {
            title,
            body,
            group: "",
            action,
        };
        if let Err(error) = crate::macos_notification::submit(
            app,
            notification,
            Some(Box::new(open)),
            move |result| {
                if let Some(completed) = callback.lock().unwrap().take() {
                    completed(result);
                }
            },
        ) {
            if let Some(completed) = completed.lock().unwrap().take() {
                completed(Err(error));
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        let completed = std::sync::Arc::new(std::sync::Mutex::new(Some(completed)));
        let callback = completed.clone();
        let notification = crate::windows_notification::Notification {
            title,
            body,
            group: "",
            action,
        };
        if let Err(error) = crate::windows_notification::submit(
            app,
            notification,
            Some(Box::new(open)),
            move |result| {
                if let Some(completed) = callback.lock().unwrap().take() {
                    completed(result);
                }
            },
        ) {
            if let Some(completed) = completed.lock().unwrap().take() {
                completed(Err(error));
            }
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let mut notification = Notification::new();
        let _ = app;
        match notification
            .summary(title)
            .body(body)
            .action("open", action)
            .show()
        {
            Ok(handle) => {
                completed(Ok(()));
                handle.wait_for_action(move |action| {
                    if should_open_notification(action) {
                        open();
                    }
                });
            }
            Err(error) => completed(Err(error.to_string())),
        }
    }
}

fn log_notification_error(app: &AppHandle, error: &str) {
    crate::logging::write_app_log(
        app,
        "warn",
        "meeting",
        "meeting notification failed",
        Some(&serde_json::json!({ "error": error })),
    );
}

#[cfg(any(not(any(target_os = "macos", target_os = "windows")), test))]
fn should_open_notification(action: &str) -> bool {
    action != "__closed"
}

fn open_meeting_path(app: &AppHandle, path: &str) -> Result<(), String> {
    let window = app
        .get_webview_window("main")
        .ok_or_else(|| "main webview is unavailable".to_string())?;
    let current_url = window.url().map_err(|error| error.to_string())?;
    if !crate::web::is_allowed_web_origin(&current_url) {
        return Err("main webview origin is not allowed".to_string());
    }

    let target_url = meeting_url(current_url, path);
    let _ = window.show();
    let _ = window.unminimize();
    crate::window_state::recover_if_unreachable(&window);
    let _ = window.set_focus();
    window
        .navigate(target_url)
        .map_err(|error| error.to_string())
}

fn meeting_url(mut url: Url, path: &str) -> Url {
    url.set_path(path);
    url.set_query(None);
    url.set_fragment(None);
    url
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_click_targets_guided_meeting_settings() {
        let url = meeting_url(
            Url::parse("http://localhost:3000/apps?from=test#section").expect("valid URL"),
            MEETING_SETTINGS_PATH,
        );
        assert_eq!(url.as_str(), "http://localhost:3000/meeting/settings");
        assert!(should_open_notification("default"));
        assert!(should_open_notification("open-meeting-settings"));
        assert!(!should_open_notification("__closed"));
    }

    #[test]
    fn failed_transcription_notification_targets_audio_records() {
        let url = meeting_url(
            Url::parse("http://localhost:3000/meeting/settings?from=notice").expect("valid URL"),
            MEETING_RECORDS_PATH,
        );
        assert_eq!(url.as_str(), "http://localhost:3000/meeting");
    }

    #[test]
    fn successful_transcription_notification_targets_audio_records() {
        let url = meeting_url(
            Url::parse("http://localhost:3000/apps?from=notice").expect("valid URL"),
            MEETING_RECORDS_PATH,
        );
        assert_eq!(url.as_str(), "http://localhost:3000/meeting");
        assert!(should_open_notification("open-meeting-records"));
    }

    #[test]
    fn completed_notes_notification_targets_audio_records() {
        let url = meeting_url(
            Url::parse("http://localhost:3000/apps?from=notice").expect("valid URL"),
            MEETING_RECORDS_PATH,
        );
        assert_eq!(url.as_str(), "http://localhost:3000/meeting");
        assert!(should_open_notification("open-meeting-records"));
    }

    #[test]
    fn completed_background_notes_notification_targets_exact_session() {
        let url = meeting_url(
            Url::parse("http://localhost:3000/meeting").expect("valid URL"),
            "/sessions/343806935252082688",
        );
        assert_eq!(
            url.as_str(),
            "http://localhost:3000/sessions/343806935252082688"
        );
    }
}
