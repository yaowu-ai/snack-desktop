use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, ErrorCode, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use super::key::{generate_hex_key, validate_hex_key, KeyError, KeyProvider};
use super::ocr::is_platform_ocr_supported;
use super::schema::{
    configure_and_migrate, configure_and_migrate_with_steps, MigrationStep, SchemaInitError,
    MESSAGE_TABLE_COLUMNS, SCHEMA_VERSION,
};
use super::search::{
    self, LocalMessageSearchQuery,
};

pub(crate) const MAX_BATCH_SIZE: usize = 100;
pub(crate) const MESSAGE_SELECT_COLUMNS: &str = "conv_id, id, seq, version, sender_id, is_mine, message_role, message_type, state, create_time, body_json, layout_json, cached_at";
const RECALLED_MESSAGE_TEXT: &str = "消息已撤回";
const RECALLED_QUOTE_TEXT: &str = "[引用消息已撤回]";
const DERIVED_BODY_KEYS: &[&str] = &[
    "readReceipt",
    "viewerReadAt",
    "sender",
    "senderUser",
    "feedback",
    "eventSummary",
    "canStopAgentRun",
    "isBlockedByViewer",
    "reactions",
];

#[derive(Debug, Clone)]
pub(crate) struct StoreError {
    pub(crate) code: &'static str,
    pub(crate) message: String,
}

impl StoreError {
    pub(crate) fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub(crate) fn from_sqlite(err: rusqlite::Error) -> Self {
        if let Some(code) = err.sqlite_error_code() {
            match code {
                ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked => {
                    return Self::new("DB_BUSY", err.to_string());
                }
                ErrorCode::DiskFull => {
                    return Self::new("DB_DISK_FULL", err.to_string());
                }
                _ => {}
            }
        }
        Self::new("DB_ERROR", err.to_string())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StoredMessage {
    pub(crate) conv_id: String,
    pub(crate) id: String,
    pub(crate) seq: i64,
    #[serde(default)]
    pub(crate) version: i64,
    #[serde(default)]
    pub(crate) sender_id: String,
    #[serde(default)]
    pub(crate) is_mine: bool,
    #[serde(default = "default_message_role")]
    pub(crate) message_role: String,
    #[serde(default = "default_message_type")]
    pub(crate) message_type: String,
    #[serde(default = "default_message_state")]
    pub(crate) state: String,
    #[serde(default)]
    pub(crate) create_time: String,
    pub(crate) body: serde_json::Value,
    #[serde(default)]
    pub(crate) layout: Option<serde_json::Value>,
    #[serde(default = "now_ms")]
    pub(crate) cached_at: i64,
    /// 预留顶层独立 metadata 槽位（供后续 Schema v4 升独立列时零破坏性过渡）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) metadata: Option<serde_json::Value>,
    /// 预留单条消息载荷结构版本号。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) schema_version: Option<i32>,
}

fn default_message_role() -> String {
    "user".to_string()
}

fn default_message_type() -> String {
    "text".to_string()
}

fn default_message_state() -> String {
    "completed".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SeqGap {
    pub(crate) from_seq: i64,
    pub(crate) to_seq: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConvMeta {
    pub(crate) conv_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) team_id: Option<String>,
    pub(crate) local_min_seq: i64,
    pub(crate) local_max_seq: i64,
    pub(crate) has_more_older: bool,
    pub(crate) last_access: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) last_read_seq: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) legacy_min_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) local_op_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) gaps: Option<Vec<SeqGap>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConvMetaPatch {
    pub(crate) kind: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub(crate) team_id: Option<Option<String>>,
    pub(crate) local_min_seq: Option<i64>,
    pub(crate) local_max_seq: Option<i64>,
    pub(crate) has_more_older: Option<bool>,
    pub(crate) last_access: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub(crate) last_read_seq: Option<Option<i64>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub(crate) legacy_min_id: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub(crate) local_op_id: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub(crate) gaps: Option<Option<Vec<SeqGap>>>,
}

fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Deserialize::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TeamSessionEntry {
    pub(crate) team_id: String,
    pub(crate) session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StoredDraft {
    pub(crate) conv_id: String,
    #[serde(default)]
    pub(crate) editor_json: Option<serde_json::Value>,
    #[serde(default)]
    pub(crate) plain_text: String,
    #[serde(default)]
    pub(crate) input_v2: Option<serde_json::Value>,
    #[serde(default)]
    pub(crate) quote: Option<serde_json::Value>,
    #[serde(default)]
    pub(crate) attachments: Option<Vec<serde_json::Value>>,
    #[serde(default)]
    pub(crate) skill_tags: Option<Vec<String>>,
    pub(crate) updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DraftSummary {
    pub(crate) conv_id: String,
    pub(crate) plain_text: String,
    pub(crate) has_attachments: bool,
    pub(crate) has_quote: bool,
    pub(crate) updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RecallEditable {
    pub(crate) conv_id: String,
    pub(crate) message_id: String,
    #[serde(default)]
    pub(crate) editor_json: Option<serde_json::Value>,
    #[serde(default)]
    pub(crate) plain_text: String,
    #[serde(default)]
    pub(crate) input_v2: Option<serde_json::Value>,
    #[serde(default)]
    pub(crate) quote: Option<serde_json::Value>,
    pub(crate) recalled_at: i64,
    pub(crate) expires_at: i64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum MessageOp {
    #[serde(rename_all = "camelCase")]
    Recall {
        conv_id: String,
        message_id: String,
        version: i64,
        recalled_at: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Delete {
        conv_id: String,
        message_ids: Vec<String>,
        #[allow(dead_code)]
        version: Option<i64>,
    },
    #[serde(rename_all = "camelCase")]
    TruncateAfter {
        conv_id: String,
        from_seq: Option<i64>,
        from_message_id: Option<String>,
        #[serde(default = "default_true")]
        inclusive: bool,
    },
    #[serde(rename_all = "camelCase")]
    ReactionUpdated {
        conv_id: String,
        message_id: String,
        #[allow(dead_code)]
        seq: Option<i64>,
        reactions: Vec<serde_json::Value>,
    },
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MessagePageQuery {
    #[allow(dead_code)]
    pub(crate) latest: Option<bool>,
    pub(crate) before_seq: Option<i64>,
    pub(crate) after_seq: Option<i64>,
    pub(crate) before_id: Option<String>,
    pub(crate) limit: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EvictionPolicy {
    #[serde(default)]
    pub(crate) max_total: usize,
    #[serde(default)]
    pub(crate) keep_per_conv: usize,
    #[serde(default)]
    pub(crate) max_total_bytes: Option<u64>,
    #[serde(default)]
    pub(crate) target_total_bytes: Option<u64>,
    #[serde(default)]
    pub(crate) min_keep_per_conv: Option<usize>,
    #[serde(default)]
    pub(crate) active_conv_ids: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ClearScope {
    pub(crate) all: Option<bool>,
    pub(crate) drop_db: Option<bool>,
    pub(crate) conv_id: Option<String>,
    pub(crate) kind: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StorageStats {
    pub(crate) message_count: usize,
    pub(crate) conv_count: usize,
    pub(crate) draft_count: usize,
    pub(crate) estimated_message_bytes: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CachedConversationSummary {
    pub(crate) conv_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) team_id: Option<String>,
    pub(crate) message_count: usize,
    pub(crate) estimated_bytes: usize,
    pub(crate) last_access: i64,
    pub(crate) has_draft: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PurgeExpiredResult {
    pub(crate) cleared_conv_count: usize,
    pub(crate) cleared_message_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MediaEntry {
    pub(crate) hash: String,
    pub(crate) kind: String,
    pub(crate) mime_type: String,
    pub(crate) size: u64,
    pub(crate) path: String,
    pub(crate) last_access: i64,
    pub(crate) ref_count: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MediaKindStats {
    pub(crate) count: usize,
    pub(crate) bytes: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MediaStats {
    pub(crate) total_count: usize,
    pub(crate) total_bytes: u64,
    pub(crate) thumb: MediaKindStats,
    pub(crate) image: MediaKindStats,
    pub(crate) cover: MediaKindStats,
    pub(crate) video: MediaKindStats,
    #[serde(default)]
    pub(crate) file: MediaKindStats,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MediaClearDbResult {
    pub(crate) deleted_paths: Vec<String>,
    pub(crate) deleted_count: usize,
    pub(crate) freed_bytes: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MediaReleaseResult {
    pub(crate) deleted_count: usize,
    pub(crate) freed_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StorageCapabilities {
    pub(crate) engine: &'static str,
    pub(crate) schema_version: i32,
    pub(crate) contract_revision: u32,
    pub(crate) message_columns: Vec<String>,
    pub(crate) features: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MessageScanCursor {
    #[serde(default)]
    pub(crate) after_conv_id: Option<String>,
    #[serde(default)]
    pub(crate) after_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MessageScanResult {
    pub(crate) items: Vec<StoredMessage>,
    pub(crate) next_cursor: Option<MessageScanCursor>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MessageRewriteItem {
    pub(crate) conv_id: String,
    pub(crate) id: String,
    pub(crate) expected_version: i64,
    pub(crate) next: StoredMessage,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MessageRewriteResult {
    pub(crate) updated_count: usize,
    pub(crate) skipped_count: usize,
}

pub(crate) enum StoreCommand {
    GetPage {
        conv_id: String,
        query: MessagePageQuery,
    },
    UpsertMessages {
        conv_id: String,
        messages: Vec<StoredMessage>,
    },
    ApplyOps {
        ops: Vec<MessageOp>,
    },
    GetMeta {
        conv_id: String,
    },
    SetMeta {
        conv_id: String,
        patch: ConvMetaPatch,
    },
    ResolveSessionIdByTeamId {
        team_id: String,
    },
    UpsertTeamSessionMap {
        entries: Vec<TeamSessionEntry>,
    },
    GetDraft {
        conv_id: String,
    },
    SaveDraft {
        conv_id: String,
        draft: StoredDraft,
    },
    DeleteDraft {
        conv_id: String,
    },
    ListDraftSummaries,
    GetRecallEditable {
        conv_id: String,
    },
    SaveRecallEditable {
        item: RecallEditable,
    },
    DeleteRecallEditable {
        conv_id: String,
    },
    Evict {
        policy: EvictionPolicy,
    },
    Clear {
        scope: ClearScope,
    },
    Stats,
    ListConversations,
    PurgeExpired {
        older_than_ms: i64,
        active_conv_ids: Vec<String>,
    },
    MediaGet {
        hash: String,
        kind: String,
    },
    MediaTouch {
        hash: String,
        kind: String,
        accessed_at: i64,
    },
    MediaUpsert {
        entry: MediaEntry,
        quota_bytes: u64,
        target_bytes: Option<u64>,
    },
    MediaStats,
    MediaClear {
        kinds: Option<Vec<String>>,
        older_than_ms: Option<i64>,
        all: bool,
    },
    MediaReleasePending,
    GetCapabilities,
    GetKvMeta {
        keys: Option<Vec<String>>,
    },
    SetKvMeta {
        entries: HashMap<String, Option<String>>,
    },
    ScanMessages {
        cursor: Option<MessageScanCursor>,
        limit: usize,
    },
    RewriteMessages {
        items: Vec<MessageRewriteItem>,
    },
    ListDrafts,
    SearchMessages {
        query: LocalMessageSearchQuery,
    },
    GetSearchIndexStatus,
    OcrShouldRun {
        hash: String,
        source_kind: String,
    },
    OcrSaveResult {
        hash: String,
        status: String,
        ocr_text: String,
        engine: String,
        source_kind: String,
        error_code: Option<String>,
    },
}

struct WorkerEnvelope {
    command: StoreCommand,
    reply: oneshot::Sender<Result<serde_json::Value, StoreError>>,
}

pub(crate) struct ScopeWorkerHandle {
    tx: mpsc::Sender<WorkerEnvelope>,
}

impl ScopeWorkerHandle {
    pub(crate) fn spawn(
        db_dir: PathBuf,
        scope_key: String,
        key_provider: Arc<dyn KeyProvider>,
        on_recovery: Arc<dyn Fn(&str, &str) + Send + Sync>,
    ) -> Result<Self, StoreError> {
        let (tx, rx) = mpsc::channel::<WorkerEnvelope>();
        let thread_name = format!("msgdb-{}", &scope_key[..scope_key.len().min(8)]);
        std::thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                run_scope_worker(db_dir, scope_key, key_provider, on_recovery, rx);
            })
            .map_err(|err| StoreError::new("WORKER_SPAWN_FAILED", err.to_string()))?;
        Ok(Self { tx })
    }

    pub(crate) async fn execute(
        &self,
        command: StoreCommand,
    ) -> Result<serde_json::Value, StoreError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(WorkerEnvelope {
                command,
                reply: reply_tx,
            })
            .map_err(|_| StoreError::new("WORKER_CLOSED", "msgdb worker thread closed"))?;
        reply_rx
            .await
            .map_err(|_| StoreError::new("WORKER_DROPPED", "msgdb worker dropped response"))?
    }
}

fn run_scope_worker(
    db_dir: PathBuf,
    scope_key: String,
    key_provider: Arc<dyn KeyProvider>,
    on_recovery: Arc<dyn Fn(&str, &str) + Send + Sync>,
    rx: mpsc::Receiver<WorkerEnvelope>,
) {
    let db_path = db_file_path(&db_dir, &scope_key);
    let mut conn: Option<Connection> = None;

    while let Ok(envelope) = rx.recv() {
        let is_drop = matches!(
            envelope.command,
            StoreCommand::Clear {
                scope: ClearScope {
                    drop_db: Some(true),
                    ..
                }
            }
        );

        if is_drop {
            drop(conn.take());
            let result = drop_database_and_key(&db_path, &scope_key, key_provider.as_ref())
                .map(|()| serde_json::json!({ "ok": true }));
            let _ = envelope.reply.send(result);
            break;
        }

        if conn.is_none() {
            match open_or_recover(&db_path, &scope_key, key_provider.as_ref()) {
                Ok((opened, recovery_reason)) => {
                    if let Some(reason) = recovery_reason {
                        on_recovery(&scope_key, &reason);
                    }
                    conn = Some(opened);
                }
                Err(err) => {
                    let _ = envelope.reply.send(Err(err));
                    continue;
                }
            }
        }

        let response = execute_on_connection(conn.as_mut().unwrap(), envelope.command);
        let _ = envelope.reply.send(response);
    }
}

pub(crate) fn db_file_path(db_dir: &Path, scope_key: &str) -> PathBuf {
    db_dir.join(format!("{scope_key}.db"))
}

pub(crate) fn remove_db_files(db_path: &Path) -> Result<(), std::io::Error> {
    let base = db_path.to_string_lossy().into_owned();
    for candidate in [
        db_path.to_path_buf(),
        PathBuf::from(format!("{base}-wal")),
        PathBuf::from(format!("{base}-shm")),
    ] {
        if candidate.exists() {
            fs::remove_file(&candidate)?;
        }
    }
    Ok(())
}

pub(crate) fn drop_database_and_key(
    db_path: &Path,
    scope_key: &str,
    key_provider: &dyn KeyProvider,
) -> Result<(), StoreError> {
    remove_db_files(db_path).map_err(|err| StoreError::new("DB_DROP_FAILED", err.to_string()))?;
    match key_provider.delete_key(scope_key) {
        Ok(()) | Err(KeyError::NotFound) => Ok(()),
        Err(err) => Err(StoreError::new("KEY_DELETE_FAILED", err.to_string())),
    }
}

/// 打开或按防误删准则安全重建加密数据库。
/// 返回 `(Connection, Option<恢复原因>)`。
pub(crate) fn open_or_recover(
    db_path: &Path,
    scope_key: &str,
    key_provider: &dyn KeyProvider,
) -> Result<(Connection, Option<String>), StoreError> {
    open_or_recover_with_steps(
        db_path,
        scope_key,
        key_provider,
        super::schema::MIGRATIONS,
        SCHEMA_VERSION,
    )
}

pub(crate) fn open_or_recover_with_steps(
    db_path: &Path,
    scope_key: &str,
    key_provider: &dyn KeyProvider,
    steps: &[MigrationStep],
    target_version: i32,
) -> Result<(Connection, Option<String>), StoreError> {
    if let Some(parent) = db_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| StoreError::new("DB_DIR_ERROR", err.to_string()))?;
    }

    let db_exists = db_path.exists();
    match key_provider.get_key(scope_key) {
        Ok(existing_key) => {
            if !validate_hex_key(&existing_key) {
                return recreate_database(
                    db_path,
                    scope_key,
                    key_provider,
                    "invalid stored key format",
                    Vec::new(),
                    steps,
                    target_version,
                );
            }
            match open_with_key_and_steps(db_path, &existing_key, steps, target_version) {
                Ok(conn) => Ok((conn, None)),
                Err(SchemaInitError::CorruptOrIncompatible(reason)) => recreate_database(
                    db_path,
                    scope_key,
                    key_provider,
                    &reason,
                    Vec::new(),
                    steps,
                    target_version,
                ),
                Err(err @ SchemaInitError::SchemaDowngrade(_))
                | Err(err @ SchemaInitError::MigrationFailed { .. }) => {
                    // 红线保护：降级或单步迁移失败触发重建前，尽力只读抢救 drafts 表并回灌新库。
                    let salvaged = salvage_drafts(db_path, &existing_key);
                    let reason = err.recovery_reason();
                    recreate_database(
                        db_path,
                        scope_key,
                        key_provider,
                        &reason,
                        salvaged,
                        steps,
                        target_version,
                    )
                }
                Err(SchemaInitError::Transient(reason)) => {
                    // 红线：遇到 BUSY / LOCKED / DISK_FULL / 临时 I/O 错误时绝不删库或轮换密钥。
                    Err(StoreError::new("DB_BUSY", reason))
                }
            }
        }
        Err(KeyError::NotFound) => {
            if db_exists {
                recreate_database(
                    db_path,
                    scope_key,
                    key_provider,
                    "db file exists but keyring entry not found",
                    Vec::new(),
                    steps,
                    target_version,
                )
            } else {
                let new_key = generate_hex_key();
                key_provider
                    .set_key(scope_key, &new_key)
                    .map_err(|err| StoreError::new("KEY_WRITE_FAILED", err.to_string()))?;
                let conn = open_with_key_and_steps(db_path, &new_key, steps, target_version)
                    .map_err(|err| match err {
                        SchemaInitError::Transient(msg) => StoreError::new("DB_BUSY", msg),
                        other => StoreError::new("DB_INIT_FAILED", other.recovery_reason()),
                    })?;
                Ok((conn, None))
            }
        }
        Err(KeyError::AccessDenied(reason)) => {
            // 红线：系统锁屏或权限拒绝绝不删库。
            Err(StoreError::new("KEY_UNAVAILABLE", reason))
        }
        Err(KeyError::Other(reason)) => Err(StoreError::new("KEY_UNAVAILABLE", reason)),
    }
}

fn open_with_key_and_steps(
    db_path: &Path,
    hex_key: &str,
    steps: &[MigrationStep],
    target_version: i32,
) -> Result<Connection, SchemaInitError> {
    let mut conn = Connection::open(db_path).map_err(super::schema::classify_sqlite_error)?;
    if std::ptr::eq(steps.as_ptr(), super::schema::MIGRATIONS.as_ptr())
        && target_version == SCHEMA_VERSION
    {
        configure_and_migrate(&mut conn, hex_key)?;
    } else {
        configure_and_migrate_with_steps(&mut conn, hex_key, steps, target_version)?;
    }
    Ok(conn)
}

/// 在因迁移失败或降级被迫删库重建前，尝试以只读方式抢救 drafts 表全部草稿。
fn salvage_drafts(db_path: &Path, hex_key: &str) -> Vec<StoredDraft> {
    if !validate_hex_key(hex_key) {
        return Vec::new();
    }
    let Ok(conn) = Connection::open(db_path) else {
        return Vec::new();
    };
    if conn
        .execute_batch(&format!(
            "PRAGMA key = \"x'{hex_key}'\";\nPRAGMA busy_timeout = 1000;"
        ))
        .is_err()
    {
        return Vec::new();
    }
    list_drafts(&conn).unwrap_or_default()
}

fn recreate_database(
    db_path: &Path,
    scope_key: &str,
    key_provider: &dyn KeyProvider,
    reason: &str,
    salvaged_drafts: Vec<StoredDraft>,
    steps: &[MigrationStep],
    target_version: i32,
) -> Result<(Connection, Option<String>), StoreError> {
    remove_db_files(db_path)
        .map_err(|err| StoreError::new("DB_RECOVERY_FAILED", err.to_string()))?;
    let new_key = generate_hex_key();
    key_provider
        .set_key(scope_key, &new_key)
        .map_err(|err| StoreError::new("KEY_WRITE_FAILED", err.to_string()))?;
    let mut conn = open_with_key_and_steps(db_path, &new_key, steps, target_version).map_err(
        |err| match err {
            SchemaInitError::Transient(msg) => StoreError::new("DB_BUSY", msg),
            other => StoreError::new("DB_RECOVERY_FAILED", other.recovery_reason()),
        },
    )?;
    if !salvaged_drafts.is_empty() {
        for draft in salvaged_drafts {
            let conv_id = draft.conv_id.clone();
            let _ = save_draft(&conn, &conv_id, draft);
        }
    }
    // 记录恢复原因到 kv_meta（若表已存在）便于后续排障诊断
    let _ = set_kv_meta(
        &mut conn,
        HashMap::from([(
            "storage.last_recovery_reason".to_string(),
            Some(reason.to_string()),
        )]),
    );
    Ok((conn, Some(reason.to_string())))
}

pub(crate) fn execute_on_connection(
    conn: &mut Connection,
    command: StoreCommand,
) -> Result<serde_json::Value, StoreError> {
    match command {
        StoreCommand::GetPage { conv_id, query } => {
            let rows = get_page(conn, &conv_id, &query)?;
            serialize_json(rows)
        }
        StoreCommand::UpsertMessages { conv_id, messages } => {
            upsert_messages(conn, &conv_id, messages)?;
            Ok(serde_json::json!({ "ok": true }))
        }
        StoreCommand::ApplyOps { ops } => {
            apply_ops(conn, ops)?;
            Ok(serde_json::json!({ "ok": true }))
        }
        StoreCommand::GetMeta { conv_id } => {
            let meta = get_meta(conn, &conv_id)?;
            serialize_json(meta)
        }
        StoreCommand::SetMeta { conv_id, patch } => {
            set_meta(conn, &conv_id, patch)?;
            Ok(serde_json::json!({ "ok": true }))
        }
        StoreCommand::ResolveSessionIdByTeamId { team_id } => {
            let session_id = resolve_session_id_by_team_id(conn, &team_id)?;
            serialize_json(session_id)
        }
        StoreCommand::UpsertTeamSessionMap { entries } => {
            upsert_team_session_map(conn, entries)?;
            Ok(serde_json::json!({ "ok": true }))
        }
        StoreCommand::GetDraft { conv_id } => {
            let draft = get_draft(conn, &conv_id)?;
            serialize_json(draft)
        }
        StoreCommand::SaveDraft { conv_id, draft } => {
            save_draft(conn, &conv_id, draft)?;
            Ok(serde_json::json!({ "ok": true }))
        }
        StoreCommand::DeleteDraft { conv_id } => {
            delete_draft(conn, &conv_id)?;
            Ok(serde_json::json!({ "ok": true }))
        }
        StoreCommand::ListDraftSummaries => {
            let list = list_draft_summaries(conn)?;
            serialize_json(list)
        }
        StoreCommand::GetRecallEditable { conv_id } => {
            let item = get_recall_editable(conn, &conv_id)?;
            serialize_json(item)
        }
        StoreCommand::SaveRecallEditable { item } => {
            save_recall_editable(conn, item)?;
            Ok(serde_json::json!({ "ok": true }))
        }
        StoreCommand::DeleteRecallEditable { conv_id } => {
            delete_recall_editable(conn, &conv_id)?;
            Ok(serde_json::json!({ "ok": true }))
        }
        StoreCommand::Evict { policy } => {
            evict(conn, &policy)?;
            Ok(serde_json::json!({ "ok": true }))
        }
        StoreCommand::Clear { scope } => {
            clear(conn, &scope)?;
            Ok(serde_json::json!({ "ok": true }))
        }
        StoreCommand::Stats => {
            let result = stats(conn)?;
            serialize_json(result)
        }
        StoreCommand::ListConversations => {
            let result = list_conversations(conn)?;
            serialize_json(result)
        }
        StoreCommand::PurgeExpired {
            older_than_ms,
            active_conv_ids,
        } => {
            let result = purge_expired_conversations(conn, older_than_ms, &active_conv_ids)?;
            serialize_json(result)
        }
        StoreCommand::MediaGet { hash, kind } => {
            let result = media_get(conn, &hash, &kind)?;
            serialize_json(result)
        }
        StoreCommand::MediaTouch {
            hash,
            kind,
            accessed_at,
        } => {
            media_touch(conn, &hash, &kind, accessed_at)?;
            Ok(serde_json::json!({ "ok": true }))
        }
        StoreCommand::MediaUpsert {
            entry,
            quota_bytes,
            target_bytes,
        } => {
            let evicted_paths = media_upsert_and_evict(conn, &entry, quota_bytes, target_bytes)?;
            serialize_json(evicted_paths)
        }
        StoreCommand::MediaStats => {
            let result = media_stats(conn)?;
            serialize_json(result)
        }
        StoreCommand::MediaClear {
            kinds,
            older_than_ms,
            all,
        } => {
            let result = media_clear(conn, kinds.as_deref(), older_than_ms, all)?;
            serialize_json(result)
        }
        StoreCommand::MediaReleasePending => {
            let result = media_release_pending(conn)?;
            serialize_json(result)
        }
        StoreCommand::GetCapabilities => {
            let result = get_capabilities(conn)?;
            serialize_json(result)
        }
        StoreCommand::GetKvMeta { keys } => {
            let result = get_kv_meta(conn, keys.as_deref())?;
            serialize_json(result)
        }
        StoreCommand::SetKvMeta { entries } => {
            set_kv_meta(conn, entries)?;
            Ok(serde_json::json!({ "ok": true }))
        }
        StoreCommand::ScanMessages { cursor, limit } => {
            let result = scan_messages(conn, cursor.as_ref(), limit)?;
            serialize_json(result)
        }
        StoreCommand::RewriteMessages { items } => {
            let result = rewrite_messages(conn, items)?;
            serialize_json(result)
        }
        StoreCommand::ListDrafts => {
            let result = list_drafts(conn)?;
            serialize_json(result)
        }
        StoreCommand::SearchMessages { query } => {
            let result = search::search_messages(conn, &query)?;
            serialize_json(result)
        }
        StoreCommand::GetSearchIndexStatus => {
            let result = search::get_search_index_status(conn, is_platform_ocr_supported())?;
            serialize_json(result)
        }
        StoreCommand::OcrShouldRun { hash, source_kind } => {
            let should_run = search::ocr_should_run(conn, &hash, &source_kind)?;
            Ok(serde_json::json!(should_run))
        }
        StoreCommand::OcrSaveResult {
            hash,
            status,
            ocr_text,
            engine,
            source_kind,
            error_code,
        } => {
            let updated = search::save_ocr_result_and_backfill(
                conn,
                &hash,
                &status,
                &ocr_text,
                &engine,
                &source_kind,
                error_code.as_deref(),
            )?;
            Ok(serde_json::json!({ "ok": true, "updatedMessages": updated }))
        }
    }
}

fn serialize_json<T: Serialize>(value: T) -> Result<serde_json::Value, StoreError> {
    serde_json::to_value(value)
        .map_err(|err| StoreError::new("SERIALIZATION_FAILED", err.to_string()))
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn compare_message_ids(left: &str, right: &str) -> Ordering {
    left.len().cmp(&right.len()).then_with(|| left.cmp(right))
}

fn compare_stored_messages(left: &StoredMessage, right: &StoredMessage) -> Ordering {
    left.seq
        .cmp(&right.seq)
        .then_with(|| compare_message_ids(&left.id, &right.id))
}

fn merge_stored_message(
    existing: Option<&StoredMessage>,
    incoming: StoredMessage,
) -> StoredMessage {
    let Some(existing) = existing else {
        return incoming;
    };

    if incoming.version < existing.version {
        return existing.clone();
    }
    if incoming.version > existing.version {
        return incoming;
    }

    if existing.state == "recalled" && incoming.state != "recalled" {
        return merge_sender_only(existing, &incoming);
    }
    if existing.state == "draft" && incoming.state != "draft" {
        return incoming;
    }

    let merged_body = merge_same_version_body(&existing.body, &incoming.body);
    StoredMessage {
        conv_id: existing.conv_id.clone(),
        id: existing.id.clone(),
        seq: existing.seq,
        version: existing.version,
        sender_id: existing.sender_id.clone(),
        is_mine: existing.is_mine,
        message_role: existing.message_role.clone(),
        message_type: existing.message_type.clone(),
        state: existing.state.clone(),
        create_time: existing.create_time.clone(),
        body: merged_body,
        layout: incoming.layout.or_else(|| existing.layout.clone()),
        cached_at: existing.cached_at.max(incoming.cached_at),
        metadata: existing.metadata.clone().or(incoming.metadata),
        schema_version: incoming.schema_version.or(existing.schema_version),
    }
}

fn merge_sender_only(existing: &StoredMessage, incoming: &StoredMessage) -> StoredMessage {
    let mut next_body = existing.body.clone();
    if let (Some(ex_map), Some(in_map)) = (next_body.as_object_mut(), incoming.body.as_object()) {
        if let Some(sender) = in_map.get("sender") {
            ex_map.insert("sender".to_string(), sender.clone());
        }
        if let Some(sender_user) = in_map.get("senderUser") {
            ex_map.insert("senderUser".to_string(), sender_user.clone());
        }
    }
    let mut merged = existing.clone();
    merged.body = next_body;
    merged.cached_at = existing.cached_at.max(incoming.cached_at);
    merged
}

fn merge_same_version_body(
    existing_body: &serde_json::Value,
    incoming_body: &serde_json::Value,
) -> serde_json::Value {
    let Some(ex_map) = existing_body.as_object() else {
        return existing_body.clone();
    };
    let Some(in_map) = incoming_body.as_object() else {
        return existing_body.clone();
    };
    if ex_map.get("isBlockedByViewer").and_then(|v| v.as_bool()) == Some(true)
        && in_map.get("isBlockedByViewer").and_then(|v| v.as_bool()) == Some(false)
    {
        let mut recovered = in_map.clone();
        if let Some(in_receipt) = in_map.get("readReceipt") {
            recovered.insert(
                "readReceipt".to_string(),
                merge_monotonic_read_receipt(ex_map.get("readReceipt"), in_receipt),
            );
        }
        return serde_json::Value::Object(recovered);
    }
    let mut next = ex_map.clone();
    for key in DERIVED_BODY_KEYS {
        if let Some(val) = in_map.get(*key) {
            let merged = if *key == "readReceipt" {
                merge_monotonic_read_receipt(ex_map.get("readReceipt"), val)
            } else {
                val.clone()
            };
            next.insert((*key).to_string(), merged);
        }
    }
    serde_json::Value::Object(next)
}

fn merge_monotonic_read_receipt(
    existing: Option<&serde_json::Value>,
    incoming: &serde_json::Value,
) -> serde_json::Value {
    let (Some(ex_map), Some(in_map)) = (existing.and_then(|v| v.as_object()), incoming.as_object()) else {
        return incoming.clone();
    };
    let (Some(ex_read), Some(in_read)) = (
        ex_map.get("readCount").and_then(|v| v.as_i64()),
        in_map.get("readCount").and_then(|v| v.as_i64()),
    ) else {
        return incoming.clone();
    };
    let ex_total = ex_map
        .get("totalRecipients")
        .or_else(|| ex_map.get("totalCount"))
        .and_then(|v| v.as_i64());
    let in_total = in_map
        .get("totalRecipients")
        .or_else(|| in_map.get("totalCount"))
        .and_then(|v| v.as_i64());
    if let (Some(et), Some(it)) = (ex_total, in_total) {
        if et != it {
            return incoming.clone();
        }
    }
    if in_read >= ex_read {
        return incoming.clone();
    }
    let mut merged = in_map.clone();
    merged.insert("readCount".to_string(), serde_json::json!(ex_read));
    if in_map.get("unreadCount").and_then(|v| v.as_i64()).is_some() {
        if let Some(total) = ex_total.or(in_total) {
            merged.insert(
                "unreadCount".to_string(),
                serde_json::json!((total - ex_read).max(0)),
            );
        }
    }
    serde_json::Value::Object(merged)
}

fn scrub_recalled_message(
    existing: &StoredMessage,
    version: i64,
    recalled_at: Option<&str>,
) -> StoredMessage {
    let next_version = existing.version.max(version);
    let mut body_map = existing.body.as_object().cloned().unwrap_or_default();
    body_map.insert("version".to_string(), serde_json::json!(next_version));
    body_map.insert("messageState".to_string(), serde_json::json!("recalled"));
    body_map.insert(
        "content".to_string(),
        serde_json::json!(RECALLED_MESSAGE_TEXT),
    );
    body_map.insert("attachments".to_string(), serde_json::json!([]));
    body_map.insert("metadata".to_string(), serde_json::Value::Null);
    body_map.insert("references".to_string(), serde_json::Value::Null);
    body_map.remove("mentions");
    body_map.insert("quote".to_string(), serde_json::Value::Null);
    body_map.remove("quoteMessageId");
    body_map.remove("quoteSelection");
    body_map.remove("forwardOrigin");
    body_map.insert("eventSummary".to_string(), serde_json::Value::Null);
    body_map.remove("readReceipt");
    body_map.remove("reactions");
    if let Some(ts) = recalled_at {
        body_map.insert("recalledAt".to_string(), serde_json::json!(ts));
    }

    let mut next = existing.clone();
    next.version = next_version;
    next.state = "recalled".to_string();
    next.body = serde_json::Value::Object(body_map);
    next.layout = None;
    next.metadata = None;
    next.cached_at = now_ms();
    next
}

fn scrub_quoted_recall(
    existing: &StoredMessage,
    recalled_message_id: &str,
) -> Option<StoredMessage> {
    let raw = existing.body.as_object()?;
    let quote = raw.get("quote").and_then(|v| v.as_object());
    let quote_message_id = raw
        .get("quoteMessageId")
        .and_then(|v| v.as_str())
        .or_else(|| quote.and_then(|q| q.get("messageId")).and_then(|v| v.as_str()))?;
    if quote_message_id != recalled_message_id {
        return None;
    }
    let already_scrubbed = quote
        .and_then(|q| q.get("recalled"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        && !raw.contains_key("quoteSelection");
    if already_scrubbed {
        return None;
    }

    let mut next_body = raw.clone();
    next_body.insert(
        "quoteMessageId".to_string(),
        serde_json::json!(quote_message_id),
    );
    next_body.remove("quoteSelection");
    next_body.insert(
        "quote".to_string(),
        serde_json::json!({
            "messageId": quote_message_id,
            "recalled": true,
            "senderUserId": "",
            "senderName": "",
            "previewText": RECALLED_QUOTE_TEXT,
        }),
    );

    let mut next = existing.clone();
    next.body = serde_json::Value::Object(next_body);
    Some(next)
}

pub(crate) fn row_to_stored_message(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredMessage> {
    let body_str: String = row.get(10)?;
    let layout_str: Option<String> = row.get(11)?;
    let body = serde_json::from_str(&body_str).unwrap_or(serde_json::Value::Object(Default::default()));
    let layout = layout_str.and_then(|s| serde_json::from_str(&s).ok());
    Ok(StoredMessage {
        conv_id: row.get(0)?,
        id: row.get(1)?,
        seq: row.get(2)?,
        version: row.get(3)?,
        sender_id: row.get(4)?,
        is_mine: row.get::<_, i64>(5)? != 0,
        message_role: row.get(6)?,
        message_type: row.get(7)?,
        state: row.get(8)?,
        create_time: row.get(9)?,
        body,
        layout,
        cached_at: row.get(12)?,
        metadata: None,
        schema_version: None,
    })
}

pub(crate) fn get_page(
    conn: &Connection,
    conv_id: &str,
    query: &MessagePageQuery,
) -> Result<Vec<StoredMessage>, StoreError> {
    let limit = query.limit.clamp(1, MAX_BATCH_SIZE) as i64;

    if let Some(after_seq) = query.after_seq {
        let sql = format!(
            "SELECT {MESSAGE_SELECT_COLUMNS}
             FROM messages
             WHERE conv_id = ?1 AND seq > ?2
             ORDER BY seq ASC, length(id) ASC, id ASC
             LIMIT ?3"
        );
        let mut stmt = conn.prepare(&sql).map_err(StoreError::from_sqlite)?;
        let rows = stmt
            .query_map(params![conv_id, after_seq, limit], row_to_stored_message)
            .map_err(StoreError::from_sqlite)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from_sqlite)?;
        return Ok(rows);
    }

    if let Some(before_id) = query.before_id.as_deref() {
        let before_len = before_id.len() as i64;
        let sql = format!(
            "SELECT {MESSAGE_SELECT_COLUMNS}
             FROM messages
             WHERE conv_id = ?1 AND seq = 0
               AND (length(id) < ?2 OR (length(id) = ?2 AND id < ?3))
             ORDER BY length(id) DESC, id DESC
             LIMIT ?4"
        );
        let mut stmt = conn.prepare(&sql).map_err(StoreError::from_sqlite)?;
        let mut rows = stmt
            .query_map(
                params![conv_id, before_len, before_id, limit],
                row_to_stored_message,
            )
            .map_err(StoreError::from_sqlite)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from_sqlite)?;
        rows.sort_by(compare_stored_messages);
        return Ok(rows);
    }

    if let Some(before_seq) = query.before_seq {
        if before_seq <= 1 {
            return Ok(Vec::new());
        }
        let sql = format!(
            "SELECT {MESSAGE_SELECT_COLUMNS}
             FROM messages
             WHERE conv_id = ?1 AND seq > 0 AND seq < ?2
             ORDER BY seq DESC, length(id) DESC, id DESC
             LIMIT ?3"
        );
        let mut stmt = conn.prepare(&sql).map_err(StoreError::from_sqlite)?;
        let mut rows = stmt
            .query_map(params![conv_id, before_seq, limit], row_to_stored_message)
            .map_err(StoreError::from_sqlite)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from_sqlite)?;
        rows.sort_by(compare_stored_messages);
        return Ok(rows);
    }

    let sql = format!(
        "SELECT {MESSAGE_SELECT_COLUMNS}
         FROM messages
         WHERE conv_id = ?1
         ORDER BY seq DESC, length(id) DESC, id DESC
         LIMIT ?2"
    );
    let mut stmt = conn.prepare(&sql).map_err(StoreError::from_sqlite)?;
    let mut rows = stmt
        .query_map(params![conv_id, limit], row_to_stored_message)
        .map_err(StoreError::from_sqlite)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(StoreError::from_sqlite)?;
    rows.sort_by(compare_stored_messages);
    Ok(rows)
}

pub(crate) fn upsert_messages(
    conn: &mut Connection,
    conv_id: &str,
    messages: Vec<StoredMessage>,
) -> Result<(), StoreError> {
    if messages.len() > MAX_BATCH_SIZE {
        return Err(StoreError::new(
            "BATCH_LIMIT_EXCEEDED",
            format!("upsertMessages batch size {} exceeds {}", messages.len(), MAX_BATCH_SIZE),
        ));
    }
    let valid: Vec<StoredMessage> = messages
        .into_iter()
        .filter(|m| m.state != "streaming" && m.state != "draft")
        .collect();
    if valid.is_empty() {
        return Ok(());
    }

    let tx = conn.transaction().map_err(StoreError::from_sqlite)?;
    for mut msg in valid {
        msg.conv_id = conv_id.to_string();
        let existing = get_single_message_in_tx(&tx, conv_id, &msg.id)?;
        let merged = merge_stored_message(existing.as_ref(), msg);
        put_message_in_tx(&tx, &merged)?;
    }
    tx.commit().map_err(StoreError::from_sqlite)?;
    Ok(())
}

fn get_single_message_in_tx(
    tx: &rusqlite::Transaction<'_>,
    conv_id: &str,
    id: &str,
) -> Result<Option<StoredMessage>, StoreError> {
    let sql = format!("SELECT {MESSAGE_SELECT_COLUMNS} FROM messages WHERE conv_id = ?1 AND id = ?2");
    tx.query_row(&sql, params![conv_id, id], row_to_stored_message)
        .optional()
        .map_err(StoreError::from_sqlite)
}

fn put_message_in_tx(
    tx: &rusqlite::Transaction<'_>,
    msg: &StoredMessage,
) -> Result<(), StoreError> {
    let body_json = serde_json::to_string(&msg.body)
        .map_err(|err| StoreError::new("SERIALIZATION_FAILED", err.to_string()))?;
    let layout_json = match &msg.layout {
        Some(v) if !v.is_null() => Some(
            serde_json::to_string(v)
                .map_err(|err| StoreError::new("SERIALIZATION_FAILED", err.to_string()))?,
        ),
        _ => None,
    };
    let sql = format!(
        "INSERT OR REPLACE INTO messages ({MESSAGE_SELECT_COLUMNS})
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)"
    );
    tx.execute(
        &sql,
        params![
            msg.conv_id,
            msg.id,
            msg.seq,
            msg.version,
            msg.sender_id,
            if msg.is_mine { 1i64 } else { 0i64 },
            msg.message_role,
            msg.message_type,
            msg.state,
            msg.create_time,
            body_json,
            layout_json,
            msg.cached_at,
        ],
    )
    .map_err(StoreError::from_sqlite)?;
    search::upsert_message_index_in_tx(tx, msg)?;
    Ok(())
}

pub(crate) fn apply_ops(conn: &mut Connection, ops: Vec<MessageOp>) -> Result<(), StoreError> {
    if ops.len() > MAX_BATCH_SIZE {
        return Err(StoreError::new(
            "BATCH_LIMIT_EXCEEDED",
            format!("applyOps batch size {} exceeds {}", ops.len(), MAX_BATCH_SIZE),
        ));
    }
    if ops.is_empty() {
        return Ok(());
    }

    let tx = conn.transaction().map_err(StoreError::from_sqlite)?;
    for op in ops {
        match op {
            MessageOp::Recall {
                conv_id,
                message_id,
                version,
                recalled_at,
            } => {
                if let Some(existing) = get_single_message_in_tx(&tx, &conv_id, &message_id)? {
                    let mut hashes = attachment_hashes(&existing.body);
                    if let Some(layout) = &existing.layout {
                        hashes.extend(attachment_hashes(layout));
                    }
                    if let Some(metadata) = &existing.metadata {
                        hashes.extend(attachment_hashes(metadata));
                    }
                    for hash in hashes {
                        tx.execute(
                            "INSERT OR IGNORE INTO media_release_queue (hash, queued_at) VALUES (?1, ?2)",
                            params![hash, now_ms()],
                        )
                        .map_err(StoreError::from_sqlite)?;
                    }
                    let scrubbed =
                        scrub_recalled_message(&existing, version, recalled_at.as_deref());
                    put_message_in_tx(&tx, &scrubbed)?;
                }
                let conv_messages = list_conv_messages_in_tx(&tx, &conv_id)?;
                for msg in conv_messages {
                    if msg.id == message_id {
                        continue;
                    }
                    if let Some(updated) = scrub_quoted_recall(&msg, &message_id) {
                        put_message_in_tx(&tx, &updated)?;
                    }
                }
            }
            MessageOp::Delete {
                conv_id,
                message_ids,
                ..
            } => {
                for id in message_ids {
                    tx.execute(
                        "DELETE FROM messages WHERE conv_id = ?1 AND id = ?2",
                        params![conv_id, id],
                    )
                    .map_err(StoreError::from_sqlite)?;
                    search::delete_message_index_in_tx(&tx, &conv_id, &id)?;
                }
                recompute_conv_bounds_in_tx(&tx, &conv_id)?;
            }
            MessageOp::TruncateAfter {
                conv_id,
                from_seq,
                from_message_id,
                inclusive,
            } => {
                if let Some(seq) = from_seq.filter(|s| *s > 0) {
                    let lower = if inclusive { seq } else { seq + 1 };
                    tx.execute(
                        "DELETE FROM messages WHERE conv_id = ?1 AND seq >= ?2",
                        params![conv_id, lower],
                    )
                    .map_err(StoreError::from_sqlite)?;
                    search::delete_conv_seq_from_index_in_tx(&tx, &conv_id, lower)?;
                } else if let Some(from_id) = from_message_id {
                    let conv_messages = list_conv_messages_in_tx(&tx, &conv_id)?;
                    for msg in conv_messages {
                        let cmp = compare_message_ids(&msg.id, &from_id);
                        let should_delete = if inclusive {
                            cmp != Ordering::Less
                        } else {
                            cmp == Ordering::Greater
                        };
                        if should_delete {
                            tx.execute(
                                "DELETE FROM messages WHERE conv_id = ?1 AND id = ?2",
                                params![conv_id, msg.id],
                            )
                            .map_err(StoreError::from_sqlite)?;
                            search::delete_message_index_in_tx(&tx, &conv_id, &msg.id)?;
                        }
                    }
                }
                recompute_conv_bounds_in_tx(&tx, &conv_id)?;
            }
            MessageOp::ReactionUpdated {
                conv_id,
                message_id,
                reactions,
                ..
            } => {
                if let Some(existing) = get_single_message_in_tx(&tx, &conv_id, &message_id)? {
                    if existing.state != "recalled" {
                        let mut body_map = existing.body.as_object().cloned().unwrap_or_default();
                        body_map.insert(
                            "reactions".to_string(),
                            serde_json::Value::Array(reactions),
                        );
                        let mut next = existing;
                        next.body = serde_json::Value::Object(body_map);
                        next.cached_at = now_ms();
                        put_message_in_tx(&tx, &next)?;
                    }
                }
            }
        }
    }
    tx.commit().map_err(StoreError::from_sqlite)?;
    Ok(())
}

fn list_conv_messages_in_tx(
    tx: &rusqlite::Transaction<'_>,
    conv_id: &str,
) -> Result<Vec<StoredMessage>, StoreError> {
    let sql = format!("SELECT {MESSAGE_SELECT_COLUMNS} FROM messages WHERE conv_id = ?1");
    let mut stmt = tx.prepare(&sql).map_err(StoreError::from_sqlite)?;
    let rows = stmt
        .query_map(params![conv_id], row_to_stored_message)
        .map_err(StoreError::from_sqlite)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(StoreError::from_sqlite)?;
    Ok(rows)
}

fn recompute_conv_bounds_in_tx(
    tx: &rusqlite::Transaction<'_>,
    conv_id: &str,
) -> Result<(), StoreError> {
    let exists: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM conv_meta WHERE conv_id = ?1",
            params![conv_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(StoreError::from_sqlite)?;
    if exists.is_none() {
        return Ok(());
    }
    let (min_seq, max_seq): (Option<i64>, Option<i64>) = tx
        .query_row(
            "SELECT MIN(seq), MAX(seq) FROM messages WHERE conv_id = ?1 AND seq > 0",
            params![conv_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(StoreError::from_sqlite)?;
    if min_seq.is_none() {
        tx.execute(
            "UPDATE conv_meta SET local_min_seq = 0, local_max_seq = 0, gaps_json = NULL WHERE conv_id = ?1",
            params![conv_id],
        )
        .map_err(StoreError::from_sqlite)?;
    } else {
        tx.execute(
            "UPDATE conv_meta SET local_min_seq = ?2, local_max_seq = ?3 WHERE conv_id = ?1",
            params![conv_id, min_seq.unwrap_or(0), max_seq.unwrap_or(0)],
        )
        .map_err(StoreError::from_sqlite)?;
    }
    Ok(())
}

fn normalize_seq_gaps(raw: Vec<SeqGap>) -> Option<Vec<SeqGap>> {
    let mut valid: Vec<SeqGap> = raw
        .into_iter()
        .filter(|g| g.from_seq >= 1 && g.to_seq >= g.from_seq)
        .collect();
    if valid.is_empty() {
        return None;
    }
    valid.sort_by_key(|g| (g.from_seq, g.to_seq));
    let mut merged: Vec<SeqGap> = Vec::with_capacity(valid.len());
    for gap in valid {
        if let Some(last) = merged.last_mut() {
            if gap.from_seq <= last.to_seq.saturating_add(1) {
                last.to_seq = last.to_seq.max(gap.to_seq);
                continue;
            }
        }
        merged.push(gap);
    }
    if merged.is_empty() {
        None
    } else {
        Some(merged)
    }
}

fn parse_gaps_json(raw: Option<String>) -> Option<Vec<SeqGap>> {
    let text = raw?;
    let parsed: Vec<SeqGap> = serde_json::from_str(&text).ok()?;
    normalize_seq_gaps(parsed)
}

fn row_to_conv_meta(row: &rusqlite::Row<'_>) -> rusqlite::Result<ConvMeta> {
    let gaps_raw: Option<String> = row.get(10)?;
    Ok(ConvMeta {
        conv_id: row.get(0)?,
        kind: row.get(1)?,
        team_id: row.get(2)?,
        local_min_seq: row.get(3)?,
        local_max_seq: row.get(4)?,
        has_more_older: row.get::<_, i64>(5)? != 0,
        last_access: row.get(6)?,
        last_read_seq: row.get(7)?,
        legacy_min_id: row.get(8)?,
        local_op_id: row.get(9)?,
        gaps: parse_gaps_json(gaps_raw),
    })
}

pub(crate) fn get_meta(conn: &Connection, conv_id: &str) -> Result<Option<ConvMeta>, StoreError> {
    conn.query_row(
        "SELECT conv_id, kind, team_id, local_min_seq, local_max_seq, has_more_older,
                last_access, last_read_seq, legacy_min_id, local_op_id, gaps_json
         FROM conv_meta
         WHERE conv_id = ?1",
        params![conv_id],
        row_to_conv_meta,
    )
    .optional()
    .map_err(StoreError::from_sqlite)
}

pub(crate) fn set_meta(
    conn: &mut Connection,
    conv_id: &str,
    patch: ConvMetaPatch,
) -> Result<(), StoreError> {
    let tx = conn.transaction().map_err(StoreError::from_sqlite)?;
    upsert_meta_in_tx(&tx, conv_id, patch)?;
    tx.commit().map_err(StoreError::from_sqlite)?;
    Ok(())
}

fn upsert_meta_in_tx(
    tx: &rusqlite::Transaction<'_>,
    conv_id: &str,
    patch: ConvMetaPatch,
) -> Result<(), StoreError> {
    let current = tx
        .query_row(
            "SELECT conv_id, kind, team_id, local_min_seq, local_max_seq, has_more_older,
                    last_access, last_read_seq, legacy_min_id, local_op_id, gaps_json
             FROM conv_meta
             WHERE conv_id = ?1",
            params![conv_id],
            row_to_conv_meta,
        )
        .optional()
        .map_err(StoreError::from_sqlite)?;

    let team_id = match patch.team_id {
        Some(Some(val)) if !val.is_empty() => Some(val),
        Some(_) => None,
        None => current.as_ref().and_then(|c| c.team_id.clone()),
    };

    if let Some(tid) = team_id.as_deref() {
        tx.execute(
            "UPDATE conv_meta SET team_id = NULL WHERE team_id = ?1 AND conv_id != ?2",
            params![tid, conv_id],
        )
        .map_err(StoreError::from_sqlite)?;
    }

    let kind = patch
        .kind
        .or_else(|| current.as_ref().and_then(|c| c.kind.clone()));
    let local_min_seq = patch
        .local_min_seq
        .or_else(|| current.as_ref().map(|c| c.local_min_seq))
        .unwrap_or(0);
    let local_max_seq = patch
        .local_max_seq
        .or_else(|| current.as_ref().map(|c| c.local_max_seq))
        .unwrap_or(0);
    let has_more_older = patch
        .has_more_older
        .or_else(|| current.as_ref().map(|c| c.has_more_older))
        .unwrap_or(false);
    let last_access = patch
        .last_access
        .or_else(|| current.as_ref().map(|c| c.last_access))
        .unwrap_or_else(now_ms);
    let last_read_seq = match patch.last_read_seq {
        Some(val) => val,
        None => current.as_ref().and_then(|c| c.last_read_seq),
    };
    let legacy_min_id = match patch.legacy_min_id {
        Some(val) => val,
        None => current.as_ref().and_then(|c| c.legacy_min_id.clone()),
    };
    let local_op_id = match patch.local_op_id {
        Some(Some(val)) if !val.is_empty() => Some(val),
        Some(_) => None,
        None => current.as_ref().and_then(|c| c.local_op_id.clone()),
    };
    let gaps = match patch.gaps {
        Some(Some(list)) => normalize_seq_gaps(list),
        Some(None) => None,
        None => current.as_ref().and_then(|c| c.gaps.clone()),
    };
    let gaps_json = match gaps {
        Some(ref list) if !list.is_empty() => {
            Some(serde_json::to_string(list).map_err(|e| StoreError::new("SERIALIZATION_FAILED", e.to_string()))?)
        }
        _ => None,
    };

    tx.execute(
        "INSERT OR REPLACE INTO conv_meta (
            conv_id, kind, team_id, local_min_seq, local_max_seq, has_more_older,
            last_access, last_read_seq, legacy_min_id, local_op_id, gaps_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            conv_id,
            kind,
            team_id,
            local_min_seq,
            local_max_seq,
            if has_more_older { 1i64 } else { 0i64 },
            last_access,
            last_read_seq,
            legacy_min_id,
            local_op_id,
            gaps_json,
        ],
    )
    .map_err(StoreError::from_sqlite)?;
    if let Some(ref k) = kind {
        search::update_conv_kind_in_tx(tx, conv_id, k)?;
    }
    Ok(())
}

pub(crate) fn resolve_session_id_by_team_id(
    conn: &Connection,
    team_id: &str,
) -> Result<Option<String>, StoreError> {
    if team_id.is_empty() {
        return Ok(None);
    }
    conn.query_row(
        "SELECT conv_id FROM conv_meta WHERE team_id = ?1",
        params![team_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(StoreError::from_sqlite)
}

pub(crate) fn upsert_team_session_map(
    conn: &mut Connection,
    entries: Vec<TeamSessionEntry>,
) -> Result<(), StoreError> {
    if entries.len() > MAX_BATCH_SIZE {
        return Err(StoreError::new(
            "BATCH_LIMIT_EXCEEDED",
            format!(
                "upsertTeamSessionMap batch size {} exceeds {}",
                entries.len(),
                MAX_BATCH_SIZE
            ),
        ));
    }
    let valid: Vec<TeamSessionEntry> = entries
        .into_iter()
        .filter(|e| !e.team_id.is_empty() && !e.session_id.is_empty())
        .collect();
    if valid.is_empty() {
        return Ok(());
    }

    let now = now_ms();
    let tx = conn.transaction().map_err(StoreError::from_sqlite)?;
    for entry in valid {
        let existing = tx
            .query_row(
                "SELECT kind, last_access FROM conv_meta WHERE conv_id = ?1",
                params![entry.session_id],
                |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()
            .map_err(StoreError::from_sqlite)?;

        let (kind, last_access) = match existing {
            Some((k, la)) => (k.or_else(|| Some("team_chat".to_string())), la),
            None => (Some("team_chat".to_string()), now),
        };
        upsert_meta_in_tx(
            &tx,
            &entry.session_id,
            ConvMetaPatch {
                kind,
                team_id: Some(Some(entry.team_id)),
                last_access: Some(last_access),
                ..Default::default()
            },
        )?;
    }
    tx.commit().map_err(StoreError::from_sqlite)?;
    Ok(())
}

pub(crate) fn get_draft(
    conn: &Connection,
    conv_id: &str,
) -> Result<Option<StoredDraft>, StoreError> {
    conn.query_row(
        "SELECT conv_id, editor_json, plain_text, input_v2_json, quote_json,
                attachments_json, skill_tags_json, updated_at
         FROM drafts
         WHERE conv_id = ?1",
        params![conv_id],
        |row| {
            let editor_str: Option<String> = row.get(1)?;
            let input_v2_str: Option<String> = row.get(3)?;
            let quote_str: Option<String> = row.get(4)?;
            let attachments_str: Option<String> = row.get(5)?;
            let skill_tags_str: Option<String> = row.get(6)?;
            Ok(StoredDraft {
                conv_id: row.get(0)?,
                editor_json: editor_str.and_then(|s| serde_json::from_str(&s).ok()),
                plain_text: row.get(2)?,
                input_v2: input_v2_str.and_then(|s| serde_json::from_str(&s).ok()),
                quote: quote_str.and_then(|s| serde_json::from_str(&s).ok()),
                attachments: attachments_str.and_then(|s| serde_json::from_str(&s).ok()),
                skill_tags: skill_tags_str.and_then(|s| serde_json::from_str(&s).ok()),
                updated_at: row.get(7)?,
            })
        },
    )
    .optional()
    .map_err(StoreError::from_sqlite)
}

pub(crate) fn save_draft(
    conn: &Connection,
    conv_id: &str,
    draft: StoredDraft,
) -> Result<(), StoreError> {
    let editor_json = opt_to_json_str(&draft.editor_json)?;
    let input_v2_json = opt_to_json_str(&draft.input_v2)?;
    let quote_json = opt_to_json_str(&draft.quote)?;
    let attachments_json = match &draft.attachments {
        Some(v) => Some(
            serde_json::to_string(v)
                .map_err(|err| StoreError::new("SERIALIZATION_FAILED", err.to_string()))?,
        ),
        None => None,
    };
    let skill_tags_json = match &draft.skill_tags {
        Some(v) => Some(
            serde_json::to_string(v)
                .map_err(|err| StoreError::new("SERIALIZATION_FAILED", err.to_string()))?,
        ),
        None => None,
    };

    conn.execute(
        "INSERT OR REPLACE INTO drafts (
            conv_id, editor_json, plain_text, input_v2_json, quote_json,
            attachments_json, skill_tags_json, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            conv_id,
            editor_json,
            draft.plain_text,
            input_v2_json,
            quote_json,
            attachments_json,
            skill_tags_json,
            draft.updated_at,
        ],
    )
    .map_err(StoreError::from_sqlite)?;
    Ok(())
}

pub(crate) fn delete_draft(conn: &Connection, conv_id: &str) -> Result<(), StoreError> {
    conn.execute("DELETE FROM drafts WHERE conv_id = ?1", params![conv_id])
        .map_err(StoreError::from_sqlite)?;
    Ok(())
}

pub(crate) fn list_draft_summaries(conn: &Connection) -> Result<Vec<DraftSummary>, StoreError> {
    let mut stmt = conn
        .prepare("SELECT conv_id, plain_text, attachments_json, quote_json, updated_at FROM drafts")
        .map_err(StoreError::from_sqlite)?;
    let rows = stmt
        .query_map([], |row| {
            let attachments_str: Option<String> = row.get(2)?;
            let quote_str: Option<String> = row.get(3)?;
            let has_attachments = attachments_str
                .as_deref()
                .and_then(|s| serde_json::from_str::<Vec<serde_json::Value>>(s).ok())
                .is_some_and(|v| !v.is_empty());
            let has_quote = quote_str
                .as_deref()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
                .is_some_and(|v| !v.is_null());
            Ok(DraftSummary {
                conv_id: row.get(0)?,
                plain_text: row.get(1)?,
                has_attachments,
                has_quote,
                updated_at: row.get(4)?,
            })
        })
        .map_err(StoreError::from_sqlite)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(StoreError::from_sqlite)?;
    Ok(rows)
}

pub(crate) fn get_recall_editable(
    conn: &Connection,
    conv_id: &str,
) -> Result<Option<RecallEditable>, StoreError> {
    let item = conn
        .query_row(
            "SELECT conv_id, message_id, editor_json, plain_text, input_v2_json, quote_json,
                    recalled_at, expires_at
             FROM recall_editable
             WHERE conv_id = ?1",
            params![conv_id],
            |row| {
                let editor_str: Option<String> = row.get(2)?;
                let input_v2_str: Option<String> = row.get(4)?;
                let quote_str: Option<String> = row.get(5)?;
                Ok(RecallEditable {
                    conv_id: row.get(0)?,
                    message_id: row.get(1)?,
                    editor_json: editor_str.and_then(|s| serde_json::from_str(&s).ok()),
                    plain_text: row.get(3)?,
                    input_v2: input_v2_str.and_then(|s| serde_json::from_str(&s).ok()),
                    quote: quote_str.and_then(|s| serde_json::from_str(&s).ok()),
                    recalled_at: row.get(6)?,
                    expires_at: row.get(7)?,
                })
            },
        )
        .optional()
        .map_err(StoreError::from_sqlite)?;

    if let Some(ref found) = item {
        if now_ms() >= found.expires_at {
            let _ = delete_recall_editable(conn, conv_id);
            return Ok(None);
        }
    }
    Ok(item)
}

pub(crate) fn save_recall_editable(
    conn: &Connection,
    item: RecallEditable,
) -> Result<(), StoreError> {
    let editor_json = opt_to_json_str(&item.editor_json)?;
    let input_v2_json = opt_to_json_str(&item.input_v2)?;
    let quote_json = opt_to_json_str(&item.quote)?;
    conn.execute(
        "INSERT OR REPLACE INTO recall_editable (
            conv_id, message_id, editor_json, plain_text, input_v2_json, quote_json,
            recalled_at, expires_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            item.conv_id,
            item.message_id,
            editor_json,
            item.plain_text,
            input_v2_json,
            quote_json,
            item.recalled_at,
            item.expires_at,
        ],
    )
    .map_err(StoreError::from_sqlite)?;
    Ok(())
}

pub(crate) fn delete_recall_editable(conn: &Connection, conv_id: &str) -> Result<(), StoreError> {
    conn.execute(
        "DELETE FROM recall_editable WHERE conv_id = ?1",
        params![conv_id],
    )
    .map_err(StoreError::from_sqlite)?;
    Ok(())
}

const EVICT_FAST_CHECK_MIN_QUOTA_BYTES: u64 = 4 * 1024 * 1024;
const EVICT_TRIM_BATCH_SIZE: usize = 200;
const DEFAULT_MIN_KEEP_PER_CONV: usize = 50;
const MEDIA_HYSTERESIS_MIN_QUOTA_BYTES: u64 = 1024 * 1024;

pub(crate) fn default_media_target_bytes(quota_bytes: u64) -> u64 {
    if quota_bytes >= MEDIA_HYSTERESIS_MIN_QUOTA_BYTES {
        (quota_bytes.saturating_mul(85)) / 100
    } else {
        quota_bytes
    }
}

fn estimate_active_db_bytes_o1(conn: &Connection) -> Option<u64> {
    let page_count: i64 = conn.query_row("PRAGMA page_count", [], |row| row.get(0)).ok()?;
    let freelist_count: i64 = conn
        .query_row("PRAGMA freelist_count", [], |row| row.get(0))
        .ok()?;
    let page_size: i64 = conn.query_row("PRAGMA page_size", [], |row| row.get(0)).ok()?;
    let active_pages = page_count.saturating_sub(freelist_count).max(0) as u64;
    Some(active_pages.saturating_mul(page_size.max(0) as u64))
}

pub(crate) fn evict(conn: &mut Connection, policy: &EvictionPolicy) -> Result<(), StoreError> {
    if let Some(max_bytes) = policy.max_total_bytes.filter(|&v| v > 0) {
        let target_bytes = policy
            .target_total_bytes
            .filter(|&v| v > 0 && v < max_bytes)
            .unwrap_or_else(|| (max_bytes.saturating_mul(80)) / 100);
        let min_keep = policy.min_keep_per_conv.unwrap_or(DEFAULT_MIN_KEEP_PER_CONV);
        return evict_by_bytes(conn, max_bytes, target_bytes, min_keep, &policy.active_conv_ids);
    }
    evict_by_count(conn, policy)
}

fn evict_by_bytes(
    conn: &mut Connection,
    max_total_bytes: u64,
    target_total_bytes: u64,
    min_keep_per_conv: usize,
    active_conv_ids: &[String],
) -> Result<(), StoreError> {
    // O(1) 快速水位预检：整个库活跃页字节仍远低于 90% 高水位时，messages 裸字节必然未超限，直接返回避免扫表
    if max_total_bytes >= EVICT_FAST_CHECK_MIN_QUOTA_BYTES {
        if let Some(active_db_bytes) = estimate_active_db_bytes_o1(conn) {
            if active_db_bytes < (max_total_bytes.saturating_mul(90)) / 100 {
                return Ok(());
            }
        }
    }

    let tx = conn.transaction().map_err(StoreError::from_sqlite)?;
    let mut conv_stats: HashMap<String, (usize, u64)> = HashMap::new();
    let mut total_bytes: u64 = 0;
    {
        let mut stmt = tx
            .prepare(
                "SELECT conv_id, COUNT(*), COALESCE(SUM(LENGTH(CAST(body_json AS BLOB)) + COALESCE(LENGTH(CAST(layout_json AS BLOB)), 0)), 0)
                 FROM messages
                 GROUP BY conv_id",
            )
            .map_err(StoreError::from_sqlite)?;
        let iter = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?.max(0) as usize,
                    row.get::<_, i64>(2)?.max(0) as u64,
                ))
            })
            .map_err(StoreError::from_sqlite)?;
        for item in iter {
            let (cid, cnt, bytes) = item.map_err(StoreError::from_sqlite)?;
            total_bytes = total_bytes.saturating_add(bytes);
            conv_stats.insert(cid, (cnt, bytes));
        }
    }

    if total_bytes <= max_total_bytes {
        tx.commit().map_err(StoreError::from_sqlite)?;
        return Ok(());
    }

    let mut did_delete = false;
    let active: HashSet<&str> = active_conv_ids.iter().map(String::as_str).collect();

    // 第一级：按 last_access 升序整会话清理非活跃冷会话消息，直至总字节 <= target_total_bytes（滞回低水位）
    let mut last_access_map: HashMap<String, i64> = HashMap::new();
    {
        let mut stmt = tx
            .prepare("SELECT conv_id, last_access FROM conv_meta")
            .map_err(StoreError::from_sqlite)?;
        let iter = stmt
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))
            .map_err(StoreError::from_sqlite)?;
        for item in iter {
            let (cid, la) = item.map_err(StoreError::from_sqlite)?;
            last_access_map.insert(cid, la);
        }
    }

    let mut cold_candidates: Vec<(String, u64, i64)> = conv_stats
        .iter()
        .filter(|(cid, (cnt, bytes))| *cnt > 0 && *bytes > 0 && !active.contains(cid.as_str()))
        .map(|(cid, (_, bytes))| {
            let la = last_access_map.get(cid).copied().unwrap_or(0);
            (cid.clone(), *bytes, la)
        })
        .collect();
    cold_candidates.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| b.1.cmp(&a.1)));

    for (conv_id, conv_bytes, _) in cold_candidates {
        if total_bytes <= target_total_bytes {
            break;
        }
        tx.execute("DELETE FROM messages WHERE conv_id = ?1", params![conv_id])
            .map_err(StoreError::from_sqlite)?;
        search::delete_conv_index_in_tx(&tx, &conv_id)?;
        tx.execute(
            "UPDATE conv_meta
             SET local_min_seq = 0, local_max_seq = 0, has_more_older = 0, legacy_min_id = NULL, local_op_id = NULL, gaps_json = NULL
             WHERE conv_id = ?1",
            params![conv_id],
        )
        .map_err(StoreError::from_sqlite)?;
        total_bytes = total_bytes.saturating_sub(conv_bytes);
        conv_stats.remove(&conv_id);
        did_delete = true;
    }

    // 第二级兜底：所有冷会话清空后仍高于 target_total_bytes（例如单/少数活跃超级大群占满空间），
    // 按会话占用字节降序从最旧端分批裁剪，保留每个会话至少 min_keep_per_conv 条最新连续消息。
    if total_bytes > target_total_bytes {
        let mut heavy_convs: Vec<(String, usize, u64)> = conv_stats
            .into_iter()
            .filter(|(_, (cnt, bytes))| *cnt > min_keep_per_conv && *bytes > 0)
            .map(|(cid, (cnt, bytes))| (cid, cnt, bytes))
            .collect();
        heavy_convs.sort_by(|a, b| b.2.cmp(&a.2));

        for (conv_id, mut remaining_count, _) in heavy_convs {
            if total_bytes <= target_total_bytes {
                break;
            }
            let mut trimmed_any = false;
            while total_bytes > target_total_bytes && remaining_count > min_keep_per_conv {
                let max_droppable = remaining_count - min_keep_per_conv;
                let batch_limit = max_droppable.min(EVICT_TRIM_BATCH_SIZE);
                let oldest_batch: Vec<(String, u64)> = {
                    let mut stmt = tx
                        .prepare(
                            "SELECT id, LENGTH(CAST(body_json AS BLOB)) + COALESCE(LENGTH(CAST(layout_json AS BLOB)), 0)
                             FROM messages
                             WHERE conv_id = ?1
                             ORDER BY seq ASC, length(id) ASC, id ASC
                             LIMIT ?2",
                        )
                        .map_err(StoreError::from_sqlite)?;
                    let rows = stmt
                        .query_map(params![conv_id, batch_limit as i64], |row| {
                            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?.max(0) as u64))
                        })
                        .map_err(StoreError::from_sqlite)?
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(StoreError::from_sqlite)?;
                    rows
                };
                if oldest_batch.is_empty() {
                    break;
                }
                let mut dropped_in_batch = 0usize;
                for (msg_id, msg_bytes) in oldest_batch {
                    if total_bytes <= target_total_bytes || remaining_count <= min_keep_per_conv {
                        break;
                    }
                    tx.execute(
                        "DELETE FROM messages WHERE conv_id = ?1 AND id = ?2",
                        params![conv_id, msg_id],
                    )
                    .map_err(StoreError::from_sqlite)?;
                    search::delete_message_index_in_tx(&tx, &conv_id, &msg_id)?;
                    total_bytes = total_bytes.saturating_sub(msg_bytes);
                    remaining_count = remaining_count.saturating_sub(1);
                    dropped_in_batch += 1;
                    trimmed_any = true;
                    did_delete = true;
                }
                if dropped_in_batch == 0 {
                    break;
                }
            }

            if trimmed_any {
                let new_min_seq: Option<i64> = tx
                    .query_row(
                        "SELECT MIN(seq) FROM messages WHERE conv_id = ?1 AND seq > 0",
                        params![conv_id],
                        |row| row.get(0),
                    )
                    .map_err(StoreError::from_sqlite)?;
                upsert_meta_in_tx(
                    &tx,
                    &conv_id,
                    ConvMetaPatch {
                        local_min_seq: Some(new_min_seq.unwrap_or(0)),
                        has_more_older: Some(true),
                        ..Default::default()
                    },
                )?;
            }
        }
    }

    tx.commit().map_err(StoreError::from_sqlite)?;
    if did_delete {
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
    }
    Ok(())
}

fn evict_by_count(conn: &mut Connection, policy: &EvictionPolicy) -> Result<(), StoreError> {
    let tx = conn.transaction().map_err(StoreError::from_sqlite)?;
    let total_before: usize = tx
        .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get::<_, i64>(0))
        .map_err(StoreError::from_sqlite)? as usize;
    if total_before <= policy.max_total {
        tx.commit().map_err(StoreError::from_sqlite)?;
        return Ok(());
    }

    let mut total = total_before;
    let mut conv_counts: HashMap<String, usize> = HashMap::new();
    {
        let mut stmt = tx
            .prepare("SELECT conv_id, COUNT(*) FROM messages GROUP BY conv_id")
            .map_err(StoreError::from_sqlite)?;
        let iter = stmt
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as usize)))
            .map_err(StoreError::from_sqlite)?;
        for item in iter {
            let (cid, cnt) = item.map_err(StoreError::from_sqlite)?;
            conv_counts.insert(cid, cnt);
        }
    }

    // 第一级：单会话超出 keepPerConv 的部分按 (seq ASC, id ASC) 从最老端裁剪，保持最新段连续
    let over_convs: Vec<(String, usize)> = conv_counts
        .iter()
        .filter(|(_, count)| **count > policy.keep_per_conv)
        .map(|(cid, count)| (cid.clone(), *count))
        .collect();

    for (conv_id, count) in over_convs {
        let drop_count = count - policy.keep_per_conv;
        let ids_to_drop: Vec<String> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id FROM messages
                     WHERE conv_id = ?1
                     ORDER BY seq ASC, length(id) ASC, id ASC
                     LIMIT ?2",
                )
                .map_err(StoreError::from_sqlite)?;
            let ids = stmt
                .query_map(params![conv_id, drop_count as i64], |row| row.get(0))
                .map_err(StoreError::from_sqlite)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(StoreError::from_sqlite)?;
            ids
        };

        for id in &ids_to_drop {
            tx.execute(
                "DELETE FROM messages WHERE conv_id = ?1 AND id = ?2",
                params![conv_id, id],
            )
            .map_err(StoreError::from_sqlite)?;
            search::delete_message_index_in_tx(&tx, &conv_id, id)?;
        }
        total = total.saturating_sub(ids_to_drop.len());
        conv_counts.insert(conv_id.clone(), count.saturating_sub(ids_to_drop.len()));

        let new_min_seq: Option<i64> = tx
            .query_row(
                "SELECT MIN(seq) FROM messages WHERE conv_id = ?1 AND seq > 0",
                params![conv_id],
                |row| row.get(0),
            )
            .map_err(StoreError::from_sqlite)?;
        upsert_meta_in_tx(
            &tx,
            &conv_id,
            ConvMetaPatch {
                local_min_seq: Some(new_min_seq.unwrap_or(0)),
                has_more_older: Some(true),
                ..Default::default()
            },
        )?;
    }

    if total <= policy.max_total {
        tx.commit().map_err(StoreError::from_sqlite)?;
        return Ok(());
    }

    // 第二级：总条数仍超出，按 lastAccess 升序整会话清理最久未访问的非活跃会话消息（保留 teamId 与 drafts）
    let mut last_access_map: HashMap<String, i64> = HashMap::new();
    {
        let mut stmt = tx
            .prepare("SELECT conv_id, last_access FROM conv_meta")
            .map_err(StoreError::from_sqlite)?;
        let iter = stmt
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))
            .map_err(StoreError::from_sqlite)?;
        for item in iter {
            let (cid, la) = item.map_err(StoreError::from_sqlite)?;
            last_access_map.insert(cid, la);
        }
    }

    let active: HashSet<&str> = policy.active_conv_ids.iter().map(String::as_str).collect();
    let mut candidates: Vec<(String, usize, i64)> = conv_counts
        .into_iter()
        .filter(|(_, count)| *count > 0)
        .map(|(cid, count)| {
            let la = last_access_map.get(&cid).copied().unwrap_or(0);
            (cid, count, la)
        })
        .collect();
    candidates.sort_by_key(|(_, _, la)| *la);

    for (conv_id, count, _) in candidates {
        if total <= policy.max_total {
            break;
        }
        if active.contains(conv_id.as_str()) {
            continue;
        }
        tx.execute("DELETE FROM messages WHERE conv_id = ?1", params![conv_id])
            .map_err(StoreError::from_sqlite)?;
        search::delete_conv_index_in_tx(&tx, &conv_id)?;
        total = total.saturating_sub(count);
        tx.execute(
            "UPDATE conv_meta
             SET local_min_seq = 0, local_max_seq = 0, has_more_older = 0, legacy_min_id = NULL, local_op_id = NULL, gaps_json = NULL
             WHERE conv_id = ?1",
            params![conv_id],
        )
        .map_err(StoreError::from_sqlite)?;
    }

    tx.commit().map_err(StoreError::from_sqlite)?;
    Ok(())
}

