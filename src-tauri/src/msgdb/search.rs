use std::collections::{HashMap, HashSet};

use chrono::DateTime;
use rusqlite::{params, types::Value as SqlValue, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};

use super::store::{
    now_ms, row_to_stored_message, StoreError, StoredMessage, MESSAGE_SELECT_COLUMNS,
};

const MAX_SEARCH_LIMIT: usize = 50;
const DEFAULT_SEARCH_LIMIT: usize = 20;
const GROUPED_SCAN_LIMIT: usize = 200;
const SNIPPET_RADIUS_CHARS: usize = 28;
const MAX_SNIPPET_CHARS: usize = 140;
const SEARCH_INDEX_VERSION_KEY: &str = "search.index_version";
const SEARCH_INDEX_VERSION_VALUE: &str = "7";
const SEARCH_FTS_VERSION_KEY: &str = "search.fts_index_version";
const SEARCH_FTS_VERSION_VALUE: &str = "8";
const SEARCH_FTS_REBUILDING_VALUE: &str = "8-rebuilding";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MessageSearchCursor {
    pub(crate) create_time_ms: i64,
    pub(crate) conv_id: String,
    pub(crate) id: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LocalMessageSearchQuery {
    #[serde(default)]
    pub(crate) keyword: Option<String>,
    #[serde(default)]
    pub(crate) conv_id: Option<String>,
    #[serde(default)]
    pub(crate) conv_kinds: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) sender_ids: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) sender_role: Option<String>,
    #[serde(default)]
    pub(crate) categories: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) include_ocr: Option<bool>,
    #[serde(default)]
    pub(crate) date_from_ms: Option<i64>,
    #[serde(default)]
    pub(crate) date_to_ms: Option<i64>,
    #[serde(default)]
    pub(crate) group_by_conversation: Option<bool>,
    #[serde(default)]
    pub(crate) cursor: Option<MessageSearchCursor>,
    #[serde(default)]
    pub(crate) limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MessageSearchHit {
    pub(crate) conv_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) conv_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) team_id: Option<String>,
    pub(crate) message_id: String,
    pub(crate) seq: i64,
    pub(crate) sender_id: String,
    pub(crate) sender_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) sender_avatar: Option<String>,
    pub(crate) is_mine: bool,
    pub(crate) message_role: String,
    pub(crate) message_type: String,
    pub(crate) create_time: String,
    pub(crate) create_time_ms: i64,
    pub(crate) content: String,
    pub(crate) snippet: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) ocr_snippet: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) matched_ocr_attachment_hash: Option<String>,
    pub(crate) match_sources: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) attachments: Option<Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) links: Option<Vec<String>>,
    pub(crate) source: &'static str,
    pub(crate) is_blocked_by_viewer: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConversationSearchGroup {
    pub(crate) conv_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) conv_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) team_id: Option<String>,
    pub(crate) hit_count: usize,
    pub(crate) latest_hit: MessageSearchHit,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LocalMessageSearchResult {
    pub(crate) hits: Vec<MessageSearchHit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) groups: Option<Vec<ConversationSearchGroup>>,
    pub(crate) total: usize,
    pub(crate) has_more: bool,
    pub(crate) next_cursor: Option<MessageSearchCursor>,
    pub(crate) source: &'static str,
    pub(crate) local_incomplete: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SearchIndexStatus {
    pub(crate) indexed_count: usize,
    pub(crate) total_count: usize,
    pub(crate) ocr_pending_count: usize,
    pub(crate) ocr_done_count: usize,
    pub(crate) ocr_supported: bool,
    pub(crate) engine: &'static str,
}

#[derive(Debug, Clone)]
pub(crate) struct ExtractedSearchFields {
    pub(crate) sender_id: String,
    pub(crate) sender_name: String,
    pub(crate) sender_avatar: Option<String>,
    pub(crate) create_time_ms: i64,
    pub(crate) content: String,
    pub(crate) forward_text: String,
    pub(crate) card_text: String,
    pub(crate) attachments: Vec<serde_json::Value>,
    pub(crate) attachment_names: Vec<String>,
    pub(crate) links: Vec<String>,
    pub(crate) image_hashes: Vec<String>,
    pub(crate) has_text: bool,
    pub(crate) has_image: bool,
    pub(crate) has_video: bool,
    pub(crate) has_file: bool,
    pub(crate) has_link: bool,
    pub(crate) has_forward: bool,
    pub(crate) has_card: bool,
    pub(crate) is_blocked_by_viewer: bool,
}

pub(crate) fn is_cjk_char(ch: char) -> bool {
    let code = ch as u32;
    (0x3400..=0x4DBF).contains(&code)
        || (0x4E00..=0x9FFF).contains(&code)
        || (0xF900..=0xFAFF).contains(&code)
        || (0x3040..=0x30FF).contains(&code)
        || (0xAC00..=0xD7AF).contains(&code)
        || (0x20000..=0x2A6DF).contains(&code)
}

/// 与 Web / App 完全一致的 CJK 单字空格分词器：
/// - 每个 CJK 字符拆为独立 token；
/// - 连续 ASCII 字母/数字/下划线保留为小写完整词；
/// - 其余标点与空白归一化为分隔符。
pub(crate) fn tokenize_for_cjk_search(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    let mut tokens: Vec<String> = Vec::new();
    let mut ascii_buf = String::new();

    for ch in input.chars() {
        if is_cjk_char(ch) {
            if !ascii_buf.is_empty() {
                tokens.push(ascii_buf.to_ascii_lowercase());
                ascii_buf.clear();
            }
            tokens.push(ch.to_string());
        } else if ch.is_ascii_alphanumeric() || ch == '_' {
            ascii_buf.push(ch);
        } else if !ascii_buf.is_empty() {
            tokens.push(ascii_buf.to_ascii_lowercase());
            ascii_buf.clear();
        }
    }
    if !ascii_buf.is_empty() {
        tokens.push(ascii_buf.to_ascii_lowercase());
    }
    tokens.join(" ")
}

pub(crate) fn extract_query_terms(keyword: Option<&str>) -> Vec<String> {
    let Some(raw) = keyword else {
        return Vec::new();
    };
    raw.split_whitespace()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}

pub(crate) fn build_fts5_match_query(keyword: Option<&str>, include_ocr: bool) -> Option<String> {
    let terms = extract_query_terms(keyword);
    if terms.is_empty() {
        return None;
    }
    let mut clauses: Vec<String> = Vec::new();
    for term in terms {
        let tokenized = tokenize_for_cjk_search(&term);
        if tokenized.is_empty() {
            continue;
        }
        let parts: Vec<&str> = tokenized.split(' ').filter(|s| !s.is_empty()).collect();
        if parts.is_empty() {
            continue;
        }
        let has_cjk = parts.iter().any(|p| p.chars().any(is_cjk_char));
        if parts.len() == 1 && !has_cjk {
            let escaped = parts[0].replace('"', "\"\"");
            clauses.push(format!("\"{escaped}\"*"));
        } else {
            let escaped = parts.join(" ").replace('"', "\"\"");
            clauses.push(format!("\"{escaped}\""));
        }
    }
    if clauses.is_empty() {
        return None;
    }
    let joined = clauses.join(" AND ");
    if include_ocr {
        Some(joined)
    } else {
        Some(format!(
            "{{content_tokens attachment_tokens link_tokens sender_tokens}} : ({joined})"
        ))
    }
}

