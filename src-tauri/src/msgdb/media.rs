use std::collections::HashMap;
use std::fs;
use std::future::Future;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use reqwest::header::{COOKIE, LOCATION};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, WebviewWindow};
use tokio::io::AsyncWriteExt;
use tokio::sync::OnceCell;

use crate::download::{ensure_supported_file_endpoint, read_auth_token_cookie, resolve_snack_file_url};

use super::store::{MediaClearDbResult, MediaEntry, MediaStats, StoreCommand, StoreError};
use super::MsgDbManager;

pub(crate) const MEDIA_CACHE_SCHEME: &str = "snack-media-cache";

/// 全局多媒体与已打开文件共享缓存池上限（2 GB），85% 滞回低水位。
pub(crate) const QUOTA_TOTAL_MEDIA_BYTES: u64 = 2 * 1024 * 1024 * 1024;

const MAX_MEDIA_CHUNK_BYTES: u64 = 4 * 1024 * 1024;
const MAX_DOWNLOAD_VIDEO_BYTES: u64 = 512 * 1024 * 1024;
const MAX_DOWNLOAD_FILE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_DOWNLOAD_IMAGE_BYTES: u64 = 100 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MediaResolveResult {
    pub(crate) url: String,
    pub(crate) local_path: String,
    pub(crate) hit: bool,
    pub(crate) size: u64,
    pub(crate) mime_type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MediaClearResult {
    pub(crate) deleted_count: usize,
    pub(crate) freed_bytes: u64,
}

pub(crate) struct DownloadedMedia {
    pub(crate) size: u64,
    pub(crate) mime_type: String,
}

pub(crate) type DownloadFuture =
    Pin<Box<dyn Future<Output = Result<DownloadedMedia, String>> + Send>>;

pub(crate) trait MediaDownloader: Send + Sync {
    fn download_to_file(
        &self,
        url: String,
        cookie_token: Option<String>,
        dest: PathBuf,
        max_bytes: u64,
    ) -> DownloadFuture;
}

pub(crate) struct HttpMediaDownloader;

impl MediaDownloader for HttpMediaDownloader {
    fn download_to_file(
        &self,
        url: String,
        cookie_token: Option<String>,
        dest: PathBuf,
        max_bytes: u64,
    ) -> DownloadFuture {
        Box::pin(async move {
            let parsed = reqwest::Url::parse(&url).map_err(|_| "INVALID_MEDIA_URL".to_string())?;
            let client = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(90))
                .build()
                .map_err(|e| format!("HTTP_CLIENT_ERROR: {e}"))?;

            let mut req = client.get(parsed.clone());
            if let Some(ref token) = cookie_token {
                req = req.header(COOKIE, format!("auth_token={token}"));
            }
            let mut resp = req
                .send()
                .await
                .map_err(|e| format!("DOWNLOAD_REQUEST_FAILED: {e}"))?;

            if resp.status().is_redirection() {
                let location = resp
                    .headers()
                    .get(LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| "INVALID_REDIRECT_LOCATION".to_string())?;
                let next_url = parsed
                    .join(location)
                    .map_err(|_| "INVALID_REDIRECT_URL".to_string())?;
                if next_url.scheme() != "https" && next_url.scheme() != "http" {
                    return Err("INVALID_REDIRECT_SCHEME".to_string());
                }
                // 跨域重定向不转发认证 Cookie
                resp = client
                    .get(next_url)
                    .send()
                    .await
                    .map_err(|e| format!("REDIRECT_DOWNLOAD_FAILED: {e}"))?;
            }

            if !resp.status().is_success() {
                return Err(format!("DOWNLOAD_HTTP_{}", resp.status().as_u16()));
            }
            if let Some(len) = resp.content_length() {
                if len > max_bytes {
                    return Err("MEDIA_TOO_LARGE".to_string());
                }
            }
            let detected_mime = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(|raw| raw.split(';').next().unwrap_or("").trim().to_ascii_lowercase())
                .unwrap_or_default();

            let mut file = tokio::fs::File::create(&dest)
                .await
                .map_err(|e| format!("CREATE_TEMP_FAILED: {e}"))?;
            let mut written: u64 = 0;
            let mut stream = resp.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let bytes = chunk.map_err(|e| format!("DOWNLOAD_STREAM_FAILED: {e}"))?;
                written = written.saturating_add(bytes.len() as u64);
                if written > max_bytes {
                    drop(file);
                    let _ = tokio::fs::remove_file(&dest).await;
                    return Err("MEDIA_TOO_LARGE".to_string());
                }
                file.write_all(&bytes)
                    .await
                    .map_err(|e| format!("WRITE_TEMP_FAILED: {e}"))?;
            }
            file.flush()
                .await
                .map_err(|e| format!("FLUSH_TEMP_FAILED: {e}"))?;
            drop(file);
            if written == 0 {
                let _ = tokio::fs::remove_file(&dest).await;
                return Err("EMPTY_MEDIA_BODY".to_string());
            }

            Ok(DownloadedMedia {
                size: written,
                mime_type: detected_mime,
            })
        })
    }
}

