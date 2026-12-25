use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender, SyncSender};
use std::sync::OnceLock;
use std::time::Duration;

use windows::core::HSTRING;
use windows::Globalization::Language;
use windows::Graphics::Imaging::{
    BitmapAlphaMode, BitmapDecoder, BitmapInterpolationMode, BitmapPixelFormat, BitmapTransform,
    ColorManagementMode, ExifOrientationMode,
};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::{FileAccessMode, StorageFile};
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN, THREAD_PRIORITY_LOWEST,
};
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

use super::ocr::OcrRecognizeOutcome;
use super::search::is_cjk_char;

const MIN_OCR_IMAGE_DIMENSION: u32 = 64;
const MAX_OCR_IMAGE_DIMENSION: u32 = 2048;
const ENGINE_IDLE_RELEASE_TIMEOUT: Duration = Duration::from_secs(30);

enum WinOcrRequest {
    IsSupported(SyncSender<bool>),
    Recognize(PathBuf, SyncSender<OcrRecognizeOutcome>),
}

static WIN_OCR_THREAD: OnceLock<Option<Sender<WinOcrRequest>>> = OnceLock::new();

fn lower_current_thread_priority() {
    unsafe {
        let current = GetCurrentThread();
        // Background mode lowers CPU, I/O, and memory page priority together so OCR
        // yields to recording, transcription, and UI work.
        if SetThreadPriority(current, THREAD_MODE_BACKGROUND_BEGIN).is_err() {
            let _ = SetThreadPriority(current, THREAD_PRIORITY_LOWEST);
        }
    }
}

fn compute_scaled_dimensions(width: u32, height: u32, max_dim: u32) -> (u32, u32) {
    let longest = width.max(height);
    if longest <= max_dim || longest == 0 {
        return (width, height);
    }
    let scale = max_dim as f64 / longest as f64;
    let scaled_w = ((width as f64 * scale).round() as u32).max(1);
    let scaled_h = ((height as f64 * scale).round() as u32).max(1);
    (scaled_w, scaled_h)
}

fn win_ocr_sender() -> Option<&'static Sender<WinOcrRequest>> {
    WIN_OCR_THREAD
        .get_or_init(|| {
            let (tx, rx) = mpsc::channel::<WinOcrRequest>();
            let spawned = std::thread::Builder::new()
                .name("snack-windows-ocr".to_string())
                .spawn(move || {
                    lower_current_thread_priority();

                    // Initialize WinRT MTA once on this dedicated thread and keep it alive for
                    // the process lifetime. Calling RoUninitialize on transient worker threads
                    // can tear down the process MTA while `windows-core` still holds cached
                    // static IActivationFactory pointers, causing STATUS_ACCESS_VIOLATION.
                    let init = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
                    let winrt_ready = match init {
                        Ok(()) => true,
                        Err(err) if err.code() == RPC_E_CHANGED_MODE => true,
                        Err(_) => false,
                    };

                    let mut cached_engine: Option<OcrEngine> = None;

                    loop {
                        let req = match rx.recv_timeout(ENGINE_IDLE_RELEASE_TIMEOUT) {
                            Ok(req) => req,
                            Err(RecvTimeoutError::Timeout) => {
                                // Release OcrEngine memory when idle.
                                cached_engine = None;
                                continue;
                            }
                            Err(RecvTimeoutError::Disconnected) => break,
                        };

                        match req {
                            WinOcrRequest::IsSupported(reply) => {
                                let supported = if !winrt_ready {
                                    false
                                } else {
                                    if cached_engine.is_none() {
                                        cached_engine = create_ocr_engine();
                                    }
                                    cached_engine.is_some()
                                };
                                let _ = reply.send(supported);
                            }
                            WinOcrRequest::Recognize(path, reply) => {
                                let outcome = if !winrt_ready {
                                    OcrRecognizeOutcome::Failed("WINRT_INIT_FAILED")
                                } else {
                                    if cached_engine.is_none() {
                                        cached_engine = create_ocr_engine();
                                    }
                                    match cached_engine.as_ref() {
                                        Some(engine) => recognize_with_engine(engine, &path),
                                        None => OcrRecognizeOutcome::Unsupported(
                                            "WINDOWS_OCR_LANGUAGE_MISSING",
                                        ),
                                    }
                                };
                                let _ = reply.send(outcome);
                            }
                        }
                    }
                });
            spawned.ok().map(|_| tx)
        })
        .as_ref()
}

