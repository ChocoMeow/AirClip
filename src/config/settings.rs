//! config.toml: user settings, plus the plain-data types the rest of the program shares.
//! Pure Rust so the parsing rules are unit tested on any machine.

use serde::Deserialize;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

pub const DEFAULT_TEXT: &str = include_str!("../../config.toml");

pub const HEIGHT_RANGE: RangeInclusive<u32> = 240..=2160;
pub const FPS_RANGE: RangeInclusive<u32> = 10..=120;
pub const BITRATE_RANGE: RangeInclusive<u32> = 500..=100_000;
pub const BUFFER_RANGE: RangeInclusive<u32> = 5..=300;
pub const GAIN_RANGE: RangeInclusive<f32> = 0.0..=4.0;
pub const OFFSET_RANGE: RangeInclusive<i64> = -300..=300;
pub const GPU_PRIO_RANGE: RangeInclusive<i32> = -7..=7;
pub const AUDIO_KBPS: [u32; 4] = [96, 128, 160, 192];
pub const HOTKEY_RANGE: RangeInclusive<u32> = 1..=12;

#[derive(Clone, Debug, PartialEq)]
pub struct ExtraAudioSource {
    pub name: String,
    pub exe: Vec<String>,
    pub enabled: bool,
    pub gain: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AudioCfg {
    pub game: bool,
    pub mic: bool,
    /// Empty = Windows default input device; otherwise a WASAPI endpoint ID.
    pub mic_device: String,
    pub game_gain: f32,
    pub mic_gain: f32,
    pub extra_sources: Vec<ExtraAudioSource>,
    pub kbps: u32,
    /// Positive delays the audio relative to the video.
    pub offset_ms: i64,
}

impl AudioCfg {
    pub fn has_any_enabled(&self) -> bool {
        self.game || self.mic || self.extra_sources.iter().any(|s| s.enabled)
    }
}

/// Everything a recording session needs.
#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub buffer_secs: u32,
    pub gpu_prio: i32,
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
}

