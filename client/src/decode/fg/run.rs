//! The per-stream frame-generation runtime: lifecycle, pacing and the per-paint driver.
//!
//! One [`FgManager`] lives in the video renderer (`callback_resources`). It serves the single stream that has frame
//! generation (see `mod.rs`: one at a time) and does nothing for any other; for that stream
//! [`FgManager::prepare`] is called from every video callback's `prepare` and either hands the paint back to the normal
//! path ([`Outcome::Normal`]) or takes it over ([`Outcome::Handled`], the picture then comes from [`FgManager::show_group`]).
//!
//! # Lifecycle
//!
//! ```text
//! Waiting --first frame (size known)--> Creating --library ready--> Active --switched off / stream gone--> (retired)
//!    ^                                     |                          |
//!    +------ size changed ----------------+--------------------------+   (the library is re-created, not resized)
//! ```
//!
//! * While `Waiting` / `Creating` (the library's pipelines take up to ~1.6 s cold) the normal path shows the latest real
//!   frame: never a black tile.
//! * **Re-create instead of resize:** `Viewer::resize` must wait for the GPU to retire all earlier work on the UI
//!   thread; a new `Viewer` is made on a worker with the process-wide in-memory pipeline cache (warm after the first)
//!   while the old one is retired. A size change is rare (a sharer changing resolution); it costs a short stretch of
//!   real frames.
//! * **Retirement:** a `Viewer` must outlive the execution of what it recorded. It is parked in
//!   `retired` and dropped only in a later paint after
//!   `Device::poll(Wait)`. Dropping the manager does the same.
//! * **Every failure falls back:** creation errors, repeated record errors, a non-Vulkan adapter all go through
//!   [`FgManager::fail`]: the request is withdrawn with a reason (`FgStatus::Unavailable`), one log line, the normal path
//!   carries on. Nothing here panics on a GPU failure.
//!
//! # The driver viewport
//!
//! The pacer decides once per present tick. When a stream is shown in several windows, the window that last prepared it
//! is the driver; the others draw the driver's current picture. A different window takes over after 250 ms without the
//! driver (hidden or closed).
//!
//! # Pairs, motion and `t`
//!
//! The pacer names frames by `DecodedFrame::seq`. A decision `(prev, curr, t)` is recorded as: estimate once per pair
//! (library's own search with `SSS_FG_SOURCE=local`, else the sender's motion field matched by exact PTS), then a
//! synthesis at `t`. A pair without motion shows the *older* real frame for that pair (what an unprocessed stream would
//! show at that content time); the pair is retried at the next paint, so motion that arrives late is used from then on.
//! Only real frames are ever shown "as is": generated pictures are never substituted for a real one.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use eframe::egui_wgpu::wgpu;
use super::framegen::{self, Pacer, PacerInputs, PacerMode, UiSource, Viewer};

use super::trace;
use super::gpu::{self, Estimate, Gpu, HalHandles, LibJob, ShowKit, Shaders};
use super::{local_source, ns_since_epoch, vsync_presentation, FgReason, FgStats, FgStatus, DisplayClock, MediaClock};
use crate::decode::frame::{DecodedFrame, Shared};
use crate::decode::FrameSource;
use crate::protocol::motion;

/// Another window takes the driver role after this long without the driver.
const DRIVER_TIMEOUT: Duration = Duration::from_millis(250);
/// A gap this long between paints of the driver (the tile was hidden) starts the pacer over.
const RESUME_GAP: Duration = Duration::from_millis(300);
/// No new real frame for this long: the stream stalled; stop asking for repaints.
const STALL_AFTER: Duration = Duration::from_millis(300);
/// A hidden stream releases its GPU state after this long (re-created when it shows again).
const HIDDEN_RELEASE: Duration = Duration::from_secs(30);
/// Seconds between the stats lines.
const STATS_EVERY: Duration = Duration::from_secs(5);
/// Consecutive failed records before frame generation gives up.
const MAX_ERRORS: u32 = 8;
/// Real frames waiting for their time (beside the decoder's FIFO), the frames of about 70 ms. More than this: the oldest goes to the pacer early. `Why by
/// time:` the stream's clock may run up to 90 ms behind (`media.rs`), which is twice the frames at 120 fps. Never more than 8 pictures in memory.
fn waiting_cap(fps: f64) -> usize {
    ((fps / 15.0).round() as usize).clamp(4, 8)
}

/// Is the display no faster than the stream, so that there is nothing to generate? The two limits keep a display near 1.1 times the stream's rate from
/// flipping between both. The refresh rate is unknown (0) at first: that says nothing, and must not pull in the stricter limit, or a 144 Hz display would
/// never start to generate for a 120 fps stream.
fn too_slow(refresh_hz: f64, fps: f64, was: bool) -> bool {
    refresh_hz > 0.0 && refresh_hz < fps * if was { 1.15 } else { 1.1 }
}
/// Pairs between two measurements of the library's GPU time.
const COST_EVERY: u32 = 120;
/// `SSS_FG_SOURCE=local`: how much a still pixel may change between two DECODED frames, in 8-bit levels. The library's 3.5 is for clean frames. Chosen,
/// not measured: well above a codec's noise on a still element, well below the 20 levels of contrast an element must have.
const LOCAL_UI_THRESHOLD: f32 = 8.0;
/// How often the pacer's report (delay) is read.
const REPORT_EVERY: Duration = Duration::from_millis(500);

