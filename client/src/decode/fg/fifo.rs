//! The ordered frame queue beside the latest-only slot, active only while frame generation is on.
//!
//! `Why a queue at all:` the slot keeps the newest decoded frame and drops the older ones, which is right for a
//! viewer that shows the newest frame. Frame generation needs the frames in order, each once (a pair is two
//! consecutive real frames), so the decoder also pushes every published frame here. `Why capped at 6:` the pacer
//! consumes frames at every paint (a few ms apart); more than that waiting (50 ms at 120 fps) means the paint loop is stalled, and an
//! older frame is then worth less than a newer one (the oldest is dropped, like the slot does).

use std::collections::VecDeque;

/// Frames waiting for the paint loop.
pub const FIFO_CAP: usize = 6;

/// A bounded FIFO that drops its oldest entry when full.
#[derive(Debug)]
pub struct FrameFifo<T> {
    q: VecDeque<T>,
    cap: usize,
    dropped: u64,
}

impl<T> FrameFifo<T> {
    pub fn new(cap: usize) -> Self {
        Self { q: VecDeque::with_capacity(cap + 1), cap: cap.max(1), dropped: 0 }
    }

    /// Appends `item`; returns how many older entries were dropped to make room (0 or 1).
    pub fn push(&mut self, item: T) -> usize {
        let mut dropped = 0;
        while self.q.len() >= self.cap {
            self.q.pop_front();
            self.dropped += 1;
            dropped += 1;
        }
        self.q.push_back(item);
        dropped
    }

    /// The oldest waiting entry.
    pub fn pop(&mut self) -> Option<T> {
        self.q.pop_front()
    }

    pub fn len(&self) -> usize {
        self.q.len()
    }

    pub fn is_empty(&self) -> bool {
        self.q.is_empty()
    }

    pub fn clear(&mut self) {
        self.q.clear();
    }

    /// Entries dropped for lack of room since creation.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_order_and_each_item_once() {
        let mut f = FrameFifo::new(3);
        for i in 1..=3 {
            assert_eq!(f.push(i), 0);
        }
        assert_eq!((f.pop(), f.pop(), f.pop(), f.pop()), (Some(1), Some(2), Some(3), None));
    }

    #[test]
    fn full_queue_drops_the_oldest() {
        let mut f = FrameFifo::new(3);
        for i in 1..=5 {
            f.push(i);
        }
        assert_eq!(f.len(), 3);
        assert_eq!(f.dropped(), 2);
        assert_eq!((f.pop(), f.pop(), f.pop()), (Some(3), Some(4), Some(5)));
    }

    #[test]
    fn clear_empties_without_counting_drops() {
        let mut f = FrameFifo::new(2);
        f.push('a');
        f.push('b');
        f.clear();
        assert!(f.is_empty());
        assert_eq!(f.dropped(), 0);
        assert_eq!(f.push('c'), 0);
    }

    #[test]
    fn a_zero_cap_still_holds_one() {
        let mut f = FrameFifo::new(0);
        f.push(1);
        assert_eq!(f.push(2), 1);
        assert_eq!(f.pop(), Some(2));
    }
}
