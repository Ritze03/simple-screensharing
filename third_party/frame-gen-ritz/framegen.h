// framegen: image-only frame interpolation (Vulkan compute port of proto/interp.py).
// Plain Vulkan, no gamescope types. Never submits, never touches queues.
//
// Threading / queues: not thread-safe. All records of one Interpolator must be submitted to ONE queue,
// in recording order: its internal buffers are shared between records and only ordered by pipeline
// barriers, which do not order against work on another queue.
#pragma once
#include <vulkan/vulkan.h>
#include <cstdint>
#include <vector>

namespace framegen {

// Static-UI protection mode (Settings::uiProtection); the contract is documented at recordObserve().
enum class UiProtection : uint32_t {
    Off = 0,          // nothing is recorded or allocated: output byte-identical to a library without it
    Crosshair = 1,    // full-resolution protection of one box (default: the centre): crosshair, reticle, hit marker
    WholeScreen = 2,  // the box at full resolution, plus every solid static HUD element elsewhere (reduced-res detection)
    CrosshairV2 = 3,  // the crosshair box only, without inpaint or clean copy: contrast-gated detection with hysteresis and fast
                      // re-entry, a pixel is pasted back only if it did not change in the pair being synthesised, and a warp tap
                      // that lands on the UI is rejected so the crosshair is not copied along the background's motion (optionally
                      // the UI is also hidden from the motion estimate: uiEstimateFill). Next to Crosshair (V1, unchanged).
                      // See "CrosshairV2" below.
};

// Motion algorithm (Settings::motionVersion): the motion estimate and the warp / mismatch / resolve passes that turn it into
// generated frames. Values are append-only and never renumbered. Runtime: setSettings() switches between them (see there).
enum class MotionVersion : uint32_t {
    V1 = 0,   // the algorithm of proto/interp.py (the frozen reference), every Format: output byte-identical to a library without the
              // choice. The default.
    V2 = 1,   // the second algorithm, next to V1 (unchanged): a "morphing" interpolator (content is warped along a smooth field and
              // stretched over gaps; no real frame is shown locally, only the whole-frame scene-cut / flick fallbacks), every Format
              // (its synthesis has a variant per Format, its thresholds are in the same 8-bit levels as V1's). Settings::v2Mode picks
              // between its two modes. Its motion estimate computes V1's block field with faster passes (shared by both modes).
    Learned = 2,  // opt-in: V1 with its motion search replaced by a small learned estimator (ml-fg: a 5-level coarse-to-fine conv net
                  // on the flow-res luma, the weights, LearnedNet::E2v5, are embedded in the library), followed by ml-fg's
                  // zero-motion test (Settings::learnedZeroTest, on by default) and optionally its static guard on the generated
                  // frames (Settings::learnedStaticGuard, off by default). It writes what V1's
                  // search writes (the per-pixel half-vector field, the scene-cut SAD sum); V1's synthesis, trust, fallbacks, motion
                  // blur and UI protection are unchanged. Two (near-)identical frames (FGR's duplicate test: mean |a - c| <= 0.6
                  // levels, the mean over the pixels and R, G, B, proto/harness.py DUP_DIFF) skip the net and get V1's answer for a
                  // still pair, a zero field (a small cursor moving on a still desktop counts as a duplicate too). Float32
                  // throughout (Settings::learnedHalf: half activations). flowScale 2 only (the nets were trained at 2). Every
                  // Format. Costs more GPU time and memory than V1; V1 stays the default. RX 7900 XTX, 2x, whole pair (estimate +
                  // synth), back-to-back, ms, float32 / learnedHalf: 1080p E2v5 1.29 / 1.00 (V1 0.31); 1440p 2.70 / 1.66 (V1 0.47). The
                  // synth part is V1's (~0.07 ms at 1080p, ~0.12 at 1440p). (Measured without the zero test; that test adds ~0.006 ms per pair at
                  // 1080p: the net's output pass is 0.011-0.016 ms without it, 0.017-0.022 with it; the static guard adds 0.047-0.050
                  // ms per generated frame at 1080p, per-pass GPU profile.) Memory on top of V1 (activations + state): 1080p 100 + 11 MB, 1440p
                  // 177 + 20 MB (learnedHalf: half the activations); the zero test and the static guard need none; the weights 0.4 MB.
    V3 = 3,   // the third algorithm (design: gpu/V3.md): a gather-based, two-flow, occlusion-aware interpolator, built for the best picture
              // (about 0.9 ms per real pair at 1080p, flowScale 2, 2x on a 7900 XTX, 1.1 / 1.3 ms at 3x / 4x; INTEGRATION.md "Motion version 3").
              // Both flow directions, occlusion, a vector fill in hidden strips, smear along the motion where unsure (it never holds a patch of a
              // real frame; a scene cut shows the nearer real frame). Every Format (v3_planes and v3_synth have a variant per format: a host build
              // that lacks them gets V3 refused for that format with a reason, Interpolator::settingsError / initError). flowScale 1, 2, 4.
              // No device requirement beyond Vulkan 1.2 core compute. Settings::v3* apply; searchRadius, searchRadiusTop, pyramidMinSide,
              // subpixel, trustLow / trustHigh, sceneCutSad, smoothBonus, searchPenalty, learned* and v2Mode are ignored. hudBonus applies (below).
};

// The weights of MotionVersion::Learned (Settings::learnedNet). Values are never renumbered (hosts and recorded captures store the number).
// The library embeds one net; the nine others it had (values 0-3 and 5-9) were removed from the build and the repository in task 154
// and are in the git history. Their values stay unused.
enum class LearnedNet : uint32_t {
    E2v5 = 4,   // the only net (ml-fg export/SPEC.md architecture): width 24, 95,530 weights, 13.2 GMAC per 1080p pair. With the zero
                // test (Settings::learnedZeroTest): +0.31 dB over V1 ("final") on ml-fg's 14 clips.
};
// One past the highest LearnedNet value (4 + 1), the bound of a loop over the values: learnedNetName() is null for every value that is not a net
// (0-3), so a host's or a test's `for n < kLearnedNets` loop must skip null names. The name is ml-fg's export run, "e2v5": learnedNetName()
// is null for any other value, learnedNetFromName() false (out untouched) for any other name.
constexpr uint32_t kLearnedNets = 5;
const char* learnedNetName(LearnedNet n);
bool learnedNetFromName(const char* name, LearnedNet* out);

// The two modes of MotionVersion::V2 (Settings::v2Mode). Values are append-only and never renumbered. Runtime: setSettings() at any
// time, no rebuild, no pipeline creation; a switch keeps the current estimate (the part of the estimate the other mode needs is
// derived by its first recordSynth / recordSynthBlur, with the same output as that mode's own estimate). V1 ignores it.
enum class V2Mode : uint32_t {
    Quality = 0,       // the default: the better picture for more GPU time, the "coverage morph". Performance's cleaned block
                       // field, upsampled per flow pixel with edge awareness (motion edges follow objects instead of ramping over
                       // a block) and zero on static overlays (subtitles, HUD); the field splatted to both real frames to know which
                       // frame still shows each piece of content; one full-resolution gather like Performance's whose blend leans
                       // to that frame (no 50/50 double image at occlusions and at the frame border), whose taps skip static
                       // overlays, blurred along the motion where the two taps still disagree. No per-pixel trust or hold.
                       // RX 7900 XTX, 1080p 2x: ~0.24 ms per pair (V1 0.30, Performance 0.14).
    Performance = 1,   // the "grid morph": the finest block field (16x16 px cells at flowScale 2) re-picked among neighbours,
                       // refined and cleaned (vector median + light smoothing), upsampled bilinearly to full resolution and taken to
                       // time t per pixel; one full-resolution two-tap blend (and a zero-vector candidate where the two frames agree,
                       // for HUD text and static overlays). No per-pixel trust or hold. RX 7900 XTX, 1080p 2x: ~0.15 ms per pair.
};

// Settings::v3Guard (MotionVersion::V3 only): lets V2 Quality's motion estimate correct or replace V3's motion. Values are append-only and
// never renumbered. Runtime: setSettings() at any time (see Settings::v3Guard).
enum class V3Guard : uint32_t {
    Off = 0,        // the default: V3 exactly as without the setting (byte-identical output; no pass recorded, no memory held)
    Guard = 1,      // V2 Quality's estimate also runs on every pair; where its vector explains the two real frames clearly better than V3's
                    // (and differs from it by more than 2.5 flow px) it replaces V3's dense vector, in both directions, before V3's
                    // occlusion, fill, projection and synthesis. V3 keeps its own motion where it is right (fast motion, long reach).
    V2Motion = 2,   // V2 Quality's vector replaces V3's dense vector everywhere: V3's occlusion handling, fill, projection and synthesis on
                    // V2's motion (for comparing by eye; it gives up V3's advantage on fast motion).
};

// Weights of the sub-frames of one motion-blurred output (Settings::blurWeights, recordSynthBlur()).
enum class BlurWeights : uint32_t {
    Even = 0,       // every sub-frame 1/N: a plain box shutter
    Gaussian = 1,   // w_k ~ exp(-2 x_k^2), x_k = (2k + 1 - N) / N, the slice centre mapped so the window ends are x = -+1: a Gaussian whose sigma is 1/4 of the
                    // window, so the ends of the window carry exp(-2) = 13.5 % of the centre's weight
};

// Settings::debugView: what the library draws over every generated frame as the very last pass (a debug aid for a host's "Debug view" option; real frames are
// never touched). One byte (the Settings field sits in the padding after v3Blend: sizeof(Settings) stays 164). Values are append-only and never renumbered.
// Only the RGB formats (Rgba8 / Bgra8, Rgb10, RgbaF16) draw: with Nv12 / P010 every value is accepted and nothing is drawn.
enum class DebugView : uint8_t {
    Off = 0,       // the default: exactly the library without the setting (byte-identical output, nothing recorded, created or allocated)
    Motion = 1,    // tint the pixels that move: hue = direction, strength = magnitude of this frame's motion field (see Settings::debugView)
    UiMask = 2,    // tint what static UI protection treats as UI in this frame, plus a 1 px outline of the box
    UiClean = 3,   // the generated frame with the UI taken out: the clean copy of curr (Crosshair / WholeScreen), or CrosshairV2's masked pixels filled from nearby pixels; never any colour or outline
};

// Image formats (README.md / INTEGRATION.md "Formats"). Chosen at init() by InitInfo::viewFormat, which maps to exactly one:
//   Rgba8    B8G8R8A8_UNORM, R8G8B8A8_UNORM                            the default; the shaders and output are unchanged
//   Rgb10    A2B10G10R10_UNORM_PACK32, A2R10G10B10_UNORM_PACK32
//   RgbaF16  R16G16B16A16_SFLOAT                                       linear / scRGB / encoded, see InitInfo::transfer
//   Nv12     R8_UNORM (the Y plane view), chroma R8G8_UNORM            8-bit 4:2:0, two plane views per frame (Frame::chroma)
//   P010     R16_UNORM (the Y plane view), chroma R16G16_UNORM         10-bit 4:2:0 in the high bits of 16-bit words
// Only the format-specific shaders differ per format (the motion estimate runs on luma and is the same code for all).
enum class Format : uint32_t { Rgba8 = 0, Rgb10 = 1, RgbaF16 = 2, Nv12 = 3, P010 = 4 };
// The format class of a view format, false if the library does not know it.
bool formatOf(VkFormat viewFormat, Format* out);

// How RgbaF16 values are encoded (InitInfo::transfer). Only the mismatch / stillness measurement depends on it; the
// frames are always warped and blended in their own space.
enum class Transfer : uint32_t {
    Encoded = 0,   // display-encoded values (sRGB / gamma / PQ / HLG): the level of a channel is value * 255
    Linear = 1,    // linear light (scRGB, or any linear float): 1.0 = InitInfo::linearWhiteNits; measured as PQ codes
};

// The colour matrix of a YUV format (InitInfo::yuvMatrix).
enum class YuvMatrix : uint32_t { Bt601 = 0, Bt709 = 1, Bt2020 = 2 };

// One image as the library takes it: the view, and for the two-plane formats (Nv12, P010) the CbCr plane view. A plain
// VkImageView converts implicitly, so a host that only uses RGB formats passes views exactly as before.
struct Frame {
    VkImageView view = VK_NULL_HANDLE;     // the image view (RGB formats), or the Y plane view (Nv12, P010)
    VkImageView chroma = VK_NULL_HANDLE;   // Nv12 / P010: the CbCr plane view (half resolution); ignored otherwise
    Frame() = default;
    Frame(VkImageView v, VkImageView c = VK_NULL_HANDLE) : view(v), chroma(c) {}
};

// The highest Settings::v3Blend value this build accepts (the learned-blend nets of V3): 1 = Fluidity, 2 = Consistency (0 = the rule). It must equal V3B_NETS of the committed
// gpu/shaders/v3_blend_weights.glsl (gpu/meson.build stops the configure otherwise); at most 15 (the synth's variant field is 4 bits). Values above it are refused by settingsError / validate.
// These values replaced the earlier 1..15 (old 6 is now 1, old 15 is now 2).
constexpr uint8_t kV3BlendMax = 2;
constexpr uint8_t kV3MotionMax = 1;       // the highest Settings::v3Motion value
constexpr uint8_t kV3MotionClassic = 0;   // V3's motion detection as it was
constexpr uint8_t kV3MotionV35 = 1;       // V3.5
constexpr uint8_t kV3BlendFluidity = 1;      // blend/weights/forza-rx9070xt/C.npz: smoother in-between motion
constexpr uint8_t kV3BlendConsistency = 2;   // blend/weights/ar4/C.npz: fewest ghost edges, the most stable picture; softer edges, motion closer to repeated frames

// Tuning knobs. The defaults are the tuned values of proto/interp.py (the approved look); with them the
// output is byte-identical to the library without settings (this includes searchRadius, searchRadiusTop and
// pyramidMinSide: at 2 / 6 / 48 the search is the one the library always had). Costs and mismatches are in 8-bit luma/RGB
// levels (0-255) in EVERY format: 10-bit and float input is measured as the levels of an 8-bit picture of the same
// content (10-bit codes / 4, PQ codes, YCbCr differences converted to R'G'B'), so a value means the same perceived
// amount in all of them. Interpolator::validate() states the accepted ranges; anything else is rejected.
struct Settings {
    // ---- runtime: setSettings() at any time; applies to every record*() call recorded after it ----
    // Per-pixel fallback ramp on the 7x7-averaged mismatch |warped prev - warped curr|: below trustLow the
    // pixel is interpolated, above trustHigh it shows the nearer real frame, linear in between.
    // [0, 255], trustHigh >= trustLow + 1. Lower = safer (fewer ghosts/smears, more held pixels, judder on
    // hard areas); higher = smoother but more visible artefacts at occlusions.
    float trustLow = 12.0f;
    float trustHigh = 40.0f;
    // Whole-frame fallback: if more than this share of pixels is untrusted (fast flick, chaos), present the
    // nearer real frame instead. (0, 1]; 1 disables it. Lower = safer, higher = interpolates more.
    float globalFallback = 0.15f;
    // Scene cut: finest-level mean block SAD above this presents the nearer real frame. (0, 255];
    // 255 disables it. Lower = holds more often (safer), higher = tries to interpolate cuts (blends them).
    float sceneCutSad = 30.0f;
    // Static-HUD protection: per-pixel cost bonus for the zero vector, so overlays, crosshairs and text
    // stay put instead of being dragged along with the background. [0, 255]; 0 = off, useful 0-4.
    // Higher = HUD steadier, but slow motion near-still areas may freeze (judder). V1 and V3 (V2 ignores it, Learned has its own zero test);
    // under V3 the bonus acts only where the pixel's neighbourhood has detail that matches at the same place in both frames and the best
    // moving vector is a real motion (about 4-10 px per pair and up), so slow pans keep moving; 0 = the V3 of before task 105, byte for byte.
    float hudBonus = 1.0f;
    // Per-pixel cost bonus for the smooth (bilinear) block field over the sharper per-block candidates.
    // [0, 255]; useful 0-2. Higher = smoother, fewer speckles, softer motion edges; lower = sharper edges.
    float smoothBonus = 0.5f;
    // Motion search: cost per pixel step away from the predicted vector (and for leaving the parent's
    // vector). [0, 255]; useful 0.25-2. Higher = steadier vectors in flat/repetitive areas (less shimmer),
    // lower = follows small or fast detail more freely.
    float searchPenalty = 0.5f;
    // Motion search reach (MotionVersion::V1 and V2, both V2 modes; Learned never runs the search and ignores both). The search
    // tries every integer vector within +-searchRadius of its seed (the parent's vector) on each pyramid level, and within
    // +-searchRadiusTop of zero on the coarsest. [1, 12]; default 2 and 6. Larger = follows faster motion, costs more per
    // block (a radius above 6 runs a wider search shader: its window is (2R+1)^2 candidates) and finds more false matches.
    // With n pyramid levels the finest level reaches searchRadiusTop * 2^(n-1) + searchRadius * (2^(n-1) - 1) flow pixels.
    // Two passes clip long vectors (the per-level median: parent vectors beyond +-127 px; V2 Quality's coverage: half-vectors
    // beyond +-127.75 flow px). With any of the three reach settings off its default they switch to wide variants where the
    // reach above needs it; with the defaults they never do, at any frame size.
    uint32_t searchRadius = 2;
    uint32_t searchRadiusTop = 6;
    // Sub-pixel (1/2 then 1/4 px) refinement of the block vectors. Off = ~0.05 ms cheaper per real pair,
    // slightly softer/wobblier output on slow pans.
    bool subpixel = true;