pub(crate) fn clear(conn: &mut Connection, scope: &ClearScope) -> Result<(), StoreError> {
    let tx = conn.transaction().map_err(StoreError::from_sqlite)?;
    if let Some(conv_id) = scope.conv_id.as_deref() {
        tx.execute("DELETE FROM messages WHERE conv_id = ?1", params![conv_id])
            .map_err(StoreError::from_sqlite)?;
        search::delete_conv_index_in_tx(&tx, conv_id)?;
        tx.execute(
            "UPDATE conv_meta
             SET local_min_seq = 0, local_max_seq = 0, has_more_older = 0, legacy_min_id = NULL, local_op_id = NULL, gaps_json = NULL
             WHERE conv_id = ?1",
            params![conv_id],
        )
        .map_err(StoreError::from_sqlite)?;
    } else if scope.all.unwrap_or(false) || scope.kind.as_deref() == Some("messages") {
        tx.execute("DELETE FROM messages", [])
            .map_err(StoreError::from_sqlite)?;
        search::delete_all_index_in_tx(&tx)?;
        tx.execute(
            "UPDATE conv_meta
             SET local_min_seq = 0, local_max_seq = 0, has_more_older = 0, legacy_min_id = NULL, local_op_id = NULL, gaps_json = NULL",
            [],
        )
        .map_err(StoreError::from_sqlite)?;
    }
    tx.commit().map_err(StoreError::from_sqlite)?;
    Ok(())
}

