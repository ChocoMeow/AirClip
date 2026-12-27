//! Data-driven full-match detection from already-captured frames.
//! Supports per-game HUD pixel regions and/or Windows.Media.Ocr keyword rules configured in `games.toml`
//! (or the Settings UI), without opening any handle to the game process.

use serde::Deserialize;
use std::time::{Duration, Instant};

/// Downscaled BGRA frame used only for HUD / OCR checks. Never written to disk.
#[derive(Clone)]
pub struct SampleFrame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

impl SampleFrame {
    /// Crop a sub-rectangle expressed as normalized screen percentages.
    pub fn crop(&self, roi: Roi) -> Option<Self> {
        if self.width < 2 || self.height < 2 {
            return None;
        }
        if roi == Roi::FULL {
            return Some(self.clone());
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

/// Normalized rectangle (`0.0..=1.0` of width and height) so 1080p, 1440p and 4K scale automatically.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
#[serde(try_from = "[f32; 4]")]
pub struct Roi {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl Roi {
    pub const FULL: Self = Self {
        x0: 0.0,
        y0: 0.0,
        x1: 1.0,
        y1: 1.0,
    };

    pub fn valid(self) -> bool {
        [self.x0, self.y0, self.x1, self.y1]
            .into_iter()
            .all(|v| (0.0..=1.0).contains(&v))
            && self.x0 < self.x1
            && self.y0 < self.y1
    }
}

impl TryFrom<[f32; 4]> for Roi {
    type Error = &'static str;

    fn try_from([x0, y0, x1, y1]: [f32; 4]) -> Result<Self, Self::Error> {
        let roi = Self { x0, y0, x1, y1 };
        if roi.valid() {
            Ok(roi)
        } else {
            Err("ROI must be [x0, y0, x1, y1] within 0.0..=1.0 with x0 < x1 and y0 < y1")
        }
    }
}

#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "snake_case")]
pub enum MatchMode {
    /// Detect match start/end from HUD pixel boxes and/or OCR keywords on captured frames.
    #[default]
    Screen,
    /// Record the full lifetime of the game window (for games whose match is a separate exe from the launcher).
    Window,
}

impl MatchMode {
    pub fn name(self) -> &'static str {
        match self {
            Self::Screen => "screen",
            Self::Window => "window",
        }
    }
}

fn default_max_minutes() -> u32 {
    40
}

/// Per-game full-match recording and detection rules.
#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct MatchRule {
    pub enabled: bool,
    pub mode: MatchMode,
    #[serde(default = "default_max_minutes")]
    pub max_minutes: u32,
    pub health_roi: Option<Roi>,
    pub hud_roi: Option<Roi>,
    pub start_rois: Vec<Roi>,
    pub start_words: Vec<String>,
    pub lobby_rois: Vec<Roi>,
    pub lobby_words: Vec<String>,
    pub ignore_rois: Vec<Roi>,
    pub ignore_words: Vec<String>,
    pub spectate_rois: Vec<Roi>,
    pub spectate_words: Vec<String>,
    pub end_rois: Vec<Roi>,
    pub end_words: Vec<String>,
}

impl Default for MatchRule {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: MatchMode::Screen,
            max_minutes: default_max_minutes(),
            health_roi: None,
            hud_roi: None,
            start_rois: Vec::new(),
            start_words: Vec::new(),
            lobby_rois: Vec::new(),
            lobby_words: Vec::new(),
            ignore_rois: Vec::new(),
            ignore_words: Vec::new(),
            spectate_rois: Vec::new(),
            spectate_words: Vec::new(),
            end_rois: Vec::new(),
            end_words: Vec::new(),
        }
    }
}

impl MatchRule {
    /// Helpful starter keywords pre-filled when the user adds a new game in the Settings UI.
    pub fn starter() -> Self {
        Self {
            lobby_words: ["play", "遊玩", "商店"]
                .into_iter()
                .map(String::from)
                .collect(),
            ignore_words: ["firing range", "practice", "訓練場"]
                .into_iter()
                .map(String::from)
                .collect(),
            spectate_words: ["spectating", "觀戰中"]
                .into_iter()
                .map(String::from)
                .collect(),
            end_words: [
                "victory",
                "defeat",
                "match summary",
                "game over",
                "勝利",
                "敗北",
                "遊戲結束",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
            ..Self::default()
        }
    }

    pub fn has_pixel_hud(&self) -> bool {
        self.health_roi.is_some() || self.hud_roi.is_some()
    }
}

/// Single sample evaluation. Unit tests can construct this directly without running Windows OCR.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Probe {
    pub health: bool,
    pub weapon: bool,
    pub start_text: bool,
    pub ignore_mode: bool,
    pub spectating: bool,
    pub match_end: bool,
    pub lobby_menu: bool,
}