pub(in crate::decode) enum Outcome {
    /// Not handled: the normal path draws this stream.
    Normal,
    /// Handled: draw [`FgManager::show_group`].
    Handled,
}

/// What a paint callback hands in.
pub(in crate::decode) struct Prep<'a> {
    pub device: &'a wgpu::Device,
    pub queue: &'a wgpu::Queue,
    pub encoder: &'a mut wgpu::CommandEncoder,
    pub kit: &'a ShowKit,
    pub ctx: &'a egui::Context,
    pub viewport: egui::ViewportId,
    pub now: Instant,
    /// Identity of `encoder` (one per paint of one window).
    pub enc: u64,
}

pub(in crate::decode) fn encoder_id(e: &wgpu::CommandEncoder) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    e.hash(&mut h);
    h.finish()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Show {
    Out,
    Slot(usize),
}

struct Create {
    rx: Receiver<Result<Viewer, framegen::Error>>,
    size: (u32, u32),
    since: Instant,
}

enum Phase {
    Waiting,
    Creating(Create),
    Active(Box<Active>),
}

#[derive(Default)]
struct Counters {
    real_in: u64,
    outs: u64,
    generated: u64,
    missing_pairs: u64,
    errors_total: u64,
}

struct Active {
    viewer: Viewer,
    pacer: Pacer,
    gpu: Gpu,
    /// The pair whose estimate the library holds.
    est: Option<(u64, u64)>,
    last_out_id: u64,
    newest_id: u64,
    newest_at: Instant,
    prev_pts_seen: Option<u64>,
    key: u64,
    disc_seen: i64,
    errors: u32,
    grid_warned: bool,
    media: MediaClock,
    /// Decoded frames that are not due yet.
    waiting: VecDeque<Arc<DecodedFrame>>,
    /// PTS of the last one that went into the ring.
    taken_pts: Option<u64>,
    /// The last pair that had no motion when it was first shown (counted once).
    missed: Option<(u64, u64)>,
    /// ... and whether its newer real frame has been shown: then it stays (going back to a generated frame of the pair would be a step back).
    missed_past: bool,
    /// The display is not faster than the stream.
    too_slow: bool,
    pacer_idle: bool,
    cost: Cost,
}

/// GPU time of the library, from its own timestamps: one estimate and one synthesis measured every [`COST_EVERY`] pairs. It is read at the next
/// pair, before that resets the library's stamps: one interval of the stream later, when the commands have long finished. `Why not always:`
/// the read waits if they have not, so a GPU that is far behind would stall the UI thread at every pair.
#[derive(Default)]
struct Cost {
    pairs: u32,
    pending: bool,
    /// The last few measurements (estimate, synthesis) in ms. `Why a median:` under GPU load a single one can include another program's work.
    last: VecDeque<(f32, f32)>,
    seq: u32,
}

impl Cost {
    fn median(&self) -> Option<(f32, f32)> {
        let mid = |f: fn(&(f32, f32)) -> f32| {
            let mut v: Vec<f32> = self.last.iter().map(f).collect();
            v.sort_unstable_by(f32::total_cmp);
            v.get(v.len() / 2).copied()
        };
        Some((mid(|c| c.0)?, mid(|c| c.1)?))
    }

    /// Called before an estimate is recorded: reads the last measurement; true: measure this one.
    fn next_pair(&mut self, viewer: &mut Viewer) -> bool {
        self.pairs += 1;
        if std::mem::take(&mut self.pending) {
            let t = viewer.read_timings();
            // "project" is the first stage of a synthesis
            if let Some(at) = t.iter().position(|s| s.name == "project") {
                let sum = |s: &[framegen::ViewerTimings]| s.iter().map(|x| x.ms).sum::<f64>() as f32;
                self.last.push_back((sum(&t[..at]), sum(&t[at..])));
                if self.last.len() > 5 {
                    self.last.pop_front();
                }
                self.seq = self.seq.wrapping_add(1);
            }
        }
        self.pairs >= COST_EVERY || self.seq == 0
    }
}

struct Run {
    shared: Weak<Shared>,
    key: usize,
    phase: Phase,
    local: bool,
    driver: Option<(egui::ViewportId, Instant)>,
    last_drive: Option<Instant>,
    last_seen: Instant,
    show: Option<Show>,
    clock: DisplayClock,
    override_hz: Option<f64>,
    c: Counters,
    window: Counters,
    window_at: Instant,
    last_report: Instant,
    delay_ms: f32,
    refresh_hz: f64,
    fake_motion: bool,
    stream_label: u64,
    started: Instant,
}

struct Retired {
    _viewer: Viewer,
    enc: u64,
}

/// The dev dump of shown pictures (`SSS_FG_DUMP`).
struct Dump {
    dir: PathBuf,
    n: u32,
    pending: Vec<PendingDump>,
}

struct PendingDump {
    buf: wgpu::Buffer,
    w: u32,
    h: u32,
    padded: u32,
    name: String,
}

const DUMP_LIMIT: u32 = 120;

/// The dev switches (environment) in one place, so tests can set them without touching the process environment.
#[derive(Clone, Debug)]
pub(in crate::decode) struct Hooks {
    /// `SSS_FG_SOURCE=local`.
    pub local: bool,
    /// `SSS_FG_REFRESH_HZ`.
    pub refresh_hz: Option<f64>,
    /// `SSS_FG_FAKE_MOTION`.
    pub fake_motion: bool,
    /// Not `SSS_FG_UI=off`.
    pub ui: bool,
}

