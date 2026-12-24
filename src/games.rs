//! games.toml: the list of games to watch for. Lives next to the exe; a default is written if missing.

use serde::Deserialize;
use std::path::Path;

pub const DEFAULT: &str = include_str!("../games.toml");

#[derive(Deserialize, Clone, Debug)]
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
}
