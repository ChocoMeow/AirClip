//! Windows Graphics Capture of the game window. On Windows 10 the yellow border cannot be turned off,
//! so that case is handed to DXGI Desktop Duplication (`dup.rs`).

use crate::apex::SampleFrame;
use crate::convert::{Converter, Sampler};
use crate::encoder::Job;
use crate::gpu::{Gpu, Sendable, Slots};
use crate::stats::Stats;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, Sender, SyncSender, TrySendError};
use std::sync::Arc;
use std::time::Instant;
use windows::core::{IInspectable, Interface, Result};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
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
    pub item: Sendable<GraphicsCaptureItem>,
    /// Game window, or None when capturing the primary monitor.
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
    /// When set, about every 1 s a downscaled BGRA copy is sent for Apex match detection.
    pub sample_tx: Option<SyncSender<SampleFrame>>,
}

const SAMPLE_W: u32 = 1280;
const SAMPLE_GAP: i64 = 10_000_000; // 1 s in 100 ns units

fn sample_size(src_w: u32, src_h: u32) -> (u32, u32) {
    let w = SAMPLE_W.min(src_w.max(2)) & !1;
    let h = ((w as u64 * src_h.max(2) as u64 / src_w.max(1) as u64) as u32).max(2) & !1;
    (w, h)
}

/// GPU convert + optional Apex sample + encoder hand-off. Shared by WGC and DXGI.
pub(crate) struct Sink {
    conv: Converter,
    sampler: Option<Sampler>,
    last_sample: i64,
}

impl Sink {
    pub fn new(a: &CaptureArgs, src_w: u32, src_h: u32) -> Result<Self> {
        let sampler = a.sample_tx.as_ref().and_then(|_| {
            let (sw, sh) = sample_size(src_w, src_h);
            Sampler::new(&a.gpu, src_w, src_h, sw, sh)
                .inspect_err(|e| {
                    crate::util::log(format!(
                        "apex sample: GPU downscale unavailable (0x{:08X}), match detection paused",
                        e.code().0
                    ));
                })
                .ok()
        });
        Ok(Self {
            conv: Converter::new(&a.gpu, src_w, src_h, a.out_w, a.out_h)?,
            sampler,
            last_sample: 0,
        })
    }

    pub fn resize(&mut self, a: &CaptureArgs, src_w: u32, src_h: u32) -> Result<()> {
        *self = Self::new(a, src_w, src_h)?;
        Ok(())
    }

    pub fn push(&mut self, a: &CaptureArgs, tex: &ID3D11Texture2D, ts: i64) -> Result<()> {
        let Ok(slot) = a.free_rx.try_recv() else {
            a.stats.pool_drops.fetch_add(1, Relaxed);
            return Ok(());
        };
        let started = Instant::now();
        let result = self.conv.convert(tex, &a.slots.0[slot]);
        if let (Some(tx), Some(sampler)) = (&a.sample_tx, self.sampler.as_mut()) {
            if let Some((width, height, bgra)) = sampler.try_take() {
                let _ = tx.try_send(SampleFrame {
                    width,
                    height,
                    bgra,
                });
            }
            if !sampler.pending() && (self.last_sample == 0 || ts - self.last_sample >= SAMPLE_GAP)
            {
                self.last_sample = ts;
                let _ = sampler.kick(tex);
            }
        }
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
}

pub(crate) fn note_frame(a: &CaptureArgs, last_ts: &mut i64, ts: i64) {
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

fn d3d_device(a: &CaptureArgs) -> Result<IDirect3DDevice> {
    let dxgi: IDXGIDevice = a.gpu.device.cast()?;
    // SAFETY: the DXGI device belongs to the capture GPU.
    unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast() }
}

/// True when this Windows build can hide the Graphics Capture yellow border.
fn can_hide_border(a: &CaptureArgs) -> bool {
    let Ok(device) = d3d_device(a) else {
        return false;
    };
    let Ok(size) = a.item.0.Size() else {
        return false;
    };
    let Ok(pool) = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        1,
        size,
    ) else {
        return false;
    };
    let ok = pool.CreateCaptureSession(&a.item.0).ok().is_some_and(|s| {
        let ok = s.SetIsBorderRequired(false).is_ok();
        let _ = s.Close();
        ok
    });
    let _ = pool.Close();
    ok
}