    // Static-UI protection: find pixels that have not changed for uiStillFrames real frames (a crosshair, a HUD
    // box, a minimap frame), remove them from what the motion estimate and the warps see (inpainted from their
    // surroundings, in the library's own copy of the frame), and paste the exact real pixels back over every
    // generated frame. The host's frames are only read. Unlike hudBonus it works per pixel: a thin crosshair that
    // shares a block with moving background neither drags the background nor freezes it. Needs recordObserve()
    // (or the implicit observe, see there). Runtime: setSettings() switches it on/off/between modes with no GPU
    // wait (it only ever ALLOCATES, never frees; setSettings returns false if that allocation fails). Off =
    // byte-identical to a library without it.
    // recordTrack() keeps the counters current while the host passes frames through (see there).
    // CrosshairV2 differs: no clean copy, no inpaint; see "CrosshairV2" below for what it does instead, its settings
    // (uiContrastThreshold, uiLeaveFrames, uiReentryFrames, uiEstimateFill) and its limits. Cost (RX 7900 XTX, 1080p and
    // 1440p, GPU time per real frame): observe 0.020 ms + patch 0.002 ms; recordTrack 0.020 ms (it is the whole detect pass).
    // Cost (RX 7900 XTX, 2560x1440, GPU time per real frame): Crosshair ~0.07 ms, WholeScreen ~0.09 ms typical
    // and <= ~0.25 ms in the worst case below the uiMaxStillFraction skip (about half of it is the full-frame copy
    // into the clean image). Memory: uiHistory (default kUiFrames = 3) clean copies of the frame (Rgba8 and Rgb10 4 bytes/px each: 44 MB
    // at 1440p for 3, 14.7 MB per kept frame; RgbaF16 8, Nv12 1.5, P010 3), under 1 MB for the box, and for WholeScreen about 1 byte/px of mask per
    // kept frame plus the 1/2-res cell state (+ ~15 MB at 1440p).
    UiProtection uiProtection = UiProtection::Off;
    // How many observed real frames keep their clean copy + mask (LRU by observe order), [kUiFrames, kUiFramesMax].
    // 3 = the default: the newest pair and the pair before it. A host that synthesises from an OLDER pair (the
    // pacer's lag-spike buffer plays pairs several frames back) sets it to the number of real frames it keeps:
    // pacing.h's Pacer::HistoryDepth() / Report::historyFrames, which follows the buffer. Growing allocates the
    // missing clean copies at once (no GPU wait; false from setSettings if that fails, nothing changed); the new
    // slots are empty until observed. Lowering it evicts the least recently observed frames but KEEPS their memory
    // for a later raise; releaseUnusedUi() frees it. With protection Off, or at the default, memory and output are
    // exactly as before.
    uint32_t uiHistory = 3;
    // The crosshair box: the region where the library LOOKS FOR static UI, at FULL resolution, in all modes (a crosshair is the
    // most noticeable thing if it breaks). What it protects reaches a few pixels past it: Crosshair (V1) and CrosshairV2 treat
    // the box grown by boxMargin() (2 px for V1, 1 px for V2; clamped to the frame) as their working rectangle (workRect()). A
    // pixel can only be DETECTED as UI inside the box, but the anti-aliased rim of what was detected, V1's mask feather, the
    // inpaint's source pixels and the paste-back all extend into that margin. So the box needs to cover the crosshair's own
    // stable pixels, not its whole rim: a box that just fits the reticle works. Sizing it bigger than that has a cost, not a
    // benefit: every box pixel is a candidate for "still", so a box much bigger than the reticle judges background still
    // too, and moving background there shows up as small white speckles. (Why this changed: a user sized the box to "just
    // big enough for the whole crosshair", 11 px at 960 high, around an 8x7 px crosshair; the 2 px mask dilation, the inpaint
    // source and the paste were all clipped at the box edge, so the crosshair's rim was smeared by frame generation and
    // worse by motion blur. With a 192 px box it had been protected.) A host can draw boxRect() / workRect() as a preview
    // while the user adjusts the slider.
    //   uiBoxHeightFrac: (0, 1], the side of the square box as a fraction of the FRAME HEIGHT: side =
    //   round(frameHeight * uiBoxHeightFrac), clamped to [8, min(w, h)]. 0.025 = 24 px at 960, 27 at 1080, 36 at 1440,
    //   54 at 2160. 0 = legacy: take the side from uiCrosshairArea instead (below).
    float uiBoxHeightFrac = 0.025f;
    //   uiBoxWidth/uiBoxHeight: the box size in pixels, [0, 16384]. 0 = take that side from uiBoxHeightFrac.
    //   An explicit size wins over the fraction; it is clamped to [4, frame size].
    uint32_t uiBoxWidth = 0, uiBoxHeight = 0;
    //   uiCrosshairArea: DEPRECATED, kept for API compatibility. Used ONLY when uiBoxHeightFrac == 0: then the box is
    //   a square of side sqrt(uiCrosshairArea * w * h), clamped to [32, min(w, h)] (0.03 = 333 px at 2560x1440).
    //   Range (0, 1] as before. Why: that area box was 192 px on 1280x960 and caught background (see README.md).
    float uiCrosshairArea = 0.03f;
    //   uiBoxOffsetX/Y: where the box is centred, in pixels from the frame centre ([-16384, 16384]; +x right,
    //   +y down; 0 = dead centre). For a game whose reticle is not in the middle. The box is clamped into the frame.
    int32_t uiBoxOffsetX = 0, uiBoxOffsetY = 0;
    // A pixel is "still" if no channel moved more than uiStillThreshold (8-bit levels, [0, 255]) between two
    // consecutive real frames, and is protected after uiStillFrames ([1, 255]) consecutive still frames. Fewer
    // frames = protected sooner (and more of a briefly paused picture is masked, which is harmless);
    // a higher threshold tolerates noisy/animated UI (and masks slowly moving gradients).
    uint32_t uiStillFrames = 8;
    float uiStillThreshold = 3.5f;
    // The inpaint walks at most this many pixels ([1, 16]) in each of 8 directions to the first unprotected pixel.
    // It must exceed half the thickness of the thickest thing to remove (plus the 2 px dilation); beyond that the
    // inside of a big solid box is left as is (it is static, so it costs the estimate nothing).
    uint32_t uiInpaintReach = 12;
    // WholeScreen only: if more than this share of the screen outside the box is still ((0, 1]; 1 = never skip),
    // that frame's whole-screen mask/inpaint/patch passes are skipped on the GPU. A (nearly) static screen needs
    // no generated frame to differ from the real one, and this bounds the worst case of a paused/menu picture.
    float uiMaxStillFraction = 0.75f;
    // CrosshairV2 only (ignored by every other mode); the box, uiStillFrames and uiStillThreshold apply to it as to Crosshair,
    // uiHistory still sizes the kept-frame set (no clean copies are allocated for V2: one small mask per kept frame).
    //   uiContrastThreshold: a pixel can only ENTER the mask if its local contrast c = max channel |I - median7x7(I)| is at
    //   least this ([0, 255], 8-bit-equivalent levels in every format like uiStillThreshold; 0 = no contrast gate). A
    //   crosshair has an edge against its surroundings, a still flat piece of background (sky, a wall, a menu) does not: on
    //   the user's CS2 footage 88-90 % of the still crosshair pixels pass 16 and 77-83 % pass 24 while 0.03-0.08 % (16) / less
    //   (24) of the still background does. Higher = fewer false positives, thin or low-contrast crosshairs are missed.
    float uiContrastThreshold = 20.0f;
    //   uiLeaveFrames: a masked pixel leaves the mask only after this many CONSECUTIVE frames in which it changed more than
    //   uiStillThreshold ([1, 255]). Hysteresis: the mask no longer flickers when the background behind a thin crosshair
    //   shimmers for a frame. 4 default; 1 = leaves at the first change (like V1's mask without the delay).
    uint32_t uiLeaveFrames = 4;
    //   uiReentryFrames: fast re-entry. The colour a pixel had when it was last confirmed is kept; a pixel that left the mask and
    //   shows that colour again (within uiStillThreshold, and contrasty) for this many consecutive frames re-enters at once
    //   instead of after uiStillFrames more still frames: the crosshair is back after a disruption (a flash, a muzzle effect, a
    //   scope) within [0 = off, 255] frames. 2 default.
    uint32_t uiReentryFrames = 2;
    //   uiEstimateFill: also hide the UI from the MOTION ESTIMATE. Off (default): the estimate runs on the host's frames exactly as
    //   with protection Off. On: the flow-resolution luma of every cell that holds a UI pixel is re-averaged over the cell's non-UI
    //   pixels (a wider window where all are UI), so a static crosshair casts no vote for the zero vector in the blocks around it.
    //   The fill exists only in the estimate's luma buffer, never in a colour pass, so it cannot reach an output pixel. The warp's
    //   copy of the crosshair along the background's motion (the "doubled crosshair") is removed by the tap rejection, with or
    //   without the fill; the fill only fixes the flow around the crosshair. Measured on the user's CS2 footage WITH the rejection
    //   (INTEGRATION.md): per frame, 18.4 pixels better than Off and 1.7 worse without the fill, 20.5 better and 3.6 worse with it,
    //   and the same mean error near the crosshair (6.30 / 6.29, Off 6.37): it nets the same (better minus worse: 16.9 and 16.7
    //   px/frame) but doubles the visible defects, some far from the crosshair (re-rolled vectors: in 4 of 1173 frames 80-643
    //   worse pixels there), so the default stays off. On synthetic scenes it
    //   removes what is left of the crosshair's flow vote: smooth background 26 -> 0 artifact pixels around the crosshair; mean
    //   error within 24 px of a thin / thick crosshair on a hard-edged moving background 56.9 / 125.2 for Off, 32.9 / 70.5 with the
    //   fill. Costs ~0.03 ms per pair at 1440p (RX 7900 XTX) and 2 sets of the kUiSets ring per estimate.
    bool uiEstimateFill = false;

