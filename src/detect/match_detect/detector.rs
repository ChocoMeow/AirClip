//! Lobby / Match / Spectating transition state machine.

use super::probe::{
    health_bar_present, health_bar_visible, panel_hud_present, probe_frame, OcrNeed, Probe,
};
use super::rule::{MatchRule, SampleFrame};
use std::time::{Duration, Instant};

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
