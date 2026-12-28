//! Finds a running game and its main window, captures game snapshots for the ROI picker,
//! and lists open windows with previews for the Settings picker. Uses process snapshots,
//! window enumeration, DXGI desktop duplication, and PrintWindow/GDI only; no WGC is used
//! and no handle to any game process with memory/inject permissions is ever opened.

use crate::config::games::Game;
use crate::media::capture;
use std::collections::HashMap;
use std::ffi::c_void;
use std::time::Duration;
use windows::core::{BOOL, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmFlush, DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, SelectObject,
    SetBrushOrgEx, SetStretchBltMode, StretchBlt, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS, HALFTONE, HBITMAP, HDC, HGDIOBJ, SRCCOPY,
};
use windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES;
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::System::Diagnostics::ToolHelp::*;
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Shell::{SHGetFileInfoW, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON};
use windows::Win32::UI::WindowsAndMessaging::*;

const PW_RENDERFULLCONTENT: u32 = 2;
const THUMB_MAX_W: u32 = 240;
const THUMB_MAX_H: u32 = 135;
const ICON_SIZE: i32 = 32;
const MAX_OPEN_WINDOWS: usize = 48;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Found {
    pub game: usize,
    pub pid: u32,
    pub hwnd: isize,
    pub width: i32,
    pub height: i32,
}

/// Non-premultiplied RGBA pixel buffer ready to turn into a UI bitmap.
#[derive(Clone, Debug)]
pub struct RgbaImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// A visible application window discovered for the Discord-style window picker.
#[derive(Clone, Debug)]
pub struct OpenWindow {
    pub title: String,
    pub exe: String,
    pub exe_path: String,
    pub width: i32,
    pub height: i32,
    pub minimized: bool,
    pub thumbnail: Option<RgbaImage>,
    pub icon: Option<RgbaImage>,
}

/// Why capturing a game snapshot for the ROI picker failed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SnapshotError {
    NoExeConfigured,
    ProcessNotRunning,
    NoWindow,
    WindowMinimized,
    CaptureBlocked,
}

struct Search {
    pids: Vec<u32>,
    uwp_host_pids: Vec<u32>,
    min_w: i32,
    min_h: i32,
    best: Option<(i64, HWND, u32, i32, i32)>,
    best_minimized: Option<(i64, HWND, u32, i32, i32)>,
    has_minimized: bool,
}

struct UwpChildPidLookup<'a> {
    wanted: &'a [u32],
    matched_pid: Option<u32>,
}

unsafe extern "system" fn find_matching_uwp_child(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: lparam points to a live UwpChildPidLookup for the duration of EnumChildWindows.
    let state = unsafe { &mut *(lparam.0 as *mut UwpChildPidLookup<'_>) };
    let mut pid = 0;
    // SAFETY: plain window query.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid != 0 && state.wanted.contains(&pid) {
        state.matched_pid = Some(pid);
        return false.into();
    }
    true.into()
}

unsafe extern "system" fn visit(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: lparam is the address of the Search owned by find_window for the duration of EnumWindows.
    let s = unsafe { &mut *(lparam.0 as *mut Search) };
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return true.into();
        }
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let matched_pid = if s.pids.contains(&pid) {
            Some(pid)
        } else if s.uwp_host_pids.contains(&pid) {
            let mut lookup = UwpChildPidLookup {
                wanted: &s.pids,
                matched_pid: None,
            };
            let _ = EnumChildWindows(
                Some(hwnd),
                Some(find_matching_uwp_child),
                LPARAM(&mut lookup as *mut UwpChildPidLookup<'_> as isize),
            );
            lookup.matched_pid
        } else {
            None
        };
        let Some(matched_pid) = matched_pid else {
            return true.into();
        };
        if GetWindow(hwnd, GW_OWNER).is_ok_and(|o| !o.0.is_null()) {
            return true.into(); // owned popups are not the main window
        }
        if IsIconic(hwnd).as_bool() {
            s.has_minimized = true;
            if let Some(r) = normal_rect(hwnd) {
                let (w, h) = (r.right - r.left, r.bottom - r.top);
                let area = w as i64 * h as i64;
                if w >= s.min_w && h >= s.min_h && s.best_minimized.is_none_or(|b| area > b.0) {
                    s.best_minimized = Some((area, hwnd, matched_pid, w, h));
                }
            }
            return true.into();
        }
        if is_cloaked(hwnd) {
            s.has_minimized = true;
            return true.into();
        }
        let mut r = RECT::default();
        let mut client = RECT::default();
        if GetWindowRect(hwnd, &mut r).is_ok() && GetClientRect(hwnd, &mut client).is_ok() {
            let (w, h) = (r.right - r.left, r.bottom - r.top);
            let (cw, ch) = (client.right - client.left, client.bottom - client.top);
            let area = w as i64 * h as i64;
            if w >= s.min_w && h >= s.min_h && cw >= s.min_w && ch >= s.min_h {
                if s.best.is_none_or(|b| area > b.0) {
                    s.best = Some((area, hwnd, matched_pid, w, h));
                }
            } else if w <= 0 || h <= 0 || cw <= 0 || ch <= 0 {
                s.has_minimized = true;
            }
        }
    }
    true.into()
}