    // Interpolation-based motion blur (recordSynthBlur()): one output = the weighted average of blurSamples
    // interpolated sub-frames spread evenly over a window [t0, t1] of the current real pair, a longer, smoother
    // "shutter" than a single instant. 0 or 1 = off (recordSynthBlur then equals recordSynth at the window's end t1).
    // 2..kBlurMaxSamples; any value works: the sub-frames sit at the MIDPOINTS of N equal slices of the window,
    // t_k = t0 + (t1 - t0)(k + 0.5)/N, k = 0..N-1 (a box-filter shutter; no sample on a window end), with the weights of blurWeights. Runtime: setSettings() at any time; the scratch it needs (per sample one
    // field at t and one mismatch image: ~3 B per pixel at flowScale 2, 9 B at flowScale 1) is allocated by the first
    // blurred record and only grows. Off = byte-identical to a library without it.
    // Cost (RX 7900 XTX, per output, on top of the pair's estimate): see "Motion blur" in INTEGRATION.md.
    uint32_t blurSamples = 0;
    BlurWeights blurWeights = BlurWeights::Gaussian;

    // The motion algorithm (see MotionVersion). V1 = the default: output and memory exactly as before. Every version runs every
    // Format (Learned needs flowScale 2).
    // Runtime: setSettings() at any time. A switch DROPS the current estimate: recordSynth / recordSynthBlur
    // return false (out untouched, the host shows the real frame, as with no estimate since init/resize) until the next
    // recordEstimate, which runs the new version; an estimate of one version is never synthesised by the other. The first switch to a
    // version creates its pipelines (and later its buffers) at once, no GPU wait (false from setSettings if that fails, nothing
    // changed); switching away keeps them for a later switch back, releaseUnusedMotion() frees them.
    MotionVersion motionVersion = MotionVersion::V1;
    // The mode of MotionVersion::V2 (see V2Mode). Quality = the default. V1 ignores it (any valid value, no effect). Runtime:
    // setSettings() at any time, no rebuild; a switch of the mode alone keeps the current estimate (a switch of motionVersion
    // drops it, see there). validate() takes Quality or Performance.
    V2Mode v2Mode = V2Mode::Quality;
    // MotionVersion::V2 (both modes): its own protection of static overlays (HUD text, a semi-transparent panel, a crosshair) whose
    // background moves: a static-structure mask of each pair (where both real frames show the same structure) keeps those pixels at
    // the zero vector and keeps warp taps off them, with or without uiProtection. On = the default; off = V2's synthesis as without
    // it (the tests' unprotected reference). V1 ignores it. Runtime: setSettings() at any time, from the next recordEstimate on.
    bool v2StaticMask = true;
    // MotionVersion::V3 (see gpu/V3.md section 6):
    // v3Smear [0, 1]: smear strength, +- (this x the inter-frame motion) at full unsureness; 0 = no smear.
    // v3OcclSoft [0.25, 4]: width of the occlusion ramp (higher = softer one-sided transition). v3Unsure [0.25, 4]: scales the poor-match
    // ramp of the unsure measure (higher = trusts worse matches). Runtime, act in the synthesis, no re-estimate needed.
    // v3SceneCut [0, 4]: the histogram divergence above which a pair is a scene cut (0 = never, the default), read by the estimate. At a cut every
    // generated frame of the pair is the nearer real frame (a repeated frame: on fast motion a false cut shows as a stutter, which is why it is off
    // by default since task 103; with 0 the pair is always interpolated, a true cut then shows one smeared / blended in-between frame).
    // v3ColourWindow: hook (j), the matching windows of the block search and the dense pass weighted by colour similarity to the block's
    // centre (applies from the next estimate; costs about +0.06 ms at 1080p flowScale 2; gpu/V3.md 3.5 "As built (j)"); with it off the
    // output is byte-identical to V3 without the hook. v3DetailSplit: hook (l), fine detail from one frame only: in the synthesis the blend of
    // the taps is kept for the coarse picture (3x3 low-pass of each tap) and the detail (tap minus its low-pass) comes from the dominant tap
    // (sharpened weights, the later frame at a tie); it fades out with the smear, the static mask is applied after it (gpu/V3.md 3.16
    // "As built (l)"). Acts in the synthesis (from the next recordSynth / recordSynthBlur, no re-estimate), selects a second build of the synthesis
    // (P_V3_SYNTH_L); with it off the output is byte-identical to V3 without the hook. Both off = the default.
    // Other versions ignore all six. Runtime: setSettings() at any time; changing one does not drop the current estimate.
    float v3Smear = 0.35f;
    float v3OcclSoft = 1.0f;
    float v3Unsure = 1.0f;
    float v3SceneCut = 0.0f;
    bool v3ColourWindow = false;
    bool v3DetailSplit = false;
    // v3Blend (0..kV3BlendMax, EXPERIMENTAL, default 0): the synthesis' blend weights come from one of two small per-pixel nets instead of the hand-written rule. 1 = kV3BlendFluidity
    // (smoother in-between motion), 2 = kV3BlendConsistency (fewest ghost edges, the most stable picture, softer edges). Both are six-choice nets (the four taps and the two real frames' own pixel).
    // The weights are baked in at build time (gpu/shaders/v3_blend_weights.glsl, written by gpu/ml/blend/export_glsl.py). 0 = the rule, byte-identical to V3
    // without the setting. Only the Rgba8 / Bgra8 and Rgb10 builds have the nets (v3BlendActive() says whether they run): with another Format, or with v3DetailSplit on, a non-zero value falls back to the rule (gpu/V3.md
    // 3.16 "As built (learned blend)"). Acts in the synthesis (from the next recordSynth, no re-estimate), selects a third build of it (P_V3_SYNTH_B).
    uint8_t v3Blend = 0;
    // debugView (see DebugView; 0..3, anything above is refused): a debug picture drawn over every generated frame (recordSynth / recordSynthBlur / record) as the LAST write to
    // `out`, after the synthesis and the UI patch (a blur window: once, over the average): it shows what is really shown plus the tint; out stays GENERAL and the final barrier
    // is the one of every record. Off = the default records nothing, creates nothing, takes no descriptor set. Runtime: setSettings() at any time (no reconfigure, no estimate
    // dropped), from the next record; the first time a view is on, setSettings() creates its pipelines (no GPU wait; false if that fails or this build lacks them: nothing changes),
    // they stay until destroy(). Nv12 / P010: accepted, nothing drawn.
    //   Motion  : where m = the prev -> curr displacement in full-resolution pixels exceeds flowScale (half a flow pixel of half-vector), the pixel is blended towards a colour: hue = direction
    //             (atan2, as gpu/fgmaps.py flow_rgb()), strength rising smoothly to about 60 % at m = 16 px; every other pixel is untouched (bit-exact). m = 2 S |h| for V1, V2 and Learned
    //             (their fields hold half-vectors h in flow pixels), S |g| for V3 (g = (gA - gB) / 2, the mean of its two hypotheses' prev -> curr vectors (gB points curr -> prev), from the T-field of this frame; a blur window: the
    //             mean over its interior samples). The field, not the post-corrected motion; V2 and V3 at t != 0.5: their field is on the grid of the midpoint, shifted by (2t - 1) g from the
    //             frame's. Nothing is drawn where the output is a real frame (V3 scene cut, a window of real frames only).
    //   UiMask  : the pixels UI protection treats as UI in this frame: pasted pixels in one colour, CrosshairV2's confirmed-but-changed pixels (not pasted) in a second, the feathered ring of Crosshair
    //             / WholeScreen weaker, plus a 1 px outline of the box. Nothing with protection Off or a pair that was not observed.
    //   UiClean : the clean copy of curr replaces the generated picture over the work rectangle (Crosshair) / the whole frame (WholeScreen). CrosshairV2 keeps no clean copy: there the pixels of its mask (bytes 255 and 64) are filled in the generated frame from the nearest unmasked pixels (the ui_inpaint average, uiInpaintReach; made only for this view, the motion search never sees it). UiClean draws no colour and no outline in any mode.
    // HDR (Rgb10, RgbaF16): the tint colours stay at code values of about 0.6 at most. Each UI view takes up to 2 descriptor sets of the kUiSets ring per synthesis, besides the patch's 2.
    DebugView debugView = DebugView::Off;
    // v3Guard (see V3Guard): V2 Quality's motion estimate also runs on each pair and corrects (Guard) or replaces (V2Motion) V3's dense motion field
    // before V3's occlusion / fill / synthesis; Off = the default, V3 exactly as without it. Needs V2's subgroup requirements (a device that cannot
    // run MotionVersion::V2, Interpolator::settingsError, refuses it with the reason V2 gets). While on, searchRadius, searchRadiusTop,
    // pyramidMinSide, subpixel and searchPenalty apply to V2's estimate exactly as they do under MotionVersion::V2 (V3 itself still ignores them).
    // Runtime: setSettings() at any time, from the next recordEstimate; the first time it is on, setSettings creates V2's estimate pipelines inside V3's
    // group and allocates V2's two estimate buffers (no GPU wait, false if that fails: nothing changed); they stay until releaseUnusedMotion() (called with
    // it Off) or a resize / destroy frees them. Cost on top of V3 (RX 7900 XTX, 1080p flowScale 2, 2x, per real pair): about +0.34 ms (Guard) / +0.31 ms (V2Motion), 14.06 MiB of buffers; see INTEGRATION.md "Motion guard".
    // Other versions ignore it. Does not drop the current estimate.
    V3Guard v3Guard = V3Guard::Off;
    // MotionVersion::Learned: the net (see LearnedNet): E2v5, the only one; every other value is refused (validate / settingsError). Other versions
    // ignore it. The net's weights are uploaded with the version's first estimate.
    LearnedNet learnedNet = LearnedNet::E2v5;
    // MotionVersion::Learned: store the net's activations (its 14-channel input and the four hidden layers' outputs) as IEEE half
    // instead of float32; the arithmetic, the field and the pyramid stay float32 (ml-fg SPEC.md section 7, the tested fp16 storage).
    // Off = the default: the exact float32 port. Other versions ignore it. Runtime: setSettings() at any time, like learnedNet.
    bool learnedHalf = false;
    // MotionVersion::Learned: ml-fg's zero-motion test (export/SPEC.md stage 7, reference.py zero_test()), V1's per-pixel zero candidate
    // applied to the net's field: per flow pixel, C(h) = the 5x5 mean (replicate border) of |ya(q - h) - yc(q + h)| with the net's h,
    // C(0) = the same of |ya - yc|; where C(0) - 1.0 <= C(h) the vector becomes 0 (window and bonus are FGR's PIX_WIN / ZERO_BONUS,
    // fixed). The scene-cut SAD is then that of the final field. Why: the net has no zero-motion prior, so static HUD, crosshair and
    // text were dragged by the motion around them and still frames flickered between "still" and invented motion (Known issue (h) of
    // ML-FG-TESTING.md); ml-fg's harness: +0.10 dB over e2v3 alone on 14 clips (worst clip -0.02), static-pixel error 1.048 -> 1.018
    // (V1 1.007). Two identical frames give a zero field and SAD exactly. On = the default; off = the net's field as it is (output
    // byte-identical to the library before the setting). Other versions ignore it. Runtime: setSettings() at any time, no GPU wait and
    // no allocation; the next recordEstimate uses it. Cost: one flow-res pass in place of the net's output pass (it also does the SAD),
    // RX 7900 XTX 1080p: see MotionVersion::Learned's cost note; no memory.
    bool learnedZeroTest = true;
    // MotionVersion::Learned: ml-fg's static guard (scripts/static_guard.py, opt-in): a pass over every finished generated frame (after
    // the whole-frame fallback, before the UI patch) that shows the plain time mix (1 - t) A + t C where the two real frames are locally
    // identical and the motion there is small: wStatic from the 3x3 mean d and the 9x9 min of the per-pixel max-channel |A - C| and the
    // field's full-res displacement at t (smoothstep ramps, d 7.65..22.95 levels, halo 5.1..7.65 levels, motion 0.5..1 px; the
    // constants are framegen.cpp kStaticGuard), out = mix(out, time mix, wStatic), bit-exact where wStatic <= 0.001. A frame that took a
    // whole-frame fallback (scene cut, too much untrusted) is untouched. Every Format (levels: the mismatch metric's convention); with
    // UI protection A and C are the frames the synthesis read (Crosshair / WholeScreen: the clean copies) and the patch comes after it;
    // recordSynthBlur applies it once to the average (the time mix at the samples' weighted mean t, the gate with the midpoint field
    // and the largest per-sample factor; skipped if any sample took a whole-frame fallback). Off = the default (output byte-identical
    // to the library before the setting). Other versions ignore it. Runtime: setSettings() at any time, no GPU wait, no allocation.
    // Cost: one full-res pass per generated frame (RX 7900 XTX 1080p: see MotionVersion::Learned's cost note); no memory.
    bool learnedStaticGuard = false;
    // v3Motion (0..kV3MotionMax, default 0): V3's motion detection. 0 = V3's own, exactly as without the setting (byte-identical output); 1 = V3.5, the block search with
    // confidence-weighted regularisation of the block fields and the dense field blended against a locally linear field. Only MotionVersion::V3 reads it (others ignore it).
    // Runtime: setSettings() at any time, from the next recordEstimate; the first time it is 1, setSettings creates V3.5's pipelines (no GPU wait).
    // The field sits in the padding byte before flowScale: sizeof(Settings) stays 164. A value above kV3MotionMax is refused. v3MotionActive() says whether V3.5 runs.
    // Combined with: v3Blend (the nets were trained on V3's field and read V3.5's; Rgba8 / Bgra8 / Rgb10 only, else the rule blend with V3.5's motion), v3Guard (Guard corrects
    // V3.5's dense field; V2Motion replaces it by V2's), blur, UI protection and debugView = Motion (they follow the field V3.5 produces) and every flowScale. v3ColourWindow is
    // ignored while v3Motion is 1 (V3.5 has its own colour weights; the hook (j) pipelines are not combined with V3.5's). gpu/V3.md 3.18.
    uint8_t v3Motion = 0;