pub(crate) fn parse_create_time_ms(create_time: &str, fallback_ms: i64) -> i64 {
    let trimmed = create_time.trim();
    if trimmed.is_empty() {
        return fallback_ms;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return dt.timestamp_millis();
    }
    if let Ok(ms) = trimmed.parse::<i64>() {
        return ms;
    }
    fallback_ms
}

fn is_valid_blake3_hex(val: &str) -> bool {
    val.len() == 64 && val.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_image_attachment(att: &serde_json::Value) -> bool {
    if att.get("image").is_some_and(|v| v.is_object()) {
        return true;
    }
    if att
        .get("mimeType")
        .and_then(|v| v.as_str())
        .is_some_and(|m| m.to_ascii_lowercase().starts_with("image/"))
    {
        return true;
    }
    let name = att
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        name.rsplit('.').next(),
        Some("avif" | "bmp" | "gif" | "heic" | "heif" | "jpeg" | "jpg" | "png" | "svg" | "webp")
    )
}

fn is_video_attachment(att: &serde_json::Value) -> bool {
    if att.get("video").is_some_and(|v| v.is_object()) {
        return true;
    }
    if att
        .get("mimeType")
        .and_then(|v| v.as_str())
        .is_some_and(|m| m.to_ascii_lowercase().starts_with("video/"))
    {
        return true;
    }
    let name = att
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        name.rsplit('.').next(),
        Some("mp4" | "mov" | "m4v" | "webm" | "avi" | "mkv" | "flv" | "wmv")
    )
}

fn is_file_attachment(att: &serde_json::Value) -> bool {
    !is_image_attachment(att) && !is_video_attachment(att)
}

fn extract_image_hashes_from_attachment(att: &serde_json::Value, out: &mut Vec<String>) {
    if !is_image_attachment(att) {
        return;
    }
    let candidates = [
        att.get("blake3"),
        att.get("originalBlake3"),
        att.get("thumbBlake3"),
        att.get("contentHash"),
        att.get("fileHash"),
        att.get("image").and_then(|v| v.get("blake3")),
        att.get("image").and_then(|v| v.get("originalBlake3")),
        att.get("image").and_then(|v| v.get("thumbBlake3")),
        att.get("image").and_then(|v| v.get("thumbnail")).and_then(|v| v.get("blake3")),
        att.get("image").and_then(|v| v.get("original")).and_then(|v| v.get("blake3")),
    ];
    for candidate in candidates.into_iter().flatten() {
        if let Some(raw) = candidate.as_str() {
            if is_valid_blake3_hex(raw) {
                let lower = raw.to_ascii_lowercase();
                if !out.contains(&lower) {
                    out.push(lower);
                }
            }
        }
    }
}

fn extract_links_from_text(text: &str) -> Vec<String> {
    let mut links: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut cursor = 0usize;
    let bytes = text.as_bytes();
    while cursor < bytes.len() {
        let rest = &text[cursor..];
        let found = rest
            .find("https://")
            .into_iter()
            .chain(rest.find("http://"))
            .min();
        let Some(rel_start) = found else {
            break;
        };
        let start = cursor + rel_start;
        let slice = &text[start..];
        let end_rel = slice
            .find(|c: char| {
                c.is_whitespace()
                    || matches!(c, '<' | '>' | '"' | '\'' | '`')
                    || ('\u{3000}'..='\u{303F}').contains(&c)
                    || ('\u{FF00}'..='\u{FFEF}').contains(&c)
            })
            .unwrap_or(slice.len());
        let raw_url = &slice[..end_rel];
        let cleaned = raw_url.trim_end_matches(|c: char| matches!(c, ')' | ',' | '.' | ';' | '!' | '?'));
        if cleaned.len() > 8 && seen.insert(cleaned.to_string()) {
            links.push(cleaned.to_string());
        }
        cursor = start + end_rel.max(1);
    }
    links
}

fn extract_forward_text(metadata: Option<&serde_json::Value>) -> String {
    let Some(meta) = metadata.and_then(|v| v.as_object()) else {
        return String::new();
    };
    let forward = meta
        .get("combinedForward")
        .or_else(|| meta.get("forward"))
        .and_then(|v| v.as_object());
    let Some(forward) = forward else {
        return String::new();
    };
    let mut parts: Vec<String> = Vec::new();
    if let Some(title) = forward.get("title").and_then(|v| v.as_str()) {
        if !title.trim().is_empty() {
            parts.push(title.trim().to_string());
        }
    }
    fn walk_sources(val: Option<&serde_json::Value>, out: &mut Vec<String>) {
        let Some(arr) = val.and_then(|v| v.as_array()) else {
            return;
        };
        for item in arr {
            if let Some(name) = item
                .get("senderUser")
                .and_then(|s| s.get("name"))
                .and_then(|v| v.as_str())
            {
                if !name.trim().is_empty() {
                    out.push(name.trim().to_string());
                }
            }
            if let Some(content) = item.get("content").and_then(|v| v.as_str()) {
                if !content.trim().is_empty() {
                    out.push(content.trim().to_string());
                }
            }
            if let Some(atts) = item.get("attachments").and_then(|v| v.as_array()) {
                for att in atts {
                    if !is_file_attachment(att) {
                        continue;
                    }
                    if let Some(name) = att.get("name").and_then(|v| v.as_str()) {
                        if !name.trim().is_empty() {
                            out.push(name.trim().to_string());
                        }
                    }
                }
            }
            walk_sources(
                item.get("nestedForward")
                    .and_then(|nf| nf.get("sourceMessages")),
                out,
            );
        }
    }
    walk_sources(forward.get("sourceMessages"), &mut parts);
    parts.join(" ")
}

fn extract_card_text(metadata: Option<&serde_json::Value>) -> String {
    let Some(meta) = metadata.and_then(|v| v.as_object()) else {
        return String::new();
    };
    let card = meta
        .get("appMessageCard")
        .or_else(|| meta.get("card"))
        .and_then(|v| v.as_object());
    let Some(card) = card else {
        return String::new();
    };
    let mut parts: Vec<String> = Vec::new();
    for key in ["title", "url"] {
        if let Some(val) = card.get(key).and_then(|v| v.as_str()) {
            if !val.trim().is_empty() {
                parts.push(val.trim().to_string());
            }
        }
    }
    parts.join(" ")
}

