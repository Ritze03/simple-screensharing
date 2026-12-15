//! The C ABI of `csrc/fgc.h`.
use std::os::raw::{c_char, c_int, c_void};

#[repr(C)]
pub(crate) struct Fgc {
    _p: [u8; 0],
}
#[repr(C)]
pub(crate) struct FgcPacer {
    _p: [u8; 0],
}

#[repr(C)]
pub(crate) struct FgcVk {
    pub get_device_proc_addr: *const c_void,
    pub get_phys_mem_props: *const c_void,
    pub get_phys_format_props: *const c_void,
    pub get_phys_props2: *const c_void,
    pub physical_device: u64,
    pub device: u64,
    pub pipeline_cache: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct FgcFrame {
    pub view: u64,
    pub chroma: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct FgcPacerInputs {
    pub now_ns: u64,
    pub present_ns: u64,
    pub mode: u32,
    pub multiplier: i32,
    pub target_fps: i32,
    pub refresh_hz: f64,
    pub cost_guard: i32,
    pub estimate_ms: f32,
    pub synth_ms: f32,
    pub cost_seq: u32,
    pub renderer_ok: i32,
    pub frame_gen: i32,
    pub pause_at_refresh: i32,
    pub can_exceed_refresh: i32,
    pub media_offset_ns: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct FgcDecision {
    pub newest_id: u64,
    pub prev_id: u64,
    pub curr_id: u64,
    pub out_id: u64,
    pub show_id: u64,
    pub t: f32,
    pub t0: f32,
    pub t1: f32,
    pub inert: i32,
    pub reset: i32,
    pub repaint_next: i32,
    pub new_output: i32,
    pub skip: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct FgcReport {
    pub game_fps: f32,
    pub presented_fps: f32,
    pub effective_multiplier: f32,
    pub delay_ms: f32,
    pub reason: i32,
    pub fg_active: i32,
    pub generating: i32,
    pub steady_multiplier: f32,
    pub history_frames: i32,
}

unsafe extern "C" {
    pub(crate) fn fgc_create(vk: *const FgcVk, w: u32, h: u32, view_format: u32, ui: c_int, ui_threshold: f32, err: *mut c_char, err_cap: usize) -> *mut Fgc;
    pub(crate) fn fgc_destroy(h: *mut Fgc);
    pub(crate) fn fgc_resize(h: *mut Fgc, w: u32, hh: u32, view_format: u32) -> c_int;
    pub(crate) fn fgc_begin_frame(h: *mut Fgc);
    pub(crate) fn fgc_estimate_local(h: *mut Fgc, cb: u64, prev: FgcFrame, curr: FgcFrame) -> c_int;
    pub(crate) fn fgc_estimate_export(h: *mut Fgc, cb: u64, prev: FgcFrame, curr: FgcFrame, dst: u64, off: u64, only: c_int) -> c_int;
    pub(crate) fn fgc_estimate_import(h: *mut Fgc, cb: u64, prev: FgcFrame, curr: FgcFrame, src: u64, off: u64) -> c_int;
    pub(crate) fn fgc_synth(h: *mut Fgc, cb: u64, prev: FgcFrame, curr: FgcFrame, out: FgcFrame, t: f32) -> c_int;
    pub(crate) fn fgc_field_layout(h: *const Fgc, gw: *mut u32, gh: *mut u32, bytes: *mut u64) -> c_int;
    pub(crate) fn fgc_ui_plane_bytes(h: *const Fgc) -> u64;
    pub(crate) fn fgc_ui_observe(h: *mut Fgc, cb: u64, frame: FgcFrame) -> c_int;
    pub(crate) fn fgc_ui_export(h: *mut Fgc, cb: u64, frame: FgcFrame, dst: u64) -> c_int;
    pub(crate) fn fgc_ui_import(h: *mut Fgc, cb: u64, frame: FgcFrame, other: FgcFrame, src: u64, rim_threshold: f32) -> c_int;
    pub(crate) fn fgc_ui_forget(h: *mut Fgc, frame: FgcFrame);
    pub(crate) fn fgc_set_profiling(h: *mut Fgc, on: c_int) -> c_int;
    pub(crate) fn fgc_read_timings(h: *mut Fgc, cap: usize, names: *mut [c_char; 32], ticks: *mut u64) -> usize;

    pub(crate) fn fgc_pacer_new() -> *mut FgcPacer;
    pub(crate) fn fgc_pacer_free(p: *mut FgcPacer);
    pub(crate) fn fgc_pacer_reset(p: *mut FgcPacer);
    pub(crate) fn fgc_pacer_discontinuity(p: *mut FgcPacer);
    pub(crate) fn fgc_pacer_on_arrival(p: *mut FgcPacer, id: u64, t_ns: u64, key: u64, w: u32, h: u32, fmt: u32);
    pub(crate) fn fgc_pacer_on_frame(p: *mut FgcPacer, id: u64, pts_ns: u64, key: u64, w: u32, h: u32, fmt: u32) -> c_int;
    pub(crate) fn fgc_pacer_on_paint(p: *mut FgcPacer, i: *const FgcPacerInputs, newest: u64, tick: c_int, skippable: c_int, out: *mut FgcDecision);
    pub(crate) fn fgc_pacer_status(p: *mut FgcPacer, i: *const FgcPacerInputs, now: u64, out: *mut FgcReport);
    pub(crate) fn fgc_pacer_history_depth(p: *const FgcPacer) -> c_int;
    pub(crate) fn fgc_pacer_extra_timer(p: *const FgcPacer) -> c_int;
    pub(crate) fn fgc_pacer_output_ms(p: *const FgcPacer) -> f64;
}
