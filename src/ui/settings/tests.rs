use super::form::{
    game_initial, game_label, is_placeholder_id, parse_opt_roi, parse_rois, suggest_game_id,
    suggest_game_name, GameForm,
};
use super::{Draft, Editor, Page};
use crate::config::games::{self, Game};
use crate::config::settings::Settings;
use crate::detect::match_detect::MatchRule;
use std::path::PathBuf;

#[test]
fn game_form_roundtrips_and_validates_rois() {
    let mut game = games::parse(games::DEFAULT).unwrap().remove(0);
    let form = GameForm::from_game(Some(&game));
    let mut copy = game.clone();
    form.apply_to(&mut copy).unwrap();
    assert_eq!(copy, game);

    // Full-width Chinese punctuation is accepted seamlessly.
    let rois = parse_rois("0.1, 0.2, 0.3, 0.4； 0.5，0.5，0.9，0.9", "測試").unwrap();
    assert_eq!(rois.len(), 2);
    assert!(parse_opt_roi("0.8, 0.2, 0.1, 0.9", "測試").is_err());
    assert!(parse_opt_roi("0.1, 0.2, 1.5, 0.9", "測試").is_err());
    assert_eq!(parse_opt_roi("  ", "測試").unwrap(), None);

    game.match_record.enabled = true;
    assert!(game_label(&game).contains("整場"));
}

#[test]
fn suggests_clean_unique_ids_and_names_from_windows() {
    let mut games = games::parse(games::DEFAULT).unwrap();
    assert_eq!(
        suggest_game_id("VALORANT-Win64-Shipping.exe", &games, None),
        "valorant-win64-shipping"
    );
    assert_eq!(
        suggest_game_id("League of Legends.exe", &games, None),
        "league_of_legends"
    );
    assert_eq!(suggest_game_id("apex.exe", &games, None), "apex2");
    assert_eq!(suggest_game_id("apex.exe", &games, Some(0)), "apex");
    assert_eq!(suggest_game_id("中文遊戲.exe", &games, None), "game");

    games.push(Game {
        id: "game".into(),
        name: "G".into(),
        exe: vec!["g.exe".into()],
        enabled: true,
        match_record: MatchRule::default(),
    });
    assert_eq!(suggest_game_id("中文遊戲.exe", &games, None), "game2");

    assert_eq!(
        suggest_game_name("  Apex Legends  ", "r5apex_dx12.exe"),
        "Apex Legends"
    );
    assert_eq!(suggest_game_name("   ", "cs2.exe"), "cs2");
    assert!(is_placeholder_id("game"));
    assert!(is_placeholder_id("game2"));
    assert!(!is_placeholder_id("apex"));
}

#[test]
fn sidebar_game_selection_and_editing_transitions() {
    let base = PathBuf::from(".");
    let draft = Draft {
        settings: Settings::defaults(&base),
        games: games::parse(games::DEFAULT).unwrap(),
        games_locked: false,
        cli_overrides: false,
        config_path: base.join("config.toml"),
        games_path: base.join("games.toml"),
        base,
    };
    let mut editor = Editor::new(draft, true);
    assert!(editor.page == Page::Video);

    // Selecting a game from the sidebar switches straight to the game page.
    editor.select_game(0);
    assert!(editor.page == Page::Games);
    assert_eq!(editor.selected, 0);

    // Adding a game while on another page switches to Games and selects the new game.
    editor.page = Page::Audio;
    editor.add_manual_game();
    assert!(editor.page == Page::Games);
    assert_eq!(editor.draft.games.len(), 2);
    assert_eq!(editor.selected, 1);

    // Deleting the last game clamps selection to the remaining item.
    editor.delete_selected_game();
    assert_eq!(editor.draft.games.len(), 1);
    assert_eq!(editor.selected, 0);

    // Minimal sidebar toggle updates state and game initials format cleanly.
    editor.set_sidebar_compact(true);
    assert!(editor.sidebar_compact);
    editor.set_sidebar_compact(false);
    assert!(!editor.sidebar_compact);
    assert_eq!(game_initial(&editor.draft.games[0]), "A");

    // Adding, editing, and removing extra audio sources updates settings cleanly.
    editor.add_manual_audio_source();
    assert_eq!(editor.draft.settings.cfg.audio.extra_sources.len(), 1);
    editor.extra_audio_exes[0] = "Spotify.exe, Music.exe".into();
    let settings = editor.current_settings();
    assert_eq!(
        settings.cfg.audio.extra_sources[0].exe,
        vec!["Spotify.exe", "Music.exe"]
    );
    editor.remove_audio_source(0);
    assert!(editor.draft.settings.cfg.audio.extra_sources.is_empty());
}
