//! Open-window picker sheet for adding or updating a game without manually typing `.exe` names.

use super::form::{is_placeholder_id, suggest_game_id, suggest_game_name};
use super::{wake, Editor, Page, WINDOW_PICKER};
use crate::config::games::Game;
use crate::config::settings::ExtraAudioSource;
use crate::detect::match_detect::MatchRule;
use crate::detect::windows::{self as detect, OpenWindow, RgbaImage};
use cpui::{Bitmap, CursorIcon, IconName, Ui};
use std::sync::mpsc::Receiver;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PickTarget {
    AddNew,
    UpdateSelected,
    AddAudioSource,
    UpdateAudioSource(usize),
}

struct WindowEntry {
    window: OpenWindow,
    thumbnail: Option<Bitmap>,
    icon: Option<Bitmap>,
}

pub(super) struct WindowPicker {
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

fn rgba_to_bitmap(img: Option<&RgbaImage>) -> Option<Bitmap> {
    img.and_then(|i| Bitmap::from_rgba(i.width, i.height, i.rgba.clone()))
}

fn has_exe(exes: &[String], exe: &str) -> bool {
    exes.iter().any(|e| e.trim().eq_ignore_ascii_case(exe))
}

impl WindowPicker {
    pub fn open(&mut self, target: PickTarget) {
        self.open = true;
        self.target = target;
        self.filter.clear();
        self.refresh();
    }

    pub fn refresh(&mut self) {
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

    pub fn poll(&mut self) {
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

impl Editor {
    fn apply_picked_window(&mut self, window: &OpenWindow, target: PickTarget) {
        self.error.clear();
        match target {
            PickTarget::AddNew => {
                if let Some(existing) = self
                    .draft
                    .games
                    .iter()
                    .position(|g| has_exe(&g.exe, &window.exe))
                {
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
                let game = Game {
                    id,
                    name: name.clone(),
                    exe: vec![window.exe.clone()],
                    icon_exe: window.exe_path.clone(),
                    enabled: true,
                    match_record: MatchRule::starter(),
                };
                if let Some(bmp) = rgba_to_bitmap(window.icon.as_ref()) {
                    self.game_icons.insert(Self::game_icon_key(&game), bmp);
                }
                self.draft.games.push(game);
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
                if !window.exe_path.is_empty() {
                    game.icon_exe = window.exe_path.clone();
                }
                let icon_key = Self::game_icon_key(game);
                if let Some(bmp) = rgba_to_bitmap(window.icon.as_ref()) {
                    self.game_icons.insert(icon_key, bmp);
                }
                self.show_selected();
                self.status = format!(
                    "已套用視窗「{suggested_name}」（{}），按「儲存」後套用。",
                    window.exe
                );
            }
            PickTarget::AddAudioSource => {
                let sources = &mut self.draft.settings.cfg.audio.extra_sources;
                if let Some(existing) = sources.iter_mut().find(|s| has_exe(&s.exe, &window.exe)) {
                    existing.enabled = true;
                    let name = existing.name.clone();
                    self.status = format!(
                        "「{name}」（{}）已在音訊來源清單中，已為您啟用。",
                        window.exe
                    );
                    return;
                }
                let name = suggest_game_name(&window.title, &window.exe);
                sources.push(ExtraAudioSource {
                    name: name.clone(),
                    exe: vec![window.exe.clone()],
                    enabled: true,
                    gain: 1.0,
                });
                self.extra_audio_exes.push(window.exe.clone());
                self.status = format!(
                    "已新增音訊來源「{name}」（{}），按「儲存」後套用。",
                    window.exe
                );
            }
            PickTarget::UpdateAudioSource(idx) => {
                let Some(src) = self.draft.settings.cfg.audio.extra_sources.get_mut(idx) else {
                    return;
                };
                let name = suggest_game_name(&window.title, &window.exe);
                src.name = name.clone();
                src.exe = vec![window.exe.clone()];
                if let Some(edit) = self.extra_audio_exes.get_mut(idx) {
                    *edit = window.exe.clone();
                }
                self.status = format!(
                    "已套用音訊來源「{name}」（{}），按「儲存」後套用。",
                    window.exe
                );
            }
        }
    }

    pub(super) fn draw_window_picker(&mut self, ui: &mut Ui<'_>) {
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
            PickTarget::AddAudioSource => {
                "點選下方開啟中的應用程式，將其加入額外音訊來源（只錄該程式的聲音）。"
            }
            PickTarget::UpdateAudioSource(_) => {
                "點選下方開啟中的應用程式，套用其名稱與執行檔至此音訊來源。"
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
                        let picking_audio = matches!(
                            self.picker.target,
                            PickTarget::AddAudioSource | PickTarget::UpdateAudioSource(_)
                        );
                        for idx in indices {
                            let entry = &self.picker.entries[idx];
                            let already_added = if picking_audio {
                                self.draft
                                    .settings
                                    .cfg
                                    .audio
                                    .extra_sources
                                    .iter()
                                    .any(|s| has_exe(&s.exe, &entry.window.exe))
                            } else {
                                self.draft
                                    .games
                                    .iter()
                                    .any(|g| has_exe(&g.exe, &entry.window.exe))
                            };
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
}