fn create_ocr_engine() -> Option<OcrEngine> {
    if let Ok(zh_lang) = Language::CreateLanguage(&HSTRING::from("zh-Hans-CN")) {
        if OcrEngine::IsLanguageSupported(&zh_lang).unwrap_or(false) {
            if let Ok(engine) = OcrEngine::TryCreateFromLanguage(&zh_lang) {
                return Some(engine);
            }
        }
    }
    OcrEngine::TryCreateFromUserProfileLanguages().ok()
}

pub(crate) fn is_windows_ocr_supported() -> bool {
    let Some(sender) = win_ocr_sender() else {
        return false;
    };
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    if sender.send(WinOcrRequest::IsSupported(reply_tx)).is_err() {
        return false;
    }
    reply_rx.recv().unwrap_or(false)
}

fn is_cjk_or_fullwidth(ch: char) -> bool {
    if is_cjk_char(ch) {
        return true;
    }
    let code = ch as u32;
    (0x3000..=0x303F).contains(&code) || (0xFF00..=0xFFEF).contains(&code)
}

/// Windows WinRT `OcrEngine` (especially `zh-Hans-CN`) inserts spaces between every CJK
/// character (e.g. `"新 能 源"` or `"金 额 8800 元"`). Collapse whitespace adjacent to CJK or
/// fullwidth characters while preserving spaces between ASCII words.
pub(crate) fn normalize_windows_ocr_line(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    let mut out = String::with_capacity(trimmed.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_whitespace() {
            let prev = out.chars().last();
            while i < chars.len() && chars[i].is_whitespace() {
                i += 1;
            }
            let next = chars.get(i).copied();
            if let (Some(p), Some(n)) = (prev, next) {
                if !is_cjk_or_fullwidth(p) && !is_cjk_or_fullwidth(n) {
                    out.push(' ');
                }
            }
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

pub(crate) fn recognize_text_windows(path: &Path) -> OcrRecognizeOutcome {
    let Some(sender) = win_ocr_sender() else {
        return OcrRecognizeOutcome::Failed("WINRT_WORKER_UNAVAILABLE");
    };
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    if sender
        .send(WinOcrRequest::Recognize(path.to_path_buf(), reply_tx))
        .is_err()
    {
        return OcrRecognizeOutcome::Failed("WINRT_WORKER_UNAVAILABLE");
    }
    reply_rx
        .recv()
        .unwrap_or(OcrRecognizeOutcome::Failed("WINRT_WORKER_DISCONNECTED"))
}

fn recognize_with_engine(engine: &OcrEngine, path: &Path) -> OcrRecognizeOutcome {
    let abs_path = match std::fs::canonicalize(path) {
        Ok(p) => p,
        Err(_) => path.to_path_buf(),
    };
    let path_str = abs_path
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .to_string();

    let file = match StorageFile::GetFileFromPathAsync(&HSTRING::from(&path_str))
        .and_then(|op| op.get())
    {
        Ok(f) => f,
        Err(_) => return OcrRecognizeOutcome::Failed("OPEN_STORAGE_FILE_FAILED"),
    };

    let stream = match file
        .OpenAsync(FileAccessMode::Read)
        .and_then(|op| op.get())
    {
        Ok(s) => s,
        Err(_) => return OcrRecognizeOutcome::Failed("OPEN_STREAM_FAILED"),
    };

    let decoder = match BitmapDecoder::CreateAsync(&stream).and_then(|op| op.get()) {
        Ok(d) => d,
        Err(_) => return OcrRecognizeOutcome::Failed("BITMAP_DECODE_FAILED"),
    };

    let width = decoder.PixelWidth().unwrap_or(0);
    let height = decoder.PixelHeight().unwrap_or(0);
    if width < MIN_OCR_IMAGE_DIMENSION || height < MIN_OCR_IMAGE_DIMENSION {
        return OcrRecognizeOutcome::Empty;
    }

    // Decode directly to 1-byte-per-pixel Gray8 and downscale oversized images
    // (longest edge <= 2048px) to cut peak memory by >= 75% and reduce CPU time.
    let (scaled_w, scaled_h) = compute_scaled_dimensions(width, height, MAX_OCR_IMAGE_DIMENSION);
    let transform = BitmapTransform::new().ok();
    if let Some(ref t) = transform {
        if scaled_w != width || scaled_h != height {
            let _ = t.SetScaledWidth(scaled_w);
            let _ = t.SetScaledHeight(scaled_h);
            let _ = t.SetInterpolationMode(BitmapInterpolationMode::Linear);
        }
    }

    let bitmap = match transform
        .as_ref()
        .and_then(|t| {
            decoder
                .GetSoftwareBitmapTransformedAsync(
                    BitmapPixelFormat::Gray8,
                    BitmapAlphaMode::Ignore,
                    t,
                    ExifOrientationMode::RespectExifOrientation,
                    ColorManagementMode::DoNotColorManage,
                )
                .and_then(|op| op.get())
                .ok()
        })
        .or_else(|| {
            decoder
                .GetSoftwareBitmapAsync()
                .and_then(|op| op.get())
                .ok()
        }) {
        Some(b) => b,
        None => return OcrRecognizeOutcome::Failed("SOFTWARE_BITMAP_FAILED"),
    };

    let result = match engine.RecognizeAsync(&bitmap).and_then(|op| op.get()) {
        Ok(r) => r,
        Err(_) => return OcrRecognizeOutcome::Failed("OCR_RECOGNIZE_FAILED"),
    };

    let mut lines: Vec<String> = Vec::new();
    if let Ok(ocr_lines) = result.Lines() {
        for line in ocr_lines {
            if let Ok(text) = line.Text() {
                let normalized = normalize_windows_ocr_line(&text.to_string());
                if !normalized.is_empty() {
                    lines.push(normalized);
                }
            }
        }
    }

    let joined = lines.join("\n");
    if joined.trim().is_empty() {
        OcrRecognizeOutcome::Empty
    } else {
        OcrRecognizeOutcome::Done {
            text: joined,
            engine: "windows_ocr",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        compute_scaled_dimensions, is_windows_ocr_supported, normalize_windows_ocr_line,
        recognize_text_windows, MAX_OCR_IMAGE_DIMENSION,
    };
    use crate::msgdb::ocr::OcrRecognizeOutcome;
    use std::path::Path;

    #[test]
    fn compute_scaled_dimensions_caps_longest_edge() {
        assert_eq!(
            compute_scaled_dimensions(800, 600, MAX_OCR_IMAGE_DIMENSION),
            (800, 600)
        );
        assert_eq!(
            compute_scaled_dimensions(4096, 2048, MAX_OCR_IMAGE_DIMENSION),
            (2048, 1024)
        );
        assert_eq!(
            compute_scaled_dimensions(1500, 3000, MAX_OCR_IMAGE_DIMENSION),
            (1024, 2048)
        );
    }

    #[test]
    fn normalize_collapses_cjk_spaces_and_preserves_ascii_word_spaces() {
        assert_eq!(
            normalize_windows_ocr_line("无 SIM 卡 兮 Snack 囗 新 能 源"),
            "无SIM卡兮Snack囗新能源"
        );
        assert_eq!(
            normalize_windows_ocr_line("金 额 8800 元"),
            "金额8800元"
        );
        assert_eq!(
            normalize_windows_ocr_line("Hello   World 123"),
            "Hello World 123"
        );
        assert_eq!(
            normalize_windows_ocr_line("管 理 者 场 景 测 试 12 ： 17"),
            "管理者场景测试12：17"
        );
        assert_eq!(
            normalize_windows_ocr_line("  Hello 中 文 World  "),
            "Hello中文World"
        );
    }

    #[test]
    fn winrt_ocr_check_works_on_fresh_worker_thread() {
        let supported = std::thread::spawn(is_windows_ocr_supported)
            .join()
            .expect("worker thread should not panic");
        // Verify we can also invoke recognize_text_windows on a fresh thread without
        // hitting WINRT_INIT_FAILED.
        let outcome = std::thread::spawn(|| {
            recognize_text_windows(Path::new(r"C:\nonexistent-snack-ocr-test-file.png"))
        })
        .join()
        .expect("worker thread should not panic");
        if supported {
            assert!(matches!(
                outcome,
                OcrRecognizeOutcome::Failed("OPEN_STORAGE_FILE_FAILED")
            ));

            // Also verify Gray8 + BitmapTransform pipeline on a real blank PNG image.
            let tmp = tempfile::NamedTempFile::with_suffix(".png").unwrap();
            let img = image::RgbImage::from_pixel(128, 128, image::Rgb([255, 255, 255]));
            img.save(tmp.path()).unwrap();
            let img_outcome = recognize_text_windows(tmp.path());
            assert!(
                matches!(img_outcome, OcrRecognizeOutcome::Empty),
                "expected Empty for blank white PNG, got {img_outcome:?}"
            );
        } else {
            assert!(matches!(
                outcome,
                OcrRecognizeOutcome::Unsupported("WINDOWS_OCR_LANGUAGE_MISSING")
            ));
        }
    }
}
