//! Finds a running game and its main window. Uses a process snapshot and window enumeration only;
//! no handle to the game process is ever opened.

use crate::games::Game;
use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::System::Diagnostics::ToolHelp::*;
use windows::Win32::UI::WindowsAndMessaging::*;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Found {
    pub game: usize,
    pub pid: u32,
    pub hwnd: isize,
    pub width: i32,
    pub height: i32,
}

struct Search {
    pids: Vec<u32>,
    best: Option<(i64, HWND, i32, i32)>,
}

unsafe extern "system" fn visit(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: lparam is the address of the Search owned by find_window for the duration of EnumWindows.
    let s = unsafe { &mut *(lparam.0 as *mut Search) };
    unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if !s.pids.contains(&pid) || !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return true.into();
        }
        if GetWindow(hwnd, GW_OWNER).is_ok_and(|o| !o.0.is_null()) {
            return true.into(); // owned popups are not the main window
        }
        let mut r = RECT::default();
        if GetWindowRect(hwnd, &mut r).is_ok() {
            let (w, h) = (r.right - r.left, r.bottom - r.top);
            let area = w as i64 * h as i64;
            if w >= 640 && h >= 360 && s.best.is_none_or(|b| area > b.0) {
                s.best = Some((area, hwnd, w, h));
            }
        }
    }
    true.into()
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
                &exe.trim_end_matches('\0').to_lowercase(),
                e.th32ProcessID,
                e.th32ParentProcessID,
            );
            next = Process32NextW(snap, &mut e);
        }
        let _ = windows::Win32::Foundation::CloseHandle(snap);
    }
}

fn process_ids(games: &[Game]) -> Vec<(usize, Vec<u32>)> {
    let wanted: Vec<(usize, Vec<String>)> = games
        .iter()
        .enumerate()
        .filter(|(_, g)| g.enabled)
        .map(|(i, g)| (i, g.exe.iter().map(|e| e.to_lowercase()).collect()))
        .collect();
    let mut found: Vec<(usize, Vec<u32>)> = Vec::new();
    each_process(|exe, pid, _| {
        for (i, names) in &wanted {
            if names.iter().any(|n| n == exe) {
                match found.iter_mut().find(|f| f.0 == *i) {
                    Some(f) => f.1.push(pid),
                    None => found.push((*i, vec![pid])),
                }
            }
        }
    });
    found
}

/// Root Discord process (parent is not Discord), so process-loopback can include the helper that plays voice.
pub fn discord_pid() -> Option<u32> {
    const EXES: [&str; 4] = [
        "discord.exe",
        "discordptb.exe",
        "discordcanary.exe",
        "discorddevelopment.exe",
    ];
    let mut procs = Vec::new();
    each_process(|exe, pid, parent| {
        if EXES.contains(&exe) {
            procs.push((pid, parent));
        }
    });
    let pids: Vec<u32> = procs.iter().map(|p| p.0).collect();
    procs
        .iter()
        .find(|(_, parent)| !pids.contains(parent))
        .or(procs.first())
        .map(|p| p.0)
}

/// First enabled game (in games.toml order) that is running and has a usable window.
pub fn find(games: &[Game]) -> Option<Found> {
    let mut by_game = process_ids(games);
    by_game.sort_by_key(|g| g.0);
    for (game, pids) in by_game {
        let mut s = Search {
            pids: pids.clone(),
            best: None,
        };
        // SAFETY: s outlives the synchronous EnumWindows call.
        unsafe {
            let _ = EnumWindows(Some(visit), LPARAM(&mut s as *mut Search as isize));
        }
        if let Some((_, hwnd, width, height)) = s.best {
            let mut pid = 0;
            // SAFETY: plain query.
            unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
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
