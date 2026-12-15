//! The stream's clock on the viewer's: `PTS + offset` is the moment a frame is shown.
//!
//! The offset moves slowly, so the content runs at the sender's own pace whatever the network and the decoder do to single frames.
//!
//! * **How far behind:** the pictures between two real frames can be shown once the SECOND has been decoded, and the first of them is due at
//!   the first frame's time. So what counts is, for each frame, its decode time minus the PTS of the frame before it. The offset is the late
//!   end of that (98 %) plus [`MARGIN`]: the least that does not have to wait for a frame. An even 60 fps stream is 17.7 ms behind; one
//!   whose capture stamps are 16 to 20 ms apart about 21. `Why not "latest arrival + longest interval":` that adds up two slacks of which a
//!   frame only ever needs one.
//! * **When the stream falls back for good** (the playout buffer grew after a stall) every frame is too late; the offset then follows within a
//!   few frames instead of seconds.
//!
//! `Why not the library's own timing (arrival mode):` it takes each interval from the times it is given and recomputes its delay from their
//! spread at every frame. With real capture stamps that hopped by 2 ms several times a second: the content stepped 10 ms, then 6 ms, where
//! every step should be 8.

use std::collections::VecDeque;

const MS: i64 = 1_000_000;
/// Frames looked at (2 s at 60 fps).
const WINDOW: usize = 120;
/// The offset moves by at most this per frame: a change of speed of 1.5 % at 60 fps, which nobody sees.
const SLEW: i64 = MS / 4;
/// ... and by this when the last [`LATE_RUN`] frames were all too late: the picture is stuttering already, get out of it.
const SLEW_LATE: i64 = 3 * MS;
const LATE_RUN: usize = 5;
/// Upper limit of the delay added for jitter. `Why limited:` waiting frames are decoded pictures in memory.
const MAX_EXTRA: i64 = 25 * MS;
/// Covers the wake-up jitter of the paint loop.
const MARGIN: i64 = MS;
/// An offset this far off is another timeline (the sharer restarted its clock), a gap this long is no interval: start over.
const JUMP: i64 = 250 * MS;

#[derive(Debug, Default)]
pub struct MediaClock {
    /// Per frame, ns, newest last: decoded minus its own PTS; decoded minus the PTS before it; the interval.
    own: VecDeque<i64>,
    needed: VecDeque<i64>,
    intervals: VecDeque<i64>,
    last_pts: Option<i64>,
    median_own: i64,
    median_interval: i64,
    offset: i64,
}

fn push(q: &mut VecDeque<i64>, v: i64) {
    if q.len() == WINDOW {
        q.pop_front();
    }
    q.push_back(v);
}

/// (median, the value 98 percent are at or below)
fn spread(q: &VecDeque<i64>) -> (i64, i64) {
    let mut v: Vec<i64> = q.iter().copied().collect();
    v.sort_unstable();
    (v[v.len() / 2], v[(v.len() - 1) * 98 / 100])
}

impl MediaClock {
    /// A decoded frame. `true`: the timeline jumped or paused, nothing before this frame counts.
    pub fn note(&mut self, pts_us: u64, decoded_ns: u64) -> bool {
        let (pts, decoded) = (pts_us as i64 * 1000, decoded_ns as i64);
        let jumped = self.last_pts.is_some_and(|l| !(0..JUMP).contains(&(pts - l)) || (decoded - pts - self.median_own).abs() > JUMP);
        if jumped {
            *self = Self::default();
        }
        push(&mut self.own, decoded - pts);
        self.median_own = spread(&self.own).0;
        let Some(last) = self.last_pts.replace(pts) else {
            self.offset = decoded - pts;
            return jumped;
        };
        push(&mut self.intervals, pts - last);
        self.median_interval = spread(&self.intervals).0;
        push(&mut self.needed, decoded - last);
        let (median, late) = spread(&self.needed);
        let err = late.min(median + MAX_EXTRA) + MARGIN - self.offset;
        let behind = self.needed.iter().rev().take(LATE_RUN).map(|n| n - self.offset).min().unwrap_or(0);
        self.offset += if self.needed.len() < 8 {
            err // nothing is shown by this clock yet
        } else if behind > 0 && self.needed.len() >= LATE_RUN {
            (behind + MARGIN).min(SLEW_LATE)
        } else {
            err.clamp(-SLEW, SLEW)
        };
        jumped
    }

    /// PTS 0 is shown at this time (ns): what the pacer adds to a PTS.
    pub fn offset_ns(&self) -> i64 {
        self.offset
    }

    /// How much later than decoding the picture is shown on average, ms (the audio has to follow).
    pub fn delay_ms(&self) -> f32 {
        ((self.offset - self.median_own).max(0) as f64 / 1e6) as f32
    }

    /// The stream's frame rate (0 = not known yet).
    pub fn fps(&self) -> f64 {
        if self.median_interval > 0 && self.intervals.len() >= 8 { 1e9 / self.median_interval as f64 } else { 0.0 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 33) % n
        }
    }

    #[test]
    fn jitter_moves_the_clock_slowly_and_every_frame_is_there_in_time() {
        // 60 fps stamped on a 240 Hz grid (12.5 / 16.7 / 20.8 ms apart), each frame decoded 0..6 ms late
        let (mut c, mut rng, mut grid) = (MediaClock::default(), Rng(7), 0u64);
        let (mut prev, mut late) = (None::<(u64, i64)>, 0);
        for i in 0..900u64 {
            grid += [4, 4, 4, 5, 3][(i % 5) as usize];
            let pts = grid * 4167;
            let decoded = 5_000_000_000 + pts * 1000 + rng.below(6_000_000);
            assert!(!c.note(pts, decoded));
            if let Some((prev_pts, shown)) = prev
                && i > 150
            {
                assert!((c.offset_ns() - shown).abs() <= SLEW, "the clock hopped");
                // the pair (prev, this) starts to be shown at prev's time: this frame must have been decoded by then
                late += u32::from(decoded as i64 > prev_pts as i64 * 1000 + shown);
            }
            prev = Some((pts, c.offset_ns()));
        }
        assert!(late <= 40, "{late} of 750 frames came too late for their pair");
        assert!((c.fps() - 60.0).abs() < 1.0);
        assert!((19.0..26.0).contains(&c.delay_ms()), "{}", c.delay_ms());
    }

    #[test]
    fn an_even_stream_is_one_interval_and_a_millisecond_behind() {
        let mut c = MediaClock::default();
        for i in 0..200u64 {
            c.note(i * 16_667, 1_000_000_000 + i * 16_667_000);
        }
        assert!((c.delay_ms() - 17.67).abs() < 0.05, "{}", c.delay_ms());
        assert!(c.note(900_000_000, 5_000_000_000), "a new timeline starts over");
        assert_eq!(c.offset_ns(), 5_000_000_000 - 900_000_000_000);
    }

    #[test]
    fn a_lasting_step_back_is_followed_within_a_few_frames() {
        let mut c = MediaClock::default();
        for i in 0..200u64 {
            c.note(i * 16_667, 1_000_000_000 + i * 16_667_000);
        }
        for i in 200..215u64 {
            c.note(i * 16_667, 1_020_000_000 + i * 16_667_000);
        }
        assert!(c.offset_ns() >= 1_020_000_000 + 16_667_000, "{}", c.offset_ns());
        // ... and a single late frame changes nothing much
        let before = c.offset_ns();
        c.note(215 * 16_667, 1_040_000_000 + 215 * 16_667_000);
        assert!(c.offset_ns() - before <= SLEW);
    }
}
