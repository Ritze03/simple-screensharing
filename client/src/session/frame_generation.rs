//! Frame generation, the session side (row 242): the streamer's "Offer motion data" switch per share and the viewer's
//! "Frame generation" switch per watched stream, and the wiring between the network (`net.rs`, `motion/`) and the viewer
//! pipeline (`decode/fg`).
//!
//! # Streamer
//! The switch is `AppState::offer_motion_of(capture)`; the live `MotionDest` of every destination of the share is brought
//! in line with it by [`AppState::apply_motion_offers`] on every frame (a few atomic loads). Doing it as a level-triggered
//! reconcile instead of at each event is what makes it hold after a capture restart, a branch swap, a fan-out, a
//! transfer, a reconnect (a fresh destination handle) without a hook at any of those.
//!
//! # Viewer
//! The switch is a *wish* per watched stream ([`FgWatch::wish`]). [`RoomSession::sync_frame_generation`] (every frame, only
//! for streams that have a wish or a leftover state) compares the wish with what is possible right now and with what is
//! applied, and makes them agree: the pure part is [`fg_target`]. Turning on = `FrameSource::set_frame_generation(true)` plus
//! a [`MotionLink`] (a task that subscribes to the stream's Motion stream, a thread that pushes each frame into the
//! stream's `MotionInbox` off the UI thread); off, unwatch, stream end, motion stream gone = both undone, inbox cleared.
//! The Motion stream of a share appears and disappears when the streamer flips the switch: the next frame follows.
//! The wish rides in [`super::WantedStream`] so a reconnect or a restarted share switches it on again by itself.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::oneshot;

use super::{AppState, CaptureSourceId, DestinationId, RoomHandle, RoomSession, ShareHandle, ShareStatus};
use crate::capture::DestKey;
use crate::decode::{FgReason, FgStats, FgStatus, MotionInbox};
use crate::motion::{Blocker, OfferState};
use crate::net::ScreenshareClient;
use crate::protocol::{ConnId, StreamId};

use std::sync::Arc;

/// A subscription that failed is tried again after this long.
const LINK_RETRY: Duration = Duration::from_secs(3);
/// A link that gets no packet for this long while the video runs subscribes again.
const SILENT_RESUBSCRIBE: Duration = Duration::from_secs(3);

// ---------------------------------------------------------------------------------------------------------------- pure rules

/// What the viewer's wish asks for, given what exists right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FgTarget {
    /// `FrameSource::set_frame_generation` should be on.
    pub fg_on: bool,
    /// The Motion stream to be subscribed to (`None`: none, also with `SSS_FG_SOURCE=local`, which needs no motion data).
    pub link_to: Option<StreamId>,
}

/// The state frame generation should be in: on only when wished and possible (a Motion stream exists, or the local source
/// is selected), subscribed exactly then. A wish without motion data waits (off), it is not forgotten.
pub fn fg_target(wish: bool, local_source: bool, motion_stream: Option<StreamId>) -> FgTarget {
    if !wish {
        return FgTarget { fg_on: false, link_to: None };
    }
    if local_source {
        return FgTarget { fg_on: true, link_to: None };
    }
    match motion_stream {
        Some(id) => FgTarget { fg_on: true, link_to: Some(id) },
        None => FgTarget { fg_on: false, link_to: None },
    }
}

/// Why the switch of a stream cannot be turned on (shown next to it; the switch can still be turned off when it is on).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FgBlock {
    /// The sharer does not offer motion data for this stream.
    NoMotionData,
    /// The presentation mode of this run is not Vsync (changed in Settings, effective after a restart).
    NeedsVsync,
    /// Another watched stream already has it (one at a time).
    InUse,
    /// The last try failed for this reason (graphics driver, picture size, GPU errors).
    Failed(FgReason),
}

/// The first reason that applies, in the order the user can act on them: the sharer first, then this app's setting, then the
/// other stream, then what the last try found out.
pub fn fg_block(local_source: bool, has_motion: bool, vsync: bool, other_in_use: bool, failure: Option<FgReason>) -> Option<FgBlock> {
    if !local_source && !has_motion {
        return Some(FgBlock::NoMotionData);
    }
    if !vsync {
        return Some(FgBlock::NeedsVsync);
    }
    if other_in_use {
        return Some(FgBlock::InUse);
    }
    failure.map(FgBlock::Failed)
}

