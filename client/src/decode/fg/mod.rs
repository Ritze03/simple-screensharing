//! Frame generation in the native viewer: from decoded frames to paced output on screen.
//!
//! Everything about the switch lives behind [`FrameSource`](super::FrameSource) (the handle the UI already holds per
//! watched stream): [`set_frame_generation`](super::FrameSource::set_frame_generation),
//! [`frame_generation_status`](super::FrameSource::frame_generation_status) and
//! [`motion_inbox`](super::FrameSource::motion_inbox). The GPU side is [`run`] / [`gpu`] (Linux only), driven from the
//! paint callback in `decode/render.rs`.
//!
//! # Shape
//!
//! ```text
//! decoder thread:  publish(frame) --> latest-only slot (always)      \  the existing path, unchanged
//!                               \-> FrameFifo (cap 3, only when on)   >-- ordered, each frame once
//! UI thread, CallbackTrait::prepare of the DRIVER viewport, once per paint:
//!   drain FIFO -> when due (PTS on our clock, `media.rs`): NV12->RGBA compute into a ring of 3 -> Pacer::on_arrival(due)
//!   Pacer::on_paint(display clock, `refresh.rs`) -> Decision { show real frame | synth(prev, curr, t) }
//!   synth: framegen::Viewer on wgpu's own VkDevice, submitted before egui's command encoder
//!   repaint again at the next vblank while the stream runs
//! ```
//!
//! # Why this way (the decisions)
//!
//! * **On wgpu's device and queue.** A second device would need a cross-device copy of every frame. The work is submitted
//!   during `prepare`, ahead of egui's own commands. The rules that make it correct (image layouts, the touch pass, why
//!   the library has command buffers of its own, retirement) are in [`gpu`].
//! * **One output per vblank, driven by one viewport.** The pacer decides per present tick. A stream shown in two
//!   windows has one pacer: the window that last prepared it is the *driver*; others draw whatever the driver last
//!   produced. `Why:` two windows at different refresh rates cannot both be right with one output image; the second
//!   window showing the same picture is harmless.
//! * **Needs Vsync presentation.** Mailbox / Immediate never block, so a paint loop requested at "every frame" would
//!   spin; the pacer's per-tick model assumes the paint loop is locked to the display (`Pause at refresh`).
//!   [`set_vsync_presentation`] is told at start-up what the surface runs; anything else gives
//!   `Unavailable(NeedsVsync)`.
//! * **The refresh rate is measured.** eframe 0.33 gives callbacks no window or monitor handle, so the monitor's
//!   refresh cannot be asked; a vsync-locked paint loop shows it in its own cadence (`refresh.rs`). `Why measured
//!   rather than a hint:` it also follows a window moved to another monitor. `SSS_FG_REFRESH_HZ` overrides it (tests).
//! * **One stream at a time.** A second stream asking gets `Unavailable(InUse)`; nothing queues.
//! * **Any failure falls back to the normal path** and logs once: the tile keeps showing the latest real frame.
//!
//! # Environment (dev aids)
//!
//! * `SSS_FG_SOURCE=local`: the library's own motion search on the decoded frames (also on streams without motion
//!   data), and frame generation turns itself on for the first video stream that is painted, without any UI.
//! * `SSS_FG_REFRESH_HZ=<hz>`: fixed refresh rate for the pacer.
//! * `SSS_FG_FAKE_MOTION=1`: for each consecutive decoded pair, a zero-motion packet is encoded and pushed into the
//!   inbox, so the import path and the PTS pairing run end to end without a sending peer.
//! * `SSS_FG_UI=off`: no interface protection (HUD, crosshair), to compare. On the viewer it ignores the streamer's mask; on the streamer nothing is
//!   searched or sent.
//! * `SSS_FG_DUMP=<dir>`: writes every output frame of the running stream (first 60) as `.ppm`, to look at generated
//!   frames.

mod fifo;
mod inbox;
mod media;
mod refresh;
#[cfg(target_os = "linux")]
pub(super) mod gpu;
#[cfg(target_os = "linux")]
pub(super) mod run;
#[cfg(target_os = "linux")]
pub(super) mod trace;
#[cfg(all(test, target_os = "linux"))]
mod gpu_tests;

