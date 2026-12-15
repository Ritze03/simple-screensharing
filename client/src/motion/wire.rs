//! The per-connection state of motion data that `net.rs` shares between its tasks and the rest of the client: the relay's answer to our
//! hello, the Motion streams of other people (kept OUT of the stream lists), the receivers of subscribed Motion streams, and the
//! Motion streams we announce ourselves (their subscriber counts).
//!
//! `Why a separate directory:` once a client sets `CAP_MOTION`, the relay lists Motion streams in snapshots and announces them like any
//! stream. The roster, the tiles and the watch logic treat every non-audio stream as video, so a Motion stream must never get that far:
//! `net.rs` removes it from the snapshot and from `StreamStarted`/`StreamStopped` and records it here, as "video stream -> its motion
//! stream", for the code that wants frame generation.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, RwLock};

use super::state::MotionSupport;
use crate::protocol::{ConnId, StreamId, StreamInfo, StreamKind};

/// Motion stream ids come from this range, apart from the ids rooms hand out (a counter from 0): the two can only meet after 200 streams
/// in one room session.
pub const MOTION_ID_FIRST: u8 = 200;

/// One Motion stream somebody announced: the companion of one of their video streams.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MotionStreamInfo {
    pub owner: ConnId,
    /// The Motion stream's own id (what to subscribe to).
    pub stream_id: StreamId,
    /// The id of the video stream it belongs to (the announce's `width`).
    pub video_stream_id: StreamId,
    pub label: String,
}

/// One received motion packet, decrypted: the sender's wire PTS of `curr` (the PTS of the video frame the packet is about) and the packet
/// for `protocol::motion::decode`.
#[derive(Debug, Clone)]
pub struct MotionFrame {
    pub owner: ConnId,
    pub stream_id: StreamId,
    pub pts_us: u64,
    pub payload: Vec<u8>,
}

/// Frames a motion receiver may hold before the newest are dropped (about a second at 60 fps).
pub const RX_CAPACITY: usize = 64;

#[derive(Default)]
pub struct MotionNet {
    support: AtomicU8,
    next_id: AtomicU8,
    /// Motion streams we announced: stream id -> subscriber-count callback.
    own: Mutex<HashMap<StreamId, Arc<dyn Fn(u32) + Send + Sync>>>,
    /// Others' Motion streams, by (owner, motion stream id).
    dir: Mutex<HashMap<(ConnId, StreamId), MotionStreamInfo>>,
    rx: RwLock<HashMap<(ConnId, StreamId), SyncSender<MotionFrame>>>,
    rx_count: AtomicUsize,
    rx_dropped: AtomicUsize,
}

impl MotionNet {
    pub fn support(&self) -> MotionSupport {
        match self.support.load(Ordering::Relaxed) {
            1 => MotionSupport::Yes,
            2 => MotionSupport::No,
            _ => MotionSupport::Unknown,
        }
    }

    /// `Yes` is final; `No` (ten hellos unanswered) can still turn into `Yes` if the ack arrives late.
    pub fn set_support(&self, s: MotionSupport) {
        let v = match s {
            MotionSupport::Unknown => 0,
            MotionSupport::Yes => 1,
            MotionSupport::No => 2,
        };
        if v == 2 && self.support.load(Ordering::Relaxed) == 1 {
            return;
        }
        self.support.store(v, Ordering::Relaxed);
    }

    // ------------------------------------------------------------------ our own Motion streams

    /// A fresh Motion stream id (from [`MOTION_ID_FIRST`] up, wrapping; never one of ours still in use).
    pub fn alloc_stream_id(&self) -> StreamId {
        let own = self.own.lock().unwrap();
        loop {
            let n = self.next_id.fetch_add(1, Ordering::Relaxed);
            let id = MOTION_ID_FIRST + (n % (255 - MOTION_ID_FIRST + 1));
            if !own.contains_key(&id) {
                return id;
            }
        }
    }

    /// Route the relay's `SubscriberCount` of Motion stream `id` to `on_count` (instead of the ordinary event stream).
    pub fn register_own(&self, id: StreamId, on_count: Arc<dyn Fn(u32) + Send + Sync>) {
        self.own.lock().unwrap().insert(id, on_count);
    }

    pub fn unregister_own(&self, id: StreamId) {
        self.own.lock().unwrap().remove(&id);
    }

