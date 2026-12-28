//! Application logic that does not depend on the window: when to record, hotkeys, pause, reload.
//! The tray window (tray.rs) calls into this on the tray thread.

use crate::config::games::{self, Game};
use crate::config::settings::{self as config, Settings};
use crate::detect::windows as detect;
use crate::media::capture::End;
use crate::media::session::{FullMatch, Notify, Session, Target};
use crate::platform::util::{exe_dir, flush_log, foreground_title, log};
use crate::ui::settings::{self as settings_ui, Draft};
use crate::ui::tray;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Diagnostics::Debug::Beep;
use windows::Win32::System::Threading::{
    GetCurrentProcess, SetPriorityClass, BELOW_NORMAL_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, RegisterHotKey, UnregisterHotKey, MOD_NOREPEAT,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, SetTimer, SW_SHOWNORMAL};

pub enum Flow {
    Continue,
    Quit,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Waiting,
    Recording,
    WaitingMatch,
    RecordingMatch,
    NoFrames,
    Paused,
}

/// Options that come from the command line (mostly for testing) rather than config.toml.
pub struct RunOpts {
    pub secs: Option<u64>,
    pub auto_save: Option<u64>,
    pub monitor: bool,
    pub exe: Option<String>,
    pub games_path: PathBuf,
    pub config_path: PathBuf,
    /// Re-applied after every config reload so command-line flags keep winning.
    pub overrides: Box<dyn Fn(&mut Settings) + Send>,
    /// True when any command-line flag overrides config.toml or games.toml.
    pub cli_overrides: bool,
}

const TIMER_ID: usize = 1;
const SAVE_ID: i32 = 1;
const QUIT_ID: i32 = 2;

/// Results of finished clip writes, waiting for the UI thread to show them.
static SAVED: Mutex<VecDeque<(bool, String)>> = Mutex::new(VecDeque::new());

pub fn take_saved() -> Option<(bool, String)> {
    SAVED.lock().ok().and_then(|mut q| q.pop_front())
}

/// Virtual-key code of F1..F12.
fn vk(n: u32) -> u32 {
    0x6F + n
}

fn apply_priority(below_normal: bool) {
    // SAFETY: changing this process's own priority class.
    unsafe {
        let class = if below_normal {
            BELOW_NORMAL_PRIORITY_CLASS
        } else {
            NORMAL_PRIORITY_CLASS
        };
        let _ = SetPriorityClass(GetCurrentProcess(), class);
    }
}

pub struct App {
    hwnd: isize,
    settings: Settings,
    opts: RunOpts,
    games: Vec<Game>,
    session: Option<Session>,
    candidate: Option<detect::Found>,
    fails: u32,
    cooldown_until: Instant,
    auto_saved: bool,
    writers: Vec<JoinHandle<()>>,
    process_start: Instant,
    ticks: u64,
    last_tick: Instant,
    last_key: Instant,
    key_down: [bool; 2],
    paused: bool,
    state: State,
    shown_name: String,
}

impl App {
    pub fn new(hwnd: isize, settings: Settings, opts: RunOpts) -> App {
        let mut app = App {
            hwnd,
            settings,
            games: Vec::new(),
            opts,
            session: None,
            candidate: None,
            fails: 0,
            cooldown_until: Instant::now(),
            auto_saved: false,
            writers: Vec::new(),
            process_start: Instant::now(),
            ticks: 0,
            last_tick: Instant::now(),
            last_key: Instant::now()
                .checked_sub(Duration::from_secs(5))
                .unwrap_or_else(Instant::now),
            key_down: [false; 2],
            paused: false,
            state: State::Waiting,
            shown_name: String::new(),
        };
        app.games = app.load_games();
        app
    }

    fn load_games(&self) -> Vec<Game> {
        match &self.opts.exe {
            Some(exe) => vec![Game {
                id: exe.trim_end_matches(".exe").to_string(),
                name: exe.clone(),
                exe: vec![exe.clone()],
                icon_exe: String::new(),
                enabled: true,
                match_record: Default::default(),
            }],
            None => {
                let (g, warn) = games::load(&self.opts.games_path);
                if let Some(w) = warn {
                    log(w);
                }
                g
            }
        }
    }

    pub fn start(&mut self) -> Flow {
        apply_priority(self.settings.below_normal);
        self.register_hotkeys();
        self.set_timer(1000);
        let names: Vec<_> = self
            .games
            .iter()
            .filter(|g| g.enabled)
            .map(|g| g.name.as_str())
            .collect();
        if self.opts.monitor {
            log("monitor mode: recording the whole primary monitor");
        } else {
            log(format!("waiting for: {}", names.join(", ")));
        }
        self.tick()
    }

    fn hwnd(&self) -> HWND {
        HWND(self.hwnd as *mut _)
    }

