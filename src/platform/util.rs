//! Logging and small process helpers shared by every module.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

static LOG: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
static TX: OnceLock<Sender<String>> = OnceLock::new();
static PENDING: AtomicUsize = AtomicUsize::new(0);
static CONSOLE: AtomicBool = AtomicBool::new(false);

/// Never blocks the caller on the console: lines go to a logger thread. A paused console (Quick Edit
/// selection) then stalls only that thread, not the hotkey loop or the capture pipeline.
pub fn log(line: impl AsRef<str>) {
    let line = line.as_ref().to_string();
    if let Ok(mut l) = LOG.get_or_init(|| Mutex::new(Vec::new())).lock() {
        l.push(line.clone());
        if l.len() > 4000 {
            l.drain(..1000); // a tray program may run for days: keep only the recent history
        }
    }
    let tx = TX.get_or_init(|| {
        let (tx, rx) = channel::<String>();
        let _ = std::thread::Builder::new()
            .name("log".into())
            .spawn(move || {
                for l in rx {
                    if CONSOLE.load(Relaxed) {
                        println!("{l}");
                    }
                    PENDING.fetch_sub(1, Relaxed);
                }
            });
        tx
    });
    PENDING.fetch_add(1, Relaxed);
    let _ = tx.send(line);
}

/// Give the logger thread a moment to print the last lines, but never hang on a paused console.
pub fn drain_console() {
    let t = Instant::now();
    while PENDING.load(Relaxed) > 0 && t.elapsed() < Duration::from_millis(500) {
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The program is a tray app without a window. `--console` attaches to the launching terminal (or opens one)
/// so the log can be watched live.
pub fn attach_console() {
    use windows::core::w;
    use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
    use windows::Win32::Storage::FileSystem::*;
    use windows::Win32::System::Console::*;
    // SAFETY: standard console attach; the CONOUT$ handle lives for the rest of the process.
    unsafe {
        if AttachConsole(ATTACH_PARENT_PROCESS).is_err() {
            let _ = AllocConsole();
        }
        if let Ok(h) = CreateFileW(
            w!("CONOUT$"),
            GENERIC_READ.0 | GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        ) {
            let _ = SetStdHandle(STD_OUTPUT_HANDLE, h);
            let _ = SetStdHandle(STD_ERROR_HANDLE, h);
        }
    }
    CONSOLE.store(true, Relaxed);
}

/// Clicking inside a console window normally freezes every program that prints to it. Turn that off.
pub fn disable_quick_edit() {
    use windows::Win32::System::Console::*;
    // SAFETY: plain console mode query/update on our own stdin handle.
    unsafe {
        if let Ok(h) = GetStdHandle(STD_INPUT_HANDLE) {
            let mut mode = CONSOLE_MODE(0);
            if GetConsoleMode(h, &mut mode).is_ok() {
                let _ = SetConsoleMode(h, (mode & !ENABLE_QUICK_EDIT_MODE) | ENABLE_EXTENDED_FLAGS);
            }
        }
    }
}

/// Windows can put background processes into an efficiency mode (slower, delayed timers). Opt out.
pub fn disable_power_throttling() {
    use windows::Win32::System::Threading::*;
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: 0,
    };
    // SAFETY: state is a valid struct of the stated size.
    unsafe {
        let _ = SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            (&state as *const PROCESS_POWER_THROTTLING_STATE).cast(),
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        );
    }
}

pub fn is_admin() -> bool {
    // SAFETY: no arguments.
    unsafe { windows::Win32::UI::Shell::IsUserAnAdmin().as_bool() }
}

/// Title of the window that has the keyboard focus (no process handle is opened).
pub fn foreground_title() -> String {
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowTextW};
    // SAFETY: buffer is valid for the stated length.
    unsafe {
        let h = GetForegroundWindow();
        let mut buf = [0u16; 120];
        let n = GetWindowTextW(h, &mut buf);
        if n <= 0 {
            "(none)".to_string()
        } else {
            String::from_utf16_lossy(&buf[..n as usize])
        }
    }
}

pub fn flush_log() {
    if let Ok(l) = LOG.get_or_init(|| Mutex::new(Vec::new())).lock() {
        let _ = std::fs::write(exe_dir().join("airclip-report.txt"), l.join("\n"));
    }
}

pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_default()
}

fn filetime(f: FILETIME) -> u64 {
    (f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64
}

/// Total CPU time of this process in 100 ns units.
pub fn cpu_time() -> u64 {
    let (mut c, mut e, mut k, mut u) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: out-params are valid locals.
    unsafe {
        let _ = GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u);
    }
    filetime(k) + filetime(u)
}

/// (working set, peak working set) in MB.
pub fn memory_mb() -> (u64, u64) {
    let mut m = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: m is correctly sized.
    unsafe {
        let _ = K32GetProcessMemoryInfo(GetCurrentProcess(), &mut m, m.cb);
    }
    (
        m.WorkingSetSize as u64 >> 20,
        m.PeakWorkingSetSize as u64 >> 20,
    )
}

pub fn clip_path(dir: &std::path::Path, id: &str) -> PathBuf {
    clip_path_named(dir, id, "")
}

pub fn clip_path_named(dir: &std::path::Path, id: &str, tag: &str) -> PathBuf {
    // SAFETY: no arguments.
    let t = unsafe { GetLocalTime() };
    let mid = if tag.is_empty() {
        String::new()
    } else {
        format!("_{tag}")
    };
    dir.join(format!(
        "{id}{mid}_{:04}{:02}{:02}_{:02}{:02}{:02}.mp4",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    ))
}

/// Bytes available to this process on the volume that holds `path`, if Windows can tell us.
pub fn free_bytes(path: &std::path::Path) -> Option<u64> {
    use windows::core::HSTRING;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let dir = if path.is_dir() {
        path.to_path_buf()
    } else {
        path.parent().unwrap_or(path).to_path_buf()
    };
    if !dir.exists() {
        let _ = std::fs::create_dir_all(&dir);
    }
    let wide = HSTRING::from(dir.as_os_str());
    let mut free = 0u64;
    // SAFETY: wide is a valid directory path; out-param is a local.
    unsafe { GetDiskFreeSpaceExW(&wide, Some(&mut free), None, None).ok()? };
    Some(free)
}

fn qpc_freq() -> i64 {
    static FREQ: OnceLock<i64> = OnceLock::new();
    *FREQ.get_or_init(|| {
        let mut f = 0i64;
        // SAFETY: valid out-param.
        unsafe {
            let _ = QueryPerformanceFrequency(&mut f);
        }
        f.max(1)
    })
}

/// Convert a raw QPC tick count (DXGI LastPresentTime) into the 100 ns clock used everywhere else.
pub fn qpc_ticks_to_100ns(ticks: i64) -> i64 {
    (ticks as i128 * 10_000_000 / qpc_freq() as i128) as i64
}

/// Current QPC time in 100 ns units: the clock shared by capture timestamps and WASAPI packet times.
pub fn qpc_now() -> i64 {
    let mut c = 0i64;
    // SAFETY: valid out-param.
    unsafe {
        let _ = QueryPerformanceCounter(&mut c);
    }
    qpc_ticks_to_100ns(c)
}
