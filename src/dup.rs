//! DXGI Desktop Duplication for Windows 10: no yellow border, and frames are taken at the recording fps.

use crate::capture::{note_frame, CaptureArgs, End, Sink};
use crate::gpu;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;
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
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, HMONITOR, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsIconic, IsWindow, IsWindowVisible};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Crop {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

struct Dup {
    dup: IDXGIOutputDuplication,
    monitor: HMONITOR,
    desk: (u32, u32),
    copy: ID3D11Texture2D,
    crop: Crop,
}

fn hwnd(h: isize) -> HWND {
    HWND(h as *mut _)
}

fn even(v: u32) -> u32 {
    v.max(2) & !1
}

fn monitor_of(a: &CaptureArgs) -> HMONITOR {
    match a.hwnd {
        Some(h) => unsafe { MonitorFromWindow(hwnd(h), MONITOR_DEFAULTTONEAREST) },
        None => a.gpu.monitor,
    }
}

fn crop_for(a: &CaptureArgs, monitor: HMONITOR, desk_w: u32, desk_h: u32) -> Result<Crop> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: info is a valid out-param.
    if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        return Err(windows::core::Error::empty());
    }
    let mon = info.rcMonitor;
    let mut r = mon;
    if let Some(h) = a.hwnd {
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
        let monitor = monitor_of(a);
        let output = output_for(monitor, a.gpu.luid)?;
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
        let crop = crop_for(a, monitor, desk.0, desk.1)?;
        Ok(Self {
            copy: gpu::texture(&a.gpu.device, crop.w, crop.h, DXGI_FORMAT_B8G8R8A8_UNORM)?,
            dup,
            monitor,
            desk,
            crop,
        })
    }

    fn refresh_crop(&mut self, a: &CaptureArgs) -> Result<bool> {
        let crop = crop_for(a, self.monitor, self.desk.0, self.desk.1)?;
        if crop == self.crop {
            return Ok(false);
        }
        if crop.w != self.crop.w || crop.h != self.crop.h {
            self.copy = gpu::texture(&a.gpu.device, crop.w, crop.h, DXGI_FORMAT_B8G8R8A8_UNORM)?;
        }
        self.crop = crop;
        Ok(true)
    }

    fn grab(&mut self, a: &CaptureArgs, timeout_ms: u32) -> Result<Option<i64>> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None::<IDXGIResource>;
        match unsafe {
            self.dup
                .AcquireNextFrame(timeout_ms, &mut info, &mut resource)
        } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
            Err(e) => return Err(e),
        }
        let copied = (|| -> Result<i64> {
            let desktop: ID3D11Texture2D =
                resource.ok_or_else(windows::core::Error::empty)?.cast()?;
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
        let _ = unsafe { self.dup.ReleaseFrame() };
        copied.map(Some)
    }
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

pub fn run(a: &CaptureArgs) -> Result<End> {
    let mut dup = Dup::open(a)?;
    crate::util::log(format!(
        "capture: DXGI desktop duplication at {} fps, no yellow border",
        a.fps
    ));
    let mut sink = Sink::new(a, dup.crop.w, dup.crop.h)?;
    let dur = 10_000_000i64 / a.fps.max(1) as i64;
    let (mut next_due, mut last_ts, mut have) = (0i64, 0i64, false);
    let mut end = End::Shutdown;
    while !a.shutdown.load(Relaxed) {
        a.stats
            .loop_beat_ms
            .store((crate::util::qpc_now() / 10_000) as u64, Relaxed);
        if let Some(h) = a.hwnd {
            match window_ok(h) {
                None => {
                    end = End::Closed;
                    break;
                }
                Some(false) => {
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
                Some(true) => {}
            }
        }
        if dup.refresh_crop(a)? {
            let aspect = dup.crop.w as f64 / dup.crop.h.max(1) as f64;
            if (aspect / a.aspect - 1.0).abs() > 0.03 {
                end = End::Aspect;
                break;
            }
            sink.resize(a, dup.crop.w, dup.crop.h)?;
        }
        let now = crate::util::qpc_now();
        if next_due != 0 && now < next_due {
            let ms = ((next_due - now) / 10_000).clamp(1, 50) as u64;
            std::thread::sleep(Duration::from_millis(ms));
            continue;
        }
        match dup.grab(a, 20) {
            Ok(frame) => {
                let ts = frame.unwrap_or(now);
                if frame.is_some() {
                    have = true;
                    note_frame(a, &mut last_ts, ts);
                }
                if !have {
                    continue;
                }
                if ts + dur / 4 < next_due {
                    a.stats.pace_drops.fetch_add(1, Relaxed);
                    continue;
                }
                next_due = if ts > next_due + dur {
                    ts + dur
                } else {
                    next_due + dur
                };
                sink.push(a, &dup.copy, ts)?;
            }
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                crate::util::log("capture: desktop duplication lost, reopening");
                dup = Dup::open(a)?;
                sink.resize(a, dup.crop.w, dup.crop.h)?;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(end)
}