pub use fifo::{FrameFifo, FIFO_CAP};
#[cfg(target_os = "linux")]
pub use inbox::library_field;
pub use inbox::{InboxStats, MotionInbox};
pub use media::MediaClock;
pub use refresh::DisplayClock;

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Instant;

#[cfg(target_os = "linux")]
use simple_screensharing_framegen as framegen;

use super::frame::Shared;
use super::DecodedFrame;

/// Why frame generation is not available for a stream (the UI shows [`FgReason::text`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FgReason {
    /// The presentation mode the app started with is not Vsync.
    NeedsVsync,
    /// Another stream already has frame generation (one at a time).
    InUse,
    /// The renderer's graphics adapter is not Vulkan.
    NotVulkan,
    /// The picture is smaller than the library supports.
    TooSmall,
    /// The library could not be created on this GPU (see the log).
    CreateFailed,
    /// The GPU work failed repeatedly while running (see the log); the normal path took over.
    GpuError,
    /// Not on this platform.
    Unsupported,
}

impl FgReason {
    /// A short English reason for the settings line ("needs Vsync", ...).
    pub fn text(self) -> &'static str {
        match self {
            FgReason::NeedsVsync => "needs Vsync",
            FgReason::InUse => "already on for another stream",
            FgReason::NotVulkan => "needs a Vulkan graphics adapter",
            FgReason::TooSmall => "picture too small",
            FgReason::CreateFailed => "could not start on this GPU",
            FgReason::GpuError => "stopped after GPU errors",
            FgReason::Unsupported => "not supported on this system",
        }
    }
}

/// The state of frame generation for one stream, for the UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FgStatus {
    /// Not requested.
    Off,
    /// Requested; the library is being created (real frames keep showing) or the first frames are being collected.
    Starting,
    /// Generating (or passing real frames through while the pacer sees no room to generate).
    Running,
    /// Requested but not possible, with the reason. The request is withdrawn.
    Unavailable(FgReason),
}

impl FgStatus {
    pub fn is_on(self) -> bool {
        matches!(self, FgStatus::Starting | FgStatus::Running)
    }
}

/// What the stats line prints, also for a UI readout.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FgStats {
    /// Real frames per second taken from the decoder.
    pub real_in_fps: f32,
    /// Images per second handed to the display (generated plus real).
    pub out_fps: f32,
    /// Of those, generated per second.
    pub generated_fps: f32,
    /// The refresh rate the pacer works with.
    pub refresh_hz: f32,
    /// Extra delay frame generation puts between decoder and screen, ms: the pacer's hold plus about 1.5 refreshes (the paint
    /// grid and the Vsync queue the paint loop keeps full; the normal path leaves it empty). The audio is delayed by the same amount.
    pub delay_ms: f32,
    pub pairs_matched: u64,
    pub pairs_missing: u64,
    /// GPU time of the last estimate / synthesis, ms, when measured.
    pub estimate_ms: Option<f32>,
    pub synth_ms: Option<f32>,
}

/// Process-wide: what the window surface was configured with at start-up (see the module docs).
static VSYNC: AtomicBool = AtomicBool::new(false);

/// Tells the renderer whether presentation runs in Vsync mode (`AutoVsync`). Call once at start-up, before the first
/// frame is shown; it cannot change while the app runs (the surface is configured once).
pub fn set_vsync_presentation(on: bool) {
    VSYNC.store(on, Ordering::Relaxed);
}

pub(crate) fn vsync_presentation() -> bool {
    VSYNC.load(Ordering::Relaxed)
}

/// `SSS_FG_SOURCE=local`.
pub(crate) fn local_source() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("SSS_FG_SOURCE").is_ok_and(|v| v.eq_ignore_ascii_case("local")))
}

/// The one clock the pacer's nanoseconds are measured on. Fixed before any frame exists.
pub(crate) fn epoch() -> Instant {
    static E: OnceLock<Instant> = OnceLock::new();
    *E.get_or_init(Instant::now)
}

pub(crate) fn ns_since_epoch(t: Instant) -> u64 {
    t.saturating_duration_since(epoch()).as_nanos() as u64
}

