use std::future::Future;
use std::pin::Pin;

use serde::Deserialize;
use tauri::{AppHandle, WebviewWindow};

use super::protocol::{BridgeMethodDescriptor, BridgeProbeRequest};

pub(crate) type BridgeHandlerResult = Result<serde_json::Value, BridgeHandlerError>;
type BridgeHandlerFuture = Pin<Box<dyn Future<Output = BridgeHandlerResult> + Send>>;
type BridgeHandler = fn(BridgeContext, serde_json::Value) -> BridgeHandlerFuture;

#[derive(Clone)]
pub(crate) struct BridgeContext {
    pub(crate) app: AppHandle,
    #[allow(dead_code)]
    pub(crate) window: WebviewWindow,
}

pub(crate) struct BridgeHandlerError {
    pub(crate) code: &'static str,
    pub(crate) message: String,
}

struct BridgeMethodRegistration {
    descriptor: BridgeMethodDescriptor,
    handler: BridgeHandler,
}

const METHODS: &[BridgeMethodRegistration] = &[
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "calendar.events",
            introduced_contract_revision: 18,
            api_versions: &[1],
        },
        handler: calendar_events_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "desktop.site.list",
            introduced_contract_revision: 17,
            api_versions: &[1],
        },
        handler: desktop_site_list_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "desktop.site.switch",
            introduced_contract_revision: 17,
            api_versions: &[1],
        },
        handler: desktop_site_switch_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "desktop.cache.clear",
            introduced_contract_revision: 17,
            api_versions: &[1],
        },
        handler: desktop_cache_clear_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "desktop.navigation.back",
            introduced_contract_revision: 17,
            api_versions: &[1],
        },
        handler: desktop_navigation_back_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "updater.prefetch",
            introduced_contract_revision: 15,
            api_versions: &[1],
        },
        handler: updater_prefetch_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "presence.getIdleSeconds",
            introduced_contract_revision: 14,
            api_versions: &[1],
        },
        handler: presence_get_idle_seconds_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.getPage",
            introduced_contract_revision: 10,
            api_versions: &[1],
        },
        handler: msgdb_get_page_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.upsertMessages",
            introduced_contract_revision: 10,
            api_versions: &[1],
        },
        handler: msgdb_upsert_messages_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.applyOps",
            introduced_contract_revision: 10,
            api_versions: &[1],
        },
        handler: msgdb_apply_ops_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.getMeta",
            introduced_contract_revision: 10,
            api_versions: &[1],
        },
        handler: msgdb_get_meta_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.setMeta",
            introduced_contract_revision: 10,
            api_versions: &[1],
        },
        handler: msgdb_set_meta_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.resolveSessionIdByTeamId",
            introduced_contract_revision: 10,
            api_versions: &[1],
        },
        handler: msgdb_resolve_session_id_by_team_id_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.upsertTeamSessionMap",
            introduced_contract_revision: 10,
            api_versions: &[1],
        },
        handler: msgdb_upsert_team_session_map_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.getDraft",
            introduced_contract_revision: 10,
            api_versions: &[1],
        },
        handler: msgdb_get_draft_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.saveDraft",
            introduced_contract_revision: 10,
            api_versions: &[1],
        },
        handler: msgdb_save_draft_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.deleteDraft",
            introduced_contract_revision: 10,
            api_versions: &[1],
        },
        handler: msgdb_delete_draft_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.listDraftSummaries",
            introduced_contract_revision: 10,
            api_versions: &[1],
        },
        handler: msgdb_list_draft_summaries_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.getRecallEditable",
            introduced_contract_revision: 10,
            api_versions: &[1],
        },
        handler: msgdb_get_recall_editable_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.saveRecallEditable",
            introduced_contract_revision: 10,
            api_versions: &[1],
        },
        handler: msgdb_save_recall_editable_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.deleteRecallEditable",
            introduced_contract_revision: 10,
            api_versions: &[1],
        },
        handler: msgdb_delete_recall_editable_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.evict",
            introduced_contract_revision: 10,
            api_versions: &[1],
        },
        handler: msgdb_evict_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.clear",
            introduced_contract_revision: 10,
            api_versions: &[1],
        },
        handler: msgdb_clear_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.stats",
            introduced_contract_revision: 10,
            api_versions: &[1],
        },
        handler: msgdb_stats_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.listConversations",
            introduced_contract_revision: 11,
            api_versions: &[1],
        },
        handler: msgdb_list_conversations_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.purgeExpired",
            introduced_contract_revision: 11,
            api_versions: &[1],
        },
        handler: msgdb_purge_expired_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.media.resolve",
            introduced_contract_revision: 11,
            api_versions: &[1],
        },
        handler: msgdb_media_resolve_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.media.stats",
            introduced_contract_revision: 11,
            api_versions: &[1],
        },
        handler: msgdb_media_stats_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.media.clear",
            introduced_contract_revision: 11,
            api_versions: &[1],
        },
        handler: msgdb_media_clear_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.media.importLocal",
            introduced_contract_revision: 11,
            api_versions: &[1],
        },
        handler: msgdb_media_import_local_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.media.releasePending",
            introduced_contract_revision: 13,
            api_versions: &[1],
        },
        handler: msgdb_media_release_pending_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.getCapabilities",
            introduced_contract_revision: 12,
            api_versions: &[1],
        },
        handler: msgdb_get_capabilities_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.getKvMeta",
            introduced_contract_revision: 12,
            api_versions: &[1],
        },
        handler: msgdb_get_kv_meta_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.setKvMeta",
            introduced_contract_revision: 12,
            api_versions: &[1],
        },
        handler: msgdb_set_kv_meta_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.scanMessages",
            introduced_contract_revision: 12,
            api_versions: &[1],
        },
        handler: msgdb_scan_messages_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.rewriteMessages",
            introduced_contract_revision: 12,
            api_versions: &[1],
        },
        handler: msgdb_rewrite_messages_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.listDrafts",
            introduced_contract_revision: 12,
            api_versions: &[1],
        },
        handler: msgdb_list_drafts_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.searchMessages",
            introduced_contract_revision: 16,
            api_versions: &[1],
        },
        handler: msgdb_search_messages_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "msgdb.getSearchIndexStatus",
            introduced_contract_revision: 16,
            api_versions: &[1],
        },
        handler: msgdb_get_search_index_status_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "media.preview",
            introduced_contract_revision: 9,
            api_versions: &[1],
        },
        handler: media_preview_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "video.prepare",
            introduced_contract_revision: 8,
            api_versions: &[1],
        },
        handler: video_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "browser.open",
            introduced_contract_revision: 7,
            api_versions: &[1],
        },
        handler: browser_open_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "files.preview",
            introduced_contract_revision: 5,
            api_versions: &[1],
        },
        handler: file_preview_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "locale.get",
            introduced_contract_revision: 1,
            api_versions: &[1],
        },
        handler: locale_get_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "locale.set",
            introduced_contract_revision: 1,
            api_versions: &[1],
        },
        handler: locale_set_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "bridge.info",
            introduced_contract_revision: 1,
            api_versions: &[1],
        },
        handler: bridge_info_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "notifications.permission",
            introduced_contract_revision: 1,
            api_versions: &[1],
        },
        handler: notification_permission_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "diagnostics.record",
            introduced_contract_revision: 2,
            api_versions: &[1],
        },
        handler: diagnostics_record_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "diagnostics.snapshot",
            introduced_contract_revision: 2,
            api_versions: &[1],
        },
        handler: diagnostics_snapshot_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "diagnostics.clear",
            introduced_contract_revision: 2,
            api_versions: &[1],
        },
        handler: diagnostics_clear_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "diagnostics.info",
            introduced_contract_revision: 2,
            api_versions: &[1],
        },
        handler: diagnostics_info_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "recording.audio.read",
            introduced_contract_revision: 3,
            api_versions: &[1],
        },
        handler: recording_audio_read_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "recording.shortcut.reconcile",
            introduced_contract_revision: 4,
            api_versions: &[1],
        },
        handler: recording_shortcut_reconcile_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "recording.overlay.sync",
            introduced_contract_revision: 4,
            api_versions: &[1, 2, 3, 4],
        },
        handler: recording_overlay_sync_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "screenshot.capture",
            introduced_contract_revision: 17,
            api_versions: &[1],
        },
        handler: screenshot_capture_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "emoji.prepareCustom",
            introduced_contract_revision: 17,
            api_versions: &[1],
        },
        handler: emoji_prepare_custom_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "clipboard.writeImage",
            introduced_contract_revision: 18,
            api_versions: &[1],
        },
        handler: clipboard_write_image_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "desktop.autostart.get",
            introduced_contract_revision: 19,
            api_versions: &[1],
        },
        handler: desktop_autostart_get_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "desktop.autostart.set",
            introduced_contract_revision: 19,
            api_versions: &[1],
        },
        handler: desktop_autostart_set_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "meeting.audioInputActive",
            introduced_contract_revision: 20,
            api_versions: &[1],
        },
        handler: meeting_audio_input_active_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "meeting.calendarReminder.syncState",
            introduced_contract_revision: 20,
            api_versions: &[1],
        },
        handler: meeting_calendar_reminder_sync_state_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "meeting.calendarReminder.show",
            introduced_contract_revision: 20,
            api_versions: &[1],
        },
        handler: meeting_calendar_reminder_show_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "meeting.calendarReminder.hide",
            introduced_contract_revision: 20,
            api_versions: &[1],
        },
        handler: meeting_calendar_reminder_hide_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "meeting.calendarReminder.markHandled",
            introduced_contract_revision: 20,
            api_versions: &[1],
        },
        handler: meeting_calendar_reminder_mark_handled_handler,
    },
    BridgeMethodRegistration {
        descriptor: BridgeMethodDescriptor {
            method: "meeting.window.revealMain",
            introduced_contract_revision: 20,
            api_versions: &[1],
        },
        handler: meeting_window_reveal_main_handler,
    },
];

