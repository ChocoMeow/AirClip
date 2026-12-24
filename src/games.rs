//! games.toml: the list of games to watch for. Lives next to the exe; a default is written if missing.

use crate::config::toml_string;
use serde::Deserialize;
use std::path::Path;

pub const DEFAULT: &str = include_str!("../games.toml");

#[derive(Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Game {
    pub id: String,
    pub name: String,
    pub exe: Vec<String>,
    #[serde(default = "enabled")]
    pub enabled: bool,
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
    }
    None
}

/// Commented games.toml text.
pub fn render(games: &[Game]) -> String {
    let mut out = String::from(
        "# AirClip game list. Open Settings from the tray menu, or add a [[game]] block. No recompiling needed.\n\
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
            "[[game]]\nid = {}\nname = {}\nexe = [{exe}]\nenabled = {}\n\n",
            toml_string(g.id.trim()),
            toml_string(g.name.trim()),
            g.enabled
        ));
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
    fn default_parses_and_has_apex() {
        let g = parse(DEFAULT).unwrap();
        assert_eq!(g[0].id, "apex");
        assert!(g[0].exe.iter().any(|e| e == "r5apex_dx12.exe"));
        assert!(g[0].enabled);
    }

    #[test]
    fn rejects_garbage_and_accepts_empty() {
        assert!(parse("[[game]]\nid = 3").is_err());
        assert!(parse("").unwrap().is_empty());
    }

    #[test]
    fn saved_default_list_roundtrips() {
        let original = parse(DEFAULT).unwrap();
        let text = render(&original);
        let parsed = parse(&text).unwrap();
        assert_eq!(parsed, original);
        assert!(text.contains("[[game]]"));
        assert!(check(&original).is_none());
    }

    #[test]
    fn check_rejects_blank_duplicate_and_empty_exe() {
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
    }
}
