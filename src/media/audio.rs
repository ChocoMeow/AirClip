//! Game audio (process loopback by PID), microphone (default or user-selected device), and
//! user-configured extra application audio sources, aligned on the QPC clock, mixed, AAC encoded.
//! One thread drains WASAPI every ~10 ms (driven by the first live source's event, with a 15 ms fallback)
//! so Windows's small ~20-30 ms process-loopback buffer never overflows, while batching AAC encoding
//! every ~42 ms at below-normal priority (never real-time MMCSS, so it cannot preempt the game or mouse).

use super::aac::Aac;
use super::encoder::{self, MatchPkt, Shared};
use super::gpu::Sendable;
use super::mixer::{self, Queue, BLOCK};
use crate::config::settings::ExtraAudioSource;
use crate::platform::stats::Stats;
use crate::platform::util::{log, qpc_now};
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;
use windows::core::{implement, Error, IUnknown, Interface, Ref, Result, HRESULT, HSTRING};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, E_FAIL, HANDLE};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, BLOB, CLSCTX_ALL, COINIT_MULTITHREADED,
    STGM_READ,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;

/// Output lags real time by this much so late packets still land in the right block (50 ms).
const LAG: i64 = 2400;
/// Encode AAC in 2-block (~42.7 ms) batches so software AAC runs ~23 times/s while WASAPI drains every 10 ms.
const ENCODE_BATCH: i64 = BLOCK as i64 * 2;

pub use crate::config::settings::AudioCfg;

/// An active Windows audio input (microphone) endpoint shown in Settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
}

/// Active microphone devices currently available in Windows.
pub fn list_mic_devices() -> Vec<AudioDevice> {
    // SAFETY: standard WASAPI endpoint enumeration on an STA/MTA thread.
    unsafe {
        let Ok(enumerator): Result<IMMDeviceEnumerator> =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return Vec::new();
        };
        let Ok(collection) = enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE) else {
            return Vec::new();
        };
        let count = collection.GetCount().unwrap_or(0);
        let mut out = Vec::with_capacity(count as usize);
        for i in 0..count {
            let Ok(device) = collection.Item(i) else {
                continue;
            };
            let Ok(raw_id) = device.GetId() else {
                continue;
            };
            let id = raw_id.to_string().unwrap_or_default();
            CoTaskMemFree(Some(raw_id.0.cast()));
            if id.is_empty() {
                continue;
            }
            let name = device
                .OpenPropertyStore(STGM_READ)
                .ok()
                .and_then(|store| store.GetValue(&PKEY_Device_FriendlyName).ok())
                .map(|val| val.to_string())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| id.clone());
            out.push(AudioDevice { id, name });
        }
        out.sort_by_key(|a| a.name.to_lowercase());
        out
    }
}

pub struct AudioArgs {
    pub cfg: AudioCfg,
    /// Game process for process loopback. None records all system audio instead.
    pub pid: Option<u32>,
    pub shared: Arc<Shared>,
    pub stats: Arc<Stats>,
    pub shutdown: Arc<AtomicBool>,
    pub label: String,
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Done(mpsc::Sender<()>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Done_Impl {
    fn ActivateCompleted(&self, _op: Ref<IActivateAudioInterfaceAsyncOperation>) -> Result<()> {
        let _ = self.0.send(());
        Ok(())
    }
}

fn process_client(pid: u32) -> Result<IAudioClient> {
    let params = Box::into_raw(Box::new(AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    }));
    // SAFETY: the PROPVARIANT only borrows `params` (ManuallyDrop, never cleared). `params` is heap
    // allocated and only freed after a completed activation; on timeout it is deliberately leaked
    // (16 bytes) so Windows can never read freed memory.
    unsafe {
        let mut pv = ManuallyDrop::new(PROPVARIANT::default());
        let inner = &mut *pv.Anonymous.Anonymous;
        inner.vt = VT_BLOB;
        inner.Anonymous.blob = BLOB {
            cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
            pBlobData: params.cast(),
        };
        let (tx, rx) = mpsc::channel();
        let handler: IActivateAudioInterfaceCompletionHandler = Done(tx).into();
        let op = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*pv),
            &handler,
        )?;
        rx.recv_timeout(Duration::from_secs(5))
            .map_err(|_| Error::new(E_FAIL, "process loopback activation timed out"))?;
        drop(Box::from_raw(params));
        let (mut hr, mut unknown) = (HRESULT(0), None::<IUnknown>);
        op.GetActivateResult(&mut hr, &mut unknown)?;
        hr.ok()?;
        unknown.ok_or_else(Error::empty)?.cast()
    }
}

fn endpoint_client(flow: EDataFlow, id: Option<&str>) -> Result<IAudioClient> {
    // SAFETY: standard WASAPI endpoint activation.
    unsafe {
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = match id {
            Some(id) => devices.GetDevice(&HSTRING::from(id))?,
            None => devices.GetDefaultAudioEndpoint(flow, eConsole)?,
        };
        device.Activate(CLSCTX_ALL, None)
    }
}

