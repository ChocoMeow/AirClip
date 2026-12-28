use super::form::{
    game_initial, game_label, is_placeholder_id, parse_opt_roi, parse_rois, suggest_game_id,
    suggest_game_name, GameForm,
};
use super::roi_picker::{apply_roi_edit, drag_to_roi, hit_test_roi, Handle, RoiField};
use super::{Draft, Editor, Page};
use crate::config::games::{self, Game};
use crate::config::settings::Settings;
use crate::detect::match_detect::{MatchRule, Roi};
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
        icon_exe: String::new(),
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

#[test]
fn roi_picker_drag_normalization_and_field_roundtrip() {
    // Dragging in reverse order clamps, orders, and rounds to 2 decimals.
    let roi = drag_to_roi((0.954, 0.946), (0.049, 0.896)).unwrap();
    assert_eq!(
        roi,
        Roi {
            x0: 0.05,
            y0: 0.9,
            x1: 0.95,
            y1: 0.95,
        }
    );
    // Tiny accidental clicks are ignored.
    assert_eq!(drag_to_roi((0.5, 0.5), (0.504, 0.504)), None);

    let mut form = GameForm::default();
    RoiField::Health.write(&mut form, &[roi]);
    assert_eq!(RoiField::Health.read(&form), vec![roi]);
    RoiField::Health.write(&mut form, &[]);
    assert!(form.health_roi.is_empty());

    let second = Roi {
        x0: 0.2,
        y0: 0.0,
        x1: 0.8,
        y1: 0.12,
    };
    RoiField::Lobby.write(&mut form, &[roi, second]);
    assert_eq!(RoiField::Lobby.read(&form), vec![roi, second]);

    // Hit-testing detects interior (Move) and edges/corners (Resize).
    let box_roi = Roi {
        x0: 0.2,
        y0: 0.2,
        x1: 0.6,
        y1: 0.5,
    };
    assert_eq!(
        hit_test_roi(&[box_roi], 400.0, 175.0, 1000.0, 500.0),
        Some((0, Handle::Move))
    );
    assert_eq!(
        hit_test_roi(&[box_roi], 200.0, 100.0, 1000.0, 500.0),
        Some((
            0,
            Handle::Resize {
                left: true,
                right: false,
                top: true,
                bottom: false,
            }
        ))
    );
    assert_eq!(hit_test_roi(&[box_roi], 50.0, 50.0, 1000.0, 500.0), None);

    // Moving preserves box size and clamps at screen edges.
    let moved = apply_roi_edit(box_roi, Handle::Move, (0.3, 0.3), (0.95, 0.95));
    assert_eq!(
        moved,
        Roi {
            x0: 0.6,
            y0: 0.7,
            x1: 1.0,
            y1: 1.0,
        }
    );
    // Resizing a corner clamps minimum size so the box never inverts.
    let resized = apply_roi_edit(
        box_roi,
        Handle::Resize {
            left: false,
            right: true,
            top: false,
            bottom: true,
        },
        (0.6, 0.5),
        (0.1, 0.1),
    );
    assert_eq!(
        resized,
        Roi {
            x0: 0.2,
            y0: 0.2,
            x1: 0.22,
            y1: 0.22,
        }
    );
}