fn run_wgc(a: &CaptureArgs) -> Result<End> {
    // SAFETY: COM/WinRT objects are created and used on this thread; the frame pool is free-threaded.
    unsafe {
        let item = &a.item.0;
        let device = d3d_device(a)?;
        let mut size = item.Size()?;
        let format = DirectXPixelFormat::B8G8R8A8UIntNormalized;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&device, format, 3, size)?;

        let event = CreateEventW(None, false, false, None)?;
        let raw = event.0 as isize;
        pool.FrameArrived(
            &TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |_, _| {
                let _ = SetEvent(HANDLE(raw as *mut _));
                Ok(())
            }),
        )?;

        let closed = Arc::new(AtomicBool::new(false));
        let closed_flag = closed.clone();
        item.Closed(
            &TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
                closed_flag.store(true, Relaxed);
                let _ = SetEvent(HANDLE(raw as *mut _));
                Ok(())
            }),
        )?;

        let session = pool.CreateCaptureSession(item)?;
        if session.SetIsBorderRequired(false).is_err() {
            crate::util::log("capture: this Windows version cannot hide the yellow capture border");
        }
        let _ = session.SetIsCursorCaptureEnabled(false);
        let limited = session.SetMinUpdateInterval(windows::Foundation::TimeSpan {
            Duration: 10_000_000 / a.fps.max(1) as i64,
        });
        crate::util::log(if limited.is_ok() {
            format!(
                "capture: Windows asked to deliver at most {} frames per second",
                a.fps
            )
        } else {
            "capture: frame-rate limit not supported by this Windows version, surplus frames are discarded by the app".to_string()
        });
        session.StartCapture()?;

        let mut sink = Sink::new(a, size.Width.max(2) as u32, size.Height.max(2) as u32)?;
        let dur = 10_000_000i64 / a.fps.max(1) as i64;
        let (mut next_due, mut last_ts) = (0i64, 0i64);
        let mut end = End::Shutdown;
        'run: while !a.shutdown.load(Relaxed) {
            WaitForSingleObject(event, 200);
            a.stats
                .loop_beat_ms
                .store((crate::util::qpc_now() / 10_000) as u64, Relaxed);
            if closed.load(Relaxed) {
                end = End::Closed;
                break;
            }
            while let Ok(frame) = pool.TryGetNextFrame() {
                let ts = frame.SystemRelativeTime()?.Duration;
                note_frame(a, &mut last_ts, ts);
                if ts + dur / 4 < next_due {
                    a.stats.pace_drops.fetch_add(1, Relaxed);
                    frame.Close()?;
                    continue;
                }
                next_due = if ts > next_due + dur {
                    ts + dur
                } else {
                    next_due + dur
                };

                let content = frame.ContentSize()?;
                if content.Width != size.Width || content.Height != size.Height {
                    let new_aspect = content.Width as f64 / content.Height.max(1) as f64;
                    if (new_aspect / a.aspect - 1.0).abs() > 0.03 {
                        frame.Close()?;
                        end = End::Aspect;
                        break 'run;
                    }
                    size = content;
                    pool.Recreate(&device, format, 3, size)?;
                    sink.resize(a, size.Width.max(2) as u32, size.Height.max(2) as u32)?;
                    frame.Close()?;
                    continue;
                }

                let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
                let tex: ID3D11Texture2D = access.GetInterface()?;
                let pushed = sink.push(a, &tex, ts);
                frame.Close()?;
                pushed?;
            }
        }
        let _ = session.Close();
        let _ = pool.Close();
        let _ = CloseHandle(event);
        Ok(end)
    }
}

pub fn run(a: CaptureArgs) -> Result<End> {
    // SAFETY: joins the process MTA for this thread.
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(
            None,
            windows::Win32::System::Com::COINIT_MULTITHREADED,
        );
    }
    if !can_hide_border(&a) {
        match crate::dup::run(&a) {
            Ok(end) => return Ok(end),
            Err(e) => crate::util::log(format!(
                "capture: DXGI desktop duplication unavailable (0x{:08X} {}), falling back to Windows Graphics Capture",
                e.code().0,
                e.message()
            )),
        }
    }
    run_wgc(&a)
}