/// Match a configured exe pattern against a running process filename (case-insensitive,
/// tolerating omitted `.exe` suffix or an accidentally pasted full path).
pub(crate) fn exe_matches(pattern: &str, proc_exe: &str) -> bool {
    let raw = pattern.trim().trim_matches('"');
    let name = raw.rsplit(['\\', '/']).next().unwrap_or(raw).trim();
    if name.is_empty() {
        return false;
    }
    if name.eq_ignore_ascii_case(proc_exe) {
        return true;
    }
    if !name.contains('.') {
        if let Some(stem) = proc_exe
            .len()
            .checked_sub(4)
            .filter(|&i| proc_exe[i..].eq_ignore_ascii_case(".exe"))
            .map(|i| &proc_exe[..i])
        {
            return name.eq_ignore_ascii_case(stem);
        }
    }
    false
}

fn each_process(mut visit: impl FnMut(&str, u32, u32)) {
    // SAFETY: entry is sized correctly and the snapshot handle is closed.
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return;
        };
        let mut e = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut next = Process32FirstW(snap, &mut e);
        while next.is_ok() {
            let exe = String::from_utf16_lossy(&e.szExeFile);
            visit(
                exe.trim_end_matches('\0'),
                e.th32ProcessID,
                e.th32ParentProcessID,
            );
            next = Process32NextW(snap, &mut e);
        }
        let _ = windows::Win32::Foundation::CloseHandle(snap);
    }
}

fn process_names() -> HashMap<u32, String> {
    let mut map = HashMap::new();
    each_process(|exe, pid, _| {
        if !exe.is_empty() {
            map.insert(pid, exe.to_string());
        }
    });
    map
}

fn process_ids(games: &[Game]) -> Vec<(usize, Vec<u32>)> {
    let wanted: Vec<(usize, &[String])> = games
        .iter()
        .enumerate()
        .filter(|(_, g)| g.enabled)
        .map(|(i, g)| (i, g.exe.as_slice()))
        .collect();
    let mut found: Vec<(usize, Vec<u32>)> = Vec::new();
    each_process(|exe, pid, _| {
        for &(i, names) in &wanted {
            if names.iter().any(|n| exe_matches(n, exe)) {
                match found.iter_mut().find(|f| f.0 == i) {
                    Some(f) => f.1.push(pid),
                    None => found.push((i, vec![pid])),
                }
            }
        }
    });
    found
}

fn matching_procs(exes: &[String]) -> Vec<(u32, u32)> {
    if exes.iter().all(|e| e.trim().is_empty()) {
        return Vec::new();
    }
    let mut procs = Vec::new();
    each_process(|exe, pid, parent| {
        if exes.iter().any(|e| exe_matches(e, exe)) {
            procs.push((pid, parent));
        }
    });
    procs
}

fn uwp_host_pids() -> Vec<u32> {
    let mut hosts = Vec::new();
    each_process(|exe, pid, _| {
        if exe.eq_ignore_ascii_case("ApplicationFrameHost.exe") {
            hosts.push(pid);
        }
    });
    hosts
}

struct WindowSearch {
    visible: Option<(HWND, u32, i32, i32)>,
    minimized: Option<(HWND, u32, i32, i32)>,
    has_minimized: bool,
}

fn search_windows(pids: Vec<u32>, min_w: i32, min_h: i32) -> WindowSearch {
    if pids.is_empty() {
        return WindowSearch {
            visible: None,
            minimized: None,
            has_minimized: false,
        };
    }
    let mut s = Search {
        pids,
        uwp_host_pids: uwp_host_pids(),
        min_w,
        min_h,
        best: None,
        best_minimized: None,
        has_minimized: false,
    };
    // SAFETY: s outlives the synchronous EnumWindows call.
    unsafe {
        let _ = EnumWindows(Some(visit), LPARAM(&mut s as *mut Search as isize));
    }
    WindowSearch {
        visible: s.best.map(|(_, hwnd, pid, w, h)| (hwnd, pid, w, h)),
        minimized: s
            .best_minimized
            .map(|(_, hwnd, pid, w, h)| (hwnd, pid, w, h)),
        has_minimized: s.has_minimized,
    }
}