fn msgdb_dispatch(
    context: BridgeContext,
    method: &'static str,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    Box::pin(async move {
        crate::msgdb::handle_bridge_call(&context.app, &context.window, method, payload)
            .await
            .map_err(|error| BridgeHandlerError {
                code: error.code,
                message: error.message,
            })
    })
}

fn msgdb_get_page_handler(context: BridgeContext, payload: serde_json::Value) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.getPage", payload)
}

fn msgdb_upsert_messages_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.upsertMessages", payload)
}

fn msgdb_apply_ops_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.applyOps", payload)
}

fn msgdb_get_meta_handler(context: BridgeContext, payload: serde_json::Value) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.getMeta", payload)
}

fn msgdb_set_meta_handler(context: BridgeContext, payload: serde_json::Value) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.setMeta", payload)
}

fn msgdb_resolve_session_id_by_team_id_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.resolveSessionIdByTeamId", payload)
}

fn msgdb_upsert_team_session_map_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.upsertTeamSessionMap", payload)
}

fn msgdb_get_draft_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.getDraft", payload)
}

fn msgdb_save_draft_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.saveDraft", payload)
}

fn msgdb_delete_draft_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.deleteDraft", payload)
}

fn msgdb_list_draft_summaries_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.listDraftSummaries", payload)
}

