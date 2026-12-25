//! Traditional Chinese settings window, built with CPUI.
//! CPUI's Windows event loop must run on the process main thread, so the tray lives on a worker
//! and this host stays on main. Closing hides the window so the host can show it again.

use crate::config::{self, Settings};
use crate::games::{self, Game};
use crate::tray;
use crate::util::log;
use cpui::{
    App, AppControl, Appearance, Bitmap, FileDialog, FontSpec, IconName, Locale, Options, Ui,
    Waker, Window,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

const UNSAVED: &str = "unsaved";
const CLIPS_FOLDER: &str = "clips";

fn settings_window() -> Window {
    Window::named("settings")
}

static SHOW: AtomicBool = AtomicBool::new(false);
static QUIT: AtomicBool = AtomicBool::new(false);
static HOST_FAILED: AtomicBool = AtomicBool::new(false);
static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);
static WAKER: Mutex<Option<Waker>> = Mutex::new(None);
static PENDING: Mutex<Option<Draft>> = Mutex::new(None);

const PAGES: [(Page, &str, IconName); 6] = [
    (Page::Video, "影像", IconName::Video),
    (Page::Audio, "音訊", IconName::Headphones),
    (Page::Hotkeys, "熱鍵", IconName::Keyboard),
    (Page::Behaviour, "行為", IconName::Settings),
    (Page::Apex, "Apex", IconName::PlaySquare),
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
    Apex,
    Games,
}

