//! One recording session = one game window: capture thread + encoder thread + ring buffer.
//! Created when a game appears, stopped (and everything released) when it goes away.

use super::audio::{self, AudioArgs};
use super::capture::{self, End};
use super::encoder::{self, MatchPkt, Params, Shared, Wake};
use super::gpu::{self, Slots};
use super::mp4::{self, Stream};
use super::ring::{AudioRing, Ring};
use crate::detect::match_detect::{Action, Detector, MatchMode, MatchRule, Probe, SampleFrame};
use crate::platform::stats::Stats;
use crate::platform::util::{
    clip_path, clip_path_named, cpu_time, free_bytes, log, memory_mb, qpc_now,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{channel, sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::core::Result;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;

const POOL: usize = 3; // frames in flight between capture and encoder

pub use crate::config::settings::Config;

/// Called from the writer thread when a clip is finished (path) or failed (reason).
pub type Notify = Arc<dyn Fn(std::result::Result<std::path::PathBuf, String>) + Send + Sync>;

#[derive(Clone, Copy)]
pub enum Target {
    Window(isize),
    PrimaryMonitor,
}

/// Per-game full-match recording configuration.
pub struct FullMatch {
    pub clips_dir: PathBuf,
    pub rule: MatchRule,
    pub notify: Notify,
}

const MATCH_FREE_START: u64 = 512 * 1024 * 1024;
const MATCH_FREE_LOW: u64 = 200 * 1024 * 1024;

pub struct Session {
    pub id: String,
    pub name: String,
    pub started: Instant,
    shutdown: Arc<AtomicBool>,
    stop_encoder: Arc<AtomicBool>,
    wake: Arc<Wake>,
    shared: Arc<Shared>,
    stats: Arc<Stats>,
    saving: Arc<AtomicBool>,
    cap: Option<JoinHandle<End>>,
    enc: Option<JoinHandle<()>>,
    printer: Option<JoinHandle<()>>,
    audio_thread: Option<JoinHandle<()>>,
    watcher: Option<JoinHandle<()>>,
    full_match: bool,
    match_live: Arc<AtomicBool>,
    cpu_start: u64,
}

fn qpc_ms() -> u64 {
    (qpc_now() / 10_000) as u64
}

/// Explain why Windows is not delivering frames, so a frozen buffer is never a mystery.
fn no_frames_report(label: &str, stats: &Stats, hwnd: Option<isize>) -> String {
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, IsIconic, IsWindowVisible};
    let now = qpc_ms();
    let beat_age = now.saturating_sub(stats.loop_beat_ms.load(Relaxed));
    let frame = stats.last_frame_ms.load(Relaxed);
    let frame_age = if frame == 0 {
        "never".to_string()
    } else {
        format!("{} s ago", now.saturating_sub(frame) / 1000)
    };
    if beat_age > 2000 {
        return format!("[{label}] NO FRAMES, last frame {frame_age}: the capture thread has not responded for {} s (stuck in a GPU or driver call?)", beat_age / 1000);
    }
    match hwnd {
        Some(h) => {
            let w = windows::Win32::Foundation::HWND(h as *mut _);
            // SAFETY: plain window state queries.
            let (min, vis, fg) = unsafe {
                (
                    IsIconic(w).as_bool(),
                    IsWindowVisible(w).as_bool(),
                    GetForegroundWindow() == w,
                )
            };
            if !fg {
                format!(
                    "[{label}] capture paused (game not in foreground; minimized={min} visible={vis})"
                )
            } else {
                format!(
                    "[{label}] NO FRAMES, last frame {frame_age}: window minimized={min} visible={vis} in foreground={fg}. The buffer is not updating; F9 would save the old footage."
                )
            }
        }
        None => format!("[{label}] NO FRAMES, last frame {frame_age}: the screen is not changing."),
    }
}

impl Session {
    /// `audio_pid` is the game process for process loopback; None records all system sound.
    pub fn start(
        cfg: &Config,
        target: Target,
        id: &str,
        label: &str,
        audio_pid: Option<u32>,
        full: Option<FullMatch>,
    ) -> Result<Session> {
        let hwnd = match target {
            Target::Window(h) => Some(h),
            Target::PrimaryMonitor => None,
        };
        let gpu = Arc::new(gpu::for_window(hwnd, cfg.gpu_prio)?);
        let (src_w, src_h) = capture::source_size(hwnd, gpu.monitor)?;
        // Keep the source aspect ratio, never upscale, even dimensions for H.264.
        let out_h = cfg.height.min(src_h) & !1;
        let out_w = ((out_h as u64 * src_w as u64 / src_h as u64) as u32) & !1;
        let params = Params {
            width: out_w,
            height: out_h,
            fps: cfg.fps,
            bitrate: cfg.bitrate_kbps * 1000,
        };
        log(format!(
            "[{label}] GPU {} | source {src_w}x{src_h} -> {out_w}x{out_h} @ {} fps | CBR {} kbps | buffer {} s | GPU priority {}",
            gpu.name,
            cfg.fps,
            cfg.bitrate_kbps,
            cfg.buffer_secs,
            cfg.gpu_prio,
        ));

        let slots = Arc::new(Slots(
            (0..POOL)
                .map(|_| gpu::texture(&gpu.device, out_w, out_h, DXGI_FORMAT_NV12))
                .collect::<Result<Vec<_>>>()?,
        ));
        let (free_tx, free_rx) = channel::<usize>();
        for i in 0..POOL {
            let _ = free_tx.send(i);
        }
        let (job_tx, job_rx) = sync_channel(POOL);
        let shared = Arc::new(Shared {
            ring: Mutex::new(Ring::new(cfg.buffer_secs)),
            media_type: Mutex::new(None),
            encoder_name: Mutex::new(String::new()),
            audio: Mutex::new(AudioRing::new(cfg.buffer_secs)),
            audio_type: Mutex::new(None),
            match_out: Mutex::new(None),
        });
        let stats = Arc::new(Stats::new());
        let wake = Arc::new(Wake::new()?);
        let shutdown = Arc::new(AtomicBool::new(false));
        let stop_encoder = Arc::new(AtomicBool::new(false));

        let (ready_tx, ready_rx) = channel();
        let enc = {
            let a = encoder::EncoderArgs {
                gpu: gpu.clone(),
                params,
                slots: slots.clone(),
                jobs: job_rx,
                free_tx: free_tx.clone(),
                wake: wake.clone(),
                stop: stop_encoder.clone(),
                shared: shared.clone(),
                stats: stats.clone(),
                ready: ready_tx.clone(),
            };
            let (sd, w) = (shutdown.clone(), wake.clone());
            std::thread::Builder::new()
                .name("encoder".into())
                .spawn(move || {
                    if let Err(e) = encoder::run(a) {
                        let m = format!("encoder failed: 0x{:08X} {}", e.code().0, e.message());
                        log(&m);
                        let _ = ready_tx.send(Err(m));
                        sd.store(true, Relaxed);
                        w.set();
                    }
                })
                .map_err(|_| windows::core::Error::empty())?
        };
        match ready_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(name)) => log(format!("[{label}] encoder: {name}")),
            Ok(Err(m)) => {
                let _ = enc.join();
                return Err(windows::core::Error::new(
                    windows::Win32::Foundation::E_FAIL,
                    m,
                ));
            }
            Err(_) => {
                shutdown.store(true, Relaxed);
                return Err(windows::core::Error::new(
                    windows::Win32::Foundation::E_FAIL,
                    "encoder did not start within 10 s",
                ));
            }
        }

        let match_live = Arc::new(AtomicBool::new(false));
        let want_samples = full
            .as_ref()
            .is_some_and(|f| f.rule.mode == MatchMode::Screen);
        let (sample_tx, sample_rx, sample_recycle_tx, sample_recycle_rx) = if want_samples {
            let (tx, rx) = sync_channel(2);
            let (rtx, rrx) = sync_channel(2);
            (Some(tx), Some(rx), Some(rtx), Some(rrx))
        } else {
            (None, None, None, None)
        };

        let cap = {
            let w = wake.clone();
            let a = capture::CaptureArgs {
                gpu: gpu.clone(),
                hwnd,
                target_pid: audio_pid,
                aspect: src_w as f64 / src_h as f64,
                out_w,
                out_h,
                fps: cfg.fps,
                slots,
                free_rx,
                free_tx,
                jobs: job_tx,
                wake_encoder: Arc::new(move || w.set()),
                stats: stats.clone(),
                shutdown: shutdown.clone(),
                sample_tx,
                sample_recycle_rx,
            };
            let label = label.to_string();
            std::thread::Builder::new()
                .name("capture".into())
                .spawn(move || match capture::run(a) {
                    Ok(end) => end,
                    Err(e) => {
                        log(format!(
                            "[{label}] capture failed: 0x{:08X} {}",
                            e.code().0,
                            e.message()
                        ));
                        End::Failed
                    }
                })
                .map_err(|_| windows::core::Error::empty())?
        };

        let audio_thread = if cfg.audio.has_any_enabled() {
            let a = AudioArgs {
                cfg: cfg.audio.clone(),
                pid: audio_pid,
                shared: shared.clone(),
                stats: stats.clone(),
                shutdown: shutdown.clone(),
                label: label.to_string(),
            };
            let label = label.to_string();
            std::thread::Builder::new()
                .name("audio".into())
                .spawn(move || {
                    if let Err(e) = audio::run(a) {
                        log(format!(
                            "[{label}] audio stopped: 0x{:08X} {}",
                            e.code().0,
                            e.message()
                        ));
                    }
                })
                .ok()
        } else {
            None
        };

        let printer = {
            let (stats, shared, shutdown, label) = (
                stats.clone(),
                shared.clone(),
                shutdown.clone(),
                label.to_string(),
            );
            let ncpu = std::thread::available_parallelism().map_or(1, |n| n.get()) as f64;
            std::thread::spawn(move || {
                // SAFETY: lowers CPU/memory priority for this periodic stats thread only.
                unsafe {
                    let _ = windows::Win32::System::Threading::SetThreadPriority(
                        windows::Win32::System::Threading::GetCurrentThread(),
                        windows::Win32::System::Threading::THREAD_MODE_BACKGROUND_BEGIN,
                    );
                }
                let (mut last_t, mut last_cpu, mut last_bytes, mut last_seen, mut last_abytes) =
                    (Instant::now(), cpu_time(), 0u64, 0u64, 0u64);
                let t0 = Instant::now();
                while !shutdown.load(Relaxed) {
                    std::thread::sleep(Duration::from_millis(500));
                    if last_t.elapsed() < Duration::from_secs(5) {
                        continue;
                    }
                    let dt = last_t.elapsed().as_secs_f64();
                    let (cpu, bytes, seen) = (
                        cpu_time(),
                        Stats::get(&stats.bytes),
                        Stats::get(&stats.frames_seen),
                    );
                    let abytes = Stats::get(&stats.a_bytes);
                    let (ring_mb, span) = shared
                        .ring
                        .lock()
                        .map_or((0, 0.0), |r| (r.bytes() >> 20, r.span_secs()));
                    let core = (cpu - last_cpu) as f64 / 1e7 / dt * 100.0;
                    if seen == last_seen {
                        log(no_frames_report(&label, &stats, hwnd));
                    }
                    log(format!(
                        "[{label} {:>4}s] src {:.1} fps | out {:.2} Mbps | drops pace {} pool {} | ring {} MB / {:.0} s | audio {:.0} kbps gaps {} | clock lag V {:.0} A {:.0} ms | CPU {:.1}% of a core ({:.2}% total) | RAM {} MB",
                        t0.elapsed().as_secs(),
                        (seen - last_seen) as f64 / dt,
                        (bytes - last_bytes) as f64 * 8.0 / dt / 1e6,
                        Stats::get(&stats.pace_drops),
                        Stats::get(&stats.pool_drops),
                        ring_mb,
                        span,
                        (abytes - last_abytes) as f64 * 8.0 / dt / 1000.0,
                        Stats::get(&stats.a_gap_frames),
                        stats.video_lag_us.load(Relaxed) as f64 / 1000.0,
                        stats.audio_lag_us.load(Relaxed) as f64 / 1000.0,
                        core,
                        core / ncpu,
                        memory_mb().0
                    ));
                    (last_t, last_cpu, last_bytes, last_seen, last_abytes) =
                        (Instant::now(), cpu, bytes, seen, abytes);
                }
            })
        };

        let watcher = full.and_then(|opts| {
            log(format!(
                "[{label}] full-match recording is on (mode {}, max {} min)",
                opts.rule.mode.name(),
                opts.rule.max_minutes
            ));
            let args = WatchArgs {
                opts,
                samples: sample_rx,
                recycle_tx: sample_recycle_tx,
                shutdown: shutdown.clone(),
                shared: shared.clone(),
                live: match_live.clone(),
                id: id.to_string(),
                label: label.to_string(),
            };
            std::thread::Builder::new()
                .name("match-watch".into())
                .spawn(move || watch_match(args))
                .ok()
        });
        let full_match = watcher.is_some();

        Ok(Session {
            id: id.to_string(),
            name: label.to_string(),
            started: Instant::now(),
            shutdown,
            stop_encoder,
            wake,
            shared,
            stats,
            saving: Arc::new(AtomicBool::new(false)),
            cap: Some(cap),
            enc: Some(enc),
            printer: Some(printer),
            audio_thread,
            watcher,
            full_match,
            match_live,
            cpu_start: cpu_time(),
        })
    }

    pub fn full_match(&self) -> bool {
        self.full_match
    }

    pub fn match_recording(&self) -> bool {
        self.match_live.load(Relaxed)
    }

    /// True once either worker thread has exited (window closed, error, aspect change).
    pub fn finished(&self) -> bool {
        self.cap.as_ref().is_none_or(|h| h.is_finished())
            || self.enc.as_ref().is_none_or(|h| h.is_finished())
    }

    /// Seconds since Windows last delivered a frame; None before the first one.
    pub fn frame_age_secs(&self) -> Option<u64> {
        let last = self.stats.last_frame_ms.load(Relaxed);
        (last > 0).then(|| qpc_ms().saturating_sub(last) / 1000)
    }

    /// Snapshot the ring and write it on a background thread. `notify` is told how it went.
    pub fn save(&self, dir: &Path, notify: Notify) -> Option<JoinHandle<()>> {
        if self.saving.swap(true, Relaxed) {
            log("a clip is still being written, ignored");
            notify(Err("a clip is still being written".to_string()));
            return None;
        }
        let last = self.stats.last_frame_ms.load(Relaxed);
        if last > 0 && qpc_ms().saturating_sub(last) > 5000 {
            log(format!(
                "WARNING: the newest video in the buffer is {} s old (the game window is not presenting frames, e.g. it is minimised). Saving that old footage.",
                qpc_ms().saturating_sub(last) / 1000
            ));
        }
        let packets = self
            .shared
            .ring
            .lock()
            .map(|r| r.snapshot())
            .unwrap_or_default();
        let audio = self
            .shared
            .audio
            .lock()
            .map(|a| a.snapshot_since(0))
            .unwrap_or_default();
        let atype = self.shared.audio_type.lock().ok().and_then(|m| m.clone());
        let mtype = self.shared.media_type.lock().ok().and_then(|m| m.clone());
        let Some(mtype) = mtype else {
            log("nothing to save yet");
            notify(Err("nothing recorded yet".to_string()));
            self.saving.store(false, Relaxed);
            return None;
        };
        let (dir, flag, id) = (dir.to_path_buf(), self.saving.clone(), self.id.clone());
        Some(std::thread::spawn(move || {
            let (mtype, atype) = (mtype, atype); // move the whole Send wrappers, not just their fields
            let t0 = Instant::now();
            let path = clip_path(&dir, &id);
            let r = std::fs::create_dir_all(&dir)
                .map_err(|e| {
                    windows::core::Error::new(windows::Win32::Foundation::E_FAIL, e.to_string())
                })
                .and_then(|_| {
                    mp4::write(
                        &packets,
                        &mtype.0,
                        &audio,
                        atype.as_ref().map(|t| &t.0),
                        &path,
                    )
                });
            match r {
                Ok(()) => {
                    log(format!(
                        "saved {} ({} video packets, {} audio, {:.1}s to write)",
                        path.display(),
                        packets.len(),
                        audio.len(),
                        t0.elapsed().as_secs_f64()
                    ));
                    notify(Ok(path));
                }
                Err(e) => {
                    log(format!("save FAILED 0x{:08X} {}", e.code().0, e.message()));
                    notify(Err(format!("0x{:08X} {}", e.code().0, e.message())));
                }
            }
            flag.store(false, Relaxed);
        }))
    }

    /// Stop everything, print the summary, release the GPU.
    pub fn stop(mut self) -> End {
        self.shutdown.store(true, Relaxed);
        let end = self
            .cap
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or(End::Failed);
        self.stop_encoder.store(true, Relaxed);
        self.wake.set();
        if let Some(h) = self.enc.take() {
            let _ = h.join();
        }
        if let Some(h) = self.audio_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.printer.take() {
            let _ = h.join();
        }
        if let Some(h) = self.watcher.take() {
            let _ = h.join();
        }
        let el = self.started.elapsed().as_secs_f64().max(0.001);
        let s = &self.stats;
        log(format!("---- summary [{}] ----", self.id));
        log(format!(
            "run time {:.1}s | frames from OS {} | pace drops {} | pool drops {} | packets {} ({} keyframes)",
            el, Stats::get(&s.frames_seen), Stats::get(&s.pace_drops), Stats::get(&s.pool_drops), Stats::get(&s.packets), Stats::get(&s.keyframes)
        ));
        log(format!(
            "output {:.1} fps | avg bitrate {:.2} Mbps | avg CPU {:.2}% of one core | peak RAM {} MB",
            Stats::get(&s.packets) as f64 / el,
            Stats::get(&s.bytes) as f64 * 8.0 / el / 1e6,
            (cpu_time() - self.cpu_start) as f64 / 1e7 / el * 100.0,
            memory_mb().1
        ));
        log(format!(
            "audio: {} packets, {:.0} kbps | silence inserted {} frames, stale frames dropped {}",
            Stats::get(&s.a_packets),
            Stats::get(&s.a_bytes) as f64 * 8.0 / el / 1000.0,
            Stats::get(&s.a_gap_frames),
            Stats::get(&s.a_overlap_frames)
        ));
        log(format!("capture interval : {}", s.interval.line()));
        log(format!("submit CPU time  : {}", s.submit_ms.line()));
        log(format!("encode latency   : {}", s.encode_ms.line()));
        end
    }
}

