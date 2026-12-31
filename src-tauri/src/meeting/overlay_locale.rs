//! Localized recording surfaces use bundled resources, including when offline.
use std::sync::Mutex;

use serde_json::{json, Value};
use tauri::{AppHandle, Manager};

use crate::i18n::{self, Locale};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReminderSource {
    Application(String),
    CalendarUpcoming { title: String },
    CalendarLive { title: String },
}

static REMINDER_SOURCE: Mutex<ReminderSource> = Mutex::new(ReminderSource::Application(String::new()));

pub(crate) fn set_reminder_source(source: ReminderSource) {
    if let Ok(mut current) = REMINDER_SOURCE.lock() {
        *current = source;
    }
}

#[allow(dead_code)]
pub(crate) fn set_reminder_application(name: &str) {
    set_reminder_source(ReminderSource::Application(name.to_owned()));
}

fn format_reminder_description(source: &ReminderSource, locale: Locale, fallback: Locale) -> String {
    match source {
        ReminderSource::Application(application) => {
            let name = if application.trim().is_empty() {
                i18n::text(locale, fallback, "desktop.overlay.meetingApplication")
            } else {
                application.clone()
            };
            let arguments = [("application".to_owned(), name)].into_iter().collect();
            strfmt::strfmt(
                &i18n::text(locale, fallback, "desktop.overlay.reminderDescription"),
                &arguments,
            )
            .unwrap_or_else(|_| i18n::text(locale, fallback, "common.unavailable"))
        }
        ReminderSource::CalendarUpcoming { title } => format_calendar_reminder_description(
            title,
            "desktop.overlay.calendarReminderUpcomingDescription",
            locale,
            fallback,
        ),
        ReminderSource::CalendarLive { title } => format_calendar_reminder_description(
            title,
            "desktop.overlay.calendarReminderLiveDescription",
            locale,
            fallback,
        ),
    }
}

fn format_calendar_reminder_description(
    title: &str,
    template_key: &str,
    locale: Locale,
    fallback: Locale,
) -> String {
    let trimmed = title.trim();
    let name: String = if trimmed.is_empty() {
        i18n::text(locale, fallback, "desktop.overlay.calendarReminderDefaultTitle")
    } else {
        trimmed.chars().take(120).collect()
    };
    let arguments = [("title".to_owned(), name)].into_iter().collect();
    strfmt::strfmt(&i18n::text(locale, fallback, template_key), &arguments)
        .unwrap_or_else(|_| i18n::text(locale, fallback, "common.unavailable"))
}

pub(crate) fn payload(locale: Locale, fallback: Locale) -> Value {
    let messages = i18n::resource(locale, fallback, "desktop.overlay");
    let source = REMINDER_SOURCE
        .lock()
        .ok()
        .map(|value| value.clone())
        .unwrap_or_else(|| ReminderSource::Application(String::new()));
    let description = format_reminder_description(&source, locale, fallback);
    json!({ "locale": i18n::module_locale(locale, "desktop"), "messages": messages, "reminderDescription": description })
}

pub(crate) fn app_payload(app: &AppHandle) -> Value {
    let state = i18n::snapshot(app);
    payload(state.locale, state.default_locale)
}

/// Escape HTML delimiters even when a detected application name contains script markup.
pub(crate) fn serialize(payload: &Value) -> String {
    payload
        .to_string()
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
}

pub(crate) fn render(html: &str, payload: &Value) -> String {
    html.replace(
        "<!--SNACK_LOCALE-->",
        &format!(
            "<script>window.__SNACK_LOCALE__={};</script><script>{}</script>",
            serialize(payload),
            include_str!("overlay-locale.js"),
        ),
    )
}

/// Updating resources never reloads a recording window or resets its local state.
pub(crate) fn refresh(app: &AppHandle) {
    let payload = app_payload(app);
    let script = format!(
        "window.setSnackLocale && window.setSnackLocale({});",
        serialize(&payload)
    );
    for (label, title_key) in [
        (super::overlay::OVERLAY_LABEL, "desktop.overlay.windowTitle"),
        (super::note_overlay::LABEL, "desktop.overlay.windowTitle"),
        (super::note_overlay::NOTICE_LABEL, "desktop.overlay.windowTitle"),
        (
            super::overlay::REMINDER_LABEL,
            "desktop.overlay.reminderWindowTitle",
        ),
    ] {
        if let Some(window) = app.get_webview_window(label) {
            let _ = window.eval(&script);
            let _ = window.set_title(&i18n::t(app, title_key));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_payload_cannot_close_the_script_element() {
        let result = serialize(&json!({ "name": "</script><script>alert(1)</script>&" }));
        assert!(!result.contains('<'));
        assert_eq!(
            serde_json::from_str::<Value>(&result).unwrap()["name"],
            "</script><script>alert(1)</script>&"
        );
    }

    #[test]
    fn payload_has_both_locales_and_a_complete_reminder_sentence() {
        set_reminder_source(ReminderSource::Application(String::new()));
        let en = payload(Locale::En, Locale::Zh);
        let zh = payload(Locale::Zh, Locale::En);
        assert_eq!(en["messages"]["pause"], i18n::text(Locale::En, Locale::Zh, "desktop.overlay.pause"));
        assert_eq!(zh["messages"]["pause"], "暂停录音");
        assert_eq!(en["locale"], serde_json::to_value(i18n::module_locale(Locale::En, "desktop")).unwrap());
        assert!(!en["reminderDescription"].as_str().unwrap().contains("{application}"));
        assert_eq!(
            en["messages"].as_object().unwrap().len(),
            zh["messages"].as_object().unwrap().len()
        );
    }

    #[test]
    fn calendar_reminder_descriptions_match_platform_copy() {
        assert_eq!(
            format_reminder_description(
                &ReminderSource::CalendarUpcoming { title: "产品周会".into() },
                Locale::Zh,
                Locale::Zh
            ),
            "产品周会即将开始"
        );
        assert_eq!(
            format_reminder_description(
                &ReminderSource::CalendarLive { title: "产品周会".into() },
                Locale::Zh,
                Locale::Zh
            ),
            "检测到产品周会正在进行"
        );
        assert_eq!(
            format_reminder_description(
                &ReminderSource::CalendarUpcoming { title: "   ".into() },
                Locale::Zh,
                Locale::Zh
            ),
            "会议即将开始"
        );
        assert_eq!(
            format_reminder_description(
                &ReminderSource::CalendarLive { title: "".into() },
                Locale::Zh,
                Locale::Zh
            ),
            "检测到会议正在进行"
        );
        assert_eq!(
            format_reminder_description(
                &ReminderSource::Application("企业微信·会议".into()),
                Locale::Zh,
                Locale::Zh
            ),
            "检测到企业微信·会议正在播放声音"
        );
    }
}