fn msgdb_get_recall_editable_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.getRecallEditable", payload)
}

fn msgdb_save_recall_editable_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.saveRecallEditable", payload)
}

fn msgdb_delete_recall_editable_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.deleteRecallEditable", payload)
}

fn msgdb_evict_handler(context: BridgeContext, payload: serde_json::Value) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.evict", payload)
}

fn msgdb_clear_handler(context: BridgeContext, payload: serde_json::Value) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.clear", payload)
}

fn msgdb_stats_handler(context: BridgeContext, payload: serde_json::Value) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.stats", payload)
}

fn msgdb_list_conversations_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.listConversations", payload)
}

fn msgdb_purge_expired_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.purgeExpired", payload)
}

fn msgdb_media_resolve_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.media.resolve", payload)
}

fn msgdb_media_stats_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.media.stats", payload)
}

fn msgdb_media_clear_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.media.clear", payload)
}

fn msgdb_media_import_local_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.media.importLocal", payload)
}

fn msgdb_media_release_pending_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.media.releasePending", payload)
}

fn msgdb_get_capabilities_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.getCapabilities", payload)
}

fn msgdb_get_kv_meta_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.getKvMeta", payload)
}

fn msgdb_set_kv_meta_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.setKvMeta", payload)
}

fn msgdb_scan_messages_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.scanMessages", payload)
}

fn msgdb_rewrite_messages_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.rewriteMessages", payload)
}

fn msgdb_list_drafts_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.listDrafts", payload)
}

fn msgdb_search_messages_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.searchMessages", payload)
}

fn msgdb_get_search_index_status_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    msgdb_dispatch(context, "msgdb.getSearchIndexStatus", payload)
}

fn video_handler(context: BridgeContext, payload: serde_json::Value) -> BridgeHandlerFuture {
    Box::pin(async move {
        crate::chat_video::handle(context.app, context.window, parse_payload(payload)?)
            .await
            .map_err(|message| BridgeHandlerError {
                code: "VIDEO_PREPARE_FAILED",
                message,
            })
    })
}

fn calendar_events_handler(_: BridgeContext, payload: serde_json::Value) -> BridgeHandlerFuture {
    Box::pin(async move {
        let request = parse_payload(payload)?;
        super::calendar::read(request).await
    })
}

fn browser_open_handler(
    _context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    Box::pin(async move {
        let request: super::browser::BrowserOpenRequest = parse_payload(payload)?;
        let url = super::browser::validate_browser_url(&request.url).map_err(|message| {
            BridgeHandlerError {
                code: "INVALID_BROWSER_URL",
                message,
            }
        })?;
        crate::platform::open_external_url(&url).map_err(|_| BridgeHandlerError {
            code: "BROWSER_OPEN_FAILED",
            message: "failed to open system browser".into(),
        })?;
        Ok(serde_json::json!({ "opened": true }))
    })
}

fn recording_overlay_sync_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    Box::pin(async move {
        let request = parse_payload(payload)?;
        let result = crate::meeting::note_overlay::sync(&context.app, &context.window, request)
            .map_err(|message| BridgeHandlerError {
                code: "RECORDING_OVERLAY_UNAVAILABLE",
                message,
            })?;
        serde_json::to_value(result).map_err(|error| BridgeHandlerError {
            code: "SERIALIZATION_FAILED",
            message: error.to_string(),
        })
    })
}