pub(crate) fn stats(conn: &Connection) -> Result<StorageStats, StoreError> {
    let (message_count, estimated_message_bytes): (i64, i64) = conn
        .query_row(
            "SELECT COUNT(*), COALESCE(SUM(LENGTH(CAST(body_json AS BLOB))), 0) FROM messages",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(StoreError::from_sqlite)?;
    let conv_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM conv_meta", [], |row| row.get(0))
        .map_err(StoreError::from_sqlite)?;
    let draft_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM drafts", [], |row| row.get(0))
        .map_err(StoreError::from_sqlite)?;
    Ok(StorageStats {
        message_count: message_count.max(0) as usize,
        conv_count: conv_count.max(0) as usize,
        draft_count: draft_count.max(0) as usize,
        estimated_message_bytes: estimated_message_bytes.max(0) as usize,
    })
}

pub(crate) fn list_conversations(
    conn: &Connection,
) -> Result<Vec<CachedConversationSummary>, StoreError> {
    let mut stmt = conn
        .prepare(
            "SELECT m.conv_id,
                    cm.kind,
                    cm.team_id,
                    COUNT(*) AS msg_count,
                    COALESCE(SUM(LENGTH(CAST(m.body_json AS BLOB))), 0) AS est_bytes,
                    COALESCE(cm.last_access, MAX(m.cached_at), 0) AS last_access,
                    EXISTS(SELECT 1 FROM drafts d WHERE d.conv_id = m.conv_id) AS has_draft
             FROM messages m
             LEFT JOIN conv_meta cm ON cm.conv_id = m.conv_id
             GROUP BY m.conv_id
             ORDER BY est_bytes DESC, last_access DESC",
        )
        .map_err(StoreError::from_sqlite)?;
    let rows = stmt
        .query_map([], |row| {
            Ok(CachedConversationSummary {
                conv_id: row.get(0)?,
                kind: row.get(1)?,
                team_id: row.get(2)?,
                message_count: row.get::<_, i64>(3)?.max(0) as usize,
                estimated_bytes: row.get::<_, i64>(4)?.max(0) as usize,
                last_access: row.get(5)?,
                has_draft: row.get::<_, i64>(6)? != 0,
            })
        })
        .map_err(StoreError::from_sqlite)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(StoreError::from_sqlite)?;
    Ok(rows)
}

/// 清理超过指定截止时间未访问的会话消息缓存，严格保留 drafts 与 team_id 映射。
pub(crate) fn purge_expired_conversations(
    conn: &mut Connection,
    older_than_ms: i64,
    active_conv_ids: &[String],
) -> Result<PurgeExpiredResult, StoreError> {
    let active: HashSet<&str> = active_conv_ids.iter().map(String::as_str).collect();
    let tx = conn.transaction().map_err(StoreError::from_sqlite)?;
    let expired_convs: Vec<(String, usize)> = {
        let mut stmt = tx
            .prepare(
                "SELECT m.conv_id, COUNT(*) AS cnt, COALESCE(cm.last_access, MAX(m.cached_at), 0) AS la
                 FROM messages m
                 LEFT JOIN conv_meta cm ON cm.conv_id = m.conv_id
                 GROUP BY m.conv_id
                 HAVING la < ?1",
            )
            .map_err(StoreError::from_sqlite)?;
        let iter = stmt
            .query_map(params![older_than_ms], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?.max(0) as usize))
            })
            .map_err(StoreError::from_sqlite)?;
        iter.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from_sqlite)?
    };

    let mut cleared_conv_count = 0usize;
    let mut cleared_message_count = 0usize;
    for (conv_id, msg_count) in expired_convs {
        if active.contains(conv_id.as_str()) {
            continue;
        }
        tx.execute("DELETE FROM messages WHERE conv_id = ?1", params![conv_id])
            .map_err(StoreError::from_sqlite)?;
        search::delete_conv_index_in_tx(&tx, &conv_id)?;
        tx.execute(
            "UPDATE conv_meta
             SET local_min_seq = 0, local_max_seq = 0, has_more_older = 0, legacy_min_id = NULL, local_op_id = NULL, gaps_json = NULL
             WHERE conv_id = ?1",
            params![conv_id],
        )
        .map_err(StoreError::from_sqlite)?;
        cleared_conv_count += 1;
        cleared_message_count += msg_count;
    }
    tx.commit().map_err(StoreError::from_sqlite)?;
    Ok(PurgeExpiredResult {
        cleared_conv_count,
        cleared_message_count,
    })
}