impl Hooks {
    fn from_env() -> Self {
        Hooks {
            local: local_source(),
            refresh_hz: std::env::var("SSS_FG_REFRESH_HZ").ok().and_then(|v| v.parse::<f64>().ok()).filter(|hz| *hz > 1.0),
            fake_motion: std::env::var_os("SSS_FG_FAKE_MOTION").is_some(),
            ui: crate::motion::ui_protection(),
        }
    }

    /// Where the library gets the interface mask ("Whole screen V2") from.
    fn ui_source(&self) -> UiSource {
        match (self.ui, self.local) {
            (false, _) => UiSource::Off,
            (true, true) => UiSource::Search { threshold: LOCAL_UI_THRESHOLD },
            (true, false) => UiSource::Mask,
        }
    }
}

pub(in crate::decode) struct FgManager {
    pub(in crate::decode) hooks: Hooks,
    handles: Option<HalHandles>,
    shaders: Option<Shaders>,
    cache: Option<Arc<gpu::PipelineCache>>,
    run: Option<Run>,
    retired: Vec<Retired>,
    drove_enc: u64,
    dump: Option<Dump>,
    /// Keeps the VkDevice alive until everything above is gone (declared last: dropped last).
    device: Option<wgpu::Device>,
}

// SAFETY: the members that are not `Sync` (the library's `Viewer` and `Pacer`, the creation channel) are only ever
// touched through `&mut self` in `prepare`, on the UI thread, which also owns the paint callbacks; the `&self` paths
// (`show_group`, `active`) read wgpu bind groups and plain fields only. `callback_resources` demands `Send + Sync`.
unsafe impl Sync for FgManager {}

impl Default for FgManager {
    fn default() -> Self {
        let dump = std::env::var_os("SSS_FG_DUMP").map(|d| Dump { dir: PathBuf::from(d), n: 0, pending: Vec::new() });
        Self { hooks: Hooks::from_env(), handles: None, shaders: None, cache: None, run: None, retired: Vec::new(), drove_enc: 0, dump, device: None }
    }
}

fn key_of(source: &FrameSource) -> usize {
    Arc::as_ptr(&source.0) as usize
}

/// What `step` / `drive` decided; acted on once their borrows of the run are over.
enum Step {
    Done(Outcome),
    /// The picture changed size: make a new library.
    Recreate,
    /// Give up with a reason and a log detail.
    Fail(FgReason, String),
    /// The library finished creating (or was discarded): the first/next activation.
    Activate(Result<Viewer, String>, (u32, u32), Instant),
}

impl FgManager {
    /// (real frames in, outputs, generated, record errors) of the current run (tests and logs).
    #[cfg(test)]
    pub(in crate::decode) fn counters(&self) -> Option<(u64, u64, u64, u64)> {
        let r = self.run.as_ref()?;
        Some((r.c.real_in, r.c.outs, r.c.generated, r.c.errors_total))
    }

    /// The pairs that found no motion (tests).
    #[cfg(test)]
    pub(in crate::decode) fn missing_pairs(&self) -> u64 {
        self.run.as_ref().map_or(0, |r| r.c.missing_pairs)
    }

    /// A dev switch turns frame generation on by itself (`SSS_FG_SOURCE=local`, `SSS_FG_FAKE_MOTION`).
    pub(in crate::decode) fn auto(&self) -> bool {
        self.hooks.local || self.hooks.fake_motion
    }

    /// A stream currently has (or is getting) frame generation.
    pub(in crate::decode) fn active(&self) -> bool {
        self.run.is_some() || !self.retired.is_empty()
    }

    /// The picture to draw for `source` when [`prepare`](Self::prepare) handled it.
    pub(in crate::decode) fn show_group(&self, source: &FrameSource) -> Option<&wgpu::BindGroup> {
        let run = self.run.as_ref().filter(|r| r.key == key_of(source))?;
        let Phase::Active(a) = &run.phase else { return None };
        Some(match run.show? {
            Show::Out => &a.gpu.out.show,
            Show::Slot(i) => &a.gpu.slots[i].img.show,
        })
    }

    /// Called from every video callback's `prepare`.
    pub(in crate::decode) fn prepare(&mut self, p: &mut Prep<'_>, source: &FrameSource) -> Outcome {
        self.sweep(p);
        let fg = source.fg();
        if (self.hooks.local || self.hooks.fake_motion) && self.run.is_none() && !fg.wanted() && vsync_presentation() && source.latest().is_some() && !fg.auto_tried() {
            tracing::info!("frame generation: SSS_FG_SOURCE=local, switching it on for the first stream that is painted");
            source.set_frame_generation(true);
        }
        // A run whose stream ended, was switched off, or has not been painted for long ends now, whichever stream's
        // callback this is.
        if let Some(run) = &self.run {
            let alive = run.shared.upgrade().is_some_and(|s| s.fg.wanted());
            let hidden = p.now.saturating_duration_since(run.last_seen) > HIDDEN_RELEASE;
            if !alive || hidden {
                if alive && hidden {
                    tracing::info!("frame generation: the stream has not been painted for {} s; releasing its GPU state", HIDDEN_RELEASE.as_secs());
                    if let Some(s) = run.shared.upgrade() {
                        s.fg.set_status(FgStatus::Starting);
                    }
                }
                self.stop(p);
            }
        }
        match &self.run {
            Some(run) if run.key != key_of(source) => return Outcome::Normal,
            Some(_) => {}
            None => {
                if !fg.wanted() {
                    return Outcome::Normal;
                }
                self.run = Some(Run::new(source, &self.hooks));
            }
        }
        match self.step(p, source) {
            Step::Done(o) => o,
            Step::Recreate => self.recreate(p),
            Step::Fail(why, detail) => self.fail(p, source, why, &detail),
            Step::Activate(r, size, since) => self.activate(p, source, r, size, since),
        }
    }

