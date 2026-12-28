//! DXGI Desktop Duplication capture: borderless, quick cropped copy out of DWM's shared desktop
//! surface before immediate `ReleaseFrame`, paced strictly at the recording fps without locking
//! DWM on cursor moves.

use crate::convert::{Converter, Sampler};
use crate::encoder::Job;
use crate::gpu::{self, Gpu, Slots};
use crate::match_detect::SampleFrame;
use crate::stats::Stats;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, Sender, SyncSender, TrySendError};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::{Interface, Result};
use windows::Win32::Foundation::{HWND, LUID};
use windows::Win32::Graphics::Direct3D11::{ID3D11Resource, ID3D11Texture2D, D3D11_BOX};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowRect, IsIconic, IsWindow, IsWindowVisible,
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
    /// When set, about every 2 s a downscaled BGRA copy is sent for match detection.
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
    Timeout,
}

struct Dup {
    dup: IDXGIOutputDuplication,
    desk: (u32, u32),
    copy: ID3D11Texture2D,
    crop: Crop,
}

const SAMPLE_W: u32 = 1280;
const SAMPLE_GAP: i64 = 10_000_000; // 1 s in 100 ns units (matches apex.rs)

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
        // SAFETY: r is a valid out-param.
        unsafe { GetWindowRect(hwnd(h), &mut r)? };
        r.left = r.left.max(mon.left);
        r.top = r.top.max(mon.top);
        r.right = r.right.min(mon.right);
        r.bottom = r.bottom.min(mon.bottom);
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

impl Dup {
    fn open(a: &CaptureArgs) -> Result<Self> {
        let output = output_for(a.gpu.monitor, a.gpu.luid)?;
        // SAFETY: DuplicateOutput needs the device that drives this output.
        let dup = unsafe { output.DuplicateOutput(&a.gpu.device)? };
        let desc = unsafe { dup.GetDesc() };
        if desc.DesktopImageInSystemMemory.as_bool()
            || (desc.Rotation != DXGI_MODE_ROTATION_IDENTITY
                && desc.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED)
        {
            return Err(windows::core::Error::empty());
        }
        let desk = (desc.ModeDesc.Width.max(2), desc.ModeDesc.Height.max(2));
        let info = monitor_info(a.gpu.monitor)?;
        let crop = crop_on_monitor(a.hwnd, &info, desk.0, desk.1)?;
        let copy = gpu::texture(&a.gpu.device, crop.w, crop.h, DXGI_FORMAT_B8G8R8A8_UNORM)?;
        Ok(Self {
            dup,
            desk,
            copy,
            crop,
        })
    }

    /// Returns true if the crop dimensions changed (requiring a converter/sampler resize).
    fn refresh_crop(&mut self, a: &CaptureArgs) -> Result<bool> {
        let info = monitor_info(a.gpu.monitor)?;
        let crop = crop_on_monitor(a.hwnd, &info, self.desk.0, self.desk.1)?;
        let resized = crop.w != self.crop.w || crop.h != self.crop.h;
        if resized {
            self.copy = gpu::texture(&a.gpu.device, crop.w, crop.h, DXGI_FORMAT_B8G8R8A8_UNORM)?;
        }
        self.crop = crop;
        Ok(resized)
    }