// ---------------------------------------------------------------------------------------------------------------- viewer state

/// The subscription to one stream's Motion stream while frame generation is on.
pub struct MotionLink {
    motion_id: StreamId,
    started: Instant,
    /// The subscribe failed (the relay or the stream went away in between): retried after [`LINK_RETRY`].
    dead: Arc<AtomicBool>,
    /// Dropping it (or sending) ends the link: the task unsubscribes and clears the inbox.
    _stop: oneshot::Sender<()>,
    /// Milliseconds since `started` (+1) of the last packet; 0 = none yet.
    last_rx_ms: Arc<AtomicU64>,
    /// The task, so the next link of the same watch can wait for this one's teardown.
    task: tokio::task::JoinHandle<()>,
}

impl MotionLink {
    /// Subscribed but silent for [`SILENT_RESUBSCRIBE`] while the video runs: the subscription is presumed lost.
    fn silent(&self) -> bool {
        let since = self.started.elapsed();
        let last = self.last_rx_ms.load(Ordering::Relaxed);
        let quiet = if last == 0 { since } else { since.saturating_sub(Duration::from_millis(last - 1)) };
        quiet > SILENT_RESUBSCRIBE && !self.dead.load(Ordering::Relaxed)
    }
}

/// Everything about frame generation of one watched stream that is not in the decoder.
#[derive(Default)]
pub struct FgWatch {
    /// The viewer's switch.
    pub wish: bool,
    /// `set_frame_generation(true)` has been called and not undone.
    applied: bool,
    /// Why the last try was withdrawn, until the viewer tries again.
    failure: Option<FgReason>,
    link: Option<MotionLink>,
    /// The teardown of the link that ended last: the next link starts after it.
    teardown: Option<tokio::task::JoinHandle<()>>,
}

impl FgWatch {
    /// Ends the current link (its task unsubscribes and clears the inbox) and remembers its task for the next one.
    fn end_link(&mut self) {
        if let Some(l) = self.link.take() {
            self.teardown = Some(l.task);
        }
    }
}

/// What the UI shows for one watched stream.
#[derive(Clone, Debug)]
pub struct FgView {
    /// The viewer's switch is on.
    pub wish: bool,
    /// Why it cannot be turned on now (`None`: it can).
    pub block: Option<FgBlock>,
    pub status: FgStatus,
    /// On, but there is no motion data right now (the sharer turned it off): it starts again by itself.
    pub waiting_for_motion: bool,
    pub stats: FgStats,
}

impl FgView {
    /// The switch may be clicked: to turn on when nothing blocks, always to turn off.
    pub fn can_toggle(&self) -> bool {
        self.wish || self.block.is_none()
    }
}

/// What a motion link needs from the connection (the real one is a `ScreenshareClient`; tests use a fake).
pub(crate) trait MotionPort: Clone + Send + 'static {
    fn subscribe(&self, owner: ConnId, motion_id: StreamId) -> impl std::future::Future<Output = anyhow::Result<std::sync::mpsc::Receiver<crate::motion::MotionFrame>>> + Send;
    fn unsubscribe(&self, owner: ConnId, motion_id: StreamId) -> impl std::future::Future<Output = ()> + Send;
}

impl MotionPort for ScreenshareClient {
    async fn subscribe(&self, owner: ConnId, motion_id: StreamId) -> anyhow::Result<std::sync::mpsc::Receiver<crate::motion::MotionFrame>> {
        self.subscribe_motion_stream(owner, motion_id).await
    }
    async fn unsubscribe(&self, owner: ConnId, motion_id: StreamId) {
        if let Err(e) = self.unsubscribe_motion_stream(owner, motion_id).await {
            tracing::debug!("frame generation: unsubscribe of motion stream {motion_id} failed: {e:#}");
        }
    }
}

