use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::mpsc;

use super::store::StoreCommand;
use super::MsgDbManager;

const OCR_QUEUE_CAPACITY: usize = 256;
const MAX_OCR_IMAGE_BYTES: u64 = 20 * 1024 * 1024;
const OCR_SINGLE_TIMEOUT: Duration = Duration::from_secs(5);
const OCR_THROTTLE_DELAY: Duration = Duration::from_millis(150);
const OCR_MEETING_BACKOFF_DELAY: Duration = Duration::from_secs(2);
const OCR_MEETING_MAX_WAIT_ROUNDS: usize = 15;

#[derive(Debug, Clone)]
pub(crate) enum OcrRecognizeOutcome {
    Done { text: String, engine: &'static str },
    Empty,
    Unsupported(&'static str),
    Failed(&'static str),
}

#[derive(Debug, Clone)]
struct OcrJob {
    scope_key: String,
    hash: String,
    source_kind: String,
    path: PathBuf,
}

pub(crate) struct OcrWorker {
    sender: mpsc::Sender<OcrJob>,
    inflight: Arc<Mutex<HashSet<(String, String)>>>,
}

impl OcrWorker {
    pub(crate) fn spawn(app: AppHandle) -> Self {
        let (tx, mut rx) = mpsc::channel::<OcrJob>(OCR_QUEUE_CAPACITY);
        let inflight = Arc::new(Mutex::new(HashSet::<(String, String)>::new()));
        let inflight_worker = Arc::clone(&inflight);

        tauri::async_runtime::spawn(async move {
            while let Some(job) = rx.recv().await {
                run_single_ocr_job(&app, &job).await;
                if let Ok(mut guard) = inflight_worker.lock() {
                    guard.remove(&(job.scope_key.clone(), job.hash.clone()));
                }
                tokio::time::sleep(OCR_THROTTLE_DELAY).await;
            }
        });

        Self {
            sender: tx,
            inflight,
        }
    }

    pub(crate) fn enqueue(
        &self,
        scope_key: &str,
        hash: &str,
        kind: &str,
        path: &str,
        mime_type: &str,
        size: u64,
    ) {
        if !is_platform_ocr_supported() {
            return;
        }
        if !should_enqueue_for_ocr(kind, mime_type, size) {
            return;
        }
        let key = (scope_key.to_string(), hash.to_ascii_lowercase());
        if let Ok(mut guard) = self.inflight.lock() {
            if !guard.insert(key.clone()) {
                return;
            }
        }
        let job = OcrJob {
            scope_key: key.0,
            hash: key.1,
            source_kind: kind.to_string(),
            path: PathBuf::from(path),
        };
        if self.sender.try_send(job).is_err() {
            if let Ok(mut guard) = self.inflight.lock() {
                guard.remove(&(scope_key.to_string(), hash.to_ascii_lowercase()));
            }
        }
    }
}

pub(crate) fn should_enqueue_for_ocr(kind: &str, mime_type: &str, size: u64) -> bool {
    if kind != "image" && kind != "thumb" {
        return false;
    }
    if size == 0 || size > MAX_OCR_IMAGE_BYTES {
        return false;
    }
    let mime = mime_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if matches!(mime.as_str(), "image/svg+xml" | "image/gif") {
        return false;
    }
    true
}

pub(crate) fn is_platform_ocr_supported() -> bool {
    #[cfg(target_os = "macos")]
    {
        true
    }
    #[cfg(target_os = "windows")]
    {
        super::ocr_windows::is_windows_ocr_supported()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        false
    }
}

async fn run_single_ocr_job(app: &AppHandle, job: &OcrJob) {
    // 会议录音/转写活跃时退避，避免争抢 CPU/ANE 资源
    for _ in 0..OCR_MEETING_MAX_WAIT_ROUNDS {
        if crate::meeting::desktop_update_block_reason(app).is_none() {
            break;
        }
        tokio::time::sleep(OCR_MEETING_BACKOFF_DELAY).await;
    }

    let Some(db) = app.try_state::<MsgDbManager>() else {
        return;
    };

    let should_run = match db
        .execute(
            &job.scope_key,
            StoreCommand::OcrShouldRun {
                hash: job.hash.clone(),
                source_kind: job.source_kind.clone(),
            },
        )
        .await
    {
        Ok(val) => val.as_bool().unwrap_or(false),
        Err(_) => return,
    };

    if !should_run {
        return;
    }

    if !job.path.is_file() {
        let _ = db
            .execute(
                &job.scope_key,
                StoreCommand::OcrSaveResult {
                    hash: job.hash.clone(),
                    status: "failed".to_string(),
                    ocr_text: String::new(),
                    engine: platform_engine_name().to_string(),
                    source_kind: job.source_kind.clone(),
                    error_code: Some("FILE_MISSING".to_string()),
                },
            )
            .await;
        return;
    }

    let path_for_ocr = job.path.clone();
    let outcome = match tokio::time::timeout(
        OCR_SINGLE_TIMEOUT,
        tokio::task::spawn_blocking(move || recognize_text_from_file(&path_for_ocr)),
    )
    .await
    {
        Ok(Ok(res)) => res,
        Ok(Err(_)) => OcrRecognizeOutcome::Failed("OCR_TASK_PANICKED"),
        Err(_) => OcrRecognizeOutcome::Failed("OCR_TIMEOUT"),
    };

    let (status, ocr_text, engine, error_code) = match outcome {
        OcrRecognizeOutcome::Done { text, engine } => ("done", text, engine, None),
        OcrRecognizeOutcome::Empty => ("empty", String::new(), platform_engine_name(), None),
        OcrRecognizeOutcome::Unsupported(code) => (
            "unsupported",
            String::new(),
            platform_engine_name(),
            Some(code.to_string()),
        ),
        OcrRecognizeOutcome::Failed(code) => (
            "failed",
            String::new(),
            platform_engine_name(),
            Some(code.to_string()),
        ),
    };

    if let Ok(val) = db
        .execute(
            &job.scope_key,
            StoreCommand::OcrSaveResult {
                hash: job.hash.clone(),
                status: status.to_string(),
                ocr_text,
                engine: engine.to_string(),
                source_kind: job.source_kind.clone(),
                error_code,
            },
        )
        .await
    {
        let updated_messages = val
            .get("updatedMessages")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        if updated_messages > 0 {
            let _ = app.emit(
                "msgdb.changed",
                serde_json::json!({
                    "kind": "search_index",
                    "hash": job.hash,
                    "updatedMessages": updated_messages,
                }),
            );
        }
    }
}

fn platform_engine_name() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "apple_vision"
    }
    #[cfg(target_os = "windows")]
    {
        "windows_ocr"
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        "unsupported"
    }
}

#[cfg(target_os = "macos")]
extern "C" {
    fn snack_macos_recognize_text_from_file(
        file_path: *const std::ffi::c_char,
        out_status: *mut std::ffi::c_int,
    ) -> *mut std::ffi::c_char;
    fn snack_ocr_free_string(ptr: *mut std::ffi::c_char);
}

pub(crate) fn recognize_text_from_file(path: &Path) -> OcrRecognizeOutcome {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::{CStr, CString};
        let Some(path_str) = path.to_str() else {
            return OcrRecognizeOutcome::Failed("INVALID_UTF8_PATH");
        };
        let Ok(c_path) = CString::new(path_str) else {
            return OcrRecognizeOutcome::Failed("INVALID_CSTRING_PATH");
        };
        let mut status: std::ffi::c_int = 4;
        let raw_ptr = unsafe { snack_macos_recognize_text_from_file(c_path.as_ptr(), &mut status) };
        let text = if !raw_ptr.is_null() {
            let extracted = unsafe { CStr::from_ptr(raw_ptr).to_string_lossy().into_owned() };
            unsafe { snack_ocr_free_string(raw_ptr) };
            extracted
        } else {
            String::new()
        };
        match status {
            0 if !text.trim().is_empty() => OcrRecognizeOutcome::Done {
                text,
                engine: "apple_vision",
            },
            0 | 1 => OcrRecognizeOutcome::Empty,
            2 => OcrRecognizeOutcome::Unsupported("APPLE_VISION_UNSUPPORTED"),
            3 => OcrRecognizeOutcome::Failed("INVALID_IMAGE"),
            _ => OcrRecognizeOutcome::Failed("APPLE_VISION_ERROR"),
        }
    }
    #[cfg(target_os = "windows")]
    {
        super::ocr_windows::recognize_text_windows(path)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = path;
        OcrRecognizeOutcome::Unsupported("PLATFORM_UNSUPPORTED")
    }
}