fn largest_window(pids: Vec<u32>) -> Option<(HWND, u32, i32, i32)> {
    let found = search_windows(pids, 640, 360);
    found.visible.or(found.minimized)
}

/// Root process matching any name in `exes` (parent is not in the matched set), so
/// process-loopback includes child/helper processes that play audio (e.g. Electron/Chromium apps).
pub fn root_pid_for_exes(exes: &[String]) -> Option<u32> {
    let procs = matching_procs(exes);
    let pids: Vec<u32> = procs.iter().map(|p| p.0).collect();
    procs
        .iter()
        .find(|(_, parent)| !pids.contains(parent))
        .or(procs.first())
        .map(|p| p.0)
}

fn rect_overlap_ratio(target: RECT, cover: RECT) -> f32 {
    let tw = (target.right - target.left).max(0) as i64;
    let th = (target.bottom - target.top).max(0) as i64;
    let total = tw * th;
    if total <= 0 {
        return 0.0;
    }
    let ix0 = target.left.max(cover.left);
    let iy0 = target.top.max(cover.top);
    let ix1 = target.right.min(cover.right);
    let iy1 = target.bottom.min(cover.bottom);
    let iw = (ix1 - ix0).max(0) as i64;
    let ih = (iy1 - iy0).max(0) as i64;
    (iw * ih) as f32 / total as f32
}

fn normal_rect(hwnd: HWND) -> Option<RECT> {
    let mut wp = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    // SAFETY: plain window placement query.
    unsafe { GetWindowPlacement(hwnd, &mut wp).ok()? };
    Some(wp.rcNormalPosition)
}

fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    // SAFETY: plain DWM attribute query.
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
    }
}

enum Occlusion {
    /// Only AirClip's own windows (if any) overlap `target` above it in Z-order.
    Clear(Vec<HWND>),
    /// Another application window or desktop shell covers `target`, so DXGI desktop duplication
    /// would capture that window/desktop instead of the game.
    BlockedByOther,
}

/// Inspects visible top-level windows above `target` in Z-order. Returns `BlockedByOther` if any
/// non-AirClip, non-game window covers a meaningful portion of `target` (preventing DXGI from
/// capturing the desktop or another app instead of the game).
fn inspect_occlusion(target: HWND, game_pids: &[u32]) -> Occlusion {
    if is_cloaked(target) {
        return Occlusion::BlockedByOther;
    }
    let mut self_windows = Vec::new();
    // SAFETY: plain Z-order and window attribute queries.
    unsafe {
        let mut target_rect = RECT::default();
        if GetWindowRect(target, &mut target_rect).is_err() {
            return Occlusion::BlockedByOther;
        }
        let my_pid = GetCurrentProcessId();
        let mut cur = target;
        let mut steps = 0;
        while steps < 512 {
            let Ok(prev) = GetWindow(cur, GW_HWNDPREV) else {
                break;
            };
            if prev.0.is_null() || prev == cur {
                break;
            }
            cur = prev;
            steps += 1;
            if !IsWindowVisible(cur).as_bool() || IsIconic(cur).as_bool() || is_cloaked(cur) {
                continue;
            }
            let ex = GetWindowLongW(cur, GWL_EXSTYLE) as u32;
            if (ex & WS_EX_TRANSPARENT.0) != 0 {
                continue;
            }
            // Ignore floating overlays / tool windows (e.g. NVIDIA/Discord/Xbox overlays).
            if (ex & (WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0)) != 0
                && (ex & WS_EX_APPWINDOW.0) == 0
            {
                continue;
            }
            if (ex & WS_EX_LAYERED.0) != 0 {
                let mut alpha = 255u8;
                let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
                if GetLayeredWindowAttributes(cur, None, Some(&mut alpha), Some(&mut flags)).is_ok()
                    && (flags.0 & LWA_ALPHA.0) != 0
                    && alpha < 16
                {
                    continue;
                }
            }
            let mut r = RECT::default();
            if GetWindowRect(cur, &mut r).is_err() {
                continue;
            }
            let overlap = rect_overlap_ratio(target_rect, r);
            if overlap <= 0.05 {
                continue;
            }
            let mut pid = 0;
            GetWindowThreadProcessId(cur, Some(&mut pid));
            if pid == my_pid {
                self_windows.push(cur);
            } else if !game_pids.contains(&pid) && overlap > 0.08 {
                return Occlusion::BlockedByOther;
            }
        }
    }
    Occlusion::Clear(self_windows)
}