/// Starts a link to motion stream `motion_id`. The new task first waits for `prev` (the previous link of the same watch, already
/// told to end) to finish its teardown, so an old unsubscribe or inbox clear can never land after this subscribe. Both ends use the
/// link's own `motion_id`, never a lookup by video stream.
pub(crate) fn spawn_motion_link<P: MotionPort>(
    port: P,
    owner: ConnId,
    motion_id: StreamId,
    inbox: MotionInbox,
    prev: Option<tokio::task::JoinHandle<()>>,
) -> MotionLink {
    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    let dead = Arc::new(AtomicBool::new(false));
    let last_rx_ms = Arc::new(AtomicU64::new(0));
    let started = Instant::now();
    let (dead_task, last_task) = (dead.clone(), last_rx_ms.clone());
    let task = tokio::spawn(async move {
        if let Some(p) = prev {
            let _ = p.await;
        }
        let rx = match port.subscribe(owner, motion_id).await {
            Ok(rx) => rx,
            Err(e) => {
                tracing::warn!("frame generation: cannot subscribe to motion stream {motion_id} of {owner:016x}: {e:#}");
                dead_task.store(true, Ordering::Relaxed);
                return;
            }
        };
        // Off the UI thread and off the runtime: decoding a packet is a little work per frame, and the receiver blocks.
        // It ends when the sender side is dropped (unsubscribe unregisters it) or `stopped` is set.
        let stopped = Arc::new(AtomicBool::new(false));
        let stopped_rx = stopped.clone();
        let push_inbox = inbox.clone();
        let spawned = std::thread::Builder::new().name("fg-motion-rx".into()).spawn(move || {
            while let Ok(frame) = rx.recv() {
                if stopped_rx.load(Ordering::Acquire) {
                    break;
                }
                last_task.store(started.elapsed().as_millis() as u64 + 1, Ordering::Relaxed);
                push_inbox.push(frame.pts_us, &frame.payload);
            }
        });
        if let Err(e) = spawned {
            tracing::warn!("frame generation: cannot start the motion receiver thread: {e}");
            dead_task.store(true, Ordering::Relaxed);
        }
        let _ = stop_rx.await; // a send or the drop of the sender
        stopped.store(true, Ordering::Release);
        port.unsubscribe(owner, motion_id).await;
        inbox.clear();
    });
    MotionLink { motion_id, started, dead, last_rx_ms, _stop: stop_tx, task }
}

impl RoomSession {
    /// The viewer's switch for the watched video stream `(owner, stream_id)`. Turning it on forgets the last failure (a retry).
    pub fn set_frame_generation_wish(&mut self, owner: ConnId, stream_id: StreamId, on: bool) {
        if !self.watches.lock().unwrap().contains_key(&(owner, stream_id)) {
            return;
        }
        let fg = self.fg.entry((owner, stream_id)).or_default();
        if on {
            fg.failure = None;
        }
        fg.wish = on;
        self.sync_frame_generation();
    }

    /// Whether the viewer has frame generation switched on for this stream.
    pub fn frame_generation_wish(&self, owner: ConnId, stream_id: StreamId) -> bool {
        self.fg.get(&(owner, stream_id)).is_some_and(|f| f.wish)
    }

