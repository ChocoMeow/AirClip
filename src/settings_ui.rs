//! Traditional Chinese settings window, built with CPUI.
//! CPUI's Windows event loop must run on the process main thread, so the tray lives on a worker
//! and this host stays on main. Closing hides the window so the host can show it again.

use crate::config::{self, Settings};
use crate::detect::{self, OpenWindow, RgbaImage};
use crate::games::{self, Game};
use crate::match_detect::{MatchMode, MatchRule, Roi};
use crate::tray;
use crate::util::log;
use cpui::{
    App, AppControl, Appearance, Bitmap, CursorIcon, FileDialog, FontSpec, IconName, Locale,
    Options, Ui, Waker, Window,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering::Relaxed};
use std::sync::mpsc::Receiver;
use std::sync::{Mutex, MutexGuard};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

const UNSAVED: &str = "unsaved";
const CLIPS_FOLDER: &str = "clips";
const WINDOW_PICKER: &str = "window_picker";

fn settings_window() -> Window {
    Window::named("settings")
}

static SHOW: AtomicBool = AtomicBool::new(false);
static QUIT: AtomicBool = AtomicBool::new(false);
static HOST_FAILED: AtomicBool = AtomicBool::new(false);
static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);
static WAKER: Mutex<Option<Waker>> = Mutex::new(None);
static PENDING: Mutex<Option<Draft>> = Mutex::new(None);

const PAGES: [(Page, &str, IconName); 5] = [
    (Page::Video, "影像", IconName::Video),
    (Page::Audio, "音訊", IconName::Headphones),
    (Page::Hotkeys, "熱鍵", IconName::Keyboard),
    (Page::Behaviour, "行為", IconName::Settings),
    (Page::Games, "遊戲", IconName::List),
];

/// Snapshot shown in the settings window. Values come from the TOML files, not CLI overrides.
#[derive(Clone)]
pub struct Draft {
    pub settings: Settings,
    pub games: Vec<Game>,
    pub games_locked: bool,
    pub cli_overrides: bool,
    pub base: PathBuf,
    pub config_path: PathBuf,
    pub games_path: PathBuf,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Video,
    Audio,
    Hotkeys,
    Behaviour,
    Games,
}

/// Text buffers for editing the selected game's exe list and screen-detection rules.
#[derive(Clone, Default, PartialEq, Eq)]
struct GameForm {
    exe: String,
    health_roi: String,
    hud_roi: String,
    start_words: String,
    start_rois: String,
    lobby_words: String,
    lobby_rois: String,
    ignore_words: String,
    ignore_rois: String,
    spectate_words: String,
    spectate_rois: String,
    end_words: String,
    end_rois: String,
}

impl GameForm {
    fn from_game(game: Option<&Game>) -> Self {
        let Some(g) = game else {
            return Self::default();
        };
        let m = &g.match_record;
        Self {
            exe: g.exe.join(", "),
            health_roi: m.health_roi.map(fmt_roi).unwrap_or_default(),
            hud_roi: m.hud_roi.map(fmt_roi).unwrap_or_default(),
            start_words: m.start_words.join(", "),
            start_rois: fmt_rois(&m.start_rois),
            lobby_words: m.lobby_words.join(", "),
            lobby_rois: fmt_rois(&m.lobby_rois),
            ignore_words: m.ignore_words.join(", "),
            ignore_rois: fmt_rois(&m.ignore_rois),
            spectate_words: m.spectate_words.join(", "),
            spectate_rois: fmt_rois(&m.spectate_rois),
            end_words: m.end_words.join(", "),
            end_rois: fmt_rois(&m.end_rois),
        }
    }

