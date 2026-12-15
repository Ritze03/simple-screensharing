//! When each real frame is due: its PTS on the viewer's clock.
//!
//! `Why not simply the time it came out of the decoder:` the pacer takes the spacing of two frames from the times it is given. Decoder and
//! network move each frame by a few ms, and every such error becomes uneven motion. The PTS spacing is the sender's own, so a frame's time is
//! `PTS + offset`, with one slowly moving offset for the whole stream.
//!
//! The offset sits at the late end of what was measured (90 % of the frames have arrived by their time), never at the mean: a frame that is
//! later than its time eats into the pacer's small margin. On a smooth stream that is well below a millisecond; a jittery one is delayed by
//! about its jitter, at most [`MAX_EXTRA`].

use std::collections::VecDeque;

const MS: i64 = 1_000_000;
/// Frames looked at (2 s at 60 fps).
const WINDOW: usize = 120;
/// The offset moves by at most this per frame: a change of speed of 1.5 % at 60 fps, which nobody sees.
const SLEW: i64 = MS / 4;
/// Upper limit of the delay added for jitter. `Why limited:` waiting frames are decoded pictures in memory, and the pacer keeps three.
const MAX_EXTRA: i64 = 25 * MS;
/// An offset this far off is another timeline (the sharer restarted its clock): start over.
const JUMP: i64 = 250 * MS;

#[derive(Debug, Default)]
pub struct MediaClock {
    /// decoded time minus PTS, ns, newest last.
    samples: VecDeque<i64>,
    offset: i64,
    median: i64,
}

impl MediaClock {
    /// The time (ns, the clock of `decoded_ns`) the frame with this PTS is due. `true`: the timeline jumped, nothing before this frame counts.
    pub fn due(&mut self, pts_us: u64, decoded_ns: u64) -> (u64, bool) {
        let pts = pts_us as i64 * 1000;
        let s = decoded_ns as i64 - pts;
        let jumped = !self.samples.is_empty() && (s - self.offset).abs() > JUMP;
        if jumped {
            self.samples.clear();
        }
        let first = self.samples.is_empty();
        if self.samples.len() == WINDOW {
            self.samples.pop_front();
        }
        self.samples.push_back(s);
        let mut v: Vec<i64> = self.samples.iter().copied().collect();
        v.sort_unstable();
        self.median = v[v.len() / 2];
        let target = v[(v.len() - 1) * 9 / 10].min(self.median + MAX_EXTRA);
        self.offset = if first { s } else { self.offset + (target - self.offset).clamp(-SLEW, SLEW) };
        ((pts + self.offset).max(0) as u64, jumped)
    }

    /// How long a frame waits for its time on average, ms (part of the delay the audio has to follow).
    pub fn extra_ms(&self) -> f32 {
        ((self.offset - self.median).max(0) as f64 / 1e6) as f32
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jitter_does_not_reach_the_spacing() {
        let mut c = MediaClock::default();
        let (mut last, mut worst) = (None, 0i64);
        let mut rng = 7u64;
        for i in 0..600u64 {
            let pts = i * 16_667;
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let jitter = (rng >> 33) % 8_000_000; // 0..8 ms
            let (t, jumped) = c.due(pts, 5_000_000_000 + pts * 1000 + jitter);
            assert!(!jumped);
            if let Some(l) = last
                && i > 130
            {
                worst = worst.max((t as i64 - l as i64 - 16_667_000).abs());
            }
            last = Some(t);
        }
        assert!(worst <= SLEW, "spacing error {worst} ns");
        assert!((2.0..5.0).contains(&c.extra_ms()), "late end of 0..8 ms against its middle: {}", c.extra_ms());
    }

    #[test]
    fn a_smooth_stream_is_not_delayed_and_a_new_timeline_starts_over() {
        let mut c = MediaClock::default();
        for i in 0..200u64 {
            c.due(i * 16_667, 1_000_000_000 + i * 16_667_000);
        }
        assert!(c.extra_ms() < 0.01);
        let (t, jumped) = c.due(900_000_000, 5_000_000_000);
        assert!(jumped);
        assert_eq!(t, 5_000_000_000);
    }
}
