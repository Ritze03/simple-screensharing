//! One destination's motion data: the switch, the hand-over from the encoder tap, the estimator worker and the packet sender.
//!
//! Everything GPU- or network-specific sits behind two small traits ([`Engine`], [`PacketSink`]) so the pair logic, the state changes and
//! the failure handling run in unit tests with fakes.
//!
//! # Threads
//! * The encoder's streaming thread calls [`MotionDest::tap`] for every frame it hands the encoder: one atomic load when nothing is wanted;
//!   when wanted, it builds a [`TapFrame`] (a buffer reference and plane numbers, microseconds) and tries to hand it over; a full hand-over
//!   slot means this frame is skipped and the next frame is marked as "after a gap". It never waits.
//! * The destination pump calls [`MotionDest::note_stamped`] where it takes the wire PTS of an access unit (one atomic load when nothing is
//!   wanted).
//! * The worker thread owns the [`Engine`] and the pair [`Matcher`]; it is created on the first activation, so the Vulkan device and the
//!   pipelines never come into being on the streaming thread, and it lets the device go again after [`IDLE_DROP`] without frames.
//! * A tokio task (`ctl.rs`) announces and stops the Motion stream and feeds in fps, the relay's answer and the subscriber count.

use std::any::Any;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use protocol_motion::Field;
use protocol_motion::ui::UiSender;

use super::pairs::{MatchStats, Matcher, Ready};
use super::state::{self, Inputs, MotionSupport, OfferState};
use crate::protocol::motion as protocol_motion;

/// The estimator lets its GPU device go after this long without a frame (a subscriber that went away); it comes back with the next one.
pub const IDLE_DROP: Duration = Duration::from_secs(20);
/// How often an active destination logs its evidence line.
pub const STATS_EVERY: Duration = Duration::from_secs(5);
/// Frames waiting for the estimator beside the one being estimated, each holding one of the encoder's buffers: the frames of about 17 ms, so one slow pair
/// costs none at any rate. (The encoder's pool has no upper limit, so a held buffer never stops the video.)
fn frame_slots(fps: u32) -> usize {
    if fps > 75 { 2 } else { 1 }
}
/// Stamps waiting for the worker (they are 16 bytes each; a stalled worker loses the oldest).
const STAMP_CAP: usize = 256;

/// One frame the encoder was given, as the estimator needs it. Platform independent; the buffer itself rides in `keep`.
pub struct TapFrame {
    /// The encoder buffer's PTS in microseconds: the key the pump's stamps use.
    pub pts_us: u64,
    /// The encode branch this frame went through (a branch swap starts a new frame sequence).
    pub generation: u64,
    /// At least one frame between the previous tapped frame and this one was not tapped (skipped, or the tap was off).
    pub after_gap: bool,
    pub width: u32,
    pub height: u32,
    /// DRM format modifier of the NV12 frame.
    pub modifier: u64,
    /// Y and CbCr planes: (fd, byte offset, row pitch). The fds belong to `keep`'s buffer.
    pub planes: [(i32, u32, u32); 2],
    /// Keeps the encoder's buffer (and so its DMA-BUF memory) alive until the estimator is done with it, and no longer.
    pub keep: Box<dyn Any + Send>,
}

/// The motion of one pair of frames.
pub struct Estimated {
    pub field: Field,
    /// The interface mask for the pair (`framegen::Sender::ui_mask`), `None` when it is not searched for.
    pub ui: Option<Vec<u32>>,
}

/// What an [`Engine`] made of one frame.
pub enum EngineOut {
    /// First frame after a reset: nothing to compare with.
    NoPair,
    /// The motion between the previous frame and this one (`prev_delta_us` is filled in later, from the wire PTS values).
    Pair(Box<Estimated>),
    /// This frame could not be taken (for example the producer was not finished writing): not an error; the sequence restarts after it.
    Skipped(String),
}

/// The motion estimator behind the worker.
pub trait Engine: Send {
    fn estimate(&mut self, frame: &TapFrame) -> Result<EngineOut, String>;
    /// Forget the previous frame.
    fn reset(&mut self);
}

/// Builds the engine on the worker thread (slow: Vulkan device and pipelines).
pub type EngineFactory = Box<dyn Fn() -> Result<Box<dyn Engine>, String> + Send + Sync>;

#[derive(Debug, PartialEq, Eq)]
pub enum SendOutcome {
    Sent,
    /// The connection's datagram queue is too full to take motion data without risking the video: skipped on purpose.
    Busy,
    Failed,
}

/// Where finished packets go (production: the room's connection).
pub trait PacketSink: Send + Sync {
    fn send(&self, motion_stream_id: u8, curr_wire_pts_us: u64, packet: &[u8]) -> SendOutcome;
}

/// What the control task has to do next.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    None,
    /// Announce the Motion stream (the control task allocates the id).
    Announce,
    /// Stop the announced Motion stream `id`.
    Stop(u8),
}

enum Item {
    Stamp(u64, u64),
    Frame(TapFrame),
}

#[derive(Default)]
struct Queue {
    frames: VecDeque<TapFrame>,
    stamps: VecDeque<(u64, u64)>,
}

