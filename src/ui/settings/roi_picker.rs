//! Visual drag-to-select ROI picker sheet with screenshot loading, live game snapshot capture,
//! 16:9 screen grid fallback, quick position presets, and drag-to-move / resize handles.

use super::form::{fmt_roi, fmt_rois, parse_opt_roi, parse_rois, split_words, GameForm};
use super::{wake, Editor, ROI_IMAGE, ROI_PICKER};
use crate::detect::match_detect::Roi;
use crate::detect::windows::{self as detect, RgbaImage, SnapshotError};
use cpui::{
    Bitmap, Color, CursorIcon, FileDialog, Font, IconName, Painter, Rect, Response, Side, Sizing,
    Ui,
};
use std::path::Path;
use std::sync::mpsc::{self, Receiver};

const SHEET_WIDTH: f32 = 720.0;

const fn roi(x0: f32, y0: f32, x1: f32, y1: f32) -> Roi {
    Roi { x0, y0, x1, y1 }
}

const PRESETS: &[(&str, Roi)] = &[
    ("左下角（血條）", roi(0.02, 0.82, 0.25, 0.97)),
    ("右下角（技能）", roi(0.75, 0.82, 0.98, 0.97)),
    ("頂部選單", roi(0.20, 0.00, 0.80, 0.14)),
    ("畫面中央", roi(0.20, 0.25, 0.80, 0.75)),
    ("左上角", roi(0.02, 0.02, 0.28, 0.18)),
    ("右上角", roi(0.72, 0.02, 0.98, 0.18)),
];

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum RoiField {
    #[default]
    Health,
    Hud,
    Start,
    Lobby,
    Ignore,
    Spectate,
    End,
}

impl RoiField {
    const ALL: [Self; 7] = [
        Self::Health,
        Self::Hud,
        Self::Start,
        Self::Lobby,
        Self::Ignore,
        Self::Spectate,
        Self::End,
    ];

    fn meta(self) -> (&'static str, &'static str) {
        match self {
            Self::Health => ("血條區域", "血條"),
            Self::Hud => ("輔助 HUD 區域", "HUD"),
            Self::Start => ("開局辨識區域", "開局"),
            Self::Lobby => ("大廳辨識區域", "大廳"),
            Self::Ignore => ("排除辨識區域", "排除"),
            Self::Spectate => ("觀戰辨識區域", "觀戰"),
            Self::End => ("結算辨識區域", "結算"),
        }
    }

    pub fn multi(self) -> bool {
        !matches!(self, Self::Health | Self::Hud)
    }

    fn slot_mut(self, form: &mut GameForm) -> &mut String {
        match self {
            Self::Health => &mut form.health_roi,
            Self::Hud => &mut form.hud_roi,
            Self::Start => &mut form.start_rois,
            Self::Lobby => &mut form.lobby_rois,
            Self::Ignore => &mut form.ignore_rois,
            Self::Spectate => &mut form.spectate_rois,
            Self::End => &mut form.end_rois,
        }
    }

    fn slot(self, form: &GameForm) -> &str {
        match self {
            Self::Health => &form.health_roi,
            Self::Hud => &form.hud_roi,
            Self::Start => &form.start_rois,
            Self::Lobby => &form.lobby_rois,
            Self::Ignore => &form.ignore_rois,
            Self::Spectate => &form.spectate_rois,
            Self::End => &form.end_rois,
        }
    }

    pub fn read(self, form: &GameForm) -> Vec<Roi> {
        let (title, _) = self.meta();
        let text = self.slot(form);
        if self.multi() {
            parse_rois(text, title).unwrap_or_default()
        } else {
            parse_opt_roi(text, title)
                .ok()
                .flatten()
                .into_iter()
                .collect()
        }
    }

