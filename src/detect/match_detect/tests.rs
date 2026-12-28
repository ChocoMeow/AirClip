use super::probe::{has_any, health_bar_visible, panel_hud_present, roi_bounds, OcrNeed};
use super::*;
use std::time::{Duration, Instant};

fn sample_rule() -> MatchRule {
    crate::config::games::parse(crate::config::games::DEFAULT).unwrap()[0]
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
