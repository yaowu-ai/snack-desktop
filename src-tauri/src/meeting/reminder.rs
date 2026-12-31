//! Recording reminder lifecycle shared by meeting orchestration.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use serde::Deserialize;
use tauri::AppHandle;

#[cfg(target_os = "macos")]
use super::reminder_macos::ReminderControl;

const MAX_REMINDED_MEETINGS: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CalendarReminderMeeting {
    pub(crate) meeting_key: String,
    pub(crate) title: String,
}

pub(crate) struct RecordingReminderMonitor {
    #[cfg(not(target_os = "macos"))]
    app: AppHandle,
    #[cfg(target_os = "macos")]
    control: ReminderControl,
    reminded_meetings: Arc<Mutex<HashSet<String>>>,
}

impl RecordingReminderMonitor {
    pub(crate) fn new(app: AppHandle) -> Self {
        let reminded_meetings = Arc::new(Mutex::new(HashSet::new()));
        #[cfg(target_os = "macos")]
        {
            Self {
                control: ReminderControl::start(app, Arc::clone(&reminded_meetings)),
                reminded_meetings,
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            Self {
                app,
                reminded_meetings,
            }
        }
    }

    pub(crate) fn set_enabled(&self, enabled: bool) {
        #[cfg(target_os = "macos")]
        self.control.set_enabled(enabled);
        #[cfg(not(target_os = "macos"))]
        let _ = enabled;
    }

    pub(crate) fn set_recording_active(&self, active: bool) {
        #[cfg(target_os = "macos")]
        self.control.set_recording_active(active);
        #[cfg(not(target_os = "macos"))]
        if active {
            super::overlay::hide_recording_reminder(&self.app);
        }
    }

    pub(crate) fn sync_calendar_state(
        &self,
        calendar_connected: bool,
        active_meeting: Option<CalendarReminderMeeting>,
    ) {
        #[cfg(target_os = "macos")]
        self.control
            .sync_calendar_state(calendar_connected, active_meeting);
        #[cfg(not(target_os = "macos"))]
        {
            let _ = active_meeting;
            if !calendar_connected {
                super::overlay::hide_calendar_recording_reminder(&self.app, None);
            }
        }
    }

    /// Atomically claim a meeting reminder slot. Returns `false` if this meeting
    /// was already reminded in the current session, preventing duplicate popups.
    pub(crate) fn claim_meeting_reminder(&self, meeting_key: &str) -> bool {
        claim_reminded_key(&self.reminded_meetings, meeting_key)
    }

    /// Roll back a previously claimed meeting reminder slot when presenting the
    /// reminder window fails, allowing subsequent retries to succeed.
    pub(crate) fn unclaim_meeting_reminder(&self, meeting_key: &str) {
        unclaim_reminded_key(&self.reminded_meetings, meeting_key);
    }

    pub(crate) fn mark_meeting_reminded(&self, meeting_key: &str) {
        let _ = claim_reminded_key(&self.reminded_meetings, meeting_key);
    }
}

pub(crate) fn claim_reminded_key(store: &Mutex<HashSet<String>>, meeting_key: &str) -> bool {
    let mut reminded = store.lock().unwrap_or_else(|error| error.into_inner());
    if reminded.contains(meeting_key) {
        return false;
    }
    if reminded.len() >= MAX_REMINDED_MEETINGS {
        reminded.clear();
    }
    reminded.insert(meeting_key.to_owned());
    true
}

pub(crate) fn unclaim_reminded_key(store: &Mutex<HashSet<String>>, meeting_key: &str) {
    let mut reminded = store.lock().unwrap_or_else(|error| error.into_inner());
    reminded.remove(meeting_key);
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn is_key_reminded(store: &Mutex<HashSet<String>>, meeting_key: &str) -> bool {
    store
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .contains(meeting_key)
}

pub(crate) const fn supported() -> bool {
    cfg!(target_os = "macos")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meeting_reminder_keys_are_claimed_at_most_once() {
        let store = Mutex::new(HashSet::new());
        assert!(!is_key_reminded(&store, "agenda-1"));
        assert!(claim_reminded_key(&store, "agenda-1"));
        assert!(is_key_reminded(&store, "agenda-1"));
        assert!(!claim_reminded_key(&store, "agenda-1"));
        assert!(claim_reminded_key(&store, "agenda-2"));
    }

    #[test]
    fn unclaimed_meeting_reminder_key_can_be_retried() {
        let store = Mutex::new(HashSet::new());
        assert!(claim_reminded_key(&store, "agenda-retry"));
        assert!(!claim_reminded_key(&store, "agenda-retry"));
        unclaim_reminded_key(&store, "agenda-retry");
        assert!(!is_key_reminded(&store, "agenda-retry"));
        assert!(claim_reminded_key(&store, "agenda-retry"));
    }
}