pub(crate) fn media_get(
    conn: &Connection,
    hash: &str,
    kind: &str,
) -> Result<Option<MediaEntry>, StoreError> {
    conn.query_row(
        "SELECT hash, kind, mime_type, size, path, last_access, ref_count
         FROM media
         WHERE hash = ?1 AND kind = ?2",
        params![hash, kind],
        |row| {
            Ok(MediaEntry {
                hash: row.get(0)?,
                kind: row.get(1)?,
                mime_type: row.get(2)?,
                size: row.get::<_, i64>(3)?.max(0) as u64,
                path: row.get(4)?,
                last_access: row.get(5)?,
                ref_count: row.get(6)?,
            })
        },
    )
    .optional()
    .map_err(StoreError::from_sqlite)
}

pub(crate) fn media_touch(
    conn: &Connection,
    hash: &str,
    kind: &str,
    accessed_at: i64,
) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE media SET last_access = ?3 WHERE hash = ?1 AND kind = ?2",
        params![hash, kind, accessed_at],
    )
    .map_err(StoreError::from_sqlite)?;
    Ok(())
}

/// 写入或更新媒体缓存记录，并在超出共享全局配额（默认 2 GB）时执行高低水位滞回 LRU 淘汰：
/// 1. 优先淘汰所有类别中 ref_count <= 0 的孤儿记录（按 last_access 升序）；
/// 2. 其次在共享池中按 last_access 升序淘汰 file / video / image；
/// 3. 最后仅在仍高于低水位时才淘汰 thumb / cover（保护列表缩略图与封面流畅体验）。
/// 返回需要从磁盘物理删除的文件路径列表。
pub(crate) fn media_upsert_and_evict(
    conn: &mut Connection,
    entry: &MediaEntry,
    quota_bytes: u64,
    target_bytes: Option<u64>,
) -> Result<Vec<String>, StoreError> {
    let tx = conn.transaction().map_err(StoreError::from_sqlite)?;
    tx.execute(
        "INSERT INTO media (hash, kind, mime_type, size, path, last_access, ref_count)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(hash, kind) DO UPDATE SET
            mime_type = excluded.mime_type,
            size = excluded.size,
            path = excluded.path,
            last_access = excluded.last_access,
            ref_count = MAX(media.ref_count, excluded.ref_count)",
        params![
            entry.hash,
            entry.kind,
            entry.mime_type,
            entry.size as i64,
            entry.path,
            entry.last_access,
            entry.ref_count,
        ],
    )
    .map_err(StoreError::from_sqlite)?;

    let mut total_bytes: u64 = tx
        .query_row("SELECT COALESCE(SUM(size), 0) FROM media", [], |row| {
            row.get::<_, i64>(0)
        })
        .map_err(StoreError::from_sqlite)?
        .max(0) as u64;

    let effective_target = target_bytes
        .map(|t| t.min(quota_bytes))
        .unwrap_or_else(|| default_media_target_bytes(quota_bytes));

    let mut evicted_paths = Vec::new();
    if quota_bytes > 0 && total_bytes > quota_bytes {
        // 共享 2 GB 池淘汰顺序：孤儿(0) -> 大媒体与文件(1: file/video/image) -> 缩略图与封面(2: thumb/cover)；不淘汰刚写入的当前条目
        let candidates: Vec<(String, String, u64, String)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT hash, kind, size, path
                     FROM media
                     WHERE NOT (hash = ?1 AND kind = ?2)
                     ORDER BY
                        CASE WHEN ref_count <= 0 THEN 0
                             WHEN kind IN ('thumb', 'cover') THEN 2
                             ELSE 1
                        END ASC,
                        last_access ASC",
                )
                .map_err(StoreError::from_sqlite)?;
            let iter = stmt
                .query_map(params![entry.hash, entry.kind], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?.max(0) as u64,
                        row.get::<_, String>(3)?,
                    ))
                })
                .map_err(StoreError::from_sqlite)?;
            iter.collect::<Result<Vec<_>, _>>()
                .map_err(StoreError::from_sqlite)?
        };

        for (cand_hash, cand_kind, cand_size, cand_path) in candidates {
            if total_bytes <= effective_target {
                break;
            }
            tx.execute(
                "DELETE FROM media WHERE hash = ?1 AND kind = ?2",
                params![cand_hash, cand_kind],
            )
            .map_err(StoreError::from_sqlite)?;
            total_bytes = total_bytes.saturating_sub(cand_size);
            evicted_paths.push(cand_path);
        }
    }

    tx.commit().map_err(StoreError::from_sqlite)?;
    Ok(evicted_paths)
}