#[derive(Default)]
struct Stats {
    tapped: AtomicU64,
    skipped_busy: AtomicU64,
    stale: AtomicU64,
    estimated_pairs: AtomicU64,
    skipped_frames: AtomicU64,
    packets: AtomicU64,
    bytes: AtomicU64,
    send_busy: AtomicU64,
    send_failed: AtomicU64,
    est_us_total: AtomicU64,
    est_us_max: AtomicU64,
}

/// A point-in-time copy of the counters, for the UI and tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatsSnapshot {
    pub tapped: u64,
    pub skipped_busy: u64,
    pub estimated_pairs: u64,
    pub packets: u64,
    pub bytes: u64,
    pub send_busy: u64,
}

const NO_STREAM: u16 = 0x100;

struct Core {
    label: String,
    video_stream_id: u8,
    offer: AtomicBool,
    fps: AtomicU32,
    /// Encoder output PTS minus the PTS of the frame it was made from (the VA encoder shifts its output clock); see [`MotionDest::set_pts_shift_us`].
    pts_shift_us: AtomicI64,
    no_dmabuf: Mutex<Option<String>>,
    relay: Mutex<MotionSupport>,
    failed: Mutex<Option<String>>,
    announced: AtomicBool,
    /// The announced Motion stream's id, or `NO_STREAM`.
    motion_stream_id: std::sync::atomic::AtomicU16,
    subscribers: AtomicU32,
    /// `wants_frames`: the single flag the encoder's thread and the pump read.
    active: AtomicBool,
    /// SSS_MOTION_VERIFY: estimate without subscribers or announcement (the proof run of the DMA-BUF import).
    force: bool,
    generation: AtomicU64,
    /// The next tapped frame follows a frame that was not tapped.
    gap: AtomicBool,
    shutdown: AtomicBool,
    queue: Mutex<Queue>,
    wake: Condvar,
    /// Wakes the control task when the inputs changed.
    ctl_wake: tokio::sync::Notify,
    stats: Stats,
    matcher_stats: Mutex<MatchStats>,
    sink: Arc<dyn PacketSink>,
    factory: EngineFactory,
}

pub struct MotionDest {
    core: Arc<Core>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// The control task (`ctl.rs`), aborted with the destination.
    ctl: Mutex<Option<tokio::task::AbortHandle>>,
}

impl MotionDest {
    /// `label` and `video_stream_id`: the video stream this Motion stream will belong to. `offer`: the switch's initial position.
    pub fn new(label: &str, video_stream_id: u8, offer: bool, sink: Arc<dyn PacketSink>, factory: EngineFactory, force: bool) -> Arc<MotionDest> {
        Arc::new(MotionDest {
            core: Arc::new(Core {
                label: label.to_string(),
                video_stream_id,
                offer: AtomicBool::new(offer),
                fps: AtomicU32::new(0),
                pts_shift_us: AtomicI64::new(0),
                no_dmabuf: Mutex::new(Some("no encode branch yet".into())),
                relay: Mutex::new(MotionSupport::Unknown),
                failed: Mutex::new(None),
                announced: AtomicBool::new(false),
                motion_stream_id: std::sync::atomic::AtomicU16::new(NO_STREAM),
                subscribers: AtomicU32::new(0),
                active: AtomicBool::new(false),
                force,
                generation: AtomicU64::new(0),
                gap: AtomicBool::new(true),
                shutdown: AtomicBool::new(false),
                queue: Mutex::new(Queue::default()),
                wake: Condvar::new(),
                ctl_wake: tokio::sync::Notify::new(),
                stats: Stats::default(),
                matcher_stats: Mutex::new(MatchStats::default()),
                sink,
                factory,
            }),
            worker: Mutex::new(None),
            ctl: Mutex::new(None),
        })
    }

    // ------------------------------------------------------------------ the switch and its state

    /// Turns the offer on or off while live. Turning it on again clears an earlier estimator failure (a retry).
    pub fn set_offer(&self, on: bool) {
        let was = self.core.offer.swap(on, Ordering::Relaxed);
        if was != on {
            if on {
                *self.core.failed.lock().unwrap() = None;
            }
            self.changed();
        }
    }

    pub fn offer(&self) -> bool {
        self.core.offer.load(Ordering::Relaxed)
    }

    fn inputs(&self) -> Inputs {
        let c = &*self.core;
        Inputs {
            offer: c.offer.load(Ordering::Relaxed),
            fps: c.fps.load(Ordering::Relaxed),
            no_dmabuf: c.no_dmabuf.lock().unwrap().clone(),
            relay: *c.relay.lock().unwrap(),
            failed: c.failed.lock().unwrap().clone(),
            announced: c.announced.load(Ordering::Relaxed),
            subscribers: c.subscribers.load(Ordering::Relaxed),
        }
    }

    /// The state of the switch: off / not possible (the reason) / starting / offered / active with N viewers.
    pub fn state(&self) -> OfferState {
        state::offer_state(&self.inputs())
    }

    /// What stops this share from offering motion data, even with the switch off (so a UI can grey the switch and say why).
    pub fn blocker(&self) -> Option<state::Blocker> {
        state::blocker(&self.inputs())
    }

    pub fn stats(&self) -> StatsSnapshot {
        let s = &self.core.stats;
        StatsSnapshot {
            tapped: s.tapped.load(Ordering::Relaxed),
            skipped_busy: s.skipped_busy.load(Ordering::Relaxed),
            estimated_pairs: s.estimated_pairs.load(Ordering::Relaxed),
            packets: s.packets.load(Ordering::Relaxed),
            bytes: s.bytes.load(Ordering::Relaxed),
            send_busy: s.send_busy.load(Ordering::Relaxed),
        }
    }