type InflightKey = (String, String, String);
type InflightCell = Arc<OnceCell<Result<MediaResolveResult, String>>>;

pub(crate) struct MediaCacheManager {
    cache_root: PathBuf,
    downloader: Arc<dyn MediaDownloader>,
    active_scope_key: RwLock<Option<String>>,
    inflight: Mutex<HashMap<InflightKey, InflightCell>>,
    quota_overrides: RwLock<HashMap<String, u64>>,
}

impl MediaCacheManager {
    pub(crate) fn new(cache_root: PathBuf, downloader: Arc<dyn MediaDownloader>) -> Self {
        Self {
            cache_root,
            downloader,
            active_scope_key: RwLock::new(None),
            inflight: Mutex::new(HashMap::new()),
            quota_overrides: RwLock::new(HashMap::new()),
        }
    }

    pub(crate) fn set_active_scope(&self, scope_key: &str) {
        if let Ok(mut guard) = self.active_scope_key.write() {
            *guard = Some(scope_key.to_string());
        }
    }

    pub(crate) fn active_scope(&self) -> Option<String> {
        self.active_scope_key.read().ok().and_then(|guard| guard.clone())
    }

    /// 只查不下载：命中返回缓存文件路径并刷新访问时间；文件被手动清理时返回 None。
    pub(crate) async fn lookup_cached_path(
        &self,
        db: &MsgDbManager,
        scope_key: &str,
        hash: &str,
        kind: &str,
    ) -> Option<PathBuf> {
        let normalized_hash = validate_blake3_hex(hash).ok()?;
        let normalized_kind = validate_media_kind(kind).ok()?;
        if !is_valid_scope_key(scope_key) {
            return None;
        }
        let entry = self
            .lookup_existing(db, scope_key, &normalized_hash, normalized_kind)
            .await
            .ok()??;
        let _ = db
            .execute(
                scope_key,
                StoreCommand::MediaTouch {
                    hash: normalized_hash,
                    kind: normalized_kind.to_string(),
                    accessed_at: now_ms(),
                },
            )
            .await;
        Some(PathBuf::from(entry.path))
    }

    pub(crate) fn clear_active_scope_if_matches(&self, scope_key: &str) {
        if let Ok(mut guard) = self.active_scope_key.write() {
            if guard.as_deref() == Some(scope_key) {
                *guard = None;
            }
        }
    }

    pub(crate) fn is_active_scope(&self, scope_key: &str) -> bool {
        self.active_scope_key
            .read()
            .ok()
            .is_some_and(|guard| guard.as_deref() == Some(scope_key))
    }

    #[cfg(test)]
    pub(crate) fn set_quota_for_test(&self, kind: &str, quota_bytes: u64) {
        if let Ok(mut guard) = self.quota_overrides.write() {
            guard.insert(kind.to_string(), quota_bytes);
        }
    }

    pub(crate) fn quota_for_kind(&self, kind: &str) -> u64 {
        if let Ok(guard) = self.quota_overrides.read() {
            if let Some(&q) = guard.get(kind) {
                return q;
            }
        }
        default_quota_for_kind(kind)
    }

    pub(crate) fn remove_scope_cache(&self, scope_key: &str) {
        if !is_valid_scope_key(scope_key) {
            return;
        }
        let dir = self.cache_root.join(scope_key);
        let _ = fs::remove_dir_all(&dir);
        self.clear_active_scope_if_matches(scope_key);
    }

    pub(crate) fn build_file_path(
        &self,
        scope_key: &str,
        kind: &str,
        hash: &str,
        ext: &str,
    ) -> PathBuf {
        self.cache_root
            .join(scope_key)
            .join(kind)
            .join(format!("{hash}.{ext}"))
    }