pub(crate) fn media_stats(conn: &Connection) -> Result<MediaStats, StoreError> {
    let mut result = MediaStats::default();
    let mut stmt = conn
        .prepare("SELECT kind, COUNT(*), COALESCE(SUM(size), 0) FROM media GROUP BY kind")
        .map_err(StoreError::from_sqlite)?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?.max(0) as usize,
                row.get::<_, i64>(2)?.max(0) as u64,
            ))
        })
        .map_err(StoreError::from_sqlite)?;

    for item in rows {
        let (kind, count, bytes) = item.map_err(StoreError::from_sqlite)?;
        result.total_count += count;
        result.total_bytes += bytes;
        match kind.as_str() {
            "thumb" => result.thumb = MediaKindStats { count, bytes },
            "image" => result.image = MediaKindStats { count, bytes },
            "cover" => result.cover = MediaKindStats { count, bytes },
            "video" => result.video = MediaKindStats { count, bytes },
            "file" => result.file = MediaKindStats { count, bytes },
            _ => {}
        }
    }
    Ok(result)
}

/// 清理队列中已无任何未撤回消息引用的媒体文件和记录。
pub(crate) fn media_release_pending(
    conn: &mut Connection,
) -> Result<MediaReleaseResult, StoreError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(StoreError::from_sqlite)?;
    let queued = queued_media_hashes(&tx)?;
    if queued.is_empty() {
        tx.commit().map_err(StoreError::from_sqlite)?;
        return Ok(MediaReleaseResult::default());
    }
    let referenced_hashes = referenced_media_hashes(&tx)?;
    let mut result = MediaReleaseResult::default();
    for hash in queued {
        if referenced_hashes.contains(&hash) {
            continue;
        }
        let released = release_media_hash(&tx, &hash)?;
        result.deleted_count += released.deleted_count;
        result.freed_bytes = result.freed_bytes.saturating_add(released.freed_bytes);
    }
    tx.commit().map_err(StoreError::from_sqlite)?;
    Ok(result)
}

