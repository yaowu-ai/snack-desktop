pub(crate) mod key;
pub(crate) mod media;
pub(crate) mod ocr;
#[cfg(target_os = "windows")]
pub(crate) mod ocr_windows;
pub(crate) mod schema;
pub(crate) mod search;
pub(crate) mod store;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde::Deserialize;
use tauri::{AppHandle, Manager, Url, WebviewWindow};

use self::key::{KeyProvider, SystemKeyringProvider};
use self::store::{
    ClearScope, ConvMetaPatch, EvictionPolicy, MessageOp, MessagePageQuery, MessageRewriteItem,
    MessageScanCursor, RecallEditable, ScopeWorkerHandle, StoreCommand, StoreError, StoredDraft,
    StoredMessage, TeamSessionEntry,
};

pub(crate) fn initialize(app: &AppHandle) {
    let db_dir = resolve_msgdb_dir(app);
    let app_for_log = app.clone();
    let on_recovery: Arc<dyn Fn(&str, &str) + Send + Sync> =
        Arc::new(move |scope_key: &str, reason: &str| {
            crate::logging::write_app_log(
                &app_for_log,
                "warn",
                "msgdb",
                "Recreated encrypted message database after unrecoverable state",
                Some(&serde_json::json!({
                    "scopeKeyPrefix": &scope_key[..scope_key.len().min(8)],
                    "reason": reason,
                })),
            );
        });
    app.manage(MsgDbManager::new(
        db_dir,
        Arc::new(SystemKeyringProvider),
        on_recovery,
    ));
    app.manage(media::MediaCacheManager::new(
        media::resolve_media_cache_root(app),
        Arc::new(media::HttpMediaDownloader),
    ));
    app.manage(ocr::OcrWorker::spawn(app.clone()));
}

fn resolve_msgdb_dir(app: &AppHandle) -> PathBuf {
    if let Ok(dir) = app.path().app_data_dir() {
        return dir.join("msgdb");
    }
    if let Ok(home) = app.path().home_dir() {
        return home.join(".snack").join("msgdb");
    }
    std::env::temp_dir().join("snack").join("msgdb")
}

pub(crate) struct MsgDbManager {
    db_dir: PathBuf,
    key_provider: Arc<dyn KeyProvider>,
    on_recovery: Arc<dyn Fn(&str, &str) + Send + Sync>,
    workers: Mutex<HashMap<String, Arc<ScopeWorkerHandle>>>,
}