    fn set_timer(&self, ms: u32) {
        // SAFETY: re-arms our own window timer (same id replaces it).
        unsafe {
            SetTimer(Some(self.hwnd()), TIMER_ID, ms, None);
        }
    }

    pub fn register_hotkeys(&self) {
        // SAFETY: thread-bound hotkeys on our own window.
        unsafe {
            for id in [SAVE_ID, QUIT_ID] {
                let _ = UnregisterHotKey(Some(self.hwnd()), id);
            }
            for (id, n) in [
                (SAVE_ID, self.settings.save_key),
                (QUIT_ID, self.settings.quit_key),
            ] {
                if n != 0 && RegisterHotKey(Some(self.hwnd()), id, MOD_NOREPEAT, vk(n)).is_err() {
                    log(format!(
                        "F{n} is taken by another program; choose another key in config.toml"
                    ));
                }
            }
        }
    }

    pub fn unregister_hotkeys(&self) {
        // SAFETY: as above.
        unsafe {
            for id in [SAVE_ID, QUIT_ID] {
                let _ = UnregisterHotKey(Some(self.hwnd()), id);
            }
        }
    }

    /// Save and quit keys arrive by two independent routes: RegisterHotKey and, while recording, a
    /// 50 ms poll of the key state. Whichever sees the press first acts; a 700 ms debounce drops the other.
    pub fn hotkey(&mut self, id: i32, via: &str) -> Flow {
        if self.last_key.elapsed() < Duration::from_millis(700) {
            return Flow::Continue;
        }
        self.last_key = Instant::now();
        let save = id == SAVE_ID;
        let n = if save {
            self.settings.save_key
        } else {
            self.settings.quit_key
        };
        log(format!(
            "F{n} received ({via}), foreground window: '{}'",
            foreground_title()
        ));
        if save {
            self.save();
            Flow::Continue
        } else {
            Flow::Quit
        }
    }

    pub fn on_timer(&mut self) -> Flow {
        if self.session.is_some() {
            for (i, id) in [(0, SAVE_ID), (1, QUIT_ID)] {
                let n = if id == SAVE_ID {
                    self.settings.save_key
                } else {
                    self.settings.quit_key
                };
                if n == 0 {
                    continue;
                }
                // SAFETY: plain key state query.
                let down = unsafe { GetAsyncKeyState(vk(n) as i32) } as u16 & 0x8000 != 0;
                let pressed = down && !self.key_down[i];
                self.key_down[i] = down;
                if pressed && matches!(self.hotkey(id, "key polling"), Flow::Quit) {
                    return Flow::Quit;
                }
            }
        }
        if self.last_tick.elapsed() >= Duration::from_millis(990) {
            return self.tick();
        }
        Flow::Continue
    }