    pub fn write(self, form: &mut GameForm, rois: &[Roi]) {
        *self.slot_mut(form) = if self.multi() {
            fmt_rois(rois)
        } else {
            rois.first().copied().map(fmt_roi).unwrap_or_default()
        };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Handle {
    Move,
    Resize {
        left: bool,
        right: bool,
        top: bool,
        bottom: bool,
    },
}

impl Handle {
    fn cursor(self, dragging: bool) -> CursorIcon {
        match self {
            Self::Move if dragging => CursorIcon::Grabbing,
            Self::Move => CursorIcon::Grab,
            Self::Resize {
                left,
                right,
                top,
                bottom,
            } => match (left || right, top || bottom) {
                (true, true) if (left && top) || (right && bottom) => CursorIcon::ResizeNwse,
                (true, true) => CursorIcon::ResizeNesw,
                (true, false) => CursorIcon::ResizeHorizontal,
                (false, true) => CursorIcon::ResizeVertical,
                (false, false) => CursorIcon::Crosshair,
            },
        }
    }
}

#[derive(Clone, Copy)]
enum DragOp {
    Draw {
        start: (f32, f32),
        end: (f32, f32),
    },
    Edit {
        index: usize,
        handle: Handle,
        origin: Roi,
        start: (f32, f32),
    },
}

enum SheetAction {
    Capture,
    ClearBackdrop,
    Preset(Roi),
    ClearRois,
    Remove(usize),
    Apply,
    Close,
}

struct CaptureResult {
    game_id: String,
    exes: Vec<String>,
    silent: bool,
    result: Result<RgbaImage, SnapshotError>,
}

#[derive(Default)]
pub(super) struct RoiPicker {
    open: bool,
    field: RoiField,
    rois: Vec<Roi>,
    drag: Option<DragOp>,
    backdrop: Option<Bitmap>,
    backdrop_game: String,
    avail_w: f32,
    hint: String,
    capture_rx: Option<Receiver<CaptureResult>>,
}

fn snapshot_error_hint(err: SnapshotError, exes: &[String]) -> String {
    match err {
        SnapshotError::NoExeConfigured => {
            "尚未填寫此遊戲的 exe 名稱，請先填入後再擷取，或改用「載入截圖…」。".into()
        }
        SnapshotError::ProcessNotRunning => {
            let list = exes.join(", ");
            format!(
                "找不到執行中的遊戲處理程序（{list}）。請確認遊戲已開啟且上方「exe 名稱」正確。"
            )
        }
        SnapshotError::NoWindow => {
            "偵測到遊戲處理程序正在執行，但尚未出現遊戲視窗；請等遊戲載入完成後再試。".into()
        }
        SnapshotError::WindowMinimized => {
            "遊戲視窗目前為最小化且尚無已擷取畫面。請先切回遊戲畫面一下再回來擷取，或改用「載入截圖…」。"
                .into()
        }
        SnapshotError::CaptureBlocked => {
            "遊戲畫面目前被其他視窗遮擋或無法直接擷取。請先切回遊戲畫面一下再回來擷取，或改用「載入截圖…」。"
                .into()
        }
    }
}

impl RoiPicker {
    fn apply_roi(&mut self, roi: Roi) {
        if !self.field.multi() {
            self.rois.clear();
        }
        self.rois.push(roi);
    }

    pub(super) fn cancel_capture(&mut self) {
        self.capture_rx = None;
    }

    fn start_capture(&mut self, game_id: String, exes: Vec<String>, silent: bool) {
        self.cancel_capture();
        if !silent {
            self.hint.clear();
        }
        let (tx, rx) = mpsc::channel();
        self.capture_rx = Some(rx);
        let spawned = std::thread::Builder::new()
            .name("roi-capture".into())
            .spawn(move || {
                let result = detect::capture_exe_snapshot_detailed(&exes);
                let _ = tx.send(CaptureResult {
                    game_id,
                    exes,
                    silent,
                    result,
                });
                wake();
            });
        if spawned.is_err() {
            self.capture_rx = None;
            if !silent {
                self.hint = "無法啟動擷取執行緒，請稍後再試或改用「載入截圖…」。".into();
            }
        }
    }

    pub(super) fn poll(&mut self) {
        let Some(rx) = &self.capture_rx else {
            return;
        };
        if let Ok(done) = rx.try_recv() {
            self.capture_rx = None;
            match done.result {
                Ok(img) => {
                    if let Some(bmp) = Bitmap::from_rgba(img.width, img.height, img.rgba) {
                        self.backdrop = Some(bmp);
                        self.backdrop_game = done.game_id;
                        self.hint.clear();
                    } else if !done.silent {
                        self.hint = "擷取到的畫面格式異常，請再試一次或改用「載入截圖…」。".into();
                    }
                }
                Err(err) => {
                    if !done.silent {
                        self.hint = snapshot_error_hint(err, &done.exes);
                    }
                }
            }
        }
    }

    fn close(&mut self, ui: &mut Ui<'_>) {
        self.cancel_capture();
        self.open = false;
        self.drag = None;
        ui.close_dialog(ROI_PICKER);
    }

    fn handle_pointer(&mut self, ui: &mut Ui<'_>, resp: Response) {
        let rect = resp.rect();
        let local_ptr = (rect.w > 0.0 && rect.h > 0.0)
            .then(|| ui.pointer().map(|(px, py)| (px - rect.x, py - rect.y)))
            .flatten();
        let norm_ptr = local_ptr
            .map(|(lx, ly)| ((lx / rect.w).clamp(0.0, 1.0), (ly / rect.h).clamp(0.0, 1.0)));

        if resp.hovered() || resp.pressed() {
            let cursor = match self.drag {
                Some(DragOp::Edit { handle, .. }) => handle.cursor(true),
                Some(DragOp::Draw { .. }) => CursorIcon::Crosshair,
                None => local_ptr
                    .and_then(|(lx, ly)| hit_test_roi(&self.rois, lx, ly, rect.w, rect.h))
                    .map_or(CursorIcon::Crosshair, |(_, h)| h.cursor(false)),
            };
            ui.set_cursor(cursor);
        }

        if resp.pressed() {
            if let (Some((lx, ly)), Some(pt)) = (local_ptr, norm_ptr) {
                match &mut self.drag {
                    Some(DragOp::Draw { end, .. }) => *end = pt,
                    Some(DragOp::Edit {
                        index,
                        handle,
                        origin,
                        start,
                    }) => {
                        if let Some(slot) = self.rois.get_mut(*index) {
                            *slot = apply_roi_edit(*origin, *handle, *start, pt);
                        }
                    }
                    None => {
                        self.drag = Some(match hit_test_roi(&self.rois, lx, ly, rect.w, rect.h) {
                            Some((index, handle)) => DragOp::Edit {
                                index,
                                handle,
                                origin: self.rois[index],
                                start: pt,
                            },
                            None => DragOp::Draw { start: pt, end: pt },
                        });
                    }
                }
            }
        } else if let Some(DragOp::Draw { start, end }) = self.drag.take() {
            if let Some(roi) = drag_to_roi(start, norm_ptr.unwrap_or(end)) {
                self.apply_roi(roi);
            }
        }
    }
}

fn round2(v: f32) -> f32 {
    (v.clamp(0.0, 1.0) * 100.0).round() / 100.0
}

fn roi_rect(r: Roi, w: f32, h: f32) -> Rect {
    Rect::new(r.x0 * w, r.y0 * h, (r.x1 - r.x0) * w, (r.y1 - r.y0) * h)
}

fn axis_hit(p: f32, a: f32, b: f32, tol: f32) -> (bool, bool) {
    let (da, db) = ((p - a).abs(), (p - b).abs());
    match (da <= tol, db <= tol) {
        (true, true) => (da <= db, da > db),
        pair => pair,
    }
}

fn resize_axis(a: f32, b: f32, delta: f32, drag_a: bool, drag_b: bool) -> (f32, f32) {
    const MIN_SIZE: f32 = 0.02;
    let na = if drag_a {
        round2((a + delta).clamp(0.0, (b - MIN_SIZE).max(0.0)))
    } else {
        a
    };
    let nb = if drag_b {
        round2((b + delta).clamp((a + MIN_SIZE).min(1.0), 1.0))
    } else {
        b
    };
    (na, nb)
}

/// Convert two normalized drag endpoints (`0.0..=1.0`) into a clean 2-decimal `Roi`.
/// Returns `None` for tiny accidental clicks smaller than 1% on either axis.
pub(super) fn drag_to_roi(a: (f32, f32), b: (f32, f32)) -> Option<Roi> {
    let (x0, x1) = (round2(a.0.min(b.0)), round2(a.0.max(b.0)));
    let (y0, y1) = (round2(a.1.min(b.1)), round2(a.1.max(b.1)));
    (x1 - x0 >= 0.01 && y1 - y0 >= 0.01).then_some(roi(x0, y0, x1, y1))
}

/// Hit-test a local canvas point against existing ROIs (edges/corners first, then interior).
pub(super) fn hit_test_roi(
    rois: &[Roi],
    px: f32,
    py: f32,
    w: f32,
    h: f32,
) -> Option<(usize, Handle)> {
    const HIT: f32 = 7.0;
    for (i, r) in rois.iter().enumerate().rev() {
        let b = roi_rect(*r, w, h);
        let (rx, by) = (b.x + b.w, b.y + b.h);
        if px < b.x - HIT || px > rx + HIT || py < b.y - HIT || py > by + HIT {
            continue;
        }
        let (left, right) = axis_hit(px, b.x, rx, HIT);
        let (top, bottom) = axis_hit(py, b.y, by, HIT);
        if left || right || top || bottom {
            return Some((
                i,
                Handle::Resize {
                    left,
                    right,
                    top,
                    bottom,
                },
            ));
        }
        if px >= b.x && px <= rx && py >= b.y && py <= by {
            return Some((i, Handle::Move));
        }
    }
    None
}

/// Apply a live move or edge/corner resize to `origin`, clamping within `0.0..=1.0`.
pub(super) fn apply_roi_edit(
    origin: Roi,
    handle: Handle,
    start: (f32, f32),
    now: (f32, f32),
) -> Roi {
    let (dx, dy) = (now.0 - start.0, now.1 - start.1);
    match handle {
        Handle::Move => {
            let (bw, bh) = (origin.x1 - origin.x0, origin.y1 - origin.y0);
            let x0 = round2((origin.x0 + dx).clamp(0.0, (1.0 - bw).max(0.0)));
            let y0 = round2((origin.y0 + dy).clamp(0.0, (1.0 - bh).max(0.0)));
            roi(x0, y0, round2(x0 + bw), round2(y0 + bh))
        }
        Handle::Resize {
            left,
            right,
            top,
            bottom,
        } => {
            let (x0, x1) = resize_axis(origin.x0, origin.x1, dx, left, right);
            let (y0, y1) = resize_axis(origin.y0, origin.y1, dy, top, bottom);
            roi(x0, y0, x1, y1)
        }
    }
}

fn fmt_pct(r: Roi) -> String {
    format!(
        "左 {:.0}%–{:.0}% · 上 {:.0}%–{:.0}%",
        r.x0 * 100.0,
        r.x1 * 100.0,
        r.y0 * 100.0,
        r.y1 * 100.0
    )
}

fn decode_with_wic(bytes: &[u8]) -> windows::core::Result<Bitmap> {
    use windows::Graphics::Imaging::{
        BitmapAlphaMode, BitmapDecoder, BitmapPixelFormat, BitmapTransform, ColorManagementMode,
        ExifOrientationMode,
    };
    use windows::Storage::Streams::{DataWriter, InMemoryRandomAccessStream};

    let stream = InMemoryRandomAccessStream::new()?;
    let writer = DataWriter::CreateDataWriter(&stream)?;
    writer.WriteBytes(bytes)?;
    writer.StoreAsync()?.join()?;
    let _ = writer.DetachStream()?;
    stream.Seek(0)?;

    let decoder = BitmapDecoder::CreateAsync(&stream)?.join()?;
    let (tw, th) = detect::fit_size(decoder.PixelWidth()?, decoder.PixelHeight()?, 1280, 720);
    let transform = BitmapTransform::new()?;
    transform.SetScaledWidth(tw)?;
    transform.SetScaledHeight(th)?;
    let data = decoder
        .GetPixelDataTransformedAsync(
            BitmapPixelFormat::Rgba8,
            BitmapAlphaMode::Straight,
            &transform,
            ExifOrientationMode::IgnoreExifOrientation,
            ColorManagementMode::DoNotColorManage,
        )?
        .join()?;
    Bitmap::from_rgba(tw, th, data.DetachPixelData()?.to_vec()).ok_or_else(|| {
        windows::core::Error::new(
            windows::Win32::Foundation::E_FAIL,
            "decoded pixel buffer size mismatch",
        )
    })
}

fn load_bitmap(path: &Path) -> Result<Bitmap, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("無法讀取圖片：{e}"))?;
    Bitmap::from_png(&bytes).or_else(|_| {
        decode_with_wic(&bytes)
            .map_err(|_| "不支援的圖片格式或圖片已損毀（支援 PNG / JPG / BMP / WebP）".into())
    })
}

