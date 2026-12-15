use crate::ffi::*;

/// What the pacer is asked to do each paint.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PacerMode {
    /// A fixed multiplier (2..=8) of the stream's frame rate, never faster than the display.
    Fixed(i32),
    /// A target output rate (0 = the display's refresh), never faster than the display unless `can_exceed_refresh`.
    Target(i32),
}

/// Everything read fresh at each paint ([`Pacer::on_paint`]) and status request. Times are nanoseconds on one monotonic clock of the caller's.
#[derive(Clone, Copy, Debug)]
pub struct PacerInputs {
    pub now_ns: u64,
    /// The time this paint's image is shown (0 = `now_ns`).
    pub present_ns: u64,
    pub mode: PacerMode,
    pub refresh_hz: f64,
    /// Cap the output at the display's refresh (default true). The viewer needs Vsync presentation, so keep it true.
    pub pause_at_refresh: bool,
    pub can_exceed_refresh: bool,
    /// "Limit to GPU speed": the pacer lowers the output rate when the measured costs would exceed a quarter of the stream's frame interval.
    pub cost_guard: bool,
    /// The last measured GPU cost of one estimate / one synthesis, ms (None = not measured), and a counter that changes with every measurement.
    pub estimate_ms: Option<f32>,
    pub synth_ms: Option<f32>,
    pub cost_seq: u32,
    /// The renderer works (false: the pacer passes every real frame through).
    pub renderer_ok: bool,
    /// With [`Pacer::on_frame`]: PTS `p` is shown at `present_ns = media_offset_ns + p`.
    pub media_offset_ns: i64,
}

impl PacerInputs {
    pub fn new(now_ns: u64, refresh_hz: f64) -> Self {
        PacerInputs {
            now_ns,
            present_ns: 0,
            mode: PacerMode::Target(0),
            refresh_hz,
            pause_at_refresh: true,
            can_exceed_refresh: false,
            cost_guard: true,
            estimate_ms: None,
            synth_ms: None,
            cost_seq: 0,
            renderer_ok: true,
            media_offset_ns: 0,
        }
    }
    fn raw(&self) -> FgcPacerInputs {
        let (mode, multiplier, target_fps) = match self.mode {
            PacerMode::Fixed(n) => (0, n, 0),
            PacerMode::Target(f) => (1, 2, f),
        };
        FgcPacerInputs {
            now_ns: self.now_ns,
            present_ns: self.present_ns,
            mode,
            multiplier,
            target_fps,
            refresh_hz: self.refresh_hz,
            cost_guard: self.cost_guard as i32,
            estimate_ms: self.estimate_ms.unwrap_or(-1.0),
            synth_ms: self.synth_ms.unwrap_or(-1.0),
            cost_seq: self.cost_seq,
            renderer_ok: self.renderer_ok as i32,
            frame_gen: 1,
            pause_at_refresh: self.pause_at_refresh as i32,
            can_exceed_refresh: self.can_exceed_refresh as i32,
            media_offset_ns: self.media_offset_ns,
        }
    }
}

/// What to do for one paint. Frame ids are the caller's own (any non-zero identity of a real frame; 0 = none).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Decision {
    /// The newest real frame.
    pub newest_id: u64,
    /// `prev_id != 0`: synthesise (`prev_id`, `curr_id`) at `t` (a plain synthesis: `t0 == t1`). `prev_id == 0`: show real frame `show_id` as it is.
    pub prev_id: u64,
    pub curr_id: u64,
    pub out_id: u64,
    pub t: f32,
    pub show_id: u64,
    /// The renderer does nothing at all this paint (a pass-through).
    pub inert: bool,
    /// Forget the previous real frames BEFORE this paint (a discontinuity: a size change, a long gap, a new stream).
    pub reset: bool,
    /// Another output is due: paint again at the next present tick.
    pub repaint_next: bool,
    /// This paint presents a new output frame.
    pub new_output: bool,
    /// A cadence-skip tick: nothing to paint, the display keeps the last buffer.
    pub skip: bool,
}

/// The pacer's status for a log line / HUD.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Report {
    pub game_fps: f32,
    pub presented_fps: f32,
    pub effective_multiplier: f32,
    pub delay_ms: f32,
    /// `framegen::pacing::Reason` as a number (0 Normal, 1 Off, 2 WarmingUp, 3 CostGuard, 4 GameTooFast, 5 GameStalled, 6 RendererUnavailable).
    pub reason: i32,
    pub generating: bool,
    pub steady_multiplier: f32,
    /// How many real frames (prev/curr and older) the caller must keep addressable by id.
    pub history_frames: i32,
}

