//! Windows Graphics Capture of the primary monitor. Frame pool of 3, event driven, paced to the target fps.

use crate::apex::SampleFrame;
use crate::convert::Converter;
use crate::encoder::Job;
use crate::gpu::{self, Gpu, Sendable, Slots};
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
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Texture2D, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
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
    /// When set, about every 500 ms a downscaled BGRA copy is sent for Apex match detection.
    pub sample_tx: Option<SyncSender<SampleFrame>>,
}

const SAMPLE_W: u32 = 960;
const SAMPLE_GAP: i64 = 5_000_000; // 0.5 s in 100 ns units

fn read_sample(
    gpu: &Gpu,
    src: &ID3D11Texture2D,
    staging: &mut Option<(u32, u32, ID3D11Texture2D)>,
    src_w: u32,
    src_h: u32,
) -> Option<SampleFrame> {
    if staging
        .as_ref()
        .is_none_or(|(w, h, _)| *w != src_w || *h != src_h)
    {
        *staging = gpu::staging(&gpu.device, src_w, src_h, DXGI_FORMAT_B8G8R8A8_UNORM)
            .ok()
            .map(|t| (src_w, src_h, t));
    }
    let staging = &staging.as_ref()?.2;
    // SAFETY: both textures are BGRA of the same size; Map waits for the copy to finish.
    unsafe {
        gpu.context.CopyResource(staging, src);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        gpu.context
            .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .ok()?;
        let pitch = mapped.RowPitch;
        let bytes = pitch as usize * src_h as usize;
        let slice = std::slice::from_raw_parts(mapped.pData.cast::<u8>(), bytes);
        let frame = SampleFrame::from_mapped(slice, src_w, src_h, pitch, SAMPLE_W);
        gpu.context.Unmap(staging, 0);
        frame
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
    // SAFETY: COM/WinRT objects are created and used on this thread; the frame pool is free-threaded.
    unsafe {
        let item = &a.item.0;
        let dxgi: IDXGIDevice = a.gpu.device.cast()?;
        let device: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast()?;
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
        let _ = session.SetIsBorderRequired(false); // Win11 only; Win10 shows a yellow frame
        let _ = session.SetIsCursorCaptureEnabled(false);
        // Ask Windows itself not to deliver more frames than we will use (a 240 fps game would otherwise
        // wake this thread 240 times a second). Newer Windows only; older ones just ignore the request.
        let limited = session.SetMinUpdateInterval(windows::Foundation::TimeSpan {
            Duration: 10_000_000 / a.fps as i64,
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

        let mut conv = Converter::new(
            &a.gpu,
            size.Width as u32,
            size.Height as u32,
            a.out_w,
            a.out_h,
        )?;
        let dur = 10_000_000i64 / a.fps as i64;
        let (mut next_due, mut last_ts, mut last_sample) = (0i64, 0i64, 0i64);
        let mut staging = None;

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
                a.stats.frames_seen.fetch_add(1, Relaxed);
                a.stats
                    .last_frame_ms
                    .store((crate::util::qpc_now() / 10_000) as u64, Relaxed);
                a.stats
                    .video_lag_us
                    .store((crate::util::qpc_now() - ts) / 10, Relaxed);
                if last_ts != 0 {
                    a.stats.interval.add((ts - last_ts) as f64 / 10_000.0);
                }
                last_ts = ts;

                // Pace to the target rate. The 25 % tolerance stops a 60 fps source from losing
                // random frames to jitter when the target is also 60 fps.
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
                    // Resolution or window size changed. A different aspect ratio would distort the fixed
                    // output size, so end the session and let the controller restart it.
                    let new_aspect = content.Width as f64 / content.Height.max(1) as f64;
                    if (new_aspect / a.aspect - 1.0).abs() > 0.03 {
                        frame.Close()?;
                        end = End::Aspect;
                        break 'run;
                    }
                    size = content;
                    pool.Recreate(&device, format, 3, size)?;
                    conv = Converter::new(
                        &a.gpu,
                        size.Width as u32,
                        size.Height as u32,
                        a.out_w,
                        a.out_h,
                    )?;
                    frame.Close()?;
                    continue;
                }

                // Take a free output slot. None free means the encoder is behind: drop, never queue.
                let Ok(slot) = a.free_rx.try_recv() else {
                    a.stats.pool_drops.fetch_add(1, Relaxed);
                    frame.Close()?;
                    continue;
                };
                let started = Instant::now();
                let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
                let tex: ID3D11Texture2D = access.GetInterface()?;
                let result = conv.convert(&tex, &a.slots.0[slot]);
                if let Some(tx) = &a.sample_tx {
                    if last_sample == 0 || ts - last_sample >= SAMPLE_GAP {
                        last_sample = ts;
                        if let Some(sample) = read_sample(
                            &a.gpu,
                            &tex,
                            &mut staging,
                            size.Width.max(2) as u32,
                            size.Height.max(2) as u32,
                        ) {
                            let _ = tx.try_send(sample);
                        }
                    }
                }
                frame.Close()?;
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
            }
        }
        let _ = session.Close();
        let _ = pool.Close();
        let _ = CloseHandle(event);
        Ok(end)
    }
}
