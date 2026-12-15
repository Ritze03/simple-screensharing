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
//! * **Never more than [`MAX_DELAY`] behind** the normal (lower-quartile) decode time of the last [`WINDOW`]. `Why:` a nearly still AV1 share
//!   sends 15 to 33 frames per second and one keyframe of 0.5 to 1 MB per second, which needs 100 to 480 ms on the wire; everything queued
//!   behind it is late too. The offset used to follow that lateness (1151 ms was logged by a live viewer) and came back at 0.25 ms per frame,
//!   the content time fell behind every frame the pacer still holds, so nothing was generated, and the audio was delayed by the same value.
//!   Late frames are now shown late, or skipped if a newer one is there, and the clock stays. `Why 90 ms:` what the ring and the waiting
//!   queue can hold at 60 fps (seven frames); one interval at 15 fps plus some jitter also fits.
//! * **Back to normal fast:** a delay well above what is needed is taken back at a tenth of real time, so a full 90 ms in under a second.
//! * **A late frame is no new timeline.** Only a PTS that goes back, a pause, or a frame far too EARLY (the sharer's clock was restarted, a
//!   buffer shrank) starts over. `Why:` a keyframe 480 ms late did, and its lateness became the new normal.
//!
//! `Why not the library's own timing (arrival mode):` it takes each interval from the times it is given and recomputes its delay from their
//! spread at every frame. With real capture stamps that hopped by 2 ms several times a second: the content stepped 10 ms, then 6 ms, where
//! every step should be 8.

use std::collections::VecDeque;

const MS: i64 = 1_000_000;
/// How far back the clock looks, by PTS. `Why by time and not a number of frames:` 120 frames are 8 s at 15 fps.
const WINDOW: i64 = 2000 * MS;
/// ... and at most this many frames.
const WINDOW_FRAMES: usize = 256;
/// The offset moves by at most this share of the time between two frames (a change of speed of 1.5 %, which nobody sees) ...
const SLEW: f64 = 0.015;
/// ... by this towards less delay when it is more than [`EXCESS`] above what is needed ...
const SLEW_BACK: f64 = 0.10;
const EXCESS: i64 = 15 * MS;
/// ... and by this when the last [`LATE_RUN`] frames were all too late: the picture is stuttering already, get out of it.
const SLEW_LATE: f64 = 0.18;
const LATE_RUN: usize = 5;
/// Upper limit of the delay added for jitter. `Why limited:` waiting frames are decoded pictures in memory.
const MAX_EXTRA: i64 = 25 * MS;
/// Upper limit of the whole delay (see the module docs).
const MAX_DELAY: i64 = 90 * MS;
/// Covers the wake-up jitter of the paint loop.
const MARGIN: i64 = MS;
/// A frame this much too early is another timeline (the sharer restarted its clock), a gap this long is no interval: start over.
const JUMP: i64 = 250 * MS;

/// One decoded frame, ns.
#[derive(Debug, Clone, Copy)]
struct Seen {
    pts: i64,
    /// Decoded minus its own PTS.
    own: i64,
    /// (decoded minus the PTS before it, the interval); `None` after a gap.
    pair: Option<(i64, i64)>,
}

#[derive(Debug, Default)]
pub struct MediaClock {
    /// Newest last.
    seen: VecDeque<Seen>,
    /// The normal decode time (lower quartile) and the median, as offsets like `own`.
    base_own: i64,
    median_own: i64,
    median_interval: i64,
    pairs: usize,
    offset: i64,
}

/// The values at these shares (0..=100) of `v`; `v` is not empty.
fn at_percent<const N: usize>(mut v: Vec<i64>, p: [usize; N]) -> [i64; N] {
    v.sort_unstable();
    p.map(|p| if p == 50 { v[v.len() / 2] } else { v[(v.len() - 1) * p / 100] })
}