    /// A `SubscriberCount` arrived: true when `id` is one of our Motion streams (the event is then consumed here).
    pub fn own_subscriber_count(&self, id: StreamId, count: u32) -> bool {
        let cb = self.own.lock().unwrap().get(&id).cloned();
        match cb {
            Some(cb) => {
                cb(count);
                true
            }
            None => false,
        }
    }

    // ------------------------------------------------------------------ others' Motion streams

    /// A stream was announced (or listed in a snapshot): when it is a Motion stream it is recorded and `true` comes back, meaning
    /// "leave it out of every list".
    pub fn observe_started(&self, info: &StreamInfo) -> bool {
        if info.kind != StreamKind::Motion {
            return false;
        }
        if let Ok(video_stream_id) = StreamId::try_from(info.width) {
            self.dir.lock().unwrap().insert(
                (info.owner, info.stream_id),
                MotionStreamInfo { owner: info.owner, stream_id: info.stream_id, video_stream_id, label: info.label.clone() },
            );
        }
        true
    }

    /// A stream stopped: true when it was a Motion stream (swallow the event).
    pub fn observe_stopped(&self, owner: ConnId, stream_id: StreamId) -> bool {
        let was = self.dir.lock().unwrap().remove(&(owner, stream_id)).is_some();
        if was {
            self.rx.write().unwrap().remove(&(owner, stream_id));
            self.rx_count.store(self.rx.read().unwrap().len(), Ordering::Relaxed);
        }
        was
    }

    /// A member left: everything of theirs goes.
    pub fn observe_member_left(&self, owner: ConnId) {
        self.dir.lock().unwrap().retain(|k, _| k.0 != owner);
        let mut rx = self.rx.write().unwrap();
        rx.retain(|k, _| k.0 != owner);
        self.rx_count.store(rx.len(), Ordering::Relaxed);
    }

    /// The Motion stream that belongs to `owner`'s video stream `video_stream_id`, if they offer one.
    pub fn stream_for(&self, owner: ConnId, video_stream_id: StreamId) -> Option<MotionStreamInfo> {
        self.dir.lock().unwrap().values().find(|m| m.owner == owner && m.video_stream_id == video_stream_id).cloned()
    }

    /// Every Motion stream known in this room.
    pub fn streams(&self) -> Vec<MotionStreamInfo> {
        let mut v: Vec<_> = self.dir.lock().unwrap().values().cloned().collect();
        v.sort_by_key(|m| (m.owner, m.stream_id));
        v
    }

    // ------------------------------------------------------------------ receiving

    /// Starts delivering the decrypted frames of Motion stream (`owner`, `stream_id`) into the returned bounded channel (replacing an earlier
    /// receiver of the same stream). Dropping the receiver ends the delivery. Subscribing at the relay is the caller's job
    /// (`ScreenshareClient::subscribe_motion` does both).
    pub fn register_rx(&self, owner: ConnId, stream_id: StreamId, capacity: usize) -> Receiver<MotionFrame> {
        let (tx, rx) = std::sync::mpsc::sync_channel(capacity.max(1));
        let mut map = self.rx.write().unwrap();
        map.insert((owner, stream_id), tx);
        self.rx_count.store(map.len(), Ordering::Relaxed);
        rx
    }

    pub fn unregister_rx(&self, owner: ConnId, stream_id: StreamId) {
        let mut map = self.rx.write().unwrap();
        map.remove(&(owner, stream_id));
        self.rx_count.store(map.len(), Ordering::Relaxed);
    }

    /// Whether datagrams of this stream go to the motion path (one atomic load when nothing is registered, which is almost always).
    pub fn is_rx(&self, owner: ConnId, stream_id: StreamId) -> bool {
        self.rx_count.load(Ordering::Relaxed) > 0 && self.rx.read().unwrap().contains_key(&(owner, stream_id))
    }