    // ---- structural: init() or reconfigure() only (re-creates buffers; retire rule of resize()) ----
    // Motion estimation runs at 1/flowScale of the frame size: 1, 2 or 4. 2 = quality (default);
    // 4 = performance (1440p: ~40 % less total time at 2x, ~30 % at 4x; can miss thin/fine motion detail);
    // 1 = full res (1080p 2x: ~2.3x the time, not better on the test clips). MotionVersion::Learned takes 2 only.
    uint32_t flowScale = 2;
    // Size of the motion pyramid's coarsest level: levels are added (each half the size) while the smaller side of the
    // next one is at least pyramidMinSide. [16, 256]; default 48. Smaller = more levels = longer reach (see searchRadius),
    // more cost and more risk of a wrong coarse match; larger = fewer levels. Applies to every MotionVersion (the buffers
    // follow it; Learned does not use the pyramid).
    uint32_t pyramidMinSide = 48;
};

struct InitInfo {
    VkPhysicalDevice phys = VK_NULL_HANDLE;
    VkDevice device = VK_NULL_HANDLE;
    PFN_vkGetDeviceProcAddr gdpa = nullptr;   // all device functions are loaded through this
    uint32_t width = 0, height = 0;           // >= kMinSize each
    // The format of the views you pass, which also picks the Format (see there): B8G8R8A8_UNORM or R8G8B8A8_UNORM
    // (default; 8-bit UNORM, never _SRGB), A2B10G10R10 / A2R10G10B10 UNORM_PACK32, R16G16B16A16_SFLOAT, or for the
    // two-plane formats the format of the Y plane view (R8_UNORM / R16_UNORM). Anything else -> init false.
    VkFormat viewFormat = VK_FORMAT_B8G8R8A8_UNORM;
    // Required (instance-level, cannot come from gdpa): used to put the buffers in DEVICE_LOCAL memory.
    // init() returns false if null.
    PFN_vkGetPhysicalDeviceMemoryProperties getMemProps = nullptr;
    // Optional (instance-level): lets init() check that the device can use a non-Rgba8 format (sampled with linear
    // filtering and storage, for the views you pass and for the library's own clean copies) and refuse it with a reason
    // (Interpolator::initError()). Null = no check, the host vouches for it. Never consulted for Rgba8.
    PFN_vkGetPhysicalDeviceFormatProperties getFormatProps = nullptr;
    // Optional (instance-level, Vulkan 1.1): lets the library check that the device's subgroups can run MotionVersion::V2 (the
    // compute stage with the basic, vote, arithmetic, shuffle and clustered subgroup operations, subgroups of at least 16 lanes)
    // and refuse V2 with a reason (initError(); setSettings() / reconfigure() refuse it too, settingsError(const Settings&) says
    // why). Null = no check, the host vouches for it. V1 never needs it. Also gives the device limits a frame size is checked
    // against (Interpolator::sizeError(); null: the limits every device has).
    PFN_vkGetPhysicalDeviceProperties2 getProps2 = nullptr;
    VkPipelineCache pipelineCache = VK_NULL_HANDLE;
    // RgbaF16 only. Fixed at init (it is baked into the pipelines): a stream does not change its encoding.
    Transfer transfer = Transfer::Encoded;
    float linearWhiteNits = 80.0f;   // Transfer::Linear: the luminance of the value 1.0 (80 = scRGB). (0, 10000]
    // Nv12 / P010 only: how the planes encode colour. Defaults: BT.709, limited (video) range.
    YuvMatrix yuvMatrix = YuvMatrix::Bt709;
    bool yuvFullRange = false;
    Settings settings{};                      // init() returns false if Interpolator::settingsError(settings, format) (initError() says why)
};

class Interpolator {
public:
    // false -> the object is not usable (record() is a no-op returning false); skip frame generation
    // for this surface. Fails for sizes below kMinSize, unsupported formats, null getMemProps, or
    // any Vulkan creation/allocation failure.
    // init() on a live object and destroy()/resize() free resources that earlier records use: the
    // caller must guarantee every previous record has retired first (fence/timeline wait, or
    // vkQueueWaitIdle/vkDeviceWaitIdle; resolution changes are rare).
    bool init(const InitInfo&);
    // Why the last init() returned false (a string literal); null after a successful init or before any.
    const char* initError() const { return err_; }
    // The active format (Rgba8 if not initialised).
    Format format() const;
    void destroy();
    // Re-creates the size-dependent buffers. Same retire rule as above. On false the object stays
    // alive but holds no size (record() returns false) until a later resize() succeeds.
    // viewFormat may change only within the same Format (B8G8R8A8 <-> R8G8B8A8, A2B10G10R10 <-> A2R10G10B10): the pipelines
    // belong to the format chosen at init(); another Format needs a new init() (false here).
    bool resize(uint32_t w, uint32_t h, VkFormat viewFormat);