impl Settings {
    pub fn defaults(base: &Path) -> Self {
        Settings {
            cfg: Config {
                height: 720,
                fps: 60,
                bitrate_kbps: 8000,
                buffer_secs: 60,
                gpu_prio: 0,
                audio: AudioCfg {
                    game: true,
                    mic: true,
                    mic_device: String::new(),
                    game_gain: 1.0,
                    mic_gain: 1.0,
                    extra_sources: Vec::new(),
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
struct RawAudioSource {
    name: Option<String>,
    exe: Option<Vec<String>>,
    enabled: Option<bool>,
    gain: Option<f32>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Audio {
    game: Option<bool>,
    mic: Option<bool>,
    mic_device: Option<String>,
    game_gain: Option<f32>,
    mic_gain: Option<f32>,
    source: Option<Vec<RawAudioSource>>,
    // Legacy fields from older config.toml files; migrated to `extra_sources` when enabled.
    discord: Option<bool>,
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
struct File {
    video: Video,
    audio: Audio,
    hotkeys: Hotkeys,
    behaviour: Behaviour,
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
    let mut out = format!(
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
mic = {mic}            # microphone input
mic_device = {mic_device}       # empty = Windows default microphone
game_gain = {game_gain}       # 0.0 to 4.0
mic_gain = {mic_gain}
kbps = {kbps}            # 96, 128, 160 or 192
offset_ms = {offset}         # delay sound by this many ms (negative = earlier), for fixing a constant A/V offset
",
        height = s.cfg.height,
        fps = s.cfg.fps,
        bitrate = s.cfg.bitrate_kbps,
        buffer = s.cfg.buffer_secs,
        game = s.cfg.audio.game,
        mic = s.cfg.audio.mic,
        mic_device = toml_string(s.cfg.audio.mic_device.trim()),
        game_gain = toml_f32(s.cfg.audio.game_gain),
        mic_gain = toml_f32(s.cfg.audio.mic_gain),
        kbps = s.cfg.audio.kbps,
        offset = s.cfg.audio.offset_ms,
    );
    for src in &s.cfg.audio.extra_sources {
        let exe = src
            .exe
            .iter()
            .map(|e| e.trim())
            .filter(|e| !e.is_empty())
            .map(toml_string)
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!(
            "\n[[audio.source]]\nname = {}\nexe = [{exe}]\nenabled = {}\ngain = {}\n",
            toml_string(src.name.trim()),
            src.enabled,
            toml_f32(src.gain),
        ));
    }
    out.push_str(&format!(
        "\n\
[hotkeys]
save = {save}           # F1 to F12
quit = {quit}             # empty = no quit hotkey; quit from the tray menu

[behaviour]
clips_dir = {clips}   # relative to this folder, or a full path such as \"D:\\\\Clips\"
beep_on_save = {beep}   # short beep when a clip is written (the reliable signal while a game is fullscreen)
notify_on_save = {notify} # tray balloon with the file name (Windows hides it while a game is fullscreen)
below_normal_priority = {below}  # lets the game win any CPU contention
gpu_priority = {gpu}      # -7 to 7. Default 0 (Windows default); negative lets the game win GPU contention
",
        save = toml_string(&key_name(s.save_key)),
        quit = toml_string(&key_name(s.quit_key)),
        clips = toml_string(&clips_dir_setting(&s.clips_dir, base)),
        beep = s.beep,
        notify = s.notify,
        below = s.below_normal,
        gpu = s.cfg.gpu_prio,
    ));
    out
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
    HOTKEY_RANGE.contains(&n).then_some(n)
}

/// Apply `value` if it falls within `range`, otherwise keep the default and warn.
fn take_range<T: Copy + PartialOrd + std::fmt::Display>(
    target: &mut T,
    value: Option<T>,
    name: &str,
    range: RangeInclusive<T>,
    warn: &mut Vec<String>,
) {
    if let Some(v) = value {
        if range.contains(&v) {
            *target = v;
        } else {
            warn.push(format!(
                "config.toml: {name} = {v} is not valid ({}-{}); using {target}",
                range.start(),
                range.end()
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
    take_range(
        &mut c.height,
        f.video.height,
        "height",
        HEIGHT_RANGE,
        &mut warn,
    );
    take_range(&mut c.fps, f.video.fps, "fps", FPS_RANGE, &mut warn);
    take_range(
        &mut c.bitrate_kbps,
        f.video.bitrate_kbps,
        "bitrate_kbps",
        BITRATE_RANGE,
        &mut warn,
    );
    take_range(
        &mut c.buffer_secs,
        f.video.buffer_secs,
        "buffer_secs",
        BUFFER_RANGE,
        &mut warn,
    );
    c.audio.game = f.audio.game.unwrap_or(c.audio.game);
    c.audio.mic = f.audio.mic.unwrap_or(c.audio.mic);
    if let Some(dev) = f.audio.mic_device {
        c.audio.mic_device = dev.trim().to_string();
    }
    take_range(
        &mut c.audio.game_gain,
        f.audio.game_gain,
        "game_gain",
        GAIN_RANGE,
        &mut warn,
    );
    take_range(
        &mut c.audio.mic_gain,
        f.audio.mic_gain,
        "mic_gain",
        GAIN_RANGE,
        &mut warn,
    );
    if let Some(raw_sources) = f.audio.source {
        for (i, raw) in raw_sources.into_iter().enumerate() {
            let mut gain = 1.0;
            take_range(
                &mut gain,
                raw.gain,
                &format!("audio.source[{}].gain", i + 1),
                GAIN_RANGE,
                &mut warn,
            );
            let exe: Vec<String> = raw
                .exe
                .unwrap_or_default()
                .into_iter()
                .map(|e| e.trim().to_string())
                .filter(|e| !e.is_empty())
                .collect();
            let name = raw
                .name
                .as_deref()
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .or_else(|| exe.first().map(String::as_str))
                .map(String::from)
                .unwrap_or_else(|| format!("音訊來源 {}", i + 1));
            c.audio.extra_sources.push(ExtraAudioSource {
                name,
                exe,
                enabled: raw.enabled.unwrap_or(true),
                gain,
            });
        }
    } else if f.audio.discord == Some(true) {
        let mut gain = 1.0;
        take_range(
            &mut gain,
            f.audio.discord_gain,
            "discord_gain",
            GAIN_RANGE,
            &mut warn,
        );
        c.audio.extra_sources.push(ExtraAudioSource {
            name: "Discord".into(),
            exe: [
                "Discord.exe",
                "DiscordPTB.exe",
                "DiscordCanary.exe",
                "DiscordDevelopment.exe",
            ]
            .map(String::from)
            .into(),
            enabled: true,
            gain,
        });
    }
    if let Some(v) = f.audio.kbps {
        if AUDIO_KBPS.contains(&v) {
            c.audio.kbps = v;
        } else {
            warn.push(format!(
                "config.toml: kbps = {v} is not valid (96, 128, 160 or 192); using {}",
                c.audio.kbps
            ));
        }
    }
    take_range(
        &mut c.audio.offset_ms,
        f.audio.offset_ms,
        "offset_ms",
        OFFSET_RANGE,
        &mut warn,
    );
    take_range(
        &mut c.gpu_prio,
        f.behaviour.gpu_priority,
        "gpu_priority",
        GPU_PRIO_RANGE,
        &mut warn,
    );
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
    s.beep = f.behaviour.beep_on_save.unwrap_or(s.beep);
    s.notify = f.behaviour.notify_on_save.unwrap_or(s.notify);
    s.below_normal = f.behaviour.below_normal_priority.unwrap_or(s.below_normal);
    if let Some(d) = f.behaviour.clips_dir {
        s.clips_dir = resolve_clips_dir(&d, base);
    }
    (s, warn)
}

/// First problem found in a finished Settings (used for command-line overrides), if any.
pub fn check(s: &Settings) -> Option<String> {
    let c = &s.cfg;
    let bad = |name: &str, range: &str| Some(format!("{name} must be {range}"));
    if !HEIGHT_RANGE.contains(&c.height) {
        return bad("height", "240-2160");
    }
    if !FPS_RANGE.contains(&c.fps) {
        return bad("fps", "10-120");
    }
    if !BITRATE_RANGE.contains(&c.bitrate_kbps) {
        return bad("bitrate", "500-100000 kbps");
    }
    if !BUFFER_RANGE.contains(&c.buffer_secs) {
        return bad("buffer", "5-300 seconds");
    }
    if !AUDIO_KBPS.contains(&c.audio.kbps) {
        return bad("audio kbps", "96, 128, 160 or 192");
    }
    if ![c.audio.game_gain, c.audio.mic_gain]
        .iter()
        .all(|g| GAIN_RANGE.contains(g))
    {
        return bad("gain", "0.0-4.0");
    }
    for (i, src) in c.audio.extra_sources.iter().enumerate() {
        let n = i + 1;
        if !GAIN_RANGE.contains(&src.gain) {
            return bad("gain", "0.0-4.0");
        }
        if src.name.trim().is_empty() {
            return Some(format!("第 {n} 個額外音訊來源的名稱不可空白"));
        }
        if src.enabled && src.exe.iter().all(|e| e.trim().is_empty()) {
            return Some(format!(
                "已啟用的額外音訊來源「{}」至少需要一個 exe 名稱",
                src.name.trim()
            ));
        }
    }
    if !OFFSET_RANGE.contains(&c.audio.offset_ms) {
        return bad("audio offset", "-300 to 300 ms");
    }
    if !GPU_PRIO_RANGE.contains(&c.gpu_prio) {
        return bad("gpu priority", "-7 to 7");
    }
    if !HOTKEY_RANGE.contains(&s.save_key)
        || s.quit_key > *HOTKEY_RANGE.end()
        || (s.quit_key != 0 && s.quit_key == s.save_key)
    {
        return bad("hotkeys", "F1-F12 and different from each other");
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
            (9, 0, 192, 0)
        );
        assert_eq!(s.clips_dir, base.join("clips"));
        assert!(s.cfg.audio.mic_device.is_empty());
        assert!(s.cfg.audio.extra_sources.is_empty());
    }

    #[test]
    fn extra_audio_sources_and_legacy_discord_parse() {
        let (s, w) = parse(
            "[audio]\ndiscord = true\ndiscord_gain = 1.5\n",
            Path::new("x"),
        );
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(s.cfg.audio.extra_sources.len(), 1);
        assert_eq!(s.cfg.audio.extra_sources[0].name, "Discord");
        assert!(s.cfg.audio.extra_sources[0].enabled);
        assert_eq!(s.cfg.audio.extra_sources[0].gain, 1.5);

        let (s2, w2) = parse(
            "[audio]\nmic_device = \"{dev-1}\"\n[[audio.source]]\nname = \"Spotify\"\nexe = [\"Spotify.exe\"]\nenabled = true\ngain = 0.8\n",
            Path::new("x"),
        );
        assert!(w2.is_empty(), "{w2:?}");
        assert_eq!(s2.cfg.audio.mic_device, "{dev-1}");
        assert_eq!(s2.cfg.audio.extra_sources.len(), 1);
        assert_eq!(s2.cfg.audio.extra_sources[0].name, "Spotify");
        assert_eq!(s2.cfg.audio.extra_sources[0].exe, vec!["Spotify.exe"]);
        assert_eq!(s2.cfg.audio.extra_sources[0].gain, 0.8);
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
        let (s, w) = parse("[hotkeys]\nsave = \"F8\"\nquit = \"F8\"\n[behaviour]\nclips_dir = \"D:\\\\Clips\"\ngpu_priority = 2\n", Path::new("C:\\app"));
        assert_eq!((s.save_key, s.quit_key, s.cfg.gpu_prio), (8, 0, 2));
        assert_eq!(w.len(), 1);
        let (neg, nw) = parse("[behaviour]\ngpu_priority = -7\n", Path::new("C:\\app"));
        assert_eq!(neg.cfg.gpu_prio, -7);
        assert!(nw.is_empty(), "{nw:?}");
        let (bad_prio, bw) = parse("[behaviour]\ngpu_priority = -8\n", Path::new("C:\\app"));
        assert_eq!(bad_prio.cfg.gpu_prio, 0);
        assert_eq!(bw.len(), 1);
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
        s.cfg.audio.mic_device = "{0.0.1.00000000}.{mic-test}".into();
        s.cfg.audio.extra_sources.push(ExtraAudioSource {
            name: "Spotify".into(),
            exe: vec!["Spotify.exe".into()],
            enabled: true,
            gain: 0.7,
        });
        s.cfg.audio.offset_ms = -40;
        s.save_key = 8;
        s.quit_key = 12;
        s.clips_dir = base.join("other");
        s.cfg.gpu_prio = -7;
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