    pub(crate) async fn resolve_media(
        &self,
        db: &MsgDbManager,
        scope_key: &str,
        hash: &str,
        kind: &str,
        remote_url: &str,
        mime_type_hint: Option<&str>,
        cookie_token: Option<String>,
    ) -> Result<MediaResolveResult, StoreError> {
        let normalized_hash = validate_blake3_hex(hash)?;
        let normalized_kind = validate_media_kind(kind)?;
        if !is_valid_scope_key(scope_key) {
            return Err(StoreError::new("INVALID_SCOPE", "invalid scopeKey"));
        }

        // 1. 先查 DB 索引与物理文件
        if let Some(entry) = self.lookup_existing(db, scope_key, &normalized_hash, normalized_kind).await? {
            let now = now_ms();
            let _ = db
                .execute(
                    scope_key,
                    StoreCommand::MediaTouch {
                        hash: normalized_hash.clone(),
                        kind: normalized_kind.to_string(),
                        accessed_at: now,
                    },
                )
                .await;
            return Ok(MediaResolveResult {
                url: build_protocol_url(scope_key, normalized_kind, &normalized_hash),
                local_path: entry.path,
                hit: true,
                size: entry.size,
                mime_type: entry.mime_type,
            });
        }

        // 2. 同 (scopeKey, hash, kind) 单飞去重下载
        let key = (
            scope_key.to_string(),
            normalized_hash.clone(),
            normalized_kind.to_string(),
        );
        let (cell, is_owner) = {
            let mut map = self
                .inflight
                .lock()
                .map_err(|_| StoreError::new("MEDIA_LOCK_POISONED", "inflight lock poisoned"))?;
            if let Some(existing) = map.get(&key) {
                (Arc::clone(existing), false)
            } else {
                let created = Arc::new(OnceCell::new());
                map.insert(key.clone(), Arc::clone(&created));
                (created, true)
            }
        };

        let result = cell
            .get_or_init(|| async {
                self.download_and_store(
                    db,
                    scope_key,
                    &normalized_hash,
                    normalized_kind,
                    remote_url,
                    mime_type_hint,
                    cookie_token,
                )
                .await
            })
            .await
            .clone();

        if is_owner {
            if let Ok(mut map) = self.inflight.lock() {
                map.remove(&key);
            }
        }

        result.map_err(|msg| StoreError::new("MEDIA_DOWNLOAD_FAILED", msg))
    }

