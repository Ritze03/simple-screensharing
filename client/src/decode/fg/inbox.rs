//! Where decoded motion packets wait for their frame pair.
//!
//! The network side calls [`MotionInbox::push`] with the wire PTS of `curr` and the packet (the 8-byte PTS already
//! stripped); the viewer pipeline asks [`MotionInbox::lookup`] for the pair it is about to estimate.
//!
//! # Pairing
//!
//! A packet describes `prev -> curr` where `curr`'s PTS is the wire PTS and `prev = curr - prev_delta_us`. A pair of
//! decoded frames matches only when BOTH PTS agree exactly. `Why exact:` the PTS is the sender's capture time in whole
//! microseconds, carried unchanged through the decoder (checked by the `decoded_pts_is_exact` test and, on the VA path,
//! by the timing report's `undecoded` count); a near match would pair a motion field with the wrong pictures, which
//! looks worse than no generated frame. If the decoder dropped a frame between the two, `prev` is not the packet's
//! `prev` and the pair simply has no motion: real frames only for that pair.
//!
//! # The interface mask
//!
//! The packets carry only what changed in the mask (`protocol::motion::ui`), so the inbox keeps the viewer's copy ([`UiView`]) and brings it up to date in
//! PTS order: at the lookup of a pair it takes every packet up to that pair's and none after it, because the mask must be that pair's own. A packet
//! pushed out of the window is taken too, not lost. No mask (an older streamer, a packet that came too late): the pair is interpolated unprotected.
//!
//! The inbox is bounded (a short window of packets), so a stalled consumer or a flood cannot grow it.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

#[cfg(target_os = "linux")]
use super::framegen;
use crate::protocol::motion;
use crate::protocol::motion::ui::UiView;

/// Packets kept: about 2 s at 120 fps. `Why so many:` motion arrives without the video's playout delay (Settings > Playback, up to 2 s), so a packet waits
/// for its frames that long. About 35 kB each at 1080p.
const CAPACITY: usize = 256;

/// Counters for the stats line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InboxStats {
    /// Packets accepted.
    pub pushed: u64,
    /// Packets refused by the decoder (corrupt, wrong version or grid).
    pub rejected: u64,
    /// Lookups that found their pair.
    pub matched: u64,
    /// Lookups that did not (no packet yet, or the pair's PTS differ).
    pub missing: u64,
}

struct Entry {
    prev_pts: u64,
    field: Arc<motion::Field>,
}

/// A pair's motion, and the interface mask of that pair (one bit per pixel, `UiView::bits`).
pub type PairMotion = (Arc<motion::Field>, Option<Arc<Vec<u32>>>);

#[derive(Default)]
struct Inner {
    by_curr: BTreeMap<u64, Entry>,
    order: VecDeque<u64>,
    stats: InboxStats,
    ui: Option<UiView>,
    /// Packets up to this PTS are in `ui`.
    ui_pts: u64,
    version_warned: bool,
}

impl Inner {
    /// Brings the mask up to date with packet `pts`.
    fn take_ui(&mut self, pts: u64, f: &motion::Field) {
        self.ui_pts = pts;
        let Some(u) = &f.ui else { return };
        let size = (f.width, f.height);
        self.ui.take_if(|v| v.size() != size);
        self.ui.get_or_insert_with(|| UiView::new(size.0, size.1)).apply(u);
    }
}

/// A bounded, thread-safe store of decoded motion packets of one video stream. Cheap to clone (a handle).
#[derive(Clone, Default)]
pub struct MotionInbox(Arc<Mutex<Inner>>);

impl MotionInbox {
    pub fn new() -> Self {
        Self::default()
    }

    /// Decodes `packet` (the motion payload without its 8-byte PTS) for the frame at wire PTS `pts_us` and stores it.
    /// Never panics on a bad packet; it is counted in [`InboxStats::rejected`].
    pub fn push(&self, pts_us: u64, packet: &[u8]) {
        let decoded = motion::decode(packet);
        let mut g = self.0.lock().unwrap();
        match decoded {
            Ok(field) => {
                g.stats.pushed += 1;
                let prev_pts = pts_us.saturating_sub(u64::from(field.prev_delta_us));
                if g.by_curr.insert(pts_us, Entry { prev_pts, field: Arc::new(field) }).is_none() {
                    g.order.push_back(pts_us);
                }
                while g.order.len() > CAPACITY {
                    if let Some(old) = g.order.pop_front()
                        && let Some(e) = g.by_curr.remove(&old)
                        && old > g.ui_pts
                    {
                        g.take_ui(old, &e.field);
                    }
                }
            }
            Err(e) => {
                g.stats.rejected += 1;
                if let (motion::Error::Version(v), false) = (&e, g.version_warned) {
                    g.version_warned = true;
                    tracing::warn!("the streamer sends motion data of version {v}, this app knows up to {}: only real frames are shown (update the app)", motion::VERSION);
                }
            }
        }
    }