    /// Acquire the latest desktop frame, copy only the game crop into our private texture,
    /// release the DWM frame immediately, and flush the tiny copy so DWM is never blocked
    /// behind downstream VideoProcessorBlt or match-detection sampling work.
    fn grab(&mut self, a: &CaptureArgs, timeout_ms: u32) -> Result<Grab> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None::<IDXGIResource>;
        match unsafe {
            self.dup
                .AcquireNextFrame(timeout_ms, &mut info, &mut resource)
        } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(Grab::Timeout),
            Err(e) => return Err(e),
        }
        // Keep every COM reference to DWM's desktop surface scoped strictly before ReleaseFrame().
        // Do NOT skip frames when `LastPresentTime == 0 && AccumulatedFrames == 0`: some fullscreen
        // DX12 / direct-flip frames and cursor-paced updates still carry a valid desktop surface
        // (matching the original dup.rs), and loop pacing already caps work at `a.fps`.
        let copied = (|| -> Result<i64> {
            let desktop: ID3D11Texture2D = resource
                .take()
                .ok_or_else(windows::core::Error::empty)?
                .cast()?;
            let boxed = D3D11_BOX {
                left: self.crop.x,
                top: self.crop.y,
                front: 0,
                right: self.crop.x + self.crop.w,
                bottom: self.crop.y + self.crop.h,
                back: 1,
            };
            let src: ID3D11Resource = desktop.cast()?;
            let dst: ID3D11Resource = self.copy.cast()?;
            // SAFETY: crop is inside the desktop image; both textures are on this device.
            unsafe {
                a.gpu
                    .context
                    .CopySubresourceRegion(&dst, 0, 0, 0, 0, &src, 0, Some(&boxed));
            }
            Ok(if info.LastPresentTime > 0 {
                crate::util::qpc_ticks_to_100ns(info.LastPresentTime)
            } else {
                crate::util::qpc_now()
            })
        })();
        drop(resource);
        let _ = unsafe { self.dup.ReleaseFrame() };
        if copied.is_ok() {
            // Submit the tiny copy immediately so DWM's shared-surface GPU fence clears right away,
            // independent of the VideoProcessorBlt that follows on `self.copy`.
            // SAFETY: capture thread owns the immediate context.
            unsafe { a.gpu.context.Flush() };
        }
        copied.map(Grab::Frame)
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
                    crate::util::log(format!(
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
                            crate::util::log(format!(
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
        let reuse = self.spare_buf.take();
        if let Some((width, height, bgra)) = sampler.try_take(reuse) {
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

fn note_frame(a: &CaptureArgs, last_ts: &mut i64, ts: i64) {
    a.stats.frames_seen.fetch_add(1, Relaxed);
    a.stats
        .last_frame_ms
        .store((crate::util::qpc_now() / 10_000) as u64, Relaxed);
    a.stats
        .video_lag_us
        .store((crate::util::qpc_now() - ts) / 10, Relaxed);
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

pub fn run(a: CaptureArgs) -> Result<End> {
    // SAFETY: joins the process MTA for this thread.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let mut dup = Dup::open(&a)?;
    crate::util::log(format!(
        "capture: DXGI desktop duplication at {} fps",
        a.fps
    ));
    if a.hwnd.is_some() {
        crate::util::log(
            "capture: cropped to the game window; paused while another window is in front",
        );
    }
    let mut sink = Sink::new(&a, dup.crop.w, dup.crop.h)?;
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
    while !a.shutdown.load(Relaxed) {
        a.stats
            .loop_beat_ms
            .store((crate::util::qpc_now() / 10_000) as u64, Relaxed);
        if last_win_check.elapsed() >= Duration::from_millis(250) {
            last_win_check = Instant::now();
            if let Some(h) = a.hwnd {
                match window_ok(h) {
                    None => {
                        end = End::Closed;
                        break;
                    }
                    Some(false) => {
                        next_due = 0;
                        last_frame_at = Instant::now();
                        std::thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                    Some(true) => {}
                }
            }
            if dup.refresh_crop(&a)? {
                let aspect = dup.crop.w as f64 / dup.crop.h.max(1) as f64;
                if (aspect / a.aspect - 1.0).abs() > 0.03 {
                    end = End::Aspect;
                    break;
                }
                sink.resize(&a, dup.crop.w, dup.crop.h)?;
            }
        }
        if let Some(h) = a.hwnd {
            if !window_foreground(h) {
                next_due = 0;
                last_frame_at = Instant::now();
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
        }
        sink.poll_sample(&a);
        let now = crate::util::qpc_now();
        // Wake within 1.5 ms of the target slot without burning an extra 1 ms sleep/context switch.
        if next_due != 0 && now + 15_000 < next_due {
            let ms = ((next_due - now) / 10_000).clamp(1, 50) as u64;
            std::thread::sleep(Duration::from_millis(ms));
            continue;
        }
        // Try a non-blocking grab first so we never wait on DWM when a game frame is already ready.
        let mut grab = dup.grab(&a, 0);
        if matches!(grab, Ok(Grab::Timeout)) {
            grab = dup.grab(&a, 16);
        }
        match grab {
            Ok(Grab::Frame(raw_ts)) => {
                // Re-check foreground right after AcquireNextFrame so an Alt-Tab mid-wait never
                // leaks a desktop or other-app frame into the clip or match detector.
                if let Some(h) = a.hwnd {
                    if !window_foreground(h) {
                        next_due = 0;
                        last_frame_at = Instant::now();
                        continue;
                    }
                }
                let ts = if last_push_ts != 0 && raw_ts <= last_push_ts {
                    last_push_ts + 1
                } else {
                    raw_ts
                };
                last_frame_at = Instant::now();
                note_frame(&a, &mut last_ts, ts);
                sink.push(&a, &dup.copy, ts)?;
                last_push_ts = ts;
                let after = crate::util::qpc_now();
                next_due = if next_due == 0 || after > next_due + dur {
                    after + dur
                } else {
                    next_due + dur
                };
                sink.poll_sample(&a);
            }
            Ok(Grab::Timeout) => {
                // Fullscreen mode transitions can stall DXGI duplication on WAIT_TIMEOUT without
                // returning DXGI_ERROR_ACCESS_LOST; drop the old duplication before reopening so
                // DXGI releases its desktop-duplication slot cleanly.
                if last_frame_at.elapsed() >= Duration::from_secs(4)
                    && last_reopen_at.elapsed() >= Duration::from_secs(10)
                    && a.hwnd.is_none_or(window_foreground)
                {
                    last_reopen_at = Instant::now();
                    crate::util::log(
                        "capture: no frames for 4 s while foreground, reopening desktop duplication",
                    );
                    drop(dup);
                    dup = Dup::open(&a)?;
                    sink.resize(&a, dup.crop.w, dup.crop.h)?;
                    next_due = 0;
                }
            }
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                crate::util::log("capture: desktop duplication lost, reopening");
                drop(dup);
                dup = Dup::open(&a)?;
                sink.resize(&a, dup.crop.w, dup.crop.h)?;
                next_due = 0;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(end)
}