fn file_preview_handler(context: BridgeContext, payload: serde_json::Value) -> BridgeHandlerFuture {
    Box::pin(async move {
        let request = parse_payload(payload)?;
        let response = crate::file_preview::preview(context.app, context.window, request)
            .await
            .map_err(|message| BridgeHandlerError {
                code: "FILE_PREVIEW_FAILED",
                message,
            })?;
        serde_json::to_value(response).map_err(|_| BridgeHandlerError {
            code: "SERIALIZATION_FAILED",
            message: "Preview result unavailable".into(),
        })
    })
}

fn media_preview_handler(context: BridgeContext, payload: serde_json::Value) -> BridgeHandlerFuture {
    Box::pin(async move {
        let request = parse_payload(payload)?;
        let response = crate::media_preview::preview(context.app, context.window, request)
            .await
            .map_err(|message| BridgeHandlerError {
                code: "MEDIA_PREVIEW_FAILED",
                message,
            })?;
        serde_json::to_value(response).map_err(|_| BridgeHandlerError {
            code: "SERIALIZATION_FAILED",
            message: "Media preview result unavailable".into(),
        })
    })
}

fn recording_shortcut_reconcile_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    Box::pin(async move {
        let request = parse_payload(payload)?;
        let response = crate::meeting::shortcut_policy::reconcile(&context.app, request).map_err(
            |message| BridgeHandlerError {
                code: "SHORTCUT_POLICY_UNAVAILABLE",
                message,
            },
        )?;
        serde_json::to_value(response).map_err(|error| BridgeHandlerError {
            code: "SERIALIZATION_FAILED",
            message: error.to_string(),
        })
    })
}

fn locale_get_handler(context: BridgeContext, payload: serde_json::Value) -> BridgeHandlerFuture {
    Box::pin(async move {
        validate_empty_payload(&payload)?;
        Ok(serde_json::json!(crate::i18n::snapshot(&context.app)))
    })
}

fn locale_set_handler(context: BridgeContext, payload: serde_json::Value) -> BridgeHandlerFuture {
    Box::pin(async move {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Preference {
            preference: Option<crate::i18n::Locale>,
        }
        let request: Preference =
            serde_json::from_value(payload).map_err(|_| BridgeHandlerError {
                code: "INVALID_LOCALE",
                message: crate::i18n::t(&context.app, "desktop.localeFailed"),
            })?;
        let snapshot =
            crate::i18n::set_preference(&context.app, request.preference).map_err(|_| {
                BridgeHandlerError {
                    code: "LOCALE_SAVE_FAILED",
                    message: crate::i18n::t(&context.app, "desktop.localeFailed"),
                }
            })?;
        Ok(serde_json::json!(snapshot))
    })
}

pub(crate) fn descriptors() -> Vec<BridgeMethodDescriptor> {
    METHODS
        .iter()
        .map(|registration| registration.descriptor.clone())
        .collect()
}

pub(crate) fn supports(request: &BridgeProbeRequest) -> bool {
    find(request.method.trim()).is_some_and(|registration| {
        registration
            .descriptor
            .api_versions
            .contains(&request.api_version)
    })
}

pub(crate) async fn dispatch(
    context: BridgeContext,
    method: &str,
    payload: serde_json::Value,
) -> Option<BridgeHandlerResult> {
    let registration = find(method)?;
    Some((registration.handler)(context, payload).await)
}

fn find(method: &str) -> Option<&'static BridgeMethodRegistration> {
    METHODS
        .iter()
        .find(|registration| registration.descriptor.method == method)
}

fn bridge_info_handler(context: BridgeContext, payload: serde_json::Value) -> BridgeHandlerFuture {
    Box::pin(async move {
        validate_empty_payload(&payload)?;
        serde_json::to_value(super::build_bridge_info(&context.app)).map_err(|error| {
            BridgeHandlerError {
                code: "SERIALIZATION_FAILED",
                message: error.to_string(),
            }
        })
    })
}

fn recording_audio_read_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    Box::pin(async move {
        let request = parse_payload(payload)?;
        let response = crate::meeting::audio_read::read(&context.app, request)
            .await
            .map_err(|error| BridgeHandlerError {
                code: error.code,
                message: error.message,
            })?;
        serde_json::to_value(response).map_err(|error| BridgeHandlerError {
            code: "SERIALIZATION_FAILED",
            message: error.to_string(),
        })
    })
}

fn validate_empty_payload(payload: &serde_json::Value) -> Result<(), BridgeHandlerError> {
    if payload.is_null() || payload.as_object().is_some_and(serde_json::Map::is_empty) {
        return Ok(());
    }
    Err(BridgeHandlerError {
        code: "INVALID_PAYLOAD",
        message: "this method does not accept payload fields".to_string(),
    })
}

fn updater_prefetch_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    Box::pin(async move {
        let request: super::updater::PrefetchUpdateRequest = parse_payload(payload)?;
        let response = super::updater::start_prefetch(&context.app, request);
        serde_json::to_value(response).map_err(|error| BridgeHandlerError {
            code: "SERIALIZATION_FAILED",
            message: error.to_string(),
        })
    })
}

