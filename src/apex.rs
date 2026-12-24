//! Apex Legends match detection from already-captured frames.
//! 以 HUD 像素判斷對局進出；OCR 只看局部畫面，用來確認大廳、訓練場、觀戰或結算。
//! OCR uses Windows.Media.Ocr; the game process is never opened.

use std::time::{Duration, Instant};

/// Downscaled BGRA frame used only for HUD / OCR checks. Never written to disk.
#[derive(Clone)]
pub struct SampleFrame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

impl SampleFrame {
    /// 依百分比裁切局部畫面。
    pub fn crop(&self, roi: Roi) -> Option<Self> {
        if self.width < 2 || self.height < 2 {
            return None;
        }
        let (x0, y0, x1, y1) = roi_bounds(self, roi);
        let width = x1 - x0;
        let height = y1 - y0;
        let mut bgra = vec![0u8; (width * height * 4) as usize];
        for y in 0..height {
            let si = (((y0 + y) * self.width + x0) * 4) as usize;
            let di = (y * width * 4) as usize;
            let n = (width * 4) as usize;
            bgra[di..di + n].copy_from_slice(&self.bgra[si..si + n]);
        }
        Some(Self {
            width,
            height,
            bgra,
        })
    }
}

/// 以畫面寬高比例表示的矩形。1080p / 1440p / 4K 都會跟著縮放。
#[derive(Clone, Copy, Debug)]
pub struct Roi {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

pub const HEALTH_ROI: Roi = Roi {
    x0: 0.05,
    y0: 0.90,
    x1: 0.18,
    y1: 0.95,
};
pub const WEAPON_ROI: Roi = Roi {
    x0: 0.80,
    y0: 0.88,
    x1: 0.95,
    y1: 0.95,
};
pub const SPECTATE_TOP_ROI: Roi = Roi {
    x0: 0.20,
    y0: 0.02,
    x1: 0.80,
    y1: 0.16,
};
pub const SPECTATE_BOTTOM_ROI: Roi = Roi {
    x0: 0.15,
    y0: 0.78,
    x1: 0.85,
    y1: 0.98,
};
pub const END_CENTER_ROI: Roi = Roi {
    x0: 0.15,
    y0: 0.18,
    x1: 0.85,
    y1: 0.55,
};
pub const END_RIGHT_ROI: Roi = Roi {
    x0: 0.55,
    y0: 0.70,
    x1: 0.98,
    y1: 0.98,
};
pub const LOBBY_ROI: Roi = Roi {
    x0: 0.20,
    y0: 0.00,
    x1: 0.80,
    y1: 0.12,
};
pub const RANGE_ROI: Roi = Roi {
    x0: 0.00,
    y0: 0.00,
    x1: 0.45,
    y1: 0.18,
};

/// 單次取樣結果。單元測試可直接建構，不必真的跑 OCR。
#[derive(Clone, Copy, Debug, Default)]
pub struct Probe {
    pub health: bool,
    pub weapon: bool,
    pub firing_range: bool,
    pub spectating: bool,
    pub match_end: bool,
    pub lobby_menu: bool,
}

impl Probe {
    pub fn hud(&self) -> bool {
        self.health && self.weapon
    }
}

fn fold(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric() || !c.is_ascii())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

fn has_any(text: &str, keys: &[&str]) -> bool {
    let folded = fold(text);
    keys.iter().any(|k| folded.contains(&fold(k)))
}

fn luma(b: u8, g: u8, r: u8) -> u8 {
    ((u16::from(r) * 3 + u16::from(g) * 6 + u16::from(b)) / 10) as u8
}

fn pixel(frame: &SampleFrame, x: u32, y: u32) -> (u8, u8, u8) {
    let i = ((y * frame.width + x) * 4) as usize;
    (frame.bgra[i], frame.bgra[i + 1], frame.bgra[i + 2])
}

fn roi_bounds(frame: &SampleFrame, roi: Roi) -> (u32, u32, u32, u32) {
    let x0 = ((roi.x0.clamp(0.0, 1.0) * frame.width as f32) as u32).min(frame.width - 1);
    let y0 = ((roi.y0.clamp(0.0, 1.0) * frame.height as f32) as u32).min(frame.height - 1);
    let x1 = ((roi.x1.clamp(0.0, 1.0) * frame.width as f32) as u32)
        .max(x0 + 1)
        .min(frame.width);
    let y1 = ((roi.y1.clamp(0.0, 1.0) * frame.height as f32) as u32)
        .max(y0 + 1)
        .min(frame.height);
    (x0, y0, x1, y1)
}

fn is_health_pixel(b: u8, g: u8, r: u8) -> bool {
    let white = r > 175 && g > 175 && b > 175;
    let red = r > 140 && r > g.saturating_add(35) && r > b.saturating_add(35);
    white || red
}

fn health_bar_scan(frame: &SampleFrame) -> (bool, u32) {
    let (x0, y0, x1, y1) = roi_bounds(frame, HEALTH_ROI);
    let width = (x1 - x0).max(1);
    let mut dark = 0u32;
    let mut total = 0u32;
    let mut bar = false;
    for y in y0..y1 {
        let mut hit = 0u32;
        for x in x0..x1 {
            let (b, g, r) = pixel(frame, x, y);
            total += 1;
            if luma(b, g, r) < 80 {
                dark += 1;
            }
            if is_health_pixel(b, g, r) {
                hit += 1;
            }
        }
        if hit * 100 / width >= 28 {
            bar = true;
        }
    }
    let dark_pct = (dark * 100).checked_div(total).unwrap_or(0);
    (bar, dark_pct)
}

/// 開錄用：血條要落在偏暗的戰鬥面板上，避免大廳亮底被當成 HUD。
pub fn health_bar_present(frame: &SampleFrame) -> bool {
    let (bar, dark_pct) = health_bar_scan(frame);
    bar && dark_pct >= 18
}

/// 錄影中只要看得到白/紅血條就算還在對戰。戶外亮背景會讓暗底比例下降，倒地變紅仍算在場上。
pub fn health_bar_visible(frame: &SampleFrame) -> bool {
    health_bar_scan(frame).0
}

/// 右下武器 HUD：暗底加上彈藥等亮色圖示。整片高亮的大廳背景不算。
pub fn weapon_hud_present(frame: &SampleFrame) -> bool {
    let (x0, y0, x1, y1) = roi_bounds(frame, WEAPON_ROI);
    let mut dark = 0u32;
    let mut bright = 0u32;
    let mut total = 0u32;
    for y in y0..y1 {
        for x in x0..x1 {
            let (b, g, r) = pixel(frame, x, y);
            let v = luma(b, g, r);
            total += 1;
            if v < 80 {
                dark += 1;
            }
            if v > 155 {
                bright += 1;
            }
        }
    }
    if total == 0 {
        return false;
    }
    let bright_pct = bright * 100 / total;
    let dark_pct = dark * 100 / total;
    (4..80).contains(&bright_pct) && dark_pct >= 12
}

pub fn looks_like_spectate(text: &str) -> bool {
    has_any(text, &["spectating", "觀戰中", "观战中", "観戦中"])
}

pub fn looks_like_firing_range(text: &str) -> bool {
    has_any(
        text,
        &[
            "firing range",
            "射擊訓練場",
            "射击训练场",
            "射撃訓練場",
            "訓練場",
            "训练场",
        ],
    )
}

pub fn looks_like_lobby(text: &str) -> bool {
    if has_any(
        text,
        &[
            "遊玩",
            "游玩",
            "プレイ",
            "挑戰",
            "挑战",
            "通行證",
            "通行证",
            "商店",
            "模式選擇",
            "模式选择",
        ],
    ) {
        return true;
    }
    text.split(|c: char| !c.is_alphanumeric())
        .any(|word| word.eq_ignore_ascii_case("play"))
}

pub fn looks_like_match_end(text: &str) -> bool {
    has_any(
        text,
        &[
            "squad eliminated",
            "champion",
            "match summary",
            "game over",
            "victory",
            "defeat",
            "小隊已全滅",
            "小队已全滅",
            "小隊全滅",
            "小队全灭",
            "小隊淘汰",
            "小队淘汰",
            "捍衛者",
            "捍卫者",
            "對戰總結",
            "对战总结",
            "遊戲結束",
            "游戏结束",
            "勝利",
            "胜利",
            "敗北",
            "败北",
            "你是巔峰冠軍",
            "你們是巔峰冠軍",
            "你们是巅峰冠军",
        ],
    )
}

fn ocr_rois(frame: &SampleFrame, rois: &[Roi]) -> String {
    let mut text = String::new();
    for roi in rois {
        let Some(crop) = frame.crop(*roi) else {
            continue;
        };
        if let Ok(part) = read_text(&crop) {
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(&part);
        }
    }
    text
}

/// 先做像素判斷；只有狀態機需要文字確認時才 OCR。
pub fn probe_frame(frame: &SampleFrame, need: OcrNeed, health: bool, weapon: bool) -> Probe {
    let mut probe = Probe {
        health,
        weapon,
        ..Probe::default()
    };
    match need {
        OcrNeed::None => {}
        OcrNeed::Lobby => {
            probe.lobby_menu = looks_like_lobby(&ocr_rois(frame, &[LOBBY_ROI]));
        }
        OcrNeed::LobbyAndRange => {
            let text = ocr_rois(frame, &[RANGE_ROI, LOBBY_ROI]);
            probe.firing_range = looks_like_firing_range(&text);
            probe.lobby_menu = looks_like_lobby(&text);
        }
        OcrNeed::AfterHudGone => {
            let spectate = ocr_rois(frame, &[SPECTATE_TOP_ROI, SPECTATE_BOTTOM_ROI]);
            let end = ocr_rois(frame, &[END_CENTER_ROI, END_RIGHT_ROI, LOBBY_ROI]);
            probe.spectating = looks_like_spectate(&spectate) || looks_like_spectate(&end);
            probe.match_end = looks_like_match_end(&end) || looks_like_match_end(&spectate);
            probe.lobby_menu = looks_like_lobby(&ocr_rois(frame, &[LOBBY_ROI]));
        }
    }
    probe
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OcrNeed {
    None,
    Lobby,
    LobbyAndRange,
    AfterHudGone,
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
    InLobby,
    InMatch,
    Spectating,
}

/// 大廳 / 對戰 / 觀戰。連續 2 次取樣才切換，避免 HUD 閃爍誤判。
pub struct Detector {
    phase: Phase,
    hits: u32,
    range_checked: bool,
    started: Option<Instant>,
    max: Duration,
}

const NEED: u32 = 2;

impl Detector {
    pub fn new(max_minutes: u32) -> Self {
        Self {
            phase: Phase::InLobby,
            hits: 0,
            range_checked: false,
            started: None,
            max: Duration::from_secs(max_minutes.max(1) as u64 * 60),
        }
    }

    pub fn recording(&self) -> bool {
        matches!(self.phase, Phase::InMatch | Phase::Spectating)
    }

    pub fn ocr_need(&self, health: bool, weapon: bool) -> OcrNeed {
        match self.phase {
            Phase::InLobby if health && weapon => OcrNeed::LobbyAndRange,
            Phase::InMatch if !self.range_checked => OcrNeed::LobbyAndRange,
            Phase::InMatch | Phase::Spectating if !health => OcrNeed::AfterHudGone,
            // 暗色大廳仍可能被當成 HUD，錄影中每秒看一次頂部選單。
            Phase::InMatch | Phase::Spectating => OcrNeed::Lobby,
            _ => OcrNeed::None,
        }
    }

    #[cfg(windows)]
    pub fn observe_frame(&mut self, frame: &SampleFrame, now: Instant) -> Action {
        // 大廳要暗底血條才開錄；對戰中亮背景仍可能看得到血條，不能因此當成 HUD 消失。
        let health = if self.recording() {
            health_bar_visible(frame)
        } else {
            health_bar_present(frame)
        };
        let weapon = weapon_hud_present(frame);
        self.observe(
            probe_frame(frame, self.ocr_need(health, weapon), health, weapon),
            now,
        )
    }

    pub fn observe(&mut self, probe: Probe, now: Instant) -> Action {
        if self.recording()
            && self
                .started
                .is_some_and(|t| now.saturating_duration_since(t) >= self.max)
        {
            self.enter_lobby();
            return Action::Save;
        }
        match self.phase {
            Phase::InLobby => self.observe_lobby(probe, now),
            Phase::InMatch => self.observe_match(probe),
            Phase::Spectating => self.observe_spectate(probe),
        }
    }

    fn observe_lobby(&mut self, probe: Probe, now: Instant) -> Action {
        if probe.firing_range || probe.lobby_menu || !probe.hud() {
            self.hits = 0;
            return Action::None;
        }
        self.hits += 1;
        if self.hits < NEED {
            return Action::None;
        }
        self.phase = Phase::InMatch;
        self.started = Some(now);
        self.hits = 0;
        self.range_checked = false;
        Action::Start
    }

    fn observe_match(&mut self, probe: Probe) -> Action {
        if probe.firing_range {
            self.enter_lobby();
            return Action::Discard;
        }
        if probe.lobby_menu {
            self.hits += 1;
            if self.hits < NEED {
                return Action::None;
            }
            let keep = self.range_checked;
            self.enter_lobby();
            return if keep { Action::Save } else { Action::Discard };
        }
        self.range_checked = true;
        if probe.health {
            self.hits = 0;
            return Action::None;
        }
        self.hits += 1;
        if self.hits < NEED {
            return Action::None;
        }
        if probe.spectating && !probe.match_end {
            self.phase = Phase::Spectating;
            self.hits = 0;
            return Action::None;
        }
        if probe.match_end {
            self.enter_lobby();
            return Action::Save;
        }
        Action::None
    }

    fn observe_spectate(&mut self, probe: Probe) -> Action {
        if probe.health {
            self.phase = Phase::InMatch;
            self.hits = 0;
            return Action::None;
        }
        if probe.lobby_menu {
            self.hits += 1;
            if self.hits < NEED {
                return Action::None;
            }
            self.enter_lobby();
            return Action::Save;
        }
        if probe.match_end {
            self.enter_lobby();
            return Action::Save;
        }
        Action::None
    }

    fn enter_lobby(&mut self) {
        self.phase = Phase::InLobby;
        self.started = None;
        self.hits = 0;
        self.range_checked = false;
    }
}

#[cfg(windows)]
pub fn read_text(frame: &SampleFrame) -> windows::core::Result<String> {
    ocr::read_text(frame)
}

#[cfg(not(windows))]
pub fn read_text(_frame: &SampleFrame) -> Result<String, ()> {
    Ok(String::new())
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
            if let Ok(part) = result.Text() {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(&part.to_string());
            }
        }
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blank(w: u32, h: u32) -> SampleFrame {
        SampleFrame {
            width: w,
            height: h,
            bgra: vec![20u8; (w * h * 4) as usize],
        }
    }

    fn fill_rect(frame: &mut SampleFrame, rect: (u32, u32, u32, u32), bgr: (u8, u8, u8)) {
        let (x0, y0, x1, y1) = rect;
        let (b, g, r) = bgr;
        for y in y0..y1.min(frame.height) {
            for x in x0..x1.min(frame.width) {
                let i = ((y * frame.width + x) * 4) as usize;
                frame.bgra[i] = b;
                frame.bgra[i + 1] = g;
                frame.bgra[i + 2] = r;
                frame.bgra[i + 3] = 255;
            }
        }
    }

    fn hud_frame(knocked: bool) -> SampleFrame {
        let mut frame = blank(200, 100);
        let (hx0, hy0, hx1, hy1) = roi_bounds(&frame, HEALTH_ROI);
        fill_rect(&mut frame, (hx0, hy0, hx1, hy1), (25, 25, 25));
        let bar_y0 = hy0 + (hy1 - hy0) / 2;
        let bar = if knocked {
            (30, 30, 200)
        } else {
            (230, 230, 230)
        };
        fill_rect(&mut frame, (hx0, bar_y0, hx1, bar_y0 + 2), bar);
        let (wx0, wy0, wx1, wy1) = roi_bounds(&frame, WEAPON_ROI);
        fill_rect(&mut frame, (wx0, wy0, wx1, wy1), (30, 30, 30));
        fill_rect(
            &mut frame,
            (
                wx0 + 2,
                wy0 + 2,
                wx0 + (wx1 - wx0) / 2,
                wy0 + (wy1 - wy0) / 2,
            ),
            (230, 230, 230),
        );
        frame
    }

    fn hud_probe() -> Probe {
        Probe {
            health: true,
            weapon: true,
            ..Probe::default()
        }
    }

    fn started() -> (Detector, Instant) {
        let mut d = Detector::new(40);
        let t0 = Instant::now();
        d.observe(hud_probe(), t0);
        assert_eq!(
            d.observe(hud_probe(), t0 + Duration::from_secs(1)),
            Action::Start
        );
        d.observe(hud_probe(), t0 + Duration::from_secs(2));
        (d, t0)
    }

    #[test]
    fn classifies_end_spectate_lobby_and_range_text() {
        assert!(looks_like_spectate("SPECTATING"));
        assert!(looks_like_spectate("觀戰中"));
        assert!(looks_like_match_end("SQUAD ELIMINATED"));
        assert!(looks_like_match_end("YOU ARE THE APEX CHAMPIONS"));
        assert!(looks_like_match_end("小隊已全滅"));
        assert!(looks_like_lobby("PLAY"));
        assert!(looks_like_lobby("遊 玩 挑 戰"));
        assert!(!looks_like_lobby("20 PLAYERS"));
        assert!(!looks_like_lobby("取消"));
        assert!(looks_like_firing_range("FIRING RANGE"));
        assert!(looks_like_match_end("小隊全滅"));
        assert!(!looks_like_match_end("lobby legends"));
    }

    #[test]
    fn detects_combat_hud_and_ignores_lobby_panels() {
        let live = hud_frame(false);
        assert!(health_bar_present(&live) && weapon_hud_present(&live));
        assert!(health_bar_present(&hud_frame(true)));
        assert!(!health_bar_present(&blank(200, 100)));
        let mut bright = hud_frame(false);
        fill_rect(&mut bright, (0, 0, 200, 100), (210, 210, 210));
        let (hx0, hy0, hx1, hy1) = roi_bounds(&bright, HEALTH_ROI);
        fill_rect(&mut bright, (hx0, hy0, hx1, hy1), (210, 210, 210));
        fill_rect(
            &mut bright,
            (hx0, hy0 + (hy1 - hy0) / 2, hx1, hy0 + (hy1 - hy0) / 2 + 2),
            (230, 230, 230),
        );
        assert!(health_bar_visible(&bright) && !health_bar_present(&bright));
        let mut lobby = blank(200, 100);
        fill_rect(&mut lobby, (0, 0, 200, 100), (210, 220, 190));
        let (hx0, hy0, hx1, _) = roi_bounds(&lobby, HEALTH_ROI);
        fill_rect(&mut lobby, (hx0, hy0, hx1, hy0 + 2), (240, 240, 240));
        assert!(!health_bar_present(&lobby) && !weapon_hud_present(&lobby));
    }

    #[test]
    fn lobby_does_not_start_and_hud_starts_recording() {
        let mut d = Detector::new(40);
        let t0 = Instant::now();
        let lobby = Probe {
            health: true,
            weapon: true,
            lobby_menu: true,
            ..Probe::default()
        };
        assert_eq!(d.observe(lobby, t0), Action::None);
        assert!(!d.recording());
        let (d, _) = started();
        assert!(d.recording());
    }

    #[test]
    fn lobby_menu_stops_even_if_pixels_look_like_hud() {
        let (mut d, t0) = started();
        let lobby = Probe {
            health: true,
            weapon: true,
            lobby_menu: true,
            ..Probe::default()
        };
        assert_eq!(d.observe(lobby, t0 + Duration::from_secs(40)), Action::None);
        assert_eq!(d.observe(lobby, t0 + Duration::from_secs(41)), Action::Save);
        assert!(!d.recording());
    }

    #[test]
    fn knocked_keeps_recording_and_spectate_then_end_saves() {
        let (mut d, t0) = started();
        assert_eq!(
            d.observe(hud_probe(), t0 + Duration::from_secs(30)),
            Action::None
        );
        let gone = Probe {
            spectating: true,
            ..Probe::default()
        };
        assert_eq!(d.observe(gone, t0 + Duration::from_secs(40)), Action::None);
        assert_eq!(d.observe(gone, t0 + Duration::from_secs(41)), Action::None);
        assert!(d.recording());
        d.observe(hud_probe(), t0 + Duration::from_secs(50));
        let end = Probe {
            match_end: true,
            ..Probe::default()
        };
        assert_eq!(d.observe(end, t0 + Duration::from_secs(80)), Action::None);
        assert_eq!(d.observe(end, t0 + Duration::from_secs(81)), Action::Save);
    }

    #[test]
    fn firing_range_does_not_start() {
        let mut d = Detector::new(40);
        let t0 = Instant::now();
        let range = Probe {
            health: true,
            weapon: true,
            firing_range: true,
            ..Probe::default()
        };
        assert_eq!(d.observe(range, t0), Action::None);
        let (mut d, t0) = started();
        assert_eq!(
            d.observe(range, t0 + Duration::from_secs(5)),
            Action::Discard
        );
    }

    #[test]
    fn timeout_saves_a_running_match() {
        let mut d = Detector::new(5);
        let t0 = Instant::now();
        d.observe(hud_probe(), t0);
        d.observe(hud_probe(), t0 + Duration::from_secs(1));
        assert_eq!(
            d.observe(hud_probe(), t0 + Duration::from_secs(5 * 60 + 1)),
            Action::Save
        );
    }
}
