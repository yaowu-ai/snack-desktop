use rusqlite::{Connection, ErrorCode};

use super::key::validate_hex_key;

pub(crate) const SCHEMA_VERSION: i32 = 2;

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

#[derive(Debug)]
pub(crate) enum SchemaInitError {
    /// 密钥错误、文件头损坏或降级（user_version > SCHEMA_VERSION），允许删库重建。
    CorruptOrIncompatible(String),
    /// 临时锁竞争（SQLITE_BUSY / SQLITE_LOCKED）或磁盘满等，严禁删库。
    Transient(String),
}

pub(crate) fn configure_and_migrate(
    conn: &Connection,
    hex_key: &str,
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

    if user_version > SCHEMA_VERSION {
        return Err(SchemaInitError::CorruptOrIncompatible(format!(
            "unsupported schema user_version {user_version} > {SCHEMA_VERSION}"
        )));
    }

    conn.execute_batch(
        "PRAGMA journal_mode = WAL;\nPRAGMA synchronous = NORMAL;\nPRAGMA busy_timeout = 3000;",
    )
    .map_err(classify_sqlite_error)?;

    if user_version < 1 {
        conn.execute_batch(SCHEMA_V1_SQL)
            .map_err(classify_sqlite_error)?;
    }
    if user_version < 2 {
        conn.execute_batch(SCHEMA_V2_SQL)
            .map_err(classify_sqlite_error)?;
    }
    if user_version < SCHEMA_VERSION {
        conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))
            .map_err(classify_sqlite_error)?;
    }

    Ok(())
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