fn presence_get_idle_seconds_handler(
    _context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    Box::pin(async move {
        validate_empty_payload(&payload)?;
        let snapshot =
            crate::system_idle::current_idle_snapshot().map_err(|message| BridgeHandlerError {
                code: "SYSTEM_IDLE_UNAVAILABLE",
                message,
            })?;
        serde_json::to_value(snapshot).map_err(|error| BridgeHandlerError {
            code: "SERIALIZATION_FAILED",
            message: error.to_string(),
        })
    })
}

fn notification_permission_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    Box::pin(async move {
        validate_empty_payload(&payload)?;
        let permission = crate::notification_permission::current(&context.app)
            .await
            .map_err(|message| BridgeHandlerError {
                code: "NOTIFICATION_PERMISSION_UNAVAILABLE",
                message,
            })?;
        Ok(serde_json::json!({ "permission": permission }))
    })
}

fn diagnostics_record_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    Box::pin(async move {
        let request: DiagnosticsRecordRequest = parse_payload(payload)?;
        crate::logging::record_web_event(
            &context.app,
            crate::logging::DiagnosticRecord {
                scope: request.scope.scope,
                user_id: request.scope.user_id,
                tenant_key: request.scope.tenant_key,
                owner_type: request.scope.owner_type,
                session_id: request.scope.session_id,
                event: request.event,
            },
        )
        .map_err(|message| BridgeHandlerError {
            code: "INVALID_DIAGNOSTIC_EVENT",
            message,
        })?;
        Ok(serde_json::json!({ "accepted": true }))
    })
}

fn diagnostics_snapshot_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    Box::pin(async move {
        let request: DiagnosticsSnapshotRequest = parse_payload(payload)?;
        if request.limit == 0 || request.limit > 10000 {
            return Err(BridgeHandlerError {
                code: "INVALID_PAYLOAD",
                message: "诊断日志分页参数无效".to_string(),
            });
        }
        activate_diagnostics_scope(&context.app, &request.scope)?;
        let rows = crate::logging::snapshot(
            &context.app,
            &request.scope.scope,
            request.since,
            request.limit,
        )
        .map_err(diagnostics_error)?;
        serde_json::to_value(serde_json::json!({ "rows": rows })).map_err(|error| {
            BridgeHandlerError {
                code: "SERIALIZATION_FAILED",
                message: error.to_string(),
            }
        })
    })
}

fn diagnostics_clear_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    Box::pin(async move {
        let request: DiagnosticsScopeRequest = parse_payload(payload)?;
        activate_diagnostics_scope(&context.app, &request.scope)?;
        crate::logging::clear_scope(&context.app, &request.scope.scope)
            .map_err(diagnostics_error)?;
        Ok(serde_json::json!({ "cleared": true }))
    })
}