    fn step(&mut self, p: &mut Prep<'_>, source: &FrameSource) -> Step {
        if !vsync_presentation() {
            return Step::Fail(FgReason::NeedsVsync, "presentation is not Vsync".into());
        }
        if self.handles.is_none() {
            let Some(h) = gpu::hal_handles(p.device) else {
                return Step::Fail(FgReason::NotVulkan, "the graphics adapter is not Vulkan".into());
            };
            self.cache = Some(Arc::new(gpu::PipelineCache::new(&h, p.device.clone())));
            self.handles = Some(h);
            self.device = Some(p.device.clone());
        }
        if self.shaders.is_none() {
            self.shaders = Some(Shaders::new(p.device));
        }
        let run = self.run.as_mut().expect("run exists");
        run.last_seen = p.now;
        match &mut run.phase {
            Phase::Waiting => {
                let Some(frame) = source.latest() else { return Step::Done(Outcome::Normal) };
                let size = (frame.width, frame.height);
                if size.0 < 16 || size.1 < 16 {
                    return Step::Fail(FgReason::TooSmall, "the picture is smaller than 16 pixels".into());
                }
                let h = self.handles.as_ref().expect("set above").clone();
                let rx = gpu::spawn_create(h, p.device.clone(), size.0, size.1, self.cache.clone().expect("set with the handles"), self.hooks.ui_source());
                tracing::info!("frame generation: creating the library for {}x{} (real frames keep showing meanwhile)", size.0, size.1);
                run.phase = Phase::Creating(Create { rx, size, since: p.now });
                Step::Done(Outcome::Normal)
            }
            Phase::Creating(c) => match c.rx.try_recv() {
                Err(TryRecvError::Empty) => Step::Done(Outcome::Normal),
                Err(TryRecvError::Disconnected) => Step::Fail(FgReason::CreateFailed, "the creation thread ended without a result".into()),
                Ok(r) => Step::Activate(r.map_err(|e| e.to_string()), c.size, c.since),
            },
            Phase::Active(_) => self.drive(p, source),
        }
    }

    fn activate(&mut self, p: &mut Prep<'_>, source: &FrameSource, r: Result<Viewer, String>, size: (u32, u32), since: Instant) -> Outcome {
        let fg = source.fg();
        let viewer = match r {
            Ok(v) => v,
            Err(e) => return self.fail(p, source, FgReason::CreateFailed, &format!("cannot create the library: {e}")),
        };
        // The picture may have changed size while the library was being made.
        if source.latest().is_some_and(|f| (f.width, f.height) != size) {
            self.retire(p, viewer);
            if let Some(r) = self.run.as_mut() {
                r.phase = Phase::Waiting;
            }
            return Outcome::Normal;
        }
        let gpu = Gpu::new(p.device, self.shaders.as_ref().expect("set in step"), p.kit, size.0, size.1);
        tracing::info!("frame generation: library ready after {} ms, motion grid {:?}", p.now.duration_since(since).as_millis(), viewer.grid());
        fg.clear_fifo();
        let Some(run) = self.run.as_mut() else { return Outcome::Normal };
        run.phase = Phase::Active(Box::new(Active {
            viewer,
            pacer: Pacer::new(),
            gpu,
            est: None,
            last_out_id: 0,
            newest_id: 0,
            newest_at: p.now,
            prev_pts_seen: None,
            key: key_of(source) as u64,
            disc_seen: fg.discontinuities(),
            errors: 0,
            grid_warned: false,
            media: MediaClock::default(),
            waiting: VecDeque::new(),
            taken_pts: None,
            missed: None,
            missed_past: false,
            too_slow: false,
            pacer_idle: false,
            cost: Cost::default(),
        }));
        run.window_at = p.now;
        run.last_report = p.now;
        fg.set_status(FgStatus::Running);
        // keep the paint loop going until the first real frame has been converted
        p.ctx.request_repaint_after_for(Duration::from_micros(1), p.viewport);
        Outcome::Normal
    }

