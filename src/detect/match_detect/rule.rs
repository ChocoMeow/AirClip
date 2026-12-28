//! Per-game full-match rule definitions, normalized screen ROIs, and downscaled sample frames.

use serde::Deserialize;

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
        let (x0, y0, x1, y1) = super::probe::roi_bounds(self, roi);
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
