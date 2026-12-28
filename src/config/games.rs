//! games.toml: the list of games and their optional full-match detection rules.
//! Lives next to the exe; a default is written if missing.

use super::settings::toml_string;
use crate::detect::match_detect::{MatchMode, MatchRule, Roi};
use serde::Deserialize;
use std::ops::RangeInclusive;
use std::path::Path;

pub const DEFAULT: &str = include_str!("../../games.toml");
pub const MAX_MINUTES_RANGE: RangeInclusive<u32> = 5..=180;

#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct Game {
    pub id: String,
    pub name: String,
    pub exe: Vec<String>,
    #[serde(default)]
    pub icon_exe: String,
    #[serde(default = "enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub match_record: MatchRule,
}

fn enabled() -> bool {
    true
}

#[derive(Deserialize)]
struct File {
    #[serde(default)]
    game: Vec<Game>,
}

pub fn parse(text: &str) -> Result<Vec<Game>, String> {
    toml::from_str::<File>(text)
        .map(|f| f.game)
        .map_err(|e| e.to_string())
}

fn has_words(words: &[String]) -> bool {
    words.iter().any(|w| !w.trim().is_empty())
}

/// First problem in a game list, if any. Used before saving from the settings panel.
pub fn check(games: &[Game]) -> Option<String> {
    for (i, g) in games.iter().enumerate() {
        let (n, id, name) = (i + 1, g.id.trim(), g.name.trim());
        if id.is_empty() {
            return Some(format!("第 {n} 個遊戲的 id 不可空白"));
        }
        if id.chars().any(|c| {
            matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control()
        }) {
            return Some(format!("第 {n} 個遊戲的 id 不可包含檔名禁用字元"));
        }
        if name.is_empty() {
            return Some(format!("第 {n} 個遊戲的名稱不可空白"));
        }
        if games[..i]
            .iter()
            .any(|o| o.id.trim().eq_ignore_ascii_case(id))
        {
            return Some(format!("遊戲 id \"{id}\" 重複"));
        }
        if g.enabled && g.exe.iter().all(|e| e.trim().is_empty()) {
            return Some(format!("已啟用的遊戲「{name}」至少需要一個 exe 名稱"));
        }
        let m = &g.match_record;
        if !MAX_MINUTES_RANGE.contains(&m.max_minutes) {
            return Some(format!(
                "遊戲「{name}」的最長分鐘數必須在 {} 到 {} 之間",
                MAX_MINUTES_RANGE.start(),
                MAX_MINUTES_RANGE.end()
            ));
        }
        for roi in m
            .health_roi
            .iter()
            .chain(&m.hud_roi)
            .chain(&m.start_rois)
            .chain(&m.lobby_rois)
            .chain(&m.ignore_rois)
            .chain(&m.spectate_rois)
            .chain(&m.end_rois)
        {
            if !roi.valid() {
                return Some(format!(
                    "遊戲「{name}」的辨識區域必須介於 0.0 到 1.0，且左上小於右下"
                ));
            }
        }
        if m.enabled && m.mode == MatchMode::Screen {
            if !m.has_pixel_hud() && !has_words(&m.start_words) {
                return Some(format!(
                    "遊戲「{name}」啟用畫面辨識整場錄影時，至少需設定血條區域、輔助 HUD 區域或開局關鍵字其中一項"
                ));
            }
            if !has_words(&m.end_words) && !has_words(&m.lobby_words) {
                return Some(format!(
                    "遊戲「{name}」啟用畫面辨識整場錄影時，至少需設定結算關鍵字或大廳關鍵字其中一項"
                ));
            }
        }
    }
    None
}

fn fmt_num(v: f32) -> String {
    let s = format!("{v}");
    if s.contains('.') {
        s
    } else {
        format!("{s}.0")
    }
}

fn fmt_roi(r: Roi) -> String {
    format!(
        "[{}, {}, {}, {}]",
        fmt_num(r.x0),
        fmt_num(r.y0),
        fmt_num(r.x1),
        fmt_num(r.y1)
    )
}

fn push_rois(out: &mut String, key: &str, rois: &[Roi]) {
    if !rois.is_empty() {
        let items: Vec<String> = rois.iter().copied().map(fmt_roi).collect();
        out.push_str(&format!("{key} = [{}]\n", items.join(", ")));
    }
}

fn push_words(out: &mut String, key: &str, words: &[String]) {
    let items: Vec<String> = words
        .iter()
        .map(|w| w.trim())
        .filter(|w| !w.is_empty())
        .map(toml_string)
        .collect();
    if !items.is_empty() {
        out.push_str(&format!("{key} = [{}]\n", items.join(", ")));
    }
}

