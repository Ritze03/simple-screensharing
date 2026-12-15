//! The display refresh rate, measured from the paint loop's own cadence.
//!
//! With Vsync presentation every paint waits for the display, so a loop that repaints at once after each frame runs at
//! exactly the refresh rate; its mean interval over a window is the rate. `Why the mean and not a minimum:` the first
//! frames after a pause run ahead of the vblank (the swapchain has free images) and would read as a short interval;
//! over a window of about a second those even out. A gap above [`GAP`] (the loop was idle) discards the window: it says
//! nothing about the display.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Paints in the window.
const WINDOW: usize = 90;
/// An interval this long means the loop was not running at the display's pace.
const GAP: Duration = Duration::from_millis(120);
/// Paints needed before the estimate is trusted.
const MIN_PAINTS: usize = 45;

#[derive(Debug, Default)]
pub struct RefreshEstimator {
    stamps: VecDeque<Instant>,
}

impl RefreshEstimator {
    pub fn new() -> Self {
        Self::default()
    }

    /// One paint happened at `now`.
    pub fn note(&mut self, now: Instant) {
        if self.stamps.back().is_some_and(|&t| now.saturating_duration_since(t) > GAP) {
            self.stamps.clear();
        }
        self.stamps.push_back(now);
        while self.stamps.len() > WINDOW {
            self.stamps.pop_front();
        }
    }

    /// The refresh rate in Hz once enough paints were seen in a row.
    pub fn hz(&self) -> Option<f64> {
        if self.stamps.len() < MIN_PAINTS {
            return None;
        }
        let span = self.stamps.back()?.saturating_duration_since(*self.stamps.front()?).as_secs_f64();
        (span > 0.0).then(|| (self.stamps.len() - 1) as f64 / span)
    }

    pub fn reset(&mut self) {
        self.stamps.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(e: &mut RefreshEstimator, t0: Instant, n: usize, hz: f64) -> Instant {
        let mut t = t0;
        for _ in 0..n {
            e.note(t);
            t += Duration::from_secs_f64(1.0 / hz);
        }
        t
    }

    #[test]
    fn measures_a_steady_loop() {
        let mut e = RefreshEstimator::new();
        feed(&mut e, Instant::now(), 100, 144.0);
        assert!((e.hz().unwrap() - 144.0).abs() < 0.5);
    }

    #[test]
    fn needs_enough_paints() {
        let mut e = RefreshEstimator::new();
        feed(&mut e, Instant::now(), 20, 120.0);
        assert!(e.hz().is_none());
    }

    #[test]
    fn an_idle_gap_discards_the_window() {
        let mut e = RefreshEstimator::new();
        let t = feed(&mut e, Instant::now(), 80, 120.0);
        // the loop stopped for a second, then runs at 60
        feed(&mut e, t + Duration::from_secs(1), 10, 60.0);
        assert!(e.hz().is_none());
        feed(&mut e, t + Duration::from_secs(3), 60, 60.0);
        assert!((e.hz().unwrap() - 60.0).abs() < 0.5);
    }

    #[test]
    fn bursts_after_a_pause_even_out_over_the_window() {
        let mut e = RefreshEstimator::new();
        let mut t = Instant::now();
        for _ in 0..3 {
            e.note(t);
            t += Duration::from_millis(1); // swapchain free images: fast frames
        }
        for _ in 0..87 {
            e.note(t);
            t += Duration::from_secs_f64(1.0 / 120.0);
        }
        let hz = e.hz().unwrap();
        assert!((hz - 120.0).abs() < 4.0, "{hz}");
    }
}
