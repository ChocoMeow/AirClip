//! DXGI Desktop Duplication capture: borderless, quick cropped copy out of DWM's shared desktop
//! surface before immediate `ReleaseFrame`, paced strictly at the recording fps without locking
//! DWM on cursor moves.

use super::convert::{Converter, Sampler};
use super::encoder::Job;
use super::gpu::{self, Gpu, Slots};
use crate::detect::match_detect::SampleFrame;
use crate::detect::windows::{self as detect_win, RgbaImage};
use crate::platform::stats::Stats;
use crate::platform::util;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc::{sync_channel, Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::{w, Interface, Result};
use windows::Win32::Foundation::{COLORREF, E_ACCESSDENIED, HWND, LUID};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Resource, ID3D11Texture2D, D3D11_BOX, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_SESSION_DISCONNECTED,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, UpdateWindow, HMONITOR, MONITORINFO};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, GetForegroundWindow, GetWindowPlacement,
    GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, PeekMessageW,
    SetLayeredWindowAttributes, SetWindowPos, HWND_TOPMOST, LWA_ALPHA, MSG, PM_REMOVE,
    SWP_NOACTIVATE, SWP_NOSIZE, SWP_SHOWWINDOW, WINDOWPLACEMENT, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

/// Why the capture loop returned.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum End {
    /// We were asked to stop.
    Shutdown,
    /// The captured window (or monitor) went away.
    Closed,
    /// The window changed shape too much for the fixed output size; the session must restart.
    Aspect,
    Failed,
}

