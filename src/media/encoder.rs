//! Hardware H.264 encoding through the vendor's asynchronous Media Foundation transform.
//! One thread, event driven: it sleeps until either the MFT or the capture thread wakes it.

use super::gpu::{Gpu, Sendable, Slots};
use super::ring::{AudioRing, Packet, Ring};
use crate::platform::stats::Stats;
use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use windows::core::{implement, Error, Interface, Ref, Result, GUID, PWSTR};
use windows::Win32::Foundation::{CloseHandle, E_FAIL, E_NOTIMPL, HANDLE, LUID, WAIT_TIMEOUT};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject, INFINITE};
use windows::Win32::System::Variant::VARIANT;

pub struct Job {
    pub slot: usize,
    pub pts: i64,
    pub arrived: Instant,
}

#[derive(Clone, Copy)]
pub struct Params {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
}

/// Encoded packet headed for a full-match file. Dropped if the writer falls behind.
#[derive(Clone)]
pub enum MatchPkt {
    Video(Packet),
    Audio(Packet),
}

/// Shared with the main thread so a clip can be written at any time.
pub struct Shared {
    pub ring: Mutex<Ring>,
    pub media_type: Mutex<Option<Sendable<IMFMediaType>>>,
    pub encoder_name: Mutex<String>,
    pub audio: Mutex<AudioRing>,
    pub audio_type: Mutex<Option<Sendable<IMFMediaType>>>,
    pub match_out: Mutex<Option<SyncSender<MatchPkt>>>,
}

pub fn offer_match(shared: &Shared, pkt: MatchPkt) {
    if let Ok(g) = shared.match_out.lock() {
        if let Some(tx) = g.as_ref() {
            let _ = tx.try_send(pkt);
        }
    }
}

pub struct Wake(isize);
impl Wake {
    pub fn new() -> Result<Self> {
        // SAFETY: creates an auto-reset event; closed in Drop.
        Ok(Self(
            unsafe { CreateEventW(None, false, false, None)? }.0 as isize,
        ))
    }
    pub fn set(&self) {
        // SAFETY: the handle stays valid until Drop.
        unsafe {
            let _ = SetEvent(HANDLE(self.0 as *mut _));
        }
    }
    fn raw(&self) -> HANDLE {
        HANDLE(self.0 as *mut _)
    }
}
impl Drop for Wake {
    fn drop(&mut self) {
        // SAFETY: handle created in new().
        unsafe {
            let _ = CloseHandle(self.raw());
        }
    }
}

#[implement(IMFAsyncCallback)]
struct EventCallback {
    slot: Arc<Mutex<Option<Sendable<IMFAsyncResult>>>>,
    wake: Arc<Wake>,
}

impl IMFAsyncCallback_Impl for EventCallback_Impl {
    fn GetParameters(&self, _flags: *mut u32, _queue: *mut u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn Invoke(&self, result: Ref<IMFAsyncResult>) -> Result<()> {
        if let Ok(mut s) = self.slot.lock() {
            *s = result.as_ref().cloned().map(Sendable);
        }
        self.wake.set();
        Ok(())
    }
}

pub fn hardware_encoders(luid: LUID) -> Result<Vec<(String, IMFActivate)>> {
    // SAFETY: MFTEnum2 returns a CoTaskMem array of `count` activates that we take ownership of.
    unsafe {
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 1)?;
        let attrs = attrs.ok_or_else(Error::empty)?;
        let bytes =
            std::slice::from_raw_parts((&luid as *const LUID).cast::<u8>(), size_of::<LUID>());
        attrs.SetBlob(&MFT_ENUM_ADAPTER_LUID, bytes)?;
        let output = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };
        let mut array: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0;
        MFTEnum2(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&output),
            &attrs,
            &mut array,
            &mut count,
        )?;
        let mut list = Vec::new();
        for i in 0..count as usize {
            if let Some(a) = std::ptr::read(array.add(i)) {
                let (mut name, mut len) = (PWSTR::null(), 0);
                let mut label = String::from("(unnamed)");
                if a.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut name, &mut len)
                    .is_ok()
                {
                    label = name.to_string().unwrap_or(label);
                    CoTaskMemFree(Some(name.0 as *const _));
                }
                list.push((label, a));
            }
        }
        CoTaskMemFree(Some(array as *const _));
        Ok(list)
    }
}

fn video_type(subtype: GUID, p: &Params) -> Result<IMFMediaType> {
    // SAFETY: plain attribute setting on a new media type. BT.709 limited range matches the converter.
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, (p.width as u64) << 32 | p.height as u64)?;
        t.SetUINT64(&MF_MT_FRAME_RATE, (p.fps as u64) << 32 | 1)?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, 1u64 << 32 | 1)?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        Ok(t)
    }
}