    /// Hands a frame to its receiver; a full channel drops the NEWEST frame (counted), a closed one unregisters the stream.
    pub fn deliver(&self, frame: MotionFrame) {
        let key = (frame.owner, frame.stream_id);
        let outcome = match self.rx.read().unwrap().get(&key) {
            Some(tx) => tx.try_send(frame),
            None => return,
        };
        match outcome {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.rx_dropped.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Disconnected(_)) => self.unregister_rx(key.0, key.1),
        }
    }

    /// Frames dropped because a receiver was full.
    pub fn rx_dropped(&self) -> usize {
        self.rx_dropped.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(kind: StreamKind, owner: u64, id: u8, width: u16) -> StreamInfo {
        StreamInfo { owner, stream_id: id, kind, label: "Screen".into(), width, height: 0 }
    }

    #[test]
    fn motion_streams_are_recorded_and_hidden_others_pass() {
        let n = MotionNet::default();
        assert!(!n.observe_started(&info(StreamKind::Video, 7, 3, 1920)));
        assert!(!n.observe_started(&info(StreamKind::Audio, 7, 4, 0)));
        assert!(n.observe_started(&info(StreamKind::Motion, 7, 200, 3)));
        assert_eq!(n.stream_for(7, 3).unwrap().stream_id, 200);
        assert!(n.stream_for(7, 4).is_none() && n.stream_for(8, 3).is_none());
        assert_eq!(n.streams().len(), 1);
        // an event for a plain video stream is not swallowed, the motion one is
        assert!(!n.observe_stopped(7, 3));
        assert!(n.observe_stopped(7, 200));
        assert!(n.stream_for(7, 3).is_none());
    }

    #[test]
    fn a_member_leaving_takes_their_motion_streams_and_receivers() {
        let n = MotionNet::default();
        n.observe_started(&info(StreamKind::Motion, 7, 200, 3));
        n.observe_started(&info(StreamKind::Motion, 8, 201, 3));
        let _rx = n.register_rx(7, 200, 4);
        assert!(n.is_rx(7, 200));
        n.observe_member_left(7);
        assert!(!n.is_rx(7, 200));
        assert_eq!(n.streams().len(), 1);
    }

    #[test]
    fn a_motion_stream_with_an_impossible_video_id_is_hidden_but_not_listed() {
        let n = MotionNet::default();
        assert!(n.observe_started(&info(StreamKind::Motion, 7, 200, 999)));
        assert!(n.streams().is_empty());
    }

    #[test]
    fn delivery_is_bounded_and_ends_with_the_receiver() {
        let n = MotionNet::default();
        let rx = n.register_rx(7, 200, 2);
        let f = |pts| MotionFrame { owner: 7, stream_id: 200, pts_us: pts, payload: vec![1, 2, 3] };
        for p in 0..5 {
            n.deliver(f(p));
        }
        assert_eq!(n.rx_dropped(), 3, "the newest are dropped when the receiver is full");
        assert_eq!(rx.try_recv().unwrap().pts_us, 0);
        assert_eq!(rx.try_recv().unwrap().pts_us, 1);
        assert!(rx.try_recv().is_err());
        drop(rx);
        n.deliver(f(9));
        assert!(!n.is_rx(7, 200), "a closed receiver unregisters itself");
        n.deliver(f(10)); // nothing registered: nothing happens
    }

    #[test]
    fn own_streams_get_their_subscriber_counts_and_ids_do_not_clash() {
        let n = MotionNet::default();
        let seen = Arc::new(AtomicUsize::new(0));
        let id = n.alloc_stream_id();
        assert!(id >= MOTION_ID_FIRST);
        let s = seen.clone();
        n.register_own(id, Arc::new(move |c| s.store(c as usize, Ordering::Relaxed)));
        assert!(n.own_subscriber_count(id, 3));
        assert_eq!(seen.load(Ordering::Relaxed), 3);
        assert!(!n.own_subscriber_count(id.wrapping_add(1), 1), "other streams' counts are not consumed");
        let mut ids = std::collections::HashSet::new();
        for _ in 0..200 {
            let next = n.alloc_stream_id();
            assert_ne!(next, id, "an id in use is never handed out again");
            ids.insert(next);
        }
        assert!(ids.iter().all(|i| *i >= MOTION_ID_FIRST));
    }

    #[test]
    fn support_yes_is_not_overwritten_by_a_late_no() {
        let n = MotionNet::default();
        assert_eq!(n.support(), MotionSupport::Unknown);
        n.set_support(MotionSupport::No);
        assert_eq!(n.support(), MotionSupport::No);
        n.set_support(MotionSupport::Yes);
        n.set_support(MotionSupport::No);
        assert_eq!(n.support(), MotionSupport::Yes);
    }
}
