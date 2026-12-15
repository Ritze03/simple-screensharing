//! The display's clock, read from the paint loop's own cadence: its refresh rate and the time each paint stands for.
//!
//! With Vsync presentation every paint waits for the display, so a loop that repaints at once after each frame runs at the refresh rate. Two
//! things blur that: the thread wakes up to a millisecond late, and now and then a paint comes a whole refresh late.
//!
//! * **Rate:** every interval counts as the whole number of refreshes nearest to it, so a missed paint does not lower the result (a plain mean
//!   over the window did: one missed paint in 90 is 1 %, and the content then runs against the display). A loop that is ALWAYS slower than
//!   the display is taken at its own rate: that is what is really shown.
//! * **Time of a paint:** one refresh after the previous one, pulled gently towards the measured time. The pacer derives the shown instant from
//!   it, so wake-up jitter must not get in. `Why one late paint does not advance it by two:` the swapchain holds one finished image, so the
//!   display does not see a paint that is late by less than a refresh; the clock catches up by [`PULL`] per paint, which is invisible.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Paints in the window.
const WINDOW: usize = 120;
/// An interval this long means the loop was not running at the display's pace.
const GAP: Duration = Duration::from_millis(120);
/// Paints needed before the estimate is trusted.
const MIN_PAINTS: usize = 30;
/// Share of the error taken back per paint, and its limit as a share of a refresh.
const PULL: f64 = 0.05;
const PULL_MAX: f64 = 0.03;
/// Off by more refreshes than this: not jitter, start again from the measured time.
const LOST: f64 = 2.0;

#[derive(Debug, Default)]
pub struct DisplayClock {
    stamps: VecDeque<Instant>,
    /// Length of a refresh, seconds; survives a pause (the display is the same one).
    tick: Option<f64>,
    /// The time the last paint stands for.
    at: Option<Instant>,
}

impl DisplayClock {
    pub fn new() -> Self {
        Self::default()
    }

    /// One paint happened at `now`; `fixed_hz` overrides the measured rate.
    pub fn note(&mut self, now: Instant, fixed_hz: Option<f64>) {
        if self.stamps.back().is_some_and(|&t| now.saturating_duration_since(t) > GAP) {
            self.stamps.clear();
            self.at = None;
        }
        self.stamps.push_back(now);
        while self.stamps.len() > WINDOW {
            self.stamps.pop_front();
        }
        self.tick = match fixed_hz {
            Some(hz) => Some(1.0 / hz),
            None if self.stamps.len() >= MIN_PAINTS => self.measure().or(self.tick),
            None => self.tick,
        };
        let Some(tick) = self.tick else { return };
        self.at = Some(match self.at {
            None => now,
            Some(at) => {
                let next = at + Duration::from_secs_f64(tick);
                let err = signed(now, next);
                if err.abs() > LOST * tick {
                    now
                } else {
                    add(next, (err * PULL).clamp(-PULL_MAX * tick, PULL_MAX * tick))
                }
            }
        });
    }

    fn measure(&self) -> Option<f64> {
        let d: Vec<f64> = self.stamps.iter().zip(self.stamps.iter().skip(1)).map(|(a, b)| (*b - *a).as_secs_f64()).collect();
        let mut v = d.clone();
        v.sort_unstable_by(f64::total_cmp);
        let mid = v[v.len() / 2];
        let ticks: f64 = d.iter().map(|x| (x / mid).round()).sum();
        (mid > 0.0 && ticks > 0.0).then(|| d.iter().sum::<f64>() / ticks)
    }

    /// The refresh rate in Hz once enough paints were seen in a row (afterwards always).
    pub fn hz(&self) -> Option<f64> {
        self.tick.map(|t| 1.0 / t)
    }

    /// The time the last paint stands for.
    pub fn time(&self) -> Option<Instant> {
        self.at
    }

    /// Another window drives now: maybe another display.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// `a - b` in seconds.
fn signed(a: Instant, b: Instant) -> f64 {
    if a >= b { (a - b).as_secs_f64() } else { -(b - a).as_secs_f64() }
}

fn add(t: Instant, secs: f64) -> Instant {
    if secs >= 0.0 { t + Duration::from_secs_f64(secs) } else { t.checked_sub(Duration::from_secs_f64(-secs)).unwrap_or(t) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Paints at `hz` with up to `jitter_ms` of late wake-up, every `miss`th one a refresh late; returns the clock and its largest step error.
    fn run(hz: f64, n: u32, jitter_ms: f64, miss: u32) -> (DisplayClock, f64) {
        let (mut c, t0, tick) = (DisplayClock::new(), Instant::now(), 1.0 / hz);
        let (mut rng, mut extra, mut worst, mut last) = (3u64, 0u32, 0.0f64, None::<Instant>);
        for i in 0..n {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let j = (rng >> 33) as f64 / (1u64 << 31) as f64 * jitter_ms / 1000.0;
            if miss > 0 && i % miss == miss - 1 {
                extra += 1;
            }
            c.note(t0 + Duration::from_secs_f64(f64::from(i + extra) * tick + j), None);
            let at = c.time();
            if i > 200
                && let (Some(a), Some(l)) = (at, last)
            {
                worst = worst.max(((a - l).as_secs_f64() - tick).abs());
            }
            last = at;
        }
        (c, worst)
    }

    #[test]
    fn finds_the_rate_also_when_paints_are_missed() {
        for hz in [60.0, 120.0, 144.0, 165.0, 240.0] {
            for miss in [0, 45, 7] {
                let got = run(hz, 400, 0.8, miss).0.hz().unwrap();
                assert!((got - hz).abs() < hz * 0.002, "{hz} Hz, every {miss}th missed: {got}");
            }
        }
    }

    #[test]
    fn the_paint_time_steps_evenly_through_jitter_and_missed_paints() {
        assert!(run(240.0, 600, 1.0, 0).1 < 0.000_15);
        assert!(run(120.0, 600, 1.0, 50).1 <= 0.04 / 120.0);
    }

    #[test]
    fn a_pause_keeps_the_rate_and_restarts_the_time() {
        let mut c = run(144.0, 100, 0.0, 0).0;
        let late = c.time().unwrap() + Duration::from_secs(1);
        c.note(late, None);
        assert!((c.hz().unwrap() - 144.0).abs() < 0.5);
        assert_eq!(c.time(), Some(late));
        c.reset();
        assert!(c.hz().is_none());
    }

    #[test]
    fn a_slow_loop_is_taken_at_its_own_rate() {
        let got = run(60.0, 300, 0.5, 0).0.hz().unwrap();
        assert!((got - 60.0).abs() < 0.2);
    }
}
