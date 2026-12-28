//! Collapsible left navigation sidebar containing settings tabs, reorderable games list, and version footer.

use super::form::{game_label, moved_index};
use super::picker::PickTarget;
use super::widgets::{
    compact_game_tile, compact_tile, draw_compact_game_box, expanded_game_row, right_tooltip,
    sidebar_divider, TileStyle,
};
use super::{Editor, Page, APP_VERSION, SETTINGS_PAGES};
use cpui::{CursorIcon, IconName, Ui};

impl Editor {
    pub(super) fn draw_sidebar(&mut self, ui: &mut Ui<'_>) {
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

    pub(super) fn draw_add_game_buttons(&mut self, ui: &mut Ui<'_>, compact: bool, fill: bool) {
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
                    let icon = self.game_icons.get(&Self::game_icon_key(game));
                    if compact {
                        if compact_game_tile(ui, game, icon, pick == Some(i)) {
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
            let game_icons = &self.game_icons;
            let mut clicked = None;
            let moved = ui
                .reorderable(&mut self.draft.games, |game| game.id.clone())
                .w_fill()
                .gap(if compact { 4 } else { 2 })
                .show(|ui, game, item| {
                    let on = selected_id.as_deref() == Some(game.id.as_str());
                    let icon = game_icons.get(&Self::game_icon_key(game));
                    if compact {
                        draw_compact_game_box(ui, game, icon, on, item.hovered());
                        right_tooltip(ui, item, game_label(game));
                    } else {
                        expanded_game_row(ui, game, icon, on, item.hovered());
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
}