impl MsgDbManager {
    pub(crate) fn new(
        db_dir: PathBuf,
        key_provider: Arc<dyn KeyProvider>,
        on_recovery: Arc<dyn Fn(&str, &str) + Send + Sync>,
    ) -> Self {
        Self {
            db_dir,
            key_provider,
            on_recovery,
            workers: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) async fn execute(
        &self,
        scope_key: &str,
        command: StoreCommand,
    ) -> Result<serde_json::Value, StoreError> {
        let is_drop = matches!(
            command,
            StoreCommand::Clear {
                scope: ClearScope {
                    drop_db: Some(true),
                    ..
                }
            }
        );

        let worker = self.get_or_spawn_worker(scope_key)?;
        let result = worker.execute(command).await;

        if is_drop {
            if let Ok(mut guard) = self.workers.lock() {
                guard.remove(scope_key);
            }
        }
        result
    }

    fn get_or_spawn_worker(&self, scope_key: &str) -> Result<Arc<ScopeWorkerHandle>, StoreError> {
        let mut guard = self
            .workers
            .lock()
            .map_err(|_| StoreError::new("WORKER_LOCK_POISONED", "msgdb worker lock poisoned"))?;
        if let Some(existing) = guard.get(scope_key) {
            return Ok(Arc::clone(existing));
        }
        let handle = Arc::new(ScopeWorkerHandle::spawn(
            self.db_dir.clone(),
            scope_key.to_string(),
            Arc::clone(&self.key_provider),
            Arc::clone(&self.on_recovery),
        )?);
        guard.insert(scope_key.to_string(), Arc::clone(&handle));
        Ok(handle)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ScopeIdentity {
    pub(crate) origin: Option<String>,
    pub(crate) tenant_id: String,
    pub(crate) owner_type: String,
    pub(crate) user_id: String,
    pub(crate) scope_key: Option<String>,
}

pub(crate) fn extract_origin(url: &Url) -> Result<String, StoreError> {
    let Some(host) = url.host_str() else {
        return Err(StoreError::new(
            "SCOPE_MISMATCH",
            "main webview url has no valid host",
        ));
    };
    let origin = match url.port() {
        Some(port) => format!("{}://{}:{}", url.scheme(), host, port),
        None => format!("{}://{}", url.scheme(), host),
    };
    Ok(origin)
}

pub(crate) fn compute_scope_key(
    origin: &str,
    tenant_id: &str,
    owner_type: &str,
    user_id: &str,
) -> String {
    let raw = format!("{origin}|{tenant_id}|{owner_type}|{user_id}");
    let hex = blake3::hash(raw.as_bytes()).to_hex().to_string();
    hex[..32].to_ascii_lowercase()
}

pub(crate) fn verify_scope_for_origin(
    window_origin: &str,
    scope: &ScopeIdentity,
) -> Result<String, StoreError> {
    let tenant_id = scope.tenant_id.trim();
    let user_id = scope.user_id.trim();
    let owner_type = scope.owner_type.trim();
    if tenant_id.is_empty() || user_id.is_empty() {
        return Err(StoreError::new(
            "SCOPE_MISMATCH",
            "tenantId and userId must be non-empty",
        ));
    }
    if owner_type != "internal" && owner_type != "external" {
        return Err(StoreError::new(
            "SCOPE_MISMATCH",
            "ownerType must be internal or external",
        ));
    }
    if let Some(claimed_origin) = scope.origin.as_deref() {
        if !claimed_origin.is_empty() && claimed_origin != window_origin {
            return Err(StoreError::new(
                "SCOPE_MISMATCH",
                "claimed origin does not match main webview origin",
            ));
        }
    }
    let computed = compute_scope_key(window_origin, tenant_id, owner_type, user_id);
    if let Some(claimed_key) = scope.scope_key.as_deref() {
        if !claimed_key.is_empty() && !claimed_key.eq_ignore_ascii_case(&computed) {
            return Err(StoreError::new(
                "SCOPE_MISMATCH",
                "claimed scopeKey does not match computed host scope",
            ));
        }
    }
    Ok(computed)
}

fn resolve_window_scope(
    window: &WebviewWindow,
    scope: &ScopeIdentity,
) -> Result<String, StoreError> {
    let url = window
        .url()
        .map_err(|err| StoreError::new("SCOPE_MISMATCH", err.to_string()))?;
    let origin = extract_origin(&url)?;
    verify_scope_for_origin(&origin, scope)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GetPageRequest {
    scope: ScopeIdentity,
    conv_id: String,
    query: MessagePageQuery,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpsertMessagesRequest {
    scope: ScopeIdentity,
    conv_id: String,
    messages: Vec<StoredMessage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApplyOpsRequest {
    scope: ScopeIdentity,
    ops: Vec<MessageOp>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConvRequest {
    scope: ScopeIdentity,
    conv_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetMetaRequest {
    scope: ScopeIdentity,
    conv_id: String,
    patch: ConvMetaPatch,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResolveTeamRequest {
    scope: ScopeIdentity,
    team_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpsertTeamMapRequest {
    scope: ScopeIdentity,
    entries: Vec<TeamSessionEntry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SaveDraftRequest {
    scope: ScopeIdentity,
    conv_id: String,
    draft: StoredDraft,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScopeOnlyRequest {
    scope: ScopeIdentity,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SaveRecallEditableRequest {
    scope: ScopeIdentity,
    item: RecallEditable,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EvictRequest {
    scope: ScopeIdentity,
    policy: EvictionPolicy,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClearRequest {
    scope: ScopeIdentity,
    #[serde(flatten)]
    clear_scope: ClearScope,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PurgeExpiredRequest {
    scope: ScopeIdentity,
    older_than_ms: i64,
    #[serde(default)]
    active_conv_ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MediaResolveRequest {
    scope: ScopeIdentity,
    hash: String,
    kind: String,
    remote_url: String,
    #[serde(default)]
    mime_type: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MediaClearRequest {
    scope: ScopeIdentity,
    #[serde(default)]
    kinds: Option<Vec<String>>,
    #[serde(default)]
    older_than_ms: Option<i64>,
    #[serde(default)]
    all: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MediaImportLocalRequest {
    scope: ScopeIdentity,
    hash: String,
    kind: String,
    local_path: String,
    #[serde(default)]
    mime_type: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GetKvMetaRequest {
    scope: ScopeIdentity,
    #[serde(default)]
    keys: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetKvMetaRequest {
    scope: ScopeIdentity,
    entries: HashMap<String, Option<String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScanMessagesRequest {
    scope: ScopeIdentity,
    #[serde(default)]
    cursor: Option<MessageScanCursor>,
    #[serde(default = "default_scan_limit")]
    limit: usize,
}

fn default_scan_limit() -> usize {
    store::MAX_BATCH_SIZE
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RewriteMessagesRequest {
    scope: ScopeIdentity,
    items: Vec<MessageRewriteItem>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchMessagesRequest {
    scope: ScopeIdentity,
    query: search::LocalMessageSearchQuery,
}

fn parse<T: for<'de> Deserialize<'de>>(payload: serde_json::Value) -> Result<T, StoreError> {
    serde_json::from_value(payload)
        .map_err(|err| StoreError::new("INVALID_PAYLOAD", err.to_string()))
}

pub(crate) async fn handle_bridge_call(
    app: &AppHandle,
    window: &WebviewWindow,
    method: &str,
    payload: serde_json::Value,
) -> Result<serde_json::Value, StoreError> {
    let manager = app.state::<MsgDbManager>();
    match method {
        "msgdb.getPage" => {
            let req: GetPageRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            manager
                .execute(
                    &scope_key,
                    StoreCommand::GetPage {
                        conv_id: req.conv_id,
                        query: req.query,
                    },
                )
                .await
        }
        "msgdb.upsertMessages" => {
            let req: UpsertMessagesRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            manager
                .execute(
                    &scope_key,
                    StoreCommand::UpsertMessages {
                        conv_id: req.conv_id,
                        messages: req.messages,
                    },
                )
                .await
        }
        "msgdb.applyOps" => {
            let req: ApplyOpsRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            manager
                .execute(&scope_key, StoreCommand::ApplyOps { ops: req.ops })
                .await
        }
        "msgdb.getMeta" => {
            let req: ConvRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            manager
                .execute(
                    &scope_key,
                    StoreCommand::GetMeta {
                        conv_id: req.conv_id,
                    },
                )
                .await
        }
        "msgdb.setMeta" => {
            let req: SetMetaRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            manager
                .execute(
                    &scope_key,
                    StoreCommand::SetMeta {
                        conv_id: req.conv_id,
                        patch: req.patch,
                    },
                )
                .await
        }
        "msgdb.resolveSessionIdByTeamId" => {
            let req: ResolveTeamRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            manager
                .execute(
                    &scope_key,
                    StoreCommand::ResolveSessionIdByTeamId {
                        team_id: req.team_id,
                    },
                )
                .await
        }
        "msgdb.upsertTeamSessionMap" => {
            let req: UpsertTeamMapRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            manager
                .execute(
                    &scope_key,
                    StoreCommand::UpsertTeamSessionMap {
                        entries: req.entries,
                    },
                )
                .await
        }
        "msgdb.getDraft" => {
            let req: ConvRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            manager
                .execute(
                    &scope_key,
                    StoreCommand::GetDraft {
                        conv_id: req.conv_id,
                    },
                )
                .await
        }
        "msgdb.saveDraft" => {
            let req: SaveDraftRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            manager
                .execute(
                    &scope_key,
                    StoreCommand::SaveDraft {
                        conv_id: req.conv_id,
                        draft: req.draft,
                    },
                )
                .await
        }
        "msgdb.deleteDraft" => {
            let req: ConvRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            manager
                .execute(
                    &scope_key,
                    StoreCommand::DeleteDraft {
                        conv_id: req.conv_id,
                    },
                )
                .await
        }
        "msgdb.listDraftSummaries" => {
            let req: ScopeOnlyRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            manager
                .execute(&scope_key, StoreCommand::ListDraftSummaries)
                .await
        }
        "msgdb.getRecallEditable" => {
            let req: ConvRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            manager
                .execute(
                    &scope_key,
                    StoreCommand::GetRecallEditable {
                        conv_id: req.conv_id,
                    },
                )
                .await
        }
        "msgdb.saveRecallEditable" => {
            let req: SaveRecallEditableRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            manager
                .execute(
                    &scope_key,
                    StoreCommand::SaveRecallEditable { item: req.item },
                )
                .await
        }
        "msgdb.deleteRecallEditable" => {
            let req: ConvRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            manager
                .execute(
                    &scope_key,
                    StoreCommand::DeleteRecallEditable {
                        conv_id: req.conv_id,
                    },
                )
                .await
        }
        "msgdb.evict" => {
            let req: EvictRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            manager
                .execute(&scope_key, StoreCommand::Evict { policy: req.policy })
                .await
        }
        "msgdb.clear" => {
            let req: ClearRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            let is_drop = req.clear_scope.drop_db.unwrap_or(false);
            let clear_kind = req.clear_scope.kind.clone();
            let clear_conv = req.clear_scope.conv_id.clone();
            let res = manager
                .execute(
                    &scope_key,
                    StoreCommand::Clear {
                        scope: req.clear_scope,
                    },
                )
                .await?;
            if is_drop {
                if let Some(cache) = app.try_state::<media::MediaCacheManager>() {
                    cache.remove_scope_cache(&scope_key);
                }
            }
            crate::logging::write_app_log(
                app,
                "info",
                "msgdb",
                "Cleared local message store",
                Some(&serde_json::json!({
                    "dropDb": is_drop,
                    "kind": clear_kind,
                    "convId": clear_conv,
                })),
            );
            Ok(res)
        }
        "msgdb.stats" => {
            let req: ScopeOnlyRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            if let Some(cache) = app.try_state::<media::MediaCacheManager>() {
                cache.set_active_scope(&scope_key);
            }
            manager.execute(&scope_key, StoreCommand::Stats).await
        }
        "msgdb.listConversations" => {
            let req: ScopeOnlyRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            if let Some(cache) = app.try_state::<media::MediaCacheManager>() {
                cache.set_active_scope(&scope_key);
            }
            manager
                .execute(&scope_key, StoreCommand::ListConversations)
                .await
        }
        "msgdb.purgeExpired" => {
            let req: PurgeExpiredRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            manager
                .execute(
                    &scope_key,
                    StoreCommand::PurgeExpired {
                        older_than_ms: req.older_than_ms,
                        active_conv_ids: req.active_conv_ids,
                    },
                )
                .await
        }
        "msgdb.media.resolve" => {
            let req: MediaResolveRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            let cache = app.state::<media::MediaCacheManager>();
            cache.set_active_scope(&scope_key);
            let (resolved_url, cookie_token) =
                media::resolve_remote_download_auth(window, &req.remote_url)?;
            let res = match cache
                .resolve_media(
                    &manager,
                    &scope_key,
                    &req.hash,
                    &req.kind,
                    &resolved_url,
                    req.mime_type.as_deref(),
                    cookie_token,
                )
                .await
            {
                Ok(res) => {
                    if let Some(ocr_worker) = app.try_state::<ocr::OcrWorker>() {
                        ocr_worker.enqueue(
                            &scope_key,
                            &req.hash,
                            &req.kind,
                            &res.local_path,
                            &res.mime_type,
                            res.size,
                        );
                    }
                    res
                }
                Err(err) => {
                    crate::logging::write_app_log(
                        app,
                        "warn",
                        "msgdb.media",
                        "Failed to resolve local media cache",
                        Some(&serde_json::json!({
                            "kind": req.kind,
                            "hashPrefix": req.hash.chars().take(8).collect::<String>(),
                            "errorCode": err.code,
                        })),
                    );
                    return Err(err);
                }
            };
            serde_json::to_value(res)
                .map_err(|err| StoreError::new("SERIALIZATION_FAILED", err.to_string()))
        }
        "msgdb.media.stats" => {
            let req: ScopeOnlyRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            let cache = app.state::<media::MediaCacheManager>();
            cache.set_active_scope(&scope_key);
            let res = cache.stats(&manager, &scope_key).await?;
            serde_json::to_value(res)
                .map_err(|err| StoreError::new("SERIALIZATION_FAILED", err.to_string()))
        }
        "msgdb.media.clear" => {
            let req: MediaClearRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            let cache = app.state::<media::MediaCacheManager>();
            let res = cache
                .clear(&manager, &scope_key, req.kinds, req.older_than_ms, req.all)
                .await?;
            if res.deleted_count > 0 {
                crate::logging::write_app_log(
                    app,
                    "info",
                    "msgdb.media",
                    "Cleared local media cache",
                    Some(&serde_json::json!({
                        "deletedCount": res.deleted_count,
                        "freedBytes": res.freed_bytes,
                        "all": req.all,
                    })),
                );
            }
            serde_json::to_value(res)
                .map_err(|err| StoreError::new("SERIALIZATION_FAILED", err.to_string()))
        }
        "msgdb.media.releasePending" => {
            let req: ScopeOnlyRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            manager.execute(&scope_key, StoreCommand::MediaReleasePending).await
        }
        "msgdb.media.importLocal" => {
            let req: MediaImportLocalRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            let cache = app.state::<media::MediaCacheManager>();
            cache.set_active_scope(&scope_key);
            let res = cache
                .import_local(
                    &manager,
                    &scope_key,
                    &req.hash,
                    &req.kind,
                    &req.local_path,
                    req.mime_type.as_deref(),
                )
                .await?;
            if let Some(ocr_worker) = app.try_state::<ocr::OcrWorker>() {
                ocr_worker.enqueue(
                    &scope_key,
                    &req.hash,
                    &req.kind,
                    &res.local_path,
                    &res.mime_type,
                    res.size,
                );
            }
            serde_json::to_value(res)
                .map_err(|err| StoreError::new("SERIALIZATION_FAILED", err.to_string()))
        }
        "msgdb.getCapabilities" => {
            let req: ScopeOnlyRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            manager
                .execute(&scope_key, StoreCommand::GetCapabilities)
                .await
        }
        "msgdb.getKvMeta" => {
            let req: GetKvMetaRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            manager
                .execute(&scope_key, StoreCommand::GetKvMeta { keys: req.keys })
                .await
        }
        "msgdb.setKvMeta" => {
            let req: SetKvMetaRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            manager
                .execute(
                    &scope_key,
                    StoreCommand::SetKvMeta {
                        entries: req.entries,
                    },
                )
                .await
        }
        "msgdb.scanMessages" => {
            let req: ScanMessagesRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            manager
                .execute(
                    &scope_key,
                    StoreCommand::ScanMessages {
                        cursor: req.cursor,
                        limit: req.limit,
                    },
                )
                .await
        }
        "msgdb.rewriteMessages" => {
            let req: RewriteMessagesRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            manager
                .execute(
                    &scope_key,
                    StoreCommand::RewriteMessages { items: req.items },
                )
                .await
        }
        "msgdb.listDrafts" => {
            let req: ScopeOnlyRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            manager.execute(&scope_key, StoreCommand::ListDrafts).await
        }
        "msgdb.searchMessages" => {
            let req: SearchMessagesRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            manager
                .execute(
                    &scope_key,
                    StoreCommand::SearchMessages { query: req.query },
                )
                .await
        }
        "msgdb.getSearchIndexStatus" => {
            let req: ScopeOnlyRequest = parse(payload)?;
            let scope_key = resolve_window_scope(window, &req.scope)?;
            manager
                .execute(&scope_key, StoreCommand::GetSearchIndexStatus)
                .await
        }
        _ => Err(StoreError::new(
            "METHOD_OR_API_UNSUPPORTED",
            format!("unknown msgdb method: {method}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::{Arc, Mutex};

    use rusqlite::Connection;
    use tempfile::TempDir;

    use super::key::{generate_hex_key, KeyError, KeyProvider};
    use super::store::{
        apply_ops, db_file_path, evict, get_draft, get_meta, get_page, get_recall_editable,
        open_or_recover, resolve_session_id_by_team_id, save_draft, save_recall_editable,
        set_meta, stats, upsert_messages, upsert_team_session_map, ClearScope, ConvMetaPatch,
        EvictionPolicy, MessageOp, MessagePageQuery, RecallEditable, StoreCommand, StoredDraft,
        StoredMessage, TeamSessionEntry,
    };
    use super::*;

    #[derive(Default)]
    struct MockKeyProvider {
        keys: Mutex<HashMap<String, String>>,
        force_access_denied: Mutex<bool>,
    }

    impl MockKeyProvider {
        fn set_raw(&self, account: &str, key: &str) {
            self.keys
                .lock()
                .unwrap()
                .insert(account.to_string(), key.to_string());
        }

        fn get_raw(&self, account: &str) -> Option<String> {
            self.keys.lock().unwrap().get(account).cloned()
        }

        fn set_access_denied(&self, denied: bool) {
            *self.force_access_denied.lock().unwrap() = denied;
        }
    }

    impl KeyProvider for MockKeyProvider {
        fn get_key(&self, account: &str) -> Result<String, KeyError> {
            if *self.force_access_denied.lock().unwrap() {
                return Err(KeyError::AccessDenied("keychain locked".to_string()));
            }
            self.keys
                .lock()
                .unwrap()
                .get(account)
                .cloned()
                .ok_or(KeyError::NotFound)
        }

        fn set_key(&self, account: &str, secret_hex: &str) -> Result<(), KeyError> {
            if *self.force_access_denied.lock().unwrap() {
                return Err(KeyError::AccessDenied("keychain locked".to_string()));
            }
            self.keys
                .lock()
                .unwrap()
                .insert(account.to_string(), secret_hex.to_string());
            Ok(())
        }

        fn delete_key(&self, account: &str) -> Result<(), KeyError> {
            if *self.force_access_denied.lock().unwrap() {
                return Err(KeyError::AccessDenied("keychain locked".to_string()));
            }
            self.keys.lock().unwrap().remove(account);
            Ok(())
        }
    }

    fn make_message(conv_id: &str, id: &str, seq: i64, version: i64, content: &str) -> StoredMessage {
        StoredMessage {
            conv_id: conv_id.to_string(),
            id: id.to_string(),
            seq,
            version,
            sender_id: "u1".to_string(),
            is_mine: true,
            message_role: "user".to_string(),
            message_type: "text".to_string(),
            state: "completed".to_string(),
            create_time: "2026-12-07T00:00:00Z".to_string(),
            body: serde_json::json!({
                "id": id,
                "content": content,
                "attachments": [{ "id": "a1", "name": "secret.pdf" }],
                "sender": { "id": "u1", "name": "Alice" }
            }),
            layout: None,
            cached_at: 1000,
            metadata: None,
            schema_version: None,
        }
    }

    #[test]
    fn sqlcipher_encrypts_database_without_plaintext_leakage() {
        let dir = TempDir::new().unwrap();
        let keys = MockKeyProvider::default();
        let scope_key = compute_scope_key("https://snack.mechlabs.cn", "t1", "internal", "u1");
        let db_path = db_file_path(dir.path(), &scope_key);

        let secret_marker = "TOP_SECRET_SNACK_CHAT_PLAINTEXT_987654321";
        {
            let (mut conn, recovered) = open_or_recover(&db_path, &scope_key, &keys).unwrap();
            assert!(recovered.is_none());
            upsert_messages(
                &mut conn,
                "conv_1",
                vec![make_message("conv_1", "1001", 1, 1, secret_marker)],
            )
            .unwrap();
            // 强制将 WAL checkpoint 到主库文件，确保数据落盘后检验二进制内容
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
        }

        let db_bytes = fs::read(&db_path).unwrap();
        assert!(!db_bytes.is_empty());
        // SQLite 明文文件头是 "SQLite format 3\0"；SQLCipher 加密文件绝不应包含此头
        assert!(!db_bytes.starts_with(b"SQLite format 3\0"));
        assert!(
            !db_bytes
                .windows(secret_marker.len())
                .any(|w| w == secret_marker.as_bytes()),
            "encrypted .db file must not contain plaintext chat content"
        );
    }

    #[test]
    fn version_idempotent_merge_derived_fields_and_recall_scrub() {
        let dir = TempDir::new().unwrap();
        let keys = MockKeyProvider::default();
        let scope_key = "a".repeat(32);
        let db_path = db_file_path(dir.path(), &scope_key);
        let (mut conn, _) = open_or_recover(&db_path, &scope_key, &keys).unwrap();

        let msg1 = make_message("c1", "100", 1, 2, "initial v2");
        upsert_messages(&mut conn, "c1", vec![msg1]).unwrap();

        // 低版本写入被忽略
        let older = make_message("c1", "100", 1, 1, "stale v1");
        upsert_messages(&mut conn, "c1", vec![older]).unwrap();
        let page = get_page(
            &conn,
            "c1",
            &MessagePageQuery {
                latest: Some(true),
                before_seq: None,
                after_seq: None,
                before_id: None,
                limit: 10,
            },
        )
        .unwrap();
        assert_eq!(page[0].version, 2);
        assert_eq!(page[0].body["content"], "initial v2");

        // 同版本仅更新衍生字段（readReceipt / sender），不覆盖正文
        let mut same_ver = make_message("c1", "100", 1, 2, "should not overwrite content");
        same_ver.body["readReceipt"] = serde_json::json!({ "readCount": 3 });
        same_ver.body["sender"] = serde_json::json!({ "id": "u1", "name": "Alice Updated" });
        upsert_messages(&mut conn, "c1", vec![same_ver]).unwrap();
        let page = get_page(
            &conn,
            "c1",
            &MessagePageQuery {
                latest: Some(true),
                before_seq: None,
                after_seq: None,
                before_id: None,
                limit: 10,
            },
        )
        .unwrap();
        assert_eq!(page[0].body["content"], "initial v2");
        assert_eq!(page[0].body["readReceipt"]["readCount"], 3);
        assert_eq!(page[0].body["sender"]["name"], "Alice Updated");

        // 同版本较旧的 readReceipt 不得回退已落库的更高 readCount
        let mut stale_receipt = make_message("c1", "100", 1, 2, "stale");
        stale_receipt.body["readReceipt"] =
            serde_json::json!({ "totalRecipients": 5, "readCount": 1, "unreadCount": 4 });
        upsert_messages(&mut conn, "c1", vec![stale_receipt]).unwrap();
        let page = get_page(
            &conn,
            "c1",
            &MessagePageQuery {
                latest: Some(true),
                before_seq: None,
                after_seq: None,
                before_id: None,
                limit: 10,
            },
        )
        .unwrap();
        assert_eq!(page[0].body["readReceipt"]["readCount"], 3);
        assert_eq!(page[0].body["readReceipt"]["unreadCount"], 2);

        // 高版本全量覆盖
        let higher = make_message("c1", "100", 1, 3, "updated v3");
        let media_hash = "a".repeat(64);
        let media_path = dir.path().join("shared-media.bin");
        fs::write(&media_path, b"cached media").unwrap();
        let mut higher = higher;
        higher.body["attachments"] = serde_json::json!([{ "blake3": media_hash }]);
        upsert_messages(&mut conn, "c1", vec![higher]).unwrap();
        conn.execute(
            "INSERT INTO media (hash, kind, mime_type, size, path, last_access, ref_count) VALUES (?1, 'image', 'image/png', 12, ?2, 1, 1)",
            rusqlite::params![media_hash, media_path.to_string_lossy()],
        ).unwrap();
        let page = get_page(
            &conn,
            "c1",
            &MessagePageQuery {
                latest: Some(true),
                before_seq: None,
                after_seq: None,
                before_id: None,
                limit: 10,
            },
        )
        .unwrap();
        assert_eq!(page[0].version, 3);
        assert_eq!(page[0].body["content"], "updated v3");

        // 插入一条引用 msg 100 的消息
        let mut reply = make_message("c1", "101", 2, 1, "replying to 100");
        reply.body["attachments"] = serde_json::json!([{ "blake3": media_hash }]);
        reply.body["quoteMessageId"] = serde_json::json!("100");
        reply.body["quote"] = serde_json::json!({
            "messageId": "100",
            "senderName": "Alice",
            "previewText": "updated v3"
        });
        upsert_messages(&mut conn, "c1", vec![reply]).unwrap();

        // 执行撤回：物理清空正文/附件，同时清空引用快照
        apply_ops(
            &mut conn,
            vec![MessageOp::Recall {
                conv_id: "c1".to_string(),
                message_id: "100".to_string(),
                version: 4,
                recalled_at: Some("2026-12-07T01:00:00Z".to_string()),
            }],
        )
        .unwrap();

        let page = get_page(
            &conn,
            "c1",
            &MessagePageQuery {
                latest: Some(true),
                before_seq: None,
                after_seq: None,
                before_id: None,
                limit: 10,
            },
        )
        .unwrap();
        assert_eq!(page[0].state, "recalled");
        assert_eq!(page[0].version, 4);
        assert_eq!(page[0].body["content"], "消息已撤回");
        assert_eq!(page[0].body["attachments"], serde_json::json!([]));
        assert_eq!(page[1].body["quote"]["recalled"], true);
        assert_eq!(page[1].body["quote"]["previewText"], "[引用消息已撤回]");
        assert_eq!(page[1].body["attachments"][0]["blake3"], media_hash);
        let first_release = super::store::media_release_pending(&mut conn).unwrap();
        assert_eq!(first_release.deleted_count, 0);
        assert!(media_path.exists());

        apply_ops(
            &mut conn,
            vec![MessageOp::Recall {
                conv_id: "c1".to_string(),
                message_id: "101".to_string(),
                version: 2,
                recalled_at: None,
            }],
        )
        .unwrap();
        let final_release = super::store::media_release_pending(&mut conn).unwrap();
        assert_eq!(final_release.deleted_count, 1);
        assert_eq!(final_release.freed_bytes, 12);
        assert!(!media_path.exists());

        // 同版本非 recalled 不得回退已撤回消息
        let mut stale_normal = make_message("c1", "100", 1, 4, "attempt revert");
        stale_normal.body["sender"] = serde_json::json!({ "id": "u1", "name": "Alice New" });
        upsert_messages(&mut conn, "c1", vec![stale_normal]).unwrap();
        let page = get_page(
            &conn,
            "c1",
            &MessagePageQuery {
                latest: Some(true),
                before_seq: None,
                after_seq: None,
                before_id: None,
                limit: 10,
            },
        )
        .unwrap();
        assert_eq!(page[0].state, "recalled");
        assert_eq!(page[0].body["content"], "消息已撤回");
        assert_eq!(page[0].body["sender"]["name"], "Alice New");
    }

    #[test]
    fn two_level_eviction_at_2000_preserves_drafts_and_team_map() {
        let dir = TempDir::new().unwrap();
        let keys = MockKeyProvider::default();
        let scope_key = "b".repeat(32);
        let db_path = db_file_path(dir.path(), &scope_key);
        let (mut conn, _) = open_or_recover(&db_path, &scope_key, &keys).unwrap();

        // 15 个会话，每个 160 条 = 2400 条 > 2000
        for conv_idx in 0..15 {
            let conv_id = format!("conv_{conv_idx}");
            set_meta(
                &mut conn,
                &conv_id,
                ConvMetaPatch {
                    kind: Some("team_chat".to_string()),
                    team_id: Some(Some(format!("team_{conv_idx}"))),
                    local_min_seq: Some(1),
                    local_max_seq: Some(160),
                    has_more_older: Some(false),
                    last_access: Some(1000 + conv_idx as i64),
                    ..Default::default()
                },
            )
            .unwrap();

            // 分两批写入（每批 <= 100）
            let batch1: Vec<_> = (1..=80)
                .map(|s| make_message(&conv_id, &format!("{conv_idx}_{s}"), s, 1, "hello"))
                .collect();
            let batch2: Vec<_> = (81..=160)
                .map(|s| make_message(&conv_id, &format!("{conv_idx}_{s}"), s, 1, "hello"))
                .collect();
            upsert_messages(&mut conn, &conv_id, batch1).unwrap();
            upsert_messages(&mut conn, &conv_id, batch2).unwrap();
        }

        // 在最旧的会话 conv_0 保存草稿与撤回可编辑快照
        save_draft(
            &conn,
            "conv_0",
            StoredDraft {
                conv_id: "conv_0".to_string(),
                editor_json: None,
                plain_text: "unsent draft".to_string(),
                input_v2: None,
                quote: None,
                attachments: None,
                skill_tags: None,
                updated_at: 9999,
            },
        )
        .unwrap();
        save_recall_editable(
            &conn,
            RecallEditable {
                conv_id: "conv_0".to_string(),
                message_id: "m1".to_string(),
                editor_json: None,
                plain_text: "reedit".to_string(),
                input_v2: None,
                quote: None,
                recalled_at: 1000,
                expires_at: i64::MAX / 2,
            },
        )
        .unwrap();

        // 执行原生规格两级淘汰：{ maxTotal: 2000, keepPerConv: 150 }
        // 第一级后：15 * 150 = 2250 > 2000
        // 第二级淘汰最老的 2 个非活跃会话（conv_0, conv_1），剩余 13 * 150 = 1950 <= 2000
        evict(
            &mut conn,
            &EvictionPolicy {
                max_total: 2000,
                keep_per_conv: 150,
                max_total_bytes: None,
                target_total_bytes: None,
                min_keep_per_conv: None,
                active_conv_ids: vec!["conv_14".to_string()],
            },
        )
        .unwrap();

        let s = stats(&conn).unwrap();
        assert_eq!(s.message_count, 1950);
        assert_eq!(s.draft_count, 1);

        // 草稿、撤回可编辑快照与 teamId 映射完整保留
        assert_eq!(get_draft(&conn, "conv_0").unwrap().unwrap().plain_text, "unsent draft");
        assert!(get_recall_editable(&conn, "conv_0").unwrap().is_some());
        assert_eq!(
            resolve_session_id_by_team_id(&conn, "team_0").unwrap().as_deref(),
            Some("conv_0")
        );

        // 被第一级裁剪的会话 localMinSeq 更新为 11 且 hasMoreOlder = true
        let meta_mid = get_meta(&conn, "conv_5").unwrap().unwrap();
        assert_eq!(meta_mid.local_min_seq, 11);
        assert!(meta_mid.has_more_older);

        // 验证 upsertTeamSessionMap
        upsert_team_session_map(
            &mut conn,
            vec![TeamSessionEntry {
                team_id: "team_new".to_string(),
                session_id: "conv_new".to_string(),
            }],
        )
        .unwrap();
        assert_eq!(
            resolve_session_id_by_team_id(&conn, "team_new").unwrap().as_deref(),
            Some("conv_new")
        );
    }

    #[test]
    fn tampered_key_and_missing_key_recreate_db_while_busy_and_locked_preserve_db() {
        let dir = TempDir::new().unwrap();
        let keys = MockKeyProvider::default();
        let scope_key = "c".repeat(32);
        let db_path = db_file_path(dir.path(), &scope_key);

        // 1. 首次建库并写入数据
        {
            let (mut conn, recovered) = open_or_recover(&db_path, &scope_key, &keys).unwrap();
            assert!(recovered.is_none());
            upsert_messages(
                &mut conn,
                "c1",
                vec![make_message("c1", "1", 1, 1, "original data")],
            )
            .unwrap();
        }
        let original_key = keys.get_raw(&scope_key).unwrap();

        // 2. 模拟凭据库锁屏 / 权限拒绝：绝不删库、绝不轮换密钥
        keys.set_access_denied(true);
        let err = open_or_recover(&db_path, &scope_key, &keys).unwrap_err();
        assert_eq!(err.code, "KEY_UNAVAILABLE");
        keys.set_access_denied(false);
        assert_eq!(keys.get_raw(&scope_key).unwrap(), original_key);
        assert!(db_path.exists());

        // 3. 模拟 SQLITE_BUSY（另一连接持有 EXCLUSIVE 排他锁，阻断新连接读取与 WAL 初始化）：绝不删库、绝不轮换密钥
        {
            let lock_conn = Connection::open(&db_path).unwrap();
            lock_conn
                .execute_batch(&format!(
                    "PRAGMA key = \"x'{original_key}'\";
                     PRAGMA locking_mode = EXCLUSIVE;
                     BEGIN EXCLUSIVE;
                     INSERT OR REPLACE INTO drafts (conv_id, plain_text, updated_at) VALUES ('_lock', 'x', 1);"
                ))
                .unwrap();

            let err = open_or_recover(&db_path, &scope_key, &keys).unwrap_err();
            assert_eq!(err.code, "DB_BUSY");
            assert_eq!(keys.get_raw(&scope_key).unwrap(), original_key);
            assert!(db_path.exists());

            lock_conn.execute_batch("ROLLBACK;").unwrap();
        }

        // 确认原数据完好无损
        {
            let (conn, recovered) = open_or_recover(&db_path, &scope_key, &keys).unwrap();
            assert!(recovered.is_none());
            assert_eq!(stats(&conn).unwrap().message_count, 1);
        }

        // 4. 篡改密钥触发 NotADatabase -> 自动删库重建并生成新密钥
        let wrong_key = generate_hex_key();
        assert_ne!(wrong_key, original_key);
        keys.set_raw(&scope_key, &wrong_key);
        {
            let (conn, recovered) = open_or_recover(&db_path, &scope_key, &keys).unwrap();
            assert!(recovered.is_some());
            assert_eq!(stats(&conn).unwrap().message_count, 0);
            let rotated_key = keys.get_raw(&scope_key).unwrap();
            assert_ne!(rotated_key, wrong_key);
            assert_ne!(rotated_key, original_key);
        }

        // 5. 手动删除 keyring 条目（模拟用户在系统凭据管理器删除）-> 自动重建
        keys.delete_key(&scope_key).unwrap();
        {
            let (conn, recovered) = open_or_recover(&db_path, &scope_key, &keys).unwrap();
            assert!(recovered.is_some());
            assert_eq!(stats(&conn).unwrap().message_count, 0);
            assert!(keys.get_raw(&scope_key).is_some());
        }
    }

    #[test]
    fn scope_verification_and_drop_db_cleanup() {
        let valid_key = compute_scope_key("https://snack.mechlabs.cn", "t1", "internal", "42");
        assert_eq!(valid_key.len(), 32);

        let ok = verify_scope_for_origin(
            "https://snack.mechlabs.cn",
            &ScopeIdentity {
                origin: Some("https://snack.mechlabs.cn".to_string()),
                tenant_id: "t1".to_string(),
                owner_type: "internal".to_string(),
                user_id: "42".to_string(),
                scope_key: Some(valid_key.clone()),
            },
        );
        assert_eq!(ok.unwrap(), valid_key);

        // Origin 不一致直接拒绝
        let bad_origin = verify_scope_for_origin(
            "https://snack.mechlabs.cn",
            &ScopeIdentity {
                origin: Some("https://qasnack.mechlabs.cn".to_string()),
                tenant_id: "t1".to_string(),
                owner_type: "internal".to_string(),
                user_id: "42".to_string(),
                scope_key: None,
            },
        );
        assert_eq!(bad_origin.unwrap_err().code, "SCOPE_MISMATCH");

        // scopeKey 不一致直接拒绝
        let bad_key = verify_scope_for_origin(
            "https://snack.mechlabs.cn",
            &ScopeIdentity {
                origin: None,
                tenant_id: "t1".to_string(),
                owner_type: "internal".to_string(),
                user_id: "42".to_string(),
                scope_key: Some("0".repeat(32)),
            },
        );
        assert_eq!(bad_key.unwrap_err().code, "SCOPE_MISMATCH");

        // 验证通过专用工作线程执行写入与 dropDb 清理
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let dir = TempDir::new().unwrap();
            let keys = Arc::new(MockKeyProvider::default());
            let manager = MsgDbManager::new(
                dir.path().to_path_buf(),
                keys.clone(),
                Arc::new(|_, _| {}),
            );
            manager
                .execute(
                    &valid_key,
                    StoreCommand::UpsertMessages {
                        conv_id: "c1".to_string(),
                        messages: vec![make_message("c1", "1", 1, 1, "hi")],
                    },
                )
                .await
                .unwrap();

            let db_path = db_file_path(dir.path(), &valid_key);
            assert!(db_path.exists());
            assert!(keys.get_raw(&valid_key).is_some());

            // 退出登录清理：关闭连接、删库文件、删密钥
            manager
                .execute(
                    &valid_key,
                    StoreCommand::Clear {
                        scope: ClearScope {
                            all: Some(true),
                            drop_db: Some(true),
                            conv_id: None,
                            kind: None,
                        },
                    },
                )
                .await
                .unwrap();

            assert!(!db_path.exists());
            assert!(keys.get_raw(&valid_key).is_none());
        });
    }

    #[test]
    fn schema_v1_to_v2_migration_preserves_messages_and_drafts() {
        let dir = TempDir::new().unwrap();
        let keys = MockKeyProvider::default();
        let scope_key = "d".repeat(32);
        let db_path = db_file_path(dir.path(), &scope_key);
        let hex_key = generate_hex_key();
        keys.set_raw(&scope_key, &hex_key);

        // 模拟 Iter 4 上线时的 user_version = 1 数据库（不含 media 表）
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(&format!(
                "PRAGMA key = \"x'{hex_key}'\";
                 PRAGMA journal_mode = WAL;
                 CREATE TABLE messages (
                    conv_id TEXT NOT NULL, id TEXT NOT NULL, seq INTEGER NOT NULL,
                    version INTEGER NOT NULL DEFAULT 0, sender_id TEXT NOT NULL DEFAULT '',
                    is_mine INTEGER NOT NULL DEFAULT 0, message_role TEXT NOT NULL DEFAULT 'user',
                    message_type TEXT NOT NULL DEFAULT 'text', state TEXT NOT NULL DEFAULT 'completed',
                    create_time TEXT NOT NULL DEFAULT '', body_json TEXT NOT NULL,
                    layout_json TEXT, cached_at INTEGER NOT NULL, PRIMARY KEY (conv_id, id)
                 );
                 CREATE TABLE conv_meta (
                    conv_id TEXT PRIMARY KEY, kind TEXT, team_id TEXT UNIQUE,
                    local_min_seq INTEGER NOT NULL DEFAULT 0, local_max_seq INTEGER NOT NULL DEFAULT 0,
                    has_more_older INTEGER NOT NULL DEFAULT 0, last_access INTEGER NOT NULL DEFAULT 0,
                    last_read_seq INTEGER, legacy_min_id TEXT
                 );
                 CREATE TABLE drafts (
                    conv_id TEXT PRIMARY KEY, editor_json TEXT, plain_text TEXT NOT NULL DEFAULT '',
                    input_v2_json TEXT, quote_json TEXT, attachments_json TEXT,
                    skill_tags_json TEXT, updated_at INTEGER NOT NULL
                 );
                 CREATE TABLE recall_editable (
                    conv_id TEXT PRIMARY KEY, message_id TEXT NOT NULL, editor_json TEXT,
                    plain_text TEXT NOT NULL DEFAULT '', input_v2_json TEXT, quote_json TEXT,
                    recalled_at INTEGER NOT NULL, expires_at INTEGER NOT NULL
                 );
                 INSERT INTO messages (conv_id, id, seq, version, body_json, cached_at)
                 VALUES ('c1', '100', 1, 1, '{{\"content\":\"keep me\"}}', 1000);
                 INSERT INTO drafts (conv_id, plain_text, updated_at)
                 VALUES ('c1', 'important draft', 2000);
                 PRAGMA user_version = 1;"
            ))
            .unwrap();
        }

        // 通过 open_or_recover 平滑迁移至最新版本（含 media、kv_meta 与释放队列）
        let (conn, recovered) = open_or_recover(&db_path, &scope_key, &keys).unwrap();
        assert!(recovered.is_none());
        let version: i32 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, schema::SCHEMA_VERSION);

        // 原有消息与草稿完好无损
        let page = get_page(
            &conn,
            "c1",
            &MessagePageQuery {
                latest: Some(true),
                before_seq: None,
                after_seq: None,
                before_id: None,
                limit: 10,
            },
        )
        .unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].body["content"], "keep me");
        assert_eq!(
            get_draft(&conn, "c1").unwrap().unwrap().plain_text,
            "important draft"
        );

        // media 表已创建且可正常查询统计
        let mstats = super::store::media_stats(&conn).unwrap();
        assert_eq!(mstats.total_count, 0);
        let release_queue_exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'media_release_queue'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(release_queue_exists, 1);
    }

    struct MockMediaDownloader {
        calls: std::sync::atomic::AtomicUsize,
        payload: Vec<u8>,
        delay_ms: u64,
    }

    impl media::MediaDownloader for MockMediaDownloader {
        fn download_to_file(
            &self,
            _url: String,
            _cookie_token: Option<String>,
            dest: PathBuf,
            _max_bytes: u64,
        ) -> media::DownloadFuture {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let bytes = self.payload.clone();
            let delay = self.delay_ms;
            Box::pin(async move {
                if delay > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                }
                tokio::fs::write(&dest, &bytes).await.map_err(|e| e.to_string())?;
                Ok(media::DownloadedMedia {
                    size: bytes.len() as u64,
                    mime_type: "image/png".to_string(),
                })
            })
        }
    }

    #[test]
    fn media_resolve_singleflight_atomic_write_and_lru_eviction() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let db_dir = TempDir::new().unwrap();
            let cache_dir = TempDir::new().unwrap();
            let keys = Arc::new(MockKeyProvider::default());
            let db = Arc::new(MsgDbManager::new(
                db_dir.path().to_path_buf(),
                keys,
                Arc::new(|_, _| {}),
            ));
            let downloader = Arc::new(MockMediaDownloader {
                calls: std::sync::atomic::AtomicUsize::new(0),
                payload: vec![0x89, b'P', b'N', b'G', 1, 2, 3, 4, 5, 6],
                delay_ms: 40,
            });
            let cache = Arc::new(media::MediaCacheManager::new(
                cache_dir.path().to_path_buf(),
                downloader.clone(),
            ));
            let scope_key = "e".repeat(32);
            let hash1 = blake3::hash(b"same-image-bytes").to_hex().to_string();

            // 1. 并发 10 次 resolve 同一个 blake3，仅发起 1 次网络下载
            let mut handles = Vec::new();
            for _ in 0..10 {
                let db_c = Arc::clone(&db);
                let cache_c = Arc::clone(&cache);
                let scope_c = scope_key.clone();
                let hash_c = hash1.clone();
                handles.push(tokio::spawn(async move {
                    cache_c
                        .resolve_media(
                            &db_c,
                            &scope_c,
                            &hash_c,
                            "image",
                            "https://cdn.example.com/img.png",
                            Some("image/png"),
                            None,
                        )
                        .await
                        .unwrap()
                }));
            }
            let mut results = Vec::new();
            for h in handles {
                results.push(h.await.unwrap());
            }
            assert_eq!(downloader.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(results.len(), 10);
            let expected_path = PathBuf::from(&results[0].local_path);
            assert!(expected_path.is_file());
            assert_eq!(fs::read(&expected_path).unwrap(), downloader.payload);

            // 验证缓存目录中仅存 1 份物理文件且无 .tmp. 残留
            let entries: Vec<_> = fs::read_dir(cache_dir.path().join(&scope_key).join("image"))
                .unwrap()
                .flatten()
                .collect();
            assert_eq!(entries.len(), 1);

            // 2. 再次 resolve 命中本地缓存，不再触发下载
            let hit_res = cache
                .resolve_media(
                    &db,
                    &scope_key,
                    &hash1,
                    "image",
                    "https://cdn.example.com/img.png",
                    Some("image/png"),
                    None,
                )
                .await
                .unwrap();
            assert!(hit_res.hit);
            assert_eq!(downloader.calls.load(std::sync::atomic::Ordering::SeqCst), 1);

            // 3. 测试 LRU 淘汰：设置 image 配额为 20 字节（每个文件 10 字节，最多留 2 个）
            // 先手动将 hash1 标为 ref_count = 1，再插入一个 ref_count = 0 的孤儿和第三个文件，应优先淘汰孤儿
            cache.set_quota_for_test("image", 20);
            let orphan_hash = blake3::hash(b"orphan-image").to_hex().to_string();
            let orphan_path = cache.build_file_path(&scope_key, "image", &orphan_hash, "png");
            fs::write(&orphan_path, &downloader.payload).unwrap();
            db.execute(
                &scope_key,
                StoreCommand::MediaUpsert {
                    entry: super::store::MediaEntry {
                        hash: orphan_hash.clone(),
                        kind: "image".to_string(),
                        mime_type: "image/png".to_string(),
                        size: 10,
                        path: orphan_path.to_string_lossy().to_string(),
                        last_access: 9_999_999_999_999, // 访问时间更新，但 ref_count = 0 应优先淘汰
                        ref_count: 0,
                    },
                    quota_bytes: 20,
                    target_bytes: None,
                },
            )
            .await
            .unwrap();

            let hash3 = blake3::hash(b"third-image").to_hex().to_string();
            let res3 = cache
                .resolve_media(
                    &db,
                    &scope_key,
                    &hash3,
                    "image",
                    "https://cdn.example.com/3.png",
                    Some("image/png"),
                    None,
                )
                .await
                .unwrap();
            assert!(PathBuf::from(&res3.local_path).is_file());
            assert!(!orphan_path.exists(), "ref_count=0 orphan must be evicted first");
            assert!(expected_path.exists(), "referenced hash1 must remain");

            let mstats = cache.stats(&db, &scope_key).await.unwrap();
            assert_eq!(mstats.image.count, 2);
            assert_eq!(mstats.image.bytes, 20);
        });
    }

    #[test]
    fn media_protocol_range_and_purge_expired_preserve_drafts() {
        let scope_key = "f".repeat(32);
        let hash = blake3::hash(b"video-content-0123456789").to_hex().to_string();

        // 1. 协议 URI 解析兼容 macOS/Linux 与 Windows 格式，拒绝非法输入
        let mac_uri: tauri::http::Uri = format!("snack-media-cache://{scope_key}/video/{hash}")
            .parse()
            .unwrap();
        assert_eq!(
            media::parse_protocol_uri(&mac_uri),
            Some((scope_key.clone(), "video".to_string(), hash.clone()))
        );
        let win_uri: tauri::http::Uri =
            format!("http://snack-media-cache.localhost/{scope_key}/video/{hash}")
                .parse()
                .unwrap();
        assert_eq!(
            media::parse_protocol_uri(&win_uri),
            Some((scope_key.clone(), "video".to_string(), hash.clone()))
        );
        let bad_uri: tauri::http::Uri = format!("snack-media-cache://{scope_key}/../etc/{hash}")
            .parse()
            .unwrap();
        assert!(media::parse_protocol_uri(&bad_uri).is_none());

        // 2. HTTP Range 206 分段读取
        let tmp = TempDir::new().unwrap();
        let video_file = tmp.path().join("sample.mp4");
        fs::write(&video_file, b"0123456789abcdefghij").unwrap();
        let resp = media::serve_cached_media_file(
            &video_file,
            "video/mp4",
            true,
            &tauri::http::Method::GET,
            Some(Ok("bytes=4-9")),
        );
        assert_eq!(resp.status(), 206);
        assert_eq!(resp.body().as_slice(), b"456789");

        // 3. 7/30 天自动清理与一键清理严格保留 drafts
        let dir = TempDir::new().unwrap();
        let keys = MockKeyProvider::default();
        let db_path = db_file_path(dir.path(), &scope_key);
        let (mut conn, _) = open_or_recover(&db_path, &scope_key, &keys).unwrap();

        set_meta(
            &mut conn,
            "old_conv",
            ConvMetaPatch {
                last_access: Some(1_000),
                ..Default::default()
            },
        )
        .unwrap();
        set_meta(
            &mut conn,
            "fresh_conv",
            ConvMetaPatch {
                last_access: Some(100_000),
                ..Default::default()
            },
        )
        .unwrap();
        upsert_messages(&mut conn, "old_conv", vec![make_message("old_conv", "1", 1, 1, "old")]).unwrap();
        upsert_messages(&mut conn, "fresh_conv", vec![make_message("fresh_conv", "2", 1, 1, "new")]).unwrap();
        save_draft(
            &conn,
            "old_conv",
            StoredDraft {
                conv_id: "old_conv".to_string(),
                editor_json: None,
                plain_text: "never delete my draft".to_string(),
                input_v2: None,
                quote: None,
                attachments: None,
                skill_tags: None,
                updated_at: 500,
            },
        )
        .unwrap();

        let purged = super::store::purge_expired_conversations(&mut conn, 50_000, &[]).unwrap();
        assert_eq!(purged.cleared_conv_count, 1);
        assert_eq!(purged.cleared_message_count, 1);
        assert_eq!(stats(&conn).unwrap().message_count, 1);
        assert_eq!(
            get_draft(&conn, "old_conv").unwrap().unwrap().plain_text,
            "never delete my draft"
        );

        // 一键清理所有消息缓存同样保留草稿
        super::store::clear(
            &mut conn,
            &ClearScope {
                all: Some(true),
                drop_db: None,
                conv_id: None,
                kind: Some("messages".to_string()),
            },
        )
        .unwrap();
        assert_eq!(stats(&conn).unwrap().message_count, 0);
        assert_eq!(
            get_draft(&conn, "old_conv").unwrap().unwrap().plain_text,
            "never delete my draft"
        );
    }

    #[test]
    fn schema_evolution_kv_meta_scan_rewrite_and_draft_salvage() {
        let dir = TempDir::new().unwrap();
        let keys = MockKeyProvider::default();
        let scope_key = "a".repeat(32);
        let db_path = db_file_path(dir.path(), &scope_key);

        // 1. 打开新库应处于 Schema v3 并正确返回 capabilities
        let (mut conn, recovered) = open_or_recover(&db_path, &scope_key, &keys).unwrap();
        assert!(recovered.is_none());
        let caps = store::get_capabilities(&conn).unwrap();
        assert_eq!(caps.engine, "tauri-sqlite");
        assert_eq!(caps.schema_version, schema::SCHEMA_VERSION);
        assert_eq!(
            caps.contract_revision,
            crate::bridge::protocol::BRIDGE_CONTRACT_REVISION
        );
        assert!(caps.message_columns.iter().any(|c| c == "body_json"));
        assert!(caps.features.iter().any(|f| f == "kv_meta"));
        assert!(caps.features.iter().any(|f| f == "migration_rewrite"));

        // 2. kv_meta 写入、查询与删除
        store::set_kv_meta(
            &mut conn,
            HashMap::from([
                ("storage.cache_epoch".to_string(), Some("1".to_string())),
                ("storage.payload_version".to_string(), Some("2".to_string())),
            ]),
        )
        .unwrap();
        let kv = store::get_kv_meta(&conn, None).unwrap();
        assert_eq!(kv.get("storage.cache_epoch").map(String::as_str), Some("1"));
        assert_eq!(
            kv.get("storage.payload_version").map(String::as_str),
            Some("2")
        );
        store::set_kv_meta(
            &mut conn,
            HashMap::from([("storage.payload_version".to_string(), None)]),
        )
        .unwrap();
        let kv_after = store::get_kv_meta(
            &conn,
            Some(&[
                "storage.cache_epoch".to_string(),
                "storage.payload_version".to_string(),
            ]),
        )
        .unwrap();
        assert_eq!(kv_after.len(), 1);
        assert!(kv_after.contains_key("storage.cache_epoch"));

        // 3. scanMessages 游标分页遍历全部会话消息
        upsert_messages(
            &mut conn,
            "conv_a",
            vec![
                make_message("conv_a", "m1", 1, 1, "raw-1"),
                make_message("conv_a", "m2", 2, 1, "raw-2"),
            ],
        )
        .unwrap();
        upsert_messages(
            &mut conn,
            "conv_b",
            vec![make_message("conv_b", "m3", 1, 2, "raw-3")],
        )
        .unwrap();
        apply_ops(
            &mut conn,
            vec![MessageOp::Recall {
                conv_id: "conv_a".to_string(),
                message_id: "m2".to_string(),
                version: 2,
                recalled_at: Some("2026-12-09T00:00:00Z".to_string()),
            }],
        )
        .unwrap();

        let page1 = store::scan_messages(&conn, None, 2).unwrap();
        assert_eq!(page1.items.len(), 2);
        assert!(page1.next_cursor.is_some());
        let page2 = store::scan_messages(&conn, page1.next_cursor.as_ref(), 2).unwrap();
        assert_eq!(page2.items.len(), 1);
        assert!(page2.next_cursor.is_none());

        // 4. rewriteMessages 原地清洗：同版本可清洗、版本不匹配跳过、recalled 不可恢复原文
        let mut cleaned_m1 = page1.items[0].clone();
        cleaned_m1.body["content"] = serde_json::json!("cleaned-1");
        let mut bad_recall_attempt = make_message("conv_a", "m2", 2, 2, "leaked-content");
        bad_recall_attempt.state = "completed".to_string();
        let mut stale_m3 = page2.items[0].clone();
        stale_m3.body["content"] = serde_json::json!("stale-overwrite");

        let rewrite_res = store::rewrite_messages(
            &mut conn,
            vec![
                store::MessageRewriteItem {
                    conv_id: "conv_a".to_string(),
                    id: "m1".to_string(),
                    expected_version: 1,
                    next: cleaned_m1,
                },
                store::MessageRewriteItem {
                    conv_id: "conv_a".to_string(),
                    id: "m2".to_string(),
                    expected_version: 2,
                    next: bad_recall_attempt,
                },
                store::MessageRewriteItem {
                    conv_id: "conv_b".to_string(),
                    id: "m3".to_string(),
                    expected_version: 1, // 实际 version=2，乐观锁应跳过
                    next: stale_m3,
                },
            ],
        )
        .unwrap();
        assert_eq!(rewrite_res.updated_count, 1);
        assert_eq!(rewrite_res.skipped_count, 2);

        let conv_a_rows = get_page(
            &conn,
            "conv_a",
            &MessagePageQuery {
                latest: Some(true),
                before_seq: None,
                after_seq: None,
                before_id: None,
                limit: 10,
            },
        )
        .unwrap();
        assert_eq!(conv_a_rows[0].body["content"], "cleaned-1");
        assert_eq!(conv_a_rows[1].state, "recalled");
        assert_eq!(conv_a_rows[1].body["content"], "消息已撤回");

        // 5. listDrafts 与降级重建时的草稿抢救（salvage_drafts）
        save_draft(
            &conn,
            "conv_a",
            StoredDraft {
                conv_id: "conv_a".to_string(),
                editor_json: Some(serde_json::json!({"type": "doc"})),
                plain_text: "precious unsent draft".to_string(),
                input_v2: None,
                quote: None,
                attachments: None,
                skill_tags: None,
                updated_at: 9999,
            },
        )
        .unwrap();
        assert_eq!(store::list_drafts(&conn).unwrap().len(), 1);

        // 模拟客户端降级（user_version = 99 > SCHEMA_VERSION），触发重建并验证草稿完整抢救
        conn.execute_batch("PRAGMA user_version = 99;").unwrap();
        drop(conn);

        let (rebuilt_conn, recovery_reason) = open_or_recover(&db_path, &scope_key, &keys).unwrap();
        assert!(recovery_reason
            .as_deref()
            .unwrap_or("")
            .contains("user_version 99"));
        // 消息缓存被清空，但未发送的草稿被成功抢救回灌
        assert_eq!(stats(&rebuilt_conn).unwrap().message_count, 0);
        let rescued = get_draft(&rebuilt_conn, "conv_a").unwrap().unwrap();
        assert_eq!(rescued.plain_text, "precious unsent draft");
        let kv_rebuilt = store::get_kv_meta(&rebuilt_conn, None).unwrap();
        assert!(kv_rebuilt.contains_key("storage.last_recovery_reason"));
    }

    #[test]
    fn failed_migration_step_rolls_back_atomically_without_advancing_user_version() {
        let dir = TempDir::new().unwrap();
        let keys = MockKeyProvider::default();
        let scope_key = "b".repeat(32);
        let db_path = db_file_path(dir.path(), &scope_key);
        let (conn, _) = open_or_recover(&db_path, &scope_key, &keys).unwrap();
        let hex_key = keys.get_raw(&scope_key).unwrap();
        drop(conn);

        // 注入一个中途失败的 v4 迁移步（先建表再执行非法 SQL），验证事务完整回滚
        fn failing_v4(tx: &rusqlite::Transaction<'_>) -> Result<(), rusqlite::Error> {
            tx.execute_batch("CREATE TABLE should_rollback (id INTEGER PRIMARY KEY);")?;
            tx.execute_batch("ALTER TABLE non_existent_table ADD COLUMN boom TEXT;")
        }
        let failing_steps = [schema::MigrationStep {
            to_version: 4,
            name: "v4_failing_test",
            apply: failing_v4,
        }];

        let mut raw_conn = Connection::open(&db_path).unwrap();
        raw_conn
            .execute_batch(&format!(
                "PRAGMA key = \"x'{hex_key}'\"; DROP TABLE media_release_queue; PRAGMA user_version = 3;"
            ))
            .unwrap();
        let err =
            schema::configure_and_migrate_with_steps(&mut raw_conn, &hex_key, &failing_steps, 4)
                .expect_err("failing v4 step should return MigrationFailed");
        assert!(matches!(
            err,
            schema::SchemaInitError::MigrationFailed {
                target_version: 4,
                step: "v4_failing_test",
                ..
            }
        ));

        let ver: i32 = raw_conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, 3);
        let leaked: i64 = raw_conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'should_rollback'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(leaked, 0, "rolled-back DDL must not persist");
    }

    #[test]
    fn schema_v4_to_v5_migration_adds_local_op_id_and_persists_meta() {
        let dir = TempDir::new().unwrap();
        let keys = MockKeyProvider::default();
        let scope_key = "c".repeat(32);
        let db_path = db_file_path(dir.path(), &scope_key);
        let hex_key = "11".repeat(32);
        keys.set_raw(&scope_key, &hex_key);

        // 构造 v4 数据库（只跑前 4 步迁移，conv_meta 不含 local_op_id）
        {
            let mut v4_conn = Connection::open(&db_path).unwrap();
            schema::configure_and_migrate_with_steps(
                &mut v4_conn,
                &hex_key,
                &schema::MIGRATIONS[..4],
                4,
            )
            .unwrap();
            v4_conn
                .execute(
                    "INSERT INTO conv_meta (conv_id, kind, local_min_seq, local_max_seq, has_more_older, last_access)
                     VALUES ('conv_v4', 'team_chat', 1, 20, 0, 5000)",
                    [],
                )
                .unwrap();
            v4_conn
                .execute(
                    "INSERT INTO drafts (conv_id, plain_text, updated_at) VALUES ('conv_v4', 'keep-draft', 5000)",
                    [],
                )
                .unwrap();
        }

        // 用当前最新 schema 打开并验证平滑升级、localOpId / gaps 读写与清消息重置
        let (mut conn, recovered) = open_or_recover(&db_path, &scope_key, &keys).unwrap();
        assert!(recovered.is_none(), "v4 -> latest should migrate cleanly");
        let ver: i32 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, schema::SCHEMA_VERSION);

        let before = store::get_meta(&conn, "conv_v4").unwrap().unwrap();
        assert_eq!(before.local_max_seq, 20);
        assert_eq!(before.local_op_id, None);
        assert_eq!(before.gaps, None);

        set_meta(
            &mut conn,
            "conv_v4",
            ConvMetaPatch {
                local_op_id: Some(Some("999999999999".to_string())),
                gaps: Some(Some(vec![
                    store::SeqGap {
                        from_seq: 10,
                        to_seq: 15,
                    },
                    store::SeqGap {
                        from_seq: 16,
                        to_seq: 19,
                    },
                ])),
                ..Default::default()
            },
        )
        .unwrap();
        let updated = store::get_meta(&conn, "conv_v4").unwrap().unwrap();
        assert_eq!(updated.local_op_id.as_deref(), Some("999999999999"));
        assert_eq!(
            updated.gaps,
            Some(vec![store::SeqGap {
                from_seq: 10,
                to_seq: 19,
            }])
        );

        // 仅清理消息缓存时重置 local_op_id 与 gaps，但保留草稿
        store::clear(
            &mut conn,
            &ClearScope {
                conv_id: Some("conv_v4".to_string()),
                kind: Some("messages".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        let after_clear = store::get_meta(&conn, "conv_v4").unwrap().unwrap();
        assert_eq!(after_clear.local_max_seq, 0);
        assert_eq!(after_clear.local_op_id, None);
        assert_eq!(after_clear.gaps, None);
        let draft = store::get_draft(&conn, "conv_v4").unwrap().unwrap();
        assert_eq!(draft.plain_text, "keep-draft");
    }

    #[test]
    fn evict_by_bytes_hysteresis_and_stage2_fallback_preserve_active_and_drafts() {
        let dir = TempDir::new().unwrap();
        let keys = MockKeyProvider::default();
        let scope_key = "d".repeat(32);
        let db_path = db_file_path(dir.path(), &scope_key);
        let (mut conn, _) = open_or_recover(&db_path, &scope_key, &keys).unwrap();

        let big_payload = "x".repeat(450); // 每条消息约 ~500 字节
        // 写入 4 个会话，每个会话 4 条消息（每个会话约 ~2000 字节，总计 ~8000 字节）
        for idx in 0..4 {
            let cid = format!("conv_{idx}");
            let msgs: Vec<_> = (1..=4)
                .map(|seq| make_message(&cid, &format!("{cid}_{seq}"), seq, 1, &big_payload))
                .collect();
            upsert_messages(&mut conn, &cid, msgs).unwrap();
            set_meta(
                &mut conn,
                &cid,
                ConvMetaPatch {
                    kind: Some("team_chat".to_string()),
                    team_id: Some(Some(format!("team_{idx}"))),
                    local_min_seq: Some(1),
                    local_max_seq: Some(4),
                    has_more_older: Some(false),
                    last_access: Some(1000 + idx as i64 * 100),
                    ..Default::default()
                },
            )
            .unwrap();
        }
        save_draft(
            &conn,
            "conv_0",
            StoredDraft {
                conv_id: "conv_0".to_string(),
                editor_json: None,
                plain_text: "keep-me".to_string(),
                input_v2: None,
                quote: None,
                attachments: None,
                skill_tags: None,
                updated_at: 9999,
            },
        )
        .unwrap();

        let before = stats(&conn).unwrap();
        assert_eq!(before.message_count, 16);
        let total_before = before.estimated_message_bytes as u64;

        // 1. 未超 max_total_bytes 时不触发淘汰
        evict(
            &mut conn,
            &EvictionPolicy {
                max_total: 2, // 故意给很小，验证按字节策略优先于 max_total
                keep_per_conv: 1,
                max_total_bytes: Some(total_before + 100),
                target_total_bytes: Some(total_before / 2),
                min_keep_per_conv: Some(2),
                active_conv_ids: vec!["conv_0".to_string()],
            },
        )
        .unwrap();
        assert_eq!(stats(&conn).unwrap().message_count, 16);

        // 2. 超过 max_total_bytes 时，按滞回低水位 target_total_bytes 一次清理冷会话，跳过活跃会话 conv_0，并保留草稿与 teamId
        let per_conv_bytes = total_before / 4;
        evict(
            &mut conn,
            &EvictionPolicy {
                max_total: 2000,
                keep_per_conv: 150,
                max_total_bytes: Some(total_before - 1),
                target_total_bytes: Some(per_conv_bytes * 2 + 100),
                min_keep_per_conv: Some(2),
                active_conv_ids: vec!["conv_0".to_string()],
            },
        )
        .unwrap();
        let after_stage1 = stats(&conn).unwrap();
        assert!(after_stage1.estimated_message_bytes as u64 <= per_conv_bytes * 2 + 100);
        // conv_0 是活跃会话必须保留；conv_1 和 conv_2 作为最老冷会话被整会话清理；conv_3 保留
        assert_eq!(
            get_page(
                &conn,
                "conv_0",
                &MessagePageQuery {
                    latest: Some(true),
                    before_seq: None,
                    after_seq: None,
                    before_id: None,
                    limit: 10,
                }
            )
            .unwrap()
            .len(),
            4
        );
        assert!(get_page(
            &conn,
            "conv_1",
            &MessagePageQuery {
                latest: Some(true),
                before_seq: None,
                after_seq: None,
                before_id: None,
                limit: 10,
            }
        )
        .unwrap()
        .is_empty());
        assert_eq!(
            resolve_session_id_by_team_id(&conn, "team_1").unwrap().as_deref(),
            Some("conv_1")
        );
        assert_eq!(get_draft(&conn, "conv_0").unwrap().unwrap().plain_text, "keep-me");

        // 3. 第二级兜底：所有冷会话清理后剩余活跃会话仍超目标水位，从最旧端裁剪但保留至少 min_keep_per_conv 条，并更新 local_min_seq & has_more_older
        evict(
            &mut conn,
            &EvictionPolicy {
                max_total: 2000,
                keep_per_conv: 150,
                max_total_bytes: Some(per_conv_bytes),
                target_total_bytes: Some(per_conv_bytes / 2),
                min_keep_per_conv: Some(2),
                active_conv_ids: vec!["conv_0".to_string(), "conv_3".to_string()],
            },
        )
        .unwrap();
        let c0_rows = get_page(
            &conn,
            "conv_0",
            &MessagePageQuery {
                latest: Some(true),
                before_seq: None,
                after_seq: None,
                before_id: None,
                limit: 10,
            },
        )
        .unwrap();
        assert_eq!(c0_rows.len(), 2);
        assert_eq!(c0_rows[0].seq, 3);
        assert_eq!(c0_rows[1].seq, 4);
        let c0_meta = get_meta(&conn, "conv_0").unwrap().unwrap();
        assert_eq!(c0_meta.local_min_seq, 3);
        assert!(c0_meta.has_more_older);
    }

    #[test]
    fn media_2gb_total_quota_and_85_percent_hysteresis_eviction() {
        // 1. 校验共享多媒体与文件池总额严格等于 2 GB (2048 MB) 且 85% 滞回
        assert_eq!(media::QUOTA_TOTAL_MEDIA_BYTES, 2 * 1024 * 1024 * 1024);
        assert_eq!(
            media::default_quota_for_kind("file"),
            media::QUOTA_TOTAL_MEDIA_BYTES
        );
        assert_eq!(
            store::default_media_target_bytes(media::QUOTA_TOTAL_MEDIA_BYTES),
            (media::QUOTA_TOTAL_MEDIA_BYTES * 85) / 100
        );

        // 2. 校验多媒体共享池滞回淘汰：超出高水位后一次降至低水位，且优先淘汰 file/video/image 软保护 thumb/cover
        let dir = TempDir::new().unwrap();
        let keys = MockKeyProvider::default();
        let scope_key = "e".repeat(32);
        let db_path = db_file_path(dir.path(), &scope_key);
        let (mut conn, _) = open_or_recover(&db_path, &scope_key, &keys).unwrap();

        let quota = 100u64;
        let target = 80u64;
        // 写入一个很老的 thumb（应受到软保护）以及 4 个 video/file，总计 100 == quota
        let old_thumb = store::MediaEntry {
            hash: format!("{:064x}", 1),
            kind: "thumb".to_string(),
            mime_type: "image/jpeg".to_string(),
            size: 20,
            path: "/tmp/t1.jpg".to_string(),
            last_access: 10,
            ref_count: 1,
        };
        assert!(store::media_upsert_and_evict(&mut conn, &old_thumb, quota, Some(target))
            .unwrap()
            .is_empty());

        for i in 2..=5u64 {
            let is_file = i == 2;
            let entry = store::MediaEntry {
                hash: format!("{:064x}", i),
                kind: if is_file { "file" } else { "video" }.to_string(),
                mime_type: if is_file {
                    "application/pdf"
                } else {
                    "video/mp4"
                }
                .to_string(),
                size: 20,
                path: if is_file {
                    "/tmp/f2.pdf".to_string()
                } else {
                    format!("/tmp/v{i}.mp4")
                },
                last_access: (i * 100) as i64,
                ref_count: 1,
            };
            let evicted =
                store::media_upsert_and_evict(&mut conn, &entry, quota, Some(target)).unwrap();
            assert!(evicted.is_empty());
        }
        // 写入第 6 个 file（总计 120 > 100）应一次清理至 <= 80：优先淘汰最老的 file/video（f2、v3），保留更老但受软保护的 thumb（t1）
        let sixth = store::MediaEntry {
            hash: format!("{:064x}", 6),
            kind: "file".to_string(),
            mime_type: "application/pdf".to_string(),
            size: 20,
            path: "/tmp/f6.pdf".to_string(),
            last_access: 600,
            ref_count: 1,
        };
        let evicted =
            store::media_upsert_and_evict(&mut conn, &sixth, quota, Some(target)).unwrap();
        assert_eq!(
            evicted,
            vec!["/tmp/f2.pdf".to_string(), "/tmp/v3.mp4".to_string()]
        );
        let mstats = store::media_stats(&conn).unwrap();
        assert_eq!(mstats.thumb.count, 1);
        assert_eq!(mstats.file.count, 1);
        assert_eq!(mstats.file.bytes, 20);
        assert_eq!(mstats.video.count, 2);
        assert_eq!(mstats.total_bytes, 80);

        // 验证 get_capabilities 声明了 byte_eviction / fts5_search / offline_ocr 能力位
        let caps = store::get_capabilities(&conn).unwrap();
        assert!(caps.features.contains(&"byte_eviction".to_string()));
        assert!(caps.features.contains(&"fts5_search".to_string()));
        assert!(caps.features.contains(&"offline_ocr".to_string()));
    }

    #[test]
    fn schema_v6_to_v7_migration_backfills_fts5_and_supports_cjk_filters_and_ocr() {
        let dir = TempDir::new().unwrap();
        let keys = MockKeyProvider::default();
        let scope_key = "f".repeat(32);
        let db_path = db_file_path(dir.path(), &scope_key);
        let hex_key = "22".repeat(32);
        keys.set_raw(&scope_key, &hex_key);

        // 1. 构造 v6 数据库并写入一条历史存量消息
        {
            let mut v6_conn = Connection::open(&db_path).unwrap();
            schema::configure_and_migrate_with_steps(
                &mut v6_conn,
                &hex_key,
                &schema::MIGRATIONS[..6],
                6,
            )
            .unwrap();
            v6_conn
                .execute(
                    "INSERT INTO conv_meta (conv_id, kind, team_id, local_min_seq, local_max_seq, has_more_older, last_access)
                     VALUES ('team_1', 'team_chat', 't1', 1, 1, 0, 1000)",
                    [],
                )
                .unwrap();
            v6_conn
                .execute(
                    "INSERT INTO messages (conv_id, id, seq, version, sender_id, is_mine, message_role, message_type, state, create_time, body_json, cached_at)
                     VALUES ('team_1', 'm_legacy', 1, 1, 'u_alice', 0, 'user', 'text', 'completed', '2026-06-01T10:00:00Z',
                             '{\"content\":\"存量合同报价方案 Q3\",\"sender\":{\"id\":\"u_alice\",\"name\":\"张三\"}}', 1000)",
                    [],
                )
                .unwrap();
        }

        // 2. 平滑升级至 v7，首次搜索自动回建存量消息的 FTS5 索引
        let (mut conn, recovered) = open_or_recover(&db_path, &scope_key, &keys).unwrap();
        assert!(recovered.is_none());
        let ver: i32 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, 7);

        let legacy_hit = search::search_messages(
            &mut conn,
            &search::LocalMessageSearchQuery {
                keyword: Some("合同".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(legacy_hit.hits.len(), 1);
        assert_eq!(legacy_hit.hits[0].message_id, "m_legacy");
        assert_eq!(legacy_hit.hits[0].team_id.as_deref(), Some("t1"));
        assert!(legacy_hit.hits[0].match_sources.contains(&"content"));

        // 3. 写入图片、文件、链接与 AI 回复消息，验证多维筛选 + 按会话分组 + 游标分页
        let img_hash = "a".repeat(64);
        let m_img = StoredMessage {
            conv_id: "team_1".to_string(),
            id: "m_img".to_string(),
            seq: 2,
            version: 1,
            sender_id: "u_bob".to_string(),
            is_mine: true,
            message_role: "user".to_string(),
            message_type: "image".to_string(),
            state: "completed".to_string(),
            create_time: "2026-06-05T12:00:00Z".to_string(),
            body: serde_json::json!({
                "content": "",
                "sender": { "id": "u_bob", "name": "李四" },
                "attachments": [{
                    "name": "报销截图.png",
                    "mimeType": "image/png",
                    "blake3": img_hash,
                }],
            }),
            layout: None,
            cached_at: 2000,
            metadata: None,
            schema_version: None,
        };
        let m_link_file = StoredMessage {
            conv_id: "ai_1".to_string(),
            id: "m_ai".to_string(),
            seq: 1,
            version: 1,
            sender_id: "assistant".to_string(),
            is_mine: false,
            message_role: "assistant".to_string(),
            message_type: "text".to_string(),
            state: "completed".to_string(),
            create_time: "2026-06-10T08:30:00Z".to_string(),
            body: serde_json::json!({
                "content": "请查看部署文档 https://docs.snack.dev/release-notes",
                "attachments": [{
                    "name": "architecture-v2.pdf",
                    "mimeType": "application/pdf",
                }],
            }),
            layout: None,
            cached_at: 3000,
            metadata: None,
            schema_version: None,
        };

        set_meta(
            &mut conn,
            "ai_1",
            ConvMetaPatch {
                kind: Some("single".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        upsert_messages(&mut conn, "team_1", vec![m_img]).unwrap();
        upsert_messages(&mut conn, "ai_1", vec![m_link_file]).unwrap();

        // 附件文件名 + ASCII 前缀匹配
        let pdf_res = search::search_messages(
            &mut conn,
            &search::LocalMessageSearchQuery {
                keyword: Some("arch".to_string()),
                categories: Some(vec!["file".to_string()]),
                sender_role: Some("assistant".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(pdf_res.hits.len(), 1);
        assert_eq!(pdf_res.hits[0].message_id, "m_ai");
        assert!(pdf_res.hits[0].match_sources.contains(&"attachment"));

        // 4. 图片 OCR 按 BLAKE3 写入并增量回填 FTS5 ocr_tokens，验证 thumb -> image 升级且不降级
        assert!(search::ocr_should_run(&mut conn, &img_hash, "thumb").unwrap());
        let updated_thumb = search::save_ocr_result_and_backfill(
            &mut conn,
            &img_hash,
            "done",
            "增值税电子发票 金额 1280 元",
            "apple_vision",
            "thumb",
            None,
        )
        .unwrap();
        assert_eq!(updated_thumb, 1);

        // thumb 完成后，原图 image 允许升级重跑
        assert!(search::ocr_should_run(&mut conn, &img_hash, "image").unwrap());
        let updated_orig = search::save_ocr_result_and_backfill(
            &mut conn,
            &img_hash,
            "done",
            "增值税专用发票 报销单号 INV2026",
            "apple_vision",
            "image",
            None,
        )
        .unwrap();
        assert_eq!(updated_orig, 1);
        // 原图完成后不再重跑，且 thumb 结果不能覆盖原图
        assert!(!search::ocr_should_run(&mut conn, &img_hash, "image").unwrap());
        assert!(!search::ocr_should_run(&mut conn, &img_hash, "thumb").unwrap());
        assert_eq!(
            search::save_ocr_result_and_backfill(
                &mut conn,
                &img_hash,
                "done",
                "旧缩略图文本",
                "apple_vision",
                "thumb",
                None,
            )
            .unwrap(),
            0
        );

        // 搜索图内文字：includeOcr = true 命中，includeOcr = false 不命中
        let ocr_hit = search::search_messages(
            &mut conn,
            &search::LocalMessageSearchQuery {
                keyword: Some("发票 INV2026".to_string()),
                include_ocr: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(ocr_hit.hits.len(), 1);
        assert_eq!(ocr_hit.hits[0].message_id, "m_img");
        assert!(ocr_hit.hits[0].match_sources.contains(&"ocr"));
        assert_eq!(
            ocr_hit.hits[0].matched_ocr_attachment_hash.as_deref(),
            Some(img_hash.as_str())
        );

        let no_ocr_hit = search::search_messages(
            &mut conn,
            &search::LocalMessageSearchQuery {
                keyword: Some("发票".to_string()),
                include_ocr: Some(false),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(no_ocr_hit.hits.is_empty());

        // 5. 状态查询验证
        let status = search::get_search_index_status(&conn, true).unwrap();
        assert_eq!(status.indexed_count, 3);
        assert_eq!(status.total_count, 3);
        assert_eq!(status.ocr_done_count, 1);
        assert_eq!(status.engine, "sqlite_fts5");

        // 6. 撤回消息立即从 FTS5 + meta + message_media_ref 清除，严禁再被搜到
        apply_ops(
            &mut conn,
            vec![MessageOp::Recall {
                conv_id: "team_1".to_string(),
                message_id: "m_img".to_string(),
                version: 2,
                recalled_at: None,
            }],
        )
        .unwrap();
        let after_recall = search::search_messages(
            &mut conn,
            &search::LocalMessageSearchQuery {
                keyword: Some("发票".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(after_recall.hits.is_empty());

        // 撤回并释放媒体后，孤儿 media_ocr 一并清理
        let released = store::media_release_pending(&mut conn).unwrap();
        let _ = released;
        let remaining_ocr: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM media_ocr WHERE hash = ?1",
                [&img_hash],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining_ocr, 0);

        // 7. clear 后索引完全清空
        store::clear(
            &mut conn,
            &ClearScope {
                all: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        let after_clear = search::search_messages(
            &mut conn,
            &search::LocalMessageSearchQuery::default(),
        )
        .unwrap();
        assert!(after_clear.hits.is_empty());
        assert_eq!(after_clear.total, 0);
    }

    #[test]
    fn search_excludes_image_and_video_filenames_and_rebuilds_stale_v7_fts() {
        let dir = TempDir::new().unwrap();
        let keys = MockKeyProvider::default();
        let scope_key = "e".repeat(32);
        let db_path = db_file_path(dir.path(), &scope_key);
        let hex_key = "33".repeat(32);
        keys.set_raw(&scope_key, &hex_key);
        let (mut conn, recovered) = open_or_recover(&db_path, &scope_key, &keys).unwrap();
        assert!(recovered.is_none());

        set_meta(
            &mut conn,
            "team_media",
            ConvMetaPatch {
                kind: Some("team_chat".to_string()),
                team_id: Some(Some("t_media".to_string())),
                ..Default::default()
            },
        )
        .unwrap();

        upsert_messages(
            &mut conn,
            "team_media",
            vec![
                StoredMessage {
                    conv_id: "team_media".to_string(),
                    id: "m_img_only".to_string(),
                    seq: 1,
                    version: 1,
                    sender_id: "u1".to_string(),
                    is_mine: false,
                    message_role: "user".to_string(),
                    message_type: "image".to_string(),
                    state: "completed".to_string(),
                    create_time: "2026-12-20T08:00:00Z".to_string(),
                    body: serde_json::json!({
                        "content": "",
                        "sender": { "id": "u1", "name": "张三" },
                        "attachments": [
                            { "id": "11", "name": "IMG_DESKTOP_SECRET.png", "mimeType": "image/png" }
                        ]
                    }),
                    layout: None,
                    metadata: None,
                    cached_at: 1000,
                    schema_version: None,
                },
                StoredMessage {
                    conv_id: "team_media".to_string(),
                    id: "m_vid_only".to_string(),
                    seq: 2,
                    version: 1,
                    sender_id: "u1".to_string(),
                    is_mine: false,
                    message_role: "user".to_string(),
                    message_type: "video".to_string(),
                    state: "completed".to_string(),
                    create_time: "2026-12-20T09:00:00Z".to_string(),
                    body: serde_json::json!({
                        "content": "",
                        "sender": { "id": "u1", "name": "张三" },
                        "attachments": [
                            {
                                "id": "12",
                                "name": "VID_DESKTOP_SECRET.mp4",
                                "mimeType": "video/mp4",
                                "video": { "version": 1, "width": 1280, "height": 720, "durationMs": 4000 }
                            }
                        ]
                    }),
                    layout: None,
                    metadata: None,
                    cached_at: 2000,
                    schema_version: None,
                },
                StoredMessage {
                    conv_id: "team_media".to_string(),
                    id: "m_file_only".to_string(),
                    seq: 3,
                    version: 1,
                    sender_id: "u1".to_string(),
                    is_mine: false,
                    message_role: "user".to_string(),
                    message_type: "file".to_string(),
                    state: "completed".to_string(),
                    create_time: "2026-12-20T10:00:00Z".to_string(),
                    body: serde_json::json!({
                        "content": "",
                        "sender": { "id": "u1", "name": "张三" },
                        "attachments": [
                            { "id": "13", "name": "项目计划.pdf", "mimeType": "application/pdf" }
                        ]
                    }),
                    layout: None,
                    metadata: None,
                    cached_at: 3000,
                    schema_version: None,
                },
            ],
        )
        .unwrap();

        // 模拟旧 v7 索引残留图片/视频文件名到 FTS5
        conn.execute(
            "UPDATE message_search_fts SET attachment_tokens = 'img_desktop_secret png'
             WHERE rowid = (SELECT doc_id FROM message_search_meta WHERE conv_id = 'team_media' AND message_id = 'm_img_only')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO kv_meta (key, value, updated_at) VALUES ('search.fts_index_version', '7', 1)",
            [],
        )
        .unwrap();

        let by_img_name = search::search_messages(
            &mut conn,
            &search::LocalMessageSearchQuery {
                keyword: Some("IMG_DESKTOP_SECRET".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(by_img_name.hits.is_empty());

        let by_vid_name = search::search_messages(
            &mut conn,
            &search::LocalMessageSearchQuery {
                keyword: Some("VID_DESKTOP_SECRET".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(by_vid_name.hits.is_empty());

        let img_cat = search::search_messages(
            &mut conn,
            &search::LocalMessageSearchQuery {
                categories: Some(vec!["image".to_string()]),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(img_cat.hits.len(), 1);
        assert_eq!(img_cat.hits[0].message_id, "m_img_only");
        assert_eq!(img_cat.hits[0].snippet, "");

        let vid_cat = search::search_messages(
            &mut conn,
            &search::LocalMessageSearchQuery {
                categories: Some(vec!["video".to_string()]),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(vid_cat.hits.len(), 1);
        assert_eq!(vid_cat.hits[0].message_id, "m_vid_only");
        assert_eq!(vid_cat.hits[0].snippet, "");

        let by_file_name = search::search_messages(
            &mut conn,
            &search::LocalMessageSearchQuery {
                keyword: Some("项目计划".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(by_file_name.hits.len(), 1);
        assert_eq!(by_file_name.hits[0].message_id, "m_file_only");
        assert!(by_file_name.hits[0].snippet.contains("项目计划.pdf"));
    }

    #[test]
    fn ocr_enqueue_filter_skips_svg_gif_non_image_and_oversized() {
        assert!(ocr::should_enqueue_for_ocr("image", "image/png", 1024));
        assert!(ocr::should_enqueue_for_ocr("thumb", "image/jpeg", 2048));
        assert!(!ocr::should_enqueue_for_ocr("video", "video/mp4", 1024));
        assert!(!ocr::should_enqueue_for_ocr("file", "application/pdf", 1024));
        assert!(!ocr::should_enqueue_for_ocr("image", "image/svg+xml", 1024));
        assert!(!ocr::should_enqueue_for_ocr("image", "image/gif", 1024));
        assert!(!ocr::should_enqueue_for_ocr("image", "image/png", 0));
        assert!(!ocr::should_enqueue_for_ocr(
            "image",
            "image/png",
            25 * 1024 * 1024
        ));
    }

    #[test]
    fn reactions_merge_apply_op_clear_and_recall_scrub() {
        let dir = TempDir::new().unwrap();
        let keys = MockKeyProvider::default();
        let scope_key = "r".repeat(32);
        let db_path = db_file_path(dir.path(), &scope_key);
        let (mut conn, _) = open_or_recover(&db_path, &scope_key, &keys).unwrap();

        let caps = store::get_capabilities(&conn).unwrap();
        assert!(caps.features.contains(&"reaction_ops".to_string()));

        let base = StoredMessage {
            conv_id: "conv_react".to_string(),
            id: "m1".to_string(),
            seq: 1,
            version: 1,
            sender_id: "u1".to_string(),
            is_mine: false,
            message_role: "user".to_string(),
            message_type: "text".to_string(),
            state: "completed".to_string(),
            create_time: "2026-12-25T10:00:00.000Z".to_string(),
            body: serde_json::json!({ "id": "m1", "seq": 1, "content": "hi" }),
            layout: None,
            cached_at: 1000,
            metadata: None,
            schema_version: None,
        };
        store::upsert_messages(&mut conn, "conv_react", vec![base.clone()]).unwrap();

        // 1. 同版本 upsert 合并 reactions
        let mut with_reactions = base.clone();
        with_reactions.body = serde_json::json!({
            "id": "m1",
            "seq": 1,
            "content": "hi",
            "reactions": [{ "emojiCode": "thumbs_up", "count": 1, "reactedByMe": true, "users": [{ "userId": "u1", "name": "A" }] }]
        });
        store::upsert_messages(&mut conn, "conv_react", vec![with_reactions]).unwrap();
        let rows = store::get_page(
            &conn,
            "conv_react",
            &MessagePageQuery {
                latest: Some(true),
                before_seq: None,
                after_seq: None,
                before_id: None,
                limit: 10,
            },
        )
        .unwrap();
        assert_eq!(rows[0].body["reactions"].as_array().unwrap().len(), 1);

        // 2. MessageOp::ReactionUpdated 支持原地清空为空数组 []
        apply_ops(
            &mut conn,
            vec![MessageOp::ReactionUpdated {
                conv_id: "conv_react".to_string(),
                message_id: "m1".to_string(),
                seq: Some(1),
                reactions: vec![],
            }],
        )
        .unwrap();
        let cleared = store::get_page(
            &conn,
            "conv_react",
            &MessagePageQuery {
                latest: Some(true),
                before_seq: None,
                after_seq: None,
                before_id: None,
                limit: 10,
            },
        )
        .unwrap();
        assert_eq!(cleared[0].body["reactions"].as_array().unwrap().len(), 0);

        // 3. 撤回消息时物理清除 reactions
        apply_ops(
            &mut conn,
            vec![
                MessageOp::ReactionUpdated {
                    conv_id: "conv_react".to_string(),
                    message_id: "m1".to_string(),
                    seq: Some(1),
                    reactions: vec![serde_json::json!({ "emojiCode": "ok_hand", "count": 1, "reactedByMe": false, "users": [] })],
                },
                MessageOp::Recall {
                    conv_id: "conv_react".to_string(),
                    message_id: "m1".to_string(),
                    version: 2,
                    recalled_at: None,
                },
            ],
        )
        .unwrap();
        let recalled = store::get_page(
            &conn,
            "conv_react",
            &MessagePageQuery {
                latest: Some(true),
                before_seq: None,
                after_seq: None,
                before_id: None,
                limit: 10,
            },
        )
        .unwrap();
        assert_eq!(recalled[0].state, "recalled");
        assert!(recalled[0].body.get("reactions").is_none());
    }
}
