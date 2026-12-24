use std::sync::atomic::{AtomicI64, AtomicU32, AtomicU64, Ordering::Relaxed};

const STEP_MS: f64 = 0.25;
const BUCKETS: usize = 400; // 0..100 ms, last bucket is overflow

pub struct Hist {
    b: Vec<AtomicU32>,
    max_centi_ms: AtomicU32,
}

impl Hist {
    fn new() -> Self {
        Self {
            b: (0..=BUCKETS).map(|_| AtomicU32::new(0)).collect(),
            max_centi_ms: AtomicU32::new(0),
        }
    }
    pub fn add(&self, ms: f64) {
        let i = ((ms / STEP_MS) as usize).min(BUCKETS);
        self.b[i].fetch_add(1, Relaxed);
        self.max_centi_ms
            .fetch_max((ms * 100.0).min(u32::MAX as f64) as u32, Relaxed);
    }
    pub fn count(&self) -> u64 {
        self.b.iter().map(|x| x.load(Relaxed) as u64).sum()
    }
    pub fn pct(&self, p: f64) -> f64 {
        let total = self.count();
        if total == 0 {
            return 0.0;
        }
        let target = (total as f64 * p).ceil() as u64;
        let mut seen = 0;
        for (i, x) in self.b.iter().enumerate() {
            seen += x.load(Relaxed) as u64;
            if seen >= target {
                return (i as f64 + 1.0) * STEP_MS;
            }
        }
        BUCKETS as f64 * STEP_MS
    }
    pub fn max(&self) -> f64 {
        self.max_centi_ms.load(Relaxed) as f64 / 100.0
    }
    pub fn line(&self) -> String {
        format!(
            "n={} p50={:.2} p99={:.2} max={:.2} ms",
            self.count(),
            self.pct(0.5),
            self.pct(0.99),
            self.max()
        )
    }
}

pub struct Stats {
    pub frames_seen: AtomicU64,
    pub pace_drops: AtomicU64,
    pub pool_drops: AtomicU64,
    pub submitted: AtomicU64,
    pub packets: AtomicU64,
    pub keyframes: AtomicU64,
    pub bytes: AtomicU64,
    pub a_packets: AtomicU64,
    pub a_bytes: AtomicU64,
    /// Frames of silence inserted to keep a source on the QPC timeline.
    pub a_gap_frames: AtomicU64,
    /// Frames dropped because a source delivered data older than what was already written.
    pub a_overlap_frames: AtomicU64,
    /// now minus the newest video / audio timestamp, in microseconds. Both should be small; a huge
    /// difference between them means the two clocks do not share a base.
    pub video_lag_us: AtomicI64,
    /// QPC milliseconds of the last capture loop iteration and of the last frame received from Windows.
    pub loop_beat_ms: AtomicU64,
    pub last_frame_ms: AtomicU64,
    pub audio_lag_us: AtomicI64,
    /// Gap between frames delivered by the capture API.
    pub interval: Hist,
    /// CPU time to issue convert + submit for one frame (not GPU execution time).
    pub submit_ms: Hist,
    /// Frame arrival until its encoded packet comes out.
    pub encode_ms: Hist,
}

impl Stats {
    pub fn new() -> Self {
        Self {
            frames_seen: AtomicU64::new(0),
            pace_drops: AtomicU64::new(0),
            pool_drops: AtomicU64::new(0),
            submitted: AtomicU64::new(0),
            packets: AtomicU64::new(0),
            keyframes: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            a_packets: AtomicU64::new(0),
            a_bytes: AtomicU64::new(0),
            a_gap_frames: AtomicU64::new(0),
            a_overlap_frames: AtomicU64::new(0),
            video_lag_us: AtomicI64::new(0),
            loop_beat_ms: AtomicU64::new(0),
            last_frame_ms: AtomicU64::new(0),
            audio_lag_us: AtomicI64::new(0),
            interval: Hist::new(),
            submit_ms: Hist::new(),
            encode_ms: Hist::new(),
        }
    }
    pub fn get(c: &AtomicU64) -> u64 {
        c.load(Relaxed)
    }
}