    fn apply_to(&self, game: &mut Game) -> Result<(), String> {
        let m = &mut game.match_record;
        let health_roi = parse_opt_roi(&self.health_roi, "血條區域")?;
        let hud_roi = parse_opt_roi(&self.hud_roi, "輔助 HUD 區域")?;
        let start_rois = parse_rois(&self.start_rois, "開局辨識區域")?;
        let lobby_rois = parse_rois(&self.lobby_rois, "大廳辨識區域")?;
        let ignore_rois = parse_rois(&self.ignore_rois, "排除辨識區域")?;
        let spectate_rois = parse_rois(&self.spectate_rois, "觀戰辨識區域")?;
        let end_rois = parse_rois(&self.end_rois, "結算辨識區域")?;

        game.exe = split_words(&self.exe);
        m.health_roi = health_roi;
        m.hud_roi = hud_roi;
        m.start_rois = start_rois;
        m.start_words = split_words(&self.start_words);
        m.lobby_rois = lobby_rois;
        m.lobby_words = split_words(&self.lobby_words);
        m.ignore_rois = ignore_rois;
        m.ignore_words = split_words(&self.ignore_words);
        m.spectate_rois = spectate_rois;
        m.spectate_words = split_words(&self.spectate_words);
        m.end_rois = end_rois;
        m.end_words = split_words(&self.end_words);
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PickTarget {
    AddNew,
    UpdateSelected,
}

struct WindowEntry {
    window: OpenWindow,
    thumbnail: Option<Bitmap>,
    icon: Option<Bitmap>,
}

struct WindowPicker {
    open: bool,
    target: PickTarget,
    loading: bool,
    generation: u64,
    filter: String,
    entries: Vec<WindowEntry>,
    rx: Option<Receiver<(u64, Vec<OpenWindow>)>>,
}

impl Default for WindowPicker {
    fn default() -> Self {
        Self {
            open: false,
            target: PickTarget::AddNew,
            loading: false,
            generation: 0,
            filter: String::new(),
            entries: Vec::new(),
            rx: None,
        }
    }
}

impl WindowPicker {
    fn open(&mut self, target: PickTarget) {
        self.open = true;
        self.target = target;
        self.filter.clear();
        self.refresh();
    }

    fn refresh(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        let gen = self.generation;
        self.loading = true;
        let (tx, rx) = std::sync::mpsc::channel();
        self.rx = Some(rx);
        let spawned = std::thread::Builder::new()
            .name("window-scan".into())
            .spawn(move || {
                let list = detect::list_open_windows();
                let _ = tx.send((gen, list));
                wake();
            });
        if spawned.is_err() {
            self.loading = false;
            self.rx = None;
        }
    }

    fn poll(&mut self) {
        let Some(rx) = &self.rx else {
            return;
        };
        if let Ok((gen, windows)) = rx.try_recv() {
            if gen == self.generation {
                self.entries = windows
                    .into_iter()
                    .map(|window| {
                        let thumbnail = rgba_to_bitmap(window.thumbnail.as_ref());
                        let icon = rgba_to_bitmap(window.icon.as_ref());
                        WindowEntry {
                            window,
                            thumbnail,
                            icon,
                        }
                    })
                    .collect();
                self.loading = false;
                self.rx = None;
            }
        }
    }
}

struct Editor {
    draft: Draft,
    baseline_settings: Settings,
    baseline_games: Vec<Game>,
    clips_edit: String,
    page: Page,
    selected: usize,
    form: GameForm,
    picker: WindowPicker,
    status: String,
    error: String,
    font_ok: bool,
    confirm_close: bool,
    hide_after_frame: bool,
}

struct Host {
    editor: Option<Editor>,
    font_ok: bool,
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn split_words(text: &str) -> Vec<String> {
    text.split([',', '，', ';', '；', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn fmt_roi(r: Roi) -> String {
    format!("{}, {}, {}, {}", r.x0, r.y0, r.x1, r.y1)
}

fn fmt_rois(rois: &[Roi]) -> String {
    rois.iter()
        .copied()
        .map(fmt_roi)
        .collect::<Vec<_>>()
        .join("; ")
}

fn parse_opt_roi(text: &str, label: &str) -> Result<Option<Roi>, String> {
    let trimmed = text.trim().trim_matches(['[', ']']);
    if trimmed.is_empty() {
        return Ok(None);
    }
    let nums: Option<Vec<f32>> = trimmed
        .split([',', '，', ' ', '\t'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.parse::<f32>().ok())
        .collect();
    if let Some(v) = nums {
        if let Ok(arr) = <[f32; 4]>::try_from(v) {
            if let Ok(roi) = Roi::try_from(arr) {
                return Ok(Some(roi));
            }
        }
    }
    Err(format!(
        "「{label}」格式錯誤：請輸入 4 個 0~1 的比例值（x0, y0, x1, y1，且左上小於右下），例如 0.05, 0.90, 0.18, 0.95"
    ))
}

fn parse_rois(text: &str, label: &str) -> Result<Vec<Roi>, String> {
    let mut out = Vec::new();
    for part in text.split([';', '；', '\n']) {
        if let Some(roi) = parse_opt_roi(part, label)? {
            out.push(roi);
        }
    }
    Ok(out)
}

fn game_label(game: &Game) -> String {
    let name = if game.name.is_empty() {
        &game.id
    } else {
        &game.name
    };
    if !game.enabled {
        format!("{name}（停用）")
    } else if game.match_record.enabled {
        format!("{name}（整場）")
    } else {
        name.to_string()
    }
}

fn rgba_to_bitmap(img: Option<&RgbaImage>) -> Option<Bitmap> {
    img.and_then(|i| Bitmap::from_rgba(i.width, i.height, i.rgba.clone()))
}

fn strip_exe_suffix(exe: &str) -> &str {
    let trimmed = exe.trim();
    if trimmed.len() > 4 && trimmed[trimmed.len() - 4..].eq_ignore_ascii_case(".exe") {
        &trimmed[..trimmed.len() - 4]
    } else {
        trimmed
    }
}

fn suggest_game_id(exe: &str, games: &[Game], ignore_index: Option<usize>) -> String {
    let stem = strip_exe_suffix(exe);
    let mut slug = String::new();
    let mut prev_sep = false;
    for ch in stem.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            slug.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if !slug.is_empty() && !prev_sep {
            slug.push('_');
            prev_sep = true;
        }
    }
    let base = slug.trim_matches('_');
    let base = if base.is_empty() { "game" } else { base };
    let taken = |candidate: &str| {
        games
            .iter()
            .enumerate()
            .any(|(i, g)| Some(i) != ignore_index && g.id.trim().eq_ignore_ascii_case(candidate))
    };
    if !taken(base) {
        return base.to_string();
    }
    let mut n = 2;
    loop {
        let candidate = format!("{base}{n}");
        if !taken(&candidate) {
            return candidate;
        }
        n += 1;
    }
}

fn suggest_game_name(title: &str, exe: &str) -> String {
    let cleaned = title.trim();
    if !cleaned.is_empty() {
        let mut out = String::new();
        for ch in cleaned.chars().take(80) {
            out.push(ch);
        }
        return out.trim().to_string();
    }
    let stem = strip_exe_suffix(exe);
    if stem.is_empty() {
        "新遊戲".into()
    } else {
        stem.to_string()
    }
}

fn is_placeholder_id(id: &str) -> bool {
    let id = id.trim();
    id == "game"
        || id
            .strip_prefix("game")
            .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
}

fn unique_game_id(games: &[Game]) -> String {
    let mut n = 1;
    loop {
        let id = if n == 1 {
            "game".into()
        } else {
            format!("game{n}")
        };
        if !games.iter().any(|g| g.id.eq_ignore_ascii_case(&id)) {
            return id;
        }
        n += 1;
    }
}

fn moved_index(selected: usize, from: usize, to: usize) -> usize {
    if selected == from {
        to
    } else if from < to && selected > from && selected <= to {
        selected - 1
    } else if to < from && selected >= to && selected < from {
        selected + 1
    } else {
        selected
    }
}

fn windows_fonts() -> PathBuf {
    PathBuf::from(std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into())).join("Fonts")
}

fn cjk_font_ok() -> bool {
    let fonts = windows_fonts();
    [
        "msjh.ttc",
        "msjh.ttf",
        "mingliu.ttc",
        "msyh.ttc",
        "msyh.ttf",
    ]
    .into_iter()
    .any(|name| fonts.join(name).is_file())
}

fn app_icon() -> Option<Bitmap> {
    Bitmap::from_png(include_bytes!("../assets/icon-window.png")).ok()
}

fn shared_options() -> Options {
    let fonts = windows_fonts();
    let mut options = Options::new("AirClip")
        .appearance(Appearance::Dark)
        .locale(Locale::zh_tw())
        .font(FontSpec::Name("Microsoft JhengHei".into()))
        .font(FontSpec::Name("PMingLiU".into()))
        .font(FontSpec::Name("Microsoft YaHei".into()));
    if let Some(icon) = app_icon() {
        options = options.icon(icon);
    }
    for name in ["msjh.ttc", "mingliu.ttc", "msyh.ttc"] {
        let path = fonts.join(name);
        if path.is_file() {
            options = options.font(FontSpec::Path(path));
        }
    }
    options
}

fn window_options() -> Options {
    let mut options = Options::new("AirClip 設定")
        .size(960, 720)
        .min_size(780, 580)
        .centered();
    if let Some(icon) = app_icon() {
        options = options.icon(icon);
    }
    options
}

fn wake() {
    if let Some(waker) = locked(&WAKER).clone() {
        waker.wake();
    }
}

impl Editor {
    fn new(draft: Draft, font_ok: bool) -> Self {
        let clips_edit = config::clips_dir_setting(&draft.settings.clips_dir, &draft.base);
        let form = GameForm::from_game(draft.games.first());
        Self {
            baseline_settings: draft.settings.clone(),
            baseline_games: draft.games.clone(),
            clips_edit,
            page: Page::Video,
            selected: 0,
            form,
            picker: WindowPicker::default(),
            status: String::new(),
            error: String::new(),
            font_ok,
            confirm_close: false,
            hide_after_frame: false,
            draft,
        }
    }

    fn dirty(&self) -> bool {
        if self.current_settings() != self.baseline_settings {
            return true;
        }
        match self.current_games() {
            Ok(games) => games != self.baseline_games,
            Err(_) => true,
        }
    }

    fn current_settings(&self) -> Settings {
        let mut s = self.draft.settings.clone();
        s.clips_dir = config::resolve_clips_dir(&self.clips_edit, &self.draft.base);
        s
    }

    fn current_games(&self) -> Result<Vec<Game>, String> {
        let mut games = self.draft.games.clone();
        if let Some(g) = games.get_mut(self.selected) {
            self.form.apply_to(g)?;
        }
        Ok(games)
    }

    fn commit_form(&mut self) -> bool {
        let Some(g) = self.draft.games.get_mut(self.selected) else {
            return true;
        };
        match self.form.apply_to(g) {
            Ok(()) => true,
            Err(e) => {
                self.error = e;
                false
            }
        }
    }

    fn show_selected(&mut self) {
        self.selected = self.selected.min(self.draft.games.len().saturating_sub(1));
        self.form = GameForm::from_game(self.draft.games.get(self.selected));
    }

    fn select_game(&mut self, i: usize) {
        if !self.commit_form() {
            return;
        }
        self.error.clear();
        self.selected = i;
        self.show_selected();
    }

    fn try_close(&mut self) {
        if self.dirty() {
            self.confirm_close = true;
        } else {
            self.hide_after_frame = true;
        }
    }

    fn restore_defaults(&mut self) {
        self.draft.settings = Settings::defaults(&self.draft.base);
        self.clips_edit =
            config::clips_dir_setting(&self.draft.settings.clips_dir, &self.draft.base);
        if !self.draft.games_locked {
            self.draft.games = games::parse(games::DEFAULT).unwrap_or_default();
            self.selected = 0;
            self.show_selected();
        }
        self.status = "已還原預設值，按「儲存」後才會寫入檔案。".into();
        self.error.clear();
    }

    fn save(&mut self) -> bool {
        if !self.commit_form() {
            return false;
        }
        let settings = self.current_settings();
        if let Some(problem) = config::check(&settings) {
            self.error = format!("設定無效：{problem}");
            return false;
        }
        if !self.draft.games_locked {
            if let Some(problem) = games::check(&self.draft.games) {
                self.error = problem;
                return false;
            }
        }
        if let Err(e) = config::save(&self.draft.config_path, &settings, &self.draft.base) {
            self.error = e;
            return false;
        }
        if !self.draft.games_locked {
            if let Err(e) = games::save(&self.draft.games_path, &self.draft.games) {
                self.error = e;
                return false;
            }
        }
        self.draft.settings = settings.clone();
        self.baseline_settings = settings;
        self.baseline_games = self.draft.games.clone();
        self.error.clear();
        self.status = "已儲存並套用（若正在寫入整場對局，影像與音訊會在下次錄影生效）。".into();
        notify_saved();
        true
    }

    fn page_video(&mut self, ui: &mut Ui<'_>) {
        page_title(ui, "影像", "輸出高度會依遊戲畫面比例計算寬度，且不會放大。");
        let c = &mut self.draft.settings.cfg;
        ui.card().children(|ui| {
            ui.field("輸出高度")
                .description("540 較省資源，1080 較清晰。")
                .children(|ui| {
                    ui.number_input(&mut c.height, 240..=2160).step(10);
                });
            ui.field("FPS")
                .description("建議 30 或 60。")
                .children(|ui| {
                    ui.number_input(&mut c.fps, 10..=120);
                });
            ui.field("位元率 (kbps)")
                .description("720p60 約 6000–10000；540p30 約 3000–4000。")
                .children(|ui| {
                    ui.number_input(&mut c.bitrate_kbps, 500..=100_000)
                        .step(100);
                });
            ui.field("緩衝秒數")
                .description("保留在記憶體中的秒數。")
                .children(|ui| {
                    ui.number_input(&mut c.buffer_secs, 5..=300);
                });
        });
    }

    fn page_audio(&mut self, ui: &mut Ui<'_>) {
        page_title(
            ui,
            "音訊",
            "預設只錄遊戲聲與麥克風。開啟 Discord 後會另外收 Discord 的聲音。",
        );
        ui.card().children(|ui| {
            ui.switch(&mut self.draft.settings.cfg.audio.game, "錄製遊戲聲");
            ui.switch(&mut self.draft.settings.cfg.audio.mic, "錄製預設麥克風");
            ui.switch(
                &mut self.draft.settings.cfg.audio.discord,
                "錄製 Discord 聲音",
            );
        });
        let a = &mut self.draft.settings.cfg.audio;
        ui.card().children(|ui| {
            ui.field("遊戲聲音量")
                .description("0.0 到 4.0。")
                .children(|ui| {
                    ui.slider(&mut a.game_gain, 0.0..=4.0).step(0.1);
                });
            ui.field("麥克風音量")
                .description("0.0 到 4.0。")
                .children(|ui| {
                    ui.slider(&mut a.mic_gain, 0.0..=4.0).step(0.1);
                });
            ui.field("Discord 音量")
                .description("0.0 到 4.0。Discord 需先開啟；之後才開也會自動接上。")
                .children(|ui| {
                    ui.slider(&mut a.discord_gain, 0.0..=4.0).step(0.1);
                });
            ui.field("AAC 位元率").children(|ui| {
                ui.segmented(&mut a.kbps).children(|group| {
                    group.item(96, "96");
                    group.item(128, "128");
                    group.item(160, "160");
                    group.item(192, "192");
                });
            });
            ui.field("影音偏移 (ms)")
                .description("正值會延後聲音，用來修正固定的影音偏差。")
                .children(|ui| {
                    ui.number_input(&mut a.offset_ms, -300..=300);
                });
        });
    }

    fn page_hotkeys(&mut self, ui: &mut Ui<'_>) {
        page_title(ui, "熱鍵", "僅支援 F1 到 F12。存檔鍵不可空白。");
        let save_keys: Vec<(u32, String)> = (1..=12).map(|n| (n, config::key_name(n))).collect();
        let mut quit_keys = vec![(0, "（無）".into())];
        quit_keys.extend(save_keys.iter().cloned());
        ui.card().children(|ui| {
            ui.field("儲存片段").children(|ui| {
                ui.select(&mut self.draft.settings.save_key, &save_keys);
            });
            ui.field("離開程式")
                .description("空白表示不設定離開熱鍵。")
                .children(|ui| {
                    ui.select(&mut self.draft.settings.quit_key, &quit_keys);
                });
            if self.draft.settings.quit_key != 0
                && self.draft.settings.quit_key == self.draft.settings.save_key
            {
                ui.alert("存檔與離開不可使用同一個鍵。").danger();
            }
        });
    }

    fn page_behaviour(&mut self, ui: &mut Ui<'_>) {
        page_title(ui, "行為", "資料夾、提示與優先權。");
        ui.card().children(|ui| {
            ui.field("Clips 資料夾")
                .description("相對路徑以程式所在資料夾為準。")
                .children(|ui| {
                    ui.row().gap(8).w_fill().children(|ui| {
                        ui.text_input(&mut self.clips_edit);
                        if ui.button("瀏覽…").outline().clicked() {
                            let start =
                                config::resolve_clips_dir(&self.clips_edit, &self.draft.base);
                            let mut dialog = FileDialog::open_folder().title("選擇 Clips 資料夾");
                            if start.is_dir() {
                                dialog = dialog.directory(start);
                            }
                            ui.show_file_dialog(CLIPS_FOLDER, dialog);
                        }
                    });
                });
            if let Some([path]) = ui.file_dialog_result(CLIPS_FOLDER) {
                self.clips_edit = path.to_string_lossy().into_owned();
            }
            ui.switch(&mut self.draft.settings.beep, "存檔時播放短嗶聲");
            ui.switch(&mut self.draft.settings.notify, "存檔時顯示系統匣通知");
            ui.switch(
                &mut self.draft.settings.below_normal,
                "降低程式優先權，讓遊戲優先使用 CPU",
            );
        });
        ui.card().children(|ui| {
            ui.field("GPU 優先權")
                .description("-7 到 7，預設 0（Windows 預設）。負值代表讓遊戲優先使用 GPU。")
                .children(|ui| {
                    ui.number_input(&mut self.draft.settings.cfg.gpu_prio, -7..=7);
                });
        });
    }

    fn apply_picked_window(&mut self, window: &OpenWindow, target: PickTarget) {
        self.error.clear();
        match target {
            PickTarget::AddNew => {
                if let Some(existing) = self.draft.games.iter().position(|g| {
                    g.exe
                        .iter()
                        .any(|e| e.trim().eq_ignore_ascii_case(&window.exe))
                }) {
                    self.selected = existing;
                    self.show_selected();
                    self.status = format!(
                        "「{}」（{}）已在清單中，已切換至該項目。",
                        self.draft.games[existing].name, window.exe
                    );
                    return;
                }
                let id = suggest_game_id(&window.exe, &self.draft.games, None);
                let name = suggest_game_name(&window.title, &window.exe);
                self.draft.games.push(Game {
                    id,
                    name: name.clone(),
                    exe: vec![window.exe.clone()],
                    enabled: true,
                    match_record: MatchRule::starter(),
                });
                self.selected = self.draft.games.len() - 1;
                self.show_selected();
                self.status = format!(
                    "已從視窗加入「{name}」（{}），按「儲存」後套用。",
                    window.exe
                );
            }
            PickTarget::UpdateSelected => {
                let Some(current) = self.draft.games.get(self.selected) else {
                    return;
                };
                let replace_id = is_placeholder_id(&current.id);
                let suggested_id =
                    suggest_game_id(&window.exe, &self.draft.games, Some(self.selected));
                let suggested_name = suggest_game_name(&window.title, &window.exe);
                let game = &mut self.draft.games[self.selected];
                if replace_id {
                    game.id = suggested_id;
                }
                game.name = suggested_name.clone();
                game.exe = vec![window.exe.clone()];
                self.show_selected();
                self.status = format!(
                    "已套用視窗「{suggested_name}」（{}），按「儲存」後套用。",
                    window.exe
                );
            }
        }
    }

    fn draw_window_picker(&mut self, ui: &mut Ui<'_>) {
        if self.picker.open && !ui.is_dialog_open(WINDOW_PICKER) {
            ui.open_dialog(WINDOW_PICKER);
        }
        let desc = match self.picker.target {
            PickTarget::AddNew => {
                "像 Discord 畫面分享一樣，點選下方開啟中的應用程式即可自動填入名稱與執行檔並加入清單。"
            }
            PickTarget::UpdateSelected => {
                "點選下方開啟中的應用程式，將其視窗名稱與執行檔套用至目前選取的遊戲。"
            }
        };
        let mut picked: Option<OpenWindow> = None;
        let mut refresh_clicked = false;
        let mut close_clicked = false;

        ui.sheet(WINDOW_PICKER)
            .title("選擇開啟中的視窗")
            .description(desc)
            .size(720)
            .children(|ui| {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.text_input(&mut self.picker.filter)
                        .icon(IconName::Search)
                        .placeholder("搜尋視窗標題或 .exe 名稱…")
                        .w_fill();
                    if ui
                        .button("重新整理")
                        .outline()
                        .icon(IconName::Refresh)
                        .disabled(self.picker.loading)
                        .clicked()
                    {
                        refresh_clicked = true;
                    }
                });

                let query = self.picker.filter.trim().to_lowercase();
                let mut shown_count = 0usize;

                ui.scroll().w_fill().fill().children(|ui| {
                    if self.picker.loading && self.picker.entries.is_empty() {
                        ui.grid_cols(3).gap(12).children(|ui| {
                            for _ in 0..6 {
                                ui.card().p(8).gap(8).children(|ui| {
                                    ui.skeleton().w_fill().h(112).rounded_md();
                                    ui.skeleton().w(140);
                                    ui.skeleton().w(100);
                                });
                            }
                        });
                        return;
                    }

                    let indices: Vec<usize> = self
                        .picker
                        .entries
                        .iter()
                        .enumerate()
                        .filter(|(_, entry)| {
                            query.is_empty()
                                || entry.window.title.to_lowercase().contains(&query)
                                || entry.window.exe.to_lowercase().contains(&query)
                        })
                        .map(|(i, _)| i)
                        .collect();
                    shown_count = indices.len();

                    if indices.is_empty() {
                        ui.card()
                            .w_fill()
                            .p(24)
                            .gap(8)
                            .items_center()
                            .children(|ui| {
                                let muted = ui.theme().muted_foreground;
                                ui.icon(IconName::Monitor).size(32).text_color(muted);
                                ui.text(if query.is_empty() {
                                    "找不到開啟中的應用程式視窗"
                                } else {
                                    "沒有符合搜尋條件的視窗"
                                })
                                .font_medium();
                                ui.text("請先開啟想錄製的遊戲或程式，再按「重新整理」。")
                                    .muted()
                                    .text_sm();
                            });
                        return;
                    }

                    ui.grid_cols(3).gap(12).children(|ui| {
                        for idx in indices {
                            let entry = &self.picker.entries[idx];
                            let already_added = self.draft.games.iter().any(|g| {
                                g.exe
                                    .iter()
                                    .any(|e| e.trim().eq_ignore_ascii_case(&entry.window.exe))
                            });
                            let t = ui.theme();
                            let border = if already_added {
                                t.accent.alpha(0.55)
                            } else {
                                t.border
                            };
                            let card = ui
                                .column()
                                .w_fill()
                                .p(8)
                                .gap(8)
                                .bg(t.surface)
                                .border(1, border)
                                .rounded_lg()
                                .hover(|s| s.border(1, t.accent).bg(t.muted.alpha(0.35)))
                                .active(|s| s.bg(t.muted));
                            let (_, resp) = card.children_with_response(|ui| {
                                ui.stack()
                                    .w_fill()
                                    .h(112)
                                    .rounded_md()
                                    .bg(t.muted)
                                    .overflow_hidden()
                                    .children(|ui| {
                                        ui.column().fill().center().children(|ui| {
                                            if let Some(thumb) = &entry.thumbnail {
                                                let (bw, bh) = thumb.size();
                                                let (dw, dh) = detect::fit_size(bw, bh, 196, 112);
                                                ui.image(thumb).size(dw as f32, dh as f32);
                                            } else if let Some(icon) = &entry.icon {
                                                ui.image(icon).size(40, 40);
                                            } else {
                                                ui.icon(IconName::Monitor)
                                                    .size(32)
                                                    .text_color(t.muted_foreground);
                                            }
                                        });
                                        if already_added {
                                            ui.row().p(6).self_start().justify_self_end().children(
                                                |ui| {
                                                    ui.badge("已加入").primary();
                                                },
                                            );
                                        } else if entry.window.minimized {
                                            ui.row().p(6).self_start().justify_self_end().children(
                                                |ui| {
                                                    ui.badge("最小化");
                                                },
                                            );
                                        }
                                    });
                                ui.row().w_fill().gap(8).items_center().children(|ui| {
                                    if let Some(icon) = &entry.icon {
                                        ui.image(icon).size(20, 20);
                                    } else {
                                        ui.icon(IconName::Monitor)
                                            .size(18)
                                            .text_color(t.muted_foreground);
                                    }
                                    ui.column()
                                        .w_fill()
                                        .gap(2)
                                        .overflow_hidden()
                                        .children(|ui| {
                                            ui.text(&entry.window.title).font_medium().truncate();
                                            let meta = if entry.window.minimized {
                                                format!("{} · 最小化", entry.window.exe)
                                            } else if entry.window.width > 0
                                                && entry.window.height > 0
                                            {
                                                format!(
                                                    "{} · {}×{}",
                                                    entry.window.exe,
                                                    entry.window.width,
                                                    entry.window.height
                                                )
                                            } else {
                                                entry.window.exe.clone()
                                            };
                                            ui.text(meta).text_sm().muted().truncate();
                                        });
                                });
                            });
                            if resp.hovered() {
                                ui.set_cursor(CursorIcon::Pointer);
                            }
                            if resp.clicked() {
                                picked = Some(entry.window.clone());
                            }
                        }
                    });
                });

                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    let hint = if self.picker.loading {
                        "正在掃描開啟中的視窗…".to_string()
                    } else {
                        format!("共 {shown_count} 個視窗")
                    };
                    ui.text(hint).muted().text_sm();
                    ui.spacer();
                    if ui.button("關閉").outline().clicked() {
                        close_clicked = true;
                    }
                });
            });

        if refresh_clicked {
            self.picker.refresh();
        }
        if let Some(window) = picked {
            let target = self.picker.target;
            self.apply_picked_window(&window, target);
            self.picker.open = false;
            ui.close_dialog(WINDOW_PICKER);
        } else if ui.dialog_dismissed(WINDOW_PICKER) || close_clicked {
            self.picker.open = false;
            ui.close_dialog(WINDOW_PICKER);
        }
    }

    fn page_games(&mut self, ui: &mut Ui<'_>) {
        page_title(
            ui,
            "遊戲與整場錄影",
            "點「選擇視窗新增」即可直接挑選開啟中的遊戲視窗（免手打 id / 名稱 / exe）；偵測時依清單順序取第一個執行中的項目。",
        );
        if self.draft.games_locked {
            ui.alert("目前以 --exe 測試模式執行，遊戲清單由命令列決定，此頁僅供檢視。")
                .warning();
        }
        let locked = self.draft.games_locked;
        ui.row().gap(16).w_fill().items_start().children(|ui| {
            ui.card().w(210).children(|ui| {
                ui.column().w_fill().gap(8).disabled(locked).children(|ui| {
                    if ui
                        .button("選擇視窗新增")
                        .primary()
                        .icon(IconName::Monitor)
                        .w_fill()
                        .clicked()
                        && self.commit_form()
                    {
                        self.error.clear();
                        self.picker.open(PickTarget::AddNew);
                    }
                    ui.row().w_fill().gap(8).children(|ui| {
                        if ui.button("手動新增").outline().clicked() && self.commit_form() {
                            let id = unique_game_id(&self.draft.games);
                            self.draft.games.push(Game {
                                id,
                                name: "新遊戲".into(),
                                exe: vec!["game.exe".into()],
                                enabled: true,
                                match_record: MatchRule::starter(),
                            });
                            self.error.clear();
                            self.selected = self.draft.games.len() - 1;
                            self.show_selected();
                        }
                        if ui.button("刪除").outline().clicked() && !self.draft.games.is_empty() {
                            self.draft.games.remove(self.selected);
                            self.error.clear();
                            self.show_selected();
                        }
                    });
                });
                ui.sidebar_label("清單");
                if locked {
                    let mut pick = self.selected;
                    for (i, game) in self.draft.games.iter().enumerate() {
                        ui.sidebar_item(&mut pick, i, game_label(game));
                    }
                    if pick != self.selected {
                        self.select_game(pick);
                    }
                } else {
                    let selected_id = self
                        .draft
                        .games
                        .get(self.selected)
                        .map(|g| g.id.clone())
                        .unwrap_or_default();
                    let mut clicked = None;
                    let moved = ui
                        .reorderable(&mut self.draft.games, |game| game.id.clone())
                        .w_fill()
                        .gap(4)
                        .show(|ui, game, item| {
                            let on = game.id == selected_id;
                            let row = ui.row().w_fill().px(8).py(6).gap(8).rounded_md();
                            let row = if on { row.bg_muted() } else { row };
                            row.children(|ui| {
                                let muted = ui.theme().muted_foreground;
                                ui.icon(IconName::GripVertical).text_color(muted);
                                ui.text(game_label(game));
                            });
                            if item.clicked() {
                                clicked = Some(game.id.clone());
                            }
                        });
                    if let Some((from, to)) = moved {
                        self.selected = moved_index(self.selected, from, to);
                    }
                    if let Some(id) = clicked {
                        if let Some(i) = self.draft.games.iter().position(|g| g.id == id) {
                            if i != self.selected {
                                self.select_game(i);
                            }
                        }
                    }
                }
            });

            ui.column().w_fill().gap(12).disabled(locked).children(|ui| {
                if self.draft.games.get(self.selected).is_none() {
                    ui.card().children(|ui| {
                        ui.text("尚未加入任何遊戲。").muted();
                    });
                    return;
                }

                ui.card().children(|ui| {
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        let game = &mut self.draft.games[self.selected];
                        ui.switch(&mut game.enabled, "啟用這個遊戲");
                        ui.spacer();
                        if ui
                            .button("從開啟的視窗選擇…")
                            .outline()
                            .icon(IconName::Monitor)
                            .clicked()
                            && self.commit_form()
                        {
                            self.error.clear();
                            self.picker.open(PickTarget::UpdateSelected);
                        }
                    });
                    {
                        let game = &mut self.draft.games[self.selected];
                        ui.field("id").description("用於片段檔名。").children(|ui| {
                            ui.text_input(&mut game.id);
                        });
                        ui.field("名稱").children(|ui| {
                            ui.text_input(&mut game.name);
                        });
                    }
                    ui.field("exe 名稱")
                        .description("逗號分隔，不分大小寫。")
                        .children(|ui| {
                            ui.text_input(&mut self.form.exe);
                        });
                });

                ui.card().children(|ui| {
                    let mode = {
                        let m = &mut self.draft.games[self.selected].match_record;
                        ui.heading("整場對局錄影");
                        ui.switch(
                            &mut m.enabled,
                            "啟用整場對局錄影（大廳只保留緩衝，對局開始後將整場寫入 clips）",
                        );
                        ui.field("最長分鐘數")
                            .description(
                                "超過上限仍會自動存檔。預設 40 分鐘（8000 kbps 約每分鐘 60 MB）。",
                            )
                            .children(|ui| {
                                ui.number_input(&mut m.max_minutes, 5..=180);
                            });
                        ui.field("偵測方式").children(|ui| {
                            ui.segmented(&mut m.mode).children(|group| {
                                group.item(MatchMode::Screen, "畫面辨識 (HUD / 文字)");
                                group.item(MatchMode::Window, "視窗開啟即整場");
                            });
                        });
                        m.mode
                    };

                    if mode == MatchMode::Window {
                        ui.text(
                            "適合大廳與對局分屬不同執行檔的遊戲（例如英雄聯盟 League of Legends.exe）：對局視窗出現即開始寫檔，視窗關閉即存檔，無須設定區域或關鍵字。",
                        )
                        .muted()
                        .text_sm();
                    } else {
                        ui.text(
                            "區域格式為 x0, y0, x1, y1（0~1 畫面比例，1080p/1440p/4K 皆通用）；多組區域用分號「;」分隔，留空則掃描全畫面。",
                        )
                        .muted()
                        .text_sm();
                        ui.field("血條區域（選填）")
                            .description(
                                "偵測暗底上的白/紅橫向血條（例如 0.05, 0.90, 0.18, 0.95）。留空則改用下方開局關鍵字。",
                            )
                            .children(|ui| {
                                ui.text_input(&mut self.form.health_roi);
                            });
                        ui.field("輔助 HUD 區域（選填）")
                            .description(
                                "例如右下角武器/技能列（0.80, 0.88, 0.95, 0.95），與血條同時出現才算進入對局。",
                            )
                            .children(|ui| {
                                ui.text_input(&mut self.form.hud_roi);
                            });
                        ui.field("開局關鍵字（選填）")
                            .description(
                                "逗號分隔。未設血條/HUD 區域時必填（例如 BUY PHASE, ROUND 1, 購買階段）。",
                            )
                            .children(|ui| {
                                ui.text_input(&mut self.form.start_words);
                            });
                        ui.field("開局辨識區域（選填）")
                            .description("多組以分號分隔；留空則掃描全畫面。")
                            .children(|ui| {
                                ui.text_input(&mut self.form.start_rois);
                            });
                        ui.field("大廳關鍵字")
                            .description(
                                "出現時不開錄；對局中回到大廳則自動存檔（例如 play, 遊玩, 商店）。",
                            )
                            .children(|ui| {
                                ui.text_input(&mut self.form.lobby_words);
                            });
                        ui.field("大廳辨識區域（選填）")
                            .description("例如頂部選單列 0.20, 0.00, 0.80, 0.12；留空則掃描全畫面。")
                            .children(|ui| {
                                ui.text_input(&mut self.form.lobby_rois);
                            });
                        ui.field("排除模式關鍵字（選填）")
                            .description(
                                "例如訓練場、靶場（firing range, practice, 訓練場），誤開錄時會自動捨棄暫存檔。",
                            )
                            .children(|ui| {
                                ui.text_input(&mut self.form.ignore_words);
                            });
                        ui.field("排除辨識區域（選填）")
                            .description("多組以分號分隔；留空則掃描全畫面。")
                            .children(|ui| {
                                ui.text_input(&mut self.form.ignore_rois);
                            });
                        ui.field("觀戰關鍵字（選填）")
                            .description(
                                "陣亡進入觀戰時繼續錄到結算畫面（例如 spectating, 觀戰中）。",
                            )
                            .children(|ui| {
                                ui.text_input(&mut self.form.spectate_words);
                            });
                        ui.field("觀戰辨識區域（選填）")
                            .description("多組以分號分隔；留空則掃描全畫面。")
                            .children(|ui| {
                                ui.text_input(&mut self.form.spectate_rois);
                            });
                        ui.field("結算關鍵字")
                            .description(
                                "出現時結束對局並存檔（例如 victory, defeat, champion, 勝利, 敗北）。",
                            )
                            .children(|ui| {
                                ui.text_input(&mut self.form.end_words);
                            });
                        ui.field("結算辨識區域（選填）")
                            .description("多組以分號分隔；留空則掃描全畫面。")
                            .children(|ui| {
                                ui.text_input(&mut self.form.end_rois);
                            });
                    }
                });
            });
        });
    }

    fn draw(&mut self, ui: &mut Ui<'_>) {
        self.picker.poll();
        if std::mem::take(&mut self.hide_after_frame) {
            ui.hide_window();
        }
        self.draw_window_picker(ui);
        if self.confirm_close && !ui.is_dialog_open(UNSAVED) {
            ui.open_dialog(UNSAVED);
        }
        let mut hide = false;
        let mut keep_editing = false;
        ui.dialog(UNSAVED).title("尚未儲存").children(|ui| {
            ui.text("設定已修改，關閉前要先儲存嗎？");
            ui.row().gap(8).children(|ui| {
                if ui.button("儲存並關閉").primary().clicked() && self.save() {
                    hide = true;
                }
                if ui.button("捨棄變更").outline().clicked() {
                    hide = true;
                }
                if ui.button("繼續編輯").ghost().clicked() {
                    keep_editing = true;
                }
            });
        });
        if ui.dialog_dismissed(UNSAVED) || keep_editing {
            self.confirm_close = false;
            ui.close_dialog(UNSAVED);
        } else if hide {
            self.confirm_close = false;
            ui.close_dialog(UNSAVED);
            ui.hide_window();
        }

        ui.row().fill().children(|ui| {
            ui.column().w(200).h_fill().p(8).gap(2).children(|ui| {
                ui.sidebar_label("設定");
                let mut page = self.page;
                for (value, label, icon) in PAGES {
                    ui.sidebar_item(&mut page, value, label).icon(icon);
                }
                if page != self.page && self.commit_form() {
                    self.error.clear();
                    self.page = page;
                }
            });
            ui.column().fill().children(|ui| {
                ui.scroll().w_fill().fill().p(20).gap(12).children(|ui| {
                    if !self.font_ok {
                        ui.alert(
                            "找不到中文字型（微軟正黑體 / 細明體 / 微軟雅黑）。請安裝後再開啟設定。",
                        )
                        .danger();
                    }
                    if self.draft.cli_overrides {
                        ui.alert(
                            "目前有命令列參數覆寫設定。這裡修改的是設定檔；儲存後執行中的程式仍以命令列為準。",
                        )
                        .warning();
                    }
                    match self.page {
                        Page::Video => self.page_video(ui),
                        Page::Audio => self.page_audio(ui),
                        Page::Hotkeys => self.page_hotkeys(ui),
                        Page::Behaviour => self.page_behaviour(ui),
                        Page::Games => self.page_games(ui),
                    }
                });
                ui.column().w_fill().p(16).gap(8).children(|ui| {
                    ui.text(
                        "儲存後會立即套用（若正在寫入整場對局，影像、音訊與辨識變更會在該場結束或下次錄影時生效）。",
                    )
                    .muted()
                    .text_sm();
                    if !self.error.is_empty() {
                        ui.alert(&self.error).danger();
                    } else if !self.status.is_empty() {
                        ui.alert(&self.status).success();
                    }
                    ui.row().gap(8).w_fill().children(|ui| {
                        if ui.button("還原預設").clicked() {
                            self.restore_defaults();
                        }
                        ui.spacer();
                        if ui.button("取消").outline().clicked() {
                            self.try_close();
                        }
                        if ui.button("儲存").primary().clicked() {
                            self.save();
                        }
                    });
                });
            });
        });
    }
}

