mod browser;
mod calendar;
pub(crate) mod protocol;
mod registry;
mod updater;
#[cfg(target_os = "macos")]
mod updater_macos;

use tauri::{AppHandle, Manager, WebviewWindow};

use protocol::{
    BridgeCallRequest, BridgeCallResponse, BridgeInfo, BridgeProbeRequest, BridgeProbeResponse,
    BridgeProbeStatus, BRIDGE_CONTRACT_REVISION,
};
use registry::BridgeContext;
use updater::{BridgeUpdateCoordinator, StartUpdateResult};

pub(crate) fn initialize(app: &AppHandle) {
    app.manage(BridgeUpdateCoordinator::new());
}

pub(crate) fn notify_update_queue(app: &AppHandle) {
    if let Some(coordinator) = app.try_state::<BridgeUpdateCoordinator>() {
        coordinator.notify();
    }
}

#[tauri::command]
pub(crate) fn bridge_info(app: AppHandle, window: WebviewWindow) -> Result<BridgeInfo, String> {
    require_allowed_main_webview(&window)?;
    Ok(build_bridge_info(&app))
}

#[tauri::command]
pub(crate) fn bridge_probe(
    window: WebviewWindow,
    request: BridgeProbeRequest,
) -> Result<BridgeProbeResponse, String> {
    require_allowed_main_webview(&window)?;
    Ok(resolve_probe(&request))
}

#[tauri::command]
pub(crate) async fn bridge_call(
    app: AppHandle,
    window: WebviewWindow,
    request: BridgeCallRequest,
) -> Result<BridgeCallResponse, String> {
    require_allowed_main_webview(&window)?;
    match resolve_probe(&probe_from_call(&request)).status {
        BridgeProbeStatus::Supported => dispatch_call(app, window, request).await,
        BridgeProbeStatus::UpdateRequired => {
            crate::logging::write_app_log(
                &app,
                "warn",
                "bridge",
                "Bridge call requires newer contract revision",
                Some(&serde_json::json!({
                    "method": request.method,
                    "requiredContractRevision": request.required_contract_revision,
                    "currentContractRevision": BRIDGE_CONTRACT_REVISION,
                    "apiVersion": request.api_version,
                })),
            );
            Ok(start_required_update(&app).await)
        }
        BridgeProbeStatus::Unsupported => {
            crate::logging::write_app_log(
                &app,
                "warn",
                "bridge",
                "Bridge call method or api version unsupported",
                Some(&serde_json::json!({
                    "method": request.method,
                    "requiredContractRevision": request.required_contract_revision,
                    "currentContractRevision": BRIDGE_CONTRACT_REVISION,
                    "apiVersion": request.api_version,
                })),
            );
            Ok(unsupported_response(&app, &request))
        }
    }
}