    /// Brings every watched stream's frame generation in line with its wish and with what exists (see the module docs). Cheap
    /// when nothing is wished (the normal case). Called by `drain_events` for every room, every pass.
    pub fn sync_frame_generation(&mut self) {
        if self.fg.is_empty() {
            return;
        }
        let local = crate::decode::fg::local_source();
        let keys: Vec<(ConnId, StreamId)> = self.fg.keys().copied().collect();
        for key in keys {
            let (owner, stream_id) = key;
            let source = self.watches.lock().unwrap().get(&key).map(|w| w.decoder.lock().unwrap().frames());
            let Some(source) = source else {
                // The watch ended (unwatched, the stream stopped, hang up): dropping the entry drops the link.
                self.fg.remove(&key);
                continue;
            };
            let motion = if local { None } else { self.client.motion_stream_of(owner, stream_id).map(|m| m.stream_id) };
            let client = self.client.clone();
            let Some(fg) = self.fg.get_mut(&key) else { continue };

            let withdrawn = |fg: &mut FgWatch, source: &crate::decode::FrameSource| -> bool {
                if fg.applied
                    && let FgStatus::Unavailable(reason) = source.frame_generation_status()
                {
                    fg.applied = false;
                    if reason == FgReason::InUse {
                        // Keep the wish and ask again at the next pass. `Why:` when the streamer's share restarts, the new stream is here
                        // a moment before the old one has let go; the switch went off for good then.
                        return true;
                    }
                    // The pipeline refused or gave up (the request is withdrawn there): the switch goes back off, with the reason.
                    tracing::info!("frame generation off for ({owner:016x}, {stream_id}): {}", reason.text());
                    fg.wish = false;
                    fg.failure = Some(reason);
                    return true;
                }
                false
            };
            if withdrawn(fg, &source) {
                fg.end_link();
                continue;
            }
            let target = fg_target(fg.wish, local, motion);
            if target.fg_on != fg.applied {
                source.set_frame_generation(target.fg_on);
                fg.applied = target.fg_on;
                if withdrawn(fg, &source) {
                    fg.end_link();
                    continue;
                }
            }
            let video_runs = source.stats().decoded_fps > 1.0;
            if fg.link.as_ref().is_some_and(|l| (l.dead.load(Ordering::Relaxed) && l.started.elapsed() > LINK_RETRY) || (video_runs && l.silent())) {
                fg.end_link();
            }
            if fg.link.as_ref().map(|l| l.motion_id) != target.link_to {
                fg.end_link(); // ends the old subscription; the new one starts after its teardown
                if let Some(motion_id) = target.link_to {
                    tracing::info!("frame generation: using the motion data of ({owner:016x}, {stream_id}) (motion stream {motion_id})");
                    fg.link = Some(spawn_motion_link(client, owner, motion_id, source.motion_inbox(), fg.teardown.take()));
                }
            }
            // A finished, switched-off stream leaves nothing behind.
            if !fg.wish && !fg.applied && fg.failure.is_none() && fg.link.is_none() {
                self.fg.remove(&key);
            }
        }
    }

    /// Whether the viewer has it on for another watched stream of this room than `except`.
    fn fg_in_use_besides(&self, except: (ConnId, StreamId)) -> bool {
        self.fg.iter().any(|(k, f)| *k != except && (f.wish || f.applied))
    }
}

impl AppState {
    fn frame_generation_elsewhere(&self, room: RoomHandle, key: (ConnId, StreamId)) -> bool {
        self.rooms.iter().any(|(h, r)| if *h == room { r.fg_in_use_besides(key) } else { r.fg.values().any(|f| f.wish || f.applied) })
    }

    /// The viewer's switch for a watched stream (UI action).
    pub fn set_frame_generation(&mut self, room: RoomHandle, owner: ConnId, stream_id: StreamId, on: bool) {
        if on && self.frame_generation_elsewhere(room, (owner, stream_id)) {
            return; // one stream at a time (the UI shows the reason and does not offer it)
        }
        if let Some(r) = self.rooms.get_mut(&room) {
            r.set_frame_generation_wish(owner, stream_id, on);
        }
    }

    /// What the UI shows for the watched video stream `(owner, stream_id)` of `room`; `None` when it is not watched.
    pub fn frame_generation_view(&self, room: RoomHandle, owner: ConnId, stream_id: StreamId) -> Option<FgView> {
        let r = self.rooms.get(&room)?;
        let source = r.watches.lock().unwrap().get(&(owner, stream_id)).map(|w| w.decoder.lock().unwrap().frames())?;
        let fg = r.fg.get(&(owner, stream_id));
        let local = crate::decode::fg::local_source();
        let has_motion = r.client.motion_stream_of(owner, stream_id).is_some();
        let wish = fg.is_some_and(|f| f.wish);
        let block = fg_block(
            local,
            has_motion,
            crate::decode::fg::vsync_presentation(),
            self.frame_generation_elsewhere(room, (owner, stream_id)),
            fg.and_then(|f| f.failure),
        );
        Some(FgView {
            wish,
            block,
            status: source.frame_generation_status(),
            waiting_for_motion: wish && !local && !has_motion,
            stats: source.frame_generation_stats(),
        })
    }

