//! Tray UI: a tray icon (state colour + tooltip), a right-click menu and balloon notifications.
//! A hidden top-level window receives the tray, hotkey and timer messages on the tray thread.

use crate::app::{self, App, Flow, State};
use crate::platform::util::log;
use std::cell::RefCell;
use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

pub const WM_TRAY: u32 = WM_APP + 1;
pub const WM_SAVED: u32 = WM_APP + 2;
pub const WM_SETTINGS: u32 = WM_APP + 3;
const ID_SAVE: usize = 1001;
const ID_PAUSE: usize = 1002;
const ID_OPEN: usize = 1003;
const ID_RELOAD: usize = 1004;
const ID_LOG: usize = 1005;
const ID_QUIT: usize = 1006;
const ID_SETTINGS: usize = 1007;
const ICON_UID: u32 = 1;
const CLICK_TIMER: usize = 2;

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static ICONS: RefCell<Vec<(State, HICON)>> = const { RefCell::new(Vec::new()) };
    static LAST: RefCell<(State, String)> = const { RefCell::new((State::Waiting, String::new())) };
    static TASKBAR_CREATED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn copy_wide(dst: &mut [u16], s: &str) {
    let n = dst.len() - 1;
    for (d, c) in dst.iter_mut().zip(s.encode_utf16().take(n)) {
        *d = c;
    }
}

/// Runtime-drawn 32x32 round icon in the state's colour; no resource file needed.
fn make_icon(rgb: (u8, u8, u8)) -> HICON {
    let mut px = vec![0u8; 32 * 32 * 4];
    for y in 0..32 {
        for x in 0..32 {
            let (dx, dy) = (x as f32 - 15.5, y as f32 - 15.5);
            let r = (dx * dx + dy * dy).sqrt();
            let (b, g, rr, a) = if r <= 12.5 {
                (rgb.2, rgb.1, rgb.0, 255)
            } else if r <= 15.0 {
                (40, 40, 40, 255)
            } else {
                (0, 0, 0, 0)
            };
            let i = (y * 32 + x) * 4;
            px[i..i + 4].copy_from_slice(&[b, g, rr, a]);
        }
    }
    let mask = [0u8; 32 * 4];
    // SAFETY: bitmaps are created from valid buffers, copied by CreateIconIndirect, then deleted.
    unsafe {
        let color = CreateBitmap(32, 32, 1, 32, Some(px.as_ptr().cast()));
        let mono = CreateBitmap(32, 32, 1, 1, Some(mask.as_ptr().cast()));
        let info = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mono,
            hbmColor: color,
        };
        let icon = CreateIconIndirect(&info).unwrap_or_default();
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mono.into());
        icon
    }
}

fn icon_for(state: State) -> HICON {
    ICONS.with(|c| {
        let mut c = c.borrow_mut();
        if c.is_empty() {
            for (st, rgb) in [
                (State::Waiting, (144, 144, 144)),
                (State::Recording, (224, 48, 48)),
                (State::WaitingMatch, (240, 160, 32)),
                (State::RecordingMatch, (224, 48, 48)),
                (State::NoFrames, (240, 160, 32)),
                (State::Paused, (64, 128, 224)),
            ] {
                c.push((st, make_icon(rgb)));
            }
        }
        c.iter()
            .find(|i| i.0 == state)
            .map(|i| i.1)
            .unwrap_or_default()
    })
}

fn nid(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: ICON_UID,
        ..Default::default()
    }
}

fn add_icon(hwnd: HWND, state: State, tip: &str) {
    let mut d = nid(hwnd);
    d.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    d.uCallbackMessage = WM_TRAY;
    d.hIcon = icon_for(state);
    copy_wide(&mut d.szTip, &format!("AirClip: {tip}"));
    // SAFETY: d is fully initialised.
    unsafe {
        let _ = Shell_NotifyIconW(NIM_ADD, &d);
    }
}

pub fn set_status(hwnd: HWND, state: State, tip: &str) {
    LAST.with(|l| *l.borrow_mut() = (state, tip.to_string()));
    let mut d = nid(hwnd);
    d.uFlags = NIF_ICON | NIF_TIP;
    d.hIcon = icon_for(state);
    copy_wide(&mut d.szTip, &format!("AirClip: {tip}"));
    // SAFETY: d is fully initialised.
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &d);
    }
}

pub fn balloon(hwnd: HWND, title: &str, text: &str) {
    let mut d = nid(hwnd);
    d.uFlags = NIF_INFO;
    d.dwInfoFlags = NIIF_INFO | NIIF_NOSOUND;
    copy_wide(&mut d.szInfoTitle, title);
    copy_wide(&mut d.szInfo, text);
    // SAFETY: d is fully initialised.
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &d);
    }
}

/// Run `f` on the app unless it is already borrowed (a message arriving while a handler runs).
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|c| c.try_borrow_mut().ok().and_then(|mut b| b.as_mut().map(f)))
}

fn finish(flow: Option<Flow>) {
    if matches!(flow, Some(Flow::Quit)) {
        // SAFETY: ends this thread's message loop.
        unsafe { PostQuitMessage(0) };
    }
}