struct Editor {
    draft: Draft,
    baseline_settings: Settings,
    baseline_games: Vec<Game>,
    clips_edit: String,
    page: Page,
    selected: usize,
    exe_edit: String,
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

fn exe_text(game: Option<&Game>) -> String {
    game.map(|g| g.exe.join(", ")).unwrap_or_default()
}

fn split_exe(text: &str) -> Vec<String> {
    text.split([',', ';', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn game_label(game: &Game) -> String {
    let name = if game.name.is_empty() {
        &game.id
    } else {
        &game.name
    };
    if game.enabled {
        name.to_string()
    } else {
        format!("{name}（停用）")
    }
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
        .size(920, 680)
        .min_size(760, 560)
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
        let exe_edit = exe_text(draft.games.first());
        Self {
            baseline_settings: draft.settings.clone(),
            baseline_games: draft.games.clone(),
            clips_edit,
            page: Page::Video,
            selected: 0,
            exe_edit,
            status: String::new(),
            error: String::new(),
            font_ok,
            confirm_close: false,
            hide_after_frame: false,
            draft,
        }
    }

    fn dirty(&self) -> bool {
        self.current_settings() != self.baseline_settings
            || self.current_games() != self.baseline_games
    }

    fn current_settings(&self) -> Settings {
        let mut s = self.draft.settings.clone();
        s.clips_dir = config::resolve_clips_dir(&self.clips_edit, &self.draft.base);
        s
    }

    fn current_games(&self) -> Vec<Game> {
        let mut games = self.draft.games.clone();
        if let Some(g) = games.get_mut(self.selected) {
            g.exe = split_exe(&self.exe_edit);
        }
        games
    }

    fn commit_exe(&mut self) {
        if let Some(g) = self.draft.games.get_mut(self.selected) {
            g.exe = split_exe(&self.exe_edit);
        }
    }

    fn show_selected(&mut self) {
        self.selected = self.selected.min(self.draft.games.len().saturating_sub(1));
        self.exe_edit = exe_text(self.draft.games.get(self.selected));
    }

    fn select_game(&mut self, i: usize) {
        self.commit_exe();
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
        self.commit_exe();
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
        self.status = "已儲存並套用。影像與音訊會在下次開始錄影時生效。".into();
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
            let mut gpu = self.draft.settings.cfg.gpu_prio.unwrap_or(-3);
            ui.field("GPU 優先權")
                .description("預設 -3，讓遊戲優先使用 GPU。0 為 Windows 預設。下次開始錄影時生效。")
                .children(|ui| {
                    ui.number_input(&mut gpu, -7..=7);
                });
            self.draft.settings.cfg.gpu_prio = Some(gpu);
        });
    }

    fn page_apex(&mut self, ui: &mut Ui<'_>) {
        page_title(
            ui,
            "Apex 整場錄影",
            "只影響 games.toml 裡 id 為 apex 的遊戲。適用普通、積分賽、混合模式與訓練場以外的對局。",
        );
        ui.card().children(|ui| {
            ui.switch(
                &mut self.draft.settings.apex_full_match,
                "對局 HUD 出現且大廳選單消失後把整場寫入 clips",
            );
            ui.field("最長分鐘數")
                .description(
                    "結束畫面沒認出來時，到達上限仍會存檔。預設 40 分鐘，大約每分鐘 60 MB。",
                )
                .children(|ui| {
                    ui.number_input(&mut self.draft.settings.apex_max_minutes, 5..=180);
                });
        });
    }

    fn page_games(&mut self, ui: &mut Ui<'_>) {
        page_title(
            ui,
            "遊戲",
            "偵測時依清單順序，取第一個正在執行且已啟用的遊戲。",
        );
        if self.draft.games_locked {
            ui.alert("目前以 --exe 測試模式執行，遊戲清單由命令列決定，此頁僅供檢視。")
                .warning();
        }
        let locked = self.draft.games_locked;
        ui.card().children(|ui| {
            ui.row().gap(16).w_fill().items_start().children(|ui| {
                ui.column().w(200).gap(8).children(|ui| {
                    ui.row().gap(8).disabled(locked).children(|ui| {
                        if ui.button("新增").clicked() {
                            self.commit_exe();
                            let id = unique_game_id(&self.draft.games);
                            self.draft.games.push(Game {
                                id,
                                name: "新遊戲".into(),
                                exe: vec!["game.exe".into()],
                                enabled: true,
                            });
                            self.selected = self.draft.games.len() - 1;
                            self.show_selected();
                        }
                        if ui.button("刪除").outline().clicked() && !self.draft.games.is_empty() {
                            self.draft.games.remove(self.selected);
                            self.show_selected();
                        }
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
                        self.commit_exe();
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
                            self.show_selected();
                        }
                        if let Some(id) = clicked {
                            if let Some(i) = self.draft.games.iter().position(|g| g.id == id) {
                                self.select_game(i);
                            }
                        }
                    }
                });
                ui.column().w_fill().gap(8).disabled(locked).children(|ui| {
                    if self.draft.games.get(self.selected).is_none() {
                        ui.text("尚未加入任何遊戲。").muted();
                        return;
                    }
                    {
                        let game = &mut self.draft.games[self.selected];
                        ui.switch(&mut game.enabled, "啟用這個遊戲");
                        ui.field("id").description("用於片段檔名。").children(|ui| {
                            ui.text_input(&mut game.id);
                        });
                        ui.field("名稱").children(|ui| {
                            ui.text_input(&mut game.name);
                        });
                    }
                    ui.field("exe 名稱")
                        .description("逗號分隔。")
                        .children(|ui| {
                            ui.text_input(&mut self.exe_edit);
                        });
                });
            });
        });
    }

    fn draw(&mut self, ui: &mut Ui<'_>) {
        if std::mem::take(&mut self.hide_after_frame) {
            ui.hide_window();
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
            ui.column().w(200).h_fill().p(8).gap(2).children(|ui| {
                ui.sidebar_label("設定");
                let mut page = self.page;
                for (value, label, icon) in PAGES {
                    ui.sidebar_item(&mut page, value, label).icon(icon);
                }
                if page != self.page {
                    self.commit_exe();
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
                        Page::Apex => self.page_apex(ui),
                        Page::Games => self.page_games(ui),
                    }
                });
                ui.column().w_fill().p(16).gap(8).children(|ui| {
                    ui.text(
                        "熱鍵、遊戲清單、提示音、通知、資料夾與 Apex 整場錄影會立刻生效。影像與音訊在下次開始錄影時生效。",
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
