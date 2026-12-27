//! AirClip: a tray program that waits for a game listed in games.toml, records its window (hardware H.264,
//! game sound, optional Discord and microphone) into a RAM ring buffer and writes the last N seconds to MP4 on a hotkey.
//! Never opens a handle to the game process.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod aac;
mod app;
mod audio;
mod capture;
mod config;
mod convert;
mod detect;
mod encoder;
mod games;
mod gpu;
mod match_detect;
mod mixer;
mod mp4;
mod ring;
mod session;
mod settings_ui;
mod stats;
mod tray;
mod util;

use app::{App, RunOpts};
use config::Settings;
use std::path::PathBuf;
use util::{drain_console, exe_dir, flush_log, log};
use windows::core::{w, Result, HSTRING};
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
use windows::Win32::Media::MediaFoundation::{MFShutdown, MFStartup, MFSTARTUP_FULL, MF_VERSION};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, SetPriorityClass, BELOW_NORMAL_PRIORITY_CLASS,
};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONINFORMATION, MB_OK};

const USAGE: &str = "AirClip runs from the system tray. Open Settings from the tray icon, or edit config.toml and games.toml next to the exe.\n\n\
Testing options:\n  --console             show the log in a console\n  --exe name.exe        record this program instead of games.toml\n  \
--monitor             record the whole primary monitor\n  --secs N              quit after N seconds\n  --auto-save N         save once, N seconds into a recording, then quit\n  \
--height/--fps/--bitrate/--buffer N, --game-gain/--mic-gain X, --audio-kbps N,\n  --audio-offset-ms N, --save-key N (F number), --quit-key N, --gpu-prio N, --no-mic, --no-game-audio,\n  \
--normal-priority, --out dir, --games path";

/// Command-line flags. They override config.toml (also after a reload).
#[derive(Default, Clone)]
struct Cli {
    height: Option<u32>,
    fps: Option<u32>,
    bitrate: Option<u32>,
    buffer: Option<u32>,
    gpu_prio: Option<i32>,
    game_gain: Option<f32>,
    mic_gain: Option<f32>,
    audio_kbps: Option<u32>,
    audio_offset: Option<i64>,
    save_key: Option<u32>,
    quit_key: Option<u32>,
    out: Option<PathBuf>,
    games: Option<PathBuf>,
    exe: Option<String>,
    secs: Option<u64>,
    auto_save: Option<u64>,
    no_mic: bool,
    no_game: bool,
    normal_priority: bool,
    monitor: bool,
    console: bool,
}

impl Cli {
    fn parse() -> Option<Cli> {
        let mut c = Cli::default();
        let mut it = std::env::args().skip(1);
        while let Some(flag) = it.next() {
            match flag.as_str() {
                "--no-mic" => c.no_mic = true,
                "--no-game-audio" => c.no_game = true,
                "--normal-priority" => c.normal_priority = true,
                "--monitor" => c.monitor = true,
                "--console" => c.console = true,
                _ => {
                    let v = it.next()?;
                    match flag.as_str() {
                        "--height" => c.height = Some(v.parse().ok()?),
                        "--fps" => c.fps = Some(v.parse().ok()?),
                        "--bitrate" => c.bitrate = Some(v.parse().ok()?),
                        "--buffer" => c.buffer = Some(v.parse().ok()?),
                        "--gpu-prio" => c.gpu_prio = Some(v.parse().ok()?),
                        "--game-gain" => c.game_gain = Some(v.parse().ok()?),
                        "--mic-gain" => c.mic_gain = Some(v.parse().ok()?),
                        "--audio-kbps" => c.audio_kbps = Some(v.parse().ok()?),
                        "--audio-offset-ms" => c.audio_offset = Some(v.parse().ok()?),
                        "--save-key" => c.save_key = Some(v.parse().ok()?),
                        "--quit-key" => c.quit_key = Some(v.parse().ok()?),
                        "--secs" => c.secs = Some(v.parse().ok()?),
                        "--auto-save" => c.auto_save = Some(v.parse().ok()?),
                        "--out" => c.out = Some(PathBuf::from(v)),
                        "--games" => c.games = Some(PathBuf::from(v)),
                        "--exe" => c.exe = Some(v),
                        _ => return None,
                    }
                }
            }
        }
        Some(c)
    }