    fn drive(&mut self, p: &mut Prep<'_>, source: &FrameSource) -> Step {
        let fg = source.fg();
        let now = p.now;
        let FgManager { run, shaders, handles, drove_enc, dump, .. } = self;
        let run = run.as_mut().expect("run exists");
        let handled = |run: &Run| Step::Done(if run.show.is_some() { Outcome::Handled } else { Outcome::Normal });
        // Who drives: the viewport that prepared last, unless another one has been silent.
        if let Some((v, t)) = run.driver
            && v != p.viewport
            && now.saturating_duration_since(t) < DRIVER_TIMEOUT
        {
            return handled(run);
        }
        // Several callbacks of this stream in one paint: the first one drives.
        if *drove_enc == p.enc && run.driver.is_some_and(|(v, _)| v == p.viewport) {
            return handled(run);
        }
        *drove_enc = p.enc;
        if run.driver.is_some_and(|(v, _)| v != p.viewport) {
            run.clock.reset(); // another window: maybe another display
        }
        run.driver = Some((p.viewport, now));
        let Phase::Active(a) = &mut run.phase else { return Step::Done(Outcome::Normal) };
        let sh = shaders.as_ref().expect("set in step");
        let h = handles.as_ref().expect("set in step").clone();

        // The pacer starts over after a pause (the tile was hidden) or a decoder reset: no pair across a gap.
        let resumed = run.last_drive.is_some_and(|t| now.saturating_duration_since(t) > RESUME_GAP);
        let disc = fg.discontinuities();
        if resumed || disc != a.disc_seen {
            a.disc_seen = disc;
            a.pacer.reset();
            a.gpu.forget();
            a.est = None;
            a.newest_id = 0;
            a.prev_pts_seen = None;
            a.waiting.clear();
            a.taken_pts = None;
            a.missed = None;
            run.show = None;
            // After a pause the queue holds the newest frames, the one that woke us among them. `Why not cleared too:` a share that sends less than
            // one frame per RESUME_GAP would lose every frame here.
            if !resumed {
                fg.clear_fifo();
            }
            tracing::debug!("frame generation: pacer restarted ({})", if resumed { "after a pause" } else { "decoder reset" });
        }
        run.last_drive = Some(now);
        run.clock.note(now, run.override_hz);
        run.refresh_hz = run.clock.hz().unwrap_or(0.0);
        // The time this paint stands for, without the jitter of our wake-ups.
        let at = run.clock.time().unwrap_or(now);

        // 1. Pending dev dumps of earlier paints (their encoders were submitted).
        if let Some(d) = dump.as_mut() {
            d.flush(p.device);
        }

        // 2. Real frames, in order, each once, when they are due. `Why one per paint:` the pacer keeps only the newest of the frames it got
        // between two paints; two at once (a clump from the network) would make it skip one, and the pair across the hole has no motion data.
        // Waiting costs nothing: a frame is not needed on screen until one interval after its time.
        let mut new_frames = 0u32;
        let mut fresh: Vec<usize> = Vec::new(); // their ring slots, in order
        let mut passes = p.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("fg passes") });
        while let Some(f) = fg.take_frame() {
            if (f.width, f.height) != a.gpu.size {
                tracing::info!("frame generation: the picture changed size to {}x{}; re-creating the library", f.width, f.height);
                fg.clear_fifo();
                return Step::Recreate;
            }
            if a.media.note(f.pts_us, ns_since_epoch(f.decoded_at)) {
                a.waiting.clear();
                a.taken_pts = None;
                a.pacer.reset();
                a.gpu.forget();
                a.est = None;
                a.newest_id = 0;
                a.prev_pts_seen = None;
            }
            a.newest_at = f.decoded_at;
            run.c.real_in += 1;
            source.note_shown(f.pts_us);
            trace::frame(f.decoded_at, f.pts_us);
            if run.fake_motion
                && let Some(prev) = a.prev_pts_seen
                && f.pts_us > prev
            {
                let mut m = motion::Field::zeroed(f.width as u16, f.height as u16);
                m.prev_delta_us = (f.pts_us - prev).min(u64::from(u32::MAX)) as u32;
                // (and a mask: the top left tile is interface)
                m.ui = Some(motion::ui::UiUpdate { seq: f.seq as u32, tiles: vec![(0, [u32::MAX; motion::ui::TILE])], lost: vec![] });
                fg.inbox().push(f.pts_us, &motion::encode(&m));
            }
            a.prev_pts_seen = Some(f.pts_us);
            a.waiting.push_back(f);
        }
        // A frame is needed from the time of the one before it; one refresh earlier gives the GPU a head start. Not earlier: the ring holds
        // three frames, two of them are on screen until then.
        let lead = (1e9 / run.refresh_hz.max(30.0)) as i64;
        let needed = |before: Option<u64>, a: &Active| before.is_none_or(|pts| pts as i64 * 1000 + a.media.offset_ns() - lead <= ns_since_epoch(at) as i64);
        while !a.waiting.is_empty()
            && (a.too_slow || a.waiting.len() > waiting_cap(a.media.fps()) || (needed(a.taken_pts, a) && (new_frames == 0 || a.waiting.len() > 2)))
        {
            let f = a.waiting.pop_front().expect("just seen");
            a.taken_pts = Some(f.pts_us);
            let slot = a.gpu.convert(p.queue, &mut passes, sh, &f);
            fresh.retain(|s| *s != slot);
            fresh.push(slot);
            a.pacer.on_frame(f.seq, f.pts_us * 1000, a.key, f.width, f.height);
            a.newest_id = f.seq;
            new_frames += 1;
        }
        let Some(newest_slot) = a.gpu.find(a.newest_id) else {
            // (nothing was converted, `passes` is empty)
            // nothing converted yet: the normal path shows the latest frame
            if now.saturating_duration_since(a.newest_at) < STALL_AFTER {
                p.ctx.request_repaint_after_for(Duration::from_micros(1), p.viewport);
            }
            return Step::Done(Outcome::Normal);
        };

        // 3. What to show.
        let calibrating = run.refresh_hz <= 0.0;
        let mut show = Show::Slot(newest_slot);
        let mut new_output;
        let mut kind = JobKind::None;
        let mut pair_slots = (0usize, 0usize);
        let mut t = 0.5f32;
        let mut field: Option<(framegen::Field, Option<Arc<Vec<u32>>>)> = None;
        let mut out_id = 0u64;
        // A display no faster than the stream: the newest frame at once and no delay.
        a.too_slow = too_slow(run.refresh_hz, a.media.fps(), a.too_slow);
        if a.too_slow || calibrating {
            new_output = new_frames > 0;
            a.pacer_idle = true;
        } else {
            if std::mem::take(&mut a.pacer_idle) {
                a.pacer.reset(); // it was given frames meanwhile but never asked: start with the next ones
            }
            let mut inputs = PacerInputs::new(ns_since_epoch(now), run.refresh_hz);
            inputs.mode = PacerMode::Target(0);
            inputs.present_ns = ns_since_epoch(at);
            inputs.media_offset_ns = a.media.offset_ns();
            if let Some((e, s)) = a.cost.median() {
                (inputs.estimate_ms, inputs.synth_ms, inputs.cost_seq) = (Some(e), Some(s), a.cost.seq);
            }
            let d = a.pacer.on_paint(&inputs, a.newest_id, true, false);
            if d.reset {
                a.est = None;
            }
            new_output = d.new_output;
            if let Some(i) = a.gpu.find(d.show_id) {
                show = Show::Slot(i);
            }
            if d.prev_id != 0 && d.curr_id != 0 && d.prev_id != d.curr_id && !d.inert {
                if let (Some(pi), Some(ci)) = (a.gpu.find(d.prev_id), a.gpu.find(d.curr_id)) {
                    let pair = (d.prev_id, d.curr_id);
                    let (prev_pts, curr_pts) = (a.gpu.slots[pi].pts_us, a.gpu.slots[ci].pts_us);
                    pair_slots = (pi, ci);
                    t = d.t.clamp(0.001, 0.999);
                    out_id = d.out_id;
                    if d.out_id != 0 && d.out_id == a.last_out_id && a.est == Some(pair) {
                        show = Show::Out; // the same output again (a repaint): nothing to record
                    } else if a.est == Some(pair) {
                        kind = JobKind::Keep;
                    } else if run.local {
                        kind = JobKind::Local;
                    } else if a.missed == Some(pair) && a.missed_past {
                        // no motion in time for this pair, and its newer frame is on screen
                    } else if let Some((m, ui)) = fg.inbox().lookup(prev_pts, curr_pts) {
                        if (u32::from(m.width), u32::from(m.height)) == a.gpu.size && (m.gw, m.gh) == a.viewer.grid() {
                            field = Some((super::library_field(&m), ui));
                            kind = JobKind::Import;
                        } else {
                            if !a.grid_warned {
                                a.grid_warned = true;
                                tracing::warn!(
                                    "frame generation: motion data is for {}x{} (grid {}x{}), the picture is {}x{} (grid {:?}); real frames for those pairs",
                                    m.width, m.height, m.gw, m.gh, a.gpu.size.0, a.gpu.size.1, a.viewer.grid()
                                );
                            }
                        }
                    }
                    if kind == JobKind::None && show != Show::Out {
                        // No motion for this pair (yet): the nearer of its two real frames, and looked up again at the next paint until
                        // the newer one has been shown. `Why not the older one throughout:` the picture then stands still for the whole
                        // interval and the next pair starts with a jump; this way it steps as it would without frame generation.
                        if a.missed != Some(pair) {
                            a.missed = Some(pair);
                            a.missed_past = false;
                            run.c.missing_pairs += 1;
                        }
                        a.missed_past |= t >= 0.5;
                        show = Show::Slot(if a.missed_past { ci } else { pi });
                    }
                }
            }
        }

        // 4. Record: the touch pass, then the library (rules in `gpu.rs`).
        let search = matches!(a.viewer.ui_source(), UiSource::Search { .. });
        if !search {
            fresh.clear();
        }
        if kind != JobKind::None {
            let estimate = match (&kind, field.as_ref()) {
                (JobKind::Local, _) => Estimate::Local,
                (JobKind::Import, Some((f, ui))) => Estimate::Import(f, ui.as_ref().map(|m| &m[..])),
                _ => Estimate::Keep,
            };
            let job = LibJob { estimate, prev: pair_slots.0, curr: pair_slots.1, t };
            let pair = (a.gpu.slots[job.prev].id, a.gpu.slots[job.curr].id);
            a.gpu.touch(&mut passes, sh);
            let measure = kind != JobKind::Keep && a.cost.next_pair(&mut a.viewer) && a.viewer.set_profiling(true);
            let mut lib = p.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("fg library") });
            let recorded = gpu::record_library(&h, &mut lib, &a.gpu, &mut a.viewer, &fresh, Some(&job));
            p.queue.submit([passes.finish(), lib.finish()]);
            if measure {
                a.viewer.set_profiling(false);
                (a.cost.pairs, a.cost.pending) = (0, recorded.is_ok());
            }
            match recorded {
                Ok(()) => {
                    a.est = Some(pair);
                    a.last_out_id = out_id;
                    a.errors = 0;
                    run.c.generated += 1;
                    show = Show::Out;
                }
                Err(e) => {
                    a.est = None;
                    a.errors += 1;
                    run.c.errors_total += 1;
                    if run.c.errors_total == 1 {
                        tracing::warn!("frame generation: recording failed ({e}); showing real frames (logged once)");
                    }
                    show = Show::Slot(pair_slots.0);
                    new_output = false;
                    if a.errors >= MAX_ERRORS {
                        return Step::Fail(FgReason::GpuError, format!("{MAX_ERRORS} failed records in a row, last: {e}"));
                    }
                }
            }
        } else if !fresh.is_empty() {
            // no picture to make, but the search for the interface must see every real frame
            a.gpu.touch(&mut passes, sh);
            let mut lib = p.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("fg library") });
            if let Err(e) = gpu::record_library(&h, &mut lib, &a.gpu, &mut a.viewer, &fresh, None) {
                tracing::debug!("frame generation: a frame was not searched for the interface: {e}");
            }
            p.queue.submit([passes.finish(), lib.finish()]);
        } else if new_frames > 0 {
            p.queue.submit([passes.finish()]);
        }
        run.show = Some(show);
        match show {
            Show::Out => {
                let (pp, cp) = (a.gpu.slots[pair_slots.0].pts_us as f64, a.gpu.slots[pair_slots.1].pts_us as f64);
                trace::paint((pp + f64::from(t) * (cp - pp)) as i64, true);
            }
            Show::Slot(i) => trace::paint(a.gpu.slots[i].pts_us as i64, false),
        }
        if new_output {
            run.c.outs += 1;
            source.note_presented();
        }

        // 5. Dev dump of what is shown (before the render pass reads it).
        if let Some(dmp) = dump.as_mut()
            && (new_output || new_frames > 0)
            && dmp.n < DUMP_LIMIT
        {
            let (img, name) = match show {
                Show::Out => (&a.gpu.out, format!("g-p{}-c{}", a.est.map_or(0, |e| e.0), a.est.map_or(0, |e| e.1))),
                Show::Slot(i) => (&a.gpu.slots[i].img, format!("r-id{}", a.gpu.slots[i].id)),
            };
            dmp.record(p.device, p.encoder, &img.tex, a.gpu.size, name);
        }

        // 6. Repaint at the next vblank while the stream runs; stop when it stalls.
        if now.saturating_duration_since(a.newest_at) <= STALL_AFTER {
            p.ctx.request_repaint_after_for(Duration::from_micros(1), p.viewport);
        }

        // 7. Delay for the audio, status and the stats line.
        if now.saturating_duration_since(run.last_report) >= REPORT_EVERY && run.refresh_hz > 0.0 {
            let inputs = PacerInputs::new(ns_since_epoch(now), run.refresh_hz);
            let r = a.pacer.status(&inputs);
            // What frame generation really adds between decoder and screen, not just the pacer's target. Measured in the rig
            // (release, 60 fps stream, 120 and 240 Hz, wayland frame callbacks): decoded -> paint is the target plus about half
            // a refresh (the paint grid), and the paint loop runs at every vblank, so the Vsync queue stays full: paint -> screen
            // is about 1.9 refreshes, one more than the normal path, which paints only when a frame is new into an empty queue.
            // So: target + 0.5 refresh + 1 refresh. A display no faster than the stream has no target, but keeps the queue.
            let (hold, grid) = if r.generating && !a.too_slow { (a.media.delay_ms(), 0.5) } else { (0.0, 0.0) };
            run.delay_ms = hold + ((1.0 + grid) * 1000.0 / run.refresh_hz) as f32;
            fg.set_target_delay_us((run.delay_ms * 1000.0) as i64);
            run.last_report = now;
        }
        if now.saturating_duration_since(run.window_at) >= STATS_EVERY {
            let secs = now.saturating_duration_since(run.window_at).as_secs_f32().max(0.001);
            let w = &run.window;
            let inbox = fg.inbox().stats();
            let stats = FgStats {
                real_in_fps: (run.c.real_in - w.real_in) as f32 / secs,
                out_fps: (run.c.outs - w.outs) as f32 / secs,
                generated_fps: (run.c.generated - w.generated) as f32 / secs,
                refresh_hz: run.refresh_hz as f32,
                delay_ms: run.delay_ms,
                pairs_matched: inbox.matched,
                pairs_missing: run.c.missing_pairs,
                estimate_ms: a.cost.median().map(|c| c.0),
                synth_ms: a.cost.median().map(|c| c.1),
            };
            tracing::info!(
                "framegen viewer stream {}: real in {:.1}/s, out {:.1}/s ({:.1}/s generated), refresh {:.1} Hz, mode {}, pairs {} matched / {} without motion, \
                 packets {} ({} bad), delay {:.1} ms, gpu {:.2} ms per pair + {:.2} ms per output, fifo dropped {}, errors {}",
                run.stream_label,
                stats.real_in_fps,
                stats.out_fps,
                stats.generated_fps,
                stats.refresh_hz,
                if run.local { "local search" } else { "sender motion" },
                stats.pairs_matched,
                stats.pairs_missing,
                inbox.pushed,
                inbox.rejected,
                stats.delay_ms,
                stats.estimate_ms.unwrap_or(-1.0),
                stats.synth_ms.unwrap_or(-1.0),
                fg.fifo_dropped(),
                run.c.errors_total,
            );
            fg.set_stats(stats);
            run.window = Counters {
                real_in: run.c.real_in,
                outs: run.c.outs,
                generated: run.c.generated,
                missing_pairs: run.c.missing_pairs,
                errors_total: run.c.errors_total,
            };
            run.window_at = now;
        }
        Step::Done(Outcome::Handled)
    }

    /// Replaces the library after a size change (see the module docs).
    fn recreate(&mut self, p: &mut Prep<'_>) -> Outcome {
        let Some(run) = self.run.as_mut() else { return Outcome::Normal };
        let old = std::mem::replace(&mut run.phase, Phase::Waiting);
        run.show = None;
        if let Phase::Active(a) = old {
            let Active { viewer, .. } = *a;
            self.retire(p, viewer);
        }
        Outcome::Normal
    }

    fn retire(&mut self, p: &Prep<'_>, viewer: Viewer) {
        self.retired.push(Retired { _viewer: viewer, enc: p.enc });
    }

    /// Ends the current run (the stream was switched off or is gone). The library is retired, not dropped at once.
    fn stop(&mut self, p: &Prep<'_>) {
        if let Some(run) = self.run.take() {
            if let Phase::Active(a) = run.phase {
                let Active { viewer, .. } = *a;
                self.retire(p, viewer);
            }
            tracing::info!(
                "frame generation stopped after {:.1} s ({} real frames in, {} outputs, {} generated)",
                p.now.saturating_duration_since(run.started).as_secs_f32(),
                run.c.real_in,
                run.c.outs,
                run.c.generated
            );
        }
    }

    /// Gives up for this stream: the request is withdrawn with `why`, one log line, the normal path carries on.
    fn fail(&mut self, p: &Prep<'_>, source: &FrameSource, why: FgReason, detail: &str) -> Outcome {
        tracing::warn!("frame generation unavailable ({}): {detail}", why.text());
        source.fg().fail(why);
        self.stop(p);
        Outcome::Normal
    }

    /// Drops retired libraries whose encoders have been submitted (a later paint than the one that retired them).
    fn sweep(&mut self, p: &Prep<'_>) {
        if self.retired.iter().any(|r| r.enc != p.enc) {
            let _ = p.device.poll(wgpu::PollType::wait_indefinitely());
            self.retired.retain(|r| r.enc == p.enc);
        }
    }
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum JobKind {
    None,
    Keep,
    Local,
    Import,
}