pub(crate) fn extract_message_fields(msg: &StoredMessage) -> ExtractedSearchFields {
    let body_obj = msg.body.as_object();
    let metadata = msg
        .metadata
        .as_ref()
        .or_else(|| body_obj.and_then(|o| o.get("metadata")));
    let content = body_obj
        .and_then(|o| o.get("content"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let is_blocked_by_viewer = body_obj
        .and_then(|o| o.get("isBlockedByViewer"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let sender_obj = body_obj
        .and_then(|o| o.get("sender").or_else(|| o.get("senderUser")))
        .and_then(|v| v.as_object());
    let sender_id = if !msg.sender_id.is_empty() {
        msg.sender_id.clone()
    } else {
        sender_obj
            .and_then(|o| o.get("id"))
            .and_then(|v| v.as_str())
            .or_else(|| {
                body_obj
                    .and_then(|o| o.get("userId"))
                    .and_then(|v| v.as_str())
            })
            .unwrap_or("")
            .to_string()
    };
    let raw_sender_name = sender_obj
        .and_then(|o| o.get("name"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    let sender_name = if !raw_sender_name.is_empty() {
        raw_sender_name.to_string()
    } else if msg.message_role == "assistant" {
        "AI".to_string()
    } else if msg.message_role == "system" {
        "系统".to_string()
    } else {
        String::new()
    };
    let sender_avatar = sender_obj
        .and_then(|o| o.get("avatar"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let attachments: Vec<serde_json::Value> = body_obj
        .and_then(|o| o.get("attachments"))
        .or_else(|| metadata.and_then(|m| m.get("attachments")))
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter(|v| v.is_object()).cloned().collect())
        .unwrap_or_default();
    let attachment_names: Vec<String> = attachments
        .iter()
        .filter(|att| is_file_attachment(att))
        .filter_map(|att| att.get("name").and_then(|v| v.as_str()))
        .filter(|name| !name.is_empty())
        .map(ToString::to_string)
        .collect();

    let mut image_hashes: Vec<String> = Vec::new();
    for att in &attachments {
        extract_image_hashes_from_attachment(att, &mut image_hashes);
    }

    let forward_text = extract_forward_text(metadata);
    let card_text = extract_card_text(metadata);
    let links = extract_links_from_text(&format!("{content}\n{forward_text}"));

    let has_text = !content.trim().is_empty();
    let has_image = attachments.iter().any(is_image_attachment) || msg.message_type == "image";
    let has_video = attachments.iter().any(is_video_attachment) || msg.message_type == "video";
    let has_file = attachments.iter().any(is_file_attachment) || msg.message_type == "file";
    let has_link = !links.is_empty();
    let has_forward = !forward_text.is_empty() || msg.message_type == "combined_forward";
    let has_card = !card_text.is_empty() || msg.message_type == "app_message_card";

    ExtractedSearchFields {
        sender_id,
        sender_name,
        sender_avatar,
        create_time_ms: parse_create_time_ms(&msg.create_time, msg.cached_at),
        content,
        forward_text,
        card_text,
        attachments,
        attachment_names,
        links,
        image_hashes,
        has_text,
        has_image,
        has_video,
        has_file,
        has_link,
        has_forward,
        has_card,
        is_blocked_by_viewer,
    }
}

fn load_ocr_texts_for_hashes_in_tx(
    tx: &Transaction<'_>,
    hashes: &[String],
) -> Result<Vec<(String, String)>, StoreError> {
    let mut results = Vec::new();
    for hash in hashes {
        let text: Option<String> = tx
            .query_row(
                "SELECT ocr_text FROM media_ocr WHERE hash = ?1 AND status = 'done' AND ocr_text != ''",
                params![hash],
                |row| row.get(0),
            )
            .optional()
            .map_err(StoreError::from_sqlite)?;
        if let Some(t) = text {
            results.push((hash.clone(), t));
        }
    }
    Ok(results)
}

fn load_ocr_texts_for_hashes_conn(
    conn: &Connection,
    hashes: &[String],
) -> Result<Vec<(String, String)>, StoreError> {
    let mut results = Vec::new();
    for hash in hashes {
        let text: Option<String> = conn
            .query_row(
                "SELECT ocr_text FROM media_ocr WHERE hash = ?1 AND status = 'done' AND ocr_text != ''",
                params![hash],
                |row| row.get(0),
            )
            .optional()
            .map_err(StoreError::from_sqlite)?;
        if let Some(t) = text {
            results.push((hash.clone(), t));
        }
    }
    Ok(results)
}

pub(crate) fn delete_message_index_in_tx(
    tx: &Transaction<'_>,
    conv_id: &str,
    message_id: &str,
) -> Result<(), StoreError> {
    let doc_id: Option<i64> = tx
        .query_row(
            "SELECT doc_id FROM message_search_meta WHERE conv_id = ?1 AND message_id = ?2",
            params![conv_id, message_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(StoreError::from_sqlite)?;
    if let Some(doc_id) = doc_id {
        tx.execute(
            "DELETE FROM message_search_fts WHERE rowid = ?1",
            params![doc_id],
        )
        .map_err(StoreError::from_sqlite)?;
        tx.execute(
            "DELETE FROM message_search_meta WHERE doc_id = ?1",
            params![doc_id],
        )
        .map_err(StoreError::from_sqlite)?;
    }
    tx.execute(
        "DELETE FROM message_media_ref WHERE conv_id = ?1 AND message_id = ?2",
        params![conv_id, message_id],
    )
    .map_err(StoreError::from_sqlite)?;
    Ok(())
}

pub(crate) fn delete_conv_index_in_tx(
    tx: &Transaction<'_>,
    conv_id: &str,
) -> Result<(), StoreError> {
    tx.execute(
        "DELETE FROM message_search_fts WHERE rowid IN (SELECT doc_id FROM message_search_meta WHERE conv_id = ?1)",
        params![conv_id],
    )
    .map_err(StoreError::from_sqlite)?;
    tx.execute(
        "DELETE FROM message_search_meta WHERE conv_id = ?1",
        params![conv_id],
    )
    .map_err(StoreError::from_sqlite)?;
    tx.execute(
        "DELETE FROM message_media_ref WHERE conv_id = ?1",
        params![conv_id],
    )
    .map_err(StoreError::from_sqlite)?;
    Ok(())
}

pub(crate) fn delete_all_index_in_tx(tx: &Transaction<'_>) -> Result<(), StoreError> {
    tx.execute("DELETE FROM message_search_fts", [])
        .map_err(StoreError::from_sqlite)?;
    tx.execute("DELETE FROM message_search_meta", [])
        .map_err(StoreError::from_sqlite)?;
    tx.execute("DELETE FROM message_media_ref", [])
        .map_err(StoreError::from_sqlite)?;
    Ok(())
}

pub(crate) fn delete_conv_seq_from_index_in_tx(
    tx: &Transaction<'_>,
    conv_id: &str,
    min_seq: i64,
) -> Result<(), StoreError> {
    tx.execute(
        "DELETE FROM message_search_fts WHERE rowid IN (
            SELECT doc_id FROM message_search_meta WHERE conv_id = ?1 AND seq >= ?2
        )",
        params![conv_id, min_seq],
    )
    .map_err(StoreError::from_sqlite)?;
    tx.execute(
        "DELETE FROM message_media_ref WHERE conv_id = ?1 AND message_id IN (
            SELECT message_id FROM message_search_meta WHERE conv_id = ?1 AND seq >= ?2
        )",
        params![conv_id, min_seq],
    )
    .map_err(StoreError::from_sqlite)?;
    tx.execute(
        "DELETE FROM message_search_meta WHERE conv_id = ?1 AND seq >= ?2",
        params![conv_id, min_seq],
    )
    .map_err(StoreError::from_sqlite)?;
    Ok(())
}

pub(crate) fn update_conv_kind_in_tx(
    tx: &Transaction<'_>,
    conv_id: &str,
    kind: &str,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE message_search_meta SET conv_kind = ?2 WHERE conv_id = ?1",
        params![conv_id, kind],
    )
    .map_err(StoreError::from_sqlite)?;
    Ok(())
}

pub(crate) fn upsert_message_index_in_tx(
    tx: &Transaction<'_>,
    msg: &StoredMessage,
) -> Result<(), StoreError> {
    delete_message_index_in_tx(tx, &msg.conv_id, &msg.id)?;

    if matches!(msg.state.as_str(), "recalled" | "streaming" | "draft") {
        return Ok(());
    }
    let fields = extract_message_fields(msg);
    if fields.is_blocked_by_viewer {
        return Ok(());
    }

    let conv_kind: String = tx
        .query_row(
            "SELECT COALESCE(kind, '') FROM conv_meta WHERE conv_id = ?1",
            params![msg.conv_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(StoreError::from_sqlite)?
        .unwrap_or_default();

    let ocr_entries = load_ocr_texts_for_hashes_in_tx(tx, &fields.image_hashes)?;
    let ocr_joined = ocr_entries
        .iter()
        .map(|(_, text)| text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let has_ocr = !ocr_joined.trim().is_empty();

    let image_hashes_json = if fields.image_hashes.is_empty() {
        None
    } else {
        serde_json::to_string(&fields.image_hashes).ok()
    };

    tx.execute(
        "INSERT INTO message_search_meta (
            conv_id, message_id, seq, conv_kind, sender_id, sender_name,
            is_mine, message_role, message_type, create_time_ms,
            has_text, has_image, has_video, has_file, has_link, has_forward, has_card, has_ocr,
            image_hashes_json
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
        params![
            msg.conv_id,
            msg.id,
            msg.seq,
            conv_kind,
            fields.sender_id,
            fields.sender_name,
            if msg.is_mine { 1i64 } else { 0i64 },
            msg.message_role,
            msg.message_type,
            fields.create_time_ms,
            i64::from(fields.has_text),
            i64::from(fields.has_image),
            i64::from(fields.has_video),
            i64::from(fields.has_file),
            i64::from(fields.has_link),
            i64::from(fields.has_forward),
            i64::from(fields.has_card),
            i64::from(has_ocr),
            image_hashes_json,
        ],
    )
    .map_err(StoreError::from_sqlite)?;

    let doc_id = tx.last_insert_rowid();
    let content_raw = format!("{}\n{}\n{}", fields.content, fields.forward_text, fields.card_text);
    let content_tokens = tokenize_for_cjk_search(&content_raw);
    let attachment_tokens = tokenize_for_cjk_search(&fields.attachment_names.join(" "));
    let link_tokens = tokenize_for_cjk_search(&fields.links.join(" "));
    let ocr_tokens = tokenize_for_cjk_search(&ocr_joined);
    let sender_tokens = tokenize_for_cjk_search(&fields.sender_name);

    tx.execute(
        "INSERT INTO message_search_fts (
            rowid, content_tokens, attachment_tokens, link_tokens, ocr_tokens, sender_tokens
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            doc_id,
            content_tokens,
            attachment_tokens,
            link_tokens,
            ocr_tokens,
            sender_tokens,
        ],
    )
    .map_err(StoreError::from_sqlite)?;

    for hash in &fields.image_hashes {
        tx.execute(
            "INSERT OR IGNORE INTO message_media_ref (hash, conv_id, message_id) VALUES (?1, ?2, ?3)",
            params![hash, msg.conv_id, msg.id],
        )
        .map_err(StoreError::from_sqlite)?;
    }

    Ok(())
}

/// 针对从 v6 升级到 v7 的存量消息，分批将尚未建索引的消息回建到 `message_search_meta` + `message_search_fts`。
pub(crate) fn backfill_search_index_batch(
    conn: &mut Connection,
    batch_size: usize,
) -> Result<usize, StoreError> {
    let limit = batch_size.clamp(1, 500) as i64;
    let sql = format!(
        "SELECT {MESSAGE_SELECT_COLUMNS}
         FROM messages m
         WHERE m.state NOT IN ('recalled', 'streaming', 'draft')
           AND NOT EXISTS (
               SELECT 1 FROM message_search_meta s
               WHERE s.conv_id = m.conv_id AND s.message_id = m.id
           )
         LIMIT ?1"
    );
    let pending: Vec<StoredMessage> = {
        let mut stmt = conn.prepare(&sql).map_err(StoreError::from_sqlite)?;
        let rows = stmt
            .query_map(params![limit], row_to_stored_message)
            .map_err(StoreError::from_sqlite)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from_sqlite)?;
        rows
    };

    let tx = conn.transaction().map_err(StoreError::from_sqlite)?;
    let count = pending.len();
    for msg in &pending {
        upsert_message_index_in_tx(&tx, msg)?;
    }
    if count < limit as usize {
        tx.execute(
            "INSERT OR REPLACE INTO kv_meta (key, value, updated_at) VALUES (?1, ?2, ?3)",
            params![SEARCH_INDEX_VERSION_KEY, SEARCH_INDEX_VERSION_VALUE, now_ms()],
        )
        .map_err(StoreError::from_sqlite)?;
    }
    tx.commit().map_err(StoreError::from_sqlite)?;
    Ok(count)
}

/// 针对 FTS5 索引规则升级（如 v8 去除图片/视频文件名），分批补建缺失的 `message_search_fts` 行。
pub(crate) fn backfill_missing_fts_batch(
    conn: &mut Connection,
    batch_size: usize,
) -> Result<usize, StoreError> {
    let limit = batch_size.clamp(1, 500) as i64;
    let sql = "SELECT msg.conv_id, msg.id, msg.seq, msg.version, msg.sender_id, msg.is_mine,
                      msg.message_role, msg.message_type, msg.state, msg.create_time,
                      msg.body_json, msg.layout_json, msg.cached_at,
                      s.doc_id
               FROM message_search_meta s
               INNER JOIN messages msg ON msg.conv_id = s.conv_id AND msg.id = s.message_id
               WHERE NOT EXISTS (
                   SELECT 1 FROM message_search_fts f WHERE f.rowid = s.doc_id
               )
               LIMIT ?1";
    let pending: Vec<(StoredMessage, i64)> = {
        let mut stmt = conn.prepare(sql).map_err(StoreError::from_sqlite)?;
        let rows = stmt
            .query_map(params![limit], |row| {
                let stored = row_to_stored_message(row)?;
                let doc_id: i64 = row.get(13)?;
                Ok((stored, doc_id))
            })
            .map_err(StoreError::from_sqlite)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from_sqlite)?;
        rows
    };

    let tx = conn.transaction().map_err(StoreError::from_sqlite)?;
    let count = pending.len();
    for (msg, doc_id) in &pending {
        let fields = extract_message_fields(msg);
        let ocr_entries = load_ocr_texts_for_hashes_in_tx(&tx, &fields.image_hashes)?;
        let ocr_joined = ocr_entries
            .iter()
            .map(|(_, text)| text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let has_ocr = !ocr_joined.trim().is_empty();
        let content_raw = format!(
            "{}\n{}\n{}",
            fields.content, fields.forward_text, fields.card_text
        );
        let content_tokens = tokenize_for_cjk_search(&content_raw);
        let attachment_tokens = tokenize_for_cjk_search(&fields.attachment_names.join(" "));
        let link_tokens = tokenize_for_cjk_search(&fields.links.join(" "));
        let ocr_tokens = tokenize_for_cjk_search(&ocr_joined);
        let sender_tokens = tokenize_for_cjk_search(&fields.sender_name);

        tx.execute(
            "DELETE FROM message_search_fts WHERE rowid = ?1",
            params![doc_id],
        )
        .map_err(StoreError::from_sqlite)?;
        tx.execute(
            "INSERT INTO message_search_fts (
                rowid, content_tokens, attachment_tokens, link_tokens, ocr_tokens, sender_tokens
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                doc_id,
                content_tokens,
                attachment_tokens,
                link_tokens,
                ocr_tokens,
                sender_tokens,
            ],
        )
        .map_err(StoreError::from_sqlite)?;
        tx.execute(
            "UPDATE message_search_meta SET has_ocr = ?2 WHERE doc_id = ?1",
            params![doc_id, i64::from(has_ocr)],
        )
        .map_err(StoreError::from_sqlite)?;
    }
    if count < limit as usize {
        tx.execute(
            "INSERT OR REPLACE INTO kv_meta (key, value, updated_at) VALUES (?1, ?2, ?3)",
            params![SEARCH_FTS_VERSION_KEY, SEARCH_FTS_VERSION_VALUE, now_ms()],
        )
        .map_err(StoreError::from_sqlite)?;
    }
    tx.commit().map_err(StoreError::from_sqlite)?;
    Ok(count)
}

pub(crate) fn ensure_index_ready(conn: &mut Connection) -> Result<(), StoreError> {
    let current: Option<String> = conn
        .query_row(
            "SELECT value FROM kv_meta WHERE key = ?1",
            params![SEARCH_INDEX_VERSION_KEY],
            |row| row.get(0),
        )
        .optional()
        .map_err(StoreError::from_sqlite)?;
    if current.as_deref() != Some(SEARCH_INDEX_VERSION_VALUE) {
        for _ in 0..10 {
            let processed = backfill_search_index_batch(conn, 200)?;
            if processed < 200 {
                break;
            }
        }
    }

    let fts_current: Option<String> = conn
        .query_row(
            "SELECT value FROM kv_meta WHERE key = ?1",
            params![SEARCH_FTS_VERSION_KEY],
            |row| row.get(0),
        )
        .optional()
        .map_err(StoreError::from_sqlite)?;
    if fts_current.as_deref() != Some(SEARCH_FTS_VERSION_VALUE) {
        if fts_current.as_deref() != Some(SEARCH_FTS_REBUILDING_VALUE) {
            let tx = conn.transaction().map_err(StoreError::from_sqlite)?;
            tx.execute(
                "DELETE FROM message_search_fts
                 WHERE rowid IN (
                     SELECT doc_id FROM message_search_meta
                     WHERE has_image = 1 OR has_video = 1 OR has_forward = 1
                 )",
                [],
            )
            .map_err(StoreError::from_sqlite)?;
            tx.execute(
                "INSERT OR REPLACE INTO kv_meta (key, value, updated_at) VALUES (?1, ?2, ?3)",
                params![SEARCH_FTS_VERSION_KEY, SEARCH_FTS_REBUILDING_VALUE, now_ms()],
            )
            .map_err(StoreError::from_sqlite)?;
            tx.commit().map_err(StoreError::from_sqlite)?;
        }
        for _ in 0..10 {
            let processed = backfill_missing_fts_batch(conn, 200)?;
            if processed < 200 {
                break;
            }
        }
    }
    Ok(())
}

/// 判断给定图片哈希是否需要执行 OCR（支持从 `thumb` 升级为 `image` 原图重跑）。
pub(crate) fn ocr_should_run(
    conn: &mut Connection,
    hash: &str,
    source_kind: &str,
) -> Result<bool, StoreError> {
    let existing: Option<(String, String)> = conn
        .query_row(
            "SELECT status, source_kind FROM media_ocr WHERE hash = ?1",
            params![hash],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(StoreError::from_sqlite)?;

    let should_run = match existing {
        None => true,
        Some((status, prev_kind)) => match status.as_str() {
            "unsupported" => false,
            "done" | "empty" => prev_kind == "thumb" && source_kind == "image",
            "pending" | "failed" => true,
            _ => true,
        },
    };
    if should_run {
        conn.execute(
            "INSERT INTO media_ocr (hash, status, ocr_text, engine, source_kind, error_code, updated_at)
             VALUES (?1, 'pending', '', '', ?2, NULL, ?3)
             ON CONFLICT(hash) DO UPDATE SET
               status = CASE WHEN media_ocr.status = 'done' THEN media_ocr.status ELSE 'pending' END,
               source_kind = excluded.source_kind,
               updated_at = excluded.updated_at",
            params![hash, source_kind, now_ms()],
        )
        .map_err(StoreError::from_sqlite)?;
    }
    Ok(should_run)
}

/// 写入 OCR 结果并增量回填所有引用该图片哈希的消息 FTS5 索引，返回被更新的消息数。
pub(crate) fn save_ocr_result_and_backfill(
    conn: &mut Connection,
    hash: &str,
    status: &str,
    ocr_text: &str,
    engine: &str,
    source_kind: &str,
    error_code: Option<&str>,
) -> Result<usize, StoreError> {
    let tx = conn.transaction().map_err(StoreError::from_sqlite)?;

    // 防止 thumb 结果覆盖已完成的 image 原图结果
    let prev: Option<(String, String)> = tx
        .query_row(
            "SELECT status, source_kind FROM media_ocr WHERE hash = ?1",
            params![hash],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(StoreError::from_sqlite)?;
    if let Some((prev_status, prev_kind)) = prev {
        if prev_status == "done" && prev_kind == "image" && source_kind == "thumb" {
            tx.commit().map_err(StoreError::from_sqlite)?;
            return Ok(0);
        }
    }

    tx.execute(
        "INSERT OR REPLACE INTO media_ocr (hash, status, ocr_text, engine, source_kind, error_code, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![hash, status, ocr_text, engine, source_kind, error_code, now_ms()],
    )
    .map_err(StoreError::from_sqlite)?;

    if status != "done" || ocr_text.trim().is_empty() {
        tx.commit().map_err(StoreError::from_sqlite)?;
        return Ok(0);
    }

    let refs: Vec<(i64, Option<String>)> = {
        let mut stmt = tx
            .prepare(
                "SELECT m.doc_id, m.image_hashes_json
                 FROM message_media_ref r
                 INNER JOIN message_search_meta m
                   ON m.conv_id = r.conv_id AND m.message_id = r.message_id
                 WHERE r.hash = ?1",
            )
            .map_err(StoreError::from_sqlite)?;
        let rows = stmt
            .query_map(params![hash], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(StoreError::from_sqlite)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from_sqlite)?;
        rows
    };

    let mut updated = 0usize;
    for (doc_id, hashes_json) in refs {
        let hashes: Vec<String> = hashes_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok())
            .unwrap_or_else(|| vec![hash.to_string()]);
        let ocr_entries = load_ocr_texts_for_hashes_in_tx(&tx, &hashes)?;
        let joined = ocr_entries
            .iter()
            .map(|(_, text)| text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let has_ocr = !joined.trim().is_empty();
        let ocr_tokens = tokenize_for_cjk_search(&joined);

        tx.execute(
            "UPDATE message_search_meta SET has_ocr = ?2 WHERE doc_id = ?1",
            params![doc_id, i64::from(has_ocr)],
        )
        .map_err(StoreError::from_sqlite)?;
        tx.execute(
            "UPDATE message_search_fts SET ocr_tokens = ?2 WHERE rowid = ?1",
            params![doc_id, ocr_tokens],
        )
        .map_err(StoreError::from_sqlite)?;
        updated += 1;
    }

    tx.commit().map_err(StoreError::from_sqlite)?;
    Ok(updated)
}

/// 当 media_release_queue 物理释放某 hash 时，若已无任何消息引用则同步清除其 media_ocr 记录。
pub(crate) fn cleanup_orphan_media_ocr_in_tx(
    tx: &Transaction<'_>,
    hash: &str,
) -> Result<(), StoreError> {
    tx.execute(
        "DELETE FROM media_ocr
         WHERE hash = ?1
           AND NOT EXISTS (SELECT 1 FROM message_media_ref WHERE hash = ?1)",
        params![hash],
    )
    .map_err(StoreError::from_sqlite)?;
    Ok(())
}

pub(crate) fn get_search_index_status(
    conn: &Connection,
    ocr_supported: bool,
) -> Result<SearchIndexStatus, StoreError> {
    let indexed_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM message_search_meta", [], |r| r.get(0))
        .map_err(StoreError::from_sqlite)?;
    let total_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE state NOT IN ('recalled', 'streaming', 'draft')",
            [],
            |r| r.get(0),
        )
        .map_err(StoreError::from_sqlite)?;
    let ocr_pending_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM media_ocr WHERE status = 'pending'",
            [],
            |r| r.get(0),
        )
        .map_err(StoreError::from_sqlite)?;
    let ocr_done_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM media_ocr WHERE status = 'done'",
            [],
            |r| r.get(0),
        )
        .map_err(StoreError::from_sqlite)?;

    Ok(SearchIndexStatus {
        indexed_count: indexed_count.max(0) as usize,
        total_count: total_count.max(0) as usize,
        ocr_pending_count: ocr_pending_count.max(0) as usize,
        ocr_done_count: ocr_done_count.max(0) as usize,
        ocr_supported,
        engine: "sqlite_fts5",
    })
}

pub(crate) fn search_messages(
    conn: &mut Connection,
    query: &LocalMessageSearchQuery,
) -> Result<LocalMessageSearchResult, StoreError> {
    ensure_index_ready(conn)?;

    let include_ocr = query.include_ocr.unwrap_or(true);
    let group_by_conv = query.group_by_conversation.unwrap_or(false);
    let limit = query
        .limit
        .unwrap_or(DEFAULT_SEARCH_LIMIT)
        .clamp(1, MAX_SEARCH_LIMIT);
    let fts_match = build_fts5_match_query(query.keyword.as_deref(), include_ocr);
    let terms = extract_query_terms(query.keyword.as_deref());

    let mut from_clause = String::from(
        "FROM message_search_meta m
         INNER JOIN messages msg ON msg.conv_id = m.conv_id AND msg.id = m.message_id
         LEFT JOIN conv_meta cm ON cm.conv_id = m.conv_id",
    );
    let mut where_clauses: Vec<String> = Vec::new();
    let mut sql_params: Vec<SqlValue> = Vec::new();

    if let Some(ref match_expr) = fts_match {
        from_clause.push_str("\nINNER JOIN message_search_fts fts ON fts.rowid = m.doc_id");
        sql_params.push(SqlValue::Text(match_expr.clone()));
        where_clauses.push(format!("message_search_fts MATCH ?{}", sql_params.len()));
    }

    if let Some(ref conv_id) = query.conv_id {
        if !conv_id.is_empty() {
            sql_params.push(SqlValue::Text(conv_id.clone()));
            where_clauses.push(format!("m.conv_id = ?{}", sql_params.len()));
        }
    }

    if let Some(ref conv_kinds) = query.conv_kinds {
        let non_empty: Vec<&String> = conv_kinds.iter().filter(|k| !k.is_empty()).collect();
        if !non_empty.is_empty() {
            let mut placeholders = Vec::with_capacity(non_empty.len());
            for kind in non_empty {
                sql_params.push(SqlValue::Text(kind.clone()));
                placeholders.push(format!("?{}", sql_params.len()));
            }
            where_clauses.push(format!(
                "COALESCE(NULLIF(m.conv_kind, ''), cm.kind, '') IN ({})",
                placeholders.join(", ")
            ));
        }
    }

    if let Some(ref sender_ids) = query.sender_ids {
        let non_empty: Vec<&String> = sender_ids.iter().filter(|s| !s.is_empty()).collect();
        if !non_empty.is_empty() {
            let mut placeholders = Vec::with_capacity(non_empty.len());
            for sid in non_empty {
                sql_params.push(SqlValue::Text(sid.clone()));
                placeholders.push(format!("?{}", sql_params.len()));
            }
            where_clauses.push(format!("m.sender_id IN ({})", placeholders.join(", ")));
        }
    }

    match query.sender_role.as_deref() {
        Some("mine") => where_clauses.push("m.is_mine = 1".to_string()),
        Some("assistant") => where_clauses.push("m.message_role = 'assistant'".to_string()),
        _ => {}
    }

    if let Some(ref categories) = query.categories {
        let mut cat_clauses: Vec<&'static str> = Vec::new();
        for cat in categories {
            match cat.as_str() {
                "text" => cat_clauses.push("m.has_text = 1"),
                "image" => cat_clauses.push("m.has_image = 1"),
                "video" => cat_clauses.push("m.has_video = 1"),
                "file" => cat_clauses.push("m.has_file = 1"),
                "link" => cat_clauses.push("m.has_link = 1"),
                "forward" => cat_clauses.push("m.has_forward = 1"),
                "card" => cat_clauses.push("m.has_card = 1"),
                _ => {}
            }
        }
        if !cat_clauses.is_empty() {
            where_clauses.push(format!("({})", cat_clauses.join(" OR ")));
        }
    }

    if let Some(from_ms) = query.date_from_ms {
        sql_params.push(SqlValue::Integer(from_ms));
        where_clauses.push(format!("m.create_time_ms >= ?{}", sql_params.len()));
    }
    if let Some(to_ms) = query.date_to_ms {
        sql_params.push(SqlValue::Integer(to_ms));
        where_clauses.push(format!("m.create_time_ms <= ?{}", sql_params.len()));
    }

    let base_where = if where_clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", where_clauses.join(" AND "))
    };

    let count_sql = format!("SELECT COUNT(*) {from_clause} {base_where}");
    let total: usize = conn
        .query_row(
            &count_sql,
            rusqlite::params_from_iter(sql_params.iter()),
            |row| row.get::<_, i64>(0),
        )
        .map_err(StoreError::from_sqlite)?
        .max(0) as usize;

    let mut page_where_clauses = where_clauses;
    let mut page_params = sql_params;
    if let Some(ref cursor) = query.cursor {
        page_params.push(SqlValue::Integer(cursor.create_time_ms));
        let p_time = page_params.len();
        page_params.push(SqlValue::Text(cursor.conv_id.clone()));
        let p_conv = page_params.len();
        page_params.push(SqlValue::Text(cursor.id.clone()));
        let p_id = page_params.len();
        page_where_clauses.push(format!(
            "(m.create_time_ms < ?{p_time}
              OR (m.create_time_ms = ?{p_time} AND m.conv_id < ?{p_conv})
              OR (m.create_time_ms = ?{p_time} AND m.conv_id = ?{p_conv} AND m.message_id < ?{p_id}))"
        ));
    }

    let page_where = if page_where_clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", page_where_clauses.join(" AND "))
    };

    let fetch_limit = if group_by_conv {
        GROUPED_SCAN_LIMIT.max(limit + 1)
    } else {
        limit + 1
    };
    page_params.push(SqlValue::Integer(fetch_limit as i64));
    let p_limit = page_params.len();

    let select_sql = format!(
        "SELECT msg.conv_id, msg.id, msg.seq, msg.version, msg.sender_id, msg.is_mine,
                msg.message_role, msg.message_type, msg.state, msg.create_time,
                msg.body_json, msg.layout_json, msg.cached_at,
                COALESCE(NULLIF(m.conv_kind, ''), cm.kind), cm.team_id
         {from_clause}
         {page_where}
         ORDER BY m.create_time_ms DESC, m.conv_id DESC, m.message_id DESC
         LIMIT ?{p_limit}"
    );

    let rows: Vec<(StoredMessage, Option<String>, Option<String>)> = {
        let mut stmt = conn.prepare(&select_sql).map_err(StoreError::from_sqlite)?;
        let iter = stmt
            .query_map(rusqlite::params_from_iter(page_params.iter()), |row| {
                let stored = row_to_stored_message(row)?;
                let conv_kind: Option<String> = row.get(13)?;
                let team_id: Option<String> = row.get(14)?;
                Ok((stored, conv_kind, team_id))
            })
            .map_err(StoreError::from_sqlite)?;
        iter.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from_sqlite)?
    };

    let mut all_hits: Vec<MessageSearchHit> = Vec::with_capacity(rows.len());
    for (stored, conv_kind, team_id) in rows {
        let fields = extract_message_fields(&stored);
        let ocr_entries = if include_ocr && !fields.image_hashes.is_empty() {
            load_ocr_texts_for_hashes_conn(conn, &fields.image_hashes)?
        } else {
            Vec::new()
        };
        if let Some(hit) = build_hit(&stored, &fields, conv_kind, team_id, &terms, include_ocr, &ocr_entries) {
            all_hits.push(hit);
        }
    }

    let groups = if group_by_conv {
        Some(group_hits_by_conversation(&all_hits))
    } else {
        None
    };

    let has_more = all_hits.len() > limit;
    let hits: Vec<MessageSearchHit> = all_hits.into_iter().take(limit).collect();
    let next_cursor = if has_more {
        hits.last().map(|last| MessageSearchCursor {
            create_time_ms: last.create_time_ms,
            conv_id: last.conv_id.clone(),
            id: last.message_id.clone(),
        })
    } else {
        None
    };

    let local_incomplete = compute_local_incomplete(conn, query.conv_id.as_deref())?;

    Ok(LocalMessageSearchResult {
        hits,
        groups,
        total,
        has_more,
        next_cursor,
        source: "local",
        local_incomplete,
    })
}

fn compute_local_incomplete(
    conn: &Connection,
    conv_id: Option<&str>,
) -> Result<bool, StoreError> {
    let flag: i64 = if let Some(cid) = conv_id.filter(|s| !s.is_empty()) {
        conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM conv_meta
                WHERE conv_id = ?1
                  AND (has_more_older = 1 OR (gaps_json IS NOT NULL AND gaps_json != '' AND gaps_json != '[]'))
            )",
            params![cid],
            |row| row.get(0),
        )
        .map_err(StoreError::from_sqlite)?
    } else {
        conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM conv_meta
                WHERE has_more_older = 1 OR (gaps_json IS NOT NULL AND gaps_json != '' AND gaps_json != '[]')
            )",
            [],
            |row| row.get(0),
        )
        .map_err(StoreError::from_sqlite)?
    };
    Ok(flag != 0)
}