pub struct EncoderArgs {
    pub gpu: Arc<Gpu>,
    pub params: Params,
    pub slots: Arc<Slots>,
    pub jobs: Receiver<Job>,
    pub free_tx: Sender<usize>,
    pub wake: Arc<Wake>,
    pub stop: Arc<AtomicBool>,
    pub shared: Arc<Shared>,
    pub stats: Arc<Stats>,
    pub ready: Sender<std::result::Result<String, String>>,
}

pub fn run(a: EncoderArgs) -> Result<()> {
    // SAFETY: MTA is already initialised process wide; this just joins it for this thread.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    run_inner(a)
}

fn run_inner(a: EncoderArgs) -> Result<()> {
    let p = a.params;
    // SAFETY: follows the asynchronous-MFT contract: one ProcessInput per NeedInput, one ProcessOutput per HaveOutput.
    unsafe {
        let (name, activate) = hardware_encoders(a.gpu.luid)?
            .into_iter()
            .next()
            .ok_or_else(|| {
                Error::new(E_FAIL, "no hardware H.264 encoder on the display adapter")
            })?;
        let mft: IMFTransform = activate.ActivateObject()?;
        mft.GetAttributes()?
            .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;

        let (mut token, mut manager) = (0, None);
        MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
        let manager = manager.ok_or_else(Error::empty)?;
        manager.ResetDevice(&a.gpu.device, token)?;
        mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;

        let codec: ICodecAPI = mft.cast()?;
        let settings: [(&str, GUID, VARIANT); 6] = [
            (
                "CBR",
                CODECAPI_AVEncCommonRateControlMode,
                VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32),
            ),
            (
                "bitrate",
                CODECAPI_AVEncCommonMeanBitRate,
                VARIANT::from(p.bitrate),
            ),
            (
                "low latency",
                CODECAPI_AVLowLatencyMode,
                VARIANT::from(true),
            ),
            // 0 = maximum speed / minimal 3D-shader AQ/lookahead overhead on older GPUs (e.g. Pascal).
            (
                "fastest",
                CODECAPI_AVEncCommonQualityVsSpeed,
                VARIANT::from(0u32),
            ),
            ("1 s GOP", CODECAPI_AVEncMPVGOPSize, VARIANT::from(p.fps)),
            (
                "no B-frames",
                CODECAPI_AVEncMPVDefaultBPictureCount,
                VARIANT::from(0u32),
            ),
        ];
        let mut note = String::new();
        let mut bframes_failed = false;
        for (label, key, value) in &settings {
            if codec.SetValue(key, value).is_err() {
                if *label == "no B-frames" {
                    bframes_failed = true;
                } else {
                    note += &format!(" [{label} rejected]");
                }
            }
        }

        let out_type = video_type(MFVideoFormat_H264, &p)?;
        out_type.SetUINT32(&MF_MT_AVG_BITRATE, p.bitrate)?;
        out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
        mft.SetOutputType(0, &out_type, 0)?;
        if bframes_failed
            && codec
                .SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &VARIANT::from(0u32))
                .is_err()
        {
            note += " [no B-frames rejected]";
        }
        mft.SetInputType(0, &video_type(MFVideoFormat_NV12, &p)?, 0)?;

        // Cache output stream sample ownership once (refreshed on stream change) to avoid
        // querying GetOutputStreamInfo and allocating COM buffers on every encoded frame.
        let make_out_sample = |mft: &IMFTransform| -> Result<Option<(IMFSample, IMFMediaBuffer)>> {
            let info = mft.GetOutputStreamInfo(0)?;
            let provides = info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                    as u32
                != 0;
            if provides {
                Ok(None)
            } else {
                let buf = MFCreateMemoryBuffer(info.cbSize.max(65536))?;
                let s = MFCreateSample()?;
                s.AddBuffer(&buf)?;
                Ok(Some((s, buf)))
            }
        };
        let mut out_holder = make_out_sample(&mft)?;

        // One reusable sample per slot, each wrapping its texture, so no COM allocation per frame.
        let mut samples: Vec<IMFSample> = Vec::new();
        for tex in a.slots.0.iter() {
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, tex, 0, false)?;
            buffer.SetCurrentLength(buffer.cast::<IMF2DBuffer>()?.GetContiguousLength()?)?;
            let s = MFCreateSample()?;
            s.AddBuffer(&buffer)?;
            samples.push(s);
        }

        let generator: IMFMediaEventGenerator = mft.cast()?;
        let pending: Arc<Mutex<Option<Sendable<IMFAsyncResult>>>> = Arc::new(Mutex::new(None));
        let callback: IMFAsyncCallback = EventCallback {
            slot: pending.clone(),
            wake: a.wake.clone(),
        }
        .into();
        generator.BeginGetEvent(&callback, None)?;
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        *a.shared.encoder_name.lock().map_err(|_| Error::empty())? = name.clone();
        let _ = a.ready.send(Ok(format!("{name}{note}")));

        let frame_dur = 10_000_000i64 / p.fps as i64;
        let (mut credits, mut draining) = (0u32, false);
        let mut inflight: VecDeque<(i64, usize, Instant)> = VecDeque::new();

        'outer: loop {
            // While draining, never wait forever on a stuck driver.
            if WaitForSingleObject(a.wake.raw(), if draining { 3000 } else { INFINITE })
                == WAIT_TIMEOUT
            {
                break 'outer;
            }

            let result = pending.lock().map_err(|_| Error::empty())?.take();
            if let Some(res) = result {
                let event = generator.EndGetEvent(&res.0)?;
                event.GetStatus()?.ok()?;
                let kind = event.GetType()? as i32;
                if kind == METransformNeedInput.0 {
                    credits += 1;
                } else if kind == METransformHaveOutput.0 {
                    let own = if let Some((s, buf)) = &out_holder {
                        buf.SetCurrentLength(0)?;
                        Some(s.clone())
                    } else {
                        None
                    };
                    let mut out = [MFT_OUTPUT_DATA_BUFFER {
                        pSample: ManuallyDrop::new(own),
                        ..Default::default()
                    }];
                    let mut status = 0;
                    let r = mft.ProcessOutput(0, &mut out, &mut status);
                    let sample = ManuallyDrop::take(&mut out[0].pSample);
                    drop(ManuallyDrop::take(&mut out[0].pEvents));
                    match r {
                        Ok(()) => {
                            let sample = sample.ok_or_else(Error::empty)?;
                            let mut pts = sample.GetSampleTime().unwrap_or(0);
                            if pts == 0 {
                                // Some drivers do not echo the input timestamp; output order equals input order.
                                pts = inflight.front().map_or(0, |f| f.0);
                            }
                            let key =
                                sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
                            let buffer = sample.ConvertToContiguousBuffer()?;
                            let (mut ptr, mut len) = (std::ptr::null_mut(), 0);
                            buffer.Lock(&mut ptr, None, Some(&mut len))?;
                            let data: Arc<[u8]> =
                                Arc::from(std::slice::from_raw_parts(ptr, len as usize));
                            buffer.Unlock()?;

                            if a.shared
                                .media_type
                                .lock()
                                .map_err(|_| Error::empty())?
                                .is_none()
                            {
                                *a.shared.media_type.lock().map_err(|_| Error::empty())? =
                                    mft.GetOutputCurrentType(0).ok().map(Sendable);
                            }
                            // Return every slot at or before this packet; output order equals input order (no B-frames).
                            let mut arrived = None;
                            while inflight.front().is_some_and(|f| f.0 <= pts) {
                                if let Some((t, slot, at)) = inflight.pop_front() {
                                    if t == pts {
                                        arrived = Some(at);
                                    }
                                    let _ = a.free_tx.send(slot);
                                }
                            }
                            if let Some(at) = arrived {
                                a.stats.encode_ms.add(at.elapsed().as_secs_f64() * 1000.0);
                            }
                            a.stats.packets.fetch_add(1, Relaxed);
                            a.stats.bytes.fetch_add(len as u64, Relaxed);
                            if key {
                                a.stats.keyframes.fetch_add(1, Relaxed);
                            }
                            let packet = Packet {
                                data,
                                pts,
                                duration: frame_dur,
                                key,
                            };
                            offer_match(&a.shared, MatchPkt::Video(packet.clone()));
                            a.shared
                                .ring
                                .lock()
                                .map_err(|_| Error::empty())?
                                .push(packet);
                        }
                        Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                            mft.SetOutputType(0, &mft.GetOutputAvailableType(0, 0)?, 0)?;
                            out_holder = make_out_sample(&mft)?;
                            *a.shared.media_type.lock().map_err(|_| Error::empty())? =
                                mft.GetOutputCurrentType(0).ok().map(Sendable);
                        }
                        Err(e) => return Err(e),
                    }
                } else if kind == METransformDrainComplete.0 {
                    break 'outer;
                }
                generator.BeginGetEvent(&callback, None)?;
            }

            if a.stop.load(Relaxed) && !draining {
                draining = true;
                mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)?;
                mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)?;
            }
            while credits > 0 && !draining {
                let Ok(job) = a.jobs.try_recv() else { break };
                let s = &samples[job.slot];
                s.SetSampleTime(job.pts)?;
                s.SetSampleDuration(frame_dur)?;
                mft.ProcessInput(0, s, 0)?;
                inflight.push_back((job.pts, job.slot, job.arrived));
                a.stats.submitted.fetch_add(1, Relaxed);
                credits -= 1;
            }
        }
        let _ = activate.ShutdownObject();
    }
    Ok(())
}