struct WatchArgs {
    opts: FullMatch,
    samples: Option<Receiver<SampleFrame>>,
    recycle_tx: Option<SyncSender<Vec<u8>>>,
    shutdown: Arc<AtomicBool>,
    shared: Arc<Shared>,
    live: Arc<AtomicBool>,
    id: String,
    label: String,
}

fn watch_match(a: WatchArgs) {
    // SAFETY: joins the process MTA for WinRT OCR and lowers this thread to background CPU/memory priority.
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(
            None,
            windows::Win32::System::Com::COINIT_MULTITHREADED,
        );
        let _ = windows::Win32::System::Threading::SetThreadPriority(
            windows::Win32::System::Threading::GetCurrentThread(),
            windows::Win32::System::Threading::THREAD_MODE_BACKGROUND_BEGIN,
        );
    }
    match a.opts.rule.mode {
        MatchMode::Window => watch_window_match(a),
        MatchMode::Screen => watch_screen_match(a),
    }
}

fn watch_window_match(a: WatchArgs) {
    let WatchArgs {
        opts,
        shutdown,
        shared,
        live,
        id,
        label,
        ..
    } = a;
    let keep = Arc::new(AtomicBool::new(true));
    let mut writer = open_match_writer(&opts, &shared, &keep, &id, &label);
    if writer.is_some() {
        live.store(true, Relaxed);
    }
    let max_dur = Duration::from_secs(opts.rule.max_minutes.max(1) as u64 * 60);
    let mut started = Instant::now();
    let mut last_space_check = Instant::now();
    while !shutdown.load(Relaxed) {
        std::thread::sleep(Duration::from_millis(500));
        if writer.is_none() {
            continue;
        }
        if started.elapsed() >= max_dur {
            log(format!(
                "[{label}] reached max match length ({} min), saving and starting a new segment",
                opts.rule.max_minutes
            ));
            finish_match(&mut writer, &shared, &live, true, &keep);
            writer = open_match_writer(&opts, &shared, &keep, &id, &label);
            if writer.is_some() {
                live.store(true, Relaxed);
                started = Instant::now();
            }
        } else if last_space_check.elapsed() >= Duration::from_secs(10) {
            last_space_check = Instant::now();
            if free_bytes(&opts.clips_dir).is_some_and(|b| b < MATCH_FREE_LOW) {
                log(format!(
                    "[{label}] disk space is low; saving the match recorded so far"
                ));
                finish_match(&mut writer, &shared, &live, true, &keep);
            }
        }
    }
    if writer.is_some() {
        log(format!(
            "[{label}] window closed, saving the full-match recording"
        ));
        finish_match(&mut writer, &shared, &live, true, &keep);
    }
}

