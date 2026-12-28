//! RAM ring buffer of encoded packets, trimmed by whole GOPs so the oldest packet is always a keyframe.
//! Pure Rust (no Windows types) so it can be unit tested anywhere.

use std::collections::VecDeque;
use std::sync::Arc;

/// Longest tolerated hole between packets, in 100 ns units (3 s).
const GAP: i64 = 30_000_000;

#[derive(Clone)]
pub struct Packet {
    pub data: Arc<[u8]>,
    /// 100 ns units, same clock as the capture timestamps.
    pub pts: i64,
    pub duration: i64,
    pub key: bool,
}

struct Gop {
    start_pts: i64,
    bytes: usize,
    packets: Vec<Packet>,
}

pub struct Ring {
    window: i64,
    gops: VecDeque<Gop>,
    bytes: usize,
    newest_end: i64,
}

impl Ring {
    pub fn new(window_secs: u32) -> Self {
        Self {
            window: window_secs as i64 * 10_000_000,
            gops: VecDeque::new(),
            bytes: 0,
            newest_end: 0,
        }
    }

    pub fn push(&mut self, p: Packet) {
        // A long hole (minimised window, loading) would turn into a frozen stretch in the clip: start over.
        if !self.gops.is_empty() && p.pts - self.newest_end > GAP {
            self.gops.clear();
            self.bytes = 0;
        }
        if p.key {
            self.gops.push_back(Gop {
                start_pts: p.pts,
                bytes: 0,
                packets: Vec::with_capacity(128),
            });
        }
        // Packets before the first keyframe cannot be decoded, so they are never stored.
        let Some(gop) = self.gops.back_mut() else {
            return;
        };
        gop.bytes += p.data.len();
        self.bytes += p.data.len();
        self.newest_end = self.newest_end.max(p.pts + p.duration);
        gop.packets.push(p);
        // Drop the oldest GOP only while the *remaining* data still covers the full window.
        while self.gops.len() > 1 && self.newest_end - self.gops[1].start_pts >= self.window {
            if let Some(old) = self.gops.pop_front() {
                self.bytes -= old.bytes;
            }
        }
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Seconds of video currently held.
    pub fn span_secs(&self) -> f64 {
        self.gops
            .front()
            .map_or(0.0, |g| (self.newest_end - g.start_pts) as f64 / 1e7)
    }

    /// Cheap copy (Arc clones only); the encoder keeps running while a clip is written.
    pub fn snapshot(&self) -> Vec<Packet> {
        self.gops
            .iter()
            .flat_map(|g| g.packets.iter().cloned())
            .collect()
    }
}

/// Encoded audio packets (all independently decodable). Trimmed by time only; the save path cuts it to the video start.
pub struct AudioRing {
    window: i64,
    packets: VecDeque<Packet>,
}

impl AudioRing {
    pub fn new(window_secs: u32) -> Self {
        // A couple of seconds of slack so the clip start can always be matched with audio.
        Self {
            window: (window_secs as i64 + 3) * 10_000_000,
            packets: VecDeque::new(),
        }
    }

    pub fn push(&mut self, p: Packet) {
        let newest = p.pts + p.duration;
        self.packets.push_back(p);
        while self
            .packets
            .front()
            .is_some_and(|f| newest - f.pts > self.window)
        {
            self.packets.pop_front();
        }
    }

    /// Packets whose timestamp is at or after `since`.
    pub fn snapshot_since(&self, since: i64) -> Vec<Packet> {
        self.packets
            .iter()
            .filter(|p| p.pts >= since)
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkt(i: i64, key: bool) -> Packet {
        Packet {
            data: vec![0u8; 100].into(),
            pts: i * 166_666,
            duration: 166_666,
            key,
        }
    }

    #[test]
    fn starts_at_keyframe_and_trims_by_gop() {
        let mut r = Ring::new(10);
        r.push(pkt(0, false)); // no keyframe yet: ignored
        assert_eq!(r.snapshot().len(), 0);
        for i in 1..=60 * 40 {
            r.push(pkt(i, (i - 1) % 60 == 0)); // 1 s GOPs at 60 fps, 40 s total
        }
        let s = r.snapshot();
        assert!(s[0].key, "oldest packet must be a keyframe");
        let span = r.span_secs();
        assert!((10.0..12.0).contains(&span), "span {span}");
        assert_eq!(r.bytes(), s.len() * 100);
    }

    #[test]
    fn gap_resets_buffer_and_waits_for_keyframe() {
        let mut r = Ring::new(60);
        for i in 0..120 {
            r.push(pkt(i, i % 60 == 0));
        }
        let after = 120 + 60 * 10; // 10 s hole
        r.push(pkt(after, false)); // delta frame after the hole cannot start a clip
        assert_eq!(r.snapshot().len(), 0);
        r.push(pkt(after + 1, true));
        assert_eq!(r.snapshot().len(), 1);
        assert_eq!(r.bytes(), 100);
    }

    #[test]
    fn audio_ring_trims_and_cuts_at_video_start() {
        let mut a = AudioRing::new(10);
        for i in 0..2000i64 {
            a.push(Packet {
                data: vec![0u8; 10].into(),
                pts: i * 213_333,
                duration: 213_333,
                key: true,
            });
        }
        let span = a.packets.back().unwrap().pts - a.packets.front().unwrap().pts;
        assert!(
            (12 * 10_000_000..=13 * 10_000_000).contains(&span),
            "span {span}"
        );
        let cut = 1990 * 213_333;
        let s = a.snapshot_since(cut);
        assert_eq!(s.len(), 10);
        assert!(s[0].pts >= cut);
    }

    #[test]
    fn keeps_everything_below_window() {
        let mut r = Ring::new(60);
        for i in 0..600 {
            r.push(pkt(i, i % 60 == 0));
        }
        assert_eq!(r.snapshot().len(), 600);
    }

    #[test]
    fn single_huge_gop_is_never_dropped() {
        let mut r = Ring::new(1);
        r.push(pkt(0, true));
        for i in 1..300 {
            r.push(pkt(i, false));
        }
        assert_eq!(r.snapshot().len(), 300);
    }
}