    pub fn label(&self) -> &str {
        &self.core.label
    }
    pub fn video_stream_id(&self) -> u8 {
        self.core.video_stream_id
    }
    /// The announced Motion stream's id.
    pub fn motion_stream_id(&self) -> Option<u8> {
        let v = self.core.motion_stream_id.load(Ordering::Relaxed);
        (v != NO_STREAM).then_some(v as u8)
    }

    // ------------------------------------------------------------------ inputs from the pump and the control task

    pub fn set_fps(&self, fps: u32) {
        if self.core.fps.swap(fps, Ordering::Relaxed) != fps {
            self.changed();
        }
    }

    pub fn set_relay(&self, s: MotionSupport) {
        let mut cur = self.core.relay.lock().unwrap();
        if *cur != s {
            *cur = s;
            drop(cur);
            self.changed();
        }
    }

    /// The current encode branch: `None` = it hands DMA-BUF frames to the tap; `Some(why)` = it cannot. Returns the branch's generation,
    /// which its tap must pass to [`Self::tap`]; frames of an older branch are ignored from now on.
    pub fn set_branch(&self, no_dmabuf: Option<String>) -> u64 {
        *self.core.no_dmabuf.lock().unwrap() = no_dmabuf;
        let generation = self.core.generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.core.gap.store(true, Ordering::Relaxed);
        self.core.queue.lock().unwrap().frames.clear();
        self.changed();
        generation
    }

    pub fn on_subscribers(&self, n: u32) {
        if self.core.subscribers.swap(n, Ordering::Relaxed) != n {
            self.changed();
        }
    }

    /// The Motion stream was announced (`Some(id)`) or is gone (`None`).
    pub fn set_announced(&self, id: Option<u8>) {
        match id {
            Some(id) => {
                self.core.motion_stream_id.store(id as u16, Ordering::Relaxed);
                self.core.announced.store(true, Ordering::Relaxed);
            }
            None => {
                self.core.announced.store(false, Ordering::Relaxed);
                self.core.motion_stream_id.store(NO_STREAM, Ordering::Relaxed);
                self.core.subscribers.store(0, Ordering::Relaxed);
            }
        }
        self.changed();
    }

    /// What the control task should do now (pure: reads the inputs).
    pub fn reconcile(&self) -> Action {
        if self.core.shutdown.load(Ordering::Relaxed) {
            return Action::None;
        }
        let mut i = self.inputs();
        i.announced = true; // the blocker does not depend on it; "want" below is about being offered at all
        let want = i.offer && state::blocker(&i).is_none();
        let announced = self.core.announced.load(Ordering::Relaxed);
        match (want, announced) {
            (true, false) => Action::Announce,
            (false, true) => Action::Stop(self.motion_stream_id().unwrap_or(0)),
            _ => Action::None,
        }
    }

    /// Waits until something changed (control task).
    pub async fn changed_wait(&self) {
        self.core.ctl_wake.notified().await
    }

    fn changed(&self) {
        self.recompute_active();
        self.core.ctl_wake.notify_one();
    }

    fn recompute_active(&self) {
        let c = &*self.core;
        let i = self.inputs();
        let want = if c.force {
            c.no_dmabuf.lock().unwrap().is_none() && c.failed.lock().unwrap().is_none() && i.offer
        } else {
            state::wants_estimation(&i)
        };
        let was = c.active.swap(want, Ordering::SeqCst);
        if want && !was {
            // the encoder kept running while nothing was tapped: the first frame tapped now does not follow the last one
            c.gap.store(true, Ordering::Relaxed);
            self.ensure_worker();
        } else if !want && was {
            c.queue.lock().unwrap().frames.clear();
        }
    }

    fn ensure_worker(&self) {
        let mut w = self.worker.lock().unwrap();
        if w.is_some() || self.core.shutdown.load(Ordering::Relaxed) {
            return;
        }
        let core = self.core.clone();
        match std::thread::Builder::new().name("motion-est".into()).spawn(move || worker_main(core)) {
            Ok(h) => *w = Some(h),
            Err(e) => {
                drop(w);
                self.fail(format!("could not start the estimator thread: {e}"));
            }
        }
    }

    /// Any failure of the estimator: logged once, motion data goes off for this share (the video is not touched).
    pub fn fail(&self, reason: String) {
        fail_core(&self.core, reason);
        self.core.ctl_wake.notify_one();
    }

    // ------------------------------------------------------------------ the two hot-path hooks

    /// True while frames are wanted: ONE atomic load, the whole cost of motion data on the encoder's thread while nobody uses it.
    #[inline]
    pub fn wants_frames(&self) -> bool {
        self.core.active.load(Ordering::Relaxed)
    }

