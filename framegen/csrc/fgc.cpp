#include "fgc.h"

#include <climits>
#include <cstdio>
#include <cstring>
#include <new>
#include <vulkan/vulkan.h>

#include "framegen.h"
#include "pacing.h"

using namespace framegen;

struct fgc {
    Interpolator in;
    InitInfo ii;
};

static Settings preset(int ui, float ui_threshold) {
    Settings s;
    s.motionVersion = MotionVersion::V3;
    s.v3Motion = kV3MotionV35;
    s.v3Blend = kV3BlendFluidity;
    s.flowScale = 4;       // Performance
    s.hudBonus = 2.5f;     // static HUD protection "Strong" (the gamescope host maps Strong to 2.5; the library default is 1.0)
    s.subpixel = false;
    s.v3Guard = V3Guard::Off;
    s.uiProtection = ui ? UiProtection::CrosshairV2 : UiProtection::Off;
    if (ui) {
        s.uiBoxWidth = s.uiBoxHeight = 16384;   // clamped to the frame: everything on screen is a candidate
        if (ui_threshold > 0.0f) s.uiStillThreshold = ui_threshold;
    }
    s.v3ColourWindow = false;
    s.v3DetailSplit = false;
    return s;
}

static void put(char* err, size_t cap, const char* msg) {
    if (err && cap) snprintf(err, cap, "%s", msg ? msg : "unknown error");
}
static Frame fr(fgc_frame f) { return Frame((VkImageView)f.view, (VkImageView)f.chroma); }