fn build_hit(
    stored: &StoredMessage,
    fields: &ExtractedSearchFields,
    conv_kind: Option<String>,
    team_id: Option<String>,
    terms: &[String],
    include_ocr: bool,
    ocr_entries: &[(String, String)],
) -> Option<MessageSearchHit> {
    let lower_content = fields.content.to_lowercase();
    let lower_attachments = fields.attachment_names.join("\n").to_lowercase();
    let lower_links = fields.links.join("\n").to_lowercase();
    let lower_forward = fields.forward_text.to_lowercase();
    let lower_card = fields.card_text.to_lowercase();
    let lower_sender = fields.sender_name.to_lowercase();
    let ocr_joined = ocr_entries
        .iter()
        .map(|(_, t)| t.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let lower_ocr = if include_ocr {
        ocr_joined.to_lowercase()
    } else {
        String::new()
    };

    let mut match_sources: Vec<&'static str> = Vec::new();
    let mut push_source = |src: &'static str| {
        if !match_sources.contains(&src) {
            match_sources.push(src);
        }
    };

    if !terms.is_empty() {
        for term in terms {
            let needle = term.to_lowercase();
            let mut matched = false;
            if lower_content.contains(&needle) {
                push_source("content");
                matched = true;
            }
            if lower_attachments.contains(&needle) {
                push_source("attachment");
                matched = true;
            }
            if lower_links.contains(&needle) {
                push_source("link");
                matched = true;
            }
            if include_ocr && !lower_ocr.is_empty() && lower_ocr.contains(&needle) {
                push_source("ocr");
                matched = true;
            }
            if lower_forward.contains(&needle) {
                push_source("forward");
                matched = true;
            }
            if lower_card.contains(&needle) {
                push_source("card");
                matched = true;
            }
            if lower_sender.contains(&needle) {
                push_source("sender");
                matched = true;
            }
            // FTS5 可能基于分词归一化命中（例如忽略标点），保底视为 content 命中以免漏结果
            if !matched {
                push_source("content");
            }
        }
    }

    let primary_keyword = terms.first().map(String::as_str).unwrap_or("");
    let matched_ocr = if match_sources.contains(&"ocr") {
        let lower_kw = primary_keyword.to_lowercase();
        ocr_entries
            .iter()
            .find(|(_, text)| !lower_kw.is_empty() && text.to_lowercase().contains(&lower_kw))
            .or_else(|| ocr_entries.first())
    } else {
        None
    };

    let ocr_snippet = matched_ocr.map(|(_, text)| build_excerpt(text, primary_keyword));
    let matched_ocr_attachment_hash = matched_ocr.map(|(hash, _)| hash.clone());

    let snippet = if match_sources.contains(&"content") && !fields.content.is_empty() {
        build_excerpt(&fields.content, primary_keyword)
    } else if let Some(ref ocr_s) = ocr_snippet {
        ocr_s.clone()
    } else if match_sources.contains(&"attachment") && !fields.attachment_names.is_empty() {
        build_excerpt(&fields.attachment_names.join("、"), primary_keyword)
    } else if match_sources.contains(&"link") && !fields.links.is_empty() {
        build_excerpt(&fields.links[0], primary_keyword)
    } else if match_sources.contains(&"forward") && !fields.forward_text.is_empty() {
        build_excerpt(&fields.forward_text, primary_keyword)
    } else if match_sources.contains(&"card") && !fields.card_text.is_empty() {
        build_excerpt(&fields.card_text, primary_keyword)
    } else if !fields.content.is_empty() {
        build_excerpt(&fields.content, primary_keyword)
    } else if !fields.attachment_names.is_empty() {
        build_excerpt(&fields.attachment_names.join("、"), primary_keyword)
    } else if !fields.card_text.is_empty() {
        build_excerpt(&fields.card_text, primary_keyword)
    } else {
        build_excerpt(&fields.forward_text, primary_keyword)
    };

    let create_time = if !stored.create_time.is_empty() {
        stored.create_time.clone()
    } else {
        DateTime::from_timestamp_millis(fields.create_time_ms)
            .map(|dt| dt.to_rfc3339())
            .unwrap_or_default()
    };

    Some(MessageSearchHit {
        conv_id: stored.conv_id.clone(),
        conv_kind: conv_kind.filter(|s| !s.is_empty()),
        team_id: team_id.filter(|s| !s.is_empty()),
        message_id: stored.id.clone(),
        seq: stored.seq,
        sender_id: fields.sender_id.clone(),
        sender_name: fields.sender_name.clone(),
        sender_avatar: fields.sender_avatar.clone(),
        is_mine: stored.is_mine,
        message_role: stored.message_role.clone(),
        message_type: stored.message_type.clone(),
        create_time,
        create_time_ms: fields.create_time_ms,
        content: fields.content.clone(),
        snippet,
        ocr_snippet,
        matched_ocr_attachment_hash,
        match_sources,
        attachments: if fields.attachments.is_empty() {
            None
        } else {
            Some(fields.attachments.clone())
        },
        links: if fields.links.is_empty() {
            None
        } else {
            Some(fields.links.clone())
        },
        source: "local",
        is_blocked_by_viewer: false,
    })
}