    /// The encoder's thread hands over a frame: `build` makes the [`TapFrame`] (not called when the branch is stale). Never blocks.
    pub fn tap(&self, generation: u64, build: impl FnOnce(bool) -> Option<TapFrame>) {
        let c = &*self.core;
        if generation != c.generation.load(Ordering::Relaxed) {
            c.stats.stale.fetch_add(1, Ordering::Relaxed);
            return;
        }
        c.stats.tapped.fetch_add(1, Ordering::Relaxed);
        let slots = frame_slots(c.fps.load(Ordering::Relaxed));
        // The slots are full (the estimator is still on the previous frame): skip before doing any work or taking a buffer reference.
        // After a skip, frames are taken again only once the queue is empty. `Why:` a pair needs two frames in a row; an estimator that cannot keep up would
        // otherwise get single frames with holes between them and make no pair at all.
        let waiting = c.queue.lock().unwrap().frames.len();
        if waiting >= slots || (waiting > 0 && c.gap.load(Ordering::Relaxed)) {
            c.stats.skipped_busy.fetch_add(1, Ordering::Relaxed);
            c.gap.store(true, Ordering::Relaxed);
            return;
        }
        let after_gap = c.gap.swap(false, Ordering::Relaxed);
        let Some(frame) = build(after_gap) else {
            c.gap.store(true, Ordering::Relaxed);
            return;
        };
        let mut q = c.queue.lock().unwrap();
        if q.frames.len() >= slots {
            drop(q);
            c.stats.skipped_busy.fetch_add(1, Ordering::Relaxed);
            c.gap.store(true, Ordering::Relaxed);
            return; // `frame` (and its buffer reference) drops here
        }
        q.frames.push_back(frame);
        drop(q);
        c.wake.notify_one();
    }

    /// The encoder's output PTS runs `shift_us` ahead of its input PTS (the helper reports both for every access unit; the VA
    /// encoder adds a constant of 1000 h). `note_stamped` undoes it so stamps and tapped frames
    /// share one clock. `Why not match by order:` a dropped or skipped frame would then pair the wrong frames silently.
    pub fn set_pts_shift_us(&self, shift_us: i64) {
        tracing::debug!("motion: encoder output clock is {shift_us} us ahead of its input");
        self.core.pts_shift_us.store(shift_us, Ordering::Relaxed);
    }

    /// The pump took wire PTS `wire_pts_us` for the access unit made from buffer PTS `buffer_pts_us`.
    #[inline]
    pub fn note_stamped(&self, buffer_pts_us: u64, wire_pts_us: u64) {
        if !self.core.active.load(Ordering::Relaxed) {
            return;
        }
        // Back onto the clock of the frames the tap saw.
        let buffer_pts_us = (buffer_pts_us as i64).wrapping_sub(self.core.pts_shift_us.load(Ordering::Relaxed)) as u64;
        let mut q = self.core.queue.lock().unwrap();
        q.stamps.push_back((buffer_pts_us, wire_pts_us));
        while q.stamps.len() > STAMP_CAP {
            q.stamps.pop_front();
        }
        drop(q);
        self.core.wake.notify_one();
    }

    /// Hands over the control task so that [`Self::shutdown`] ends it.
    pub fn attach_ctl(&self, h: tokio::task::AbortHandle) {
        *self.ctl.lock().unwrap() = Some(h);
    }

    /// Ends the worker and the control task (a destination stopped or dropped).
    pub fn shutdown(&self) {
        if let Some(h) = self.ctl.lock().unwrap().take() {
            h.abort();
        }
        self.core.shutdown.store(true, Ordering::Relaxed);
        self.core.active.store(false, Ordering::SeqCst);
        self.core.queue.lock().unwrap().frames.clear();
        self.core.wake.notify_all();
    }
}