/// Temporarily hides AirClip's own Settings windows from DXGI Desktop Duplication while keeping
/// them visible on screen with zero flicker (`WDA_EXCLUDEFROMCAPTURE`, Windows 10 2004+ / 11),
/// then restores `WDA_NONE` on drop.
struct ExcludeSelfGuard {
    hwnds: Vec<HWND>,
}

impl ExcludeSelfGuard {
    fn exclude(windows: &[HWND]) -> Option<Self> {
        if windows.is_empty() {
            return Some(Self { hwnds: Vec::new() });
        }
        let mut excluded = Vec::with_capacity(windows.len());
        // SAFETY: `windows` only contains top-level HWNDs owned by this process.
        unsafe {
            for &hwnd in windows {
                if SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE).is_ok() {
                    excluded.push(hwnd);
                } else {
                    for &done in &excluded {
                        let _ = SetWindowDisplayAffinity(done, WDA_NONE);
                    }
                    return None;
                }
            }
            // Wait two DWM composition frames so DXGI sees the game cleanly behind our Settings UI.
            if DwmFlush().is_err() || DwmFlush().is_err() {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        Some(Self { hwnds: excluded })
    }
}

impl Drop for ExcludeSelfGuard {
    fn drop(&mut self) {
        // SAFETY: restoring normal display affinity on windows we modified above.
        unsafe {
            for &hwnd in &self.hwnds {
                let _ = SetWindowDisplayAffinity(hwnd, WDA_NONE);
            }
        }
    }
}

/// Capture a preview snapshot (up to 1280×720) of a running game matching `exes` using pure DXGI
/// desktop duplication (never WGC) plus `PrintWindow` fallback, with detailed failure diagnostics.
///
/// Prefers the active recording session's un-occluded last frame, then grabs a live DXGI frame
/// (excluding AirClip's own Settings window via `WDA_EXCLUDEFROMCAPTURE` when no other window
/// covers the game), then `PrintWindow`.
pub fn capture_exe_snapshot_detailed(exes: &[String]) -> Result<RgbaImage, SnapshotError> {
    if exes.iter().all(|e| e.trim().is_empty()) {
        return Err(SnapshotError::NoExeConfigured);
    }
    let pids: Vec<u32> = matching_procs(exes).into_iter().map(|p| p.0).collect();
    if pids.is_empty() {
        return Err(SnapshotError::ProcessNotRunning);
    }

    if let Some(img) = capture::snapshot_active_session(&pids, 1280, 720, false) {
        return Ok(img);
    }

    let search = search_windows(pids.clone(), 320, 200);
    if let Some((hwnd, _, width, height)) = search.visible {
        let occlusion = if unsafe { GetForegroundWindow() == hwnd } {
            Occlusion::Clear(Vec::new())
        } else {
            inspect_occlusion(hwnd, &pids)
        };
        if let Occlusion::Clear(self_windows) = occlusion {
            if let Some(_guard) = ExcludeSelfGuard::exclude(&self_windows) {
                if let Some(img) = capture::snapshot_active_session(&pids, 1280, 720, true) {
                    return Ok(img);
                }
                if let Some(img) = capture::capture_window_dxgi(hwnd.0 as isize, 1280, 720) {
                    return Ok(img);
                }
            }
        }
        if let Some(img) = capture_window_image(hwnd, width, height, 1280, 720) {
            return Ok(img);
        }
        return Err(SnapshotError::CaptureBlocked);
    }

    if search.has_minimized {
        Err(SnapshotError::WindowMinimized)
    } else {
        Err(SnapshotError::NoWindow)
    }
}

/// First enabled game (in games.toml order) that is running and has a usable window.
pub fn find(games: &[Game]) -> Option<Found> {
    let mut by_game = process_ids(games);
    by_game.sort_by_key(|g| g.0);
    for (game, pids) in by_game {
        if let Some((hwnd, pid, width, height)) = largest_window(pids) {
            return Some(Found {
                game,
                pid,
                hwnd: hwnd.0 as isize,
                width,
                height,
            });
        }
    }
    None
}

struct UwpLookup<'a> {
    host_pid: u32,
    procs: &'a HashMap<u32, String>,
    found: Option<String>,
}

