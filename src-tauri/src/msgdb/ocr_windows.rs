use std::path::Path;

use windows::core::HSTRING;
use windows::Globalization::Language;
use windows::Graphics::Imaging::BitmapDecoder;
use windows::Media::Ocr::OcrEngine;
use windows::Storage::{FileAccessMode, StorageFile};

use super::ocr::OcrRecognizeOutcome;

const MIN_OCR_IMAGE_DIMENSION: u32 = 64;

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
    create_ocr_engine().is_some()
}

pub(crate) fn recognize_text_windows(path: &Path) -> OcrRecognizeOutcome {
    let Some(engine) = create_ocr_engine() else {
        return OcrRecognizeOutcome::Unsupported("WINDOWS_OCR_LANGUAGE_MISSING");
    };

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

    let bitmap = match decoder.GetSoftwareBitmapAsync().and_then(|op| op.get()) {
        Ok(b) => b,
        Err(_) => return OcrRecognizeOutcome::Failed("SOFTWARE_BITMAP_FAILED"),
    };

    let result = match engine.RecognizeAsync(&bitmap).and_then(|op| op.get()) {
        Ok(r) => r,
        Err(_) => return OcrRecognizeOutcome::Failed("OCR_RECOGNIZE_FAILED"),
    };

    let mut lines: Vec<String> = Vec::new();
    if let Ok(ocr_lines) = result.Lines() {
        for line in ocr_lines {
            if let Ok(text) = line.Text() {
                let s = text.to_string();
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    lines.push(trimmed.to_string());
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