    /// Forgets every packet (a new stream, a reconnect, a switch off).
    pub fn clear(&self) {
        let mut g = self.0.lock().unwrap();
        g.by_curr.clear();
        g.order.clear();
        g.ui = None;
        g.ui_pts = 0;
    }

    /// The motion of the pair (`prev_pts`, `curr_pts`), if a packet for exactly this pair arrived.
    pub fn lookup(&self, prev_pts: u64, curr_pts: u64) -> Option<PairMotion> {
        let mut g = self.0.lock().unwrap();
        let hit = g.by_curr.get(&curr_pts).filter(|e| e.prev_pts == prev_pts).map(|e| e.field.clone());
        let Some(field) = hit else {
            g.stats.missing += 1;
            return None;
        };
        g.stats.matched += 1;
        let due: Vec<_> = g.by_curr.iter().filter(|(p, _)| **p > g.ui_pts && **p <= curr_pts).map(|(p, e)| (*p, e.field.clone())).collect();
        for (p, f) in due {
            g.take_ui(p, &f);
        }
        // (a newer packet is in already: the mask is another pair's)
        let ui = (field.ui.is_some() && g.ui_pts == curr_pts).then(|| g.ui.as_ref().map(|v| Arc::new(v.bits().to_vec()))).flatten();
        Some((field, ui))
    }

    /// Like [`lookup`](Self::lookup) without counting (a probe).
    pub fn peek(&self, prev_pts: u64, curr_pts: u64) -> bool {
        let g = self.0.lock().unwrap();
        g.by_curr.get(&curr_pts).is_some_and(|e| e.prev_pts == prev_pts)
    }

