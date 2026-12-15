//! Pair logic of the streamer's motion data: which estimated field belongs to which two frames the viewer really receives.
//!
//! The estimator works on the frames the encoder was given (identified by their buffer PTS); the viewer sees the access units the
//! pump stamped with a wire PTS. A field is only worth sending when BOTH of its frames were stamped and the pump stamped them one
//! right after the other (consecutive streamed frames): a frame the encoder dropped, a frame the tap skipped, or one that was never
//! sent leaves a hole in the stamping order and the pair is discarded, never sent as if it were adjacent.
//!
//! `Why a stamp ring and not the estimator's own order:` the encoder may drop a frame between two tapped ones, and the encoder's
//! output is late (a few frames) against the tap, so the field is often ready BEFORE its second frame has a wire PTS. The matcher
//! therefore holds a field until the stamp of its `curr` arrives and checks adjacency in stamping order, which is exactly the order
//! the viewer receives.
//!
//! Platform independent and free of any GPU or network type, so every rule here is unit tested.

use std::collections::VecDeque;

/// Stamps remembered (about two seconds at 120 fps; a field whose frames fell out is stale anyway).
pub const RING_CAP: usize = 256;
/// Fields held while their `curr` frame has not been stamped yet (encoder latency is a few frames; this is a
/// quarter of a second at 120 fps).
pub const PENDING_CAP: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    buffer_pts_us: u64,
    wire_pts_us: u64,
}

/// A field ready to go out: the two wire PTS values (exact, as stamped on the video access units) and what the estimator produced.
#[derive(Debug, PartialEq)]
pub struct Ready<T> {
    pub prev_wire_pts_us: u64,
    pub curr_wire_pts_us: u64,
    pub payload: T,
}

/// What became of the fields given to a [`Matcher`], for the stats line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MatchStats {
    /// Fields matched to two consecutive stamped frames.
    pub matched: u64,
    /// Fields dropped because `curr` was never stamped (the encoder dropped that frame, or it was not sent).
    pub never_sent: u64,
    /// Fields dropped because `prev` and `curr` were not consecutive streamed frames (or `prev` was not sent).
    pub not_adjacent: u64,
    /// Fields dropped because they waited too long for their `curr` stamp (the pending list was full).
    pub overflow: u64,
}

struct Pending<T> {
    prev_buffer_pts_us: u64,
    curr_buffer_pts_us: u64,
    payload: T,
}

/// The PTS ring and the held fields of one destination.
pub struct Matcher<T> {
    ring: VecDeque<Stamp>,
    pending: VecDeque<Pending<T>>,
    stats: MatchStats,
}

impl<T> Default for Matcher<T> {
    fn default() -> Self {
        Self { ring: VecDeque::new(), pending: VecDeque::new(), stats: MatchStats::default() }
    }
}

/// Equal PTS, give or take one microsecond: the encoder's clock is shifted by a constant that the helper reader measures in whole
/// microseconds, so a nanosecond truncation can land one off. Frames are at least 4 ms apart, so this never confuses two of them.
fn same(a: u64, b: u64) -> bool {
    a.abs_diff(b) <= 1
}

enum Verdict {
    Ready(u64, u64),
    NeverSent,
    NotAdjacent,
    Wait,
}

