//! Apex Legends match detection from already-captured frames.
//! Keyword matching and the state machine are pure Rust so they can be unit tested.
//! OCR uses Windows.Media.Ocr on a downscaled copy of the game window; the game process is never opened.

use std::time::{Duration, Instant};

/// Downscaled BGRA frame used only for on-screen text. Never written to disk.
#[derive(Clone)]
pub struct SampleFrame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

impl SampleFrame {
    /// Nearest-neighbour shrink so OCR stays cheap. `pitch` is the GPU row stride in bytes.
    pub fn from_mapped(src: &[u8], src_w: u32, src_h: u32, pitch: u32, max_w: u32) -> Option<Self> {
        if src_w < 2 || src_h < 2 || pitch < src_w.saturating_mul(4) {
            return None;
        }
        let scale = (src_w as f32 / max_w.max(2) as f32).max(1.0);
        let width = ((src_w as f32 / scale) as u32).max(2) & !1;
        let height = ((src_h as f32 / scale) as u32).max(2) & !1;
        let mut bgra = vec![0u8; (width * height * 4) as usize];
        for y in 0..height {
            let sy = (y as u64 * src_h as u64 / height as u64) as u32;
            let row = (sy * pitch) as usize;
            for x in 0..width {
                let sx = (x as u64 * src_w as u64 / width as u64) as u32;
                let si = row + (sx * 4) as usize;
                let di = ((y * width + x) * 4) as usize;
                if si + 4 <= src.len() && di + 4 <= bgra.len() {
                    bgra[di..di + 4].copy_from_slice(&src[si..si + 4]);
                }
            }
        }
        Some(Self {
            width,
            height,
            bgra,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sight {
    None,
    LegendSelect,
    SquadEliminated,
    ChampionWin,
    ChampionIntro,
    FiringRange,
}

fn fold(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric() || !c.is_ascii())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

fn has_any(folded: &str, keys: &[&str]) -> bool {
    keys.iter().any(|k| folded.contains(&fold(k)))
}

/// Classify OCR text from one frame. Intro champion screens are kept separate from a match win.
pub fn classify(text: &str) -> Sight {
    let f = fold(text);
    if f.is_empty() {
        return Sight::None;
    }
    if has_any(
        &f,
        &[
            "firing range",
            "射擊訓練場",
            "射击训练场",
            "射撃訓練場",
            "訓練場",
            "训练场",
        ],
    ) {
        return Sight::FiringRange;
    }
    if has_any(
        &f,
        &[
            "select your legend",
            "select legend",
            "選擇傳奇",
            "选择传奇",
            "選擇你的傳奇",
            "选择你的传奇",
            "レジェンドを選択",
            "レジェンド選択",
        ],
    ) {
        return Sight::LegendSelect;
    }
    if has_any(
        &f,
        &[
            "squad eliminated",
            "小隊淘汰",
            "小队淘汰",
            "部隊全滅",
            "部队全灭",
        ],
    ) {
        return Sight::SquadEliminated;
    }
    if has_any(
        &f,
        &[
            "here are your apex champions",
            "here are your champions",
            "champion squad",
            "上屆冠軍",
            "上届冠军",
            "前回のチャンピオン",
        ],
    ) {
        return Sight::ChampionIntro;
    }
    if has_any(
        &f,
        &[
            "you are the apex champions",
            "you are the champions",
            "你是巔峰冠軍",
            "你们是巅峰冠军",
            "你們是巔峰冠軍",
            "あなたたちはチャンピオン",
            "チャンピオンになった",
        ],
    ) {
        return Sight::ChampionWin;
    }
    Sight::None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    None,
    Start,
    Save,
    Discard,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    Recording,
    Cooldown,
}

/// Consecutive hits before a sighting is trusted, and a grace period so the opening champion
/// intro cannot end a match that has only just started.
pub struct Detector {
    phase: Phase,
    pending: Sight,
    hits: u32,
    started: Option<Instant>,
    max: Duration,
    grace: Duration,
}

const NEED: u32 = 2;

impl Detector {
    pub fn new(max_minutes: u32) -> Self {
        Self {
            phase: Phase::Idle,
            pending: Sight::None,
            hits: 0,
            started: None,
            max: Duration::from_secs(max_minutes.max(1) as u64 * 60),
            grace: Duration::from_secs(90),
        }
    }

    pub fn recording(&self) -> bool {
        self.phase == Phase::Recording
    }

    pub fn observe(&mut self, sight: Sight, now: Instant) -> Action {
        if self.phase == Phase::Recording
            && self
                .started
                .is_some_and(|t| now.saturating_duration_since(t) >= self.max)
        {
            self.enter_cooldown();
            return Action::Save;
        }
        if sight == Sight::None {
            self.pending = Sight::None;
            self.hits = 0;
            if self.phase == Phase::Cooldown {
                self.phase = Phase::Idle;
            }
            return Action::None;
        }
        if sight == self.pending {
            self.hits += 1;
        } else {
            self.pending = sight;
            self.hits = 1;
        }
        if self.hits < NEED {
            return Action::None;
        }
        match (self.phase, sight) {
            (Phase::Idle, Sight::LegendSelect) => {
                self.phase = Phase::Recording;
                self.started = Some(now);
                Action::Start
            }
            (Phase::Recording, Sight::FiringRange) => {
                self.enter_cooldown();
                Action::Discard
            }
            (Phase::Recording, Sight::SquadEliminated | Sight::ChampionWin)
                if self
                    .started
                    .is_some_and(|t| now.saturating_duration_since(t) >= self.grace) =>
            {
                self.enter_cooldown();
                Action::Save
            }
            (Phase::Cooldown, Sight::LegendSelect) => Action::None,
            _ => Action::None,
        }
    }

    fn enter_cooldown(&mut self) {
        self.phase = Phase::Cooldown;
        self.started = None;
        self.pending = Sight::None;
        self.hits = 0;
    }
}

/// Read on-screen text with every available OCR engine we care about, then join the results.
#[cfg(windows)]
pub fn read_text(frame: &SampleFrame) -> windows::core::Result<String> {
    ocr::read_text(frame)
}

#[cfg(windows)]
mod ocr {
    use super::SampleFrame;
    use windows::core::{Result, HSTRING};
    use windows::Globalization::Language;
    use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
    use windows::Media::Ocr::OcrEngine;
    use windows::Security::Cryptography::CryptographicBuffer;

    fn engine_for(tag: &str) -> Option<OcrEngine> {
        let lang = Language::CreateLanguage(&HSTRING::from(tag)).ok()?;
        if !OcrEngine::IsLanguageSupported(&lang).ok()? {
            return None;
        }
        OcrEngine::TryCreateFromLanguage(&lang).ok()
    }

    fn engines() -> Vec<OcrEngine> {
        let mut out = Vec::new();
        if let Ok(e) = OcrEngine::TryCreateFromUserProfileLanguages() {
            out.push(e);
        }
        for tag in [
            "en-US", "zh-Hant", "zh-TW", "zh-Hans", "zh-CN", "ja", "ja-JP",
        ] {
            if let Some(e) = engine_for(tag) {
                let already = out.iter().any(|old| {
                    old.RecognizerLanguage()
                        .ok()
                        .and_then(|l| l.LanguageTag().ok())
                        == e.RecognizerLanguage()
                            .ok()
                            .and_then(|l| l.LanguageTag().ok())
                });
                if !already {
                    out.push(e);
                }
            }
        }
        out
    }

    pub fn read_text(frame: &SampleFrame) -> Result<String> {
        use std::sync::OnceLock;
        static ENGINES: OnceLock<Vec<OcrEngine>> = OnceLock::new();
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
        let mut text = String::new();
        for engine in engines {
            let result = engine.RecognizeAsync(&bitmap)?.join()?;
            if let Ok(t) = result.Text() {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(&t.to_string());
            }
        }
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_multilingual_match_screens() {
        assert_eq!(classify("SELECT YOUR LEGEND"), Sight::LegendSelect);
        assert_eq!(classify("選擇傳奇"), Sight::LegendSelect);
        assert_eq!(classify("选择传奇"), Sight::LegendSelect);
        assert_eq!(classify("レジェンドを選択"), Sight::LegendSelect);
        assert_eq!(classify("SQUAD ELIMINATED"), Sight::SquadEliminated);
        assert_eq!(classify("小隊淘汰"), Sight::SquadEliminated);
        assert_eq!(classify("部隊全滅"), Sight::SquadEliminated);
        assert_eq!(
            classify("HERE ARE YOUR APEX CHAMPIONS"),
            Sight::ChampionIntro
        );
        assert_eq!(classify("YOU ARE THE APEX CHAMPIONS"), Sight::ChampionWin);
        assert_eq!(classify("FIRING RANGE"), Sight::FiringRange);
        assert_eq!(classify("lobby play"), Sight::None);
    }

    #[test]
    fn starts_after_two_legend_select_hits_and_ignores_opening_champion() {
        let mut d = Detector::new(40);
        let t0 = Instant::now();
        assert_eq!(d.observe(Sight::LegendSelect, t0), Action::None);
        assert_eq!(d.observe(Sight::LegendSelect, t0), Action::Start);
        assert!(d.recording());
        let later = t0 + Duration::from_secs(20);
        assert_eq!(d.observe(Sight::ChampionIntro, later), Action::None);
        assert_eq!(d.observe(Sight::ChampionIntro, later), Action::None);
        assert_eq!(d.observe(Sight::ChampionWin, later), Action::None);
        assert!(d.recording());
    }

    #[test]
    fn saves_on_eliminated_after_grace_and_discards_firing_range() {
        let mut d = Detector::new(40);
        let t0 = Instant::now();
        d.observe(Sight::LegendSelect, t0);
        d.observe(Sight::LegendSelect, t0);
        let early = t0 + Duration::from_secs(10);
        d.observe(Sight::SquadEliminated, early);
        assert_eq!(d.observe(Sight::SquadEliminated, early), Action::None);
        let end = t0 + Duration::from_secs(120);
        assert_eq!(d.observe(Sight::SquadEliminated, end), Action::Save);
        assert!(!d.recording());
        d.observe(Sight::None, end);
        d.observe(Sight::LegendSelect, end);
        d.observe(Sight::LegendSelect, end);
        d.observe(Sight::FiringRange, end);
        assert_eq!(d.observe(Sight::FiringRange, end), Action::Discard);
    }

    #[test]
    fn timeout_saves_a_running_match() {
        let mut d = Detector::new(5);
        let t0 = Instant::now();
        d.observe(Sight::LegendSelect, t0);
        d.observe(Sight::LegendSelect, t0);
        assert_eq!(
            d.observe(Sight::None, t0 + Duration::from_secs(5 * 60)),
            Action::Save
        );
    }

    #[test]
    fn downsample_packs_bgra() {
        let mut src = vec![0u8; 8 * 4 * 4];
        src[0] = 9;
        let frame = SampleFrame::from_mapped(&src, 8, 4, 32, 4).unwrap();
        assert_eq!((frame.width, frame.height), (4, 2));
        assert_eq!(frame.bgra[0], 9);
    }
}