fn run_command(id: usize) {
    if id == ID_QUIT {
        finish(Some(Flow::Quit));
        return;
    }
    with_app(|a| match id {
        ID_SAVE => a.save(),
        ID_PAUSE => a.toggle_pause(),
        ID_OPEN => a.open_clips(),
        ID_SETTINGS => a.open_settings(),
        ID_RELOAD => a.reload(),
        ID_LOG => a.save_log(),
        _ => {}
    });
}

fn show_menu(hwnd: HWND) {
    let Some((status, can_save, paused, key)) =
        with_app(|a| (a.status_text(), a.can_save(), a.is_paused(), a.save_key()))
    else {
        return;
    };
    // SAFETY: standard popup menu; the menu is destroyed before returning and no App borrow is held,
    // because TrackPopupMenu runs its own message loop (timers keep firing meanwhile).
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let add = |flags: MENU_ITEM_FLAGS, id: usize, text: &str| {
            let t = wide(text);
            let _ = AppendMenuW(menu, flags, id, PCWSTR(t.as_ptr()));
        };
        add(MF_STRING | MF_GRAYED, 0, &status);
        add(MF_SEPARATOR, 0, "");
        add(
            if can_save {
                MF_STRING
            } else {
                MF_STRING | MF_GRAYED
            },
            ID_SAVE,
            &format!("立即儲存片段  (F{key})"),
        );
        add(
            MF_STRING,
            ID_PAUSE,
            if paused {
                "繼續錄影"
            } else {
                "暫停錄影"
            },
        );
        add(MF_STRING, ID_OPEN, "開啟 clips 資料夾");
        add(MF_SEPARATOR, 0, "");
        add(MF_STRING, ID_SETTINGS, "設定...");
        add(MF_STRING, ID_RELOAD, "重新載入設定");
        add(MF_STRING, ID_LOG, "儲存診斷紀錄");
        add(MF_SEPARATOR, 0, "");
        add(MF_STRING, ID_QUIT, "離開");

        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        let _ = SetForegroundWindow(hwnd); // required so the menu closes when clicking elsewhere
        let cmd = TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
            p.x,
            p.y,
            Some(0),
            hwnd,
            None,
        );
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        if cmd.0 > 0 {
            run_command(cmd.0 as usize);
        }
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TIMER => {
            if wparam.0 == CLICK_TIMER {
                let _ = KillTimer(Some(hwnd), CLICK_TIMER);
                with_app(|a| a.open_settings());
            } else {
                finish(with_app(|a| a.on_timer()));
            }
            LRESULT(0)
        }
        WM_HOTKEY => {
            finish(with_app(|a| a.hotkey(wparam.0 as i32, "RegisterHotKey")));
            LRESULT(0)
        }
        WM_TRAY => {
            match (lparam.0 & 0xFFFF) as u32 {
                WM_RBUTTONUP | WM_CONTEXTMENU => show_menu(hwnd),
                WM_LBUTTONUP => {
                    let _ = SetTimer(Some(hwnd), CLICK_TIMER, GetDoubleClickTime(), None);
                }
                WM_LBUTTONDBLCLK => {
                    let _ = KillTimer(Some(hwnd), CLICK_TIMER);
                    with_app(|a| a.open_clips());
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_SAVED => {
            let show = with_app(|a| a.wants_balloon()).unwrap_or(true);
            while let Some((ok, text)) = app::take_saved() {
                if show {
                    balloon(
                        hwnd,
                        if ok {
                            "片段已儲存"
                        } else {
                            "片段未儲存"
                        },
                        &text,
                    );
                }
            }
            LRESULT(0)
        }
        WM_SETTINGS => {
            with_app(|a| a.reload());
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        m if m != 0 && m == TASKBAR_CREATED.with(|t| t.get()) => {
            // Explorer restarted: the tray icon is gone, add it again.
            let (st, tip) = LAST.with(|l| l.borrow().clone());
            add_icon(hwnd, st, &tip);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Create the window and tray icon, run the message loop until Quit, then shut the app down.
pub fn run(make_app: impl FnOnce(isize) -> App) -> Result<()> {
    // SAFETY: standard window class registration and message loop on this thread.
    unsafe {
        let hinst = GetModuleHandleW(None)?;
        let class = w!("AirClipTrayWindow");
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: class,
            ..Default::default()
        };
        if RegisterClassExW(&wc) == 0 {
            return Err(windows::core::Error::from_thread());
        }
        TASKBAR_CREATED.with(|t| t.set(RegisterWindowMessageW(w!("TaskbarCreated"))));
        // A hidden top-level window (not message-only) so it also receives the TaskbarCreated broadcast.
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!("AirClip"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst.into()),
            None,
        )?;

        add_icon(hwnd, State::Waiting, "啟動中");
        let app = make_app(hwnd.0 as isize);
        APP.with(|c| *c.borrow_mut() = Some(app));
        finish(with_app(|a| a.start()));

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        with_app(|a| a.shutdown());
        let d = nid(hwnd);
        let _ = Shell_NotifyIconW(NIM_DELETE, &d);
        let _ = DestroyWindow(hwnd);
        APP.with(|c| *c.borrow_mut() = None);
    }
    log("stopped");
    Ok(())
}