struct Source {
    name: String,
    extra_idx: Option<usize>,
    client: IAudioClient,
    capture: IAudioCaptureClient,
    event: HANDLE,
    queue: Queue,
    scratch: Vec<[i16; 2]>,
    vol: f32,
    dead: bool,
}

impl Source {
    fn open(
        client: IAudioClient,
        loopback: bool,
        name: impl Into<String>,
        vol: f32,
        extra_idx: Option<usize>,
    ) -> Result<Self> {
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: 2,
            nSamplesPerSec: 48_000,
            nAvgBytesPerSec: 48_000 * 4,
            nBlockAlign: 4,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        // SAFETY: format outlives the call; the event is closed in Drop.
        unsafe {
            // Process loopback ignores large hnsBufferDuration requests and keeps a small ~20-30 ms
            // internal buffer, so the loop wakes on this event every ~10 ms to drain without gaps.
            let mut flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            if loopback {
                flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
            }
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &format, None)?;
            let event = CreateEventW(None, false, false, None)?;
            client.SetEventHandle(event)?;
            let capture: IAudioCaptureClient = client.GetService()?;
            Ok(Self {
                name: name.into(),
                extra_idx,
                client,
                capture,
                event,
                queue: Queue::default(),
                scratch: Vec::with_capacity(2048),
                vol,
                dead: false,
            })
        }
    }

    fn drain(&mut self, t0: i64, now: i64, stats: &Stats) {
        // SAFETY: each GetBuffer is matched by ReleaseBuffer; data is copied before release.
        unsafe {
            while !self.dead {
                match self.capture.GetNextPacketSize() {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(e) => return self.kill(e),
                }
                let (mut data, mut frames, mut flags, mut qpc) =
                    (std::ptr::null_mut(), 0u32, 0u32, 0u64);
                if let Err(e) =
                    self.capture
                        .GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))
                {
                    return self.kill(e);
                }
                let n = frames as usize;
                let dur = n as i64 * 10_000_000 / 48_000;
                // Some virtual devices report no timestamp: assume the packet just ended.
                let ts = if qpc == 0 { now - dur } else { qpc as i64 };
                let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
                let before = self.queue.len();
                if silent {
                    self.queue.push(mixer::idx_of(ts, t0), n, None);
                } else {
                    self.scratch.clear();
                    self.scratch.reserve(n);
                    std::ptr::copy_nonoverlapping(
                        data.cast::<[i16; 2]>(),
                        self.scratch.as_mut_ptr(),
                        n,
                    );
                    self.scratch.set_len(n);
                    self.queue
                        .push(mixer::idx_of(ts, t0), n, Some(&self.scratch));
                }
                // Frames added beyond the packet size are silence inserted for a hole; fewer means stale data was trimmed.
                let added = self.queue.len() - before;
                if added > n {
                    stats.a_gap_frames.fetch_add((added - n) as u64, Relaxed);
                } else if added < n {
                    stats
                        .a_overlap_frames
                        .fetch_add((n - added) as u64, Relaxed);
                }
                let _ = self.capture.ReleaseBuffer(frames);
                stats.audio_lag_us.store((now - (ts + dur)) / 10, Relaxed);
            }
        }
    }

    fn kill(&mut self, e: Error) {
        self.dead = true;
        log(format!(
            "audio source '{}' lost: 0x{:08X} {}",
            self.name,
            e.code().0,
            e.message()
        ));
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        // SAFETY: client was started by this thread; handle created in open().
        unsafe {
            let _ = self.client.Stop();
            let _ = CloseHandle(self.event);
        }
    }
}

fn open_game(pid: Option<u32>, vol: f32) -> Result<Source> {
    if let Some(pid) = pid {
        match process_client(pid).and_then(|c| Source::open(c, true, "game", vol, None)) {
            Ok(s) => {
                log(format!(
                    "audio: game sound via process loopback (pid {pid}), other apps are not recorded"
                ));
                return Ok(s);
            }
            Err(e) => log(format!(
                "audio: process loopback unavailable (0x{:08X}); falling back to ALL system sound",
                e.code().0
            )),
        }
    }
    let s = Source::open(endpoint_client(eRender, None)?, true, "system", vol, None)?;
    log("audio: recording all system sound (includes other apps)");
    Ok(s)
}

fn open_mic(device_id: &str, vol: f32) -> Result<Source> {
    let trimmed = device_id.trim();
    if !trimmed.is_empty() {
        match endpoint_client(eCapture, Some(trimmed))
            .and_then(|c| Source::open(c, false, "mic", vol, None))
        {
            Ok(s) => {
                log(format!("audio: microphone ({trimmed}) added"));
                return Ok(s);
            }
            Err(e) => log(format!(
                "audio: selected microphone unavailable (0x{:08X}); falling back to default input device",
                e.code().0
            )),
        }
    }
    let s = Source::open(endpoint_client(eCapture, None)?, false, "mic", vol, None)?;
    log("audio: microphone (default input device) added");
    Ok(s)
}