    // ------------------------------------------------------------------------------------------------ streamer

    /// The "Offer motion data" switch of a share: its own setting if it has been changed, else the one the next share starts with.
    pub fn offer_motion_of(&self, capture: CaptureSourceId) -> bool {
        self.capture_offers.get(&capture).copied().unwrap_or(self.offer_motion)
    }

    /// Turns the switch of `capture` on or off (live: [`Self::apply_motion_offers`] carries it into the running share). The
    /// choice is also the one the next share starts with, remembered like the other stream settings.
    pub fn set_offer_motion(&mut self, capture: CaptureSourceId, on: bool) {
        self.capture_offers.insert(capture, on);
        self.offer_motion = on;
        self.save_current_start_stream_defaults();
        self.apply_motion_offers();
    }

    /// Puts every running share's `MotionDest` switch in line with [`Self::offer_motion_of`]. Idempotent and cheap: called every
    /// frame, so a destination that came into being later (capture restart, fan-out, transfer, reconnect) is covered too.
    /// A webcam never offers motion data.
    pub fn apply_motion_offers(&mut self) {
        self.capture_offers.retain(|id, _| self.captures.contains_key(id));
        for (id, capture) in &self.captures {
            let ShareStatus::Active(ShareHandle::Video(handle)) = &capture.status else { continue };
            let want = !capture.is_webcam() && self.capture_offers.get(id).copied().unwrap_or(self.offer_motion);
            for dest_id in capture.destinations.keys() {
                if let Some(motion) = handle.destination_motion(DestKey(dest_id.0))
                    && motion.offer() != want
                {
                    motion.set_offer(want);
                }
            }
        }
    }

    /// The state of the offer switch for the destination `destination`, `None` while it has no running branch yet.
    pub fn motion_offer_state(&self, destination: DestinationId) -> Option<OfferState> {
        let (_, capture, _) = super::find_destination(&self.captures, destination)?;
        let ShareStatus::Active(ShareHandle::Video(handle)) = &capture.status else { return None };
        Some(handle.destination_motion(DestKey(destination.0))?.state())
    }

