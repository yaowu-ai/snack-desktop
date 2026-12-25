use rusqlite::{Connection, ErrorCode, Transaction, TransactionBehavior};

use super::key::validate_hex_key;

pub(crate) const SCHEMA_VERSION: i32 = 7;

pub(crate) const MESSAGE_TABLE_COLUMNS: &[&str] = &[
    "conv_id",
    "id",
    "seq",
    "version",
    "sender_id",
    "is_mine",
    "message_role",
    "message_type",
    "state",
    "create_time",
    "body_json",
    "layout_json",
    "cached_at",
];

const SCHEMA_V1_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS messages (
    conv_id TEXT NOT NULL,
    id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    version INTEGER NOT NULL DEFAULT 0,
    sender_id TEXT NOT NULL DEFAULT '',
    is_mine INTEGER NOT NULL DEFAULT 0,
    message_role TEXT NOT NULL DEFAULT 'user',
    message_type TEXT NOT NULL DEFAULT 'text',
    state TEXT NOT NULL DEFAULT 'completed',
    create_time TEXT NOT NULL DEFAULT '',
    body_json TEXT NOT NULL,
    layout_json TEXT,
    cached_at INTEGER NOT NULL,
    PRIMARY KEY (conv_id, id)
);
CREATE INDEX IF NOT EXISTS idx_messages_conv_seq ON messages (conv_id, seq);
CREATE INDEX IF NOT EXISTS idx_messages_conv_id ON messages (conv_id, id);
CREATE INDEX IF NOT EXISTS idx_messages_cached_at ON messages (cached_at);

CREATE TABLE IF NOT EXISTS conv_meta (
    conv_id TEXT PRIMARY KEY,
    kind TEXT,
    team_id TEXT UNIQUE,
    local_min_seq INTEGER NOT NULL DEFAULT 0,
    local_max_seq INTEGER NOT NULL DEFAULT 0,
    has_more_older INTEGER NOT NULL DEFAULT 0,
    last_access INTEGER NOT NULL DEFAULT 0,
    last_read_seq INTEGER,
    legacy_min_id TEXT
);
CREATE INDEX IF NOT EXISTS idx_conv_meta_last_access ON conv_meta (last_access);