fn diagnostics_info_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    Box::pin(async move {
        let request: DiagnosticsScopeRequest = parse_payload(payload)?;
        activate_diagnostics_scope(&context.app, &request.scope)?;
        serde_json::to_value(
            crate::logging::info(&context.app, &request.scope.scope).map_err(diagnostics_error)?,
        )
        .map_err(|error| BridgeHandlerError {
            code: "SERIALIZATION_FAILED",
            message: error.to_string(),
        })
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiagnosticsScope {
    scope: String,
    user_id: String,
    tenant_key: String,
    owner_type: String,
    session_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiagnosticsRecordRequest {
    #[serde(flatten)]
    scope: DiagnosticsScope,
    event: serde_json::Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiagnosticsScopeRequest {
    #[serde(flatten)]
    scope: DiagnosticsScope,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiagnosticsSnapshotRequest {
    #[serde(flatten)]
    scope: DiagnosticsScope,
    since: i64,
    #[serde(default = "default_snapshot_limit")]
    limit: usize,
}

fn default_snapshot_limit() -> usize {
    10000
}

fn parse_payload<T: for<'de> Deserialize<'de>>(
    payload: serde_json::Value,
) -> Result<T, BridgeHandlerError> {
    serde_json::from_value(payload).map_err(|error| BridgeHandlerError {
        code: "INVALID_PAYLOAD",
        message: error.to_string(),
    })
}

fn activate_diagnostics_scope(
    app: &tauri::AppHandle,
    scope: &DiagnosticsScope,
) -> Result<(), BridgeHandlerError> {
    if scope.scope.trim().is_empty() || scope.scope.len() > 256 {
        return Err(BridgeHandlerError {
            code: "INVALID_PAYLOAD",
            message: "诊断日志 scope 无效".to_string(),
        });
    }
    crate::logging::activate_scope(
        app,
        &crate::logging::DiagnosticScopeInput {
            scope: scope.scope.clone(),
            user_id: scope.user_id.clone(),
            tenant_key: scope.tenant_key.clone(),
            owner_type: scope.owner_type.clone(),
            session_id: scope.session_id.clone(),
        },
    )
    .map_err(diagnostics_error)
}

fn diagnostics_error(message: String) -> BridgeHandlerError {
    BridgeHandlerError {
        code: "DIAGNOSTICS_UNAVAILABLE",
        message,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DesktopSiteSwitchPayload {
    site_key: crate::site::SiteKey,
}

fn desktop_site_list_handler(ctx: BridgeContext, _payload: serde_json::Value) -> BridgeHandlerFuture {
    Box::pin(async move {
        #[cfg(any(target_os = "macos", windows))]
        {
            Ok(crate::app_menu::list_site_options(&ctx.app))
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            let _ = ctx;
            Ok(serde_json::json!({ "sites": [], "currentKey": "yaowu", "canSwitch": false }))
        }
    })
}

fn desktop_site_switch_handler(ctx: BridgeContext, payload: serde_json::Value) -> BridgeHandlerFuture {
    Box::pin(async move {
        let parsed: DesktopSiteSwitchPayload =
            serde_json::from_value(payload).map_err(|error| BridgeHandlerError {
                code: "INVALID_PAYLOAD",
                message: format!("invalid desktop.site.switch payload: {error}"),
            })?;
        #[cfg(any(target_os = "macos", windows))]
        {
            let app = ctx.app.clone();
            let site = parsed.site_key;
            std::thread::spawn(move || {
                crate::app_menu::trigger_site_selection(&app, site);
            });
            Ok(serde_json::json!({ "switched": true }))
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            let _ = (ctx, parsed);
            Ok(serde_json::json!({ "switched": false }))
        }
    })
}

fn desktop_cache_clear_handler(ctx: BridgeContext, _payload: serde_json::Value) -> BridgeHandlerFuture {
    Box::pin(async move {
        #[cfg(any(target_os = "macos", windows))]
        {
            let app = ctx.app.clone();
            std::thread::spawn(move || {
                crate::app_menu::trigger_clear_cache(&app);
            });
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        let _ = ctx;
        Ok(serde_json::json!({ "ok": true }))
    })
}

fn desktop_navigation_back_handler(ctx: BridgeContext, _payload: serde_json::Value) -> BridgeHandlerFuture {
    Box::pin(async move {
        crate::navigation::navigate_back(&ctx.window);
        Ok(serde_json::json!({ "ok": true }))
    })
}

fn screenshot_capture_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    Box::pin(async move {
        validate_empty_payload(&payload)?;
        let response = crate::screenshot::capture(context.app, context.window)
            .await
            .map_err(|(code, message)| BridgeHandlerError { code, message })?;
        serde_json::to_value(response).map_err(|error| BridgeHandlerError {
            code: "SERIALIZATION_FAILED",
            message: error.to_string(),
        })
    })
}

fn emoji_prepare_custom_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    Box::pin(async move {
        let request: crate::custom_emoji::PrepareCustomEmojiRequest = parse_payload(payload)?;
        let response = crate::custom_emoji::prepare_for_bridge(context.app, context.window, request)
            .await
            .map_err(|message| BridgeHandlerError {
                code: "CUSTOM_EMOJI_PREPARE_FAILED",
                message,
            })?;
        serde_json::to_value(response).map_err(|error| BridgeHandlerError {
            code: "SERIALIZATION_FAILED",
            message: error.to_string(),
        })
    })
}

fn clipboard_write_image_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    Box::pin(async move {
        let request: crate::screenshot::CopyImageClipboardRequest = parse_payload(payload)?;
        crate::screenshot::copy_image_to_clipboard(context.app, context.window, request)
            .await
            .map_err(|message| BridgeHandlerError {
                code: "CLIPBOARD_WRITE_IMAGE_FAILED",
                message,
            })?;
        Ok(serde_json::json!({ "copied": true }))
    })
}

fn desktop_autostart_get_handler(
    context: BridgeContext,
    _payload: serde_json::Value,
) -> BridgeHandlerFuture {
    Box::pin(async move {
        let state = crate::autostart::get_state(&context.app).map_err(|message| {
            BridgeHandlerError {
                code: "AUTOSTART_READ_FAILED",
                message,
            }
        })?;
        serde_json::to_value(state).map_err(|error| BridgeHandlerError {
            code: "SERIALIZATION_FAILED",
            message: error.to_string(),
        })
    })
}

fn desktop_autostart_set_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    Box::pin(async move {
        let request: crate::autostart::SetAutoStartRequest = parse_payload(payload)?;
        let state =
            crate::autostart::set_enabled(&context.app, request.enabled).map_err(|message| {
                BridgeHandlerError {
                    code: "AUTOSTART_WRITE_FAILED",
                    message,
                }
            })?;
        serde_json::to_value(state).map_err(|error| BridgeHandlerError {
            code: "SERIALIZATION_FAILED",
            message: error.to_string(),
        })
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SyncCalendarReminderStatePayload {
    calendar_connected: bool,
    #[serde(default)]
    active_meeting: Option<crate::meeting::reminder::CalendarReminderMeeting>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ShowCalendarReminderPayload {
    meeting_key: String,
    title: String,
    live: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct HideCalendarReminderPayload {
    #[serde(default)]
    meeting_key: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MarkCalendarReminderHandledPayload {
    meeting_key: String,
}

fn meeting_audio_input_active_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    Box::pin(async move {
        validate_empty_payload(&payload)?;
        let active = crate::meeting::meeting_audio_input_active(context.window).map_err(|message| {
            BridgeHandlerError {
                code: "MEETING_AUDIO_INPUT_PROBE_FAILED",
                message,
            }
        })?;
        Ok(serde_json::json!({ "active": active }))
    })
}

fn meeting_calendar_reminder_sync_state_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    Box::pin(async move {
        let request: SyncCalendarReminderStatePayload = parse_payload(payload)?;
        crate::meeting::meeting_sync_calendar_reminder_state(
            context.app,
            context.window,
            request.calendar_connected,
            request.active_meeting,
        )
        .map_err(|message| BridgeHandlerError {
            code: "MEETING_CALENDAR_REMINDER_SYNC_FAILED",
            message,
        })?;
        Ok(serde_json::json!({ "ok": true }))
    })
}

fn meeting_calendar_reminder_show_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    Box::pin(async move {
        let request: ShowCalendarReminderPayload = parse_payload(payload)?;
        let shown = crate::meeting::meeting_show_calendar_reminder(
            context.app,
            context.window,
            request.meeting_key,
            request.title,
            request.live,
        )
        .await
        .map_err(|message| BridgeHandlerError {
            code: "MEETING_CALENDAR_REMINDER_SHOW_FAILED",
            message,
        })?;
        Ok(serde_json::json!({ "shown": shown }))
    })
}

fn meeting_calendar_reminder_hide_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    Box::pin(async move {
        let request: HideCalendarReminderPayload = parse_payload(payload)?;
        crate::meeting::meeting_hide_calendar_reminder(
            context.app,
            context.window,
            request.meeting_key,
        )
        .map_err(|message| BridgeHandlerError {
            code: "MEETING_CALENDAR_REMINDER_HIDE_FAILED",
            message,
        })?;
        Ok(serde_json::json!({ "ok": true }))
    })
}

fn meeting_calendar_reminder_mark_handled_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    Box::pin(async move {
        let request: MarkCalendarReminderHandledPayload = parse_payload(payload)?;
        crate::meeting::meeting_mark_calendar_reminder_handled(
            context.app,
            context.window,
            request.meeting_key,
        )
        .map_err(|message| BridgeHandlerError {
            code: "MEETING_CALENDAR_REMINDER_MARK_FAILED",
            message,
        })?;
        Ok(serde_json::json!({ "ok": true }))
    })
}

fn meeting_window_reveal_main_handler(
    context: BridgeContext,
    payload: serde_json::Value,
) -> BridgeHandlerFuture {
    Box::pin(async move {
        validate_empty_payload(&payload)?;
        crate::meeting::meeting_reveal_main_window(context.app, context.window).map_err(
            |message| BridgeHandlerError {
                code: "MEETING_REVEAL_MAIN_WINDOW_FAILED",
                message,
            },
        )?;
        Ok(serde_json::json!({ "ok": true }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_exposes_only_explicit_methods() {
        assert_eq!(descriptors().len(), 65);
        for v19_method in ["desktop.autostart.get", "desktop.autostart.set"] {
            let reg = find(v19_method).expect(v19_method);
            assert_eq!(reg.descriptor.introduced_contract_revision, 19);
            assert_eq!(reg.descriptor.api_versions, &[1]);
        }
        for v20_method in [
            "meeting.audioInputActive",
            "meeting.calendarReminder.syncState",
            "meeting.calendarReminder.show",
            "meeting.calendarReminder.hide",
            "meeting.calendarReminder.markHandled",
            "meeting.window.revealMain",
        ] {
            let reg = find(v20_method).expect(v20_method);
            assert_eq!(reg.descriptor.introduced_contract_revision, 20);
            assert_eq!(reg.descriptor.api_versions, &[1]);
        }
        let clipboard_reg = find("clipboard.writeImage").expect("clipboard.writeImage");
        assert_eq!(clipboard_reg.descriptor.introduced_contract_revision, 18);
        assert_eq!(clipboard_reg.descriptor.api_versions, &[1]);
        let calendar = find("calendar.events").expect("calendar.events");
        assert_eq!(calendar.descriptor.introduced_contract_revision, 18);
        assert_eq!(calendar.descriptor.api_versions, &[1]);
        for v17_method in [
            "desktop.site.list",
            "desktop.site.switch",
            "desktop.cache.clear",
            "desktop.navigation.back",
            "screenshot.capture",
            "emoji.prepareCustom",
        ] {
            let reg = find(v17_method).expect(v17_method);
            assert_eq!(reg.descriptor.introduced_contract_revision, 17);
            assert_eq!(reg.descriptor.api_versions, &[1]);
        }
        for v16_method in ["msgdb.searchMessages", "msgdb.getSearchIndexStatus"] {
            let reg = find(v16_method).expect(v16_method);
            assert_eq!(reg.descriptor.introduced_contract_revision, 16);
            assert_eq!(reg.descriptor.api_versions, &[1]);
        }
        for msgdb_method in [
            "msgdb.getPage",
            "msgdb.upsertMessages",
            "msgdb.applyOps",
            "msgdb.getMeta",
            "msgdb.setMeta",
            "msgdb.resolveSessionIdByTeamId",
            "msgdb.upsertTeamSessionMap",
            "msgdb.getDraft",
            "msgdb.saveDraft",
            "msgdb.deleteDraft",
            "msgdb.listDraftSummaries",
            "msgdb.getRecallEditable",
            "msgdb.saveRecallEditable",
            "msgdb.deleteRecallEditable",
            "msgdb.evict",
            "msgdb.clear",
            "msgdb.stats",
        ] {
            let reg = find(msgdb_method).expect(msgdb_method);
            assert_eq!(reg.descriptor.introduced_contract_revision, 10);
            assert_eq!(reg.descriptor.api_versions, &[1]);
        }
        for v11_method in [
            "msgdb.listConversations",
            "msgdb.purgeExpired",
            "msgdb.media.resolve",
            "msgdb.media.stats",
            "msgdb.media.clear",
            "msgdb.media.importLocal",
        ] {
            let reg = find(v11_method).expect(v11_method);
            assert_eq!(reg.descriptor.introduced_contract_revision, 11);
            assert_eq!(reg.descriptor.api_versions, &[1]);
        }
        for v12_method in [
            "msgdb.getCapabilities",
            "msgdb.getKvMeta",
            "msgdb.setKvMeta",
            "msgdb.scanMessages",
            "msgdb.rewriteMessages",
            "msgdb.listDrafts",
        ] {
            let reg = find(v12_method).expect(v12_method);
            assert_eq!(reg.descriptor.introduced_contract_revision, 12);
            assert_eq!(reg.descriptor.api_versions, &[1]);
        }
        let release = find("msgdb.media.releasePending").expect("msgdb.media.releasePending");
        assert_eq!(release.descriptor.introduced_contract_revision, 13);
        assert_eq!(release.descriptor.api_versions, &[1]);
        let presence_idle = find("presence.getIdleSeconds").expect("presence.getIdleSeconds");
        assert_eq!(presence_idle.descriptor.introduced_contract_revision, 14);
        assert_eq!(presence_idle.descriptor.api_versions, &[1]);
        let updater_prefetch = find("updater.prefetch").expect("updater.prefetch");
        assert_eq!(updater_prefetch.descriptor.introduced_contract_revision, 15);
        assert_eq!(updater_prefetch.descriptor.api_versions, &[1]);
        assert!(find("media.preview").is_some());
        assert!(find("video.prepare").is_some());
        assert!(find("browser.open").is_some());
        assert!(find("files.preview").is_some());
        assert!(find("bridge.info").is_some());
        assert!(find("locale.get").is_some());
        assert!(find("locale.set").is_some());
        assert!(find("notifications.permission").is_some());
        assert!(find("diagnostics.record").is_some());
        assert!(find("diagnostics.snapshot").is_some());
        assert!(find("diagnostics.clear").is_some());
        assert!(find("diagnostics.info").is_some());
        assert!(find("recording.audio.read").is_some());
        assert!(find("recording.shortcut.reconcile").is_some());
        assert!(find("recording.overlay.sync").is_some());
        assert!(find("meeting_start_recording").is_none());
    }

    #[test]
    fn support_requires_a_registered_api_version() {
        assert!(supports(&request("bridge.info", 1)));
        assert!(supports(&request("notifications.permission", 1)));
        assert!(supports(&request("diagnostics.info", 1)));
        assert!(supports(&request("recording.audio.read", 1)));
        assert!(supports(&request("recording.overlay.sync", 1)));
        assert!(supports(&request("recording.overlay.sync", 2)));
        assert!(supports(&request("recording.overlay.sync", 3)));
        assert!(supports(&request("recording.overlay.sync", 4)));
        assert!(!supports(&request("recording.overlay.sync", 5)));
        assert!(!supports(&request("recording.audio.read", 2)));
        assert!(supports(&request("recording.shortcut.reconcile", 1)));
        assert!(!supports(&request("recording.shortcut.reconcile", 2)));
        assert!(!supports(&request("notifications.permission", 2)));
        assert!(supports(&request("presence.getIdleSeconds", 1)));
        assert!(!supports(&request("presence.getIdleSeconds", 2)));
        assert!(!supports(&request("bridge.info", 2)));
        assert!(!supports(&request("bridge.missing", 1)));
    }

    #[test]
    fn recording_audio_read_declares_its_contract_revision() {
        let descriptor = &find("recording.audio.read").unwrap().descriptor;
        assert_eq!(descriptor.introduced_contract_revision, 3);
        assert_eq!(descriptor.api_versions, &[1]);
    }

    fn request(method: &str, api_version: u32) -> BridgeProbeRequest {
        BridgeProbeRequest {
            method: method.to_string(),
            required_contract_revision: 1,
            api_version,
        }
    }
}