    /// What stops the destination from offering motion data, even with the switch off.
    pub fn motion_offer_blocker(&self, destination: DestinationId) -> Option<Blocker> {
        let (_, capture, _) = super::find_destination(&self.captures, destination)?;
        let ShareStatus::Active(ShareHandle::Video(handle)) = &capture.status else { return None };
        handle.destination_motion(DestKey(destination.0))?.blocker()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A connection that records what it is asked, with a slow unsubscribe so a race would show.
    #[derive(Clone, Default)]
    struct Fake {
        log: Arc<Mutex<Vec<String>>>,
    }
    impl MotionPort for Fake {
        async fn subscribe(&self, _o: ConnId, id: StreamId) -> anyhow::Result<std::sync::mpsc::Receiver<crate::motion::MotionFrame>> {
            self.log.lock().unwrap().push(format!("sub {id}"));
            Ok(std::sync::mpsc::channel().1)
        }
        async fn unsubscribe(&self, _o: ConnId, id: StreamId) {
            tokio::time::sleep(Duration::from_millis(80)).await;
            self.log.lock().unwrap().push(format!("unsub {id}"));
        }
    }

    async fn settle() {
        tokio::time::sleep(Duration::from_millis(400)).await;
    }

    /// Viewer off and on quickly (same motion id): the old unsubscribe must finish before the new subscribe starts.
    #[tokio::test]
    async fn a_new_link_subscribes_only_after_the_old_one_has_unsubscribed() {
        let fake = Fake::default();
        let mut w = FgWatch::default();
        w.link = Some(spawn_motion_link(fake.clone(), 1, 7, MotionInbox::new(), w.teardown.take()));
        tokio::time::sleep(Duration::from_millis(20)).await;
        w.end_link();
        w.link = Some(spawn_motion_link(fake.clone(), 1, 7, MotionInbox::new(), w.teardown.take()));
        settle().await;
        assert_eq!(*fake.log.lock().unwrap(), ["sub 7", "unsub 7", "sub 7"]);
    }

    /// The motion stream changed with no gap: the old link ends its own id, the new one subscribes its own.
    #[tokio::test]
    async fn an_id_change_without_a_gap_ends_the_old_id_and_keeps_the_new_one() {
        let fake = Fake::default();
        let mut w = FgWatch::default();
        w.link = Some(spawn_motion_link(fake.clone(), 1, 7, MotionInbox::new(), w.teardown.take()));
        tokio::time::sleep(Duration::from_millis(20)).await;
        w.end_link();
        w.link = Some(spawn_motion_link(fake.clone(), 1, 8, MotionInbox::new(), w.teardown.take()));
        settle().await;
        assert_eq!(*fake.log.lock().unwrap(), ["sub 7", "unsub 7", "sub 8"]);
    }

    /// Many quick off/on: always strictly alternating, ending subscribed.
    #[tokio::test]
    async fn twenty_quick_toggles_end_subscribed_and_alternate() {
        let fake = Fake::default();
        let mut w = FgWatch::default();
        for _ in 0..20 {
            w.link = Some(spawn_motion_link(fake.clone(), 1, 7, MotionInbox::new(), w.teardown.take()));
            tokio::time::sleep(Duration::from_millis(3)).await;
            w.end_link();
        }
        w.link = Some(spawn_motion_link(fake.clone(), 1, 7, MotionInbox::new(), w.teardown.take()));
        tokio::time::sleep(Duration::from_millis(2500)).await;
        let log = fake.log.lock().unwrap().clone();
        for (i, e) in log.iter().enumerate() {
            assert_eq!(e, if i % 2 == 0 { "sub 7" } else { "unsub 7" }, "{log:?}");
        }
        assert_eq!(log.last().unwrap(), "sub 7");
    }

    #[test]
    fn a_wish_without_motion_data_waits_and_a_wish_with_it_subscribes() {
        assert_eq!(fg_target(false, false, Some(7)), FgTarget { fg_on: false, link_to: None });
        assert_eq!(fg_target(true, false, None), FgTarget { fg_on: false, link_to: None }, "waits for the sharer");
        assert_eq!(fg_target(true, false, Some(7)), FgTarget { fg_on: true, link_to: Some(7) });
    }

    #[test]
    fn the_local_source_needs_no_motion_stream_and_never_subscribes() {
        assert_eq!(fg_target(true, true, None), FgTarget { fg_on: true, link_to: None });
        assert_eq!(fg_target(true, true, Some(7)), FgTarget { fg_on: true, link_to: None });
        assert_eq!(fg_target(false, true, None), FgTarget { fg_on: false, link_to: None });
    }

    #[test]
    fn a_new_motion_stream_id_moves_the_subscription() {
        // The caller compares `link_to` with the running link's id: a restarted offer has a new id.
        assert_ne!(fg_target(true, false, Some(7)).link_to, fg_target(true, false, Some(8)).link_to);
    }

    #[test]
    fn the_first_reason_wins_in_the_order_a_person_can_act_on_it() {
        assert_eq!(fg_block(false, false, false, true, Some(FgReason::NotVulkan)), Some(FgBlock::NoMotionData));
        assert_eq!(fg_block(false, true, false, true, Some(FgReason::NotVulkan)), Some(FgBlock::NeedsVsync));
        assert_eq!(fg_block(false, true, true, true, Some(FgReason::NotVulkan)), Some(FgBlock::InUse));
        assert_eq!(fg_block(false, true, true, false, Some(FgReason::NotVulkan)), Some(FgBlock::Failed(FgReason::NotVulkan)));
        assert_eq!(fg_block(false, true, true, false, None), None);
        assert_eq!(fg_block(true, false, true, false, None), None, "the local source needs no motion data");
    }

    #[test]
    fn the_switch_can_always_be_turned_off() {
        let v = |wish, block| FgView { wish, block, status: FgStatus::Off, waiting_for_motion: false, stats: FgStats::default() };
        assert!(!v(false, Some(FgBlock::NoMotionData)).can_toggle());
        assert!(v(true, Some(FgBlock::NoMotionData)).can_toggle());
        assert!(v(false, None).can_toggle());
    }
}