impl Drop for FgManager {
    fn drop(&mut self) {
        // The retirement rule: everything recorded through a library has finished before it is destroyed.
        if let Some(d) = &self.device {
            let _ = d.poll(wgpu::PollType::wait_indefinitely());
        }
        self.run = None;
        self.retired.clear();
    }
}

impl Run {
    fn new(source: &FrameSource, hooks: &Hooks) -> Self {
        let now = Instant::now();
        Run {
            shared: source.shared_weak(),
            key: key_of(source),
            phase: Phase::Waiting,
            // SSS_FG_FAKE_MOTION wins: it exists to run the sender-motion path (import, pairing) without a sender
            local: hooks.local && !hooks.fake_motion,
            driver: None,
            last_drive: None,
            last_seen: now,
            show: None,
            clock: DisplayClock::new(),
            override_hz: hooks.refresh_hz,
            c: Counters::default(),
            window: Counters::default(),
            window_at: now,
            last_report: now,
            delay_ms: 0.0,
            refresh_hz: 0.0,
            fake_motion: hooks.fake_motion,
            stream_label: source.0.timing_stream(),
            started: now,
        }
    }
}

impl Dump {
    /// Writes the pictures of earlier paints.
    fn flush(&mut self, device: &wgpu::Device) {
        if self.pending.is_empty() {
            return;
        }
        for d in &self.pending {
            d.buf.slice(..).map_async(wgpu::MapMode::Read, |_| {});
        }
        let _ = device.poll(wgpu::PollType::wait_indefinitely());
        let _ = std::fs::create_dir_all(&self.dir);
        for d in self.pending.drain(..) {
            let data = d.buf.slice(..).get_mapped_range();
            let mut ppm = format!("P6\n{} {}\n255\n", d.w, d.h).into_bytes();
            for y in 0..d.h as usize {
                let row = &data[y * d.padded as usize..y * d.padded as usize + d.w as usize * 4];
                for px in row.chunks_exact(4) {
                    ppm.extend_from_slice(&px[..3]);
                }
            }
            drop(data);
            let _ = std::fs::write(self.dir.join(format!("{}.ppm", d.name)), ppm);
        }
    }