    fn apply(&self, s: &mut Settings) {
        let cfg = &mut s.cfg;
        cfg.height = self.height.unwrap_or(cfg.height);
        cfg.fps = self.fps.unwrap_or(cfg.fps);
        cfg.bitrate_kbps = self.bitrate.unwrap_or(cfg.bitrate_kbps);
        cfg.buffer_secs = self.buffer.unwrap_or(cfg.buffer_secs);
        cfg.gpu_prio = self.gpu_prio.unwrap_or(cfg.gpu_prio);
        cfg.audio.game_gain = self.game_gain.unwrap_or(cfg.audio.game_gain);
        cfg.audio.mic_gain = self.mic_gain.unwrap_or(cfg.audio.mic_gain);
        cfg.audio.kbps = self.audio_kbps.unwrap_or(cfg.audio.kbps);
        cfg.audio.offset_ms = self.audio_offset.unwrap_or(cfg.audio.offset_ms);
        cfg.audio.mic &= !self.no_mic;
        cfg.audio.game &= !self.no_game;
        s.save_key = self.save_key.unwrap_or(s.save_key);
        s.quit_key = self.quit_key.unwrap_or(s.quit_key);
        if let Some(o) = &self.out {
            s.clips_dir = o.clone();
        }
        s.below_normal &= !self.normal_priority;
    }

    fn overrides_settings(&self) -> bool {
        self.height.is_some()
            || self.fps.is_some()
            || self.bitrate.is_some()
            || self.buffer.is_some()
            || self.gpu_prio.is_some()
            || self.game_gain.is_some()
            || self.mic_gain.is_some()
            || self.audio_kbps.is_some()
            || self.audio_offset.is_some()
            || self.save_key.is_some()
            || self.quit_key.is_some()
            || self.out.is_some()
            || self.games.is_some()
            || self.exe.is_some()
            || self.no_mic
            || self.no_game
            || self.normal_priority
    }
}

fn message(text: &str) {
    // SAFETY: both strings outlive the call.
    unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(text),
            w!("AirClip"),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

/// One instance per folder: a second launch would fight over the hotkey, the GPU and the clips folder.
fn already_running() -> bool {
    let path = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let hash = path.bytes().fold(0xcbf29ce484222325u64, |h, b| {
        (h ^ b as u64).wrapping_mul(0x100000001b3)
    });
    let name = HSTRING::from(format!("Local\\AirClip-{hash:016x}"));
    // SAFETY: the handle is intentionally kept for the life of the process; it is the lock.
    unsafe {
        let _ = CreateMutexW(None, false, &name);
        GetLastError() == ERROR_ALREADY_EXISTS
    }
}

fn main() {
    let Some(cli) = Cli::parse() else {
        util::attach_console();
        println!("{USAGE}");
        message(USAGE);
        return;
    };
    if cli.console {
        util::attach_console();
        util::disable_quick_edit();
    }
    if already_running() {
        message(
            "AirClip is already running. Look for its icon in the system tray (next to the clock).",
        );
        return;
    }
    if let Err(e) = run(cli) {
        log(format!("FATAL 0x{:08X} {}", e.code().0, e.message()));
        message(&format!(
            "AirClip could not start: 0x{:08X} {}",
            e.code().0,
            e.message()
        ));
    }
    flush_log();
    drain_console();
}

fn run(cli: Cli) -> Result<()> {
    let base = exe_dir();
    let config_path = base.join("config.toml");
    let (mut settings, warns) = config::load(&config_path, &base);
    cli.apply(&mut settings);
    for w in &warns {
        log(w);
    }
    if let Some(problem) = config::check(&settings) {
        log(format!("invalid settings: {problem}"));
        message(&format!("Invalid settings: {problem}"));
        return Ok(());
    }

    util::disable_power_throttling();
    log(format!(
        "running as administrator: {} (if the game runs as administrator and this does not, Windows blocks hotkeys from reaching this program)",
        if util::is_admin() { "yes" } else { "no" }
    ));
    // SAFETY: process-wide initialisation, done once before anything else.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        if settings.below_normal {
            let _ = SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS);
        }
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
    }

    let overrides = cli.clone();
    let opts = RunOpts {
        secs: cli.secs,
        auto_save: cli.auto_save,
        monitor: cli.monitor,
        exe: cli.exe.clone(),
        games_path: cli.games.clone().unwrap_or_else(|| base.join("games.toml")),
        config_path,
        overrides: Box::new(move |s| overrides.apply(s)),
        cli_overrides: cli.overrides_settings(),
    };
    let tray = match std::thread::Builder::new()
        .name("tray".into())
        .spawn(move || {
            // SAFETY: the tray thread owns the hidden window and its message loop.
            unsafe {
                CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            }
            let result = tray::run(move |hwnd| App::new(hwnd, settings, opts));
            settings_ui::quit();
            result
        }) {
        Ok(handle) => handle,
        Err(e) => {
            log(format!("could not start the tray thread: {e}"));
            message("AirClip could not start the tray.");
            unsafe {
                let _ = MFShutdown();
            }
            return Ok(());
        }
    };
    settings_ui::run_host();
    let result = match tray.join() {
        Ok(result) => result,
        Err(_) => {
            log("tray thread panicked");
            Ok(())
        }
    };
    // SAFETY: balanced with MFStartup above.
    unsafe {
        let _ = MFShutdown();
    }
    result
}
