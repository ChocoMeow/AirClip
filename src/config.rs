//! config.toml: user settings, plus the plain-data types the rest of the program shares.
//! Pure Rust so the parsing rules are unit tested on any machine.

use serde::Deserialize;
use std::path::{Path, PathBuf};

pub const DEFAULT_TEXT: &str = include_str!("../config.toml");

#[derive(Clone, Debug, PartialEq)]
pub struct AudioCfg {
    pub game: bool,
    pub mic: bool,
    pub discord: bool,
    pub game_gain: f32,
    pub mic_gain: f32,
    pub discord_gain: f32,
    pub kbps: u32,
    /// Positive delays the audio relative to the video.
    pub offset_ms: i64,
}

/// Everything a recording session needs.
#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub buffer_secs: u32,
    pub gpu_prio: Option<i32>,
    pub audio: AudioCfg,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub cfg: Config,
    pub save_key: u32,
    /// 0 = no quit hotkey.
    pub quit_key: u32,
    pub clips_dir: PathBuf,
    pub beep: bool,
    pub notify: bool,
    pub below_normal: bool,
    /// Apex Legends only: write a full-match MP4 when a match is detected.
    pub apex_full_match: bool,
    pub apex_max_minutes: u32,
}

impl Settings {
    pub fn defaults(base: &Path) -> Self {
        Settings {
            cfg: Config {
                height: 720,
                fps: 60,
                bitrate_kbps: 8000,
                buffer_secs: 60,
                gpu_prio: Some(-3),
                audio: AudioCfg {
                    game: true,
                    mic: true,
                    discord: false,
                    game_gain: 1.0,
                    mic_gain: 1.0,
                    discord_gain: 1.0,
                    kbps: 192,
                    offset_ms: 0,
                },
            },
            save_key: 9,
            quit_key: 0,
            clips_dir: base.join("clips"),
            beep: true,
            notify: true,
            below_normal: true,
            apex_full_match: false,
            apex_max_minutes: 40,
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Video {
    height: Option<u32>,
    fps: Option<u32>,
    bitrate_kbps: Option<u32>,
    buffer_secs: Option<u32>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Audio {
    game: Option<bool>,
    mic: Option<bool>,
    discord: Option<bool>,
    game_gain: Option<f32>,
    mic_gain: Option<f32>,
    discord_gain: Option<f32>,
    kbps: Option<u32>,
    offset_ms: Option<i64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Hotkeys {
    save: Option<String>,
    quit: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Behaviour {
    clips_dir: Option<String>,
    beep_on_save: Option<bool>,
    notify_on_save: Option<bool>,
    below_normal_priority: Option<bool>,
    gpu_priority: Option<i32>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Apex {
    full_match: Option<bool>,
    max_minutes: Option<u32>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct File {
    video: Video,
    audio: Audio,
    hotkeys: Hotkeys,
    behaviour: Behaviour,
    apex: Apex,
}

/// 9 -> "F9", 0 -> "".
pub fn key_name(n: u32) -> String {
    if n == 0 {
        String::new()
    } else {
        format!("F{n}")
    }
}

/// Path written to config.toml: relative to the exe folder when possible.
pub fn clips_dir_setting(dir: &Path, base: &Path) -> String {
    match dir.strip_prefix(base) {
        Ok(rel) if !rel.as_os_str().is_empty() => rel.to_string_lossy().replace('/', "\\"),
        _ => dir.to_string_lossy().into_owned(),
    }
}

/// Same rule as parsing: empty falls back to `clips` next to the exe.
pub fn resolve_clips_dir(text: &str, base: &Path) -> PathBuf {
    let d = text.trim();
    if d.is_empty() {
        return base.join("clips");
    }
    let p = PathBuf::from(d);
    if p.is_absolute() {
        p
    } else {
        base.join(p)
    }
}

pub(crate) fn toml_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn toml_f32(v: f32) -> String {
    if (v - v.round()).abs() < 1e-6 {
        format!("{v:.1}")
    } else {
        let s = format!("{v:.3}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

/// Commented config.toml text for the given settings.
pub fn render(s: &Settings, base: &Path) -> String {
    let gpu = s.cfg.gpu_prio.unwrap_or(-3);
    format!(
        "\
# AirClip settings. Open Settings from the tray menu, or edit this file and choose Reload settings.
# Anything missing or invalid falls back to the default shown here and is reported in the log.

[video]
height = {height}          # output height; width follows the game's shape. 540 is lighter, 1080 is sharper
fps = {fps}              # 30 or 60 recommended
bitrate_kbps = {bitrate}   # constant bitrate. 720p60: 6000-10000. 540p30: 3000-4000
buffer_secs = {buffer}      # how many seconds are kept in RAM (about 7.5 MB per 8 s at 8000 kbps)

[audio]
game = {game}           # the game's own sound
mic = {mic}            # default microphone
discord = {discord}        # Discord voice and sounds; other apps stay out of the clip
game_gain = {game_gain}       # 0.0 to 4.0
mic_gain = {mic_gain}
discord_gain = {discord_gain}
kbps = {kbps}            # 96, 128, 160 or 192
offset_ms = {offset}         # delay sound by this many ms (negative = earlier), for fixing a constant A/V offset

[hotkeys]
save = {save}           # F1 to F12
quit = {quit}             # empty = no quit hotkey; quit from the tray menu

[behaviour]
clips_dir = {clips}   # relative to this folder, or a full path such as \"D:\\\\Clips\"
beep_on_save = {beep}   # short beep when a clip is written (the reliable signal while a game is fullscreen)
notify_on_save = {notify} # tray balloon with the file name (Windows hides it while a game is fullscreen)
below_normal_priority = {below}  # lets the game win any CPU contention
gpu_priority = {gpu}      # -7 to 7. Default -3 lets the game keep the GPU; 0 uses the Windows default

[apex]
full_match = {full}    # Apex only: when a match starts, write the whole match to clips (about 60 MB per minute)
max_minutes = {mins}      # stop and save if the end screen is missed. 5-180
",
        height = s.cfg.height,
        fps = s.cfg.fps,
        bitrate = s.cfg.bitrate_kbps,
        buffer = s.cfg.buffer_secs,
        game = s.cfg.audio.game,
        mic = s.cfg.audio.mic,
        discord = s.cfg.audio.discord,
        game_gain = toml_f32(s.cfg.audio.game_gain),
        mic_gain = toml_f32(s.cfg.audio.mic_gain),
        discord_gain = toml_f32(s.cfg.audio.discord_gain),
        kbps = s.cfg.audio.kbps,
        offset = s.cfg.audio.offset_ms,
        save = toml_string(&key_name(s.save_key)),
        quit = toml_string(&key_name(s.quit_key)),
        clips = toml_string(&clips_dir_setting(&s.clips_dir, base)),
        beep = s.beep,
        notify = s.notify,
        below = s.below_normal,
        gpu = gpu,
        full = s.apex_full_match,
        mins = s.apex_max_minutes,
    )
}

/// Write config.toml. Fails if `check` rejects the settings or the folder is not writable.
pub fn save(path: &Path, s: &Settings, base: &Path) -> Result<(), String> {
    if let Some(problem) = check(s) {
        return Err(problem);
    }
    std::fs::write(path, render(s, base)).map_err(|e| format!("cannot write config.toml ({e})"))
}

/// "F9" -> 9, "" -> 0 (disabled), anything else -> None.
pub fn parse_key(s: &str) -> Option<u32> {
    let s = s.trim();
    if s.is_empty() {
        return Some(0);
    }
    let n: u32 = s.strip_prefix(['F', 'f'])?.parse().ok()?;
    (1..=12).contains(&n).then_some(n)
}

/// Apply `value` if it passes `ok`, otherwise keep the default and say so.
fn take<T: Copy + std::fmt::Display>(
    target: &mut T,
    value: Option<T>,
    name: &str,
    ok: impl Fn(T) -> bool,
    range: &str,
    warn: &mut Vec<String>,
) {
    if let Some(v) = value {
        if ok(v) {
            *target = v;
        } else {
            warn.push(format!(
                "config.toml: {name} = {v} is not valid ({range}); using {target}"
            ));
        }
    }
}

/// Parse config text on top of the defaults. Never fails: problems become warnings.
pub fn parse(text: &str, base: &Path) -> (Settings, Vec<String>) {
    let mut s = Settings::defaults(base);
    let mut warn = Vec::new();
    let f: File = match toml::from_str(text) {
        Ok(f) => f,
        Err(e) => {
            warn.push(format!(
                "config.toml could not be read ({}); using the defaults",
                e.message()
            ));
            return (s, warn);
        }
    };
    let c = &mut s.cfg;
    take(
        &mut c.height,
        f.video.height,
        "height",
        |v| (240..=2160).contains(&v),
        "240-2160",
        &mut warn,
    );
    take(
        &mut c.fps,
        f.video.fps,
        "fps",
        |v| (10..=120).contains(&v),
        "10-120",
        &mut warn,
    );
    take(
        &mut c.bitrate_kbps,
        f.video.bitrate_kbps,
        "bitrate_kbps",
        |v| (500..=100_000).contains(&v),
        "500-100000",
        &mut warn,
    );
    take(
        &mut c.buffer_secs,
        f.video.buffer_secs,
        "buffer_secs",
        |v| (5..=300).contains(&v),
        "5-300",
        &mut warn,
    );
    take(
        &mut c.audio.game,
        f.audio.game,
        "game",
        |_| true,
        "",
        &mut warn,
    );
    take(
        &mut c.audio.mic,
        f.audio.mic,
        "mic",
        |_| true,
        "",
        &mut warn,
    );
    take(
        &mut c.audio.discord,
        f.audio.discord,
        "discord",
        |_| true,
        "",
        &mut warn,
    );
    take(
        &mut c.audio.game_gain,
        f.audio.game_gain,
        "game_gain",
        |v| (0.0..=4.0).contains(&v),
        "0.0-4.0",
        &mut warn,
    );
    take(
        &mut c.audio.mic_gain,
        f.audio.mic_gain,
        "mic_gain",
        |v| (0.0..=4.0).contains(&v),
        "0.0-4.0",
        &mut warn,
    );
    take(
        &mut c.audio.discord_gain,
        f.audio.discord_gain,
        "discord_gain",
        |v| (0.0..=4.0).contains(&v),
        "0.0-4.0",
        &mut warn,
    );
    take(
        &mut c.audio.kbps,
        f.audio.kbps,
        "kbps",
        |v| [96, 128, 160, 192].contains(&v),
        "96, 128, 160 or 192",
        &mut warn,
    );
    take(
        &mut c.audio.offset_ms,
        f.audio.offset_ms,
        "offset_ms",
        |v| (-300..=300).contains(&v),
        "-300 to 300",
        &mut warn,
    );
    if let Some(g) = f.behaviour.gpu_priority {
        if (-7..=7).contains(&g) {
            c.gpu_prio = Some(g);
        } else {
            warn.push(format!(
                "config.toml: gpu_priority = {g} is not valid (-7 to 7); using -3 so the game keeps the GPU"
            ));
        }
    }
    for (name, text, target, allow_empty) in [
        ("save", f.hotkeys.save, &mut s.save_key, false),
        ("quit", f.hotkeys.quit, &mut s.quit_key, true),
    ] {
        if let Some(t) = text {
            match parse_key(&t) {
                Some(0) if !allow_empty => {
                    warn.push("config.toml: the save hotkey cannot be empty; using F9".to_string())
                }
                Some(n) => *target = n,
                None => warn.push(format!(
                    "config.toml: hotkey {name} = \"{t}\" is not F1 to F12; keeping the default"
                )),
            }
        }
    }
    if s.save_key == s.quit_key {
        warn.push(
            "config.toml: save and quit hotkeys are the same; quit hotkey disabled".to_string(),
        );
        s.quit_key = 0;
    }
    take(
        &mut s.beep,
        f.behaviour.beep_on_save,
        "beep_on_save",
        |_| true,
        "",
        &mut warn,
    );
    take(
        &mut s.notify,
        f.behaviour.notify_on_save,
        "notify_on_save",
        |_| true,
        "",
        &mut warn,
    );
    take(
        &mut s.below_normal,
        f.behaviour.below_normal_priority,
        "below_normal_priority",
        |_| true,
        "",
        &mut warn,
    );
    if let Some(d) = f.behaviour.clips_dir {
        s.clips_dir = resolve_clips_dir(&d, base);
    }
    take(
        &mut s.apex_full_match,
        f.apex.full_match,
        "full_match",
        |_| true,
        "",
        &mut warn,
    );
    take(
        &mut s.apex_max_minutes,
        f.apex.max_minutes,
        "max_minutes",
        |v| (5..=180).contains(&v),
        "5-180",
        &mut warn,
    );
    (s, warn)
}

/// First problem found in a finished Settings (used for command-line overrides), if any.
pub fn check(s: &Settings) -> Option<String> {
    let c = &s.cfg;
    let bad = |name: &str, range: &str| Some(format!("{name} must be {range}"));
    if !(240..=2160).contains(&c.height) {
        return bad("height", "240-2160");
    }
    if !(10..=120).contains(&c.fps) {
        return bad("fps", "10-120");
    }
    if !(500..=100_000).contains(&c.bitrate_kbps) {
        return bad("bitrate", "500-100000 kbps");
    }
    if !(5..=300).contains(&c.buffer_secs) {
        return bad("buffer", "5-300 seconds");
    }
    if ![96, 128, 160, 192].contains(&c.audio.kbps) {
        return bad("audio kbps", "96, 128, 160 or 192");
    }
    if !(0.0..=4.0).contains(&c.audio.game_gain)
        || !(0.0..=4.0).contains(&c.audio.mic_gain)
        || !(0.0..=4.0).contains(&c.audio.discord_gain)
    {
        return bad("gain", "0.0-4.0");
    }
    if !(-300..=300).contains(&c.audio.offset_ms) {
        return bad("audio offset", "-300 to 300 ms");
    }
    if c.gpu_prio.is_some_and(|g| !(-7..=7).contains(&g)) {
        return bad("gpu priority", "-7 to 7");
    }
    if !(1..=12).contains(&s.save_key)
        || s.quit_key > 12
        || (s.quit_key != 0 && s.quit_key == s.save_key)
    {
        return bad("hotkeys", "F1-F12 and different from each other");
    }
    if !(5..=180).contains(&s.apex_max_minutes) {
        return bad("max_minutes", "5-180");
    }
    None
}

/// Read config.toml next to the exe, writing the commented default first if it does not exist.
pub fn load(path: &Path, base: &Path) -> (Settings, Vec<String>) {
    if !path.exists() {
        let _ = std::fs::write(path, DEFAULT_TEXT);
    }
    match std::fs::read_to_string(path) {
        Ok(t) => parse(&t, base),
        Err(e) => {
            let (s, mut w) = parse("", base);
            w.push(format!(
                "config.toml could not be read ({e}); using the defaults"
            ));
            (s, w)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shipped_default_file_is_valid_and_matches_the_defaults() {
        let base = Path::new("C:\\app");
        let (s, warn) = parse(DEFAULT_TEXT, base);
        assert!(warn.is_empty(), "{warn:?}");
        let d = Settings::defaults(base);
        assert_eq!(
            (
                s.cfg.height,
                s.cfg.fps,
                s.cfg.bitrate_kbps,
                s.cfg.buffer_secs
            ),
            (
                d.cfg.height,
                d.cfg.fps,
                d.cfg.bitrate_kbps,
                d.cfg.buffer_secs
            )
        );
        assert_eq!(
            (s.save_key, s.quit_key, s.cfg.audio.kbps, s.cfg.gpu_prio),
            (9, 0, 192, Some(-3))
        );
        assert_eq!(s.clips_dir, base.join("clips"));
        assert!(!s.apex_full_match);
        assert_eq!(s.apex_max_minutes, 40);
        assert!(!s.cfg.audio.discord);
        assert_eq!(s.cfg.audio.discord_gain, 1.0);
    }

    #[test]
    fn discord_audio_settings_parse() {
        let (s, w) = parse(
            "[audio]\ndiscord = true\ndiscord_gain = 1.5\n",
            Path::new("x"),
        );
        assert!(w.is_empty(), "{w:?}");
        assert!(s.cfg.audio.discord);
        assert_eq!(s.cfg.audio.discord_gain, 1.5);
    }

    #[test]
    fn apex_full_match_settings_parse_and_reject_bad_minutes() {
        let (s, w) = parse(
            "[apex]\nfull_match = true\nmax_minutes = 25\n",
            Path::new("x"),
        );
        assert!(w.is_empty(), "{w:?}");
        assert!(s.apex_full_match);
        assert_eq!(s.apex_max_minutes, 25);
        let (s, w) = parse("[apex]\nmax_minutes = 2\n", Path::new("x"));
        assert!(!s.apex_full_match);
        assert_eq!(s.apex_max_minutes, 40);
        assert_eq!(w.len(), 1, "{w:?}");
    }

    #[test]
    fn bad_values_fall_back_with_a_warning() {
        let (s, w) = parse(
            "[video]\nheight = 9000\nfps = 60\n[audio]\nkbps = 100\n[hotkeys]\nsave = \"G9\"\n",
            Path::new("x"),
        );
        assert_eq!(s.cfg.height, 720);
        assert_eq!(s.cfg.audio.kbps, 192);
        assert_eq!(s.save_key, 9);
        assert_eq!(w.len(), 3, "{w:?}");
    }

    #[test]
    fn check_accepts_defaults_and_rejects_nonsense() {
        let mut s = Settings::defaults(Path::new("x"));
        assert!(check(&s).is_none());
        s.cfg.fps = 500;
        assert!(check(&s).is_some());
        s.cfg.fps = 60;
        s.quit_key = s.save_key;
        assert!(check(&s).is_some());
    }

    #[test]
    fn broken_toml_gives_defaults_not_a_crash() {
        let (s, w) = parse("[video\nheight=", Path::new("x"));
        assert_eq!(s.cfg.fps, 60);
        assert_eq!(w.len(), 1);
    }

    #[test]
    fn keys_clips_dir_and_priority() {
        assert_eq!(parse_key("f12"), Some(12));
        assert_eq!(parse_key(""), Some(0));
        assert_eq!(parse_key("F13"), None);
        let (s, w) = parse("[hotkeys]\nsave = \"F8\"\nquit = \"F8\"\n[behaviour]\nclips_dir = \"D:\\\\Clips\"\ngpu_priority = -3\n", Path::new("C:\\app"));
        assert_eq!((s.save_key, s.quit_key, s.cfg.gpu_prio), (8, 0, Some(-3)));
        assert_eq!(w.len(), 1);
        // Drive-letter paths are only absolute on Windows, which is where this setting is used.
        #[cfg(windows)]
        assert_eq!(s.clips_dir, PathBuf::from("D:\\Clips"));
        let (s2, _) = parse("[behaviour]\nclips_dir = \"sub\"\n", Path::new("/app"));
        assert_eq!(s2.clips_dir, Path::new("/app").join("sub"));
    }

    #[test]
    fn saved_defaults_roundtrip_without_warnings() {
        let base = Path::new("C:\\app");
        let d = Settings::defaults(base);
        let text = render(&d, base);
        let (s, warn) = parse(&text, base);
        assert!(warn.is_empty(), "{warn:?}\n{text}");
        assert_eq!(s, d);
        assert!(text.contains("# AirClip settings"));
        assert!(text.contains("clips_dir = \"clips\""));
    }

    #[test]
    fn saved_custom_values_roundtrip() {
        let base = Path::new("C:\\app");
        let mut s = Settings::defaults(base);
        s.cfg.height = 1080;
        s.cfg.fps = 30;
        s.cfg.audio.game_gain = 1.5;
        s.cfg.audio.offset_ms = -40;
        s.save_key = 8;
        s.quit_key = 12;
        s.clips_dir = base.join("other");
        s.cfg.gpu_prio = Some(-3);
        s.apex_full_match = true;
        s.apex_max_minutes = 25;
        let text = render(&s, base);
        let (parsed, warn) = parse(&text, base);
        assert!(warn.is_empty(), "{warn:?}\n{text}");
        assert_eq!(parsed, s);
        assert_eq!(
            clips_dir_setting(&base.join("clips"), base),
            "clips".to_string()
        );
        assert_eq!(key_name(0), "");
        assert_eq!(key_name(9), "F9");
    }
}