pub struct CaptureArgs {
    pub gpu: Arc<Gpu>,
    /// Game window, or None when capturing the target monitor.
    pub hwnd: Option<isize>,
    /// Game process ID associated with `hwnd` (matches live snapshots including UWP apps).
    pub target_pid: Option<u32>,
    /// Width / height the encoder was configured for.
    pub aspect: f64,
    pub out_w: u32,
    pub out_h: u32,
    pub fps: u32,
    pub slots: Arc<Slots>,
    pub free_rx: Receiver<usize>,
    pub free_tx: Sender<usize>,
    pub jobs: SyncSender<Job>,
    pub wake_encoder: Arc<dyn Fn() + Send + Sync>,
    pub stats: Arc<Stats>,
    pub shutdown: Arc<AtomicBool>,
    /// When set, about every 1 s a downscaled BGRA copy is sent for match detection.
    pub sample_tx: Option<SyncSender<SampleFrame>>,
    /// Recycled BGRA buffers returned by the match watcher so steady-state readback allocates nothing.
    pub sample_recycle_rx: Option<Receiver<Vec<u8>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Crop {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

enum Grab {
    Frame(i64),
    NotForeground,
    Timeout,
}

enum CropChange {
    Same,
    Resized,
    DesktopChanged,
    Unavailable,
}

struct SnapshotRequest {
    pids: Vec<u32>,
    max_w: u32,
    max_h: u32,
    allow_live_grab: bool,
    reply: SyncSender<Option<RgbaImage>>,
}

struct CachedFrame {
    pid: u32,
    image: RgbaImage,
}

static ACTIVE_SESSIONS: AtomicUsize = AtomicUsize::new(0);
static SNAPSHOT_PENDING: AtomicBool = AtomicBool::new(false);
static SNAPSHOT_REQ: Mutex<Option<SnapshotRequest>> = Mutex::new(None);
static LAST_FRAME: Mutex<Option<CachedFrame>> = Mutex::new(None);

const SAMPLE_W: u32 = 1280;
const SAMPLE_GAP: i64 = 10_000_000; // 1 s in 100 ns units (matches match_detect)

struct ActiveGuard;

impl ActiveGuard {
    fn enter() -> Self {
        ACTIVE_SESSIONS.fetch_add(1, Relaxed);
        Self
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        if ACTIVE_SESSIONS.fetch_sub(1, Relaxed) == 1 {
            SNAPSHOT_PENDING.store(false, Relaxed);
            if let Ok(mut slot) = SNAPSHOT_REQ.lock() {
                if let Some(req) = slot.take() {
                    let _ = req.reply.send(None);
                }
            }
        }
    }
}

fn hwnd(h: isize) -> HWND {
    HWND(h as *mut _)
}

fn even(v: u32) -> u32 {
    v.max(2) & !1
}

fn sample_size(src_w: u32, src_h: u32) -> (u32, u32) {
    let w = SAMPLE_W.min(src_w.max(2)) & !1;
    let h = ((w as u64 * src_h.max(2) as u64 / src_w.max(1) as u64) as u32).max(2) & !1;
    (w, h)
}

fn effective_pid(a: &CaptureArgs) -> Option<u32> {
    a.target_pid.or_else(|| {
        let h = a.hwnd?;
        let mut pid = 0;
        // SAFETY: plain window query.
        unsafe { GetWindowThreadProcessId(hwnd(h), Some(&mut pid)) };
        (pid != 0).then_some(pid)
    })
}

fn store_cached_frame(a: &CaptureArgs, image: RgbaImage) {
    if let (Some(pid), Ok(mut slot)) = (effective_pid(a), LAST_FRAME.lock()) {
        *slot = Some(CachedFrame { pid, image });
    }
}

fn lookup_cached_frame(pids: &[u32]) -> Option<RgbaImage> {
    let slot = LAST_FRAME.lock().ok()?;
    let cached = slot.as_ref()?;
    pids.contains(&cached.pid).then(|| cached.image.clone())
}

/// Request a downscaled RGBA snapshot from the active recording session (or its cached last frame
/// for the same PID). When `allow_live_grab` is true and the session has no foreground frame yet,
/// grabs one frame directly from its open DXGI duplication.
pub fn snapshot_active_session(
    pids: &[u32],
    max_w: u32,
    max_h: u32,
    allow_live_grab: bool,
) -> Option<RgbaImage> {
    if pids.is_empty() {
        return None;
    }
    if ACTIVE_SESSIONS.load(Relaxed) > 0 {
        let (tx, rx) = sync_channel(1);
        let queued = {
            let mut slot = SNAPSHOT_REQ.lock().unwrap_or_else(|e| e.into_inner());
            if ACTIVE_SESSIONS.load(Relaxed) > 0 {
                *slot = Some(SnapshotRequest {
                    pids: pids.to_vec(),
                    max_w,
                    max_h,
                    allow_live_grab,
                    reply: tx,
                });
                SNAPSHOT_PENDING.store(true, Relaxed);
                true
            } else {
                false
            }
        };
        if queued {
            match rx.recv_timeout(Duration::from_millis(600)) {
                Ok(Some(img)) => return Some(img),
                Ok(None) => {}
                Err(_) => {
                    if let Ok(mut slot) = SNAPSHOT_REQ.lock() {
                        slot.take();
                        SNAPSHOT_PENDING.store(false, Relaxed);
                    }
                }
            }
        }
    }
    lookup_cached_frame(pids)
}

/// Downscale and read back a BGRA GPU texture into an opaque RGBA image (rejecting all-black).
fn readback_texture_rgba(
    gpu: &Gpu,
    tex: &ID3D11Texture2D,
    src_w: u32,
    src_h: u32,
    max_w: u32,
    max_h: u32,
) -> Option<RgbaImage> {
    if src_w < 2 || src_h < 2 {
        return None;
    }
    let (tw, th) = detect_win::fit_size(src_w, src_h, max_w, max_h);
    let (tw, th) = (tw.max(2), th.max(2));
    let staging = gpu::staging(&gpu.device, src_w, src_h, DXGI_FORMAT_B8G8R8A8_UNORM).ok()?;
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: both textures belong to `gpu.device` with identical dimensions and BGRA format.
    unsafe {
        gpu.context.CopyResource(&staging, tex);
        gpu.context.Flush();
        gpu.context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .ok()?;
    }
    let pitch = mapped.RowPitch as usize;
    let out = if pitch >= (src_w as usize) * 4 && !mapped.pData.is_null() {
        // SAFETY: `Map` returned `pitch * src_h` readable bytes.
        let bytes = unsafe {
            std::slice::from_raw_parts(mapped.pData.cast::<u8>(), pitch * (src_h as usize))
        };
        detect_win::downscale_bgra_to_rgba(bytes, src_w, src_h, pitch, tw, th).map(|rgba| {
            RgbaImage {
                width: tw,
                height: th,
                rgba,
            }
        })
    } else {
        None
    };
    // SAFETY: `Map` succeeded above.
    unsafe { gpu.context.Unmap(&staging, 0) };
    out
}

/// Initial cropped capture dimensions on `monitor` (physical pixels).
pub fn source_size(target_hwnd: Option<isize>, monitor: HMONITOR) -> Result<(u32, u32)> {
    let info = monitor_info(monitor)?;
    let desk_w = (info.rcMonitor.right - info.rcMonitor.left).max(0) as u32;
    let desk_h = (info.rcMonitor.bottom - info.rcMonitor.top).max(0) as u32;
    let crop = crop_on_monitor(target_hwnd, &info, desk_w, desk_h)?;
    Ok((crop.w, crop.h))
}

fn monitor_info(monitor: HMONITOR) -> Result<MONITORINFO> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: info is a valid out-param.
    if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        return Err(windows::core::Error::empty());
    }
    Ok(info)
}

