//! Reusable CPUI building blocks shared across the settings sidebar and pages.

use super::form::{game_initial, game_label};
use crate::config::games::Game;
use crate::config::settings as config;
use cpui::{Align, Bitmap, Container, CursorIcon, IconName, Response, Side, Ui};
use std::fmt::Display;

#[derive(Clone, Copy)]
pub(super) enum TileStyle {
    Nav(bool),
    Primary,
    Outline,
}

pub(super) fn page_title(ui: &mut Ui<'_>, title: &str, desc: &str) {
    ui.heading(title);
    if !desc.is_empty() {
        ui.text(desc).muted();
    }
}

pub(super) fn text_field(ui: &mut Ui<'_>, label: &str, desc: &str, value: &mut String) {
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

pub(super) fn audio_source_field(
    ui: &mut Ui<'_>,
    label: &str,
    desc: &str,
    enabled: &mut bool,
    gain: &mut f32,
    actions: impl FnOnce(&mut Ui<'_>),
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
            actions(ui);
        });
        ui.row().w_fill().disabled(!*enabled).children(|ui| {
            ui.slider(gain, config::GAIN_RANGE).step(0.1).w_fill();
        });
        if !desc.is_empty() {
            ui.text(desc).muted().text_sm();
        }
    });
}

/// Compact select trigger with a native CPUI dropdown menu so long labels stay readable without
/// stretching the trigger. Returns `true` when clicked to open.
pub(super) fn compact_select(
    ui: &mut Ui<'_>,
    value: &mut String,
    options: &[(String, String)],
    width: f32,
    disabled: bool,
    menu_gen: &mut u64,
) -> bool {
    let t = ui.theme();
    let current = options
        .iter()
        .find(|(id, _)| id == value)
        .map_or("", |(_, label)| label.as_str());
    let (_, trigger) = ui.key(*menu_gen, |ui| {
        let trigger_box = ui
            .row()
            .w(width)
            .h(t.control_height)
            .px(10)
            .gap(8)
            .items_center()
            .rounded(t.radius)
            .bg(t.surface)
            .border(1, t.border)
            .disabled(disabled);
        let trigger_box = if disabled {
            trigger_box.opacity(t.disabled_opacity)
        } else {
            trigger_box
                .hover(|s| s.border(1, t.border_strong).bg(t.muted.alpha(0.4)))
                .active(|s| s.bg(t.muted))
        };
        trigger_box.children_with_response(|ui| {
            ui.text(current).truncate();
            ui.spacer();
            ui.icon(IconName::ChevronDown)
                .size(14)
                .text_color(t.muted_foreground);
        })
    });
    if trigger.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.dropdown_menu(&trigger).align(Align::End).children(|ui| {
        for (id, label) in options {
            if ui.menu_item(label).checked(id == value).clicked() {
                *value = id.clone();
                *menu_gen = menu_gen.wrapping_add(1);
            }
        }
    });
    trigger.clicked()
}

/// Switch with its Traditional Chinese label optically centered against the 20px track.
/// CPUI vertically centers text by Latin `cap_height`, which places CJK glyphs slightly
/// above the pill's visual center when using `Ui::switch`'s built-in label.
pub(super) fn switch_field(ui: &mut Ui<'_>, on: &mut bool, label: &str) {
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

pub(super) fn sidebar_divider(ui: &mut Ui<'_>, py: i32) {
    ui.column().w_fill().py(py).children(|ui| {
        ui.separator();
    });
}

pub(super) fn right_tooltip(ui: &mut Ui<'_>, resp: &Response, text: impl Display) {
    ui.tooltip_with(resp, text)
        .side(Side::Right)
        .align(Align::Center);
}

pub(super) fn expanded_game_row(
    ui: &mut Ui<'_>,
    game: &Game,
    icon: Option<&Bitmap>,
    selected: bool,
    hovered: bool,
) {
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
            if let Some(bmp) = icon {
                ui.spacer();
                ui.image(bmp).size(18, 18);
            }
        });
}

fn finish_tile(ui: &mut Ui<'_>, resp: &Response, tooltip: impl Display) -> bool {
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    right_tooltip(ui, resp, tooltip);
    resp.clicked()
}

pub(super) fn compact_tile(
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
    finish_tile(ui, &resp, tooltip)
}

fn compact_game_box<'u, 'a>(
    ui: &'u mut Ui<'a>,
    game: &Game,
    selected: bool,
    hovered: bool,
) -> Container<'u, 'a> {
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

fn draw_game_badge(ui: &mut Ui<'_>, game: &Game, icon: Option<&Bitmap>, selected: bool) {
    if let Some(bmp) = icon {
        ui.image(bmp).size(22, 22);
    } else {
        let t = ui.theme();
        let fg = if selected {
            t.foreground
        } else {
            t.muted_foreground
        };
        ui.text(game_initial(game)).font_bold().text_color(fg);
    }
}

pub(super) fn draw_compact_game_box(
    ui: &mut Ui<'_>,
    game: &Game,
    icon: Option<&Bitmap>,
    selected: bool,
    hovered: bool,
) {
    compact_game_box(ui, game, selected, hovered)
        .children(|ui| draw_game_badge(ui, game, icon, selected));
}

pub(super) fn compact_game_tile(
    ui: &mut Ui<'_>,
    game: &Game,
    icon: Option<&Bitmap>,
    selected: bool,
) -> bool {
    let t = ui.theme();
    let hover_bg = if selected {
        t.muted
    } else {
        t.muted.alpha(0.5)
    };
    let (_, resp) = compact_game_box(ui, game, selected, false)
        .hover(|s| s.bg(hover_bg))
        .active(|s| s.bg(t.muted))
        .children_with_response(|ui| draw_game_badge(ui, game, icon, selected));
    finish_tile(ui, &resp, game_label(game))
}