fn draw_box(
    p: &mut Painter<'_>,
    r: Rect,
    stroke: Color,
    fill: Color,
    border: f32,
    label: &str,
    handles: bool,
) {
    if r.w <= 0.0 || r.h <= 0.0 {
        return;
    }
    p.rect(r, fill);
    for edge in [
        Rect::new(r.x, r.y, r.w, border),
        Rect::new(r.x, (r.y + r.h - border).max(r.y), r.w, border),
        Rect::new(r.x, r.y, border, r.h),
        Rect::new((r.x + r.w - border).max(r.x), r.y, border, r.h),
    ] {
        p.rect(edge, stroke);
    }
    if handles {
        for (cx, cy) in [
            (r.x, r.y),
            (r.x + r.w, r.y),
            (r.x, r.y + r.h),
            (r.x + r.w, r.y + r.h),
        ] {
            p.rect(Rect::new(cx - 3.0, cy - 3.0, 6.0, 6.0), stroke);
            p.rect(
                Rect::new(cx - 2.0, cy - 2.0, 4.0, 4.0),
                Color::hex(0xffffff),
            );
        }
    }
    if !label.is_empty() {
        let font = Font::ui(11.0).bold();
        let (cw, ch) = p.size();
        let (tag_w, tag_h) = (p.measure(font, label) + 10.0, 18.0);
        let tx = r.x.clamp(2.0, (cw - tag_w - 2.0).max(2.0));
        let ty = if r.y >= tag_h + 2.0 {
            r.y - tag_h - 2.0
        } else {
            (r.y + 3.0).min((ch - tag_h - 2.0).max(2.0))
        };
        p.rounded(
            Rect::new(tx, ty, tag_w, tag_h),
            4.0,
            Color::hex(0x0f1116).alpha(0.84),
        );
        p.text(font, (tx + 5.0, ty + 2.0), label, Color::hex(0xffffff));
    }
}