fn queued_media_hashes(tx: &rusqlite::Transaction<'_>) -> Result<Vec<String>, StoreError> {
    let mut stmt = tx
        .prepare("SELECT hash FROM media_release_queue ORDER BY queued_at")
        .map_err(StoreError::from_sqlite)?;
    let rows = stmt
        .query_map([], |row| row.get(0))
        .map_err(StoreError::from_sqlite)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(StoreError::from_sqlite)?;
    Ok(rows)
}

fn release_media_hash(
    tx: &rusqlite::Transaction<'_>,
    hash: &str,
) -> Result<MediaReleaseResult, StoreError> {
    let entries = media_entries_for_hash(tx, hash)?;
    if entries.iter().any(|entry| {
        std::fs::remove_file(&entry.path)
            .is_err_and(|error| error.kind() != std::io::ErrorKind::NotFound)
    }) {
        return Ok(MediaReleaseResult::default());
    }
    delete_released_media_rows(tx, hash, entries)
}

fn referenced_media_hashes(tx: &rusqlite::Transaction<'_>) -> Result<HashSet<String>, StoreError> {
    let mut stmt = tx
        .prepare("SELECT body_json, layout_json FROM messages WHERE state != 'recalled'")
        .map_err(StoreError::from_sqlite)?;
    let mut rows = stmt.query([]).map_err(StoreError::from_sqlite)?;
    let mut hashes = HashSet::new();
    while let Some(row) = rows.next().map_err(StoreError::from_sqlite)? {
        let body: String = row.get(0).map_err(StoreError::from_sqlite)?;
        let layout: Option<String> = row.get(1).map_err(StoreError::from_sqlite)?;
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&body) {
            hashes.extend(attachment_hashes(&value));
        }
        if let Some(value) = layout.and_then(|v| serde_json::from_str::<serde_json::Value>(&v).ok())
        {
            hashes.extend(attachment_hashes(&value));
        }
    }
    Ok(hashes)
}