CREATE TABLE IF NOT EXISTS drafts (
    conv_id TEXT PRIMARY KEY,
    editor_json TEXT,
    plain_text TEXT NOT NULL DEFAULT '',
    input_v2_json TEXT,
    quote_json TEXT,
    attachments_json TEXT,
    skill_tags_json TEXT,
    updated_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_drafts_updated_at ON drafts (updated_at);

CREATE TABLE IF NOT EXISTS recall_editable (
    conv_id TEXT PRIMARY KEY,
    message_id TEXT NOT NULL,
    editor_json TEXT,
    plain_text TEXT NOT NULL DEFAULT '',
    input_v2_json TEXT,
    quote_json TEXT,
    recalled_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_recall_editable_expires_at ON recall_editable (expires_at);
"#;

const SCHEMA_V2_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS media (
    hash TEXT NOT NULL,
    kind TEXT NOT NULL,
    mime_type TEXT NOT NULL DEFAULT '',
    size INTEGER NOT NULL,
    path TEXT NOT NULL,
    last_access INTEGER NOT NULL,
    ref_count INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (hash, kind)
);
CREATE INDEX IF NOT EXISTS idx_media_kind_access ON media (kind, last_access);
"#;

const SCHEMA_V3_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS kv_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);
"#;

const SCHEMA_V4_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS media_release_queue (
    hash TEXT PRIMARY KEY,
    queued_at INTEGER NOT NULL
);
"#;

const SCHEMA_V7_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS message_search_meta (
    doc_id INTEGER PRIMARY KEY AUTOINCREMENT,
    conv_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    seq INTEGER NOT NULL DEFAULT 0,
    conv_kind TEXT NOT NULL DEFAULT '',
    sender_id TEXT NOT NULL DEFAULT '',
    sender_name TEXT NOT NULL DEFAULT '',
    is_mine INTEGER NOT NULL DEFAULT 0,
    message_role TEXT NOT NULL DEFAULT 'user',
    message_type TEXT NOT NULL DEFAULT 'text',
    create_time_ms INTEGER NOT NULL DEFAULT 0,
    has_text INTEGER NOT NULL DEFAULT 0,
    has_image INTEGER NOT NULL DEFAULT 0,
    has_video INTEGER NOT NULL DEFAULT 0,
    has_file INTEGER NOT NULL DEFAULT 0,
    has_link INTEGER NOT NULL DEFAULT 0,
    has_forward INTEGER NOT NULL DEFAULT 0,
    has_card INTEGER NOT NULL DEFAULT 0,
    has_ocr INTEGER NOT NULL DEFAULT 0,
    image_hashes_json TEXT,
    UNIQUE (conv_id, message_id)
);
CREATE INDEX IF NOT EXISTS idx_msm_time ON message_search_meta (create_time_ms DESC, conv_id, message_id);
CREATE INDEX IF NOT EXISTS idx_msm_conv_time ON message_search_meta (conv_id, create_time_ms DESC);
CREATE INDEX IF NOT EXISTS idx_msm_sender_time ON message_search_meta (sender_id, create_time_ms DESC);
CREATE INDEX IF NOT EXISTS idx_msm_image_time ON message_search_meta (has_image, create_time_ms DESC);
CREATE INDEX IF NOT EXISTS idx_msm_file_time ON message_search_meta (has_file, create_time_ms DESC);
CREATE INDEX IF NOT EXISTS idx_msm_link_time ON message_search_meta (has_link, create_time_ms DESC);

CREATE VIRTUAL TABLE IF NOT EXISTS message_search_fts USING fts5(
    content_tokens,
    attachment_tokens,
    link_tokens,
    ocr_tokens,
    sender_tokens,
    tokenize = 'unicode61 remove_diacritics 2'
);

CREATE TABLE IF NOT EXISTS media_ocr (
    hash TEXT PRIMARY KEY,
    status TEXT NOT NULL DEFAULT 'pending',
    ocr_text TEXT NOT NULL DEFAULT '',
    engine TEXT NOT NULL DEFAULT '',
    source_kind TEXT NOT NULL DEFAULT 'image',
    error_code TEXT,
    updated_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_media_ocr_status ON media_ocr (status, updated_at);

CREATE TABLE IF NOT EXISTS message_media_ref (
    hash TEXT NOT NULL,
    conv_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    PRIMARY KEY (hash, conv_id, message_id)
);
CREATE INDEX IF NOT EXISTS idx_mmr_conv_msg ON message_media_ref (conv_id, message_id);
"#;

pub(crate) struct MigrationStep {
    pub(crate) to_version: i32,
    pub(crate) name: &'static str,
    pub(crate) apply: fn(&Transaction<'_>) -> Result<(), rusqlite::Error>,
}

fn migrate_to_v1(tx: &Transaction<'_>) -> Result<(), rusqlite::Error> {
    tx.execute_batch(SCHEMA_V1_SQL)
}

fn migrate_to_v2(tx: &Transaction<'_>) -> Result<(), rusqlite::Error> {
    tx.execute_batch(SCHEMA_V2_SQL)
}

fn migrate_to_v3(tx: &Transaction<'_>) -> Result<(), rusqlite::Error> {
    tx.execute_batch(SCHEMA_V3_SQL)
}

fn migrate_to_v4(tx: &Transaction<'_>) -> Result<(), rusqlite::Error> {
    tx.execute_batch(SCHEMA_V4_SQL)
}

fn migrate_to_v5(tx: &Transaction<'_>) -> Result<(), rusqlite::Error> {
    if !column_exists(tx, "conv_meta", "local_op_id")? {
        tx.execute_batch("ALTER TABLE conv_meta ADD COLUMN local_op_id TEXT;")?;
    }
    Ok(())
}

fn migrate_to_v6(tx: &Transaction<'_>) -> Result<(), rusqlite::Error> {
    if !column_exists(tx, "conv_meta", "gaps_json")? {
        tx.execute_batch("ALTER TABLE conv_meta ADD COLUMN gaps_json TEXT;")?;
    }
    Ok(())
}

fn migrate_to_v7(tx: &Transaction<'_>) -> Result<(), rusqlite::Error> {
    tx.execute_batch(SCHEMA_V7_SQL)
}

pub(crate) const MIGRATIONS: &[MigrationStep] = &[
    MigrationStep {
        to_version: 1,
        name: "v1_core_tables",
        apply: migrate_to_v1,
    },
    MigrationStep {
        to_version: 2,
        name: "v2_media_cache",
        apply: migrate_to_v2,
    },
    MigrationStep {
        to_version: 3,
        name: "v3_kv_meta",
        apply: migrate_to_v3,
    },
    MigrationStep {
        to_version: 4,
        name: "v4_media_release_queue",
        apply: migrate_to_v4,
    },
    MigrationStep {
        to_version: 5,
        name: "v5_conv_meta_local_op_id",
        apply: migrate_to_v5,
    },
    MigrationStep {
        to_version: 6,
        name: "v6_conv_meta_gaps_json",
        apply: migrate_to_v6,
    },
    MigrationStep {
        to_version: 7,
        name: "v7_search_and_ocr",
        apply: migrate_to_v7,
    },
];

/// 检查指定表是否存在（供幂等迁移步骤使用）。
#[allow(dead_code)]
pub(crate) fn table_exists(tx: &Transaction<'_>, table: &str) -> Result<bool, rusqlite::Error> {
    let count: i64 = tx.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [table],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

/// 检查指定表的列是否已存在（供幂等 `ALTER TABLE ADD COLUMN` 使用）。
#[allow(dead_code)]
pub(crate) fn column_exists(
    tx: &Transaction<'_>,
    table: &str,
    column: &str,
) -> Result<bool, rusqlite::Error> {
    let sanitized_table = table.replace('"', "\"\"");
    let sql = format!("PRAGMA table_info(\"{sanitized_table}\")");
    let mut stmt = tx.prepare(&sql)?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name.eq_ignore_ascii_case(column) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[derive(Debug)]
pub(crate) enum SchemaInitError {
    /// 密钥错误、文件头损坏，允许删库重建。
    CorruptOrIncompatible(String),
    /// 客户端降级（user_version > SCHEMA_VERSION），重建前应尝试抢救 drafts。
    SchemaDowngrade(String),
    /// 某一步物理迁移失败（事务已回滚），重建前应尝试抢救 drafts。
    MigrationFailed {
        target_version: i32,
        step: &'static str,
        detail: String,
    },
    /// 临时锁竞争（SQLITE_BUSY / SQLITE_LOCKED）或磁盘满等，严禁删库。
    Transient(String),
}

impl SchemaInitError {
    pub(crate) fn recovery_reason(&self) -> String {
        match self {
            SchemaInitError::CorruptOrIncompatible(reason) => reason.clone(),
            SchemaInitError::SchemaDowngrade(reason) => reason.clone(),
            SchemaInitError::MigrationFailed {
                target_version,
                step,
                detail,
            } => format!("migration v{target_version} ({step}) failed: {detail}"),
            SchemaInitError::Transient(reason) => reason.clone(),
        }
    }
}

pub(crate) fn configure_and_migrate(
    conn: &mut Connection,
    hex_key: &str,
) -> Result<(), SchemaInitError> {
    configure_and_migrate_with_steps(conn, hex_key, MIGRATIONS, SCHEMA_VERSION)
}

pub(crate) fn configure_and_migrate_with_steps(
    conn: &mut Connection,
    hex_key: &str,
    steps: &[MigrationStep],
    target_version: i32,
) -> Result<(), SchemaInitError> {
    if !validate_hex_key(hex_key) {
        return Err(SchemaInitError::CorruptOrIncompatible(
            "invalid hex encryption key".to_string(),
        ));
    }

    // 必须先设置 busy_timeout，避免并发打开时立即报 SQLITE_BUSY；
    // 然后立即应用 SQLCipher 256-bit 原始 hex 密钥。
    conn.execute_batch(&format!(
        "PRAGMA key = \"x'{hex_key}'\";\nPRAGMA busy_timeout = 3000;"
    ))
    .map_err(classify_sqlite_error)?;

    // 探测读取 sqlite_master 以验证密钥和文件头完整性。
    let _master_count: i64 = conn
        .query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get(0))
        .map_err(classify_sqlite_error)?;

    let user_version: i32 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(classify_sqlite_error)?;

    if user_version > target_version {
        return Err(SchemaInitError::SchemaDowngrade(format!(
            "unsupported schema user_version {user_version} > {target_version}"
        )));
    }

    conn.execute_batch(
        "PRAGMA journal_mode = WAL;\nPRAGMA synchronous = NORMAL;\nPRAGMA busy_timeout = 3000;",
    )
    .map_err(classify_sqlite_error)?;

    run_migrations(conn, user_version, steps)
}

pub(crate) fn run_migrations(
    conn: &mut Connection,
    mut current_version: i32,
    steps: &[MigrationStep],
) -> Result<(), SchemaInitError> {
    for step in steps {
        if current_version >= step.to_version {
            continue;
        }
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(classify_sqlite_error)?;
        if let Err(err) = (step.apply)(&tx) {
            return Err(classify_migration_step_error(step, err));
        }
        if let Err(err) = tx.execute_batch(&format!("PRAGMA user_version = {};", step.to_version)) {
            return Err(classify_migration_step_error(step, err));
        }
        if let Err(err) = tx.commit() {
            return Err(classify_migration_step_error(step, err));
        }
        current_version = step.to_version;
    }
    Ok(())
}

fn classify_migration_step_error(step: &MigrationStep, error: rusqlite::Error) -> SchemaInitError {
    if let Some(code) = error.sqlite_error_code() {
        match code {
            ErrorCode::DatabaseBusy
            | ErrorCode::DatabaseLocked
            | ErrorCode::DiskFull
            | ErrorCode::SystemIoFailure => {
                return SchemaInitError::Transient(error.to_string());
            }
            ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt => {
                return SchemaInitError::CorruptOrIncompatible(error.to_string());
            }
            _ => {}
        }
    }
    SchemaInitError::MigrationFailed {
        target_version: step.to_version,
        step: step.name,
        detail: error.to_string(),
    }
}

pub(crate) fn classify_sqlite_error(error: rusqlite::Error) -> SchemaInitError {
    if let Some(code) = error.sqlite_error_code() {
        match code {
            ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt => {
                return SchemaInitError::CorruptOrIncompatible(error.to_string());
            }
            ErrorCode::DatabaseBusy
            | ErrorCode::DatabaseLocked
            | ErrorCode::DiskFull
            | ErrorCode::SystemIoFailure => {
                return SchemaInitError::Transient(error.to_string());
            }
            _ => {}
        }
    }
    SchemaInitError::Transient(error.to_string())
}