fn watch_screen_match(a: WatchArgs) {
    let WatchArgs {
        opts,
        samples,
        recycle_tx,
        shutdown,
        shared,
        live,
        id,
        label,
    } = a;
    let (Some(samples), Some(recycle_tx)) = (samples, recycle_tx) else {
        return;
    };
    let mut detector = Detector::new(opts.rule.clone());
    let mut writer: Option<JoinHandle<()>> = None;
    let keep = Arc::new(AtomicBool::new(true));
    let mut last_space_check = Instant::now();
    let mut was_recording = false;
    let mut last_logged: Option<(Probe, &'static str)> = None;

    while !shutdown.load(Relaxed) {
        let frame = match samples.recv_timeout(Duration::from_millis(500)) {
            Ok(f) => f,
            Err(_) => continue,
        };
        if detector.recording() && last_space_check.elapsed() >= Duration::from_secs(10) {
            last_space_check = Instant::now();
            if free_bytes(&opts.clips_dir).is_some_and(|b| b < MATCH_FREE_LOW) {
                log(format!(
                    "[{label}] disk space is low; saving the match recorded so far"
                ));
                finish_match(&mut writer, &shared, &live, true, &keep);
                detector = Detector::new(opts.rule.clone());
                let _ = recycle_tx.try_send(frame.bgra);
                continue;
            }
        }
        let (fw, fh) = (frame.width, frame.height);
        let action = detector.observe_frame(&frame, Instant::now());
        let _ = recycle_tx.try_send(frame.bgra);
        let snap = (detector.last_probe(), detector.phase_name());
        if last_logged != Some(snap) {
            let (p, phase) = snap;
            log(format!(
                "[{label}] match probe ({fw}x{fh}, {phase}): health={} weapon={} start={} lobby={} ignore={} spectate={} end={}",
                p.health,
                p.weapon,
                p.start_text,
                p.lobby_menu,
                p.ignore_mode,
                p.spectating,
                p.match_end
            ));
            last_logged = Some(snap);
        }
        match action {
            Action::Start => {
                if let Some(h) = open_match_writer(&opts, &shared, &keep, &id, &label) {
                    writer = Some(h);
                    live.store(true, Relaxed);
                } else {
                    detector = Detector::new(opts.rule.clone());
                }
            }
            Action::Save => {
                log(format!("[{label}] match ended, saving"));
                finish_match(&mut writer, &shared, &live, true, &keep);
            }
            Action::Discard => {
                log(format!(
                    "[{label}] lobby or excluded mode detected, discarding the temporary match file"
                ));
                finish_match(&mut writer, &shared, &live, false, &keep);
            }
            Action::None => {}
        }
        let recording = detector.recording();
        if recording != was_recording {
            log(format!(
                "[{label}] match state: {}",
                if recording { "in match" } else { "lobby" }
            ));
            was_recording = recording;
        }
    }
    if writer.is_some() {
        log(format!(
            "[{label}] recording stopped, saving the match in progress"
        ));
        finish_match(&mut writer, &shared, &live, true, &keep);
    }
}

fn open_match_writer(
    opts: &FullMatch,
    shared: &Arc<Shared>,
    keep: &Arc<AtomicBool>,
    id: &str,
    label: &str,
) -> Option<JoinHandle<()>> {
    if free_bytes(&opts.clips_dir).is_none_or(|b| b < MATCH_FREE_START) {
        log(format!(
            "[{label}] not enough disk space to start a full-match recording"
        ));
        return None;
    }
    keep.store(true, Relaxed);
    match start_writer(opts, shared, keep, id, label) {
        Ok(h) => {
            log(format!("[{label}] match started, writing the full match"));
            Some(h)
        }
        Err(e) => {
            log(format!("[{label}] could not start match file: {e}"));
            None
        }
    }
}

fn finish_match(
    writer: &mut Option<JoinHandle<()>>,
    shared: &Shared,
    live: &AtomicBool,
    keep_file: bool,
    keep: &AtomicBool,
) {
    keep.store(keep_file, Relaxed);
    if let Ok(mut slot) = shared.match_out.lock() {
        *slot = None;
    }
    live.store(false, Relaxed);
    if let Some(h) = writer.take() {
        let _ = h.join();
    }
}

fn start_writer(
    opts: &FullMatch,
    shared: &Arc<Shared>,
    keep: &Arc<AtomicBool>,
    id: &str,
    label: &str,
) -> std::result::Result<JoinHandle<()>, String> {
    let t0 = Instant::now();
    let (vtype, atype) = loop {
        let v = shared.media_type.lock().ok().and_then(|m| m.clone());
        let a = shared.audio_type.lock().ok().and_then(|m| m.clone());
        if let Some(v) = v {
            // Give the audio thread a moment to publish its AAC type so the match file can include sound.
            if a.is_some() || t0.elapsed() > Duration::from_secs(2) {
                break (v, a);
            }
        }
        if t0.elapsed() > Duration::from_secs(5) {
            return Err("encoder produced no video format".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let (tx, rx) = sync_channel::<MatchPkt>(512);
    let (ready_tx, ready_rx) = channel::<std::result::Result<(), String>>();
    let path = clip_path_named(&opts.clips_dir, id, "match");
    let dir = opts.clips_dir.clone();
    let notify = opts.notify.clone();
    let keep = keep.clone();
    let label = label.to_string();
    let handle = std::thread::Builder::new()
        .name("match-writer".into())
        .spawn(move || {
            let _ = std::fs::create_dir_all(&dir);
            let (vtype, atype) = (vtype, atype); // move the Send wrappers, not just their fields
            let mut stream = match Stream::create(&vtype.0, atype.as_ref().map(|t| &t.0), &path) {
                Ok(s) => {
                    let _ = ready_tx.send(Ok(()));
                    s
                }
                Err(e) => {
                    log(format!(
                        "[{label}] match file open failed: 0x{:08X} {}",
                        e.code().0,
                        e.message()
                    ));
                    let msg = format!("0x{:08X} {}", e.code().0, e.message());
                    let _ = ready_tx.send(Err(msg.clone()));
                    notify(Err(msg));
                    return;
                }
            };
            loop {
                match rx.recv() {
                    Ok(MatchPkt::Video(p)) => {
                        if let Err(e) = stream.push_video(p) {
                            log(format!(
                                "[{label}] match write failed: 0x{:08X} {}",
                                e.code().0,
                                e.message()
                            ));
                            stream.abort();
                            notify(Err(format!("0x{:08X} {}", e.code().0, e.message())));
                            return;
                        }
                    }
                    Ok(MatchPkt::Audio(p)) => {
                        if let Err(e) = stream.push_audio(p) {
                            log(format!(
                                "[{label}] match audio write failed: 0x{:08X} {}",
                                e.code().0,
                                e.message()
                            ));
                        }
                    }
                    Err(_) => break,
                }
            }
            let (nv, na) = stream.counts();
            if !keep.load(Relaxed) || nv == 0 {
                stream.abort();
                if nv == 0 && keep.load(Relaxed) {
                    notify(Err("nothing recorded yet".into()));
                }
                return;
            }
            match stream.finish() {
                Ok(p) => {
                    log(format!(
                        "saved {} ({} video packets, {} audio, full match)",
                        p.display(),
                        nv,
                        na
                    ));
                    notify(Ok(p));
                }
                Err(e) => {
                    log(format!(
                        "[{label}] match save FAILED 0x{:08X} {}",
                        e.code().0,
                        e.message()
                    ));
                    notify(Err(format!("0x{:08X} {}", e.code().0, e.message())));
                }
            }
        })
        .map_err(|e| e.to_string())?;
    match ready_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(())) => {
            if let Ok(mut slot) = shared.match_out.lock() {
                *slot = Some(tx);
            }
            Ok(handle)
        }
        Ok(Err(e)) => {
            let _ = handle.join();
            Err(e)
        }
        Err(_) => {
            drop(tx);
            let _ = handle.join();
            Err("match writer did not start within 5 s".into())
        }
    }
}
