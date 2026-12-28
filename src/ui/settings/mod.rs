//! Traditional Chinese settings window, built with CPUI.
//! CPUI's Windows event loop must run on the process main thread, so the tray lives on a worker
//! and this host stays on main. Closing hides the window so the host can show it again.

mod form;
mod pages;
mod picker;
mod roi_picker;
mod sidebar;
#[cfg(test)]
mod tests;
mod widgets;

use crate::config::games::{self, Game};
use crate::config::settings::{self as config, ExtraAudioSource, Settings};
use crate::detect::match_detect::MatchRule;
use crate::detect::windows as detect;
use crate::media::audio::{self, AudioDevice};
use crate::platform::util::log;
use crate::ui::tray;
use cpui::{
    App, AppControl, Appearance, Bitmap, FontSpec, IconName, Locale, Options, Ui, Waker, Window,
};
use form::{game_title, split_words, suggest_game_id, GameForm};
use picker::{PickTarget, WindowPicker};
use roi_picker::RoiPicker;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

const UNSAVED: &str = "unsaved";
const DELETE_GAME: &str = "delete_game";
const CLIPS_FOLDER: &str = "clips";
const WINDOW_PICKER: &str = "window_picker";
const ROI_PICKER: &str = "roi_picker";
const ROI_IMAGE: &str = "roi_image";
const APP_VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));

const SETTINGS_PAGES: [(Page, &str, IconName); 4] = [
    (Page::Video, "影像", IconName::Video),
    (Page::Audio, "音訊", IconName::Headphones),
    (Page::Hotkeys, "熱鍵", IconName::Keyboard),
    (Page::Behaviour, "行為", IconName::Settings),
];

static SHOW: AtomicBool = AtomicBool::new(false);
static QUIT: AtomicBool = AtomicBool::new(false);
static HOST_FAILED: AtomicBool = AtomicBool::new(false);
static SIDEBAR_COMPACT: AtomicBool = AtomicBool::new(false);
static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);
static WAKER: Mutex<Option<Waker>> = Mutex::new(None);
static PENDING: Mutex<Option<Draft>> = Mutex::new(None);

fn settings_window() -> Window {
    Window::named("settings")
}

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

struct Editor {
    draft: Draft,
    baseline_settings: Settings,
    baseline_games: Vec<Game>,
    clips_edit: String,
    mic_devices: Vec<AudioDevice>,
    mic_menu_gen: u64,
    extra_audio_exes: Vec<String>,
    page: Page,
    selected: usize,
    form: GameForm,
    picker: WindowPicker,
    roi_picker: RoiPicker,
    game_icons: HashMap<String, Bitmap>,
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

pub(super) fn wake() {
    if let Some(waker) = locked(&WAKER).clone() {
        waker.wake();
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
    Bitmap::from_png(include_bytes!("../../../assets/icon-window.png")).ok()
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

impl Editor {
    pub(super) fn game_icon_key(game: &Game) -> String {
        let raw = if !game.icon_exe.trim().is_empty() {
            game.icon_exe.as_str()
        } else {
            game.exe.first().map_or("", String::as_str)
        };
        raw.trim().to_ascii_lowercase()
    }

    fn new(mut draft: Draft, font_ok: bool) -> Self {
        let mut game_icons = HashMap::new();
        for game in &mut draft.games {
            let (discovered, img) = detect::resolve_game_icon(&game.icon_exe, &game.exe);
            if game.icon_exe.trim().is_empty() {
                if let Some(path) = discovered {
                    game.icon_exe = path;
                }
            }
            if let Some(bmp) = img.and_then(|i| Bitmap::from_rgba(i.width, i.height, i.rgba)) {
                game_icons.insert(Self::game_icon_key(game), bmp);
            }
        }
        let clips_edit = config::clips_dir_setting(&draft.settings.clips_dir, &draft.base);
        let extra_audio_exes = draft
            .settings
            .cfg
            .audio
            .extra_sources
            .iter()
            .map(|s| s.exe.join(", "))
            .collect();
        let form = GameForm::from_game(draft.games.first());
        Self {
            baseline_settings: draft.settings.clone(),
            baseline_games: draft.games.clone(),
            clips_edit,
            mic_devices: audio::list_mic_devices(),
            mic_menu_gen: 0,
            extra_audio_exes,
            page: Page::Video,
            selected: 0,
            form,
            picker: WindowPicker::default(),
            roi_picker: RoiPicker::default(),
            game_icons,
            status: String::new(),
            error: String::new(),
            font_ok,
            sidebar_compact: SIDEBAR_COMPACT.load(Relaxed),
            confirm_close: false,
            hide_after_frame: false,
            draft,
        }
    }

    fn sync_extra_audio_exes(&mut self) {
        self.extra_audio_exes = self
            .draft
            .settings
            .cfg
            .audio
            .extra_sources
            .iter()
            .map(|s| s.exe.join(", "))
            .collect();
    }

    fn add_manual_audio_source(&mut self) {
        let n = self.draft.settings.cfg.audio.extra_sources.len() + 1;
        self.draft
            .settings
            .cfg
            .audio
            .extra_sources
            .push(ExtraAudioSource {
                name: format!("音訊來源 {n}"),
                exe: vec!["app.exe".into()],
                enabled: true,
                gain: 1.0,
            });
        self.extra_audio_exes.push("app.exe".into());
        self.error.clear();
    }

    fn remove_audio_source(&mut self, idx: usize) {
        let sources = &mut self.draft.settings.cfg.audio.extra_sources;
        if idx < sources.len() {
            sources.remove(idx);
            if idx < self.extra_audio_exes.len() {
                self.extra_audio_exes.remove(idx);
            }
            self.error.clear();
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
        for (src, edit) in s
            .cfg
            .audio
            .extra_sources
            .iter_mut()
            .zip(&self.extra_audio_exes)
        {
            src.exe = split_words(edit);
        }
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
            if page == Page::Audio {
                self.mic_devices = audio::list_mic_devices();
            }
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
        let id = suggest_game_id("game", &self.draft.games, None);
        self.draft.games.push(Game {
            id,
            name: "新遊戲".into(),
            exe: vec!["game.exe".into()],
            icon_exe: String::new(),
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
        self.sync_extra_audio_exes();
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
        self.sync_extra_audio_exes();
        self.baseline_settings = settings;
        self.baseline_games = self.draft.games.clone();
        self.error.clear();
        self.status = "已儲存並套用（若正在寫入整場對局，影像與音訊會在下次錄影生效）。".into();
        notify_saved();
        true
    }

    fn draw(&mut self, ui: &mut Ui<'_>) {
        self.picker.poll();
        self.roi_picker.poll();
        if std::mem::take(&mut self.hide_after_frame) {
            self.roi_picker.cancel_capture();
            ui.hide_window();
        }
        self.draw_window_picker(ui);
        self.draw_roi_picker(ui);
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
            self.roi_picker.cancel_capture();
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