extern "C" {

fgc* fgc_create(const fgc_vk* vk, uint32_t width, uint32_t height, uint32_t view_format, int ui, float ui_threshold, char* err, size_t err_cap) {
    if (!vk || !vk->get_device_proc_addr || !vk->get_phys_mem_props || !vk->device || !vk->physical_device) { put(err, err_cap, "incomplete Vulkan function table"); return nullptr; }
    fgc* h = new (std::nothrow) fgc();
    if (!h) { put(err, err_cap, "out of memory"); return nullptr; }
    InitInfo& ii = h->ii;
    ii.phys = (VkPhysicalDevice)vk->physical_device;
    ii.device = (VkDevice)vk->device;
    ii.gdpa = (PFN_vkGetDeviceProcAddr)vk->get_device_proc_addr;
    ii.getMemProps = (PFN_vkGetPhysicalDeviceMemoryProperties)vk->get_phys_mem_props;
    ii.getFormatProps = (PFN_vkGetPhysicalDeviceFormatProperties)vk->get_phys_format_props;
    ii.getProps2 = (PFN_vkGetPhysicalDeviceProperties2)vk->get_phys_props2;
    ii.pipelineCache = (VkPipelineCache)vk->pipeline_cache;
    ii.width = width;
    ii.height = height;
    ii.viewFormat = (VkFormat)view_format;
    ii.settings = preset(ui, ui_threshold);
    bool ok = false;
    try { ok = h->in.init(ii); } catch (...) { ok = false; }
    if (!ok) {
        put(err, err_cap, h->in.initError());
        delete h;
        return nullptr;
    }
    h->in.setUiExplicit();   // a pair nobody gave masks for runs unprotected; the library never searches on its own
    return h;
}

void fgc_destroy(fgc* h) {
    if (!h) return;
    try { h->in.destroy(); } catch (...) {}
    delete h;
}

int fgc_resize(fgc* h, uint32_t w, uint32_t hh, uint32_t view_format) {
    if (!h) return 0;
    try { return h->in.resize(w, hh, (VkFormat)view_format) ? 1 : 0; } catch (...) { return 0; }
}

void fgc_begin_frame(fgc* h) { if (h) h->in.beginFrame(); }

int fgc_estimate_local(fgc* h, uint64_t cb, fgc_frame prev, fgc_frame curr) {
    if (!h) return 0;
    try { return h->in.recordEstimate((VkCommandBuffer)cb, fr(prev), fr(curr)) ? 1 : 0; } catch (...) { return 0; }
}
int fgc_estimate_export(fgc* h, uint64_t cb, fgc_frame prev, fgc_frame curr, uint64_t dst, uint64_t off, int only) {
    if (!h) return 0;
    try { return h->in.recordEstimateExport((VkCommandBuffer)cb, fr(prev), fr(curr), (VkBuffer)dst, off, only != 0) ? 1 : 0; } catch (...) { return 0; }
}
int fgc_estimate_import(fgc* h, uint64_t cb, fgc_frame prev, fgc_frame curr, uint64_t src, uint64_t off) {
    if (!h) return 0;
    try { return h->in.recordEstimateImport((VkCommandBuffer)cb, fr(prev), fr(curr), (VkBuffer)src, off) ? 1 : 0; } catch (...) { return 0; }
}
int fgc_synth(fgc* h, uint64_t cb, fgc_frame prev, fgc_frame curr, fgc_frame out, float t) {
    if (!h) return 0;
    try { return h->in.recordSynth((VkCommandBuffer)cb, fr(prev), fr(curr), fr(out), t) ? 1 : 0; } catch (...) { return 0; }
}
int fgc_field_layout(const fgc* h, uint32_t* gw, uint32_t* gh, uint64_t* bytes) {
    if (!h) return 0;
    Interpolator::MotionFieldLayout l;
    if (!h->in.motionFieldLayout(l)) return 0;
    if (gw) *gw = l.gw;
    if (gh) *gh = l.gh;
    if (bytes) *bytes = l.bytes;
    return 1;
}

uint64_t fgc_ui_plane_bytes(const fgc* h) { return h ? h->in.uiPlaneBytes() : 0; }
int fgc_ui_observe(fgc* h, uint64_t cb, fgc_frame f) {
    if (!h) return 0;
    try { return h->in.recordObserve((VkCommandBuffer)cb, fr(f)) ? 1 : 0; } catch (...) { return 0; }
}
int fgc_ui_export(fgc* h, uint64_t cb, fgc_frame f, uint64_t dst) {
    if (!h) return 0;
    try { return h->in.recordUiExport((VkCommandBuffer)cb, fr(f), (VkBuffer)dst) ? 1 : 0; } catch (...) { return 0; }
}
int fgc_ui_import(fgc* h, uint64_t cb, fgc_frame f, fgc_frame other, uint64_t src, float rim) {
    if (!h) return 0;
    try { return h->in.recordUiImport((VkCommandBuffer)cb, fr(f), fr(other), (VkBuffer)src, rim) ? 1 : 0; } catch (...) { return 0; }
}
void fgc_ui_forget(fgc* h, fgc_frame f) { if (h) h->in.forgetUi(fr(f)); }

int fgc_set_profiling(fgc* h, int on) { return h && h->in.setProfiling(on != 0) ? 1 : 0; }
size_t fgc_read_timings(fgc* h, size_t cap, char (*names)[32], uint64_t* ticks) {
    if (!h) return 0;
    std::vector<const char*> n;
    std::vector<uint64_t> t;
    try { if (!h->in.readTimings(n, t)) return 0; } catch (...) { return 0; }
    size_t k = std::min(std::min(n.size(), t.size()), cap);
    for (size_t i = 0; i < k; i++) { snprintf(names[i], 32, "%s", n[i]); ticks[i] = t[i]; }
    return k;
}

// ---- pacing ----
struct fgc_pacer { pacing::Pacer p; };

static pacing::Pacer::Inputs conv(const fgc_pacer_inputs& i) {
    pacing::Pacer::Inputs in;
    in.now = i.now_ns;
    in.presentNs = i.present_ns;
    in.mode = i.mode == 1 ? pacing::Mode::Target : pacing::Mode::Fixed;
    in.multiplier = i.multiplier < 2 ? 2 : i.multiplier > pacing::kMaxN ? pacing::kMaxN : i.multiplier;
    in.targetFps = i.target_fps;
    in.priority = pacing::Priority::Smoothness;
    in.refreshHz = i.refresh_hz > 1.0 ? i.refresh_hz : 60.0;
    in.pauseAtRefresh = i.pause_at_refresh != 0;
    in.canExceedRefresh = i.can_exceed_refresh != 0;
    in.costGuard = i.cost_guard != 0;
    in.estimateMs = i.estimate_ms;
    in.synthMs = i.synth_ms;
    in.costSeq = i.cost_seq;
    in.rendererOk = i.renderer_ok != 0;
    in.frameGen = i.frame_gen != 0;
    in.mediaOffsetNs = i.media_offset_ns;
    return in;
}

fgc_pacer* fgc_pacer_new(void) { return new (std::nothrow) fgc_pacer(); }
void fgc_pacer_free(fgc_pacer* p) { delete p; }
void fgc_pacer_reset(fgc_pacer* p) { if (p) p->p.Reset(); }
void fgc_pacer_discontinuity(fgc_pacer* p) { if (p) p->p.Discontinuity(); }
void fgc_pacer_on_arrival(fgc_pacer* p, uint64_t id, uint64_t t, uint64_t key, uint32_t w, uint32_t h, uint32_t fmt) {
    if (p) p->p.OnArrival(id, t, key, pacing::FrameFormat{w, h, fmt});
}
int fgc_pacer_on_frame(fgc_pacer* p, uint64_t id, uint64_t pts, uint64_t key, uint32_t w, uint32_t h, uint32_t fmt) {
    return p && p->p.OnFrame(id, pts, key, pacing::FrameFormat{w, h, fmt});
}
void fgc_pacer_on_paint(fgc_pacer* p, const fgc_pacer_inputs* in, uint64_t newest, int tick, int skippable, fgc_decision* out) {
    if (!p || !in || !out) return;
    const auto d = p->p.OnPaint(conv(*in), newest, tick != 0, skippable != 0);
    out->newest_id = d.newestId; out->prev_id = d.prevId; out->curr_id = d.currId; out->out_id = d.outId; out->show_id = d.showId;
    out->t = d.t; out->t0 = d.t0; out->t1 = d.t1;
    out->inert = d.inert; out->reset = d.reset; out->repaint_next = d.repaintNext; out->new_output = d.newOutput; out->skip = d.skip;
}
void fgc_pacer_status(fgc_pacer* p, const fgc_pacer_inputs* in, uint64_t now, fgc_report* out) {
    if (!p || !in || !out) return;
    const auto r = p->p.TakeStatus(conv(*in), now);
    out->game_fps = r.gameFps; out->presented_fps = r.presentedFps; out->effective_multiplier = r.effectiveMultiplier; out->delay_ms = r.delayMs;
    out->reason = (int32_t)r.reason; out->fg_active = r.fgActive; out->generating = r.generating; out->steady_multiplier = r.steadyMultiplier;
    out->history_frames = r.historyFrames;
}
int fgc_pacer_history_depth(const fgc_pacer* p) { return p ? p->p.HistoryDepth() : 3; }
int fgc_pacer_extra_timer(const fgc_pacer* p) { return p && p->p.ExtraTimer(); }
double fgc_pacer_output_ms(const fgc_pacer* p) { return p ? p->p.OutputMs() : 0.0; }

}  // extern "C"