    // Settings (see struct Settings). validate(): true if every field is finite and in range.
    static bool validate(const Settings&);
    // validate() plus the rules that depend on the Format: null if the settings are valid for `format`, else why not (a string
    // literal). init(), setSettings() and reconfigure() refuse what it refuses (init() with this as initError()); a host whose
    // setSettings() returned false can ask it why. (No setting depends on the Format today: both motion versions run every Format.)
    static const char* settingsError(const Settings&, Format format);
    // The same for this object: the active format's rules plus the device's (InitInfo::getProps2: MotionVersion::V2 needs the
    // subgroup support listed there) plus the held frame size's under these settings (sizeError()). What setSettings() and
    // reconfigure() refuse; null if not initialised and the settings are valid.
    const char* settingsError(const Settings&) const;
    // Null if this object (its settings, its device's limits from InitInfo::getProps2) can hold a w x h frame, else why not (a
    // string literal): below kMinSize, beyond the device's maxImageDimension2D, more than 2^30 pixels, a buffer beyond its
    // maxStorageBufferRange or a dispatch beyond its maxComputeWorkGroupCount (both grow with the size / flowScale^2). init() fails
    // with this as initError(), resize() refuses what it refuses. Without getProps2 the dispatch limit is the 65535 every device
    // has and the buffer limit 4 GiB - 1. RX 7900 XTX (maxImageDimension2D 16384, 4 GiB - 1 buffers): both motion versions take
    // every size up to 16384 x 16384 at flowScale 2 and 4, at flowScale 1 up to 12288 x 12288 (16384 x 16384 needs buffers past
    // 4 GiB there); 7680 x 4320 (8K) fits everywhere. See INTEGRATION.md "Formats".
    const char* sizeError(uint32_t width, uint32_t height) const;
    // The box size (pixels) a frame of w x h gets under these settings: the explicit uiBoxWidth/uiBoxHeight, else the
    // square from uiBoxHeightFrac (or the legacy uiCrosshairArea). The same numbers the library protects; for a host
    // preview. Does not check validity.
    static void boxSize(const Settings&, uint32_t w, uint32_t h, uint32_t* boxW, uint32_t* boxH);
    // The box rectangle {x, y, w, h} in the frame: boxSize() centred on the frame centre plus uiBoxOffsetX/Y, clamped into the frame.
    // The only place UI can be DETECTED. Does not check validity.
    static void boxRect(const Settings&, uint32_t w, uint32_t h, int32_t rect[4]);
    // How many pixels past the box the active mode protects: 2 (Crosshair), 1 (CrosshairV2), 0 (Off, WholeScreen). Depends only on
    // Settings::uiProtection.
    static uint32_t boxMargin(const Settings&);
    // The working rectangle {x, y, w, h}: boxRect() grown by boxMargin() on every side and clamped to the frame. Everything
    // the box protects lies inside it (the mask, the inpaint, the paste-back); detection stays inside boxRect(). For a host
    // preview of the area that is actually protected. Does not check validity.
    static void workRect(const Settings&, uint32_t w, uint32_t h, int32_t rect[4]);
    // Runtime change: applies the runtime fields (the UI-protection ones too) to every record*() recorded after this call (each record
    // copies them into its own push constants, so in-flight and already-recorded work keeps its values;
    // no retire needed). Returns false and changes nothing if the object is not initialised, the settings
    // are invalid (settingsError() for the active format says why), or flowScale or pyramidMinSide differs from the active one (that needs
    // reconfigure()). Switching Settings::motionVersion drops the current estimate (see there).
    bool setSettings(const Settings&);
    // Structural change (flowScale, pyramidMinSide) plus the runtime fields. If flowScale or pyramidMinSide changes it re-creates the
    // size-dependent buffers: same retire rule and failure behaviour as resize(), and the next synth needs a
    // new recordEstimate(). Returns false and changes nothing if the object is not initialised or the
    // settings are invalid (settingsError() for the active format).
    bool reconfigure(const Settings&);
    // The active settings (defaults if not initialised).
    Settings settings() const;
    // True if the next V3 synthesis would run the learned-blend build under the active settings: motionVersion V3, v3Blend != 0, v3DetailSplit off and a blend build for
    // this Format (Rgba8 / Bgra8, Rgb10). False if not initialised. For a host's status line (a non-zero v3Blend alone does not mean the nets run).
    bool v3BlendActive() const;
    // True if the next V3 estimate would run V3.5's motion passes (gpu/V3.md 3.18): motionVersion V3, v3Motion != 0 and V3.5's pipelines created. False if not initialised.
    // For a host's status line (a non-zero v3Motion alone does not mean V3.5 runs: every other motion version ignores it). Every Format, flowScale, size and v3Blend /
    // v3DetailSplit / blur / UI protection / debugView setting runs it; v3Guard V2Motion runs it too, but V2's field then replaces V3's dense field, so V3.5 only shows
    // through the pair's statistics there (a few per cent of the output bytes); with v3ColourWindow on, V3.5 runs and the colour-window variants of the search and dense passes
    // are not used (V3.5 has its own colour weights).
    bool v3MotionActive() const;

    // Call once per command buffer / submission, before its first record*() call: resets the
    // per-submission counts of both descriptor rings (see "Descriptor rings" below).
    void beginFrame();

    // Frame generation for one real pair (prev, curr) is split in two:
    //   recordEstimate(prev, curr)        passes 1-8 (motion estimate), once per real pair
    //   recordSynth(prev, curr, out, t)   the generated frame at time t, any number of times after one
    //                                     recordEstimate, each into its own out (N x: t = k/N, k = 1..N-1)
    //   record(prev, curr, out, t)        = recordEstimate + recordSynth (2x: t = 0.5)
    //
    // All views: 2D, single mip/layer, the same size as init/resize, format viewFormat (a Frame of the two-plane formats:
    // `view` = the Y plane view at full size, `chroma` = the CbCr plane view at half size, rounded up), i.e. an 8-bit
    // UNORM view for Rgba8 (an _SRGB view gives wrong luma), VK_IMAGE_LAYOUT_GENERAL on entry and exit. The "Formats"
    // section of INTEGRATION.md has the host contract per format (image flags, plane views, device features).
    // prev/curr: SAMPLED usage, already made readable by the caller. out: STORAGE usage, caller-owned (for the two-plane
    // formats both plane views of out are written: Y at full, CbCr at half resolution).
    //
    // recordEstimate ends with a COMPUTE -> COMPUTE barrier on the library's own buffers. recordSynth ends
    // with a COMPUTE_SHADER SHADER_WRITE -> COMPUTE_SHADER SHADER_READ memory barrier (valid on a
    // compute-only queue). Other consumers of out (fragment, transfer) need the caller's own barrier.
    // Synths of one pair share internal scratch (field at t, mismatch, counter) and are serialised by
    // barriers, in recording order; each one's out is complete when its own record ends.
    //
    // t in (0, 1). t == 0.5 is exactly the 2x midpoint path. V1, V2, Learned: every fallback (per pixel, scene cut, more than
    // Settings::globalFallback untrusted, default 15 %) presents the nearer real frame: prev for t <= 0.5, curr for t > 0.5.
    // MotionVersion::V3 never presents a real frame in place of an in-between, except at a scene cut when Settings::v3SceneCut > 0
    // (default 0 = never): its failed-estimate fallback and its weak spots are smeared along the motion (gpu/V3.md 3.12, 3.14).
    //
    // Descriptor rings: recordEstimate takes the next of kSetRing estimate sets, recordSynth the next of
    // kSetRing synth sets; record() takes one of each. A call returns false and records nothing (out
    // untouched, so the caller must not substitute it) if the object is not initialised, t is outside (0, 1),
    // or its ring already gave out kSetRing sets since the last beginFrame() (asserts in debug builds).
    // With Settings::v3Guard on (V3) a recordEstimate takes TWO estimate sets (the guard's V2 estimate has its own descriptor set): at most
    // kSetRing / 2 estimates per beginFrame(), the next returns false like any overflow.
    // The caller must also keep the estimates and the synths of all not-yet-retired submissions
    // <= kSetRing each, in total. With protection on, recordObserve takes 1 (Crosshair) or 2 (WholeScreen)
    // sets of a third ring of kUiSets, and so does every recordSynth (plus an implicit observe in a
    // recordEstimate): keep those per beginFrame() and per not-yet-retired submission <= kUiSets too. While Settings::debugView is UiMask / UiClean every
    // recordSynth takes up to 2 more (4 in all, the call is refused when they do not fit); Motion takes none.
    // recordSynth also returns false if no recordEstimate was recorded since init/resize, or if prev/curr
    // are not the views of the latest recordEstimate (it always uses the latest estimate).
    bool recordEstimate(VkCommandBuffer cb, Frame prev, Frame curr);
    bool recordSynth(VkCommandBuffer cb, Frame prev, Frame curr, Frame out, float t);
    bool record(VkCommandBuffer cb, Frame prev, Frame curr, Frame out, float t = 0.5f);