/// How fast the audio delay follows the picture's frame-generation delay: smooth, never a step (microseconds of delay per second).
const DELAY_SLEW_US_PER_S: i64 = 40_000;

struct Delay {
    target_us: i64,
    applied_us: i64,
    at: Option<Instant>,
}

/// Per-stream frame generation control and shared state: lives inside the decoder's `Shared`.
pub(crate) struct FgControl {
    wanted: AtomicBool,
    status: AtomicU8,
    reason: AtomicU8,
    /// The frame FIFO is being filled.
    fifo_on: AtomicBool,
    fifo: Mutex<FrameFifo<Arc<DecodedFrame>>>,
    inbox: MotionInbox,
    delay: Mutex<Delay>,
    /// Counts decoder resets / codec switches / pipeline rebuilds: the pacer starts over when it moves.
    discontinuities: AtomicI64,
    stats: Mutex<FgStats>,
    auto_tried: AtomicBool,
}

impl FgControl {
    pub(crate) fn new() -> Self {
        epoch();
        Self {
            wanted: AtomicBool::new(false),
            status: AtomicU8::new(0),
            reason: AtomicU8::new(0),
            fifo_on: AtomicBool::new(false),
            fifo: Mutex::new(FrameFifo::new(FIFO_CAP)),
            inbox: MotionInbox::new(),
            delay: Mutex::new(Delay { target_us: 0, applied_us: 0, at: None }),
            discontinuities: AtomicI64::new(0),
            stats: Mutex::new(FgStats::default()),
            auto_tried: AtomicBool::new(false),
        }
    }

    /// Called by the decoder for every published frame. One relaxed load when frame generation is off.
    pub(crate) fn offer(&self, frame: &Arc<DecodedFrame>) {
        if self.fifo_on.load(Ordering::Relaxed) {
            self.fifo.lock().unwrap().push(frame.clone());
        }
    }

    pub(crate) fn take_frame(&self) -> Option<Arc<DecodedFrame>> {
        self.fifo.lock().unwrap().pop()
    }

    pub(crate) fn clear_fifo(&self) {
        self.fifo.lock().unwrap().clear();
    }

    pub(crate) fn fifo_dropped(&self) -> u64 {
        self.fifo.lock().unwrap().dropped()
    }

    pub(crate) fn wanted(&self) -> bool {
        self.wanted.load(Ordering::Acquire)
    }

    pub(crate) fn inbox(&self) -> &MotionInbox {
        &self.inbox
    }