fn paint_canvas(
    p: &mut Painter<'_>,
    has_backdrop: bool,
    multi: bool,
    others: &[(&str, Roi)],
    rois: &[Roi],
    drag_preview: Option<Roi>,
) {
    let (w, h) = p.size();
    let grid = Color::hex(0xffffff).alpha(if has_backdrop { 0.14 } else { 0.09 });
    for step in 1..10 {
        let frac = step as f32 / 10.0;
        let thick = if step == 5 { 1.2 } else { 0.8 };
        p.line((w * frac, 0.0), (w * frac, h), thick, grid);
        p.line((0.0, h * frac), (w, h * frac), thick, grid);
    }
    if !has_backdrop {
        let (font, muted) = (Font::ui(12.0), p.theme().muted_foreground);
        p.text(
            font,
            (10.0, 8.0),
            "16:9 畫面參考網格（可載入遊戲截圖對齊）",
            muted,
        );
        p.text(font, (10.0, h - 24.0), "左下 (0.0, 1.0)", muted);
    }
    let other_color = Color::hex(0xb4bed2);
    for &(lbl, r) in others {
        draw_box(
            p,
            roi_rect(r, w, h),
            other_color.alpha(0.5),
            other_color.alpha(0.10),
            1.0,
            lbl,
            false,
        );
    }
    let accent = p.theme().accent;
    for (i, &r) in rois.iter().enumerate() {
        let lbl = if multi {
            format!("#{}  {}", i + 1, fmt_roi(r))
        } else {
            fmt_roi(r)
        };
        draw_box(
            p,
            roi_rect(r, w, h),
            accent,
            accent.alpha(0.24),
            2.0,
            &lbl,
            true,
        );
    }
    if let Some(r) = drag_preview {
        let live = Color::hex(0x38bdf8);
        draw_box(
            p,
            roi_rect(r, w, h),
            live,
            live.alpha(0.26),
            2.0,
            &fmt_roi(r),
            false,
        );
    }
}