    // ---- Motion blur ----
    // recordSynthBlur(cb, prev, curr, out, t0, t1): out = the weighted average of Settings::blurSamples sub-frames of
    // the latest recordEstimate's pair, at t_k = t0 + (t1 - t0)(k + 0.5)/N, k = 0..N-1 (the midpoints of N equal slices: windows that tile, e.g. [0, .5] and
    // [.5, 1], share no sample, so no real frame is counted twice), with Settings::blurWeights.
    // 0 <= t0 <= t1 <= 1 (else false). A sub-frame is exactly what recordSynth(t) would have produced (the same
    // fallbacks per sub-frame: per pixel trust ramp, scene cut, more than globalFallback untrusted -> the nearer real
    // frame); t <= 0 / t >= 1 is the real frame prev / curr (with blur on and t0 < t1 no sample is ever exactly 0 or 1, so every sample is a synthesis). Each
    // sub-frame is rounded to 8 bit like a recordSynth output, the average is rounded once.
    //   N >= 2 and t0 < t1: the midpoint rule above. t0 == t1, or blur off (blurSamples < 2): one instant, t1 (NOT the
    //   window centre: that keeps the point case equal to recordSynth(t1)): the same as recordSynth(t1) (t1 = 0 / 1: a copy of
    //   prev / curr). With blur off and t0 < t1 the window collapses to its END t1: a host that centres its window
    //   on the output's t should call recordSynth(t) itself while blur is off.
    // Cost: the estimate is shared by every output of the pair; the per-sample work (field lookup, mismatch) is one
    // dispatch each for all samples, one more resolves and averages them (a sub-frame is never stored) and a last one
    // applies the whole-frame fallback if a sample needs it: 4 dispatches whatever N is (see INTEGRATION.md).
    // UI protection: the patch is applied AFTER the average, so a protected crosshair/HUD is the exact real pixels
    // while the world around it is blurred.
    // Rings: takes ONE synth set (not one per sample) and the same UI sets as recordSynth. Same preconditions and
    // refusals as recordSynth (no estimate, prev/curr not the estimate's, ring full), plus false if the scratch
    // cannot be allocated. Like recordSynth: out in GENERAL, written by the last pass, SHADER_WRITE -> SHADER_READ barrier.
    bool recordSynthBlur(VkCommandBuffer cb, Frame prev, Frame curr, Frame out, float t0, float t1);

    // ---- Static UI protection (Settings::uiProtection != Off) ----
    // The library keeps, per real frame it has "observed", its own clean copy (UI inpainted out) and the
    // mask of the still pixels. recordEstimate/recordSynth then read the clean copies, and every synth ends with
    // out = mix(out, real pixel, mask) over the masked area, reading the real pixels from the `curr` view you pass.
    // Your views are only read; they stay yours.
    //
    // recordObserve(cb, frame): call it ONCE for every new real frame, when `frame` already holds its final
    // pixels (same layout/usage rules as prev/curr), in presentation order, and for EVERY real frame, also those
    // you will not interpolate: the stillness counters compare consecutive real frames, so a skipped frame
    // costs the counters (a gap makes them compare the frames on either side of it: UI that did not change still
    // counts as still, only the exact "N consecutive frames" is lost). Call it after the frame's pixels are
    // written and before the recordEstimate that uses it as curr. Returns true (recording nothing) with
    // protection Off. Returns false and records nothing if the object is not initialised, a descriptor ring is
    // full (see below) or the first-use allocation failed (protection then stays off for that frame: do not
    // call recordEstimate on the frame expecting a protected result; calling it is still valid and unprotected).
    // A false return also forgets the entry an earlier observe of the same view left (task 112): the view holds new
    // pixels, so a pair with it runs unprotected and a synth of a pair estimated from the old entry returns false. A
    // recordTrack forgets it the same way. A change of uiProtection or of its box (setSettings / reconfigure) drops
    // the estimate like a motion version switch: recordSynth returns false until the next recordEstimate.
    // `frame` is the cache key: when a view is observed again, its earlier entry is replaced, so a host that reuses
    // views (a ring of images) MUST observe each new content, or the library would pair new pixels with a stale mask.
    // At least kUiFrames = 3 observed frames are kept (LRU by observe order; Settings::uiHistory keeps more): the
    // newest pair AND the pair before it stay usable (a host that synthesises an older pair after the newest frame
    // arrived). recordEstimate(prev,
    // curr) / recordSynth need both views to still be among them, and recordSynth that nothing evicted them
    // since the estimate (observing 2 more frames would): else they return false and record nothing.
    //
    // Implicit observe: a host that never calls recordObserve still works. Then recordEstimate observes `prev`
    // if the library has not seen that view, and `curr` if it is not the most recently observed view (so pairs
    // (A,B), (B,A), (A,B)... or a ring of views work). Caveats: a view that receives new content under the same
    // handle is not noticed (stale mask: always call recordObserve then), a frame that is never in an estimate pair
    // is never seen by the counters, and a host that estimates an older pair after a newer frame would re-observe
    // it (so such hosts must observe explicitly). Once recordObserve has been called, estimates no longer
    // observe implicitly: a pair of which a view has not been observed (protection was just switched on, an
    // observe was skipped, the entry was evicted) is simply interpolated unprotected, as with Off.
    bool recordObserve(VkCommandBuffer cb, Frame frame);

    // ---- CrosshairV2 (Settings::uiProtection = CrosshairV2) ----
    // The crosshair box only (no WholeScreen variant), same API and host contract as Crosshair (explicit / implicit observe, recordTrack,
    // uiHistory, the box settings), a different algorithm. V1 stays unchanged next to it. Built from what V1 gets wrong on the user's CS2
    // recordings (white specks and patterns that move with the picture inside the protected area; measurements in INTEGRATION.md), and
    // from the "doubled crosshair" that a first version of V2 (and Off) still showed (point 4):
    //   1. it READS THE INPAINTED CLEAN COPY IN THE COLOUR WARP (~61 % of V1's artifact pixels): a pixel inpainted in prev's copy but real
    //      in curr (a mask that shrinks) is warped as 8-direction streaks. V2 has no inpaint and no clean copy: the estimate and every
    //      colour pass read the host's own frames (and, but for point 4, the generated frame would be bit-identical to Off everywhere but
    //      the pasted pixels).
    //   2. it PASTES curr'S PIXELS ONTO PIXELS THAT CHANGED IN THE PAIR (~37 %): the half-alpha ring and the hard grow. V2 pastes a pixel
    //      only if max channel |curr - prev| <= uiStillThreshold for the pair being synthesised (the pair gate), at full strength.
    //   3. its MASK FLICKERS (879-3378 px flip per frame with a 249 px box, ~20 with 27 px): a pixel that was masked for 8 frames drops
    //      out on one noisy frame. V2 enters a pixel after uiStillFrames still AND contrasty frames, but leaves it only after
    //      uiLeaveFrames consecutive changed frames, and re-enters at once (uiReentryFrames) when it shows its confirmed colour again.
    //   4. THE WARP COPIES THE CROSSHAIR ("doubled crosshair", also in Off and in the first V2). A generated pixel blends a tap of prev at
    //      p - 2t*h with a tap of curr at p + 2(1-t)*h (h = the half-vector); where the background pans, a tap that lands on the static
    //      crosshair carries it to crosshair +- motion*t: a second, full-strength crosshair next to the real one (the user's CS2 report:
    //      "major artifacting ... doubled crosshair", a copy ~16 px to the side). The paste only restores the real crosshair at its own
    //      place. V1 avoids it by warping inpainted copies. V2 REJECTS THE TAP: when a tap lands on a UI pixel of ITS OWN frame (the V2
    //      mask of that frame, bilinear footprint; in 4:2:0 the footprint of the chroma taps) and the other tap does not, both take the other
    //      frame's tap (shaders/ui_reject.glsl, in mismatch() and warpChroma(), also in the blur passes); both on UI or neither: unchanged.
    //      The library binds the pair's masks itself; a host does nothing. Outside the work rectangle plus the motion reach, the generated
    //      frame is still bit-identical to Off (without the fill). Cost: ~0.005 ms per pair at 1280x960 (RX 7900 XTX).
    // Per observed frame, per box pixel (full resolution, one state machine, 4 state words per pixel, no per-frame mask history; the
    // 1 px ring around the box keeps only the previous original and the pair-gate flag, so it can be pasted but never detected):
    //   still      = max channel |new - previous original| <= uiStillThreshold            (the V1 test, in the format's 8-bit-equivalent levels)
    //   contrasty  = max channel |I - median7x7(I)| >= uiContrastThreshold                (a crosshair has an edge, a flat background does not)
    //   out of the mask: counts consecutive still-and-contrasty frames, enters at uiStillFrames; or enters at once after
    //                    uiReentryFrames consecutive (contrasty) frames in the colour it was last confirmed in
    //   in the mask:     counts consecutive changed frames, leaves at uiLeaveFrames; while still it refreshes the confirmed colour
    //   mask = the pixels in the mask plus a hard 1 px grow (8-neighbourhood, binary; the grow may reach 1 px past the box: see
    //   boxMargin()). Each mask pixel is PASTED (out = real curr pixel)
    //   only if it is unchanged in this pair, else it is left to the interpolation (and still counts as UI for the optional fill).
    // The previous original is the frame observed (or tracked) just before, so the pair gate compares each frame with its predecessor in
    // observe order: call recordObserve / recordTrack for every real frame, as always. recordSynthBlur pastes after the average with the
    // same gate. recordTrack runs the very same state-machine pass and nothing else: the state after N tracked frames is the state after N
    // observed ones, hysteresis counters and confirmed colours included. Works for every Format: the thresholds are 8-bit-equivalent levels
    // (YUV: the contrast difference is converted to R'G'B' levels like the mismatch metric; stillness is on the Y/Cb/Cr codes as in V1).
    // Memory: no clean copy (V1: 4 B/px per kept frame); one mask per kept frame (1 B per work-rectangle pixel, workRect()) and 16 B per work-rectangle pixel of shared state.
    // Cost: observe = one pass over the box (a 7x7 median per candidate pixel, only where it can matter) + the mask pass; no inpaint, no
    // whole-frame copy. With uiEstimateFill: two more tiny passes in recordEstimate.
    // Limits: the crosshair must be opaque and static. A semi-transparent crosshair (its pixels change with the background behind it) and a
    // crosshair that changes shape every frame (a spread that follows movement or recoil) stay unprotected while it changes: its changed
    // pixels are never pasted, by design, and it re-enters uiReentryFrames / uiStillFrames frames after it settles. In 4:2:0 formats
    // (Nv12, P010) the chroma of an edge pixel is shared with the moving background, so a few edge pixels count as changed. No clean copy
    // also means nothing hides the crosshair from the optical-flow vote of the blocks around it unless uiEstimateFill is on (what that
    // leaves is flow noise near the crosshair, not a copy of it: the tap rejection removes the copy).
    // Host: add the enum value, set the settings you expose (the defaults are the tuned ones), keep calling recordObserve / recordTrack.