/// Commented games.toml text.
pub fn render(games: &[Game]) -> String {
    let mut out = String::from(
        "# AirClip game list. Open Settings from the tray menu to edit games and full-match detection rules.\n\
         #   id      short name used in clip file names\n\
         #   name    display name\n\
         #   exe     process names to watch for (case-insensitive); the largest visible window of that process is recorded\n\
         #   enabled set to false to ignore the entry\n",
    );
    for g in games {
        let exe = g
            .exe
            .iter()
            .map(|e| e.trim())
            .filter(|e| !e.is_empty())
            .map(toml_string)
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!(
            "[[game]]\nid = {}\nname = {}\nexe = [{exe}]\nenabled = {}\n",
            toml_string(g.id.trim()),
            toml_string(g.name.trim()),
            g.enabled
        ));
        if !g.icon_exe.trim().is_empty() {
            out.push_str(&format!("icon_exe = {}\n", toml_string(g.icon_exe.trim())));
        }
        let m = &g.match_record;
        if *m != MatchRule::default() {
            out.push_str(&format!(
                "\n[game.match_record]\nenabled = {}\nmode = {}\nmax_minutes = {}\n",
                m.enabled,
                toml_string(m.mode.name()),
                m.max_minutes
            ));
            if let Some(r) = m.health_roi {
                out.push_str(&format!("health_roi = {}\n", fmt_roi(r)));
            }
            if let Some(r) = m.hud_roi {
                out.push_str(&format!("hud_roi = {}\n", fmt_roi(r)));
            }
            push_rois(&mut out, "start_rois", &m.start_rois);
            push_words(&mut out, "start_words", &m.start_words);
            push_rois(&mut out, "lobby_rois", &m.lobby_rois);
            push_words(&mut out, "lobby_words", &m.lobby_words);
            push_rois(&mut out, "ignore_rois", &m.ignore_rois);
            push_words(&mut out, "ignore_words", &m.ignore_words);
            push_rois(&mut out, "spectate_rois", &m.spectate_rois);
            push_words(&mut out, "spectate_words", &m.spectate_words);
            push_rois(&mut out, "end_rois", &m.end_rois);
            push_words(&mut out, "end_words", &m.end_words);
        }
        out.push('\n');
    }
    out
}

/// Write games.toml after `check`.
pub fn save(path: &Path, games: &[Game]) -> Result<(), String> {
    if let Some(problem) = check(games) {
        return Err(problem);
    }
    std::fs::write(path, render(games)).map_err(|e| format!("cannot write games.toml ({e})"))
}

/// Returns the games plus an optional warning for the log.
pub fn load(path: &Path) -> (Vec<Game>, Option<String>) {
    if !path.exists() {
        let _ = std::fs::write(path, DEFAULT);
    }
    let fallback = || parse(DEFAULT).unwrap_or_default();
    match std::fs::read_to_string(path) {
        Ok(t) => match parse(&t) {
            Ok(g) => (g, None),
            Err(e) => (
                fallback(),
                Some(format!(
                    "games.toml is invalid ({e}); using the built-in list"
                )),
            ),
        },
        Err(e) => (
            fallback(),
            Some(format!(
                "cannot read games.toml ({e}); using the built-in list"
            )),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_parses_and_has_match_rules() {
        let g = parse(DEFAULT).unwrap();
        assert_eq!(g[0].id, "apex");
        assert!(g[0].exe.iter().any(|e| e == "r5apex_dx12.exe"));
        assert!(g[0].enabled);
        assert!(!g[0].match_record.enabled);
        assert!(g[0].match_record.health_roi.is_some());
        assert!(!g[0].match_record.end_words.is_empty());
    }

    #[test]
    fn rejects_garbage_and_accepts_empty() {
        assert!(parse("[[game]]\nid = 3").is_err());
        assert!(parse("[[game]]\nid = \"a\"\nname = \"A\"\nexe = [\"a.exe\"]\n[game.match_record]\nhealth_roi = [0.8, 0.2, 0.1, 0.9]\n").is_err());
        assert!(parse("").unwrap().is_empty());
    }

    #[test]
    fn saved_default_and_custom_games_roundtrip() {
        let mut list = parse(DEFAULT).unwrap();
        list.push(Game {
            id: "lol".into(),
            name: "League of Legends".into(),
            exe: vec!["League of Legends.exe".into()],
            icon_exe: r"C:\Riot Games\League of Legends\Game\League of Legends.exe".into(),
            enabled: true,
            match_record: MatchRule {
                enabled: true,
                mode: MatchMode::Window,
                max_minutes: 60,
                ..MatchRule::default()
            },
        });
        let text = render(&list);
        let parsed = parse(&text).unwrap();
        assert_eq!(parsed, list);
        assert!(check(&parsed).is_none());
    }

    #[test]
    fn check_rejects_invalid_games_and_incomplete_screen_rules() {
        let mut g = parse(DEFAULT).unwrap();
        g[0].id.clear();
        assert!(check(&g).is_some());
        g = parse(DEFAULT).unwrap();
        g.push(g[0].clone());
        assert!(check(&g).is_some());
        g = parse(DEFAULT).unwrap();
        g[0].exe.clear();
        assert!(check(&g).is_some());
        g[0].enabled = false;
        assert!(check(&g).is_none());

        let mut bad = Game {
            id: "val".into(),
            name: "VALORANT".into(),
            exe: vec!["VALORANT-Win64-Shipping.exe".into()],
            icon_exe: String::new(),
            enabled: true,
            match_record: MatchRule {
                enabled: true,
                mode: MatchMode::Screen,
                ..MatchRule::default()
            },
        };
        assert!(check(std::slice::from_ref(&bad)).is_some());
        bad.match_record.start_words = vec!["BUY PHASE".into()];
        assert!(check(std::slice::from_ref(&bad)).is_some());
        bad.match_record.end_words = vec!["VICTORY".into()];
        assert!(check(std::slice::from_ref(&bad)).is_none());
    }
}