impl App for Host {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        if let Some(editor) = &mut self.editor {
            editor.draw(ui);
        }
    }

    fn close_requested(&mut self, window: Window) -> bool {
        if window != settings_window() {
            return true;
        }
        if let Some(editor) = &mut self.editor {
            editor.try_close();
        }
        false
    }

    fn update(&mut self, app: &mut AppControl<'_>) {
        *locked(&WAKER) = Some(app.waker());
        if QUIT.load(Relaxed) {
            app.quit();
            return;
        }
        if let Some(draft) = locked(&PENDING).take() {
            self.editor = Some(Editor::new(draft, self.font_ok));
        }
        if SHOW.swap(false, Relaxed) {
            let window = settings_window();
            if app.windows().contains(&window) {
                app.focus_window(window);
            } else {
                app.open_window(window, window_options());
            }
        }
    }
}

fn page_title(ui: &mut Ui<'_>, title: &str, desc: &str) {
    ui.heading(title);
    if !desc.is_empty() {
        ui.text(desc).muted();
    }
}

fn notify_saved() {
    let hwnd = TRAY_HWND.load(Relaxed);
    if hwnd == 0 {
        return;
    }
    // SAFETY: posting to the tray window from the settings thread is allowed.
    unsafe {
        let _ = PostMessageW(
            Some(HWND(hwnd as *mut _)),
            tray::WM_SETTINGS,
            WPARAM(0),
            LPARAM(0),
        );
    }
}

/// Open the settings window, or bring the existing one to the front.
pub fn open(hwnd: isize, draft: Draft) {
    if HOST_FAILED.load(Relaxed) {
        log("settings window is unavailable");
        return;
    }
    TRAY_HWND.store(hwnd, Relaxed);
    *locked(&PENDING) = Some(draft);
    SHOW.store(true, Relaxed);
    wake();
}

/// Stop the settings host after the tray loop ends.
pub fn quit() {
    QUIT.store(true, Relaxed);
    wake();
}

/// Run the CPUI host on the process main thread until [`quit`].
pub fn run_host() {
    // SAFETY: STA is the apartment typical Win32 file dialogs expect.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    let host = Host {
        editor: None,
        font_ok: cjk_font_ok(),
    };
    if let Err(e) = cpui::run_in_background(shared_options(), host) {
        HOST_FAILED.store(true, Relaxed);
        log(format!("settings window failed: {e}"));
    }
    *locked(&WAKER) = None;
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