fn fold(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric() || !c.is_ascii())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// Short ASCII keywords (<= 4 letters, e.g. "play", "win", "mvp") match whole words so "20 PLAYERS"
/// or "REPLAY" do not false-trigger; longer phrases and CJK keywords match folded substrings so OCR
/// spacing ("遊 玩") and plurals ("CHAMPIONS") are recognized reliably.
pub fn has_any(text: &str, keys: &[String]) -> bool {
    if keys.is_empty() || text.is_empty() {
        return false;
    }
    let folded = fold(text);
    keys.iter().any(|k| {
        let kw = k.trim();
        if kw.is_empty() {
            return false;
        }
        let kw_folded = fold(kw);
        if kw_folded.is_empty() {
            return false;
        }
        if kw.is_ascii() && kw_folded.len() <= 4 {
            text.split(|c: char| !c.is_alphanumeric())
                .any(|w| w.eq_ignore_ascii_case(&kw_folded))
        } else {
            folded.contains(&kw_folded)
        }
    })
}

fn luma(b: u8, g: u8, r: u8) -> u8 {
    ((u16::from(r) * 3 + u16::from(g) * 6 + u16::from(b)) / 10) as u8
}

fn pixel(frame: &SampleFrame, x: u32, y: u32) -> (u8, u8, u8) {
    let i = ((y * frame.width + x) * 4) as usize;
    (frame.bgra[i], frame.bgra[i + 1], frame.bgra[i + 2])
}

