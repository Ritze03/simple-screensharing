// C ABI between the Rust crate and the vendored frame-gen library (third_party/frame-gen-ritz). Everything here is a thin shim: no Vulkan
// call is made by it except through the function pointers it is given (libvulkan is never linked).
#pragma once
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct fgc fgc;
typedef struct fgc_pacer fgc_pacer;

// What the library needs from the host's device. All pointers are the device's / instance's real entry points (void* here so that the
// Rust side needs no Vulkan header).
typedef struct fgc_vk {
    const void* get_device_proc_addr;           // PFN_vkGetDeviceProcAddr
    const void* get_phys_mem_props;             // PFN_vkGetPhysicalDeviceMemoryProperties
    const void* get_phys_format_props;          // PFN_vkGetPhysicalDeviceFormatProperties (may be null)
    const void* get_phys_props2;                // PFN_vkGetPhysicalDeviceProperties2 (may be null)
    uint64_t physical_device;                   // VkPhysicalDevice
    uint64_t device;                            // VkDevice
    uint64_t pipeline_cache;                    // VkPipelineCache (may be 0)
} fgc_vk;

// The fixed preset: V3.5 Hybrid, Fluidity blend, Performance (flowScale 4), no sub-pixel, no guard, HUD bonus 2.5.
// ui: 0 = no UI protection, 1 = "Whole screen V2": CrosshairV2 over the whole frame (ui_threshold = the stillness threshold in 8-bit levels, <= 0 = the library's).
// view_format: VK_FORMAT_R8G8B8A8_UNORM (viewer; Rgba8) or VK_FORMAT_R8_UNORM (sender; Nv12, the Y plane view). Returns null and writes a
// message to err on failure.
fgc* fgc_create(const fgc_vk* vk, uint32_t width, uint32_t height, uint32_t view_format, int ui, float ui_threshold, char* err, size_t err_cap);
void fgc_destroy(fgc*);
// 1 = ok. Same retire rule as the library: every earlier record must have retired.
int fgc_resize(fgc*, uint32_t width, uint32_t height, uint32_t view_format);
void fgc_begin_frame(fgc*);

typedef struct fgc_frame { uint64_t view; uint64_t chroma; } fgc_frame;   // VkImageView, VkImageView (Nv12 only)

int fgc_estimate_local(fgc*, uint64_t cb, fgc_frame prev, fgc_frame curr);
int fgc_estimate_export(fgc*, uint64_t cb, fgc_frame prev, fgc_frame curr, uint64_t dst_buffer, uint64_t dst_offset, int estimate_only);
int fgc_estimate_import(fgc*, uint64_t cb, fgc_frame prev, fgc_frame curr, uint64_t src_buffer, uint64_t src_offset);
int fgc_synth(fgc*, uint64_t cb, fgc_frame prev, fgc_frame curr, fgc_frame out, float t);
// 1 = ok; the field's grid and size in bytes (see framegen.h MotionFieldLayout).
int fgc_field_layout(const fgc*, uint32_t* gw, uint32_t* gh, uint64_t* bytes);

// ---- Whole screen V2 (framegen.h, recordObserve and the "ritz addition" below it); only with ui = 1 ----
uint64_t fgc_ui_plane_bytes(const fgc*);
int fgc_ui_observe(fgc*, uint64_t cb, fgc_frame frame);                                        // detect here: once per new real frame, in order
int fgc_ui_export(fgc*, uint64_t cb, fgc_frame frame, uint64_t dst_buffer);                    // ... and write the bit plane (no mask here)
int fgc_ui_import(fgc*, uint64_t cb, fgc_frame frame, fgc_frame other, uint64_t src_buffer, float rim_threshold);
void fgc_ui_forget(fgc*, fgc_frame frame);

int fgc_set_profiling(fgc*, int on);
// Fills up to `cap` entries of names (NUL-terminated copies, 32 bytes each) and ticks; returns the count (0 = none read).
size_t fgc_read_timings(fgc*, size_t cap, char (*names)[32], uint64_t* ticks);

// ---- pacing (pacing.h, Priority::Smoothness) ----
typedef struct fgc_pacer_inputs {
    uint64_t now_ns;
    uint64_t present_ns;        // V: the time this paint's image is shown (0 = now)
    uint32_t mode;              // 0 = Fixed (multiplier), 1 = Target (target_fps; 0 = the display's refresh)
    int32_t multiplier;
    int32_t target_fps;
    double refresh_hz;
    int32_t cost_guard;         // bool
    float estimate_ms;          // < 0 = n/a
    float synth_ms;             // < 0 = n/a
    uint32_t cost_seq;
    int32_t renderer_ok;        // bool
    int32_t frame_gen;          // bool: false = one output per real frame (pass-through)
    int32_t pause_at_refresh;   // bool: cap the output at the refresh
    int32_t can_exceed_refresh; // bool
    int64_t media_offset_ns;    // after fgc_pacer_on_frame: PTS p is shown at V = media_offset_ns + p
} fgc_pacer_inputs;

typedef struct fgc_decision {
    uint64_t newest_id, prev_id, curr_id, out_id, show_id;
    float t, t0, t1;
    int32_t inert, reset, repaint_next, new_output, skip;
} fgc_decision;

typedef struct fgc_report {
    float game_fps, presented_fps, effective_multiplier, delay_ms;
    int32_t reason;             // framegen::pacing::Reason
    int32_t fg_active, generating;
    float steady_multiplier;
    int32_t history_frames;
} fgc_report;

fgc_pacer* fgc_pacer_new(void);
void fgc_pacer_free(fgc_pacer*);
void fgc_pacer_reset(fgc_pacer*);
void fgc_pacer_discontinuity(fgc_pacer*);
void fgc_pacer_on_arrival(fgc_pacer*, uint64_t frame_id, uint64_t t_ns, uint64_t stream_key, uint32_t w, uint32_t h, uint32_t format);
// Timestamp mode (instead of on_arrival): the frame's PTS on any clock. 0 = full, announce it again later.
int fgc_pacer_on_frame(fgc_pacer*, uint64_t frame_id, uint64_t pts_ns, uint64_t stream_key, uint32_t w, uint32_t h, uint32_t format);
void fgc_pacer_on_paint(fgc_pacer*, const fgc_pacer_inputs*, uint64_t newest_id, int present_tick, int skippable, fgc_decision* out);
void fgc_pacer_status(fgc_pacer*, const fgc_pacer_inputs*, uint64_t now_ns, fgc_report* out);
int fgc_pacer_history_depth(const fgc_pacer*);
int fgc_pacer_extra_timer(const fgc_pacer*);
double fgc_pacer_output_ms(const fgc_pacer*);

#ifdef __cplusplus
}
#endif
