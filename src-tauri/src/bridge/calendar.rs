use super::registry::{BridgeHandlerError, BridgeHandlerResult};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Request {
    start: i64,
    end: i64,
    #[serde(default)]
    request_access: bool,
}

fn failure(code: &'static str) -> BridgeHandlerError {
    BridgeHandlerError { code, message: code.into() }
}

pub(super) async fn read(request: Request) -> BridgeHandlerResult {
    if request.start <= 0 || request.end <= request.start
        || request.end > 253402300799000 || request.end - request.start > 32 * 86400000 {
        return Err(failure("INVALID_CALENDAR_RANGE"));
    }
    #[cfg(target_os = "macos")]
    {
        tauri::async_runtime::spawn_blocking(move || events(request))
            .await.map_err(|_| failure("CALENDAR_UNAVAILABLE"))?
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = request.request_access;
        Ok(serde_json::json!({"status":"unsupported","items":[]}))
    }
}

#[cfg(target_os = "macos")]
fn events(request: Request) -> BridgeHandlerResult {
    use std::ffi::{c_char, CStr};
    unsafe extern "C" {
        fn snack_calendar_events(start: i64, end: i64, prompt: i32) -> *mut c_char;
        fn snack_calendar_free(json: *mut c_char);
    }
    // The bridge returns a NUL-terminated copy. Deserialize to owned JSON before releasing it.
    unsafe {
        let json = snack_calendar_events(request.start, request.end, i32::from(request.request_access));
        if json.is_null() {
            return Err(failure("CALENDAR_UNAVAILABLE"));
        }
        let parsed = serde_json::from_slice(CStr::from_ptr(json).to_bytes());
        snack_calendar_free(json);
        parsed.map_err(|_| failure("CALENDAR_UNAVAILABLE"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn polling_never_prompts_by_default() {
        let request: Request = serde_json::from_str(r#"{"start":1,"end":2}"#).unwrap();
        assert!(!request.request_access);
    }
}