    async fn lookup_existing(
        &self,
        db: &MsgDbManager,
        scope_key: &str,
        hash: &str,
        kind: &str,
    ) -> Result<Option<MediaEntry>, StoreError> {
        let val = db
            .execute(
                scope_key,
                StoreCommand::MediaGet {
                    hash: hash.to_string(),
                    kind: kind.to_string(),
                },
            )
            .await?;
        let entry: Option<MediaEntry> = serde_json::from_value(val).unwrap_or(None);
        if let Some(found) = entry {
            let path = PathBuf::from(&found.path);
            if path.is_file() {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_and_store(
        &self,
        db: &MsgDbManager,
        scope_key: &str,
        hash: &str,
        kind: &str,
        remote_url: &str,
        mime_type_hint: Option<&str>,
        cookie_token: Option<String>,
    ) -> Result<MediaResolveResult, String> {
        let dir = self.cache_root.join(scope_key).join(kind);
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| format!("CREATE_CACHE_DIR_FAILED: {e}"))?;

        let tmp_name = format!(
            "{hash}.tmp.{}.{}",
            std::process::id(),
            rand::random::<u64>()
        );
        let tmp_path = dir.join(tmp_name);
        let max_bytes = match kind {
            "video" => MAX_DOWNLOAD_VIDEO_BYTES,
            "file" => MAX_DOWNLOAD_FILE_BYTES,
            _ => MAX_DOWNLOAD_IMAGE_BYTES,
        };

        let downloaded = match self
            .downloader
            .download_to_file(
                remote_url.to_string(),
                cookie_token,
                tmp_path.clone(),
                max_bytes,
            )
            .await
        {
            Ok(info) => info,
            Err(err) => {
                let _ = tokio::fs::remove_file(&tmp_path).await;
                return Err(err);
            }
        };

        let effective_mime = if !downloaded.mime_type.is_empty() {
            downloaded.mime_type
        } else {
            mime_type_hint
                .map(|m| m.split(';').next().unwrap_or("").trim().to_ascii_lowercase())
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| default_mime_for_kind(kind).to_string())
        };
        let ext = ext_for_mime(&effective_mime, kind);
        let final_path = self.build_file_path(scope_key, kind, hash, ext);

        if let Err(err) = atomic_replace_file(&tmp_path, &final_path).await {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(format!("ATOMIC_RENAME_FAILED: {err}"));
        }

        let path_str = final_path.to_string_lossy().to_string();
        let entry = MediaEntry {
            hash: hash.to_string(),
            kind: kind.to_string(),
            mime_type: effective_mime.clone(),
            size: downloaded.size,
            path: path_str.clone(),
            last_access: now_ms(),
            ref_count: 1,
        };
        let quota = self.quota_for_kind(kind);
        let evicted_val = db
            .execute(
                scope_key,
                StoreCommand::MediaUpsert {
                    entry,
                    quota_bytes: quota,
                    target_bytes: None,
                },
            )
            .await
            .map_err(|e| e.message)?;

        let evicted_paths: Vec<String> = serde_json::from_value(evicted_val).unwrap_or_default();
        remove_files_best_effort(evicted_paths);

        Ok(MediaResolveResult {
            url: build_protocol_url(scope_key, kind, hash),
            local_path: path_str,
            hit: false,
            size: downloaded.size,
            mime_type: effective_mime,
        })
    }

    /// 发送方本机选图发送时直接硬链接（失败时拷贝）入 `<blake3>` 缓存槽位，后续看图零重复下载。
    pub(crate) async fn import_local(
        &self,
        db: &MsgDbManager,
        scope_key: &str,
        hash: &str,
        kind: &str,
        source_path: &str,
        mime_type_hint: Option<&str>,
    ) -> Result<MediaResolveResult, StoreError> {
        let normalized_hash = validate_blake3_hex(hash)?;
        let normalized_kind = validate_media_kind(kind)?;
        if !is_valid_scope_key(scope_key) {
            return Err(StoreError::new("INVALID_SCOPE", "invalid scopeKey"));
        }
        let src = parse_local_file_path(source_path)?;
        let meta = tokio::fs::metadata(&src)
            .await
            .map_err(|_| StoreError::new("LOCAL_FILE_NOT_FOUND", "local source file not found"))?;
        if !meta.is_file() || meta.len() == 0 {
            return Err(StoreError::new("INVALID_LOCAL_FILE", "invalid local source file"));
        }

        let dir = self.cache_root.join(scope_key).join(normalized_kind);
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| StoreError::new("CREATE_CACHE_DIR_FAILED", e.to_string()))?;

        let mime = mime_type_hint
            .map(|m| m.split(';').next().unwrap_or("").trim().to_ascii_lowercase())
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| default_mime_for_kind(normalized_kind).to_string());
        let ext = ext_for_mime(&mime, normalized_kind);
        let final_path = self.build_file_path(scope_key, normalized_kind, &normalized_hash, ext);

        if !final_path.is_file() {
            // 优先硬链接零拷贝；跨卷或文件系统不支持时走临时文件拷贝 + 原子 rename
            if fs::hard_link(&src, &final_path).is_err() {
                let tmp_path = dir.join(format!(
                    "{normalized_hash}.tmp.{}.{}",
                    std::process::id(),
                    rand::random::<u64>()
                ));
                if let Err(err) = tokio::fs::copy(&src, &tmp_path).await {
                    let _ = tokio::fs::remove_file(&tmp_path).await;
                    return Err(StoreError::new("IMPORT_COPY_FAILED", err.to_string()));
                }
                if let Err(err) = atomic_replace_file(&tmp_path, &final_path).await {
                    let _ = tokio::fs::remove_file(&tmp_path).await;
                    return Err(StoreError::new("IMPORT_RENAME_FAILED", err.to_string()));
                }
            }
        }

        let size = meta.len();
        let path_str = final_path.to_string_lossy().to_string();
        let entry = MediaEntry {
            hash: normalized_hash.clone(),
            kind: normalized_kind.to_string(),
            mime_type: mime.clone(),
            size,
            path: path_str.clone(),
            last_access: now_ms(),
            ref_count: 1,
        };
        let quota = self.quota_for_kind(normalized_kind);
        let evicted_val = db
            .execute(
                scope_key,
                StoreCommand::MediaUpsert {
                    entry,
                    quota_bytes: quota,
                    target_bytes: None,
                },
            )
            .await?;
        let evicted_paths: Vec<String> = serde_json::from_value(evicted_val).unwrap_or_default();
        remove_files_best_effort(evicted_paths);