impl Editor {
    fn selected_game_id(&self) -> String {
        self.draft
            .games
            .get(self.selected)
            .map(|g| g.id.clone())
            .unwrap_or_default()
    }

    pub(super) fn open_roi_picker(&mut self, ui: &mut Ui<'_>, field: RoiField) {
        let game_id = self.selected_game_id();
        if self.roi_picker.backdrop_game != game_id {
            self.roi_picker.backdrop = None;
            self.roi_picker.backdrop_game = game_id.clone();
        }
        self.roi_picker.open = true;
        self.roi_picker.field = field;
        self.roi_picker.rois = field.read(&self.form);
        self.roi_picker.drag = None;
        self.roi_picker.hint.clear();
        if self.roi_picker.backdrop.is_none() {
            let exes = split_words(&self.form.exe);
            if !exes.is_empty() {
                self.roi_picker.start_capture(game_id, exes, true);
            }
        }
        ui.open_dialog(ROI_PICKER);
    }

    pub(super) fn draw_roi_picker(&mut self, ui: &mut Ui<'_>) {
        if !self.roi_picker.open {
            return;
        }
        if let Some([path]) = ui.file_dialog_result(ROI_IMAGE) {
            match load_bitmap(path) {
                Ok(bmp) => {
                    self.roi_picker.cancel_capture();
                    self.roi_picker.backdrop = Some(bmp);
                    self.roi_picker.backdrop_game = self.selected_game_id();
                    self.roi_picker.hint.clear();
                }
                Err(msg) => self.roi_picker.hint = msg,
            }
        }

        let field = self.roi_picker.field;
        let (field_title, _) = field.meta();
        let title = if field.multi() {
            format!("框選「{field_title}」（可框選多組）")
        } else {
            format!("框選「{field_title}」")
        };
        let others: Vec<(&'static str, Roi)> = RoiField::ALL
            .into_iter()
            .filter(|&f| f != field)
            .flat_map(|f| {
                let (_, short) = f.meta();
                f.read(&self.form).into_iter().map(move |r| (short, r))
            })
            .collect();

        let mut action: Option<SheetAction> = None;

        ui.sheet(ROI_PICKER)
            .title(&title)
            .description(
                "在下方畫面拖曳滑鼠即可框選區域，座標會自動換算為 0~1 比例（支援任意解析度）。",
            )
            .side(Side::Right)
            .size(SHEET_WIDTH)
            .children(|ui| {
                ui.scroll().w_fill().fill().gap(12).children(|ui| {
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        if ui
                            .button("載入截圖…")
                            .outline()
                            .icon(IconName::Image)
                            .clicked()
                        {
                            ui.show_file_dialog(
                                ROI_IMAGE,
                                FileDialog::open_file()
                                    .title("選擇遊戲截圖作為參考底圖")
                                    .filter("圖片檔案", &["png", "jpg", "jpeg", "bmp", "webp"]),
                            );
                        }
                        let capturing = self.roi_picker.capture_rx.is_some();
                        let capture_label = if capturing {
                            "擷取中…"
                        } else {
                            "擷取遊戲畫面"
                        };
                        if ui
                            .button(capture_label)
                            .outline()
                            .icon(IconName::Camera)
                            .disabled(capturing)
                            .clicked()
                        {
                            action = Some(SheetAction::Capture);
                        }
                        if self.roi_picker.backdrop.is_some()
                            && ui.button("清除底圖").ghost().clicked()
                        {
                            action = Some(SheetAction::ClearBackdrop);
                        }
                    });

                    if !self.roi_picker.hint.is_empty() {
                        ui.alert(&self.roi_picker.hint).warning();
                    }

                    let t = ui.theme();
                    let fallback_w =
                        ((ui.window_size().0 - 48.0).min(SHEET_WIDTH) - t.spacing * 5.0).max(320.0);
                    let avail_w = if self.roi_picker.avail_w > 1.0 {
                        self.roi_picker.avail_w
                    } else {
                        fallback_w
                    };
                    let max_h = (avail_w * 9.0 / 16.0).round();
                    let (w_sizing, ch) = match &self.roi_picker.backdrop {
                        Some(bmp) => {
                            let (bw, bh) = bmp.size();
                            let aspect = bw as f32 / bh.max(1) as f32;
                            if avail_w / aspect <= max_h + 1.0 {
                                (Sizing::FILL, (avail_w / aspect).round().max(120.0))
                            } else {
                                (Sizing::Fixed((max_h * aspect).round()), max_h)
                            }
                        }
                        None => (Sizing::FILL, max_h),
                    };
                    let drag_preview = match self.roi_picker.drag {
                        Some(DragOp::Draw { start, end }) => drag_to_roi(start, end),
                        _ => None,
                    };
                    let (canvas_resp, host_resp) = ui
                        .column()
                        .w_fill()
                        .items_center()
                        .children_with_response(|ui| {
                            ui.stack()
                                .w(w_sizing)
                                .h(ch)
                                .rounded_md()
                                .overflow_hidden()
                                .bg(t.muted)
                                .border(1, t.border_strong)
                                .children(|ui| {
                                    if let Some(bmp) = &self.roi_picker.backdrop {
                                        ui.image(bmp).size(w_sizing, ch);
                                    }
                                    ui.canvas(w_sizing, ch).track_pointer().paint(|p| {
                                        paint_canvas(
                                            p,
                                            self.roi_picker.backdrop.is_some(),
                                            field.multi(),
                                            &others,
                                            &self.roi_picker.rois,
                                            drag_preview,
                                        );
                                    })
                                })
                        });
                    if host_resp.rect().w > 1.0 {
                        self.roi_picker.avail_w = host_resp.rect().w;
                    }
                    self.roi_picker.handle_pointer(ui, canvas_resp);

                    ui.column().w_fill().gap(6).children(|ui| {
                        ui.text("快速位置預設").text_sm().muted();
                        ui.flow().w_fill().gap(6).children(|ui| {
                            for &(label, preset) in PRESETS {
                                if ui.button(label).outline().small().clicked() {
                                    action = Some(SheetAction::Preset(preset));
                                }
                            }
                            if !self.roi_picker.rois.is_empty()
                                && ui.button("清空（全畫面）").ghost().small().clicked()
                            {
                                action = Some(SheetAction::ClearRois);
                            }
                        });
                    });

                    ui.column().w_fill().gap(6).children(|ui| {
                        ui.text("已選區域").text_sm().muted();
                        if self.roi_picker.rois.is_empty() {
                            ui.text("未指定區域（將掃描全畫面，或於上方拖曳框選）。")
                                .muted()
                                .text_sm();
                        } else {
                            for (i, &r) in self.roi_picker.rois.iter().enumerate() {
                                ui.row()
                                    .w_fill()
                                    .px(10)
                                    .py(6)
                                    .gap(8)
                                    .items_center()
                                    .rounded_md()
                                    .bg_surface()
                                    .bordered()
                                    .children(|ui| {
                                        if field.multi() {
                                            ui.text(format!("#{}", i + 1))
                                                .font_semibold()
                                                .text_sm();
                                        }
                                        ui.text(fmt_pct(r)).text_sm();
                                        ui.text(format!("({})", fmt_roi(r)))
                                            .text_sm()
                                            .muted()
                                            .mono();
                                        ui.spacer();
                                        if ui
                                            .button("移除此區域")
                                            .icon(IconName::Close)
                                            .icon_only()
                                            .tooltip("移除此區域")
                                            .ghost()
                                            .small()
                                            .clicked()
                                        {
                                            action = Some(SheetAction::Remove(i));
                                        }
                                    });
                            }
                        }
                    });
                });

                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    let hint = if field.multi() {
                        "拖曳空白處新增、拖曳方框移動、拖曳邊角縮放"
                    } else {
                        "拖曳方框可移動、拖曳邊角可縮放、拖曳空白處重新框選"
                    };
                    ui.text(hint).muted().text_sm();
                    ui.spacer();
                    if ui.button("取消").outline().clicked() {
                        action = Some(SheetAction::Close);
                    }
                    if ui.button("套用").primary().clicked() {
                        action = Some(SheetAction::Apply);
                    }
                });
            });

        match action {
            Some(SheetAction::Capture) => {
                let exes = split_words(&self.form.exe);
                let game_id = self.selected_game_id();
                self.roi_picker.start_capture(game_id, exes, false);
            }
            Some(SheetAction::ClearBackdrop) => {
                self.roi_picker.backdrop = None;
                self.roi_picker.hint.clear();
            }
            Some(SheetAction::Preset(preset)) => self.roi_picker.apply_roi(preset),
            Some(SheetAction::ClearRois) => self.roi_picker.rois.clear(),
            Some(SheetAction::Remove(idx)) if idx < self.roi_picker.rois.len() => {
                self.roi_picker.rois.remove(idx);
            }
            Some(SheetAction::Apply) => {
                field.write(&mut self.form, &self.roi_picker.rois);
                self.roi_picker.close(ui);
            }
            Some(SheetAction::Close) => self.roi_picker.close(ui),
            _ if ui.dialog_dismissed(ROI_PICKER) => self.roi_picker.close(ui),
            _ => {}
        }
    }
}