    fn record(&mut self, device: &wgpu::Device, encoder: &mut wgpu::CommandEncoder, tex: &wgpu::Texture, size: (u32, u32), name: String) {
        let padded = (size.0 * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fg dump"),
            size: u64::from(padded) * u64::from(size.1),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo { texture: tex, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
            wgpu::TexelCopyBufferInfo { buffer: &buf, layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(padded), rows_per_image: Some(size.1) } },
            wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
        );
        self.pending.push(PendingDump { buf, w: size.0, h: size.1, padded, name: format!("{:04}-{name}", self.n) });
        self.n += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_display_must_be_a_tenth_faster_than_the_stream() {
        // 120 fps: a 120 Hz display has nothing to show between the frames, 144 Hz has, also when the rate was not known at first
        assert!(too_slow(120.0, 120.0, false));
        assert!(!too_slow(0.0, 120.0, false));
        assert!(!too_slow(143.9, 120.1, false) && !too_slow(143.9, 120.1, true));
        // around the limit it keeps what it had
        assert!(too_slow(134.0, 120.0, true) && !too_slow(134.0, 120.0, false));
        assert!(!too_slow(120.0, 60.0, true) && too_slow(60.0, 60.0, true));
        assert_eq!([0.0, 30.0, 60.0, 120.0, 500.0].map(waiting_cap), [4, 4, 4, 8, 8]);
    }
}