        Ok(MediaResolveResult {
            url: build_protocol_url(scope_key, normalized_kind, &normalized_hash),
            local_path: path_str,
            hit: true,
            size,
            mime_type: mime,
        })
    }

    pub(crate) async fn stats(
        &self,
        db: &MsgDbManager,
        scope_key: &str,
    ) -> Result<MediaStats, StoreError> {
        let val = db.execute(scope_key, StoreCommand::MediaStats).await?;
        serde_json::from_value(val)
            .map_err(|e| StoreError::new("SERIALIZATION_FAILED", e.to_string()))
    }

    pub(crate) async fn clear(
        &self,
        db: &MsgDbManager,
        scope_key: &str,
        kinds: Option<Vec<String>>,
        older_than_ms: Option<i64>,
        all: bool,
    ) -> Result<MediaClearResult, StoreError> {
        let val = db
            .execute(
                scope_key,
                StoreCommand::MediaClear {
                    kinds,
                    older_than_ms,
                    all,
                },
            )
            .await?;
        let db_res: MediaClearDbResult = serde_json::from_value(val)
            .map_err(|e| StoreError::new("SERIALIZATION_FAILED", e.to_string()))?;
        remove_files_best_effort(db_res.deleted_paths);
        Ok(MediaClearResult {
            deleted_count: db_res.deleted_count,
            freed_bytes: db_res.freed_bytes,
        })
    }

    /// 在缓存目录中定位 `<scopeKey>/<kind>/<hash>.*` 文件（供自定义协议处理器使用）。
    pub(crate) fn locate_cached_file(
        &self,
        scope_key: &str,
        kind: &str,
        hash: &str,
    ) -> Option<(PathBuf, String)> {
        let dir = self.cache_root.join(scope_key).join(kind);
        let prefix = format!("{hash}.");
        let entries = fs::read_dir(&dir).ok()?;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if name_str.starts_with(&prefix) && !name_str.contains(".tmp.") {
                let path = entry.path();
                if path.is_file() {
                    let ext = path
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    let mime = mime_for_ext(&ext, kind).to_string();
                    return Some((path, mime));
                }
            }
        }
        None
    }
}

pub(crate) fn resolve_media_cache_root(app: &AppHandle) -> PathBuf {
    if let Ok(dir) = app.path().app_cache_dir() {
        return dir.join("msg-media");
    }
    if let Ok(dir) = app.path().app_data_dir() {
        return dir.join("msg-media");
    }
    std::env::temp_dir().join("snack").join("msg-media")
}

pub(crate) fn default_quota_for_kind(_kind: &str) -> u64 {
    QUOTA_TOTAL_MEDIA_BYTES
}

pub(crate) fn is_valid_scope_key(scope_key: &str) -> bool {
    scope_key.len() == 32 && scope_key.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn validate_blake3_hex(hash: &str) -> Result<String, StoreError> {
    let trimmed = hash.trim().to_ascii_lowercase();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(StoreError::new(
            "INVALID_MEDIA_HASH",
            "media hash must be a 64-char hex BLAKE3 digest",
        ));
    }
    Ok(trimmed)
}

pub(crate) fn validate_media_kind(kind: &str) -> Result<&'static str, StoreError> {
    match kind.trim() {
        "thumb" => Ok("thumb"),
        "image" => Ok("image"),
        "cover" => Ok("cover"),
        "video" => Ok("video"),
        "file" => Ok("file"),
        _ => Err(StoreError::new(
            "INVALID_MEDIA_KIND",
            "media kind must be thumb, image, cover, video, or file",
        )),
    }
}

pub(crate) fn build_protocol_url(scope_key: &str, kind: &str, hash: &str) -> String {
    #[cfg(target_os = "windows")]
    {
        format!("http://{MEDIA_CACHE_SCHEME}.localhost/{scope_key}/{kind}/{hash}")
    }
    #[cfg(not(target_os = "windows"))]
    {
        format!("{MEDIA_CACHE_SCHEME}://{scope_key}/{kind}/{hash}")
    }
}

