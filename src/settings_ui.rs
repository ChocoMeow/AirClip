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
    Align, App, AppControl, Appearance, Bitmap, CursorIcon, FileDialog, FontSpec, IconName, Locale,
    Options, Side, Ui, Waker, Window,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering::Relaxed};
use std::sync::mpsc::Receiver;
use std::sync::{Mutex, MutexGuard};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

const UNSAVED: &str = "unsaved";
const DELETE_GAME: &str = "delete_game";
const CLIPS_FOLDER: &str = "clips";
const WINDOW_PICKER: &str = "window_picker";
const APP_VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));

fn settings_window() -> Window {
    Window::named("settings")
}

static SHOW: AtomicBool = AtomicBool::new(false);
static QUIT: AtomicBool = AtomicBool::new(false);
static HOST_FAILED: AtomicBool = AtomicBool::new(false);
static SIDEBAR_COMPACT: AtomicBool = AtomicBool::new(false);
static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);
static WAKER: Mutex<Option<Waker>> = Mutex::new(None);
static PENDING: Mutex<Option<Draft>> = Mutex::new(None);

const SETTINGS_PAGES: [(Page, &str, IconName); 4] = [
    (Page::Video, "影像", IconName::Video),
    (Page::Audio, "音訊", IconName::Headphones),
    (Page::Hotkeys, "熱鍵", IconName::Keyboard),
    (Page::Behaviour, "行為", IconName::Settings),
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
    sidebar_compact: bool,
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

#[derive(Clone, Copy)]
enum TileStyle {
    Nav(bool),
    Primary,
    Outline,
}

fn game_title(game: &Game) -> &str {
    let name = game.name.trim();
    if !name.is_empty() {
        name
    } else {
        game.id.trim()
    }
}

fn game_label(game: &Game) -> String {
    let name = game_title(game);
    if !game.enabled {
        format!("{name}（停用）")
    } else if game.match_record.enabled {
        format!("{name}（整場）")
    } else {
        name.to_string()
    }
}

fn game_initial(game: &Game) -> String {
    game_title(game)
        .chars()
        .next()
        .map(|ch| ch.to_uppercase().to_string())
        .unwrap_or_else(|| "?".into())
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
            sidebar_compact: SIDEBAR_COMPACT.load(Relaxed),
            confirm_close: false,
            hide_after_frame: false,
            draft,
        }
    }

    fn set_sidebar_compact(&mut self, compact: bool) {
        self.sidebar_compact = compact;
        SIDEBAR_COMPACT.store(compact, Relaxed);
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

    fn select_page(&mut self, page: Page) {
        if page != self.page && self.commit_form() {
            self.error.clear();
            self.page = page;
        }
    }

    fn select_game(&mut self, i: usize) {
        if self.page == Page::Games && i == self.selected {
            return;
        }
        if !self.commit_form() {
            return;
        }
        self.error.clear();
        self.page = Page::Games;
        self.selected = i;
        self.show_selected();
    }

    fn open_window_picker(&mut self, target: PickTarget) {
        if !self.commit_form() {
            return;
        }
        self.error.clear();
        self.picker.open(target);
    }

    fn add_manual_game(&mut self) {
        if !self.commit_form() {
            return;
        }
        let id = unique_game_id(&self.draft.games);
        self.draft.games.push(Game {
            id,
            name: "新遊戲".into(),
            exe: vec!["game.exe".into()],
            enabled: true,
            match_record: MatchRule::starter(),
        });
        self.error.clear();
        self.page = Page::Games;
        self.selected = self.draft.games.len() - 1;
        self.show_selected();
    }

    fn delete_selected_game(&mut self) {
        if self.draft.games.is_empty() {
            return;
        }
        self.draft.games.remove(self.selected);
        self.error.clear();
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
                    ui.number_input(&mut c.height, config::HEIGHT_RANGE)
                        .step(10);
                });
            ui.field("FPS")
                .description("建議 30 或 60。")
                .children(|ui| {
                    ui.number_input(&mut c.fps, config::FPS_RANGE);
                });
            ui.field("位元率 (kbps)")
                .description("720p60 約 6000–10000；540p30 約 3000–4000。")
                .children(|ui| {
                    ui.number_input(&mut c.bitrate_kbps, config::BITRATE_RANGE)
                        .step(100);
                });
            ui.field("緩衝秒數")
                .description("保留在記憶體中的秒數。")
                .children(|ui| {
                    ui.number_input(&mut c.buffer_secs, config::BUFFER_RANGE);
                });
        });
    }

    fn page_audio(&mut self, ui: &mut Ui<'_>) {
        page_title(
            ui,
            "音訊",
            "預設只錄遊戲聲與麥克風。開啟 Discord 後會另外收 Discord 的聲音。",
        );
        let a = &mut self.draft.settings.cfg.audio;
        ui.card().children(|ui| {
            for (i, (label, desc, on, gain)) in [
                (
                    "錄製遊戲聲",
                    "音量 0.0 到 4.0。",
                    &mut a.game,
                    &mut a.game_gain,
                ),
                (
                    "錄製預設麥克風",
                    "音量 0.0 到 4.0。",
                    &mut a.mic,
                    &mut a.mic_gain,
                ),
                (
                    "錄製 Discord 聲音",
                    "音量 0.0 到 4.0。Discord 需先開啟；之後才開也會自動接上。",
                    &mut a.discord,
                    &mut a.discord_gain,
                ),
            ]
            .into_iter()
            .enumerate()
            {
                if i > 0 {
                    ui.separator();
                }
                audio_source_field(ui, label, desc, on, gain);
            }
        });
        ui.card().children(|ui| {
            ui.field("AAC 位元率").children(|ui| {
                ui.segmented(&mut a.kbps).children(|group| {
                    for k in config::AUDIO_KBPS {
                        group.item(k, k.to_string());
                    }
                });
            });
            ui.field("影音偏移 (ms)")
                .description("正值會延後聲音，用來修正固定的影音偏差。")
                .children(|ui| {
                    ui.number_input(&mut a.offset_ms, config::OFFSET_RANGE);
                });
        });
    }

    fn page_hotkeys(&mut self, ui: &mut Ui<'_>) {
        page_title(ui, "熱鍵", "僅支援 F1 到 F12。存檔鍵不可空白。");
        let save_keys: Vec<(u32, String)> = config::HOTKEY_RANGE
            .map(|n| (n, config::key_name(n)))
            .collect();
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
            switch_field(ui, &mut self.draft.settings.beep, "存檔時播放短嗶聲");
            switch_field(ui, &mut self.draft.settings.notify, "存檔時顯示系統匣通知");
            switch_field(
                ui,
                &mut self.draft.settings.below_normal,
                "降低程式優先權，讓遊戲優先使用 CPU",
            );
        });
        ui.card().children(|ui| {
            ui.field("GPU 優先權")
                .description("-7 到 7，預設 0（Windows 預設）。負值代表讓遊戲優先使用 GPU。")
                .children(|ui| {
                    ui.number_input(
                        &mut self.draft.settings.cfg.gpu_prio,
                        config::GPU_PRIO_RANGE,
                    );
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
                    self.page = Page::Games;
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
                self.page = Page::Games;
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
                        ui.card().w_fill().p(24).items_center().children(|ui| {
                            ui.text("正在掃描開啟中的視窗…").muted();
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
                                ui.column()
                                    .w_fill()
                                    .h(112)
                                    .rounded_md()
                                    .bg(t.muted)
                                    .overflow_hidden()
                                    .center()
                                    .children(|ui| {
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
                                ui.row().w_fill().gap(8).items_center().children(|ui| {
                                    if let Some(icon) = &entry.icon {
                                        ui.image(icon).size(20, 20);
                                    } else {
                                        ui.icon(IconName::Monitor)
                                            .size(18)
                                            .text_color(t.muted_foreground);
                                    }
                                    ui.column().w_fill().gap(2).children(|ui| {
                                        ui.text(&entry.window.title).font_medium().truncate();
                                        let tag = if already_added {
                                            " · 已加入"
                                        } else if entry.window.minimized {
                                            " · 最小化"
                                        } else {
                                            ""
                                        };
                                        let meta = if !entry.window.minimized
                                            && entry.window.width > 0
                                            && entry.window.height > 0
                                        {
                                            format!(
                                                "{} · {}×{}{tag}",
                                                entry.window.exe,
                                                entry.window.width,
                                                entry.window.height
                                            )
                                        } else {
                                            format!("{}{tag}", entry.window.exe)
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

    fn draw_sidebar(&mut self, ui: &mut Ui<'_>) {
        let compact = self.sidebar_compact;
        let locked = self.draft.games_locked;
        let col = ui.column().h_fill().p(8);
        let col = if compact {
            col.w(56).gap(4).items_center()
        } else {
            col.w(220).gap(2)
        };
        col.children(|ui| {
            if compact {
                if compact_tile(
                    ui,
                    IconName::Sidebar,
                    "展開側邊欄",
                    TileStyle::Nav(false),
                    false,
                ) {
                    self.set_sidebar_compact(false);
                }
                sidebar_divider(ui, 4);
                let mut next = None;
                for (value, label, icon) in SETTINGS_PAGES {
                    if compact_tile(ui, icon, label, TileStyle::Nav(self.page == value), false) {
                        next = Some(value);
                    }
                }
                if let Some(page) = next {
                    self.select_page(page);
                }
                sidebar_divider(ui, 4);
            } else {
                ui.row()
                    .w_fill()
                    .items_center()
                    .pl(8)
                    .pr(2)
                    .pt(4)
                    .pb(2)
                    .children(|ui| {
                        ui.text("設定").text_sm().muted().font_bold();
                        ui.spacer();
                        if ui
                            .button("收合側邊欄")
                            .icon(IconName::SidebarCollapsed)
                            .ghost()
                            .small()
                            .icon_only()
                            .tooltip("收合側邊欄")
                            .clicked()
                        {
                            self.set_sidebar_compact(true);
                        }
                    });
                let mut page = self.page;
                for (value, label, icon) in SETTINGS_PAGES {
                    ui.sidebar_item(&mut page, value, label).icon(icon);
                }
                self.select_page(page);
                sidebar_divider(ui, 6);
                ui.sidebar_label("遊戲");
            }

            self.draw_sidebar_games(ui, compact, locked);
            let col = ui
                .column()
                .w_fill()
                .pt(if compact { 6 } else { 8 })
                .gap(6)
                .disabled(locked);
            let col = if compact { col.items_center() } else { col };
            col.children(|ui| self.draw_add_game_buttons(ui, compact, true));
            if compact {
                let (_, resp) = ui
                    .row()
                    .w_fill()
                    .pt(4)
                    .center()
                    .children_with_response(|ui| {
                        ui.text(APP_VERSION).muted().text_sm().truncate();
                    });
                right_tooltip(ui, &resp, APP_VERSION);
            } else {
                ui.row().w_fill().px(8).pt(6).children(|ui| {
                    ui.text(APP_VERSION).muted().text_sm().truncate();
                });
            }
        });
    }

    fn draw_add_game_buttons(&mut self, ui: &mut Ui<'_>, compact: bool, fill: bool) {
        let locked = self.draft.games_locked;
        let add_window = if compact {
            compact_tile(
                ui,
                IconName::Monitor,
                "選擇視窗新增",
                TileStyle::Primary,
                locked,
            )
        } else {
            let b = ui.button("選擇視窗新增").primary().icon(IconName::Monitor);
            (if fill { b.w_fill() } else { b }).clicked()
        };
        if add_window {
            self.open_window_picker(PickTarget::AddNew);
        }
        let add_manual = if compact {
            compact_tile(ui, IconName::Plus, "手動新增", TileStyle::Outline, locked)
        } else {
            let b = ui.button("手動新增").outline().icon(IconName::Plus);
            (if fill { b.w_fill() } else { b }).clicked()
        };
        if add_manual {
            self.add_manual_game();
        }
    }

    fn draw_sidebar_games(&mut self, ui: &mut Ui<'_>, compact: bool, locked: bool) {
        ui.scroll().w_fill().fill().children(|ui| {
            if self.draft.games.is_empty() {
                if !compact {
                    ui.column().w_fill().px(8).py(6).children(|ui| {
                        ui.text("尚未加入遊戲").muted().text_sm();
                    });
                }
                return;
            }
            if locked {
                let mut pick = (self.page == Page::Games).then_some(self.selected);
                for (i, game) in self.draft.games.iter().enumerate() {
                    if compact {
                        if compact_game_tile(ui, game, pick == Some(i)) {
                            pick = Some(i);
                        }
                    } else {
                        ui.sidebar_item(&mut pick, Some(i), game_label(game));
                    }
                }
                if let Some(i) = pick {
                    self.select_game(i);
                }
                return;
            }

            let selected_id = (self.page == Page::Games)
                .then(|| self.draft.games.get(self.selected).map(|g| g.id.clone()))
                .flatten();
            let mut clicked = None;
            let moved = ui
                .reorderable(&mut self.draft.games, |game| game.id.clone())
                .w_fill()
                .gap(if compact { 4 } else { 2 })
                .show(|ui, game, item| {
                    let on = selected_id.as_deref() == Some(game.id.as_str());
                    if compact {
                        draw_compact_game_box(ui, game, on, item.hovered());
                        right_tooltip(ui, item, game_label(game));
                    } else {
                        expanded_game_row(ui, game, on, item.hovered());
                    }
                    if item.hovered() {
                        ui.set_cursor(CursorIcon::Pointer);
                    }
                    if item.clicked() {
                        clicked = Some(game.id.clone());
                    }
                });
            if let Some((from, to)) = moved {
                self.selected = moved_index(self.selected, from, to);
            }
            if let Some(id) = clicked {
                if let Some(i) = self.draft.games.iter().position(|g| g.id == id) {
                    self.select_game(i);
                }
            }
        });
    }

    fn page_games(&mut self, ui: &mut Ui<'_>) {
        let title = match self.draft.games.get(self.selected) {
            Some(g) => match game_title(g) {
                "" => "遊戲設定".into(),
                name => name.to_string(),
            },
            None => "遊戲與整場錄影".into(),
        };
        page_title(
            ui,
            &title,
            "左側遊戲清單可拖曳調整順序，偵測時依序取第一個執行中的項目。",
        );
        if self.draft.games_locked {
            ui.alert("目前以 --exe 測試模式執行，遊戲清單由命令列決定，此頁僅供檢視。")
                .warning();
        }
        let locked = self.draft.games_locked;
        if self.draft.games.get(self.selected).is_none() {
            ui.card().gap(8).children(|ui| {
                ui.text("尚未加入任何遊戲。").muted();
                ui.row()
                    .gap(8)
                    .disabled(locked)
                    .children(|ui| self.draw_add_game_buttons(ui, false, false));
            });
            return;
        }

        ui.column().w_fill().gap(12).disabled(locked).children(|ui| {
            ui.card().children(|ui| {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    let game = &mut self.draft.games[self.selected];
                    switch_field(ui, &mut game.enabled, "啟用這個遊戲");
                    ui.spacer();
                    if ui
                        .button("從開啟的視窗選擇…")
                        .outline()
                        .icon(IconName::Monitor)
                        .clicked()
                    {
                        self.open_window_picker(PickTarget::UpdateSelected);
                    }
                    if ui.button("刪除").danger().icon(IconName::Trash).clicked() {
                        ui.open_dialog(DELETE_GAME);
                    }
                });
                {
                    let game = &mut self.draft.games[self.selected];
                    text_field(ui, "id", "用於片段檔名。", &mut game.id);
                    text_field(ui, "名稱", "", &mut game.name);
                }
                text_field(ui, "exe 名稱", "逗號分隔，不分大小寫。", &mut self.form.exe);
            });

            ui.card().children(|ui| {
                let mode = {
                    let m = &mut self.draft.games[self.selected].match_record;
                    ui.heading("整場對局錄影");
                    switch_field(
                        ui,
                        &mut m.enabled,
                        "啟用整場對局錄影（大廳只保留緩衝，對局開始後將整場寫入 clips）",
                    );
                    ui.field("最長分鐘數")
                        .description(
                            "超過上限仍會自動存檔。預設 40 分鐘（8000 kbps 約每分鐘 60 MB）。",
                        )
                        .children(|ui| {
                            ui.number_input(&mut m.max_minutes, games::MAX_MINUTES_RANGE);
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
                    let f = &mut self.form;
                    for (label, desc, value) in [
                        (
                            "血條區域（選填）",
                            "偵測暗底上的白/紅橫向血條（例如 0.05, 0.90, 0.18, 0.95）。留空則改用下方開局關鍵字。",
                            &mut f.health_roi,
                        ),
                        (
                            "輔助 HUD 區域（選填）",
                            "例如右下角武器/技能列（0.80, 0.88, 0.95, 0.95），與血條同時出現才算進入對局。",
                            &mut f.hud_roi,
                        ),
                        (
                            "開局關鍵字（選填）",
                            "逗號分隔。未設血條/HUD 區域時必填（例如 BUY PHASE, ROUND 1, 購買階段）。",
                            &mut f.start_words,
                        ),
                        (
                            "開局辨識區域（選填）",
                            "多組以分號分隔；留空則掃描全畫面。",
                            &mut f.start_rois,
                        ),
                        (
                            "大廳關鍵字",
                            "出現時不開錄；對局中回到大廳則自動存檔（例如 play, 遊玩, 商店）。",
                            &mut f.lobby_words,
                        ),
                        (
                            "大廳辨識區域（選填）",
                            "例如頂部選單列 0.20, 0.00, 0.80, 0.12；留空則掃描全畫面。",
                            &mut f.lobby_rois,
                        ),
                        (
                            "排除模式關鍵字（選填）",
                            "例如訓練場、靶場（firing range, practice, 訓練場），誤開錄時會自動捨棄暫存檔。",
                            &mut f.ignore_words,
                        ),
                        (
                            "排除辨識區域（選填）",
                            "多組以分號分隔；留空則掃描全畫面。",
                            &mut f.ignore_rois,
                        ),
                        (
                            "觀戰關鍵字（選填）",
                            "陣亡進入觀戰時繼續錄到結算畫面（例如 spectating, 觀戰中）。",
                            &mut f.spectate_words,
                        ),
                        (
                            "觀戰辨識區域（選填）",
                            "多組以分號分隔；留空則掃描全畫面。",
                            &mut f.spectate_rois,
                        ),
                        (
                            "結算關鍵字",
                            "出現時結束對局並存檔（例如 victory, defeat, champion, 勝利, 敗北）。",
                            &mut f.end_words,
                        ),
                        (
                            "結算辨識區域（選填）",
                            "多組以分號分隔；留空則掃描全畫面。",
                            &mut f.end_rois,
                        ),
                    ] {
                        text_field(ui, label, desc, value);
                    }
                }
            });
        });
    }

    fn draw(&mut self, ui: &mut Ui<'_>) {
        self.picker.poll();
        if std::mem::take(&mut self.hide_after_frame) {
            ui.hide_window();
        }
        self.draw_window_picker(ui);
        let target_name = self
            .draft
            .games
            .get(self.selected)
            .map(game_title)
            .filter(|s| !s.is_empty())
            .unwrap_or("這個遊戲");
        if ui
            .alert_dialog(DELETE_GAME, format!("刪除「{target_name}」？"))
            .description("此項目將從遊戲清單中移除，按下「儲存」後才會寫入設定檔。")
            .cancel("取消")
            .confirm("刪除")
            .danger()
            .confirmed()
        {
            self.delete_selected_game();
        }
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
            self.draw_sidebar(ui);
            ui.vertical_separator();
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

fn text_field(ui: &mut Ui<'_>, label: &str, desc: &str, value: &mut String) {
    let field = ui.field(label);
    let field = if desc.is_empty() {
        field
    } else {
        field.description(desc)
    };
    field.children(|ui| {
        ui.text_input(value);
    });
}

fn audio_source_field(
    ui: &mut Ui<'_>,
    label: &str,
    desc: &str,
    enabled: &mut bool,
    gain: &mut f32,
) {
    ui.column().w_fill().gap(8).children(|ui| {
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            switch_field(ui, enabled, label);
            ui.spacer();
            let readout = ui
                .text(format!("{:.1}x", *gain))
                .text_sm()
                .tabular_nums(true);
            if *enabled {
                readout.font_medium();
            } else {
                readout.muted();
            }
        });
        ui.row().w_fill().disabled(!*enabled).children(|ui| {
            ui.slider(gain, config::GAIN_RANGE).step(0.1).w_fill();
        });
        if !desc.is_empty() {
            ui.text(desc).muted().text_sm();
        }
    });
}

/// Switch with its Traditional Chinese label optically centered against the 20px track.
/// CPUI vertically centers text by Latin `cap_height`, which places CJK glyphs slightly
/// above the pill's visual center when using `Ui::switch`'s built-in label.
fn switch_field(ui: &mut Ui<'_>, on: &mut bool, label: &str) {
    let mut toggled = false;
    let (_, resp) = ui.row().items_center().children_with_response(|ui| {
        if ui.switch(on, "").aria_label(label).changed() {
            toggled = true;
        }
        // `Ui::switch` keeps its 8px trailing gap even when empty; `pt(2)` shifts the CJK
        // label down by 1 logical px inside the centered row to align optically with the pill.
        ui.column().pt(2).children(|ui| {
            ui.text(label);
        });
    });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    if resp.clicked() && !toggled {
        *on = !*on;
    }
}

fn sidebar_divider(ui: &mut Ui<'_>, py: i32) {
    ui.column().w_fill().py(py).children(|ui| {
        ui.separator();
    });
}

fn right_tooltip(ui: &mut Ui<'_>, resp: &cpui::Response, text: impl std::fmt::Display) {
    ui.tooltip_with(resp, text)
        .side(Side::Right)
        .align(Align::Center);
}

fn expanded_game_row(ui: &mut Ui<'_>, game: &Game, selected: bool, hovered: bool) {
    let t = ui.theme();
    let bg = if selected {
        t.muted
    } else if hovered {
        t.muted.alpha(0.5)
    } else {
        t.background.alpha(0.0)
    };
    let grip = if selected {
        t.foreground
    } else {
        t.muted_foreground
    };
    ui.row()
        .w_fill()
        .min_h(t.row_height)
        .px(8)
        .gap(8)
        .items_center()
        .rounded(t.radius_sm)
        .bg(bg)
        .children(|ui| {
            ui.icon(IconName::GripVertical).size(14).text_color(grip);
            ui.text(game_label(game)).truncate();
        });
}

fn compact_tile(
    ui: &mut Ui<'_>,
    icon: IconName,
    tooltip: &str,
    style: TileStyle,
    disabled: bool,
) -> bool {
    let t = ui.theme();
    let (bg, fg, hover_bg, active_bg) = match style {
        TileStyle::Primary => (
            t.accent,
            t.accent_foreground,
            t.accent_hover,
            t.accent_active,
        ),
        TileStyle::Nav(true) => (t.muted, t.foreground, t.muted, t.muted),
        TileStyle::Nav(false) | TileStyle::Outline => (
            t.background.alpha(0.0),
            t.muted_foreground,
            t.muted.alpha(0.5),
            t.muted,
        ),
    };
    let mut tile = ui.row().w_fill().h(36).center().rounded(t.radius_sm).bg(bg);
    if matches!(style, TileStyle::Outline) {
        tile = tile.border(1, t.border);
    }
    tile = if disabled {
        tile.opacity(t.disabled_opacity)
    } else {
        tile.hover(|s| s.bg(hover_bg)).active(|s| s.bg(active_bg))
    };
    let (_, resp) = tile.children_with_response(|ui| {
        ui.icon(icon).size(18).text_color(fg);
    });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    right_tooltip(ui, &resp, tooltip);
    resp.clicked()
}

fn compact_game_box<'u, 'a>(
    ui: &'u mut Ui<'a>,
    game: &Game,
    selected: bool,
    hovered: bool,
) -> cpui::Container<'u, 'a> {
    let t = ui.theme();
    let bg = if selected {
        t.muted
    } else if hovered {
        t.muted.alpha(0.5)
    } else {
        t.surface
    };
    let tile = ui
        .row()
        .w_fill()
        .h(36)
        .center()
        .rounded(t.radius_sm)
        .bg(bg)
        .border(
            1,
            if selected {
                t.accent.alpha(0.7)
            } else {
                t.border
            },
        );
    if game.enabled {
        tile
    } else {
        tile.opacity(t.disabled_opacity)
    }
}

fn draw_compact_game_box(ui: &mut Ui<'_>, game: &Game, selected: bool, hovered: bool) {
    let fg = if selected {
        ui.theme().foreground
    } else {
        ui.theme().muted_foreground
    };
    compact_game_box(ui, game, selected, hovered).children(|ui| {
        ui.text(game_initial(game)).font_bold().text_color(fg);
    });
}

fn compact_game_tile(ui: &mut Ui<'_>, game: &Game, selected: bool) -> bool {
    let t = ui.theme();
    let hover_bg = if selected {
        t.muted
    } else {
        t.muted.alpha(0.5)
    };
    let fg = if selected {
        t.foreground
    } else {
        t.muted_foreground
    };
    let (_, resp) = compact_game_box(ui, game, selected, false)
        .hover(|s| s.bg(hover_bg))
        .active(|s| s.bg(t.muted))
        .children_with_response(|ui| {
            ui.text(game_initial(game)).font_bold().text_color(fg);
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    right_tooltip(ui, &resp, game_label(game));
    resp.clicked()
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
    }
}