    // recordTrack(cb, frame): the cheap sibling of recordObserve for a real frame the host passes THROUGH without
    // generating (pacer reason GameTooFast / Off / CostGuard ...). It advances ONLY the stillness state (the box's
    // per-pixel counters and, in WholeScreen, the 1/2-res cell counters, with their "previous original" values) with
    // the very same shaders and thresholds an observe uses, and nothing else: no clean copy, no mask, no inpaint, no
    // entry in the kept-frame set (so nothing is evicted and nothing is allocated). The state after N tracked frames
    // is exactly the state after N observed ones.
    // Why: a host that is idle for a while (the game is fast enough, the guard paused generation) and then starts
    // generating again must not find a crosshair or HUD that "has not been still for uiStillFrames frames yet": the
    // user's words were "make sure that it still keeps track of like static UI elements, like the crosshair, even when
    // it's temporarily deactivated because the FPS is high enough. Then it should still keep track of the crosshair so
    // it doesn't start shifting around once it starts generating frames again." Without it a UI element that changed
    // during the idle stretch (or a library that was reset) needs uiStillFrames new real frames after the restart
    // before it is masked again, and until then it can shift.
    // Call it ONCE per new real frame instead of recordObserve while not generating (a frame is tracked OR observed,
    // never both: a second pass over the same pixels would count them twice). Then, when generation resumes, call
    // recordObserve on the next real frames as usual: the counters are warm, so the first pair that is synthesised
    // (both frames observed) already has the full mask. The frame that was only tracked has no clean copy and cannot be
    // a member of a pair; a host that wants to interpolate its very next frame against it observes that one instead.
    // Same contract as recordObserve otherwise: protection Off -> returns true and records nothing; false (and nothing
    // recorded) if not initialised, a descriptor ring is full (it takes the same 1 / 2 sets of the kUiSets ring) or the
    // first-use allocation failed. `frame` is only SAMPLED (the host's own image, GENERAL layout, final pixels); it
    // needs no storage usage and the library keeps no reference to it. A change of frame size / format (resize) or of
    // the box restarts the counters, as for an observe. Works for every Format. Cost, 2560x1440 (RX 7900 XTX, GPU): Crosshair ~0.004 ms, WholeScreen ~0.027 ms (about 3 % / 20 % of recordObserve).
    // Not for hosts that rely on the implicit observe (never call recordObserve): recordEstimate would count a tracked
    // frame a second time.
    bool recordTrack(VkCommandBuffer cb, Frame frame);

    // Frees the clean copies that Settings::uiHistory no longer keeps (they stay allocated, unused, when it is
    // lowered, so a later raise costs nothing). Retire rule of resize()/destroy(): every earlier record must have
    // retired (the freed images may be in a submission still running), so call it where the host already waits for the
    // GPU, e.g. after the depth has stayed lower for a while. No-op if nothing is unused. resize()/reconfigure()
    // with a new size/flowScale/pyramidMinSide/destroy() free everything anyway.
    void releaseUnusedUi();

    // Frees the pipelines and buffers of the motion versions that Settings::motionVersion no longer selects (they stay
    // allocated, unused, when it is switched, so switching back costs nothing). Retire rule of resize()/destroy(): every earlier
    // record must have retired (the freed pipelines and buffers may be in a submission still running), so call it where the host
    // already waits for the GPU, e.g. after the version has stayed switched for a while. No-op if nothing is unused. Selecting a
    // freed version again creates its resources anew (setSettings, see Settings::motionVersion). destroy() frees everything anyway.
    void releaseUnusedMotion();

    // Profiling (test/benchmark only): timestamps after every pass group. recordEstimate (or record)
    // starts a new profile, recordSynth appends its passes to it. Returns false if the query pool cannot
    // be created (profiling then stays off).
    bool setProfiling(bool on);
    // Reads the last profile (waits for results). Fills names + GPU ticks per pass group
    // (multiply by VkPhysicalDeviceLimits::timestampPeriod for ns). Returns false if unavailable.
    // With protection on the profile also holds "ui_detect" (stillness + masks + the clean copy) and
    // "ui_inpaint" (both recorded by recordObserve; a profile opened by an observe is continued by the next
    // recordEstimate) and "ui_patch" (the paste-back, per recordSynth). recordSynthBlur adds "blur lookup", "blur mismatch", "blur resolve"
    // (the average of all samples) and "blur fixup" (the whole-frame fallback check, a no-op in the normal case), then "ui_patch".
    // MotionVersion::V2: its estimate ends after the levels, then "field clean" (once per estimate: re-pick, refinement, clean-up);
    // Quality adds "pixel field", "splat" and "coverage" (once per estimate); per synth "morph" / "blur morph" and "fallback" (its
    // fix-up). MotionVersion::Learned: after "luma", "duplicate test", "net pyramid", "net level 4" .. "net level 0" and "net output"
    // (the field and the SAD; "net output + zero test" with Settings::learnedZeroTest), then V1's synth passes, with
    // Settings::learnedStaticGuard plus "static guard" after "fallback" / "blur fixup" (before "ui_patch").
    bool readTimings(std::vector<const char*>& names, std::vector<uint64_t>& ticks);

    // Debug / test only (bench/score), read-only: changes no output and no state. Records a copy of the latest recordSynth's
    // (or record's) whole-frame decision inputs into dst (TRANSFER_DST usage) at dstOffset: 2 uint32 = [untrusted pixels (trust
    // ramp past its midpoint), finest-level SAD sum x 256 (from the estimate)]. Preceded by a COMPUTE write -> TRANSFER read
    // barrier; the caller adds its own TRANSFER -> HOST barrier. The global fallback fires when untrusted > globalFallback x W x H,
    // the scene cut when sadSum / 256 / debugSadBlocks() > sceneCutSad. Both counts are computed whatever those settings are.
    // Not meaningful after recordSynthBlur. V2 (both modes): untrusted = the pixels of the 8x8 tiles whose mean mismatch is past the
    // midpoint, SAD sum = its own (the re-picked, refined block vectors' SADs). False if not initialised.
    bool recordDebugCounters(VkCommandBuffer cb, VkBuffer dst, VkDeviceSize dstOffset);
    uint32_t debugSadBlocks() const;   // the scene-cut mean's block count (finest pyramid level); 0 if not initialised
    // Debug / test only (fgtest --dump), read-only like recordDebugCounters: copies the latest record's / recordSynth's maps into dst at
    // dstOffset, laid out as debugMapLayout() says: the block field the per-pixel choice read (bw x bh vec2, finest level after
    // sub-pixel), the per-pixel half-vector field on the midpoint grid (fw x fh vec2) and the packed full-res mismatch e (one byte per
    // pixel, eStride words per row, 4 pixels per word, low byte first; e of the latest synth, before the 7x7 box). Preceded by a
    // COMPUTE write -> TRANSFER read barrier; the caller adds its own TRANSFER -> HOST barrier. False if not initialised.
    // V2 Performance (same layout): the block slot holds the cleaned block field its morph uses; the per-pixel field and e (it has
    // neither) are zero. V2 Quality (same layout): the cleaned block field, its per-pixel field, and at the start of the e part its
    // coverage, fw x fh uint32 (cP | cC << 11 | static-overlay mask << 22; flowScale >= 2, else zeros), see gpu/fgmaps.py.
    struct DebugMapLayout {
        uint32_t W, H, fw, fh, bw, bh, fscale, eStride;   // eStride in uint32 words
        VkDeviceSize blockOff, pixOff, eOff, size;          // byte offsets in dst (relative to dstOffset) and the total size
    };
    bool debugMapLayout(DebugMapLayout& l) const;
    bool recordDebugMaps(VkCommandBuffer cb, VkBuffer dst, VkDeviceSize dstOffset);
    // (MotionVersion::Learned has no block field: the block slot of recordDebugMaps is zero, the per-pixel field is the net's.)

    // Debug / test only (gpu/v3test.cpp): MotionVersion::V3's estimate. All return false unless the selected version is V3 and a size is held.
    // recordDebugV3(): copies the latest V3 estimate into dst (TRANSFER_DST usage) at dstOffset, laid out as debugV3Layout() says: a header of
    // 16 uint32 [0 magic 'V3DB' = 0x42443356, 1 version = 1, 2 W, 3 H, 4 fw, 5 fh, 6 bw, 7 bh (level-0 8x8 block grid), 8 flowScale, 9 number of
    // levels, 10 G.mode (0 normal, 1 scene cut), 11 G.unsureCount, 12 G.failMix (float bits), 13 the scene-cut divergence D (float bits; v3_decide), 14 the t of T-field slot 0 (float bits; version 2, task 109), 15 spare], then fw*fh vec2 each (flow px, all
    // full prev->curr vectors): FF[0] (F01, prev's grid, filled), FF[1] (F10, curr's grid), FD[0], FD[1] (dense, before the fill); then fw*fh
    // uint32 each: MAP[0], MAP[1] (cost8 | e8 << 8 | amb8 << 16 | g8 << 24), S (the static-structure mask, float bits); then BLK, the block
    // records of every level (V3B_FLOW's first region: per level l, direction d, slot p, gw_l*gh_l vec4 (vx, vy, cost, amb); gpu/V3.md
    // section 4); then G words 0..63, the cells (s8, E, C), and (version 2, task 109) T-field slot 0 (fw*fh x 4 words: packHalf2x16(gA), packHalf2x16(gB),
    // packUnorm4x8(oA, holeA, uA, 0), packUnorm4x8(oB, holeB, uB, 0): the latest synth's), and (task 161) 200 words of G from word 3896 (V3.5: the 12 regional camera models of the last level that fitted them, words 3900 + 8 r: a0 a1 a2 b0 b1 b2 (float bits), reliability, valid; zero at v3Motion = 0; words 4000 and up: the road diagnosis counters of a V35_DIAG build). Preceded by a COMPUTE write -> TRANSFER read barrier; the caller adds its own TRANSFER -> HOST barrier. In the skeleton build
    // (no estimate yet) everything is zero, except the flows of a recordDebugV3Inject, which FF and FD hold unchanged.
    struct DebugV3Layout {
        uint32_t W, H, fw, fh, bw, bh, fscale, nLevels;
        uint32_t lw[16], lh[16], lgw[16], lgh[16];   // per level: size and 8x8 / 4x4 block grid (gpu/V3.md section 2)
        VkDeviceSize ff0, ff1, fd0, fd1, map0, map1, s, blk, blkLevel[16], g, cells, tf, v35, size;   // g: the first 64 words of the state G, after the BLK arrays (step E2: domValid / affValid at word 6, dom[4] at 8, aff[6] at 16, wide counters at 25 / 26)   // byte offsets in dst (relative to dstOffset), blkLevel[l] = BLK of level l (4 arrays: (d, p) = (0,0), (0,1), (1,0), (1,1))
    };
    bool debugV3Layout(DebugV3Layout& l) const;
    bool recordDebugV3(VkCommandBuffer cb, VkBuffer dst, VkDeviceSize dstOffset);
    // recordDebugV3Inject(): records the V3 estimate with the flow SEARCH replaced by the caller's flows (as recordEstimate otherwise: same Frame
    // rules, rings and UI plumbing; the next recordSynth(t) is the normal synthesis). f01 / f10: a VkBuffer (TRANSFER_SRC usage) holding fw*fh
    // vec2 each (flow px, full prev->curr / curr->prev vectors on prev's / curr's grid, debugV3Layout's fw, fh) at the given byte offsets; the
    // buffer must be alive until the record retires. The flows are copied into FD[0..1] and FF[0..1], then the estimate's tail runs on them (v3_dense in inject mode,
    // occlusion, fill; later enclose, decide).
    bool recordDebugV3Inject(VkCommandBuffer cb, Frame prev, Frame curr, VkBuffer flows, VkDeviceSize f01Off, VkDeviceSize f10Off);
    // recordDebugV3Weights(): a recordSynth(t) (same rules, same output) that also copies the weight stage's records (gpu/V3.md 3.16: 28 floats per
    // output pixel, the net's input and target) into dst (TRANSFER_DST usage) at dstOffset: every debugV3WeightsLayout().stride-th pixel of the raster
    // (pixel index y * W + x = k * stride), count of them, 112 bytes each: CAp CAc CBp CBc (12 floats: the taps' working values), oA holeA uA oB holeB
    // uB t lenA lenB sigma (10; sigma = the static weight that pulled the pixel to the zero-vector blend, 0 away from overlays), w0..w3 s (5), one
    // zero. maxPixels = the most records wanted (0: 65536; at least the whole frame when it is smaller). The first call with a larger count grows
    // V3's T-field buffer by the slots the records need (a test aid: 1080p flowScale 2 takes 8.3 MB per 74 k records). The caller adds its own
    // TRANSFER -> HOST barrier. False unless V3, the estimate's frames and a size are held.
    struct DebugV3Weights { uint32_t stride = 1, count = 0; VkDeviceSize size = 0; };
    bool debugV3WeightsLayout(uint32_t maxPixels, DebugV3Weights& l) const;
    bool recordDebugV3Weights(VkCommandBuffer cb, Frame prev, Frame curr, Frame out, float t, VkBuffer dst, VkDeviceSize dstOffset, uint32_t maxPixels = 0);