impl Drop for MotionDest {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn fail_core(c: &Core, reason: String) {
    let mut f = c.failed.lock().unwrap();
    if f.is_some() {
        return;
    }
    tracing::warn!("motion data for stream {} switched off for this share: {reason}", c.video_stream_id);
    *f = Some(reason);
    drop(f);
    c.active.store(false, Ordering::SeqCst);
    c.queue.lock().unwrap().frames.clear();
}

impl Core {
    fn pop(&self, timeout: Duration) -> Option<Item> {
        let mut q = self.queue.lock().unwrap();
        if q.stamps.is_empty() && q.frames.is_empty() {
            q = self.wake.wait_timeout(q, timeout).unwrap().0;
        }
        if let Some((b, w)) = q.stamps.pop_front() {
            return Some(Item::Stamp(b, w));
        }
        q.frames.pop_front().map(Item::Frame)
    }
}

// ---------------------------------------------------------------------------------------------------------------- the worker

struct Window {
    since: Instant,
    pairs: u64,
    packets: u64,
    bytes: u64,
    tapped: u64,
    skipped_busy: u64,
    skipped: u64,
    est_us: u64,
    est_max_us: u64,
    send_busy: u64,
    matched: MatchStats,
}

fn worker_main(core: Arc<Core>) {
    let mut engine: Option<Box<dyn Engine>> = None;
    let mut last_pts: Option<u64> = None;
    let mut last_generation = 0u64;
    let mut matcher: Matcher<Box<Estimated>> = Matcher::new();
    let mut ui: Option<UiSender> = None;
    let mut last_frame_at = Instant::now();
    let mut w = Window { since: Instant::now(), pairs: 0, packets: 0, bytes: 0, tapped: 0, skipped_busy: 0, skipped: 0, est_us: 0, est_max_us: 0, send_busy: 0, matched: MatchStats::default() };
    // SSS_MOTION_TRACE=1: the first PTS pairs of each kind, to see how the tap's and the pump's clocks relate.
    let trace = std::env::var("SSS_MOTION_TRACE").as_deref() == Ok("1");
    let (mut traced_stamps, mut traced_frames) = (0, 0);
    while !core.shutdown.load(Ordering::Relaxed) {
        match core.pop(Duration::from_millis(250)) {
            Some(Item::Stamp(b, wp)) => {
                if trace && traced_stamps < 8 {
                    traced_stamps += 1;
                    tracing::info!("motion trace: stamp buffer pts {b} -> wire pts {wp}");
                }
                for r in matcher.stamp(b, wp) {
                    send_ready(&core, r, &mut ui, &mut w);
                }
            }
            Some(Item::Frame(f)) => {
                if !core.active.load(Ordering::Relaxed) || f.generation != core.generation.load(Ordering::Relaxed) {
                    continue; // switched off or swapped out while it waited
                }
                last_frame_at = Instant::now();
                if trace && traced_frames < 8 {
                    traced_frames += 1;
                    tracing::info!("motion trace: tapped frame pts {} after_gap {}", f.pts_us, f.after_gap);
                }
                if f.after_gap || f.generation != last_generation {
                    if let Some(e) = engine.as_mut() {
                        e.reset();
                    }
                    last_pts = None;
                    last_generation = f.generation;
                }
                if engine.is_none() {
                    match (core.factory)() {
                        Ok(e) => engine = Some(e),
                        Err(reason) => {
                            fail_core(&core, reason);
                            core.ctl_wake.notify_one();
                            continue;
                        }
                    }
                }
                let t0 = Instant::now();
                let out = engine.as_mut().expect("just created").estimate(&f);
                let us = t0.elapsed().as_micros() as u64;
                match out {
                    Ok(EngineOut::NoPair) => last_pts = Some(f.pts_us),
                    Ok(EngineOut::Pair(field)) => {
                        core.stats.estimated_pairs.fetch_add(1, Ordering::Relaxed);
                        core.stats.est_us_total.fetch_add(us, Ordering::Relaxed);
                        core.stats.est_us_max.fetch_max(us, Ordering::Relaxed);
                        w.pairs += 1;
                        w.est_us += us;
                        w.est_max_us = w.est_max_us.max(us);
                        if let Some(prev) = last_pts
                            && let Some(r) = matcher.field(prev, f.pts_us, field)
                        {
                            send_ready(&core, r, &mut ui, &mut w);
                        }
                        last_pts = Some(f.pts_us);
                    }
                    Ok(EngineOut::Skipped(why)) => {
                        tracing::debug!("motion estimator skipped a frame: {why}");
                        core.stats.skipped_frames.fetch_add(1, Ordering::Relaxed);
                        w.skipped += 1;
                        if let Some(e) = engine.as_mut() {
                            e.reset();
                        }
                        last_pts = None;
                    }
                    Err(reason) => {
                        fail_core(&core, reason);
                        core.ctl_wake.notify_one();
                        engine = None;
                        last_pts = None;
                    }
                }
                drop(f); // the encoder's buffer goes back as soon as the estimate is done
            }
            None => {}
        }
        if engine.is_some() && last_frame_at.elapsed() > IDLE_DROP {
            tracing::info!("motion estimator for stream {}: idle for {IDLE_DROP:?}, releasing its GPU device", core.video_stream_id);
            engine = None;
            last_pts = None;
        }
        if w.since.elapsed() >= STATS_EVERY {
            log_window(&core, &mut w, &matcher);
        }
    }
}

fn send_ready(core: &Core, r: Ready<Box<Estimated>>, ui: &mut Option<UiSender>, w: &mut Window) {
    let raw = core.motion_stream_id.load(Ordering::Relaxed);
    if raw == NO_STREAM {
        return;
    }
    let id = raw as u8;
    let delta = r.curr_wire_pts_us - r.prev_wire_pts_us;
    let Ok(delta) = u32::try_from(delta) else { return };
    let Estimated { mut field, ui: mask } = *r.payload;
    field.prev_delta_us = delta;
    // Here and not where the mask was found: the updates must be numbered in the order the packets go out.
    field.ui = mask.and_then(|m| {
        let size = (field.width, field.height);
        if ui.as_ref().is_none_or(|u| u.size() != size) {
            // (any start that is not the number a viewer may still hold; `UiSender::new`)
            let clock = std::time::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_millis() as u32);
            *ui = Some(UiSender::new(size.0, size.1, clock));
        }
        ui.as_mut()?.update(&m)
    });
    let packet = protocol_motion::encode(&field);
    match core.sink.send(id, r.curr_wire_pts_us, &packet) {
        SendOutcome::Sent => {
            core.stats.packets.fetch_add(1, Ordering::Relaxed);
            core.stats.bytes.fetch_add(packet.len() as u64, Ordering::Relaxed);
            w.packets += 1;
            w.bytes += packet.len() as u64;
        }
        SendOutcome::Busy => {
            core.stats.send_busy.fetch_add(1, Ordering::Relaxed);
            w.send_busy += 1;
        }
        SendOutcome::Failed => {
            core.stats.send_failed.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn log_window(core: &Core, w: &mut Window, matcher: &Matcher<Box<Estimated>>) {
    let secs = w.since.elapsed().as_secs_f64();
    let m = matcher.stats();
    *core.matcher_stats.lock().unwrap() = m;
    let tapped = core.stats.tapped.load(Ordering::Relaxed);
    let skipped_busy = core.stats.skipped_busy.load(Ordering::Relaxed);
    if w.pairs + w.packets + w.skipped > 0 || tapped > w.tapped {
        tracing::info!(
            "motion sender stream {}: {secs:.1} s: frames tapped {} (skipped busy {}, estimator skipped {}), pairs estimated {} (~{:.1} ms avg, {:.1} ms max), \
             packets sent {} ({} kB, {:.0} kbit/s, {} B avg), send busy {}; unmatched: never sent {}, not adjacent {}, overflow {}; viewers {}",
            core.video_stream_id,
            tapped - w.tapped,
            skipped_busy - w.skipped_busy,
            w.skipped,
            w.pairs,
            if w.pairs > 0 { w.est_us as f64 / w.pairs as f64 / 1000.0 } else { 0.0 },
            w.est_max_us as f64 / 1000.0,
            w.packets,
            w.bytes / 1000,
            w.bytes as f64 * 8.0 / secs / 1000.0,
            if w.packets > 0 { w.bytes / w.packets } else { 0 },
            w.send_busy,
            m.never_sent - w.matched.never_sent,
            m.not_adjacent - w.matched.not_adjacent,
            m.overflow - w.matched.overflow,
            core.subscribers.load(Ordering::Relaxed),
        );
    }
    *w = Window {
        since: Instant::now(),
        pairs: 0,
        packets: 0,
        bytes: 0,
        tapped,
        skipped_busy,
        skipped: 0,
        est_us: 0,
        est_max_us: 0,
        send_busy: 0,
        matched: m,
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[derive(Default)]
    struct Log {
        sent: Mutex<Vec<(u8, u64, Vec<u8>)>>,
        engine: Mutex<Vec<String>>,
    }

    struct FakeSink(Arc<Log>);
    impl PacketSink for FakeSink {
        fn send(&self, id: u8, pts: u64, packet: &[u8]) -> SendOutcome {
            self.0.sent.lock().unwrap().push((id, pts, packet.to_vec()));
            SendOutcome::Sent
        }
    }

    struct FakeEngine {
        log: Arc<Log>,
        have_prev: bool,
        fail_on: Option<u64>,
        skip_on: Option<u64>,
    }
    impl Engine for FakeEngine {
        fn estimate(&mut self, f: &TapFrame) -> Result<EngineOut, String> {
            self.log.engine.lock().unwrap().push(format!("frame {}", f.pts_us));
            if self.fail_on == Some(f.pts_us) {
                return Err("boom".into());
            }
            if self.skip_on == Some(f.pts_us) {
                return Ok(EngineOut::Skipped("not ready".into()));
            }
            let pair = self.have_prev;
            self.have_prev = true;
            Ok(if pair { EngineOut::Pair(Box::new(Estimated { field: Field::zeroed(1920, 1080), ui: Some(vec![1; 60 * 1080]) })) } else { EngineOut::NoPair })
        }
        fn reset(&mut self) {
            self.log.engine.lock().unwrap().push("reset".into());
            self.have_prev = false;
        }
    }

    fn setup(fail_on: Option<u64>, skip_on: Option<u64>) -> (Arc<MotionDest>, Arc<Log>) {
        let log = Arc::new(Log::default());
        let l = log.clone();
        let factory: EngineFactory = Box::new(move || Ok(Box::new(FakeEngine { log: l.clone(), have_prev: false, fail_on, skip_on })));
        let d = MotionDest::new("Screen", 3, true, Arc::new(FakeSink(log.clone())), factory, false);
        (d, log)
    }

    /// Makes the destination active the way the control task and the relay would.
    fn activate(d: &MotionDest, subscribers: u32) -> u64 {
        d.set_fps(60);
        d.set_relay(MotionSupport::Yes);
        let generation = d.set_branch(None);
        d.set_announced(Some(201));
        d.on_subscribers(subscribers);
        generation
    }

    fn frame(pts_us: u64, generation: u64, after_gap: bool) -> TapFrame {
        TapFrame { pts_us, generation, after_gap, width: 1920, height: 1080, modifier: 0, planes: [(0, 0, 0); 2], keep: Box::new(()) }
    }

    fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
        let t = Instant::now();
        while !ok() {
            assert!(t.elapsed() < Duration::from_secs(5), "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn b(n: u64) -> u64 {
        n * 16_667
    }
    fn w(n: u64) -> u64 {
        1_000_000 + n * 16_667 + n / 3 // an unrelated clock
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn packets_carry_the_exact_wire_pts_of_both_frames() {
        let (d, log) = setup(None, None);
        let g = activate(&d, 1);
        assert!(d.wants_frames());
        for n in 1..=4u64 {
            let mut gap = n == 1;
            d.tap(g, |after_gap| {
                gap |= after_gap;
                Some(frame(b(n), g, gap))
            });
            // the encoder is late: the stamp of frame n arrives after the estimator already made its field
            std::thread::sleep(Duration::from_millis(30));
            d.note_stamped(b(n), w(n));
        }
        wait_for("three packets", || log.sent.lock().unwrap().len() == 3);
        let sent = log.sent.lock().unwrap().clone();
        for (i, (id, pts, packet)) in sent.iter().enumerate() {
            let n = i as u64 + 2;
            assert_eq!(*id, 201);
            assert_eq!(*pts, w(n), "the packet is stamped with curr's wire PTS");
            let f = protocol_motion::decode(packet).unwrap();
            assert_eq!(f.prev_delta_us as u64, w(n) - w(n - 1), "prev_delta is the difference of the two WIRE PTS values");
        }
        assert_eq!(d.stats().packets, 3);
        assert!(matches!(d.state(), OfferState::Active { viewers: 1 }));
        d.shutdown();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_frame_the_encoder_dropped_leaves_no_packet_for_its_pairs() {
        let (d, log) = setup(None, None);
        let g = activate(&d, 1);
        for n in 1..=4u64 {
            d.tap(g, |_| Some(frame(b(n), g, n == 1)));
            std::thread::sleep(Duration::from_millis(30));
            if n != 3 {
                // frame 3 never became an access unit
                d.note_stamped(b(n), w(n));
            }
        }
        wait_for("estimates", || d.stats().estimated_pairs == 3);
        std::thread::sleep(Duration::from_millis(100));
        let sent = log.sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 1, "only (1,2) is a pair of consecutive streamed frames; (2,3) and (3,4) involve the dropped frame");
        assert_eq!(sent[0].1, w(2));
        d.shutdown();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_full_hand_over_slot_skips_the_frame_and_marks_a_gap() {
        let (d, _log) = setup(None, None);
        let g = activate(&d, 1);
        d.core.shutdown.store(true, Ordering::Relaxed); // no worker takes the frames: the slot stays full
        d.core.gap.store(false, Ordering::Relaxed);
        d.tap(g, |gap| Some(frame(b(1), g, gap)));
        d.tap(g, |gap| Some(frame(b(2), g, gap)));
        d.tap(g, |gap| Some(frame(b(3), g, gap)));
        assert_eq!(d.stats().skipped_busy, 2);
        assert!(d.core.gap.load(Ordering::Relaxed), "the next frame is marked as following a gap");
        let first = d.core.queue.lock().unwrap().frames.pop_front().unwrap();
        assert_eq!(first.pts_us, b(1));
        assert!(!first.after_gap);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_worker_resets_before_a_frame_after_a_gap() {
        let (d, log) = setup(None, None);
        let g = activate(&d, 1);
        d.tap(g, |_| Some(frame(b(1), g, true)));
        d.tap(g, |_| None); // a frame the tap could not build: counts as a gap
        std::thread::sleep(Duration::from_millis(50));
        d.tap(g, |gap| {
            assert!(gap, "the frame after an unbuildable one follows a gap");
            Some(frame(b(3), g, gap))
        });
        wait_for("frame 3", || log.engine.lock().unwrap().iter().any(|e| e == &format!("frame {}", b(3))));
        let l = log.engine.lock().unwrap().clone();
        let at3 = l.iter().position(|e| e == &format!("frame {}", b(3))).unwrap();
        assert_eq!(l[at3 - 1], "reset", "reset right before the frame that follows the gap: {l:?}");
        assert_eq!(d.stats().estimated_pairs, 0, "no pair across the gap");
        d.shutdown();
    }

    /// 120 frames per second, most pairs 2 to 5 ms and every 20th 14 ms (a loaded GPU): no frame is skipped and every pair goes out. A GPU that needs
    /// 20 ms per pair skips frames but still makes pairs, and the tap never waits for it.
    #[cfg(target_os = "linux")]
    #[test]
    fn at_120_fps_a_slow_pair_costs_nothing_and_a_slow_gpu_never_holds_the_video() {
        struct Timed(u64, u64, bool);
        impl Engine for Timed {
            fn estimate(&mut self, _: &TapFrame) -> Result<EngineOut, String> {
                self.0 += 1;
                let ms = if self.1 > 0 { self.1 } else if self.0 % 20 == 0 { 14 } else { 2 + self.0 % 4 };
                std::thread::sleep(Duration::from_millis(ms));
                Ok(if std::mem::replace(&mut self.2, true) { EngineOut::Pair(Box::new(Estimated { field: Field::zeroed(1920, 1080), ui: Some(vec![1; 60 * 1080]) })) } else { EngineOut::NoPair })
            }
            fn reset(&mut self) {
                self.2 = false;
            }
        }
        for (fixed, frames) in [(0, 240u64), (20, 60)] {
            let log = Arc::new(Log::default());
            let d = MotionDest::new("Screen", 3, true, Arc::new(FakeSink(log.clone())), Box::new(move || Ok(Box::new(Timed(0, fixed, false)))), false);
            let g = activate(&d, 1);
            d.set_fps(120);
            let t0 = Instant::now();
            let mut longest = Duration::ZERO;
            for n in 1..=frames {
                std::thread::sleep((Duration::from_micros(8333) * n as u32).saturating_sub(t0.elapsed()));
                let t = Instant::now();
                d.tap(g, |gap| Some(TapFrame { after_gap: gap, ..frame(n * 8333, g, gap) }));
                d.note_stamped(n * 8333, n * 8333 + 7);
                longest = longest.max(t.elapsed());
            }
            std::thread::sleep(Duration::from_millis(80));
            let (s, sent) = (d.stats(), log.sent.lock().unwrap().len() as u64);
            eprintln!("120 fps, pair time {fixed} (0 = 2 to 5, some 14) ms: {s:?}, longest hand-over {longest:?}");
            assert!(longest < Duration::from_millis(6), "the tap waited {longest:?}");
            if fixed == 0 {
                // (a busy test machine may oversleep once)
                assert!(s.skipped_busy <= 2 && sent >= frames - 6, "{s:?}, {sent} sent");
            } else {
                assert!(s.skipped_busy > 10 && sent >= 10, "{s:?}");
            }
            d.shutdown();
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn nothing_is_tapped_or_estimated_without_subscribers() {
        let (d, log) = setup(None, None);
        activate(&d, 0);
        assert!(!d.wants_frames(), "announced but nobody subscribed: the tap's one load says no");
        assert_eq!(d.state(), OfferState::Offered);
        d.note_stamped(1, 2); // a stamp while inactive is a no-op
        assert!(d.core.queue.lock().unwrap().stamps.is_empty());
        assert!(d.worker.lock().unwrap().is_none(), "no estimator thread (and so no GPU device) exists yet");
        d.on_subscribers(2);
        assert!(d.wants_frames());
        d.on_subscribers(0);
        assert!(!d.wants_frames());
        assert!(log.engine.lock().unwrap().is_empty());
        d.shutdown();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_estimator_failure_switches_motion_data_off_with_a_reason() {
        let (d, log) = setup(Some(b(2)), None);
        let g = activate(&d, 1);
        d.tap(g, |_| Some(frame(b(1), g, true)));
        std::thread::sleep(Duration::from_millis(30));
        d.tap(g, |_| Some(frame(b(2), g, false)));
        wait_for("the failure", || !d.wants_frames());
        assert_eq!(d.state(), OfferState::NotPossible(state::Blocker::EstimatorFailed("boom".into())));
        assert!(d.reconcile() == Action::Stop(201), "the control task takes the Motion stream down");
        let before = log.engine.lock().unwrap().len();
        d.tap(g, |_| Some(frame(b(3), g, false)));
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(log.engine.lock().unwrap().len(), before, "nothing is estimated after a failure");
        // turning the switch off and on again is a retry
        d.set_offer(false);
        d.set_offer(true);
        assert_eq!(d.blocker(), None);
        d.shutdown();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_failing_start_of_the_engine_is_a_failure_too() {
        let factory: EngineFactory = Box::new(|| Err("no Vulkan device".to_string()));
        let log = Arc::new(Log::default());
        let d = MotionDest::new("Screen", 3, true, Arc::new(FakeSink(log)), factory, false);
        let g = activate(&d, 1);
        d.tap(g, |_| Some(frame(1, g, true)));
        wait_for("the failure", || matches!(d.state(), OfferState::NotPossible(state::Blocker::EstimatorFailed(_))));
        d.shutdown();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn frames_of_an_old_branch_are_ignored() {
        let (d, log) = setup(None, None);
        let old = activate(&d, 1);
        let new = d.set_branch(None);
        assert_ne!(old, new);
        d.tap(old, |_| panic!("a stale branch's frame must not even be built"));
        d.tap(new, |gap| {
            assert!(gap, "a new branch starts after a gap");
            Some(frame(b(1), new, gap))
        });
        wait_for("frame", || !log.engine.lock().unwrap().is_empty());
        d.shutdown();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_switch_and_the_reasons() {
        let (d, _log) = setup(None, None);
        assert!(matches!(d.state(), OfferState::NotPossible(_)), "the switch starts on here, but nothing is known yet");
        d.set_offer(false);
        assert_eq!(d.state(), OfferState::Off);
        d.set_fps(60);
        d.set_relay(MotionSupport::No);
        assert_eq!(d.blocker(), Some(state::Blocker::NoDmabufPath("no encode branch yet".into())), "no branch attached yet");
        d.set_branch(None);
        assert_eq!(d.blocker(), Some(state::Blocker::RelayUnsupported));
        assert_eq!(d.reconcile(), Action::None, "an old relay: nothing is announced");
        d.set_offer(true);
        assert_eq!(d.reconcile(), Action::None, "still nothing announced: the reason is readable instead");
        assert_eq!(d.state(), OfferState::NotPossible(state::Blocker::RelayUnsupported));
        d.set_relay(MotionSupport::Yes);
        assert_eq!(d.reconcile(), Action::Announce);
        d.set_announced(Some(200));
        assert_eq!(d.state(), OfferState::Offered);
        d.set_fps(144);
        assert_eq!(d.state(), OfferState::NotPossible(state::Blocker::FpsTooHigh { fps: 144 }));
        assert_eq!(d.reconcile(), Action::Stop(200), "the stream is taken down while the share is above 120 fps");
        d.set_announced(None);
        d.set_fps(60);
        d.set_branch(Some("software encoder".into()));
        assert!(matches!(d.blocker(), Some(state::Blocker::NoDmabufPath(_))));
        d.shutdown();
        assert_eq!(d.reconcile(), Action::None);
    }

    #[test]
    fn the_worker_thread_does_not_exist_before_the_first_activation() {
        let (d, _log) = setup(None, None);
        d.set_fps(60);
        d.set_relay(MotionSupport::Yes);
        d.set_branch(None);
        assert!(d.worker.lock().unwrap().is_none());
        let n = AtomicUsize::new(0);
        d.tap(0, |_| {
            n.fetch_add(1, Ordering::Relaxed);
            None
        });
        assert_eq!(n.load(Ordering::Relaxed), 0);
    }
}