impl MediaClock {
    /// A decoded frame. `true`: the timeline jumped or paused, nothing before this frame counts.
    pub fn note(&mut self, pts_us: u64, decoded_ns: u64) -> bool {
        let (pts, decoded) = (pts_us as i64 * 1000, decoded_ns as i64);
        let own = decoded - pts;
        let last = self.seen.back().map(|s| s.pts);
        let step = last.map(|l| pts - l);
        // (earlier than every frame of the window, not than the median: behind a late keyframe most of the window can be late)
        let earliest = self.seen.iter().map(|s| s.own).min();
        let restarted = step.is_some_and(|d| d < 0) || earliest.is_some_and(|e| own < e - JUMP);
        let paused = step.is_some_and(|d| d >= JUMP);
        if restarted {
            *self = Self::default();
        }
        while self.seen.len() >= WINDOW_FRAMES || self.seen.front().is_some_and(|s| pts - s.pts > WINDOW) {
            self.seen.pop_front();
        }
        if paused {
            // the intervals before the pause say nothing about the ones after it; how long a frame takes to get here still holds
            self.seen.iter_mut().for_each(|s| s.pair = None);
        }
        let pair = match (last, step) {
            (Some(l), Some(d)) if !restarted && !paused => Some((decoded - l, d)),
            _ => None,
        };
        self.seen.push_back(Seen { pts, own, pair });
        [self.base_own, self.median_own] = at_percent(self.seen.iter().map(|s| s.own).collect(), [25, 50]);
        let limit = self.base_own + MAX_DELAY;
        let Some((_, interval)) = pair else {
            self.pairs = 0;
            self.offset = own.min(limit);
            return restarted || paused;
        };
        let pairs = || self.seen.iter().filter_map(|s| s.pair);
        self.pairs = pairs().count();
        [self.median_interval] = at_percent(pairs().map(|p| p.1).collect(), [50]);
        let [median, late] = at_percent(pairs().map(|p| p.0).collect(), [50, 98]);
        let err = late.min(median + MAX_EXTRA) + MARGIN - self.offset;
        let behind = self.seen.iter().rev().take(LATE_RUN).map_while(|s| s.pair).map(|p| p.0 - self.offset).min().unwrap_or(0);
        let share = |s: f64| (interval as f64 * s) as i64;
        self.offset += if self.pairs < 8 {
            err // nothing is shown by this clock yet
        } else if behind > 0 {
            (behind + MARGIN).min(share(SLEW_LATE))
        } else if err < -EXCESS {
            err.max(-share(SLEW_BACK))
        } else {
            err.clamp(-share(SLEW), share(SLEW))
        };
        self.offset = self.offset.min(limit);
        false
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
        if self.median_interval > 0 && self.pairs >= 8 { 1e9 / self.median_interval as f64 } else { 0.0 }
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
                assert!((c.offset_ns() - shown).abs() <= 5 * 4167 * 15, "the clock hopped");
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
        assert!(c.offset_ns() - before <= 250_000);
    }

    /// A sender at `fps` (its intervals vary by a third, as for a nearly still picture) over a link of `mbit`: 12 KB per frame and one keyframe of
    /// `key_kb` per second, each sent after the one before it. `(pts_us, decoded_ns)` per frame.
    fn keyframes_over_a_slow_link(fps: u64, key_kb: u64, mbit: u64, secs: u64) -> Vec<(u64, u64)> {
        let (mut rng, mut pts, mut free, mut next_key) = (Rng(3), 0u64, 0u64, 1_000_000u64);
        let mut out = Vec::new();
        while pts < secs * 1_000_000 {
            let step = 1_000_000 / fps;
            pts += step * 2 / 3 + rng.below(step * 2 / 3);
            let kb = if pts >= next_key {
                next_key += 1_000_000;
                key_kb
            } else {
                12
            };
            free = free.max(pts) + kb * 8_000 / mbit;
            out.push((pts, 7_000_000_000 + (free + 6_000) * 1000));
        }
        out
    }

    #[test]
    fn late_keyframes_never_push_the_delay_up_and_it_returns_to_normal() {
        // the live logs: 15 to 33 frames per second, keyframes of 500 to 990 kB that arrive 100 to 480 ms late
        for (fps, key_kb, mbit) in [(31, 990, 17), (30, 500, 17), (30, 900, 40), (15, 990, 25), (33, 990, 10)] {
            let mut c = MediaClock::default();
            let (mut worst, mut sum, mut n) = (0f32, 0f32, 0);
            for (pts, decoded) in keyframes_over_a_slow_link(fps, key_kb, mbit, 40) {
                assert!(!c.note(pts, decoded), "a late keyframe is no new timeline");
                worst = worst.max(c.delay_ms());
                (sum, n) = (sum + c.delay_ms(), n + 1);
            }
            assert!(worst <= 90.0, "{fps} fps, {key_kb} kB at {mbit} Mbit/s: {worst} ms");
            println!("{fps} fps, {key_kb} kB at {mbit} Mbit/s: worst {worst:.1} ms, mean {:.1} ms", sum / n as f32);
        }
        // ... and one stall of 480 ms in an even 60 fps stream is nearly gone after one second and forgotten after three
        let mut c = MediaClock::default();
        let mut free = 0u64;
        let mut after = Vec::new();
        for i in 0..900u64 {
            let pts = i * 16_667;
            free = free.max(pts) + if i == 300 { 480_000 } else { 4_000 };
            c.note(pts, 1_000_000_000 + free * 1000);
            assert!(c.delay_ms() <= 90.0);
            if i >= 300 + 100 {
                after.push(c.delay_ms());
            }
        }
        assert!(after.iter().all(|d| *d < 45.0), "{:?}", after.first());
        assert!(after.iter().skip(100).all(|d| *d < 25.0), "{:?}", after.get(100));
    }

    #[test]
    fn a_pause_keeps_what_is_known_about_the_way_here() {
        let mut c = MediaClock::default();
        for i in 0..200u64 {
            c.note(i * 16_667, 1_000_000_000 + i * 16_667_000);
        }
        // a still picture for 0.7 s, then a keyframe that takes 400 ms, then motion again
        let start = 199 * 16_667 + 700_000;
        assert!(c.note(start, 1_400_000_000 + start * 1000));
        assert!(c.offset_ns() <= 1_000_000_000 + MAX_DELAY, "{}", c.offset_ns());
    }
}