unsafe extern "system" fn find_uwp_child(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: lparam points to a live UwpLookup for the duration of EnumChildWindows.
    let state = unsafe { &mut *(lparam.0 as *mut UwpLookup<'_>) };
    let mut pid = 0;
    // SAFETY: plain window query.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid != 0 && pid != state.host_pid {
        if let Some(exe) = state.procs.get(&pid) {
            state.found = Some(exe.clone());
            return false.into();
        }
    }
    true.into()
}

struct WindowCandidate {
    hwnd: HWND,
    pid: u32,
    title: String,
    exe: String,
    width: i32,
    height: i32,
    minimized: bool,
}

struct Collect<'a> {
    my_pid: u32,
    shell_hwnd: HWND,
    procs: &'a HashMap<u32, String>,
    out: Vec<WindowCandidate>,
}

unsafe extern "system" fn collect_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: lparam points to Collect for the duration of EnumWindows.
    let c = unsafe { &mut *(lparam.0 as *mut Collect<'_>) };
    if c.out.len() >= MAX_OPEN_WINDOWS {
        return false.into();
    }
    unsafe {
        if hwnd == c.shell_hwnd || !IsWindowVisible(hwnd).as_bool() {
            return true.into();
        }
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == c.my_pid {
            return true.into();
        }
        if GetWindow(hwnd, GW_OWNER).is_ok_and(|o| !o.0.is_null()) {
            return true.into();
        }
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if (ex & (WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0)) != 0 && (ex & WS_EX_APPWINDOW.0) == 0 {
            return true.into();
        }
        if is_cloaked(hwnd) {
            return true.into();
        }

        let mut title_buf = [0u16; 256];
        let title_len = GetWindowTextW(hwnd, &mut title_buf);
        if title_len <= 0 {
            return true.into();
        }
        let title = String::from_utf16_lossy(&title_buf[..title_len as usize])
            .trim()
            .to_string();
        if title.is_empty() {
            return true.into();
        }

        let Some(mut exe) = c.procs.get(&pid).cloned() else {
            return true.into();
        };
        if exe.eq_ignore_ascii_case("ApplicationFrameHost.exe") {
            let mut lookup = UwpLookup {
                host_pid: pid,
                procs: c.procs,
                found: None,
            };
            let _ = EnumChildWindows(
                Some(hwnd),
                Some(find_uwp_child),
                LPARAM(&mut lookup as *mut UwpLookup<'_> as isize),
            );
            match lookup.found {
                Some(child_exe) => exe = child_exe,
                None => return true.into(),
            }
        }

        let minimized = IsIconic(hwnd).as_bool();
        let (width, height) = if minimized {
            normal_rect(hwnd).map_or((0, 0), |r| {
                ((r.right - r.left).max(0), (r.bottom - r.top).max(0))
            })
        } else {
            let mut r = RECT::default();
            if GetWindowRect(hwnd, &mut r).is_err() {
                return true.into();
            }
            let (w, h) = (r.right - r.left, r.bottom - r.top);
            if w < 120 || h < 80 {
                return true.into();
            }
            (w, h)
        };

        c.out.push(WindowCandidate {
            hwnd,
            pid,
            title,
            exe,
            width,
            height,
            minimized,
        });
    }
    true.into()
}

struct DibSurface {
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    width: u32,
    height: u32,
}

impl DibSurface {
    fn new(width: u32, height: u32) -> Option<Self> {
        if width == 0 || height == 0 {
            return None;
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32), // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: creating a memory DC and 32-bit DIB section owned by this struct.
        unsafe {
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                return None;
            }
            let mut raw: *mut c_void = std::ptr::null_mut();
            let Ok(bitmap) = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut raw, None, 0)
            else {
                let _ = DeleteDC(dc);
                return None;
            };
            if bitmap.is_invalid() || raw.is_null() {
                if !bitmap.is_invalid() {
                    let _ = DeleteObject(bitmap.into());
                }
                let _ = DeleteDC(dc);
                return None;
            }
            let old = SelectObject(dc, bitmap.into());
            Some(Self {
                dc,
                bitmap,
                old,
                bits: raw.cast(),
                width,
                height,
            })
        }
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        let len = (self.width as usize) * (self.height as usize) * 4;
        // SAFETY: DIB section owns `width * height * 4` bytes until dropped.
        unsafe { std::slice::from_raw_parts_mut(self.bits, len) }
    }

    fn bytes(&self) -> &[u8] {
        let len = (self.width as usize) * (self.height as usize) * 4;
        // SAFETY: DIB section owns `width * height * 4` bytes until dropped.
        unsafe { std::slice::from_raw_parts(self.bits, len) }
    }
}