/// 解析自定义协议 URI 中的 `(scopeKey, kind, hash)`：
/// - macOS/Linux: `snack-media-cache://<scopeKey>/<kind>/<blake3>`
/// - Windows WebView2: `http://snack-media-cache.localhost/<scopeKey>/<kind>/<blake3>` 或 `snack-media-cache://localhost/<scopeKey>/<kind>/<blake3>`
pub(crate) fn parse_protocol_uri(uri: &tauri::http::Uri) -> Option<(String, String, String)> {
    let host = uri.host().unwrap_or("");
    let segments: Vec<&str> = uri
        .path()
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();

    let (scope_raw, kind_raw, hash_raw) = if is_valid_scope_key(host) && segments.len() == 2 {
        (host, segments[0], segments[1])
    } else if segments.len() == 3 {
        (segments[0], segments[1], segments[2])
    } else {
        return None;
    };

    if !is_valid_scope_key(scope_raw) {
        return None;
    }
    let kind = validate_media_kind(kind_raw).ok()?;
    let hash = validate_blake3_hex(hash_raw).ok()?;
    Some((scope_raw.to_ascii_lowercase(), kind.to_string(), hash))
}

/// 为主窗口 WebView 处理 `snack-media-cache://` 协议请求：
/// 校验窗口来源与当前活跃登录 scopeKey 一致后流式返回本地缓存文件（支持 HTTP Range 分段读取），并异步刷新 last_access。
pub(crate) fn handle_protocol_request(
    app: &AppHandle,
    webview_label: &str,
    request: tauri::http::Request<Vec<u8>>,
) -> tauri::http::Response<Vec<u8>> {
    if webview_label != "main" {
        return text_response(403, "forbidden");
    }
    let origin = request
        .headers()
        .get("origin")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty() && !v.bytes().any(|b| b < 0x20 || b == 0x7f))
        .map(str::to_string);

    if request.method() == tauri::http::Method::OPTIONS {
        return preflight_response(origin.as_deref());
    }

    let Some(cache) = app.try_state::<MediaCacheManager>() else {
        return text_response(503, "media cache unavailable");
    };
    let Some((scope_key, kind, hash)) = parse_protocol_uri(request.uri()) else {
        return text_response(400, "invalid media cache url");
    };
    if !cache.is_active_scope(&scope_key) {
        return text_response(403, "scope mismatch");
    }
    let Some((file_path, mime)) = cache.locate_cached_file(&scope_key, &kind, &hash) else {
        return text_response(404, "not found");
    };

    // 异步刷新 last_access，不阻塞图片/视频响应
    let app_clone = app.clone();
    let scope_clone = scope_key.clone();
    let kind_clone = kind.clone();
    let hash_clone = hash.clone();
    tauri::async_runtime::spawn(async move {
        if let Some(db) = app_clone.try_state::<MsgDbManager>() {
            let _ = db
                .execute(
                    &scope_clone,
                    StoreCommand::MediaTouch {
                        hash: hash_clone,
                        kind: kind_clone,
                        accessed_at: now_ms(),
                    },
                )
                .await;
        }
    });

    let range_header = match request.headers().get("range") {
        Some(value) => match value.to_str() {
            Ok(raw) => Some(Ok(raw)),
            Err(_) => Some(Err(())),
        },
        None => None,
    };
    serve_cached_media_file_with_origin(
        &file_path,
        &mime,
        kind == "video",
        request.method(),
        range_header,
        origin.as_deref(),
    )
}

pub(crate) fn resolve_remote_download_auth(
    window: &WebviewWindow,
    remote_url: &str,
) -> Result<(String, Option<String>), StoreError> {
    let current_url = window
        .url()
        .map_err(|err| StoreError::new("WINDOW_UNAVAILABLE", err.to_string()))?;
    let resolved = resolve_snack_file_url(&current_url, remote_url)
        .map_err(|code| StoreError::new("INVALID_MEDIA_URL", code))?;
    if resolved.origin() == current_url.origin() {
        ensure_supported_file_endpoint(&resolved)
            .map_err(|code| StoreError::new("INVALID_MEDIA_URL", code))?;
        let token = read_auth_token_cookie(window, resolved.clone()).ok();
        return Ok((resolved.to_string(), token));
    }
    if resolved.scheme() != "https" {
        return Err(StoreError::new(
            "INVALID_MEDIA_URL",
            "external media url must use https",
        ));
    }
    Ok((resolved.to_string(), None))
}

#[derive(Debug, PartialEq, Eq)]
enum ParsedRange {
    Satisfiable(u64, u64),
    Unsatisfiable,
}