fn delete_released_media_rows(
    tx: &rusqlite::Transaction<'_>,
    hash: &str,
    entries: Vec<MediaEntry>,
) -> Result<MediaReleaseResult, StoreError> {
    let mut result = MediaReleaseResult::default();
    for entry in entries {
        tx.execute(
            "DELETE FROM media WHERE hash = ?1 AND kind = ?2",
            params![hash, entry.kind],
        )
        .map_err(StoreError::from_sqlite)?;
        result.deleted_count += 1;
        result.freed_bytes = result.freed_bytes.saturating_add(entry.size);
    }
    tx.execute("DELETE FROM media_release_queue WHERE hash = ?1", [hash])
        .map_err(StoreError::from_sqlite)?;
    search::cleanup_orphan_media_ocr_in_tx(tx, hash)?;
    Ok(result)
}

fn media_entries_for_hash(
    tx: &rusqlite::Transaction<'_>,
    hash: &str,
) -> Result<Vec<MediaEntry>, StoreError> {
    let mut stmt = tx
        .prepare("SELECT hash, kind, mime_type, size, path, last_access, ref_count FROM media WHERE hash = ?1")
        .map_err(StoreError::from_sqlite)?;
    let rows = stmt
        .query_map([hash], |row| {
            Ok(MediaEntry {
                hash: row.get(0)?,
                kind: row.get(1)?,
                mime_type: row.get(2)?,
                size: row.get::<_, i64>(3)?.max(0) as u64,
                path: row.get(4)?,
                last_access: row.get(5)?,
                ref_count: row.get(6)?,
            })
        })
        .map_err(StoreError::from_sqlite)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(StoreError::from_sqlite)?;
    Ok(rows)
}

fn attachment_hashes(value: &serde_json::Value) -> HashSet<String> {
    const HASH_KEYS: &[&str] = &[
        "blake3",
        "originalBlake3",
        "thumbBlake3",
        "coverBlake3",
        "contentHash",
        "fileHash",
    ];
    fn visit(value: &serde_json::Value, hashes: &mut HashSet<String>) {
        match value {
            serde_json::Value::Object(object) => {
                for (key, value) in object {
                    if HASH_KEYS.contains(&key.as_str()) {
                        if let Some(hash) = value.as_str().filter(|value| {
                            value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
                        }) {
                            hashes.insert(hash.to_ascii_lowercase());
                        }
                    }
                    visit(value, hashes);
                }
            }
            serde_json::Value::Array(values) => {
                values.iter().for_each(|value| visit(value, hashes))
            }
            _ => {}
        }
    }
    let mut hashes = HashSet::new();
    visit(value, &mut hashes);
    hashes
}

pub(crate) fn media_clear(
    conn: &mut Connection,
    kinds: Option<&[String]>,
    older_than_ms: Option<i64>,
    all: bool,
) -> Result<MediaClearDbResult, StoreError> {
    let tx = conn.transaction().map_err(StoreError::from_sqlite)?;
    let kind_filter: Option<HashSet<&str>> = kinds.map(|ks| ks.iter().map(String::as_str).collect());

    let matched: Vec<(String, String, u64, String)> = {
        let mut stmt = tx
            .prepare("SELECT hash, kind, size, path, last_access FROM media")
            .map_err(StoreError::from_sqlite)?;
        let iter = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?.max(0) as u64,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })
            .map_err(StoreError::from_sqlite)?;
        let mut items = Vec::new();
        for row in iter {
            let (hash, kind, size, path, last_access) = row.map_err(StoreError::from_sqlite)?;
            let kind_ok = all
                || kind_filter
                    .as_ref()
                    .is_none_or(|set| set.contains(kind.as_str()));
            let age_ok = older_than_ms.is_none_or(|cutoff| last_access < cutoff);
            if kind_ok && age_ok {
                items.push((hash, kind, size, path));
            }
        }
        items
    };

    let mut deleted_paths = Vec::with_capacity(matched.len());
    let mut freed_bytes = 0u64;
    for (hash, kind, size, path) in matched {
        tx.execute(
            "DELETE FROM media WHERE hash = ?1 AND kind = ?2",
            params![hash, kind],
        )
        .map_err(StoreError::from_sqlite)?;
        freed_bytes += size;
        deleted_paths.push(path);
    }
    let deleted_count = deleted_paths.len();
    tx.commit().map_err(StoreError::from_sqlite)?;
    Ok(MediaClearDbResult {
        deleted_paths,
        deleted_count,
        freed_bytes,
    })
}

fn opt_to_json_str(value: &Option<serde_json::Value>) -> Result<Option<String>, StoreError> {
    match value {
        Some(v) if !v.is_null() => serde_json::to_string(v)
            .map(Some)
            .map_err(|err| StoreError::new("SERIALIZATION_FAILED", err.to_string())),
        _ => Ok(None),
    }
}

pub(crate) fn get_capabilities(conn: &Connection) -> Result<StorageCapabilities, StoreError> {
    let user_version: i32 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(StoreError::from_sqlite)?;
    let mut message_columns = Vec::new();
    let mut stmt = conn
        .prepare("PRAGMA table_info(messages)")
        .map_err(StoreError::from_sqlite)?;
    let mut rows = stmt.query([]).map_err(StoreError::from_sqlite)?;
    while let Some(row) = rows.next().map_err(StoreError::from_sqlite)? {
        let name: String = row.get(1).map_err(StoreError::from_sqlite)?;
        message_columns.push(name);
    }
    if message_columns.is_empty() {
        message_columns = MESSAGE_TABLE_COLUMNS
            .iter()
            .map(|c| (*c).to_string())
            .collect();
    }
    Ok(StorageCapabilities {
        engine: "tauri-sqlite",
        schema_version: user_version,
        contract_revision: crate::bridge::protocol::BRIDGE_CONTRACT_REVISION,
        message_columns,
        features: vec![
            "kv_meta".to_string(),
            "batch_scan".to_string(),
            "migration_rewrite".to_string(),
            "draft_rescue".to_string(),
            "byte_eviction".to_string(),
            "fts5_search".to_string(),
            "offline_ocr".to_string(),
            "reaction_ops".to_string(),
        ],
    })
}

pub(crate) fn get_kv_meta(
    conn: &Connection,
    keys: Option<&[String]>,
) -> Result<HashMap<String, String>, StoreError> {
    let mut result = HashMap::new();
    if let Some(key_list) = keys {
        if key_list.is_empty() {
            return Ok(result);
        }
        let mut stmt = conn
            .prepare("SELECT key, value FROM kv_meta WHERE key = ?1")
            .map_err(StoreError::from_sqlite)?;
        for key in key_list {
            if let Some((k, v)) = stmt
                .query_row(params![key], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .optional()
                .map_err(StoreError::from_sqlite)?
            {
                result.insert(k, v);
            }
        }
        return Ok(result);
    }

    let mut stmt = conn
        .prepare("SELECT key, value FROM kv_meta")
        .map_err(StoreError::from_sqlite)?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(StoreError::from_sqlite)?;
    for row in rows {
        let (k, v) = row.map_err(StoreError::from_sqlite)?;
        result.insert(k, v);
    }
    Ok(result)
}

pub(crate) fn set_kv_meta(
    conn: &mut Connection,
    entries: HashMap<String, Option<String>>,
) -> Result<(), StoreError> {
    if entries.is_empty() {
        return Ok(());
    }
    let now = now_ms();
    let tx = conn.transaction().map_err(StoreError::from_sqlite)?;
    for (key, value) in entries {
        if key.trim().is_empty() {
            continue;
        }
        match value {
            Some(v) => {
                tx.execute(
                    "INSERT INTO kv_meta (key, value, updated_at)
                     VALUES (?1, ?2, ?3)
                     ON CONFLICT(key) DO UPDATE SET
                        value = excluded.value,
                        updated_at = excluded.updated_at",
                    params![key, v, now],
                )
                .map_err(StoreError::from_sqlite)?;
            }
            None => {
                tx.execute("DELETE FROM kv_meta WHERE key = ?1", params![key])
                    .map_err(StoreError::from_sqlite)?;
            }
        }
    }
    tx.commit().map_err(StoreError::from_sqlite)?;
    Ok(())
}

pub(crate) fn scan_messages(
    conn: &Connection,
    cursor: Option<&MessageScanCursor>,
    limit: usize,
) -> Result<MessageScanResult, StoreError> {
    let clamped = limit.clamp(1, MAX_BATCH_SIZE);
    let fetch_limit = (clamped + 1) as i64;

    let mut rows: Vec<StoredMessage> = match cursor.and_then(|c| {
        c.after_conv_id
            .as_deref()
            .zip(c.after_id.as_deref())
    }) {
        Some((after_conv_id, after_id)) => {
            let sql = format!(
                "SELECT {MESSAGE_SELECT_COLUMNS}
                 FROM messages
                 WHERE (conv_id > ?1) OR (conv_id = ?1 AND id > ?2)
                 ORDER BY conv_id ASC, id ASC
                 LIMIT ?3"
            );
            let mut stmt = conn.prepare(&sql).map_err(StoreError::from_sqlite)?;
            let mapped = stmt
                .query_map(
                    params![after_conv_id, after_id, fetch_limit],
                    row_to_stored_message,
                )
                .map_err(StoreError::from_sqlite)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(StoreError::from_sqlite)?;
            mapped
        }
        None => {
            let sql = format!(
                "SELECT {MESSAGE_SELECT_COLUMNS}
                 FROM messages
                 ORDER BY conv_id ASC, id ASC
                 LIMIT ?1"
            );
            let mut stmt = conn.prepare(&sql).map_err(StoreError::from_sqlite)?;
            let mapped = stmt
                .query_map(params![fetch_limit], row_to_stored_message)
                .map_err(StoreError::from_sqlite)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(StoreError::from_sqlite)?;
            mapped
        }
    };

    let has_more = rows.len() > clamped;
    if has_more {
        rows.truncate(clamped);
    }
    let next_cursor = if has_more {
        rows.last().map(|last| MessageScanCursor {
            after_conv_id: Some(last.conv_id.clone()),
            after_id: Some(last.id.clone()),
        })
    } else {
        None
    };

    Ok(MessageScanResult {
        items: rows,
        next_cursor,
    })
}

/// 专用于数据清洗/迁移的原地消息覆写：
/// - 乐观锁校验 `existing.version == expected_version`，避免覆盖并发写入的新版本；
/// - 严格守护撤回终态：已 `recalled` 的消息绝不允许被清洗回非撤回态。
pub(crate) fn rewrite_messages(
    conn: &mut Connection,
    items: Vec<MessageRewriteItem>,
) -> Result<MessageRewriteResult, StoreError> {
    if items.len() > MAX_BATCH_SIZE {
        return Err(StoreError::new(
            "BATCH_LIMIT_EXCEEDED",
            format!(
                "rewriteMessages batch size {} exceeds {}",
                items.len(),
                MAX_BATCH_SIZE
            ),
        ));
    }
    if items.is_empty() {
        return Ok(MessageRewriteResult {
            updated_count: 0,
            skipped_count: 0,
        });
    }

    let mut updated_count = 0usize;
    let mut skipped_count = 0usize;
    let tx = conn.transaction().map_err(StoreError::from_sqlite)?;
    for item in items {
        let Some(existing) = get_single_message_in_tx(&tx, &item.conv_id, &item.id)? else {
            skipped_count += 1;
            continue;
        };
        if existing.version != item.expected_version {
            skipped_count += 1;
            continue;
        }
        if existing.state == "recalled" && item.next.state != "recalled" {
            skipped_count += 1;
            continue;
        }
        let mut sanitized = item.next;
        sanitized.conv_id = item.conv_id;
        sanitized.id = item.id;
        sanitized.version = existing.version;
        put_message_in_tx(&tx, &sanitized)?;
        updated_count += 1;
    }
    tx.commit().map_err(StoreError::from_sqlite)?;
    Ok(MessageRewriteResult {
        updated_count,
        skipped_count,
    })
}

pub(crate) fn list_drafts(conn: &Connection) -> Result<Vec<StoredDraft>, StoreError> {
    let mut stmt = conn
        .prepare(
            "SELECT conv_id, editor_json, plain_text, input_v2_json, quote_json,
                    attachments_json, skill_tags_json, updated_at
             FROM drafts
             ORDER BY updated_at DESC",
        )
        .map_err(StoreError::from_sqlite)?;
    let rows = stmt
        .query_map([], |row| {
            let editor_str: Option<String> = row.get(1)?;
            let input_v2_str: Option<String> = row.get(3)?;
            let quote_str: Option<String> = row.get(4)?;
            let attachments_str: Option<String> = row.get(5)?;
            let skill_tags_str: Option<String> = row.get(6)?;
            Ok(StoredDraft {
                conv_id: row.get(0)?,
                editor_json: editor_str.and_then(|s| serde_json::from_str(&s).ok()),
                plain_text: row.get(2)?,
                input_v2: input_v2_str.and_then(|s| serde_json::from_str(&s).ok()),
                quote: quote_str.and_then(|s| serde_json::from_str(&s).ok()),
                attachments: attachments_str.and_then(|s| serde_json::from_str(&s).ok()),
                skill_tags: skill_tags_str.and_then(|s| serde_json::from_str(&s).ok()),
                updated_at: row.get(7)?,
            })
        })
        .map_err(StoreError::from_sqlite)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(StoreError::from_sqlite)?;
    Ok(rows)
}