fn crop_on_monitor(
    target_hwnd: Option<isize>,
    info: &MONITORINFO,
    desk_w: u32,
    desk_h: u32,
) -> Result<Crop> {
    let mon = info.rcMonitor;
    let mut r = mon;
    if let Some(h) = target_hwnd {
        let w = hwnd(h);
        // SAFETY: plain window geometry queries.
        unsafe {
            if IsIconic(w).as_bool() {
                let mut wp = WINDOWPLACEMENT {
                    length: size_of::<WINDOWPLACEMENT>() as u32,
                    ..Default::default()
                };
                if GetWindowPlacement(w, &mut wp).is_ok() {
                    let nr = wp.rcNormalPosition;
                    if nr.right - nr.left >= 2 && nr.bottom - nr.top >= 2 {
                        r = nr;
                    }
                }
            } else {
                GetWindowRect(w, &mut r)?;
            }
        }
        r.left = r.left.max(mon.left);
        r.top = r.top.max(mon.top);
        r.right = r.right.min(mon.right);
        r.bottom = r.bottom.min(mon.bottom);
        // Minimized fullscreen windows may report a normal rect off-monitor; fall back to monitor.
        if (r.right - r.left) < 2 || (r.bottom - r.top) < 2 {
            if unsafe { IsIconic(w).as_bool() } {
                r = mon;
            } else {
                return Err(windows::core::Error::empty());
            }
        }
    }
    let crop = Crop {
        x: (r.left - mon.left).max(0) as u32,
        y: (r.top - mon.top).max(0) as u32,
        w: even((r.right - r.left).max(0) as u32),
        h: even((r.bottom - r.top).max(0) as u32),
    };
    if crop.w < 2 || crop.h < 2 || crop.x + crop.w > desk_w || crop.y + crop.h > desk_h {
        return Err(windows::core::Error::empty());
    }
    Ok(crop)
}

fn output_for(monitor: HMONITOR, gpu_luid: LUID) -> Result<IDXGIOutput1> {
    // SAFETY: factory enumeration stops at the matching monitor.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        for adapter in (0..).map_while(|i| factory.EnumAdapters1(i).ok()) {
            for output in (0..).map_while(|i| adapter.EnumOutputs(i).ok()) {
                if output.GetDesc()?.Monitor == monitor {
                    if adapter.GetDesc1()?.AdapterLuid != gpu_luid {
                        return Err(windows::core::Error::empty());
                    }
                    return output.cast();
                }
            }
        }
        Err(windows::core::Error::from_hresult(DXGI_ERROR_NOT_FOUND))
    }
}

fn open_duplication(gpu: &Gpu) -> Result<(IDXGIOutputDuplication, (u32, u32))> {
    let output = output_for(gpu.monitor, gpu.luid)?;
    // SAFETY: DuplicateOutput needs the device that drives this output.
    let dup = unsafe { output.DuplicateOutput(&gpu.device)? };
    let desc = unsafe { dup.GetDesc() };
    if desc.DesktopImageInSystemMemory.as_bool()
        || (desc.Rotation != DXGI_MODE_ROTATION_IDENTITY
            && desc.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED)
    {
        return Err(windows::core::Error::empty());
    }
    Ok((
        dup,
        (desc.ModeDesc.Width.max(2), desc.ModeDesc.Height.max(2)),
    ))
}

/// Acquire one desktop frame, optionally verify `fg_hwnd` is still foreground, copy `crop` into
/// `dst`, release DWM's frame immediately, and flush the tiny GPU copy so DWM is never stalled.
fn copy_desktop_crop(
    dup: &IDXGIOutputDuplication,
    gpu: &Gpu,
    dst: &ID3D11Texture2D,
    crop: Crop,
    timeout_ms: u32,
    fg_hwnd: Option<isize>,
) -> Result<Grab> {
    let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
    let mut resource = None::<IDXGIResource>;
    match unsafe { dup.AcquireNextFrame(timeout_ms, &mut info, &mut resource) } {
        Ok(()) => {}
        Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(Grab::Timeout),
        Err(e) => return Err(e),
    }
    if fg_hwnd.is_some_and(|h| !window_foreground(h)) {
        drop(resource);
        let _ = unsafe { dup.ReleaseFrame() };
        return Ok(Grab::NotForeground);
    }
    // Keep every COM reference to DWM's desktop surface scoped strictly before ReleaseFrame().
    // Do NOT skip frames when `LastPresentTime == 0 && AccumulatedFrames == 0`: some fullscreen
    // DX12 / direct-flip frames still carry a valid surface, and pacing caps work at `fps`.
    let copied = (|| -> Result<i64> {
        let desktop: ID3D11Texture2D = resource
            .take()
            .ok_or_else(windows::core::Error::empty)?
            .cast()?;
        let boxed = D3D11_BOX {
            left: crop.x,
            top: crop.y,
            front: 0,
            right: crop.x + crop.w,
            bottom: crop.y + crop.h,
            back: 1,
        };
        let src: ID3D11Resource = desktop.cast()?;
        let dst_res: ID3D11Resource = dst.cast()?;
        // SAFETY: crop is inside desktop bounds; both textures belong to `gpu.device`.
        unsafe {
            gpu.context
                .CopySubresourceRegion(&dst_res, 0, 0, 0, 0, &src, 0, Some(&boxed));
        }
        Ok(if info.LastPresentTime > 0 {
            util::qpc_ticks_to_100ns(info.LastPresentTime)
        } else {
            util::qpc_now()
        })
    })();
    drop(resource);
    let _ = unsafe { dup.ReleaseFrame() };
    if copied.is_ok() {
        // Submit the tiny copy immediately so DWM's shared-surface fence clears right away.
        // SAFETY: caller owns `gpu.context`.
        unsafe { gpu.context.Flush() };
    }
    copied.map(Grab::Frame)
}