    pub(crate) fn note_discontinuity(&self) {
        self.discontinuities.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn discontinuities(&self) -> i64 {
        self.discontinuities.load(Ordering::Relaxed)
    }

    pub(crate) fn auto_tried(&self) -> bool {
        self.auto_tried.swap(true, Ordering::Relaxed)
    }

    pub(crate) fn status(&self) -> FgStatus {
        match self.status.load(Ordering::Acquire) {
            1 => FgStatus::Starting,
            2 => FgStatus::Running,
            3 => FgStatus::Unavailable(reason_from(self.reason.load(Ordering::Acquire))),
            _ => FgStatus::Off,
        }
    }

    pub(crate) fn set_status(&self, s: FgStatus) {
        let (code, reason) = match s {
            FgStatus::Off => (0, 0),
            FgStatus::Starting => (1, 0),
            FgStatus::Running => (2, 0),
            FgStatus::Unavailable(r) => (3, reason_code(r)),
        };
        self.reason.store(reason, Ordering::Release);
        self.status.store(code, Ordering::Release);
    }

    /// The renderer found the request impossible: withdraw it and say why.
    pub(crate) fn fail(&self, why: FgReason) {
        self.wanted.store(false, Ordering::Release);
        self.fifo_on.store(false, Ordering::Release);
        self.clear_fifo();
        self.set_target_delay_us(0);
        self.set_status(FgStatus::Unavailable(why));
    }

    pub(crate) fn set_stats(&self, s: FgStats) {
        *self.stats.lock().unwrap() = s;
    }

    pub(crate) fn stats(&self) -> FgStats {
        self.stats.lock().unwrap().clone()
    }

    /// The delay frame generation adds to the picture, as the pacer reports it (the audio follows it smoothly).
    pub(crate) fn set_target_delay_us(&self, us: i64) {
        self.delay.lock().unwrap().target_us = us.max(0);
    }

    /// The delay to add to the audio's picture reference at `now`: `target` approached at a bounded speed.
    pub(crate) fn applied_delay_us(&self, now: Instant) -> u64 {
        let mut d = self.delay.lock().unwrap();
        if d.target_us == 0 && d.applied_us == 0 {
            d.at = None;
            return 0;
        }
        let dt = d.at.map_or(0, |t| now.saturating_duration_since(t).as_micros() as i64);
        d.at = Some(now);
        let step = DELAY_SLEW_US_PER_S * dt.min(1_000_000) / 1_000_000;
        let diff = d.target_us - d.applied_us;
        d.applied_us += diff.clamp(-step, step);
        d.applied_us.max(0) as u64
    }
}

fn reason_code(r: FgReason) -> u8 {
    match r {
        FgReason::NeedsVsync => 1,
        FgReason::InUse => 2,
        FgReason::NotVulkan => 3,
        FgReason::TooSmall => 4,
        FgReason::CreateFailed => 5,
        FgReason::GpuError => 6,
        FgReason::Unsupported => 7,
    }
}

fn reason_from(c: u8) -> FgReason {
    match c {
        1 => FgReason::NeedsVsync,
        2 => FgReason::InUse,
        3 => FgReason::NotVulkan,
        4 => FgReason::TooSmall,
        5 => FgReason::CreateFailed,
        6 => FgReason::GpuError,
        _ => FgReason::Unsupported,
    }
}

/// The stream that has frame generation (one at a time). Weak: the entry dies with the decoder.
static OWNER: Mutex<Option<Weak<Shared>>> = Mutex::new(None);

/// Claims the single frame-generation slot for `shared`. `Err(InUse)` if another live stream holds it.
fn claim(shared: &Arc<Shared>) -> Result<(), FgReason> {
    let mut o = OWNER.lock().unwrap();
    if let Some(cur) = o.as_ref().and_then(Weak::upgrade) {
        if !Arc::ptr_eq(&cur, shared) && cur.fg.wanted() {
            return Err(FgReason::InUse);
        }
    }
    *o = Some(Arc::downgrade(shared));
    Ok(())
}

fn release(shared: &Arc<Shared>) {
    let mut o = OWNER.lock().unwrap();
    if o.as_ref().and_then(Weak::upgrade).is_some_and(|cur| Arc::ptr_eq(&cur, shared)) {
        *o = None;
    }
}

impl super::FrameSource {
    /// Switches frame generation for this stream on or off.
    ///
    /// On: the status becomes [`FgStatus::Starting`] (real frames keep showing while the library is created off the
    /// UI thread), then [`FgStatus::Running`]; or [`FgStatus::Unavailable`] with the reason, and the request is
    /// withdrawn. Off: back to the normal path, the audio delay returns to normal smoothly. Idempotent. The caller
    /// decides whether the stream has motion data (without it the pairs show real frames only, except with
    /// `SSS_FG_SOURCE=local`).
    pub fn set_frame_generation(&self, on: bool) {
        let fg = &self.0.fg;
        if !on {
            if fg.wanted() || fg.status() != FgStatus::Off {
                fg.wanted.store(false, Ordering::Release);
                fg.fifo_on.store(false, Ordering::Release);
                fg.clear_fifo();
                fg.set_target_delay_us(0);
                fg.set_status(FgStatus::Off);
                release(&self.0);
            }
            return;
        }
        if fg.wanted() {
            return;
        }
        if !cfg!(target_os = "linux") {
            fg.set_status(FgStatus::Unavailable(FgReason::Unsupported));
            return;
        }
        if !vsync_presentation() {
            fg.set_status(FgStatus::Unavailable(FgReason::NeedsVsync));
            return;
        }
        if let Err(why) = claim(&self.0) {
            fg.set_status(FgStatus::Unavailable(why));
            return;
        }
        fg.clear_fifo();
        fg.auto_tried(); // (the SSS_FG_SOURCE=local auto-start is for streams nobody asked about)
        fg.fifo_on.store(true, Ordering::Release);
        fg.wanted.store(true, Ordering::Release);
        fg.set_status(FgStatus::Starting);
    }