    pub fn len(&self) -> usize {
        self.0.lock().unwrap().by_curr.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn stats(&self) -> InboxStats {
        self.0.lock().unwrap().stats
    }
}

/// The library's [`framegen::Field`] for a decoded packet.
///
/// `v0` is `Some` only where it differs from `v1` (the library's "second vector"); the HUD evidence is NOT sent, so
/// every block is marked as possibly still (`hud = true`), which is what the library's import expects from a sender
/// that leaves the plane absent (measured loss <= 0.02 dB). The camera is `valid` when the packet carries one.
#[cfg(target_os = "linux")]
pub fn library_field(f: &motion::Field) -> framegen::Field {
    use super::framegen::{Block, Camera};
    let n = f.gw as usize * f.gh as usize;
    let mut out = framegen::Field::zero(f.gw, f.gh);
    out.camera = match f.camera {
        Some(aff) => Camera { valid: true, aff },
        None => Camera::default(),
    };
    for d in 0..2 {
        for i in 0..n.min(f.v1[d].len()) {
            let v1 = f.v1[d][i];
            let v0 = f.v0[d].get(i).copied().filter(|v| *v != v1);
            out.dirs[d][i] = Block { v1, v0, hud: true };
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(w: u16, h: u16, delta: u32) -> Vec<u8> {
        let mut f = motion::Field::zeroed(w, h);
        f.prev_delta_us = delta;
        motion::encode(&f)
    }

    #[test]
    fn exact_pair_matches() {
        let inbox = MotionInbox::new();
        inbox.push(1_016_667, &packet(64, 64, 16_667));
        assert!(inbox.lookup(1_000_000, 1_016_667).is_some());
        assert_eq!(inbox.stats().matched, 1);
    }

    #[test]
    fn a_pair_off_by_one_microsecond_does_not_match() {
        let inbox = MotionInbox::new();
        inbox.push(1_016_667, &packet(64, 64, 16_667));
        assert!(inbox.lookup(1_000_001, 1_016_667).is_none());
        assert!(inbox.lookup(1_000_000, 1_016_668).is_none());
        assert_eq!(inbox.stats().missing, 2);
    }

    #[test]
    fn a_pair_with_a_dropped_frame_in_between_has_no_motion() {
        // the packet is for (2000 -> 3000); the decoder dropped the frame at 3000, so the pair is (2000 -> 4000)
        let inbox = MotionInbox::new();
        inbox.push(3000, &packet(64, 64, 1000));
        inbox.push(4000, &packet(64, 64, 1000));
        assert!(inbox.lookup(2000, 4000).is_none());
        assert!(inbox.lookup(3000, 4000).is_some());
    }

    #[test]
    fn garbage_is_counted_not_stored() {
        let inbox = MotionInbox::new();
        inbox.push(10, &[]);
        inbox.push(10, &[1, 2, 3]);
        inbox.push(10, &vec![0xFFu8; 4000]);
        assert!(inbox.is_empty());
        assert_eq!(inbox.stats().rejected, 3);
    }

    #[test]
    fn it_is_bounded_and_forgets_the_oldest() {
        let inbox = MotionInbox::new();
        let p = packet(32, 32, 10);
        for i in 0..(CAPACITY as u64 + 20) {
            inbox.push(1000 + i * 10, &p);
        }
        assert_eq!(inbox.len(), CAPACITY);
        assert!(!inbox.peek(1000 - 10, 1000)); // gone (and was never for this prev anyway)
        let newest = 1000 + (CAPACITY as u64 + 19) * 10;
        assert!(inbox.peek(newest - 10, newest));
        assert!(!inbox.peek(1000 + 10 * 10 - 10, 1000 + 10 * 10));
    }

    #[test]
    fn a_repeated_pts_replaces_not_duplicates() {
        let inbox = MotionInbox::new();
        inbox.push(500, &packet(32, 32, 10));
        inbox.push(500, &packet(32, 32, 20));
        assert_eq!(inbox.len(), 1);
        assert!(inbox.peek(480, 500));
        assert!(!inbox.peek(490, 500));
    }

    /// The mask of a pair is the one of that pair, whatever arrived after it, and a gap clears what may be wrong.
    #[test]
    fn the_interface_mask_follows_the_pairs() {
        let inbox = MotionInbox::new();
        let mut s = motion::ui::UiSender::new(64, 64, 5);
        let mask = |k: u32| vec![k; 2 * 64];
        let send = |s: &mut motion::ui::UiSender, pts: u64, k: u32, lost: bool| {
            let mut f = motion::Field::zeroed(64, 64);
            f.prev_delta_us = 10;
            f.ui = s.update(&mask(k));
            if !lost {
                inbox.push(pts, &motion::encode(&f));
            }
        };
        (1..=30).for_each(|i| send(&mut s, i * 10, 0b1100, false));
        send(&mut s, 310, 0b0100, false); // a pixel goes
        send(&mut s, 320, 0b0100, false);
        assert_eq!(*inbox.lookup(290, 300).unwrap().1.unwrap(), mask(0b1100));
        assert_eq!(*inbox.lookup(300, 310).unwrap().1.unwrap(), mask(0b0100));
        assert!(inbox.lookup(290, 300).unwrap().1.is_none(), "an older pair again: its mask is gone, its motion is not");
        send(&mut s, 330, 0, true);
        send(&mut s, 340, 0, false);
        assert_eq!(*inbox.lookup(330, 340).unwrap().1.unwrap(), mask(0));
        inbox.clear();
        inbox.push(10, &packet(64, 64, 10));
        assert!(inbox.lookup(0, 10).unwrap().1.is_none(), "a streamer without a mask");
    }

    #[test]
    fn clear_forgets() {
        let inbox = MotionInbox::new();
        inbox.push(500, &packet(32, 32, 10));
        inbox.clear();
        assert!(inbox.lookup(490, 500).is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn library_field_maps_vectors_second_vectors_and_camera() {
        let mut f = motion::Field::zeroed(64, 64);
        f.v1[0][0] = [3, -4];
        f.v1[1][1] = [-3, 4];
        f.v0[0] = vec![[0; 2]; f.v1[0].len()];
        f.v0[1] = vec![[0; 2]; f.v1[1].len()];
        f.v0[0][0] = [9, 9];
        f.v0[0][1] = [0, 0]; // equal to v1 (zero): no second vector
        f.camera = Some([1.0, 0.0, 0.0, 2.0, 0.0, 0.0]);
        let g = library_field(&f);
        assert_eq!((g.gw, g.gh), (f.gw, f.gh));
        assert_eq!(g.dirs[0][0].v1, [3, -4]);
        assert_eq!(g.dirs[0][0].v0, Some([9, 9]));
        assert_eq!(g.dirs[0][1].v0, None);
        assert_eq!(g.dirs[1][1].v1, [-3, 4]);
        assert!(g.dirs[0].iter().chain(g.dirs[1].iter()).all(|b| b.hud));
        assert!(g.camera.valid);
        assert!(g.is_consistent());
    }
}