fn parse_byte_range(header: &str, file_size: u64) -> Option<ParsedRange> {
    if file_size == 0 {
        return Some(ParsedRange::Unsatisfiable);
    }
    let spec = header.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (start_raw, end_raw) = spec.split_once('-')?;
    let start_raw = start_raw.trim();
    let end_raw = end_raw.trim();
    if start_raw.is_empty() {
        let suffix: u64 = end_raw.parse().ok()?;
        if suffix == 0 {
            return Some(ParsedRange::Unsatisfiable);
        }
        let start = file_size.saturating_sub(suffix);
        return Some(ParsedRange::Satisfiable(start, file_size - 1));
    }
    let start: u64 = start_raw.parse().ok()?;
    if start >= file_size {
        return Some(ParsedRange::Unsatisfiable);
    }
    let end = if end_raw.is_empty() {
        file_size - 1
    } else {
        let parsed_end: u64 = end_raw.parse().ok()?;
        if parsed_end < start {
            return Some(ParsedRange::Unsatisfiable);
        }
        parsed_end.min(file_size - 1)
    };
    Some(ParsedRange::Satisfiable(start, end))
}

pub(crate) fn serve_cached_media_file(
    path: &Path,
    mime: &str,
    is_video: bool,
    method: &tauri::http::Method,
    range_header: Option<Result<&str, ()>>,
) -> tauri::http::Response<Vec<u8>> {
    serve_cached_media_file_with_origin(path, mime, is_video, method, range_header, None)
}

fn apply_cors_headers(
    mut builder: tauri::http::response::Builder,
    origin: Option<&str>,
) -> tauri::http::response::Builder {
    if let Some(origin_value) = origin {
        builder = builder
            .header("Access-Control-Allow-Origin", origin_value)
            .header("Access-Control-Allow-Credentials", "true")
            .header("Vary", "Origin");
    } else {
        builder = builder.header("Access-Control-Allow-Origin", "*");
    }
    builder
        .header("Access-Control-Allow-Methods", "GET, HEAD, OPTIONS")
        .header("Access-Control-Allow-Headers", "Range, Content-Type")
        .header(
            "Access-Control-Expose-Headers",
            "Content-Length, Content-Range, Content-Type, Accept-Ranges",
        )
}

fn preflight_response(origin: Option<&str>) -> tauri::http::Response<Vec<u8>> {
    apply_cors_headers(tauri::http::Response::builder().status(204), origin)
        .header("Access-Control-Max-Age", "86400")
        .body(Vec::new())
        .unwrap_or_else(|_| text_response(500, "error"))
}

pub(crate) fn serve_cached_media_file_with_origin(
    path: &Path,
    mime: &str,
    is_video: bool,
    method: &tauri::http::Method,
    range_header: Option<Result<&str, ()>>,
    origin: Option<&str>,
) -> tauri::http::Response<Vec<u8>> {
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return text_response(404, "not found"),
    };
    let Ok(metadata) = file.metadata() else {
        return text_response(500, "metadata error");
    };
    let size = metadata.len();

    if method == tauri::http::Method::HEAD {
        return apply_cors_headers(tauri::http::Response::builder().status(200), origin)
            .header("Content-Type", mime)
            .header("Content-Disposition", "inline")
            .header("Content-Length", size.to_string())
            .header("Accept-Ranges", "bytes")
            .header("Cache-Control", "private, max-age=31536000, immutable")
            .body(Vec::new())
            .unwrap_or_else(|_| text_response(500, "error"));
    }

    if let Some(range_res) = range_header {
        let Ok(raw_range) = range_res else {
            return text_response(400, "invalid range");
        };
        if let Some(parsed) = parse_byte_range(raw_range, size) {
            match parsed {
                ParsedRange::Unsatisfiable => {
                    return apply_cors_headers(tauri::http::Response::builder().status(416), origin)
                        .header("Content-Range", format!("bytes */{size}"))
                        .body(Vec::new())
                        .unwrap_or_else(|_| text_response(500, "error"));
                }
                ParsedRange::Satisfiable(start, end) => {
                    let clamped_end = if is_video {
                        end.min(start.saturating_add(MAX_MEDIA_CHUNK_BYTES - 1))
                    } else {
                        end
                    };
                    let len = (clamped_end - start + 1) as usize;
                    if file.seek(SeekFrom::Start(start)).is_err() {
                        return text_response(500, "seek error");
                    }
                    let mut buf = vec![0u8; len];
                    if file.read_exact(&mut buf).is_err() {
                        return text_response(500, "read error");
                    }
                    return apply_cors_headers(tauri::http::Response::builder().status(206), origin)
                        .header("Content-Type", mime)
                        .header("Content-Disposition", "inline")
                        .header("Content-Length", len.to_string())
                        .header(
                            "Content-Range",
                            format!("bytes {start}-{clamped_end}/{size}"),
                        )
                        .header("Accept-Ranges", "bytes")
                        .header("Cache-Control", "private, max-age=31536000, immutable")
                        .body(buf)
                        .unwrap_or_else(|_| text_response(500, "error"));
                }
            }
        }
    }

    let mut body = Vec::with_capacity(size.min(MAX_MEDIA_CHUNK_BYTES) as usize);
    if file.read_to_end(&mut body).is_err() {
        return text_response(500, "read error");
    }
    apply_cors_headers(tauri::http::Response::builder().status(200), origin)
        .header("Content-Type", mime)
        .header("Content-Disposition", "inline")
        .header("Content-Length", body.len().to_string())
        .header("Accept-Ranges", "bytes")
        .header("Cache-Control", "private, max-age=31536000, immutable")
        .body(body)
        .unwrap_or_else(|_| text_response(500, "error"))
}