fn grab_dxgi_snapshot(
    dup: &IDXGIOutputDuplication,
    gpu: &Gpu,
    crop: Crop,
    max_w: u32,
    max_h: u32,
    attempts: u32,
) -> Option<RgbaImage> {
    let tmp = gpu::texture(&gpu.device, crop.w, crop.h, DXGI_FORMAT_B8G8R8A8_UNORM).ok()?;
    for attempt in 0..attempts {
        let timeout = if attempt == 0 { 120 } else { 80 };
        match copy_desktop_crop(dup, gpu, &tmp, crop, timeout, None) {
            Ok(Grab::Frame(_)) => {
                if let Some(img) = readback_texture_rgba(gpu, &tmp, crop.w, crop.h, max_w, max_h) {
                    return Some(img);
                }
            }
            Ok(Grab::Timeout | Grab::NotForeground) => continue,
            Err(_) => return None,
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    None
}

/// Capture a one-shot cropped DXGI Desktop Duplication snapshot of `target_hwnd` on its monitor.
/// Works for DX12/Vulkan/exclusive-fullscreen and elevated windows when visible on screen.
pub fn capture_window_dxgi(target_hwnd: isize, max_w: u32, max_h: u32) -> Option<RgbaImage> {
    // SAFETY: joins the process MTA for this thread if not already initialized.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let gpu = gpu::for_window(Some(target_hwnd), 0).ok()?;
    let (dup, desk) = open_duplication(&gpu).ok()?;
    let info = monitor_info(gpu.monitor).ok()?;
    let crop = crop_on_monitor(Some(target_hwnd), &info, desk.0, desk.1).ok()?;
    grab_dxgi_snapshot(&dup, &gpu, crop, max_w, max_h, 5)
}

struct Dup {
    dup: IDXGIOutputDuplication,
    desk: (u32, u32),
    copy: ID3D11Texture2D,
    /// Rotated once per second via pointer swap (zero GPU/CPU cost) so an Alt-Tab black teardown
    /// frame in `copy` still leaves a clean gameplay frame in `backup` for ROI snapshots.
    backup: ID3D11Texture2D,
    crop: Crop,
    has_frame: bool,
    has_backup: bool,
    last_backup: Instant,
}

impl Dup {
    fn open(a: &CaptureArgs) -> Result<Self> {
        let (dup, desk) = open_duplication(&a.gpu)?;
        let info = monitor_info(a.gpu.monitor)?;
        let crop = crop_on_monitor(a.hwnd, &info, desk.0, desk.1)?;
        let copy = gpu::texture(&a.gpu.device, crop.w, crop.h, DXGI_FORMAT_B8G8R8A8_UNORM)?;
        let backup = gpu::texture(&a.gpu.device, crop.w, crop.h, DXGI_FORMAT_B8G8R8A8_UNORM)?;
        Ok(Self {
            dup,
            desk,
            copy,
            backup,
            crop,
            has_frame: false,
            has_backup: false,
            last_backup: Instant::now(),
        })
    }

    /// Read back a clean non-black frame. When `prefer_backup` is true (game is not foreground),
    /// prefer `backup` from before Alt-Tab so a desktop/teardown frame that slipped into `copy`
    /// right before `GetForegroundWindow()` updated is never returned.
    fn readback_snapshot(
        &self,
        gpu: &Gpu,
        max_w: u32,
        max_h: u32,
        prefer_backup: bool,
    ) -> Option<RgbaImage> {
        let order = if prefer_backup {
            [
                (self.has_backup, &self.backup),
                (self.has_frame, &self.copy),
            ]
        } else {
            [
                (self.has_frame, &self.copy),
                (self.has_backup, &self.backup),
            ]
        };
        for (valid, tex) in order {
            if valid {
                if let Some(img) =
                    readback_texture_rgba(gpu, tex, self.crop.w, self.crop.h, max_w, max_h)
                {
                    return Some(img);
                }
            }
        }
        None
    }

    fn cache_last_frame(&self, a: &CaptureArgs) {
        let prefer_backup = a.hwnd.is_some_and(|h| !window_foreground(h));
        if let Some(img) = self.readback_snapshot(&a.gpu, 1280, 720, prefer_backup) {
            store_cached_frame(a, img);
        }
    }

    /// Recompute the window crop without killing capture on off-monitor rects or mode changes.
    fn refresh_crop(&mut self, a: &CaptureArgs) -> Result<CropChange> {
        let Ok(info) = monitor_info(a.gpu.monitor) else {
            return Ok(CropChange::Unavailable);
        };
        let mon_w = (info.rcMonitor.right - info.rcMonitor.left).max(0) as u32;
        let mon_h = (info.rcMonitor.bottom - info.rcMonitor.top).max(0) as u32;
        if mon_w != self.desk.0 || mon_h != self.desk.1 {
            return Ok(CropChange::DesktopChanged);
        }
        let Ok(crop) = crop_on_monitor(a.hwnd, &info, self.desk.0, self.desk.1) else {
            return Ok(CropChange::Unavailable);
        };
        let resized = crop.w != self.crop.w || crop.h != self.crop.h;
        if resized {
            self.cache_last_frame(a);
            self.copy = gpu::texture(&a.gpu.device, crop.w, crop.h, DXGI_FORMAT_B8G8R8A8_UNORM)?;
            self.backup = gpu::texture(&a.gpu.device, crop.w, crop.h, DXGI_FORMAT_B8G8R8A8_UNORM)?;
            self.has_frame = false;
            self.has_backup = false;
        }
        self.crop = crop;
        Ok(if resized {
            CropChange::Resized
        } else {
            CropChange::Same
        })
    }

    /// Grab one on-demand cropped snapshot into a temporary texture so `copy` and the encoder stay untouched.
    fn grab_snapshot_copy(&self, a: &CaptureArgs, max_w: u32, max_h: u32) -> Option<RgbaImage> {
        let info = monitor_info(a.gpu.monitor).ok()?;
        let crop = crop_on_monitor(a.hwnd, &info, self.desk.0, self.desk.1).ok()?;
        grab_dxgi_snapshot(&self.dup, &a.gpu, crop, max_w, max_h, 2)
    }

    fn grab(&mut self, a: &CaptureArgs, timeout_ms: u32) -> Result<Grab> {
        // Rotate `copy` into `backup` (pointer swap only, zero GPU cost) after the first 300 ms
        // and every 1.5 s thereafter so `backup` always holds a clean pre-Alt-Tab game frame.
        let interval = if self.has_backup {
            Duration::from_millis(1500)
        } else {
            Duration::from_millis(300)
        };
        if self.has_frame && self.last_backup.elapsed() >= interval {
            std::mem::swap(&mut self.copy, &mut self.backup);
            self.has_frame = self.has_backup;
            self.has_backup = true;
            self.last_backup = Instant::now();
        }
        let res = copy_desktop_crop(&self.dup, &a.gpu, &self.copy, self.crop, timeout_ms, a.hwnd)?;
        if matches!(res, Grab::Frame(_)) {
            self.has_frame = true;
        }
        Ok(res)
    }
}

/// GPU convert + optional match-detection sample + encoder hand-off.
struct Sink {
    conv: Converter,
    sampler: Option<Sampler>,
    last_sample: i64,
    sample_kick_failed: bool,
    spare_buf: Option<Vec<u8>>,
}

impl Sink {
    fn new(a: &CaptureArgs, w: u32, h: u32) -> Result<Self> {
        let sampler = a.sample_tx.as_ref().and_then(|_| {
            let (sw, sh) = sample_size(w, h);
            Sampler::new(&a.gpu, w, h, sw, sh)
                .inspect_err(|e| {
                    util::log(format!(
                        "match sample: GPU downscale unavailable (0x{:08X}), match detection paused",
                        e.code().0
                    ));
                })
                .ok()
        });
        Ok(Self {
            conv: Converter::new(&a.gpu, w, h, a.out_w, a.out_h)?,
            sampler,
            last_sample: 0,
            sample_kick_failed: false,
            spare_buf: None,
        })
    }

    fn resize(&mut self, a: &CaptureArgs, w: u32, h: u32) -> Result<()> {
        let spare = self.spare_buf.take();
        *self = Self::new(a, w, h)?;
        self.spare_buf = spare;
        Ok(())
    }

    fn push(&mut self, a: &CaptureArgs, tex: &ID3D11Texture2D, ts: i64) -> Result<()> {
        let Ok(slot) = a.free_rx.try_recv() else {
            a.stats.pool_drops.fetch_add(1, Relaxed);
            return Ok(());
        };
        let started = Instant::now();
        let result = self.conv.convert(tex, &a.slots.0[slot]);
        if a.sample_tx.is_some() {
            if let Some(sampler) = self.sampler.as_mut() {
                if !sampler.pending()
                    && (self.last_sample == 0 || ts - self.last_sample >= SAMPLE_GAP)
                {
                    self.last_sample = ts;
                    if let Err(e) = sampler.kick(tex) {
                        if !self.sample_kick_failed {
                            self.sample_kick_failed = true;
                            util::log(format!(
                                "match sample: GPU kick failed (0x{:08X} {})",
                                e.code().0,
                                e.message()
                            ));
                        }
                    } else {
                        self.sample_kick_failed = false;
                    }
                }
            }
        }
        // Flush promptly so the tiny blit finishes immediately instead of queueing behind game work.
        // SAFETY: capture thread owns the immediate context.
        unsafe { a.gpu.context.Flush() };
        result?;
        a.stats
            .submit_ms
            .add(started.elapsed().as_secs_f64() * 1000.0);
        match a.jobs.try_send(Job {
            slot,
            pts: ts,
            arrived: started,
        }) {
            Ok(()) => (a.wake_encoder)(),
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                a.stats.pool_drops.fetch_add(1, Relaxed);
                let _ = a.free_tx.send(slot);
            }
        }
        Ok(())
    }

    /// Non-blocking CPU readback of a previously kicked match sample.
    fn poll_sample(&mut self, a: &CaptureArgs) {
        let (Some(tx), Some(sampler)) = (&a.sample_tx, self.sampler.as_mut()) else {
            return;
        };
        if !sampler.pending() {
            return;
        }
        if self.spare_buf.is_none() {
            if let Some(rx) = &a.sample_recycle_rx {
                self.spare_buf = rx.try_recv().ok();
            }
        }
        if let Some((width, height, bgra)) = sampler.try_take(self.spare_buf.take()) {
            if let Err(TrySendError::Full(frame)) = tx.try_send(SampleFrame {
                width,
                height,
                bgra,
            }) {
                self.spare_buf = Some(frame.bgra);
            }
        }
    }
}

fn serve_snapshot_request(a: &CaptureArgs, dup: Option<&Dup>) {
    if !SNAPSHOT_PENDING.load(Relaxed) {
        return;
    }
    let req = {
        let mut slot = SNAPSHOT_REQ.lock().unwrap_or_else(|e| e.into_inner());
        SNAPSHOT_PENDING.store(false, Relaxed);
        slot.take()
    };
    let Some(req) = req else {
        return;
    };
    let matches = effective_pid(a).is_some_and(|p| req.pids.contains(&p));
    let prefer_backup = a.hwnd.is_some_and(|h| !window_foreground(h));
    let img = if !matches {
        None
    } else if let Some(img) =
        dup.and_then(|d| d.readback_snapshot(&a.gpu, req.max_w, req.max_h, prefer_backup))
    {
        store_cached_frame(a, img.clone());
        Some(img)
    } else if req.allow_live_grab && a.hwnd.is_none_or(|h| window_ok(h) == Some(true)) {
        dup.and_then(|d| d.grab_snapshot_copy(a, req.max_w, req.max_h))
    } else {
        lookup_cached_frame(&req.pids)
    };
    let _ = req.reply.send(img);
}

fn note_frame(a: &CaptureArgs, last_ts: &mut i64, ts: i64) {
    a.stats.frames_seen.fetch_add(1, Relaxed);
    a.stats
        .last_frame_ms
        .store((util::qpc_now() / 10_000) as u64, Relaxed);
    a.stats
        .video_lag_us
        .store((util::qpc_now() - ts) / 10, Relaxed);
    if *last_ts != 0 {
        a.stats.interval.add((ts - *last_ts) as f64 / 10_000.0);
    }
    *last_ts = ts;
}

fn window_ok(h: isize) -> Option<bool> {
    let w = hwnd(h);
    // SAFETY: dead HWNDs just return false.
    unsafe {
        if !IsWindow(Some(w)).as_bool() {
            None
        } else {
            Some(IsWindowVisible(w).as_bool() && !IsIconic(w).as_bool())
        }
    }
}

fn window_foreground(h: isize) -> bool {
    // SAFETY: plain foreground window query.
    unsafe { GetForegroundWindow() == hwnd(h) }
}

fn aspect_changed(w: u32, h: u32, expected: f64) -> bool {
    let aspect = w as f64 / h.max(1) as f64;
    (aspect / expected - 1.0).abs() > 0.03
}

fn stop_reason(a: &CaptureArgs) -> End {
    if a.shutdown.load(Relaxed) {
        End::Shutdown
    } else {
        End::Closed
    }
}

/// Invisible 1×1 click-through, non-activating layered window kept on the game's monitor only
/// when DXGI Desktop Duplication stalls under Windows 11 Hardware Independent Flip / MPO.
/// A non-zero global-alpha GDI layered window cannot be promoted to an MPO plane, so DWM falls
/// back to Composed Flip and resumes delivering frames to `AcquireNextFrame` with zero hooks.
struct ComposedFlipGuard(HWND);

impl ComposedFlipGuard {
    fn activate(monitor: HMONITOR) -> Option<Self> {
        let info = monitor_info(monitor).ok()?;
        let ex =
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_LAYERED | WS_EX_NOACTIVATE;
        // SAFETY: top-level 1×1 STATIC window owned by the capture thread, destroyed in Drop.
        let hwnd = unsafe {
            CreateWindowExW(
                ex,
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                info.rcMonitor.left,
                info.rcMonitor.top,
                1,
                1,
                None,
                None,
                None,
                None,
            )
            .ok()?
        };
        let guard = Self(hwnd);
        let alpha_ok = unsafe { SetLayeredWindowAttributes(guard.0, COLORREF(0), 1, LWA_ALPHA) };
        if alpha_ok.is_err() || !guard.position(monitor) {
            return None;
        }
        unsafe {
            let _ = UpdateWindow(guard.0);
        }
        guard.pump();
        Some(guard)
    }

    fn position(&self, monitor: HMONITOR) -> bool {
        let Ok(info) = monitor_info(monitor) else {
            return false;
        };
        // SAFETY: anchors our own 1×1 topmost helper without taking focus.
        unsafe {
            SetWindowPos(
                self.0,
                Some(HWND_TOPMOST),
                info.rcMonitor.left,
                info.rcMonitor.top,
                1,
                1,
                SWP_NOACTIVATE | SWP_NOSIZE | SWP_SHOWWINDOW,
            )
            .is_ok()
        }
    }

    fn raise(&self, monitor: HMONITOR) {
        self.position(monitor);
        self.pump();
    }

    fn pump(&self) {
        let mut msg = MSG::default();
        // SAFETY: drains messages only for our own thread's helper window.
        unsafe {
            while PeekMessageW(&mut msg, Some(self.0), 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&msg);
            }
        }
    }
}