    /// The state of frame generation for this stream.
    pub fn frame_generation_status(&self) -> FgStatus {
        self.0.fg.status()
    }

    /// Whether the request is active (Starting or Running).
    pub fn frame_generation_wanted(&self) -> bool {
        self.0.fg.wanted()
    }

    /// Where the network side delivers this stream's motion packets (see [`MotionInbox::push`]).
    pub fn motion_inbox(&self) -> MotionInbox {
        self.0.fg.inbox().clone()
    }

    /// The latest published stats (empty while off).
    pub fn frame_generation_stats(&self) -> FgStats {
        self.0.fg.stats()
    }

    /// Extra delay (microseconds) the picture has on its way to the screen because of frame generation, smoothed; what
    /// the audio must be delayed by on top of the playout buffer.
    pub(super) fn fg_delay_us(&self, now: Instant) -> u64 {
        self.0.fg.applied_delay_us(now)
    }

    pub(crate) fn fg(&self) -> &FgControl {
        &self.0.fg
    }

    /// Weak handle for the renderer's runtime.
    pub(in crate::decode) fn shared_weak(&self) -> Weak<Shared> {
        Arc::downgrade(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::super::FrameSource;
    use super::*;

    fn source() -> FrameSource {
        FrameSource(Shared::new())
    }

    // The process-wide flags (vsync, owner) are shared by the tests of this module: run them in one test.
    #[test]
    fn switching_on_and_off_arbitration_and_reasons() {
        set_vsync_presentation(false);
        let a = source();
        a.set_frame_generation(true);
        assert_eq!(a.frame_generation_status(), FgStatus::Unavailable(FgReason::NeedsVsync));
        assert!(!a.frame_generation_wanted());

        set_vsync_presentation(true);
        a.set_frame_generation(true);
        assert_eq!(a.frame_generation_status(), FgStatus::Starting);
        assert!(a.frame_generation_wanted());
        a.set_frame_generation(true); // idempotent
        assert_eq!(a.frame_generation_status(), FgStatus::Starting);

        let b = source();
        b.set_frame_generation(true);
        assert_eq!(b.frame_generation_status(), FgStatus::Unavailable(FgReason::InUse));
        assert!(!b.frame_generation_wanted());

        a.set_frame_generation(false);
        assert_eq!(a.frame_generation_status(), FgStatus::Off);
        b.set_frame_generation(true);
        assert_eq!(b.frame_generation_status(), FgStatus::Starting);

        // a dropped stream frees the slot
        drop(b);
        let c = source();
        c.set_frame_generation(true);
        assert_eq!(c.frame_generation_status(), FgStatus::Starting);
        c.set_frame_generation(false);
        set_vsync_presentation(false);
    }

    #[test]
    fn the_fifo_only_fills_while_on() {
        let c = FgControl::new();
        assert!(!c.fifo_on.load(Ordering::Relaxed));
        assert!(c.take_frame().is_none());
    }

    #[test]
    fn the_audio_delay_approaches_the_target_smoothly_and_returns_to_zero() {
        let c = FgControl::new();
        let t0 = Instant::now();
        assert_eq!(c.applied_delay_us(t0), 0);
        c.set_target_delay_us(20_000);
        assert_eq!(c.applied_delay_us(t0), 0); // first call only starts the clock
        let d1 = c.applied_delay_us(t0 + std::time::Duration::from_millis(100));
        assert_eq!(d1, 4_000, "40 ms/s over 100 ms");
        let d2 = c.applied_delay_us(t0 + std::time::Duration::from_secs(2));
        assert_eq!(d2, 20_000, "reaches the target and stays");
        c.set_target_delay_us(0);
        let d3 = c.applied_delay_us(t0 + std::time::Duration::from_millis(2_250));
        assert_eq!(d3, 10_000);
        let d4 = c.applied_delay_us(t0 + std::time::Duration::from_secs(5));
        assert_eq!(d4, 0);
    }
}