impl Drop for DibSurface {
    fn drop(&mut self) {
        // SAFETY: restoring previous bitmap before deleting DIB and DC.
        unsafe {
            let _ = SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

/// Fit `(src_w, src_h)` inside `(max_w, max_h)` while keeping aspect ratio.
pub fn fit_size(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 || max_w == 0 || max_h == 0 {
        return (1, 1);
    }
    let sx = max_w as f32 / src_w as f32;
    let sy = max_h as f32 / src_h as f32;
    let scale = sx.min(sy).min(1.0);
    let w = ((src_w as f32 * scale).round() as u32).clamp(1, max_w);
    let h = ((src_h as f32 * scale).round() as u32).clamp(1, max_h);
    (w, h)
}

fn bgra_to_opaque_rgba(bgra: &[u8]) -> Option<Vec<u8>> {
    let mut rgba = Vec::with_capacity(bgra.len());
    let mut has_signal = false;
    for &[b, g, r, _] in bgra.as_chunks::<4>().0 {
        if r != 0 || g != 0 || b != 0 {
            has_signal = true;
        }
        rgba.extend_from_slice(&[r, g, b, 255]);
    }
    has_signal.then_some(rgba)
}

/// CPU fallback downscale from strided BGRA into tight opaque RGBA (rejects all-black frames).
pub(crate) fn downscale_bgra_to_rgba(
    bgra: &[u8],
    src_w: u32,
    src_h: u32,
    row_pitch: usize,
    dst_w: u32,
    dst_h: u32,
) -> Option<Vec<u8>> {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 || row_pitch < (src_w as usize) * 4 {
        return None;
    }
    let needed = row_pitch.checked_mul(src_h as usize)?;
    if bgra.len() < needed {
        return None;
    }
    let mut rgba = Vec::with_capacity((dst_w as usize) * (dst_h as usize) * 4);
    let mut has_signal = false;
    for dy in 0..dst_h {
        let sy = ((dy as u64 * src_h as u64) / dst_h as u64).min(src_h as u64 - 1) as usize;
        let row = &bgra[sy * row_pitch..];
        for dx in 0..dst_w {
            let sx = ((dx as u64 * src_w as u64) / dst_w as u64).min(src_w as u64 - 1) as usize;
            let off = sx * 4;
            let (b, g, r) = (row[off], row[off + 1], row[off + 2]);
            if r != 0 || g != 0 || b != 0 {
                has_signal = true;
            }
            rgba.extend_from_slice(&[r, g, b, 255]);
        }
    }
    has_signal.then_some(rgba)
}

fn capture_window_image(
    hwnd: HWND,
    src_w: i32,
    src_h: i32,
    max_w: u32,
    max_h: u32,
) -> Option<RgbaImage> {
    if src_w <= 0 || src_h <= 0 {
        return None;
    }
    let (sw, sh) = (src_w as u32, src_h as u32);
    let mut full = DibSurface::new(sw, sh)?;
    let (tw, th) = fit_size(sw, sh, max_w, max_h);
    let dst = DibSurface::new(tw, th)?;

    for flag in [PW_RENDERFULLCONTENT, 0] {
        full.bytes_mut().fill(0);
        // SAFETY: PrintWindow writes into our memory DC without opening any process handle.
        let captured = unsafe { PrintWindow(hwnd, full.dc, PRINT_WINDOW_FLAGS(flag)).as_bool() };
        if !captured {
            continue;
        }
        // SAFETY: both memory DCs and bitmaps are valid for the duration of StretchBlt.
        let blt_ok = unsafe {
            let _ = SetStretchBltMode(dst.dc, HALFTONE);
            let _ = SetBrushOrgEx(dst.dc, 0, 0, None);
            let ok = StretchBlt(
                dst.dc,
                0,
                0,
                tw as i32,
                th as i32,
                Some(full.dc),
                0,
                0,
                src_w,
                src_h,
                SRCCOPY,
            )
            .as_bool();
            let _ = GdiFlush();
            ok
        };
        if !blt_ok {
            continue;
        }
        if let Some(rgba) = bgra_to_opaque_rgba(dst.bytes()) {
            return Some(RgbaImage {
                width: tw,
                height: th,
                rgba,
            });
        }
    }
    None
}

fn window_hicon(hwnd: HWND) -> Option<HICON> {
    let query_msg = |kind: u32| -> Option<HICON> {
        let mut res = 0usize;
        // SAFETY: short timeout with SMTO_ABORTIFHUNG ensures hung windows never stall the UI.
        let ok = unsafe {
            SendMessageTimeoutW(
                hwnd,
                WM_GETICON,
                WPARAM(kind as usize),
                LPARAM(0),
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                40,
                Some(&mut res),
            )
        };
        if ok.0 != 0 && res != 0 {
            Some(HICON(res as *mut c_void))
        } else {
            None
        }
    };
    if let Some(icon) = query_msg(ICON_BIG)
        .or_else(|| query_msg(ICON_SMALL2))
        .or_else(|| query_msg(ICON_SMALL))
    {
        return Some(icon);
    }
    // SAFETY: reading class icons owned by the window class (never destroyed by us).
    let class_icon = unsafe {
        let big = GetClassLongPtrW(hwnd, GCLP_HICON);
        if big != 0 {
            big
        } else {
            GetClassLongPtrW(hwnd, GCLP_HICONSM)
        }
    };
    (class_icon != 0).then_some(HICON(class_icon as *mut c_void))
}

fn hicon_to_rgba(hicon: HICON) -> Option<RgbaImage> {
    let size = ICON_SIZE as u32;
    let mut black = DibSurface::new(size, size)?;
    black.bytes_mut().fill(0);
    // SAFETY: DrawIconEx draws into our DIB surface using a valid HICON.
    unsafe {
        if DrawIconEx(
            black.dc, 0, 0, hicon, ICON_SIZE, ICON_SIZE, 0, None, DI_NORMAL,
        )
        .is_err()
        {
            return None;
        }
        let _ = GdiFlush();
    }
    let src = black.bytes().as_chunks::<4>().0;
    let has_alpha = src.iter().any(|px| px[3] != 0);
    let mut rgba = Vec::with_capacity(black.bytes().len());
    if has_alpha {
        for &[b, g, r, a] in src {
            rgba.extend_from_slice(&[r, g, b, a]);
        }
        return Some(RgbaImage {
            width: size,
            height: size,
            rgba,
        });
    }
    // Legacy icon where GDI cleared alpha: render again on white to recover the exact mask alpha.
    let mut white = DibSurface::new(size, size)?;
    white.bytes_mut().fill(255);
    unsafe {
        if DrawIconEx(
            white.dc, 0, 0, hicon, ICON_SIZE, ICON_SIZE, 0, None, DI_NORMAL,
        )
        .is_err()
        {
            return None;
        }
        let _ = GdiFlush();
    }
    let mut any_visible = false;
    for (bpx, wpx) in src.iter().zip(white.bytes().as_chunks::<4>().0) {
        let diff = wpx[0]
            .saturating_sub(bpx[0])
            .max(wpx[1].saturating_sub(bpx[1]))
            .max(wpx[2].saturating_sub(bpx[2]));
        let alpha = 255u8.saturating_sub(diff);
        if alpha != 0 {
            any_visible = true;
        }
        rgba.extend_from_slice(&[bpx[2], bpx[1], bpx[0], alpha]);
    }
    any_visible.then_some(RgbaImage {
        width: size,
        height: size,
        rgba,
    })
}

fn capture_icon(hwnd: HWND) -> Option<RgbaImage> {
    hicon_to_rgba(window_hicon(hwnd)?)
}

fn process_exe_path(pid: u32) -> Option<String> {
    // SAFETY: limited read-only query; fails cleanly if a protected process denies access.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        ok.then(|| String::from_utf16_lossy(&buf[..len as usize]))
    }
}

fn icon_from_exe(path: &str) -> Option<RgbaImage> {
    let path = path.trim();
    if path.is_empty() || !std::path::Path::new(path).is_file() {
        return None;
    }
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    let mut info = SHFILEINFOW::default();
    // SAFETY: SHGetFileInfoW reads only the file on disk; we destroy the returned HICON below.
    let ok = unsafe {
        SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&mut info),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_LARGEICON,
        )
    };
    if ok == 0 || info.hIcon.is_invalid() {
        return None;
    }
    let img = hicon_to_rgba(info.hIcon);
    unsafe {
        let _ = DestroyIcon(info.hIcon);
    }
    img
}