fn open_extra(src: &ExtraAudioSource, idx: usize) -> Result<Source> {
    let pid = crate::detect::windows::root_pid_for_exes(&src.exe)
        .ok_or_else(|| Error::new(E_FAIL, "process is not running"))?;
    let s =
        process_client(pid).and_then(|c| Source::open(c, true, &src.name, src.gain, Some(idx)))?;
    log(format!(
        "audio: '{}' via process loopback (pid {pid})",
        src.name
    ));
    Ok(s)
}

fn sync_extra_sources(sources: &mut Vec<Source>, cfg: &AudioCfg, start: bool) {
    if sources.iter().any(|s| s.name == "system") {
        return;
    }
    for (idx, extra) in cfg.extra_sources.iter().enumerate() {
        if !extra.enabled || extra.exe.iter().all(|e| e.trim().is_empty()) {
            continue;
        }
        if sources.iter().any(|s| s.extra_idx == Some(idx) && !s.dead) {
            continue;
        }
        sources.retain(|s| s.extra_idx != Some(idx));
        match open_extra(extra, idx) {
            Ok(s) => {
                // SAFETY: the client was initialised on this thread.
                if !start || unsafe { s.client.Start() }.is_ok() {
                    sources.push(s);
                }
            }
            Err(_) if !start => log(format!(
                "audio: '{}' is not running yet; it will be added when it starts",
                extra.name
            )),
            Err(_) => {}
        }
    }
}

pub fn run(a: AudioArgs) -> Result<()> {
    // SAFETY: joins the process MTA for this thread. Intentionally stays at the process's
    // below-normal priority instead of MMCSS real-time so software AAC encoding never preempts the game.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }

    let mut sources: Vec<Source> = Vec::new();
    if a.cfg.game {
        match open_game(a.pid, a.cfg.game_gain) {
            Ok(s) => sources.push(s),
            Err(e) => log(format!(
                "[{}] no game audio: 0x{:08X} {}",
                a.label,
                e.code().0,
                e.message()
            )),
        }
    }
    if a.cfg.mic {
        match open_mic(&a.cfg.mic_device, a.cfg.mic_gain) {
            Ok(s) => sources.push(s),
            Err(e) => log(format!(
                "[{}] no microphone: 0x{:08X} {}",
                a.label,
                e.code().0,
                e.message()
            )),
        }
    }
    sync_extra_sources(&mut sources, &a.cfg, false);
    let has_enabled_extra = a.cfg.extra_sources.iter().any(|s| s.enabled);
    if sources.is_empty() && !has_enabled_extra {
        log(format!(
            "[{}] no audio source available, recording video only",
            a.label
        ));
        return Ok(());
    }

    let mut aac = Aac::new(a.cfg.kbps)?;
    if let Ok(mut t) = a.shared.audio_type.lock() {
        *t = Some(Sendable(aac.out_type.clone()));
    }

    // The shared timeline starts now; every source is placed on it by its own QPC packet timestamps.
    let t0 = qpc_now();
    // SAFETY: clients are initialised above.
    unsafe {
        for s in &sources {
            s.client.Start()?;
        }
    }
    let offset = a.cfg.offset_ms * 10_000;
    let (mut out_idx, mut mixed, mut pcm) = (
        0i64,
        vec![0i32; BLOCK * 2],
        Vec::<i16>::with_capacity(BLOCK * 2 * 4),
    );
    let mut last_extra_try = std::time::Instant::now();
    while !a.shutdown.load(Relaxed) {
        if let Some(ev) = sources.iter().find(|s| !s.dead).map(|s| s.event) {
            // SAFETY: event handle belongs to a live Source owned by this thread.
            unsafe {
                WaitForSingleObject(ev, 15);
            }
        } else {
            std::thread::sleep(Duration::from_millis(10));
        }
        let now = qpc_now();
        if has_enabled_extra && last_extra_try.elapsed() >= Duration::from_secs(5) {
            last_extra_try = std::time::Instant::now();
            sync_extra_sources(&mut sources, &a.cfg, true);
        }
        for s in sources.iter_mut() {
            s.drain(t0, now, &a.stats);
        }
        let ready_until = mixer::idx_of(now, t0) - LAG;
        if out_idx + ENCODE_BATCH > ready_until {
            continue;
        }
        let batch_start = out_idx;
        pcm.clear();
        while out_idx + BLOCK as i64 <= ready_until {
            mixed.fill(0);
            for s in sources.iter_mut().filter(|s| !s.dead) {
                s.queue.take(out_idx, BLOCK, s.vol, &mut mixed);
            }
            pcm.extend(mixed.iter().map(|&m| mixer::clamp16(m)));
            out_idx += BLOCK as i64;
        }
        if !pcm.is_empty() {
            let pts = mixer::ts_of(batch_start, t0) + offset;
            aac.encode(&pcm, pts, |p| {
                a.stats.a_packets.fetch_add(1, Relaxed);
                a.stats.a_bytes.fetch_add(p.data.len() as u64, Relaxed);
                encoder::offer_match(&a.shared, MatchPkt::Audio(p.clone()));
                if let Ok(mut r) = a.shared.audio.lock() {
                    r.push(p);
                }
            })?;
        }
    }
    drop(sources);
    Ok(())
}