impl Drop for ComposedFlipGuard {
    fn drop(&mut self) {
        // SAFETY: always dropped on the capture thread that created `self.0`.
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

/// Open or reopen DXGI desktop duplication with retries across transient display-mode switches
/// (game restart, fullscreen Alt-Tab). Returns `Ok(None)` if shutdown or window closed.
fn open_dup_resilient(a: &CaptureArgs, guard: Option<&ComposedFlipGuard>) -> Result<Option<Dup>> {
    let mut attempts = 0u32;
    loop {
        if let Some(g) = guard {
            g.pump();
        }
        serve_snapshot_request(a, None);
        a.stats
            .loop_beat_ms
            .store((util::qpc_now() / 10_000) as u64, Relaxed);
        if a.shutdown.load(Relaxed) || a.hwnd.is_some_and(|h| window_ok(h).is_none()) {
            return Ok(None);
        }
        match Dup::open(a) {
            Ok(dup) => return Ok(Some(dup)),
            Err(e) => {
                // If the game is currently minimized, wait quietly without burning retry budget.
                if a.hwnd.is_some_and(|h| window_ok(h) == Some(false)) {
                    std::thread::sleep(Duration::from_millis(80));
                    continue;
                }
                attempts += 1;
                if attempts >= 40 {
                    return Err(e);
                }
                std::thread::sleep(Duration::from_millis(if attempts <= 5 { 100 } else { 150 }));
            }
        }
    }
}

/// Cache the last clean frame, drop the old duplication, reopen resiliently, and resize `sink`.
/// Returns `Ok(Some(end))` when the capture loop should exit.
fn reopen_session_dup(
    a: &CaptureArgs,
    dup: &mut Option<Dup>,
    sink: &mut Sink,
    guard: Option<&ComposedFlipGuard>,
    check_aspect: bool,
) -> Result<Option<End>> {
    if let Some(d) = dup.take() {
        d.cache_last_frame(a);
    }
    let Some(new_dup) = open_dup_resilient(a, guard)? else {
        return Ok(Some(stop_reason(a)));
    };
    let (cw, ch) = (new_dup.crop.w, new_dup.crop.h);
    *dup = Some(new_dup);
    if check_aspect && aspect_changed(cw, ch, a.aspect) {
        return Ok(Some(End::Aspect));
    }
    sink.resize(a, cw, ch)?;
    Ok(None)
}

pub fn run(a: CaptureArgs) -> Result<End> {
    // SAFETY: joins the process MTA for this thread.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let _active = ActiveGuard::enter();
    let Some(initial_dup) = open_dup_resilient(&a, None)? else {
        return Ok(stop_reason(&a));
    };
    let mut sink = Sink::new(&a, initial_dup.crop.w, initial_dup.crop.h)?;
    let mut dup = Some(initial_dup);
    let mut composed_guard: Option<ComposedFlipGuard> = None;
    let mut stall_reopens = 0u32;
    let mut healthy_frames = 0u32;
    let mut mpo_hint_logged = false;
    let mut cached_on_bg = false;
    util::log(format!(
        "capture: DXGI desktop duplication at {} fps",
        a.fps
    ));
    if a.hwnd.is_some() {
        util::log("capture: cropped to the game window; paused while another window is in front");
    }

    let dur = 10_000_000i64 / a.fps.max(1) as i64;
    let (mut next_due, mut last_ts, mut last_push_ts) = (0i64, 0i64, 0i64);
    let mut last_frame_at = Instant::now();
    let mut last_reopen_at = Instant::now()
        .checked_sub(Duration::from_secs(30))
        .unwrap_or_else(Instant::now);
    let mut last_win_check = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .unwrap_or_else(Instant::now);
    let mut end = End::Shutdown;

    let pause_bg = |dup: &Option<Dup>,
                    cached_on_bg: &mut bool,
                    next_due: &mut i64,
                    last_frame_at: &mut Instant| {
        if !*cached_on_bg {
            if let Some(d) = dup.as_ref() {
                d.cache_last_frame(&a);
            }
            *cached_on_bg = true;
        }
        *next_due = 0;
        *last_frame_at = Instant::now();
    };

    while !a.shutdown.load(Relaxed) {
        serve_snapshot_request(&a, dup.as_ref());
        a.stats
            .loop_beat_ms
            .store((util::qpc_now() / 10_000) as u64, Relaxed);

        if last_win_check.elapsed() >= Duration::from_millis(250) {
            last_win_check = Instant::now();
            if let Some(g) = composed_guard.as_ref() {
                g.pump();
            }
            if let Some(h) = a.hwnd {
                match window_ok(h) {
                    None => {
                        end = End::Closed;
                        break;
                    }
                    Some(false) => {
                        pause_bg(&dup, &mut cached_on_bg, &mut next_due, &mut last_frame_at);
                        std::thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                    Some(true) => {}
                }
            }
            let change = dup
                .as_mut()
                .map_or(Ok(CropChange::DesktopChanged), |d| d.refresh_crop(&a))?;
            match change {
                CropChange::Same => {}
                CropChange::Unavailable => {
                    next_due = 0;
                    last_frame_at = Instant::now();
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
                CropChange::Resized => {
                    let (cw, ch) = dup.as_ref().map_or((0, 1), |d| (d.crop.w, d.crop.h));
                    if aspect_changed(cw, ch, a.aspect) {
                        end = End::Aspect;
                        break;
                    }
                    sink.resize(&a, cw, ch)?;
                }
                CropChange::DesktopChanged => {
                    util::log("capture: display mode changed, reopening desktop duplication");
                    if let Some(reason) =
                        reopen_session_dup(&a, &mut dup, &mut sink, composed_guard.as_ref(), true)?
                    {
                        end = reason;
                        break;
                    }
                    next_due = 0;
                }
            }
        }

        if a.hwnd.is_some_and(|h| !window_foreground(h)) {
            pause_bg(&dup, &mut cached_on_bg, &mut next_due, &mut last_frame_at);
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }

        sink.poll_sample(&a);
        let now = util::qpc_now();
        // Wake within 1.5 ms of the target slot without burning an extra 1 ms sleep/context switch.
        if next_due != 0 && now + 15_000 < next_due {
            let ms = ((next_due - now) / 10_000).clamp(1, 50) as u64;
            std::thread::sleep(Duration::from_millis(ms));
            continue;
        }

        let Some(d) = dup.as_mut() else {
            break;
        };
        // Try a non-blocking grab first so we never wait on DWM when a game frame is already ready.
        let mut grab = d.grab(&a, 0);
        if matches!(grab, Ok(Grab::Timeout)) {
            grab = d.grab(&a, 16);
        }
        match grab {
            Ok(Grab::Frame(raw_ts)) => {
                cached_on_bg = false;
                healthy_frames = healthy_frames.saturating_add(1);
                // Only clear stall state after sustained frames (a reopen always yields 1 frame).
                if healthy_frames >= 15 {
                    stall_reopens = 0;
                }
                let ts = if last_push_ts != 0 && raw_ts <= last_push_ts {
                    last_push_ts + 1
                } else {
                    raw_ts
                };
                last_frame_at = Instant::now();
                note_frame(&a, &mut last_ts, ts);
                sink.push(&a, &d.copy, ts)?;
                last_push_ts = ts;
                let after = util::qpc_now();
                next_due = if next_due == 0 || after > next_due + dur {
                    after + dur
                } else {
                    next_due + dur
                };
                sink.poll_sample(&a);
            }
            Ok(Grab::NotForeground) => {
                pause_bg(&dup, &mut cached_on_bg, &mut next_due, &mut last_frame_at);
            }
            Ok(Grab::Timeout) => {
                // Fullscreen transitions or Windows 11 Hardware Independent Flip / MPO can starve
                // DXGI on WAIT_TIMEOUT without returning ACCESS_LOST. On repeated stalls, activate
                // the 1×1 composed-flip guard so DWM delivers frames again (stays off when unused).
                if last_frame_at.elapsed() >= Duration::from_secs(3)
                    && last_reopen_at.elapsed() >= Duration::from_secs(6)
                    && a.hwnd.is_none_or(window_foreground)
                {
                    healthy_frames = 0;
                    stall_reopens = stall_reopens.saturating_add(1);
                    last_reopen_at = Instant::now();
                    if stall_reopens >= 2 {
                        if let Some(g) = composed_guard.as_ref() {
                            g.raise(a.gpu.monitor);
                            if !mpo_hint_logged {
                                mpo_hint_logged = true;
                                util::log(
                                    "capture: still stalled with composed-flip guard; try Borderless Windowed or disabling Windows 'Optimizations for windowed games' / MPO",
                                );
                            }
                        } else if let Some(g) = ComposedFlipGuard::activate(a.gpu.monitor) {
                            composed_guard = Some(g);
                            util::log(
                                "capture: DXGI stalled while foreground (Independent Flip / MPO); enabled 1x1 composed-flip guard",
                            );
                        }
                    }
                    util::log(
                        "capture: no frames for 3 s while foreground, reopening desktop duplication",
                    );
                    if let Some(reason) =
                        reopen_session_dup(&a, &mut dup, &mut sink, composed_guard.as_ref(), false)?
                    {
                        end = reason;
                        break;
                    }
                    next_due = 0;
                }
            }
            Err(e)
                if e.code() == DXGI_ERROR_ACCESS_LOST
                    || e.code() == DXGI_ERROR_SESSION_DISCONNECTED
                    || e.code() == E_ACCESSDENIED =>
            {
                util::log(format!(
                    "capture: desktop duplication interrupted (0x{:08X}), reopening",
                    e.code().0
                ));
                if let Some(reason) =
                    reopen_session_dup(&a, &mut dup, &mut sink, composed_guard.as_ref(), true)?
                {
                    end = reason;
                    break;
                }
                next_due = 0;
            }
            Err(e) => return Err(e),
        }
    }
    if end != End::Closed {
        if let Some(d) = dup.as_ref() {
            d.cache_last_frame(&a);
        }
    }
    Ok(end)
}
