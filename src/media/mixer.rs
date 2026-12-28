//! Pure-Rust audio timeline logic: per-source sample queues placed by timestamp, mixed into fixed blocks.
//! No Windows types so it can be unit tested anywhere.

use std::collections::VecDeque;

pub const RATE: i64 = 48_000;
/// One AAC frame.
pub const BLOCK: usize = 1024;
/// Tolerated timestamp jitter before we pad or trim (20 ms).
const TOLERANCE: i64 = 960;

pub fn idx_of(t100ns: i64, t0: i64) -> i64 {
    ((t100ns - t0) as i128 * RATE as i128 / 10_000_000) as i64
}

pub fn ts_of(idx: i64, t0: i64) -> i64 {
    t0 + (idx as i128 * 10_000_000 / RATE as i128) as i64
}

/// Samples of one source on the shared timeline. `head` is the absolute index of the first queued frame.
#[derive(Default)]
pub struct Queue {
    q: VecDeque<[i16; 2]>,
    head: i64,
}

impl Queue {
    #[cfg(test)]
    pub fn head(&self) -> i64 {
        self.head
    }

    pub fn len(&self) -> usize {
        self.q.len()
    }

    /// Append a packet whose first frame sits at timeline index `idx`. `None` data means silence.
    pub fn push(&mut self, idx: i64, frames: usize, data: Option<&[[i16; 2]]>) {
        let mut skip = 0usize;
        if self.q.is_empty() {
            if idx >= self.head {
                self.head = idx;
            } else {
                skip = (self.head - idx) as usize; // late data we already moved past
            }
        } else {
            let expected = self.head + self.q.len() as i64;
            if idx > expected + TOLERANCE {
                for _ in 0..(idx - expected) {
                    self.q.push_back([0, 0]); // hole in the stream: keep the timeline honest
                }
            } else if idx + TOLERANCE < expected {
                skip = (expected - idx) as usize; // overlap
            }
        }
        let skip = skip.min(frames);
        match data {
            Some(d) => self.q.extend(d[skip..frames].iter().copied()),
            None => self.q.extend(std::iter::repeat_n([0i16, 0], frames - skip)),
        }
    }

    /// Add `n` frames starting at timeline index `start` into `out` (interleaved L,R as i32), scaled by `vol`.
    pub fn take(&mut self, start: i64, n: usize, vol: f32, out: &mut [i32]) {
        while self.head < start {
            if self.q.pop_front().is_none() {
                self.head = start;
                break;
            }
            self.head += 1;
        }
        let lead = ((self.head - start).max(0) as usize).min(n);
        for i in lead..n {
            let Some(s) = self.q.pop_front() else { break };
            self.head += 1;
            out[i * 2] += (s[0] as f32 * vol) as i32;
            out[i * 2 + 1] += (s[1] as f32 * vol) as i32;
        }
    }
}

pub fn clamp16(x: i32) -> i16 {
    x.clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ramp(n: usize, v: i16) -> Vec<[i16; 2]> {
        vec![[v, v]; n]
    }

    #[test]
    fn timeline_round_trip() {
        let t0 = 123_456_789;
        for idx in [0, 1, 1024, 480_000, -960] {
            assert!((idx_of(ts_of(idx, t0), t0) - idx).abs() <= 1);
        }
    }

    #[test]
    fn two_sources_sum_and_late_source_gets_leading_silence() {
        let (mut a, mut b) = (Queue::default(), Queue::default());
        a.push(0, 2048, Some(&ramp(2048, 100)));
        b.push(512, 1536, Some(&ramp(1536, 50))); // starts 512 frames later
        let mut out = vec![0i32; 1024 * 2];
        a.take(0, 1024, 1.0, &mut out);
        b.take(0, 1024, 1.0, &mut out);
        assert_eq!(out[0], 100); // only a
        assert_eq!(out[512 * 2], 150); // a + b
        assert_eq!(out[1023 * 2 + 1], 150);
    }

    #[test]
    fn gap_in_packets_is_padded_with_silence() {
        let mut q = Queue::default();
        q.push(0, 1000, Some(&ramp(1000, 10)));
        q.push(3000, 1000, Some(&ramp(1000, 10))); // 2000 frames missing
        let mut out = vec![0i32; 4000 * 2];
        q.take(0, 4000, 1.0, &mut out);
        assert_eq!(out[999 * 2], 10);
        assert_eq!(out[1000 * 2], 0);
        assert_eq!(out[2999 * 2], 0);
        assert_eq!(out[3000 * 2], 10);
        assert_eq!(out[3999 * 2], 10);
    }

    #[test]
    fn small_jitter_is_ignored_and_overlap_trimmed() {
        let mut q = Queue::default();
        q.push(0, 1000, Some(&ramp(1000, 1)));
        q.push(1010, 1000, Some(&ramp(1000, 1))); // 10 frames late: within tolerance, no padding
        assert_eq!(q.q.len(), 2000);
        // 500 frames (10 ms) of overlap is inside the 20 ms tolerance: kept as is, no audible correction.
        let mut within = Queue::default();
        within.push(0, 1000, Some(&ramp(1000, 1)));
        within.push(500, 1000, Some(&ramp(1000, 1)));
        assert_eq!(within.q.len(), 2000);
        // 1100 frames of overlap is beyond the tolerance: the stale part is trimmed.
        q.push(900, 1500, Some(&ramp(1500, 1))); // expected 2000, so 1100 frames are old
        assert_eq!(q.q.len(), 2400);
    }

    #[test]
    fn volume_and_silence() {
        let mut q = Queue::default();
        q.push(0, 8, None);
        q.push(8, 8, Some(&ramp(8, 1000)));
        let mut out = vec![0i32; 16 * 2];
        q.take(0, 16, 0.5, &mut out);
        assert_eq!(out[0], 0);
        assert_eq!(out[8 * 2], 500);
        assert_eq!(clamp16(70_000), i16::MAX);
        assert_eq!(clamp16(-70_000), i16::MIN);
    }

    #[test]
    fn take_discards_data_older_than_start() {
        let mut q = Queue::default();
        q.push(0, 3000, Some(&ramp(3000, 7)));
        let mut out = vec![0i32; 1024 * 2];
        q.take(2000, 1024, 1.0, &mut out);
        assert_eq!(out[0], 7);
        assert_eq!(out[999 * 2], 7);
        assert_eq!(out[1000 * 2], 0); // data ended at 3000
        assert_eq!(q.head(), 3000);
    }
}