impl<T> Matcher<T> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn stats(&self) -> MatchStats {
        self.stats
    }

    /// Forgets every stamp and every held field (a new share, a branch swap that restarts the encoder's frame sequence).
    pub fn clear(&mut self) {
        self.ring.clear();
        self.pending.clear();
    }

    fn verdict(&self, prev_buffer_pts_us: u64, curr_buffer_pts_us: u64) -> Verdict {
        let Some(at) = self.ring.iter().rposition(|s| same(s.buffer_pts_us, curr_buffer_pts_us)) else {
            // The newest stamp is already past `curr` (stamping order follows the buffer order): it will never come.
            return if self.ring.back().is_some_and(|s| s.buffer_pts_us > curr_buffer_pts_us) { Verdict::NeverSent } else { Verdict::Wait };
        };
        match at.checked_sub(1).map(|i| self.ring[i]) {
            Some(p) if same(p.buffer_pts_us, prev_buffer_pts_us) && p.wire_pts_us < self.ring[at].wire_pts_us => Verdict::Ready(p.wire_pts_us, self.ring[at].wire_pts_us),
            _ => Verdict::NotAdjacent,
        }
    }

    fn finish(&mut self, v: Verdict, payload: T) -> Option<Ready<T>> {
        match v {
            Verdict::Ready(prev_wire_pts_us, curr_wire_pts_us) => {
                self.stats.matched += 1;
                Some(Ready { prev_wire_pts_us, curr_wire_pts_us, payload })
            }
            Verdict::NeverSent => {
                self.stats.never_sent += 1;
                None
            }
            Verdict::NotAdjacent => {
                self.stats.not_adjacent += 1;
                None
            }
            Verdict::Wait => unreachable!("held, not finished"),
        }
    }

    /// The pump stamped the access unit made from buffer `buffer_pts_us` with `wire_pts_us` (call it exactly where the wire PTS is
    /// taken, in stamping order). Returns the held fields this stamp completes.
    pub fn stamp(&mut self, buffer_pts_us: u64, wire_pts_us: u64) -> Vec<Ready<T>> {
        self.ring.push_back(Stamp { buffer_pts_us, wire_pts_us });
        while self.ring.len() > RING_CAP {
            self.ring.pop_front();
        }
        let mut out = Vec::new();
        let mut held = VecDeque::with_capacity(self.pending.len());
        while let Some(p) = self.pending.pop_front() {
            match self.verdict(p.prev_buffer_pts_us, p.curr_buffer_pts_us) {
                Verdict::Wait => held.push_back(p),
                v => out.extend(self.finish(v, p.payload)),
            }
        }
        self.pending = held;
        out
    }

    /// The estimator produced `payload` for the pair (`prev`, `curr`) of buffer PTS values. Ready at once when both are stamped, otherwise
    /// held until the stamp of `curr` arrives.
    pub fn field(&mut self, prev_buffer_pts_us: u64, curr_buffer_pts_us: u64, payload: T) -> Option<Ready<T>> {
        match self.verdict(prev_buffer_pts_us, curr_buffer_pts_us) {
            Verdict::Wait => {
                self.pending.push_back(Pending { prev_buffer_pts_us, curr_buffer_pts_us, payload });
                while self.pending.len() > PENDING_CAP {
                    self.pending.pop_front();
                    self.stats.overflow += 1;
                }
                None
            }
            v => self.finish(v, payload),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Buffer PTS 1000 * n, wire PTS 7 + 1000 * n + a constant offset: the two clocks are unrelated on purpose.
    fn w(n: u64) -> u64 {
        50_000 + n * 1000 + 7
    }
    fn b(n: u64) -> u64 {
        n * 1000
    }

    #[test]
    fn a_field_waits_for_the_late_stamp_of_its_frame() {
        let mut m = Matcher::new();
        assert!(m.stamp(b(1), w(1)).is_empty());
        // the estimator is ahead of the encoder: the field for (1, 2) arrives before frame 2 is stamped
        assert!(m.field(b(1), b(2), "f12").is_none());
        let r = m.stamp(b(2), w(2));
        assert_eq!(r, vec![Ready { prev_wire_pts_us: w(1), curr_wire_pts_us: w(2), payload: "f12" }]);
        assert_eq!(m.stats().matched, 1);
    }

    #[test]
    fn a_field_after_both_stamps_is_ready_at_once() {
        let mut m = Matcher::new();
        m.stamp(b(1), w(1));
        m.stamp(b(2), w(2));
        let r = m.field(b(1), b(2), 5u8).unwrap();
        assert_eq!((r.prev_wire_pts_us, r.curr_wire_pts_us, r.payload), (w(1), w(2), 5));
    }

    #[test]
    fn a_frame_the_encoder_dropped_makes_no_packet() {
        // frames 1, 2, 3 reached the estimator, the encoder dropped frame 2: the viewer receives 1 then 3
        let mut m = Matcher::new();
        m.stamp(b(1), w(1));
        assert!(m.field(b(1), b(2), 12).is_none()); // waits for frame 2's stamp
        assert!(m.field(b(2), b(3), 23).is_none());
        // frame 3 is stamped; frame 2 never will be: both fields are dropped as soon as the stamp past them shows up
        assert!(m.stamp(b(3), w(2)).is_empty());
        let s = m.stats();
        assert_eq!((s.matched, s.never_sent, s.not_adjacent), (0, 1, 1), "(1,2): 2 never sent; (2,3): 2 is not before 3");
        // 1 and 3 ARE consecutive streamed frames now (2 never went out): a field for exactly that pair is valid
        // (the estimator only makes it when the tap saw nothing between them, i.e. the encoder never got frame 2)
        let r = m.field(b(1), b(3), 13).unwrap();
        assert_eq!((r.prev_wire_pts_us, r.curr_wire_pts_us), (w(1), w(2)));
    }

    #[test]
    fn non_consecutive_frames_are_refused() {
        let mut m = Matcher::new();
        for n in 1..=4 {
            m.stamp(b(n), w(n));
        }
        assert!(m.field(b(1), b(3), ()).is_none()); // 2 was streamed in between
        assert!(m.field(b(3), b(2), ()).is_none()); // wrong order
        assert!(m.field(b(3), b(4), ()).is_some());
        assert_eq!(m.stats().matched, 1);
        assert_eq!(m.stats().not_adjacent, 2);
    }

    #[test]
    fn the_first_stamped_frame_has_no_previous() {
        let mut m = Matcher::new();
        m.stamp(b(1), w(1));
        assert!(m.field(b(0), b(1), ()).is_none());
        assert_eq!(m.stats().not_adjacent, 1);
    }

    #[test]
    fn wire_pts_must_advance() {
        let mut m = Matcher::new();
        m.stamp(b(1), 100);
        m.stamp(b(2), 100);
        assert!(m.field(b(1), b(2), ()).is_none());
    }

    #[test]
    fn pending_is_bounded() {
        let mut m = Matcher::new();
        for n in 0..(PENDING_CAP as u64 + 5) {
            assert!(m.field(b(n + 100), b(n + 101), n).is_none());
        }
        assert_eq!(m.stats().overflow, 5);
        // the oldest five were forgotten: stamping them completes nothing, the newest still match
        m.stamp(b(100), w(100));
        let r = m.stamp(b(101), w(101));
        assert!(r.is_empty(), "field 100 -> 101 was among the dropped ones");
        let newest = PENDING_CAP as u64 + 4;
        m.stamp(b(newest + 100), w(newest + 100));
        let r = m.stamp(b(newest + 101), w(newest + 101));
        assert_eq!(r.len(), 1);
    }

    #[test]
    fn the_ring_is_bounded_and_clear_forgets_everything() {
        let mut m: Matcher<()> = Matcher::new();
        for n in 0..(RING_CAP as u64 + 10) {
            m.stamp(b(n), w(n));
        }
        assert!(m.field(b(0), b(1), ()).is_none(), "frame 0 and 1 fell out of the ring");
        m.stamp(b(500), w(500));
        m.clear();
        assert!(m.field(b(499), b(500), ()).is_none());
    }

    #[test]
    fn several_held_fields_resolve_in_stamp_order() {
        let mut m = Matcher::new();
        m.stamp(b(1), w(1));
        assert!(m.field(b(1), b(2), 12).is_none());
        assert!(m.field(b(2), b(3), 23).is_none());
        assert_eq!(m.stamp(b(2), w(2)).iter().map(|r| r.payload).collect::<Vec<_>>(), vec![12]);
        assert_eq!(m.stamp(b(3), w(3)).iter().map(|r| r.payload).collect::<Vec<_>>(), vec![23]);
        assert_eq!(m.stats().matched, 2);
    }
}