fn text_response(status: u16, message: &str) -> tauri::http::Response<Vec<u8>> {
    tauri::http::Response::builder()
        .status(status)
        .header("Content-Type", "text/plain; charset=utf-8")
        .header("Access-Control-Allow-Origin", "*")
        .body(message.as_bytes().to_vec())
        .unwrap_or_else(|_| tauri::http::Response::new(Vec::new()))
}

async fn atomic_replace_file(tmp_path: &Path, final_path: &Path) -> std::io::Result<()> {
    match tokio::fs::rename(tmp_path, final_path).await {
        Ok(()) => Ok(()),
        Err(_) => {
            // Windows 上目标文件已存在时 rename 可能失败，先尝试删除旧文件再重命名
            let _ = tokio::fs::remove_file(final_path).await;
            tokio::fs::rename(tmp_path, final_path).await
        }
    }
}

fn remove_files_best_effort(paths: Vec<String>) {
    if paths.is_empty() {
        return;
    }
    for p in paths {
        let _ = fs::remove_file(&p);
    }
}

fn parse_local_file_path(raw: &str) -> Result<PathBuf, StoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(StoreError::new("INVALID_LOCAL_PATH", "invalid local path"));
    }
    let path = if let Some(rest) = trimmed.strip_prefix("file://") {
        PathBuf::from(rest)
    } else {
        PathBuf::from(trimmed)
    };
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(StoreError::new(
            "INVALID_LOCAL_PATH",
            "local path must be absolute without parent traversal",
        ));
    }
    Ok(path)
}

fn default_mime_for_kind(kind: &str) -> &'static str {
    match kind {
        "video" => "video/mp4",
        "file" => "application/octet-stream",
        _ => "image/jpeg",
    }
}

fn ext_for_mime(mime: &str, kind: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/heic" => "heic",
        "image/heif" => "heif",
        "image/svg+xml" => "svg",
        "image/jpeg" | "image/jpg" => "jpg",
        "video/mp4" => "mp4",
        "video/quicktime" => "mov",
        "video/webm" => "webm",
        "application/pdf" => "pdf",
        "application/msword" => "doc",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => "docx",
        "application/vnd.ms-excel" => "xls",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => "xlsx",
        "application/vnd.ms-powerpoint" => "ppt",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => "pptx",
        "text/plain" => "txt",
        "text/markdown" => "md",
        "text/csv" => "csv",
        "text/html" => "html",
        "application/json" => "json",
        "application/xml" | "text/xml" => "xml",
        "application/zip" | "application/x-zip-compressed" => "zip",
        "application/gzip" => "gz",
        "application/x-7z-compressed" => "7z",
        "application/vnd.rar" | "application/x-rar-compressed" => "rar",
        "audio/mpeg" => "mp3",
        "audio/wav" => "wav",
        "audio/mp4" | "audio/x-m4a" => "m4a",
        "audio/ogg" => "ogg",
        _ => match kind {
            "video" => "mp4",
            "file" => "bin",
            _ => "jpg",
        },
    }
}

fn mime_for_ext(ext: &str, kind: &str) -> &'static str {
    match ext {
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "heic" => "image/heic",
        "heif" => "image/heif",
        "svg" => "image/svg+xml",
        "jpg" | "jpeg" => "image/jpeg",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "pdf" => "application/pdf",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "txt" => "text/plain",
        "md" => "text/markdown",
        "csv" => "text/csv",
        "html" => "text/html",
        "json" => "application/json",
        "xml" => "application/xml",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "7z" => "application/x-7z-compressed",
        "rar" => "application/vnd.rar",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "ogg" => "audio/ogg",
        _ => default_mime_for_kind(kind),
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