    // ---- Motion field export / import (ritz addition; not in the upstream library) ----
    // A sender runs the V3.5 motion search once and ships its level-0 block field; a viewer runs everything after the search on its OWN frames from that
    // field. Needs: motionVersion V3, v3Motion = 1 (V3.5), v3Guard Off, UI protection Off, flowScale and frame size equal on both sides (the block grids must
    // match: MotionFieldLayout::gw / gh). Nothing else in the library changes; with these functions unused the output is identical to the upstream library's.
    //
    // The field is MotionFieldLayout::bytes bytes of little-endian 32-bit words (so a host buffer of any layout copies as is):
    //   words 0..15, the header: 0 = gw, 1 = gh, 2 = flowScale, 3 = camera valid (0 / 1), 4..9 = the camera model (float bits a0 a1 a2 b0 b1 b2:
    //     x' = a0 + a1 X + a2 Y, y' = b0 + b1 X + b2 Y, the displacement prev -> curr in FLOW px at the flow-frame position (X, Y), both in [-1, 1] around
    //     its centre; an affine model, or the first valid dominant motion as a constant when no affine one fits), 10..15 = 0;
    //   then dir 0 (prev -> curr) and dir 1 (curr -> prev), each gw * gh blocks (row-major, 8 x 8 flow px each), 3 words per block:
    //     w0 = v1, the regularised vector in whole FULL-resolution pixels (int16 x | int16 y << 16; flow px x flowScale, rounded);
    //     w1 = v0, the search's own vector, same packing, present only if bit 0 of w2 is set (it differs from v1 by more than 1 flow px);
    //     w2: bit 0 = v0 present, bit 1 = HUD evidence (the still-part evidence of the zero-vector bonus; the dense pass only compares it to a threshold).
    // What the viewer does NOT receive and how it gets it: the block cost is recomputed on its own frames (mean matching term of slot 0's vector over the block,
    // shaders/v3_import.comp), the block ambiguity is 0, the camera is the effective camera above. The import validates the header against its own grid
    // (a mismatch = an all-zero field, no camera) and clamps / sanitises everything it reads: garbage values give a bad picture, never an out-of-range access.
    struct MotionFieldLayout { uint32_t gw = 0, gh = 0, flowScale = 0; uint64_t bytes = 0; };
    // false unless the conditions above hold and a size is held. bytes <= 4 * (16 + 6 * gw * gh) (1080p, flowScale 4: 60 x 34 blocks -> 49 kB).
    bool motionFieldLayout(MotionFieldLayout& l) const;
    // recordEstimate() that also copies the field into dst (TRANSFER_DST usage, offset a multiple of 4) at dstOffset. The copy is followed by a
    // TRANSFER -> HOST memory barrier, so the host reads dst after the submission's fence (invalidate it if the memory is not HOST_COHERENT).
    // estimateOnly: stops right after the level-0 regularisation (no static mask, no dense field, nothing after): about a third of the estimate; no
    // recordSynth may follow (it returns false: no estimate is held). Same Frame rules, rings and one-queue rule as recordEstimate.
    bool recordEstimateExport(VkCommandBuffer cb, Frame prev, Frame curr, VkBuffer dst, VkDeviceSize dstOffset, bool estimateOnly);
    // recordEstimate() whose search is replaced by the field in src (TRANSFER_SRC usage, offset a multiple of 4; the host's writes must be made visible,
    // e.g. by the queue submit); the passes before the search (luma, planes, histograms, level-0 features) and after it (dense, occlusion, fill,
    // enclose, decide) run on prev / curr as always, and recordSynth follows as after a normal estimate. src must stay alive until the record retires.
    bool recordEstimateImport(VkCommandBuffer cb, Frame prev, Frame curr, VkBuffer src, VkDeviceSize srcOffset);

    // ---- (ritz addition) CrosshairV2 over the WHOLE frame, detected on one machine and applied on another ----
    // Why: the stillness test needs the clean frames, the synthesis happens where only decoded ones exist. Needs uiProtection = CrosshairV2 with
    // a box that covers the frame (uiBoxWidth = uiBoxHeight = 16384) and uiEstimateFill off. The plane: H rows of (W + 31) / 32 words,
    // bit x & 31 = pixel x: in the mask (not grown) and not changed in this pair. uiPlaneBytes() = its size.
    uint64_t uiPlaneBytes() const;
    // Detecting side, instead of recordObserve / recordTrack, once per real frame in order: advances the detection by `frame` and writes the plane
    // to dst (STORAGE usage, offset 0), followed by a SHADER -> HOST barrier. Takes 2 sets of the kUiSets ring. Every Format; Nv12: stillness and
    // contrast of the brightness alone (a CbCr sample at the edge of a still element holds the moving background too).
    bool recordUiExport(VkCommandBuffer cb, Frame frame, VkBuffer dst);
    // Applying side, instead of recordObserve, for BOTH frames of a pair before its recordEstimate*: `frame`'s mask from the plane in src (STORAGE
    // usage, kept alive until the record retires). `other` = the pair's other frame: a pixel of the 1 px grow is pasted only if the two differ by at
    // most rimThreshold (8-bit levels). `other` needs STORAGE usage. 1 set. Rgba8 only. No detection state is allocated.
    bool recordUiImport(VkCommandBuffer cb, Frame frame, Frame other, VkBuffer src, float rimThreshold);
    // No mask for this frame: its pairs are interpolated unprotected. (Call it when a view got new content and no import follows.)
    void forgetUi(Frame frame);
    // Estimates never observe on their own (what the first recordObserve also switches to).
    void setUiExplicit();

    // Debug / test only (gpu/mltest.cpp): MotionVersion::Learned's internals, to verify the net against ml-fg's test vectors. Nothing
    // changes unless setDebugLearned() was called with a non-default value.
    //   lumaSrc: every Learned recordEstimate replaces the flow-res lumas P_LUMA wrote (fw x fh float32 of prev, then of curr, 0..255,
    //            tightly packed; TRANSFER_SRC usage, alive until those records retire) before the net and its SAD read them, so a test
    //            can feed the reference's lumas (cv2's 15-bit luma instead of the library's 14-bit one).
    //   stopLevel >= 0: the net stops after step stopStep of that level (0 = its 14-channel input, 1..4 = after hidden layer
    //            stopStep - 1, 5 = after the field update); the per-pixel field and the SAD sum are then not written.
    //   fieldSrc: the net's cropped field (fw x fh (x, y) float32 pairs, TRANSFER_SRC usage, alive until those records retire) is replaced
    //            by this one before the output pass (and the zero-motion test) read it, so a test can run the stage alone on a given
    //            field (SPEC.md section 8, step 7a: the vectors' pf.f32).
    //   zeroCosts: with Settings::learnedZeroTest, the zero test also writes (C(h), C(0), zero ? 1 : 0, 0) per flow pixel as float32 vec4s,
    //            row-major fw x fh, at the start of the activations (recordDebugLearned's actOff[0]; the activations are dead after the
    //            net, so the rest of the dump is unchanged).
    struct LearnedDebug { VkBuffer lumaSrc = VK_NULL_HANDLE; int stopLevel = -1, stopStep = 0; VkBuffer fieldSrc = VK_NULL_HANDLE; bool zeroCosts = false; };
    void setDebugLearned(const LearnedDebug& d);
    // recordDebugLearned(): copies the latest Learned estimate's buffers into dst (TRANSFER_DST usage) at dstOffset, laid out as
    // debugLearnedLayout() says (byte offsets relative to dstOffset): the net's state (per level l of the padded pyramid,
    // n(l) = (pw >> l) * (ph >> l) pixels: la then lc (0..1) at pyrOff[l] (level 0 = the flow-res luma / 255, correctly rounded, so
    // round(la * 1020) / 4 is the luma the net read); the field h at hOff[l], (x, y) float32 pairs in level-l pixels) and its
    // activations (region r: channel group g (channels 4g..4g+3, vec4 float32, or 4 half with learnedHalf) of level l at
    // actOff[r] + e * g * n(l), planar, e = 16 (8 half) bytes per group and pixel; the 14-channel input and hidden layers 1 and 3 in region 0, layers 0 and 2 in region 1). Preceded by a COMPUTE write -> TRANSFER
    // read barrier; the caller adds its own TRANSFER -> HOST barrier. False if not initialised or the selected version is not Learned.
    struct DebugLearnedLayout {
        uint32_t fw, fh, pw, ph, width;    // flow size, the net's padded level 0, the selected net's width
        bool half;                         // Settings::learnedHalf: a channel group is 4 IEEE half (8 bytes) instead of a vec4
        VkDeviceSize pyrOff[5], hOff[5], actOff[2], size;
    };
    bool debugLearnedLayout(DebugLearnedLayout& l) const;
    bool recordDebugLearned(VkCommandBuffer cb, VkBuffer dst, VkDeviceSize dstOffset);

    static constexpr uint32_t kSetRing = 32;
    static constexpr uint32_t kUiSets = 64;    // descriptor sets of the UI-protection passes (see above)
    static constexpr uint32_t kBlurMaxSamples = 16;   // Settings::blurSamples upper bound
    static constexpr uint32_t kUiFrames = 3;   // observed frames kept by default (clean copy + mask each)
    static constexpr uint32_t kUiFramesMax = 65;   // Settings::uiHistory upper bound (= pacing.h's kHistoryMax)
    static constexpr uint32_t kMinSize = 16;
    struct Impl;
private:
    Impl* m = nullptr;
    const char* err_ = nullptr;
};

}  // namespace framegen