/// Resolve a game's icon from its saved `icon_exe` path on disk, or fall back to a currently
/// running matching process (returning any newly discovered `.exe` path so it can be remembered).
pub fn resolve_game_icon(icon_exe: &str, exes: &[String]) -> (Option<String>, Option<RgbaImage>) {
    if let Some(img) = icon_from_exe(icon_exe) {
        return (None, Some(img));
    }
    let pids: Vec<u32> = matching_procs(exes).into_iter().map(|p| p.0).collect();
    if pids.is_empty() {
        return (None, None);
    }
    let discovered = pids.iter().find_map(|&pid| process_exe_path(pid));
    let img = discovered
        .as_deref()
        .and_then(icon_from_exe)
        .or_else(|| largest_window(pids).and_then(|(hwnd, _, _, _)| capture_icon(hwnd)));
    (discovered, img)
}

/// Enumerate open desktop application windows with thumbnails and icons (like Discord's picker).
pub fn list_open_windows() -> Vec<OpenWindow> {
    let procs = process_names();
    // SAFETY: plain window/process queries.
    let (my_pid, shell_hwnd) = unsafe { (GetCurrentProcessId(), GetShellWindow()) };
    let mut collect = Collect {
        my_pid,
        shell_hwnd,
        procs: &procs,
        out: Vec::new(),
    };
    // SAFETY: collect outlives the synchronous EnumWindows call.
    unsafe {
        let _ = EnumWindows(
            Some(collect_window),
            LPARAM(&mut collect as *mut Collect<'_> as isize),
        );
    }
    collect
        .out
        .into_iter()
        .map(|w| {
            let thumbnail = if w.minimized {
                None
            } else {
                capture_window_image(w.hwnd, w.width, w.height, THUMB_MAX_W, THUMB_MAX_H)
            };
            let exe_path = process_exe_path(w.pid).unwrap_or_default();
            let icon = capture_icon(w.hwnd).or_else(|| icon_from_exe(&exe_path));
            OpenWindow {
                title: w.title,
                exe: w.exe,
                exe_path,
                width: w.width,
                height: w.height,
                minimized: w.minimized,
                thumbnail,
                icon,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_size_preserves_aspect_without_upscaling() {
        assert_eq!(fit_size(1920, 1080, 240, 135), (240, 135));
        assert_eq!(fit_size(2560, 1080, 240, 135), (240, 101));
        assert_eq!(fit_size(1080, 1920, 240, 135), (76, 135));
        assert_eq!(fit_size(160, 90, 240, 135), (160, 90));
    }

    #[test]
    fn rejects_all_black_thumbnail() {
        assert!(bgra_to_opaque_rgba(&[0u8; 16]).is_none());
        let ok = bgra_to_opaque_rgba(&[10, 20, 30, 0]).unwrap();
        assert_eq!(ok, vec![30, 20, 10, 255]);
    }

    #[test]
    fn exe_matching_handles_case_omitted_suffix_and_paths() {
        assert!(exe_matches("r5apex_dx12.exe", "R5Apex_DX12.EXE"));
        assert!(exe_matches("r5apex_dx12", "r5apex_dx12.exe"));
        assert!(exe_matches(
            r#""C:\Games\Apex\r5apex_dx12.exe""#,
            "r5apex_dx12.exe"
        ));
        assert!(!exe_matches("", "r5apex_dx12.exe"));
        assert!(!exe_matches("r5apex.exe", "r5apex_dx12.exe"));
    }

    #[test]
    fn rect_overlap_ratio_measures_occlusion() {
        let game = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let other_monitor = RECT {
            left: 1920,
            top: 0,
            right: 3840,
            bottom: 1080,
        };
        let half = RECT {
            left: 0,
            top: 0,
            right: 960,
            bottom: 1080,
        };
        assert_eq!(rect_overlap_ratio(game, other_monitor), 0.0);
        assert!((rect_overlap_ratio(game, half) - 0.5).abs() < 0.001);
    }

    #[test]
    fn downscale_bgra_cpu_samples_and_rejects_black() {
        assert!(downscale_bgra_to_rgba(&[0u8; 64], 4, 4, 16, 2, 2).is_none());
        let mut buf = vec![0u8; 4 * 4 * 4];
        for px in buf.as_chunks_mut::<4>().0 {
            *px = [10, 20, 30, 0];
        }
        let rgba = downscale_bgra_to_rgba(&buf, 4, 4, 16, 2, 2).unwrap();
        assert_eq!(rgba.len(), 2 * 2 * 4);
        assert_eq!(&rgba[..4], &[30, 20, 10, 255]);
    }
}