pub fn roi_bounds(frame: &SampleFrame, roi: Roi) -> (u32, u32, u32, u32) {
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

fn health_bar_scan(frame: &SampleFrame, roi: Roi) -> (bool, u32) {
    let (x0, y0, x1, y1) = roi_bounds(frame, roi);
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

/// For match start: horizontal white/red health bar on a dark combat panel (rejects bright lobby art).
pub fn health_bar_present(frame: &SampleFrame, roi: Roi) -> bool {
    let (bar, dark_pct) = health_bar_scan(frame, roi);
    bar && dark_pct >= 18
}

/// While in match: white or knocked-red bar keeps the player active even against bright outdoor backdrops.
pub fn health_bar_visible(frame: &SampleFrame, roi: Roi) -> bool {
    health_bar_scan(frame, roi).0
}

/// Secondary HUD box (e.g. bottom-right weapon/ability bar): dark backing with bright icons/digits.
pub fn panel_hud_present(frame: &SampleFrame, roi: Roi) -> bool {
    let (x0, y0, x1, y1) = roi_bounds(frame, roi);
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

fn effective_rois(rois: &[Roi]) -> &[Roi] {
    const FULL: [Roi; 1] = [Roi::FULL];
    if rois.is_empty() {
        &FULL
    } else {
        rois
    }
}

fn ocr_roi_until(frame: &SampleFrame, roi: Roi, stop_if: impl Fn(&str) -> bool) -> String {
    let Some(crop) = frame.crop(roi) else {
        return String::new();
    };
    read_text_until(&crop, stop_if).unwrap_or_default()
}

fn scan_rois(
    frame: &SampleFrame,
    rois: &[Roi],
    words: &[String],
    mut extra_check: impl FnMut(&str) -> bool,
) -> bool {
    if words.is_empty() {
        return false;
    }
    for &roi in effective_rois(rois) {
        let text = ocr_roi_until(frame, roi, |t| has_any(t, words));
        let _ = extra_check(&text);
        if has_any(&text, words) {
            return true;
        }
    }
    false
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OcrNeed {
    None,
    Lobby,
    LobbyAndIgnore,
    AfterHudGone,
    SpectatingEnd,
}

/// Evaluate OCR regions requested by the state machine, short-circuiting as soon as a keyword matches.
pub fn probe_frame(
    rule: &MatchRule,
    frame: &SampleFrame,
    need: OcrNeed,
    health: bool,
    weapon: bool,
) -> Probe {
    let mut probe = Probe {
        health,
        weapon,
        start_text: rule.start_words.is_empty(),
        ..Probe::default()
    };
    match need {
        OcrNeed::None => {}
        OcrNeed::Lobby => {
            probe.lobby_menu = scan_rois(frame, &rule.lobby_rois, &rule.lobby_words, |_| false);
        }
        OcrNeed::LobbyAndIgnore => {
            if !rule.ignore_words.is_empty() {
                for &roi in effective_rois(&rule.ignore_rois) {
                    let text = ocr_roi_until(frame, roi, |t| {
                        has_any(t, &rule.ignore_words) || has_any(t, &rule.lobby_words)
                    });
                    probe.ignore_mode |= has_any(&text, &rule.ignore_words);
                    probe.lobby_menu |= has_any(&text, &rule.lobby_words);
                    if probe.ignore_mode || probe.lobby_menu {
                        break;
                    }
                }
            }
            if !probe.ignore_mode && !probe.lobby_menu && !rule.lobby_words.is_empty() {
                for &roi in effective_rois(&rule.lobby_rois) {
                    let text = ocr_roi_until(frame, roi, |t| {
                        has_any(t, &rule.lobby_words) || has_any(t, &rule.ignore_words)
                    });
                    probe.ignore_mode |= has_any(&text, &rule.ignore_words);
                    probe.lobby_menu |= has_any(&text, &rule.lobby_words);
                    if probe.ignore_mode || probe.lobby_menu {
                        break;
                    }
                }
            }
            if !probe.ignore_mode && !probe.lobby_menu && !rule.start_words.is_empty() {
                probe.start_text = scan_rois(frame, &rule.start_rois, &rule.start_words, |_| false);
            }
        }
        OcrNeed::AfterHudGone => {
            if !rule.lobby_words.is_empty() {
                for &roi in effective_rois(&rule.lobby_rois) {
                    let text = ocr_roi_until(frame, roi, |t| {
                        has_any(t, &rule.lobby_words) || has_any(t, &rule.end_words)
                    });
                    if has_any(&text, &rule.lobby_words) {
                        probe.lobby_menu = true;
                        return probe;
                    }
                    if has_any(&text, &rule.end_words) {
                        probe.match_end = true;
                        return probe;
                    }
                }
            }
            if !rule.end_words.is_empty() {
                for &roi in effective_rois(&rule.end_rois) {
                    let text = ocr_roi_until(frame, roi, |t| {
                        has_any(t, &rule.end_words) || has_any(t, &rule.spectate_words)
                    });
                    if has_any(&text, &rule.end_words) {
                        probe.match_end = true;
                        return probe;
                    }
                    if has_any(&text, &rule.spectate_words) {
                        probe.spectating = true;
                    }
                }
            }
            if !probe.spectating && !rule.spectate_words.is_empty() {
                for &roi in effective_rois(&rule.spectate_rois) {
                    let text = ocr_roi_until(frame, roi, |t| {
                        has_any(t, &rule.end_words) || has_any(t, &rule.spectate_words)
                    });
                    if has_any(&text, &rule.end_words) {
                        probe.match_end = true;
                        return probe;
                    }
                    if has_any(&text, &rule.spectate_words) {
                        probe.spectating = true;
                        break;
                    }
                }
            }
        }
        OcrNeed::SpectatingEnd => {
            if !rule.lobby_words.is_empty() {
                for &roi in effective_rois(&rule.lobby_rois) {
                    let text = ocr_roi_until(frame, roi, |t| {
                        has_any(t, &rule.lobby_words) || has_any(t, &rule.end_words)
                    });
                    if has_any(&text, &rule.lobby_words) {
                        probe.lobby_menu = true;
                        return probe;
                    }
                    if has_any(&text, &rule.end_words) {
                        probe.match_end = true;
                        return probe;
                    }
                }
            }
            probe.match_end = scan_rois(frame, &rule.end_rois, &rule.end_words, |_| false);
        }
    }
    probe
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

/// Lobby / Match / Spectating state machine. Requires 2 consecutive matching samples to switch.
pub struct Detector {
    rule: MatchRule,
    phase: Phase,
    hits: u32,
    lobby_poll: u32,
    ocr_tick: u32,
    ignore_checked: bool,
    started: Option<Instant>,
    max: Duration,
    last_probe: Probe,
}

const NEED: u32 = 2;
/// While combat HUD is steady in a match, only run the lobby OCR check every 4 samples (~8 s).
const LOBBY_CHECK_EVERY: u32 = 4;

impl Detector {
    pub fn new(rule: MatchRule) -> Self {
        let max = Duration::from_secs(rule.max_minutes.max(1) as u64 * 60);
        Self {
            rule,
            phase: Phase::InLobby,
            hits: 0,
            lobby_poll: 0,
            ocr_tick: 0,
            ignore_checked: false,
            started: None,
            max,
            last_probe: Probe::default(),
        }
    }

    pub fn last_probe(&self) -> Probe {
        self.last_probe
    }

    pub fn phase_name(&self) -> &'static str {
        match self.phase {
            Phase::InLobby => "lobby",
            Phase::InMatch => "in_match",
            Phase::Spectating => "spectating",
        }
    }

    pub fn recording(&self) -> bool {
        matches!(self.phase, Phase::InMatch | Phase::Spectating)
    }

    pub fn ocr_need(&self, health: bool, weapon: bool) -> OcrNeed {
        match self.phase {
            Phase::InLobby if health && weapon => OcrNeed::LobbyAndIgnore,
            Phase::InMatch if !self.ignore_checked => OcrNeed::LobbyAndIgnore,
            Phase::Spectating if !health => OcrNeed::SpectatingEnd,
            // Only run multi-ROI end/spectate OCR once !health persists to the confirmation sample,
            // so opening a map/inventory for 1 sample never triggers OCR spikes.
            Phase::InMatch if !health && self.hits + 1 >= NEED => OcrNeed::AfterHudGone,
            Phase::InMatch | Phase::Spectating if health && weapon => {
                if self.hits > 0 || self.lobby_poll.is_multiple_of(LOBBY_CHECK_EVERY) {
                    OcrNeed::Lobby
                } else {
                    OcrNeed::None
                }
            }
            Phase::InMatch | Phase::Spectating if health => OcrNeed::Lobby,
            _ => OcrNeed::None,
        }
    }

    #[cfg(windows)]
    pub fn observe_frame(&mut self, frame: &SampleFrame, now: Instant) -> Action {
        if self.rule.has_pixel_hud() {
            let health = match (self.rule.health_roi, self.rule.hud_roi) {
                (Some(roi), _) if self.recording() => health_bar_visible(frame, roi),
                (Some(roi), _) => health_bar_present(frame, roi),
                (None, Some(roi)) => panel_hud_present(frame, roi),
                (None, None) => false,
            };
            let weapon = self
                .rule
                .hud_roi
                .map_or(health, |roi| panel_hud_present(frame, roi));
            let need = self.ocr_need(health, weapon);
            let probe = probe_frame(&self.rule, frame, need, health, weapon);
            self.observe(probe, now)
        } else {
            self.observe_ocr_only(frame, now)
        }
    }

    #[cfg(windows)]
    fn observe_ocr_only(&mut self, frame: &SampleFrame, now: Instant) -> Action {
        if self.recording()
            && self
                .started
                .is_some_and(|t| now.saturating_duration_since(t) >= self.max)
        {
            self.enter_lobby();
            return Action::Save;
        }
        // Poll every 2 samples (~4 s), or immediately when confirming a pending transition.
        self.ocr_tick = self.ocr_tick.wrapping_add(1);
        let must_poll =
            self.hits > 0 || (self.recording() && !self.ignore_checked) || self.ocr_tick % 2 == 1;
        if !must_poll {
            return Action::None;
        }
        match self.phase {
            Phase::InLobby => {
                let probe = probe_frame(&self.rule, frame, OcrNeed::LobbyAndIgnore, true, true);
                self.observe(probe, now)
            }
            Phase::InMatch | Phase::Spectating => {
                if !self.ignore_checked {
                    let check = probe_frame(&self.rule, frame, OcrNeed::LobbyAndIgnore, true, true);
                    if check.ignore_mode || check.lobby_menu {
                        return self.observe(check, now);
                    }
                }
                let need = if self.phase == Phase::Spectating {
                    OcrNeed::SpectatingEnd
                } else {
                    OcrNeed::AfterHudGone
                };
                let mut probe = probe_frame(&self.rule, frame, need, false, false);
                let active = !probe.match_end && !probe.spectating;
                probe.health = active;
                probe.weapon = active;
                self.observe(probe, now)
            }
        }
    }

    pub fn observe(&mut self, probe: Probe, now: Instant) -> Action {
        self.last_probe = probe;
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
        let ready = if self.rule.has_pixel_hud() {
            probe.health && probe.weapon && (self.rule.start_words.is_empty() || probe.start_text)
        } else {
            probe.start_text
        };
        if probe.ignore_mode || probe.lobby_menu || !ready {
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
        self.lobby_poll = 0;
        self.ignore_checked = false;
        Action::Start
    }

    fn observe_match(&mut self, probe: Probe) -> Action {
        if probe.ignore_mode {
            self.enter_lobby();
            return Action::Discard;
        }
        if probe.lobby_menu {
            self.hits += 1;
            if self.hits < NEED {
                return Action::None;
            }
            let keep = self.ignore_checked;
            self.enter_lobby();
            return if keep { Action::Save } else { Action::Discard };
        }
        let first_check = !self.ignore_checked;
        self.ignore_checked = true;
        if probe.health {
            self.hits = 0;
            self.lobby_poll = if first_check {
                1
            } else {
                self.lobby_poll.wrapping_add(1)
            };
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
        self.lobby_poll = 0;
        self.ignore_checked = false;
    }
}

#[cfg(windows)]
fn read_text_until(
    frame: &SampleFrame,
    stop_if: impl Fn(&str) -> bool,
) -> windows::core::Result<String> {
    ocr::read_text(frame, stop_if)
}

#[cfg(not(windows))]
fn read_text_until(_frame: &SampleFrame, _stop_if: impl Fn(&str) -> bool) -> Result<String, ()> {
    Ok(String::new())
}

#[cfg(windows)]
mod ocr {
    use super::SampleFrame;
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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_rule() -> MatchRule {
        crate::games::parse(crate::games::DEFAULT).unwrap()[0]
            .match_record
            .clone()
    }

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

    fn hud_frame(rule: &MatchRule, knocked: bool) -> SampleFrame {
        let mut frame = blank(200, 100);
        let (hx0, hy0, hx1, hy1) = roi_bounds(&frame, rule.health_roi.unwrap());
        fill_rect(&mut frame, (hx0, hy0, hx1, hy1), (25, 25, 25));
        let bar_y0 = hy0 + (hy1 - hy0) / 2;
        let bar = if knocked {
            (30, 30, 200)
        } else {
            (230, 230, 230)
        };
        fill_rect(&mut frame, (hx0, bar_y0, hx1, bar_y0 + 2), bar);
        let (wx0, wy0, wx1, wy1) = roi_bounds(&frame, rule.hud_roi.unwrap());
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
            start_text: true,
            ..Probe::default()
        }
    }

    fn started() -> (Detector, Instant) {
        let mut d = Detector::new(sample_rule());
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
    fn classifies_keywords_from_game_rule() {
        let r = sample_rule();
        assert!(has_any("SPECTATING", &r.spectate_words));
        assert!(has_any("觀戰中", &r.spectate_words));
        assert!(has_any("SQUAD ELIMINATED", &r.end_words));
        assert!(has_any("YOU ARE THE APEX CHAMPIONS", &r.end_words));
        assert!(has_any("小隊已全滅", &r.end_words));
        assert!(has_any("PLAY", &r.lobby_words));
        assert!(has_any("遊 玩 挑 戰", &r.lobby_words));
        assert!(!has_any("20 PLAYERS", &r.lobby_words));
        assert!(!has_any("取消", &r.lobby_words));
        assert!(has_any("FIRING RANGE", &r.ignore_words));
        assert!(has_any("小隊全滅", &r.end_words));
        assert!(!has_any("lobby legends", &r.end_words));
    }

    #[test]
    fn detects_combat_hud_and_ignores_lobby_panels() {
        let r = sample_rule();
        let h_roi = r.health_roi.unwrap();
        let w_roi = r.hud_roi.unwrap();
        let live = hud_frame(&r, false);
        assert!(health_bar_present(&live, h_roi) && panel_hud_present(&live, w_roi));
        assert!(health_bar_present(&hud_frame(&r, true), h_roi));
        assert!(!health_bar_present(&blank(200, 100), h_roi));
        let mut bright = hud_frame(&r, false);
        fill_rect(&mut bright, (0, 0, 200, 100), (210, 210, 210));
        let (hx0, hy0, hx1, hy1) = roi_bounds(&bright, h_roi);
        fill_rect(&mut bright, (hx0, hy0, hx1, hy1), (210, 210, 210));
        fill_rect(
            &mut bright,
            (hx0, hy0 + (hy1 - hy0) / 2, hx1, hy0 + (hy1 - hy0) / 2 + 2),
            (230, 230, 230),
        );
        assert!(health_bar_visible(&bright, h_roi) && !health_bar_present(&bright, h_roi));
        let mut lobby = blank(200, 100);
        fill_rect(&mut lobby, (0, 0, 200, 100), (210, 220, 190));
        let (hx0, hy0, hx1, _) = roi_bounds(&lobby, h_roi);
        fill_rect(&mut lobby, (hx0, hy0, hx1, hy0 + 2), (240, 240, 240));
        assert!(!health_bar_present(&lobby, h_roi) && !panel_hud_present(&lobby, w_roi));
    }

    #[test]
    fn lobby_does_not_start_and_hud_starts_recording() {
        let mut d = Detector::new(sample_rule());
        let t0 = Instant::now();
        let lobby = Probe {
            health: true,
            weapon: true,
            start_text: true,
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
    fn ignore_mode_does_not_start_and_discards_early() {
        let mut d = Detector::new(sample_rule());
        let t0 = Instant::now();
        let range = Probe {
            health: true,
            weapon: true,
            start_text: true,
            ignore_mode: true,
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
    fn ocr_only_rule_starts_on_keywords_and_saves_on_end() {
        let mut rule = MatchRule::starter();
        rule.enabled = true;
        rule.start_words = vec!["buy phase".into()];
        let mut d = Detector::new(rule);
        let t0 = Instant::now();
        let start = Probe {
            start_text: true,
            ..Probe::default()
        };
        assert_eq!(d.observe(start, t0), Action::None);
        assert_eq!(d.observe(start, t0 + Duration::from_secs(2)), Action::Start);
        assert!(d.recording());
        // Mid-match (start banner gone, no end/lobby text): stays in match.
        let mid = Probe {
            health: true,
            weapon: true,
            ..Probe::default()
        };
        assert_eq!(d.observe(mid, t0 + Duration::from_secs(30)), Action::None);
        assert!(d.recording());
        // Victory screen saves after 2 confirmations.
        let end = Probe {
            match_end: true,
            ..Probe::default()
        };
        assert_eq!(d.observe(end, t0 + Duration::from_secs(60)), Action::None);
        assert_eq!(d.observe(end, t0 + Duration::from_secs(62)), Action::Save);
    }

    #[test]
    fn timeout_saves_a_running_match() {
        let mut rule = sample_rule();
        rule.max_minutes = 5;
        let mut d = Detector::new(rule);
        let t0 = Instant::now();
        d.observe(hud_probe(), t0);
        d.observe(hud_probe(), t0 + Duration::from_secs(1));
        assert_eq!(
            d.observe(hud_probe(), t0 + Duration::from_secs(5 * 60 + 1)),
            Action::Save
        );
    }

    #[test]
    fn throttles_in_match_ocr_and_skips_first_missing_health_spike() {
        let (mut d, t0) = started();
        assert_eq!(d.ocr_need(true, true), OcrNeed::None);
        d.observe(hud_probe(), t0 + Duration::from_secs(4));
        assert_eq!(d.ocr_need(true, true), OcrNeed::None);
        d.observe(hud_probe(), t0 + Duration::from_secs(6));
        assert_eq!(d.ocr_need(true, true), OcrNeed::None);
        d.observe(hud_probe(), t0 + Duration::from_secs(8));
        assert_eq!(d.ocr_need(true, true), OcrNeed::Lobby);
        assert_eq!(d.ocr_need(false, false), OcrNeed::None);
        assert_eq!(
            d.observe(Probe::default(), t0 + Duration::from_secs(10)),
            Action::None
        );
        assert_eq!(d.ocr_need(false, false), OcrNeed::AfterHudGone);
        let spec = Probe {
            spectating: true,
            ..Probe::default()
        };
        assert_eq!(d.observe(spec, t0 + Duration::from_secs(12)), Action::None);
        assert_eq!(d.ocr_need(false, false), OcrNeed::SpectatingEnd);
    }
}