/// The library's pacer (`pacing.h`) at Priority::Smoothness: arrival timestamps in, `(prev, curr, t)` decisions out, one per present tick.
///
/// Rules: call [`on_arrival`](Pacer::on_arrival) for every real frame when it becomes available (decode finished; `t_ns` is that moment), and
/// [`on_paint`](Pacer::on_paint) once per present tick with the id of the newest real frame. Not thread-safe (`Send`, not `Sync`).
pub struct Pacer {
    p: *mut FgcPacer,
}

unsafe impl Send for Pacer {}

impl Pacer {
    pub fn new() -> Pacer {
        // (a failed ~1 kB allocation gives a null pacer: every call below is a no-op on it, nothing panics)
        Pacer { p: unsafe { fgc_pacer_new() } }
    }
    /// Forget everything (a new stream, the switch toggled).
    pub fn reset(&mut self) {
        unsafe { fgc_pacer_reset(self.p) }
    }
    /// The real frames cannot take part right now (a decoder reset, a hidden window): the older real frames are not used for the next pair.
    pub fn discontinuity(&mut self) {
        unsafe { fgc_pacer_discontinuity(self.p) }
    }
    /// A real frame became available. `stream_key` identifies the stream (a different key or `width` / `height` is a reset); `frame_id != 0`.
    pub fn on_arrival(&mut self, frame_id: u64, t_ns: u64, stream_key: u64, width: u32, height: u32) {
        unsafe { fgc_pacer_on_arrival(self.p, frame_id, t_ns, stream_key, width, height, 0) }
    }
    /// A real frame by its PTS, the other way to announce frames: the caller owns the delay (`PacerInputs::media_offset_ns`), so the pacer's
    /// report has none. Not together with [`on_arrival`](Pacer::on_arrival). False: eight frames are waiting, announce it again later.
    pub fn on_frame(&mut self, frame_id: u64, pts_ns: u64, stream_key: u64, width: u32, height: u32) -> bool {
        unsafe { fgc_pacer_on_frame(self.p, frame_id, pts_ns, stream_key, width, height, 0) != 0 }
    }
    /// One paint (present tick). `newest_id`: the real frame the caller would show unprocessed. `skippable`: only frame generation asked for this paint.
    pub fn on_paint(&mut self, inputs: &PacerInputs, newest_id: u64, present_tick: bool, skippable: bool) -> Decision {
        let i = inputs.raw();
        let mut d = FgcDecision::default();
        unsafe { fgc_pacer_on_paint(self.p, &i, newest_id, present_tick as i32, skippable as i32, &mut d) };
        Decision {
            newest_id: d.newest_id,
            prev_id: d.prev_id,
            curr_id: d.curr_id,
            out_id: d.out_id,
            t: d.t,
            show_id: d.show_id,
            inert: d.inert != 0,
            reset: d.reset != 0,
            repaint_next: d.repaint_next != 0,
            new_output: d.new_output != 0,
            skip: d.skip != 0,
        }
    }
    /// Status (resets the presented-frames window: call it only when it is going to be published, about every 250 ms or slower).
    pub fn status(&mut self, inputs: &PacerInputs) -> Report {
        let i = inputs.raw();
        let mut r = FgcReport::default();
        unsafe { fgc_pacer_status(self.p, &i, inputs.now_ns, &mut r) };
        Report {
            game_fps: r.game_fps,
            presented_fps: r.presented_fps,
            effective_multiplier: r.effective_multiplier,
            delay_ms: r.delay_ms,
            reason: r.reason,
            generating: r.generating != 0,
            steady_multiplier: r.steady_multiplier,
            history_frames: r.history_frames,
        }
    }
    /// Real frames to keep addressable by id.
    pub fn history_depth(&self) -> usize {
        unsafe { fgc_pacer_history_depth(self.p).max(3) as usize }
    }
    /// The pacer wants its own output timer (only with `pause_at_refresh == false`).
    pub fn extra_timer(&self) -> bool {
        unsafe { fgc_pacer_extra_timer(self.p) != 0 }
    }
    /// The effective output interval in ms (0 when not generating).
    pub fn output_ms(&self) -> f64 {
        unsafe { fgc_pacer_output_ms(self.p) }
    }
}

impl Default for Pacer {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Pacer {
    fn drop(&mut self) {
        unsafe { fgc_pacer_free(self.p) }
    }
}
