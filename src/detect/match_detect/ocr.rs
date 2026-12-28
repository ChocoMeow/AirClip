//! Windows.Media.Ocr engine wrapper with multi-language fallback and sticky preferred recognizer.

use super::rule::SampleFrame;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::OnceLock;
use windows::core::{Result, HSTRING};
use windows::Globalization::Language;
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Security::Cryptography::CryptographicBuffer;

fn engine_for(tag: &str) -> Option<OcrEngine> {
    let lang = Language::CreateLanguage(&HSTRING::from(tag)).ok()?;
    OcrEngine::IsLanguageSupported(&lang)
        .ok()?
        .then(|| OcrEngine::TryCreateFromLanguage(&lang).ok())?
}

fn engines() -> Vec<OcrEngine> {
    let mut out = Vec::new();
    let mut push = |engine: OcrEngine| {
        let tag = engine
            .RecognizerLanguage()
            .ok()
            .and_then(|l| l.LanguageTag().ok());
        let dup = out.iter().any(|old: &OcrEngine| {
            old.RecognizerLanguage()
                .ok()
                .and_then(|l| l.LanguageTag().ok())
                == tag
        });
        if !dup {
            out.push(engine);
        }
    };
    if let Ok(engine) = OcrEngine::TryCreateFromUserProfileLanguages() {
        push(engine);
    }
    for tag in ["en-US", "zh-Hant"] {
        if let Some(engine) = engine_for(tag) {
            push(engine);
        }
    }
    out
}

pub fn read_text(frame: &SampleFrame, stop_if: impl Fn(&str) -> bool) -> Result<String> {
    static ENGINES: OnceLock<Vec<OcrEngine>> = OnceLock::new();
    static PREFERRED: AtomicUsize = AtomicUsize::new(0);
    let engines = ENGINES.get_or_init(engines);
    if engines.is_empty() {
        return Err(windows::core::Error::new(
            windows::Win32::Foundation::E_FAIL,
            "no Windows OCR language is installed",
        ));
    }
    let buffer = CryptographicBuffer::CreateFromByteArray(&frame.bgra)?;
    let bitmap = SoftwareBitmap::CreateCopyFromBuffer(
        &buffer,
        BitmapPixelFormat::Bgra8,
        frame.width as i32,
        frame.height as i32,
    )?;
    let first = PREFERRED.load(Relaxed).min(engines.len() - 1);
    let mut text = String::new();
    for offset in 0..engines.len() {
        let idx = (first + offset) % engines.len();
        let result = engines[idx].RecognizeAsync(&bitmap)?.join()?;
        if let Ok(part) = result.Text() {
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(&part.to_string());
            if stop_if(&text) {
                PREFERRED.store(idx, Relaxed);
                break;
            }
        }
    }
    Ok(text)
}