    fn notifier(&self) -> Notify {
        let (hwnd, beep) = (self.hwnd, self.settings.beep);
        Arc::new(move |r| {
            let ok = r.is_ok();
            if beep {
                // On the writer thread, so the short beep never delays anything. The game's own sound is the
                // only thing recorded, so the beep does not end up in a clip.
                // SAFETY: plain call.
                unsafe {
                    let _ = if ok { Beep(1000, 90) } else { Beep(320, 260) };
                }
            }
            let text = match r {
                Ok(p) => p
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default(),
                Err(e) => e,
            };
            if let Ok(mut q) = SAVED.lock() {
                q.push_back((ok, text));
            }
            // SAFETY: posting to our own window from another thread is allowed.
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(hwnd as *mut _)),
                    tray::WM_SAVED,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        })
    }

    pub fn save(&mut self) {
        let notify = self.notifier();
        match &self.session {
            Some(s) => self
                .writers
                .extend(s.save(&self.settings.clips_dir, notify)),
            None => {
                log("not recording a game right now");
                notify(Err("not recording a game right now".to_string()));
            }
        }
    }

    fn join_writers(&mut self) {
        for w in self.writers.drain(..) {
            let _ = w.join();
        }
    }

    pub fn toggle_pause(&mut self) {
        self.paused = !self.paused;
        if self.paused {
            log("recording paused from the tray menu");
            if let Some(s) = self.session.take() {
                s.stop();
                self.set_timer(1000);
            }
        } else {
            log("recording resumed");
            self.fails = 0;
            self.cooldown_until = Instant::now();
        }
        self.refresh_state();
    }

    pub fn open_clips(&self) {
        let _ = std::fs::create_dir_all(&self.settings.clips_dir);
        let wide: Vec<u16> = self
            .settings
            .clips_dir
            .as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: wide is NUL terminated and outlives the call.
        unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                PCWSTR(wide.as_ptr()),
                None,
                None,
                SW_SHOWNORMAL,
            );
        }
    }

    pub fn reload(&mut self) {
        let (mut s, warns) = config::load(&self.opts.config_path, &exe_dir());
        (self.opts.overrides)(&mut s);
        if let Some(problem) = config::check(&s) {
            log(format!("settings not reloaded: {problem}"));
            tray::balloon(
                self.hwnd(),
                "AirClip",
                &format!("設定未重新載入：{problem}"),
            );
            return;
        }
        for w in &warns {
            log(w);
        }
        let cfg_changed = self.settings.cfg != s.cfg;
        let clips_changed = self.settings.clips_dir != s.clips_dir;
        let new_games = self.load_games();
        let (match_changed, match_disabled) = match &self.session {
            Some(sess) => {
                let old_rule = self
                    .games
                    .iter()
                    .find(|g| g.id == sess.id)
                    .map(|g| &g.match_record);
                let new_rule = new_games
                    .iter()
                    .find(|g| g.id == sess.id)
                    .map(|g| &g.match_record);
                let enabled_any =
                    old_rule.is_some_and(|r| r.enabled) || new_rule.is_some_and(|r| r.enabled);
                let changed = old_rule != new_rule || (enabled_any && clips_changed);
                let disabled = new_rule.is_none_or(|r| !r.enabled);
                (changed, disabled)
            }
            None => (false, false),
        };
        let in_match = self
            .session
            .as_ref()
            .is_some_and(|sess| sess.match_recording());
        self.settings = s;
        apply_priority(self.settings.below_normal);
        self.register_hotkeys();
        self.games = new_games;
        self.fails = 0;
        if (!in_match && (cfg_changed || match_changed)) || (in_match && match_disabled) {
            if let Some(sess) = self.session.take() {
                log("recording settings changed, restarting session");
                sess.stop();
                self.candidate = None;
                self.cooldown_until = Instant::now();
                self.set_timer(1000);
            }
            log("settings reloaded and applied.");
        } else if (cfg_changed || match_changed) && in_match {
            log("settings reloaded. Full-match recording in progress; changes apply when the next recording starts.");
        } else {
            log("settings reloaded.");
        }
        let msg = if warns.is_empty() {
            "設定已重新載入".to_string()
        } else {
            format!("設定已重新載入，但有 {} 則警告，請查看紀錄", warns.len())
        };
        tray::balloon(self.hwnd(), "AirClip", &msg);
        self.refresh_state();
    }

    /// Settings shown in the panel come from disk so command-line overrides are not written back.
    pub fn settings_draft(&self) -> Draft {
        let base = exe_dir();
        let (settings, warns) = config::load(&self.opts.config_path, &base);
        for w in warns {
            log(w);
        }
        Draft {
            settings,
            games: self.load_games(),
            games_locked: self.opts.exe.is_some(),
            cli_overrides: self.opts.cli_overrides,
            base,
            config_path: self.opts.config_path.clone(),
            games_path: self.opts.games_path.clone(),
        }
    }

    pub fn open_settings(&self) {
        settings_ui::open(self.hwnd, self.settings_draft());
    }

    pub fn save_log(&self) {
        flush_log();
        log(format!(
            "diagnostic log written to {}",
            exe_dir().join("airclip-report.txt").display()
        ));
    }

    pub fn can_save(&self) -> bool {
        self.session.is_some()
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub fn save_key(&self) -> u32 {
        self.settings.save_key
    }

    pub fn wants_balloon(&self) -> bool {
        self.settings.notify
    }

    pub fn status_text(&self) -> String {
        let waiting: Vec<_> = self
            .games
            .iter()
            .filter(|g| g.enabled)
            .map(|g| g.name.as_str())
            .collect();
        let name = self.session.as_ref().map(|s| s.name.as_str()).unwrap_or("");
        match self.state {
            State::Waiting => format!(
                "等待 {}",
                if waiting.is_empty() {
                    "遊戲"
                } else {
                    waiting.first().copied().unwrap_or("遊戲")
                }
            ),
            State::Recording => format!("正在錄製 {name}"),
            State::WaitingMatch => format!("等待 {name} 對局"),
            State::RecordingMatch => format!("正在錄製 {name} 對局"),
            State::NoFrames => format!("{name}：暫停擷取（背景／最小化）"),
            State::Paused => "已暫停".to_string(),
        }
    }

    fn refresh_state(&mut self) {
        let st = if self.paused {
            State::Paused
        } else if let Some(s) = &self.session {
            if s.frame_age_secs().is_some_and(|a| a > 5) {
                State::NoFrames
            } else if s.full_match() {
                if s.match_recording() {
                    State::RecordingMatch
                } else {
                    State::WaitingMatch
                }
            } else {
                State::Recording
            }
        } else {
            State::Waiting
        };
        let name = self
            .session
            .as_ref()
            .map(|s| s.name.clone())
            .unwrap_or_default();
        if st != self.state || name != self.shown_name {
            self.state = st;
            self.shown_name = name;
            tray::set_status(self.hwnd(), st, &self.status_text());
        }
    }

    pub fn shutdown(&mut self) {
        self.unregister_hotkeys();
        if let Some(s) = self.session.take() {
            s.stop();
        }
        self.join_writers();
    }

    /// Called once a second.
    fn tick(&mut self) -> Flow {
        let gap = self.last_tick.elapsed();
        if self.ticks > 0 && gap > Duration::from_millis(3500) {
            log(format!(
                "main loop was stalled for {:.1} s (process suspended or throttled by Windows?)",
                gap.as_secs_f64()
            ));
        }
        self.last_tick = Instant::now();
        self.ticks += 1;
        if self
            .opts
            .secs
            .is_some_and(|s| self.process_start.elapsed().as_secs() >= s)
        {
            return Flow::Quit;
        }
        let flow = self.tick_inner();
        self.refresh_state();
        flow
    }

    fn tick_inner(&mut self) -> Flow {
        if let Some(s) = &self.session {
            if self.fails > 0 && s.frame_age_secs().is_some() {
                self.fails = 0;
            }
            if !self.auto_saved
                && self
                    .opts
                    .auto_save
                    .is_some_and(|n| s.started.elapsed().as_secs() >= n)
            {
                self.auto_saved = true;
                self.save();
                if self.opts.secs.is_none() {
                    self.join_writers();
                    return Flow::Quit;
                }
            }
            if self.session.as_ref().is_some_and(|s| s.finished()) {
                if let Some(s) = self.session.take() {
                    let id = s.id.clone();
                    let delay = match s.stop() {
                        End::Closed => {
                            self.fails = 0;
                            log(format!("[{id}] window closed, recording stopped"));
                            2
                        }
                        End::Aspect => {
                            self.fails = 0;
                            log(format!(
                                "[{id}] window shape changed, restarting (buffer cleared)"
                            ));
                            1
                        }
                        e => {
                            self.fails += 1;
                            log(format!("[{id}] recording stopped unexpectedly ({e:?})"));
                            5
                        }
                    };
                    self.candidate = None;
                    self.cooldown_until = Instant::now() + Duration::from_secs(delay);
                    self.set_timer(1000);
                    self.give_up_if_needed();
                }
            }
            return Flow::Continue;
        }
        if self.paused || Instant::now() < self.cooldown_until {
            return Flow::Continue;
        }

        let (target, id, name, pid, match_rule) = if self.opts.monitor {
            (
                Target::PrimaryMonitor,
                "monitor".to_string(),
                "primary monitor".to_string(),
                None,
                None,
            )
        } else {
            let Some(f) = detect::find(&self.games) else {
                self.candidate = None;
                return Flow::Continue;
            };
            if self.candidate != Some(f) {
                // Wait for the window to stop changing before committing to an output size.
                self.candidate = Some(f);
                log(format!(
                    "detected {} (pid {}, window {}x{}), waiting for it to settle",
                    self.games[f.game].name, f.pid, f.width, f.height
                ));
                return Flow::Continue;
            }
            let g = &self.games[f.game];
            (
                Target::Window(f.hwnd),
                g.id.clone(),
                g.name.clone(),
                Some(f.pid),
                g.match_record.enabled.then(|| g.match_record.clone()),
            )
        };
        let full = match_rule.map(|rule| FullMatch {
            clips_dir: self.settings.clips_dir.clone(),
            rule,
            notify: self.notifier(),
        });
        match Session::start(&self.settings.cfg, target, &id, &name, pid, full) {
            Ok(s) => {
                log(format!(
                    "recording {name}. F{} saves the last {} s",
                    self.settings.save_key, self.settings.cfg.buffer_secs
                ));
                self.session = Some(s);
                self.auto_saved = false;
                self.key_down = [false; 2];
                self.set_timer(100);
            }
            Err(e) => {
                self.fails += 1;
                log(format!(
                    "could not start recording: 0x{:08X} {}",
                    e.code().0,
                    e.message()
                ));
                self.cooldown_until = Instant::now() + Duration::from_secs(10);
                self.give_up_if_needed();
            }
        }
        Flow::Continue
    }

    /// A tray program should not retry forever or vanish: after three failures it pauses and says why.
    fn give_up_if_needed(&mut self) {
        if self.fails >= 3 {
            self.paused = true;
            log("recording failed 3 times in a row; paused. Check the log, then Resume from the tray menu.");
            tray::balloon(
                self.hwnd(),
                "AirClip",
                "錄影連續失敗，已暫停。請先儲存診斷紀錄，再從系統匣選單繼續錄影。",
            );
        }
    }
}
