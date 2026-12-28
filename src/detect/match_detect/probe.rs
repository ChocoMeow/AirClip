//! Frame pixel HUD heuristics and OCR keyword probing.

use super::rule::{MatchRule, Roi, SampleFrame};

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OcrNeed {
    None,
    Lobby,
    LobbyAndIgnore,
    AfterHudGone,
    SpectatingEnd,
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

#[cfg(windows)]
fn read_text_until(
    frame: &SampleFrame,
    stop_if: impl Fn(&str) -> bool,
) -> windows::core::Result<String> {
    super::ocr::read_text(frame, stop_if)
}

#[cfg(not(windows))]
fn read_text_until(_frame: &SampleFrame, _stop_if: impl Fn(&str) -> bool) -> Result<String, ()> {
    Ok(String::new())
}

fn ocr_roi_until(frame: &SampleFrame, roi: Roi, stop_if: impl Fn(&str) -> bool) -> String {
    let Some(crop) = frame.crop(roi) else {
        return String::new();
    };
    read_text_until(&crop, stop_if).unwrap_or_default()
}

fn scan_rois(frame: &SampleFrame, rois: &[Roi], words: &[String]) -> bool {
    !words.is_empty()
        && effective_rois(rois)
            .iter()
            .any(|&roi| has_any(&ocr_roi_until(frame, roi, |t| has_any(t, words)), words))
}

/// Scan `rois` for `primary` and `secondary` keywords, short-circuiting on the first hit.
fn scan_pair(
    frame: &SampleFrame,
    rois: &[Roi],
    primary: &[String],
    secondary: &[String],
    stop_on_secondary: bool,
) -> (bool, bool) {
    if primary.is_empty() {
        return (false, false);
    }
    let (mut hit_a, mut hit_b) = (false, false);
    for &roi in effective_rois(rois) {
        let text = ocr_roi_until(frame, roi, |t| has_any(t, primary) || has_any(t, secondary));
        hit_a |= has_any(&text, primary);
        hit_b |= has_any(&text, secondary);
        if hit_a || (stop_on_secondary && hit_b) {
            break;
        }
    }
    (hit_a, hit_b)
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
            probe.lobby_menu = scan_rois(frame, &rule.lobby_rois, &rule.lobby_words);
        }
        OcrNeed::LobbyAndIgnore => {
            let (ign, lob) = scan_pair(
                frame,
                &rule.ignore_rois,
                &rule.ignore_words,
                &rule.lobby_words,
                true,
            );
            (probe.ignore_mode, probe.lobby_menu) = (ign, lob);
            if !probe.ignore_mode && !probe.lobby_menu {
                let (lob, ign) = scan_pair(
                    frame,
                    &rule.lobby_rois,
                    &rule.lobby_words,
                    &rule.ignore_words,
                    true,
                );
                (probe.lobby_menu, probe.ignore_mode) = (lob, ign);
            }
            if !probe.ignore_mode && !probe.lobby_menu && !rule.start_words.is_empty() {
                probe.start_text = scan_rois(frame, &rule.start_rois, &rule.start_words);
            }
        }
        OcrNeed::AfterHudGone => {
            let (lob, end) = scan_pair(
                frame,
                &rule.lobby_rois,
                &rule.lobby_words,
                &rule.end_words,
                true,
            );
            if lob || end {
                (probe.lobby_menu, probe.match_end) = (lob, end);
                return probe;
            }
            let (end, spec) = scan_pair(
                frame,
                &rule.end_rois,
                &rule.end_words,
                &rule.spectate_words,
                false,
            );
            if end {
                probe.match_end = true;
                return probe;
            }
            probe.spectating = spec;
            if !probe.spectating {
                let (spec, end) = scan_pair(
                    frame,
                    &rule.spectate_rois,
                    &rule.spectate_words,
                    &rule.end_words,
                    true,
                );
                (probe.spectating, probe.match_end) = (spec, end);
            }
        }
        OcrNeed::SpectatingEnd => {
            let (lob, end) = scan_pair(
                frame,
                &rule.lobby_rois,
                &rule.lobby_words,
                &rule.end_words,
                true,
            );
            if lob || end {
                (probe.lobby_menu, probe.match_end) = (lob, end);
                return probe;
            }
            probe.match_end = scan_rois(frame, &rule.end_rois, &rule.end_words);
        }
    }
    probe
}