fn group_hits_by_conversation(hits: &[MessageSearchHit]) -> Vec<ConversationSearchGroup> {
    let mut order: Vec<String> = Vec::new();
    let mut map: HashMap<String, ConversationSearchGroup> = HashMap::new();
    for hit in hits {
        if let Some(group) = map.get_mut(&hit.conv_id) {
            group.hit_count += 1;
        } else {
            order.push(hit.conv_id.clone());
            map.insert(
                hit.conv_id.clone(),
                ConversationSearchGroup {
                    conv_id: hit.conv_id.clone(),
                    conv_kind: hit.conv_kind.clone(),
                    team_id: hit.team_id.clone(),
                    hit_count: 1,
                    latest_hit: hit.clone(),
                },
            );
        }
    }
    order.into_iter().filter_map(|id| map.remove(&id)).collect()
}

pub(crate) fn build_excerpt(source: &str, keyword: &str) -> String {
    let normalized: String = source.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = normalized.chars().collect();
    if keyword.is_empty() {
        if chars.len() <= MAX_SNIPPET_CHARS {
            return normalized;
        }
        let head: String = chars[..MAX_SNIPPET_CHARS].iter().collect();
        return format!("{head}…");
    }
    let lower_source = normalized.to_lowercase();
    let lower_kw = keyword.to_lowercase();
    let char_index = lower_source
        .find(&lower_kw)
        .map(|byte_idx| lower_source[..byte_idx].chars().count())
        .unwrap_or(0);
    let kw_chars = keyword.chars().count();
    let start = char_index.saturating_sub(SNIPPET_RADIUS_CHARS);
    let end = (start + SNIPPET_RADIUS_CHARS * 2 + kw_chars).min(chars.len());
    let slice: String = chars[start..end].iter().collect();
    let prefix = if start > 0 { "…" } else { "" };
    let suffix = if end < chars.len() { "…" } else { "" };
    format!("{prefix}{slice}{suffix}")
}
