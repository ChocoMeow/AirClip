//! Game form text buffers, ROI parsing/formatting, and game metadata helpers.

use crate::config::games::Game;
use crate::detect::match_detect::Roi;

/// Text buffers for editing the selected game's exe list and screen-detection rules.
#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct GameForm {
    pub exe: String,
    pub health_roi: String,
    pub hud_roi: String,
    pub start_words: String,
    pub start_rois: String,
    pub lobby_words: String,
    pub lobby_rois: String,
    pub ignore_words: String,
    pub ignore_rois: String,
    pub spectate_words: String,
    pub spectate_rois: String,
    pub end_words: String,
    pub end_rois: String,
}

impl GameForm {
    pub fn from_game(game: Option<&Game>) -> Self {
        let Some(g) = game else {
            return Self::default();
        };
        let m = &g.match_record;
        Self {
            exe: g.exe.join(", "),
            health_roi: m.health_roi.map(fmt_roi).unwrap_or_default(),
            hud_roi: m.hud_roi.map(fmt_roi).unwrap_or_default(),
            start_words: m.start_words.join(", "),
            start_rois: fmt_rois(&m.start_rois),
            lobby_words: m.lobby_words.join(", "),
            lobby_rois: fmt_rois(&m.lobby_rois),
            ignore_words: m.ignore_words.join(", "),
            ignore_rois: fmt_rois(&m.ignore_rois),
            spectate_words: m.spectate_words.join(", "),
            spectate_rois: fmt_rois(&m.spectate_rois),
            end_words: m.end_words.join(", "),
            end_rois: fmt_rois(&m.end_rois),
        }
    }

    pub fn apply_to(&self, game: &mut Game) -> Result<(), String> {
        let m = &mut game.match_record;
        let health_roi = parse_opt_roi(&self.health_roi, "血條區域")?;
        let hud_roi = parse_opt_roi(&self.hud_roi, "輔助 HUD 區域")?;
        let start_rois = parse_rois(&self.start_rois, "開局辨識區域")?;
        let lobby_rois = parse_rois(&self.lobby_rois, "大廳辨識區域")?;
        let ignore_rois = parse_rois(&self.ignore_rois, "排除辨識區域")?;
        let spectate_rois = parse_rois(&self.spectate_rois, "觀戰辨識區域")?;
        let end_rois = parse_rois(&self.end_rois, "結算辨識區域")?;

        game.exe = split_words(&self.exe);
        m.health_roi = health_roi;
        m.hud_roi = hud_roi;
        m.start_rois = start_rois;
        m.start_words = split_words(&self.start_words);
        m.lobby_rois = lobby_rois;
        m.lobby_words = split_words(&self.lobby_words);
        m.ignore_rois = ignore_rois;
        m.ignore_words = split_words(&self.ignore_words);
        m.spectate_rois = spectate_rois;
        m.spectate_words = split_words(&self.spectate_words);
        m.end_rois = end_rois;
        m.end_words = split_words(&self.end_words);
        Ok(())
    }
}

pub(super) fn split_words(text: &str) -> Vec<String> {
    text.split([',', '，', ';', '；', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

pub(super) fn fmt_roi(r: Roi) -> String {
    format!("{}, {}, {}, {}", r.x0, r.y0, r.x1, r.y1)
}

pub(super) fn fmt_rois(rois: &[Roi]) -> String {
    rois.iter()
        .copied()
        .map(fmt_roi)
        .collect::<Vec<_>>()
        .join("; ")
}

pub(super) fn parse_opt_roi(text: &str, label: &str) -> Result<Option<Roi>, String> {
    let trimmed = text.trim().trim_matches(['[', ']']);
    if trimmed.is_empty() {
        return Ok(None);
    }
    let nums: Option<Vec<f32>> = trimmed
        .split([',', '，', ' ', '\t'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.parse::<f32>().ok())
        .collect();
    if let Some(v) = nums {
        if let Ok(arr) = <[f32; 4]>::try_from(v) {
            if let Ok(roi) = Roi::try_from(arr) {
                return Ok(Some(roi));
            }
        }
    }
    Err(format!(
        "「{label}」格式錯誤：請輸入 4 個 0~1 的比例值（x0, y0, x1, y1，且左上小於右下），例如 0.05, 0.90, 0.18, 0.95"
    ))
}

pub(super) fn parse_rois(text: &str, label: &str) -> Result<Vec<Roi>, String> {
    text.split([';', '；', '\n'])
        .filter_map(|part| parse_opt_roi(part, label).transpose())
        .collect()
}

pub(super) fn game_title(game: &Game) -> &str {
    let name = game.name.trim();
    if !name.is_empty() {
        name
    } else {
        game.id.trim()
    }
}

pub(super) fn game_label(game: &Game) -> String {
    let name = game_title(game);
    if !game.enabled {
        format!("{name}（停用）")
    } else if game.match_record.enabled {
        format!("{name}（整場）")
    } else {
        name.to_string()
    }
}

pub(super) fn game_initial(game: &Game) -> String {
    game_title(game)
        .chars()
        .next()
        .map(|ch| ch.to_uppercase().to_string())
        .unwrap_or_else(|| "?".into())
}

fn strip_exe_suffix(exe: &str) -> &str {
    let trimmed = exe.trim();
    if trimmed.len() > 4 && trimmed[trimmed.len() - 4..].eq_ignore_ascii_case(".exe") {
        &trimmed[..trimmed.len() - 4]
    } else {
        trimmed
    }
}

pub(super) fn suggest_game_id(exe: &str, games: &[Game], ignore_index: Option<usize>) -> String {
    let stem = strip_exe_suffix(exe);
    let mut slug = String::new();
    let mut prev_sep = false;
    for ch in stem.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            slug.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if !slug.is_empty() && !prev_sep {
            slug.push('_');
            prev_sep = true;
        }
    }
    let base = slug.trim_matches('_');
    let base = if base.is_empty() { "game" } else { base };
    let taken = |candidate: &str| {
        games
            .iter()
            .enumerate()
            .any(|(i, g)| Some(i) != ignore_index && g.id.trim().eq_ignore_ascii_case(candidate))
    };
    if !taken(base) {
        return base.to_string();
    }
    let mut n = 2;
    loop {
        let candidate = format!("{base}{n}");
        if !taken(&candidate) {
            return candidate;
        }
        n += 1;
    }
}

pub(super) fn suggest_game_name(title: &str, exe: &str) -> String {
    let cleaned = title.trim();
    if !cleaned.is_empty() {
        return cleaned.chars().take(80).collect::<String>().trim().into();
    }
    match strip_exe_suffix(exe) {
        "" => "新遊戲".into(),
        stem => stem.into(),
    }
}

pub(super) fn is_placeholder_id(id: &str) -> bool {
    let id = id.trim();
    id == "game"
        || id
            .strip_prefix("game")
            .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
}

pub(super) fn moved_index(selected: usize, from: usize, to: usize) -> usize {
    match selected {
        s if s == from => to,
        s if from < to && s > from && s <= to => s - 1,
        s if to < from && s >= to && s < from => s + 1,
        s => s,
    }
}