#[tauri::command]
pub(crate) async fn bridge_update(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<BridgeCallResponse, String> {
    require_allowed_main_webview(&window)?;
    Ok(start_required_update(&app).await)
}

pub(crate) fn build_bridge_info(app: &AppHandle) -> BridgeInfo {
    BridgeInfo {
        contract_revision: BRIDGE_CONTRACT_REVISION,
        app_version: env!("SNACK_DESKTOP_VERSION"),
        platform: env!("SNACK_DESKTOP_PLATFORM"),
        arch: env!("SNACK_DESKTOP_ARCH"),
        methods: registry::descriptors(),
        update: app.state::<BridgeUpdateCoordinator>().snapshot(),
    }
}

async fn dispatch_call(
    app: AppHandle,
    window: WebviewWindow,
    request: BridgeCallRequest,
) -> Result<BridgeCallResponse, String> {
    let unsupported = unsupported_response(&app, &request);
    let method = request.method.trim().to_string();
    let app_for_log = app.clone();
    let context = BridgeContext { app, window };
    let result = registry::dispatch(context, &method, request.payload).await;
    Ok(match result {
        Some(Ok(data)) => BridgeCallResponse::Ok { data },
        Some(Err(error)) => {
            crate::logging::write_app_log(
                &app_for_log,
                "error",
                "bridge",
                "Bridge method handler failed",
                Some(&serde_json::json!({
                    "method": method,
                    "code": error.code,
                    "error": error.message,
                })),
            );
            BridgeCallResponse::Unsupported {
                code: error.code,
                message: error.message,
            }
        }
        None => unsupported,
    })
}

async fn start_required_update(app: &AppHandle) -> BridgeCallResponse {
    match updater::start_update(app).await {
        StartUpdateResult::Updating(version) => BridgeCallResponse::Updating { version },
        StartUpdateResult::Queued { version, message } => BridgeCallResponse::Queued {
            code: "UPDATE_QUEUED",
            message,
            version,
        },
        StartUpdateResult::Unsupported => BridgeCallResponse::Unsupported {
            code: "NO_SUPPORTED_UPDATE",
            message: crate::i18n::t(app, "desktop.noUpdate"),
        },
        StartUpdateResult::Busy(message) => BridgeCallResponse::Busy {
            code: "DESKTOP_BUSY",
            message,
        },
        StartUpdateResult::Failed(message) => BridgeCallResponse::UpdateFailed {
            code: "UPDATE_CHECK_FAILED",
            message,
        },
    }
}

fn resolve_probe(request: &BridgeProbeRequest) -> BridgeProbeResponse {
    resolve_probe_for_revision(request, BRIDGE_CONTRACT_REVISION)
}

fn resolve_probe_for_revision(
    request: &BridgeProbeRequest,
    current_contract_revision: u32,
) -> BridgeProbeResponse {
    if request.required_contract_revision > current_contract_revision {
        return probe_response(
            BridgeProbeStatus::UpdateRequired,
            Some("CONTRACT_TOO_OLD"),
            current_contract_revision,
        );
    }
    if registry::supports(request) {
        return probe_response(
            BridgeProbeStatus::Supported,
            None,
            current_contract_revision,
        );
    }
    probe_response(
        BridgeProbeStatus::Unsupported,
        Some("METHOD_OR_API_UNSUPPORTED"),
        current_contract_revision,
    )
}

fn probe_response(
    status: BridgeProbeStatus,
    code: Option<&'static str>,
    current_contract_revision: u32,
) -> BridgeProbeResponse {
    BridgeProbeResponse {
        status,
        current_contract_revision,
        code,
    }
}

fn probe_from_call(request: &BridgeCallRequest) -> BridgeProbeRequest {
    BridgeProbeRequest {
        method: request.method.clone(),
        required_contract_revision: request.required_contract_revision,
        api_version: request.api_version,
    }
}

fn unsupported_response(app: &AppHandle, request: &BridgeCallRequest) -> BridgeCallResponse {
    BridgeCallResponse::Unsupported {
        code: "METHOD_OR_API_UNSUPPORTED",
        message: crate::i18n::format(
            app,
            "desktop.unsupported",
            &[
                ("method", request.method.clone()),
                ("version", request.api_version.to_string()),
            ],
        ),
    }
}

fn require_allowed_main_webview(window: &WebviewWindow) -> Result<(), String> {
    if window.label() != "main" {
        return Err("bridge kernel is only available to the main webview".to_string());
    }
    let url = window.url().map_err(|error| error.to_string())?;
    if crate::web::is_allowed_web_origin(&url) {
        Ok(())
    } else {
        Err("origin is not allowed to access the bridge kernel".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newer_contract_requires_an_update_without_app_version_logic() {
        let response = resolve_probe(&probe("future.method", BRIDGE_CONTRACT_REVISION + 1, 1));
        assert_eq!(response.status, BridgeProbeStatus::UpdateRequired);
        assert_eq!(response.code, Some("CONTRACT_TOO_OLD"));
    }

    #[test]
    fn browser_open_requires_contract_seven_before_opening_urls() {
        let request = probe("browser.open", 7, 1);
        assert_eq!(
            resolve_probe_for_revision(&request, 6).status,
            BridgeProbeStatus::UpdateRequired
        );
        assert_eq!(resolve_probe(&request).status, BridgeProbeStatus::Supported);
        assert_eq!(
            resolve_probe(&probe("browser.open", 7, 2)).status,
            BridgeProbeStatus::Unsupported
        );
    }

    #[test]
    fn typo_under_current_contract_does_not_trigger_an_update() {
        let response = resolve_probe(&probe("bridge.typo", BRIDGE_CONTRACT_REVISION, 1));
        assert_eq!(response.status, BridgeProbeStatus::Unsupported);
    }

    #[test]
    fn registered_method_and_api_are_supported() {
        let response = resolve_probe(&probe("bridge.info", BRIDGE_CONTRACT_REVISION, 1));
        assert_eq!(response.status, BridgeProbeStatus::Supported);
    }

    #[test]
    fn recording_audio_read_requires_an_update_from_contract_two() {
        let request = probe("recording.audio.read", 3, 1);
        let old = resolve_probe_for_revision(&request, 2);
        assert_eq!(old.status, BridgeProbeStatus::UpdateRequired);
        assert_eq!(old.current_contract_revision, 2);
        assert_eq!(old.code, Some("CONTRACT_TOO_OLD"));
        let current = resolve_probe(&request);
        assert_eq!(current.status, BridgeProbeStatus::Supported);
        assert_eq!(current.current_contract_revision, BRIDGE_CONTRACT_REVISION);
    }

    #[test]
    fn recording_overlay_is_probed_before_using_the_contract_four_api() {
        let request = probe("recording.overlay.sync", 4, 1);
        assert_eq!(
            resolve_probe_for_revision(&request, 3).status,
            BridgeProbeStatus::UpdateRequired
        );
        assert_eq!(resolve_probe(&request).status, BridgeProbeStatus::Supported);
    }

    #[test]
    fn summary_overlay_api_keeps_transcription_clients_compatible() {
        assert_eq!(
            resolve_probe(&probe("recording.overlay.sync", 4, 1)).status,
            BridgeProbeStatus::Supported
        );
        assert_eq!(
            resolve_probe(&probe("recording.overlay.sync", 4, 2)).status,
            BridgeProbeStatus::Supported
        );
        assert_eq!(
            resolve_probe(&probe("recording.overlay.sync", 5, 3)).status,
            BridgeProbeStatus::Supported
        );
        assert_eq!(
            resolve_probe_for_revision(&probe("recording.overlay.sync", 5, 3), 4).status,
            BridgeProbeStatus::UpdateRequired
        );
    }

    #[test]
    fn handoff_retirement_requires_contract_six_and_keeps_earlier_apis() {
        let request = probe("recording.overlay.sync", 6, 4);
        assert_eq!(
            resolve_probe_for_revision(&request, 5).status,
            BridgeProbeStatus::UpdateRequired
        );
        assert_eq!(resolve_probe(&request).status, BridgeProbeStatus::Supported);
        for api in [1, 2, 3] {
            assert_eq!(
                resolve_probe(&probe("recording.overlay.sync", 6, api)).status,
                BridgeProbeStatus::Supported
            );
        }
    }

    #[test]
    fn presence_get_idle_seconds_requires_contract_fourteen() {
        let request = probe("presence.getIdleSeconds", 14, 1);
        let old = resolve_probe_for_revision(&request, 13);
        assert_eq!(old.status, BridgeProbeStatus::UpdateRequired);
        assert_eq!(old.current_contract_revision, 13);
        assert_eq!(old.code, Some("CONTRACT_TOO_OLD"));
        assert_eq!(resolve_probe(&request).status, BridgeProbeStatus::Supported);
        assert_eq!(
            resolve_probe(&probe("presence.getIdleSeconds", 14, 2)).status,
            BridgeProbeStatus::Unsupported
        );
    }

    #[test]
    fn updater_prefetch_requires_contract_fifteen() {
        let request = probe("updater.prefetch", 15, 1);
        let old = resolve_probe_for_revision(&request, 14);
        assert_eq!(old.status, BridgeProbeStatus::UpdateRequired);
        assert_eq!(old.current_contract_revision, 14);
        assert_eq!(old.code, Some("CONTRACT_TOO_OLD"));
        assert_eq!(resolve_probe(&request).status, BridgeProbeStatus::Supported);
        assert_eq!(
            resolve_probe(&probe("updater.prefetch", 15, 2)).status,
            BridgeProbeStatus::Unsupported
        );
    }

    #[test]
    fn msgdb_search_requires_contract_sixteen() {
        for method in ["msgdb.searchMessages", "msgdb.getSearchIndexStatus"] {
            let request = probe(method, 16, 1);
            let old = resolve_probe_for_revision(&request, 15);
            assert_eq!(old.status, BridgeProbeStatus::UpdateRequired);
            assert_eq!(old.current_contract_revision, 15);
            assert_eq!(old.code, Some("CONTRACT_TOO_OLD"));
            assert_eq!(resolve_probe(&request).status, BridgeProbeStatus::Supported);
            assert_eq!(
                resolve_probe(&probe(method, 16, 2)).status,
                BridgeProbeStatus::Unsupported
            );
        }
    }

    #[test]
    fn desktop_autostart_requires_contract_nineteen() {
        for method in ["desktop.autostart.get", "desktop.autostart.set"] {
            let request = probe(method, 19, 1);
            let old = resolve_probe_for_revision(&request, 18);
            assert_eq!(old.status, BridgeProbeStatus::UpdateRequired);
            assert_eq!(old.current_contract_revision, 18);
            assert_eq!(old.code, Some("CONTRACT_TOO_OLD"));
            assert_eq!(resolve_probe(&request).status, BridgeProbeStatus::Supported);
            assert_eq!(
                resolve_probe(&probe(method, 19, 2)).status,
                BridgeProbeStatus::Unsupported
            );
        }
    }

    #[test]
    fn meeting_calendar_reminder_requires_contract_twenty() {
        for method in [
            "meeting.audioInputActive",
            "meeting.calendarReminder.syncState",
            "meeting.calendarReminder.show",
            "meeting.calendarReminder.hide",
            "meeting.calendarReminder.markHandled",
            "meeting.window.revealMain",
        ] {
            let request = probe(method, 20, 1);
            let old = resolve_probe_for_revision(&request, 19);
            assert_eq!(old.status, BridgeProbeStatus::UpdateRequired);
            assert_eq!(old.current_contract_revision, 19);
            assert_eq!(old.code, Some("CONTRACT_TOO_OLD"));
            assert_eq!(resolve_probe(&request).status, BridgeProbeStatus::Supported);
            assert_eq!(
                resolve_probe(&probe(method, 20, 2)).status,
                BridgeProbeStatus::Unsupported
            );
        }
    }

    fn probe(method: &str, revision: u32, api_version: u32) -> BridgeProbeRequest {
        BridgeProbeRequest {
            method: method.to_string(),
            required_contract_revision: revision,
            api_version,
        }
    }
}
