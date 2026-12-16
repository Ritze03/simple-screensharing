//! Screen capture (Linux: xdg-desktop-portal `ScreenCast` + PipeWire;
//! Windows: GStreamer's `d3d11screencapturesrc`) → H.264 encode (GStreamer) →
//! AEAD-encrypt → fragment → send, over the QUIC media-datagram plane wired
//! up in `net.rs`.
//!
//! # Pipeline
//!
//! The tee carries frames in one of two [`CaptureDomain`]s. **GPU** (Linux
//! portal capture on a machine with a working VA stack, the normal case on
//! desktop Linux) keeps everything in GPU memory:
//!
//! ```text
//! pipewiresrc (DMA-BUF) ! queue max-size-buffers=2   (see `decoupled_source`: stock xdpw)
//!   ! vapostproc video-direction=auto
//!   ! video/x-raw(memory:VAMemory),format=NV12 ! tee name=t
//!   t. ! queue leaky=downstream max-size-buffers=1 ! videorate drop-only=true ! vapostproc
//!      ! video/x-raw,format=BGRx,framerate=1/1 ! videoconvert ! video/x-raw,format=RGB
//!      ! appsink name=preview_sink
//!   (+ one dynamic branch per destination, see below)
//! ```
//!
//! and **System** (Windows, software `x264enc` machines, tests) is the
//! original CPU shape:
//!
//! ```text
//! <platform source> ! videoconvert ! video/x-raw,format=BGRx
//!   [! <vapostproc|videoflip> video-direction=auto  -- only while the source is rotated]
//!   ! video/x-raw,format=BGRx ! tee name=t
//!   t. ! queue leaky=downstream max-size-buffers=1 ! videorate drop-only=true ! video/x-raw,framerate=1/1
//!      ! videoconvert ! video/x-raw,format=RGB
//!      ! appsink name=preview_sink
//!   (+ one dynamically added branch per destination — see below)
//! ```
//!
//! See [`CaptureDomain`] for why the GPU domain exists (it is what makes
//! 120-240 fps of *unique* frames possible at all).
//!
//! That branch, plus the valve-gated own-tile live preview branch ([`live_branch`], task #78),
//! are the pipeline's only *fixed* ones. **There is no
//! fixed encoder branch**: every outgoing destination — including the first
//! — is a dynamic branch added to the same `tee` at runtime by
//! [`branch::add_branch`]:
//!
//! ```text
//!   t. ! queue leaky=downstream ! valve drop-mode=forward-sticky-events   (+ a RateCap probe on the valve's src)
//!      ! <vapostproc | videoconvert ! videoscale>
//!      ! video/x-raw[(memory:VAMemory)],format=<backend's>,width=..,height=..
//!      ! capssetter framerate=<this destination's>/1
//!      ! <x264enc|vah264enc|vah265enc|vaav1enc> bitrate=<this destination's> key-int-max=<gop>
//!      ! video/x-h264,stream-format=byte-stream,alignment=au
//!      ! appsink drop=false
//! ```
//!
//! The destination's fps is a **cap** ([`branch::RateCap`]), never a floor:
//! nothing in a branch ever duplicates a frame.
//!
//! so one capture feeds N rooms as N independently encoded and independently
//! encrypted streams (a room key can never be shared across rooms), each with
//! its own [`DestinationHandle`], its own [`destination_pump`] task, and its
//! own pause `valve` — subscriber counts are per stream, so a destination
//! nobody is watching pauses its own encoder (see [`DestCmd`]) without
//! touching any sibling destination of the same capture. See
//! `superdoc/features/stream-control.md`.
//!
//! The bracketed `video-direction=auto` stage makes a **rotated or mirrored
//! monitor arrive upright** in every destination and preview: `pipewiresrc`
//! turns the stream's `SPA_META_VideoTransform` into an `image-orientation`
//! tag, and the stage follows it (swapping width/height for 90/270). In the
//! GPU domain the source's `vapostproc` *is* that stage (it has to convert the
//! colour space anyway, so rotating costs nothing extra). In the System domain
//! the stage is spliced in only when such a tag says the picture is rotated, so
//! an un-rotated source pays nothing. See [`orientation_fragment`] for the why,
//! the GPU-vs-CPU choice and the measurements. Verified live (#39): the patched
//! `xdg-desktop-portal-wlr` does send the transform for the 180-degree-rotated
//! DP-2 (`image-orientation=rotate-180`), and the viewer sees it upright.
//!
//! The pixel format *is* pinned before the `tee`, and for a closely related
//! reason: it keeps what the source negotiates independent of which branches
//! happen to exist at that moment. See [`SOURCE_RAW_FORMAT`].
//!
//! **Nothing converts the frame rate before the `tee`** — the tee carries
//! whatever the source natively produces, and every rate conversion happens
//! inside a destination's own branch, downstream of that branch's `queue`.
//! This is load-bearing rather than incidental: a `videorate` upstream of the
//! tee stalls a real portal source dead (0 fps past the tee, no error
//! anywhere) while behaving perfectly against `videotestsrc`. See
//! [`build_pipeline`]'s "Why there is no rate conversion before the `tee`"
//! for the measurements, and
//! `capture::tests::live_portal_capture_feeds_a_destination_branch` for the
//! regression test that would have caught it.
//!
//! `<platform source>` is [`CaptureSource::launch_fragment`]:
//! `pipewiresrc fd=<fd> path=<node_id> do-timestamp=true keepalive-time=<ms>`
//! on Linux/Unix (behind `#[cfg(unix)]`, fed by the portal flow below), or
//! `d3d11screencapturesrc monitor-index=0 do-timestamp=true` on Windows
//! (behind `#[cfg(windows)]`, no portal/consent flow needed — see
//! [`acquire_capture_source`]). Everything downstream of that first element
//! is identical on both platforms. `keepalive-time` (Linux only — see
//! [`CaptureSource::launch_fragment`]'s doc comment) is what keeps frames
//! flowing at a constant, selected rate even while the desktop is
//! completely static: a portal `ScreenCast` PipeWire stream otherwise only
//! pushes a buffer when the compositor reports screen damage, which — left
//! unfixed — starves both the encoder branch's `videorate` cap (nothing to
//! duplicate from) and the encoder's rate control (no frames to converge
//! quality back down on after a motion burst).
//!
//! The fixed, low-rate `preview_sink` branch's RGB8 samples back
//! [`preview::spawn_preview_task`] (see [`start_sharing`]) — the
//! already-implemented periodic thumbnail/preview sender in `preview.rs`,
//! which itself has zero GStreamer dependency and only samples the latest
//! frame off whatever [`preview::FrameStream`] it's handed every 30s, so
//! capping the tee branch to ~1fps here is purely a CPU-saving measure, not
//! something the preview task requires.
//!
//! Two [`EncoderBackend`]s implement the encoder stage: software `x264enc`
//! (above) and, preferred when actually usable, VAAPI's `vah264enc` (format
//! NV12 instead of I420, `rate-control=cbr bitrate=<kbps> key-int-max=<gop>
//! target-usage=<1|2|4>` instead of x264enc's tune/speed-preset). [`start_sharing`]
//! auto-detects which to use via [`detect_encoder_backend`]/
//! [`probe_vaapi_encoder`] and falls back to software automatically if VAAPI
//! construction or startup fails for any reason — callers don't choose.
//!
//! Built via [`gst::parse::launch`] (see [`build_pipeline`]) rather than
//! hand-linked elements — it's the most direct way to keep the pipeline
//! description above (the thing worth eyeballing/diffing) as the actual
//! source of truth, and it's cheap to sanity-check independently of a live
//! portal session (swap `pipewiresrc fd=… path=…` for `videotestsrc`; see
//! this module's tests).
//!
//! # Threading / async model
//!
//! GStreamer drives buffer flow on its own element threads (`pipewiresrc`,
//! `x264enc`, …) once the pipeline is `Playing` — nothing here needs to poll
//! or pump that by hand. The two places this module needs to observe
//! GStreamer from async code (pulling encoded access units off `appsink`,
//! watching the bus for `Error`/`Eos`) use `gstreamer-app`'s
//! [`gst_app::AppSink::stream`] and `gstreamer`'s [`gst::Bus::stream`]
//! respectively: both bridge GStreamer's internal callback threads to a
//! `futures::Stream` via a waker, which is safe to `.await`/`select!` on from
//! any executor (here: the ambient tokio runtime `main.rs` keeps entered) —
//! no `std::thread`/`spawn_blocking` pump thread is needed. All of that
//! happens inside [`pump_loop`], spawned as one `tokio::spawn`ed task per
//! [`start_sharing`] call.
//!
//! # Scope of this pass
//!
//! Video only. See [`start_sharing`] for the portal/pipeline/announce flow
//! and [`CaptureHandle::stop`] for teardown.
//!
//! TODO(audio): PipeWire per-application audio tee + Opus encode is a
//! deliberate fast-follow, not an oversight — out of scope for this pass.
//! It'll likely live in a sibling module (or a second capture graph in this
//! one) that announces a second `StreamKind::Audio` stream on its own
//! `stream_id`, reusing the same encrypt/fragment/send path below.
//!
//! # Dynamic tee branches ([`branch`])
//!
//! Everything above describes the pipeline's three *fixed* tee branches,
//! built once by [`build_pipeline`] and never changed for the life of the
//! pipeline. The [`branch`] submodule is the mechanism for a fourth kind:
//! branches added and removed at runtime, on a live `Playing` pipeline,
//! without disturbing the fixed branches or each other — the GStreamer
//! mechanics behind multi-destination fan-out (one capture, several
//! independently-encoded outgoing streams), per-destination live settings
//! changes, and stream transfer, per
//! `superdoc/brainstorm/ui-redesign-multiroom-streaming.md`'s "branch-swap"
//! design.
//!
//! # Per-destination lifecycle ([`destination`])
//!
//! [`destination`] is the state half of the same design: the
//! [`destination::DestinationState`] machine (`Starting`/`Live`/`Rebuilding`/
//! `Stalled`/`Failed`), the monotonic wire-PTS invariant that makes a capture
//! restart look like low framerate rather than a glitch, the cached-IDR stall
//! protocol, and the pure functions classifying a settings change into the
//! plan doc's three tiers ([`destination::classify_change`]). It holds no
//! GStreamer types and no clock of its own, so all of it is unit-testable
//! against injected `Instant`s.
//!
//! The two halves are joined by [`branch::swap_to_new_branch`] (tier 2) and
//! [`branch::stall_all`] + [`CaptureHandle::set_source_framerate`] (tier 3),
//! and every user-driven settings change is routed through
//! [`CaptureHandle::change_destination`], which classifies it rather than
//! letting a call site assume a tier. Each destination owns a
//! [`destination::DestinationRuntime`] that its [`destination_pump`] drives
//! for real: wire PTS, IDR caching, first-IDR `Starting` → `Live`, and the
//! stall keepalive.
//!
//! See `superdoc/architecture/session-model.md`'s "Per-destination lifecycle"
//! section for the full model.

#[cfg(unix)]
use std::os::fd::{AsRawFd, OwnedFd};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
#[cfg(unix)]
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
#[cfg(unix)]
use ashpd::desktop::{PersistMode, Session};
use futures_util::StreamExt;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gstreamer_video::prelude::*;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::fragment::fragment_frame_with_flags;
use crate::net::{encrypt_frame, ScreenshareClient};
use crate::preview::{self, FrameStream, PreviewHandle, RawFrame};
use crate::protocol::StreamKind;

/// Element name of the VAAPI H.264 encoder in the installed GStreamer
/// version. GStreamer has shipped two generations of VAAPI plugin with
/// different element names across versions (`vaapih264enc` from the old
/// `gstreamer-vaapi` plugin, `vah264enc` from the newer `va` plugin in
/// `gst-plugins-bad`) — confirmed via `gst-inspect-1.0` on an AMD RDNA3 GPU
/// (GStreamer 1.28.5) that only `vah264enc` is present.
const VAAPI_ENCODER_ELEMENT: &str = "vah264enc";

/// [`EncoderBackend::Vaapi`]'s H.265 encoder element — confirmed present via
/// `gst-inspect-1.0 vah265enc` on an AMD RDNA3 GPU
/// (GStreamer 1.28.5, `va` plugin). Its `rate-control` (`cbr`/`vbr`/`cqp`),
/// `bitrate`, `key-int-max` and `target-usage` properties have the exact same
/// names/ranges/semantics as [`VAAPI_ENCODER_ELEMENT`]'s (re-verified by
/// direct `gst-inspect-1.0` comparison, not assumed) — see
/// [`EncoderBackend::launch_fragment`].
const VAAPI_H265_ENCODER_ELEMENT: &str = "vah265enc";

/// [`EncoderBackend::Vaapi`]'s AV1 encoder element — confirmed present via
/// `gst-inspect-1.0 vaav1enc` on an AMD RDNA3 GPU. Its `rate-control`/
/// `bitrate`/`key-int-max`/`target-usage` properties are also
/// name-and-semantics-compatible with [`VAAPI_ENCODER_ELEMENT`]'s — but its
/// SRC caps are `video/x-av1` with `stream-format=obu-stream,alignment=tu`
/// (no Annex-B start codes at all), unlike `vah264enc`/`vah265enc`'s
/// `stream-format=byte-stream,alignment=au` — see
/// [`EncoderBackend::launch_fragment`] and [`branch::add_branch`]'s output
/// caps selection.
const VAAPI_AV1_ENCODER_ELEMENT: &str = "vaav1enc";

/// Which H.264 encoder element a [`start_sharing`] pipeline uses.
///
/// [`start_sharing`] doesn't take this as a parameter — it auto-detects via
/// [`detect_encoder_backend`], preferring [`EncoderBackend::Vaapi`] and
/// falling back to [`EncoderBackend::Software`] when VAAPI isn't usable on
/// this machine (missing plugin, no VAAPI-capable device, etc).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EncoderBackend {
    /// libx264 software encoding. Always available; the guaranteed fallback.
    #[default]
    Software,
    /// VAAPI hardware encoding via `vah264enc` (see [`VAAPI_ENCODER_ELEMENT`]).
    Vaapi,
}

/// `true` when the VA driver behind `vah264enc` is Mesa's AMD one (radeonsi
/// VCN/VCE/UVD encoders), the one driver that does not read `target-usage` as
/// the VA spec's 1 = best ... 7 = fastest ordinal (see
/// [`vaapi_target_usage`]). Detected once from the kernel driver of the
/// element's own `device-path` (`/dev/dri/renderD128` ->
/// `/sys/class/drm/renderD128/device/driver` -> `amdgpu`): Mesa's VA frontend
/// is the only VA driver on an `amdgpu` device, `i915`/`xe` mean Intel (iHD,
/// spec order). *Why not the VA vendor string:* GStreamer's VA plugin has no
/// public accessor for it from Rust and `libva` would be a new dependency;
/// the sysfs link is one `readlink`. Anything undetectable (no element, no
/// sysfs, a different render node layout) reads as "not AMD" and keeps the
/// spec-order mapping.
fn va_driver_is_mesa_amd() -> bool {
    use std::sync::OnceLock;
    static IS_AMD: OnceLock<bool> = OnceLock::new();
    *IS_AMD.get_or_init(|| {
        let detect = || -> Option<String> {
            gst::init().ok()?;
            let enc = gst::ElementFactory::make(VAAPI_ENCODER_ELEMENT).build().ok()?;
            // `property` panics on a missing or mistyped property: check first.
            enc.find_property("device-path")?;
            let path = enc.property::<String>("device-path");
            let node = std::path::Path::new(&path).file_name()?.to_str()?.to_owned();
            let link = std::fs::read_link(format!("/sys/class/drm/{node}/device/driver")).ok()?;
            Some(link.file_name()?.to_str()?.to_owned())
        };
        let driver = detect();
        tracing::info!("VA encoder kernel driver: {}", driver.as_deref().unwrap_or("unknown"));
        crate::logbuf::fact("va_driver", driver.as_deref().unwrap_or("unknown"));
        driver.as_deref() == Some("amdgpu")
    })
}

/// The `target-usage` a [`QualityLevel`] maps to for the VA encoders, for a
/// Mesa AMD driver (`mesa_amd`) or any other (VA spec order).
///
/// `Why Mesa AMD differs (#46, #92):` its VA frontend does not treat the value
/// as an ordinal. `vlVaQualityBits` (`src/gallium/frontends/va/va_private.h:445-456`)
/// is the bitfield `{ valid_setting:1, preset_mode:2, pre_encode_mode:1,
/// vbaq_mode:1 }` and `vlVaHandleVAEncMiscParameterTypeQualityLevel`
/// (`encode.c:32-55`) reinterprets GStreamer's `target-usage` (sent unchanged
/// as `VAEncMiscParameterBufferQualityLevel.quality_level`,
/// `gstvabaseenc.c:1175-1186`) through it: 1 is special-cased to the
/// "suggested" combination, everything else is read bit by bit. With 1..=7
/// only bits 0-2 can be set, so pre-encode (bit 3) and VBAQ (bit 4) are
/// reachable *only* through 1:
///
/// | value | preset | pre-encode | VBAQ |
/// | --- | --- | --- | --- |
/// | 1 | balance | on | on |
/// | 2, 3 | balance | off | off |
/// | 4, 5 | quality | off | off |
/// | 6, 7 | high quality | off | off |
///
/// (`radeon_vcn_enc.c:15-60` maps these onto the VCN encoder modes; high
/// quality needs VCN 4.0+, older parts clamp it to quality.) Pairs of
/// values give bit-identical output (same bytes, same PSNR). Measured on the
/// an AMD RDNA3 GPU, table in `superdoc/features/stream/vaapi-target-usage.md`: the balance
/// preset (2/3) is the fast band on all codecs (AV1 ~300 fps on a busy box),
/// the quality preset (4/5) halves AV1 and costs H.264 a third for +0.0-0.3 dB,
/// the high-quality preset (6/7) halves AV1 again for ~0 dB more, and 1
/// (pre-encode + VBAQ) is slower than 2 on H.264 *and* lower in PSNR and VMAF
/// (H.264 at 3 Mbit/s: VMAF 77 vs 86) on screen content, so it is not the
/// "Quality" setting its spec position suggests.
///
/// Mapping on Mesa AMD: Performance 2 (fast band), Quality 4 (the quality
/// preset: nearly all of the gain of 6 at twice its AV1 speed). Other drivers
/// follow the VA order: Performance 7 (the spec's fastest), Quality 1. (The
/// retired Balanced level was 3 / 4.)
///
/// `Why Performance is 7 off Mesa AMD (#94, 2026-11-01):` 2 was picked in #46
/// because 7 was the slowest band on radeonsi; since #92 radeonsi has its own
/// arm, so the spec-order drivers (Intel iHD) get the spec's fastest value.
/// Untested on Intel hardware (none available): the fastest-is-7 claim rests
/// on the VA spec, not on a measurement.
fn vaapi_target_usage(level: QualityLevel, mesa_amd: bool) -> u32 {
    match (level, mesa_amd) {
        (QualityLevel::Performance, true) => 2,
        (QualityLevel::Performance, false) => 7,
        (QualityLevel::Quality, true) => 4,
        (QualityLevel::Quality, false) => 1,
    }
}

impl EncoderBackend {
    /// The `gst-launch`-syntax fragment for this backend's encoder element,
    /// including its bitrate/GOP properties. Deliberately returns just the
    /// element description (not surrounding `!`s) so [`build_pipeline`] stays
    /// the single place that assembles the full pipeline string.
    ///
    /// `tune`/`quality_level` are the two live-adjustable
    /// (routed through [`destination::ChangeTier::BranchSwap`] — see
    /// that type's doc comment) encoder tuning knobs; each is mapped to the
    /// matching property for whichever backend `self` is, per the mapping
    /// documented on [`TuneMode`] and [`QualityLevel`]. Rate control is not
    /// a knob: it is always the Dynamic (VBR) mode, see [`VBR_TARGET_PERCENTAGE`].
    ///
    /// `codec` selects which encoder element [`EncoderBackend::Vaapi`] uses
    /// (`vah264enc`/`vah265enc`/`vaav1enc` — see [`VideoCodec`]); it is
    /// silently ignored on [`EncoderBackend::Software`], which only ever has
    /// `x264enc` (H.264) available — see [`supported_codecs`] and
    /// [`EncoderBackend::actual_codec`], which is what callers must consult
    /// to know what this backend *actually* produced.
    fn launch_fragment(
        self,
        bitrate_kbps: u32,
        gop_frames: u32,
        tune: TuneMode,
        quality_level: QualityLevel,
        codec: VideoCodec,
    ) -> String {
        match self {
            EncoderBackend::Software => {
                // Software backend only ever has `x264enc` (H.264) available
                // — see [`supported_codecs`] — so `codec` is a no-op here,
                // exactly like `tune` is a no-op on [`EncoderBackend::Vaapi`]
                // below. Callers that need to know what codec actually came
                // out must go through [`EncoderBackend::actual_codec`], not
                // assume the requested `codec` was honored.
                let _ = codec;
                // `tune=zerolatency` is x264enc's low-latency knob; leaving
                // `tune` unset entirely is its best-quality (general-purpose
                // rate/distortion tuning) mode — there is no explicit
                // "best-quality" value to set, only the absence of the
                // low-latency one. See [`TuneMode`].
                let tune_flag = match tune {
                    TuneMode::LowLatency => "tune=zerolatency ",
                    TuneMode::BestQuality => "",
                };
                let speed_preset = match quality_level {
                    QualityLevel::Performance => "ultrafast",
                    // `medium`, not `veryslow`: Quality is the default (2026-11-04) and software x264
                    // must not get heavier than the old default (Balanced = medium); Windows encodes
                    // with x264enc only.
                    QualityLevel::Quality => "medium",
                };
                // x264enc has no rate-control *enum* like vah264enc's, and no
                // QVBR-equivalent knob; its default single-pass mode with a
                // plain `bitrate=` is the closest thing to Dynamic it offers
                // (a bitrate target, quality adapts). The removed Static mode
                // was `pass=qual quantizer=21`, bitrate uncapped.
                // `bframes=0`: pinned explicitly rather than relied upon as
                // x264enc's own default (also 0) so it can never silently
                // drift if that default ever changes — every preset wants 0
                // B-frames today (lowest latency has no B-frame budget to
                // spend; the Gaming preset specifically needs this pinned so
                // fast-motion content can't pick up encode-latency-costing
                // B-frames from an upstream default change either).
                format!(
                    "x264enc {tune_flag}speed-preset={speed_preset} bitrate={bitrate_kbps} key-int-max={gop_frames} bframes=0"
                )
            }
            // vah264enc's `bitrate` property is kbps, same units as
            // x264enc's, and it has a `key-int-max` property with the exact
            // same name/semantics as x264enc's — verified via `gst-inspect-1.0
            // vah264enc`. `target-usage` is the VAAPI analogue of x264enc's
            // `speed-preset` — 1 (best quality/slowest) – 7 (fastest/lowest
            // quality) — see [`QualityLevel`]. `rate-control` is always `vbr`
            // (Dynamic), see [`VBR_TARGET_PERCENTAGE`].
            //
            // `tune` has no VAAPI analogue at all (see [`TuneMode`]'s doc
            // comment) — deliberately not read here; the field still exists
            // on this backend's caller-facing settings so the control can be
            // uniformly present in a request, it's simply a no-op when the
            // active branch is VAAPI.
            EncoderBackend::Vaapi => {
                let _ = tune;
                // `Why the mapping depends on the driver (#46, #92):` Mesa's
                // radeonsi reads `target-usage` as a preset/pre-encode/VBAQ
                // bitfield, not the VA spec's 1..7 ordinal; the decoded table
                // and the source citations are on [`vaapi_target_usage`].
                // Measured on an AMD RDNA3 GPU (Mesa 26.2.5,
                // GStreamer 1.28.8, `client/scripts/enc-bench.sh`, 1080p NV12
                // screen recording, VBR 8 Mbit/s, fps of raw encoder
                // throughput on a loaded machine, median of 3):
                //
                //   target-usage    1     2     3     4     5     6     7
                //   vah264enc     161   191   182   128   126   127   129
                //   vah265enc     238   265   267   229   240   239   242
                //   vaav1enc      268   297   305   152   152    95    96
                //
                // (Idle machine, synthetic source, 2026-10-14: AV1 526 / 535 /
                // 532 / 217 / 217 / 117 / 117, H.264 246 / 307 / 307 / 172.)
                // Quality at 3 Mbit/s, VMAF / PSNR dB (H.264 | H.265 | AV1):
                //   tu 1:  77.2/38.2 | 88.5/41.1 | 89.9/41.3
                //   tu 2:  85.7/39.8 | 91.0/41.7 | 90.2/41.4
                //   tu 4:  85.7/39.8 | 91.1/41.7 | 90.8/41.7
                //   tu 6:  85.7/39.8 | 91.4/41.8 | 90.8/41.7
                // Balanced used to be 4, the AV1 half-speed band: under full
                // GPU load AV1 shares lagged because Balanced had less than
                // half the headroom of the fast band for +0.5 VMAF.
                let target_usage = vaapi_target_usage(quality_level, va_driver_is_mesa_amd());
                // `rate-control=vbr`, not the literal `qvbr`: a measured Mesa
                // radeonsi driver bug means `qvbr` silently ignores the
                // bitrate ceiling, `vbr`'s is genuinely honored (see
                // `superdoc/features/stream/rate-control.md`).
                // `vah265enc`/`vaav1enc` both expose the exact same
                // `rate-control`/`bitrate`/`key-int-max`/`target-usage`/
                // `target-percentage`/`cpb-size` property names, ranges and
                // enum values as `vah264enc` — all three derive from the same
                // GStreamer VA-plugin base encoder class — confirmed via
                // `gst-inspect-1.0` on an AMD RDNA3 GPU (see
                // [`VAAPI_H265_ENCODER_ELEMENT`]/[`VAAPI_AV1_ENCODER_ELEMENT`]'s
                // doc comments) — so only the element name varies by codec.
                let element = vaapi_encoder_element(codec);
                // `vbr` needs two more properties:
                // - `target-percentage`: VBR-only property, "the percentage
                //   for 'target bitrate'/'maximum bitrate'" — the real encode
                //   target is `bitrate * target-percentage / 100`, with
                //   `bitrate` acting as the ceiling. Left at the element's
                //   default of 66%, the real target swung between ~66-100% of
                //   the ceiling as content changed (the pop-in the old
                //   `Adaptive` mode had). Set to [`VBR_TARGET_PERCENTAGE`],
                //   close to the ceiling.
                // - `cpb-size`: the VBV buffer size in Kb, `0` (default)
                //   means auto (roughly 1x `bitrate`). Set deliberately
                //   *tighter* via [`VBR_CPB_SIZE_NUMERATOR`]/
                //   [`VBR_CPB_SIZE_DENOMINATOR`] (see that constant's doc
                //   comment) so the encoder adjusts in finer steps.
                let cpb_size = bitrate_kbps * VBR_CPB_SIZE_NUMERATOR / VBR_CPB_SIZE_DENOMINATOR;
                let quality_extra = format!(" target-percentage={VBR_TARGET_PERCENTAGE} cpb-size={cpb_size}");
                // `b-frames=0`: see the software branch's matching `Why:`
                // note above — pinned explicitly on both backends, but only
                // for H.264/H.265: `vaav1enc` has no `b-frames` property at
                // all (confirmed via `gst-inspect-1.0 vaav1enc` and a real
                // pipeline-parse failure — "no property \"b-frames\" in
                // element \"vaav1enc\"" — when this was tried unconditionally
                // on real VAAPI hardware), so it's simply omitted for AV1
                // rather than pinned to a property that doesn't exist.
                let b_frames_flag = match codec {
                    VideoCodec::H264 | VideoCodec::H265 => " b-frames=0",
                    VideoCodec::Av1 => "",
                };
                // `palette-mode=true` for AV1 on Mesa AMD (task #139): a keyframe of flat-colour screen content (a code
                // editor, a terminal, a UI) comes out several times smaller, which matters because `vaav1enc`'s coded
                // buffer is only 486-972 kB (see [`av1_coded_buffer_bytes`]). Rig, 1080p 60 fps Quality 25.7 Mbit/s, a
                // 7-gray detailed desktop: keyframes 1130 kB (dead branch every GOP) -> 129 kB, deltas 17-40 -> 4-5 kB.
                // Photographic content: identical sizes and encode times with and without it (935 kB both). Only on
                // the driver it was measured on; the property is a sequence-level tool flag other drivers may not take.
                let palette = if codec == VideoCodec::Av1 && va_driver_is_mesa_amd() { " palette-mode=true" } else { "" };
                let floor = AV1_QP_FLOOR.load(Ordering::Relaxed);
                let palette = if codec == VideoCodec::Av1 && floor > 0 { format!("{palette} min-qp={floor}") } else { palette.to_string() };
                let dbg_extra = std::env::var("SSS_VAENC_EXTRA").map(|e| format!(" {}", e.replace(',', " "))).unwrap_or_default(); // debug only: SSS_VAENC_EXTRA="min-qp=90,mbbrc=1" appends encoder properties (commas become spaces; a CLIENT_ENV_n value cannot hold spaces)
                format!(
                    "{element} rate-control=vbr bitrate={bitrate_kbps} key-int-max={gop_frames} target-usage={target_usage}{b_frames_flag}{quality_extra}{palette}{dbg_extra}"
                )
            }
        }
    }

    /// The raw-video pixel format to negotiate between `videoconvert` and
    /// this backend's encoder. `vah264enc`'s sink pad only accepts NV12 (or
    /// DMABuf/VAMemory, not relevant for the system-memory `videoconvert`
    /// output this pipeline produces) — see `gst-inspect-1.0 vah264enc`'s
    /// SINK pad template. `x264enc` is happy with I420, which is cheaper for
    /// `videoconvert` to produce from the portal's raw video.
    fn raw_format(self) -> &'static str {
        match self {
            EncoderBackend::Software => "I420",
            EncoderBackend::Vaapi => "NV12",
        }
    }

    /// The codec this backend will *actually* produce for a requested
    /// `codec` — as opposed to `codec` itself, which is merely what was
    /// asked for. [`EncoderBackend::Software`] only ever has `x264enc`
    /// available (see [`supported_codecs`]), so it silently produces H.264
    /// regardless of what was requested, exactly like it silently ignores
    /// [`TuneMode`] differences [`EncoderBackend::Vaapi`] has none of.
    /// [`EncoderBackend::Vaapi`] honors whatever [`VideoCodec`] was
    /// requested.
    ///
    /// Callers that need to know what's really coming out of the pipeline —
    /// [`branch::add_branch`]'s output-caps selection, and anything
    /// reporting the codec upstream — must call this rather than trust the
    /// requested [`VideoCodec`] as-is, since a `Vaapi` request can silently
    /// downgrade to `Software`/H.264 via [`branch::add_branch_with_fallback`]'s
    /// per-branch fallback.
    pub fn actual_codec(self, requested: VideoCodec) -> VideoCodec {
        match self {
            EncoderBackend::Software => VideoCodec::H264,
            EncoderBackend::Vaapi => requested,
        }
    }
}

/// Which video codec an encoder produces. Threaded through the same
/// settings pipeline as [`QualityLevel`]
/// (`VideoParams` → `EncodeSettings` → `DestEdit` → `dto.rs` → persisted
/// `rooms::AppSettings`), live-adjustable per destination via
/// `edit_destination` like those two (a codec change is always a
/// [`destination::ChangeTier::BranchSwap`] — see [`destination::
/// classify_change`] — never a live property write, since swapping the
/// encoder *element* itself is unavoidably a branch rebuild).
///
/// `#[default]` is [`Self::H264`] — the safest choice: it's this pipeline's
/// original, only-ever-shipped codec, so every existing user's persisted
/// settings (no `codec` field in their on-disk `settings.toml` before this)
/// deserialize to exactly the behavior they already had.
///
/// See [`supported_codecs`] for which codecs are actually usable on a given
/// [`EncoderBackend`] — H.265/AV1 require [`EncoderBackend::Vaapi`], since
/// no software H.265/AV1 encoder is confirmed installed on this machine (no
/// `x265enc`/`aomenc`/`svtav1enc`/etc. assumed present — see this module's
/// task brief). The UI's codec selector should call
/// [`supported_codecs`] to grey out unavailable options rather than let a
/// user pick one that silently falls back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodec {
    /// `x264enc` (software) / `vah264enc` (VAAPI). The only codec available
    /// on [`EncoderBackend::Software`].
    #[default]
    H264,
    /// `vah265enc` (VAAPI only — see this type's doc comment).
    H265,
    /// `vaav1enc` (VAAPI only — see this type's doc comment).
    Av1,
}

/// The `va*enc` element for `codec`.
fn vaapi_encoder_element(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::H264 => VAAPI_ENCODER_ELEMENT,
        VideoCodec::H265 => VAAPI_H265_ENCODER_ELEMENT,
        VideoCodec::Av1 => VAAPI_AV1_ENCODER_ELEMENT,
    }
}

/// VA codecs whose encoder *crashed* this session (row 228): one bit per [`VideoCodec`]. A crash is the
/// encoder helper process dying of a signal (Mesa's VA driver `abort()`s after a VCN ring reset; see
/// `enc_helper.rs`). From then on every new or rebuilt branch of this process skips that codec
/// ([`after_encoder_crashes`]). `Why only for this session, not persisted:` the hang behind it depends on
/// the driver, the kernel and what else the GPU does at that moment; a flag on disk would quietly turn AV1
/// off for good after one bad evening, with nothing in the UI to say so or to undo it. A restart of the
/// app tries the chosen codec again.
static VA_CRASHED_CODECS: AtomicU8 = AtomicU8::new(0);

fn codec_bit(codec: VideoCodec) -> u8 {
    match codec {
        VideoCodec::H264 => 1,
        VideoCodec::H265 => 2,
        VideoCodec::Av1 => 4,
    }
}

/// Records that the VA encoder for `codec` crashed: see [`VA_CRASHED_CODECS`].
pub fn note_encoder_crash(codec: VideoCodec) {
    VA_CRASHED_CODECS.fetch_or(codec_bit(codec), Ordering::Relaxed);
}

/// Whether the VA encoder for `codec` crashed this session.
pub fn encoder_crashed(codec: VideoCodec) -> bool {
    VA_CRASHED_CODECS.load(Ordering::Relaxed) & codec_bit(codec) != 0
}

/// The backend and codec to really build for a requested pair, given this session's encoder crashes: a VA
/// H.265 or AV1 encoder that crashed is replaced by VA H.264, a VA H.264 encoder that crashed by software
/// x264. Anything else is returned unchanged.
pub fn after_encoder_crashes(backend: EncoderBackend, codec: VideoCodec) -> (EncoderBackend, VideoCodec) {
    after_crashes_in(VA_CRASHED_CODECS.load(Ordering::Relaxed), backend, codec)
}

/// [`after_encoder_crashes`] for a given crash mask (pure, for tests).
fn after_crashes_in(crashed: u8, backend: EncoderBackend, codec: VideoCodec) -> (EncoderBackend, VideoCodec) {
    if backend != EncoderBackend::Vaapi {
        return (backend, codec);
    }
    let codec = if codec != VideoCodec::H264 && crashed & codec_bit(codec) != 0 { VideoCodec::H264 } else { codec };
    if codec == VideoCodec::H264 && crashed & codec_bit(VideoCodec::H264) != 0 {
        return (EncoderBackend::Software, VideoCodec::H264);
    }
    (backend, codec)
}

/// Things the user should hear about from the encoders, as short plain sentences (row 228: "switched to
/// H.264"). Pushed by the destination pumps, drained once per frame by the UI ([`take_encoder_notices`]),
/// which shows each as a toast.
static ENCODER_NOTICES: std::sync::Mutex<Vec<EncoderNotice>> = std::sync::Mutex::new(Vec::new());

/// One entry of [`ENCODER_NOTICES`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderNotice {
    /// A hardware encoder crashed and the stream went on in `to` (H.264, by the GPU or in software).
    CrashFallback { from: VideoCodec, to: VideoCodec, software: bool },
}

fn push_encoder_notice(notice: EncoderNotice) {
    ENCODER_NOTICES.lock().unwrap().push(notice);
}

/// Takes the pending [`EncoderNotice`]s (the UI calls this once per frame).
pub fn take_encoder_notices() -> Vec<EncoderNotice> {
    std::mem::take(&mut *ENCODER_NOTICES.lock().unwrap())
}

/// Every [`VideoCodec`] variant, in the stable order [`supported_codecs`]
/// returns.
const ALL_CODECS: [VideoCodec; 3] = [VideoCodec::H264, VideoCodec::H265, VideoCodec::Av1];

/// Which [`VideoCodec`]s are actually usable on `backend`. The mechanism
/// the codec selector should call to grey out/disable options the current
/// backend can't produce, rather than letting a user pick one that silently downgrades —
/// see [`EncoderBackend::actual_codec`] for what happens if a mismatched
/// combination reaches the pipeline anyway (it doesn't error, it silently
/// downgrades, which is exactly the surprise this function lets a caller
/// avoid).
///
/// On [`EncoderBackend::Vaapi`] H.264 is what [`detect_encoder_backend`]'s probe
/// proved; H.265 and AV1 are offered when their encoder element exists
/// (`vah265enc` / `vaav1enc`, [`VAAPI_H265_ENCODER_ELEMENT`] /
/// [`VAAPI_AV1_ENCODER_ELEMENT`]), probed once. `Why (#95):` GStreamer's VA
/// plugin registers an encoder element only for a codec the GPU's driver
/// advertises an encode entrypoint for, so the factory's presence is the
/// capability check (an older iGPU or dGPU without AV1 encode has no
/// `vaav1enc`). Before, the list was a static "all three", so such a machine
/// offered an AV1 button that silently downgraded the branch to x264 H.264
/// ([`branch::add_branch_with_fallback`]): a control that does nothing, which the
/// UI now hides (user rule 2026-11-01).
pub fn supported_codecs(backend: EncoderBackend) -> &'static [VideoCodec] {
    use std::sync::OnceLock;
    static VAAPI_CODECS: OnceLock<Vec<VideoCodec>> = OnceLock::new();
    match backend {
        EncoderBackend::Software => &ALL_CODECS[0..1],
        EncoderBackend::Vaapi => VAAPI_CODECS.get_or_init(|| {
            let has = |element: &str| ensure_gstreamer_initialized().is_ok() && gst::ElementFactory::find(element).is_some();
            ALL_CODECS
                .into_iter()
                .filter(|c| match c {
                    VideoCodec::H264 => true,
                    VideoCodec::H265 => has(VAAPI_H265_ENCODER_ELEMENT),
                    VideoCodec::Av1 => has(VAAPI_AV1_ENCODER_ELEMENT),
                })
                .collect()
        }),
    }
}

/// Low-latency vs. best-quality encoder tuning — [`EncoderBackend::Software`]
/// only. Maps to x264enc's `tune` property (`zerolatency` vs. unset — see
/// [`EncoderBackend::launch_fragment`]). [`EncoderBackend::Vaapi`]'s
/// `vah264enc` has no real equivalent control, so this field is simply
/// ignored on that backend (not an error, not surfaced to the caller — a
/// destination watching a VAAPI-backed branch can still hold any
/// [`TuneMode`] value, it just has no effect until/unless that destination's
/// backend becomes [`EncoderBackend::Software`]).
///
/// Testing-only knob, like [`QualityLevel`]: both
/// are live-adjustable per destination via `edit_destination`, routed through
/// [`destination::ChangeTier::BranchSwap`] like every other
/// resolution/fps/backend change.
///
/// `Serialize`/`Deserialize` (snake_case via `rename_all`, so a hand-edited
/// `settings.toml` and the in-app strings agree on spelling): needed
/// so `rooms::AppSettings` can persist the "Start a Stream" form's
/// last-used value the same way it already stores `BandwidthMode`/
/// `PresentationMode` directly, rather than going through a separate
/// string-parsing layer just for this one settings field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TuneMode {
    /// x264enc `tune=zerolatency`. Opt in explicitly when low latency matters
    /// more than compression efficiency.
    LowLatency,
    /// No `tune` property set — x264enc's general-purpose rate/distortion
    /// tuning, trading some latency for better compression. The default:
    /// the original product requirement was "low latency should be an
    /// option, but quality also has to be achievable — by default a good
    /// mix", and a few tens of milliseconds of extra latency in exchange for
    /// meaningfully better compression is a better out-of-the-box tradeoff
    /// for most streams than defaulting to the latency extreme.
    #[default]
    BestQuality,
}

/// Performance vs. quality encode-speed tradeoff, real on both backends:
/// x264enc's `speed-preset` and vah264enc's `target-usage` are direct
/// analogues of the same 1 (best quality/slowest) – 7 (fastest/lowest
/// quality) knob (see [`EncoderBackend::launch_fragment`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityLevel {
    /// x264enc `speed-preset=ultrafast` / VA `target-usage=7` (`2` on Mesa
    /// AMD) — the fastest setting of both backends. An explicit opt-in for
    /// callers that need to minimize encode cost above all else. `7` is the VA
    /// spec's "fastest"; Mesa radeonsi is fastest at 2-3 and slowest at 6-7
    /// (measured table in [`EncoderBackend::launch_fragment`], #46), hence its
    /// own arm in [`vaapi_target_usage`] (#92, #94).
    Performance,
    /// x264enc `speed-preset=medium` / vah264enc `target-usage=1` (`4` on
    /// Mesa AMD, where 1 is pre-encode + VBAQ and measured worse,
    /// [`vaapi_target_usage`], #92). The default, and the Text and Quality
    /// presets.
    ///
    /// `Why x264 medium and not veryslow (2026-11-04, plan decision D8):` Quality
    /// became the default, and software x264 (Windows has nothing else) must not
    /// get heavier than the old default, Balanced = `medium`. `veryslow` is far
    /// too slow for 1080p. The old `balanced` loads as this level
    /// (`serde(alias)`), a stored `quality` encodes with `medium` now.
    #[default]
    #[serde(alias = "balanced")]
    Quality,
}

// Rate control is not a setting (#88, 2026-10-15): every VA encoder runs Dynamic
// (`rate-control=vbr`, the constants below), x264enc plain `bitrate=`. There
// used to be a `RateControlMode { Cqp, Qvbr }` (UI "Static"/"Dynamic"); Static
// (constant quantizer, bitrate uncapped) froze streams on motion and the user
// asked for it to go. History and the measurements:
// `superdoc/features/stream/rate-control.md`.

/// the Dynamic mode's `target-percentage` on `vah264enc`'s
/// `rate-control=vbr` ([`EncoderBackend::launch_fragment`]) — "the percentage
/// for 'target bitrate'/'maximum bitrate'" (element doc), i.e. the real
/// encode target is `bitrate * target-percentage / 100`. Left at the
/// element's own default of 66%, this is exactly the previously-removed
/// `Adaptive` mode's diagnosed pop-in cause (see
/// `superdoc/features/stream/rate-control.md`). Set high (close to the 50-100
/// range's ceiling) so the real target sits near the configured `bitrate`
/// ceiling rather than swinging down toward two-thirds of it — measured live
/// (see `superdoc/features/stream/rate-control.md`'s 2026-07-30 follow-up entry)
/// to hold real output bitrate stable over changing content, unlike the
/// unset-default 66% baseline.
const VBR_TARGET_PERCENTAGE: u32 = 95;

/// the Dynamic mode's `cpb-size` numerator/denominator on
/// `vah264enc`'s `rate-control=vbr` ([`EncoderBackend::launch_fragment`]):
/// `cpb-size = bitrate_kbps * NUMERATOR / DENOMINATOR` Kb. `cpb-size` is in
/// Kb and `bitrate` is in kbps, so a ratio of 1 is exactly a 1-second VBV
/// buffer; the previous (`qvbr`-era) implementation used exactly that (a
/// naive "1x bitrate" ~1s buffer). This constant deliberately picks something
/// meaningfully *smaller* — 3/8 of a second's worth — on the hypothesis (see
/// this project's task history) that a smaller VBV buffer forces more
/// frequent, finer-grained rate adjustment, smoothing out the bitrate swings
/// that caused the original pop-in complaint, rather than letting bitrate
/// swing dramatically between infrequent large-buffer refill cycles.
/// Measured live (see `superdoc/features/stream/rate-control.md`'s 2026-07-30
/// follow-up entry) to reduce achieved-bitrate variance relative to the
/// untuned (default `cpb-size`, default `target-percentage`) VBR baseline.
const VBR_CPB_SIZE_NUMERATOR: u32 = 3;
const VBR_CPB_SIZE_DENOMINATOR: u32 = 8;

/// Auto-detects which [`EncoderBackend`] to use: prefers [`EncoderBackend::Vaapi`]
/// when a working VAAPI H.264 encoder is actually available on this machine,
/// falling back to [`EncoderBackend::Software`] otherwise. This is what makes
/// hardware encode "just work" without [`start_sharing`]'s callers having to
/// choose — see [`probe_vaapi_encoder`] for what "actually available" checks.
///
/// The probe result is cached for the process's lifetime (VAAPI device
/// availability doesn't change at runtime) so repeated [`start_sharing`]
/// calls don't pay the probe-pipeline cost every time.
///
/// On Windows this naturally always resolves to [`EncoderBackend::Software`]:
/// [`probe_vaapi_encoder`]'s `vah264enc` element simply isn't installed
/// there, so the same "construct the element, fail gracefully" probe below
/// does the right thing with no `#[cfg]` needed. Windows hardware encode via
/// Media Foundation's `mfvideoenc` (the natural Windows analogue of VAAPI
/// here) is a deliberate fast-follow, not an oversight — same staging as
/// VAAPI itself was after software-only worked first on Linux.
/// `pub`: the UI needs this to know which [`VideoCodec`]s
/// [`supported_codecs`] should report for *this* machine's real backend,
/// not just accept a caller-supplied guess.
pub fn detect_encoder_backend() -> EncoderBackend {
    // TEST-ONLY escape hatch: lets `end_to_end_test.rs` force the software
    // backend even on a machine where VAAPI is actually available, so the
    // live repro can be run against both backends. Never consulted outside
    // `#[cfg(test)]` builds, so this changes nothing about production
    // behavior.
    #[cfg(test)]
    if let Ok(forced) = std::env::var("E2E_FORCE_BACKEND") {
        return if forced == "software" {
            EncoderBackend::Software
        } else {
            EncoderBackend::Vaapi
        };
    }

    use std::sync::OnceLock;
    static VAAPI_AVAILABLE: OnceLock<bool> = OnceLock::new();

    let available = *VAAPI_AVAILABLE.get_or_init(probe_vaapi_encoder);
    if available {
        EncoderBackend::Vaapi
    } else {
        EncoderBackend::Software
    }
}

/// Best-effort runtime probe for whether [`EncoderBackend::Vaapi`] will
/// actually work here, not just whether the plugin is installed:
///
/// 1. Constructs the `vah264enc` element via [`gst::ElementFactory::make`] —
///    catches the plugin/element simply not being installed.
/// 2. Builds a tiny throwaway `videotestsrc ! videoconvert !
///    video/x-raw,format=NV12 ! vah264enc ! fakesink` pipeline and drives it
///    to `Paused` — catches runtime failures like "no VAAPI-capable device
///    found" that only surface on a state change, not at construction time —
///    then immediately tears it back down.
///
/// Never panics; any failure at either step just means "not available",
/// logged at `info` level (this is an expected, handled path on machines
/// without a supported GPU, not a warning-worthy problem).
///
/// `Why `ensure_gstreamer_initialized()` first:` this can now run before any
/// capture ever starts — the codec selector's `supported_codecs`/
/// `StagedCaptureRow::supported_codecs` call `detect_encoder_backend`
/// (transitively, this fn) as soon as the Stream Control tab loads, not just
/// from [`start_sharing`]. Without this, `gst::ElementFactory::make` below
/// panics ("GStreamer has not been initialized") on that very first call of
/// a session, since nothing else has necessarily called `gst::init()` yet by
/// then. `gst::init()` is idempotent/cheap after the first call, so paying
/// for it here on every `probe_vaapi_encoder` call (itself cached behind
/// [`detect_encoder_backend`]'s `OnceLock`, so this really only runs once
/// per process) is free.
///
/// `Why in a child process (row 231):` the probe encodes a frame, so it submits work to the GPU's video
/// engine. On Linux that runs in a `--va-probe` child (`enc_helper::probe_in_child`) whenever encoders run
/// in helpers, so the app process itself never submits VCN work; a child that cannot run falls back to
/// probing here. `features/stream/encoder-isolation.md` "In-process VA users".
fn probe_vaapi_encoder() -> bool {
    #[cfg(target_os = "linux")]
    if crate::enc_helper::enabled() {
        if let Some(answer) = crate::enc_helper::probe_in_child() {
            return answer;
        }
    }
    probe_vaapi_encoder_here()
}

/// The `--va-probe` child's `main` (row 231): [`probe_vaapi_encoder_here`], answered as an exit code.
#[cfg(target_os = "linux")]
pub fn run_va_probe() -> i32 {
    // A driver abort here is an answer ("VA unusable"), not a bug: no core file for it.
    let zero = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: plain syscall on a valid struct.
    unsafe { libc::setrlimit(libc::RLIMIT_CORE, &zero) };
    if probe_vaapi_encoder_here() { crate::enc_helper::PROBE_AVAILABLE } else { crate::enc_helper::PROBE_UNAVAILABLE }
}

fn probe_vaapi_encoder_here() -> bool {
    if let Err(e) = ensure_gstreamer_initialized() {
        tracing::info!("GStreamer failed to initialize ({e}); using software encoder");
        return false;
    }
    if let Err(e) = gst::ElementFactory::make(VAAPI_ENCODER_ELEMENT).build() {
        tracing::info!(
            "VAAPI encoder element '{VAAPI_ENCODER_ELEMENT}' is not available ({e}); using software encoder"
        );
        return false;
    }

    let probe_description = format!(
        "videotestsrc num-buffers=1 ! videoconvert ! video/x-raw,format=NV12 ! {VAAPI_ENCODER_ELEMENT} ! fakesink"
    );
    let pipeline = match gst::parse::launch(&probe_description) {
        Ok(element) => match element.downcast::<gst::Pipeline>() {
            Ok(pipeline) => pipeline,
            Err(_) => {
                tracing::info!("VAAPI probe pipeline was not a Pipeline; using software encoder");
                return false;
            }
        },
        Err(e) => {
            tracing::info!("failed to construct VAAPI probe pipeline ({e}); using software encoder");
            return false;
        }
    };

    let probe_ok = match pipeline.set_state(gst::State::Paused) {
        Ok(_) => {
            let (state_result, _current, _pending) = pipeline.state(gst::ClockTime::from_seconds(3));
            state_result.is_ok()
        }
        Err(_) => false,
    };

    let _ = pipeline.set_state(gst::State::Null);

    if !probe_ok {
        tracing::info!(
            "VAAPI encoder '{VAAPI_ENCODER_ELEMENT}' failed to reach PAUSED (no VAAPI-capable device found?); using software encoder"
        );
    } else {
        tracing::info!("VAAPI hardware H.264 encoder '{VAAPI_ENCODER_ELEMENT}' is available");
    }

    probe_ok
}

/// Default encoder-branch framerate cap, preselected in `ui.rs`'s framerate
/// dropdown. Deliberately conservative (matches this pipeline's previous
/// hardcoded `CAPTURE_FRAMERATE` value) rather than jumping straight to the
/// [`MAX_FRAMERATE`] ceiling: a higher framerate multiplies both the
/// encoder's CPU cost and (per this module's doc comment on
/// `build_pipeline`'s `videorate` cap) how finely the same configured
/// bitrate gets sliced, so a cautious default — especially so soon after the
/// bitrate-starvation bug this same knob was originally added to fix (see
/// this module's doc comment) — is safer than maximizing it by default.
/// Users who want up to [`MAX_FRAMERATE`]'s value (desktop-only per the
/// original design; the browser client can stay lower) can select it
/// explicitly.
pub const DEFAULT_FRAMERATE: u32 = 30;

/// Hard ceiling on the user-selectable capture framerate. The original
/// project design's ceiling was 240 ("desktop clients support up to 240Hz
/// streaming"), later raised to 280 so users can explicitly experiment above
/// that spec target (the framerate dropdown) — this is *not* the value 67b2c85 capped: that fix was about
/// the encoder branch having no framerate lock at all (raw variable,
/// content-driven source rate feeding straight into the encoder's
/// bitrate/frame division), fixed by the `videorate` cap in
/// [`build_pipeline`] that locks the branch to whatever `framerate` was
/// selected — a mechanism that holds at any selected rate, so raising this
/// ceiling doesn't reintroduce that bug. What raising it *does* do: pushes
/// CPU/encoder cost higher and slices the same configured bitrate more
/// finely (see `DEFAULT_FRAMERATE`'s doc comment) with no benefit to viewers
/// today, since MJPEG-over-HTTP delivery bottlenecks around 20-30fps
/// regardless of capture framerate (a separate, known follow-up). The
/// browser client isn't held to this, but this is the native desktop
/// client. [`build_pipeline`] clamps whatever `framerate` it's given into
/// `MIN_FRAMERATE..=MAX_FRAMERATE` as a defensive belt-and-suspenders
/// measure (`ui.rs`'s dropdown already only offers values in range), so a
/// bad/malicious caller can never hand this a `framerate` of 0 (which would
/// make `key-int-max` 0, i.e. "never insert a keyframe past the first") or
/// something absurdly large.
pub const MAX_FRAMERATE: u32 = 280;

/// See [`MAX_FRAMERATE`].
pub const MIN_FRAMERATE: u32 = 1;

/// The smallest width and height an encode branch is asked for. Measured on this machine's VA encoders (row 148,
/// `vah264enc`/`vah265enc`/`vaav1enc` on `videotestsrc`): `vah264enc` and `vaav1enc` refuse (`could not link`) below 128
/// on either axis and `vah265enc` below 144 in width, so a window dragged small made every swap fail its VA build,
/// land on x264 (a 10 s freeze each time, CPU encoding for the rest of the share) and leave the viewer's hardware
/// decoder to fail on the tiny picture. 144 is the largest of them, rounded to even.
pub const MIN_ENCODE_DIM: u32 = 144;

/// `pipewiresrc` `min-buffers` for the portal stream. See
/// [`CaptureSource::launch_fragment`]: with `keepalive-time` set, one buffer is
/// always held back, and the portal's default pool of two then halves the
/// delivered rate.
const PORTAL_MIN_BUFFERS: u32 = 6;

/// Frame rate a *static* screen is kept alive at: `pipewiresrc`'s
/// `keepalive-time` is `1000 / min(selected fps, this)` ms (see
/// [`CaptureSource::launch_fragment`] for the why). The keepalive only exists
/// so an idle desktop still produces periodic frames (the encoder converges,
/// the viewer sees the stream is alive); it must stay well below any rate a
/// real source delivers, or its resends compete with real frames.
const STATIC_KEEPALIVE_FPS: u32 = 30;

/// The default keyframe (GOP) interval, in milliseconds: the Quality
/// preset's, 1000 ms (`presets::EncoderPreset`). Every destination gets this
/// unless its [`destination::VideoParams::gop_millis`] says otherwise (Text and
/// Gaming ask for 250 ms, the webcam will ask for 2000 ms), and a settings file
/// without a saved interval loads with it. Milliseconds
/// (not a `f64` seconds count) so [`destination::VideoParams`]/
/// [`branch::EncodeSettings`] can keep deriving `Eq`/`Hash` like every other
/// field on them — `f64` can't.
///
/// `Why 1000 and not the protocol spec's 2 s (§9 "the next scheduled 2 s
/// keyframe", 2026-11-04, plan decision D8):` the user's preset table. The spec
/// figure is only a self-heal *ceiling* (how long a decode glitch can last), so
/// a shorter interval stays conformant; it costs bitrate (more IDRs) and buys a
/// faster join and recovery. Overrides exist because content differs: fast
/// motion wants 250 ms, a document at 15 fps also (a keyframe is cheap there),
/// the webcam can wait 2 s.
pub const DEFAULT_GOP_MILLIS: u32 = 1000;

/// The encoder's `key-int-max` for a keyframe interval: frames, rounded to the nearest and at
/// least 1 (0 would mean "never insert a keyframe past the first", see [`MAX_FRAMERATE`]). The
/// interval is a whole number of frames, so Text's 250 ms at 15 fps is 4 frames = 267 ms
/// (measured in the rig: median keyframe gap 267 ms; 1000 ms at 60 fps 1001 ms; 250 ms at
/// 120 fps 250 ms).
fn gop_frames(gop_millis: u32, framerate: u32) -> u32 {
    ((u64::from(gop_millis) * u64::from(framerate) + 500) / 1000).max(1) as u32
}

/// Sensible default; full user-selectable bitrate UI (up to the spec's
/// 40 Mbit/s ceiling) is a later task — this is just the plumbing default.
pub const DEFAULT_BITRATE_KBPS: u32 = 8000;

/// Ensures `gst::init()` runs exactly once no matter how many times
/// [`start_sharing`] is called.
fn ensure_gstreamer_initialized() -> Result<()> {
    use std::sync::OnceLock;
    static INIT: OnceLock<std::result::Result<(), String>> = OnceLock::new();
    match INIT.get_or_init(|| gst::init().map_err(|e| e.to_string())) {
        Ok(()) => Ok(()),
        Err(e) => Err(anyhow!("gstreamer initialization failed: {e}")),
    }
}

// ---------------------------------------------------------------------
// Capture source acquisition — platform-specific. Linux/Unix goes through
// the xdg-desktop-portal `ScreenCast` + PipeWire flow (consent dialog
// required); Windows captures directly via GStreamer's
// `d3d11screencapturesrc` (no portal/consent system to go through for a
// native desktop app on Windows). Both converge on [`CaptureSource`], whose
// [`CaptureSource::launch_fragment`] is the only thing [`build_pipeline`]
// needs to know about — see this module's doc comment for the full
// pipeline shape both platforms share downstream of that first element.
// ---------------------------------------------------------------------

/// Everything needed to know how raw video enters the capture pipeline on
/// this platform, plus any resources whose lifetime must span the capture
/// (Linux: the portal session + PipeWire remote fd; Windows: nothing extra —
/// `d3d11screencapturesrc` needs no persistent handle of its own here).
enum CaptureSource {
    #[cfg(unix)]
    Portal(PortalCapture),
    /// Windows: `d3d11screencapturesrc`. `fragment` is the element already resolved for what the user picked (a
    /// screen or a window, [`crate::winsource`]), `token` what a restart needs to find the same source again; both
    /// `None`/default for a capture with no choice (the first monitor).
    #[cfg(windows)]
    Windows { fragment: String, token: Option<String> },
    /// A webcam (task I8, Linux only: `v4l2src`, see [`webcam`]). Needs no portal and no consent flow; the
    /// frames enter the System domain like Windows' desktop capture does.
    #[cfg(target_os = "linux")]
    Webcam(webcam::Spec),
    /// A gamescope session's PipeWire video node, read directly ([`gamescope`], row 142): no portal, no picker.
    #[cfg(target_os = "linux")]
    Gamescope(gamescope::Node),
    /// TEST-ONLY seam: bypasses the interactive portal/pipewiresrc (Linux)
    /// or `d3d11screencapturesrc` (Windows) acquisition entirely, launching
    /// [`build_pipeline`] directly from a caller-supplied `gst-launch`-syntax
    /// source fragment (e.g. `"videotestsrc is-live=true pattern=smpte"`)
    /// instead. Exists solely so an automated integration test can drive
    /// this module's real tee→encode→appsink→encrypt→fragment→send pipeline
    /// end to end without a human clicking the Wayland portal consent
    /// dialog. Never constructed outside `#[cfg(test)]` code — see
    /// [`start_sharing_from_test_source`].
    #[cfg(any(test, feature = "test-source"))]
    TestSource(String),
}

impl CaptureSource {
    /// A size change of this source is answered by a capture restart, never an in-place branch swap: a direct
    /// gamescope node (not the OBS camera) stalls upstream shortly after it renegotiates, hidden by the keepalive
    /// resend (see [`CaptureHandle::poll_resize`]).
    fn restarts_on_resize(&self) -> bool {
        #[cfg(target_os = "linux")]
        if let CaptureSource::Gamescope(n) = self {
            return n.kind == gamescope::Kind::Gamescope;
        }
        false
    }

    /// The `gst-launch`-syntax fragment for this platform's capture source
    /// element (see this module's doc comment) — the only piece of
    /// [`build_pipeline`]'s description that differs by platform.
    ///
    /// `framerate` is the user-selected target rate ([`build_pipeline`]'s own
    /// `framerate` parameter) — needed here (not just by the `videorate`
    /// stage further downstream) because of `keepalive-time` below: this is
    /// the only place in the pipeline that can plug the *upstream* half of
    /// the "static screen ⇒ frames stop entirely" bug (see
    /// [`build_pipeline`]'s doc comment for the downstream half).
    /// See [`CaptureErrors::silence_is_loss`].
    fn silence_means_lost(&self) -> bool {
        match self {
            #[cfg(unix)]
            CaptureSource::Portal(_) => true,
            // Gamescope repaints only when the game does; the keepalive resend below keeps a still game flowing, so
            // silence with it on means the node is gone, as for the portal.
            #[cfg(target_os = "linux")]
            CaptureSource::Gamescope(_) => true,
            #[allow(unreachable_patterns)]
            _ => false,
        }
    }

    /// The label this source's streams are announced with: "Screen" for a screen, [`webcam::LABEL`] for a
    /// camera (plan D7: an ordinary video stream whose label starts with `Webcam`, so peers that do not know
    /// webcams show it as one more stream).
    fn wire_label(&self) -> &'static str {
        match self {
            #[cfg(target_os = "linux")]
            CaptureSource::Webcam(_) => webcam::LABEL,
            #[cfg(target_os = "linux")]
            CaptureSource::Gamescope(node) => node.kind.label(),
            #[allow(unreachable_patterns)]
            _ => "Screen",
        }
    }

    fn restore_token(&self) -> Option<String> {
        match self {
            #[cfg(unix)]
            CaptureSource::Portal(portal) => portal.restore_token.clone(),
            // What a restart needs to find the same source again, see [`gamescope::TOKEN_PREFIX`].
            #[cfg(target_os = "linux")]
            CaptureSource::Gamescope(node) => Some(gamescope::Wanted::of(node).token()),
            #[cfg(windows)]
            CaptureSource::Windows { token, .. } => token.clone(),
            #[allow(unreachable_patterns)]
            _ => None,
        }
    }

    fn launch_fragment(&self, framerate: u32) -> String {
        match self {
            #[cfg(unix)]
            CaptureSource::Portal(portal) => {
                // `keepalive-time=<ms>` is load-bearing, not cosmetic: a
                // portal `ScreenCast` PipeWire stream is damage-driven by the
                // compositor (Mutter/KWin/wlroots backends) — it only pushes
                // a new buffer when something visually changed on screen. When
                // the desktop is static, `pipewiresrc` pushes *nothing at
                // all*, so the encoder's rate control has no frames to
                // converge quality back down on after a motion burst (the
                // blockiest frame of the burst stays on screen indefinitely),
                // the viewer sees no sign of life, and the destination's
                // silence watchdog would fire. `keepalive-time` (ms, 0 =
                // disabled) makes the element itself resend its last buffer
                // when the compositor delivers nothing new, turning "zero
                // frames during an idle gap of arbitrary length" into "the
                // last frame again on a steady clock".
                //
                // `Why the interval is capped at STATIC_KEEPALIVE_FPS rather
                // than following the selected rate (measured, #39):` the
                // timer fires whenever the *portal* is slower than it. On a
                // 280 Hz output the portal delivers a buffer every 3.6 ms;
                // with `keepalive-time=4` any 4 ms hiccup injects a resend of
                // the previous frame, and those resends are indistinguishable
                // from real frames downstream. They took queue slots and
                // `videorate` slots from real frames ("pipewiresrc 200 fps",
                // of which only 55 were unique). A static screen needs a
                // heartbeat, not the full selected rate, so it is 30 fps (or
                // the selected rate when that is lower). Never 0 for any
                // in-range `framerate`, so it can never disable the keepalive.
                let keepalive_ms = keepalive_ms(framerate);
                //
                // `Why min-buffers={PORTAL_MIN_BUFFERS} (measured, #39 — this is half of the "portal
                // delivers exactly half the output's rate" ceiling):`
                // `keepalive-time` makes the element keep its last buffer
                // (it resends it), so that PipeWire buffer is never handed
                // back to the producer. The portal negotiates a pool of only
                // two buffers by default, so with one held back the portal can
                // only fill one while we process the other, i.e. it waits for
                // a release every frame. Measured on `xdg-desktop-portal-wlr`
                // against a 280 Hz output, `client/scripts/portal-probe.py`,
                // DMA-BUF path (cursor mode and keepalive swept):
                //
                // | keepalive-time | min-buffers | fps |
                // | --- | --- | --- |
                // | 0 | default | 279 |
                // | 33 | default | **140** (any cursor mode) |
                // | 33 | 3, 4, 8 | 279 |
                //
                // A few spare buffers cost a few MB of GPU memory and give the
                // full rate back.
                format!(
                    "pipewiresrc fd={} path={} do-timestamp=true keepalive-time={keepalive_ms} min-buffers={PORTAL_MIN_BUFFERS}",
                    portal._pipewire_fd.as_raw_fd(),
                    portal.node_id
                )
            }
            #[cfg(target_os = "linux")]
            // The OBS virtual camera is a v4l2loopback device (no PipeWire node, see [`gamescope`]): the webcam's source.
            CaptureSource::Gamescope(gamescope::Node { camera: Some(spec), .. }) => {
                let _ = framerate;
                webcam::source_fragment(spec)
            }
            #[cfg(target_os = "linux")]
            CaptureSource::Gamescope(node) => {
                // The same element as the portal's minus `fd`/`path`: it connects to the default PipeWire daemon and
                // looks the node up by `node.name`. Keepalive and buffers as there (a still game sends nothing).
                // The object.serial when the node has one: two sessions of the same game share a `node.name`, the serial
                // is what tells them apart (row 252). The name stays the target of a node without a serial.
                let target = node.serial.map(|s| s.to_string()).unwrap_or_else(|| node.name.clone());
                let name: String = target.chars().filter(|c| !matches!(c, '"' | '\\')).collect();
                format!(
                    "{GAMESCOPE_SOURCE_PREFIX}\"{name}\" do-timestamp=true keepalive-time={} min-buffers={PORTAL_MIN_BUFFERS}",
                    keepalive_ms(framerate)
                )
            }
            #[cfg(windows)]
            CaptureSource::Windows { fragment, .. } => {
                // `fragment` is `d3d11screencapturesrc` (gst-plugins-bad's D3D11 plugin: DXGI Desktop Duplication, or
                // Windows Graphics Capture for a window) for the screen or window the user picked, see
                // [`crate::winsource::fragment`]; the default (no choice) is the first monitor.
                //
                // No `keepalive-time`-equivalent exists on this element, unlike `pipewiresrc` above; the downstream
                // `videorate` (see [`build_pipeline`]) covers a still screen.
                let _ = framerate;
                fragment.clone()
            }
            #[cfg(target_os = "linux")]
            CaptureSource::Webcam(spec) => {
                let _ = framerate;
                webcam::source_fragment(spec)
            }
            #[cfg(any(test, feature = "test-source"))]
            CaptureSource::TestSource(fragment) => {
                let _ = framerate;
                fragment.clone()
            }
        }
    }
}

/// `keepalive-time` of a `pipewiresrc` source for `framerate`: see the portal arm of
/// [`CaptureSource::launch_fragment`] for why it is capped at [`STATIC_KEEPALIVE_FPS`] and never 0.
fn keepalive_ms(framerate: u32) -> u32 {
    let fps = framerate.clamp(MIN_FRAMERATE, MAX_FRAMERATE).min(STATIC_KEEPALIVE_FPS);
    (1000 / fps).max(1)
}

/// Acquires this platform's [`CaptureSource`]. On Linux/Unix this runs the
/// interactive portal permission flow (see [`open_portal_capture`]); on
/// Windows there's no portal/consent dialog system for a native desktop app
/// to go through, so this captures directly with no user interaction beyond
/// whatever the app's own UI already asked for.
#[cfg(unix)]
async fn acquire_capture_source() -> Result<CaptureSource> {
    acquire_capture_source_restoring(None).await
}

/// [`acquire_capture_source`], asking the portal to restore a previous
/// selection (`restore_token`, from [`CaptureHandle::restore_token`]) so a
/// restart after a lost source needs no picker where the portal supports it.
#[cfg(unix)]
async fn acquire_capture_source_restoring(restore_token: Option<String>) -> Result<CaptureSource> {
    Ok(CaptureSource::Portal(open_portal_capture_restoring(restore_token.as_deref()).await?))
}

#[cfg(windows)]
async fn acquire_capture_source() -> Result<CaptureSource> {
    acquire_capture_source_restoring(None).await
}

/// Windows: `restore_token` is a [`crate::winsource::Source::token`] (what the in-app picker chose, kept by the capture
/// so an automatic restart reuses it and never asks again). The source is looked up afresh, because a monitor's
/// `HMONITOR` can change after a display change; one that is gone is an error, never another screen. No token: the
/// first monitor, as before the picker existed.
#[cfg(windows)]
async fn acquire_capture_source_restoring(restore_token: Option<String>) -> Result<CaptureSource> {
    let Some(token) = restore_token else {
        return Ok(CaptureSource::Windows { fragment: crate::winsource::DEFAULT_FRAGMENT.to_string(), token: None });
    };
    let source = crate::winsource::Source::from_token(&token).ok_or_else(|| anyhow!("unknown capture source \"{token}\""))?;
    let fragment = crate::winsource::resolve_fragment(&source)?;
    Ok(CaptureSource::Windows { fragment, token: Some(token) })
}

/// Everything obtained from the xdg-desktop-portal `ScreenCast` interface
/// needed to build the capture pipeline.
#[cfg(unix)]
struct PortalCapture {
    node_id: u32,
    /// Where the portal says the picked monitor sits in the compositor layout
    /// (`None` when the backend does not report it). Diagnostic only.
    #[cfg_attr(not(test), allow(dead_code))]
    position: Option<(i32, i32)>,
    /// Kept alive for the lifetime of the capture: `pipewiresrc` dups the fd
    /// internally when it connects to the PipeWire core, so this is not
    /// double-closed by dropping it after the pipeline is torn down — this
    /// matches the pattern in ashpd's own
    /// `examples/screen_cast_gstreamer.rs`.
    _pipewire_fd: OwnedFd,
    session: Session<Screencast>,
    /// Token the portal issued for this selection, if it persists them (see
    /// [`CaptureHandle::restore_token`]).
    restore_token: Option<String>,
}

/// The user dismissed the OS screen picker. Carried as the root cause of the
/// error [`open_portal_capture`] returns, so callers can tell a deliberate
/// cancel from a real failure with [`is_picker_cancelled`] instead of showing
/// the user an error for something they chose to do.
#[derive(Debug)]
pub struct PickerCancelled;

impl std::fmt::Display for PickerCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the screen picker was cancelled")
    }
}

impl std::error::Error for PickerCancelled {}

/// Whether `e` (anywhere in its chain) is a [`PickerCancelled`].
pub fn is_picker_cancelled(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| cause.is::<PickerCancelled>())
}

/// Whether a portal error from the `Start` step means "the user dismissed the
/// picker" rather than "the portal failed".
///
/// Three shapes count as a dismissal:
/// - `Error::Response(ResponseError::Cancelled)`: the standard answer, the
///   backend responded with response code 1.
/// - `PortalError::Cancelled`: `org.freedesktop.portal.Error.Cancelled`.
/// - **`org.freedesktop.DBus.Error.AccessDenied: Invalid session`**: what this
///   machine's `xdg-desktop-portal-wlr-patched` + `wlr-share-picker` actually
///   produce when the picker is dismissed (Esc, the Cancel button, or the
///   picker being SIGTERMed). Measured against the real portal: `Start` itself
///   fails, about a second after the dismissal, with exactly this error. The
///   UI has already torn the session down by then, so "the session is
///   gone" is the portal's only way of saying "nobody is going to be sharing
///   anything".
///
/// Everything else (`Failed`, `NotFound`, `InvalidArgument`, any other D-Bus
/// error, a missing portal) is a real failure and must still surface.
#[cfg(unix)]
fn is_portal_user_cancel(e: &ashpd::Error) -> bool {
    use ashpd::desktop::ResponseError;
    match e {
        ashpd::Error::Response(ResponseError::Cancelled) => true,
        ashpd::Error::Portal(ashpd::PortalError::Cancelled(_)) => true,
        ashpd::Error::Portal(ashpd::PortalError::ZBus(e)) | ashpd::Error::Zbus(e) => is_invalid_session_denial(e),
        _ => false,
    }
}

/// The "session no longer exists" denial described on [`is_portal_user_cancel`],
/// in both the shapes zbus can hand it back as (a raw `MethodError`, or
/// already mapped onto `fdo::Error::AccessDenied`).
#[cfg(unix)]
fn is_invalid_session_denial(e: &ashpd::zbus::Error) -> bool {
    const DENIED: &str = "org.freedesktop.DBus.Error.AccessDenied";
    const INVALID_SESSION: &str = "Invalid session";
    match e {
        ashpd::zbus::Error::MethodError(name, description, _) => {
            name.as_str() == DENIED && description.as_deref() == Some(INVALID_SESSION)
        }
        ashpd::zbus::Error::FDO(fdo) => {
            matches!(&**fdo, ashpd::zbus::fdo::Error::AccessDenied(m) if m == INVALID_SESSION)
        }
        _ => false,
    }
}

/// Runs the portal permission flow: create a session, ask to record a
/// monitor (single-source picker for this pass — a full source picker UI is
/// a later concern per this module's scoping task), start it, and open the
/// PipeWire remote fd.
///
/// Returns a clear `Err` (never panics) if the portal is unavailable or the
/// user denies/cancels the permission dialog.
#[cfg(all(unix, test))]
async fn open_portal_capture() -> Result<PortalCapture> {
    open_portal_capture_restoring(None).await
}

/// [`open_portal_capture`] with an optional token to restore.
///
/// The source types the portal is asked for: monitors, plus windows when Settings > Interface > "Window sharing"
/// (`AppSettings::offer_window_sharing`, read from disk per share, so it applies to the next share without a
/// restart) is on, or `SSS_PORTAL_SOURCES` contains `window` (the row-148 test knob, still honoured).
#[cfg(unix)]
fn portal_source_types() -> ashpd::enumflags2::BitFlags<SourceType> {
    let env = std::env::var("SSS_PORTAL_SOURCES").is_ok_and(|v| v.contains("window"));
    portal_source_types_for(env || crate::rooms::AppSettings::load().offer_window_sharing)
}

#[cfg(unix)]
fn portal_source_types_for(windows: bool) -> ashpd::enumflags2::BitFlags<SourceType> {
    let mut types = ashpd::enumflags2::BitFlags::from(SourceType::Monitor);
    if windows {
        types |= SourceType::Window;
    }
    types
}

/// `Why `PersistMode::ExplicitlyRevoked` and the token (#99):` when the
/// capture source dies (portal restarted, monitor hotplug, mode change) the
/// session restarts the capture by itself, and an unattended restart must not
/// pop a picker if the portal can avoid it. A portal that persists (xdph, GNOME,
/// KDE) re-grants the selection from the token; one that does not (stock
/// xdpw) ignores both and behaves as before, so the worst case is a picker,
/// which the session handles by never retrying past a dismissal. A first,
/// user-initiated share passes no token and always gets the picker.
#[cfg(unix)]
async fn open_portal_capture_restoring(restore_token: Option<&str>) -> Result<PortalCapture> {
    let proxy = Screencast::new()
        .await
        .context("could not reach the xdg-desktop-portal ScreenCast interface (is a portal backend, e.g. xdg-desktop-portal-gnome/-kde/-wlr, running?)")?;

    let session = proxy
        .create_session(Default::default())
        .await
        .context("failed to create a screencast portal session")?;

    proxy
        .select_sources(
            &session,
            SelectSourcesOptions::default()
                .set_cursor_mode(CursorMode::Embedded)
                .set_sources(portal_source_types())
                .set_multiple(false)
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(restore_token),
        )
        .await
        .context("portal rejected screencast source selection")?;

    let request = match proxy.start(&session, None, Default::default()).await {
        Ok(request) => request,
        Err(e) => {
            let _ = session.close().await;
            return Err(if is_portal_user_cancel(&e) {
                anyhow::Error::new(PickerCancelled)
            } else {
                anyhow::Error::new(e).context("screencast portal 'Start' request failed")
            });
        }
    };
    let response = match request.response() {
        Ok(response) => response,
        Err(e) => {
            let _ = session.close().await;
            return Err(if is_portal_user_cancel(&e) {
                anyhow::Error::new(PickerCancelled)
            } else {
                anyhow!("screencast permission was denied: {e}")
            });
        }
    };

    let stream = response
        .streams()
        .first()
        .cloned()
        .ok_or_else(|| anyhow!("portal returned no capturable monitor (permission denied or nothing selected)"))?;

    let issued_token = response.restore_token().map(str::to_owned);
    let node_id = stream.pipe_wire_node_id();
    let position = stream.position();
    tracing::info!("portal granted node {node_id} (position {position:?}, size {:?})", stream.size());

    let pipewire_fd = proxy
        .open_pipe_wire_remote(&session, Default::default())
        .await
        .context("failed to open the PipeWire remote fd from the portal")?;

    Ok(PortalCapture {
        node_id,
        position,
        _pipewire_fd: pipewire_fd,
        session,
        restore_token: issued_token,
    })
}

// ---------------------------------------------------------------------
// GStreamer pipeline construction
// ---------------------------------------------------------------------

/// Preview branch is capped to this framerate off the tee (see this
/// module's doc comment) — [`preview::spawn_preview_task`] only ever samples
/// the latest frame every 30s, so anything above "occasionally" here is
/// wasted `videoconvert`/appsink work.
const PREVIEW_BRANCH_FRAMERATE: u32 = 1;

/// The sharer's own live preview (task #78, user request 2026-10-15): its frame
/// rate, and the box its size is fitted into (aspect kept, never upscaled).
/// 1920x1080 at 30 fps is ~250 MB/s of BGRA (download + upload) and one GPU
/// scale; the full 240 fps capture is never touched. Measured in the rig (H.265
/// 240 fps, sharer CPU on top of 8 % idle): 640x360 +6 points, 1280x720 +12,
/// 1920x1080 +20, 1920x1080 at 60 fps +28 with the encoder dipping to 202 fps;
/// at 30 fps the encoder output stays at 233 fps. `Why 1080p:` the own tile on
/// the stage fills the window, 640x360 was visibly soft (user, 2026-11-04: "The
/// own screenshare preview has a really low resolution"); see
/// `superdoc/features/self-preview.md`. Do not raise the fps without re-measuring.
const LIVE_PREVIEW_FPS: u32 = 30;
const LIVE_PREVIEW_MAX_W: u32 = 1920;
const LIVE_PREVIEW_MAX_H: u32 = 1080;
/// The branch's pixel format. `Why BGRA and not RGBA:` `vapostproc` on this stack
/// labels its "RGBA" output but writes the bytes as A,B,G,R (measured with a solid
/// 0xff2040 NV12 frame: RGBA gave `ff 35 2c f9`, BGRA gave the right `35 2c f9 ff`),
/// which showed the whole preview red. BGRA is correct on both domains' scalers;
/// [`sample_to_live_frame`] swizzles it to RGBA for egui.
const LIVE_FORMAT: &str = "BGRA";
const LIVE_VALVE_NAME: &str = "live_valve";
const LIVE_CAPS_NAME: &str = "live_caps";
const LIVE_SINK_NAME: &str = "live_sink";

/// The live-preview tee branch, appended to both capture descriptions. The
/// `valve` sits **directly on the tee** (before the queue and every converter)
/// and starts closed (`drop=true`, sticky events still forwarded so caps are
/// negotiated and the first open needs no renegotiation of the elements behind
/// it): closed, a tee push costs one pad call and a buffer unref, no thread
/// hop, no scale, no download. `scale` is the domain's scaler chain
/// (`vapostproc` for GPU memory, `videoscale ! videoconvert` for system
/// memory); the size is set on `live_caps` when the branch is opened
/// ([`CaptureHandle::set_live_preview`]).
///
/// The frame rate is capped by a [`branch::RateCap`] probe on the valve's src pad
/// (installed in [`LivePreview::from_pipeline`]), not by `videorate drop-only`:
/// the portal source is variable-rate (`framerate=0/1`) and `videorate` then
/// passes every frame (measured: 240 fps reached this sink with `drop-only` and
/// a 30/1 caps filter), while `RateCap` paces by timestamp (see its doc).
///
/// `Why the appsink is` `async=false`: a sink wants a preroll buffer before the
/// pipeline may finish its PAUSED->PLAYING change, and a closed valve never
/// delivers one. Without it the **whole capture stalls**: the state change
/// hangs (5 s to "capture started", then "produced no IDR"), and the other
/// branches get one frame or none. Reproduced with `videotestsrc ! vapostproc
/// ! tee` plus this branch behind a closed valve (0 fps on the other branch;
/// 240 fps with `async=false`).
fn live_branch(scale: &str) -> String {
    format!(
        "{TEE_NAME}. ! valve name={LIVE_VALVE_NAME} drop=true drop-mode=forward-sticky-events \
            ! queue leaky=downstream max-size-buffers=1 max-size-bytes=0 max-size-time=0 \
            ! {scale} \
            ! capsfilter name={LIVE_CAPS_NAME} caps=video/x-raw,format={LIVE_FORMAT} \
            ! appsink name={LIVE_SINK_NAME} async=false emit-signals=false sync=false max-buffers=1 drop=true wait-on-eos=false"
    )
}

/// `max-size-buffers` for each encode branch's `queue leaky=downstream`
/// right after the tee (see [`branch::add_branch`]'s doc comment for the
/// full "why" — briefly: without a small bounded/leaky config there, a real
/// capture source's incoming raw-frame rate spiking under motion can
/// outpace the encoder and the queue's own defaults, blocking the whole
/// pipeline solid rather than dropping raw frames). A couple of frames'
/// worth of slack (unlike the preview branch's `max-size-buffers=1`, which
/// only ever needs the single newest frame) smooths brief scheduling jitter
/// without ever letting a real backlog accumulate.
const ENCODER_QUEUE_MAX_BUFFERS: u32 = 2;


/// The one raw pixel format the whole capture is pinned to between the
/// source and the `tee` (see [`build_pipeline`]). Every branch converts away
/// from it as it likes; nothing negotiates *back* through it.
///
/// `Why pinning a format here is load-bearing — the "real sharing produces no
/// frames" bug:` without it, the caps `pipewiresrc` negotiates against are
/// whatever the tee's branches happen to prefer at that instant — and since
/// every branch begins with converters (`videoconvert`/`videoscale`/
/// `videorate`), that is an enormous ordered caps list whose *preferred*
/// first entry is some branch's own fixed `format=…,framerate=…`.
/// `pipewiresrc` turns that list, in order, into the SPA format params it
/// offers the producer. Offered a branch-derived preference, a real portal
/// producer intermittently accepts a format it then never delivers a single
/// buffer for: the stream reaches PipeWire's `streaming` state, the
/// GStreamer bus stays completely silent, and nothing ever arrives —
/// measured with `GST_DEBUG=pipewiresrc:6` as `popped buffer (nil)` for the
/// pipeline's entire life. Downstream that surfaces only as every encode
/// branch timing out on its first IDR, i.e. sharing failing with a bare
/// "encode branch produced no IDR within 5s" and no clue as to why.
///
/// Pinning one explicit format immediately after the source makes that offer
/// deterministic and independent of the branch set — which matters far more
/// now that *every* destination is a dynamic branch added after the pipeline
/// is already playing, so the branch set at negotiation time is not even
/// stable. Measured against one real portal capture, shapes interleaved in a
/// single session to cancel out drift: **1/5 runs produced frames without
/// the pin, 5/5 with it**. Two independent shapes that also went 5/5
/// (pinning format *and* `framerate=0/1`, and pinning nothing but attaching
/// no caps-constrained branch at all) confirm the mechanism is the branch
/// caps reaching the source, not the specific format chosen.
///
/// `Why `BGRx` specifically:` it is what both real sources already produce
/// (the portal negotiated `BGRA`; Windows' `d3d11screencapturesrc` is also
/// BGRA), so the pin costs an alpha-drop rather than a real colour-space
/// conversion, and it stays a packed 4-byte format so the buffer sizes on
/// the tee are unchanged.
const SOURCE_RAW_FORMAT: &str = "BGRx";

/// Where the raw frames on the capture's `tee` live, and so which elements the
/// branches hanging off it are made of.
///
/// `Why two domains (the #39 capture/encode rework):` the original pipeline
/// was `pipewiresrc ! videoconvert ! BGRx ! tee` with a CPU `videoconvert`
/// BGRx to NV12 in every encode branch. That shape caps real 1080p screen
/// sharing well under 240 fps for three measured reasons, all removed by
/// [`Self::Gpu`]:
///
/// 1. `pipewiresrc ! videoconvert` only offers system-memory caps, so the
///    portal (`xdg-desktop-portal-wlr`) hands out **shared-memory** buffers.
///    The compositor then has to read the whole 8 MB frame back into RAM, which
///    takes longer than one vblank on a 280 Hz output, so every second
///    `copy_with_damage` is missed: the portal delivered **140 fps from a
///    280 Hz output**, exactly half, in four runs. Offering DMA-BUF (any GPU
///    element downstream does) makes the very same portal deliver **280 fps**
///    (`client/scripts/portal-probe.py`, tail starting with `vapostproc`,
///    measured).
/// 2. CPU `videoconvert` BGRx to NV12 costs ~4.7 ms per 1080p frame (a ~210
///    fps ceiling) on the thread that also runs the encoder.
/// 3. Rotating needed a second GPU round trip (see [`orientation_fragment`]).
///
/// [`Self::Gpu`] is `pipewiresrc (DMA-BUF) ! vapostproc video-direction=auto !
/// video/x-raw(memory:VAMemory),format=NV12 ! tee`: one GPU pass does colour
/// conversion and orientation, the PipeWire buffer is released immediately
/// (so the portal's small buffer pool never starves behind slow branches), and
/// the VA encoders take the VAMemory frames with no download at all.
/// [`Self::System`] is the original shape and stays the fallback for machines
/// without a working VA stack (software `x264enc`) and for Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureDomain {
    /// System-memory BGRx on the tee; branches convert on the CPU.
    System,
    /// VAMemory NV12 on the tee; branches use `vapostproc`.
    Gpu,
}

/// Name of the source-side `vapostproc` of a [`CaptureDomain::Gpu`] pipeline.
/// Its presence is how [`branch::add_branch`] tells which domain the `tee`
/// carries.
const GPU_STAGE_NAME: &str = "gpu_in";

/// Caps of the `tee` in [`CaptureDomain::Gpu`].
const GPU_TEE_CAPS: &str = "video/x-raw(memory:VAMemory),format=NV12";

impl CaptureDomain {
    /// The domain a running pipeline was built in.
    fn of(pipeline: &gst::Pipeline) -> Self {
        if pipeline.by_name(GPU_STAGE_NAME).is_some() { Self::Gpu } else { Self::System }
    }

    /// The domain to capture `source` in. [`Self::Gpu`] needs a real portal
    /// source (the only one that can hand out DMA-BUF), a working VA encoder
    /// stack and `vapostproc`; `SSS_CAPTURE_PATH=system` forces the CPU path
    /// for A/B measurements.
    fn for_source(source: &CaptureSource) -> Self {
        #[cfg(unix)]
        if matches!(source, CaptureSource::Portal(_)) && gpu_capture_available() {
            return Self::Gpu;
        }
        // Gamescope hands out memfd (system memory), never DMA-BUF (row 225): the GPU domain's `vapostproc` CPU-copies it
        // into a VA surface, guarded by `guard_gamescope_buffers`. A failed GPU start falls back to the CPU path like the portal's.
        #[cfg(target_os = "linux")]
        if matches!(source, CaptureSource::Gamescope(n) if n.kind == gamescope::Kind::Gamescope) && gpu_capture_available() {
            return Self::Gpu;
        }
        let _ = source;
        Self::System
    }
}

/// Whether [`CaptureDomain::Gpu`] can be used on this machine (cached).
#[cfg_attr(not(unix), allow(dead_code))]
fn gpu_capture_available() -> bool {
    use std::sync::OnceLock;
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        if std::env::var("SSS_CAPTURE_PATH").is_ok_and(|v| v == "system") {
            return false;
        }
        let _ = ensure_gstreamer_initialized();
        detect_encoder_backend() == EncoderBackend::Vaapi && gst::ElementFactory::find("vapostproc").is_some()
    })
}

/// Orientation stage, implementation 1: VA-API post-processing. It rotates and
/// flips on the GPU, so it is the one to use whenever VA works.
const ORIENTATION_VAPOSTPROC: &str = "vapostproc video-direction=auto";

/// Orientation stage, implementation 2: the CPU fallback for machines without
/// a working VA stack.
const ORIENTATION_VIDEOFLIP: &str = "videoflip video-direction=auto";

/// Names of the two capsfilters the orientation stage is spliced between
/// ([`arm_orientation_stage`]).
const ORIENT_IN_NAME: &str = "orient_in";
const ORIENT_OUT_NAME: &str = "orient_out";

/// Which element does the rotating when the source turns out to be rotated:
/// the orientation stage that sits between the source and the `tee`, so every
/// destination branch and both preview branches see an upright picture.
///
/// `Why this exists:` a compositor that drives a monitor rotated (e.g.
/// MangoWC's `rr:2` = 180 degrees) hands the portal/PipeWire stream the
/// *physical* scan-out orientation and only tells us about it as stream
/// metadata (`SPA_META_VideoTransform`). Nothing in the old pipeline looked at
/// it, so a rotated monitor arrived upside down (or sideways) in every viewer.
///
/// `pipewiresrc` already reads that metadata and, whenever it changes, sends a
/// `GST_TAG_IMAGE_ORIENTATION` tag downstream (`rotate-0/90/180/270` and the
/// four `flip-rotate-*`, one for each of the eight `wl_output` transforms).
/// Both elements understand `video-direction=auto`, which follows that tag,
/// so this crate has no transform table of its own to get wrong (it would
/// need the CW/CCW and flip-then-rotate conventions to match PipeWire's;
/// `capture::tests` pins what each of the eight tags does). For 90/270 the
/// element also swaps width and height, so everything downstream just sees
/// the upright size.
///
/// `Why vapostproc first, videoflip second:` measured on 1080p BGRx
/// (`gst-launch videotestsrc ! ... ! <element> ! fakesink sync=false`, 4000
/// frames, one core): `videoflip` rotate-180 tops out at about 180 fps, i.e.
/// it cannot keep a 240 fps source busy, and 90/270 is slower still (about
/// 110 fps). `vapostproc` (copy up, rotate on the GPU, copy down) does about
/// 850 fps for 180 and about 270 for 90. It is therefore preferred whenever
/// the VA encoder probe passed ([`detect_encoder_backend`]) and the element
/// exists; `videoflip` is the fallback for machines (and Windows) without VA.
///
/// `Why the stage is spliced in lazily instead of sitting in the pipeline:`
/// the requirement is that an un-rotated output pays nothing. `vapostproc` is
/// close to free in pass-through (2.86 s vs 2.66 s for 4000 frames), but
/// `videoflip` is *not*: even untagged or with `video-direction=identity` it
/// costs about 0.8 ms per 1080p frame (5.9 s vs 2.7 s for 4000 frames), and
/// on Windows no tag ever arrives. So the pipeline is built without the
/// stage, and [`arm_orientation_stage`] inserts it the moment a non-identity
/// orientation tag passes.
///
/// `Why two capsfilters around the stage:` `vapostproc` is otherwise free to
/// pick another output format (it likes NV12), which would silently un-pin
/// [`SOURCE_RAW_FORMAT`]. The second one also gives the stage a fixed output
/// format to negotiate against; its size is kept from being rescaled by the
/// tee's caps-query guard (see [`isolate_source_from_branch_renegotiation`]).
fn orientation_fragment() -> &'static str {
    use std::sync::OnceLock;
    static FRAGMENT: OnceLock<&'static str> = OnceLock::new();
    FRAGMENT.get_or_init(|| {
        let _ = ensure_gstreamer_initialized();
        let va_ok = detect_encoder_backend() == EncoderBackend::Vaapi
            && gst::ElementFactory::find("vapostproc").is_some();
        if va_ok { ORIENTATION_VAPOSTPROC } else { ORIENTATION_VIDEOFLIP }
    })
}

/// Splices `stage` (a `gst-launch` fragment, see [`orientation_fragment`])
/// between the `orient_in` and `orient_out` capsfilters the first time an
/// `image-orientation` tag other than `rotate-0` passes between them, then
/// removes its own probe. Until then those two capsfilters are linked
/// directly (a capsfilter in pass-through costs nothing).
///
/// The splice happens inside a blocking probe on `orient_in`'s src pad, on
/// the source's streaming thread, before the first buffer that follows the
/// tag. The new element's sink pad then receives the pad's sticky events
/// (caps, segment, and the tag itself) as for any newly linked pad, so
/// `video-direction=auto` sees the tag. If building or linking fails the
/// stream keeps flowing un-rotated rather than dying, and the failure is
/// logged.
fn arm_orientation_stage(pipeline: &gst::Pipeline, stage: &str) -> Result<()> {
    let before = pipeline.by_name(ORIENT_IN_NAME).ok_or_else(|| anyhow!("no element '{ORIENT_IN_NAME}'"))?;
    let after = pipeline.by_name(ORIENT_OUT_NAME).ok_or_else(|| anyhow!("no element '{ORIENT_OUT_NAME}'"))?;
    let src = before.static_pad("src").ok_or_else(|| anyhow!("'{ORIENT_IN_NAME}' has no src pad"))?;
    let pipeline = pipeline.downgrade();
    let stage = stage.to_string();

    src.add_probe(gst::PadProbeType::BLOCK | gst::PadProbeType::EVENT_DOWNSTREAM, move |pad, info| {
        let Some(gst::PadProbeData::Event(event)) = &info.data else { return gst::PadProbeReturn::Pass };
        let gst::EventView::Tag(tag) = event.view() else { return gst::PadProbeReturn::Pass };
        let Some(orientation) = tag.tag().get::<gst::tags::ImageOrientation>() else {
            return gst::PadProbeReturn::Pass;
        };
        if orientation.get() == "rotate-0" {
            return gst::PadProbeReturn::Pass;
        }
        tracing::info!("source is rotated ({}); inserting the orientation stage '{stage}'", orientation.get());
        let result = (|| -> Result<()> {
            let pipeline = pipeline.upgrade().ok_or_else(|| anyhow!("pipeline is gone"))?;
            let bin = gst::parse::bin_from_description(&stage, true)?;
            let peer = after.static_pad("sink").ok_or_else(|| anyhow!("no sink pad on '{ORIENT_OUT_NAME}'"))?;
            pad.unlink(&peer)?;
            pipeline.add(&bin)?;
            bin.sync_state_with_parent()?;
            let sink = bin.static_pad("sink").ok_or_else(|| anyhow!("stage has no sink pad"))?;
            let out = bin.static_pad("src").ok_or_else(|| anyhow!("stage has no src pad"))?;
            pad.link(&sink)?;
            out.link(&peer)?;
            Ok(())
        })();
        if let Err(e) = result {
            tracing::error!("could not insert the orientation stage, the picture stays as the source sends it: {e:#}");
            // Best effort: make sure the direct link is back.
            if let Some(peer) = after.static_pad("sink")
                && !pad.is_linked()
            {
                let _ = pad.link(&peer);
            }
        }
        gst::PadProbeReturn::Remove
    })
    .ok_or_else(|| anyhow!("failed to arm the orientation stage"))?;
    Ok(())
}

/// Element name of the `tee` every branch — fixed (preview) and
/// dynamic (one per destination, see [`branch`]) — hangs off.
const TEE_NAME: &str = "t";

/// Everything [`build_pipeline`] hands back: the pipeline itself plus the
/// elements a running capture keeps talking to.
struct CapturePipeline {
    pipeline: gst::Pipeline,
    /// Where every encode branch is added ([`branch::add_branch`]).
    tee: gst::Element,
    /// ~1fps RGB branch feeding [`preview::spawn_preview_task`].
    preview_sink: gst_app::AppSink,
    /// The sharer's own live preview branch (valve closed until asked).
    live: LivePreview,
    /// Flipped by the first buffer to reach the `tee`; see
    /// [`CaptureHandle::awaiting_first_frame`].
    frame_seen: Arc<std::sync::atomic::AtomicBool>,
    /// When the frame size at the `tee` last changed, and how many frames came since ([`SizeWatch`]).
    size: Arc<SizeWatch>,
}

/// How long the source's frame size must stay put before [`CaptureHandle::poll_resize`] acts on it, so
/// dragging a window edge (many sizes per second) causes one rebuild after it settles.
const RESIZE_SETTLE: Duration = Duration::from_millis(600);
/// The same, for a source that is restarted rather than swapped ([`CaptureSource::restarts_on_resize`]). Why longer (row 215):
/// gamescope renegotiates a stream it just connected badly: a size change landing within about half a second of a new
/// consumer's connection hands that consumer a buffer smaller than its caps and the conversion reads past the end of the
/// shared memory (SIGBUS in `queue:src`, measured: about 1 in 70 restarts when sizes changed 0.2-1.5 s apart). Waiting
/// until the size has been quiet for this long keeps our reconnect out of a burst of changes.
const GAMESCOPE_RESIZE_SETTLE_MS: u64 = 1500;
/// The least wait before restarting a direct gamescope capture that died on an error rather than on [`CaptureHandle::poll_resize`]
/// (row 224): the error comes at the first size change of a burst, the settle above has not run, and an immediate reconnect
/// SIGBUSed the client 40 ms later. Same value and reason as [`GAMESCOPE_RESIZE_SETTLE_MS`].
pub const GAMESCOPE_ERROR_RESTART_MIN: Duration = Duration::from_millis(GAMESCOPE_RESIZE_SETTLE_MS);
/// No buffer at the `tee` for this long, on a source that resends its last frame while idle (`keepalive-time`),
/// is a dead source. Faster than the pumps' watchdog (3 s + 2 s) because a portal that stops delivering after a
/// size change gives no caps event we could notice instead (measured, #141: both variants occur).
const SOURCE_GAP_LOST: Duration = Duration::from_millis(2000);
/// The loss reason [`CaptureHandle::poll_resize`] records; the session restarts without backoff for it.
pub const SOURCE_RESIZED_TEXT: &str = "the capture source stopped after it changed size";
/// Frames that must arrive at the `tee` after a size change for the source to count as alive.
const RESIZE_ALIVE_FRAMES: u64 = 3;
/// A capture that replaced a lost one ([`CaptureHandle::expect_frames`]) and has still produced no frame after this
/// long is lost again, so the restart schedule runs on to either a picture or a visible failure (row 148). A first
/// capture is exempt: an idle monitor legitimately delivers its first frame only when something repaints. So is a
/// direct gamescope source, always (row 215, [`CaptureHandle::expect_frames`]).
const FIRST_FRAME_LOST: Duration = Duration::from_secs(20);
/// After a size change a destination whose shape (aspect) is still not the source's is swapped again, at most this
/// often and this many times per size (a swap can fail, or land inside another swap).
const RESHAPE_RETRY: Duration = Duration::from_secs(3);
const RESHAPE_TRIES: u32 = 3;

/// What [`CaptureHandle::poll_resize`] has tried for the source's current size.
#[derive(Default)]
struct Reshape {
    tries: u32,
    tried_at: Option<Instant>,
}

/// Frame size at the `tee` as the caps events report it (the live size; `source_caps()` is the size the
/// destinations were built for), the time of its last change and the buffers seen since.
///
/// Why: stock xdpw stops delivering after an output mode change (measured 2026-11-05, #141: 1 of 240 fps
/// then nothing, `ext: frame capture failed: buffer constraint mismatch`, `out of buffers`) although
/// `pipewiresrc` renegotiates and pushes the new caps. A source that survives in place (a window capture)
/// keeps delivering; a direct gamescope source stalls shortly after renegotiating and is restarted on a size change
/// instead (row 215, [`CaptureSource::restarts_on_resize`]). Telling the two apart needs "caps changed at T" and "frames since T".
#[derive(Default)]
struct SizeWatch {
    changed: Mutex<Option<(u32, u32, Instant)>>,
    frames: std::sync::atomic::AtomicU64,
    /// Buffers since the change whose `GstBuffer` differs from the one before: `pipewiresrc`'s keepalive
    /// resends the held buffer, which must not read as a source that is alive.
    fresh: std::sync::atomic::AtomicU64,
    last_buffer: std::sync::atomic::AtomicUsize,
    /// Milliseconds (+1) since [`watch_base`] of the newest buffer; 0 = none yet.
    last_ms: std::sync::atomic::AtomicU64,
    /// [`GAMESCOPE_RESIZE_SETTLE_MS`] for a source that is restarted on a size change; 0 = [`RESIZE_SETTLE`].
    settle_ms: std::sync::atomic::AtomicU64,
}

fn watch_base() -> Instant {
    static BASE: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    *BASE.get_or_init(Instant::now)
}

impl SizeWatch {
    fn frames(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }

    /// How long the size must stay put before it counts as settled.
    fn settle(&self) -> Duration {
        match self.settle_ms.load(Ordering::Relaxed) {
            0 => RESIZE_SETTLE,
            ms => Duration::from_millis(ms),
        }
    }

    /// `true` while the size is still changing (inside [`Self::settle`] of the last change).
    fn resizing(&self, now: Instant) -> bool {
        self.changed.lock().unwrap().is_some_and(|(_, _, at)| now.saturating_duration_since(at) < self.settle())
    }

    fn install(self: &Arc<Self>, tee: &gst::Element) {
        let Some(pad) = tee.static_pad("sink") else { return };
        let this = self.clone();
        pad.add_probe(gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
            match &info.data {
                Some(gst::PadProbeData::Buffer(b)) => {
                    this.frames.fetch_add(1, Ordering::Relaxed);
                    this.last_ms.store(watch_base().elapsed().as_millis() as u64 + 1, Ordering::Relaxed);
                    if this.last_buffer.swap(b.as_ptr() as usize, Ordering::Relaxed) != b.as_ptr() as usize {
                        this.fresh.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Some(gst::PadProbeData::Event(event)) => {
                    if let gst::EventView::Caps(c) = event.view()
                        && let Some(s) = c.caps().structure(0)
                        && let (Ok(w), Ok(h)) = (s.get::<i32>("width"), s.get::<i32>("height"))
                    {
                        let mut at = this.changed.lock().unwrap();
                        if at.is_none_or(|(ow, oh, _)| (ow, oh) != (w as u32, h as u32)) {
                            *at = Some((w as u32, h as u32, Instant::now()));
                            this.frames.store(0, Ordering::Relaxed);
                            this.fresh.store(0, Ordering::Relaxed);
                        }
                    }
                }
                _ => {}
            }
            gst::PadProbeReturn::Ok
        });
    }
}

/// Builds and links (but does not start) the capture pipeline described in
/// this module's doc comment: source → `videoconvert` → `tee`, plus the one
/// *fixed* preview branch. It builds **no encoder at all** — every encoder
/// in this pipeline belongs to a destination and is added dynamically by
/// [`branch::add_branch`].
///
/// `Why no fixed encoder branch:` a capture can feed N rooms, each with its
/// own resolution/framerate/bitrate/encoder-backend, its own room key, and
/// its own `stream_id`. A statically-built branch could only ever serve one
/// of them, so a second, structurally different code path would be needed
/// for every other destination — and every operation the plan doc defines
/// (per-destination settings changes, transfer, fan-out, per-branch VAAPI
/// fallback) would then have to be implemented twice, with the fixed branch's
/// version unable to use the branch-swap primitive at all (you cannot swap
/// out an element `gst::parse::launch` welded into the pipeline). With every
/// destination dynamic, there is exactly one path, and the *first*
/// destination is not special in any way.
///
/// # Why there is no rate conversion *before* the `tee`
///
/// `Why:` the obvious-looking shape — cap the shared source to the selected
/// framerate once, before the tee, so every branch inherits it — **breaks
/// real screen capture outright**, while looking perfectly healthy against
/// `videotestsrc`. Measured directly against a live portal/`pipewiresrc`
/// source (this is what `live_portal_capture_feeds_a_destination_branch`
/// guards):
///
/// | shape | raw rate arriving at the tee |
/// | --- | --- |
/// | `pipewiresrc ! videoconvert ! tee` | 29.5 fps |
/// | `pipewiresrc ! videoconvert ! videorate ! capsfilter(30/1) ! tee` | **0.0 fps** |
///
/// Nothing errors on the broken shape: the pipeline reaches `Playing`, the
/// bus stays quiet, and not one buffer ever reaches the tee — so every
/// destination branch times out waiting for its first IDR and sharing fails
/// with a bare "encode branch produced no IDR within 5s". A portal source
/// negotiates `framerate=0/1` (variable, damage-driven) plus a `max-framerate`
/// hint, and a `videorate` asked to turn that into a fixed rate *on the
/// source's own streaming thread, upstream of any queue* stalls instead of
/// converting. The identical conversion works fine **downstream of the tee's
/// per-branch `queue`**, which is where it has always lived
/// ([`branch::add_branch`]) and where it stays: two branches off one real
/// portal capture were measured holding 31.5 fps and 5.5 fps simultaneously.
///
/// So the tee carries whatever the source natively produces, and **rate is a
/// per-destination concern**, converted inside each branch. The selected
/// framerate still reaches the source itself — as `keepalive-time` on the
/// Linux fragment (see [`CaptureSource::launch_fragment`]), which is what
/// guarantees a floor rate while the desktop is completely static.
///
/// `source_fragment` is [`CaptureSource::launch_fragment`]'s output — the
/// only platform-specific piece of the description below. There is
/// deliberately no `framerate` parameter: the selected rate reaches the
/// source through `source_fragment`'s own `keepalive-time` (see
/// [`CaptureSource::launch_fragment`]) and each destination through its own
/// branch's `videorate` ([`branch::add_branch`]), so nothing in *this*
/// description depends on it.
#[cfg(test)]
fn build_pipeline(source_fragment: &str) -> Result<CapturePipeline> {
    build_pipeline_in(source_fragment, CaptureDomain::System)
}

/// [`build_pipeline`] in an explicit [`CaptureDomain`].
fn build_pipeline_in(source_fragment: &str, domain: CaptureDomain) -> Result<CapturePipeline> {
    match domain {
        CaptureDomain::System => build_pipeline_with_orientation(source_fragment, orientation_fragment()),
        CaptureDomain::Gpu => build_pipeline_from_description(&gpu_pipeline_description(source_fragment), domain, ""),
    }
}

/// Logs the caps that reach the GPU stage's sink pad, every time they change (row 225): whether the source hands DMA-BUF
/// (`memory:DMABuf`) or mappable system memory, which the VA copy would read on the CPU. No-op in the System domain.
fn log_gpu_input_caps(pipeline: &gst::Pipeline) {
    let Some(pad) = pipeline.by_name(GPU_STAGE_NAME).and_then(|e| e.static_pad("sink")) else { return };
    pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, |_, info| {
        if let Some(gst::PadProbeData::Event(ev)) = &info.data
            && let gst::EventView::Caps(c) = ev.view()
        {
            tracing::info!("capture: GPU stage input caps: {}", c.caps());
        }
        gst::PadProbeReturn::Ok
    });
}

/// Why a direct gamescope buffer must not reach the consumers (row 225), or `Ok`. `frame_size` is the size the negotiated caps
/// need (0 = unknown), `buf_size` the buffer's, `memories` one `(maxsize the memory claims, size of the file behind it)` per
/// fd-backed memory (`None` = could not `fstat`, treated as fine: not our case to judge).
///
/// `Why (row 225):` gamescope hands out memfd buffers, never DMA-BUF (measured, nested and in the user's crash), and a
/// consumer (`vapostproc`'s CPU copy, `videoconvert`) maps the memory with the size it claims. When gamescope resizes it
/// truncates or reallocates the memfd, a read past the end of the file is SIGBUS, which no bus message can report.
fn gamescope_buffer_problem(frame_size: usize, buf_size: usize, memories: &[(u64, Option<u64>)]) -> Result<(), &'static str> {
    if frame_size > 0 && buf_size < frame_size {
        return Err("a buffer smaller than the negotiated frame");
    }
    if memories.iter().any(|(claimed, file)| file.is_some_and(|f| f < *claimed)) {
        return Err("a buffer whose shared memory is smaller than it claims");
    }
    Ok(())
}

#[cfg(target_os = "linux")]
mod fdmem {
    //! `gst_fd_memory_*` of libgstallocators (already linked by gstreamer-video/-app); the crate has no binding for it.
    use std::os::raw::c_int;
    #[link(name = "gstallocators-1.0")]
    unsafe extern "C" {
        pub fn gst_is_fd_memory(mem: *mut gstreamer::ffi::GstMemory) -> gstreamer::glib::ffi::gboolean;
        pub fn gst_fd_memory_get_fd(mem: *mut gstreamer::ffi::GstMemory) -> c_int;
    }
}

/// `(claimed maxsize, file size)` of every fd-backed memory of `buf`.
#[cfg(target_os = "linux")]
fn fd_memories(buf: &gst::BufferRef) -> Vec<(u64, Option<u64>)> {
    let mut out = Vec::new();
    for i in 0..buf.n_memory() {
        let mem = buf.peek_memory(i);
        let ptr = mem.as_ptr() as *mut gst::ffi::GstMemory;
        // SAFETY: `ptr` is a live GstMemory kept alive by `buf`; the fd stays owned by the memory, we only fstat it.
        unsafe {
            if fdmem::gst_is_fd_memory(ptr) == 0 {
                continue;
            }
            let fd = fdmem::gst_fd_memory_get_fd(ptr);
            let mut st: libc::stat = std::mem::zeroed();
            let file = if libc::fstat(fd, &mut st) == 0 { Some(st.st_size as u64) } else { None };
            out.push((mem.maxsize() as u64, file));
        }
    }
    out
}

/// Drops, at the direct gamescope `pipewiresrc`'s src pad, every buffer [`gamescope_buffer_problem`] rejects, so the CPU
/// read of it never happens; the silence that follows is the existing loss / resize handling's cue to restart. Logs once
/// per episode. A check-then-read race remains (gamescope can truncate between our `fstat` and the read), but the window is
/// microseconds instead of the whole life of a buffer.
#[cfg(target_os = "linux")]
fn guard_gamescope_buffers(pipeline: &gst::Pipeline) {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    let src = pipeline.iterate_recurse().into_iter().flatten().find(|e| e.factory().is_some_and(|f| f.name() == "pipewiresrc"));
    let Some(pad) = src.and_then(|e| e.static_pad("src")) else { return };
    let now = pad.current_caps().and_then(|c| gst_video::VideoInfo::from_caps(&c).ok()).map(|i| i.size()).unwrap_or(0);
    let frame_size = Mutex::new(now);
    let in_episode = AtomicBool::new(false);
    let dropped = AtomicU64::new(0);
    pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM | gst::PadProbeType::BUFFER, move |_, info| {
        match &info.data {
            Some(gst::PadProbeData::Event(ev)) => {
                if let gst::EventView::Caps(c) = ev.view() {
                    *frame_size.lock().unwrap() = gst_video::VideoInfo::from_caps(c.caps()).map(|i| i.size()).unwrap_or(0);
                }
            }
            Some(gst::PadProbeData::Buffer(buf)) => {
                let verdict = gamescope_buffer_problem(*frame_size.lock().unwrap(), buf.size(), &fd_memories(buf));
                if let Err(why) = verdict {
                    let n = dropped.fetch_add(1, Ordering::Relaxed) + 1;
                    if !in_episode.swap(true, Ordering::Relaxed) {
                        tracing::warn!("capture: dropping {why} from the gamescope source (not read, would be SIGBUS); {n} dropped so far");
                    }
                    return gst::PadProbeReturn::Drop;
                }
                in_episode.store(false, Ordering::Relaxed);
            }
            _ => {}
        }
        gst::PadProbeReturn::Ok
    });
}

/// The decision of [`repair_frozen_source_pts`], free of GStreamer so it is unit-testable. Times are nanoseconds.
///
/// While the source's PTS keeps advancing it is left alone. The first buffer whose PTS is missing or not past the
/// previous one switches the stream to restamping for good: from then on every buffer gets its arrival running time,
/// kept strictly increasing. `Why for good:` switching back to the source's own PTS later would mix two timelines in
/// one stream, and an arrival time is what `do-timestamp=true` asks for anyway.
#[derive(Debug, Default)]
struct PtsRepair {
    last: Option<u64>,
    restamping: bool,
}

impl PtsRepair {
    /// The PTS to give a buffer, or `None` to keep its own. `arrival` is its arrival running time, if known.
    fn decide(&mut self, pts: Option<u64>, arrival: Option<u64>) -> Option<u64> {
        if !self.restamping {
            match (pts, self.last) {
                (Some(p), None) => {
                    self.last = Some(p);
                    return None;
                }
                (Some(p), Some(l)) if p > l => {
                    self.last = Some(p);
                    return None;
                }
                _ => self.restamping = true,
            }
        }
        let floor = self.last.map_or(0, |l| l + 1);
        let new = arrival.unwrap_or(floor).max(floor);
        self.last = Some(new);
        Some(new)
    }
}

/// Restamps, at the `pipewiresrc` src pad, the buffers of a source whose PTS stops advancing ([`PtsRepair`]), with
/// their arrival running time: the DTS `do-timestamp=true` sets, else the pipeline clock.
///
/// `Why (measured on niri 26.04 + xdg-desktop-portal-gnome, PipeWire 1.6.12, GStreamer 1.28.9):` niri's ScreenCast
/// stream reaches `pipewiresrc` with a PTS frozen at the first frame's value (every buffer the same PTS, while the
/// `do-timestamp` DTS advances ~6 ms per frame at 165 Hz). Every [`branch::RateCap`] then sees "no time has passed" and
/// drops every frame after the first: the share sends one IDR and freezes (`the source delivers frames but the encoder
/// emits none`; 0 encoded fps in `live_portal_capture_feeds_a_destination_branch`, 30 fps with this probe). Sources whose
/// PTS advances (xdg-desktop-portal-wlr, a direct gamescope node) pass through untouched.
fn repair_frozen_source_pts(pipeline: &gst::Pipeline) {
    use std::sync::Mutex;
    let src = pipeline.iterate_recurse().into_iter().flatten().find(|e| e.factory().is_some_and(|f| f.name() == "pipewiresrc"));
    let Some(src) = src else { return };
    let Some(pad) = src.static_pad("src") else { return };
    let repair = Mutex::new(PtsRepair::default());
    let weak_src = src.downgrade();
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        let Some(gst::PadProbeData::Buffer(buffer)) = &mut info.data else { return gst::PadProbeReturn::Ok };
        let arrival = buffer.dts().or_else(|| {
            let el = weak_src.upgrade()?;
            Some(el.clock()?.time().saturating_sub(el.base_time()?))
        });
        let mut repair = repair.lock().unwrap();
        let was_restamping = repair.restamping;
        let Some(new_pts) = repair.decide(buffer.pts().map(|t| t.nseconds()), arrival.map(|t| t.nseconds())) else {
            return gst::PadProbeReturn::Ok;
        };
        if !was_restamping {
            tracing::info!("capture: the source's PTS does not advance ({:?}); restamping frames with their arrival time", buffer.pts());
        }
        buffer.make_mut().set_pts(gst::ClockTime::from_nseconds(new_pts));
        gst::PadProbeReturn::Ok
    });
}

/// How a direct gamescope node's source fragment starts; what [`build_pipeline_from_description`] recognises it by.
#[cfg(target_os = "linux")]
const GAMESCOPE_SOURCE_PREFIX: &str = "pipewiresrc target-object=";

/// Name of the queue [`decoupled_source`] puts right behind the portal source.
const PORTAL_QUEUE_NAME: &str = "portal_queue";

/// `source_fragment` with a small `queue` right behind it when it is the
/// portal's `pipewiresrc`; any other source is returned unchanged.
///
/// `Why (task #52, stock xdg-desktop-portal-wlr 0.8.4 on sway 1.12):` the queue
/// is what stops the capture start from flapping the PipeWire stream. In
/// `pipewiresrc`'s `READY -> PAUSED` change the stream first goes `streaming`
/// (a stream starts active, that is how it gets linked and negotiated), and
/// only once the element's `start()` is done does it call
/// `pw_stream_set_active(false)` to hold the stream until `PLAYING`, which
/// then re-activates it. `start()` runs on the source's streaming thread
/// *after* it has pushed the negotiated caps downstream, and a caps event is
/// handled synchronously by every element behind the source. Behind a heavy
/// chain (here `vapostproc`, the tee and the preview branch's own `vapostproc`
/// and `videoconvert`: ~1.3 ms, `GST_DEBUG=pipewiresrc:6`) the portal has been
/// `streaming` that long when the pause arrives, i.e. it has already asked the
/// compositor for its first frame, and the pause + resume 100 us later makes
/// stock xdpw (ext-image-copy-capture backend, which creates a frame object on
/// every `streaming` without checking for an outstanding one) ask for a second
/// frame: `ext_image_copy_capture_session_v1#N: error 1: session already has a
/// frame object`, xdpw exits, the node is gone and the share fails.
/// A queue accepts the caps event and hands it to its own thread, so `start()`
/// follows the `streaming` state by ~100 us, the pause + resume then land
/// before the portal has requested anything and xdpw never sees the flap.
/// Measured with `portal-probe.py` and this exact tail against stock xdpw 0.8.4:
/// without the queue the stream flaps and xdpw dies, 4/4 runs with it do not
/// flap and deliver 239 fps. Any element order that makes the caps handling
/// behind the source cheap would do; a queue is the one that does not depend
/// on which elements follow.
///
/// Costs one thread hop per frame. 2 buffers is enough: the portal pool is 16
/// ([`PORTAL_MIN_BUFFERS`] only raises the floor) and a full queue just blocks
/// the source like any slow consumer would.
fn decoupled_source(source_fragment: &str) -> String {
    if source_fragment.starts_with("pipewiresrc") {
        format!("{source_fragment} ! queue name={PORTAL_QUEUE_NAME} max-size-buffers=2 max-size-bytes=0 max-size-time=0")
    } else {
        source_fragment.to_string()
    }
}

/// [`build_pipeline`] with the orientation stage ([`arm_orientation_stage`])
/// chosen by the caller, so the tests can run both implementations
/// ([`ORIENTATION_VAPOSTPROC`] and [`ORIENTATION_VIDEOFLIP`]) on any machine.
/// System domain only: the GPU domain's `vapostproc` is the orientation stage.
fn build_pipeline_with_orientation(source_fragment: &str, orientation: &str) -> Result<CapturePipeline> {
    let source_fragment = decoupled_source(source_fragment);
    let description = format!(
        "{source_fragment} \
         ! videoconvert \
         ! capsfilter name={ORIENT_IN_NAME} caps=video/x-raw,format={SOURCE_RAW_FORMAT} \
         ! capsfilter name={ORIENT_OUT_NAME} caps=video/x-raw,format={SOURCE_RAW_FORMAT} \
         ! tee name={TEE_NAME} \
         {TEE_NAME}. ! queue leaky=downstream max-size-buffers=1 \
            ! videorate drop-only=true \
            ! video/x-raw,framerate={PREVIEW_BRANCH_FRAMERATE}/1 \
            ! videoconvert \
            ! video/x-raw,format=RGB \
            ! appsink name=preview_sink emit-signals=false sync=false max-buffers=1 drop=true wait-on-eos=false \
         {live}",
        live = live_branch("videoscale ! videoconvert"),
    );
    build_pipeline_from_description(&description, CaptureDomain::System, orientation)
}

/// The [`CaptureDomain::Gpu`] description: see [`CaptureDomain`] for why it is
/// shaped like this. The preview branch downloads from the GPU itself
/// (`vapostproc` to a system-memory BGRx, at 1 fps).
fn gpu_pipeline_description(source_fragment: &str) -> String {
    let source_fragment = decoupled_source(source_fragment);
    format!(
        "{source_fragment} \
         ! vapostproc name={GPU_STAGE_NAME} video-direction=auto \
         ! capsfilter caps={GPU_TEE_CAPS} \
         ! tee name={TEE_NAME} \
         {TEE_NAME}. ! queue leaky=downstream max-size-buffers=1 \
            ! videorate drop-only=true \
            ! vapostproc \
            ! video/x-raw,format={SOURCE_RAW_FORMAT},framerate={PREVIEW_BRANCH_FRAMERATE}/1 \
            ! videoconvert \
            ! video/x-raw,format=RGB \
            ! appsink name=preview_sink emit-signals=false sync=false max-buffers=1 drop=true wait-on-eos=false \
         {live}",
        live = live_branch("vapostproc"),
    )
}

fn build_pipeline_from_description(description: &str, domain: CaptureDomain, orientation: &str) -> Result<CapturePipeline> {
    let element = gst::parse::launch(description)
        .with_context(|| format!("failed to construct capture pipeline: {description}"))?;
    let pipeline = element
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("gst::parse::launch did not return a top-level Pipeline"))?;
    // Before any state change, not after the start: a pipeline still in its start already pushes gamescope's buffers
    // into the consumer (measured, row 225: the SIGBUS hit a restarted pipeline that had not finished starting).
    #[cfg(target_os = "linux")]
    if description.contains(GAMESCOPE_SOURCE_PREFIX) {
        guard_gamescope_buffers(&pipeline);
    }
    // Before any state change too, so the very first buffer passes it.
    if description.starts_with("pipewiresrc") {
        repair_frozen_source_pts(&pipeline);
    }

    let preview_sink = pipeline
        .by_name("preview_sink")
        .ok_or_else(|| anyhow!("pipeline has no element named 'preview_sink'"))?
        .downcast::<gst_app::AppSink>()
        .map_err(|_| anyhow!("'preview_sink' element is not an AppSink"))?;

    let tee = pipeline
        .by_name(TEE_NAME)
        .ok_or_else(|| anyhow!("pipeline has no element named '{TEE_NAME}'"))?;

    let live = LivePreview::from_pipeline(&pipeline)?;

    isolate_source_from_branch_renegotiation(&tee, domain)?;
    if domain == CaptureDomain::System {
        arm_orientation_stage(&pipeline, orientation)?;
    }

    // Installed before the pipeline ever leaves `Null`, so the very first
    // buffer cannot slip past it. Removes itself after firing: no per-buffer
    // cost for the life of the capture.
    let frame_seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
    if let Some(sink_pad) = tee.static_pad("sink") {
        let seen = frame_seen.clone();
        sink_pad.add_probe(gst::PadProbeType::BUFFER, move |_pad, _info| {
            seen.store(true, Ordering::Release);
            gst::PadProbeReturn::Remove
        });
    }

    let size = Arc::new(SizeWatch::default());
    size.install(&tee);

    Ok(CapturePipeline { pipeline, tee, preview_sink, live, frame_seen, size })
}

/// Stops a branch being added to the live `tee` from asking everything
/// *upstream* of the tee to renegotiate, by dropping `RECONFIGURE` events at
/// the tee's sink pad.
///
/// # Why this is the difference between real screen sharing working and not
///
/// `Why:` linking a new branch onto a `tee` that is already `Playing` makes
/// GStreamer send one `GST_EVENT_RECONFIGURE` upstream, which is how a newly
/// added consumer normally asks the producer to renegotiate for it. Against
/// a real portal capture, `pipewiresrc` acts on it by renegotiating its
/// PipeWire stream with the compositor's producer — **and the producer never
/// sends another buffer**. Not an error, not an EOS, nothing on the bus: the
/// stream sits in PipeWire's `streaming` state forever with no data.
///
/// Measured directly against one live portal capture, sampling the raw frame
/// rate off the tee every 1.5s:
///
/// | | frames off the tee |
/// | --- | --- |
/// | before adding a branch | 44.7, 29.3, 65.3, 32.7, 28.7 fps |
/// | after `add_branch`, reconfigure allowed upstream | 0.7, 0.0, 0.0, 0.0, 0.0 fps |
/// | after `add_branch`, reconfigure dropped here | 28.7, 28.7, 28.7, 28.7, 28.7 fps |
///
/// This is precisely the regression the all-dynamic-branch restructuring
/// introduced, and precisely why the whole unit suite stayed green while real
/// sharing was broken. Before it, the encode branch was *fixed* — built into
/// the launch description, linked before the pipeline ever left `Null` — so
/// no pad was ever added to a live tee and no reconfigure was ever sent.
/// Now every destination is dynamic, so the **first** destination of every
/// share kills the very source it is trying to encode, and the only symptom
/// downstream is `add_branch_live` timing out on its first IDR. A
/// `videotestsrc` renegotiates instantly and silently, which is why no test
/// could see it (see
/// `capture::tests::live_portal_capture_feeds_a_destination_branch`).
///
/// `Why dropping the event is correct rather than a workaround:` a
/// reconfigure asks upstream to produce something different. Upstream of
/// this tee there is nothing to ask for — the chain is
/// `<source> ! videoconvert ! video/x-raw,format=BGRx` (see
/// [`SOURCE_RAW_FORMAT`]), whose output format is pinned by us and whose
/// frame size is dictated by the compositor, not negotiable by us. And no
/// branch needs it to change: every branch begins with its own
/// `videoconvert`/`videoscale`/`videorate` and converts from whatever the
/// tee carries to whatever that destination wants. So the event has no
/// legitimate work to do here, and forwarding it only exposes the source to
/// a renegotiation it cannot survive.
fn isolate_source_from_branch_renegotiation(tee: &gst::Element, domain: CaptureDomain) -> Result<()> {
    let sink = tee
        .static_pad("sink")
        .ok_or_else(|| anyhow!("tee '{TEE_NAME}' has no sink pad to guard against renegotiation"))?;

    sink.add_probe(gst::PadProbeType::EVENT_UPSTREAM, |_, info| {
        if let Some(gst::PadProbeData::Event(event)) = &info.data
            && event.type_() == gst::EventType::Reconfigure
        {
            tracing::debug!("dropping an upstream RECONFIGURE at the capture tee (see build_pipeline)");
            return gst::PadProbeReturn::Drop;
        }
        gst::PadProbeReturn::Ok
    })
    .ok_or_else(|| anyhow!("failed to install the renegotiation guard on tee '{TEE_NAME}'"))?;

    // Same idea for the CAPS *query*: the tee answers it with the union of its
    // branches' preferences, and any one of them may be a fixed size (a
    // destination's encode size, the room-preview branch's vapostproc). A
    // source-side element that can scale (`vapostproc`, see
    // [`orientation_fragment`]) takes such an answer as an instruction and
    // shrinks the whole capture to that size before it reaches any other
    // branch. This is not hypothetical: the old 320x180 self-preview branch
    // (now removed) leaked its size upstream exactly like this. `videoconvert`/
    // `videoflip` never scale, which is why nothing needed this before.
    // Answering "anything in the pinned format" keeps every branch's wishes
    // where they belong, inside the branch. Keep it even though that branch
    // is gone: both capture domains still rely on it.
    sink.add_probe(gst::PadProbeType::QUERY_DOWNSTREAM, move |_, info| {
        if let Some(gst::PadProbeData::Query(query)) = &mut info.data
            && let gst::QueryViewMut::Caps(q) = query.view_mut()
        {
            let any_size = match domain {
                CaptureDomain::System => gst::Caps::builder("video/x-raw").field("format", SOURCE_RAW_FORMAT).build(),
                CaptureDomain::Gpu => gst::Caps::builder("video/x-raw")
                    .features(["memory:VAMemory"])
                    .field("format", "NV12")
                    .build(),
            };
            let answer = match q.filter() {
                Some(filter) => filter.intersect_with_mode(&any_size, gst::CapsIntersectMode::First),
                None => any_size,
            };
            q.set_result(&answer);
            return gst::PadProbeReturn::Handled;
        }
        gst::PadProbeReturn::Ok
    })
    .ok_or_else(|| anyhow!("failed to install the caps-query guard on tee '{TEE_NAME}'"))?;

    Ok(())
}

/// Builds the capture pipeline and drives it to `Playing`, waiting for the
/// state change to actually settle (success or error) before returning.
/// Production code uses [`start_pipeline_bounded`] (same steps, bounded and
/// bus-aware); this synchronous form is kept for the tests.
///
/// On any failure (construction or state-change), tears the pipeline back
/// down to `Null` before returning `Err`, so a failed attempt never leaks a
/// half-started pipeline.
///
/// No encoder-backend fallback here any more, unlike the version that built
/// a fixed encoder branch: this pipeline contains no encoder at all, so
/// there is nothing VAAPI-specific that can fail at this stage. That
/// fallback now lives per destination, where it belongs — see
/// [`branch::add_branch_with_fallback`]/[`branch::add_branch_live`].
///
/// `Why this is a plain, synchronous fn, never called directly from async
/// code:` [`Element::state`]'s blocking wait below takes a `ClockTime`
/// timeout argument, but that timeout is **not reliable** under real-world
/// contention — measured directly while diagnosing the "repeated Stop→Share
/// restart cycles permanently wedge the backend" bug (history: the
/// Electron-era frontend notes, since removed from the docs): starting a new capture
/// immediately after the previous one's portal session/pipeline finished
/// tearing down can leave `pipewiresrc`'s state change stuck deep inside
/// GStreamer/PipeWire's own synchronization for far longer than the 5s
/// argument here promises — observed anywhere from several seconds to
/// indefinitely, in the same process, across otherwise-identical repeated
/// attempts. Every caller of [`start_pipeline`] therefore MUST run it via
/// `tokio::task::spawn_blocking` (see [`start_sharing_with_source`]) rather
/// than calling it inline from an `async fn` — a call that can genuinely
/// never return must never run on one of the Tokio runtime's own (small,
/// fixed-size) worker threads, or enough repeated stalls permanently starve
/// every other task sharing that pool, including `driver.rs`'s poll loop and
/// every other task that `block_on`s into the runtime — which is
/// exactly the "every subsequent command silently never resolves" symptom
/// reported. Moving the block onto `spawn_blocking`'s separate, elastic
/// thread pool doesn't fix GStreamer's own timeout unreliability, but it
/// confines the damage to one throwaway blocking-pool thread instead of
/// starving the whole app.
#[cfg(test)]
fn start_pipeline(source_fragment: &str, domain: CaptureDomain) -> Result<CapturePipeline> {
    let built = build_pipeline_in(source_fragment, domain)?;
    play_and_wait(&built.pipeline)?;
    Ok(built)
}

/// Pause between a portal capture's `PAUSED` and `PLAYING` (task #112).
///
/// `Why:` `pipewiresrc` takes its stream streaming -> paused -> streaming at every start (see
/// [`decoupled_source`]); stock xdg-desktop-portal-wlr 0.8.4 asks the compositor for a frame on every
/// `streaming` and dies with `session already has a frame object` when the resume arrives while the
/// previous frame is still outstanding. The queue of [`decoupled_source`] only shortens the first
/// `streaming` -> paused gap; with the pause and the resume ~100 us apart (one `set_state(Playing)`)
/// the crash still hit 17-28 % of starts in the headless rig (A/B inside one rig, 30-40 starts per
/// value: 11/39 and 7/40 crashes at 240 and 60 Hz with no pause, 1/40 at 10 ms and 60 Hz, 0/30 at
/// 10 ms and 240 Hz, 0/110 at 30 ms or more). Holding the stream paused for 30 ms lets the compositor
/// deliver the outstanding frame (4-17 ms for a 240-60 Hz output) before the resume. Task #122:
/// the same pause is what makes xdpw's `paused` visible more often (roughly half of the starts), and
/// a visible one leaves the stream stuck in "out of buffers" (the #52 observation, which #112 wrongly
/// called not reproducible: it only looked at starts that did not hit it); [`repair_portal_start`]
/// takes those starts through one more pause/resume. A shorter pause does not avoid it: 0 ms crashed
/// xdpw instead (20-50 % of starts), 10 ms was stuck as often as 30 ms.
const PORTAL_START_SETTLE: Duration = Duration::from_millis(30);

/// What the portal stream's first buffer looked like, see [`watch_first_buffer`].
struct FirstBuffer {
    /// Set when the buffer passed the probe.
    seen: Arc<std::sync::atomic::AtomicBool>,
    /// Set when that buffer carried `GST_BUFFER_FLAG_CORRUPTED`.
    corrupt: Arc<std::sync::atomic::AtomicBool>,
}

impl FirstBuffer {
    /// Waits up to `limit` for the buffer; true when it arrived.
    fn wait(&self, limit: Duration) -> bool {
        let started = Instant::now();
        while !self.seen.load(Ordering::Acquire) && started.elapsed() < limit {
            std::thread::sleep(Duration::from_millis(2));
        }
        self.seen.load(Ordering::Acquire)
    }

    fn is_corrupt(&self) -> bool {
        self.corrupt.load(Ordering::Acquire)
    }
}

/// A one-shot probe on `pad` that records whether the next buffer is flagged corrupted
/// ([`repair_portal_start`]).
fn watch_first_buffer(pad: &gst::Pad) -> FirstBuffer {
    let seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let corrupt = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (s, c) = (seen.clone(), corrupt.clone());
    pad.add_probe(gst::PadProbeType::BUFFER, move |_pad, info| {
        if let Some(gst::PadProbeData::Buffer(buffer)) = &info.data
            && buffer.flags().contains(gst::BufferFlags::CORRUPTED)
        {
            c.store(true, Ordering::Release);
        }
        s.store(true, Ordering::Release);
        gst::PadProbeReturn::Remove
    });
    FirstBuffer { seen, corrupt }
}

/// The source pad of the portal pipeline's `pipewiresrc`, `None` for any other source.
fn portal_source_pad(pipeline: &gst::Pipeline) -> Option<gst::Pad> {
    pipeline.by_name(PORTAL_QUEUE_NAME)?;
    pipeline
        .iterate_elements()
        .into_iter()
        .flatten()
        .find(|e| e.factory().is_some_and(|f| f.name() == "pipewiresrc"))?
        .static_pad("src")
}

/// How many times a portal start whose first buffer is flagged corrupted is re-flapped before it is
/// given up (see [`repair_portal_start`]). One repair always worked in the rig; two more are the
/// margin.
const PORTAL_FLAP_REPAIRS: usize = 3;

/// How long to wait for the portal stream's first buffer after `PLAYING`. It arrived 2-10 ms after
/// `PLAYING` in every rig start; the limit only bounds the wait on a portal that delivers nothing
/// before the first change on screen.
const PORTAL_FIRST_BUFFER_WAIT: Duration = Duration::from_millis(200);

/// Task #122: takes a portal capture whose first buffer arrived corrupted through
/// pause -> [`PORTAL_START_SETTLE`] -> `PLAYING` again until it does not.
///
/// `Why:` stock xdg-desktop-portal-wlr (a driver stream) dequeues a buffer and asks the compositor
/// for a frame the moment the stream first goes `streaming`. When `pipewiresrc`'s start-up
/// deactivation ([`decoupled_source`]) reaches xdpw as a visible `paused` (roughly half of the
/// starts with the [`PORTAL_START_SETTLE`] pause, more under load), xdpw queues that half-written
/// buffer to a consumer that is not running, so it arrives flagged `CORRUPTED` as the first buffer;
/// from there xdpw dequeues all 16 buffers, the consumer takes two, and xdpw is stuck in
/// `out of buffers` for good: the share stays "starting", no frame ever reaches the tee. A corrupted
/// *first* buffer is a reliable sign of that (every start in the rig: corrupted first buffer <=>
/// stuck, clean <=> fine). A second pause/resume, with xdpw idle this time, unsticks it.
fn repair_portal_start(pipeline: &gst::Pipeline, pad: &gst::Pad, first: FirstBuffer) -> Result<()> {
    let mut first = first;
    let mut repairs = 0;
    while first.wait(PORTAL_FIRST_BUFFER_WAIT) && first.is_corrupt() {
        if repairs == PORTAL_FLAP_REPAIRS {
            let _ = pipeline.set_state(gst::State::Null);
            return Err(anyhow::Error::new(StartFailed(format!(
                "the portal stream was still corrupt after {PORTAL_FLAP_REPAIRS} restarts; the portal backend is stuck"
            ))));
        }
        repairs += 1;
        tracing::info!("portal stream stalled by the start-up flap (first buffer corrupted); restarting it, attempt {repairs}");
        if let Err(e) = pipeline.set_state(gst::State::Paused) {
            let detail = take_bus_error(pipeline);
            let _ = pipeline.set_state(gst::State::Null);
            return Err(start_failure(format!("failed to pause capture pipeline: {e}"), detail));
        }
        let _ = pipeline.state(gst::ClockTime::from_seconds(5));
        std::thread::sleep(PORTAL_START_SETTLE);
        first = watch_first_buffer(pad);
        if let Err(e) = pipeline.set_state(gst::State::Playing) {
            let detail = take_bus_error(pipeline);
            let _ = pipeline.set_state(gst::State::Null);
            return Err(start_failure(format!("failed to restart capture pipeline: {e}"), detail));
        }
    }
    Ok(())
}

/// The blocking half of [`start_pipeline`]: `Playing`, then wait for the state
/// change to settle. On failure the pipeline is back at `Null` and the error
/// carries the text of the bus error that explains it (see [`start_failure`]).
fn play_and_wait(pipeline: &gst::Pipeline) -> Result<()> {
    // The portal's `pipewiresrc` is taken through PAUSED first and held there long enough for the
    // portal to finish the frame it asked for when the stream first went `streaming`
    // ([`PORTAL_START_SETTLE`]); its first buffer is then checked ([`repair_portal_start`]).
    let portal_pad = portal_source_pad(pipeline);
    if portal_pad.is_some() {
        if let Err(e) = pipeline.set_state(gst::State::Paused) {
            let detail = take_bus_error(pipeline);
            let _ = pipeline.set_state(gst::State::Null);
            return Err(start_failure(format!("failed to pause capture pipeline: {e}"), detail));
        }
        let _ = pipeline.state(gst::ClockTime::from_seconds(5));
        std::thread::sleep(PORTAL_START_SETTLE);
    }
    let first = portal_pad.as_ref().map(watch_first_buffer);
    if let Err(e) = pipeline.set_state(gst::State::Playing) {
        let detail = take_bus_error(pipeline);
        let _ = pipeline.set_state(gst::State::Null);
        return Err(start_failure(format!("failed to start capture pipeline: {e}"), detail));
    }
    if let (Some(pad), Some(first)) = (portal_pad, first) {
        repair_portal_start(pipeline, &pad, first)?;
    }

    // Wait for the pipeline to actually get moving (or fail) before telling
    // the room this stream exists — announcing a stream that then
    // immediately errors out would be a confusing "stream with no frames"
    // for other members. `state()` blocks until the async state change
    // settles (success or error) or the timeout elapses — see
    // [`start_pipeline`]'s `Why:` note for why that promise isn't trusted by
    // any caller.
    let (state_result, _current, _pending) = pipeline.state(gst::ClockTime::from_seconds(5));
    if let Err(e) = state_result {
        let detail = take_bus_error(pipeline);
        let _ = pipeline.set_state(gst::State::Null);
        return Err(start_failure(format!("capture pipeline failed to reach PLAYING: {e:?}"), detail));
    }
    Ok(())
}

/// How long one capture start attempt may take before it is given up. A
/// healthy start settles in 100-300 ms (3 s measured under a 36-thread CPU
/// stress); a dead portal node leaves `pipewiresrc`'s state change blocked for
/// 30 s (measured, killed xdpw, `Element failed to change its state`).
const START_TIMEOUT: Duration = Duration::from_secs(8);

/// The same for the CPU fallback attempt after a GPU start failed. Shorter: if
/// the GPU attempt died because the portal did (xdpw's flap crash reports as
/// `not-negotiated` without a `target not found`), this attempt can only run
/// into the timeout, and the user is waiting for it.
const FALLBACK_START_TIMEOUT: Duration = Duration::from_secs(5);

/// Why a capture start failed in a way a second attempt on the same portal
/// node cannot fix. Carried as the root cause of the error, see
/// [`start_is_hopeless`].
#[derive(Debug)]
struct StartFailed(String);

impl std::fmt::Display for StartFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StartFailed {}

/// Whether `e` is a [`StartFailed`]: the portal's stream is gone or never
/// answered, so the CPU fallback must not reconnect to the same node.
fn start_is_hopeless(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| cause.is::<StartFailed>())
}

/// Text `pipewiresrc` reports (`on_state_changed`, `stream error: ...`) when
/// the portal node is gone: the xdpw process died or the stream was closed.
const SOURCE_GONE_TEXT: &str = "target not found";

/// `what` + the bus error `detail`, as a [`StartFailed`] when the detail says
/// the portal node is gone and as a plain error otherwise.
fn start_failure(what: String, detail: Option<String>) -> anyhow::Error {
    match detail {
        Some(d) if d.contains(SOURCE_GONE_TEXT) => anyhow::Error::new(StartFailed(format!(
            "the screen-capture portal's stream is gone ({d}); the portal backend most likely exited"
        ))),
        Some(d) => anyhow!("{what}: {d}"),
        None => anyhow!("{what}"),
    }
}

/// The first error message on `pipeline`'s bus as `element: error (debug)`,
/// removing it. Other message types stay queued for the capture-level watcher.
///
/// Waits up to 300 ms for it: a failed state change returns before
/// `pipewiresrc`'s own error message has reached the bus (measured, #59:
/// `StateChangeError` with an empty bus, the `target not found` arrived
/// afterwards), and without the reason a dead portal looks like a GPU failure.
fn take_bus_error(pipeline: &gst::Pipeline) -> Option<String> {
    let msg = pipeline.bus()?.timed_pop_filtered(gst::ClockTime::from_mseconds(300), &[gst::MessageType::Error])?;
    Some(describe_bus_error(&msg))
}

fn describe_bus_error(msg: &gst::Message) -> String {
    match msg.view() {
        gst::MessageView::Error(err) => {
            let src = err.src().map(|s| s.path_string().to_string()).unwrap_or_else(|| "?".to_string());
            format!("{src}: {}{}", err.error(), err.debug().map(|d| format!(" ({d})")).unwrap_or_default())
        }
        _ => String::new(),
    }
}

/// [`start_pipeline`] for async callers, bounded by [`START_TIMEOUT`] and
/// ended early by the first bus error.
///
/// `Why (task #59):` the plain blocking start can sit in `pipewiresrc`'s state
/// change for 30 s when the portal's node dies (xdpw crash: the stock-xdpw
/// start-up flap, see [`decoupled_source`]), and then the CPU fallback sat in
/// another 30 s on the same dead node. The UI stayed on "Waiting for the
/// screen picker" for that long and the log said nothing. The bus carries the
/// real reason (`stream error: target not found`) almost at once, so the bus
/// is polled while the state change runs on a blocking thread; the first
/// error, or the timeout, ends the attempt. The blocked thread is not
/// abandoned silently: a task waits for it and then sets the pipeline to
/// `Null`, because the state change holds the pipeline's state lock and a
/// `set_state(Null)` from here would block behind it.
async fn start_pipeline_bounded(source_fragment: &str, domain: CaptureDomain, timeout: Duration) -> Result<CapturePipeline> {
    let fragment = source_fragment.to_string();
    let built = tokio::task::spawn_blocking(move || build_pipeline_in(&fragment, domain))
        .await
        .map_err(|e| anyhow!("capture pipeline build task panicked: {e}"))??;
    let pipeline = built.pipeline.clone();
    let bus = pipeline.bus().ok_or_else(|| anyhow!("capture pipeline has no bus"))?;
    let mut play = tokio::task::spawn_blocking({
        let pipeline = pipeline.clone();
        move || play_and_wait(&pipeline)
    });
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    let failure = loop {
        tokio::select! {
            result = &mut play => {
                return match result {
                    Ok(Ok(())) => Ok(built),
                    Ok(Err(e)) => Err(e),
                    Err(e) => Err(anyhow!("capture pipeline startup task panicked: {e}")),
                };
            }
            _ = tick.tick() => {
                if let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error]) {
                    break start_failure(
                        "capture pipeline reported an error while starting".to_string(),
                        Some(describe_bus_error(&msg)),
                    );
                }
            }
            _ = &mut deadline => {
                break anyhow::Error::new(StartFailed(format!(
                    "the screen capture did not start within {} s (the portal's stream never answered)",
                    timeout.as_secs()
                )));
            }
        }
    };
    tokio::spawn(async move {
        let _ = play.await;
        let _ = tokio::task::spawn_blocking(move || pipeline.set_state(gst::State::Null)).await;
    });
    Err(failure)
}

/// Closes the portal session of a capture that never started, without letting
/// a dead portal block the caller (the D-Bus call is bounded to 3 s).
async fn close_portal_quietly(source: &CaptureSource) {
    #[cfg(unix)]
    match source {
        CaptureSource::Portal(portal) => match tokio::time::timeout(Duration::from_secs(3), portal.session.close()).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!("failed to close the portal session of a capture that did not start: {e}"),
            Err(_) => tracing::warn!("closing the portal session of a capture that did not start timed out"),
        },
        #[cfg(target_os = "linux")]
        CaptureSource::Webcam(_) | CaptureSource::Gamescope(_) => {}
        #[cfg(any(test, feature = "test-source"))]
        CaptureSource::TestSource(_) => {}
    }
    #[cfg(not(unix))]
    let _ = source;
}

// ---------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------

/// A running screen-share capture started by [`start_sharing`]. Prefer
/// calling [`CaptureHandle::stop`] for graceful teardown (it also drains the
/// pump/preview tasks, closes the portal session, and notifies the relay);
/// if the handle is dropped without it, `Drop` still synchronously stops the
/// GStreamer pipeline as a backstop, so no element thread is left running —
/// it just skips the async portal-session-close step (see `Drop`'s doc
/// comment), and it just skips the graceful drain/notify steps.
/// Caller-chosen identity for one destination of a capture, opaque to this
/// module. `ui.rs` passes its own `DestinationId` through here so every
/// lookup on a [`CaptureHandle`] is unambiguous.
///
/// `Why not the `stream_id`:` a `stream_id` is only unique *within one
/// connection*, and the whole point of fan-out is that one capture feeds
/// several rooms — two of its destinations can legitimately carry the same
/// `stream_id` in different rooms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DestKey(pub u32);

/// One outgoing destination of a running capture: its own encode branch, its
/// own [`destination::DestinationRuntime`], and its own pump task
/// ([`destination_pump`]) encrypting and sending into *its* room.
///
/// Everything here is per destination, not per capture: the room's
/// `ScreenshareClient` (its key, nonce space and connection), the
/// `stream_id`, the encoder and its bitrate, the pause valve, the live
/// encode-rate gauge, and the lifecycle state machine. That is what makes
/// "one capture, N independently encoded and encrypted streams" literal
/// rather than aspirational.
pub struct DestinationHandle {
    /// The caller's own identity for this destination — see [`DestKey`].
    key: DestKey,
    /// This destination's `stream_id` *on its own room's connection*. Only
    /// unique within that connection, which is why it is never the key.
    stream_id: u8,
    /// Mailbox for [`destination_pump`], the one owner of this destination's
    /// encode branch — see [`DestCmd`].
    cmd_tx: mpsc::UnboundedSender<DestCmd>,
    runtime: destination::SharedDestination,
    encoder_fps: Arc<AtomicU32>,
    /// This destination's live *sent* rate — see [`SENT_FPS_WINDOW`]. Distinct
    /// from `encoder_fps`: this counts only access units that actually made
    /// it onto the wire (`send_media_payload` returned `Ok`), so the two can
    /// diverge on a send error.
    sent_fps: Arc<AtomicU32>,
    /// Motion data of this destination (row 241): the switch, its state, the estimator. See [`crate::motion`].
    motion: Arc<crate::motion::MotionDest>,
    task: tokio::task::JoinHandle<()>,
}

impl DestinationHandle {
    /// The motion data of this destination: `set_offer(bool)` is the per-share switch (default off, live-changeable), `state()` its
    /// readable state (off / not possible with a reason / starting / offered / active with N viewers), `blocker()` what stops it.
    pub fn motion(&self) -> &Arc<crate::motion::MotionDest> {
        &self.motion
    }

    /// Shared handle onto this destination's lifecycle state — see
    /// [`destination::DestinationRuntime`]. `ui.rs` clones this into its own
    /// `Destination` so the UI can read the state machine every repaint
    /// without going through the capture handle.
    pub fn runtime(&self) -> destination::SharedDestination {
        self.runtime.clone()
    }

    pub fn params(&self) -> destination::VideoParams {
        self.runtime.lock().unwrap().params()
    }

    /// This destination's live encode rate — see [`ENCODER_FPS_WINDOW`].
    pub fn encoder_fps(&self) -> u32 {
        self.encoder_fps.load(Ordering::Relaxed)
    }

    /// This destination's live sent rate — see [`SENT_FPS_WINDOW`].
    pub fn sent_fps(&self) -> u32 {
        self.sent_fps.load(Ordering::Relaxed)
    }

    /// Tier-1 change ([`destination::ChangeTier::Bitrate`]): a live encoder
    /// property write, fire-and-forget. This is the call the Absolute-Maximum
    /// bandwidth allocator drives (at most once a second, and only past the
    /// hysteresis threshold — see `ui.rs`'s `BandwidthController`).
    pub fn set_bitrate(&self, bitrate_kbps: u32) {
        let _ = self.cmd_tx.send(DestCmd::SetBitrate(bitrate_kbps));
    }

    /// Graceful teardown of just this destination: drain and remove its
    /// encode branch off the still-live tee, then tell its room the stream
    /// stopped. Every *other* destination of the same capture is mechanically
    /// untouched (its own `queue` isolates it — see [`branch::remove_branch`]).
    pub async fn stop(self) -> Result<()> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        if self.cmd_tx.send(DestCmd::Stop { reply: reply_tx }).is_err() {
            // Pump already gone; nothing left to drain.
            return Ok(());
        }
        let result = match tokio::time::timeout(DESTINATION_STOP_TIMEOUT, reply_rx).await {
            Ok(Ok(result)) => result.map_err(|e| anyhow!("{e}")),
            Ok(Err(_)) => Ok(()),
            Err(_) => Err(anyhow!("destination pump did not finish stopping within {DESTINATION_STOP_TIMEOUT:?}")),
        };
        // The pump returns right after replying; joining it is what
        // guarantees no task is still holding a branch when the pipeline goes
        // `Null` underneath it.
        // It exits right after replying, so this is near-instant; the bound
        // only keeps a wedged task from holding the stop up (#98).
        let _ = tokio::time::timeout(DESTINATION_JOIN_TIMEOUT, self.task).await;
        result
    }
}

/// How long [`DestinationHandle::stop`] waits for a destination's pump to
/// finish stopping: the relay notification (at most [`STOP_NOTIFY_TIMEOUT`])
/// plus a fast branch removal ([`branch::RemoveBounds::FAST`]). It was 7 s
/// plus a 7 s join, which with the branch's own 15 s of worst-case bounds is
/// how a stuck hardware teardown turned into a ~15 s stop (#98).
const DESTINATION_STOP_TIMEOUT: Duration = Duration::from_secs(4);
/// Join of an already-replied pump task.
const DESTINATION_JOIN_TIMEOUT: Duration = Duration::from_secs(1);
/// Overall budget [`CaptureHandle::stop`] gives all its destinations together
/// (they stop concurrently). A destination still stopping after it is left to
/// finish on its own task; its room was already told.
const DESTINATIONS_STOP_DEADLINE: Duration = Duration::from_secs(3);
/// How long [`CaptureHandle::stop`] waits for the pipeline's EOS to reach the
/// bus watcher. A healthy pipeline takes milliseconds.
const CAPTURE_EOS_TIMEOUT: Duration = Duration::from_secs(1);
/// Bound on each blocking or external step at the end of a stop: the
/// pipeline's `Null`, the preview task's join and the portal session close.
const CAPTURE_STOP_STEP_TIMEOUT: Duration = Duration::from_secs(3);

/// A running screen-share capture started by [`start_sharing`]: one real
/// screen grab, one GStreamer pipeline, and N [`DestinationHandle`]s hanging
/// off its `tee` — one per room this capture is being sent into.
///
/// Prefer calling [`CaptureHandle::stop`] for graceful teardown (it drains
/// every destination's branch, notifies each room, closes the portal session,
/// and joins the background tasks); if the handle is dropped without it,
/// `Drop` still synchronously stops the GStreamer pipeline as a backstop, so
/// no element thread is left running — it just skips the async
/// portal-session-close and per-room `StopStream` steps (see `Drop`'s doc
/// comment).
pub struct CaptureHandle {
    pipeline: gst::Pipeline,
    /// Where every destination's encode branch is added/removed.
    tee: gst::Element,
    capture_source: CaptureSource,
    /// Bus watcher (see [`capture_loop`]). Per capture, not per
    /// destination: the bus is not destination-scoped.
    capture_task: tokio::task::JoinHandle<()>,
    /// The first error the capture pipeline's bus reported (written by
    /// [`capture_loop`]); see [`CaptureErrors`].
    capture_errors: CaptureErrors,
    // `Option` (rather than a bare `PreviewHandle`) solely so `stop` can
    // `.take()` it out of `&mut self` to call `PreviewHandle::stop(self)`,
    // which consumes by value — required now that `CaptureHandle: Drop`
    // forbids moving fields out of `self` by value anywhere, not just in
    // `drop` itself. Always `Some` until `stop` runs; letting a `Some` drop
    // normally (bare-drop backstop path) is fine, per `PreviewHandle`'s own
    // doc comment (dropping `stop_tx` promptly stops its background task).
    preview_handle: Option<PreviewHandle>,
    /// The client the running [`Self::preview_handle`] sends through, kept so
    /// [`Self::ensure_preview_task`] can tell when that connection died (a
    /// reconnect hands the capture a *new* client) and move the preview task
    /// over to it.
    preview_client: Option<ScreenshareClient>,
    /// What this capture is considered to be producing, as the input to
    /// [`destination::classify_change`]/[`destination::clamp_to_source`]. The
    /// size half is GStreamer's real negotiated frame size, cached on first
    /// successful read; the framerate half is the rate the capture was
    /// started with (its `keepalive-time` floor), raised on demand by
    /// [`CaptureHandle::set_source_framerate`] — see that method for why the
    /// real source has no hard rate ceiling to speak of.
    source_state: Mutex<destination::SourceCaps>,
    /// One entry per room this capture feeds, in the order they were added.
    /// A `Vec` rather than a map: N is the number of rooms a user is
    /// simultaneously broadcasting into — a handful at most. Empty for a
    /// **staged** capture (`start_capture`/"Go live" flow, see
    /// `superdoc/features/stream/go-live-and-destinations.md`): the tee is
    /// running with zero branches until the first destination is attached.
    destinations: Vec<DestinationHandle>,
    /// The tee's low-rate RGB branch, held here **unconsumed** until the
    /// first destination is attached (see [`Self::ensure_preview_task`]).
    /// Safe to leave unread for however long a staged capture waits for "Go
    /// live": the branch's appsink is `max-buffers=1 drop=true` (see
    /// `build_pipeline`), so it only ever holds the latest sample and never
    /// applies backpressure upstream. `None` once the preview task has
    /// started (or, for a not-yet-staged legacy build, never populated).
    preview_sink: Option<gst_app::AppSink>,
    /// The sharer's own live preview branch, see [`LivePreview`].
    live: LivePreview,
    /// See [`CaptureHandle::awaiting_first_frame`].
    frame_seen: Arc<std::sync::atomic::AtomicBool>,
    /// Set by [`CaptureHandle::stop`] once the pipeline was taken to `Null`
    /// (see `Drop`).
    stopped: bool,
    /// The portal's restore token for this capture's source, when the portal
    /// issued one (it did not on stock `xdg-desktop-portal-wlr`). Handed to the
    /// replacement capture of a restart so a portal that persists permission
    /// re-grants the same source without a picker (#99).
    restore_token: Option<String>,
    /// When this capture started, for [`FIRST_FRAME_LOST`].
    started: Instant,
    /// Set by the session on a capture that replaces a lost one: see [`FIRST_FRAME_LOST`].
    expect_frames: std::sync::atomic::AtomicBool,
    /// See [`Reshape`].
    reshape: Mutex<Reshape>,
    /// [`CaptureSource::restarts_on_resize`], read by [`CaptureHandle::poll_resize`]; atomic only for the test seam.
    restart_on_resize: std::sync::atomic::AtomicBool,
}

impl Drop for CaptureHandle {
    /// Synchronous backstop for when [`CaptureHandle::stop`] was never
    /// called (a panic, an app crash, or a caller that just drops the handle
    /// instead of awaiting graceful teardown). Without this, the GStreamer
    /// pipeline is left `Playing` — its element threads (`pipewiresrc`/
    /// `d3d11screencapturesrc`, every destination's `x264enc`/`vah264enc`, …)
    /// keep running indefinitely.
    ///
    /// This is a backstop, not a replacement for `stop()`'s graceful
    /// teardown: closing the ashpd portal session is an async D-Bus call and
    /// can't run in this synchronous `drop`, so on the Linux/portal path the
    /// OS recording indicator can stay lit until the OS itself notices this
    /// process's PipeWire fd close (or until `stop()` actually runs). Nor
    /// does it send any room a `StopStream`. This only guarantees the
    /// GStreamer pipeline itself stops.
    ///
    /// When `stop()` *did* run first, `self` is already fully torn down by
    /// the time this runs, so setting an already-`Null` pipeline to `Null`
    /// again is a harmless no-op (same established pattern as
    /// `AudioCaptureHandle`'s `Drop`).
    fn drop(&mut self) {
        // Not after `stop()`: its `Null` may still be running on a blocking
        // thread (a stuck driver teardown), and a second `set_state` here
        // would block whichever async worker drops the handle.
        if !self.stopped {
            let _ = self.pipeline.set_state(gst::State::Null);
        }
    }
}

/// Starts sharing this machine's screen into one room: acquires this
/// platform's capture source (Linux: runs the portal permission flow;
/// Windows: no consent flow needed, see [`acquire_capture_source`]), builds
/// and starts the capture pipeline, adds this capture's **first destination**
/// as a dynamic encode branch, and — once that branch has actually produced
/// its first IDR, i.e. capture is really flowing, not just "pipeline exists"
/// — calls [`ScreenshareClient::announce_stream`] so other room members see
/// the stream appear.
///
/// More rooms are added later with [`CaptureHandle::spawn_add_destination`];
/// nothing about this first one is structurally special (see
/// [`build_pipeline`]'s "Why no fixed encoder branch").
///
/// `key` is the caller's own identity for that first destination (see
/// [`DestKey`]). `bitrate_kbps` is plumbed straight into its encoder (see
/// [`DEFAULT_BITRATE_KBPS`]). `framerate` sets the *shared* source rate every
/// branch downstream of the tee sees (see [`build_pipeline`]) and scales each
/// branch's GOP/keyframe interval to match — see [`DEFAULT_FRAMERATE`]/
/// [`MAX_FRAMERATE`] for the selectable range.
///
/// Returns `Err` — never panics — if the capture source is unavailable (on
/// Linux: the portal is unreachable, or the user denies/cancels the
/// screencast permission dialog), or the GStreamer pipeline/first encode
/// branch fails to construct, start, or produce an IDR.
pub async fn start_sharing(
    client: &ScreenshareClient,
    stream_id: u8,
    key: DestKey,
    bitrate_kbps: u32,
    framerate: u32,
) -> Result<CaptureHandle> {
    ensure_gstreamer_initialized()?;

    let capture_source = acquire_capture_source().await?;
    start_sharing_with_source(client, stream_id, key, bitrate_kbps, framerate, capture_source, EncodeChoice::screen()).await
}

/// What the first destination of a capture is encoded with, besides its bitrate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodeChoice {
    pub tune: TuneMode,
    pub quality_level: QualityLevel,
    pub gop_millis: u32,
    pub codec: VideoCodec,
}

impl EncodeChoice {
    /// A screen share's start values ("good mix" defaults, not this pipeline's old hardcoded low-latency extreme,
    /// see [`TuneMode`] / [`QualityLevel`]); the UI's settings change them once the share is live.
    pub fn screen() -> Self {
        Self { tune: TuneMode::default(), quality_level: QualityLevel::default(), gop_millis: DEFAULT_GOP_MILLIS, codec: VideoCodec::default() }
    }

    /// A webcam's: fixed (plan D8), only the codec is the user's. *Why Performance and 2000 ms:* a face does
    /// not need the screen's quality settings, a camera runs all the time next to a screen share that does, and
    /// a keyframe every 2 s keeps the cost of the many small frames low ([`webcam::KEYFRAME_MILLIS`]).
    pub fn webcam(codec: VideoCodec) -> Self {
        Self { tune: TuneMode::LowLatency, quality_level: QualityLevel::Performance, gop_millis: webcam::KEYFRAME_MILLIS, codec }
    }
}

/// Starts a webcam share (task I8) into one room: the camera `spec` as the capture source, one destination with
/// the webcam's fixed encoder settings ([`EncodeChoice::webcam`]) and `bitrate_kbps`, announced as
/// [`webcam::LABEL`] once its first keyframe is out. No portal, no picker.
#[cfg(target_os = "linux")]
pub async fn start_webcam_sharing(
    client: &ScreenshareClient,
    stream_id: u8,
    key: DestKey,
    spec: &webcam::Spec,
    bitrate_kbps: u32,
    codec: VideoCodec,
) -> Result<CaptureHandle> {
    ensure_gstreamer_initialized()?;
    start_sharing_with_source(client, stream_id, key, bitrate_kbps, spec.mode.framerate(), CaptureSource::Webcam(spec.clone()), EncodeChoice::webcam(codec)).await
}

/// **Staged capture, no destination yet** — the "Go live" flow's first half
/// (see `superdoc/features/stream/go-live-and-destinations.md`). Acquires
/// the capture source and starts the GStreamer pipeline exactly like
/// [`start_sharing`] does, but returns before adding any destination branch:
/// the resulting [`CaptureHandle::destinations`] is empty. Real
/// resolution/negotiated caps are already known (`source_caps()` is valid
/// immediately), and `AppState::go_live` (`session.rs`) later attaches the
/// first destination the same way fan-out attaches every subsequent one — via
/// [`CaptureHandle::spawn_add_destination`]. Nothing is sent to any room, and
/// no `AnnounceStream` fires, until that first destination's branch produces
/// its first IDR.
///
/// `Why this is architecturally sound and not a special case:` a running tee
/// with zero branches hanging off it is already exactly what a capture looks
/// like for the instant between "pipeline reaches Playing" and "first
/// destination's branch is added" in the existing `start_sharing_with_source`
/// path below — this function just stops there instead of immediately
/// chaining `spawn_destination`. The fan-out path (`add_destination` in
/// `session.rs`) has always added a branch to an *already-running* tee; this
/// is the same primitive, just used for the first branch instead of the
/// second.
pub async fn start_capture(framerate: u32) -> Result<CaptureHandle> {
    start_capture_restoring(framerate, None).await
}

/// [`start_capture`] for the **restart** of a capture whose source died
/// (#99): passes the dead capture's [`CaptureHandle::restore_token`] to the
/// portal so a persisting portal re-grants the same monitor without a picker.
pub async fn start_capture_restoring(framerate: u32, restore_token: Option<String>) -> Result<CaptureHandle> {
    ensure_gstreamer_initialized()?;
    // A gamescope capture's "token" names its node: look it up again (its id may have changed) and never ask the portal.
    #[cfg(target_os = "linux")]
    if let Some(wanted) = restore_token.as_deref().and_then(gamescope::Wanted::from_token) {
        return start_gamescope_capture(framerate, wanted.kind, Some(wanted)).await;
    }
    let capture_source = acquire_capture_source_restoring(restore_token.clone()).await?;
    match start_capture_with_source(framerate, capture_source).await {
        // `Why one retry on a new portal session (task #59):` stock
        // xdg-desktop-portal-wlr exits when the `pipewiresrc` start flap lands
        // after its first frame request, and the odds of that grow with CPU
        // load (about 1 start in 4 at host load >= 20, none below 10; see
        // [`decoupled_source`]). Its node is gone with it, so nothing on this
        // session can recover, but the portal service restarts the backend on
        // the next request, which makes a fresh session cheap. Once, never in
        // a loop; a picker-based backend asks the user again, which beats a
        // dead end that needs the same click anyway.
        Err(e) if start_is_hopeless(&e) => {
            tracing::warn!("screen capture lost its portal while starting ({e:#}); requesting a new portal session once");
            // Lets a restarting backend (systemd `Restart=`, a compositor
            // autostart script) take its bus name again first.
            tokio::time::sleep(Duration::from_millis(500)).await;
            let capture_source = acquire_capture_source_restoring(restore_token).await.map_err(|retry| {
                if is_picker_cancelled(&retry) {
                    retry
                } else {
                    retry.context(format!("could not get a new portal session after: {e:#}"))
                }
            })?;
            start_capture_with_source(framerate, capture_source).await
        }
        other => other,
    }
}

/// [`start_capture`] for a gamescope or OBS-camera node (rows 142, 173): the node of `kind` called `name`, or the first
/// one of that kind when `None`.
/// No portal and no picker, on a restart too. Fails with a plain error (not a portal error) when there is no such
/// node; the session's restart schedule retries it, so a gamescope that comes back is picked up again.
#[cfg(target_os = "linux")]
pub async fn start_gamescope_capture(framerate: u32, kind: gamescope::Kind, wanted: Option<gamescope::Wanted>) -> Result<CaptureHandle> {
    ensure_gstreamer_initialized()?;
    let what = kind.label();
    let node = gamescope::find(kind, wanted.as_ref()).await.ok_or_else(|| match &wanted {
        Some(w) => anyhow!("the {what} capture \"{}\" is gone", w.name),
        None => anyhow!("no {what} capture found"),
    })?;
    tracing::info!("capturing {what} node (object.serial {:?})", node.serial);
    start_capture_with_source(framerate, CaptureSource::Gamescope(node)).await
}

/// TEST-ONLY seam (see [`CaptureSource::TestSource`]): starts the exact same
/// tee→branch→encode→appsink→encrypt→fragment→send pipeline [`start_sharing`]
/// uses internally, sourced from a caller-supplied raw `gst-launch`-syntax
/// source fragment (e.g. `"videotestsrc is-live=true pattern=smpte ! \
/// video/x-raw,width=320,height=240,framerate=15/1"`) instead of the
/// interactive portal/pipewiresrc (or Windows `d3d11screencapturesrc`) flow.
///
/// Exists solely so an automated integration test can drive this module's
/// real capture → encrypt → fragment → send path end to end without a human
/// clicking the interactive Wayland portal consent dialog (which cannot be
/// automated). `#[cfg(test)]`-gated: this function does not exist at all in
/// a non-test build, so it changes nothing about [`start_sharing`]'s
/// production API or behavior.
#[cfg(any(test, feature = "test-source"))]
pub async fn start_sharing_from_test_source(
    client: &ScreenshareClient,
    stream_id: u8,
    bitrate_kbps: u32,
    framerate: u32,
    source_fragment: &str,
) -> Result<CaptureHandle> {
    ensure_gstreamer_initialized()?;
    start_sharing_with_source(
        client,
        stream_id,
        DestKey(0),
        bitrate_kbps,
        framerate,
        CaptureSource::TestSource(source_fragment.to_string()),
        EncodeChoice::screen(),
    )
    .await
}

/// TEST-ONLY seam, the zero-destination sibling of
/// [`start_sharing_from_test_source`]: starts a real `TestSource`-backed
/// capture pipeline (real GStreamer, real negotiated caps via
/// [`CaptureHandle::source_caps`]) with **no** destination attached — the
/// exact shape [`start_capture`] hands `AppState::stage_video_share`, minus
/// the interactive portal prompt. Exists so an automated test can reproduce
/// the "attach the first destination to an already-running, zero-destination
/// capture" path (`AppState::go_live`/`add_destination`'s no-sibling
/// fallback in `session.rs`) without a human clicking the portal picker.
#[cfg(any(test, feature = "test-source"))]
pub async fn start_capture_from_test_source(framerate: u32, source_fragment: &str) -> Result<CaptureHandle> {
    ensure_gstreamer_initialized()?;
    start_capture_with_source(framerate, CaptureSource::TestSource(source_fragment.to_string())).await
}

/// Shared body of [`start_sharing`] / [`start_sharing_from_test_source`]:
/// starts a staged capture ([`start_capture_with_source`]), then immediately
/// attaches `key`/`stream_id` as its first destination and waits for that
/// branch's first IDR before returning — the "share and go live in one call"
/// behaviour both of those public entry points still provide.
async fn start_sharing_with_source(
    client: &ScreenshareClient,
    stream_id: u8,
    key: DestKey,
    bitrate_kbps: u32,
    framerate: u32,
    capture_source: CaptureSource,
    encode: EncodeChoice,
) -> Result<CaptureHandle> {
    AV1_QP_FLOOR.store(0, Ordering::Relaxed);
    let mut handle = start_capture_with_source(framerate, capture_source).await?;

    let source = handle.source_caps();
    let params = destination::VideoParams {
        width: source.width,
        height: source.height,
        framerate: source.framerate,
        bitrate_kbps,
        // Preferred backend for the *branch*; `branch::add_branch_live`
        // silently falls back to software per branch if this machine's VAAPI
        // can't actually run another concurrent encode session.
        backend: detect_encoder_backend(),
        // The caller's choice: "good mix" defaults for a screen (see
        // `TuneMode`/`QualityLevel`'s `#[default]` doc comments), the fixed
        // settings of a webcam.
        tune: encode.tune,
        quality_level: encode.quality_level,
        gop_millis: encode.gop_millis,
        codec: encode.codec,
    };

    // Everything above already owns the pipeline/portal session via `handle`
    // (its `Drop` is the backstop), so a failure from here on is torn down
    // with `handle.stop()` — the same graceful teardown any other capture
    // gets, not a special-cased abandon path.
    //
    // `Why this matters:` a bare `?` here was once a real, measured leak.
    // When the first destination failed to come up, `start_sharing` returned
    // `Err`, the UI reported "share failed" and showed nothing running —
    // while the process kept a live PipeWire screencast stream, its
    // GStreamer element threads and the portal session open **for the rest
    // of the process's life**, with no affordance to stop it: the user's
    // screen went on being captured after they were told the share had
    // failed.
    let label = handle.capture_source.wire_label();
    let started = spawn_destination(&handle.pipeline, &handle.tee, &handle.capture_errors, client, stream_id, key, params, label).await;
    match started {
        Ok(destination) => {
            handle.ensure_preview_task(client, stream_id);
            handle.destinations.push(destination);
            Ok(handle)
        }
        Err(e) => {
            if let Err(stop_err) = handle.stop().await {
                tracing::warn!("failed to stop capture after its first destination failed to start: {stop_err:#}");
            }
            Err(e)
        }
    }
}

/// Shared body of [`start_capture`] and [`start_sharing_with_source`]:
/// everything from "a [`CaptureSource`] has been acquired" onward that does
/// **not** depend on any destination — building and starting the pipeline,
/// and wiring up the capture-level bus watcher. Returns a
/// [`CaptureHandle`] with an empty `destinations` list; the tee's low-rate
/// preview branch is held (unconsumed — see [`CaptureHandle::preview_sink`])
/// rather than wired to a room, since which room gets the periodic thumbnail
/// isn't known until a destination exists.
async fn start_capture_with_source(framerate: u32, capture_source: CaptureSource) -> Result<CaptureHandle> {
    // Defensive clamp — see [`MAX_FRAMERATE`]'s doc comment. `ui.rs`'s
    // dropdown only ever offers values already inside this range, so this is
    // a backstop against a 0/absurd value reaching the `SourceCaps` this
    // capture reports (and through it every `classify_change`/
    // `clamp_to_source` decision made against it), not the primary
    // validation. It lives here because this is where the value is actually
    // *consumed*: `build_pipeline` no longer takes a framerate at all, and
    // `launch_fragment` does its own clamp for `keepalive-time`.
    let framerate = framerate.clamp(MIN_FRAMERATE, MAX_FRAMERATE);

    tracing::info!("capture starting at {framerate} fps (portal flow or source setup begins)");
    let source_fragment = capture_source.launch_fragment(framerate);
    let restore_token = capture_source.restore_token();
    // `Why spawn_blocking (inside `start_pipeline_bounded`):` the start synchronously blocks on
    // `Element::state()`, whose timeout argument is not reliable under real
    // contention (a capture started immediately after the previous one's
    // portal/pipeline teardown can leave GStreamer's state change stuck for
    // far longer than promised — see `start_pipeline`'s own `Why:` note).
    // Calling it inline here would block whichever Tokio runtime worker
    // thread happens to run this task for as long as that stall lasts —
    // observed anywhere from several seconds to indefinitely — and enough
    // repeated stalls permanently starve the whole shared worker pool this
    // process depends on for everything else (`driver.rs`'s poll loop, every
    // other command). Running it on `spawn_blocking`'s separate, elastic
    // thread pool instead confines a stuck state-change to one throwaway
    // thread there, no matter how long (or whether) it ever returns.
    //
    // `Why the GPU domain falls back to the CPU one on a start failure:` the
    // GPU path depends on the driver accepting DMA-BUF from the compositor and
    // on `vapostproc` negotiating with it. If that fails at start the share
    // must still come up, just slower, instead of failing outright. Not when
    // the portal's node itself is gone (`start_is_hopeless`), and each attempt
    // is bounded by `START_TIMEOUT`, so a failed start ends within seconds.
    let domain = CaptureDomain::for_source(&capture_source);
    let started = match start_pipeline_bounded(&source_fragment, domain, START_TIMEOUT).await {
        // `Why not when the failure is a [`StartFailed`]`: the portal's node is
        // gone or silent, a fresh `pipewiresrc` on it would only wait again
        // (and, if the portal is alive after all, flap it a second time).
        Err(e) if domain == CaptureDomain::Gpu && !start_is_hopeless(&e) => {
            tracing::warn!("GPU capture path failed to start ({e:#}); falling back to the CPU path");
            start_pipeline_bounded(&source_fragment, CaptureDomain::System, FALLBACK_START_TIMEOUT).await.map(|built| (built, CaptureDomain::System))
        }
        other => other.map(|built| (built, domain)),
    };
    let (built, domain) = match started {
        Ok(started) => started,
        Err(e) => {
            tracing::warn!("screen capture failed to start: {e:#}");
            close_portal_quietly(&capture_source).await;
            return Err(e);
        }
    };
    tracing::info!("capture started in the {domain:?} domain");
    let CapturePipeline { pipeline, tee, preview_sink, live, frame_seen, size: size_watch } = built;
    log_gpu_input_caps(&pipeline);

    // Size for the never-upscale clamp ([`destination::clamp_to_source`]) and
    // for whatever destination is added first: read off the tee's negotiated
    // sink caps now that the pipeline is playing, falling back to 0x0
    // ("unknown / no constraint") if caps haven't landed yet rather than
    // failing the whole call over a cosmetic field.
    let (width, height) = negotiated_size(&tee).unwrap_or((0, 0));
    let source = destination::SourceCaps { width: width as u32, height: height as u32, framerate };

    let bus = match pipeline.bus() {
        Some(bus) => bus,
        None => return Err(abandon_capture(pipeline, capture_source, anyhow!("pipeline has no bus")).await),
    };
    let capture_errors = CaptureErrors { silence_is_loss: capture_source.silence_means_lost(), size: size_watch, ..Default::default() };
    let restart_on_resize = std::sync::atomic::AtomicBool::new(capture_source.restarts_on_resize());
    if capture_source.restarts_on_resize() {
        capture_errors.size.settle_ms.store(GAMESCOPE_RESIZE_SETTLE_MS, Ordering::Relaxed);
    }
    let capture_task = tokio::spawn(capture_loop(bus.stream(), capture_errors.clone()));

    Ok(CaptureHandle {
        frame_seen,
        pipeline,
        tee,
        capture_source,
        capture_task,
        capture_errors,
        preview_handle: None,
        preview_client: None,
        preview_sink: Some(preview_sink),
        live,
        source_state: Mutex::new(source),
        destinations: Vec::new(),
        stopped: false,
        restore_token,
        started: Instant::now(),
        expect_frames: std::sync::atomic::AtomicBool::new(false),
        reshape: Mutex::new(Reshape::default()),
        restart_on_resize,
    })
}

/// Tear down a capture that never became a [`CaptureHandle`]: stop the
/// GStreamer pipeline and close the portal session, then hand back the error
/// that caused the abandonment (with context, so the caller's message still
/// explains what actually failed).
///
/// `Why this exists as its own function:` `CaptureHandle`'s `Drop` impl is
/// what normally guarantees a capture can never outlive its owner, but it
/// only applies once the handle is *constructed*. Every fallible step between
/// starting the pipeline and constructing it is outside that guarantee, and
/// the consequence of getting it wrong is not a leaked allocation — it is a
/// screen that keeps being captured (recording indicator lit, PipeWire stream
/// live) after the user was told the share failed.
async fn abandon_capture(pipeline: gst::Pipeline, capture_source: CaptureSource, error: anyhow::Error) -> anyhow::Error {
    if let Err(e) = pipeline.set_state(gst::State::Null) {
        tracing::warn!("failed to stop the pipeline of an abandoned capture: {e}");
    }

    #[cfg(unix)]
    match &capture_source {
        CaptureSource::Portal(portal) => {
            if let Err(e) = portal.session.close().await {
                tracing::warn!("failed to close the portal session of an abandoned capture: {e}");
            }
        }
        #[cfg(target_os = "linux")]
        CaptureSource::Webcam(_) | CaptureSource::Gamescope(_) => {}
        #[cfg(any(test, feature = "test-source"))]
        CaptureSource::TestSource(_) => {}
    }
    drop(capture_source);

    error
}

/// Builds one destination end to end: a dynamic encode branch on `tee`
/// (waiting for its first IDR, with per-branch VAAPI→software fallback), a
/// fresh [`destination::DestinationRuntime`], a [`destination_pump`] task
/// encrypting and sending into `client`'s room, and the room's
/// `AnnounceStream`.
///
/// `Why announce here, after the first IDR, and not before:` announcing a
/// stream whose encoder then turns out not to work would show every other
/// member a stream that never produces a frame. `branch::add_branch_live`
/// only returns once this branch has proven itself, so this is the earliest
/// honest moment to announce — and the same moment the destination's own
/// state machine goes `Starting` → `Live`.
#[allow(clippy::too_many_arguments)]
async fn spawn_destination(
    pipeline: &gst::Pipeline,
    tee: &gst::Element,
    capture_errors: &CaptureErrors,
    client: &ScreenshareClient,
    stream_id: u8,
    key: DestKey,
    params: destination::VideoParams,
    label: &'static str,
) -> Result<DestinationHandle> {
    // A codec whose hardware encoder crashed earlier in this session is not tried again (row 228).
    let params = {
        let (backend, codec) = after_encoder_crashes(params.backend, params.codec);
        if (backend, codec) != (params.backend, params.codec) {
            tracing::warn!(
                "{label}: {:?} via {:?} crashed earlier in this session; starting with {codec:?} via {backend:?}",
                params.codec,
                params.backend
            );
        }
        destination::VideoParams { backend, codec, ..params }
    };
    // The destination's wire clock is anchored *before* its branch exists, so
    // `on_pipeline_start` below only ever re-anchors the offset onto a
    // pipeline this destination's epoch already predates. See
    // [`destination::DestinationRuntime`]'s doc comment for why that split is
    // what makes a later source restart look like low framerate rather than a
    // glitch.
    let runtime = destination::DestinationRuntime::shared(crate::decode::sender_clock_epoch(), params);
    {
        let running_time_us = pipeline.current_running_time().map(|t| t.useconds()).unwrap_or(0);
        runtime.lock().unwrap().on_pipeline_start(running_time_us, Instant::now());
    }

    let (encode_branch, first_idr) =
        branch::add_branch_live_waiting(
            pipeline,
            tee,
            branch::BranchId(key.0),
            params.to_encode_settings(),
            branch::SourceWait::Indefinite,
        )
        .await
        .map_err(|e| blame_the_source(e.context(format!("failed to bring up the encode branch for stream {stream_id}")), capture_errors))?;

    {
        let mut runtime = runtime.lock().unwrap();
        runtime.set_actual_backend(encode_branch.backend());
        if encode_branch.codec() != params.codec {
            runtime.set_params(destination::VideoParams { codec: encode_branch.codec(), ..params });
        }
    }

    // Motion data of this destination (row 241): off and idle until the offer switch is on, the relay acked and somebody subscribed.
    let motion = crate::motion::new_dest(client, stream_id, label);
    encode_branch.attach_motion(&motion);

    // Feed the branch's proving IDR through the normal accounting so it is
    // cached for the stall protocol and drives `Starting` → `Live` exactly
    // once, in one place — and, critically, so it actually reaches the
    // viewer: `wait_for_first_idr` consumed it off the appsink, so nothing
    // else will ever see it.
    if let Some(buffer) = first_idr.buffer()
        && let Ok(map) = buffer.map_readable()
    {
        {
            let payload = map.as_slice();
            let buffer_pts_us = buffer.pts().map(|t| t.useconds()).unwrap_or(0);
            let (wire_pts_us, stalled) = {
                let mut runtime = runtime.lock().unwrap();
                runtime.note_encoded_frame(true, payload, Instant::now());
                (runtime.wire_pts_from_buffer(buffer_pts_us), runtime.is_stalled())
            };
            motion.note_stamped(buffer_pts_us, wire_pts_us);
            if let Err(e) = send_media_payload(client, stream_id, payload, wire_pts_us, true, stalled) {
                tracing::warn!("stream {stream_id}: could not send the branch's first IDR: {e:#}");
            }
        }
    }

    if let Err(e) = client
        .announce_stream(stream_id, StreamKind::Video, label, params.width as u16, params.height as u16)
        .await
    {
        // Nothing is announced, so nothing may keep encoding: remove the
        // branch rather than leaking it onto the tee — the same
        // built-then-abandoned cleanup contract every failure path in
        // [`branch::add_branch_live`] follows.
        let _ = branch::remove_branch(pipeline, tee, encode_branch).await;
        motion.shutdown();
        return Err(e).context("failed to announce video stream to the relay");
    }

    // The Motion stream is announced (and stopped) by its own task, only once the video stream is on the relay.
    motion.attach_ctl(tokio::spawn(crate::motion::ctl::run(motion.clone(), client.clone(), runtime.clone())).abort_handle());

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let encoder_fps = Arc::new(AtomicU32::new(0));
    let sent_fps = Arc::new(AtomicU32::new(0));
    let task = tokio::spawn(destination_pump(
        client.clone(),
        stream_id,
        pipeline.clone(),
        tee.clone(),
        encode_branch,
        runtime.clone(),
        encoder_fps.clone(),
        sent_fps.clone(),
        capture_errors.clone(),
        motion.clone(),
        cmd_rx,
    ));

    Ok(DestinationHandle { key, stream_id, cmd_tx, runtime, encoder_fps, sent_fps, motion, task })
}

/// Bridges `preview_sink`'s raw-RGB samples (the tee's low-rate branch, see
/// this module's doc comment) into a [`FrameStream`] for
/// [`preview::spawn_preview_task`], extracting width/height from the
/// negotiated caps and stride-correcting the pixel data into a tightly
/// packed `width * height * 3`-byte buffer — the same [`gst_video::VideoFrameRef`]-based
/// pattern `decode.rs`'s `pull_color_image` uses on the receiving side for
/// the equivalent stride issue. Malformed samples are dropped (logged, not
/// propagated) rather than ending the stream.
fn preview_frame_stream(preview_sink: gst_app::AppSink) -> FrameStream {
    Box::pin(preview_sink.stream().filter_map(|sample| async move {
        match sample_to_raw_frame(&sample) {
            Ok(frame) => Some(frame),
            Err(e) => {
                tracing::warn!("dropping malformed preview capture frame: {e:#}");
                None
            }
        }
    }))
}

fn sample_to_live_frame(sample: &gst::Sample) -> Result<LiveFrame> {
    let buffer = sample.buffer().ok_or_else(|| anyhow!("live preview sample had no buffer"))?;
    let caps = sample.caps().ok_or_else(|| anyhow!("live preview sample had no caps"))?;
    let info = gst_video::VideoInfo::from_caps(caps).context("failed to parse live preview caps")?;
    let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info)
        .map_err(|_| anyhow!("failed to map the live preview buffer readable"))?;
    let (width, height) = (frame.width() as usize, frame.height() as usize);
    let stride = frame.plane_stride()[0] as usize;
    let plane = frame.plane_data(0).map_err(|_| anyhow!("live preview frame had no plane 0"))?;
    let row_bytes = width * 4;
    let mut rgba = Vec::with_capacity(row_bytes * height);
    for row in 0..height {
        let Some(r) = plane.get(row * stride..row * stride + row_bytes) else {
            anyhow::bail!("live preview plane shorter than expected (stride/height mismatch)");
        };
        rgba.extend_from_slice(r);
    }
    // BGRA -> RGBA; the screen is opaque, so do not trust a converter's alpha byte.
    for px in rgba.chunks_exact_mut(4) {
        px.swap(0, 2);
        px[3] = 255;
    }
    Ok(LiveFrame { width: width as u32, height: height as u32, rgba })
}

fn sample_to_raw_frame(sample: &gst::Sample) -> Result<RawFrame> {
    let buffer = sample.buffer().ok_or_else(|| anyhow!("preview sample had no buffer"))?;
    let caps = sample.caps().ok_or_else(|| anyhow!("preview sample had no caps"))?;
    let info = gst_video::VideoInfo::from_caps(caps).context("failed to parse preview capture caps")?;

    let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info)
        .map_err(|_| anyhow!("failed to map preview capture buffer readable"))?;

    let width = frame.width() as usize;
    let height = frame.height() as usize;
    let stride = frame.plane_stride()[0] as usize;
    let plane = frame
        .plane_data(0)
        .map_err(|_| anyhow!("preview capture frame had no plane 0 data"))?;

    // Tightly pack RGB rows for `preview::RawFrame`, stripping any stride
    // padding GStreamer added past `width * 3` (see decode.rs's
    // `pull_color_image` for the equivalent handling on the receive side).
    let row_bytes = width * 3;
    let mut packed = Vec::with_capacity(row_bytes * height);
    for row in 0..height {
        let start = row * stride;
        let end = start + row_bytes;
        let Some(row_slice) = plane.get(start..end) else {
            anyhow::bail!("preview capture frame plane shorter than expected (stride/height mismatch)");
        };
        packed.extend_from_slice(row_slice);
    }

    Ok(RawFrame {
        width: width as u32,
        height: height as u32,
        rgb: packed,
    })
}

/// One decoded frame of the sharer's own live preview: tightly packed,
/// opaque RGBA (swizzled from the branch's BGRA, see [`LIVE_FORMAT`]).
pub struct LiveFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// The sharer's own live preview (task #78): the `valve[RateCap] ! queue !
/// scale ! BGRA ! appsink` tee branch built by [`live_branch`]. Closed unless the
/// UI asks ([`CaptureHandle::set_live_preview`]); the UI asks only while the
/// app window is focused and the own tile is on screen.
///
/// `Why a valve and not add/remove of the branch:` the valve sits right behind
/// the tee, so a closed branch costs one pad call per frame and nothing else,
/// while avoiding pad surgery on the live tee (which is where `RECONFIGURE`
/// storms came from, see [`isolate_source_from_branch_renegotiation`]).
struct LivePreview {
    valve: gst::Element,
    caps: gst::Element,
    sink: gst_app::AppSink,
    /// Buffers that reached the sink (counted by a pad probe, so it is the
    /// branch's real throughput whether or not the UI pulled them).
    frames: Arc<AtomicU64>,
    /// `(open, size the caps were last set to)`.
    state: Mutex<(bool, (u32, u32))>,
}

impl LivePreview {
    fn from_pipeline(pipeline: &gst::Pipeline) -> Result<Self> {
        let get = |name: &str| pipeline.by_name(name).ok_or_else(|| anyhow!("pipeline has no element named '{name}'"));
        let sink = get(LIVE_SINK_NAME)?
            .downcast::<gst_app::AppSink>()
            .map_err(|_| anyhow!("'{LIVE_SINK_NAME}' element is not an AppSink"))?;
        let frames = Arc::new(AtomicU64::new(0));
        if let Some(pad) = sink.static_pad("sink") {
            let frames = frames.clone();
            pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                frames.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            });
        }
        let valve = get(LIVE_VALVE_NAME)?;
        let cap = Mutex::new(branch::RateCap::new(LIVE_PREVIEW_FPS));
        valve
            .static_pad("src")
            .ok_or_else(|| anyhow!("live preview valve has no src pad"))?
            .add_probe(gst::PadProbeType::BUFFER, move |_pad, info| {
                let Some(gst::PadProbeData::Buffer(buffer)) = &info.data else { return gst::PadProbeReturn::Ok };
                let Some(pts) = buffer.pts() else { return gst::PadProbeReturn::Ok };
                if cap.lock().unwrap().admit(pts.nseconds()) { gst::PadProbeReturn::Ok } else { gst::PadProbeReturn::Drop }
            })
            .ok_or_else(|| anyhow!("failed to install the live preview frame-rate cap"))?;
        Ok(Self { valve, caps: get(LIVE_CAPS_NAME)?, sink, frames, state: Mutex::new((false, (0, 0))) })
    }

    fn set(&self, tee: &gst::Element, on: bool) {
        let mut st = self.state.lock().unwrap();
        if st.0 == on {
            return;
        }
        if on {
            let Some((w, h)) = negotiated_size(tee) else { return };
            let size = fit_live_size(w as u32, h as u32, LIVE_PREVIEW_MAX_W, LIVE_PREVIEW_MAX_H);
            if st.1 != size {
                let caps = gst::Caps::builder("video/x-raw")
                    .field("format", LIVE_FORMAT)
                    .field("width", size.0 as i32)
                    .field("height", size.1 as i32)
                    .build();
                tracing::info!("live preview branch: rewriting its caps to {}x{} (source {w}x{h})", size.0, size.1);
                self.caps.set_property("caps", &caps);
                st.1 = size;
            }
            // Drop whatever a previous open left behind: it is stale.
            while self.sink.try_pull_sample(gst::ClockTime::ZERO).is_some() {}
            self.valve.set_property("drop", false);
        } else {
            self.valve.set_property("drop", true);
        }
        st.0 = on;
        tracing::info!(
            "live preview branch {} ({} frames so far)",
            if on { "opened" } else { "closed" },
            self.frames.load(Ordering::Relaxed)
        );
    }
}

/// `src` fitted into `max_w` x `max_h`, aspect kept, never upscaled, both sides
/// even and at least 2 (scalers and RGBA want that, and it keeps the picture
/// from drifting by a pixel between reopen cycles).
fn fit_live_size(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 {
        return (max_w, max_h);
    }
    let k = (max_w as f64 / src_w as f64).min(max_h as f64 / src_h as f64).min(1.0);
    let even = |v: f64| ((v.round() as u32).max(2)) & !1;
    (even(src_w as f64 * k), even(src_h as f64 * k))
}

/// Negotiated frame size on `element`'s sink pad. Used against the `tee` to
/// learn what the shared capture source is actually producing (the size half
/// of [`destination::SourceCaps`]) — `None` while caps haven't landed yet.
fn negotiated_size(element: &gst::Element) -> Option<(u16, u16)> {
    let pad = element.static_pad("sink")?;
    let caps = pad.current_caps()?;
    let s = caps.structure(0)?;
    let width: i32 = s.get("width").ok()?;
    let height: i32 = s.get("height").ok()?;
    Some((width.clamp(0, u16::MAX as i32) as u16, height.clamp(0, u16::MAX as i32) as u16))
}

/// What [`CaptureHandle::change_destination`] decided to do with a requested
/// settings change, so the caller can reflect it (an "applying…" spinner for
/// a swap, nothing at all for a bitrate write) without re-deriving the
/// classification itself.
pub struct ChangeRequest {
    /// Which tier [`destination::classify_change`] put this change in.
    pub tier: destination::ChangeTier,
    /// The parameters that were actually requested, after
    /// [`destination::clamp_to_source`]'s never-upscale clamp — which may
    /// differ from what the caller asked for.
    pub applied: destination::VideoParams,
    /// Resolves when a tier-2/tier-3 branch swap finishes. `None` for tiers
    /// that complete synchronously (`Unchanged`, `Bitrate`).
    pub done: Option<tokio::sync::oneshot::Receiver<Result<(), String>>>,
}

impl CaptureHandle {
    /// Tears the capture down cleanly: stops every destination (draining its
    /// encode branch and telling its room the stream is gone), stops the
    /// GStreamer pipeline, closes the portal session (Linux only — Windows
    /// has no session to close, see [`CaptureSource`]), and waits for the
    /// background tasks to finish draining.
    pub async fn stop(mut self) -> Result<()> {
        let began = Instant::now();
        self.capture_errors.stopping.store(true, Ordering::Relaxed);
        // Destinations first: each one tells its room the stream is gone, then
        // drains and removes its own branch off the still-live tee. Doing this
        // before the pipeline's EOS keeps every removal on the well-tested
        // live-pipeline path (`branch::remove_branch`) rather than racing a
        // pipeline that is already tearing down.
        //
        // `Why concurrently, under one deadline (#98):` they used to stop one
        // after the other with up to 14 s each, so a hung hardware teardown in
        // one branch delayed every other stream's `StopStream` and the whole
        // stop. Each pump notifies its room first thing, so after this
        // returns (or times out) every room has been told.
        let destinations = std::mem::take(&mut self.destinations);
        let count = destinations.len();
        let stops = futures_util::future::join_all(destinations.into_iter().map(|destination| async move {
            let stream_id = destination.stream_id;
            if let Err(e) = destination.stop().await {
                tracing::warn!("stopping destination (stream {stream_id}) did not finish cleanly: {e:#}");
            }
        }));
        if tokio::time::timeout(DESTINATIONS_STOP_DEADLINE, stops).await.is_err() {
            tracing::warn!("{count} destination(s) were still stopping after {DESTINATIONS_STOP_DEADLINE:?}; going on without them");
        }
        let destinations_took = began.elapsed();

        // Ask the pipeline to end gracefully by sending it a real EOS event
        // *before* forcing it to `Null`, and wait for the bus watcher to see
        // it.
        //
        // This isn't just tidiness: `gstreamer_app::AppSinkStream` (what
        // the destinations read) only ever yields its terminal `None` once
        // the appsink's `is_eos()` flag is actually set, which only happens
        // once a real EOS event has flowed all the way through the pipeline
        // into it. Jumping straight to `set_state(Null)` never sends that
        // event. `Pipeline::send_event` on a downstream/serialized event
        // like EOS delegates to the bin's source element(s), so it
        // originates upstream of the `tee` exactly like a natural
        // end-of-stream would.
        //
        // The wait is a backstop, not the expected path: a healthy
        // pipeline reaches EOS in well under a second. Since #98 the live and
        // preview appsinks are `wait-on-eos=false`, so an unpulled sample no
        // longer holds the EOS back (that used to burn the whole 5 s here
        // whenever the UI had stopped pulling the live preview).
        let eos_began = Instant::now();
        if !self.pipeline.send_event(gst::event::Eos::new()) {
            tracing::warn!("capture pipeline did not accept the EOS event; forcing a hard stop");
        }
        if tokio::time::timeout(CAPTURE_EOS_TIMEOUT, self.capture_errors.eos.notified()).await.is_err() {
            tracing::warn!("capture pipeline did not reach EOS within {CAPTURE_EOS_TIMEOUT:?}; forcing it to Null anyway");
        }
        let eos_took = eos_began.elapsed();

        // `Why these three run together and are each bounded (#98):` the
        // pipeline's `Null` is a blocking native call that a hung driver can
        // hold for 10+ s (reproduced with a delayed `vaDestroyContext`); it
        // used to run directly on the async worker, and the preview join and
        // portal close, both unbounded, waited behind it. Now the `Null`
        // runs on a blocking thread and the three proceed independently, so
        // the recording indicator goes off and the stop reports done
        // within `CAPTURE_STOP_STEP_TIMEOUT` whatever the driver does.
        let pipeline = self.pipeline.clone();
        let preview_handle = self.preview_handle.take();
        let null_step = async {
            let began = Instant::now();
            let blocking = tokio::task::spawn_blocking(move || pipeline.set_state(gst::State::Null));
            match tokio::time::timeout(CAPTURE_STOP_STEP_TIMEOUT, blocking).await {
                Ok(Ok(Ok(_))) => {}
                Ok(Ok(Err(e))) => tracing::warn!("error stopping capture pipeline: {e}"),
                Ok(Err(e)) => tracing::warn!("stopping the capture pipeline panicked: {e}"),
                Err(_) => tracing::error!(
                    "capture pipeline did not reach Null within {CAPTURE_STOP_STEP_TIMEOUT:?} (a driver teardown appears stuck); \
                     leaving it to finish on its own thread"
                ),
            }
            began.elapsed()
        };
        let preview_step = async {
            let began = Instant::now();
            if let Some(preview_handle) = preview_handle
                && tokio::time::timeout(CAPTURE_STOP_STEP_TIMEOUT, preview_handle.stop()).await.is_err()
            {
                tracing::warn!("stopping the preview task took longer than {CAPTURE_STOP_STEP_TIMEOUT:?}");
            }
            began.elapsed()
        };
        let source = &self.capture_source;
        let portal_step = async {
            let began = Instant::now();
            // `CaptureSource` has exactly one variant on this platform in a
            // non-test build; a `match` is what lets the test-only
            // `TestSource` variant coexist without an exhaustiveness error.
            #[cfg(unix)]
            match source {
                CaptureSource::Portal(portal) => match tokio::time::timeout(CAPTURE_STOP_STEP_TIMEOUT, portal.session.close()).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => tracing::warn!("error closing screencast portal session: {e}"),
                    Err(_) => tracing::warn!("closing the screencast portal session took longer than {CAPTURE_STOP_STEP_TIMEOUT:?}"),
                },
                #[cfg(target_os = "linux")]
                CaptureSource::Webcam(_) | CaptureSource::Gamescope(_) => {}
                #[cfg(any(test, feature = "test-source"))]
                CaptureSource::TestSource(_) => {}
            }
            #[cfg(not(unix))]
            let _ = source;
            began.elapsed()
        };
        let (null_took, preview_took, portal_took) = tokio::join!(null_step, preview_step, portal_step);

        // The pipeline is `Null` (or its stuck teardown is running on a
        // thread of its own): `Drop` must not call `set_state` again on the
        // async worker.
        self.stopped = true;
        self.capture_task.abort();
        tracing::info!(
            "capture stopped in {} ms: destinations {} ms, EOS {} ms, pipeline Null {} ms, preview {} ms, portal close {} ms",
            began.elapsed().as_millis(),
            destinations_took.as_millis(),
            eos_took.as_millis(),
            null_took.as_millis(),
            preview_took.as_millis(),
            portal_took.as_millis(),
        );
        Ok(())
    }

    // -----------------------------------------------------------------
    // Destinations
    // -----------------------------------------------------------------

    fn destination(&self, key: DestKey) -> Option<&DestinationHandle> {
        self.destinations.iter().find(|d| d.key == key)
    }

    pub fn destination_runtime(&self, key: DestKey) -> Option<destination::SharedDestination> {
        self.destination(key).map(|d| d.runtime())
    }

    /// The motion data (offer switch and state) of one destination, see [`DestinationHandle::motion`].
    pub fn destination_motion(&self, key: DestKey) -> Option<Arc<crate::motion::MotionDest>> {
        self.destination(key).map(|d| d.motion.clone())
    }

    /// This destination's live encode rate — see [`ENCODER_FPS_WINDOW`]. `0`
    /// for an unknown key or a paused encoder.
    pub fn encoder_fps(&self, key: DestKey) -> u32 {
        self.destination(key).map(|d| d.encoder_fps()).unwrap_or(0)
    }

    /// This destination's live sent rate — see [`SENT_FPS_WINDOW`]. `0` for
    /// an unknown key or a destination that isn't successfully sending.
    pub fn sent_fps(&self, key: DestKey) -> u32 {
        self.destination(key).map(|d| d.sent_fps()).unwrap_or(0)
    }

    /// Fan-out / transfer: start sending this *same capture* into another
    /// room as a second, fully independent encoded+encrypted stream.
    ///
    /// Returns immediately with a receiver for the result: building a branch
    /// and waiting for its first IDR is async, but `ui.rs` drives everything
    /// from a synchronous `update()` and owns this handle by value, so it
    /// cannot `.await` a `&self` method. Everything the work needs
    /// (`gst::Pipeline`/`gst::Element` are `Send + Sync` refcounted handles,
    /// `ScreenshareClient` is cloneable) is cloned into the spawned task; the
    /// caller polls the receiver each frame and hands the resulting
    /// [`DestinationHandle`] back via [`CaptureHandle::register_destination`].
    ///
    /// `Why the caller registers it rather than this method:` the spawned
    /// task cannot touch `self` (it outlives the borrow), and a shared
    /// `Mutex<Vec<DestinationHandle>>` would buy nothing — the UI already has
    /// `&mut` access at exactly the moment it polls the result.
    pub fn spawn_add_destination(
        &self,
        client: &ScreenshareClient,
        stream_id: u8,
        key: DestKey,
        params: destination::VideoParams,
    ) -> tokio::sync::oneshot::Receiver<Result<DestinationHandle, String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let pipeline = self.pipeline.clone();
        let tee = self.tee.clone();
        let client = client.clone();
        let params = destination::clamp_to_source(params, self.source_caps());
        let capture_errors = self.capture_errors.clone();
        let label = self.capture_source.wire_label();
        tokio::spawn(async move {
            let result = spawn_destination(&pipeline, &tee, &capture_errors, &client, stream_id, key, params, label)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(result);
        });
        rx
    }

    /// Adopt a destination built by [`CaptureHandle::spawn_add_destination`].
    /// `client` is only used to start the periodic room-preview task the
    /// *first* time this capture ever gains a destination (see
    /// [`Self::ensure_preview_task`]) — every later `register_destination`
    /// call (ordinary fan-out into a second/third room) is a no-op there.
    /// `None` (the destination's own room vanished before this call landed —
    /// an unlikely but possible race) just skips the preview task; the
    /// destination is still adopted either way, matching this method's
    /// pre-"Go live" behaviour of always adopting what it's handed.
    pub fn register_destination(&mut self, client: Option<&ScreenshareClient>, destination: DestinationHandle) {
        if let Some(client) = client {
            self.ensure_preview_task(client, destination.stream_id);
        }
        self.destinations.push(destination);
    }

    /// Starts this capture's periodic room-preview task (the tee's low-rate
    /// RGB branch → downscale/JPEG/encrypt/send, see `preview.rs`) the first
    /// time it gains a destination, using that destination's room/`stream_id`
    /// as the one this capture's thumbnail is sent to. A no-op if the task is
    /// already running (every later destination on this capture — ordinary
    /// fan-out) or if this build never staged a `preview_sink` to begin with.
    ///
    /// `Why "first destination" and not "the capture itself":` a staged
    /// capture (`start_capture`) has no room to send a thumbnail to yet — see
    /// [`CaptureHandle::preview_sink`]'s doc comment on why the appsink is
    /// safe to leave unconsumed until this runs.
    ///
    /// `Why it also restarts:` the task is bound to one client and one
    /// `stream_id`. After an automatic reconnect the session rebuilds this
    /// capture's destinations on a *new* client (no new picker), and the old
    /// task keeps failing on the dead connection, so peers would see no
    /// thumbnail of the share until the capture was restarted. So when the
    /// client the task was started with has a closed connection and the caller
    /// brings a live one, the old task is stopped and a new one started on the
    /// new client and stream id. This is why the `AppSink` is cloned, not
    /// taken: a fresh frame stream can be made from it as often as needed.
    fn ensure_preview_task(&mut self, client: &ScreenshareClient, stream_id: u8) {
        if self.preview_handle.is_some() {
            let dead = self.preview_client.as_ref().is_some_and(|c| c.connection().close_reason().is_some());
            if !dead || client.connection().close_reason().is_some() {
                return;
            }
            // Dropping the handle stops its task promptly (see `PreviewHandle`).
            self.preview_handle = None;
        }
        let Some(sink) = self.preview_sink.clone() else { return };
        let preview_frames: FrameStream = preview_frame_stream(sink);
        self.preview_handle = Some(preview::spawn_preview_task(client.clone(), stream_id, preview_frames));
        self.preview_client = Some(client.clone());
    }

    /// Stop sending into one room, leaving every other destination of this
    /// capture running. Same async-from-a-sync-caller shape as
    /// [`CaptureHandle::spawn_add_destination`]: the destination is removed
    /// from this handle immediately and torn down in a spawned task.
    ///
    /// A no-op (immediately `Ok`) for an unknown key.
    pub fn spawn_remove_destination(&mut self, key: DestKey) -> tokio::sync::oneshot::Receiver<Result<(), String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let Some(index) = self.destinations.iter().position(|d| d.key == key) else {
            let _ = tx.send(Ok(()));
            return rx;
        };
        let destination = self.destinations.remove(index);
        tokio::spawn(async move {
            let _ = tx.send(destination.stop().await.map_err(|e| format!("{e:#}")));
        });
        rx
    }

    /// Forward a `ClientEvent::SubscriberCount { stream_id, count }` to the
    /// destination that owns `key`, which pauses (`count == 0`) or resumes
    /// (`count > 0`, forcing a keyframe so the next frame any new subscriber
    /// gets is decodable) *that destination's* encoder branch. Every other
    /// destination of this capture is unaffected — subscriber counts are per
    /// stream, and so is the valve that acts on them.
    ///
    /// A no-op if the key is unknown or its pump has already exited.
    pub fn notify_subscriber_count(&self, key: DestKey, count: u32) {
        if let Some(destination) = self.destination(key) {
            let _ = destination.cmd_tx.send(DestCmd::SubscriberCount(count));
        }
    }

    /// Forward a `ClientEvent::KeyframeRequest { stream_id }` to the
    /// destination that owns `key` — same per-destination scoping and
    /// already-stopped no-op behavior as
    /// [`CaptureHandle::notify_subscriber_count`].
    pub fn notify_keyframe_request(&self, key: DestKey) {
        if let Some(destination) = self.destination(key) {
            let _ = destination.cmd_tx.send(DestCmd::KeyframeRequest);
        }
    }

    /// Tier-1 change, direct: write one destination's encoder bitrate live.
    /// This is the allocator's write path (see `ui.rs`'s
    /// `BandwidthController`); a *user-driven* settings edit should go
    /// through [`CaptureHandle::change_destination`] instead, so it gets
    /// classified rather than assumed to be tier 1.
    pub fn set_destination_bitrate(&self, key: DestKey, bitrate_kbps: u32) {
        if let Some(destination) = self.destination(key) {
            destination.set_bitrate(bitrate_kbps);
        }
    }

    /// Apply a requested settings change to one destination, routed through
    /// [`destination::classify_change`] — the single entry point for *every*
    /// user-driven edit.
    ///
    /// `Why everything goes through the classifier:` the three tiers differ
    /// by orders of magnitude in cost and in what the viewer sees (a property
    /// write nobody notices / a make-before-break branch swap nobody notices
    /// / a shared source restart that stalls **every** destination on this
    /// capture at once). Deciding at a call site — "this is just a bitrate,
    /// I'll write it directly" — is exactly how a change silently takes the
    /// wrong tier, so the classification is not skippable here.
    pub fn change_destination(&self, key: DestKey, requested: destination::VideoParams) -> Result<ChangeRequest> {
        let source = self.source_caps();
        let target = destination::clamp_to_source(requested, source);
        let destination = self
            .destination(key)
            .ok_or_else(|| anyhow!("no such destination on this capture: {key:?}"))?;
        let current = destination.params();
        let tier = destination::classify_change(source, current, target);

        let done = match tier {
            destination::ChangeTier::Unchanged => None,
            destination::ChangeTier::Bitrate => {
                destination.set_bitrate(target.bitrate_kbps);
                None
            }
            destination::ChangeTier::BranchSwap => Some(self.request_swap(destination, target)),
            destination::ChangeTier::SourceRestart => {
                // Tier 3 first (the shared source has to be producing at the
                // new rate before this destination's branch can be capped to
                // it), then the tier-2 swap that actually re-caps the branch.
                self.set_source_framerate(target.framerate);
                Some(self.request_swap(destination, target))
            }
        };

        Ok(ChangeRequest { tier, applied: target, done })
    }

    fn request_swap(
        &self,
        destination: &DestinationHandle,
        params: destination::VideoParams,
    ) -> tokio::sync::oneshot::Receiver<Result<(), String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if destination.cmd_tx.send(DestCmd::ApplyParams { params, reply: tx }).is_err() {
            // The pump is gone (the destination is being torn down); the
            // receiver resolves to a `RecvError` the caller already handles.
        }
        rx
    }

    // -----------------------------------------------------------------
    // The shared capture source
    // -----------------------------------------------------------------

    /// What the shared source is producing right now — the input to
    /// [`destination::classify_change`] and [`destination::clamp_to_source`].
    ///
    /// The size half is filled in lazily: a capture whose caps hadn't landed
    /// when it started reports `0x0` ("no constraint") until they do, at
    /// which point the real size is cached here for good.
    /// `true` while this capture has **never** produced a frame.
    ///
    /// On a portal/wlroots capture of a monitor where nothing is repainting,
    /// this stays `true` indefinitely — the compositor only answers a capture
    /// request once the output commits a new frame (see
    /// [`branch::wait_for_source_frame`]). Destinations attached in that
    /// state stay `Starting` rather than failing, and this is what lets a UI
    /// say *why* ("waiting for the shared screen to change") instead of
    /// showing an unexplained spinner.
    pub fn awaiting_first_frame(&self) -> bool {
        !self.frame_seen.load(Ordering::Acquire)
    }

    /// `Some(reason)` once the capture source is known dead (#99): the
    /// pipeline's source side reported a bus error (`pipewiresrc: stream
    /// error: target not found` after a portal restart, a monitor mode change
    /// or hotplug), or a destination's pump saw no frame reach its branch for
    /// seconds. Nothing in this capture recovers from that: the session starts
    /// a replacement ([`start_capture_restoring`]) and moves the destinations
    /// over. Never reset.
    /// Declares the source dead for a reason the pumps cannot see (a destination that would not come up on it): the
    /// session restarts the capture. `false` if it was already lost or the source is not one that can be restarted.
    pub fn declare_lost(&self, reason: String) -> bool {
        if !self.capture_errors.silence_is_loss || self.capture_errors.lost().is_some() {
            return false;
        }
        self.capture_errors.mark_lost(reason);
        true
    }

    pub fn source_lost(&self) -> Option<String> {
        self.capture_errors.lost()
    }

    /// The portal's restore token for this capture's source, if it issued one.
    pub fn restore_token(&self) -> Option<String> {
        self.restore_token.clone()
    }

    /// TEST-ONLY: change the size a test source produces (its fragment must hold `capsfilter name=sourcesize`).
    #[cfg(any(test, feature = "test-source"))]
    pub fn test_resize_source(&self, width: i32, height: i32) {
        let filter = self.pipeline.by_name("sourcesize").expect("the test source has no `capsfilter name=sourcesize`");
        let mut caps = filter.property::<gst::Caps>("caps");
        caps.make_mut().set("width", width);
        caps.make_mut().set("height", height);
        filter.set_property("caps", &caps);
    }

    /// TEST-ONLY: make this capture answer a size change like a direct gamescope source ([`CaptureSource::restarts_on_resize`]).
    #[cfg(any(test, feature = "test-source"))]
    pub fn test_restart_on_resize(&self) {
        self.restart_on_resize.store(true, Ordering::Relaxed);
        self.capture_errors.size.settle_ms.store(GAMESCOPE_RESIZE_SETTLE_MS, Ordering::Relaxed);
    }

    /// TEST-ONLY: pretend the source died, as a bus error would.
    #[cfg(any(test, feature = "test-source"))]
    pub fn inject_source_lost(&self, reason: &str) {
        self.capture_errors.mark_lost(reason.to_string());
    }

    /// Opens or closes the sharer's own live preview branch (task #78).
    /// Idempotent and cheap to call every frame: GStreamer is only touched
    /// when the state changes. Opening needs the source size (to size the
    /// preview); until the first frame has negotiated it, the call is a no-op
    /// and the caller simply asks again next frame.
    pub fn set_live_preview(&self, on: bool) {
        self.live.set(&self.tee, on);
    }

    /// Buffers that reached the live preview's sink so far. Stops increasing
    /// the moment [`Self::set_live_preview`]`(false)` lands.
    pub fn live_preview_frames(&self) -> u64 {
        self.live.frames.load(Ordering::Relaxed)
    }

    /// The newest live-preview frame since the last call, if any (never blocks).
    pub fn live_preview_frame(&self) -> Option<LiveFrame> {
        if !self.live.state.lock().unwrap().0 {
            return None;
        }
        let sample = self.live.sink.try_pull_sample(gst::ClockTime::ZERO)?;
        sample_to_live_frame(&sample).map_err(|e| tracing::warn!("dropping a malformed live preview frame: {e:#}")).ok()
    }

    pub fn source_caps(&self) -> destination::SourceCaps {
        let mut state = self.source_state.lock().unwrap();
        if (state.width == 0 || state.height == 0)
            && let Some((width, height)) = negotiated_size(&self.tee)
        {
            state.width = width as u32;
            state.height = height as u32;
        }
        *state
    }

    /// Marks this capture as the replacement of a lost one: if it never produces a frame it is lost again
    /// ([`FIRST_FRAME_LOST`]).
    ///
    /// Not for a direct gamescope source (row 215): it restarts after every size change, and a gamescope picture that
    /// is not changing legitimately delivers nothing to a fresh connection until something repaints (the same idle
    /// state as a monitor). Treating that as lost made the restarts climb the backoff schedule to a give-up.
    pub fn expect_frames(&self) {
        if !self.restart_on_resize.load(Ordering::Relaxed) {
            self.expect_frames.store(true, Ordering::Relaxed);
        }
    }

    /// Per-frame check for a source that changed size (a window resized, a monitor mode change, a game
    /// changing resolution). Waits until the size has been stable for [`RESIZE_SETTLE`], so a drag rebuilds once.
    /// Then, if frames kept arriving, every destination is swapped to the new shape ([`rescale_for_new_source`],
    /// the same [`Self::change_destination`] branch swap as a settings edit) and the new size becomes
    /// [`Self::source_caps`]; if the source went silent (stock xdpw does, after a mode change) the capture is
    /// declared lost at once, which the session answers with its restart (no 5 s silence wait).
    /// A destination that is still not in the source's shape afterwards (its swap failed, or landed inside
    /// another swap) is swapped again every [`RESHAPE_RETRY`], [`RESHAPE_TRIES`] times per size (row 148).
    ///
    /// Why not swap on the caps event itself: a drag sends dozens of sizes; each swap is an encoder build.
    /// Why the branches meanwhile keep their fixed size: the picture is briefly scaled (stretched) into it,
    /// never a stall.
    pub fn poll_resize(&self, now: Instant) -> Vec<(DestKey, ChangeRequest)> {
        let basis = self.source_caps();
        let last = self.capture_errors.size.last_ms.load(Ordering::Relaxed);
        // Silence at the tee: no frame for SOURCE_GAP_LOST since the last one, or (a capture that replaced a lost
        // one) none for FIRST_FRAME_LOST since it started.
        let silent = if last > 0 {
            let gap = now.saturating_duration_since(watch_base()).saturating_sub(Duration::from_millis(last));
            (gap > SOURCE_GAP_LOST).then(|| format!("no frame reached the capture tee for {gap:?}"))
        } else if self.expect_frames.load(Ordering::Relaxed) {
            let gap = now.saturating_duration_since(self.started);
            (gap > FIRST_FRAME_LOST).then(|| format!("the restarted capture produced no frame in {gap:?}"))
        } else {
            None
        };
        if let Some(why) = silent
            && self.capture_errors.silence_is_loss
            && self.capture_errors.lost().is_none()
        {
            tracing::warn!("{why}; the source is dead, restarting the capture");
            self.capture_errors.mark_lost("the capture source stopped delivering frames".to_string());
        }
        let Some((w, h, at)) = *self.capture_errors.size.changed.lock().unwrap() else { return Vec::new() };
        if basis.width == 0 || now.saturating_duration_since(at) < self.capture_errors.size.settle() {
            return Vec::new();
        }
        let (frames, fresh) = (self.capture_errors.size.frames(), self.capture_errors.size.fresh.load(Ordering::Relaxed));
        if (w, h) != (basis.width, basis.height) {
            tracing::debug!("source resized to {w}x{h}: {frames} frames, {fresh} fresh since");
        }
        // Why a direct gamescope source never swaps (row 215): after it renegotiates to the new size it gives about 1 s of
        // buffers and then stalls upstream of us (`out of buffers`, node still running) in a good share of resizes; the
        // keepalive resend keeps buffers flowing, so "alive" here is not trustworthy and the swap then fails with "no
        // IDR within 5 s". A fresh `pipewiresrc` connection negotiated the new size every time (14 of 14).
        let restart = self.restart_on_resize.load(Ordering::Relaxed);
        if fresh < RESIZE_ALIVE_FRAMES || restart {
            if (w, h) != (basis.width, basis.height) && (restart || self.capture_errors.silence_is_loss) && self.capture_errors.lost().is_none() {
                tracing::warn!("the capture source {} since it changed size to {w}x{h}; restarting the capture", if restart { "cannot be trusted to deliver" } else { "delivers nothing" });
                self.capture_errors.mark_lost(SOURCE_RESIZED_TEXT.to_string());
            }
            return Vec::new();
        }
        let new = destination::SourceCaps { width: w, height: h, framerate: basis.framerate };
        let mut reshape = self.reshape.lock().unwrap();
        let first = (w, h) != (basis.width, basis.height);
        if first {
            *self.source_state.lock().unwrap() = new;
            *reshape = Reshape::default();
            tracing::info!("capture source resized {}x{} -> {w}x{h}; rebuilding {} destination(s) at the new shape", basis.width, basis.height, self.destinations.len());
        } else if reshape.tries >= RESHAPE_TRIES || reshape.tried_at.is_some_and(|t| now.saturating_duration_since(t) < RESHAPE_RETRY) {
            return Vec::new();
        }
        let mut requested = Vec::new();
        for d in &self.destinations {
            let params = d.params();
            let live = matches!(d.runtime.lock().unwrap().state(), destination::DestinationState::Live);
            // The first round asks everyone (a swap in flight defers the command); a retry only a destination that is
            // idle and still not in shape.
            if (first || (live && !destination::in_shape(params, new)))
                && let Ok(c) = self.change_destination(d.key, destination::rescale_for_new_source(params, basis, new))
            {
                requested.push((d.key, c));
            }
        }
        if !requested.is_empty() {
            reshape.tries += 1;
            reshape.tried_at = Some(now);
            if !first {
                tracing::warn!("a destination is still not in the shape of the {w}x{h} source; swapping it again (try {} of {RESHAPE_TRIES})", reshape.tries);
            }
        }
        requested
    }

    /// Raise the rate this capture is considered to be running at, so a
    /// destination is allowed to encode above the rate the capture was
    /// started with ([`destination::ChangeTier::SourceRestart`]).
    ///
    /// `Why this does no pipeline surgery — and why that is not a cop-out:`
    /// the plan doc's tier 3 assumes the shared source has a hard rate
    /// ceiling that only a restart can raise. Measured against the real
    /// portal source, it doesn't:
    ///
    /// - The source is **damage-driven and variable-rate**
    ///   (`framerate=0/1`): it was observed delivering ~94 fps under motion
    ///   and ~30 fps on a static desktop with `keepalive-time` set from the
    ///   selected framerate. The selected rate is a *floor for the idle
    ///   case*, not a ceiling.
    /// - A destination asking for more than that floor is served by its own
    ///   branch's `videorate`, which duplicates the last frame to fill the
    ///   gap — the same mechanism that already delivers "a constant framerate
    ///   even on a completely static screen". Two branches off one real
    ///   portal capture were measured holding 31.5 fps and 5.5 fps at the
    ///   same time.
    ///
    /// So there is nothing to restart: nothing is being withheld from the
    /// destination that a source change would unlock. Both mechanisms that
    /// *could* have changed the live source's rate were measured and rejected
    /// — rewriting a pre-tee `videorate`'s capsfilter stalls the whole
    /// capture dead (see [`build_pipeline`]), and writing `keepalive-time` on
    /// a live `pipewiresrc` kills the stream outright (measured: every branch
    /// dropped to 0 fps and never recovered).
    ///
    /// What this therefore does is the honest minimum: record the higher rate
    /// so the capture's [`destination::SourceCaps`] stops classifying that
    /// destination's setting as tier 3, and let the caller's branch swap
    /// apply it. No stall is raised, because nothing actually stalls.
    ///
    /// A genuine source change — the user picking a different monitor, or the
    /// portal session dying — *does* need the stall protocol and a rebuilt
    /// pipeline; that is what [`CaptureHandle::begin_stall`],
    /// [`CaptureHandle::note_source_restarted`] and
    /// [`branch::rebuild_after_source_restart`] are for, and they stay tested
    /// against that day.
    pub fn set_source_framerate(&self, framerate: u32) {
        let framerate = framerate.clamp(MIN_FRAMERATE, MAX_FRAMERATE);
        let mut state = self.source_state.lock().unwrap();
        if framerate > state.framerate {
            state.framerate = framerate;
        }
    }

    /// Tier-3 entry point, first half: the shared capture source is going
    /// down or changing, so **every** destination fed by it stalls at the same
    /// instant — no `StopStream`, no teardown, just the cached-IDR keepalive
    /// at ~2fps until frames are flowing again (see [`send_stall_keepalive`]).
    /// Callers must pair this with [`CaptureHandle::note_source_restarted`];
    /// nothing clears a stall on its own except a real IDR arriving.
    pub fn begin_stall(&self, reason: destination::StallReason) {
        let runtimes: Vec<destination::SharedDestination> =
            self.destinations.iter().map(|d| d.runtime.clone()).collect();
        branch::stall_all(&runtimes, reason);
    }

    /// Tier-3, second half: the source is producing again — re-anchor every
    /// destination's wire clock onto the pipeline's current running time so
    /// PTS stays monotonic across the gap (see
    /// [`destination::DestinationRuntime::on_pipeline_start`]). The stall
    /// itself ends when each destination's next real IDR is sent, not here —
    /// "the source is back" and "the viewer has something decodable again"
    /// are different events and only the second one should clear the
    /// placeholder.
    pub fn note_source_restarted(&self) {
        let running_time_us = self.pipeline.current_running_time().map(|t| t.useconds()).unwrap_or(0);
        let now = Instant::now();
        for destination in &self.destinations {
            destination.runtime.lock().unwrap().on_pipeline_start(running_time_us, now);
        }
    }
}

// ---------------------------------------------------------------------
// Encode → encrypt → fragment → send pump
// ---------------------------------------------------------------------

/// Sends a `gst_video::UpstreamForceKeyUnitEvent` into the pipeline from
/// `encoder_sink_pad` (the encoded-output appsink's sink pad — see
/// [`start_sharing_with_source`]'s doc comment on why that specific pad,
/// not `pipeline.send_event()`). Pushing an upstream event on a sink pad
/// delivers it to the peer pad (the encoder's src pad), which is exactly
/// where `GstVideoEncoder` — the base class both `x264enc` and `vah264enc`
/// build on — listens for force-key-unit requests: the very next buffer the
/// encoder outputs will not carry the `DELTA_UNIT` flag.
fn force_keyframe(encoder_sink_pad: &gst::Pad) {
    let event = gst_video::UpstreamForceKeyUnitEvent::builder().all_headers(true).build();
    if !encoder_sink_pad.push_event(event) {
        tracing::warn!("force-keyframe event was not accepted by the capture pipeline");
    }
}

/// A keyframe bigger than this many seconds of the configured bitrate counts
/// as big ([`IdrControl`]): 1/4 s, i.e. ~260 kB (~215 datagrams) at 8.3 Mbit/s.
const BIG_KEYFRAME_DIVISOR: u64 = 4;
/// How long one big natural keyframe keeps [`IdrControl::big`] true. Natural
/// IDRs vary a lot under motion (100-600 kB in the rig), so the latest one alone
/// would switch the squeeze off right when the next request needs it.
const BIG_KEYFRAME_MEMORY: Duration = Duration::from_secs(10);

/// The coded buffer GStreamer's `vaav1enc` gives the VA driver for one frame, in bytes (task #137).
///
/// `Why this is here:` an AV1 frame bigger than this buffer is not truncated, the driver's
/// `vaMapBuffer` just fails (`vaav1enc ... Failed to create output buffer`, flow error `-5`) and the whole
/// encode branch dies. GStreamer sizes the buffer as `width * height * 15 / 8 / MinCompressionRatio` of
/// the AV1 *level* it picks from the picture size and the display rate (`gstvaav1enc.c`
/// `_av1_calculate_level_and_tier` / `_av1_calculate_coded_size`; the bitrate does not enter, the
/// tier test compares kbit/s with bit/s and never fires). The ratio grows with the level, so the
/// buffer *shrinks* when the frame rate rises: 1080p 60 fps 972 kB (level 4.1), 120 fps 648 kB
/// (level 5.0), 240 fps 486 kB (level 5.1). Measured (rig, GStreamer 1.28.8): `Calculate codedbuf size:
/// 648000` at 1080p 120 fps, and every branch death followed a 600-650 kB keyframe.
fn av1_coded_buffer_bytes(width: u32, height: u32, fps: u32) -> usize {
    // (MaxPicSize, MaxHSize, MaxVSize, MaxDisplayRate, MainCR), levels 2.0 .. 6.3 in order.
    const LEVELS: [(u64, u32, u32, u64, u64); 14] = [
        (147_456, 2048, 1152, 4_423_680, 2),
        (278_784, 2816, 1584, 8_363_520, 2),
        (665_856, 4352, 2448, 19_975_680, 2),
        (1_065_024, 5504, 3096, 31_950_720, 2),
        (2_359_296, 6144, 3456, 70_778_880, 4),
        (2_359_296, 6144, 3456, 141_557_760, 4),
        (8_912_896, 8192, 4352, 267_386_880, 6),
        (8_912_896, 8192, 4352, 534_773_760, 8),
        (8_912_896, 8192, 4352, 1_069_547_520, 8),
        (8_912_896, 8192, 4352, 1_069_547_520, 8),
        (35_651_584, 16384, 8704, 1_069_547_520, 8),
        (35_651_584, 16384, 8704, 2_139_095_040, 8),
        (35_651_584, 16384, 8704, 4_278_190_080, 8),
        (35_651_584, 16384, 8704, 4_278_190_080, 8),
    ];
    let pixels = u64::from(width) * u64::from(height);
    let rate = pixels * u64::from(fps.max(1));
    let cr = LEVELS
        .iter()
        .find(|(max_pic, max_w, max_h, max_rate, _)| pixels <= *max_pic && width <= *max_w && height <= *max_h && rate <= *max_rate)
        .map_or(8, |l| l.4);
    (pixels * 15 / 8 / cr) as usize
}

/// A keyframe this share of [`av1_coded_buffer_bytes`] makes the AV1 pump restart the encoder's rate
/// control ([`IdrControl::on_keyframe`]).
const AV1_RESET_PERCENT: usize = 75;
/// Least time between two such restarts: the keyframe a restart forces must not trigger the next one.
const AV1_RESET_MIN_GAP: Duration = Duration::from_secs(2);

/// Size control for the IDRs a destination forces (#102): a viewer's request, a
/// resume, a branch swap, the repeats.
///
/// `Why:` field case (Fedora/GNOME, an AMD RDNA4 GPU, `vah264enc`, 1080p 120 fps
/// 8300 kbps, 40 Mbit/s uplink): under motion the encoder emitted IDRs of
/// 0.5-1.2 MB (400-985 datagrams, ~1 s of bitrate), the viewer almost never
/// received all of them (`a keyframe never completed (981/984 fragments
/// arrived)`, 295 times; each lost fragment loses the frame, and at 0.1 % loss
/// only ~37 % of 984-fragment frames survive), and every failed one made it
/// ask for another, so recoveries took 30-100 s. radeonsi's VBR ignores
/// `cpb-size`, `target-percentage` and `min-qp` for an IDR (measured, table in
/// `superdoc/features/stream/capture-restart.md` "Big keyframes": 620 kB IDR with
/// `cpb-size` 800 or 3112, `min-qp=20`; CBR does cap it but pads a static
/// screen to ~4 Mbit/s, which the owner rejected in #88). What does shrink it: *any* write of the
/// `bitrate` property restarts the rate control, and the IDR coded right after
/// is 5-10x smaller (27-57 kB instead of 105-650 kB; even `bitrate * 0.99`),
/// at a lower quality (PSNR -4..-6 dB on noisy detail) until the next natural
/// IDR. So: when the last natural keyframe was big, a forced IDR is preceded by
/// a bitrate write of 90 % and the real bitrate is written back once that IDR
/// came out ("big" = one natural keyframe in the last 10 s was). The write-back restarts the rate control again, which emits one
/// more small IDR two frames later, i.e. a free repeat; the explicit repeats
/// are skipped meanwhile ([`IdrControl::big`]). A calm screen (40 kB IDRs)
/// never gets the quality hit.
#[derive(Default)]
struct IdrControl {
    /// A natural keyframe was big until this instant.
    big_until: Option<Instant>,
    /// The encoder's `bitrate` is currently the squeezed value.
    squeezed: bool,
    /// Keyframes before this are the write-back's own, not natural ones.
    settle_until: Option<Instant>,
    /// No AV1 rate-control restart before this ([`AV1_RESET_MIN_GAP`]).
    av1_reset_after: Option<Instant>,
    /// The last AV1 restart wrote `bitrate - 1` (the next writes the real value back).
    av1_nudged: bool,
    /// The branch is a VA AV1 encoder (see [`IdrControl::big`]).
    av1: bool,
    /// An AV1 rate-control restart was written and no keyframe has come out since.
    av1_reset_pending: bool,
    /// Size in bytes of the keyframe that made the pump restart the AV1 rate control (0: none or a bitrate write).
    av1_reset_trigger: usize,
    /// Restarting the AV1 rate control overflowed (or came within 10 % of) the coded buffer: never again for
    /// this destination (it is a property of the preset's rate control, not of one branch).
    av1_reset_off: bool,
}

impl IdrControl {
    /// Whether the repeat IDRs are skipped (and, for H.264/H.265, a forced IDR squeezed). Always true for a VA AV1
    /// branch (task #137): its coded buffer is only 486-972 kB (see [`av1_coded_buffer_bytes`]), and a forced IDR
    /// right behind another one came out *bigger* than the first (rig, 1080p 60 fps Quality: 456 kB, then an IDR
    /// that overflowed the 972 kB buffer at the +300 ms repeat, killed the branch, and the rebuilt branch's own
    /// repeat killed it again, four times in 3 s).
    /// The encode branch failed: a rate-control restart that was still waiting for its keyframe is the likely cause.
    fn note_branch_failure(&mut self) {
        if std::mem::take(&mut self.av1_reset_pending) {
            self.av1_reset_off = true;
            tracing::warn!("the AV1 branch died right after a rate-control restart; not restarting it again");
        }
    }

    /// The destination's encoder settings changed live (a swap to new parameters, or a `bitrate` write): what was
    /// learned about the old ones does not hold (task #139).
    ///
    /// `Why:` `av1_reset_off` was learned at one frame rate / keyframe interval / quality (60 fps Quality's 972 kB
    /// buffer is full after one post-restart IDR, 120 fps Gaming's 648 kB buffer has room for it), and it used to
    /// outlive a settings change: after Quality -> Gaming the pump never restarted the rate control again and the
    /// branch died on the first oversized keyframe. A pending restart belongs to the old branch too: its keyframe
    /// would be measured against the wrong buffer. Relearning costs at most one branch rebuild.
    fn params_changed(&mut self) {
        self.av1_reset_off = false;
        self.av1_reset_pending = false;
        self.av1_reset_trigger = 0;
        self.av1_reset_after = None;
    }

    fn big(&self) -> bool {
        self.av1 || self.big_until.is_some_and(|t| Instant::now() < t)
    }

    /// Forces an IDR on `branch`, squeezing the bitrate first when it is big.
    fn force(&mut self, branch: &branch::EncodeBranch, runtime: &destination::SharedDestination) {
        let params = runtime.lock().unwrap().params();
        self.av1 = params.codec == VideoCodec::Av1 && branch.backend() == EncoderBackend::Vaapi;
        // Not for AV1: a `bitrate` write makes `vaav1enc` code an IDR of 330-390 kB at 1080p 120 fps but one
        // that overflowed the 972 kB coded buffer at 60 fps Quality (rig: the branch died 34 ms after the
        // write, every time), so the H.264 squeeze (#102) is a way to kill the branch there.
        if self.big() && !self.av1 && !self.squeezed && branch.backend() == EncoderBackend::Vaapi {
            let kbps = params.bitrate_kbps;
            tracing::info!("the last keyframes were big; squeezing the encoder's bitrate for the forced one");
            branch.set_bitrate_kbps(kbps / 10 * 9);
            self.squeezed = true;
        }
        if let Some(pad) = branch.keyframe_pad() {
            force_keyframe(&pad);
        }
    }

    /// A keyframe of `bytes` left the encoder: undo the squeeze, or learn
    /// whether the natural ones are big.
    ///
    /// `coded_limit` is [`av1_coded_buffer_bytes`] for an AV1 branch, else `None`. A natural keyframe of
    /// [`AV1_RESET_PERCENT`] of it or more restarts the rate control with a bitrate write.
    ///
    /// `Why:` on a static screen the VA rate control's keyframes *grow* with every GOP (rig, 1080p 120 fps
    /// 25.7 Mbit/s: 253, 256, 288, 344, 382, 411, 435, 486, 540, 627 kB, then one above the 648 kB
    /// coded buffer and the branch died). Any write of `bitrate` restarts the rate control (it also
    /// makes the encoder emit an IDR at once) and the keyframes start small again (measured ~330 kB
    /// with a write at every keyframe), so one write every few seconds keeps them under the limit
    /// at the price of one extra ~330 kB keyframe: much cheaper than the encoder rebuild a failure costs.
    /// The value alternates between `kbps - 1` and `kbps`, because a write of the same value may be a no-op.
    fn on_keyframe(&mut self, branch: &branch::EncodeBranch, kbps: u32, bytes: usize, coded_limit: Option<usize>, now: Instant) {
        self.av1 = coded_limit.is_some();
        // Why "no smaller than 80 % of the one that triggered it" also turns it off (task #139): with the keyframes
        // pinned near the limit by something else (a min-qp floor, rig: 758 kB of 972 kB at every keyframe) the
        // restart never gets them under 75 % and ran every 2 s forever, an extra ~760 kB IDR each time.
        let trigger = std::mem::take(&mut self.av1_reset_trigger);
        if std::mem::take(&mut self.av1_reset_pending)
            && let Some(limit) = coded_limit
            && (bytes * 100 >= limit * 90 || (trigger > 0 && bytes * 100 >= trigger * 80))
        {
            self.av1_reset_off = true;
            tracing::warn!(
                "the AV1 keyframe after a rate-control restart was {} kB (it was {} kB) of a {} kB coded buffer; not restarting it again",
                bytes / 1000,
                trigger / 1000,
                limit / 1000
            );
        }
        if let Some(limit) = coded_limit
            && !self.squeezed
            && !self.av1_reset_off
            // No floor yet and the frame is that close: the pump rebuilds the branch with the floor now, a bitrate write would only
            // code one more big IDR first (live log 2026-12-15: 990 kB of 972 kB, a write every 6-10 s, no help on a still picture).
            && !(AV1_QP_FLOOR.load(Ordering::Relaxed) == 0 && bytes * 100 >= limit * AV1_FLOOR_NEAR_PERCENT)
            && bytes * 100 >= limit * AV1_RESET_PERCENT
            && self.av1_reset_after.is_none_or(|t| now >= t)
        {
            self.av1_reset_after = Some(now + AV1_RESET_MIN_GAP);
            self.av1_nudged = !self.av1_nudged;
            let target = if self.av1_nudged { kbps.saturating_sub(1).max(1) } else { kbps };
            tracing::info!(
                "AV1 keyframe of {} kB is {}% of the encoder's {} kB coded buffer; restarting its rate control (bitrate write {target}) before a bigger one overflows it",
                bytes / 1000,
                bytes * 100 / limit.max(1),
                limit / 1000
            );
            branch.set_bitrate_kbps(target);
            self.av1_reset_pending = true;
            self.av1_reset_trigger = bytes;
        }
        if self.squeezed {
            branch.set_bitrate_kbps(kbps);
            self.squeezed = false;
            self.settle_until = Some(now + Duration::from_secs(1));
        } else if self.settle_until.is_none_or(|t| now >= t) && bytes as u64 * 8 * BIG_KEYFRAME_DIVISOR > u64::from(kbps) * 1000 {
            self.big_until = Some(now + BIG_KEYFRAME_MEMORY);
        }
    }
}

/// Sets [`ENCODER_VALVE_NAME`]'s `drop` property and immediately reads it
/// back, warning loudly if it didn't actually take — a `GObject` property
/// write is normally infallible/synchronous for a simple boolean like this,
/// so a mismatch here would mean something is very wrong (e.g. the element
/// handle outlived/detached from its pipeline), not a transient timing
/// issue. This exists purely as a diagnostic backstop for exactly the class
/// of bug this function's callers were written to guard against — pausing
/// or resuming silently *appearing* to work (the call site runs, the log
/// fires) while the valve's real state diverges from `pump_loop`'s `paused`
/// bool — so if that ever happens again, it shows up as a loud warning
/// instead of a silent 35-second-bandwidth-flatline mystery.
fn set_valve_drop(encoder_valve: &gst::Element, drop: bool, stream_id: u8) {
    encoder_valve.set_property("drop", drop);
    let actual: bool = encoder_valve.property("drop");
    if actual != drop {
        tracing::warn!(
            "stream {stream_id}: encoder_valve's 'drop' property is {actual} right after setting it to {drop} — \
             the valve did not actually change state; the encoder branch is now out of sync with pump_loop's \
             paused/resumed bookkeeping"
        );
    }
}

/// Sliding-window size for [`CaptureHandle::encoder_fps`]'s live rate —
/// wide enough to smooth over natural per-frame jitter (encode time,
/// scheduler noise) but narrow enough that the displayed number reacts
/// quickly to a real change (e.g. the encoder pausing at 0 subscribers, or
/// content going idle/busy).
const ENCODER_FPS_WINDOW: Duration = Duration::from_secs(2);

/// Records that one encoded access unit just reached the appsink (called
/// from [`pump_loop`]'s `appsink_stream` arm) and recomputes
/// [`CaptureHandle::encoder_fps`]'s published rate from the count of
/// timestamps still inside [`ENCODER_FPS_WINDOW`]. `times` is `pump_loop`'s
/// own local sliding window — plain `VecDeque` push-back/pop-front, no lock
/// needed since only `pump_loop`'s single task ever touches it; `fps` is the
/// `Arc<AtomicU32>` shared out to [`CaptureHandle::encoder_fps`] for
/// lock-free reads from `ui.rs`.
fn record_encoder_frame(times: &mut VecDeque<Instant>, fps: &AtomicU32) {
    let now = Instant::now();
    times.push_back(now);
    while let Some(&oldest) = times.front() {
        if now.duration_since(oldest) > ENCODER_FPS_WINDOW {
            times.pop_front();
        } else {
            break;
        }
    }
    let rate = times.len() as f64 / ENCODER_FPS_WINDOW.as_secs_f64();
    fps.store(rate.round() as u32, Ordering::Relaxed);
}

/// Sliding-window size for [`CaptureHandle::sent_fps`]'s live rate. Same
/// width as [`ENCODER_FPS_WINDOW`] so the two numbers are directly
/// comparable at a glance — a gap between them is a real signal (send
/// errors), not an artifact of different smoothing.
const SENT_FPS_WINDOW: Duration = ENCODER_FPS_WINDOW;

/// Records that one encoded access unit was just handed off to the QUIC
/// connection successfully (i.e. [`send_media_payload`] returned `Ok`, called
/// from [`destination_pump`]'s appsink-sample arm right after
/// [`record_encoder_frame`]) and recomputes [`CaptureHandle::sent_fps`]'s
/// published rate — same sliding-window shape as `record_encoder_frame`, see
/// its doc comment.
fn record_sent_frame(times: &mut VecDeque<Instant>, fps: &AtomicU32) {
    let now = Instant::now();
    times.push_back(now);
    while let Some(&oldest) = times.front() {
        if now.duration_since(oldest) > SENT_FPS_WINDOW {
            times.pop_front();
        } else {
            break;
        }
    }
    let rate = times.len() as f64 / SENT_FPS_WINDOW.as_secs_f64();
    fps.store(rate.round() as u32, Ordering::Relaxed);
}

/// Everything one destination's [`destination_pump`] can be asked to do.
///
/// `Why a command channel rather than shared state the UI writes directly:`
/// a destination's encode branch is owned by exactly one task, and every
/// interesting operation on it (pause, force a keyframe, swap it for a
/// differently-configured one, drain and remove it) either mutates it or
/// consumes it. Routing all of them through one mailbox is what makes
/// "exactly one owner, no locks around GStreamer objects" true, and it is
/// what lets a swap be `await`ed inside the pump without the UI thread ever
/// blocking.
enum DestCmd {
    /// New subscriber count for this destination's stream. `0` pauses its
    /// encoder branch (via the branch's own `valve`) to save CPU/bandwidth
    /// while nobody is watching *this* stream; a transition from `0` to
    /// non-zero resumes it and forces a keyframe (see [`force_keyframe`]) so
    /// the newly (re)subscribed viewer's decoder has something to start from.
    SubscriberCount(u32),
    /// A new subscriber joined (relay-debounced). Forces a keyframe — and,
    /// if this branch happened to be paused, resumes it too (a
    /// `KeyframeRequest` implies at least one subscriber exists, regardless
    /// of whether its paired `SubscriberCount` update has arrived yet).
    KeyframeRequest,
    /// Tier 1 ([`destination::ChangeTier::Bitrate`]): live encoder property
    /// write, no lifecycle consequence at all.
    SetBitrate(u32),
    /// Tier 2 ([`destination::ChangeTier::BranchSwap`]): replace this
    /// destination's branch with one built for `params`, make-before-break.
    ApplyParams { params: destination::VideoParams, reply: tokio::sync::oneshot::Sender<Result<(), String>> },
    /// Drain and remove this destination's branch, tell its room the stream
    /// stopped, and exit.
    Stop { reply: tokio::sync::oneshot::Sender<Result<(), String>> },
}

/// The first error a capture pipeline's bus reported, kept so a destination
/// that fails to come up afterwards can say *why* ([`blame_the_source`]).
///
/// `Why (task #76):` a source that dies right after its first frames (measured:
/// the bundled `pipewiresrc` 1.4.2 against `xdg-desktop-portal-hyprland` ends
/// with `stream error: unhandled format` after the first buffer) leaves the
/// encode branch with no input. The only symptom `add_branch_live_waiting`
/// can see is "produced no IDR", i.e. it blames the encoder, and the real
/// reason went to the log alone. [`capture_loop`] is the one consumer of the
/// bus, so it records the error here and the destination reads it back.
#[derive(Clone, Default)]
struct CaptureErrors {
    first: Arc<Mutex<Option<String>>>,
    /// Set once the capture *source* is known dead (#99): a bus error from the
    /// source side of the pipeline (not from a destination's encode branch),
    /// or a silence the destination pumps diagnosed as "nothing arrives from
    /// the source". The session polls it ([`CaptureHandle::source_lost`]) and
    /// restarts the capture. Never cleared: a lost capture is replaced, not
    /// revived.
    lost: Arc<Mutex<Option<String>>>,
    /// Set by [`CaptureHandle::stop`] before it sends the pipeline its own
    /// EOS, so the bus watcher does not mistake the requested end for a loss.
    stopping: Arc<std::sync::atomic::AtomicBool>,
    /// Notified when the pipeline's EOS reached the bus after a requested stop.
    eos: Arc<tokio::sync::Notify>,
    /// `true` when this capture's source resends its last frame while the
    /// screen is static (`pipewiresrc keepalive-time`), so a branch that is
    /// offered nothing for seconds means the source is dead, not idle. `false`
    /// for sources that go silent on a static screen (Windows' DXGI duplication
    /// delivers only on change): silence there is normal and must never restart
    /// the capture.
    silence_is_loss: bool,
    /// The source's live frame size and frames since it changed ([`SizeWatch`]): a silence right after a
    /// size change is [`CaptureHandle::poll_resize`]'s to judge, not the pumps' watchdog's.
    size: Arc<SizeWatch>,
}

impl CaptureErrors {
    /// Keeps the first error only: later ones are usually its consequences.
    fn record(&self, text: String) {
        self.first.lock().unwrap().get_or_insert(text);
    }

    fn first(&self) -> Option<String> {
        self.first.lock().unwrap().clone()
    }

    /// Declares the source dead (first reason wins).
    fn mark_lost(&self, reason: String) {
        self.lost.lock().unwrap().get_or_insert(reason);
    }

    fn lost(&self) -> Option<String> {
        self.lost.lock().unwrap().clone()
    }

    fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::Relaxed)
    }
}

/// Whether a bus error came from the **source side** of the capture pipeline
/// (the portal `pipewiresrc`, the shared pre-tee stages, the sharer's own
/// preview taps) rather than from one destination's encode branch (a bin
/// named `branch_N`, so its path has `:branch_N`, see [`branch::add_branch`]).
///
/// `Why this split (#99):` a source error (`pipewiresrc: stream error: target
/// not found` after a portal restart, a monitor mode change, a hotplug) ends
/// the whole capture for every destination, and only a new capture can fix
/// it. A branch error is one encoder's problem; the destination's silence
/// watchdog and a branch rebuild deal with that, and must not tear down the
/// capture. The text of [`SOURCE_GONE_TEXT`] counts as the source whatever
/// element reported it.
fn is_source_side_error(src_path: &str, text: &str) -> bool {
    text.contains(SOURCE_GONE_TEXT) || !src_path.contains(":branch_")
}

/// `error` (a destination that failed to come up), led by the capture
/// pipeline's own recorded error when it has one: the source failing is the
/// cause, whatever the encoder then reported about starving.
fn blame_the_source(error: anyhow::Error, errors: &CaptureErrors) -> anyhow::Error {
    match errors.first() {
        Some(source) => error.context(format!("screen capture failed: {source}")),
        None => error,
    }
}

/// Per-**capture** background loop: watches the pipeline bus for error/EOS.
///
/// Deliberately holds nothing destination-scoped: with fan-out there are N
/// destinations per capture but still exactly one bus, so this loop exists
/// once per capture and every send/encode concern lives in
/// [`destination_pump`] instead.
async fn capture_loop(mut bus_stream: gst::bus::BusStream, errors: CaptureErrors) {
    // `Why it keeps reading after the first error (#99):` it used to stop at
    // the first `Error`, so later errors were not even logged and nothing
    // else ever watched the bus. It now runs until the bus ends (the pipeline
    // goes `Null` and the stream with it, or the handle is dropped).
    while let Some(msg) = bus_stream.next().await {
        handle_bus_message(&msg, &errors);
    }
}

/// Per-**destination** loop: drains encoded access units off *this
/// destination's* encode branch, encrypts/fragments/sends them into *this
/// destination's* room, keeps the stall protocol's cached-IDR keepalive
/// going, and services the [`DestCmd`]s above (including branch swaps, which
/// it owns because it owns the branch).
///
/// One of these per room a capture feeds. Two destinations of the same
/// capture share nothing but the raw frames coming off the `tee`: separate
/// encoders, separate bitrates, separate room keys and nonce sequences,
/// separate `stream_id`s, separate lifecycle state. That is the whole
/// "confirmed intentional bandwidth multiplication" model from the plan doc,
/// made literal.
#[allow(clippy::too_many_arguments)]
async fn destination_pump(
    client: ScreenshareClient,
    stream_id: u8,
    pipeline: gst::Pipeline,
    tee: gst::Element,
    branch: branch::EncodeBranch,
    runtime: destination::SharedDestination,
    encoder_fps: Arc<AtomicU32>,
    sent_fps: Arc<AtomicU32>,
    capture_errors: CaptureErrors,
    motion: Arc<crate::motion::MotionDest>,
    mut cmd_rx: mpsc::UnboundedReceiver<DestCmd>,
) {
    let start = Instant::now();
    // The stall protocol's clock. Ticks unconditionally (a `select!` arm
    // can't be conditionally scheduled without re-creating the interval), but
    // `send_stall_keepalive` is a cheap early-return whenever the destination
    // isn't stalled — so this costs one wakeup every `STALL_RESEND_INTERVAL`.
    let mut stall_ticker = tokio::time::interval(destination::STALL_RESEND_INTERVAL);
    stall_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Sliding window of the `Instant`s each encoded access unit reached the
    // appsink, used to compute this destination's live encode rate — see
    // [`ENCODER_FPS_WINDOW`].
    let mut encoded_frame_times: VecDeque<Instant> = VecDeque::new();
    // Sliding window of the `Instant`s each encoded access unit was
    // successfully handed off to the QUIC connection — see [`SENT_FPS_WINDOW`].
    let mut sent_frame_times: VecDeque<Instant> = VecDeque::new();
    // (when, `offered_frames()`) samples of the current branch over
    // [`ENCODER_FPS_WINDOW`]: tells a dead source from a wedged encoder in a
    // stall ([`destination::stall_verdict`]). Keyed by branch id: a swapped-in
    // branch's counter starts again at 0.
    let mut offered_samples: VecDeque<(Instant, u64)> = VecDeque::new();
    let mut offered_branch: Option<branch::BranchId> = None;
    // Mirrors this branch's valve so a `SubscriberCount` transition from one
    // non-zero count to another (e.g. 2 -> 1) doesn't spuriously re-force a
    // keyframe — only an actual 0 -> non-zero (or an explicit
    // `KeyframeRequest`) does.
    let mut paused = false;
    // `Option` purely so a swap can take the branch by value (that ownership
    // transfer *is* the appsink-reader handoff — see `branch::EncodeBranch`'s
    // doc comment) and put its replacement back. `None` exactly while a swap
    // is in flight (`swapping`).
    let mut branch = Some(branch);
    // Set once this branch's appsink has yielded its terminal `None`, so the
    // sample arm stops being scheduled instead of spinning on a stream that
    // will only ever return `None` again.
    let mut branch_ended = false;
    // Distinct `BranchId`s per swap, purely for greppable element names.
    let mut next_branch_id: u32 = 1;
    // The branch swap in flight, if any (see [`PendingSwap`]).
    let mut swapping: Option<PendingSwap> = None;
    // Commands that arrived mid-swap, replayed in order once it is done: they
    // all act on the branch, which the swap has taken. `Stop` is the one
    // command that is never deferred.
    let mut deferred: VecDeque<DestCmd> = VecDeque::new();
    // Extra keyframes still to send after a swap, a recovery rebuild or the
    // start (#97): see [`destination::keyframe_repeat_schedule`].
    let mut keyframe_repeats: VecDeque<Instant> = destination::keyframe_repeat_schedule(Instant::now()).into_iter().collect();
    // Size control of the IDRs this pump forces (#102).
    let mut idr = IdrControl::default();
    // How fast keyframes are paced out; adapts to the path (row 129).
    let mut pace = destination::PacePolicy::new(destination::PacePolicy::pinned_from_env(), client.send_ring().resent.load(Ordering::Relaxed));
    // The per-stage timing report of this destination (row 133).
    let mut send_timing = SendTiming::default();
    // When the subscriber count last changed: a keyframe request right after is a join, not a loss.
    let mut last_subscriber_change: Option<Instant> = None;
    // When the last repeat burst started, to rate-cap the ones viewers ask for.
    let mut last_keyframe_burst: Option<Instant> = Some(Instant::now());
    // Encoder-wedge recovery bookkeeping (#99): how many rebuilds of this
    // branch have been tried since the destination was last Live, and when
    // the last one started.
    let mut wedge_rebuilds: u32 = 0;
    let mut last_wedge_rebuild: Option<Instant> = None;
    // When this destination's encode branch failed and was rebuilt (task #137), newest last; see the
    // `branch.failed()` arm.
    let mut branch_failures: VecDeque<Instant> = VecDeque::new();
    // Set once this pump declared the capture source dead, to log it once.
    let mut declared_source_lost = false;
    // The no-video watchdog on top of everything above (row 148, see [`Watchdog`]).
    let mut dog = Watchdog::new(Instant::now());

    loop {
        // A handle on the current branch's failure latch that does not borrow `branch` (the sample arm
        // below borrows it mutably).
        let failure_watch = branch.as_ref().map(|b| b.failure());
        // A command deferred by a swap is replayed first, as soon as there is
        // no swap in flight; otherwise wait for whatever happens next.
        let command: DestCmd = if swapping.is_none() && let Some(deferred_cmd) = deferred.pop_front() {
            deferred_cmd
        } else {
            tokio::select! {
                sample = async { branch.as_mut().expect("guarded by branch.is_some()").next_sample().await },
                    if branch.is_some() && !branch_ended =>
                {
                    match sample {
                        Some(sample) => {
                            record_encoder_frame(&mut encoded_frame_times, &encoder_fps);
                            // A frame arriving while stalled is only a delta
                            // unless it happens to be a GOP boundary, and a delta
                            // cannot end the stall (the viewer has nothing
                            // decodable to apply it to) — so ask for an IDR now
                            // instead of waiting out the rest of the GOP.
                            let was_stalled = runtime.lock().unwrap().is_stalled();
                            let pulled = Instant::now();
                            let capture_pts_us = sample.buffer().and_then(|b| b.pts()).map(|t| t.useconds());
                            let prepared = send_encoded_sample(&client, stream_id, &sample, start, &runtime, &motion);
                            let params = runtime.lock().unwrap().params();
                            if let Ok(p) = &prepared
                                && p.keyframe
                                && let Some(b) = branch.as_ref()
                            {
                                let coded_limit = (params.codec == VideoCodec::Av1 && b.backend() == EncoderBackend::Vaapi)
                                    .then(|| encoded_dimensions(&sample))
                                    .flatten()
                                    .map(|(w, h)| av1_coded_buffer_bytes(w, h, params.framerate));
                                idr.on_keyframe(b, params.bitrate_kbps, p.bytes(), coded_limit, Instant::now());
                            }
                            if was_stalled
                                && runtime.lock().unwrap().is_stalled()
                                && let Some(b) = branch.as_ref()
                            {
                                idr.force(b, &runtime);
                            }
                            if let Ok(p) = &prepared
                                && p.bytes() >= 300_000
                                && AV1_QP_FLOOR.load(Ordering::Relaxed) == 0
                                && params.codec == VideoCodec::Av1
                                && let Some(b) = branch.as_ref()
                                && b.backend() == EncoderBackend::Vaapi
                                && let Some((w, h)) = encoded_dimensions(&sample)
                            {
                                let limit = av1_coded_buffer_bytes(w, h, params.framerate);
                                if p.bytes() * 100 >= limit * AV1_FLOOR_NEAR_PERCENT
                                    && b.failure().record(format!(
                                        "an AV1 {} of {} kB filled {}% of the encoder's {} kB coded buffer",
                                        if p.keyframe { "keyframe" } else { "frame" },
                                        p.bytes() / 1000,
                                        p.bytes() * 100 / limit.max(1),
                                        limit / 1000
                                    ))
                                {
                                    tracing::warn!("stream {stream_id}: a frame came within reach of the AV1 coded buffer; rebuilding the branch with a quality floor before it overflows");
                                }
                            }
                            let result = match prepared {
                                Ok(prepared) => {
                                    let (keyframe, bytes, wire_pts_us) = (prepared.keyframe, prepared.bytes(), prepared.wire_pts_us);
                                    if prepared.keyframe
                                        && let Some(f) = pace.on_keyframe(
                                            Instant::now(),
                                            client.send_ring().resent.load(Ordering::Relaxed),
                                            prepared.datagrams.len(),
                                            client.nack_active(),
                                        )
                                    {
                                        tracing::debug!("stream {stream_id}: keyframe pacing rate is now {f:.1}x the bitrate");
                                    }
                                    let sent = prepared.send(params.framerate, params.bitrate_kbps, pace.factor()).await;
                                    let connection = client.connection();
                                    let queued = QUINN_DATAGRAM_BUFFER.saturating_sub(connection.datagram_send_buffer_space());
                                    send_timing.note(SentFrame {
                                        pulled,
                                        sent: Instant::now(),
                                        capture_pts_us: capture_pts_us.unwrap_or(wire_pts_us),
                                        wire_pts_us,
                                        keyframe,
                                        bytes,
                                        queued,
                                    });
                                    if let Some(line) = send_timing.report(Instant::now(), &params, pace.factor(), || connection.stats()) {
                                        tracing::info!("video timing stream {stream_id}: {line}");
                                    }
                                    sent
                                }
                                Err(e) => Err(e),
                            };
                            match result {
                                Ok(()) => {
                                    record_sent_frame(&mut sent_frame_times, &sent_fps);
                                    dog.fed(Instant::now());
                                }
                                Err(e) => tracing::warn!("dropping encoded frame for stream {stream_id}: {e:#}"),
                            }
                        }
                        None => {
                            branch_ended = true;
                            // The pump holds this branch, so nobody asked for its end (a drain always takes the branch out of
                            // the pump first): a failure, never a quiet end that only the 20 s watchdog would notice (2026-12-15).
                            if let Some(b) = branch.as_ref() {
                                b.failure().record("the encode branch ended without being asked to".to_string());
                            }
                        }
                    }
                    continue;
                }
                // The branch's encoder chain returned a flow error (task #137): rebuild this one branch at
                // once. Without this, the error went up through the tee into `pipewiresrc` and read as a lost
                // portal source (see [`branch::BranchFailure`]).
                _ = async { failure_watch.as_ref().expect("guarded by branch.is_some()").failed().await },
                    if swapping.is_none() && branch.is_some() =>
                {
                    let now = Instant::now();
                    let reason = branch.as_ref().and_then(|b| b.failure_reason()).unwrap_or_default();
                    idr.note_branch_failure();
                    branch_failures.retain(|t| now.duration_since(*t) < BRANCH_FAILURE_WINDOW);
                    if branch_failures.len() >= MAX_BRANCH_FAILURES {
                        // The rebuilt encoder fails as fast as the last one did: nothing a fresh branch can fix.
                        // Same ending as an encoder that stays silent through every rebuild.
                        tracing::error!(
                            "stream {stream_id}: the encode branch failed {} times in {}s (last: {reason}); giving up on it",
                            branch_failures.len() + 1,
                            BRANCH_FAILURE_WINDOW.as_secs()
                        );
                        let old = branch.take().expect("guarded by branch.is_some()");
                        let (pipeline, tee) = (pipeline.clone(), tee.clone());
                        tokio::spawn(async move {
                            let _ = branch::remove_branch_with(&pipeline, &tee, old, branch::RemoveBounds::DEAD).await;
                        });
                        if destination::give_up_restarts_capture(capture_errors.silence_is_loss, declared_source_lost) {
                            declared_source_lost = true;
                            capture_errors.mark_lost("the encoder keeps failing".to_string());
                        } else {
                            runtime.lock().unwrap().fail("the encoder keeps failing and could not be restarted");
                        }
                        branch_ended = true;
                        continue;
                    }
                    branch_failures.push_back(now);
                    let mut params = runtime.lock().unwrap().params();
                    // A VA encoder that keeps dying (task #139): its coded buffer is too small for what the
                    // rate control wants to code (`vaav1enc` 486-972 kB, `vah265enc` 1.05-1.6 MB at 1080p, both
                    // falling with the frame rate), and a rebuilt branch dies at its next big keyframe. Keep the
                    // share alive on another codec instead of cycling until the capture is declared lost.
                    let va_branch = branch.as_ref().is_some_and(|b| b.backend() == EncoderBackend::Vaapi);
                    let av1_branch = va_branch && params.codec == VideoCodec::Av1;
                    // The encoder process crashed (row 228): a driver abort after a GPU video-engine hang. Not a
                    // setting a rebuild can fix and not worth a second try: H.264 now, for the rest of the session
                    // (`after_encoder_crashes`), and the user is told.
                    let crash = branch.as_ref().and_then(|b| b.encoder_crash().map(|c| (c, b.codec())));
                    if let Some((crash, crashed_codec)) = crash {
                        note_encoder_crash(crashed_codec);
                        let (backend, codec) = after_encoder_crashes(EncoderBackend::Vaapi, crashed_codec);
                        tracing::error!(
                            "stream {stream_id}: the {crashed_codec:?} hardware encoder crashed ({crash}); the share goes on with {codec:?} via {backend:?}, and {crashed_codec:?} stays off for the rest of this session"
                        );
                        push_encoder_notice(EncoderNotice::CrashFallback {
                            from: crashed_codec,
                            to: codec,
                            software: backend == EncoderBackend::Software,
                        });
                        params.codec = codec;
                        params.backend = backend;
                        branch_failures.clear();
                    } else if av1_branch && AV1_QP_FLOOR.load(Ordering::Relaxed) == 0 && branch_failures.len() >= AV1_FLOOR_FAILURES {
                        // The smallest change that keeps AV1: a quality floor (`min-qp`) caps what the rate control
                        // may spend on a keyframe. Measured at 1080p 60 fps, 25.7 Mbit/s, photographic detail:
                        // keyframes 935 kB -> 414 kB (min-qp 70), 305 (90), 162 (110).
                        AV1_QP_FLOOR.store(AV1_QP_FLOOR_VALUE, Ordering::Relaxed);
                        tracing::warn!(
                            "stream {stream_id}: the AV1 encode branch failed {} times in {}s (last: {reason}); rebuilding it with a quality floor (min-qp={AV1_QP_FLOOR_VALUE}) so its keyframes fit the encoder's {} kB coded buffer",
                            branch_failures.len(),
                            BRANCH_FAILURE_WINDOW.as_secs(),
                            av1_coded_buffer_bytes(params.width, params.height, params.framerate) / 1000
                        );
                        branch_failures.clear();
                    } else if va_branch
                        && branch_failures.len() >= CODEC_FALLBACK_FAILURES
                        && let Some(codec) = fallback_codec(params.codec, supported_codecs(EncoderBackend::Vaapi))
                    {
                        tracing::warn!(
                            "stream {stream_id}: the {:?} encode branch failed {} times in {}s (last: {reason}); \
                             moving this destination to {codec:?} for the rest of the share (change its settings to try {:?} again)",
                            params.codec,
                            branch_failures.len(),
                            BRANCH_FAILURE_WINDOW.as_secs(),
                            params.codec
                        );
                        params.codec = codec;
                        branch_failures.clear();
                    } else {
                        tracing::warn!(
                            "stream {stream_id}: the encode branch failed ({reason}); rebuilding just this branch, the capture source is fine (failure {} of {MAX_BRANCH_FAILURES} allowed in {}s)",
                            branch_failures.len(),
                            BRANCH_FAILURE_WINDOW.as_secs()
                        );
                    }
                    let old = branch.take().expect("guarded by branch.is_some()");
                    let id = branch::BranchId(next_branch_id);
                    next_branch_id = next_branch_id.wrapping_add(1);
                    let delay = branch_rebuild_backoff(branch_failures.len());
                    if !delay.is_zero() {
                        tracing::info!("stream {stream_id}: waiting {delay:?} before rebuilding the encode branch again");
                    }
                    swapping = Some(PendingSwap::spawn_after(
                        delay, &pipeline, &tee, &runtime, old, id, params, branch::SwapMode::Failed, None,
                    ));
                    continue;
                }
                _ = stall_ticker.tick() => {
                    let now = Instant::now();
                    let mut offered_recently: Option<u64> = None;
                    match branch.as_ref().filter(|_| !paused && !branch_ended) {
                        Some(b) => {
                            if offered_branch != Some(b.id) {
                                offered_branch = Some(b.id);
                                offered_samples.clear();
                            }
                            let offered_now = b.offered_frames();
                            offered_samples.push_back((now, offered_now));
                            while offered_samples.len() > 2
                                && offered_samples.front().is_some_and(|(t, _)| now.duration_since(*t) > ENCODER_FPS_WINDOW)
                            {
                                offered_samples.pop_front();
                            }
                            let (t0, n0) = offered_samples.front().copied().expect("just pushed");
                            let secs = now.duration_since(t0).as_secs_f64();
                            if secs >= 1.0 {
                                offered_recently = Some(offered_now - n0);
                            }
                        }
                        None => offered_samples.clear(),
                    }
                    if !paused && branch.is_some() && !branch_ended {
                        let mut runtime = runtime.lock().unwrap();
                        let silence = destination::silence_threshold(runtime.params().framerate);
                        if runtime.stall_if_silent(Instant::now(), silence) {
                            tracing::warn!(
                                "stream {stream_id}: no encoded frame for {silence:?}; re-sending the cached IDR until the capture produces again"
                            );
                        }
                    }
                    send_stall_keepalive(&client, stream_id, &runtime);

                    // The watchdog: whatever the reason (a swap that never ends, a branch that ended, a source that
                    // resends but is dead, a stall nothing above resolves), a destination on air that hands no encoded
                    // frame to the network for WATCHDOG_AFTER climbs a ladder that always makes progress.
                    {
                        let state = runtime.lock().unwrap().state();
                        let armed = !paused
                            && capture_errors.silence_is_loss
                            && capture_errors.lost().is_none()
                            && matches!(
                                state,
                                destination::DestinationState::Live
                                    | destination::DestinationState::Stalled { .. }
                                    | destination::DestinationState::Rebuilding { .. }
                            );
                        let can_rebuild = swapping.is_none() && branch.is_some();
                        match armed.then(|| dog.due(now, can_rebuild)).flatten() {
                            None => {
                                if !armed {
                                    dog.idle(now);
                                }
                            }
                            Some(0) => {
                                tracing::warn!(
                                    "stream {stream_id}: watchdog 1/3: no encoded frame was sent for {WATCHDOG_AFTER:?} (destination {}); rebuilding the encode branch",
                                    state.label()
                                );
                                let params = runtime.lock().unwrap().params();
                                let old = branch.take().expect("can_rebuild");
                                let id = branch::BranchId(next_branch_id);
                                next_branch_id = next_branch_id.wrapping_add(1);
                                swapping = Some(PendingSwap::spawn(&pipeline, &tee, &runtime, old, id, params, branch::SwapMode::Recovery, None));
                            }
                            Some(1) => {
                                tracing::warn!(
                                    "stream {stream_id}: watchdog 2/3: still no encoded frame after {WATCHDOG_AFTER:?} more (destination {}); declaring the capture source lost so it is restarted",
                                    state.label()
                                );
                                declared_source_lost = true;
                                capture_errors.mark_lost("no video could be sent".to_string());
                            }
                            Some(_) => {
                                tracing::error!("stream {stream_id}: watchdog 3/3: the capture restart did not bring video back either; failing the destination");
                                runtime.lock().unwrap().fail("no video could be sent, and restarting the capture did not help");
                            }
                        }
                    }

                    // The stall is never open-ended (#99): diagnose what is
                    // silent and act, on a schedule that ends in either a
                    // recovered stream or a Failed one the user can retry.
                    let (state, params) = {
                        let r = runtime.lock().unwrap();
                        (r.state(), r.params())
                    };
                    match state {
                        // Live only counts as recovered after it stayed Live (row 148): a rebuilt branch emits its IDR,
                        // goes Live, then stays silent again; resetting at that first Live made the rebuilds endless
                        // and the escalation to a capture restart unreachable.
                        destination::DestinationState::Live if last_wedge_rebuild.is_none_or(|t| now.saturating_duration_since(t) >= WATCHDOG_HEALTHY) => {
                            wedge_rebuilds = 0;
                            last_wedge_rebuild = None;
                        }
                        destination::DestinationState::Live => {}
                        destination::DestinationState::Stalled { since, .. }
                            if swapping.is_none() && !paused && branch.is_some() && capture_errors.lost().is_none() =>
                        {
                            let verdict = destination::stall_verdict(
                                now.saturating_duration_since(since),
                                offered_recently,
                                wedge_rebuilds,
                                last_wedge_rebuild.map(|t| now.saturating_duration_since(t)),
                            );
                            match verdict {
                                destination::StallVerdict::Wait => {}
                                // A source that is silent on a static screen by design (Windows): not a loss.
                                destination::StallVerdict::SourceDead if !capture_errors.silence_is_loss => {}
                                // The size is still changing (a window edge being dragged): wait for it to settle.
                                destination::StallVerdict::SourceDead if capture_errors.size.resizing(now) => {}
                                destination::StallVerdict::SourceDead => {
                                    if !declared_source_lost {
                                        declared_source_lost = true;
                                        tracing::warn!(
                                            "stream {stream_id}: the capture source delivers nothing to this branch; declaring it lost"
                                        );
                                        capture_errors.mark_lost("the capture source stopped delivering frames".to_string());
                                    }
                                }
                                destination::StallVerdict::RebuildBranch => {
                                    wedge_rebuilds += 1;
                                    last_wedge_rebuild = Some(now);
                                    tracing::warn!(
                                        "stream {stream_id}: the source delivers frames but the encoder emits none; rebuilding the encode branch (attempt {wedge_rebuilds}/{})",
                                        destination::MAX_WEDGE_REBUILDS
                                    );
                                    let old = branch.take().expect("guarded by branch.is_some()");
                                    let id = branch::BranchId(next_branch_id);
                                    next_branch_id = next_branch_id.wrapping_add(1);
                                    swapping = Some(PendingSwap::spawn(
                                        &pipeline, &tee, &runtime, old, id, params, branch::SwapMode::Recovery, None,
                                    ));
                                }
                                destination::StallVerdict::GiveUp => {
                                    if destination::give_up_restarts_capture(capture_errors.silence_is_loss, declared_source_lost) {
                                        // #115: frames reach the branch (a stuck stock xdpw stream, after an output mode
                                        // change, keeps `pipewiresrc`'s keepalive resending) yet nothing is ever
                                        // encoded, and fresh branches do not help: the source is the likelier culprit.
                                        declared_source_lost = true;
                                        tracing::warn!(
                                            "stream {stream_id}: the encoder stayed silent through {wedge_rebuilds} rebuilds; treating the capture source as dead"
                                        );
                                        capture_errors.mark_lost("the capture delivers frames that cannot be encoded".to_string());
                                    } else {
                                        tracing::error!("stream {stream_id}: the encoder stayed silent through {wedge_rebuilds} rebuilds; giving up");
                                        runtime.lock().unwrap().fail("the encoder stopped producing frames and could not be restarted");
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                    continue;
                }
                _ = async { tokio::time::sleep_until((*keyframe_repeats.front().expect("guarded")).into()).await },
                    if !keyframe_repeats.is_empty() =>
                {
                    keyframe_repeats.pop_front();
                    // Not for big keyframes (#102): repeats of a 1 MB IDR triple the burst.
                    if !paused && !idr.big() && let Some(b) = branch.as_ref() {
                        idr.force(b, &runtime);
                    }
                    continue;
                }
                joined = async { swapping.as_mut().expect("guarded by swapping.is_some()").join().await },
                    if swapping.is_some() =>
                {
                    let swap = swapping.take().expect("guarded by swapping.is_some()");
                    match joined {
                        Ok(branch::SwapOutcome::Swapped(new_branch)) => {
                            // The new branch's own first IDR was consumed
                            // by the swap's readiness check, so ask for
                            // another one rather than leaving the viewer
                            // decoding deltas against a GOP it never got,
                            // and twice more later in case that one is lost
                            // on the way (#97).
                            idr.squeezed = false;
                            if !swap.recovery {
                                // A settings change: new fps / keyframe interval / quality / codec (task #139).
                                idr.params_changed();
                            }
                            idr.force(&new_branch, &runtime);
                            keyframe_repeats = destination::keyframe_repeat_schedule(Instant::now()).into_iter().collect();
                            last_keyframe_burst = Some(Instant::now());
                            if paused {
                                // A replacement branch is born open; carry
                                // the destination's paused state across.
                                new_branch.set_paused(true, stream_id);
                            }
                            new_branch.attach_motion(&motion);
                            branch = Some(new_branch);
                            branch_ended = false;
                            runtime.lock().unwrap().restart_silence_clock(Instant::now());
                            if let Some(reply) = swap.reply {
                                let _ = reply.send(Ok(()));
                            }
                        }
                        Ok(branch::SwapOutcome::KeptOld(old, e)) => {
                            branch = Some(old);
                            runtime.lock().unwrap().restart_silence_clock(Instant::now());
                            if swap.recovery {
                                tracing::warn!("stream {stream_id}: the branch rebuild failed: {e:#}");
                            }
                            if let Some(reply) = swap.reply {
                                let _ = reply.send(Err(format!("{e:#}")));
                            }
                        }
                        Err(join_error) => {
                            tracing::error!("stream {stream_id}: the branch swap task died: {join_error}");
                            runtime.lock().unwrap().fail("the encode branch swap failed unexpectedly");
                            if let Some(reply) = swap.reply {
                                let _ = reply.send(Err(format!("branch swap task died: {join_error}")));
                            }
                        }
                    }
                    continue;
                }
                cmd = cmd_rx.recv() => {
                    match cmd {
                        // Every sender is gone: the `CaptureHandle` was dropped
                        // without `stop()` (the bare-drop backstop path), so the
                        // pipeline is being torn down under us. Nothing useful is
                        // left to drain.
                        None => return,
                        Some(cmd @ DestCmd::Stop { .. }) => cmd,
                        Some(other) if swapping.is_some() => {
                            deferred.push_back(other);
                            continue;
                        }
                        Some(other) => other,
                    }
                }
            }
        };

        match command {
            DestCmd::SubscriberCount(0) => {
                if !paused && let Some(branch) = branch.as_ref() {
                    tracing::info!("stream {stream_id} has 0 subscribers; pausing its encoder to save CPU/bandwidth");
                    branch.set_paused(true, stream_id);
                    paused = true;
                    // No more encoded frames will arrive while
                    // paused, so `record_encoder_frame`'s window
                    // won't naturally decay on its own — reset the
                    // published rate to 0 immediately rather than
                    // leaving it stuck reporting its last pre-pause
                    // value.
                    encoded_frame_times.clear();
                    encoder_fps.store(0, Ordering::Relaxed);
                    sent_frame_times.clear();
                    sent_fps.store(0, Ordering::Relaxed);
                }
            }
            DestCmd::SubscriberCount(_) => {
                last_subscriber_change = Some(Instant::now());
                if paused && let Some(branch) = branch.as_ref() {
                    tracing::info!("stream {stream_id} has a subscriber again; resuming its encoder");
                    branch.set_paused(false, stream_id);
                    paused = false;
                    runtime.lock().unwrap().restart_silence_clock(Instant::now());
                    // Resuming after a pause means the first frame
                    // back out of the encoder must be a keyframe —
                    // nothing decodable was produced while paused.
                    idr.force(branch, &runtime);
                    destination::schedule_requested_repeats(&mut keyframe_repeats, &mut last_keyframe_burst, Instant::now());
                }
            }
            DestCmd::KeyframeRequest => {
                if !paused && last_subscriber_change.is_none_or(|t| t.elapsed() > Duration::from_secs(2)) {
                    pace.on_viewer_trouble(Instant::now());
                }
                if let Some(branch) = branch.as_ref() {
                    if paused {
                        // A subscribe implies at least one subscriber
                        // exists even if the paired `SubscriberCount`
                        // update hasn't arrived yet — don't leave the
                        // encoder paused (and the new subscriber with
                        // nothing to decode) waiting on message order.
                        tracing::info!("stream {stream_id} got a keyframe request while paused; resuming its encoder");
                        branch.set_paused(false, stream_id);
                        paused = false;
                        runtime.lock().unwrap().restart_silence_clock(Instant::now());
                    }
                    idr.force(branch, &runtime);
                    // A viewer asking for a keyframe means it lost one (an IDR
                    // is 100-300 datagrams and often arrives incomplete on a
                    // lossy link): two more at +300 ms / +1 s, rate-capped.
                    destination::schedule_requested_repeats(&mut keyframe_repeats, &mut last_keyframe_burst, Instant::now());
                }
            }
            DestCmd::SetBitrate(bitrate_kbps) => {
                if let Some(branch) = branch.as_ref() {
                    branch.set_bitrate_kbps(bitrate_kbps);
                    idr.squeezed = false;
                    runtime.lock().unwrap().set_bitrate(bitrate_kbps);
                    // A write restarts the VA rate control and `vaav1enc` codes an IDR at once, sized for the new
                    // bitrate: measure it like the pump's own restarts (task #139).
                    idr.params_changed();
                    idr.av1_reset_pending = idr.av1;
                }
            }
            DestCmd::ApplyParams { params, reply } => {
                let Some(old) = branch.take() else {
                    let _ = reply.send(Err("destination has no live encode branch".to_string()));
                    continue;
                };
                let id = branch::BranchId(next_branch_id);
                next_branch_id = next_branch_id.wrapping_add(1);
                // `Why the swap runs as its own task, awaited from this
                // loop's `select!` (#98):` the branch must be owned by
                // exactly one place, and that is still this pump (it holds
                // the swap's `JoinHandle`, and the branch comes back
                // through it). But awaiting the swap *inline* meant a `Stop`
                // arriving mid-swap sat unread for as long as the swap took
                // (construction up to 20 s, first IDR 5 s, old-branch
                // teardown up to 15 s). Now `Stop` is served at once, and
                // other commands are deferred, not lost. While the swap
                // runs this destination's already-encoded samples aren't
                // drained (its appsink is `drop=true`, so they are
                // discarded, not queued), and it reports `Rebuilding`.
                // Every *other* destination on this capture keeps sending
                // untouched, since each has its own pump.
                swapping = Some(PendingSwap::spawn(
                    &pipeline, &tee, &runtime, old, id, params, branch::SwapMode::Normal, Some(reply),
                ));
            }
            DestCmd::Stop { reply } => {
                let began = Instant::now();
                // `Why the relay is told BEFORE the branch is torn down
                // (#98):` the branch teardown (EOS drain, a hardware
                // encoder's `Null`) is the slow, occasionally stuck part,
                // and it used to run first, so viewers kept the tile of a
                // stream that was already over for as long as it took. The
                // relay does not need the branch gone to drop the stream.
                // The Motion stream goes first (the relay would stop it with the video stream anyway; an explicit stop leaves nothing
                // to chance if either message is lost).
                let _ = tokio::time::timeout(STOP_NOTIFY_TIMEOUT, crate::motion::ctl::finish(&motion, &client)).await;
                match tokio::time::timeout(STOP_NOTIFY_TIMEOUT, client.stop_stream(stream_id)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => tracing::warn!("error notifying relay that stream {stream_id} stopped: {e:#}"),
                    Err(_) => tracing::warn!("notifying the relay that stream {stream_id} stopped took longer than {STOP_NOTIFY_TIMEOUT:?}"),
                }
                let notified = began.elapsed();
                let mut result = Ok(());
                if let Some(swap) = swapping.take() {
                    // A swap is mid-flight and owns both branches: let it
                    // finish in the background and remove whatever it ends
                    // up holding, without making this stop wait for it.
                    if let Some(reply) = swap.reply {
                        let _ = reply.send(Err("the destination was stopped".to_string()));
                    }
                    let (pipeline, tee) = (pipeline.clone(), tee.clone());
                    tokio::spawn(async move {
                        let leftover = match swap.handle.await {
                            Ok(branch::SwapOutcome::Swapped(b)) | Ok(branch::SwapOutcome::KeptOld(b, _)) => Some(b),
                            Err(_) => None,
                        };
                        if let Some(b) = leftover {
                            let _ = branch::remove_branch_with(&pipeline, &tee, b, branch::RemoveBounds::FAST).await;
                        }
                    });
                } else if let Some(branch) = branch.take()
                    && let Err(e) = branch::remove_branch_with(&pipeline, &tee, branch, branch::RemoveBounds::FAST).await
                {
                    result = Err(format!("{e:#}"));
                }
                tracing::info!(
                    "stream {stream_id} stopped: relay notified in {} ms, branch removed {} ms later",
                    notified.as_millis(),
                    began.elapsed().saturating_sub(notified).as_millis()
                );
                let _ = reply.send(result);
                return;
            }
        }
    }
}

/// More encode-branch failures than this within [`BRANCH_FAILURE_WINDOW`] and the pump stops rebuilding
/// (task #137): a rebuilt encoder that dies at once is not helped by another one.
const MAX_BRANCH_FAILURES: usize = 4;
/// The AV1 branch of a destination failing this many times within [`BRANCH_FAILURE_WINDOW`] moves it to another
/// codec ([`fallback_codec`]) instead of rebuilding AV1 once more (task #139). Below [`MAX_BRANCH_FAILURES`], so
/// the fallback comes first.
const CODEC_FALLBACK_FAILURES: usize = 3;
/// The AV1 branch of a destination failing this many times within [`BRANCH_FAILURE_WINDOW`] gets a quality floor
/// ([`AV1_QP_FLOOR`]) before anything else changes. One: a rebuilt branch without it dies at its next big keyframe
/// (rig: 2-4 s later), and every death is a ~1 s freeze; with the floor kept for the whole share (also across settings
/// changes) the 150 s settings cycle went from 12 deaths (floor forgotten at each change, two deaths to relearn it) to one.
const AV1_FLOOR_FAILURES: usize = 1;
/// `min-qp` of the floor. Why 70: at 1080p 60 fps photographic detail it takes the keyframes from 935 kB to 414 kB (the
/// 972 kB buffer's limit was the problem), and AV1's quantizer index 70 is still a high-quality picture; 90 and 110 give 305
/// and 162 kB but start to cost visible sharpness on a still screen.
const AV1_QP_FLOOR_VALUE: u32 = 70;
/// An AV1 frame (key or delta) this share of the coded buffer or more, while no floor is set, is treated as a branch failure
/// that has not happened yet: the branch is rebuilt with the floor at once (2026-12-15). `Why:` the 75 % rate-control restart
/// ([`IdrControl::on_keyframe`]) is learned off as soon as one restart does not help (the live logs showed 990 kB keyframes in a
/// 972 kB buffer, and 970 kB deltas that no keyframe check sees), and then nothing but the floor, which came only after a death,
/// stood between a still picture and the overflow. 95: above the restart's 75 %, so the cheap bitrate write always gets its turn.
const AV1_FLOOR_NEAR_PERCENT: usize = 95;
/// Wait before the n-th rebuild of a failing encode branch within [`BRANCH_FAILURE_WINDOW`]: none for the first (the viewers wait),
/// then a second more each time. `Why:` a VA encoder that dies on start must not be restarted in a tight loop (GPU safety, the
/// 2026-12-15 session reset); with [`MAX_BRANCH_FAILURES`] the whole ladder is at most 6 s before the capture is declared lost.
fn branch_rebuild_backoff(failures_in_window: usize) -> Duration {
    Duration::from_secs(failures_in_window.saturating_sub(1) as u64)
}
/// `min-qp` the next VA AV1 branch is built with (0: none). Process-wide on purpose: the keyframes are big because of what
/// is on the shared screen, not because of one destination, and plumbing a per-destination field through every
/// `VideoParams` literal buys nothing. Set by the pump's failure arm, cleared by a new share (kept across settings changes: the content, not the setting, makes the keyframes big).
static AV1_QP_FLOOR: AtomicU32 = AtomicU32::new(0);

/// The codec a destination whose VA encoder keeps dying moves to: AV1 -> H.265 when this machine can encode it, else
/// H.264; H.265 -> H.264; H.264 has nowhere to go.
///
/// `Why H.265 is not the safe end:` its coded buffer is level-limited too (`Calculate codedbuf size` 1 053 240 B at
/// 1080p 120 fps, 1 575 480 B at 60 fps, rig; the keyframes of 1080p 120 fps Quality reached 760 kB-1 MB and the
/// branch died every 2 s, 29 deaths and 5 capture restarts in 50 s). `vah264enc` never failed in any rig run.
fn fallback_codec(from: VideoCodec, supported: &[VideoCodec]) -> Option<VideoCodec> {
    let ladder: &[VideoCodec] = match from {
        VideoCodec::Av1 => &[VideoCodec::H265, VideoCodec::H264],
        VideoCodec::H265 => &[VideoCodec::H264],
        VideoCodec::H264 => &[],
    };
    ladder.iter().copied().find(|c| supported.contains(c))
}
const BRANCH_FAILURE_WINDOW: Duration = Duration::from_secs(30);

/// How long [`destination_pump`]'s `Stop` waits for the relay to accept the
/// `StopStream` before moving on to the branch teardown regardless.
const STOP_NOTIFY_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a destination on air may hand no encoded frame to the network before [`Watchdog`] acts, per step.
/// Above the 3 s silence + 3 s stall + 5 s IDR deadline of the faster paths, which stay the first answer; this is the
/// net under them, so a swap that cannot finish, a branch that ended, a source that only resends: any stall ends.
const WATCHDOG_AFTER: Duration = Duration::from_secs(20);
/// Frames must keep flowing this long after a watchdog (or wedge-rebuild) step for it to count as recovered, i.e. for
/// the escalation counters to start again at the first step.
const WATCHDOG_HEALTHY: Duration = Duration::from_secs(10);

/// The destination pump's no-video ladder (row 148): rebuild the branch, then declare the capture lost (the session
/// restarts it), then fail the destination, each after another [`WATCHDOG_AFTER`] without a frame sent. The counter only
/// goes back to the first step after [`WATCHDOG_HEALTHY`] of real frames, so a restart that yields one IDR and then
/// nothing still climbs. Pure, so it is unit-tested with injected times.
struct Watchdog {
    base: Instant,
    steps: u32,
    stepped_at: Option<Instant>,
}

impl Watchdog {
    fn new(now: Instant) -> Self {
        Self { base: now, steps: 0, stepped_at: None }
    }

    /// An encoded frame went to the network.
    fn fed(&mut self, now: Instant) {
        self.base = now;
        if self.stepped_at.is_some_and(|t| now.saturating_duration_since(t) >= WATCHDOG_HEALTHY) {
            self.steps = 0;
            self.stepped_at = None;
        }
    }

    /// Not expected to send (paused, starting, the source is already lost): the clock does not run.
    fn idle(&mut self, now: Instant) {
        self.base = now;
    }

    /// The step to take now (0 rebuild, 1 restart the capture, 2 fail), if the silence has lasted [`WATCHDOG_AFTER`].
    /// Without a branch to rebuild (a swap in flight, a branch taken away) step 0 is skipped.
    fn due(&mut self, now: Instant, can_rebuild: bool) -> Option<u32> {
        if now.saturating_duration_since(self.base) < WATCHDOG_AFTER {
            return None;
        }
        if self.steps == 0 && !can_rebuild {
            self.steps = 1;
        }
        let step = self.steps;
        self.steps += 1;
        self.base = now;
        self.stepped_at = Some(now);
        Some(step)
    }
}

/// A branch swap running as its own task (see the pump's `ApplyParams` arm).
/// Both a user's settings change and the encoder-wedge recovery rebuild use
/// it; `reply` is the settings change's answer channel (`None` for a
/// recovery rebuild, which nobody is waiting on).
struct PendingSwap {
    handle: tokio::task::JoinHandle<branch::SwapOutcome>,
    reply: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
    recovery: bool,
}

impl PendingSwap {
    #[allow(clippy::too_many_arguments)]
    fn spawn(
        pipeline: &gst::Pipeline,
        tee: &gst::Element,
        runtime: &destination::SharedDestination,
        old: branch::EncodeBranch,
        id: branch::BranchId,
        params: destination::VideoParams,
        mode: branch::SwapMode,
        reply: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
    ) -> Self {
        Self::spawn_after(Duration::ZERO, pipeline, tee, runtime, old, id, params, mode, reply)
    }

    /// [`Self::spawn`] after `delay` (the rebuild backoff of a failing branch; the old branch is dead meanwhile).
    #[allow(clippy::too_many_arguments)]
    fn spawn_after(
        delay: Duration,
        pipeline: &gst::Pipeline,
        tee: &gst::Element,
        runtime: &destination::SharedDestination,
        old: branch::EncodeBranch,
        id: branch::BranchId,
        params: destination::VideoParams,
        mode: branch::SwapMode,
        reply: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
    ) -> Self {
        let (pipeline, tee, runtime) = (pipeline.clone(), tee.clone(), runtime.clone());
        let handle = tokio::spawn(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            branch::swap_to_new_branch_with(&pipeline, &tee, &runtime, old, id, params, mode).await
        });
        Self { handle, reply, recovery: mode != branch::SwapMode::Normal }
    }

    /// Awaits the swap. Cancel-safe in a `select!` (a `JoinHandle` is).
    async fn join(&mut self) -> Result<branch::SwapOutcome, tokio::task::JoinError> {
        (&mut self.handle).await
    }
}

fn handle_bus_message(msg: &gst::Message, errors: &CaptureErrors) {
    match msg.view() {
        gst::MessageView::Error(err) => {
            let path = msg.src().map(|s| s.path_string().to_string()).unwrap_or_else(|| "unknown".into());
            let detail = err.debug().map(|d| d.to_string()).unwrap_or_default();
            // `detail` (the debug string) can carry device names and paths: used below, never logged.
            tracing::error!("capture pipeline error from {path}: {}", err.error());
            let text = format!(
                "{}: {}",
                msg.src().map(|s| s.name().to_string()).unwrap_or_else(|| "unknown".into()),
                err.error()
            );
            errors.record(text.clone());
            if !errors.is_stopping() && is_source_side_error(&path, &format!("{} {detail}", err.error())) {
                tracing::warn!("capture source lost ({text}); the session will restart the capture");
                errors.mark_lost(text);
            }
        }
        gst::MessageView::Eos(_) => {
            if errors.is_stopping() {
                tracing::info!("capture pipeline reached EOS");
                errors.eos.notify_one();
            } else {
                // Not acted on: a dynamic branch's own EOS must never be read
                // as the source ending. A source that really ended goes
                // silent, which the silence watchdog diagnoses.
                tracing::warn!("capture pipeline reached EOS without being asked to");
            }
        }
        gst::MessageView::Warning(w) => {
            let path = msg.src().map(|s| s.path_string().to_string()).unwrap_or_else(|| "unknown".into());
            tracing::warn!("capture pipeline warning from {path}: {}", w.error());
        }
        _ => {}
    }
}

/// Encrypts, fragments, and sends one encoded access unit as media
/// datagrams, per protocol-spec §5/§6: PTS-prefixed AEAD encryption via
/// `net::encrypt_frame` (nonce drawn from the connection's single shared
/// [`crate::net::NonceSequence`]), then split via
/// `fragment::fragment_frame_with_flags` using the frame's nonce counter as
/// `frame_id` — the receiver reconstructs the same nonce from
/// `(conn_id, frame_id)`, so these must match.
///
/// `wire_pts_us` must already have been through
/// [`destination::DestinationRuntime`]'s monotonic clamp — this function
/// deliberately takes a finished wire PTS rather than a raw buffer PTS, so
/// there is exactly one place in this file where a timestamp can reach the
/// wire and exactly one place the invariant can be broken.
fn send_media_payload(
    client: &ScreenshareClient,
    stream_id: u8,
    payload: &[u8],
    wire_pts_us: u64,
    keyframe: bool,
    stalled: bool,
) -> Result<()> {
    prepare_media_payload(client, stream_id, payload, wire_pts_us, keyframe, stalled)?.send_now()
}

/// A frame already encrypted and cut into datagrams (nonce drawn, so the order
/// of preparation is the order of `frame_id`s), not yet on the wire. Split from
/// the send so a large frame can be paced ([`PreparedMedia::send`]) without
/// holding a mapped GStreamer buffer across an `await`.
struct PreparedMedia {
    connection: quinn::Connection,
    datagrams: Vec<bytes::Bytes>,
    keyframe: bool,
    wire_pts_us: u64,
}

/// Datagram count from which a frame is paced (about 28 KB at 1.2 kB per
/// datagram); smaller frames go out at once, pacing them gains nothing.
const PACE_MIN_DATAGRAMS: usize = 24;
/// Least time a keyframe's datagrams are spread over (see [`pace_plan`]).
const PACE_MAX_WINDOW: Duration = Duration::from_millis(60);
/// Longest any frame is spread over: the pump is held that long and the
/// capture drops frames meanwhile, and `Stop` waits behind it.
const PACE_MAX_RATE_WINDOW: Duration = Duration::from_millis(600);
/// Pacing rate as a multiple of the configured bitrate (#102: 2.5): the starting and the lowest value of
/// [`destination::PacePolicy`], which raises it while the path stays clean.
const PACE_RATE_FACTOR: f64 = 2.5;
/// Gap between two paced chunks.
const PACE_STEP: Duration = Duration::from_millis(2);

/// How to spread a frame of `count` datagrams / `bytes`: `Some((per_chunk, gap))`,
/// or `None` to send them back to back.
///
/// `Why (#86's lab):` quinn lets a ~256-packet burst out at once; a shallow
/// bottleneck queue (50 ms at 8 Mbit/s) drops the tail of an IDR sent that way
/// every time, and an IDR missing a fragment is not decodable at all. Spreading
/// it over ~60 ms took 8 Mbit/s on a 50 ms queue from 0 to 58 decodable fps
/// (BBR). That window is capped at four frame periods (60 fps: 60 ms, 240 fps:
/// 16 ms).
///
/// `Why by rate too (#102):` a fixed 60 ms is 130 Mbit/s for the 1 MB IDR a VA
/// encoder emits under motion at 8.3 Mbit/s (field case: 40 Mbit/s uplink, the
/// IDR never arrived whole). The window is therefore at least the time `bytes`
/// take at 2.5x the destination's configured bitrate, up to
/// [`PACE_MAX_RATE_WINDOW`]; a delta frame is paced only when that time is over
/// two frame periods, i.e. it is >5x the average frame (the 1.9 MB delta frame
/// after a calm screen starts moving), so ordinary deltas still go out at once.
/// The keyframe is merely delayed (~0.4 s for 1 MB at 8.3 Mbit/s), which a screen
/// share tolerates; a lost one costs a 1.5 s recovery round.
///
/// `factor` is [`destination::PacePolicy::factor`]: 2.5 until the path has proven clean, then up to
/// 4 (row 129: the window is the freeze the viewer sees on every keyframe, 119 ms for 372 kB at 10 Mbit/s
/// and 2.5x, ~75 ms at 4x; the cap was 12 until task #137, see [`destination::PacePolicy::MAX`]). The 60 ms floor
/// shrinks with it.
fn pace_plan(count: usize, bytes: usize, keyframe: bool, framerate: u32, bitrate_kbps: u32, factor: f64) -> Option<(usize, Duration)> {
    if count < PACE_MIN_DATAGRAMS {
        return None;
    }
    let frame_period = Duration::from_micros(1_000_000 / u64::from(framerate.clamp(MIN_FRAMERATE, MAX_FRAMERATE)));
    // bytes * 8 bit / (factor * kbps * 1000 bit/s), in microseconds.
    let by_rate = Duration::from_micros((bytes as f64 * 8000.0 / (factor * f64::from(bitrate_kbps.max(1)))) as u64);
    let window = if keyframe {
        // The floor (#86's 60 ms) is a *rate* assumption too: it shrinks in step with a raised factor.
        PACE_MAX_WINDOW.min(frame_period * 4).mul_f64(PACE_RATE_FACTOR / factor.max(PACE_RATE_FACTOR)).max(by_rate)
    } else if by_rate > frame_period * 2 {
        by_rate
    } else {
        return None;
    };
    let steps = (window.min(PACE_MAX_RATE_WINDOW).as_micros() / PACE_STEP.as_micros()).max(1) as usize;
    if steps < 2 {
        return None;
    }
    Some((count.div_ceil(steps), PACE_STEP))
}

/// quinn's default `datagram_send_buffer_size`, which the client does not change: what is free of it
/// tells how much of a frame still waits in quinn after [`PreparedMedia::send`] returned.
const QUINN_DATAGRAM_BUFFER: usize = 1024 * 1024;

/// How often the sender's timing report is due.
const SEND_TIMING_EVERY: Duration = Duration::from_secs(10);
/// The frames right behind a keyframe that are told apart in that report.
const SEND_TIMING_AFTER_KEY: u32 = 3;

/// One frame through the pump, for [`SendTiming`].
#[derive(Debug, Clone, Copy)]
struct SentFrame {
    /// Pulled off the encoder's appsink.
    pulled: Instant,
    /// `PreparedMedia::send` returned.
    sent: Instant,
    capture_pts_us: u64,
    wire_pts_us: u64,
    keyframe: bool,
    bytes: usize,
    /// Bytes still in quinn's datagram queue right after the send.
    queued: usize,
}

/// The sender's half of the timing report (row 133; the viewer's is `decode/timing.rs`, which says
/// why these exist): one `video timing` line per [`SEND_TIMING_EVERY`] with the settings actually in
/// use, how evenly frames leave the encoder, how much later a keyframe does than a delta (`enc_late`:
/// pulled time minus capture PTS above the window's minimum, so an IDR's extra encode time and any
/// queue behind it), the size of the frames behind a keyframe (a starved encoder shows there), how
/// long the pump held and what the path did.
#[derive(Debug, Default)]
struct SendTiming {
    frames: Vec<SentFrame>,
    last_report: Option<Instant>,
    since_key: u32,
    last_pulled: Option<Instant>,
    last_pts_us: Option<u64>,
    last_key_pulled: Option<Instant>,
    last_path: (u64, u64, u64),
}

impl SendTiming {
    fn note(&mut self, frame: SentFrame) {
        if self.frames.len() < 4096 {
            self.frames.push(frame);
        }
    }

    fn report(
        &mut self,
        now: Instant,
        params: &destination::VideoParams,
        factor: f64,
        stats: impl FnOnce() -> quinn::ConnectionStats,
    ) -> Option<String> {
        let window = now.saturating_duration_since(*self.last_report.get_or_insert(now));
        if window < SEND_TIMING_EVERY {
            return None;
        }
        self.last_report = Some(now);
        let frames = std::mem::take(&mut self.frames);
        let first = frames.first()?;
        let stats = stats();
        use crate::decode::timing::Spread;
        let ms = |from: Instant, to: Instant| to.saturating_duration_since(from).as_secs_f64() * 1000.0;
        let behind = |f: &SentFrame| ms(first.pulled, f.pulled) - f.capture_pts_us as f64 / 1000.0;
        let floor = frames.iter().map(behind).fold(f64::INFINITY, f64::min);

        let [mut late_key, mut late_after, mut late_other] = [(); 3].map(|()| Spread::default());
        let [mut size_key, mut size_after, mut size_other] = [(); 3].map(|()| Spread::default());
        let [mut gap_key, mut gap_after, mut gap_other] = [(); 3].map(|()| Spread::default());
        let (mut pts_gap, mut key_interval, mut hold_key, mut hold_delta) =
            (Spread::default(), Spread::default(), Spread::default(), Spread::default());
        let mut queued_max = 0usize;
        for f in &frames {
            let (late, size, gap) = if f.keyframe {
                self.since_key = 0;
                (&mut late_key, &mut size_key, &mut gap_key)
            } else {
                self.since_key = self.since_key.saturating_add(1);
                if self.since_key <= SEND_TIMING_AFTER_KEY {
                    (&mut late_after, &mut size_after, &mut gap_after)
                } else {
                    (&mut late_other, &mut size_other, &mut gap_other)
                }
            };
            late.add(behind(f) - floor);
            size.add(f.bytes as f64 / 1000.0);
            if let Some(prev) = self.last_pulled.replace(f.pulled) {
                gap.add(ms(prev, f.pulled));
            }
            if let Some(prev) = self.last_pts_us.replace(f.capture_pts_us) {
                pts_gap.add(f.capture_pts_us.saturating_sub(prev) as f64 / 1000.0);
            }
            if f.keyframe {
                if let Some(prev) = self.last_key_pulled.replace(f.pulled) {
                    key_interval.add(ms(prev, f.pulled));
                }
                hold_key.add(ms(f.pulled, f.sent));
            } else {
                hold_delta.add(ms(f.pulled, f.sent));
            }
            queued_max = queued_max.max(f.queued);
        }
        let unix_now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs_f64() * 1e6;
        let pts_unix_floor = frames
            .iter()
            .map(|f| unix_now - now.saturating_duration_since(f.pulled).as_secs_f64() * 1e6 - f.wire_pts_us as f64)
            .fold(f64::INFINITY, f64::min);
        let path = (stats.path.sent_packets, stats.path.lost_packets, stats.path.congestion_events);
        let (sent, lost, congestion) = (
            path.0.saturating_sub(self.last_path.0),
            path.1.saturating_sub(self.last_path.1),
            path.2.saturating_sub(self.last_path.2),
        );
        self.last_path = path;
        Some(format!(
            "win_s={:.1} codec={:?} fps={} kbps={} gop_ms={} quality={:?} frames={} keyframes={} key_interval_ms={} key_kB={} after_key_kB={} delta_kB={} \
             pts_gap_ms={} enc_gap_ms[key={} after={} other={}] enc_late_ms[key={} after={} other={}] pump_hold_ms[key={} delta={}] \
             pace={factor:.1}x quinn_queue_max_kB={} rtt_ms={} cwnd_kB={} sent={sent} lost={lost} congestion={congestion} pts_unix_floor_us={pts_unix_floor:.0}",
            window.as_secs_f64(),
            params.codec,
            params.framerate,
            params.bitrate_kbps,
            params.gop_millis,
            params.quality_level,
            frames.len(),
            size_key.count(),
            key_interval.three(),
            size_key.three(),
            size_after.three(),
            size_other.three(),
            pts_gap.three(),
            gap_key.three(),
            gap_after.three(),
            gap_other.three(),
            late_key.three(),
            late_after.three(),
            late_other.three(),
            hold_key.three(),
            hold_delta.three(),
            queued_max / 1000,
            stats.path.rtt.as_millis(),
            stats.path.cwnd / 1000,
        ))
    }
}

impl PreparedMedia {
    fn send_now(self) -> Result<()> {
        for datagram in self.datagrams {
            self.connection
                .send_datagram(datagram)
                .map_err(|e| anyhow!("failed to send media datagram: {e}"))?;
        }
        Ok(())
    }

    fn bytes(&self) -> usize {
        self.datagrams.iter().map(bytes::Bytes::len).sum()
    }

    /// Sends the frame, spread out if [`pace_plan`] says so.
    async fn send(self, framerate: u32, bitrate_kbps: u32, factor: f64) -> Result<()> {
        let plan = pace_plan(self.datagrams.len(), self.bytes(), self.keyframe, framerate, bitrate_kbps, factor);
        if self.keyframe && self.datagrams.len() >= PACE_MIN_DATAGRAMS {
            // debug, not info: with a struggling viewer this is ~10 lines a second and would roll the log file over
            // within minutes (superdoc/features/log-file.md).
            tracing::debug!(
                "sending a keyframe of {} datagrams (~{} kB), {}",
                self.datagrams.len(),
                self.bytes() / 1000,
                plan.map_or("unpaced".to_string(), |(per_chunk, gap)| format!(
                    "paced over ~{} ms at {factor:.1}x the bitrate",
                    (self.datagrams.len().div_ceil(per_chunk) as u128 * gap.as_millis())
                ))
            );
        }
        let Some((per_chunk, gap)) = plan else {
            return self.send_now();
        };
        // Deadlines from one start instant, not a `sleep(gap)` per chunk: every sleep overshoots by
        // ~0.9 ms (timer slack), which made a 2 ms step take 2.9 ms and a "119 ms" keyframe 173 ms.
        let start = tokio::time::Instant::now();
        for (i, chunk) in self.datagrams.chunks(per_chunk).enumerate() {
            if i > 0 {
                tokio::time::sleep_until(start + gap * i as u32).await;
            }
            for datagram in chunk {
                self.connection
                    .send_datagram(datagram.clone())
                    .map_err(|e| anyhow!("failed to send media datagram: {e}"))?;
            }
        }
        Ok(())
    }
}

fn prepare_media_payload(
    client: &ScreenshareClient,
    stream_id: u8,
    payload: &[u8],
    wire_pts_us: u64,
    keyframe: bool,
    stalled: bool,
) -> Result<PreparedMedia> {
    let nonce_seq = client.nonce_sequence();
    let (nonce, counter) = nonce_seq
        .next_nonce(stream_id)
        .map_err(|e| anyhow!("{e}"))
        .context("cannot send another frame")?;

    let room_key = client.room_key();
    let ciphertext =
        encrypt_frame(&room_key, stream_id, nonce, wire_pts_us, payload).context("failed to encrypt frame")?;

    let connection = client.connection();
    let max_datagram_size = connection
        .max_datagram_size()
        .ok_or_else(|| anyhow!("peer does not support QUIC datagrams"))?;

    // `Why:` the `stalled` bit rides the media header's cleartext `flags`
    // byte, which is **outside** the AEAD's AAD (`net.rs`'s `aead_encrypt`
    // authenticates only `[version, stream_id]`, because the relay must be
    // able to read and route the header without the room key — spec §6.2). It
    // is therefore advisory only: a UI hint for the viewer's
    // "waiting for capture…" placeholder, nothing more. Never let it drive
    // teardown, (un)subscribe, or any other decision with a security or
    // protocol consequence — see `protocol::MEDIA_FLAG_STALLED`. Note what
    // keeps that safe: a stalled destination keeps sending *real,
    // authenticated* frames and never sends `StopStream`, so the viewer's
    // actual media state never depends on this bit being truthful.
    let mut flags = 0u8;
    if keyframe {
        flags |= crate::protocol::MEDIA_FLAG_KEYFRAME;
    }
    if stalled {
        flags |= crate::protocol::MEDIA_FLAG_STALLED;
    }

    let datagrams =
        fragment_frame_with_flags(client.conn_id(), stream_id, counter, flags, &ciphertext, max_datagram_size)
            .context("failed to fragment encrypted frame")?;

    // Spec §6.6: keep the datagrams (refcounted, no copy) so a NACK for a fragment the relay never
    // got can be answered. Recorded before sending: the request can only arrive after the send.
    let datagrams: Vec<bytes::Bytes> = datagrams.into_iter().map(bytes::Bytes::from).collect();
    client.send_ring().record(stream_id, counter, &datagrams);

    Ok(PreparedMedia { connection, datagrams, keyframe, wire_pts_us })
}

/// Takes one encoded access unit off the appsink, maps it onto this
/// destination's wire clock, records it in the [`destination::DestinationRuntime`]
/// (caching IDRs for the stall protocol and driving the first-IDR
/// `Starting`/`Stalled` → `Live` transitions), and sends it.
/// Width and height from an encoded sample's caps.
fn encoded_dimensions(sample: &gst::Sample) -> Option<(u32, u32)> {
    let caps = sample.caps()?;
    let s = caps.structure(0)?;
    Some((u32::try_from(s.get::<i32>("width").ok()?).ok()?, u32::try_from(s.get::<i32>("height").ok()?).ok()?))
}

fn send_encoded_sample(
    client: &ScreenshareClient,
    stream_id: u8,
    sample: &gst::Sample,
    start: Instant,
    runtime: &destination::SharedDestination,
    motion: &crate::motion::MotionDest,
) -> Result<PreparedMedia> {
    let buffer = sample.buffer().ok_or_else(|| anyhow!("sample had no buffer"))?;

    // Presentation timestamp in microseconds, per protocol-spec §6.1's
    // 8-byte PTS prefix. `do-timestamp=true` on pipewiresrc gives buffers a
    // pipeline running-time PTS; fall back to wall-clock-since-start on the
    // rare buffer that arrives without one rather than dropping the frame.
    let buffer_pts_us = buffer
        .pts()
        .map(|t| t.useconds())
        .unwrap_or_else(|| start.elapsed().as_micros() as u64);

    let keyframe = !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT);

    let map = buffer.map_readable().context("failed to map encoded H.264 access unit")?;
    let payload = map.as_slice();

    let (wire_pts_us, stalled) = {
        let mut runtime = runtime.lock().unwrap();
        // Note the frame *before* reading `is_stalled`: a real frame arriving
        // is precisely what ends a stall, so a frame that itself ends the
        // stall must not still carry the advisory "stalled" bit.
        runtime.note_encoded_frame(keyframe, payload, Instant::now());
        (runtime.wire_pts_from_buffer(buffer_pts_us), runtime.is_stalled())
    };
    // Motion data pairs frames by what the pump stamps here (`wire_pts_from_buffer` is stateful: exactly one call per access unit).
    motion.note_stamped(buffer_pts_us, wire_pts_us);

    prepare_media_payload(client, stream_id, payload, wire_pts_us, keyframe, stalled)
}

/// The stall protocol's send half: while a destination is
/// [`destination::DestinationState::Stalled`], re-send its cached IDR at
/// [`destination::STALL_RESEND_INTERVAL`], freshly re-encrypted (new nonce,
/// per protocol §5 — a nonce is never reused, not even for identical bytes)
/// and with a wire PTS that keeps advancing in real time.
///
/// `Why re-send at all, instead of just going quiet:` going quiet is
/// indistinguishable from a crashed sender. Re-sending a decodable IDR keeps
/// the viewer's decoder fed and its stream subscription alive, keeps
/// `decode.rs`'s no-frames-in-3s backstop from firing, and — because the PTS
/// keeps advancing on the destination's own unbroken clock — makes the outage
/// render as a stretch of very low framerate rather than a discontinuity the
/// viewer's pacer has to hard-reset through. Nothing is torn down: no
/// `StopStream` is sent, so the viewer never sees a disconnect/resubscribe.
fn send_stall_keepalive(client: &ScreenshareClient, stream_id: u8, runtime: &destination::SharedDestination) {
    let now = Instant::now();
    let Some((payload, wire_pts_us)) = ({
        let mut runtime = runtime.lock().unwrap();
        runtime.stall_resend_due(now).map(|idr| {
            let pts = runtime.wire_pts_from_epoch(now);
            (idr, pts)
        })
    }) else {
        return;
    };

    if let Err(e) = send_media_payload(client, stream_id, &payload, wire_pts_us, true, true) {
        tracing::warn!("stream {stream_id}: failed to re-send the cached IDR while stalled: {e:#}");
    }
}

// ---------------------------------------------------------------------
// Per-destination lifecycle: state machine, wire-PTS continuity, stall
// protocol, and the three-tier change model
// ---------------------------------------------------------------------

/// Everything that is genuinely *per outgoing destination* rather than per
/// capture pipeline: the [`DestinationState`] machine, the monotonic wire-PTS
/// invariant that survives a capture restart, the cached-IDR stall protocol,
/// and the pure functions classifying a settings change into one of the
/// plan doc's three tiers.
///
/// Deliberately free of GStreamer types (only [`EncoderBackend`] leaks in,
/// and that's a plain enum): everything here is ordinary Rust state that can
/// be unit-tested against injected `Instant`s with no pipeline, no portal, and
/// no clock of its own. The GStreamer half — building/swapping/removing the
/// branch this state describes — lives in [`branch`], and the two are joined
/// by [`branch::swap_to_new_branch`]/[`branch::rebuild_after_source_restart`].
///
/// See `superdoc/architecture/session-model.md`'s "Per-destination lifecycle"
/// section and `superdoc/brainstorm/ui-redesign-multiroom-streaming.md`.
pub mod destination {
    use super::*;

    /// How often a `Stalled` destination re-sends its cached IDR (~2fps, per
    /// the plan doc). Slow enough to cost almost nothing while a capture is
    /// down, frequent enough that the viewer's decoder keeps receiving
    /// decodable frames and never times its stream out.
    pub const STALL_RESEND_INTERVAL: Duration = Duration::from_millis(500);

    /// How long a `Live` destination's branch may go without producing an
    /// access unit before it counts as stalled (see
    /// [`DestinationRuntime::stall_if_silent`]). Floored at three frame
    /// periods so a deliberately low framerate is never mistaken for silence.
    pub fn silence_threshold(framerate: u32) -> Duration {
        let three_frames = Duration::from_millis(3000 / u64::from(framerate.max(1)));
        three_frames.max(Duration::from_secs(3))
    }

    /// When, after a branch swap / recovery rebuild / new destination, the two
    /// extra keyframes go out (#97). `Why:` the swap's one forced IDR is a
    /// handful of datagrams; on a lossy link it is often lost, and the viewer
    /// then waits for the next GOP boundary (2 s by default) with a frozen
    /// picture. Two more, at +300 ms and +1 s, cost two keyframes and make
    /// "all three lost" rare.
    pub const KEYFRAME_REPEAT_OFFSETS: [Duration; 2] = [Duration::from_millis(300), Duration::from_millis(1000)];

    /// How fast a keyframe is paced out, as a multiple of the destination's bitrate (row 129).
    ///
    /// `Why adaptive:` the pacing window *is* the hitch the viewer sees on every keyframe (the pump holds
    /// the following frames behind a paced IDR, and the viewer cannot show the IDR's picture before its last
    /// fragment arrives): a 372 kB IDR at 2.5 x 10 Mbit/s is a 119 ms freeze, once per keyframe interval
    /// (4 times a second at 250 ms). A fixed faster rate removes it but is wrong on a tight link (rig:
    /// 14 Mbit/s with a 50 ms queue, 8x pacing: 22x the drops and 111 abandoned frames; 2.5x: 326 drops,
    /// 2 abandoned). So the rate starts at the safe 2.5x and grows 1.5x per clean big keyframe up to
    /// [`PacePolicy::MAX`], and falls back (halves, then holds for 10 s) when the relay forwarded
    /// retransmit requests for what we sent (`SendRing::resent` moved by more than a few fragments: our
    /// burst overflowed a queue, or the path is lossy) or a viewer that was not just joining asked for a
    /// keyframe. Only while the relay speaks NACK: without it a lost fragment is never repaired and
    /// nothing would tell us.
    #[derive(Debug, Clone)]
    pub struct PacePolicy {
        factor: f64,
        hold_until: Option<Instant>,
        resent_seen: u64,
        /// `SSS_PACE_MULT`: a fixed factor, no adaptation (A/B measurements, field rollback).
        pinned: Option<f64>,
    }

    impl PacePolicy {
        /// Starting and lowest factor: #102's 2.5 x bitrate.
        pub const BASE: f64 = super::PACE_RATE_FACTOR;
        /// Fastest factor: 4x. It was 12 (a 372 kB IDR at 10 Mbit/s in 25 ms, close to unpaced) until task #137.
        ///
        /// `Why 4:` on the user's line (37-38 Mbit/s up, row 133) anything above ~3.7x of a 10 Mbit/s stream buys
        /// nothing, and above that it overflows the modem's queue: rig behind `udpproxy` at 38 Mbit/s up, AV1
        /// 120 fps 25.7 Mbit/s, ~500 kB keyframes, 70 s, same build, only `SSS_PACE_MULT` differing: pinned 2.5x
        /// 0 keyframes never completed, 4x 1, 12x **27** (adaptive up to 12x: 9, each one right after the policy
        /// had climbed back to 6-12x: it can only learn the limit by losing a keyframe, and re-learns every
        /// hold period). The playout buffer (row 136) now absorbs the longer window (500 kB at 4x of
        /// 25.7 Mbit/s = ~39 ms instead of 12 ms), which is what made the 12x window worth having.
        pub const MAX: f64 = 4.0;
        /// Growth per clean big keyframe.
        pub const GROWTH: f64 = 1.5;
        /// After a back-off the factor stays put this long.
        pub const HOLD: Duration = Duration::from_secs(10);
        /// Only a keyframe at least this big (about 120 kB) says anything about a burst: a small one
        /// fits any queue.
        pub const EVIDENCE_DATAGRAMS: usize = 100;

        /// Resent fragments since the last keyframe that count as "the burst lost something": at least
        /// 4 and 1 % of the keyframe (random loss of 0.4 % alone does not trip it).
        pub fn loss_threshold(datagrams: usize) -> u64 {
            (datagrams as u64 / 100).max(4)
        }

        pub fn new(pinned: Option<f64>, resent_now: u64) -> Self {
            Self { factor: Self::BASE, hold_until: None, resent_seen: resent_now, pinned }
        }

        /// The factor from `SSS_PACE_MULT`, if set.
        pub fn pinned_from_env() -> Option<f64> {
            std::env::var("SSS_PACE_MULT").ok().and_then(|v| v.parse::<f64>().ok()).filter(|f| *f > 0.0)
        }

        pub fn factor(&self) -> f64 {
            self.pinned.unwrap_or(self.factor)
        }

        /// A keyframe of `datagrams` is about to be sent; `resent_now` is `SendRing::resent`. Returns
        /// the new factor when it changed.
        pub fn on_keyframe(&mut self, now: Instant, resent_now: u64, datagrams: usize, nack_active: bool) -> Option<f64> {
            let lost = resent_now.saturating_sub(self.resent_seen);
            self.resent_seen = resent_now;
            let before = self.factor;
            if !nack_active {
                self.factor = Self::BASE;
            } else if lost >= Self::loss_threshold(datagrams) {
                self.back_off(now);
            } else if datagrams >= Self::EVIDENCE_DATAGRAMS && self.hold_until.is_none_or(|t| now >= t) {
                self.factor = (self.factor * Self::GROWTH).min(Self::MAX);
            }
            (self.factor != before && self.pinned.is_none()).then_some(self.factor)
        }

        /// A viewer that was not just joining asked for a keyframe: it lost one.
        pub fn on_viewer_trouble(&mut self, now: Instant) {
            self.back_off(now);
        }

        fn back_off(&mut self, now: Instant) {
            self.factor = (self.factor / 2.0).max(Self::BASE);
            self.hold_until = Some(now + Self::HOLD);
        }
    }

    /// The instants of the repeat keyframes for an event at `now`.
    pub fn keyframe_repeat_schedule(now: Instant) -> [Instant; 2] {
        KEYFRAME_REPEAT_OFFSETS.map(|offset| now + offset)
    }

    /// Least time between two repeat bursts that were *asked for* by a viewer
    /// (a relay-forwarded keyframe request, a resume from pause). Each repeat
    /// is a whole IDR (100-300 datagrams), so a viewer that keeps asking, or
    /// several viewers asking at once, must not turn recovery into a flood on
    /// an already lossy or congested uplink. A swap or recovery rebuild always
    /// gets its burst.
    pub const KEYFRAME_BURST_MIN_GAP: Duration = Duration::from_secs(2);

    /// Schedules the repeat keyframes for a viewer-requested IDR at `now`
    /// unless a burst started less than [`KEYFRAME_BURST_MIN_GAP`] ago; returns
    /// whether it did. `pending` is replaced, not extended: a second request
    /// inside a burst's lifetime is served by the burst already under way.
    pub fn schedule_requested_repeats(pending: &mut VecDeque<Instant>, last_burst: &mut Option<Instant>, now: Instant) -> bool {
        if last_burst.is_some_and(|t| now.saturating_duration_since(t) < KEYFRAME_BURST_MIN_GAP) {
            return false;
        }
        *pending = keyframe_repeat_schedule(now).into_iter().collect();
        *last_burst = Some(now);
        true
    }

    /// A destination counts as an encoder wedge (frames reach the branch, none
    /// come out) once it has been `Stalled` this long, i.e. after about twice
    /// [`silence_threshold`]'s 3 s of silence: 6 s without an encoded frame.
    pub const WEDGE_REBUILD_AFTER_STALLED: Duration = Duration::from_secs(3);
    /// A stalled branch that is offered no frames at all (the source delivers
    /// nothing) is declared a lost source this long into the stall (5 s of
    /// silence). The bus error path usually gets there first and faster.
    pub const SOURCE_LOST_AFTER_STALLED: Duration = Duration::from_secs(2);
    /// Branch rebuilds tried for a wedged encoder before the destination is
    /// marked Failed (and offers the one-click retry).
    pub const MAX_WEDGE_REBUILDS: u32 = 3;

    /// Wait before wedge rebuild number `done + 1` (so the first is at once).
    pub fn wedge_rebuild_backoff(done: u32) -> Duration {
        match done {
            0 => Duration::ZERO,
            1 => Duration::from_secs(5),
            _ => Duration::from_secs(15),
        }
    }

    /// What a stalled destination's pump should do next ([`stall_verdict`]).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum StallVerdict {
        /// Nothing yet: keep re-sending the cached IDR.
        Wait,
        /// The source is alive and the encoder is not: rebuild the branch.
        RebuildBranch,
        /// No frames reach the branch: the capture source is dead; the
        /// session restarts the capture.
        SourceDead,
        /// Rebuilding did not help [`MAX_WEDGE_REBUILDS`] times: fail the
        /// destination.
        GiveUp,
    }

    /// The silence diagnosis (#99), pure so it is testable with injected
    /// times. `offered_recently` is how many frames reached the branch over
    /// the last ~2 s (`None` while the window is too short to know);
    /// `since_last_rebuild` is `None` before the first rebuild.
    ///
    /// `Why offered-vs-encoded tells source from encoder apart:` the branch
    /// counts frames at its entry, before the encoder. Frames arriving while
    /// nothing comes out means the encoder (or its driver) is stuck and only
    /// a new branch helps; no frames arriving means nothing a branch rebuild
    /// can change.
    pub fn stall_verdict(
        stalled_for: Duration,
        offered_recently: Option<u64>,
        rebuilds_done: u32,
        since_last_rebuild: Option<Duration>,
    ) -> StallVerdict {
        match offered_recently {
            None => StallVerdict::Wait,
            Some(0) if stalled_for >= SOURCE_LOST_AFTER_STALLED => StallVerdict::SourceDead,
            Some(0) => StallVerdict::Wait,
            Some(_) if stalled_for < WEDGE_REBUILD_AFTER_STALLED => StallVerdict::Wait,
            Some(_) if rebuilds_done >= MAX_WEDGE_REBUILDS => {
                // Give the last rebuild its own chance to start producing.
                if since_last_rebuild.is_none_or(|d| d >= Duration::from_secs(10)) { StallVerdict::GiveUp } else { StallVerdict::Wait }
            }
            Some(_) if since_last_rebuild.is_none_or(|d| d >= wedge_rebuild_backoff(rebuilds_done)) => StallVerdict::RebuildBranch,
            Some(_) => StallVerdict::Wait,
        }
    }

    /// What the pump does when [`stall_verdict`] says [`StallVerdict::GiveUp`]
    /// (#115): `true` = declare the capture source lost (the session restarts
    /// the capture, bounded by its own schedule), `false` = fail the
    /// destination. Only a source whose silence means loss (the portal; not
    /// Windows) and that has not been declared lost yet gets the restart.
    ///
    /// `Why a restart before failing:` a stock xdpw that survives an output
    /// mode change can keep its stream "alive" but dead while `pipewiresrc`'s
    /// keepalive resends the last buffer, so the branch counts frames as
    /// offered and the verdict is "encoder wedge" for ever (3 fresh branches,
    /// then `Failed`, share dead until the user stops and shares again). A new
    /// portal session is what actually recovers it.
    pub fn give_up_restarts_capture(silence_is_loss: bool, already_declared_lost: bool) -> bool {
        silence_is_loss && !already_declared_lost
    }

    /// Why a destination is in [`DestinationState::Stalled`]. Only ever a
    /// *capture-source-level* cause: per the plan doc's three-tier model,
    /// nothing a single destination can ask for on its own is allowed to reach
    /// this state (see [`ChangeTier`]).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum StallReason {
        /// The user switched which monitor/window is captured, or raised a
        /// destination's fps requirement above the source's current rate — a
        /// deliberate, expected restart of the shared capture source.
        SourceChanged,
        /// The capture source died on its own (portal session revoked, device
        /// unplugged, pipeline error) and is being brought back.
        SourceLost,
    }

    /// Lifecycle of one outgoing destination. Exactly one variant —
    /// [`DestinationState::Stalled`] — is visible to the viewer; every other
    /// transition is designed to be invisible (see the plan doc's three-tier
    /// change model, and [`ChangeTier`] below).
    #[derive(Debug, Clone, PartialEq)]
    pub enum DestinationState {
        /// The branch has been built but hasn't emitted its first IDR yet, so
        /// nothing decodable has reached the viewer. Entered exactly once, at
        /// destination creation.
        Starting,
        /// Producing frames normally.
        Live,
        /// A branch swap is in flight (new resolution/fps/encoder backend for
        /// *this* destination only). The **old** branch is still authoritative
        /// and still sending, so this is invisible to the viewer — it exists
        /// so the UI can show "applying…" and so a swap that never completes
        /// is diagnosable. Never becomes `Stalled`: a failed swap keeps the
        /// old branch (see [`branch::SwapOutcome`]).
        Rebuilding { since: Instant },
        /// The shared capture source is down. The only viewer-visible state.
        /// While here the stream is *never* torn down (no `StopStream`); the
        /// last cached IDR is re-sent at [`STALL_RESEND_INTERVAL`] with
        /// [`crate::protocol::MEDIA_FLAG_STALLED`] set, so the viewer sees a
        /// frozen frame at a low framerate rather than a disconnect.
        Stalled { since: Instant, reason: StallReason },
        /// Unrecoverable: this destination will not produce frames again
        /// without user action.
        Failed(String),
    }

    impl DestinationState {
        /// The one state the viewer can tell apart from healthy streaming.
        pub fn is_stalled(&self) -> bool {
            matches!(self, DestinationState::Stalled { .. })
        }

        /// Short, stable identifier for logs/tests (and, later, UI copy keys).
        pub fn label(&self) -> &'static str {
            match self {
                DestinationState::Starting => "starting",
                DestinationState::Live => "live",
                DestinationState::Rebuilding { .. } => "rebuilding",
                DestinationState::Stalled { .. } => "stalled",
                DestinationState::Failed(_) => "failed",
            }
        }
    }

    /// One destination's encode settings. Independent of every other
    /// destination fed by the same capture — that independence is exactly what
    /// [`branch::add_branch`]'s per-branch `videoscale`/`videorate`/capsfilter
    /// chain buys.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct VideoParams {
        pub width: u32,
        pub height: u32,
        pub framerate: u32,
        pub bitrate_kbps: u32,
        pub backend: EncoderBackend,
        /// Low-latency vs. best-quality — [`super::TuneMode`]. Software-backend
        /// only; a no-op while [`Self::backend`] is [`EncoderBackend::Vaapi`].
        pub tune: TuneMode,
        /// Performance vs. quality encode speed — [`super::QualityLevel`].
        /// Real on both backends.
        pub quality_level: QualityLevel,
        /// Keyframe/GOP interval in milliseconds — [`super::DEFAULT_GOP_MILLIS`]
        /// for every preset except Gaming, which uses a shorter interval for
        /// faster recovery from motion artifacts (see that constant's doc
        /// comment).
        pub gop_millis: u32,
        /// H.264/H.265/AV1 — [`super::VideoCodec`]. Only meaningful on
        /// [`EncoderBackend::Vaapi`]; [`EncoderBackend::Software`] silently
        /// always produces H.264 — see [`super::EncoderBackend::actual_codec`].
        pub codec: VideoCodec,
    }

    impl VideoParams {
        pub fn to_encode_settings(self) -> branch::EncodeSettings {
            branch::EncodeSettings {
                width: self.width,
                height: self.height,
                framerate: self.framerate,
                bitrate_kbps: self.bitrate_kbps,
                backend: self.backend,
                tune: self.tune,
                quality_level: self.quality_level,
                gop_millis: self.gop_millis,
                codec: self.codec,
            }
        }
    }

    /// What the shared capture source is actually producing right now: its
    /// native frame size and the rate the source element is running at (which
    /// is `max(fps)` across all its destinations — see
    /// [`required_source_framerate`]).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct SourceCaps {
        pub width: u32,
        pub height: u32,
        pub framerate: u32,
    }

    /// The plan doc's three-tier change model, plus a no-op tier. Returned by
    /// [`classify_change`]; determines how much machinery a settings change
    /// costs and — critically — whether the viewer can tell.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ChangeTier {
        /// Nothing to do.
        Unchanged,
        /// Tier 1 — bitrate only: a live property write on the running
        /// encoder. No branch, no state change, zero viewer impact.
        Bitrate,
        /// Tier 2 — resolution/fps/encoder-backend for *one* destination:
        /// build a new branch, wait for its first IDR, flip, drop the old one
        /// ([`branch::swap_to_new_branch`]). `Rebuilding` → `Live`; the viewer
        /// sees nothing. Other destinations on the same capture are mechanically
        /// untouched (their own `queue`s isolate them).
        BranchSwap,
        /// Tier 3 — the capture **source** must change (different monitor/window,
        /// or an fps requirement above what the source currently runs at). The
        /// only tier that stalls, and it stalls **every** destination sharing
        /// that capture at once — accepted per the plan doc, on the condition
        /// that it looks like a framerate dip, not a broken stream (which is
        /// what the stall protocol + PTS invariant below deliver).
        SourceRestart,
    }

    /// Which tier a requested settings change falls into, given what the
    /// shared source is currently producing.
    ///
    /// `Why:` the fps rule is the non-obvious one and is checked *first*.
    /// Anything at or below `source.framerate` is servable entirely inside
    /// this destination's own branch, because that branch already has its own
    /// `videorate` doing the downconversion ([`branch::add_branch`]) — so it's
    /// a tier-2 swap. Going *above* it cannot be: `videorate` can only
    /// duplicate frames the source actually delivered, so a higher rate has to
    /// come from the source element itself, which means restarting it — and
    /// that restart is shared, so it hits every co-located destination. This
    /// asymmetry (down is free, up is expensive) is the whole reason the
    /// capture runs at `max(fps)` across its destinations rather than at any
    /// single destination's rate.
    pub fn classify_change(source: SourceCaps, from: VideoParams, to: VideoParams) -> ChangeTier {
        if to.framerate > source.framerate {
            return ChangeTier::SourceRestart;
        }
        if to.width != from.width
            || to.height != from.height
            || to.framerate != from.framerate
            || to.backend != from.backend
            // `tune`/`quality_level` are never live-writable
            // (see [`super::TuneMode`]/[`super::QualityLevel`]'s doc
            // comments) — even though vah264enc's `target-usage` technically is,
            // routing every backend/control through the same `BranchSwap`
            // path keeps behavior uniform and testable across both. A fast
            // follow could special-case VAAPI to a true live write later.
            || to.tune != from.tune
            || to.quality_level != from.quality_level
            // `gop_millis` (`key-int-max`) is likewise not a live-writable
            // encoder property — a preset switch to/from Gaming's shorter
            // GOP is a `BranchSwap` like every other tuning knob above.
            || to.gop_millis != from.gop_millis
            // A codec change swaps the encoder *element* itself (`vah264enc`
            // -> `vah265enc`, etc.) — there is no live property that could
            // ever make that a tier-1 write, so this is unconditionally a
            // `BranchSwap` on both backends.
            || to.codec != from.codec
        {
            return ChangeTier::BranchSwap;
        }
        if to.bitrate_kbps != from.bitrate_kbps {
            return ChangeTier::Bitrate;
        }
        ChangeTier::Unchanged
    }

    /// **Never upscale**: clamp a requested resolution down to at most the
    /// capture's native size, and the framerate into the pipeline's supported
    /// range. Framerate is deliberately *not* clamped to the source's rate —
    /// asking for more than the source runs at is legal, it's just a
    /// [`ChangeTier::SourceRestart`] rather than a swap.
    ///
    /// `Why:` (clamping proportionally rather than per-axis) upscaling wastes
    /// encode budget on invented pixels and never adds detail, so it's simply
    /// disallowed — but clamping each axis independently would silently change
    /// the aspect ratio when only one axis overshoots (e.g. 3840x1080 requested
    /// off a 1920x1080 capture would become 1920x1080, stretching the image).
    /// Scaling both axes by the single tightest overshoot ratio keeps the
    /// picture geometrically correct, which matters because the branch's
    /// `videoscale` will happily distort otherwise.
    pub fn clamp_to_source(params: VideoParams, source: SourceCaps) -> VideoParams {
        let out = VideoParams {
            framerate: params.framerate.clamp(MIN_FRAMERATE, MAX_FRAMERATE),
            ..params
        };

        if source.width == 0 || source.height == 0 || out.width == 0 || out.height == 0 {
            // Source size not negotiated yet (or a caller asking for
            // "whatever the source is"): nothing to clamp against.
            return out;
        }
        let out = clamp_never_upscale(out, source);
        // The one exception to "never upscale": the encoders' floor (see `MIN_ENCODE_DIM`). Per axis, so a sliver
        // window is stretched on that axis only.
        VideoParams { width: out.width.max(MIN_ENCODE_DIM), height: out.height.max(MIN_ENCODE_DIM), ..out }
    }

    /// Whether `params` has the aspect of `source` (within 4 %, the floor of [`MIN_ENCODE_DIM`] applied to the source
    /// first): a destination that is not has to be swapped after the source changed size.
    pub fn in_shape(params: VideoParams, source: SourceCaps) -> bool {
        if params.width == 0 || params.height == 0 || source.width == 0 || source.height == 0 {
            return true;
        }
        let (sw, sh) = (u64::from(source.width.max(MIN_ENCODE_DIM)), u64::from(source.height.max(MIN_ENCODE_DIM)));
        let (w, h) = (u64::from(params.width), u64::from(params.height));
        (w * sh).abs_diff(h * sw) * 100 <= 4 * h * sw
    }

    fn clamp_never_upscale(mut out: VideoParams, source: SourceCaps) -> VideoParams {
        if out.width > source.width || out.height > source.height {
            // Rational arithmetic in u64 rather than floats: exact, and no
            // rounding surprise that could leave a dimension one pixel over.
            let (w, h) = (out.width as u64, out.height as u64);
            let (sw, sh) = (source.width as u64, source.height as u64);
            // Pick the axis that overshoots most: scale = min(sw/w, sh/h).
            let (num, den) = if sw * h <= sh * w { (sw, w) } else { (sh, h) };
            out.width = ((w * num) / den).max(1) as u32;
            out.height = ((h * num) / den).max(1) as u32;
        }

        out
    }

    /// The resolution tiers the sharer can pick, as target heights (0 = Native: the source's own size).
    pub const RESOLUTION_TIERS: [u32; 3] = [1440, 1080, 720];

    /// Whether `tier` (a target height, 0 = Native) changes anything on a source `source_height` px tall: a tier
    /// that is not smaller than the source would upscale or do nothing, so it is not effective (never upscale).
    /// An unknown source (0) counts every tier as effective: before a share starts all of them are on offer.
    pub fn tier_is_effective(tier: u32, source_height: u32) -> bool {
        tier > 0 && (source_height == 0 || tier < source_height)
    }

    /// The size a destination sends for the resolution tier `tier` (a target height, 0 = Native) off `source`:
    /// the tier's height, the width following the source's aspect ratio, both rounded to even numbers (the
    /// encoders and scalers want that). Native, an ineffective tier ([`tier_is_effective`]) and an unknown source
    /// give the source's own size (0x0 while unknown: "whatever the source is").
    ///
    /// `Why a target height and not a percentage of the source:` "720p" means the same picture quality on a
    /// 1080p and a 1440p screen, and the user picks by those names; the old `DestEdit::scale_percent` shared
    /// the source's size instead and nothing in the UI ever set it.
    pub fn size_for_tier(source: SourceCaps, tier: u32) -> (u32, u32) {
        if source.width == 0 || source.height == 0 {
            return (0, 0);
        }
        if !tier_is_effective(tier, source.height) {
            // Even sides, rounded down: a window can be 1001x700, and software x264 refuses odd sizes ("width not
            // divisible by 2") where a screen never is one. At most one pixel is scaled away.
            return (source.width.max(2) & !1, source.height.max(2) & !1);
        }
        // round(sw * tier / sh / 2) * 2, in integers.
        let (sw, sh, t) = (u64::from(source.width), u64::from(source.height), u64::from(tier));
        let width = ((2 * sw * t + 2 * sh) / (4 * sh)) * 2;
        (width.max(2) as u32, tier)
    }

    /// The tier a destination running `params` on `source` is at: its height when that is smaller than the source,
    /// else `stored` (the saved choice) when that is not effective on this source (the stream is native only
    /// because the choice could not apply, so it must survive the next edit), else Native. Unknown sizes keep `stored`.
    pub fn tier_of(params: VideoParams, source: SourceCaps, stored: u32) -> u32 {
        if params.height == 0 || source.height == 0 {
            stored
        } else if params.height < source.height {
            // A height that is no tier (a proportional `rescale_for_new_source` after the source changed size:
            // 720p on 1080p, source now 1440p -> 960) is not the user's choice: keep the stored tier, or the row
            // would light nothing and the next edit would save the stray height.
            if RESOLUTION_TIERS.contains(&params.height) { params.height } else { stored }
        } else if stored > 0 && !tier_is_effective(stored, source.height) {
            stored
        } else {
            0
        }
    }

    /// `height` when it is Native (0) or one of [`RESOLUTION_TIERS`], else Native: for a value read from a file.
    pub fn clamp_tier(height: u32) -> u32 {
        if height == 0 || RESOLUTION_TIERS.contains(&height) { height } else { 0 }
    }

    /// `params` (a destination's settings on the old source) carried over to a
    /// replacement source of a different size, keeping the destination's scale
    /// (its size as a share of the source) rather than its pixel size.
    ///
    /// `Why:` after a monitor mode change or rotation the replacement source has
    /// other dimensions. Re-adding the old pixel size would let `clamp_to_source`
    /// squash it into the wrong aspect ratio (a 1920x1080 destination on a
    /// rotated 1080x1920 source) or keep a stale smaller size on a larger source.
    /// A destination that followed the source (width/height 0), or any size that
    /// is unknown, is passed through unchanged.
    pub fn rescale_for_new_source(
        params: VideoParams,
        old: SourceCaps,
        new: SourceCaps,
    ) -> VideoParams {
        if params.width == 0 || params.height == 0 || old.width == 0 || old.height == 0 || new.width == 0 || new.height == 0 {
            return params;
        }
        // Share of the source in per mille, from the width; the height follows the new source's aspect.
        // Rounded, and 99.5 % and up counts as the whole source: truncating drifted a full-size stream down by a
        // few pixels with every restart (1920x1080 -> 1916x1076 after three, measured in the rig, #141).
        let permille = ((u64::from(params.width) * 1000 + u64::from(old.width) / 2) / u64::from(old.width)).clamp(1, 1000);
        let permille = if permille >= 995 { 1000 } else { permille };
        let scale = |v: u32| ((u64::from(v) * permille / 1000) as u32).max(2) & !1;
        VideoParams { width: scale(new.width), height: scale(new.height), ..params }
    }

    /// The rate the shared capture source must run at to serve every
    /// destination: the maximum any of them needs. Everything below that is
    /// downconverted per-branch by `videorate`, costing nothing extra at the
    /// source.
    pub fn required_source_framerate(dest_framerates: impl IntoIterator<Item = u32>) -> u32 {
        dest_framerates
            .into_iter()
            .max()
            .unwrap_or(DEFAULT_FRAMERATE)
            .clamp(MIN_FRAMERATE, MAX_FRAMERATE)
    }

    /// Shared handle onto one destination's [`DestinationRuntime`]. The pump
    /// task ([`super::pump_loop`]) writes it as frames flow; `ui.rs` reads the
    /// state to render; the swap/restart orchestrators in [`branch`] drive its
    /// transitions. A plain `Mutex` (not a channel): this is last-value state,
    /// and every writer holds it for a few field assignments at most.
    pub type SharedDestination = Arc<Mutex<DestinationRuntime>>;

    /// Per-destination lifecycle state: the [`DestinationState`] machine, the
    /// monotonic wire-PTS clock, and the stall protocol's cached IDR.
    ///
    /// # The wire-PTS invariant
    ///
    /// `Why:` a GStreamer pipeline's running time restarts at 0 every time the
    /// pipeline is (re)built, so sending buffer PTS straight onto the wire
    /// makes a capture restart look like the stream jumped *backwards in time*
    /// — which a viewer-side pacer (`decode.rs`'s `PacingState`) can only read
    /// as a discontinuity to hard-reset on, i.e. a visible glitch. Making wire
    /// PTS a property of the **destination** instead fixes that: [`Self::pts_epoch`]
    /// is set once, at destination creation, and never moves; [`Self::pts_offset_us`]
    /// is recomputed on every pipeline (re)start so that the new pipeline's
    /// running time maps back onto that same unbroken timeline. A restart then
    /// reads to the viewer as *a period of low framerate* (few frames arrived
    /// during the gap) rather than a break — exactly the illusion the stall
    /// protocol is built to sustain.
    ///
    /// The `max(…, last_sent + 1)` floor in [`Self::wire_pts_from_buffer`] is a
    /// **hard clamp, not a formula**: it guarantees monotonicity even if the
    /// offset arithmetic is wrong, if a buffer arrives with a stale PTS from
    /// before a restart, or if a stall re-send interleaves with a real frame.
    /// Nothing else in this file may hand a PTS to the wire without going
    /// through it.
    pub struct DestinationRuntime {
        state: DestinationState,
        /// Fixed at creation; the zero point of this destination's wire clock.
        /// Never reassigned — reassigning it is exactly the bug this design
        /// exists to prevent.
        pts_epoch: Instant,
        /// Recomputed on every pipeline/branch (re)start, per
        /// [`Self::on_pipeline_start`].
        pts_offset_us: u64,
        /// The last PTS actually put on the wire, if any. `None` before the
        /// first send so the very first frame is free to be PTS 0.
        last_sent_pts_us: Option<u64>,
        /// Last IDR seen from the authoritative branch, re-sent while stalled.
        last_idr: Option<Vec<u8>>,
        last_stall_resend: Option<Instant>,
        /// When the authoritative branch last produced an access unit; the
        /// input to [`Self::stall_if_silent`].
        last_frame_at: Option<Instant>,
        params: VideoParams,
        /// The backend the authoritative branch is really running on (#95),
        /// `None` until the first branch is up. [`Self::params`]`.backend` stays
        /// the *preferred* one: the next branch swap tries it first again, so a
        /// transient VA failure does not pin the destination to x264 for good.
        actual_backend: Option<EncoderBackend>,
    }

    impl DestinationRuntime {
        /// A brand-new destination: [`DestinationState::Starting`] until its
        /// first IDR, with its wire clock's epoch anchored at `now`.
        pub fn new(now: Instant, params: VideoParams) -> Self {
            Self {
                state: DestinationState::Starting,
                pts_epoch: now,
                pts_offset_us: 0,
                last_sent_pts_us: None,
                last_idr: None,
                last_stall_resend: None,
                last_frame_at: None,
                params,
                actual_backend: None,
            }
        }

        /// The backend the live branch actually encodes with, if a branch is up
        /// yet. See the field.
        pub fn actual_backend(&self) -> Option<EncoderBackend> {
            self.actual_backend
        }

        /// Record the backend of the branch that just became authoritative.
        pub fn set_actual_backend(&mut self, backend: EncoderBackend) {
            self.actual_backend = Some(backend);
        }

        pub fn shared(now: Instant, params: VideoParams) -> SharedDestination {
            Arc::new(Mutex::new(Self::new(now, params)))
        }

        pub fn state(&self) -> DestinationState {
            self.state.clone()
        }

        pub fn is_stalled(&self) -> bool {
            self.state.is_stalled()
        }

        pub fn params(&self) -> VideoParams {
            self.params
        }

        /// Tier-1 change ([`ChangeTier::Bitrate`]): record the new bitrate.
        /// Deliberately does **not** touch [`Self::state`] — a live encoder
        /// property write has no lifecycle consequence at all, which is the
        /// entire point of it being its own tier.
        pub fn set_bitrate(&mut self, bitrate_kbps: u32) {
            self.params.bitrate_kbps = bitrate_kbps;
        }

        /// Record the params a completed branch swap actually applied.
        pub fn set_params(&mut self, params: VideoParams) {
            self.params = params;
        }

        pub fn pts_offset_us(&self) -> u64 {
            self.pts_offset_us
        }

        pub fn last_sent_pts_us(&self) -> Option<u64> {
            self.last_sent_pts_us
        }

        /// Re-anchor the wire clock onto a freshly (re)started pipeline:
        /// `pts_offset_us = pts_epoch.elapsed() - pipeline_running_time`.
        /// Call this **before** any buffer from the new pipeline reaches
        /// [`Self::wire_pts_from_buffer`].
        ///
        /// `Why saturating_sub`: the subtraction is conceptually signed (a
        /// pipeline whose running time already exceeds this destination's own
        /// age — possible when a destination is added to a capture that has
        /// been running for a while — yields a negative offset). Rather than
        /// carry a signed offset through every arithmetic path, this saturates
        /// to 0 and lets the monotonic floor in [`Self::wire_pts_from_buffer`]
        /// absorb the difference: PTS then advances at +1µs per frame for as
        /// long as the raw values lag, which is ugly but *monotonic*, and
        /// recovers by itself. Correctness here rests on the clamp, never on
        /// this arithmetic — see the type's doc comment.
        pub fn on_pipeline_start(&mut self, pipeline_running_time_us: u64, now: Instant) {
            let epoch_elapsed_us = now.saturating_duration_since(self.pts_epoch).as_micros() as u64;
            self.pts_offset_us = epoch_elapsed_us.saturating_sub(pipeline_running_time_us);
        }

        /// Re-anchor the wire clock onto a **replacement encode branch's** own
        /// timeline, given the PTS of the first buffer that branch produced.
        /// Call this at the swap's flip, before any buffer from the new branch
        /// can reach [`Self::wire_pts_from_buffer`] —
        /// [`branch::swap_to_new_branch`] does.
        ///
        /// `Why a swap needs this at all — the second half of the "changing
        /// the preset ... sometimes crashes the stream" bug:` a branch added
        /// to an already-running pipeline does **not** start its output
        /// timeline at the pipeline's current running time. Its `videorate`
        /// anchors on the inherited segment instead, so the replacement branch
        /// begins emitting PTS from roughly where the *capture* started —
        /// measured on this project's own real desktop capture as a first
        /// buffer 10.1s behind the running time on a capture that had been up
        /// 10.1s (`applying_a_preset_never_bursts_a_branch_above_its_configured_framerate`'s
        /// instrumentation), i.e. the lag is exactly the share's age.
        ///
        /// Without re-anchoring, every one of those buffers maps to a wire PTS
        /// below the last one already sent, so [`Self::advance_pts`]'s
        /// monotonic floor takes over and the stream advances **+1µs per
        /// frame** until the branch's raw PTS climbs back past where the old
        /// branch left off — i.e. for the entire age of the share. On a
        /// minutes-old share that is minutes of frames arriving effectively
        /// simultaneously as far as the viewer's pacer is concerned. The
        /// clamp is doing its job (nothing ever goes backwards), but "ugly and
        /// recovers by itself" only holds for a lag of milliseconds, which is
        /// what [`Self::on_pipeline_start`] was written for.
        ///
        /// `Why the branch's first buffer PTS and not the pipeline's running
        /// time:` the whole point is that those two are *not* the same for a
        /// mid-stream branch. Anchoring on what the branch actually produced
        /// works on either timeline.
        ///
        /// `Why this corrects the offset only when the seam actually goes
        /// backwards, instead of recomputing it unconditionally like
        /// [`Self::on_pipeline_start`]:` a replacement branch whose timeline
        /// *does* line up with the wire clock needs no correction at all, and
        /// recomputing anyway would move the offset — forwards, silently
        /// jumping the viewer's clock, for no reason. The only thing broken
        /// here is a seam that lands in the past, so that is the only thing
        /// this touches.
        ///
        /// `Why `last_sent_pts_us` is the anchor rather than the epoch:` the
        /// epoch form ([`Self::on_pipeline_start`]) subtracts the branch's
        /// timestamp from this destination's age, which needs the branch's
        /// numbers to be small — and a capture source is free to hand out
        /// enormous PTS values (this project's own test source stamps buffers
        /// ~41 days in), where that subtraction saturates to zero and silently
        /// does nothing. Anchoring on the last PTS actually put on the wire is
        /// arithmetic on two values from the same scale, so it can't saturate
        /// away, and it is also exactly the quantity the seam has to be
        /// continuous with.
        pub fn on_branch_swapped(&mut self, first_buffer_pts_us: u64) {
            let Some(last_sent_us) = self.last_sent_pts_us else {
                // Nothing has reached the wire yet, so there is no seam to
                // bridge — whatever the new branch emits first is free to be
                // this destination's first PTS.
                return;
            };
            if first_buffer_pts_us.saturating_add(self.pts_offset_us) < last_sent_us {
                self.pts_offset_us = last_sent_us.saturating_sub(first_buffer_pts_us);
            }
        }

        /// Wire PTS for a real captured buffer:
        /// `max(buffer_pts + offset, last_sent + 1)`.
        pub fn wire_pts_from_buffer(&mut self, buffer_pts_us: u64) -> u64 {
            self.advance_pts(buffer_pts_us.saturating_add(self.pts_offset_us))
        }

        /// Wire PTS for a synthesized send that has no buffer of its own —
        /// i.e. a stall re-send of the cached IDR. Derived from the same
        /// epoch, so a stalled stream's PTS keeps advancing in real time and
        /// the gap reads as low framerate rather than a frozen clock.
        pub fn wire_pts_from_epoch(&mut self, now: Instant) -> u64 {
            let elapsed_us = now.saturating_duration_since(self.pts_epoch).as_micros() as u64;
            self.advance_pts(elapsed_us)
        }

        /// The single monotonicity gate — see the type's doc comment.
        fn advance_pts(&mut self, candidate_us: u64) -> u64 {
            let pts = match self.last_sent_pts_us {
                Some(last) => candidate_us.max(last.saturating_add(1)),
                None => candidate_us,
            };
            self.last_sent_pts_us = Some(pts);
            pts
        }

        /// One encoded access unit reached the wire from the **authoritative**
        /// branch. Caches IDRs for the stall protocol and drives the
        /// first-IDR transitions.
        ///
        /// `Why:` this only transitions out of `Starting`/`Stalled`, never out
        /// of `Rebuilding`. During a swap the *old* branch is still
        /// authoritative and still emitting its own periodic IDRs (2s GOP) —
        /// letting those end the rebuild would declare the swap complete
        /// before the new branch had produced anything, defeating
        /// make-before-break. `Rebuilding` is exited only by
        /// [`Self::finish_rebuild`], which the swap orchestrator calls once it
        /// has actually seen the *new* branch's first IDR.
        pub fn note_encoded_frame(&mut self, keyframe: bool, payload: &[u8], now: Instant) {
            self.last_frame_at = Some(now);
            if keyframe {
                self.last_idr = Some(payload.to_vec());
            }
            match (&self.state, keyframe) {
                (DestinationState::Starting, true) | (DestinationState::Stalled { .. }, true) => {
                    self.state = DestinationState::Live;
                    self.last_stall_resend = None;
                    let _ = now;
                }
                _ => {}
            }
        }

        /// Tier-2: a branch swap is starting. Invisible to the viewer.
        ///
        /// `Why` this refuses to start from `Stalled` as well as from
        /// `Failed`: `Rebuilding` asserts "the old branch is still
        /// authoritative and still sending", and [`Self::abandon_rebuild`]
        /// resolves back to `Live` on that assumption. While the shared
        /// capture source is down that assumption is false — nothing is being
        /// produced at all — so overwriting a `Stalled` with `Rebuilding`
        /// would (a) silence the stall protocol's cached-IDR keepalive (which
        /// only runs while `is_stalled()`), and (b) let a failed swap report
        /// `Live` while the source is still gone, i.e. hide a real outage
        /// behind a healthy-looking state. A swap requested during an outage
        /// is simply not startable; the caller keeps its old branch and can
        /// retry once the source is back (`note_encoded_frame`'s first real
        /// IDR returns the destination to `Live`).
        pub fn begin_rebuild(&mut self, now: Instant) {
            if matches!(self.state, DestinationState::Failed(_)) || self.state.is_stalled() {
                return;
            }
            self.state = DestinationState::Rebuilding { since: now };
        }

        /// Tier-2 completed: the new branch produced its first IDR and is now
        /// authoritative.
        pub fn finish_rebuild(&mut self) {
            if matches!(self.state, DestinationState::Rebuilding { .. }) {
                self.state = DestinationState::Live;
            }
        }

        /// Tier-2 failed: the old branch is still authoritative and still
        /// live, so go back to `Live` rather than stalling — a failed swap
        /// must never be worse for the viewer than not having tried.
        pub fn abandon_rebuild(&mut self) {
            if matches!(self.state, DestinationState::Rebuilding { .. }) {
                self.state = DestinationState::Live;
            }
        }

        /// Tier-3: the shared capture source went away. Enters the one
        /// viewer-visible state; the stream itself is *not* torn down.
        pub fn begin_stall(&mut self, reason: StallReason, now: Instant) {
            if matches!(self.state, DestinationState::Failed(_)) {
                return;
            }
            if !self.state.is_stalled() {
                self.state = DestinationState::Stalled { since: now, reason };
                // Re-send immediately on the next poll rather than waiting a
                // full interval, so the advisory flag reaches the viewer as
                // promptly as possible.
                self.last_stall_resend = None;
            }
        }

        /// The silence watchdog: a `Live` destination whose branch has
        /// produced nothing for `silence` enters [`StallReason::SourceLost`],
        /// which starts the cached-IDR keepalive. Returns whether it did.
        ///
        /// `Why:` the stall protocol's whole purpose is that a viewer's stream
        /// survives a capture that stops delivering — but until now only a
        /// *deliberate* source restart ([`branch::stall_all`]) ever entered
        /// it. A source that simply went quiet (the compositor not answering,
        /// a portal hiccup) left the viewer with no frames and no sign why,
        /// until its own no-frames-in-3s backstop fired. With `keepalive-time`
        /// a healthy static screen never trips this; it is the net underneath
        /// that.
        ///
        /// Only `Live` stalls: `Starting` has no IDR to resend, `Rebuilding`
        /// has its own bounded lifetime, and the caller must not call this
        /// for a deliberately paused (valve-closed) branch.
        pub fn stall_if_silent(&mut self, now: Instant, silence: Duration) -> bool {
            let Some(last) = self.last_frame_at else { return false };
            if self.state != DestinationState::Live || now.saturating_duration_since(last) < silence {
                return false;
            }
            self.begin_stall(StallReason::SourceLost, now);
            self.is_stalled()
        }

        /// Count silence from `now` rather than from the last frame: called
        /// when the branch was deliberately not producing (resumed from a
        /// pause, or the pump was busy swapping), so that gap is not mistaken
        /// for a dead source by [`Self::stall_if_silent`].
        pub fn restart_silence_clock(&mut self, now: Instant) {
            if self.last_frame_at.is_some() {
                self.last_frame_at = Some(now);
            }
        }

        pub fn fail(&mut self, message: impl Into<String>) {
            self.state = DestinationState::Failed(message.into());
        }

        pub fn cached_idr(&self) -> Option<&[u8]> {
            self.last_idr.as_deref()
        }

        /// The stall protocol's pacing gate: `Some(idr)` when this stalled
        /// destination is due to re-send its cached IDR (~2fps), `None`
        /// otherwise (not stalled, nothing cached yet, or too soon).
        pub fn stall_resend_due(&mut self, now: Instant) -> Option<Vec<u8>> {
            if !self.state.is_stalled() {
                return None;
            }
            if let Some(last) = self.last_stall_resend {
                if now.saturating_duration_since(last) < STALL_RESEND_INTERVAL {
                    return None;
                }
            }
            let idr = self.last_idr.clone()?;
            self.last_stall_resend = Some(now);
            Some(idr)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Everything here drives `Instant`s in by hand rather than sleeping —
        /// the same discipline `decode.rs`'s `pacing_*` tests use, and the
        /// reason this whole module was kept free of clocks and GStreamer.
        fn t0() -> Instant {
            Instant::now()
        }

        fn params(framerate: u32) -> VideoParams {
            VideoParams {
                width: 1920,
                height: 1080,
                framerate,
                bitrate_kbps: 8000,
                backend: EncoderBackend::Software,
                tune: TuneMode::default(),
                quality_level: QualityLevel::default(),
                gop_millis: DEFAULT_GOP_MILLIS,
                codec: VideoCodec::default(),
            }
        }

        /// #95: the backend a destination's live branch really runs on is recorded
        /// apart from the preferred one in `params`, so a per-branch VA->x264
        /// fallback is visible to the UI but the next swap still tries VA first.
        #[test]
        fn actual_backend_is_recorded_apart_from_the_preferred_one() {
            let mut runtime = DestinationRuntime::new(Instant::now(), VideoParams { backend: EncoderBackend::Vaapi, ..params(30) });
            assert_eq!(runtime.actual_backend(), None, "no branch yet");
            runtime.set_actual_backend(EncoderBackend::Software);
            assert_eq!(runtime.actual_backend(), Some(EncoderBackend::Software));
            // A completed swap records its params (preferred backend VA again) ...
            runtime.set_params(VideoParams { backend: EncoderBackend::Vaapi, ..params(60) });
            assert_eq!(runtime.params().backend, EncoderBackend::Vaapi);
            assert_eq!(runtime.actual_backend(), Some(EncoderBackend::Software), "set_params must not rewrite it");
            // ... and the branch that came up reports its own.
            runtime.set_actual_backend(EncoderBackend::Vaapi);
            assert_eq!(runtime.actual_backend(), Some(EncoderBackend::Vaapi));
        }

        fn live(framerate: u32) -> (DestinationRuntime, Instant) {
            let now = t0();
            let mut runtime = DestinationRuntime::new(now, params(framerate));
            runtime.note_encoded_frame(true, b"idr", now);
            assert_eq!(runtime.state(), DestinationState::Live);
            (runtime, now)
        }

        // -------------------------------------------------------------
        // State machine
        // -------------------------------------------------------------

        #[test]
        fn keyframe_repeats_follow_the_swap_at_300_ms_and_1_s() {
            let now = t0();
            let [a, b] = keyframe_repeat_schedule(now);
            assert_eq!(a.duration_since(now), Duration::from_millis(300));
            assert_eq!(b.duration_since(now), Duration::from_millis(1000));
        }

        #[test]
        fn requested_keyframe_repeats_are_rate_capped_to_one_burst_per_two_seconds() {
            let now = t0();
            let (mut pending, mut last) = (VecDeque::new(), None);
            assert!(schedule_requested_repeats(&mut pending, &mut last, now), "the first request gets its burst");
            assert_eq!(pending.len(), 2);
            let before = pending.clone();
            assert!(!schedule_requested_repeats(&mut pending, &mut last, now + Duration::from_millis(1900)));
            assert_eq!(pending, before, "a request inside the cap is served by the burst under way");
            assert!(schedule_requested_repeats(&mut pending, &mut last, now + Duration::from_secs(2)));
        }

        /// Time the chunks of a plan take on the wire (the last chunk goes out at once).
        fn plan_window(count: usize, plan: (usize, Duration)) -> Duration {
            plan.1 * (count.div_ceil(plan.0) as u32 - 1)
        }

        #[test]
        fn small_frames_and_ordinary_deltas_are_not_paced_and_small_keyframes_never_over_sixty_milliseconds() {
            // Fewer than 24 datagrams, and ordinary deltas, go out at once.
            assert_eq!(pace_plan(10, 12_000, true, 60, 8300, PACE_RATE_FACTOR), None);
            assert_eq!(pace_plan(30, 36_000, false, 120, 8300, PACE_RATE_FACTOR), None);
            // 100 Mbit/s: the rate window is negligible, so the old window rules.
            // A 240-datagram IDR at 60 fps: 30 chunks of 8 every 2 ms = 58 ms.
            let (per_chunk, gap) = pace_plan(240, 288_000, true, 60, 100_000, PACE_RATE_FACTOR).unwrap();
            assert_eq!((per_chunk, gap), (8, Duration::from_millis(2)));
            // The window shrinks with the frame period (240 fps: 4 x 4.1 ms).
            let plan = pace_plan(240, 288_000, true, 240, 100_000, PACE_RATE_FACTOR).unwrap();
            assert!(plan_window(240, plan) <= Duration::from_millis(17), "{plan:?}");
            // Every datagram is covered: chunking never drops one.
            for count in [24, 25, 100, 301] {
                let (per_chunk, _) = pace_plan(count, count * 1200, true, 30, 100_000, PACE_RATE_FACTOR).unwrap();
                assert!(per_chunk * count.div_ceil(per_chunk) >= count);
            }
        }

        /// #102's field case: a 984-datagram (1.18 MB) IDR at 8300 kbps / 120 fps.
        #[test]
        fn a_big_keyframe_is_spread_by_rate_up_to_the_cap_and_a_huge_delta_frame_is_paced_too() {
            // 1.18 MB at 2.5 x 8.3 Mbit/s = 455 ms (chunks of whole datagrams round the rate up: ~390 ms); the old fixed window was 33 ms = 280 Mbit/s.
            let plan = pace_plan(984, 1_180_000, true, 120, 8300, PACE_RATE_FACTOR).unwrap();
            let window = plan_window(984, plan);
            assert!((Duration::from_millis(350)..=Duration::from_millis(500)).contains(&window), "{window:?}");
            // Never longer than the cap, however big the frame or low the bitrate.
            let plan = pace_plan(5000, 6_000_000, true, 120, 1000, PACE_RATE_FACTOR).unwrap();
            assert!(plan_window(5000, plan) <= PACE_MAX_RATE_WINDOW, "{plan:?}");
            // The 1.9 MB delta frame after a calm screen starts moving: paced; a 40 kB one is not.
            assert!(pace_plan(1600, 1_900_000, false, 120, 8300, PACE_RATE_FACTOR).is_some());
            assert_eq!(pace_plan(34, 40_000, false, 120, 8300, PACE_RATE_FACTOR), None);
            // A keyframe whose rate window is shorter than the old one keeps the old one.
            let plan = pace_plan(100, 100_000, true, 60, 8300, PACE_RATE_FACTOR).unwrap();
            assert!(plan_window(100, plan) >= Duration::from_millis(45), "{plan:?}");
        }


        /// Row 129: the pacing rate adapts to the path (see [`destination::PacePolicy`]).
        #[test]
        fn the_pacing_rate_grows_on_a_clean_path_and_falls_back_on_loss() {
            use destination::PacePolicy;
            let t = Instant::now();
            let s = Duration::from_secs;
            let mut p = PacePolicy::new(None, 0);
            assert_eq!(p.factor(), 2.5);
            // Clean big keyframes: x1.5 each, up to the cap.
            assert_eq!(p.on_keyframe(t, 0, 372, true), Some(3.75));
            assert_eq!(p.on_keyframe(t + s(1), 0, 372, true), Some(4.0), "capped at 4x (task #137)");
            for i in 2..10 {
                p.on_keyframe(t + s(i), 0, 372, true);
            }
            assert_eq!(p.factor(), PacePolicy::MAX);
            assert_eq!(p.on_keyframe(t + s(11), 0, 372, true), None, "at the cap nothing changes");
            // The relay forwarded 40 retransmit requests since the last keyframe: halve and hold.
            assert_eq!(p.on_keyframe(t + s(12), 40, 372, true), Some(2.5));
            assert_eq!(p.on_keyframe(t + s(13), 40, 372, true), None, "held for 10 s");
            assert_eq!(p.on_keyframe(t + s(21), 40, 372, true), None, "still held");
            assert_eq!(p.on_keyframe(t + s(23), 40, 372, true), Some(3.75), "growth resumes after the hold");
            // Losses never take it below the base.
            let mut p = PacePolicy::new(None, 0);
            p.on_keyframe(t, 100, 372, true);
            assert_eq!(p.factor(), 2.5);
        }

        #[test]
        fn small_keyframes_prove_nothing_and_random_loss_does_not_trip_the_back_off() {
            use destination::PacePolicy;
            let t = Instant::now();
            let mut p = PacePolicy::new(None, 0);
            // A 30-datagram IDR fits any queue: no growth on its evidence.
            assert_eq!(p.on_keyframe(t, 0, 30, true), None);
            assert_eq!(p.factor(), 2.5);
            let mut p = PacePolicy::new(None, 0);
            p.on_keyframe(t, 0, 372, true);
            // 3 resent fragments (about 0.4 % random loss on a 372-datagram IDR is ~1.5) are below the threshold of 4.
            assert_eq!(p.on_keyframe(t + Duration::from_secs(1), 3, 372, true), Some(4.0));
            assert_eq!(PacePolicy::loss_threshold(1000), 10);
            assert_eq!(PacePolicy::loss_threshold(100), 4);
        }

        #[test]
        fn without_nack_or_with_a_pinned_factor_the_rate_never_moves() {
            use destination::PacePolicy;
            let t = Instant::now();
            let mut p = PacePolicy::new(None, 0);
            assert_eq!(p.on_keyframe(t, 0, 372, false), None);
            assert_eq!(p.factor(), 2.5);
            let mut pinned = PacePolicy::new(Some(8.0), 0);
            assert_eq!(pinned.on_keyframe(t, 0, 372, true), None);
            assert_eq!(pinned.factor(), 8.0);
            // A viewer in trouble (not a join) halves and holds.
            let mut p = PacePolicy::new(None, 0);
            for i in 0..4 {
                p.on_keyframe(t + Duration::from_secs(i), 0, 372, true);
            }
            let before = p.factor();
            p.on_viewer_trouble(t + Duration::from_secs(5));
            assert_eq!(p.factor(), (before / 2.0).max(2.5));
            assert_eq!(p.on_keyframe(t + Duration::from_secs(6), 0, 372, true), None, "held");
        }

        #[test]
        fn a_faster_factor_shortens_the_keyframe_window_floor_too() {
            // 240 datagrams at 60 fps, 100 Mbit/s: the 60 ms floor of #86 (8 per 2 ms chunk).
            let base = plan_window(240, pace_plan(240, 288_000, true, 60, 100_000, PACE_RATE_FACTOR).unwrap());
            // At 12x the floor is 12.5 ms.
            let fast = plan_window(240, pace_plan(240, 288_000, true, 60, 100_000, 12.0).unwrap());
            assert!(base >= Duration::from_millis(55), "{base:?}");
            assert!(fast <= Duration::from_millis(20), "{fast:?}");
            // 372 kB at 10 Mbit/s: 119 ms at 2.5x, ~25 ms at 12x.
            let w25 = plan_window(379, pace_plan(379, 372_000, true, 60, 10_000, 2.5).unwrap());
            let w12 = plan_window(379, pace_plan(379, 372_000, true, 60, 10_000, 12.0).unwrap());
            assert!((Duration::from_millis(100)..=Duration::from_millis(130)).contains(&w25), "{w25:?}");
            assert!(w12 <= Duration::from_millis(35), "{w12:?}");
        }

        #[test]
        fn a_silent_branch_that_is_offered_frames_is_an_encoder_wedge_after_six_seconds_of_silence() {
            let s = |n| Duration::from_secs(n);
            // Frames arrive, nothing comes out: wait out the stall's first 3 s, then rebuild at once.
            assert_eq!(stall_verdict(s(1), Some(60), 0, None), StallVerdict::Wait);
            assert_eq!(stall_verdict(s(3), Some(60), 0, None), StallVerdict::RebuildBranch);
            // The second rebuild waits 5 s after the first, the third 15 s.
            assert_eq!(stall_verdict(s(9), Some(60), 1, Some(s(4))), StallVerdict::Wait);
            assert_eq!(stall_verdict(s(9), Some(60), 1, Some(s(5))), StallVerdict::RebuildBranch);
            assert_eq!(stall_verdict(s(30), Some(60), 2, Some(s(14))), StallVerdict::Wait);
            assert_eq!(stall_verdict(s(30), Some(60), 2, Some(s(15))), StallVerdict::RebuildBranch);
            // Three rebuilds did not help: the last one gets 10 s, then the destination fails.
            assert_eq!(stall_verdict(s(60), Some(60), MAX_WEDGE_REBUILDS, Some(s(9))), StallVerdict::Wait);
            assert_eq!(stall_verdict(s(60), Some(60), MAX_WEDGE_REBUILDS, Some(s(10))), StallVerdict::GiveUp);
        }

        #[test]
        fn giving_up_on_the_encoder_restarts_a_portal_capture_once_before_failing() {
            // The portal (silence is loss), not yet declared: restart the capture.
            assert!(give_up_restarts_capture(true, false));
            // Already declared (the restart is the session's job now), or Windows: fail as before.
            assert!(!give_up_restarts_capture(true, true));
            assert!(!give_up_restarts_capture(false, false));
        }

        #[test]
        fn a_branch_offered_nothing_means_a_dead_source_not_a_branch_rebuild() {
            let s = |n| Duration::from_secs(n);
            assert_eq!(stall_verdict(s(1), Some(0), 0, None), StallVerdict::Wait);
            assert_eq!(stall_verdict(s(2), Some(0), 0, None), StallVerdict::SourceDead);
            // Not known yet (window too short): never act on a guess.
            assert_eq!(stall_verdict(s(60), None, 0, None), StallVerdict::Wait);
        }

        #[test]
        fn a_stalled_destination_recovers_on_the_first_idr_after_a_rebuild_without_ever_rebuilding_state() {
            // A wedge rebuild leaves the destination Stalled (its keepalive keeps running)
            // and the new branch's first IDR is what ends the stall.
            let (mut r, t) = live(30);
            assert!(r.stall_if_silent(t + Duration::from_secs(10), Duration::from_secs(3)));
            r.begin_rebuild(t + Duration::from_secs(11));
            assert!(r.state().is_stalled(), "begin_rebuild must not hide an outage");
            r.note_encoded_frame(false, b"delta", t + Duration::from_secs(12));
            assert!(r.state().is_stalled(), "a delta cannot end a stall");
            r.note_encoded_frame(true, b"idr", t + Duration::from_secs(13));
            assert_eq!(r.state(), DestinationState::Live);
        }

        #[test]
        fn a_new_destination_starts_in_starting_and_goes_live_on_its_first_idr() {
            let now = t0();
            let mut runtime = DestinationRuntime::new(now, params(30));
            assert_eq!(runtime.state(), DestinationState::Starting);

            // A delta frame is not enough — nothing decodable has reached the
            // viewer yet.
            runtime.note_encoded_frame(false, b"delta", now + Duration::from_millis(10));
            assert_eq!(runtime.state(), DestinationState::Starting);

            runtime.note_encoded_frame(true, b"idr", now + Duration::from_millis(20));
            assert_eq!(runtime.state(), DestinationState::Live);
        }

        /// The subtle one: while a swap is in flight the **old** branch is
        /// still authoritative and still emitting its own periodic IDRs. Those
        /// must not end the rebuild — only the new branch actually producing
        /// does, via `finish_rebuild`.
        #[test]
        fn the_old_branchs_idrs_do_not_end_a_rebuild() {
            let now = t0();
            let mut runtime = DestinationRuntime::new(now, params(30));
            runtime.note_encoded_frame(true, b"idr", now);
            runtime.begin_rebuild(now + Duration::from_millis(100));

            for i in 0..5 {
                runtime.note_encoded_frame(true, b"old-branch-idr", now + Duration::from_millis(200 + i * 50));
                assert!(
                    matches!(runtime.state(), DestinationState::Rebuilding { .. }),
                    "an IDR from the still-authoritative old branch must not complete the swap"
                );
            }

            runtime.finish_rebuild();
            assert_eq!(runtime.state(), DestinationState::Live);
        }

        /// A swap that can't be applied must leave the destination exactly as
        /// it was — still `Live` on its old branch, never `Stalled`.
        #[test]
        fn an_abandoned_rebuild_returns_to_live_never_stalled() {
            let now = t0();
            let mut runtime = DestinationRuntime::new(now, params(30));
            runtime.note_encoded_frame(true, b"idr", now);
            runtime.begin_rebuild(now + Duration::from_millis(10));
            runtime.abandon_rebuild();
            assert_eq!(runtime.state(), DestinationState::Live);
        }

        /// A rebuild is not startable from `Stalled`, and a failed one
        /// therefore cannot resolve a real outage away.
        ///
        /// Without the guard, `begin_rebuild` overwrote `Stalled` with
        /// `Rebuilding` and `abandon_rebuild` then resolved that to `Live` —
        /// so a branch swap attempted while the shared capture source was
        /// down would report a healthy, live destination while nothing was
        /// being produced at all, and would silence the cached-IDR keepalive
        /// (which only runs while `is_stalled()`) for as long as the "rebuild"
        /// lasted.
        #[test]
        fn a_rebuild_cannot_be_started_from_stalled_and_cannot_resolve_the_stall() {
            let now = t0();
            let mut runtime = DestinationRuntime::new(now, params(30));
            runtime.note_encoded_frame(true, b"idr", now);
            runtime.begin_stall(StallReason::SourceChanged, now + Duration::from_millis(10));

            runtime.begin_rebuild(now + Duration::from_millis(20));
            assert!(runtime.is_stalled(), "a stalled destination must not enter Rebuilding");

            runtime.abandon_rebuild();
            assert!(runtime.is_stalled(), "abandoning must not turn a real outage into Live");
            runtime.finish_rebuild();
            assert!(runtime.is_stalled(), "finishing a rebuild that never started must not clear the stall either");

            // The one thing that does clear it: a real frame.
            runtime.note_encoded_frame(true, b"idr2", now + Duration::from_millis(30));
            assert_eq!(runtime.state(), DestinationState::Live);
        }

        #[test]
        fn a_stall_ends_on_the_first_idr_after_the_source_is_back() {
            let now = t0();
            let mut runtime = DestinationRuntime::new(now, params(30));
            runtime.note_encoded_frame(true, b"idr", now);

            runtime.begin_stall(StallReason::SourceChanged, now + Duration::from_secs(1));
            assert!(runtime.is_stalled());

            // A delta frame can't end it: the viewer has nothing decodable.
            runtime.note_encoded_frame(false, b"delta", now + Duration::from_secs(2));
            assert!(runtime.is_stalled());

            runtime.note_encoded_frame(true, b"new-idr", now + Duration::from_secs(3));
            assert_eq!(runtime.state(), DestinationState::Live);
        }

        #[test]
        fn a_live_destination_that_goes_silent_stalls_and_a_real_idr_revives_it() {
            let now = t0();
            let mut runtime = DestinationRuntime::new(now, params(30));
            let silence = silence_threshold(30);
            runtime.note_encoded_frame(true, b"idr", now);

            assert!(!runtime.stall_if_silent(now + silence - Duration::from_millis(1), silence));
            assert!(runtime.stall_if_silent(now + silence, silence));
            assert!(matches!(runtime.state(), DestinationState::Stalled { reason: StallReason::SourceLost, .. }));
            // The cached IDR is what the stall protocol re-sends.
            assert_eq!(runtime.stall_resend_due(now + silence).as_deref(), Some(&b"idr"[..]));
            // Already stalled: no second transition.
            assert!(!runtime.stall_if_silent(now + silence * 2, silence));

            runtime.note_encoded_frame(true, b"idr2", now + silence * 2);
            assert_eq!(runtime.state(), DestinationState::Live);
        }

        #[test]
        fn silence_never_stalls_a_destination_that_has_nothing_to_resend_or_is_not_live() {
            let now = t0();
            let silence = silence_threshold(30);
            let mut starting = DestinationRuntime::new(now, params(30));
            assert!(!starting.stall_if_silent(now + silence * 10, silence), "Starting has no frame yet");

            let mut rebuilding = DestinationRuntime::new(now, params(30));
            rebuilding.note_encoded_frame(true, b"idr", now);
            rebuilding.begin_rebuild(now);
            assert!(!rebuilding.stall_if_silent(now + silence * 10, silence), "a rebuild has its own bound");
        }

        #[test]
        fn a_pause_or_busy_pump_does_not_count_as_silence() {
            let now = t0();
            let silence = silence_threshold(30);
            let mut runtime = DestinationRuntime::new(now, params(30));
            runtime.note_encoded_frame(true, b"idr", now);
            // Paused for a minute, then resumed.
            runtime.restart_silence_clock(now + Duration::from_secs(60));
            assert!(!runtime.stall_if_silent(now + Duration::from_secs(60) + Duration::from_millis(500), silence));
        }

        #[test]
        fn the_silence_threshold_scales_with_a_low_framerate() {
            assert_eq!(silence_threshold(30), Duration::from_secs(3));
            assert_eq!(silence_threshold(144), Duration::from_secs(3));
            // At 1 fps a frame every second is normal; 3 frame periods = 3s,
            // at 0 (defensive) it must not divide by zero.
            assert!(silence_threshold(1) >= Duration::from_secs(3));
            assert!(silence_threshold(0) >= Duration::from_secs(3));
        }

        #[test]
        fn begin_stall_does_not_restart_an_existing_stalls_clock() {
            let now = t0();
            let mut runtime = DestinationRuntime::new(now, params(30));
            runtime.begin_stall(StallReason::SourceLost, now + Duration::from_secs(1));
            let first = runtime.state();
            runtime.begin_stall(StallReason::SourceLost, now + Duration::from_secs(5));
            assert_eq!(runtime.state(), first, "a repeated stall notification must not reset `since`");
        }

        #[test]
        fn a_failed_destination_is_terminal_against_stall_and_rebuild() {
            let now = t0();
            let mut runtime = DestinationRuntime::new(now, params(30));
            runtime.fail("encoder exploded");
            runtime.begin_stall(StallReason::SourceLost, now);
            runtime.begin_rebuild(now);
            assert!(matches!(runtime.state(), DestinationState::Failed(_)));
        }

        // -------------------------------------------------------------
        // Stall protocol pacing
        // -------------------------------------------------------------

        #[test]
        fn stall_resend_paces_at_the_configured_interval_and_only_while_stalled() {
            let now = t0();
            let mut runtime = DestinationRuntime::new(now, params(30));
            runtime.note_encoded_frame(true, b"cached-idr", now);

            // Not stalled: nothing to re-send, however often it's polled.
            assert!(runtime.stall_resend_due(now).is_none());

            runtime.begin_stall(StallReason::SourceChanged, now);
            // First poll after entering the stall fires immediately, so the
            // advisory flag reaches the viewer promptly.
            assert_eq!(runtime.stall_resend_due(now).as_deref(), Some(&b"cached-idr"[..]));
            // Too soon.
            assert!(runtime.stall_resend_due(now + STALL_RESEND_INTERVAL / 2).is_none());
            // Due again.
            assert_eq!(
                runtime.stall_resend_due(now + STALL_RESEND_INTERVAL).as_deref(),
                Some(&b"cached-idr"[..])
            );

            // Recovery stops the re-sends.
            runtime.note_encoded_frame(true, b"fresh", now + Duration::from_secs(9));
            assert!(runtime.stall_resend_due(now + Duration::from_secs(20)).is_none());
        }

        #[test]
        fn a_stall_before_any_idr_was_ever_cached_sends_nothing() {
            let now = t0();
            let mut runtime = DestinationRuntime::new(now, params(30));
            runtime.begin_stall(StallReason::SourceLost, now);
            assert!(
                runtime.stall_resend_due(now).is_none(),
                "with no cached IDR there is nothing decodable to re-send — must not send garbage"
            );
        }

        // -------------------------------------------------------------
        // The wire-PTS invariant
        // -------------------------------------------------------------

        /// The invariant, stated directly: wire PTS must never go backwards,
        /// including across a pipeline restart that resets buffer PTS to 0.
        #[test]
        fn wire_pts_never_goes_backwards_across_a_simulated_restart() {
            let epoch = t0();
            let mut runtime = DestinationRuntime::new(epoch, params(30));
            runtime.on_pipeline_start(0, epoch);

            let mut sent = Vec::new();

            // 3 seconds of normal capture at 30fps: buffer PTS climbing from 0.
            for frame in 0..90u64 {
                sent.push(runtime.wire_pts_from_buffer(frame * 33_333));
            }
            let before_restart = *sent.last().unwrap();

            // The capture source is switched: 2s of downtime during which the
            // stall protocol keeps re-sending on the epoch clock.
            let restart_at = epoch + Duration::from_secs(5);
            for tick in 0..4u64 {
                sent.push(runtime.wire_pts_from_epoch(epoch + Duration::from_millis(3_000 + tick * 500)));
            }

            // New pipeline: its running time restarts at 0. This is the exact
            // condition that, without `pts_offset_us`, would send the wire
            // clock crashing back to zero.
            runtime.on_pipeline_start(0, restart_at);
            for frame in 0..90u64 {
                sent.push(runtime.wire_pts_from_buffer(frame * 33_333));
            }

            for pair in sent.windows(2) {
                assert!(
                    pair[1] > pair[0],
                    "wire PTS went backwards or stalled: {} -> {} (the monotonic clamp is the whole point)",
                    pair[0],
                    pair[1]
                );
            }

            // Not just monotonic — the post-restart timeline must actually pick
            // up near where real time is, so the gap reads as "few frames
            // arrived", not as a 5-second replay of the past.
            let first_after_restart = sent[94];
            assert!(
                first_after_restart >= before_restart,
                "the first post-restart frame must not predate the last pre-restart one"
            );
            assert!(
                first_after_restart >= 4_500_000,
                "post-restart PTS ({first_after_restart}µs) should land near the destination's real elapsed time \
                 (~5s), not back near zero — that mapping is what makes a restart look like low framerate"
            );
        }

        /// A branch swap hands the destination a replacement branch whose
        /// timeline starts back near the *capture's* start rather than at the
        /// current running time (see [`DestinationRuntime::on_branch_swapped`]
        /// for the measurement). Monotonicity alone is not enough here: the
        /// clamp would happily emit the whole post-swap stream at +1µs per
        /// frame, which is a technically-legal timeline the viewer's pacer
        /// cannot render. The frames have to keep their real spacing.
        #[test]
        fn a_branch_swap_keeps_real_frame_spacing_when_the_new_branch_restarts_its_timeline() {
            let epoch = t0();
            let mut runtime = DestinationRuntime::new(epoch, params(30));
            runtime.on_pipeline_start(0, epoch);

            // 10 seconds of streaming at 30fps.
            let mut last_before = 0;
            for frame in 0..300u64 {
                last_before = runtime.wire_pts_from_buffer(frame * 33_333);
            }

            // The preset click: the replacement branch's own timeline starts
            // one frame period in, i.e. ten seconds behind where the old
            // branch left off.
            runtime.on_branch_swapped(33_333);

            let mut sent = Vec::new();
            for frame in 1..=90u64 {
                sent.push(runtime.wire_pts_from_buffer(frame * 33_333));
            }

            assert!(sent[0] >= last_before, "the seam must not go backwards: {last_before} -> {}", sent[0]);
            for pair in sent.windows(2) {
                let delta = pair[1] - pair[0];
                assert!(
                    (30_000..40_000).contains(&delta),
                    "post-swap frames are {delta}µs apart instead of one 30fps frame period — the wire clock \
                     is running through the monotonic clamp rather than carrying real presentation times"
                );
            }
        }

        /// The other side of the same coin: a swap whose replacement branch
        /// *does* continue the timeline must not be "corrected" into a forward
        /// jump. Re-anchoring repairs a broken seam; it is not a toll every
        /// swap pays.
        #[test]
        fn a_branch_swap_that_continues_the_timeline_leaves_the_wire_clock_alone() {
            let epoch = t0();
            let mut runtime = DestinationRuntime::new(epoch, params(30));
            runtime.on_pipeline_start(0, epoch);

            for frame in 0..300u64 {
                runtime.wire_pts_from_buffer(frame * 33_333);
            }
            let offset_before = runtime.pts_offset_us();

            // The replacement branch picks up exactly where the old one left
            // off — nothing to repair.
            runtime.on_branch_swapped(300 * 33_333);
            assert_eq!(
                runtime.pts_offset_us(),
                offset_before,
                "a seam that is already continuous must leave the offset untouched"
            );
        }

        /// The clamp is a hard guarantee, not a consequence of the offset
        /// arithmetic being right: even fed strictly *decreasing* raw values it
        /// must still emit a strictly increasing sequence.
        #[test]
        fn the_monotonic_clamp_holds_even_against_decreasing_buffer_timestamps() {
            let epoch = t0();
            let mut runtime = DestinationRuntime::new(epoch, params(30));
            runtime.on_pipeline_start(0, epoch);

            let mut last = runtime.wire_pts_from_buffer(1_000_000);
            for step in (0..20u64).rev() {
                let pts = runtime.wire_pts_from_buffer(step * 50_000);
                assert!(pts > last, "clamp failed: {last} -> {pts}");
                last = pts;
            }
        }

        #[test]
        fn the_first_frame_may_be_pts_zero() {
            let epoch = t0();
            let mut runtime = DestinationRuntime::new(epoch, params(30));
            runtime.on_pipeline_start(0, epoch);
            assert_eq!(runtime.wire_pts_from_buffer(0), 0, "the very first frame must not be forced off zero");
            assert!(runtime.wire_pts_from_buffer(0) > 0, "but the second one must advance");
        }

        #[test]
        fn on_pipeline_start_maps_the_new_running_time_onto_the_original_epoch() {
            let epoch = t0();
            let mut runtime = DestinationRuntime::new(epoch, params(30));
            runtime.on_pipeline_start(0, epoch + Duration::from_secs(10));
            assert_eq!(runtime.pts_offset_us(), 10_000_000);

            // A pipeline that had already been running for 4s when this
            // destination attached: the offset absorbs the difference.
            runtime.on_pipeline_start(4_000_000, epoch + Duration::from_secs(10));
            assert_eq!(runtime.pts_offset_us(), 6_000_000);
        }

        // -------------------------------------------------------------
        // The three-tier change model
        // -------------------------------------------------------------

        #[test]
        fn bitrate_only_changes_are_tier_one() {
            let source = SourceCaps { width: 1920, height: 1080, framerate: 60 };
            let from = params(30);
            let to = VideoParams { bitrate_kbps: 4000, ..from };
            assert_eq!(classify_change(source, from, to), ChangeTier::Bitrate);
            assert_eq!(classify_change(source, from, from), ChangeTier::Unchanged);
        }

        /// The load-bearing asymmetry: at or below the source's rate is a
        /// branch swap (the branch's own `videorate` downconverts); above it
        /// needs the source itself to run faster, which is a restart.
        #[test]
        fn fps_below_the_source_cap_swaps_and_above_it_restarts() {
            let source = SourceCaps { width: 1920, height: 1080, framerate: 60 };
            let from = params(60);

            for lower in [1u32, 15, 30, 59, 60] {
                assert_eq!(
                    classify_change(source, from, VideoParams { framerate: lower, ..from }),
                    if lower == 60 { ChangeTier::Unchanged } else { ChangeTier::BranchSwap },
                    "{lower}fps is at or below the source's 60fps and must be servable by this branch alone"
                );
            }

            for higher in [61u32, 90, 120, 240] {
                assert_eq!(
                    classify_change(source, from, VideoParams { framerate: higher, ..from }),
                    ChangeTier::SourceRestart,
                    "{higher}fps exceeds the source's 60fps — videorate cannot invent frames, so the source must restart"
                );
            }
        }

        #[test]
        fn resolution_and_backend_changes_are_tier_two() {
            let source = SourceCaps { width: 1920, height: 1080, framerate: 60 };
            let from = params(30);
            assert_eq!(
                classify_change(source, from, VideoParams { width: 1280, height: 720, ..from }),
                ChangeTier::BranchSwap
            );
            assert_eq!(
                classify_change(source, from, VideoParams { backend: EncoderBackend::Vaapi, ..from }),
                ChangeTier::BranchSwap
            );
        }

        /// The encoder tuning knobs (`tune`/`quality_level`,
        /// plus `gop_millis`) are never tier-1 live-writable even though
        /// vah264enc's `target-usage` technically is — see
        /// [`EncoderBackend::launch_fragment`]'s `Why:` note. All of them
        /// route through the same `BranchSwap` path
        /// as resolution/fps/backend changes.
        #[test]
        fn tuning_knob_changes_are_tier_two() {
            let source = SourceCaps { width: 1920, height: 1080, framerate: 60 };
            let from = params(30);
            assert_eq!(
                classify_change(source, from, VideoParams { tune: TuneMode::LowLatency, ..from }),
                ChangeTier::BranchSwap
            );
            assert_eq!(
                classify_change(source, from, VideoParams { quality_level: QualityLevel::Performance, ..from }),
                ChangeTier::BranchSwap
            );
            assert_eq!(
                classify_change(source, from, VideoParams { gop_millis: 750, ..from }),
                ChangeTier::BranchSwap
            );
            // No change at all in any of the four: still `Unchanged`.
            assert_eq!(classify_change(source, from, from), ChangeTier::Unchanged);
        }

        /// A codec change (H.264 -> H.265/AV1) is also tier 2 — see
        /// `classify_change`'s `Why:` note on `to.codec != from.codec`.
        #[test]
        fn codec_changes_are_tier_two() {
            let source = SourceCaps { width: 1920, height: 1080, framerate: 60 };
            let from = params(30);
            assert_eq!(
                classify_change(source, from, VideoParams { codec: VideoCodec::H265, ..from }),
                ChangeTier::BranchSwap
            );
            assert_eq!(
                classify_change(source, from, VideoParams { codec: VideoCodec::Av1, ..from }),
                ChangeTier::BranchSwap
            );
        }

        /// A resolution change that *also* raises fps past the source cap is
        /// tier 3, not tier 2 — the fps check has to win.
        #[test]
        fn an_fps_increase_dominates_a_simultaneous_resolution_change() {
            let source = SourceCaps { width: 1920, height: 1080, framerate: 30 };
            let from = params(30);
            let to = VideoParams { width: 1280, height: 720, framerate: 120, ..from };
            assert_eq!(classify_change(source, from, to), ChangeTier::SourceRestart);
        }

        // -------------------------------------------------------------
        // Never upscale
        // -------------------------------------------------------------

        #[test]
        fn resolution_is_clamped_down_to_the_source_and_never_up() {
            let source = SourceCaps { width: 1920, height: 1080, framerate: 60 };

            // Below native: untouched.
            let down = clamp_to_source(VideoParams { width: 1280, height: 720, ..params(30) }, source);
            assert_eq!((down.width, down.height), (1280, 720));

            // Exactly native: untouched.
            let exact = clamp_to_source(VideoParams { width: 1920, height: 1080, ..params(30) }, source);
            assert_eq!((exact.width, exact.height), (1920, 1080));

            // Above native on both axes: clamped to native.
            let up = clamp_to_source(VideoParams { width: 3840, height: 2160, ..params(30) }, source);
            assert_eq!((up.width, up.height), (1920, 1080), "must never upscale");
        }

        /// Clamping proportionally, not per-axis — a per-axis `min` would
        /// silently stretch the picture when only one axis overshoots.
        #[test]
        fn clamping_preserves_aspect_ratio_when_only_one_axis_overshoots() {
            let source = SourceCaps { width: 1920, height: 1080, framerate: 60 };
            let clamped = clamp_to_source(VideoParams { width: 3840, height: 1080, ..params(30) }, source);
            assert_eq!((clamped.width, clamped.height), (1920, 540), "32:9 input must stay 32:9, not become 16:9");
            assert!(clamped.width <= source.width && clamped.height <= source.height);
        }

        #[test]
        fn clamping_leaves_framerate_to_the_tier_model_but_enforces_pipeline_bounds() {
            let source = SourceCaps { width: 1920, height: 1080, framerate: 30 };
            // Above the *source's* rate is legal here — it's a SourceRestart,
            // not something to clamp away.
            assert_eq!(clamp_to_source(params(120), source).framerate, 120);
            // Above the *pipeline's* hard ceiling is not.
            assert_eq!(clamp_to_source(params(10_000), source).framerate, MAX_FRAMERATE);
            assert_eq!(clamp_to_source(params(0), source).framerate, MIN_FRAMERATE);
        }

        #[test]
        fn an_unnegotiated_source_size_clamps_nothing() {
            let source = SourceCaps { width: 0, height: 0, framerate: 30 };
            let out = clamp_to_source(VideoParams { width: 3840, height: 2160, ..params(30) }, source);
            assert_eq!((out.width, out.height), (3840, 2160));
        }

        // -------------------------------------------------------------
        // Resolution tiers (target heights, width follows the source's aspect)
        // -------------------------------------------------------------

        fn src(width: u32, height: u32) -> SourceCaps {
            SourceCaps { width, height, framerate: 60 }
        }

        #[test]
        fn a_tier_is_a_target_height_with_the_width_following_the_source_aspect() {
            assert_eq!(size_for_tier(src(2560, 1440), 720), (1280, 720));
            assert_eq!(size_for_tier(src(1920, 1080), 720), (1280, 720));
            assert_eq!(size_for_tier(src(2560, 1440), 1080), (1920, 1080));
            assert_eq!(size_for_tier(src(3440, 1440), 1080), (2580, 1080), "ultrawide keeps 21:9");
            assert_eq!(size_for_tier(src(3840, 2160), 1440), (2560, 1440));
        }

        #[test]
        fn the_width_is_rounded_to_an_even_number() {
            // 1366x768 @720: 1280.9 -> 1280 (nearest even), never odd.
            let (w, h) = size_for_tier(src(1366, 768), 720);
            assert_eq!((w % 2, h), (0, 720));
            // 1000x1000 @720 is square.
            assert_eq!(size_for_tier(src(1000, 1000), 720), (720, 720));
            // 1001x700 @ 350: 500.5 -> an even neighbour.
            let (w, _) = size_for_tier(src(1001, 700), 350);
            assert_eq!(w % 2, 0);
        }

        #[test]
        fn native_and_a_tier_that_is_not_smaller_than_the_source_send_the_source_size() {
            assert_eq!(size_for_tier(src(1920, 1080), 0), (1920, 1080));
            // A window can have an odd size; the encoder never gets one (software x264 refuses it).
            assert_eq!(size_for_tier(src(1001, 701), 0), (1000, 700));
            assert_eq!(size_for_tier(src(1001, 701), 1440), (1000, 700));
            assert_eq!(size_for_tier(src(1920, 1080), 1440), (1920, 1080), "never upscale");
            assert_eq!(size_for_tier(src(1920, 1080), 1080), (1920, 1080), "same height: nothing to do");
            assert_eq!(size_for_tier(src(0, 0), 720), (0, 0), "unknown source: whatever it is");
        }

        #[test]
        fn a_tier_is_effective_only_below_the_source_height_and_always_before_the_source_is_known() {
            assert!(tier_is_effective(720, 1080) && tier_is_effective(1080, 1440));
            assert!(!tier_is_effective(1080, 1080) && !tier_is_effective(1440, 1080));
            assert!(!tier_is_effective(0, 1080), "Native changes nothing");
            assert!(RESOLUTION_TIERS.iter().all(|t| tier_is_effective(*t, 0)), "unknown source: all offered");
        }

        #[test]
        fn a_tier_switch_is_a_branch_swap() {
            let source = SourceCaps { width: 1920, height: 1080, framerate: 60 };
            let from = params(30);
            let (w, h) = size_for_tier(source, 720);
            assert_eq!(classify_change(source, from, VideoParams { width: w, height: h, ..from }), ChangeTier::BranchSwap);
        }

        #[test]
        fn the_tier_of_a_destination_is_read_back_from_its_size_and_the_saved_choice() {
            let source = src(1920, 1080);
            let p = |w, h| VideoParams { width: w, height: h, ..params(30) };
            assert_eq!(tier_of(p(1280, 720), source, 0), 720);
            assert_eq!(tier_of(p(1920, 1080), source, 0), 0, "native stays native");
            // Native only because the saved 1440p could not apply: the choice is kept.
            assert_eq!(tier_of(p(1920, 1080), source, 1440), 1440);
            // Native while a tier that could apply is saved: the stream wins.
            assert_eq!(tier_of(p(1920, 1080), source, 720), 0);
            assert_eq!(tier_of(p(0, 0), source, 720), 720, "size unknown: the saved choice");
            // A proportional rescale after the source grew (720p of 1080p -> 960 of 1440): no tier, keep the stored one.
            let grown = SourceCaps { width: 2560, height: 1440, ..source };
            assert_eq!(tier_of(p(1706, 960), grown, 720), 720, "a stray height is not a tier");
            assert_eq!(tier_of(p(1706, 960), grown, 0), 0);
            assert_eq!(tier_of(p(1280, 720), grown, 1080), 720, "a real tier height still wins");
        }

        #[test]
        fn a_value_from_a_file_that_is_no_tier_clamps_to_native() {
            assert_eq!([0, 720, 900, 1080, 1440, 2160].map(clamp_tier), [0, 720, 0, 1080, 1440, 0]);
        }

        #[test]
        fn the_source_runs_at_the_max_fps_any_destination_needs() {
            assert_eq!(required_source_framerate([30, 60, 15]), 60);
            assert_eq!(required_source_framerate([30]), 30);
            assert_eq!(required_source_framerate([]), DEFAULT_FRAMERATE);
            assert_eq!(required_source_framerate([1_000]), MAX_FRAMERATE);
        }
    }
}

// ---------------------------------------------------------------------
// Dynamic tee branches (multi-destination fan-out)
// ---------------------------------------------------------------------

/// Dynamically adds/removes/swaps encode branches on a live capture
/// pipeline's shared `tee` at runtime — see this module's doc comment's
/// "Dynamic tee branches" section for how this fits the multi-room plan.
///
/// This module is deliberately narrow: it knows how to attach/detach a
/// self-contained encode chain to an already-built [`gst::Pipeline`]'s `tee`
/// element, and nothing about *why* a branch is being added/removed/swapped
/// or which room/`Destination` it belongs to — that's app-level state a
/// later stage owns. It intentionally does not depend on `ui.rs`:
/// [`BranchId`] is this module's own opaque identifier, not `ui.rs`'s
/// `DestinationId` — a caller wiring this up against real destinations
/// passes whatever `u32` it likes (e.g. a `DestinationId`'s inner value).
pub mod branch {
    use super::*;

    /// Opaque per-branch identifier, meaningful only to this module's caller
    /// (see this module's doc comment) — used purely to give each branch's
    /// GStreamer elements distinct, greppable names (`GST_DEBUG` dumps,
    /// `pipeline.by_name(...)` while debugging), never looked up or
    /// interpreted by this module itself.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct BranchId(pub u32);

    /// What one dynamically-added encode branch should produce — independent
    /// of every other branch on the same tee, since each branch gets its own
    /// `queue`/`videoconvert`/`videoscale`/`videorate`/encoder/`appsink`
    /// chain (see [`add_branch`]).
    #[derive(Debug, Clone, Copy)]
    pub struct EncodeSettings {
        pub width: u32,
        pub height: u32,
        pub framerate: u32,
        pub bitrate_kbps: u32,
        pub backend: EncoderBackend,
        /// See [`super::TuneMode`].
        pub tune: TuneMode,
        /// See [`super::QualityLevel`].
        pub quality_level: QualityLevel,
        /// See [`super::destination::VideoParams::gop_millis`].
        pub gop_millis: u32,
        /// See [`super::VideoCodec`].
        pub codec: VideoCodec,
    }

    /// A branch whose encoder chain returned a flow error (task #137).
    ///
    /// `Why:` a `GST_FLOW_ERROR` from inside a branch (measured: `vaav1enc` failing to map its coded
    /// buffer for a frame bigger than the buffer GStreamer sized from the AV1 level) travels *upstream*
    /// through the branch's leaky queue and the shared `tee` into `pipewiresrc`, which then stops its
    /// streaming task with `Internal data stream error (-5)`. The bus only ever sees the source's and the
    /// pre-tee queue's message, so the error looked like a lost portal source and every destination paid
    /// a full portal restart (and, with the restart schedule, up to 10 s of Recovering). The branch's
    /// entry probe now catches the error at its own door (see [`branch_entry_probe`]) so the tee never
    /// sees it, and records here which element returned it; the destination's pump rebuilds just this
    /// branch.
    #[derive(Default)]
    pub(super) struct BranchFailure {
        pub(super) reason: Mutex<Option<String>>,
        notify: tokio::sync::Notify,
    }

    impl BranchFailure {
        pub(super) fn record(&self, reason: String) -> bool {
            let mut slot = self.reason.lock().unwrap();
            if slot.is_some() {
                return false;
            }
            *slot = Some(reason);
            drop(slot);
            self.notify.notify_one();
            true
        }

        pub(super) fn is_set(&self) -> bool {
            self.reason.lock().unwrap().is_some()
        }

        /// Completes when the branch failed (a stored permit: not lost if it fires before this is awaited).
        pub async fn failed(&self) {
            self.notify.notified().await
        }
    }

    /// The element of a branch chain that returned the flow error, found from the pads' last flow
    /// returns. An error returned by element N's chain function is stored as the last flow return of
    /// the src pad of element N-1 (and of every one upstream of it), so the culprit is the peer after
    /// the last src pad that holds an error. `first_src` is the src pad of the branch's entry queue.
    pub(super) fn failing_element(first_src: &gst::Pad) -> String {
        let is_error = |pad: &gst::Pad| matches!(pad.last_flow_result(), Err(gst::FlowError::Error | gst::FlowError::NotNegotiated));
        let (mut culprit, mut pad) = (None, first_src.clone());
        let mut hops = 0;
        while is_error(&pad) && hops < 32 {
            hops += 1;
            let Some(next) = pad.peer().and_then(|p| p.parent_element()) else { break };
            culprit = Some(next.clone());
            match next.static_pad("src") {
                Some(src) => pad = src,
                None => break,
            }
        }
        match culprit {
            Some(e) => format!("{} ({})", e.name(), e.factory().map(|f| f.name().to_string()).unwrap_or_default()),
            None => "unknown element".to_string(),
        }
    }

    /// The probe on a branch's entry pad: counts the frames offered and shields the tee from a branch
    /// whose encoder chain failed (see [`BranchFailure`]).
    pub(super) fn branch_entry_probe(
        counter: Arc<AtomicU64>,
        failure: Arc<BranchFailure>,
        queue_src: Option<gst::Pad>,
        id: BranchId,
    ) -> impl Fn(&gst::Pad, &mut gst::PadProbeInfo) -> gst::PadProbeReturn + Send + Sync + 'static {
        move |_pad, _info| {
            if failure.is_set() {
                return gst::PadProbeReturn::Drop;
            }
            if let Some(src) = &queue_src
                && matches!(src.last_flow_result(), Err(gst::FlowError::Error | gst::FlowError::NotNegotiated))
            {
                let element = failing_element(src);
                tracing::warn!(
                    "encode branch {id:?}: {element} returned a flow error ({:?}); the branch is cut off from the capture and will be rebuilt",
                    src.last_flow_result()
                );
                failure.record(element);
                return gst::PadProbeReturn::Drop;
            }
            counter.fetch_add(1, Ordering::Relaxed);
            gst::PadProbeReturn::Ok
        }
    }

    /// A live encode branch built by [`add_branch`]: a `gst::Bin` already
    /// added to its pipeline and linked to a tee request pad, plus
    /// everything [`remove_branch`] needs to tear it back down.
    ///
    /// # Reading this branch's encoded output
    ///
    /// Use [`EncodeBranch::next_sample`] (async) or, for a synchronous poll,
    /// `appsink.try_pull_sample(..)`. **Do not call `appsink.stream()`
    /// yourself.**
    ///
    /// `Why:` `gst_app::AppSink::stream()` is not a view onto the appsink —
    /// it *installs* callbacks via `gst_app_sink_set_callbacks`, which
    /// **replaces** whatever callback set was there before, and its `Drop`
    /// impl (on the `v1_18`-feature-off build this crate pins) resets the
    /// appsink's callbacks to an empty set. So two `stream()` calls on one
    /// appsink silently break each other: the first stream's waker is
    /// unregistered by the second, and dropping either one leaves the
    /// survivor parked indefinitely — it only ever wakes again by luck, because
    /// `AppSinkStream::poll_next` opportunistically `try_pull_sample`s before
    /// parking. That is exactly the collision that would happen here, because
    /// [`remove_branch`] must itself drain the appsink to EOS while a
    /// production reader is already consuming it. The fix is structural
    /// rather than a rule to remember: this field is the branch's **one and
    /// only** `AppSinkStream`, created lazily on first use and reused by
    /// everyone — including [`remove_branch`], which receives it by owning the
    /// whole `EncodeBranch`. Handing the branch to `remove_branch` *is* the
    /// reader's handoff; there is no window in which two live streams exist.
    pub struct EncodeBranch {
        pub id: BranchId,
        pub appsink: gst_app::AppSink,
        bin: gst::Bin,
        tee_pad: gst::Pad,
        /// This branch's own encoder (the element, or the helper process running it), kept so its
        /// `bitrate` can be written live — the plan doc's tier-1 change (see
        /// [`super::destination::ChangeTier::Bitrate`]) and what the
        /// Absolute-Maximum bandwidth allocator drives once per second.
        encoder: BranchEncoder,
        /// This branch's own `valve`, gating everything downstream of the
        /// tee's `queue`. Per-branch rather than one shared valve on the
        /// capture: subscriber counts are per *stream*, so one destination
        /// dropping to zero subscribers must pause only its own encoder, not
        /// every destination fed by the same capture.
        valve: gst::Element,
        /// See the type's doc comment — created at most once per branch.
        stream: Option<gst_app::app_sink::AppSinkStream>,
        /// Frames that reached this branch (counted on its sink pad, before
        /// the leaky queue): what [`super::destination::stall_verdict`] reads.
        offered: Arc<AtomicU64>,
        /// Set (once) when the branch's own encoder chain returned a flow error (see [`BranchFailure`]).
        failure: Arc<BranchFailure>,
        /// The backend this branch was *actually* built with: differs from the
        /// requested [`EncodeSettings::backend`] when
        /// [`add_branch_with_fallback`] / [`add_branch_live_waiting`] fell back
        /// from VA to x264 for this branch.
        backend: EncoderBackend,
        /// The codec this branch was built with (after [`after_encoder_crashes`]).
        codec: VideoCodec,
    }

    /// Where a branch's encoder runs: an element in its bin, or a helper process (row 228, `enc_helper.rs`).
    enum BranchEncoder {
        Element(gst::Element),
        #[cfg(target_os = "linux")]
        Helper(crate::enc_helper::HelperGuard),
    }

    impl EncodeBranch {
        /// See the `backend` field. The destination runtime records it
        /// ([`super::destination::DestinationRuntime::actual_backend`]) so the
        /// UI can show the settings that apply to what is really encoding.
        pub fn backend(&self) -> EncoderBackend {
            self.backend
        }

        /// Tier-1 change: write this branch's encoder bitrate live. Both
        /// `x264enc` and `vah264enc` take `bitrate` in kbit/s and accept the
        /// write while `Playing` (see [`super::EncoderBackend::launch_fragment`]).
        pub fn set_bitrate_kbps(&self, bitrate_kbps: u32) {
            match &self.encoder {
                BranchEncoder::Element(e) => e.set_property("bitrate", bitrate_kbps),
                #[cfg(target_os = "linux")]
                BranchEncoder::Helper(h) => h.set_bitrate_kbps(bitrate_kbps),
            }
        }

        /// The codec this branch encodes (what was built, after [`after_encoder_crashes`]).
        pub fn codec(&self) -> VideoCodec {
            self.codec
        }

        /// Why this branch's encoder process crashed, once it did (row 228): the destination pump moves
        /// the destination to H.264 on it. `None` for an in-process encoder and for an ordinary failure.
        pub fn encoder_crash(&self) -> Option<String> {
            match &self.encoder {
                BranchEncoder::Element(_) => None,
                #[cfg(target_os = "linux")]
                BranchEncoder::Helper(h) => h.crash(),
            }
        }

        /// Whether this branch's encoder helper could not start at all (`enc_helper::HelperGuard::unusable`).
        pub fn encoder_helper_unusable(&self) -> bool {
            match &self.encoder {
                BranchEncoder::Element(_) => false,
                #[cfg(target_os = "linux")]
                BranchEncoder::Helper(h) => h.unusable(),
            }
        }

        /// The encoder helper's process id, if this branch's encoder runs in one.
        pub fn encoder_pid(&self) -> Option<u32> {
            match &self.encoder {
                BranchEncoder::Element(_) => None,
                #[cfg(target_os = "linux")]
                BranchEncoder::Helper(h) => Some(h.pid()),
            }
        }

        /// Connects this branch to its destination's motion data (row 241): the encoder helper's frame hand-over offers its frames to
        /// the estimator while somebody wants motion data. A branch whose frames cannot reach the estimator (an encoder inside the app,
        /// the software encoder) tells the destination why, which makes the offer "not possible" with that reason. Call it for every new
        /// branch (the first one and each swap's), before it is put to use.
        pub fn attach_motion(&self, motion: &Arc<crate::motion::MotionDest>) {
            match &self.encoder {
                #[cfg(target_os = "linux")]
                BranchEncoder::Helper(h) => {
                    let generation = motion.set_branch(None);
                    h.attach_motion(motion.clone(), generation);
                }
                BranchEncoder::Element(_) => {
                    let why = if self.backend == EncoderBackend::Software {
                        "software encoder: its frames are in system memory"
                    } else {
                        "the encoder runs inside the app, not in a helper process"
                    };
                    motion.set_branch(Some(why.to_string()));
                }
            }
        }

        /// Why this branch's encoder chain died, once it did (see [`BranchFailure`]).
        pub fn failure_reason(&self) -> Option<String> {
            self.failure.reason.lock().unwrap().clone()
        }

        /// The branch's failure latch, for a caller that must wait on it while using the branch.
        pub(super) fn failure(&self) -> Arc<BranchFailure> {
            self.failure.clone()
        }

        /// Frames offered to this branch so far — see the `offered` field.
        pub fn offered_frames(&self) -> u64 {
            self.offered.load(Ordering::Relaxed)
        }

        /// Current value of the encoder's `bitrate` property, read back off
        /// the live element — the ground truth a bitrate write is checked
        /// against (used by this module's tests, and useful for diagnosing a
        /// write that silently didn't take).
        pub fn bitrate_kbps(&self) -> u32 {
            match &self.encoder {
                BranchEncoder::Element(e) => e.property::<u32>("bitrate"),
                #[cfg(target_os = "linux")]
                BranchEncoder::Helper(h) => h.bitrate_kbps(),
            }
        }

        /// Pause (`true`) or resume (`false`) this branch's encoder by
        /// dropping raw buffers at its `valve`, before they ever reach the
        /// encoder. See [`super::set_valve_drop`] for the read-back
        /// diagnostic this delegates to.
        pub fn set_paused(&self, paused: bool, stream_id: u8) {
            super::set_valve_drop(&self.valve, paused, stream_id);
        }

        /// The pad to push an upstream force-key-unit event from for *this*
        /// branch (see [`super::force_keyframe`]): its appsink's sink pad, so
        /// the event travels upstream through exactly this branch's encoder
        /// and no other branch's.
        pub fn keyframe_pad(&self) -> Option<gst::Pad> {
            self.appsink.static_pad("sink")
        }
        /// This branch's single `AppSinkStream`, created on first use. See the
        /// type's doc comment for why there must never be a second one.
        fn sample_stream(&mut self) -> &mut gst_app::app_sink::AppSinkStream {
            if self.stream.is_none() {
                self.stream = Some(self.appsink.stream());
            }
            self.stream.as_mut().expect("just populated above")
        }

        /// Next encoded access unit from this branch, or `None` once the
        /// branch has reached EOS. Cancel-safe in a `select!` exactly like the
        /// underlying `AppSinkStream::next`.
        pub async fn next_sample(&mut self) -> Option<gst::Sample> {
            self.sample_stream().next().await
        }

        /// Awaits this branch's first **IDR** (a buffer without
        /// `DELTA_UNIT`), bounded by `timeout`.
        ///
        /// `Why:` "the branch produced a sample" is not the same as "the
        /// viewer can decode it". A destination is only `Live` once something
        /// decodable from *this* branch is on the wire, and the whole
        /// make-before-break flip hinges on that distinction — flipping on the
        /// first arbitrary sample could hand the viewer a delta frame
        /// referencing a GOP it never received. In practice both `x264enc` and
        /// `vah264enc` emit an IDR first, so this normally returns on the very
        /// first sample; the loop is what makes that a checked property rather
        /// than an assumption.
        pub async fn wait_for_first_idr(&mut self, timeout: Duration) -> Result<gst::Sample> {
            tokio::time::timeout(timeout, async {
                while let Some(sample) = self.next_sample().await {
                    let is_idr = sample
                        .buffer()
                        .map(|b| !b.flags().contains(gst::BufferFlags::DELTA_UNIT))
                        .unwrap_or(false);
                    if is_idr {
                        return Some(sample);
                    }
                }
                None
            })
            .await
            .map_err(|_| anyhow!("encode branch produced no IDR within {timeout:?}"))?
            .ok_or_else(|| anyhow!("encode branch ended before producing an IDR"))
        }
    }

    /// Process-wide counter for generating element/bin names that are
    /// distinct across every branch this process ever creates, regardless of
    /// [`BranchId`] (which a caller could reuse or which could collide
    /// across independent captures/pipelines).
    ///
    /// `Why:` `GstBin::by_name` searches recursively into child bins, so two
    /// branches sharing the literal name `"sink"` for their `appsink` (the
    /// same name the pipeline's *fixed* encoder branch already uses — see
    /// [`build_pipeline`]) would make `pipeline.by_name("sink")` ambiguous
    /// the moment more than one branch coexists on the same pipeline. A
    /// monotonic, never-reused counter rules that out entirely, at the cost
    /// of names that don't reveal which `BranchId`/destination they belong
    /// to on their own — acceptable since this module never looks elements
    /// up by name itself; it keeps direct `gst::Bin`/`gst::Pad`/`AppSink`
    /// handles instead (see [`EncodeBranch`]).
    static NEXT_BRANCH_INDEX: AtomicU32 = AtomicU32::new(0);

    fn next_branch_index() -> u32 {
        NEXT_BRANCH_INDEX.fetch_add(1, Ordering::Relaxed)
    }

    /// A frame-rate **cap** for one encode branch: admits buffers so that at
    /// most `fps` per second get through, never inventing any, and never
    /// bursting to "catch up" after the branch was blocked or paused.
    ///
    /// `Why this instead of `videorate drop-only=true` (measured, #39):`
    /// videorate's drop-only mode keeps an output grid (`next_ts`, advanced by
    /// one frame period per frame it passes) and passes every frame whose
    /// timestamp is at or past the grid. If the branch is blocked for a while
    /// (a saturated encoder pushing back, or a paused `valve`), the grid falls
    /// behind real time, and afterwards *every* frame passes until it has
    /// caught up: a 30 fps cap on a 60 fps source ran at 66, 60 and 54 fps in
    /// the three half-seconds after a 1.5 s block. That is the "fps shoots up
    /// to 300+" class of bug this module has fixed before. This type is the
    /// same grid, plus one rule: a frame that arrives more than one period
    /// behind the grid resynchronises it instead of being chased.
    ///
    /// `Why half a period of tolerance:` a frame that arrives slightly early
    /// still counts for the grid slot it is nearest to (round to nearest,
    /// like videorate), so a 280 fps source into a 240 fps cap yields 240, not
    /// the 140 that "pass only if a full period has elapsed since the last
    /// one" would. The grid advances by exactly one period per admitted frame,
    /// so the long-run rate is `min(source rate, fps)`.
    ///
    /// The first frame ever admitted anchors the grid at its own timestamp, so a
    /// branch added to a long-running capture is not judged against the
    /// capture's (much older) segment start. `videorate` needed `skip-to-first`
    /// for that; without it a 30 fps branch burst to 76 fps (3 s into a capture)
    /// and 181 fps (10 s) after a preset change.
    #[derive(Debug, Clone)]
    pub struct RateCap {
        period_ns: u64,
        next_ns: Option<u64>,
    }

    impl RateCap {
        /// A buffer further ahead of the grid than this is a timeline restart
        /// (a new segment), not a fast source: resynchronise on it.
        const RESYNC_AHEAD_NS: u64 = 1_000_000_000;

        pub fn new(fps: u32) -> Self {
            RateCap { period_ns: 1_000_000_000 / u64::from(fps.max(1)), next_ns: None }
        }

        /// Whether the buffer stamped `pts_ns` is admitted.
        pub fn admit(&mut self, pts_ns: u64) -> bool {
            let Some(next) = self.next_ns else {
                self.next_ns = Some(pts_ns + self.period_ns);
                return true;
            };
            if next > pts_ns + Self::RESYNC_AHEAD_NS {
                self.next_ns = Some(pts_ns + self.period_ns);
                return true;
            }
            if pts_ns + self.period_ns / 2 < next {
                return false;
            }
            self.next_ns = Some(if pts_ns > next + self.period_ns { pts_ns + self.period_ns } else { next + self.period_ns });
            true
        }
    }

    /// Requests a new pad from `tee` and builds+links a fresh, independent
    /// encode branch onto it: `queue leaky=downstream max-size-buffers=2 !
    /// videoconvert ! videoscale ! videorate ! capsfilter(format,w,h,fps) !
    /// <encoder> ! capsfilter(h264) ! appsink`, added to `pipeline` and
    /// sync'd to its current state *before* being linked to the tee — so a
    /// branch added to an already-`Playing` pipeline starts flowing
    /// immediately instead of sitting `Null` while the tee tries to push
    /// buffers into it. On any failure after the tee pad has been requested
    /// and/or the bin added, this rolls back what it already did (removes
    /// the bin, nulls it, releases the tee pad) rather than leaking a
    /// half-wired branch into the pipeline.
    ///
    /// `id` is purely for naming (see [`BranchId`]'s doc comment); it plays
    /// no other role here.
    ///
    /// # Why `leaky=downstream max-size-buffers=2` is not optional
    ///
    /// `Why:` this is the exact fix that resolved this pipeline's own
    /// "freezes solid under sustained motion" bug on the *original* fixed
    /// encoder branch (see [`ENCODER_QUEUE_MAX_BUFFERS`]'s doc comment and
    /// [`build_pipeline`]'s doc comment for the full incident writeup): a
    /// plain `queue` defaults to non-leaky with a 10MB byte cap, which a real
    /// capture source's variable, motion-driven raw-frame rate can fill in a
    /// fraction of a second — once full, a non-leaky queue *blocks* rather
    /// than drops, and that block propagates upstream through the shared
    /// `tee` to the capture source itself, stalling every other branch on
    /// the same tee too, not just this one. Every dynamically-added branch
    /// shares that same upstream `tee` and capture source, so it is exactly
    /// as exposed to that failure mode as the original branch was — using
    /// the identical `leaky=downstream`/bounded-buffers discipline here is
    /// what keeps one slow or misbehaving destination's branch from ever
    /// being able to stall every other destination sharing this capture.
    /// This is non-negotiable for any *new* branch this module (or a future
    /// caller) ever builds.
    ///
    /// # Why a `videoconvert` here, beyond the plan doc's literal chain
    ///
    /// The pipeline's single `tee` carries one negotiated raw-video format
    /// shared by every branch already on it (whichever branch's requested
    /// caps "win" the negotiation through the shared `videoconvert` upstream
    /// of the tee — see this module's parent doc comment). A
    /// dynamically-added branch's [`EncodeSettings::backend`] can differ
    /// from whatever format is already flowing through the tee (e.g. a
    /// per-destination VAAPI-vs-software choice, expected in a later stage
    /// per the plan doc) — without its own `videoconvert`, a branch
    /// requesting a format the tee isn't already carrying would simply fail
    /// to negotiate. The existing preview branch already
    /// establishes this exact pattern for the same reason (it needs RGB, not
    /// whatever the tee happens to carry) — this branch follows it too,
    /// rather than assuming its [`EncodeSettings::backend`] always happens
    /// to match whichever branch won the tee's format negotiation first.
    pub fn add_branch(
        pipeline: &gst::Pipeline,
        tee: &gst::Element,
        id: BranchId,
        settings: EncodeSettings,
    ) -> Result<EncodeBranch> {
        // This session's encoder crashes first (row 228): a codec whose VA encoder crashed is not built again.
        let (backend, codec) = after_encoder_crashes(settings.backend, settings.codec);
        if (backend, codec) != (settings.backend, settings.codec) {
            tracing::warn!(
                "encode branch {id:?}: {:?} via {:?} crashed earlier in this session; building {codec:?} via {backend:?} instead",
                settings.codec,
                settings.backend
            );
        }
        let settings = EncodeSettings { backend, codec, ..settings };
        // A VA encoder runs in a helper process (`enc_helper.rs`) when this machine's encoder imports DMA-BUF
        // NV12; if starting the helper fails, the encoder runs in this process as before.
        #[cfg(target_os = "linux")]
        if settings.backend == EncoderBackend::Vaapi
            && crate::enc_helper::enabled()
            && let Some(drm_format) = crate::enc_helper::dmabuf_nv12_format(vaapi_encoder_element(settings.codec))
        {
            match build_branch(pipeline, tee, id, settings, Some(&drm_format)) {
                Ok(branch) => return Ok(branch),
                Err(e) => tracing::warn!("encode branch {id:?}: the encoder helper could not be set up ({e:#}); encoding in this process"),
            }
        }
        build_branch(pipeline, tee, id, settings, None)
    }

    /// [`add_branch`]'s body: `helper_drm_format` set = the encoder runs in a helper process fed DMA-BUF
    /// frames of that `drm-format` (see `enc_helper.rs`); `None` = the encoder element sits in the bin.
    fn build_branch(
        pipeline: &gst::Pipeline,
        tee: &gst::Element,
        id: BranchId,
        settings: EncodeSettings,
        helper_drm_format: Option<&str>,
    ) -> Result<EncodeBranch> {
        let index = next_branch_index();
        // Defensive clamp, mirroring `build_pipeline`'s own — see
        // `MAX_FRAMERATE`'s doc comment for why this can never be skipped.
        let framerate = settings.framerate.clamp(MIN_FRAMERATE, MAX_FRAMERATE);
        // `settings.gop_millis` rather than the removed `GOP_SECONDS`
        // constant directly — see [`destination::VideoParams::gop_millis`].
        // Rounds rather than truncates so a short GOP (e.g. the Gaming
        // preset's sub-second interval) doesn't get silently floored to 0
        // frames at low framerates; `.max(1)` is the hard floor `key-int-max`
        // itself needs (0 would mean "never insert a keyframe past the
        // first" — see [`MAX_FRAMERATE`]'s doc comment on the same hazard).
        let gop_frames = gop_frames(settings.gop_millis, framerate);
        let encoder = settings.backend.launch_fragment(
            settings.bitrate_kbps,
            gop_frames,
            settings.tune,
            settings.quality_level,
            settings.codec,
        );
        tracing::info!(
            "encode branch {id:?} (bin {index}) building: {:?} via the {:?} encoder{}, {}x{} at {framerate} fps, {} kbps, quality {:?}",
            settings.codec,
            settings.backend,
            if helper_drm_format.is_some() { " in a helper process" } else { "" },
            settings.width,
            settings.height,
            settings.bitrate_kbps,
            settings.quality_level
        );
        let raw_format = settings.backend.raw_format();
        // What the encoder element selected above will *actually* emit —
        // not `settings.codec` itself, since [`EncoderBackend::Software`]
        // silently always produces H.264 regardless of what was requested
        // (see [`EncoderBackend::actual_codec`]). This is what picks the
        // matching downstream caps immediately below.
        let actual_codec = settings.backend.actual_codec(settings.codec);
        // Output caps per codec — confirmed via `gst-inspect-1.0`'s SRC pad
        // template on each element (see [`VAAPI_H265_ENCODER_ELEMENT`]/
        // [`VAAPI_AV1_ENCODER_ELEMENT`]'s doc comments): `vah264enc`/
        // `vah265enc` both emit Annex-B (`stream-format=byte-stream,
        // alignment=au`), matching `x264enc`'s own output caps — only the
        // media type name differs. `vaav1enc` is fundamentally different:
        // AV1 has no Annex-B start-code framing at all, so its caps are
        // `stream-format=obu-stream,alignment=tu` (raw OBUs, one temporal
        // unit per buffer) — `decode/codec.rs` relies on exactly this
        // Annex-B-vs-OBU-stream distinction to tell an AV1 access unit apart
        // from an H.264/H.265 one with no other hint.
        let output_caps = match actual_codec {
            VideoCodec::H264 => "video/x-h264,stream-format=byte-stream,alignment=au",
            VideoCodec::H265 => "video/x-h265,stream-format=byte-stream,alignment=au",
            VideoCodec::Av1 => "video/x-av1,stream-format=obu-stream,alignment=tu",
        };
        // `Why` a size-less capsfilter when either axis is 0: 0 is this
        // codebase's "whatever the source is producing" sentinel (see
        // [`super::destination::clamp_to_source`], which treats it as "nothing
        // to clamp against"), and `width=0` in a capsfilter is not that — it's
        // an impossible constraint that fails negotiation outright. Leaving
        // both fields out entirely is what actually expresses "don't
        // downscale", letting `videoscale` pass the source resolution through.
        let scale_caps = if settings.width == 0 || settings.height == 0 {
            String::new()
        } else {
            format!(",width={},height={}", settings.width, settings.height)
        };

        let appsink_name = format!("branch_appsink_{index}");
        let bin_name = format!("branch_{index}");
        let encoder_name = format!("branch_encoder_{index}");
        let valve_name = format!("branch_valve_{index}");
        let helper_in_name = format!("branch_helper_in_{index}");
        let helper_out_name = format!("branch_helper_out_{index}");

        // `valve ... drop-mode=forward-sticky-events` right after the queue,
        // for exactly the reasons the pipeline's original fixed encoder branch
        // used one (see [`super::ENCODER_VALVE_NAME`]'s and
        // [`super::build_pipeline`]'s doc comments): pausing a destination
        // with no subscribers must stop the *encoder* burning CPU without
        // touching the shared tee or the pipeline state, and the mode must
        // forward sticky events so [`remove_branch`]'s injected EOS still
        // drains through a paused branch instead of hanging its 5s timeout.
        //
        // The target fps is a CAP, never a floor ([`RateCap`], a pad probe on
        // the valve's src pad). `Why (the #39 "3 unique fps behind a 169 fps
        // stream" bug):` the branch used to *pad* up to the target by
        // duplicating frames with `videorate drop-only=false`. When the
        // encoder cannot sustain the target (VA: H.264 ~165 fps, AV1 ~113 fps
        // at 1080p) the queue upstream drops frames, `videorate` answers each
        // gap with a run of duplicates, the encoder spends its time encoding
        // those, and the queue drops yet more real frames: a feedback loop that
        // left 3 real frames per second inside a "169 fps" stream. A cap has no
        // such loop: a slow encoder just gets fewer (all real) frames, and a
        // static screen is kept alive by `pipewiresrc`'s `keepalive-time` plus
        // the stall protocol's cached IDR, not by padding here. It also
        // removes the old pause-replay hazard (`max-duplication-time`), since
        // nothing is ever synthesised.
        //
        // The cap sits right after the valve, before the scale/convert stage,
        // so frames that will be dropped never cost a GPU/CPU pass. The
        // `capssetter` after the convert stage only stamps the cap's
        // `framerate=N/1` onto the caps: the encoder needs the real target
        // for its rate control (a variable-rate `0/1` makes `va*enc` assume
        // 30 fps and mis-size every frame), while nothing converts the rate.
        //
        // The scale/convert stage follows the capture domain
        // ([`CaptureDomain`]): on the GPU domain one `vapostproc` scales and
        // keeps the frame in VAMemory NV12 for the VA encoder (no download);
        // a software encoder branch on that tee downloads to I420 instead.
        // On the system domain it is the CPU `videoconvert ! videoscale`.
        let domain = CaptureDomain::of(pipeline);
        // With a helper the frame leaves this process as DMA-BUF NV12 in exactly the layout the helper's
        // encoder imports; `vapostproc` (the GPU's video post-processor, not its video engine) produces it.
        let helper_convert = helper_drm_format.map(|drm| {
            let dmabuf = format!("video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=(string)\"{drm}\"");
            match domain {
                CaptureDomain::Gpu => format!("! vapostproc ! {dmabuf}{scale_caps}"),
                CaptureDomain::System => {
                    format!("! videoconvert ! videoscale ! video/x-raw,format=NV12{scale_caps} ! vapostproc ! {dmabuf}")
                }
            }
        });
        let convert = match (domain, settings.backend) {
            (CaptureDomain::Gpu, EncoderBackend::Vaapi) => {
                format!("! vapostproc ! video/x-raw(memory:VAMemory),format=NV12{scale_caps}")
            }
            (CaptureDomain::Gpu, EncoderBackend::Software) => {
                format!("! vapostproc ! video/x-raw,format={raw_format}{scale_caps}")
            }
            (CaptureDomain::System, _) => {
                format!("! videoconvert ! videoscale ! video/x-raw,format={raw_format}{scale_caps}")
            }
        };
        // The encoded-side appsink must never drop: it used to be
        // `drop=true`, which discards the *oldest* queued access unit, i.e.
        // possibly the IDR a new viewer needs or a reference frame the next
        // P-frames depend on. All load shedding happens in the raw-frame
        // `queue leaky=downstream` above (which drops the oldest *raw* frame);
        // if the consumer ever stalls, the encoder blocks and that queue
        // absorbs it.
        let description = match &helper_convert {
            None => format!(
                "queue leaky=downstream max-size-buffers={ENCODER_QUEUE_MAX_BUFFERS} \
                 ! valve name={valve_name} drop=false drop-mode=forward-sticky-events \
                 {convert} \
                 ! capssetter caps=video/x-raw,framerate={framerate}/1 join=true replace=false \
                 ! {encoder} name={encoder_name} \
                 ! {output_caps} \
                 ! appsink name={appsink_name} emit-signals=false sync=false async=false max-buffers=8 drop=false"
            ),
            // Two chains in one bin: frames into the helper's appsink, access units out of its appsrc. The
            // framerate the encoder needs is stamped by the helper ([`crate::enc_helper::Config::framerate`]).
            Some(helper_convert) => format!(
                "queue leaky=downstream max-size-buffers={ENCODER_QUEUE_MAX_BUFFERS} \
                 ! valve name={valve_name} drop=false drop-mode=forward-sticky-events \
                 {helper_convert} \
                 ! appsink name={helper_in_name} emit-signals=false sync=false async=false max-buffers=1 drop=false \
                 appsrc name={helper_out_name} is-live=true format=time do-timestamp=false block=true max-buffers=2 \
                 ! {output_caps} \
                 ! appsink name={appsink_name} emit-signals=false sync=false async=false max-buffers=8 drop=false"
            ),
        };

        // `ghost_unlinked_pads=true` auto-creates a ghost pad on the bin for
        // the one pad left unconnected inside it (the `queue`'s sink pad),
        // named after its target — `"sink"` — exactly what we need to link
        // the tee's new request pad into below.
        let bin = gst::parse::bin_from_description_with_name(&description, true, &bin_name)
            .with_context(|| format!("failed to construct encode branch bin: {description}"))?;

        let appsink = bin
            .by_name(&appsink_name)
            .ok_or_else(|| anyhow!("branch bin has no element named '{appsink_name}'"))?
            .downcast::<gst_app::AppSink>()
            .map_err(|_| anyhow!("'{appsink_name}' element is not an AppSink"))?;
        let valve = bin
            .by_name(&valve_name)
            .ok_or_else(|| anyhow!("branch bin has no element named '{valve_name}'"))?;

        let cap = Mutex::new(RateCap::new(framerate));
        valve
            .static_pad("src")
            .ok_or_else(|| anyhow!("valve '{valve_name}' has no src pad"))?
            .add_probe(gst::PadProbeType::BUFFER, move |_pad, info| {
                let Some(gst::PadProbeData::Buffer(buffer)) = &info.data else { return gst::PadProbeReturn::Ok };
                // A buffer without a timestamp cannot be paced; let it through.
                let Some(pts) = buffer.pts() else { return gst::PadProbeReturn::Ok };
                if cap.lock().unwrap().admit(pts.nseconds()) {
                    gst::PadProbeReturn::Ok
                } else {
                    gst::PadProbeReturn::Drop
                }
            })
            .ok_or_else(|| anyhow!("failed to install the frame-rate cap on '{valve_name}'"))?;

        let branch_sink_pad = bin.static_pad("sink").ok_or_else(|| {
            anyhow!("branch bin has no ghost sink pad (the queue's sink pad should have been auto-ghosted)")
        })?;

        let offered = Arc::new(AtomicU64::new(0));
        let failure = Arc::new(BranchFailure::default());
        let encoder_element = match helper_drm_format {
            None => BranchEncoder::Element(
                bin.by_name(&encoder_name).ok_or_else(|| anyhow!("branch bin has no element named '{encoder_name}'"))?,
            ),
            #[cfg(target_os = "linux")]
            Some(_) => {
                let input = bin
                    .by_name(&helper_in_name)
                    .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
                    .ok_or_else(|| anyhow!("branch bin has no appsink '{helper_in_name}'"))?;
                let output = bin
                    .by_name(&helper_out_name)
                    .and_then(|e| e.downcast::<gst_app::AppSrc>().ok())
                    .ok_or_else(|| anyhow!("branch bin has no appsrc '{helper_out_name}'"))?;
                let config = crate::enc_helper::Config {
                    encoder: encoder.clone(),
                    output_caps: output_caps.to_string(),
                    framerate,
                    label: format!("branch {id:?} {:?}", settings.codec),
                };
                let failure = failure.clone();
                let died = crate::enc_helper::Callbacks {
                    died: Box::new(move |reason| {
                        failure.record(reason);
                    }),
                };
                BranchEncoder::Helper(crate::enc_helper::spawn(config, &input, &output, settings.bitrate_kbps, died)?)
            }
            #[cfg(not(target_os = "linux"))]
            Some(_) => return Err(anyhow!("encoder helper processes exist only on Linux")),
        };
        // The entry queue's src pad: its last flow return is where a failure downstream shows first.
        let queue_src = branch_sink_pad
            .downcast_ref::<gst::GhostPad>()
            .and_then(|g| g.target())
            .and_then(|p| p.parent_element())
            .and_then(|q| q.static_pad("src"));
        branch_sink_pad
            .add_probe(gst::PadProbeType::BUFFER, branch_entry_probe(offered.clone(), failure.clone(), queue_src, id))
            .ok_or_else(|| anyhow!("failed to install the offered-frame counter on branch {id:?}"))?;

        let tee_pad = tee
            .request_pad_simple("src_%u")
            .ok_or_else(|| anyhow!("tee refused to provide a new request pad (src_%u)"))?;

        if let Err(e) = pipeline.add(&bin) {
            tee.release_request_pad(&tee_pad);
            return Err(anyhow!("failed to add encode branch bin to the pipeline: {e}"));
        }

        if let Err(e) = bin.sync_state_with_parent() {
            // Roll back rather than leaving a half-wired bin (added to the
            // pipeline, not Playing, tee pad requested but unlinked) behind.
            let _ = pipeline.remove(&bin);
            let _ = bin.set_state(gst::State::Null);
            tee.release_request_pad(&tee_pad);
            return Err(anyhow!("encode branch bin failed to sync state with its parent pipeline: {e}"));
        }

        if let Err(e) = tee_pad.link(&branch_sink_pad) {
            let _ = pipeline.remove(&bin);
            let _ = bin.set_state(gst::State::Null);
            tee.release_request_pad(&tee_pad);
            return Err(anyhow!("failed to link tee's new request pad to the encode branch: {e:?}"));
        }

        Ok(EncodeBranch {
            id,
            appsink,
            bin,
            tee_pad,
            encoder: encoder_element,
            valve,
            stream: None,
            offered,
            failure,
            backend: settings.backend,
            codec: settings.codec,
        })
    }

    /// [`add_branch`] with the same per-branch VAAPI→software fallback
    /// [`super::start_sharing_with_source`] applies to the whole pipeline:
    /// if a [`EncoderBackend::Vaapi`] branch fails to construct or link, retry
    /// once on [`EncoderBackend::Software`] rather than failing the
    /// destination.
    ///
    /// `Why per branch, not once per process:` the existing whole-pipeline
    /// fallback only ever ran while there was exactly one encoder in flight.
    /// With fan-out there are N concurrent encode sessions off one capture,
    /// and VAAPI's concurrent-session limit is small (commonly 2–4) — so the
    /// *third* destination can fail on a machine where the first two succeeded
    /// and where [`detect_encoder_backend`]'s process-wide probe still
    /// correctly reports VAAPI as available. That failure is per-branch and
    /// transient, exactly the shape a per-branch fallback handles and a
    /// process-wide probe cannot.
    pub fn add_branch_with_fallback(
        pipeline: &gst::Pipeline,
        tee: &gst::Element,
        id: BranchId,
        settings: EncodeSettings,
    ) -> Result<EncodeBranch> {
        let began = Instant::now();
        let first = add_branch(pipeline, tee, id, settings);
        tracing::info!(
            "encode branch {id:?} ({:?} encoder) build {} in {} ms",
            settings.backend,
            if first.is_ok() { "finished" } else { "failed" },
            began.elapsed().as_millis()
        );
        match first {
            Ok(branch) => Ok(branch),
            Err(e) if settings.backend == EncoderBackend::Vaapi => {
                tracing::warn!(
                    "VAAPI encode branch {id:?} failed to build ({e:#}); falling back to software for this branch only"
                );
                add_branch(pipeline, tee, id, EncodeSettings { backend: EncoderBackend::Software, ..settings })
                    .context("software fallback encode branch also failed to build")
            }
            Err(e) => Err(e),
        }
    }

    /// How long a freshly-added branch gets to emit its first IDR before it's
    /// declared non-functional. Generous relative to a 2s GOP: the very first
    /// encoded frame is always an IDR, so anything approaching this means the
    /// branch is genuinely not encoding (a VAAPI session that constructed but
    /// can't run, a starved source), not merely slow.
    pub const FIRST_IDR_TIMEOUT: Duration = Duration::from_secs(5);

    /// Bound on [`remove_branch`]'s final `pipeline.remove`/
    /// `bin.set_state(Null)`/`release_request_pad` tail — see that call
    /// site's `Why:` note. Generous (well above anything measured on real
    /// hardware) because this is a last-resort backstop, not a normal-path
    /// timing budget.
    pub const BRANCH_TEARDOWN_TIMEOUT: Duration = Duration::from_secs(10);

    /// Bound on [`construct_branch_bounded`]'s off-thread
    /// `add_branch_with_fallback` call — see that function's `Why:` note for
    /// the real, reproduced hang this closes. 20s: generous relative to
    /// everything measured on real hardware (worst case seen was ~5s, for a
    /// cold `QualityLevel::Quality` construction at a very low framerate —
    /// see `exploratory_lookahead_timing_across_framerates`), while still
    /// being a hard backstop against the class of stuck
    /// GStreamer/driver-internal state change this was written for.
    pub const BRANCH_CONSTRUCTION_TIMEOUT: Duration = Duration::from_secs(20);

    /// Runs `add_branch_with_fallback` (a synchronous, blocking-GStreamer
    /// call — `bin_from_description_with_name`/`pipeline.add`/
    /// `bin.sync_state_with_parent`/`tee_pad.link`) on a `spawn_blocking`
    /// thread, bounded by [`BRANCH_CONSTRUCTION_TIMEOUT`].
    ///
    /// `Why this exists, mirroring [`remove_branch`]'s teardown tail:` this
    /// call was the one remaining *unbounded* blocking GStreamer call in the
    /// whole swap path, made directly on whatever task/thread
    /// [`add_branch_live`] runs on (in production, [`destination_pump`]'s own
    /// task). Real-hardware reproduction (see
    /// `capture::tests::exploratory_three_sequential_swaps_heartbeat` and
    /// `end_to_end_test::late_watch_after_all_three_tuning_controls_toggled_gets_a_real_keyframe_every_time`,
    /// both `#[ignore]`d) caught this call genuinely hanging — multiple
    /// minutes, no progress — for the third of three rapid sequential
    /// `VideoParams` swaps (tune, then quality_level, then rate_control, when
    /// rate control was still a setting) on
    /// VAAPI with `rate-control=cqp` +
    /// `QualityLevel::Quality` (`target-usage=1`), even though the exact same
    /// settings applied as a single, isolated `add_branch` call were fast
    /// (tens of milliseconds) — i.e. this is triggered by cumulative
    /// VAAPI-session churn (a new hardware encode session being requested
    /// while the previous swap's session is still being torn down), not by
    /// these settings alone. A `gdb` backtrace could not be captured (this
    /// dev sandbox's `ptrace_scope` blocks attaching, even to a child of the
    /// tracer, and there is no passwordless `sudo` to lower it), but `/proc`
    /// showed the unmistakable shape of a genuine block: the tokio runtime's
    /// own thread parked in `futex_wait` while a *different* thread (a
    /// GStreamer/VAAPI-driver-internal worker, not owned by this process's
    /// async runtime) sat at 100% CPU — i.e. `sync_state_with_parent` really
    /// was waiting synchronously for something with no timeout protecting
    /// it, exactly as this project's own established pattern (every *other*
    /// blocking wait in this module — the IDR wait, the EOS drain, now the
    /// teardown tail — already has a bound) says it should never be able to.
    ///
    /// This does not "fix" whatever is slow/stuck inside GStreamer or the
    /// VAAPI driver on cumulative session churn — that's outside this
    /// module's reach. What it fixes is the blast radius: before this, that
    /// stall blocked the *entire* async runtime the destination's pump task
    /// shares with everything else (other destinations, the bus watcher,
    /// the reply channel back to the UI) for as long as it lasted — which in
    /// the reproduction above was still climbing past four minutes with no
    /// sign of ending when the process was killed. After this, the stall is
    /// confined to one `spawn_blocking` thread, the destination's own
    /// `ApplyParams` reply arrives (as a timeout error) within
    /// [`BRANCH_CONSTRUCTION_TIMEOUT`], and every other task on the runtime
    /// keeps running throughout.
    async fn construct_branch_bounded(
        pipeline: &gst::Pipeline,
        tee: &gst::Element,
        id: BranchId,
        settings: EncodeSettings,
    ) -> Result<EncodeBranch> {
        let pipeline = pipeline.clone();
        let tee = tee.clone();
        let began = Instant::now();
        let result = match tokio::time::timeout(
            BRANCH_CONSTRUCTION_TIMEOUT,
            tokio::task::spawn_blocking(move || add_branch_with_fallback(&pipeline, &tee, id, settings)),
        )
        .await
        {
            Ok(Ok(result)) => result,
            Ok(Err(join_err)) => Err(anyhow!("encode branch construction task panicked: {join_err}")),
            Err(_) => Err(anyhow!(
                "encode branch construction did not complete within {BRANCH_CONSTRUCTION_TIMEOUT:?} — a \
                 GStreamer/encoder state change appears stuck; giving up rather than blocking the caller \
                 (and everything sharing its async runtime) forever. The stuck construction thread is left \
                 to finish on its own (best-effort); it will not touch a valid tee pad the caller can see \
                 again since this branch was never returned to it"
            )),
        };
        tracing::info!(
            "encode branch {id:?} construction {} after {} ms",
            if result.is_ok() { "returned" } else { "failed or timed out" },
            began.elapsed().as_millis()
        );
        result
    }

    /// [`EncodeBranch::wait_for_first_idr`] with its outcome and wait written to the log.
    async fn first_idr_logged(branch: &mut EncodeBranch, id: BranchId, backend: EncoderBackend) -> Result<gst::Sample> {
        let began = Instant::now();
        // A branch that fails first (an encoder process that crashed, a flow error) ends the wait at once.
        let failure = branch.failure();
        let result = tokio::select! {
            r = branch.wait_for_first_idr(FIRST_IDR_TIMEOUT) => r,
            _ = failure.failed() => Err(anyhow!(
                "encode branch failed before its first keyframe ({})",
                failure.reason.lock().unwrap().clone().unwrap_or_default()
            )),
        };
        tracing::info!(
            "encode branch {id:?} ({backend:?} encoder): {} after {} ms",
            if result.is_ok() { "first keyframe arrived" } else { "no first keyframe" },
            began.elapsed().as_millis()
        );
        result
    }

    /// [`add_branch_with_fallback`], then actually wait for the branch to
    /// prove itself by producing its first IDR — falling back to software (and
    /// tearing the dud branch back down) if a VAAPI branch constructs fine but
    /// never encodes anything.
    ///
    /// `Why the second, runtime fallback:` construction success is a weak
    /// signal for hardware encode. `vah264enc` can be built and even reach
    /// `Playing` and *then* fail to produce output when the driver refuses
    /// another concurrent session — the same reason
    /// [`super::start_sharing_with_source`] doesn't trust
    /// [`probe_vaapi_encoder`] alone and re-checks against the real pipeline.
    /// This is that check, per branch.
    pub async fn add_branch_live(
        pipeline: &gst::Pipeline,
        tee: &gst::Element,
        id: BranchId,
        settings: EncodeSettings,
    ) -> Result<(EncodeBranch, gst::Sample)> {
        add_branch_live_waiting(pipeline, tee, id, settings, SourceWait::Bounded(SOURCE_FRAME_TIMEOUT)).await
    }

    /// How long [`add_branch_live`] gives an *already-running* capture to hand
    /// the tee its next buffer before giving up. With `keepalive-time` that
    /// is one frame period, so anything near this means the source is dead
    /// (not idle), and a branch swap should fail back to its old branch
    /// rather than hold the destination's pump forever.
    pub const SOURCE_FRAME_TIMEOUT: Duration = Duration::from_secs(10);

    /// How long a capture may stay silent before [`wait_for_source_frame`]
    /// starts saying so in the log.
    const SOURCE_SILENCE_WARN_AFTER: Duration = Duration::from_secs(3);

    /// How [`add_branch_live_waiting`] waits for the capture source's next
    /// buffer.
    #[derive(Debug, Clone, Copy)]
    pub enum SourceWait {
        /// Fail with an error after this long.
        Bounded(Duration),
        /// Wait as long as the capture is alive. For a destination's *first*
        /// branch and for rebuilding after a source restart, where "the
        /// screen has not changed yet" is a normal state, not a failure.
        Indefinite,
    }

    /// Resolves once the capture source has handed the `tee` a buffer —
    /// **before** the encode branch is built, so the encoder's IDR deadline
    /// ([`FIRST_IDR_TIMEOUT`]) only ever measures the encoder.
    ///
    /// # Why this exists — "sharing an idle monitor dies"
    ///
    /// `Why:` a portal `ScreenCast` stream on wlroots (`xdg-desktop-portal-wlr`
    /// over `wlr-screencopy`'s `copy_with_damage`) is **damage-driven in the
    /// strictest sense**: the compositor answers a capture request only when
    /// the output commits a new frame. On a monitor where nothing repaints it
    /// does not even answer the *first* request, so `pipewiresrc` never
    /// receives a single buffer. Measured on this machine against the real
    /// portal, DP-1 idle: `GST_DEBUG=pipewiresrc:6` shows the stream reach
    /// `streaming`, two buffers allocated, and then `popped buffer (nil)`
    /// forever; 0.0 fps at the tee for 20s. One pointer movement onto the
    /// monitor produced a frame, and from then on `keepalive-time` held a
    /// steady ~29 fps with the pointer gone.
    ///
    /// So `keepalive-time` is correct and necessary, but it can only *repeat*
    /// a buffer the element already has; it cannot conjure the first. Before
    /// this wait existed, the first destination's branch was built against a
    /// silent tee, burned its 5s IDR deadline on the hardware encoder, burned
    /// another 5s on the software retry, and the share died with "encode
    /// branch produced no IDR" — blaming the encoder for a screen that simply
    /// had not changed.
    ///
    /// Waiting is the honest behaviour: the destination stays "starting" and
    /// the share comes up the moment anything on that monitor changes. It
    /// returns an error only if `wait` is bounded and expires, or the capture
    /// pipeline is torn down underneath it (so a stopped capture never leaves
    /// this task parked forever).
    ///
    /// Implemented as a one-shot `BUFFER` probe on the tee's sink pad. In the
    /// steady state (a capture that already has a last buffer) the keepalive
    /// makes it fire within one frame period.
    pub async fn wait_for_source_frame(pipeline: &gst::Pipeline, tee: &gst::Element, wait: SourceWait) -> Result<()> {
        let pad = tee.static_pad("sink").ok_or_else(|| anyhow!("tee has no sink pad"))?;
        let (tx, mut rx) = tokio::sync::oneshot::channel::<()>();
        let tx = Mutex::new(Some(tx));
        let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let probe_fired = fired.clone();
        let probe_id = pad.add_probe(gst::PadProbeType::BUFFER, move |_pad, _info| {
            if let Some(tx) = tx.lock().unwrap().take() {
                probe_fired.store(true, Ordering::Release);
                let _ = tx.send(());
            }
            gst::PadProbeReturn::Remove
        });
        // Dropping this future (the caller gave up) must not leave a probe
        // behind on a pad that outlives it.
        struct ProbeGuard {
            pad: gst::Pad,
            id: Option<gst::PadProbeId>,
            fired: Arc<std::sync::atomic::AtomicBool>,
        }
        impl Drop for ProbeGuard {
            fn drop(&mut self) {
                if let Some(id) = self.id.take()
                    && !self.fired.load(Ordering::Acquire)
                {
                    self.pad.remove_probe(id);
                }
            }
        }
        let _guard = ProbeGuard { pad, id: probe_id, fired };

        let started = Instant::now();
        let mut warned = false;
        loop {
            tokio::select! {
                _ = &mut rx => return Ok(()),
                _ = tokio::time::sleep(Duration::from_millis(250)) => {
                    if pipeline.current_state() == gst::State::Null {
                        return Err(anyhow!("the capture was stopped before its source produced a frame"));
                    }
                    let waited = started.elapsed();
                    if let SourceWait::Bounded(limit) = wait
                        && waited >= limit
                    {
                        return Err(anyhow!("the capture source produced no frame within {limit:?}"));
                    }
                    if !warned && waited >= SOURCE_SILENCE_WARN_AFTER {
                        warned = true;
                        tracing::warn!(
                            "the capture source has produced no frame in {waited:?}: an idle monitor only \
                             delivers a frame once something on it changes; waiting rather than failing"
                        );
                    }
                }
            }
        }
    }

    /// [`add_branch_live`] with an explicit policy for how long to wait for the
    /// capture source's next buffer first — see [`wait_for_source_frame`].
    pub async fn add_branch_live_waiting(
        pipeline: &gst::Pipeline,
        tee: &gst::Element,
        id: BranchId,
        settings: EncodeSettings,
        source_wait: SourceWait,
    ) -> Result<(EncodeBranch, gst::Sample)> {
        wait_for_source_frame(pipeline, tee, source_wait).await?;
        let mut branch = construct_branch_bounded(pipeline, tee, id, settings).await?;
        match first_idr_logged(&mut branch, id, settings.backend).await {
            Ok(sample) => Ok((branch, sample)),
            Err(e) if settings.backend == EncoderBackend::Vaapi => {
                // An encoder process that crashed (row 228) retries on the session's fallback (VA H.264 for
                // H.265/AV1), anything else on software as before.
                let retry = match branch.encoder_crash() {
                    // The helper process could not start at all (row 229): the same encoder in this process.
                    None if branch.encoder_helper_unusable() => {
                        tracing::warn!("encode branch {id:?}: the encoder helper could not start ({e:#}); retrying {:?} via {:?} in this process", settings.codec, settings.backend);
                        settings
                    }
                    Some(crash) => {
                        let crashed = branch.codec();
                        note_encoder_crash(crashed);
                        let (backend, codec) = after_encoder_crashes(EncoderBackend::Vaapi, crashed);
                        tracing::error!(
                            "encode branch {id:?}: the {crashed:?} hardware encoder crashed before its first keyframe ({crash}); retrying with {codec:?} via {backend:?}, and {crashed:?} stays off for the rest of this session"
                        );
                        push_encoder_notice(EncoderNotice::CrashFallback { from: crashed, to: codec, software: backend == EncoderBackend::Software });
                        EncodeSettings { backend, codec, ..settings }
                    }
                    None => {
                        tracing::warn!("VAAPI encode branch {id:?} produced no IDR ({e:#}); retrying on software");
                        EncodeSettings { backend: EncoderBackend::Software, ..settings }
                    }
                };
                // Remove the dud so a failed attempt never leaves an orphan
                // branch on the tee, but do not wait for it: a dud whose encoder
                // is stuck in the driver takes the whole drain (5 s) plus the
                // teardown bound (10 s) to remove, and the replacement does not
                // depend on it (its own tee pad, its own bin). Waiting made a
                // wedged hardware encoder cost ~15 s before the software
                // fallback even started (#99).
                {
                    let (pipeline, tee) = (pipeline.clone(), tee.clone());
                    tokio::spawn(async move {
                        let _ = remove_branch(&pipeline, &tee, branch).await;
                    });
                }
                let mut fallback = construct_branch_bounded(pipeline, tee, id, retry)
                    .await
                    .with_context(|| format!("{:?} fallback encode branch failed to build", retry.backend))?;
                // Same cleanup contract as the two sibling failure paths: a
                // branch that was built and linked but is being abandoned
                // must be removed, never left orphaned on the tee.
                //
                // `Why:` without this, a fallback branch that also fails to
                // produce an IDR stays linked to a live `tee`, `Playing`,
                // encoding into an appsink nobody reads — forever, since the
                // caller never receives it and therefore can never remove it.
                // Every future `remove_branch`/`swap` on that capture leaves
                // it behind too, so a handful of failed adds silently pile up
                // parallel encoders on one capture. Mirrors the `let _ =
                // remove_branch(...)` in the VAAPI-dud arm above and the
                // generic `Err(e)` arm below.
                match first_idr_logged(&mut fallback, id, retry.backend).await {
                    Ok(sample) => Ok((fallback, sample)),
                    Err(e) => {
                        let _ = remove_branch(pipeline, tee, fallback).await;
                        Err(e).with_context(|| format!("{:?} fallback encode branch produced no IDR either", retry.backend))
                    }
                }
            }
            Err(e) => {
                let _ = remove_branch(pipeline, tee, branch).await;
                Err(e)
            }
        }
    }

    /// Safely removes `branch` from `pipeline`'s `tee`: blocks the tee's src
    /// pad feeding this branch, injects a real EOS event directly into the
    /// branch (bypassing the tee, which stays untouched and keeps serving
    /// every other branch), waits for that EOS to actually drain all the way
    /// through the branch to its `appsink` (bounded by a timeout so a
    /// misbehaving branch can never hang the caller forever), then unlinks,
    /// removes, nulls, and releases the tee's request pad — in that order,
    /// matching GStreamer's own documented idiom for dynamically removing a
    /// tee branch from a live pipeline.
    ///
    /// # Why draining to the appsink matters as much as the leaky queue does
    ///
    /// `Why:` skipping straight to `pipeline.remove()` + `set_state(Null)`
    /// (as if this were the original whole-pipeline teardown) is exactly the
    /// class of bug this project has already been bitten by once, in a
    /// different spot: [`CaptureHandle::stop`]'s doc comment records that
    /// jumping straight to `Null` on a pipeline never sends EOS, so anything
    /// downstream still expecting to see it can hang. Here the risk is
    /// narrower in blast radius (only this one branch, not the whole
    /// pipeline) but identical in kind: an encoder (`x264enc`/`vah264enc`)
    /// holds internal lookahead/reorder state that must be flushed on EOS to
    /// emit its last few encoded frames cleanly, and — more importantly —
    /// tearing the branch's elements down via `Null` while a buffer could
    /// still be in flight to it races the tee: if we unlink/release the tee
    /// pad while a buffer is mid-delivery, that pad could hand a buffer to
    /// now-`Null` elements. Blocking the tee's src pad first (so no further
    /// buffer for this branch can possibly arrive), only then injecting EOS,
    /// and only then waiting to actually observe the appsink go EOS before
    /// touching pipeline structure at all, is what makes branch removal safe
    /// to do repeatedly, live, next to other branches that must keep running
    /// untouched — reintroducing this exact "torn down without draining"
    /// shortcut here would resurrect the sustained-motion-freeze class of
    /// bug in a new spot, just as surely as skipping the leaky queue would.
    /// See this module's stress test
    /// (`repeated_add_remove_cycles_do_not_stall_the_pipeline`) for the
    /// guarantee this buys: dozens of add/remove cycles against a live
    /// pipeline with no stall and no leaked elements.
    pub async fn remove_branch(pipeline: &gst::Pipeline, tee: &gst::Element, branch: EncodeBranch) -> Result<()> {
        remove_branch_with(pipeline, tee, branch, RemoveBounds::DEFAULT).await
    }

    /// How long [`remove_branch_with`] gives its two blocking phases.
    #[derive(Debug, Clone, Copy)]
    pub struct RemoveBounds {
        /// Waiting for the injected EOS to reach the branch's appsink.
        pub drain: Duration,
        /// `pipeline.remove` + `bin.set_state(Null)` + pad release.
        pub teardown: Duration,
    }

    impl RemoveBounds {
        /// For a branch that is replaced while the stream goes on (a swap):
        /// the encoder gets to flush, nothing is waiting on the answer.
        pub const DEFAULT: Self = Self { drain: Duration::from_secs(5), teardown: BRANCH_TEARDOWN_TIMEOUT };
        /// For a stop (#98): the user already clicked, nobody wants the last
        /// frames, and the capture's own stop has a short overall deadline.
        /// A teardown that outlives it keeps running on its blocking thread.
        pub const FAST: Self = Self { drain: Duration::from_secs(1), teardown: Duration::from_secs(3) };
        /// For a branch whose encoder chain already failed (task #137): nothing will ever drain through
        /// it, so no drain wait at all.
        pub const DEAD: Self = Self { drain: Duration::ZERO, teardown: BRANCH_TEARDOWN_TIMEOUT };
    }

    /// [`remove_branch`] with explicit phase bounds (see [`RemoveBounds`]).
    /// Logs, at info level, how long each phase took, so a real slow stop
    /// shows which step hung (#98).
    pub async fn remove_branch_with(
        pipeline: &gst::Pipeline,
        tee: &gst::Element,
        mut branch: EncodeBranch,
        bounds: RemoveBounds,
    ) -> Result<()> {
        let began = Instant::now();
        // Take over the branch's *existing* reader rather than installing a
        // second one — see [`EncodeBranch`]'s doc comment for why calling
        // `appsink.stream()` here would silently break whatever was already
        // reading this branch. `sample_stream()` creates one only if nobody
        // ever read this branch at all, so the "at most one AppSinkStream per
        // AppSink, ever" invariant holds on both paths. Taking the branch by
        // value is what makes this safe by construction: the production reader
        // cannot still be holding it.
        let _ = branch.sample_stream();
        // The encoder (a helper process, if any) is kept until the drain below is over: dropping it stops the helper.
        let EncodeBranch { id: _, appsink: _, bin, tee_pad, encoder: _encoder, valve: _, stream, offered: _, failure: _, backend: _, codec: _ } =
            branch;
        let mut appsink_stream = stream.expect("sample_stream() populated it immediately above");

        let branch_sink_pad = bin
            .static_pad("sink")
            .ok_or_else(|| anyhow!("encode branch bin unexpectedly lost its ghost sink pad"))?;

        // Block the tee's src pad feeding this branch, then — from inside
        // that block, so no further buffer for this branch can possibly be
        // in flight past this point — inject a real EOS event directly into
        // the branch's own entry pad, and `Drop` the buffer/event that
        // triggered the block instead of letting it continue.
        //
        // `Why Drop, not Remove`: returning `Remove` here (tried first) lets
        // the item that triggered the block continue flowing to the branch
        // right after — but our synthetic EOS, injected synchronously inside
        // this same callback, has *already* been fully processed by the
        // branch's entry element by the time that happens (`send_event` on a
        // sink pad runs its event function inline). The formerly-blocked
        // buffer then arrives at an element that has already seen EOS, which
        // makes it return `GST_FLOW_EOS` (`gst_pad_chain_data_unchecked`
        // refuses a buffer on a pad that has already seen EOS). That flow
        // return then propagates *upstream*, and that is where the real
        // damage happens: `tee` hands it back out of its chain function, and
        // the capture source — `basesrc`, i.e. the real screen-capture
        // source in production and `videotestsrc` in this module's tests —
        // treats a `FLOW_EOS` from its push as "the stream is over", stops
        // producing, and pushes a genuine EOS *event* downstream. That event
        // lands as a sticky event on the **tee's sink pad**, and the tee
        // forwards its sticky events onto every src pad it has, plus every
        // src pad requested from it afterwards.
        //
        // So the blast radius is not "this one branch" and not "the next
        // branch to be added": it is the entire capture. Every fixed branch
        // (the real encoder, the preview) dies with it,
        // and every future `request_pad_simple` hands back a pad that is
        // already EOS-flagged, silently black-holing that branch's data with
        // no error ever posted to the bus. Measured directly, not inferred:
        // with `Remove`, the tee's *sink* pad reads `EOS_FLAG=true` /
        // `sticky_eos=true` immediately after the first removal, which can
        // only mean the EOS came down from upstream.
        //
        // `Drop` avoids all of it at the root: the triggering item never
        // reaches the branch, so nothing is ever pushed into an already-EOS'd
        // branch entry, no `FLOW_EOS` is ever returned upstream, and the
        // source keeps running. `Drop` is also what keeps the *other*
        // branches flowing while this one drains: a `tee` pushes to all of
        // its src pads sequentially from a single streaming thread, so
        // genuinely *blocking* this pad (returning `Ok` from a BLOCK probe)
        // would stall the tee — and therefore every sibling branch — for as
        // long as the drain below takes. `Drop` returns immediately and only
        // starves this one doomed pad. See
        // `removing_a_dynamic_branch_leaves_the_fixed_branches_producing`
        // for the regression guard; it asserts on the tee sink pad's EOS
        // flag precisely because that is the signal that flips first.
        //
        // We don't remove the probe afterward: it keeps dropping everything
        // aimed at this pad until the pad is unlinked and released moments
        // later, which is exactly what we want (the branch must stay starved
        // for the whole drain window).
        //
        // The `sent_eos` one-shot guard, however, *is* needed: this callback
        // fires once per dropped buffer for the entire drain window (tens of
        // times at 30fps), and only the first firing has any effect — EOS into
        // an already-EOS'd branch is a no-op. Re-sending it every time was
        // merely wasteful when nothing downstream cared; now that a
        // `DestinationState` machine and a stall protocol hang off branch
        // removal, keeping a per-buffer `send_event` (which runs the branch's
        // whole event chain inline on the tee's streaming thread) out of the
        // hot path is worth the one atomic. `Relaxed` is sufficient: the flag
        // guards an idempotent operation, not the publication of any data.
        let sent_eos = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let send_eos_once = {
            let sink_pad = branch_sink_pad.clone();
            let sent_eos = sent_eos.clone();
            move || {
                if !sent_eos.swap(true, Ordering::Relaxed) && !sink_pad.send_event(gst::event::Eos::new()) {
                    tracing::warn!("encode branch removal: EOS was not accepted by the branch's entry pad");
                }
            }
        };
        let send_eos_in_block = send_eos_once.clone();
        tee_pad.add_probe(gst::PadProbeType::BLOCK_DOWNSTREAM, move |_pad, _info| {
            send_eos_in_block();
            gst::PadProbeReturn::Drop
        });
        // `Why a second, IDLE probe:` the BLOCK_DOWNSTREAM probe above only
        // fires when *something* is pushed through the tee pad. On a silent
        // source (an idle desktop — the portal only delivers a buffer on
        // damage) nothing ever is, so the EOS would never be injected and the
        // drain below would always burn its full 5s timeout ("did not drain to
        // EOS within 5s"), leaving the branch's encoder undrained. An IDLE
        // probe fires immediately when the pad has nothing in flight, and
        // `send_eos_once`'s shared flag keeps the two from both sending.
        tee_pad.add_probe(gst::PadProbeType::IDLE, move |_pad, _info| {
            send_eos_once();
            gst::PadProbeReturn::Remove
        });

        // Wait for that EOS to actually reach the branch's appsink — not
        // just "we sent it" — by draining `appsink`'s sample stream until it
        // ends (mirrors `CaptureHandle::stop`'s use of the same
        // `AppSinkStream` "yields `None` only once real EOS arrives"
        // contract). Bounded so a branch that somehow never drains (a stuck
        // encoder, a GStreamer bug) fails loudly via a log line instead of
        // hanging every future `remove_branch` caller forever; pipeline
        // structure gets torn down regardless of whether this actually
        // observed EOS, matching `CaptureHandle::stop`'s established
        // "best-effort wait, then force it anyway" shape.
        let drained = tokio::time::timeout(bounds.drain, async {
            while appsink_stream.next().await.is_some() {}
        })
        .await
        .is_ok();
        let drain_took = began.elapsed();
        if !drained {
            tracing::warn!("encode branch did not drain to EOS within {:?}; removing it anyway", bounds.drain);
        }

        let _ = tee_pad.unlink(&branch_sink_pad);

        // `Why this tail is wrapped in a bounded `spawn_blocking` + timeout,
        // unlike a plain sequential call:` every other blocking wait in this
        // function (the appsink drain just above) is already bounded — this
        // was the one exception: `pipeline.remove`/`bin.set_state(Null)` are
        // genuinely blocking GStreamer calls with no timeout at all around
        // them, on the same async task [`destination_pump`] awaits a branch
        // swap from. `set_state(Null)` in particular has to synchronously
        // tear down every element in `bin` — including the encoder, which
        // for a branch that's still deep in its own start-up (a slow
        // `speed-preset`/lookahead configuration on a low framerate can take
        // several real seconds just to reach its first output — see
        // `capture::tests::exploratory_lookahead_timing_across_framerates`,
        // which measured this getting close to [`FIRST_IDR_TIMEOUT`] on this
        // project's own reference hardware) is exactly the state a dud
        // branch gets torn down in ([`add_branch_live`]'s failure path calls
        // this function on precisely that branch). Real-hardware stress
        // testing (hundreds of swaps across the full framerate/preset
        // matrix, both encoder backends, warm and cold branches) never
        // caught this call actually taking long, let alone hanging — but it
        // was also the only blocking call in this whole module without a
        // bound, which is reason enough to close the gap: if a GStreamer
        // element ever *does* stick here (a known class of upstream
        // encoder-teardown bug), this turns a permanent hang of the
        // destination's pump task — which stops that destination from ever
        // processing another command again, `Stop` included — into a loud,
        // bounded failure instead. The blocking thread is deliberately left
        // to finish on its own past the timeout (there is no way to cancel a
        // blocked native call); that's an acceptable one-thread leak against
        // the alternative of hanging the pump forever.
        let pipeline = pipeline.clone();
        let tee = tee.clone();
        let teardown = tokio::task::spawn_blocking(move || {
            if let Err(e) = pipeline.remove(&bin) {
                tracing::warn!("failed to remove encode branch bin from the pipeline: {e}");
            }
            if let Err(e) = bin.set_state(gst::State::Null) {
                tracing::warn!("failed to stop encode branch bin: {e}");
            }
            tee.release_request_pad(&tee_pad);
        });
        let teardown_began = Instant::now();
        let teardown_done = tokio::time::timeout(bounds.teardown, teardown).await.is_ok();
        if !teardown_done {
            tracing::error!(
                "encode branch teardown (pipeline.remove/bin.set_state(Null)/release_request_pad) did not \
                 complete within {:?} — a GStreamer element's teardown appears stuck; \
                 giving up on it rather than hanging this destination's pump task forever",
                bounds.teardown
            );
        }
        tracing::info!(
            "encode branch removed: drain {} ms{}, teardown {} ms{}",
            drain_took.as_millis(),
            if drained { "" } else { " (timed out)" },
            teardown_began.elapsed().as_millis(),
            if teardown_done { "" } else { " (timed out, still running)" },
        );

        Ok(())
    }

    /// Make-before-break: builds and links a brand-new branch for
    /// `new_settings` via [`add_branch`], returning it already producing
    /// output alongside `old`'s still-live branch — this function never
    /// touches `old`; it isn't even a parameter. This is the plan doc's
    /// "branch-swap" mechanism (see this module's parent doc comment): the
    /// caller keeps reading `old`'s `appsink` as authoritative until the
    /// newly-returned branch emits its first IDR, then atomically flips
    /// which appsink it reads from and calls [`remove_branch`] on `old` —
    /// that Rust-side "wait for IDR, then flip" bookkeeping is app-level
    /// state this module doesn't own (see this module's parent doc
    /// comment), so it isn't implemented here.
    ///
    /// Exists as its own named function (rather than every swap call site
    /// just calling [`add_branch`] directly) purely to name the intent at
    /// the call site — a swap and a fresh additional destination are the
    /// same GStreamer mechanics today, but documenting them as distinct
    /// callers keeps the door open for the two to diverge later (e.g. a
    /// swap wanting to carry over the old branch's bitrate/rate-control
    /// history for a smoother ramp-up) without every call site needing to be
    /// re-audited to tell which kind of `add_branch` call it originally was.
    pub fn swap_branch(
        pipeline: &gst::Pipeline,
        tee: &gst::Element,
        id: BranchId,
        new_settings: EncodeSettings,
    ) -> Result<EncodeBranch> {
        add_branch(pipeline, tee, id, new_settings)
    }

    // -----------------------------------------------------------------
    // Orchestrators: the GStreamer mechanics above driven by the
    // `DestinationState` machine in `super::destination`
    // -----------------------------------------------------------------

    /// Result of [`swap_to_new_branch`]. Not a plain `Result<EncodeBranch>`
    /// on purpose.
    ///
    /// `Why:` a swap consumes the old branch by value (that ownership transfer
    /// *is* the appsink-reader handoff — see [`EncodeBranch`]'s doc comment),
    /// so a plain `Err` would destroy the caller's only handle to a branch
    /// that is still linked, still `Playing`, and still the destination's sole
    /// source of frames. Make-before-break is only make-before-break if the
    /// failure path gives the old branch back: a settings change that can't be
    /// applied must leave the viewer exactly as they were, never worse.
    pub enum SwapOutcome {
        /// The new branch is authoritative and the old one has been removed.
        Swapped(EncodeBranch),
        /// The swap failed; the returned branch is the **original**, untouched
        /// and still live. The destination has been returned to
        /// [`super::destination::DestinationState::Live`].
        KeptOld(EncodeBranch, anyhow::Error),
    }

    /// Tier-2 ([`destination::ChangeTier::BranchSwap`]) end to end:
    /// mark the destination `Rebuilding`, build the replacement branch
    /// alongside the still-running original, wait for the **new** branch's
    /// first IDR, only then flip authority and tear the original down.
    ///
    /// The viewer never sees anything: the old branch keeps producing for the
    /// entire window, and this path can never enter
    /// [`super::destination::DestinationState::Stalled`] — by construction,
    /// since there is always exactly one live branch at every instant.
    ///
    /// `new_settings` is applied as given; callers wanting the never-upscale
    /// policy should pass it through
    /// [`super::destination::clamp_to_source`] first.
    pub async fn swap_to_new_branch(
        pipeline: &gst::Pipeline,
        tee: &gst::Element,
        runtime: &destination::SharedDestination,
        old: EncodeBranch,
        new_id: BranchId,
        new_params: destination::VideoParams,
    ) -> SwapOutcome {
        swap_to_new_branch_with(pipeline, tee, runtime, old, new_id, new_params, SwapMode::Normal).await
    }

    /// Why a branch is being swapped, see [`swap_to_new_branch_with`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum SwapMode {
        /// A settings change: invisible, the destination reports `Rebuilding`.
        Normal,
        /// Recovery from a wedged encoder (#99): same params, the destination
        /// stays `Stalled` (its cached-IDR keepalive keeps the viewer's
        /// stream alive, and `begin_rebuild` would refuse it anyway), and the
        /// old branch, which is stuck by definition, is removed in the
        /// background instead of being waited for.
        Recovery,
        /// The old branch's encoder chain returned a flow error (task #137, see [`BranchFailure`]): as
        /// [`Self::Recovery`], but the dead branch is removed without waiting for a drain
        /// ([`RemoveBounds::DEAD`]): a dead queue never passes the EOS on, so the normal 5 s wait only kept
        /// its encoder and its frames of the shared buffer pool alive for nothing.
        Failed,
    }

    /// [`swap_to_new_branch`] with an explicit [`SwapMode`].
    pub async fn swap_to_new_branch_with(
        pipeline: &gst::Pipeline,
        tee: &gst::Element,
        runtime: &destination::SharedDestination,
        old: EncodeBranch,
        new_id: BranchId,
        new_params: destination::VideoParams,
        mode: SwapMode,
    ) -> SwapOutcome {
        if mode == SwapMode::Normal {
            runtime.lock().unwrap().begin_rebuild(Instant::now());
        }

        let built = add_branch_live(pipeline, tee, new_id, new_params.to_encode_settings()).await;
        let (new_branch, first_idr) = match built {
            Ok(v) => v,
            Err(e) => {
                runtime.lock().unwrap().abandon_rebuild();
                return SwapOutcome::KeptOld(old, e);
            }
        };

        // The flip itself: from here on the new branch is authoritative. This
        // is a plain Rust state change (which appsink the pump reads), not a
        // GStreamer operation — which is exactly why it can be atomic and
        // therefore invisible.
        {
            // The replacement branch brings its own timeline with it (see
            // `on_branch_swapped`) — re-anchor the wire clock onto it here,
            // inside the same lock as the flip, so there is no instant at
            // which the new branch is authoritative while the wire clock is
            // still anchored on the old one's.
            let first_pts_us = first_idr.buffer().and_then(|b| b.pts()).map(|t| t.useconds()).unwrap_or(0);
            let mut runtime = runtime.lock().unwrap();
            // The codec the branch really has: differs from the request after an encoder crash (row 228).
            runtime.set_params(destination::VideoParams { codec: new_branch.codec(), ..new_params });
            runtime.set_actual_backend(new_branch.backend());
            runtime.on_branch_swapped(first_pts_us);
            runtime.finish_rebuild();
        }

        if mode != SwapMode::Normal {
            let (pipeline, tee) = (pipeline.clone(), tee.clone());
            let bounds = if mode == SwapMode::Failed { RemoveBounds::DEAD } else { RemoveBounds::DEFAULT };
            tokio::spawn(async move {
                let _ = remove_branch_with(&pipeline, &tee, old, bounds).await;
            });
        } else if let Err(e) = remove_branch(pipeline, tee, old).await {
            // The swap already succeeded; a messy teardown of the *old* branch
            // is a leak to log, not a reason to fail the destination.
            tracing::warn!("encode branch swap completed but removing the old branch failed: {e:#}");
        }

        SwapOutcome::Swapped(new_branch)
    }

    /// Tier-3 ([`super::destination::ChangeTier::SourceRestart`]), first half:
    /// the shared capture source is going away, so **every** destination fed
    /// by it stalls at the same instant.
    ///
    /// `Why all of them, unconditionally:` they share one real screen grab, so
    /// there is no way to keep any of them fed while it's down. The plan doc
    /// records the user explicitly accepting this ("as long as it doesn't look
    /// broken") — which is what the stall protocol delivers: no `StopStream`,
    /// the cached IDR keeps being re-sent at ~2fps, and wire PTS keeps
    /// advancing, so each viewer sees a low-framerate pause rather than a
    /// stream that disappeared.
    pub fn stall_all(runtimes: &[destination::SharedDestination], reason: destination::StallReason) {
        let now = Instant::now();
        for runtime in runtimes {
            runtime.lock().unwrap().begin_stall(reason, now);
        }
    }

    /// Tier-3, second half: bring one stalled destination back on a
    /// freshly-restarted capture. Re-anchors the wire clock onto the new
    /// pipeline's running time *before* any of its buffers can be sent (see
    /// [`super::destination::DestinationRuntime::on_pipeline_start`]), builds
    /// the branch, and waits for its first IDR — which is what returns the
    /// destination to `Live`.
    pub async fn rebuild_after_source_restart(
        pipeline: &gst::Pipeline,
        tee: &gst::Element,
        runtime: &destination::SharedDestination,
        id: BranchId,
        params: destination::VideoParams,
    ) -> Result<EncodeBranch> {
        // Order matters: re-anchor first. A buffer from the new pipeline that
        // reached `wire_pts_from_buffer` before this ran would be timestamped
        // against the *old* offset — i.e. back near zero — and the monotonic
        // clamp would then have to drag every subsequent frame forward at
        // +1µs, pinning the stream's apparent clock for as long as it took to
        // catch up.
        let running_time_us = pipeline.current_running_time().map(|t| t.useconds()).unwrap_or(0);
        runtime.lock().unwrap().on_pipeline_start(running_time_us, Instant::now());

        // Indefinite wait: a freshly restarted capture on an idle monitor has
        // no frame to give until something changes (see
        // [`wait_for_source_frame`]), and the destination is `Stalled` — its
        // viewers are being fed the cached IDR meanwhile — which is exactly
        // the state this protocol exists for. Failing here would turn "the
        // screen is idle" into a dead share.
        let (branch, first_idr) = add_branch_live_waiting(
            pipeline,
            tee,
            id,
            params.to_encode_settings(),
            SourceWait::Indefinite,
        )
        .await
        .inspect_err(|e| runtime.lock().unwrap().fail(format!("capture restart failed: {e:#}")))?;

        // The first IDR is what actually ends the stall — feed it through the
        // same accounting a normal frame takes, so the cached IDR and the
        // `Stalled` → `Live` transition happen exactly once, in one place.
        runtime.lock().unwrap().set_actual_backend(branch.backend());
        // If that one sample happens to be unmappable, the destination simply
        // stays `Stalled` until the pump sees the branch's next IDR (at most a
        // GOP away) — degraded, never wedged.
        if let Some(payload) = first_idr.buffer().and_then(|b| b.map_readable().ok()) {
            runtime.lock().unwrap().note_encoded_frame(true, payload.as_slice(), Instant::now());
        }

        Ok(branch)
    }

    #[cfg(test)]
    pub(super) mod tests {
        use super::*;

        /// Builds a minimal `videotestsrc ! videoconvert ! tee name=t`
        /// pipeline for these tests to add/remove/swap branches against —
        /// the same "swap `videotestsrc` in for the real capture source"
        /// pattern this file's other tests already use (see
        /// `run_backend_and_expect_encoded_buffer`'s doc comment in the
        /// parent `tests` module), just without the fixed encode/preview
        /// branches [`super::build_pipeline`] also adds, since these tests
        /// only care about *dynamic* branches on the tee.
        ///
        /// `Why:` includes one permanent `t. ! fakesink` branch even though
        /// no test here reads from it: matches production, where the real
        /// pipeline's `tee` always has its three fixed branches already
        /// linked (see [`super::build_pipeline`]) before any dynamic branch
        /// is ever added. A `tee` with *zero* linked src pads makes a live
        /// source's every push return `NOT_LINKED`, which `basesrc` treats
        /// as a fatal streaming error (posts an `Error` on the bus and stops
        /// pushing) rather than something to route around — with no fixed
        /// branch here, the source would error out before the first
        /// dynamically-added branch's own probe/link ever got a chance to
        /// run, an artifact of this synthetic test pipeline that a real
        /// capture pipeline can never hit.
        fn build_test_pipeline() -> (gst::Pipeline, gst::Element) {
            let description = "videotestsrc is-live=true pattern=smpte \
                 ! video/x-raw,width=64,height=64,framerate=30/1 \
                 ! videoconvert \
                 ! tee name=t \
                 t. ! queue leaky=downstream max-size-buffers=1 ! fakesink";
            let element = gst::parse::launch(description).expect("test pipeline should parse and link");
            let pipeline = element.downcast::<gst::Pipeline>().expect("top-level element should be a Pipeline");
            let tee = pipeline.by_name("t").expect("tee element should exist");
            (pipeline, tee)
        }

        /// Feeds `RateCap` a steady `source_fps` stream for `secs` seconds and
        /// returns how many frames it admits per second.
        fn cap_rate(cap_fps: u32, source_fps: u32, secs: u64) -> f64 {
            let mut cap = RateCap::new(cap_fps);
            let n = u64::from(source_fps) * secs;
            let admitted = (0..n).filter(|i| cap.admit(i * 1_000_000_000 / u64::from(source_fps))).count();
            admitted as f64 / secs as f64
        }

        #[test]
        fn rate_cap_holds_the_target_for_a_faster_source() {
            // 280 Hz portal into the 240 fps cap: 240, not the 140 that
            // "a full period since the last frame" would give.
            assert!((cap_rate(240, 280, 10) - 240.0).abs() < 2.0, "{}", cap_rate(240, 280, 10));
            assert!((cap_rate(30, 60, 10) - 30.0).abs() < 1.0);
            assert!((cap_rate(120, 280, 10) - 120.0).abs() < 2.0);
        }

        #[test]
        fn rate_cap_never_invents_or_pads_for_a_slower_source() {
            assert_eq!(cap_rate(240, 60, 5), 60.0);
            assert_eq!(cap_rate(60, 60, 5), 60.0);
            // 10 fps of "static screen" keepalive stays 10 fps.
            assert_eq!(cap_rate(240, 10, 5), 10.0);
        }

        #[test]
        fn rate_cap_does_not_burst_after_a_gap() {
            // 60 fps source, 30 fps cap, 1.5 s of nothing (a blocked encoder or
            // a paused valve), then the source resumes: the 0.5 s right after the
            // gap must still be ~30 fps. videorate drop-only passed 66, 60 and
            // 54 fps in the three half-seconds after such a gap.
            let mut cap = RateCap::new(30);
            let step = 1_000_000_000u64 / 60;
            for i in 0..120u64 {
                cap.admit(i * step);
            }
            let resume = 120 * step + 1_500_000_000;
            let admitted = (0..30u64).filter(|i| cap.admit(resume + i * step)).count();
            assert!((14..=16).contains(&admitted), "30 source frames after a gap admitted {admitted}, want ~15");
        }

        #[test]
        fn rate_cap_resynchronises_on_a_timeline_restart() {
            let mut cap = RateCap::new(30);
            for i in 0..60u64 {
                cap.admit(100_000_000_000 + i * 16_666_667);
            }
            // The segment restarted at 0: the very next frames must flow again
            // instead of being dropped until the old timeline is reached.
            assert!(cap.admit(0));
            assert!(cap.admit(33_333_334));
        }

        /// **The GPU capture domain** (VAMemory NV12 on the tee, `vapostproc`
        /// in every branch): with a `videotestsrc` standing in for the portal
        /// (it cannot hand out DMA-BUF, so `vapostproc` uploads), every codec
        /// the machine can encode comes up on it, a software branch comes up
        /// on the same tee (the per-branch fallback), the branches obey their
        /// rate caps, and both preview branches deliver RGB.
        ///
        /// Skips (passes) on machines without a working VA stack, where the
        /// GPU domain is never used.
        #[tokio::test]
        async fn gpu_domain_serves_every_codec_a_software_fallback_and_the_previews() {
            if gst::init().is_err() || !super::super::gpu_capture_available() {
                eprintln!("skipping: no VA stack here, the GPU capture domain is not used");
                return;
            }
            let built = super::super::build_pipeline_in(
                "videotestsrc is-live=true pattern=ball ! video/x-raw,width=640,height=360,framerate=120/1",
                super::super::CaptureDomain::Gpu,
            )
            .expect("GPU pipeline should construct");
            built.pipeline.set_state(gst::State::Playing).expect("pipeline should reach PLAYING");
            assert!(wait_until_playing(&built.pipeline, Duration::from_secs(30)), "pipeline never reached PLAYING");
            assert_eq!(super::super::CaptureDomain::of(&built.pipeline), super::super::CaptureDomain::Gpu);

            let base = EncodeSettings {
                width: 320,
                height: 180,
                framerate: 30,
                bitrate_kbps: 2000,
                backend: EncoderBackend::Vaapi,
                ..small_settings()
            };
            let mut branches = Vec::new();
            for (i, (backend, codec)) in [
                (EncoderBackend::Vaapi, VideoCodec::H264),
                (EncoderBackend::Vaapi, VideoCodec::H265),
                (EncoderBackend::Vaapi, VideoCodec::Av1),
                (EncoderBackend::Software, VideoCodec::H264),
            ]
            .into_iter()
            .enumerate()
            {
                let branch = add_branch(
                    &built.pipeline,
                    &built.tee,
                    BranchId(i as u32),
                    EncodeSettings { backend, codec, ..base },
                )
                .unwrap_or_else(|e| panic!("{backend:?}/{codec:?} branch must build on the GPU tee: {e:#}"));
                assert!(
                    wait_for_sample(&branch.appsink, Duration::from_secs(20)),
                    "{backend:?}/{codec:?} branch produced nothing on the GPU tee"
                );
                branches.push(branch);
            }

            // 120 fps source, 30 fps caps: ~30 per branch, never more.
            for branch in &branches {
                while branch.appsink.try_pull_sample(gst::ClockTime::ZERO).is_some() {}
                let window = Duration::from_secs(2);
                let deadline = Instant::now() + window;
                let mut n = 0u32;
                while Instant::now() < deadline {
                    if branch.appsink.try_pull_sample(gst::ClockTime::from_mseconds(20)).is_some() {
                        n += 1;
                    }
                }
                let fps = f64::from(n) / window.as_secs_f64();
                assert!((15.0..=36.0).contains(&fps), "a 30 fps cap on a 120 fps GPU tee produced {fps:.1} fps");
            }

            assert!(
                wait_for_sample(&built.preview_sink, Duration::from_secs(10)),
                "the preview branch produced nothing on the GPU tee"
            );

            // Removing a branch from the live GPU tee leaves the siblings running.
            let removed = branches.remove(0);
            remove_branch(&built.pipeline, &built.tee, removed).await.expect("removal should succeed");
            for branch in &branches {
                while branch.appsink.try_pull_sample(gst::ClockTime::ZERO).is_some() {}
                assert!(wait_for_sample(&branch.appsink, Duration::from_secs(5)), "a sibling stopped after a removal");
            }

            // A tier-2 swap (codec + size + rate) on the live GPU tee works too.
            let runtime = destination::DestinationRuntime::shared(Instant::now(), small_params());
            runtime.lock().unwrap().note_encoded_frame(true, b"idr", Instant::now());
            let first = branches.remove(0);
            let swapped = swap_to_new_branch(
                &built.pipeline,
                &built.tee,
                &runtime,
                first,
                BranchId(10),
                VideoParams {
                    width: 160,
                    height: 90,
                    framerate: 20,
                    bitrate_kbps: 1000,
                    backend: EncoderBackend::Vaapi,
                    codec: VideoCodec::H265,
                    ..small_params()
                },
            )
            .await;
            let swapped = match swapped {
                SwapOutcome::Swapped(branch) => branch,
                SwapOutcome::KeptOld(_, e) => panic!("the GPU-tee swap should have succeeded: {e:#}"),
            };
            assert!(wait_for_sample(&swapped.appsink, Duration::from_secs(5)), "the swapped branch is silent");
            built.pipeline.set_state(gst::State::Null).expect("pipeline should stop cleanly");
        }

        fn small_settings() -> EncodeSettings {
            EncodeSettings {
                width: 64,
                height: 64,
                framerate: 15,
                bitrate_kbps: 500,
                backend: EncoderBackend::Software,
                // Deliberately not `TuneMode`/`QualityLevel::default()`:
                // these tests are exercising branch/pause/resume
                // *mechanics*, not the tuning knobs, and need the encoder to
                // reliably keep up in real time on a plain CI machine.
                // `BestQuality` (no `tune=zerolatency`) lets x264enc hold
                // frames in its lookahead/B-frame buffer before emitting any
                // output at all, and `Balanced`'s `medium` preset is
                // measurably slower than `ultrafast` — both were observed to
                // starve these short real-time pipelines of frames within
                // the test's time budget. Pin the fast/low-latency end
                // explicitly so this stays deterministic regardless of what
                // `TuneMode`/`QualityLevel`'s defaults are.
                tune: TuneMode::LowLatency,
                quality_level: QualityLevel::Performance,
                gop_millis: DEFAULT_GOP_MILLIS,
                codec: VideoCodec::default(),
            }
        }

        /// Taps the tee with a plain `queue ! appsink` — **no `videorate`** —
        /// and measures how many raw frames actually come off it per second.
        ///
        /// `Why not measure at an encode branch's appsink:` every encode
        /// branch has its own `videorate drop-only=false`, which *duplicates*
        /// frames up to its configured rate. A branch therefore reports its
        /// own rate no matter what the source is doing, which is exactly the
        /// point of per-destination framerates — and exactly why it cannot be
        /// used to observe the shared source rate. This tap has nothing
        /// between the tee and the sink, so what it counts is what the tee is
        /// really carrying.
        pub(in crate::capture) fn tap_tee_rate(pipeline: &gst::Pipeline, tee: &gst::Element, window: Duration) -> f64 {
            let bin = gst::parse::bin_from_description(
                "queue leaky=downstream max-size-buffers=2 ! appsink name=tap emit-signals=false sync=false max-buffers=8 drop=true",
                true,
            )
            .expect("tap bin should parse");
            let appsink = bin
                .by_name("tap")
                .expect("tap appsink should exist")
                .downcast::<gst_app::AppSink>()
                .expect("tap should be an AppSink");
            let tee_pad = tee.request_pad_simple("src_%u").expect("tee should give a pad");
            pipeline.add(&bin).expect("tap bin should add");
            bin.sync_state_with_parent().expect("tap bin should sync state");
            tee_pad.link(&bin.static_pad("sink").expect("ghost pad")).expect("tap should link");

            // Discard whatever was queued while linking, then count.
            while appsink.try_pull_sample(gst::ClockTime::ZERO).is_some() {}
            let deadline = Instant::now() + window;
            let mut count = 0u32;
            while Instant::now() < deadline {
                if appsink.try_pull_sample(gst::ClockTime::from_mseconds(50)).is_some() {
                    count += 1;
                }
            }

            let _ = tee_pad.unlink(&bin.static_pad("sink").expect("ghost pad"));
            let _ = pipeline.remove(&bin);
            let _ = bin.set_state(gst::State::Null);
            tee.release_request_pad(&tee_pad);
            count as f64 / window.as_secs_f64()
        }

        /// Blocks until `pipeline` has actually reached `Playing`, or the
        /// timeout elapses.
        ///
        /// `Why not just `pipeline.state(timeout)`:` that returns
        /// `Ok(StateChangeSuccess::Async)` when the change is still in
        /// flight, which reads as success and lets a test carry on against a
        /// pipeline that is still `Paused`. Harmless when a test runs alone
        /// (the change completes in milliseconds); under `cargo test`'s full
        /// parallelism, a dozen live GStreamer pipelines coming up at once
        /// pushed this past 5s and produced a "the branch produced nothing"
        /// failure whose real cause was "the pipeline was never playing".
        fn wait_until_playing(pipeline: &gst::Pipeline, timeout: Duration) -> bool {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                let (_result, current, _pending) = pipeline.state(gst::ClockTime::from_mseconds(200));
                if current == gst::State::Playing {
                    return true;
                }
            }
            false
        }

        /// Polls `appsink` for up to `timeout` and reports whether at least
        /// one sample arrived — the same bounded polling shape this file's
        /// other tests use (e.g. `run_backend_and_expect_encoded_buffer`),
        /// just factored out since every test below needs it at least once.
        fn wait_for_sample(appsink: &gst_app::AppSink, timeout: Duration) -> bool {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                if appsink.try_pull_sample(gst::ClockTime::from_mseconds(50)).is_some() {
                    return true;
                }
            }
            false
        }

        /// [`add_branch`] on an already-`Playing` pipeline must actually
        /// produce encoded H.264 output — the basic "the mechanics work at
        /// all" proof every other test here builds on.
        #[test]
        fn add_branch_on_playing_pipeline_produces_encoded_output() {
            if gst::init().is_err() {
                eprintln!("skipping: gstreamer not available in this environment");
                return;
            }

            let (pipeline, tee) = build_test_pipeline();
            pipeline.set_state(gst::State::Playing).expect("pipeline should reach PLAYING");
            let (state_result, ..) = pipeline.state(gst::ClockTime::from_seconds(5));
            state_result.expect("pipeline should settle into PLAYING");

            let branch =
                add_branch(&pipeline, &tee, BranchId(1), small_settings()).expect("add_branch should succeed");
            assert_eq!(branch.id, BranchId(1), "returned branch should carry the id it was created with");

            assert!(
                wait_for_sample(&branch.appsink, Duration::from_secs(5)),
                "a branch added to a live pipeline should produce at least one encoded sample within 5s"
            );

            pipeline.set_state(gst::State::Null).expect("pipeline should stop cleanly");
        }

        /// The core "other destinations aren't affected" guarantee the whole
        /// design depends on: removing one branch must not disturb a sibling
        /// branch on the same tee, which must keep producing output
        /// afterward exactly as if nothing happened.
        #[tokio::test]
        async fn removing_one_branch_leaves_the_other_branch_producing_output() {
            if gst::init().is_err() {
                eprintln!("skipping: gstreamer not available in this environment");
                return;
            }

            let (pipeline, tee) = build_test_pipeline();
            pipeline.set_state(gst::State::Playing).expect("pipeline should reach PLAYING");
            let (state_result, ..) = pipeline.state(gst::ClockTime::from_seconds(5));
            state_result.expect("pipeline should settle into PLAYING");

            let branch_a =
                add_branch(&pipeline, &tee, BranchId(1), small_settings()).expect("add_branch(a) should succeed");
            let branch_b =
                add_branch(&pipeline, &tee, BranchId(2), small_settings()).expect("add_branch(b) should succeed");

            assert!(
                wait_for_sample(&branch_a.appsink, Duration::from_secs(5)),
                "branch a should produce output before being removed"
            );
            assert!(
                wait_for_sample(&branch_b.appsink, Duration::from_secs(5)),
                "branch b should produce output before branch a is removed"
            );

            tokio::time::timeout(Duration::from_secs(10), remove_branch(&pipeline, &tee, branch_a))
                .await
                .expect("remove_branch(a) should not hang")
                .expect("remove_branch(a) should succeed");

            let (state_result, current, _pending) = pipeline.state(gst::ClockTime::from_seconds(5));
            state_result.expect("pipeline should remain in a valid state after removing branch a");
            assert_eq!(current, gst::State::Playing, "pipeline should still be Playing after removing branch a");

            assert!(
                wait_for_sample(&branch_b.appsink, Duration::from_secs(5)),
                "branch b must keep producing output after branch a was removed — other destinations must not be affected"
            );

            pipeline.set_state(gst::State::Null).expect("pipeline should stop cleanly");
        }

        /// Builds a test pipeline whose tee carries *fixed* branches shaped
        /// like the real [`super::build_pipeline`]'s — an encoder branch and
        /// an RGB preview branch, each ending in its own readable `appsink`
        /// — so a test can assert that dynamic add/remove leaves the
        /// **pre-existing** branches producing, not merely that one dynamic
        /// branch doesn't disturb another dynamic branch.
        ///
        /// `Why:` this is deliberately a second, heavier fixture rather than
        /// an extension of [`build_test_pipeline`]: the failure mode it
        /// exists to catch (see
        /// `removing_a_dynamic_branch_leaves_the_fixed_branches_producing`)
        /// is *upstream* EOS propagation, which is invisible to a fixture
        /// whose only fixed branch is an unread `fakesink` — nothing asserts
        /// a `fakesink` is still being fed, so the source could have shut
        /// down completely and every dynamic-vs-dynamic test would still
        /// pass.
        fn build_fixed_branch_test_pipeline() -> (gst::Pipeline, gst::Element, gst_app::AppSink, gst_app::AppSink) {
            let encoder = EncoderBackend::Software.launch_fragment(
                500,
                30,
                TuneMode::default(),
                QualityLevel::default(),
                VideoCodec::default(),
            );
            let raw_format = EncoderBackend::Software.raw_format();
            let description = format!(
                "videotestsrc is-live=true pattern=smpte \
                 ! video/x-raw,width=64,height=64,framerate=30/1 \
                 ! videoconvert \
                 ! tee name=t \
                 t. ! queue leaky=downstream max-size-buffers={ENCODER_QUEUE_MAX_BUFFERS} \
                    ! videorate drop-only=false max-duplication-time=0 \
                    ! video/x-raw,format={raw_format},framerate=15/1 \
                    ! {encoder} \
                    ! video/x-h264,stream-format=byte-stream,alignment=au \
                    ! appsink name=fixed_encoder_sink emit-signals=false sync=false max-buffers=4 drop=true \
                 t. ! queue leaky=downstream max-size-buffers=1 \
                    ! videorate \
                    ! video/x-raw,framerate=5/1 \
                    ! videoconvert \
                    ! video/x-raw,format=RGB \
                    ! appsink name=fixed_preview_sink emit-signals=false sync=false max-buffers=1 drop=true"
            );
            let element = gst::parse::launch(&description).expect("fixed-branch test pipeline should parse and link");
            let pipeline = element.downcast::<gst::Pipeline>().expect("top-level element should be a Pipeline");
            let tee = pipeline.by_name("t").expect("tee element should exist");
            let encoder_sink = pipeline
                .by_name("fixed_encoder_sink")
                .expect("fixed encoder sink should exist")
                .downcast::<gst_app::AppSink>()
                .expect("fixed_encoder_sink should be an AppSink");
            let preview_sink = pipeline
                .by_name("fixed_preview_sink")
                .expect("fixed preview sink should exist")
                .downcast::<gst_app::AppSink>()
                .expect("fixed_preview_sink should be an AppSink");
            (pipeline, tee, encoder_sink, preview_sink)
        }

        /// Adding and removing *dynamic* branches must leave the pipeline's
        /// pre-existing **fixed** branches — the real encoder branch and the
        /// RGB preview branch that exist before any dynamic branch is ever
        /// added (see [`super::build_pipeline`]) — producing output exactly
        /// as before.
        ///
        /// `Why:` this is the regression guard for the specific, silent
        /// failure mode that the `Drop`-not-`Remove` pad-probe return exists
        /// to prevent (see [`remove_branch`]'s probe comment). Letting the
        /// blocked buffer through to an already-EOS'd branch makes that
        /// branch return `GST_FLOW_EOS`, which propagates *upstream* — the
        /// `videotestsrc`/real capture source treats it as end-of-stream and
        /// pushes a real EOS event down through the shared tee, killing
        /// **every** branch on it and poisoning every future request pad via
        /// sticky-event forwarding. That blast radius is the whole capture,
        /// not just dynamic branches, so it has to be asserted against the
        /// fixed branches specifically: the dynamic-vs-dynamic tests above
        /// cannot see it, because they tear down and rebuild their dynamic
        /// branches on every cycle anyway.
        ///
        /// `Why:` the load-bearing assertion here is the tee **sink pad**'s
        /// EOS-flag check, not the "did a sample arrive" checks. Verified by
        /// flipping the probe back to `PadProbeReturn::Remove`: the sample
        /// assertions still pass on the first cycle, because each fixed
        /// `appsink` is holding already-buffered samples (`max-buffers=4
        /// drop=true`) that keep arriving for a moment after the source has
        /// actually died — starvation only becomes observable once that
        /// backlog drains. The EOS flag on the tee's sink pad flips
        /// *immediately* and unambiguously, so it catches the regression on
        /// the very first cycle instead of depending on buffer-drain timing.
        /// Don't drop it in favour of the sample checks alone.
        #[tokio::test]
        async fn removing_a_dynamic_branch_leaves_the_fixed_branches_producing() {
            if gst::init().is_err() {
                eprintln!("skipping: gstreamer not available in this environment");
                return;
            }

            let (pipeline, tee, fixed_encoder_sink, fixed_preview_sink) = build_fixed_branch_test_pipeline();
            pipeline.set_state(gst::State::Playing).expect("pipeline should reach PLAYING");
            let (state_result, ..) = pipeline.state(gst::ClockTime::from_seconds(5));
            state_result.expect("pipeline should settle into PLAYING");

            assert!(
                wait_for_sample(&fixed_encoder_sink, Duration::from_secs(5)),
                "fixed encoder branch should produce output before any dynamic branch exists"
            );
            assert!(
                wait_for_sample(&fixed_preview_sink, Duration::from_secs(5)),
                "fixed preview branch should produce output before any dynamic branch exists"
            );

            // Several cycles, since the poisoning this guards against only
            // becomes visible after the first remove.
            for cycle in 0..5u32 {
                let branch = add_branch(&pipeline, &tee, BranchId(cycle), small_settings())
                    .unwrap_or_else(|e| panic!("cycle {cycle}: add_branch failed: {e:#}"));
                assert!(
                    wait_for_sample(&branch.appsink, Duration::from_secs(5)),
                    "cycle {cycle}: dynamic branch produced no output"
                );

                tokio::time::timeout(Duration::from_secs(10), remove_branch(&pipeline, &tee, branch))
                    .await
                    .unwrap_or_else(|_| panic!("cycle {cycle}: remove_branch hung past its timeout"))
                    .unwrap_or_else(|e| panic!("cycle {cycle}: remove_branch failed: {e:#}"));

                assert!(
                    wait_for_sample(&fixed_encoder_sink, Duration::from_secs(5)),
                    "cycle {cycle}: fixed encoder branch stopped producing after a dynamic branch was removed"
                );
                assert!(
                    wait_for_sample(&fixed_preview_sink, Duration::from_secs(5)),
                    "cycle {cycle}: fixed preview branch stopped producing after a dynamic branch was removed"
                );

                let tee_sink = tee.static_pad("sink").expect("tee should have a sink pad");
                assert!(
                    !tee_sink.pad_flags().contains(gst::PadFlags::EOS),
                    "cycle {cycle}: the tee's sink pad went EOS — branch removal leaked EOS upstream into the shared \
                     capture source, which kills every branch on this tee"
                );
            }

            pipeline.set_state(gst::State::Null).expect("pipeline should stop cleanly");
        }

        /// The highest-risk piece of this whole mechanism per the
        /// architecture agent's own assessment: repeated add/remove cycles
        /// against a live pipeline must never stall it and must never leak
        /// elements. ~50 cycles, each bounded by its own timeout so a real
        /// hang fails this test loudly instead of wedging CI.
        #[tokio::test]
        async fn repeated_add_remove_cycles_do_not_stall_the_pipeline() {
            if gst::init().is_err() {
                eprintln!("skipping: gstreamer not available in this environment");
                return;
            }

            let (pipeline, tee) = build_test_pipeline();
            pipeline.set_state(gst::State::Playing).expect("pipeline should reach PLAYING");
            let (state_result, ..) = pipeline.state(gst::ClockTime::from_seconds(5));
            state_result.expect("pipeline should settle into PLAYING");

            let baseline_children = pipeline.children().len();

            for cycle in 0..50u32 {
                // `add_branch` is synchronous (no waiting on any GStreamer
                // event) — it either finishes near-instantly or errors, so
                // unlike `remove_branch` below it needs no timeout wrapper
                // of its own to guard against a hang.
                let branch = add_branch(&pipeline, &tee, BranchId(cycle), small_settings())
                    .unwrap_or_else(|e| panic!("cycle {cycle}: add_branch failed: {e:#}"));
                assert_eq!(branch.id, BranchId(cycle), "cycle {cycle}: returned branch should carry the id it was created with");

                assert!(
                    wait_for_sample(&branch.appsink, Duration::from_secs(5)),
                    "cycle {cycle}: branch produced no output"
                );

                tokio::time::timeout(Duration::from_secs(10), remove_branch(&pipeline, &tee, branch))
                    .await
                    .unwrap_or_else(|_| panic!("cycle {cycle}: remove_branch hung past its timeout"))
                    .unwrap_or_else(|e| panic!("cycle {cycle}: remove_branch failed: {e:#}"));

                let (state_result, current, _pending) = pipeline.state(gst::ClockTime::from_seconds(5));
                state_result.unwrap_or_else(|e| panic!("cycle {cycle}: pipeline state query failed: {e:?}"));
                assert_eq!(current, gst::State::Playing, "cycle {cycle}: pipeline dropped out of Playing");

                assert_eq!(
                    pipeline.children().len(),
                    baseline_children,
                    "cycle {cycle}: pipeline element count did not return to baseline after removal — a leaked branch"
                );
            }

            pipeline.set_state(gst::State::Null).expect("pipeline should stop cleanly");
        }

        /// [`swap_branch`]'s make-before-break contract: right after it
        /// returns, both the new branch and the still-not-yet-removed old
        /// branch must be live and producing output simultaneously — the
        /// caller (a later stage) is what eventually calls [`remove_branch`]
        /// on the old one, never `swap_branch` itself.
        #[tokio::test]
        async fn swap_branch_keeps_old_branch_alive_while_new_branch_produces_output() {
            if gst::init().is_err() {
                eprintln!("skipping: gstreamer not available in this environment");
                return;
            }

            let (pipeline, tee) = build_test_pipeline();
            pipeline.set_state(gst::State::Playing).expect("pipeline should reach PLAYING");
            let (state_result, ..) = pipeline.state(gst::ClockTime::from_seconds(5));
            state_result.expect("pipeline should settle into PLAYING");

            let old = add_branch(&pipeline, &tee, BranchId(1), small_settings()).expect("add_branch should succeed");
            assert!(
                wait_for_sample(&old.appsink, Duration::from_secs(5)),
                "old branch should produce output before the swap"
            );

            let new_settings = EncodeSettings { bitrate_kbps: 900, ..small_settings() };
            let new = swap_branch(&pipeline, &tee, BranchId(2), new_settings).expect("swap_branch should succeed");

            // Both branches must coexist and produce output right away —
            // make-before-break means the old branch is never disturbed by
            // the swap call itself.
            assert!(
                wait_for_sample(&new.appsink, Duration::from_secs(5)),
                "new branch should produce output immediately after swap_branch returns"
            );
            assert!(
                wait_for_sample(&old.appsink, Duration::from_secs(5)),
                "old branch should still be producing output after the swap — swap_branch must not touch it"
            );

            tokio::time::timeout(Duration::from_secs(10), remove_branch(&pipeline, &tee, old))
                .await
                .expect("remove_branch(old) should not hang")
                .expect("remove_branch(old) should succeed");
            tokio::time::timeout(Duration::from_secs(10), remove_branch(&pipeline, &tee, new))
                .await
                .expect("remove_branch(new) should not hang")
                .expect("remove_branch(new) should succeed");

            pipeline.set_state(gst::State::Null).expect("pipeline should stop cleanly");
        }

        // -------------------------------------------------------------
        // Orchestrators: branch mechanics driven by the DestinationState
        // machine (see `super::super::destination`)
        // -------------------------------------------------------------

        use super::super::destination::{
            DestinationRuntime, DestinationState, SharedDestination, StallReason, VideoParams,
        };

        fn small_params() -> VideoParams {
            VideoParams {
                width: 64,
                height: 64,
                framerate: 15,
                bitrate_kbps: 500,
                backend: EncoderBackend::Software,
                tune: TuneMode::default(),
                quality_level: QualityLevel::default(),
                gop_millis: DEFAULT_GOP_MILLIS,
                codec: VideoCodec::default(),
            }
        }

        /// Adds a branch, waits for its first IDR, and feeds that IDR through
        /// the runtime — i.e. brings a brand-new destination from `Starting`
        /// all the way to `Live`, the same way `pump_loop` does in production.
        async fn start_live_destination(
            pipeline: &gst::Pipeline,
            tee: &gst::Element,
            id: BranchId,
            params: VideoParams,
        ) -> (EncodeBranch, SharedDestination) {
            let runtime = DestinationRuntime::shared(Instant::now(), params);
            runtime.lock().unwrap().on_pipeline_start(0, Instant::now());

            let (branch, idr) = add_branch_live(pipeline, tee, id, params.to_encode_settings())
                .await
                .unwrap_or_else(|e| panic!("{id:?}: add_branch_live failed: {e:#}"));
            let payload = idr
                .buffer()
                .and_then(|b| b.map_readable().ok())
                .expect("the first IDR sample should be mappable");
            runtime.lock().unwrap().note_encoded_frame(true, payload.as_slice(), Instant::now());
            assert_eq!(runtime.lock().unwrap().state(), DestinationState::Live);
            (branch, runtime)
        }

        /// The tier-2 guarantee, end to end against a live pipeline: a branch
        /// swap goes `Live` → `Rebuilding` → `Live` and **never** passes
        /// through `Stalled` — no viewer-visible interruption at any instant.
        ///
        /// `Why the polling watcher rather than checking the state before and
        /// after:` "ended up Live" is trivially true of a stall that recovered.
        /// The whole claim being tested is about the *interval*, so the test
        /// has to sample the interval. The watcher runs on its own worker
        /// thread (hence `multi_thread`) so it keeps sampling even while the
        /// swap is inside a blocking GStreamer call rather than an await point.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_branch_swap_goes_rebuilding_then_live_and_never_stalls() {
            if gst::init().is_err() {
                eprintln!("skipping: gstreamer not available in this environment");
                return;
            }

            let (pipeline, tee) = build_test_pipeline();
            pipeline.set_state(gst::State::Playing).expect("pipeline should reach PLAYING");
            let (state_result, ..) = pipeline.state(gst::ClockTime::from_seconds(5));
            state_result.expect("pipeline should settle into PLAYING");

            let (branch, runtime) = start_live_destination(&pipeline, &tee, BranchId(1), small_params()).await;

            let observed: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let watcher = {
                let (runtime, observed, stop) = (runtime.clone(), observed.clone(), stop.clone());
                tokio::spawn(async move {
                    while !stop.load(Ordering::Relaxed) {
                        {
                            let label = runtime.lock().unwrap().state().label();
                            let mut seen = observed.lock().unwrap();
                            if seen.last() != Some(&label) {
                                seen.push(label);
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                })
            };

            // A resolution + bitrate change: tier 2, one destination only.
            let new_params = VideoParams { width: 32, height: 32, bitrate_kbps: 900, ..small_params() };
            let outcome =
                swap_to_new_branch(&pipeline, &tee, &runtime, branch, BranchId(2), new_params).await;

            stop.store(true, Ordering::Relaxed);
            watcher.await.expect("watcher task should not panic");

            let new_branch = match outcome {
                SwapOutcome::Swapped(b) => b,
                SwapOutcome::KeptOld(_, e) => panic!("swap should have succeeded: {e:#}"),
            };

            let seen = observed.lock().unwrap().clone();
            assert!(
                !seen.contains(&"stalled"),
                "a branch swap must never stall the destination — observed transitions: {seen:?}"
            );
            assert!(
                seen.contains(&"rebuilding"),
                "the swap should have been observable as `Rebuilding` — observed transitions: {seen:?}"
            );
            assert_eq!(runtime.lock().unwrap().state(), DestinationState::Live);
            assert_eq!(
                runtime.lock().unwrap().params(),
                new_params,
                "a completed swap should record the params it actually applied"
            );

            // The new branch is real and producing, and the old one is gone
            // (element count back to one dynamic branch's worth).
            assert!(
                wait_for_sample(&new_branch.appsink, Duration::from_secs(5)),
                "the post-swap branch should be producing encoded output"
            );

            tokio::time::timeout(Duration::from_secs(10), remove_branch(&pipeline, &tee, new_branch))
                .await
                .expect("cleanup remove_branch should not hang")
                .expect("cleanup remove_branch should succeed");
            pipeline.set_state(gst::State::Null).expect("pipeline should stop cleanly");
        }

        /// A failed swap must give the old branch back, still live, and leave
        /// the destination `Live` — never `Stalled`, never branchless.
        #[tokio::test]
        async fn a_failed_swap_keeps_the_old_branch_and_never_stalls() {
            if gst::init().is_err() {
                eprintln!("skipping: gstreamer not available in this environment");
                return;
            }

            let (pipeline, tee) = build_test_pipeline();
            pipeline.set_state(gst::State::Playing).expect("pipeline should reach PLAYING");
            let (state_result, ..) = pipeline.state(gst::ClockTime::from_seconds(5));
            state_result.expect("pipeline should settle into PLAYING");

            let (branch, runtime) = start_live_destination(&pipeline, &tee, BranchId(1), small_params()).await;

            // 1x1 is a size `x264enc` accepts in its caps template but cannot
            // actually initialise an encoder for (verified: it fails in
            // `gst_x264_enc_init_encoder`, so the branch never prerolls), so
            // the replacement branch fails to come up — a stand-in for any
            // real "these settings don't work on this machine" failure.
            //
            // Not `width: 0`: that is this codebase's "whatever the source is"
            // sentinel, which `branch::add_branch` deliberately turns into a
            // *size-less* capsfilter (see its `Why:` note) and therefore
            // negotiates perfectly well.
            let impossible = VideoParams { width: 1, height: 1, ..small_params() };
            let outcome = swap_to_new_branch(&pipeline, &tee, &runtime, branch, BranchId(2), impossible).await;

            let old = match outcome {
                SwapOutcome::KeptOld(old, _) => old,
                SwapOutcome::Swapped(_) => panic!("a branch with unnegotiable caps should not have swapped in"),
            };
            assert_eq!(
                runtime.lock().unwrap().state(),
                DestinationState::Live,
                "a failed swap must leave the destination exactly as it was, never stalled"
            );
            assert_eq!(old.id, BranchId(1), "the branch handed back must be the *original*, not the failed replacement");
            // `Why this checks the branch is still live in the pipeline rather
            // than still producing samples:` the 1x1 negotiation failure this
            // test injects doesn't only fail the replacement branch — the
            // `NOT_NEGOTIATED` it returns travels back up through the shared
            // `tee` and kills `videotestsrc` outright ("streaming stopped,
            // reason not-negotiated", visible under `GST_DEBUG=2`). That is
            // the same upstream-propagation hazard [`remove_branch`] documents
            // at length, here provoked deliberately by the failure injection,
            // and it means *no* branch on this pipeline can produce anything
            // afterwards. The older form of this assertion pulled one sample
            // and passed, but only because the pre-`skip-to-first` catch-up
            // burst (see [`super::branch::RateCap`]) happened to leave a
            // straggler queued in the appsink — a coincidence, not the
            // property being tested. What `KeptOld` actually promises, and
            // what is checkable here, is that the caller gets its original
            // branch back intact and still wired into a `Playing` pipeline
            // rather than a torn-down husk.
            assert!(
                old.appsink.has_as_ancestor(&pipeline),
                "the original branch must still be wired into the pipeline after a failed swap, not torn down"
            );
            let (_, branch_state, _) = old.appsink.state(gst::ClockTime::ZERO);
            assert_ne!(
                branch_state,
                gst::State::Null,
                "the original branch must not have been nulled out from under the caller"
            );

            tokio::time::timeout(Duration::from_secs(10), remove_branch(&pipeline, &tee, old))
                .await
                .expect("cleanup remove_branch should not hang")
                .expect("cleanup remove_branch should succeed");
            pipeline.set_state(gst::State::Null).expect("pipeline should stop cleanly");
        }

        /// The tier-3 path, end to end: a capture-source restart stalls
        /// **every** destination fed by that capture simultaneously, each keeps
        /// its stream alive with its cached IDR while down, and all of them
        /// come back to `Live` on the new pipeline — with wire PTS strictly
        /// increasing straight through the restart, which is what makes the
        /// outage look like low framerate rather than a glitch.
        #[tokio::test]
        async fn a_source_restart_stalls_every_co_located_destination_and_recovers_them_all() {
            if gst::init().is_err() {
                eprintln!("skipping: gstreamer not available in this environment");
                return;
            }

            // Three destinations off one capture, at deliberately different
            // settings — the per-destination independence the branch chain's
            // own videoscale/videorate buys.
            let settings = [
                VideoParams { width: 64, height: 64, framerate: 15, ..small_params() },
                VideoParams { width: 32, height: 32, framerate: 10, ..small_params() },
                VideoParams { width: 48, height: 48, framerate: 5, ..small_params() },
            ];

            let (old_pipeline, old_tee) = build_test_pipeline();
            old_pipeline.set_state(gst::State::Playing).expect("pipeline should reach PLAYING");
            let (state_result, ..) = old_pipeline.state(gst::ClockTime::from_seconds(5));
            state_result.expect("pipeline should settle into PLAYING");

            let mut branches = Vec::new();
            let mut runtimes: Vec<SharedDestination> = Vec::new();
            for (i, params) in settings.iter().enumerate() {
                let (branch, runtime) =
                    start_live_destination(&old_pipeline, &old_tee, BranchId(i as u32), *params).await;
                branches.push(branch);
                runtimes.push(runtime);
            }

            // Send a run of real frames through each destination's wire clock,
            // recording every PTS that would have gone out.
            let mut sent: Vec<Vec<u64>> = vec![Vec::new(); runtimes.len()];
            for (i, branch) in branches.iter_mut().enumerate() {
                for _ in 0..5 {
                    let Some(sample) = branch.appsink.try_pull_sample(gst::ClockTime::from_mseconds(500)) else {
                        break;
                    };
                    let pts = sample.buffer().and_then(|b| b.pts()).map(|t| t.useconds()).unwrap_or(0);
                    sent[i].push(runtimes[i].lock().unwrap().wire_pts_from_buffer(pts));
                }
            }

            // --- the source goes down ---
            stall_all(&runtimes, StallReason::SourceChanged);
            for (i, runtime) in runtimes.iter().enumerate() {
                assert!(
                    runtime.lock().unwrap().state().is_stalled(),
                    "destination {i} sharing the restarted capture must stall too"
                );
            }

            // While stalled, each destination still has something decodable to
            // re-send — this is what keeps the viewer from seeing a disconnect.
            let stall_start = Instant::now();
            for (i, runtime) in runtimes.iter().enumerate() {
                let mut runtime = runtime.lock().unwrap();
                for tick in 0..4u32 {
                    let now = stall_start + super::super::destination::STALL_RESEND_INTERVAL * tick;
                    let idr = runtime
                        .stall_resend_due(now)
                        .unwrap_or_else(|| panic!("destination {i} had no cached IDR to re-send at tick {tick}"));
                    assert!(!idr.is_empty(), "the cached IDR must be real encoded bytes");
                    sent[i].push(runtime.wire_pts_from_epoch(now));
                }
            }

            for branch in branches.drain(..) {
                tokio::time::timeout(Duration::from_secs(10), remove_branch(&old_pipeline, &old_tee, branch))
                    .await
                    .expect("tearing down the old capture's branches should not hang")
                    .expect("tearing down the old capture's branches should succeed");
            }
            old_pipeline.set_state(gst::State::Null).expect("old pipeline should stop cleanly");

            // --- the source comes back as a brand-new pipeline, whose running
            // time restarts at zero ---
            let (new_pipeline, new_tee) = build_test_pipeline();
            new_pipeline.set_state(gst::State::Playing).expect("new pipeline should reach PLAYING");
            let (state_result, ..) = new_pipeline.state(gst::ClockTime::from_seconds(5));
            state_result.expect("new pipeline should settle into PLAYING");

            for (i, params) in settings.iter().enumerate() {
                let branch = rebuild_after_source_restart(
                    &new_pipeline,
                    &new_tee,
                    &runtimes[i],
                    BranchId(100 + i as u32),
                    *params,
                )
                .await
                .unwrap_or_else(|e| panic!("destination {i} failed to rebuild after the restart: {e:#}"));
                branches.push(branch);
            }

            for (i, runtime) in runtimes.iter().enumerate() {
                assert_eq!(
                    runtime.lock().unwrap().state(),
                    DestinationState::Live,
                    "destination {i} should be back to Live once its rebuilt branch produced an IDR"
                );
            }

            for (i, branch) in branches.iter_mut().enumerate() {
                for _ in 0..5 {
                    let Some(sample) = branch.appsink.try_pull_sample(gst::ClockTime::from_mseconds(500)) else {
                        break;
                    };
                    let pts = sample.buffer().and_then(|b| b.pts()).map(|t| t.useconds()).unwrap_or(0);
                    sent[i].push(runtimes[i].lock().unwrap().wire_pts_from_buffer(pts));
                }
            }

            for (i, ptss) in sent.iter().enumerate() {
                assert!(
                    ptss.len() > 8,
                    "destination {i} should have sent frames on both sides of the restart, got {}",
                    ptss.len()
                );
                for pair in ptss.windows(2) {
                    assert!(
                        pair[1] > pair[0],
                        "destination {i}'s wire PTS went backwards across the capture restart: {} -> {} \
                         (full sequence: {ptss:?})",
                        pair[0],
                        pair[1]
                    );
                }
            }

            for branch in branches.drain(..) {
                tokio::time::timeout(Duration::from_secs(10), remove_branch(&new_pipeline, &new_tee, branch))
                    .await
                    .expect("cleanup should not hang")
                    .expect("cleanup should succeed");
            }
            new_pipeline.set_state(gst::State::Null).expect("new pipeline should stop cleanly");
        }

        /// Regression guard for the `appsink.stream()` handoff hazard (see
        /// [`EncodeBranch`]'s doc comment): a branch that a *production reader*
        /// has already been consuming via [`EncodeBranch::next_sample`] must
        /// still remove promptly.
        ///
        /// `Why the timing assertion is the real check:` `remove_branch`
        /// installing its own second `AppSinkStream` would not fail loudly — it
        /// would clobber the reader's callbacks, and whichever of the two
        /// streams got dropped first would reset the appsink's callbacks to an
        /// empty set, leaving the survivor's waker unregistered. The drain
        /// would then only complete by luck (`poll_next` opportunistically
        /// `try_pull_sample`s before parking), and in the unlucky case it burns
        /// the full internal 5s drain timeout and logs "did not drain to EOS"
        /// while still returning `Ok`. Asserting that removal finishes well
        /// under that timeout is what distinguishes "drained properly" from
        /// "timed out and forced it anyway".
        #[tokio::test]
        async fn a_branch_already_being_read_removes_promptly_without_a_second_appsink_stream() {
            if gst::init().is_err() {
                eprintln!("skipping: gstreamer not available in this environment");
                return;
            }

            let (pipeline, tee) = build_test_pipeline();
            pipeline.set_state(gst::State::Playing).expect("pipeline should reach PLAYING");
            let (state_result, ..) = pipeline.state(gst::ClockTime::from_seconds(5));
            state_result.expect("pipeline should settle into PLAYING");

            let mut reader_branch =
                add_branch(&pipeline, &tee, BranchId(1), small_settings()).expect("add_branch should succeed");
            let sibling =
                add_branch(&pipeline, &tee, BranchId(2), small_settings()).expect("add_branch should succeed");

            // Consume through the branch's own reader — this is what installs
            // its single `AppSinkStream`.
            for _ in 0..3 {
                let sample = tokio::time::timeout(Duration::from_secs(5), reader_branch.next_sample())
                    .await
                    .expect("reading the branch should not hang")
                    .expect("the branch should produce samples");
                assert!(sample.buffer().is_some());
            }

            let started = Instant::now();
            tokio::time::timeout(Duration::from_secs(10), remove_branch(&pipeline, &tee, reader_branch))
                .await
                .expect("remove_branch should not hang")
                .expect("remove_branch should succeed");
            let elapsed = started.elapsed();
            assert!(
                elapsed < Duration::from_secs(3),
                "removing an already-read branch took {elapsed:?} — that is the internal drain timeout expiring, \
                 i.e. the appsink's callbacks were clobbered by a second AppSinkStream"
            );

            assert!(
                wait_for_sample(&sibling.appsink, Duration::from_secs(5)),
                "the sibling branch must be unaffected by removing a branch that was being read"
            );

            tokio::time::timeout(Duration::from_secs(10), remove_branch(&pipeline, &tee, sibling))
                .await
                .expect("cleanup should not hang")
                .expect("cleanup should succeed");
            pipeline.set_state(gst::State::Null).expect("pipeline should stop cleanly");
        }

        /// Per-destination independence: two branches off the *same* tee,
        /// asked for different sizes and framerates, must each honour their own
        /// — that is the whole point of the per-branch
        /// videoscale/videorate/capsfilter chain.
        #[tokio::test]
        async fn two_branches_on_one_capture_honour_their_own_resolutions() {
            if gst::init().is_err() {
                eprintln!("skipping: gstreamer not available in this environment");
                return;
            }

            let (pipeline, tee) = build_test_pipeline();
            pipeline.set_state(gst::State::Playing).expect("pipeline should reach PLAYING");
            let (state_result, ..) = pipeline.state(gst::ClockTime::from_seconds(5));
            state_result.expect("pipeline should settle into PLAYING");

            // The source is 64x64 (see `build_test_pipeline`); both requests
            // are downscales, per the never-upscale policy.
            let big = EncodeSettings { width: 64, height: 64, framerate: 15, ..small_settings() };
            let small = EncodeSettings { width: 32, height: 32, framerate: 5, ..small_settings() };

            let branch_big = add_branch(&pipeline, &tee, BranchId(1), big).expect("add_branch(big) should succeed");
            let branch_small =
                add_branch(&pipeline, &tee, BranchId(2), small).expect("add_branch(small) should succeed");

            assert!(wait_for_sample(&branch_big.appsink, Duration::from_secs(5)), "big branch produced nothing");
            assert!(wait_for_sample(&branch_small.appsink, Duration::from_secs(5)), "small branch produced nothing");

            let negotiated = |appsink: &gst_app::AppSink| -> (i32, i32) {
                let caps = appsink
                    .static_pad("sink")
                    .and_then(|p| p.current_caps())
                    .expect("branch appsink should have negotiated caps");
                let s = caps.structure(0).expect("caps should have a structure");
                (s.get("width").expect("width"), s.get("height").expect("height"))
            };

            assert_eq!(negotiated(&branch_big.appsink), (64, 64));
            assert_eq!(
                negotiated(&branch_small.appsink),
                (32, 32),
                "each branch must encode at its own resolution off the one shared capture"
            );

            for branch in [branch_big, branch_small] {
                tokio::time::timeout(Duration::from_secs(10), remove_branch(&pipeline, &tee, branch))
                    .await
                    .expect("cleanup should not hang")
                    .expect("cleanup should succeed");
            }
            pipeline.set_state(gst::State::Null).expect("pipeline should stop cleanly");
        }

        /// The bandwidth allocator's actual write path: a tier-1 bitrate
        /// change must land on the *live* encoder element of the branch it
        /// targets, and on no other branch's.
        ///
        /// `Why this is worth a real-GStreamer test rather than trusting the
        /// property write:` "the UI shows a number that never reaches the
        /// pipeline" is a bug shape this module has already been bitten by
        /// twice (see `build_pipeline_framerate_parameter_actually_caps_
        /// encoder_output_rate`'s doc comment), and Absolute-Maximum mode
        /// rests entirely on these writes landing. Reading the property back
        /// off the element proves the write reached the encoder that is
        /// actually encoding, not a detached handle.
        #[tokio::test]
        async fn setting_one_branchs_bitrate_writes_through_to_that_encoder_only() {
            if gst::init().is_err() {
                eprintln!("skipping: gstreamer not available in this environment");
                return;
            }

            let (pipeline, tee) = build_test_pipeline();
            pipeline.set_state(gst::State::Playing).expect("pipeline should reach PLAYING");
            let (state_result, ..) = pipeline.state(gst::ClockTime::from_seconds(5));
            state_result.expect("pipeline should settle into PLAYING");

            let first = add_branch(&pipeline, &tee, BranchId(1), EncodeSettings { bitrate_kbps: 500, ..small_settings() })
                .expect("add_branch should succeed");
            let second =
                add_branch(&pipeline, &tee, BranchId(2), EncodeSettings { bitrate_kbps: 900, ..small_settings() })
                    .expect("add_branch should succeed");

            // Each branch starts at the rate it was *built* with — proof the
            // per-destination bitrate isn't shared state.
            assert_eq!(first.bitrate_kbps(), 500);
            assert_eq!(second.bitrate_kbps(), 900);
            assert!(wait_for_sample(&first.appsink, Duration::from_secs(5)), "first branch produced nothing");

            // A live write while both branches are encoding.
            first.set_bitrate_kbps(2_500);
            assert_eq!(first.bitrate_kbps(), 2_500, "the bitrate write did not reach the live encoder");
            assert_eq!(second.bitrate_kbps(), 900, "one destination's bitrate write must not touch another's encoder");

            // …and the branch keeps producing across it (a property write is
            // not supposed to disturb the stream at all — that is exactly why
            // it is its own tier).
            assert!(
                wait_for_sample(&first.appsink, Duration::from_secs(5)),
                "the branch stopped producing after a live bitrate write"
            );

            for branch in [first, second] {
                tokio::time::timeout(Duration::from_secs(10), remove_branch(&pipeline, &tee, branch))
                    .await
                    .expect("cleanup should not hang")
                    .expect("cleanup should succeed");
            }
            pipeline.set_state(gst::State::Null).expect("pipeline should stop cleanly");
        }

        /// Per-destination pause: closing one branch's own valve stops that
        /// branch's encoder without touching a sibling branch on the same tee.
        /// Subscriber counts are per stream, so the pause has to be per branch
        /// — a shared valve would take every fanned-out destination down with
        /// the one nobody happens to be watching.
        #[tokio::test]
        async fn pausing_one_branch_does_not_pause_its_sibling() {
            if gst::init().is_err() {
                eprintln!("skipping: gstreamer not available in this environment");
                return;
            }

            let (pipeline, tee) = build_test_pipeline();
            pipeline.set_state(gst::State::Playing).expect("pipeline should reach PLAYING");
            let (state_result, ..) = pipeline.state(gst::ClockTime::from_seconds(5));
            state_result.expect("pipeline should settle into PLAYING");

            let paused_branch = add_branch(&pipeline, &tee, BranchId(1), small_settings()).expect("add_branch");
            let live_branch = add_branch(&pipeline, &tee, BranchId(2), small_settings()).expect("add_branch");

            assert!(wait_for_sample(&paused_branch.appsink, Duration::from_secs(5)), "branch 1 produced nothing");
            assert!(wait_for_sample(&live_branch.appsink, Duration::from_secs(5)), "branch 2 produced nothing");

            paused_branch.set_paused(true, 0);
            // Drain whatever was already encoded and in flight before the
            // valve closed, then confirm nothing new arrives.
            while paused_branch.appsink.try_pull_sample(gst::ClockTime::from_mseconds(50)).is_some() {}
            assert!(
                !wait_for_sample(&paused_branch.appsink, Duration::from_millis(700)),
                "a paused branch must stop producing encoded output"
            );
            assert!(
                wait_for_sample(&live_branch.appsink, Duration::from_secs(5)),
                "pausing one destination must not pause another destination of the same capture"
            );

            paused_branch.set_paused(false, 0);
            assert!(
                wait_for_sample(&paused_branch.appsink, Duration::from_secs(5)),
                "a resumed branch must start producing again"
            );

            for branch in [paused_branch, live_branch] {
                tokio::time::timeout(Duration::from_secs(10), remove_branch(&pipeline, &tee, branch))
                    .await
                    .expect("cleanup should not hang")
                    .expect("cleanup should succeed");
            }
            pipeline.set_state(gst::State::Null).expect("pipeline should stop cleanly");
        }

        /// **Regression ("resuming a stream doesn't work"):** a branch that
        /// was paused for a long time must resume *at the live edge* — not
        /// replay the whole pause as duplicated stale frames.
        ///
        /// The bug this pins: the branch's `videorate drop-only=false` had
        /// `max-duplication-time=0`, i.e. *no limit* on how large a gap it
        /// would fill by duplicating the last frame it saw. The branch's
        /// `valve` sits directly upstream of that `videorate`, so a pause is
        /// indistinguishable from "the source went quiet" — and the instant
        /// the valve reopened, `videorate` synthesised one duplicate of the
        /// frozen pre-pause frame for **every frame period of the entire
        /// pause** before letting the first live frame through. Measured at a
        /// 35s pause: ~1000 stale duplicates, all encoded, all encrypted, all
        /// sent. The viewer's `decode::PacingState` then paced that backlog
        /// out by its (perfectly valid, evenly spaced) PTS — a real-time
        /// replay of the whole pause showing one frozen image, which is
        /// exactly the reported "resuming streams doesn't work, the streamer
        /// has to restart" symptom.
        ///
        /// Asserted two ways, because either alone is weak: the resumed
        /// branch's PTS must *jump across* the pause (not creep one frame
        /// past where it stopped), and the first second after resume must
        /// carry roughly one second's worth of frames rather than a burst.
        #[tokio::test]
        async fn a_long_pause_resumes_at_the_live_edge_instead_of_replaying_the_gap() {
            if gst::init().is_err() {
                eprintln!("skipping: gstreamer not available in this environment");
                return;
            }

            let (pipeline, tee) = build_test_pipeline();
            pipeline.set_state(gst::State::Playing).expect("pipeline should reach PLAYING");
            assert!(wait_until_playing(&pipeline, Duration::from_secs(30)), "pipeline never reached PLAYING");

            let framerate = 15u32;
            let branch = add_branch(&pipeline, &tee, BranchId(1), EncodeSettings { framerate, ..small_settings() })
                .expect("add_branch");
            assert!(wait_for_sample(&branch.appsink, Duration::from_secs(20)), "branch produced nothing to begin with");

            // Last PTS the branch emitted before the pause. Sampled from a
            // short window of *live* output first, then topped up with
            // whatever was still in flight when the valve closed.
            //
            // `Why the live window rather than only draining after pausing:`
            // closing the valve stops raw frames at the branch's entry, so
            // what is left downstream afterwards is at most a buffer or two
            // and can legitimately be nothing at all (`videorate` holds its
            // current frame until the next one arrives to compare against,
            // and with [`super::branch::RateCap`] there is no start-up
            // burst padding the appsink either). Reading a real PTS off the
            // running branch first makes this independent of that race; the
            // drain below still runs, so the value is the *last* one emitted.
            let mut last_pts_before = None;
            let warmup = Instant::now() + Duration::from_millis(500);
            while Instant::now() < warmup {
                if let Some(sample) = branch.appsink.try_pull_sample(gst::ClockTime::from_mseconds(100)) {
                    last_pts_before = sample.buffer().and_then(|b| b.pts()).or(last_pts_before);
                }
            }
            branch.set_paused(true, 0);
            while let Some(sample) = branch.appsink.try_pull_sample(gst::ClockTime::from_mseconds(100)) {
                last_pts_before = sample.buffer().and_then(|b| b.pts()).or(last_pts_before);
            }
            let last_pts_before = last_pts_before.expect("a pre-pause sample should carry a PTS");

            // Long enough that a full replay is unmistakable (at 15fps this
            // is 90 duplicate frames with the bug) while keeping the test
            // quick. The real report was ~35s; the mechanism is linear in
            // the pause, so 6s proves it just as well.
            let pause = Duration::from_secs(6);
            tokio::time::sleep(pause).await;
            branch.set_paused(false, 0);

            let window = Duration::from_secs(1);
            let deadline = Instant::now() + window;
            let mut first_pts_after = None;
            let mut count = 0u32;
            while Instant::now() < deadline {
                if let Some(sample) = branch.appsink.try_pull_sample(gst::ClockTime::from_mseconds(50)) {
                    count += 1;
                    if first_pts_after.is_none() {
                        first_pts_after = sample.buffer().and_then(|b| b.pts());
                    }
                }
            }
            let first_pts_after = first_pts_after.expect("the branch must produce something after resuming");
            let pts_jump = first_pts_after.saturating_sub(last_pts_before);
            eprintln!(
                "[resume] pts {last_pts_before} -> {first_pts_after} (jump {pts_jump}), \
                 {count} frames in the first second after a {pause:?} pause"
            );

            // The first frame after the pause must be a *live* one. With the
            // bug it is a duplicate of the pre-pause frame, one frame period
            // later; the floor here is half the pause, far above that and far
            // below the pause itself (so a little drain latency can't flake it).
            assert!(
                pts_jump > gst::ClockTime::from_mseconds(pause.as_millis() as u64 / 2),
                "resuming replayed the pause instead of jumping to the live edge \
                 (PTS advanced only {pts_jump} across a {pause:?} pause)"
            );
            // …and no catch-up burst behind it. Generous headroom (4x) so a
            // loaded parallel test run can't flake this, while a full replay
            // (which delivers the whole 6s backlog as fast as the encoder
            // manages) still lands far above it.
            assert!(
                count < framerate * 4,
                "resuming produced a catch-up burst: {count} frames in one second at {framerate}fps"
            );

            tokio::time::timeout(Duration::from_secs(10), remove_branch(&pipeline, &tee, branch))
                .await
                .expect("cleanup should not hang")
                .expect("cleanup should succeed");
            pipeline.set_state(gst::State::Null).expect("pipeline should stop cleanly");
        }

        /// A live **PipeWire** video source standing in for the portal's, at a
        /// realistic screen size and pixel format — the closest thing to the
        /// real capture path that can run unattended.
        ///
        /// `Why this exists at all:` every other test in this file feeds the
        /// pipeline from `videotestsrc`, which is a *self-paced, in-process,
        /// system-memory, tiny-frame* source. The real capture path is none of
        /// those things: `pipewiresrc` receives buffers from another process
        /// across a PipeWire link, at full screen resolution (megabytes per
        /// frame) in a packed 4-byte format, at whatever irregular rate the
        /// compositor delivers damage. A whole class of bug — anything to do
        /// with buffer size, negotiation against a live remote producer, or
        /// timing — can only show up on this path, and one did: the pre-tee
        /// rate conversion that stalled a real source dead while every
        /// `videotestsrc` test stayed green (see [`super::build_pipeline`]'s
        /// "Why there is no rate conversion before the `tee`").
        ///
        /// Returns `None` (test skips, doesn't fail) when PipeWire isn't usable
        /// here — no daemon, no `pw-dump`, or `pipewiresink` not installed —
        /// mirroring how the VAAPI tests skip on machines without a GPU.
        struct PipeWireProducer {
            pipeline: gst::Pipeline,
            node_id: u32,
            /// Present only for [`PipeWireProducer::start_static`]: the gate
            /// that goes silent after the first few frames.
            gate: Option<gst::Element>,
        }

        impl Drop for PipeWireProducer {
            fn drop(&mut self) {
                let _ = self.pipeline.set_state(gst::State::Null);
            }
        }

        impl PipeWireProducer {
            fn start(width: u32, height: u32) -> Option<Self> {
                Self::start_inner(width, height, false)
            }

            /// A **damage-driven** producer on an idle desktop: it delivers a
            /// handful of frames while the stream is being set up and then
            /// goes completely silent, exactly like a compositor with nothing
            /// to repaint. Call [`Self::go_silent`] once the consumer is
            /// connected to stop it (or leave it: the gate closes by itself
            /// after the first buffer).
            fn start_static(width: u32, height: u32) -> Option<Self> {
                Self::start_inner(width, height, true)
            }

            fn go_silent(&self) {
                if let Some(gate) = &self.gate {
                    gate.set_property("drop", true);
                }
            }

            fn start_inner(width: u32, height: u32, with_gate: bool) -> Option<Self> {
                static PRODUCER_SEQ: AtomicU32 = AtomicU32::new(0);
                let node_name = format!(
                    "sss-regression-source-{}-{}",
                    std::process::id(),
                    PRODUCER_SEQ.fetch_add(1, Ordering::Relaxed)
                );
                // `stream-properties` takes a `GstStructure` in
                // launch syntax — unquoted, or the quotes end up inside the
                // property value and the node keeps its default name.
                let gate = if with_gate { "valve name=gate drop=false ! " } else { "" };
                let description = format!(
                    "videotestsrc is-live=true pattern=ball \
                     ! video/x-raw,format=BGRx,width={width},height={height},framerate=60/1 \
                     ! {gate}pipewiresink mode=provide stream-properties=props,node.name={node_name}"
                );
                let Ok(element) = gst::parse::launch(&description) else {
                    return None;
                };
                let pipeline = element.downcast::<gst::Pipeline>().ok()?;
                if pipeline.set_state(gst::State::Playing).is_err() {
                    let _ = pipeline.set_state(gst::State::Null);
                    return None;
                }

                // The node only appears in the graph once the sink is actually
                // playing; poll rather than sleeping a fixed guess.
                let deadline = Instant::now() + Duration::from_secs(5);
                let node_id = loop {
                    if let Some(node_id) = Self::find_node(&node_name) {
                        break Some(node_id);
                    }
                    if Instant::now() >= deadline {
                        break None;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                };
                match node_id {
                    Some(node_id) => {
                        let gate = pipeline.by_name("gate");
                        Some(Self { pipeline, node_id, gate })
                    }
                    None => {
                        let _ = pipeline.set_state(gst::State::Null);
                        None
                    }
                }
            }

            /// `pw-dump`'s JSON graph, filtered to the node this producer
            /// created — the same shell-out-and-parse approach `audio.rs` uses
            /// for source discovery.
            fn find_node(node_name: &str) -> Option<u32> {
                let output = std::process::Command::new("pw-dump").output().ok()?;
                if !output.status.success() {
                    return None;
                }
                let objects: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
                // Every `?` here is confined to one object's own lookup chain:
                // applying `?` to a per-object field inside the loop body
                // would abandon the whole scan at the first object that
                // happens to lack it (most `pw-dump` objects have no
                // `info.props` at all).
                objects.as_array()?.iter().find_map(|object| {
                    let props = object.get("info")?.get("props")?;
                    let name = props.get("node.name")?.as_str()?;
                    if name != node_name {
                        return None;
                    }
                    Some(object.get("id")?.as_u64()? as u32)
                })
            }
        }

        /// **Regression (real-source path):** a destination branch must come up
        /// against a live `pipewiresrc` delivering *full-screen-sized* frames.
        ///
        /// The failure shape this pins is the one real sharing actually hit:
        /// the pipeline reaches `Playing`, the bus stays silent, the preview
        /// branches run — and the encode branch never sees a single frame, so
        /// `add_branch_live` times out waiting for its first IDR and sharing
        /// fails with a bare "encode branch produced no IDR within 5s". Every
        /// `videotestsrc`-fed test in this file stayed green throughout,
        /// because none of them involves a live cross-process producer or a
        /// full-screen-sized buffer.
        ///
        /// The resolution here is deliberately large (a 3840x2160 BGRx frame
        /// is ~33MB, well past `GstQueue`'s 10MB default byte limit, which
        /// each branch's entry `queue` leaves at its default). Keep it that
        /// way: this test is only worth its runtime while it exercises the
        /// buffer sizes a real screen produces.
        #[tokio::test]
        #[ignore = "touches the user's real PipeWire session; software 4K x264 with a 5 s budget flakes under host load — run with --ignored on a quiet machine"]
        async fn a_destination_branch_comes_up_against_a_real_pipewire_source() {
            if gst::init().is_err() {
                eprintln!("skipping: gstreamer not available in this environment");
                return;
            }
            let Some(producer) = PipeWireProducer::start(3840, 2160) else {
                eprintln!("skipping: no usable PipeWire daemon/pipewiresink/pw-dump in this environment");
                return;
            };

            let built = super::super::build_pipeline(&format!(
                "pipewiresrc path={} do-timestamp=true keepalive-time=33",
                producer.node_id
            ))
            .expect("pipeline should construct");
            built.pipeline.set_state(gst::State::Playing).expect("pipeline should reach PLAYING");
            assert!(
                wait_until_playing(&built.pipeline, Duration::from_secs(30)),
                "pipeline never reached PLAYING"
            );

            // Exactly what `spawn_destination` does for the first destination:
            // encode at whatever the source turned out to be.
            let (width, height) = super::super::negotiated_size(&built.tee).unwrap_or((0, 0));
            assert!(width > 0 && height > 0, "the tee should have negotiated a real frame size");
            let settings = EncodeSettings {
                width: width as u32,
                height: height as u32,
                framerate: 30,
                bitrate_kbps: 4_000,
                backend: EncoderBackend::Software,
                tune: TuneMode::default(),
                quality_level: QualityLevel::default(),
                gop_millis: DEFAULT_GOP_MILLIS,
                codec: VideoCodec::default(),
            };

            let result = add_branch_live(&built.pipeline, &built.tee, BranchId(1), settings).await;
            let (branch, _first_idr) = result.expect(
                "a destination branch must come up against a real, full-screen-sized PipeWire source \
                 — this is the exact failure real screen sharing hit",
            );
            // …and keep producing, not just emit the one proving IDR.
            assert!(
                wait_for_sample(&branch.appsink, Duration::from_secs(5)),
                "the branch stopped producing after its first IDR"
            );

            tokio::time::timeout(Duration::from_secs(10), remove_branch(&built.pipeline, &built.tee, branch))
                .await
                .expect("cleanup should not hang")
                .expect("cleanup should succeed");
            built.pipeline.set_state(gst::State::Null).expect("pipeline should stop cleanly");
        }

        /// **Regression (static desktop):** a destination branch must come up,
        /// and keep producing, against a *damage-driven* PipeWire producer that
        /// has gone completely silent — the shape of an idle monitor.
        ///
        /// `Why:` sharing an idle monitor through the real portal ended with
        /// "encode branch produced no IDR within 5s" while a repainting monitor
        /// worked. [`a_destination_branch_comes_up_against_a_real_pipewire_source`]
        /// cannot see that, because its producer repaints at 60 fps forever.
        #[tokio::test]
        async fn a_destination_branch_comes_up_against_a_silent_pipewire_source() {
            if gst::init().is_err() {
                eprintln!("skipping: gstreamer not available in this environment");
                return;
            }
            let Some(producer) = PipeWireProducer::start_static(1920, 1080) else {
                eprintln!("skipping: no usable PipeWire daemon/pipewiresink/pw-dump in this environment");
                return;
            };

            let built = super::super::build_pipeline(&format!(
                "pipewiresrc path={} do-timestamp=true keepalive-time=33",
                producer.node_id
            ))
            .expect("pipeline should construct");
            built.pipeline.set_state(gst::State::Playing).expect("pipeline should reach PLAYING");
            assert!(
                wait_until_playing(&built.pipeline, Duration::from_secs(30)),
                "pipeline never reached PLAYING"
            );
            // The compositor delivered what it had; from now on nothing changes.
            tokio::time::sleep(Duration::from_millis(300)).await;
            producer.go_silent();
            tokio::time::sleep(Duration::from_millis(700)).await;
            eprintln!(
                "[static] raw frames off the tee while the producer is silent: {:.1} fps",
                tap_tee_rate(&built.pipeline, &built.tee, Duration::from_millis(1500))
            );

            let (width, height) = super::super::negotiated_size(&built.tee).unwrap_or((0, 0));
            assert!(width > 0 && height > 0, "the tee should have negotiated a real frame size");
            let settings = EncodeSettings {
                width: width as u32,
                height: height as u32,
                framerate: 30,
                bitrate_kbps: 4_000,
                backend: EncoderBackend::Software,
                tune: TuneMode::default(),
                quality_level: QualityLevel::default(),
                gop_millis: DEFAULT_GOP_MILLIS,
                codec: VideoCodec::default(),
            };
            let started = Instant::now();
            let result = add_branch_live(&built.pipeline, &built.tee, BranchId(1), settings).await;
            eprintln!("[static] first IDR after {:?}", started.elapsed());
            let (branch, _first_idr) =
                result.expect("a destination branch must come up against a silent (static-desktop) source");
            let measured = Instant::now();
            let mut count = 0u32;
            while measured.elapsed() < Duration::from_secs(3) {
                if branch.appsink.try_pull_sample(gst::ClockTime::from_mseconds(50)).is_some() {
                    count += 1;
                }
            }
            eprintln!("[static] {count} encoded access units in 3s after the first IDR");
            assert!(count >= 20, "a static source must keep producing at roughly the branch rate, got {count} in 3s");

            tokio::time::timeout(Duration::from_secs(10), remove_branch(&built.pipeline, &built.tee, branch))
                .await
                .expect("cleanup should not hang")
                .expect("cleanup should succeed");
            built.pipeline.set_state(gst::State::Null).expect("pipeline should stop cleanly");
        }

        /// A running capture whose source can be silenced: a `videotestsrc`
        /// behind a `valve`, standing in for a damage-driven portal stream on
        /// an idle monitor. Close the gate with [`set_gate_closed`].
        ///
        /// `Why the gate starts open and is closed after PLAYING:` the fixed
        /// preview branches' appsinks need a first buffer to preroll, so a
        /// test pipeline whose source never delivers cannot reach `Playing`.
        /// The real portal pipeline does (its source is a live element that
        /// reports no-preroll); what these tests need is "the tee currently
        /// gets nothing", which is the same thing from the waiter's side.
        fn gated_capture() -> super::super::CapturePipeline {
            let built = super::super::build_pipeline(
                "videotestsrc is-live=true pattern=smpte \
                 ! video/x-raw,width=64,height=64,framerate=30/1 \
                 ! valve name=gate drop=false",
            )
            .expect("pipeline should construct");
            built.pipeline.set_state(gst::State::Playing).expect("pipeline should reach PLAYING");
            assert!(wait_until_playing(&built.pipeline, Duration::from_secs(30)), "pipeline never reached PLAYING");
            built
        }

        /// Task #79: the fixed room-preview branch (`preview_sink`, one JPEG per
        /// 30 s) must stay at ~1 fps even from a variable-rate (`framerate=0/1`)
        /// source like the portal's, in the System domain. Measured: its
        /// `videorate drop-only ! framerate=1/1` does cap there (the GPU twin
        /// measures `videorate0:src` 1.0 fps at a 239 fps source in the rig), so
        /// no `RateCap` is needed; this pins that, because the same shape
        /// failed to cap the live-preview branch.
        #[test]
        fn room_preview_branch_stays_near_one_fps_on_a_variable_rate_source() {
            gst::init().unwrap();
            let built = super::super::build_pipeline(
                "videotestsrc is-live=true pattern=smpte \
                 ! video/x-raw,width=640,height=360,framerate=240/1 \
                 ! capssetter caps=video/x-raw,framerate=0/1",
            )
            .unwrap();
            let frames = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
            let counter = frames.clone();
            built.preview_sink.static_pad("sink").unwrap().add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            });
            built.pipeline.set_state(gst::State::Playing).unwrap();
            assert!(wait_until_playing(&built.pipeline, Duration::from_secs(30)), "pipeline never reached PLAYING");
            std::thread::sleep(Duration::from_secs(4));
            let n = frames.load(std::sync::atomic::Ordering::Relaxed);
            built.pipeline.set_state(gst::State::Null).unwrap();
            assert!((1..=8).contains(&n), "a 1 fps room-preview branch on a 240 fps source passed {n} buffers in ~4 s");
        }

        /// Task #78: the live preview branch is silent while its valve is closed,
        /// delivers scaled RGBA at <= 30 fps when opened, and is silent again
        /// (frame counter frozen) once closed.
        #[test]
        fn live_preview_branch_is_gated_by_its_valve() {
            gst::init().unwrap();
            let built = super::super::build_pipeline("videotestsrc is-live=true pattern=smpte ! video/x-raw,width=1280,height=720,framerate=120/1").unwrap();
            built.pipeline.set_state(gst::State::Playing).unwrap();
            let (live, tee) = (&built.live, &built.tee);
            let frames = || live.frames.load(std::sync::atomic::Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(500));
            assert_eq!(frames(), 0, "closed valve: nothing may reach the sink");
            // The closed branch must not stall the others (a sink that waits for preroll did).
            assert!(
                built.preview_sink.try_pull_sample(gst::ClockTime::from_seconds(3)).is_some(),
                "the room-preview branch must keep flowing while the live preview is closed"
            );

            live.set(tee, true);
            std::thread::sleep(Duration::from_secs(2));
            let opened = frames();
            assert!((20..=75).contains(&opened), "2 s open should give ~60 frames at 30 fps, got {opened}");
            let sample = live.sink.try_pull_sample(gst::ClockTime::from_mseconds(500)).expect("a frame");
            let f = super::super::sample_to_live_frame(&sample).unwrap();
            assert_eq!((f.width, f.height), (1280, 720), "a 720p source is passed on at its own size (never upscaled)");
            assert_eq!(f.rgba.len(), 1280 * 720 * 4);
            assert!(f.rgba.chunks_exact(4).all(|p| p[3] == 255));

            live.set(tee, false);
            std::thread::sleep(Duration::from_millis(200));
            let closed = frames();
            std::thread::sleep(Duration::from_secs(1));
            assert_eq!(frames(), closed, "closed again: the counter must not move");

            live.set(tee, true);
            std::thread::sleep(Duration::from_secs(1));
            assert!(frames() > closed + 10, "reopening resumes the flow");
            built.pipeline.set_state(gst::State::Null).unwrap();
        }

        #[test]
        fn live_frame_is_swizzled_from_bgra_to_rgba_and_opaque() {
            gst::init().unwrap();
            // 2x1: pixel 0 = B 1, G 2, R 3, A 0; pixel 1 = B 10, G 20, R 30, A 7.
            let info = gst_video::VideoInfo::builder(gst_video::VideoFormat::Bgra, 2, 1).build().unwrap();
            let mut buffer = gst::Buffer::with_size(info.size()).unwrap();
            buffer.get_mut().unwrap().map_writable().unwrap().copy_from_slice(&[1, 2, 3, 0, 10, 20, 30, 7]);
            let sample = gst::Sample::builder().buffer(&buffer).caps(&info.to_caps().unwrap()).build();
            let f = super::super::sample_to_live_frame(&sample).unwrap();
            assert_eq!((f.width, f.height), (2, 1));
            assert_eq!(f.rgba, vec![3, 2, 1, 255, 30, 20, 10, 255]);
        }

        #[test]
        fn live_preview_size_fits_the_box_keeps_aspect_and_never_upscales() {
            let (mw, mh) = (super::super::LIVE_PREVIEW_MAX_W, super::super::LIVE_PREVIEW_MAX_H);
            assert_eq!((mw, mh), (1920, 1080));
            assert_eq!(super::super::fit_live_size(1920, 1080, mw, mh), (1920, 1080));
            assert_eq!(super::super::fit_live_size(3840, 2160, mw, mh), (1920, 1080));
            assert_eq!(super::super::fit_live_size(3840, 1080, mw, mh), (1920, 540));
            assert_eq!(super::super::fit_live_size(1080, 1920, mw, mh), (608, 1080));
            assert_eq!(super::super::fit_live_size(320, 200, mw, mh), (320, 200));
            assert_eq!(super::super::fit_live_size(0, 0, mw, mh), (mw, mh));
        }

        fn set_gate_closed(built: &super::super::CapturePipeline, closed: bool) {
            built.pipeline.by_name("gate").expect("gate").set_property("drop", closed);
        }

        /// **Regression (idle monitor):** a destination added to a capture
        /// that has not produced a frame yet must *wait*, not fail — and come
        /// up as soon as the first frame arrives.
        ///
        /// The wait is deliberately longer than twice [`FIRST_IDR_TIMEOUT`]:
        /// before the fix, a silent source burned the hardware encoder's 5s
        /// deadline, then the software retry's, and the share died with
        /// "encode branch produced no IDR".
        #[tokio::test]
        async fn a_destination_waits_for_the_first_frame_of_an_idle_source_instead_of_failing() {
            if gst::init().is_err() {
                eprintln!("skipping: gstreamer not available in this environment");
                return;
            }
            let built = gated_capture();
            set_gate_closed(&built, true);
            tokio::time::sleep(Duration::from_millis(300)).await;

            let pipeline = built.pipeline.clone();
            let tee = built.tee.clone();
            let task = tokio::spawn(async move {
                add_branch_live_waiting(&pipeline, &tee, BranchId(1), small_settings(), SourceWait::Indefinite).await
            });

            tokio::time::sleep(FIRST_IDR_TIMEOUT + Duration::from_millis(500)).await;
            assert!(!task.is_finished(), "the destination must keep waiting for an idle source, not fail");

            // The screen finally changes.
            set_gate_closed(&built, false);
            let result = tokio::time::timeout(Duration::from_secs(20), task)
                .await
                .expect("the branch must come up promptly once a frame arrives")
                .expect("task must not panic");
            let (branch, _idr) = result.expect("branch should come up once the source produces");

            tokio::time::timeout(Duration::from_secs(10), remove_branch(&built.pipeline, &built.tee, branch))
                .await
                .expect("cleanup should not hang")
                .expect("cleanup should succeed");
            built.pipeline.set_state(gst::State::Null).expect("pipeline should stop cleanly");
        }

        /// The bounded flavour (used by branch swaps) still fails on a dead
        /// source, and a stopped capture releases a waiter instead of leaving
        /// it parked forever.
        #[tokio::test]
        async fn waiting_for_a_source_frame_is_bounded_when_asked_and_ends_when_the_capture_stops() {
            if gst::init().is_err() {
                eprintln!("skipping: gstreamer not available in this environment");
                return;
            }
            let built = gated_capture();
            set_gate_closed(&built, true);
            tokio::time::sleep(Duration::from_millis(300)).await;

            let err = wait_for_source_frame(&built.pipeline, &built.tee, SourceWait::Bounded(Duration::from_millis(600)))
                .await
                .expect_err("a bounded wait on a dead source must fail");
            assert!(format!("{err:#}").contains("no frame"), "{err:#}");

            let pipeline = built.pipeline.clone();
            let tee = built.tee.clone();
            let waiter =
                tokio::spawn(async move { wait_for_source_frame(&pipeline, &tee, SourceWait::Indefinite).await });
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(!waiter.is_finished());
            built.pipeline.set_state(gst::State::Null).expect("pipeline should stop cleanly");
            let err = tokio::time::timeout(Duration::from_secs(5), waiter)
                .await
                .expect("stopping the capture must release the waiter")
                .expect("task must not panic")
                .expect_err("a stopped capture is an error for the waiter");
            assert!(format!("{err:#}").contains("stopped"), "{err:#}");
        }

        /// `awaiting_first_frame`'s flag is false until a buffer reaches the
        /// tee, and true after.
        #[tokio::test]
        async fn the_capture_reports_when_it_has_produced_its_first_frame() {
            if gst::init().is_err() {
                eprintln!("skipping: gstreamer not available in this environment");
                return;
            }
            let built = super::super::build_pipeline(
                "videotestsrc is-live=true pattern=smpte ! video/x-raw,width=64,height=64,framerate=30/1",
            )
            .expect("pipeline should construct");
            assert!(!built.frame_seen.load(Ordering::Acquire), "nothing has run yet");
            built.pipeline.set_state(gst::State::Playing).expect("pipeline should reach PLAYING");
            assert!(wait_until_playing(&built.pipeline, Duration::from_secs(30)), "pipeline never reached PLAYING");
            assert!(built.frame_seen.load(Ordering::Acquire), "a running source must have flipped the flag");
            built.pipeline.set_state(gst::State::Null).expect("pipeline should stop cleanly");
        }

        /// Removing a branch from a capture that has gone silent must drain
        /// promptly. The EOS used to be injected only from a probe that fires
        /// on the next *buffer*, so on a silent source every removal burned its
        /// full 5s drain timeout ("did not drain to EOS within 5s") — which is
        /// what a failed share on an idle monitor logged right after the IDR
        /// error.
        #[tokio::test]
        async fn removing_a_branch_from_a_silent_capture_does_not_wait_out_the_drain_timeout() {
            if gst::init().is_err() {
                eprintln!("skipping: gstreamer not available in this environment");
                return;
            }
            let built = gated_capture();
            let branch = add_branch(&built.pipeline, &built.tee, BranchId(1), small_settings())
                .expect("branch should build");
            assert!(wait_for_sample(&branch.appsink, Duration::from_secs(20)), "branch produced nothing");

            // The screen goes idle for good (no keepalive in this test).
            set_gate_closed(&built, true);
            tokio::time::sleep(Duration::from_millis(500)).await;

            let started = Instant::now();
            remove_branch(&built.pipeline, &built.tee, branch).await.expect("removal should succeed");
            let took = started.elapsed();
            assert!(took < Duration::from_secs(3), "removal from a silent capture took {took:?}; it waited out the drain timeout");
            built.pipeline.set_state(gst::State::Null).expect("pipeline should stop cleanly");
        }

        /// **Sibling isolation:** two destinations off one capture each hold
        /// their *own* framerate, and everything that happens to one of them —
        /// a settings change (branch swap), a pause, being removed entirely —
        /// leaves the other's rate undisturbed.
        ///
        /// `Why measured rates rather than "it still produces something":` the
        /// risk fan-out introduces is not that a sibling dies outright (that
        /// would be obvious), it is that one destination's churn quietly drags
        /// another's rate around — a shared `videorate` renegotiating, a tee
        /// stalling while one branch reconfigures, a swap draining buffers a
        /// sibling needed. Only a before/after *rate* comparison catches that.
        #[tokio::test]
        async fn sibling_destinations_keep_their_own_rate_through_a_swap_and_a_removal() {
            if gst::init().is_err() {
                eprintln!("skipping: gstreamer not available in this environment");
                return;
            }

            // A 60fps source so both a 30fps and a 10fps destination are
            // genuine down-conversions the branch has to perform itself.
            let built = super::super::build_pipeline(
                "videotestsrc is-live=true pattern=smpte ! video/x-raw,width=64,height=64,framerate=60/1",
            )
            .expect("pipeline should construct");
            built.pipeline.set_state(gst::State::Playing).expect("pipeline should reach PLAYING");
            assert!(
                wait_until_playing(&built.pipeline, Duration::from_secs(30)),
                "pipeline never reached PLAYING"
            );

            let settings = |framerate: u32| EncodeSettings { framerate, ..small_settings() };
            let observer = add_branch(&built.pipeline, &built.tee, BranchId(1), settings(30))
                .expect("observer branch should build");
            let subject = add_branch(&built.pipeline, &built.tee, BranchId(2), settings(10))
                .expect("subject branch should build");
            // Generous first-sample waits: `cargo test` runs this file's
            // GStreamer tests in parallel, and a dozen live pipelines
            // competing for CPU can push a fresh branch's first encoded frame
            // well past the few hundred milliseconds it takes when run alone.
            assert!(wait_for_sample(&observer.appsink, Duration::from_secs(20)), "observer produced nothing");
            assert!(wait_for_sample(&subject.appsink, Duration::from_secs(20)), "subject produced nothing");

            let measure = |branch: &EncodeBranch| -> f64 {
                // The branch's appsink never drops (a backlog from the time
                // this branch was not being read would inflate the window),
                // so start from an empty queue.
                while branch.appsink.try_pull_sample(gst::ClockTime::ZERO).is_some() {}
                let window = Duration::from_millis(1500);
                let deadline = Instant::now() + window;
                let mut count = 0u32;
                while Instant::now() < deadline {
                    if branch.appsink.try_pull_sample(gst::ClockTime::from_mseconds(50)).is_some() {
                        count += 1;
                    }
                }
                count as f64 / window.as_secs_f64()
            };

            // Each destination really does run at its own rate off the one
            // shared capture — the premise everything below rests on.
            let observer_before = measure(&observer);
            let subject_before = measure(&subject);
            eprintln!("[siblings] baseline: observer(30fps)={observer_before:.1} subject(10fps)={subject_before:.1}");
            // Deliberately a *relative* claim: under parallel test load every
            // absolute rate sags together, so "the 30fps one runs
            // meaningfully faster than the 10fps one" is the load-robust way
            // to state "each destination holds its own rate". Every assertion
            // below is likewise relative to this same run's own baseline.
            assert!(
                observer_before > subject_before * 1.5,
                "the two destinations should run at their own different rates, measured                  observer(30fps)={observer_before:.1} subject(10fps)={subject_before:.1}"
            );
            assert!(observer_before > 5.0, "the pipeline appears not to be running at all");

            // 1. Pause the subject: the observer must not notice.
            subject.set_paused(true, 0);
            let observer_paused = measure(&observer);
            subject.set_paused(false, 0);
            assert!(
                (observer_paused - observer_before).abs() < observer_before * 0.4,
                "pausing a sibling destination changed this one's rate ({observer_before:.1} -> {observer_paused:.1})"
            );

            // 2. Swap the subject to a different resolution *and* rate — a
            //    real tier-2 branch swap on the live tee.
            let runtime = destination::DestinationRuntime::shared(Instant::now(), small_params());
            runtime.lock().unwrap().note_encoded_frame(true, b"idr", Instant::now());
            let swapped = swap_to_new_branch(
                &built.pipeline,
                &built.tee,
                &runtime,
                subject,
                BranchId(3),
                VideoParams { width: 32, height: 32, framerate: 5, ..small_params() },
            )
            .await;
            let new_subject = match swapped {
                SwapOutcome::Swapped(branch) => branch,
                SwapOutcome::KeptOld(_, e) => panic!("the swap should have succeeded: {e:#}"),
            };
            let observer_after_swap = measure(&observer);
            eprintln!("[siblings] after sibling swap: observer={observer_after_swap:.1}");
            assert!(
                (observer_after_swap - observer_before).abs() < observer_before * 0.4,
                "swapping a sibling's branch changed this one's rate ({observer_before:.1} -> {observer_after_swap:.1})"
            );

            // 3. Remove the subject entirely: the observer keeps going at its
            //    own rate (the classic "removing one branch EOS'd the whole
            //    tee" failure would show up here as a rate of 0).
            tokio::time::timeout(Duration::from_secs(10), remove_branch(&built.pipeline, &built.tee, new_subject))
                .await
                .expect("removal should not hang")
                .expect("removal should succeed");
            let observer_after_removal = measure(&observer);
            eprintln!("[siblings] after sibling removal: observer={observer_after_removal:.1}");
            assert!(
                (observer_after_removal - observer_before).abs() < observer_before * 0.4,
                "removing a sibling destination changed this one's rate ({observer_before:.1} -> {observer_after_removal:.1})"
            );

            tokio::time::timeout(Duration::from_secs(10), remove_branch(&built.pipeline, &built.tee, observer))
                .await
                .expect("cleanup should not hang")
                .expect("cleanup should succeed");
            built.pipeline.set_state(gst::State::Null).expect("pipeline should stop cleanly");
        }

    }
}

// ---------------------------------------------------------------------
// Gamescope (row 142)
// ---------------------------------------------------------------------

/// Sharing a gamescope session directly: its PipeWire `Video/Source` node is read with `pipewiresrc target-object=`
/// (no portal, no picker; [`CaptureSource::Gamescope`]).
///
/// Detection reads `pw-dump` (the same parser the audio sources use): a node whose `media.class` is `Video/Source`
/// and whose `node.name` or `media.name` contains "gamescope", ignoring case. A custom build names itself
/// `gamescope-ritz` (`media.name = gamescope`), stock gamescope `gamescope`; audio nodes of the same name and webcams
/// (`Video/Source`, `v4l2_input...`) never match.
///
/// The OBS virtual camera (row 173) is **not** found there: it is a v4l2loopback device, and WirePlumber enumerates it
/// while it is still output-only, so PipeWire has a `Video/Device` for it but never a `Video/Source` node. It is a camera
/// of [`webcam::list_cameras`] named "OBS Virtual Camera" (listed only while OBS writes to it) and is read through the
/// webcam source ([`webcam::source_fragment`]), but labelled and announced as a screen, not as the person's webcam.
pub mod gamescope {
    use super::*;
    use crate::audio::{PwObject, prop_str, prop_u64, run_pw_dump};

    /// The wire label of a gamescope share (any label that is not `Webcam...` is a screen to every viewer).
    pub const LABEL: &str = "Gamescope";
    /// The wire label of an OBS virtual camera share (row 173); like [`LABEL`] it is a screen to every viewer.
    pub const OBS_LABEL: &str = "OBS Virtual Camera";
    /// The same as [`TOKEN_PREFIX`] for an OBS virtual camera capture.
    pub const OBS_TOKEN_PREFIX: &str = "obs:";
    /// A gamescope capture's [`CaptureHandle::restore_token`] is this + the node's `node.name`, so the session's
    /// restart (which only carries that string) finds the node again instead of asking the portal.
    pub const TOKEN_PREFIX: &str = "node:";
    /// How long a `pw-dump` may take before the answer is "no gamescope": a stuck daemon must not stall the Share button.
    const DETECT_TIMEOUT: Duration = Duration::from_secs(2);
    /// The same for listing the cameras (it opens every device).
    const CAMERA_TIMEOUT: Duration = Duration::from_secs(3);

    /// What a directly read node is: a gamescope session or the OBS virtual camera (row 173). Both take the same
    /// `pipewiresrc target-object=` path; only label, restart token and detection differ.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Kind {
        Gamescope,
        ObsCamera,
    }

    impl Kind {
        pub fn label(self) -> &'static str {
            match self {
                Kind::Gamescope => LABEL,
                Kind::ObsCamera => OBS_LABEL,
            }
        }
        pub fn token_prefix(self) -> &'static str {
            match self {
                Kind::Gamescope => TOKEN_PREFIX,
                Kind::ObsCamera => OBS_TOKEN_PREFIX,
            }
        }
        /// The kind a wire/stage label stands for.
        pub fn from_label(label: &str) -> Option<Kind> {
            [Kind::Gamescope, Kind::ObsCamera].into_iter().find(|k| k.label() == label)
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Node {
        pub kind: Kind,
        /// `node.name`: what survives a restart of the game. Several sessions of one game share it.
        pub name: String,
        /// `object.serial`: unique and ever increasing, so it names exactly one session and orders sessions by age.
        /// It is what `pipewiresrc target-object=` is given when there is one.
        pub serial: Option<u64>,
        /// What tells this session from another of the same name: the game's process name (a child of the gamescope
        /// process `application.process.id`), else `pid <n>` of gamescope itself. `None` for an OBS camera.
        pub detail: Option<String>,
        /// An OBS camera's device and mode (the device number can change, so only `name` survives a restart).
        pub camera: Option<webcam::Spec>,
    }

    /// Which node a capture is after, and what a restart may substitute (row 252): the content of a
    /// [`CaptureHandle::restore_token`] of a direct node.
    ///
    /// Token: `node:<serial>:<floor>:<name>` (gamescope; the numbers may be empty) or `obs:<card name>`. A token of the
    /// older shape `node:<name>` still parses (no serial, no floor).
    /// *Why a serial:* two sessions of one game have the same `node.name` (`gamescope-ritz`), the picker listed both and the
    /// capture always showed the one started first. *Why a floor:* when the chosen serial is gone, a relaunch of the game
    /// may be adopted, but never a session that was already running (even one started during the share): closing game A
    /// must not start showing game B. `object.serial` only ever grows, so the highest serial seen when the capture was lost
    /// is the line: only a node above it is new. [`Self::with_floor`] sets it at the loss.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Wanted {
        pub kind: Kind,
        pub name: String,
        pub serial: Option<u64>,
        /// Only nodes with a serial above this may replace a vanished `serial`.
        pub floor: Option<u64>,
    }

    impl Wanted {
        /// The node as chosen (no floor yet).
        pub fn of(node: &Node) -> Self {
            Self { kind: node.kind, name: node.name.clone(), serial: node.serial, floor: None }
        }

        pub fn token(&self) -> String {
            match self.kind {
                Kind::ObsCamera => format!("{}{}", OBS_TOKEN_PREFIX, self.name),
                Kind::Gamescope => {
                    let n = |v: Option<u64>| v.map(|v| v.to_string()).unwrap_or_default();
                    format!("{TOKEN_PREFIX}{}:{}:{}", n(self.serial), n(self.floor), self.name)
                }
            }
        }

        pub fn from_token(token: &str) -> Option<Wanted> {
            if let Some(name) = token.strip_prefix(OBS_TOKEN_PREFIX) {
                return Some(Wanted { kind: Kind::ObsCamera, name: name.to_string(), serial: None, floor: None });
            }
            let rest = token.strip_prefix(TOKEN_PREFIX)?;
            let mut parts = rest.splitn(3, ':');
            let (a, b, c) = (parts.next()?, parts.next(), parts.next());
            let num = |s: &str| if s.is_empty() { Some(None) } else { s.parse::<u64>().ok().map(Some) };
            if let (Some(b), Some(c)) = (b, c)
                && let (Some(serial), Some(floor)) = (num(a), num(b))
            {
                return Some(Wanted { kind: Kind::Gamescope, name: c.to_string(), serial, floor });
            }
            // The older `node:<name>` (the name may contain colons).
            Some(Wanted { kind: Kind::Gamescope, name: rest.to_string(), serial: None, floor: None })
        }

        /// `token` with the floor set (`None` when it is not a gamescope token).
        pub fn with_floor(token: &str, floor: u64) -> Option<String> {
            let mut w = Self::from_token(token).filter(|w| w.kind == Kind::Gamescope)?;
            w.floor = Some(floor);
            Some(w.token())
        }

        /// The node of `nodes` this stands for now: the chosen serial if it still exists; else, for a node that had a
        /// serial, a same-named node newer than the floor (none without a floor: nothing is adopted blindly); a node
        /// without any serial is found by name, as before.
        pub fn pick<'a>(&self, nodes: &'a [Node]) -> Option<&'a Node> {
            let mut same = nodes.iter().filter(|n| n.kind == self.kind && n.name == self.name);
            match (self.kind, self.serial) {
                (Kind::ObsCamera, _) | (_, None) => same.next(),
                (_, Some(s)) => {
                    let mut same: Vec<&Node> = same.collect();
                    if let Some(n) = same.iter().find(|n| n.serial == Some(s)) {
                        return Some(n);
                    }
                    let floor = self.floor?;
                    same.retain(|n| n.serial.is_some_and(|x| x > floor));
                    same.into_iter().min_by_key(|n| n.serial)
                }
            }
        }
    }

    /// The highest `object.serial` of anything in a `pw-dump` snapshot.
    pub(crate) fn max_serial_in(objects: &[PwObject]) -> Option<u64> {
        objects.iter().filter_map(|o| prop_u64(o.info.as_ref()?.props.as_ref()?, "object.serial")).max()
    }

    /// [`max_serial_in`] of now (`None` for a failing `pw-dump` or a timeout): what the session takes when a gamescope
    /// capture is lost ([`Wanted::with_floor`]).
    pub async fn serial_floor() -> Option<u64> {
        let dump = tokio::time::timeout(DETECT_TIMEOUT, tokio::task::spawn_blocking(run_pw_dump)).await.ok()?.ok()?.ok()?;
        max_serial_in(&dump)
    }

    /// The name of the game inside gamescope process `pid`: the first descendant (two levels) whose command is not a
    /// wrapper or gamescope itself; else `pid <pid>`.
    fn describe(pid: Option<u64>) -> Option<String> {
        let pid = pid?;
        // Every thread lists the children it forked itself, so all threads are read.
        let children = |p: u64| -> Vec<u64> {
            let Ok(tasks) = std::fs::read_dir(format!("/proc/{p}/task")) else { return Vec::new() };
            tasks
                .flatten()
                .filter_map(|t| std::fs::read_to_string(t.path().join("children")).ok())
                .flat_map(|s| s.split_whitespace().filter_map(|c| c.parse().ok()).collect::<Vec<u64>>())
                .collect()
        };
        let comm = |p: u64| std::fs::read_to_string(format!("/proc/{p}/comm")).ok().map(|c| c.trim().to_string());
        let skip = |c: &str| c.starts_with("gamescope") || matches!(c, "sh" | "bash" | "env" | "sleep" | "reaper" | "pressure-vessel");
        let mut level = children(pid);
        for _ in 0..4 {
            if let Some(c) = level.iter().filter_map(|p| comm(*p)).find(|c| !skip(c)) {
                return Some(c);
            }
            level = level.iter().flat_map(|p| children(*p)).collect();
        }
        Some(format!("pid {pid}"))
    }

    /// Every gamescope video node of a `pw-dump` snapshot, in graph order.
    pub(crate) fn nodes_in(objects: &[PwObject]) -> Vec<Node> {
        objects
            .iter()
            .filter(|o| o.obj_type.as_deref() == Some("PipeWire:Interface:Node"))
            .filter_map(|o| {
                let props = o.info.as_ref()?.props.as_ref()?;
                if prop_str(props, "media.class") != Some("Video/Source") {
                    return None;
                }
                let name = prop_str(props, "node.name")?;
                let hit = |s: &str| s.to_ascii_lowercase().contains("gamescope");
                (hit(name) || prop_str(props, "media.name").is_some_and(hit))
                    .then(|| Node {
                        kind: Kind::Gamescope,
                        name: name.to_string(),
                        serial: prop_u64(props, "object.serial"),
                        // The node's own `application.process.id`, else the one of the client that owns it.
                        detail: describe(prop_u64(props, "application.process.id").or_else(|| {
                            let client = prop_u64(props, "client.id")?;
                            objects.iter().find(|c| u64::from(c.id) == client).and_then(|c| prop_u64(c.info.as_ref()?.props.as_ref()?, "application.process.id"))
                        })),
                        camera: None,
                    })
            })
            .collect()
    }

    /// The V4L2 card name of the OBS virtual camera.
    const OBS_CARD: &str = "OBS Virtual Camera";

    /// The OBS virtual cameras among `cams`: a camera whose name contains "OBS Virtual Camera", ignoring case, read in
    /// its biggest mode.
    pub(crate) fn obs_cameras_in(cams: &[webcam::Camera]) -> Vec<Node> {
        cams.iter()
            .filter(|c| c.name.to_ascii_lowercase().contains(&OBS_CARD.to_ascii_lowercase()))
            .filter_map(|c| {
                let mode = c.modes.iter().max_by_key(|m| (m.pixels(), m.framerate()))?.clone();
                Some(Node { kind: Kind::ObsCamera, name: OBS_CARD.to_string(), serial: None, detail: None, camera: Some(webcam::Spec { device: c.device.clone(), mode }) })
            })
            .collect()
    }

    /// The node `wanted` stands for ([`Wanted::pick`]), or the first one of `kind` when `None`. Runs `pw-dump` off the
    /// async threads and answers `None` for a missing node, a failing `pw-dump` and a timeout alike.
    pub async fn find(kind: Kind, wanted: Option<&Wanted>) -> Option<Node> {
        let all = find_all().await;
        match wanted {
            Some(w) => w.pick(&all).cloned(),
            None => all.into_iter().find(|n| n.kind == kind),
        }
    }

    /// Every such node now (empty for a failing `pw-dump` or a timeout): what a Share click asks.
    pub async fn find_all() -> Vec<Node> {
        // The device monitor opens each camera: off the async threads and under a timeout, like `pw-dump`.
        let cams = tokio::time::timeout(CAMERA_TIMEOUT, tokio::task::spawn_blocking(webcam::list_cameras)).await;
        let mut nodes = probe().await.unwrap_or_default();
        nodes.extend(obs_cameras_in(&cams.ok().and_then(Result::ok).unwrap_or_default()));
        nodes
    }

    async fn probe() -> Option<Vec<Node>> {
        let dump = tokio::time::timeout(DETECT_TIMEOUT, tokio::task::spawn_blocking(run_pw_dump)).await.ok()?.ok()?;
        Some(nodes_in(&dump.map_err(|e| tracing::debug!("gamescope detection: {e:#}")).ok()?))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// The shape of the user's host (`pw-dump`, 2026-11-05): the gamescope video node, its audio sink and stream
        /// of the same name, and a webcam.
        const DUMP: &str = r#"[
          {"id":50,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Video/Source","node.name":"gamescope-ritz","media.name":"gamescope","object.serial":777}}},
          {"id":51,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Stream/Output/Audio","node.name":"gamescope-ritz"}}},
          {"id":52,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Audio/Sink","node.name":"gamescope"}}},
          {"id":53,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Video/Source","node.name":"v4l2_input.pci-0000_00_14.0-usb-0_5_1.0","media.name":"Webcam"}}},
          {"id":54,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Video/Source","node.name":"stream.7","media.name":"Gamescope"}}},
          {"id":55,"type":"PipeWire:Interface:Port","info":{"direction":"output","props":{"port.name":"capture_1","node.name":"gamescope-ritz"}}},
          {"id":56,"type":"PipeWire:Interface:Device","info":{"props":{"media.class":"Video/Device","device.description":"OBS Virtual Camera","api.v4l2.cap.driver":"v4l2 loopback"}}}
        ]"#;

        #[test]
        fn only_a_gamescope_video_source_is_detected() {
            let objects: Vec<PwObject> = serde_json::from_str(DUMP).unwrap();
            let nodes = nodes_in(&objects);
            assert_eq!(
                nodes,
                vec![
                    Node { kind: Kind::Gamescope, name: "gamescope-ritz".into(), serial: Some(777), detail: None, camera: None },
                    Node { kind: Kind::Gamescope, name: "stream.7".into(), serial: None, detail: None, camera: None },
                ]
            );
            assert!(nodes_in(&[]).is_empty());
        }

        #[test]
        // `CaptureSource::Gamescope` exists on Linux only (Windows `cargo check --all-targets`, row 231).
        #[cfg(target_os = "linux")]
        fn a_gamescope_capture_restarts_on_its_node_by_name() {
            let source = CaptureSource::Gamescope(Node { kind: Kind::Gamescope, name: "gamescope-ritz".into(), serial: Some(1), detail: None, camera: None });
            assert_eq!(source.restore_token().as_deref(), Some("node:1::gamescope-ritz"));
            let fragment = source.launch_fragment(60);
            assert!(fragment.starts_with("pipewiresrc target-object=\"1\" ") && !fragment.contains("fd="), "{fragment}");
            // No serial: the name is the target, as before.
            let nameless = CaptureSource::Gamescope(Node { kind: Kind::Gamescope, name: "gamescope-ritz".into(), serial: None, detail: None, camera: None });
            assert!(nameless.launch_fragment(60).starts_with("pipewiresrc target-object=\"gamescope-ritz\" "));
            assert_eq!(nameless.restore_token().as_deref(), Some("node:::gamescope-ritz"));
            assert_eq!(source.wire_label(), LABEL);
            assert!(source.silence_means_lost());
            assert_eq!(Wanted::from_token("node:gamescope-ritz"), Some(Wanted { kind: Kind::Gamescope, name: "gamescope-ritz".into(), serial: None, floor: None }));
        }

        fn node(name: &str, serial: Option<u64>) -> Node {
            Node { kind: Kind::Gamescope, name: name.into(), serial, detail: None, camera: None }
        }

        #[test]
        fn the_second_of_two_same_named_sessions_is_captured_and_remembered_by_its_serial() {
            let nodes = [node("gamescope-ritz", Some(257_346)), node("gamescope-ritz", Some(263_382))];
            let wanted = Wanted::of(&nodes[1]);
            assert_eq!(wanted.pick(&nodes), Some(&nodes[1]));
            let source = CaptureSource::Gamescope(nodes[1].clone());
            assert!(source.launch_fragment(60).starts_with("pipewiresrc target-object=\"263382\" "));
            let token = source.restore_token().unwrap();
            assert_eq!(token, "node:263382::gamescope-ritz");
            assert_eq!(Wanted::from_token(&token), Some(wanted));
        }

        #[test]
        fn a_restart_stays_on_the_chosen_session_while_it_exists() {
            let nodes = [node("gamescope-ritz", Some(10)), node("gamescope-ritz", Some(20))];
            let w = Wanted::from_token("node:20:25:gamescope-ritz").unwrap();
            assert_eq!(w.pick(&nodes), Some(&nodes[1]));
        }

        #[test]
        fn a_vanished_session_is_never_replaced_by_one_that_was_already_running() {
            // A (10) was shared, B (20) was running when A was lost (floor 20): closing A must not show B.
            let w = Wanted::from_token("node:10:20:gamescope-ritz").unwrap();
            assert_eq!(w.pick(&[node("gamescope-ritz", Some(20))]), None, "B was already running");
            // ... not even one started after the share began but before the loss.
            assert_eq!(w.pick(&[node("gamescope-ritz", Some(15))]), None);
            // A relaunch (30, newer than the floor) is adopted; the oldest of several new ones.
            let relaunch = [node("gamescope-ritz", Some(20)), node("gamescope-ritz", Some(31)), node("gamescope-ritz", Some(30))];
            assert_eq!(w.pick(&relaunch).and_then(|n| n.serial), Some(30));
            // Another name is never adopted.
            assert_eq!(w.pick(&[node("gamescope", Some(99))]), None);
            // Without a floor nothing is adopted blindly.
            let no_floor = Wanted::from_token("node:10::gamescope-ritz").unwrap();
            assert_eq!(no_floor.pick(&[node("gamescope-ritz", Some(99))]), None);
        }

        #[test]
        fn tokens_round_trip_and_the_floor_is_added_at_the_loss() {
            assert_eq!(Wanted::with_floor("node:263382::gamescope-ritz", 300_000).as_deref(), Some("node:263382:300000:gamescope-ritz"));
            // A name with colons survives, and the older token shape still parses.
            let w = Wanted::from_token("node:5:6:a:b").unwrap();
            assert_eq!((w.serial, w.floor, w.name.as_str()), (Some(5), Some(6), "a:b"));
            let old = Wanted::from_token("node:stream:7").unwrap();
            assert_eq!((old.serial, old.name.as_str()), (None, "stream:7"));
            assert_eq!(Wanted::with_floor("obs:OBS Virtual Camera", 1), None);
            assert_eq!(Wanted::from_token("win:window:1"), None);
        }

        #[test]
        fn the_highest_serial_of_any_object_is_the_floor() {
            let objects: Vec<PwObject> = serde_json::from_str(
                r#"[{"id":1,"type":"PipeWire:Interface:Core","info":{"props":{"object.serial":5}}},
                    {"id":2,"type":"PipeWire:Interface:Node","info":{"props":{"object.serial":42}}},
                    {"id":3,"type":"PipeWire:Interface:Port"}]"#,
            )
            .unwrap();
            assert_eq!(max_serial_in(&objects), Some(42));
            assert_eq!(max_serial_in(&[]), None);
        }

        #[test]
        fn two_same_named_nodes_in_a_dump_keep_their_own_serials() {
            let objects: Vec<PwObject> = serde_json::from_str(
                r#"[{"id":50,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Video/Source","node.name":"gamescope-ritz","media.name":"gamescope","object.serial":257346}}},
                    {"id":60,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Video/Source","node.name":"gamescope-ritz","media.name":"gamescope","object.serial":263382}}}]"#,
            )
            .unwrap();
            let serials: Vec<_> = nodes_in(&objects).iter().map(|n| n.serial).collect();
            assert_eq!(serials, [Some(257_346), Some(263_382)]);
        }

        #[test]
        fn an_obs_camera_is_found_among_the_cameras_by_name_in_its_biggest_mode() {
            let mode = |w, h| webcam::Mode { format: "YUY2".into(), width: w, height: h, fps_num: 30, fps_den: 1 };
            let cam = |name: &str, device: &str, modes| webcam::Camera { name: name.into(), device: device.into(), modes };
            let cams = [
                cam("HD Pro Webcam C920", "/dev/video0", vec![mode(1280, 720)]),
                cam("obs virtual camera", "/dev/video2", vec![mode(1920, 1080), mode(5760, 1080)]),
            ];
            let found = obs_cameras_in(&cams);
            assert_eq!(found.len(), 1);
            let spec = found[0].camera.as_ref().unwrap();
            assert_eq!((spec.device.as_str(), spec.mode.width), ("/dev/video2", 5760));
            assert!(obs_cameras_in(&[]).is_empty());
        }

        #[test]
        // `CaptureSource::Gamescope` exists on Linux only (Windows `cargo check --all-targets`, row 231).
        #[cfg(target_os = "linux")]
        fn an_obs_camera_capture_restarts_by_card_name_with_its_own_label() {
            let mode = webcam::Mode { format: "YUY2".into(), width: 1280, height: 720, fps_num: 30, fps_den: 1 };
            let camera = Some(webcam::Spec { device: "/dev/video2".into(), mode });
            let source = CaptureSource::Gamescope(Node { kind: Kind::ObsCamera, name: OBS_CARD.into(), serial: None, detail: None, camera });
            let token = source.restore_token().unwrap();
            assert_eq!(token, "obs:OBS Virtual Camera");
            assert_eq!(Wanted::from_token(&token), Some(Wanted { kind: Kind::ObsCamera, name: OBS_CARD.into(), serial: None, floor: None }));
            assert!(source.launch_fragment(30).starts_with("v4l2src device=\"/dev/video2\""));
            assert_eq!(source.wire_label(), OBS_LABEL);
            assert_eq!(Kind::from_label(OBS_LABEL), Some(Kind::ObsCamera));
            assert!(!webcam::is_webcam_label(OBS_LABEL));
        }
    }
}

// ---------------------------------------------------------------------
// Webcams (task I8)
// ---------------------------------------------------------------------

/// Webcam sharing (task I8; plan decisions D7, D8, D10).
///
/// - **A webcam is an ordinary video stream** whose label starts with [`LABEL`] (D7). *Why a label and not a new
///   `StreamKind`:* a new kind would break every peer that does not know it, a label does not: they show it as
///   one more stream. The browser client names its webcam the same way.
/// - **Linux only, `v4l2src`** (D10): the modes come from the device itself ([`list_cameras`], GStreamer's device
///   monitor, so no new crate), the capture is its own [`CaptureHandle`] in the System domain (a camera has no
///   DMA-BUF path worth having: `v4l2src ! jpegdec`, or the raw format, then the usual `videoconvert` to the tee).
///   On other platforms nothing here lists a camera and [`unavailable`] says why; the Windows build only has to
///   compile.
/// - **The encoder is fixed** (D8): Performance, keyframe every [`KEYFRAME_MILLIS`] ([`EncodeChoice::webcam`]).
///
/// `SSS_FAKE_CAMERA=1` (the rig's hook, off unless set, like `SSS_UI_FAKE_AUDIO`) lists one fake camera whose
/// frames are a `videotestsrc` ball, so the stage's picture-in-picture can be checked with a picture that moves
/// (the host's real webcam has its lens blocked).
pub mod webcam {
    use super::*;

    /// The wire label of a webcam stream (`Webcam` and anything that starts with it).
    pub const LABEL: &str = "Webcam";
    /// A webcam's keyframe interval (plan D8).
    pub const KEYFRAME_MILLIS: u32 = 2000;
    /// Webcam default bitrate: a 720p face at 30 fps is fine at this.
    pub const DEFAULT_BITRATE_KBPS: u32 = 2500;
    /// `SSS_FAKE_CAMERA=1`: see the module doc.
    #[cfg(target_os = "linux")]
    pub const FAKE_ENV: &str = "SSS_FAKE_CAMERA";
    /// The device of the fake camera.
    const FAKE_DEVICE: &str = "fake:ball";
    /// The format name of motion-JPEG modes (what `v4l2-ctl` calls it).
    pub const MJPEG: &str = "MJPG";

    /// Whether a stream label is a webcam's (the one rule every client side uses).
    pub fn is_webcam_label(label: &str) -> bool {
        label.starts_with(LABEL)
    }

    /// One thing a camera can deliver: a pixel format, a size and a frame rate (a fraction, `15/2` is 7.5 fps).
    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    pub struct Mode {
        /// [`MJPEG`] or a GStreamer raw format name (`YUY2`, `NV12`, ...).
        pub format: String,
        pub width: u32,
        pub height: u32,
        pub fps_num: u32,
        pub fps_den: u32,
    }

    impl Mode {
        pub fn is_mjpeg(&self) -> bool {
            self.format == MJPEG
        }

        pub fn fps(&self) -> f32 {
            self.fps_num as f32 / self.fps_den.max(1) as f32
        }

        /// The frame rate as the encoder's whole number (7.5 fps is 8).
        pub fn framerate(&self) -> u32 {
            (self.fps().round() as u32).max(1)
        }

        pub fn pixels(&self) -> u32 {
            self.width * self.height
        }

        /// The format as people know it: `v4l2-ctl` says `YUYV` where GStreamer says `YUY2`.
        pub fn format_label(&self) -> &str {
            if self.format == "YUY2" { "YUYV" } else { &self.format }
        }

        /// The stored form, `MJPG 1280x720@30` (`@15/2` for a fractional rate): what the settings file keeps and
        /// [`Self::from_key`] reads back.
        pub fn key(&self) -> String {
            let fps = if self.fps_den == 1 { self.fps_num.to_string() } else { format!("{}/{}", self.fps_num, self.fps_den) };
            format!("{} {}x{}@{fps}", self.format_label(), self.width, self.height)
        }

        pub fn from_key(key: &str) -> Option<Self> {
            let (format, rest) = key.split_once(' ')?;
            let (size, fps) = rest.split_once('@')?;
            let (w, h) = size.split_once('x')?;
            let (num, den) = match fps.split_once('/') {
                Some((n, d)) => (n.parse().ok()?, d.parse().ok()?),
                None => (fps.parse().ok()?, 1),
            };
            let format = if format == "YUYV" { "YUY2" } else { format };
            let (width, height): (u32, u32) = (w.parse().ok()?, h.parse().ok()?);
            (num > 0 && den > 0).then(|| Self { format: format.to_string(), width, height, fps_num: num, fps_den: den })
        }
    }

    /// A camera: its name, its device node and every mode it offers ([`sort_modes`] order).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Camera {
        pub name: String,
        pub device: String,
        pub modes: Vec<Mode>,
    }

    /// What a webcam capture is started with.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Spec {
        pub device: String,
        pub mode: Mode,
    }

    /// Why webcams cannot be shared here, when they cannot.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Unavailable {
        /// Not Linux: the Windows plan comes later.
        Platform,
        /// GStreamer's `video4linux2` plugin (`v4l2src`) is not installed.
        NoPlugin,
    }

    /// `None` when this machine can share a webcam; else why not (the bar's button is disabled with that text).
    pub fn unavailable() -> Option<Unavailable> {
        #[cfg(target_os = "linux")]
        {
            if fake_wanted() {
                return None;
            }
            if ensure_gstreamer_initialized().is_err() || gst::ElementFactory::find("v4l2src").is_none() {
                return Some(Unavailable::NoPlugin);
            }
            None
        }
        #[cfg(not(target_os = "linux"))]
        Some(Unavailable::Platform)
    }

    #[cfg(target_os = "linux")]
    fn fake_wanted() -> bool {
        std::env::var_os(FAKE_ENV).is_some()
    }

    /// The values a caps field holds: the one value, or every value of a list. GStreamer's own `v4l2` device provider
    /// merges structures that differ in one field (`width=2304, height={ 1536, 1296 }`), PipeWire's lists one
    /// structure per size with a rate list; both must read the same.
    fn list_of<T>(s: &gst::StructureRef, field: &str, one: impl Fn(&gst::glib::SendValue) -> Option<T>) -> Vec<T> {
        let Ok(v) = s.value(field) else { return Vec::new() };
        if let Some(x) = one(v) {
            return vec![x];
        }
        v.get::<gst::List>().map(|l| l.iter().filter_map(&one).collect()).unwrap_or_default()
    }

    /// The modes the structures of `caps` stand for: motion-JPEG and raw system-memory ones, one per size and frame
    /// rate a structure lists. Compressed H.264 (the encoder here needs raw frames) and DMA-BUF variants are left out.
    pub fn modes_of(caps: &gst::CapsRef) -> Vec<Mode> {
        let mut out = Vec::new();
        for (i, s) in caps.iter().enumerate() {
            if caps.features(i).is_some_and(|f| f.contains("memory:DMABuf")) {
                continue;
            }
            let formats: Vec<String> = match s.name().as_str() {
                "image/jpeg" => vec![MJPEG.to_string()],
                "video/x-raw" => list_of(s, "format", |v| v.get::<&str>().ok().map(str::to_string)),
                _ => continue,
            };
            let int = |v: &gst::glib::SendValue| v.get::<i32>().ok();
            let (widths, heights) = (list_of(s, "width", int), list_of(s, "height", int));
            let rates = list_of(s, "framerate", |v| v.get::<gst::Fraction>().ok());
            for format in &formats {
                for &w in widths.iter().filter(|w| **w > 0) {
                    for &h in heights.iter().filter(|h| **h > 0) {
                        for f in rates.iter().filter(|f| f.numer() > 0 && f.denom() > 0) {
                            out.push(Mode { format: format.clone(), width: w as u32, height: h as u32, fps_num: f.numer() as u32, fps_den: f.denom() as u32 });
                        }
                    }
                }
            }
        }
        sort_modes(&mut out);
        out
    }

    /// Slower than this a webcam is a slideshow; such modes are listed (they are real) but after every other one.
    const SLOW_FPS: f32 = 15.0;

    /// The modes a person would pick first, then the slow ones ([`SLOW_FPS`]; a C920's raw 2304x1536 runs at 2 fps and
    /// would otherwise head a 217-row list). Each part: biggest picture first; at one size motion-JPEG before raw (the
    /// camera's own compression is what makes its high modes fast: a C920 delivers raw 1080p at 5 fps, MJPEG at 30),
    /// then the faster rate first.
    pub fn sort_modes(modes: &mut Vec<Mode>) {
        modes.sort_by(|a, b| {
            (a.fps() < SLOW_FPS)
                .cmp(&(b.fps() < SLOW_FPS))
                .then(b.pixels().cmp(&a.pixels()))
                .then(b.is_mjpeg().cmp(&a.is_mjpeg()))
                .then((b.fps_num * a.fps_den).cmp(&(a.fps_num * b.fps_den)))
                .then(a.format.cmp(&b.format))
        });
        modes.dedup();
    }

    /// The mode a camera starts with: the biggest picture up to 1280x720 that runs at 15 fps or more (motion-JPEG
    /// first, a rate up to 30: a webcam share at 60 fps is waste), else the biggest mode there is.
    pub fn default_mode(modes: &[Mode]) -> Option<&Mode> {
        let score = |m: &Mode| (m.pixels(), m.is_mjpeg(), m.framerate().min(30), std::cmp::Reverse(m.framerate()));
        modes.iter().filter(|m| m.pixels() <= 1280 * 720 && m.fps() >= SLOW_FPS).max_by_key(|m| score(m)).or_else(|| modes.first())
    }

    /// The camera and mode a saved choice (`camera` = the name, `mode` = [`Mode::key`], either may be empty or
    /// stale) stands for: indexes into `cams` and its modes. The first camera when the name is unknown, the
    /// default mode when the saved one is not offered (any more); `None` without cameras.
    pub fn resolve(cams: &[Camera], camera: &str, mode: &str) -> Option<(usize, usize)> {
        let ci = cams.iter().position(|c| c.name == camera).unwrap_or(0);
        let cam = cams.get(ci)?;
        let mi = cam.modes.iter().position(|m| m.key() == mode).or_else(|| default_mode(&cam.modes).and_then(|d| cam.modes.iter().position(|m| m == d)))?;
        Some((ci, mi))
    }

    /// The fake camera `SSS_FAKE_CAMERA` lists.
    #[cfg(target_os = "linux")]
    fn fake_camera() -> Camera {
        let mode = |format: &str, width, height, fps| Mode { format: format.into(), width, height, fps_num: fps, fps_den: 1 };
        let mut modes = vec![mode(MJPEG, 1280, 720, 30), mode(MJPEG, 640, 360, 30), mode("YUY2", 640, 480, 15)];
        sort_modes(&mut modes);
        // `SSS_FAKE_CAMERA_NAME` (underscores read as spaces: the rig splits env on spaces): lets the rig list the fake as "OBS Virtual Camera" (row 173).
        let name = std::env::var("SSS_FAKE_CAMERA_NAME").map(|n| n.replace('_', " ")).unwrap_or_else(|_| "Test camera".into());
        Camera { name, device: FAKE_DEVICE.into(), modes }
    }

    /// Every camera this machine has, with the modes it offers. **Blocking** (the device monitor opens each
    /// device to read its formats): call it off the UI thread. Empty off Linux and without `v4l2src`.
    /// Metadata nodes (a C920's `/dev/video1`) offer no picture mode and drop out; only `v4l2` devices count, and one
    /// node is listed once even when two device providers (GStreamer's own, PipeWire's) both show it.
    pub fn list_cameras() -> Vec<Camera> {
        #[cfg(target_os = "linux")]
        {
            if fake_wanted() {
                return vec![fake_camera()];
            }
            if unavailable().is_some() {
                return Vec::new();
            }
            let monitor = gst::DeviceMonitor::new();
            monitor.add_filter(Some("Video/Source"), None);
            // PipeWire's provider hides GStreamer's v4l2 one, and PipeWire makes no node for a v4l2loopback device that
            // was output-only when WirePlumber enumerated it (OBS Virtual Camera): show the hidden providers too.
            monitor.set_show_all_devices(true);
            if monitor.start().is_err() {
                return Vec::new();
            }
            let mut devices: Vec<_> = monitor.devices().into_iter().collect();
            // PipeWire's entries (no `device.path`) first, so a webcam both providers show keeps its PipeWire entry.
            devices.sort_by_key(|d| d.properties().is_some_and(|p| p.has_field("device.path")));
            monitor.stop();
            let mut out: Vec<Camera> = Vec::new();
            for d in devices {
                let props = d.properties();
                if props.as_ref().and_then(|p| p.get::<String>("device.api").ok()).as_deref() != Some("v4l2") {
                    continue;
                }
                // The native provider says `device.path`, PipeWire's (on a desktop with PipeWire's v4l2 monitor, which
                // is the one the monitor then shows) `api.v4l2.path`; either way capture opens the node itself.
                let path = props.as_ref().and_then(|p| p.get::<String>("device.path").or_else(|_| p.get::<String>("api.v4l2.path")).ok());
                let Some(path) = path else { continue };
                let modes = d.caps().map(|c| modes_of(&c)).unwrap_or_default();
                if modes.is_empty() || out.iter().any(|c| c.device == path) {
                    continue;
                }
                let mut name = d.display_name().trim_end_matches(" (V4L2)").to_string();
                if out.iter().any(|c| c.name == name) {
                    name = format!("{name} ({path})");
                }
                out.push(Camera { name, device: path, modes });
            }
            out
        }
        #[cfg(not(target_os = "linux"))]
        Vec::new()
    }

    /// The `gst-launch` fragment of a capture from `spec`: `v4l2src` pinned to the mode (and `jpegdec` for
    /// motion-JPEG), up to the raw frames the System-domain pipeline takes over from.
    pub fn source_fragment(spec: &Spec) -> String {
        let m = &spec.mode;
        let size = format!("width={},height={},framerate={}/{}", m.width, m.height, m.fps_num, m.fps_den);
        if spec.device == FAKE_DEVICE {
            return format!("videotestsrc is-live=true pattern=ball ! video/x-raw,{size}");
        }
        let dev = &spec.device;
        if m.is_mjpeg() {
            format!("v4l2src device=\"{dev}\" do-timestamp=true ! image/jpeg,{size} ! jpegdec")
        } else {
            format!("v4l2src device=\"{dev}\" do-timestamp=true ! video/x-raw,format={},{size}", m.format)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::str::FromStr;

        fn mode(format: &str, w: u32, h: u32, n: u32, d: u32) -> Mode {
            Mode { format: format.into(), width: w, height: h, fps_num: n, fps_den: d }
        }

        /// Host enumeration (probes caps only, opens no pipeline): `cargo test -p simple-screensharing-client list_cameras_host -- --ignored --nocapture`.
        #[test]
        #[ignore = "depends on the host's cameras"]
        fn list_cameras_host() {
            for c in list_cameras() {
                println!("{} {} modes={} first={:?}", c.name, c.device, c.modes.len(), c.modes.first());
            }
        }

        /// What a C920's monitor lists, cut down: a rate list, a fraction, a DMA-BUF twin, raw, H.264.
        fn c920_caps() -> gst::Caps {
            ensure_gstreamer_initialized().unwrap();
            gst::Caps::from_str(
                "video/x-raw(memory:DMABuf), drm-format=YUYV, format=DMA_DRM, width=640, height=480, framerate=30/1; \
                 video/x-raw, format=YUY2, width=640, height=480, framerate={ (fraction)30/1, (fraction)15/1 }; \
                 video/x-raw, format=YUY2, width=1920, height=1080, framerate=5/1; \
                 video/x-h264, stream-format=byte-stream, width=1920, height=1080, framerate=30/1; \
                 image/jpeg, width=1920, height=1080, framerate={ (fraction)30/1, (fraction)15/2 }; \
                 image/jpeg, width=1280, height=720, framerate={ (fraction)60/1, (fraction)30/1, (fraction)10/1 }",
            )
            .unwrap()
        }

        /// Plan D1 / "Done when": the listing is what the device says, and nothing else: no DMA-BUF twin, no
        /// compressed H.264, every rate of a list; the biggest picture first and motion-JPEG ahead of raw, the slow
        /// modes (under 15 fps) after all the others.
        #[test]
        fn the_modes_are_what_the_caps_list() {
            let keys: Vec<String> = modes_of(&c920_caps()).iter().map(Mode::key).collect();
            assert_eq!(
                keys,
                [
                    "MJPG 1920x1080@30",
                    "MJPG 1280x720@60",
                    "MJPG 1280x720@30",
                    "YUYV 640x480@30",
                    "YUYV 640x480@15",
                    "MJPG 1920x1080@15/2",
                    "YUYV 1920x1080@5",
                    "MJPG 1280x720@10"
                ]
            );
        }

        /// GStreamer's own v4l2 provider merges structures (`height` as a list, a format list); the same modes come
        /// out as from one structure per mode.
        #[test]
        fn merged_structures_give_the_same_modes() {
            ensure_gstreamer_initialized().unwrap();
            let merged = gst::Caps::from_str(
                "video/x-raw, format=YUY2, width=2304, height={ 1536, 1296 }, framerate=2/1; \
                 video/x-raw, format={ YUY2, NV12 }, width=640, height=480, framerate={ 30/1, 15/1 }",
            )
            .unwrap();
            let mut keys: Vec<String> = modes_of(&merged).iter().map(Mode::key).collect();
            keys.sort();
            assert_eq!(keys, ["NV12 640x480@15", "NV12 640x480@30", "YUYV 2304x1296@2", "YUYV 2304x1536@2", "YUYV 640x480@15", "YUYV 640x480@30"]);
        }

        #[test]
        fn mode_keys_round_trip_and_a_bad_key_is_none() {
            for m in [mode("MJPG", 1280, 720, 30, 1), mode("YUY2", 640, 480, 15, 1), mode("MJPG", 1920, 1080, 15, 2), mode("NV12", 320, 240, 30000, 1001)] {
                assert_eq!(Mode::from_key(&m.key()), Some(m.clone()), "{}", m.key());
            }
            assert_eq!(mode("YUY2", 1, 1, 1, 1).key(), "YUYV 1x1@1", "named as v4l2-ctl names it");
            for bad in ["", "MJPG", "MJPG 1280x720", "MJPG 1280x720@0", "MJPG axb@30", "MJPG 1280x720@30/0"] {
                assert_eq!(Mode::from_key(bad), None, "{bad:?}");
            }
            assert_eq!(mode("MJPG", 1, 1, 15, 2).framerate(), 8, "7.5 fps encodes as 8");
            assert_eq!(mode("MJPG", 1, 1, 1, 100).framerate(), 1, "never 0");
        }

        /// A webcam starts at 720p MJPEG, at most 30 fps, even though the camera offers 1080p and 60 fps.
        #[test]
        fn the_default_mode_is_720p_motion_jpeg_at_30() {
            let modes = modes_of(&c920_caps());
            assert_eq!(default_mode(&modes).map(Mode::key).as_deref(), Some("MJPG 1280x720@30"), "30 over 60, 720p over 1080p");
            // Nothing small and quick enough: the biggest there is.
            let slow = [mode("YUY2", 1920, 1080, 5, 1), mode("YUY2", 640, 480, 5, 1)];
            assert_eq!(default_mode(&slow).map(Mode::key).as_deref(), Some("YUYV 1920x1080@5"));
            assert_eq!(default_mode(&[]), None);
        }

        #[test]
        fn a_saved_choice_resolves_to_what_is_offered_now() {
            let cams = vec![
                Camera { name: "A".into(), device: "/dev/video0".into(), modes: modes_of(&c920_caps()) },
                Camera { name: "B".into(), device: "/dev/video2".into(), modes: vec![mode("MJPG", 640, 480, 30, 1)] },
            ];
            assert_eq!(resolve(&cams, "A", "YUYV 640x480@15"), Some((0, 4)), "saved camera and mode");
            assert_eq!(resolve(&cams, "B", "YUYV 640x480@15"), Some((1, 0)), "the mode is not B's: its default");
            assert_eq!(resolve(&cams, "gone", ""), Some((0, 2)), "unknown camera: the first, with its default mode");
            assert_eq!(resolve(&[], "A", ""), None);
        }

        #[test]
        fn the_fragment_pins_the_mode_and_decodes_motion_jpeg() {
            let cam = |m: Mode| Spec { device: "/dev/video0".into(), mode: m };
            assert_eq!(
                source_fragment(&cam(mode("MJPG", 1280, 720, 30, 1))),
                "v4l2src device=\"/dev/video0\" do-timestamp=true ! image/jpeg,width=1280,height=720,framerate=30/1 ! jpegdec"
            );
            assert_eq!(
                source_fragment(&cam(mode("YUY2", 640, 480, 15, 2))),
                "v4l2src device=\"/dev/video0\" do-timestamp=true ! video/x-raw,format=YUY2,width=640,height=480,framerate=15/2"
            );
            let fake = Spec { device: FAKE_DEVICE.into(), mode: mode("MJPG", 640, 360, 30, 1) };
            assert!(source_fragment(&fake).starts_with("videotestsrc is-live=true"));
            // Both parse as real pipeline descriptions (the plugin may be missing: that is a different error).
            ensure_gstreamer_initialized().unwrap();
            gst::parse::launch(&format!("{} ! fakesink", source_fragment(&fake))).expect("the fake camera's fragment is valid");
        }

        #[test]
        fn a_webcam_is_a_label_not_a_kind() {
            assert!(is_webcam_label("Webcam") && is_webcam_label("Webcam 2"));
            assert!(!is_webcam_label("Screen") && !is_webcam_label("My Webcam") && !is_webcam_label(""));
            // `CaptureSource::Webcam` exists on Linux only (found by the I11 Windows `cargo check --all-targets`).
            #[cfg(target_os = "linux")]
            assert_eq!(CaptureSource::Webcam(Spec { device: "x".into(), mode: mode("MJPG", 1, 1, 1, 1) }).wire_label(), LABEL);
            assert_eq!(CaptureSource::TestSource(String::new()).wire_label(), "Screen");
        }

        /// The encoder settings of a webcam are fixed (plan D8); only the codec is the user's.
        #[test]
        fn the_webcam_encoder_is_performance_with_a_two_second_keyframe() {
            let e = EncodeChoice::webcam(VideoCodec::H265);
            assert_eq!((e.quality_level, e.gop_millis, e.codec), (QualityLevel::Performance, 2000, VideoCodec::H265));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Row 228: a crashed VA AV1/H.265 encoder is replaced by VA H.264, a crashed VA H.264 one by x264; nothing
    /// else changes, and software requests are never touched.
    #[test]
    fn encoder_crash_memory_picks_h264_then_software() {
        use EncoderBackend::{Software, Vaapi};
        use VideoCodec::{Av1, H264, H265};
        assert_eq!(after_crashes_in(0, Vaapi, Av1), (Vaapi, Av1));
        let av1 = codec_bit(Av1);
        assert_eq!(after_crashes_in(av1, Vaapi, Av1), (Vaapi, H264));
        assert_eq!(after_crashes_in(av1, Vaapi, H265), (Vaapi, H265));
        assert_eq!(after_crashes_in(av1 | codec_bit(H264), Vaapi, Av1), (Software, H264));
        assert_eq!(after_crashes_in(codec_bit(H264), Vaapi, H264), (Software, H264));
        assert_eq!(after_crashes_in(0xff, Software, H264), (Software, H264));
    }

    /// Row 225: the guard's decision, a short buffer or a file smaller than the memory claims is dropped.
    #[test]
    fn gamescope_buffers_that_would_fault_are_rejected() {
        let frame = 1280 * 720 * 3 / 2;
        assert!(gamescope_buffer_problem(frame, frame, &[(frame as u64, Some(frame as u64))]).is_ok());
        assert!(gamescope_buffer_problem(frame, frame, &[(frame as u64, Some(frame as u64 + 4096))]).is_ok(), "a bigger file is fine");
        assert!(gamescope_buffer_problem(frame, frame, &[(frame as u64, Some(frame as u64 - 1))]).is_err(), "file shorter than the claim");
        assert!(gamescope_buffer_problem(frame, frame - 1, &[]).is_err(), "buffer smaller than the caps' frame");
        assert!(gamescope_buffer_problem(0, 10, &[(10, None)]).is_ok(), "unknown caps / unreadable fd: not ours to judge");
        assert!(gamescope_buffer_problem(0, 10, &[]).is_ok(), "no fd memory");
    }

    /// niri's ScreenCast stream: the PTS stays at the first frame's value. Every later buffer gets its arrival time.
    #[test]
    fn a_frozen_source_pts_is_restamped_with_the_arrival_time() {
        let mut r = PtsRepair::default();
        assert_eq!(r.decide(Some(2_358_544), Some(4_717_088)), None, "the first buffer keeps its PTS");
        assert_eq!(r.decide(Some(2_358_544), Some(10_424_374)), Some(10_424_374));
        assert_eq!(r.decide(Some(2_358_544), Some(16_724_417)), Some(16_724_417));
    }

    /// xdg-desktop-portal-wlr and gamescope: an advancing PTS is never touched.
    #[test]
    fn an_advancing_source_pts_is_left_alone() {
        let mut r = PtsRepair::default();
        for (i, pts) in [1_000, 7_000, 13_000, 19_000].into_iter().enumerate() {
            assert_eq!(r.decide(Some(pts), Some(pts + 50 + i as u64)), None);
        }
    }

    /// Once restamping, a source PTS that starts advancing again is still replaced: one timeline per stream.
    #[test]
    fn restamping_never_switches_back_to_the_source_pts() {
        let mut r = PtsRepair::default();
        r.decide(Some(5_000), Some(5_000));
        assert_eq!(r.decide(Some(5_000), Some(9_000)), Some(9_000));
        assert_eq!(r.decide(Some(1_000_000), Some(15_000)), Some(15_000));
    }

    /// The restamped PTS strictly increases, even with no arrival time or one that runs behind.
    #[test]
    fn restamped_pts_strictly_increases() {
        let mut r = PtsRepair::default();
        assert_eq!(r.decide(None, None), Some(0), "a missing PTS starts restamping");
        assert_eq!(r.decide(None, None), Some(1));
        assert_eq!(r.decide(Some(0), Some(0)), Some(2), "an arrival behind the last PTS is pushed past it");
        assert_eq!(r.decide(None, Some(100)), Some(100));
    }

    /// Task #137: GStreamer sizes `vaav1enc`'s coded buffer from the AV1 level, which falls with the
    /// frame rate; the numbers are what `Calculate codedbuf size` printed in the rig (648000 at 1080p 120).
    #[test]
    fn av1_coded_buffer_follows_gstreamers_level_table() {
        assert_eq!(av1_coded_buffer_bytes(1920, 1080, 120), 648_000, "level 5.0, ratio 6");
        assert_eq!(av1_coded_buffer_bytes(1920, 1080, 60), 972_000, "level 4.1, ratio 4");
        assert_eq!(av1_coded_buffer_bytes(1920, 1080, 30), 972_000, "level 4.0, ratio 4");
        assert_eq!(av1_coded_buffer_bytes(1920, 1080, 240), 486_000, "level 5.1, ratio 8");
        assert_eq!(av1_coded_buffer_bytes(1920, 1080, 15), 972_000);
        // A bigger picture picks a higher level: 4K 60 fps is level 5.1.
        assert_eq!(av1_coded_buffer_bytes(3840, 2160, 60), 3840 * 2160 * 15 / 8 / 8);
    }

    /// Task #139: a destination whose AV1 encoder keeps dying moves to H.265, else H.264, and never to a codec this
    /// machine cannot encode; a live settings change forgets what the pump learned about the old AV1 settings.
    #[test]
    fn a_failing_branch_is_rebuilt_at_once_the_first_time_then_with_a_growing_wait() {
        let waits: Vec<u64> = (1..=MAX_BRANCH_FAILURES).map(|n| branch_rebuild_backoff(n).as_secs()).collect();
        assert_eq!(waits, [0, 1, 2, 3], "no wait for the first rebuild, a second more each time");
        assert!(waits.iter().sum::<u64>() < 10, "the whole ladder stays short");
        assert!(AV1_FLOOR_NEAR_PERCENT > AV1_RESET_PERCENT, "the cheap rate-control restart comes first");
    }

    #[test]
    fn encoder_deaths_fall_back_av1_to_h265_to_h264_and_a_settings_change_forgets_what_was_learned() {
        let all = [VideoCodec::H264, VideoCodec::H265, VideoCodec::Av1];
        assert_eq!(fallback_codec(VideoCodec::Av1, &all), Some(VideoCodec::H265));
        assert_eq!(fallback_codec(VideoCodec::Av1, &[VideoCodec::H264, VideoCodec::Av1]), Some(VideoCodec::H264));
        assert_eq!(fallback_codec(VideoCodec::Av1, &[VideoCodec::Av1]), None);
        assert_eq!(fallback_codec(VideoCodec::H265, &all), Some(VideoCodec::H264), "H.265 is level-limited too");
        assert_eq!(fallback_codec(VideoCodec::H264, &all), None);
        assert!(CODEC_FALLBACK_FAILURES < MAX_BRANCH_FAILURES, "the fallback must come before the capture is declared lost");
        assert!(AV1_FLOOR_FAILURES < CODEC_FALLBACK_FAILURES, "the quality floor is tried before the codec changes");

        let mut idr = IdrControl { av1: true, av1_reset_off: true, av1_reset_pending: true, av1_reset_after: Some(Instant::now()), ..Default::default() };
        idr.params_changed();
        assert!(!idr.av1_reset_off && !idr.av1_reset_pending && idr.av1_reset_after.is_none());
        assert!(idr.av1, "the branch is still AV1");
    }

    /// Task #137: an encoder error in a tee branch must stay in the branch. `identity error-after` stands in for
    /// the `vaav1enc` that failed to map its coded buffer: it returns a flow error, which used to travel up
    /// through the tee and stop the source (`pipewiresrc` "Internal data stream error (-5)").
    #[test]
    fn a_failing_branch_is_cut_off_and_named_while_the_source_and_the_other_branch_keep_running() {
        use std::sync::atomic::{AtomicU64, Ordering};
        gst::init().unwrap();
        let pipeline = gst::parse::launch(
            "videotestsrc is-live=true ! video/x-raw,width=64,height=64,framerate=100/1 ! tee name=t \
             t. ! queue name=other_q ! fakesink name=other sync=false \
             t. ! queue name=q ! identity name=bomb error-after=5 ! fakesink name=doomed sync=false",
        )
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let q = pipeline.by_name("q").unwrap();
        let failure = Arc::new(branch::BranchFailure::default());
        q.static_pad("sink")
            .unwrap()
            .add_probe(
                gst::PadProbeType::BUFFER,
                branch::branch_entry_probe(Arc::new(AtomicU64::new(0)), failure.clone(), q.static_pad("src"), branch::BranchId(7)),
            )
            .unwrap();
        let other_seen = Arc::new(AtomicU64::new(0));
        let counter = other_seen.clone();
        pipeline
            .by_name("other")
            .unwrap()
            .static_pad("sink")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                counter.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            })
            .unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !failure.is_set() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let reason = failure.reason.lock().unwrap().clone().expect("the branch failure is recorded");
        assert!(reason.contains("bomb") && reason.contains("identity"), "the failing element is named: {reason}");
        // The tee never saw the error: the source and the healthy branch go on.
        let before = other_seen.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(400));
        assert!(other_seen.load(Ordering::Relaxed) >= before + 20, "the healthy branch kept receiving frames");
        let bus = pipeline.bus().unwrap();
        while let Some(msg) = bus.pop() {
            if let gst::MessageView::Error(e) = msg.view() {
                let src = msg.src().map(|s| s.name().to_string()).unwrap_or_default();
                assert_eq!(src, "bomb", "only the failing element reports an error, not the source: {}", e.error());
            }
        }
        pipeline.set_state(gst::State::Null).unwrap();
    }

    /// Row 133: the sender's timing line tells a late keyframe and the frames behind it apart.
    #[test]
    fn send_timing_reports_keyframes_and_the_frames_behind_them() {
        let params = destination::VideoParams {
            width: 1920,
            height: 1080,
            framerate: 120,
            bitrate_kbps: 10_000,
            backend: EncoderBackend::Vaapi,
            tune: TuneMode::LowLatency,
            quality_level: QualityLevel::Performance,
            gop_millis: 250,
            codec: VideoCodec::Av1,
        };
        let start = Instant::now();
        let mut t = SendTiming::default();
        let never = || -> quinn::ConnectionStats { panic!("the path is only read when a report is due") };
        assert!(t.report(start, &params, 12.0, never).is_none());
        for i in 0..120u64 {
            let keyframe = i % 30 == 0;
            let pulled = start + Duration::from_micros(i * 8_000 + if keyframe { 6_000 } else { 0 });
            t.note(SentFrame {
                pulled,
                sent: pulled + Duration::from_millis(if keyframe { 14 } else { 0 }),
                capture_pts_us: i * 8_000,
                wire_pts_us: i * 8_000,
                keyframe,
                bytes: if keyframe { 229_000 } else { 3_000 },
                queued: 0,
            });
        }
        assert!(t.report(start + Duration::from_secs(1), &params, 12.0, never).is_none());
        let line = t.report(start + Duration::from_secs(10), &params, 12.0, quinn::ConnectionStats::default).expect("due");
        assert!(line.contains("codec=Av1 fps=120 kbps=10000 gop_ms=250"), "{line}");
        assert!(line.contains("frames=120 keyframes=4 key_interval_ms=240.0"), "{line}");
        assert!(line.contains("key_kB=229.0/229.0/229.0"), "{line}");
        assert!(line.contains("enc_late_ms[key=6.0/6.0/6.0 after=0.0"), "{line}");
        assert!(line.contains("pump_hold_ms[key=14.0/14.0/14.0"), "{line}");
    }

    /// The presets' keyframe intervals (user's table, 2026-11-04) as `key-int-max`.
    #[test]
    fn gop_frames_for_the_presets() {
        assert_eq!(gop_frames(250, 15), 4, "Text: 3.75 rounds to 4 frames");
        assert_eq!(gop_frames(1000, 60), 60, "Quality");
        assert_eq!(gop_frames(250, 120), 30, "Gaming");
        assert_eq!(gop_frames(2000, 30), 60, "the webcam's 2000 ms");
        assert_eq!(gop_frames(250, 1), 1, "never 0: that would mean no keyframe past the first");
    }

    /// Task #52: the portal source gets the decoupling queue (see
    /// [`decoupled_source`]) in both domains' descriptions, and any other
    /// source is left alone.
    #[test]
    fn only_the_portal_source_gets_the_decoupling_queue() {
        let portal = "pipewiresrc fd=7 path=42 do-timestamp=true";
        let queued = decoupled_source(portal);
        assert!(queued.starts_with(portal) && queued.contains(&format!("queue name={PORTAL_QUEUE_NAME}")), "{queued}");
        assert!(gpu_pipeline_description(portal).contains(&format!("{PORTAL_QUEUE_NAME} max-size-buffers=2 ")));
        assert_eq!(decoupled_source("videotestsrc is-live=true"), "videotestsrc is-live=true");
        // The queue must sit directly behind the source, in front of the first real element.
        let desc = gpu_pipeline_description(portal);
        let q = desc.find(PORTAL_QUEUE_NAME).unwrap();
        assert!(q < desc.find("vapostproc").unwrap());
    }

    /// Task #122: the first-buffer probe of a portal start reports a corrupted first buffer (what
    /// xdpw sends after the start-up flap was visible to it) and a clean one, once each.
    #[test]
    fn the_first_buffer_probe_sees_the_corrupted_flag() {
        ensure_gstreamer_initialized().unwrap();
        for (flag, expect_corrupt) in [(true, true), (false, false)] {
            let pipeline = gst::parse::launch("appsrc name=src format=time ! fakesink").unwrap().downcast::<gst::Pipeline>().unwrap();
            let src = pipeline.by_name("src").unwrap().downcast::<gst_app::AppSrc>().unwrap();
            let first = watch_first_buffer(&src.static_pad("src").unwrap());
            assert!(!first.wait(Duration::from_millis(20)), "nothing was pushed yet");
            pipeline.set_state(gst::State::Playing).unwrap();
            let mut buffer = gst::Buffer::with_size(4).unwrap();
            if flag {
                buffer.get_mut().unwrap().set_flags(gst::BufferFlags::CORRUPTED);
            }
            src.push_buffer(buffer).unwrap();
            assert!(first.wait(Duration::from_secs(2)), "the buffer must reach the probe");
            assert_eq!(first.is_corrupt(), expect_corrupt);
            pipeline.set_state(gst::State::Null).unwrap();
        }
    }

    /// Only the portal pipeline has a source pad to watch; a test-source pipeline is left alone.
    #[test]
    fn only_a_portal_pipeline_has_a_source_pad_to_watch() {
        ensure_gstreamer_initialized().unwrap();
        let pipeline = gst::parse::launch("videotestsrc ! fakesink").unwrap().downcast::<gst::Pipeline>().unwrap();
        assert!(portal_source_pad(&pipeline).is_none());
    }

    /// Task #59: a bus error naming a vanished portal node is a [`StartFailed`]
    /// (no CPU fallback on the same node); any other start error stays plain.
    #[test]
    fn a_vanished_portal_node_is_a_hopeless_start() {
        let gone = start_failure(
            "failed to start".to_string(),
            Some("pipewiresrc0: stream error: target not found".to_string()),
        );
        assert!(start_is_hopeless(&gone), "{gone:#}");
        assert!(format!("{gone:#}").contains("target not found"));
        let other = start_failure("failed to start".to_string(), Some("vapostproc0: not-negotiated".to_string()));
        assert!(!start_is_hopeless(&other), "{other:#}");
        assert!(!start_is_hopeless(&start_failure("failed to start".to_string(), None)));
    }

    /// Task #76: an error the capture pipeline's bus reported is recorded by
    /// [`capture_loop`] and leads the message of a destination that then fails
    /// to come up ("produced no IDR") instead of being blamed on the encoder.
    #[tokio::test]
    async fn a_source_error_on_the_bus_is_blamed_when_the_branch_fails() {
        if gst::init().is_err() {
            eprintln!("skipping: gstreamer not available in this environment");
            return;
        }
        let pipeline = gst::Pipeline::new();
        let errors = CaptureErrors::default();
        let task = tokio::spawn(capture_loop(pipeline.bus().unwrap().stream(), errors.clone()));
        let encoder_symptom = || anyhow!("encode branch produced no IDR within 5s").context("software fallback encode branch produced no IDR either");

        // Nothing recorded: the error is returned untouched.
        let plain = blame_the_source(encoder_symptom(), &errors);
        assert!(format!("{plain:#}").starts_with("software fallback"), "{plain:#}");

        // What pipewiresrc 1.4.2 reports against xdg-desktop-portal-hyprland.
        let source = gst::ElementFactory::make("identity").name("pipewiresrc17").build().unwrap();
        pipeline.add(&source).unwrap();
        let _ = pipeline.post_message(
            gst::message::Error::builder(gst::StreamError::Failed, "stream error: unhandled format").src(&source).build(),
        );
        // The loop keeps reading after an error (#99), so poll for the record.
        let deadline = Instant::now() + Duration::from_secs(5);
        while errors.first().is_none() {
            assert!(Instant::now() < deadline, "capture_loop never recorded the bus error");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(errors.lost().is_some(), "an error from a source-side element marks the source lost");
        task.abort();

        let blamed = blame_the_source(encoder_symptom(), &errors);
        let text = format!("{blamed:#}");
        assert!(text.starts_with("screen capture failed: pipewiresrc17: stream error: unhandled format"), "{text}");
        assert!(text.contains("produced no IDR"), "the encoder's own message stays in the chain: {text}");
        // Only the first error is kept: later ones are consequences of it.
        errors.record("second".to_string());
        assert_eq!(errors.first().as_deref(), Some("pipewiresrc17: stream error: unhandled format"));
    }

    /// #99: which bus errors mean the capture source is gone.
    #[test]
    fn only_source_side_errors_mark_the_source_lost() {
        assert!(is_source_side_error("/GstPipeline:pipeline0/GstPipeWireSrc:pipewiresrc0", "stream error: target not found"));
        assert!(is_source_side_error("/GstPipeline:pipeline0/GstVaPostProc:gpu_in", "not-negotiated"));
        // The text alone is enough, whichever element carries it.
        assert!(is_source_side_error("/GstPipeline:pipeline0/GstBin:branch_3/GstQueue:q", "x: target not found"));
        // One destination's encoder failing is not the source.
        assert!(!is_source_side_error("/GstPipeline:pipeline0/GstBin:branch_3/GstVaH264Enc:vah264enc0", "encode error"));
    }

    /// Task #59: a start that errors on the bus ends promptly with that error
    /// instead of waiting out a state change.
    #[tokio::test]
    async fn a_failing_source_ends_the_start_promptly_with_its_error() {
        if gst::init().is_err() {
            eprintln!("skipping: gstreamer not available in this environment");
            return;
        }
        let started = Instant::now();
        let result = start_pipeline_bounded("filesrc location=/nonexistent/sss-59", CaptureDomain::System, START_TIMEOUT).await;
        let err = result.err().expect("a missing file cannot start a capture");
        assert!(started.elapsed() < Duration::from_secs(3), "took {:?}", started.elapsed());
        assert!(format!("{err:#}").contains("sss-59"), "{err:#}");
    }

    /// Shared by [`pipeline_elements_link_and_produce_encoded_output`] and
    /// [`vaapi_pipeline_links_and_produces_encoded_output`] (and their H.265/
    /// AV1 analogues): builds a `videotestsrc ! videoconvert !
    /// video/x-raw,format=<backend's format> ! <backend's encoder> !
    /// <codec's output caps> ! appsink` pipeline (the same chain
    /// [`build_pipeline`]/[`branch::add_branch`] produce, with `videotestsrc`
    /// standing in for `pipewiresrc fd=… path=…` since a real portal fd needs
    /// an interactive permission grant this test environment can't provide),
    /// runs it, and returns whether at least one encoded access unit came
    /// out. `codec` picks both the encoder element (on
    /// [`EncoderBackend::Vaapi`] — see [`EncoderBackend::launch_fragment`])
    /// and the matching output caps (see [`branch::add_branch`]'s output-caps
    /// selection, mirrored here rather than shared code since this is a
    /// standalone `gst::parse::launch` pipeline, not a `branch::add_branch`
    /// call).
    fn run_backend_and_expect_encoded_buffer(backend: EncoderBackend, codec: VideoCodec) -> bool {
        let encoder = backend.launch_fragment(
            DEFAULT_BITRATE_KBPS,
            (DEFAULT_GOP_MILLIS * DEFAULT_FRAMERATE) / 1000,
            TuneMode::default(),
            QualityLevel::default(),
            codec,
        );
        let raw_format = backend.raw_format();
        let output_caps = match backend.actual_codec(codec) {
            VideoCodec::H264 => "video/x-h264,stream-format=byte-stream,alignment=au",
            VideoCodec::H265 => "video/x-h265,stream-format=byte-stream,alignment=au",
            VideoCodec::Av1 => "video/x-av1,stream-format=obu-stream,alignment=tu",
        };
        let description = format!(
            "videotestsrc num-buffers=10 \
             ! videoconvert \
             ! video/x-raw,format={raw_format} \
             ! {encoder} \
             ! {output_caps} \
             ! appsink name=sink emit-signals=false sync=false"
        );

        let element = gst::parse::launch(&description).expect("pipeline should parse and link");
        let pipeline = element.downcast::<gst::Pipeline>().expect("top-level element should be a Pipeline");
        let sink = pipeline
            .by_name("sink")
            .expect("sink element should exist")
            .downcast::<gst_app::AppSink>()
            .expect("sink should be an AppSink");

        pipeline.set_state(gst::State::Playing).expect("pipeline should reach PLAYING");

        let mut got_buffer = false;
        let bus = pipeline.bus().unwrap();
        for msg in bus.iter_timed(gst::ClockTime::from_seconds(10)) {
            match msg.view() {
                gst::MessageView::Eos(_) => break,
                gst::MessageView::Error(e) => panic!("pipeline error: {} ({:?})", e.error(), e.debug()),
                _ => {}
            }
            if let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_mseconds(50)) {
                if sample.buffer().is_some() {
                    got_buffer = true;
                    break;
                }
            }
        }

        pipeline.set_state(gst::State::Null).expect("pipeline should stop cleanly");
        got_buffer
    }

    /// Sanity-checks that the pipeline description this module builds is
    /// well-formed and that every element it names (`videoconvert`,
    /// `x264enc`, `appsink`, capsfilters) is actually available on this
    /// machine. Runs the pipeline briefly and asserts at least one encoded
    /// H.264 access unit comes out the other end, which exercises the exact
    /// `videoconvert ! I420 ! x264enc ! byte-stream ! appsink` chain
    /// `start_sharing`'s software fallback path uses.
    #[test]
    fn pipeline_elements_link_and_produce_encoded_output() {
        if gst::init().is_err() {
            eprintln!("skipping: gstreamer not available in this environment");
            return;
        }

        assert!(
            run_backend_and_expect_encoded_buffer(EncoderBackend::Software, VideoCodec::H264),
            "expected at least one encoded H.264 access unit from the software encoder test pipeline"
        );
    }

    /// Builds just the encoder element (no surrounding pipeline) from
    /// [`EncoderBackend::launch_fragment`]'s output, so a test can read back
    /// the real GStreamer properties the tuning knobs are supposed to set —
    /// the same "construct via `gst::parse::launch`, downcast, read
    /// `.property(...)`" pattern [`EncodeBranch::bitrate_kbps`] and its
    /// tests already use, just without a whole pipeline around it.
    fn build_encoder_element(
        backend: EncoderBackend,
        tune: TuneMode,
        quality_level: QualityLevel,
    ) -> gst::Element {
        build_encoder_element_for_codec(backend, tune, quality_level, VideoCodec::H264)
    }

    /// [`build_encoder_element`], with an explicit [`VideoCodec`] — used by
    /// the H.265/AV1 property-mapping tests below, which need a non-default
    /// codec's element (`vah265enc`/`vaav1enc`) rather than always
    /// `vah264enc`.
    fn build_encoder_element_for_codec(
        backend: EncoderBackend,
        tune: TuneMode,
        quality_level: QualityLevel,
        codec: VideoCodec,
    ) -> gst::Element {
        let fragment = backend.launch_fragment(4000, 60, tune, quality_level, codec);
        gst::parse::launch(&fragment).unwrap_or_else(|e| panic!("encoder fragment '{fragment}' should parse: {e}"))
    }

    /// [`TuneMode`] only has a real effect on the software backend — see that
    /// type's doc comment. `LowLatency` sets x264enc's `tune` bitmask to
    /// include `zerolatency` (`0x4`); `BestQuality` leaves it unset (`0x0`,
    /// x264enc's default) since there is no explicit "best quality" tune
    /// value to set, only the absence of the low-latency one.
    #[test]
    fn tune_mode_maps_to_x264enc_tune_property() {
        if gst::init().is_err() {
            eprintln!("skipping: gstreamer not available in this environment");
            return;
        }

        let low_latency = build_encoder_element(
            EncoderBackend::Software,
            TuneMode::LowLatency,
            QualityLevel::default(),
        );
        let low_latency_tune = low_latency.property_value("tune").serialize().unwrap();
        assert!(
            low_latency_tune.to_lowercase().contains("zero"),
            "TuneMode::LowLatency should set x264enc's `tune` flags to include zerolatency, got '{low_latency_tune}'"
        );

        let best_quality = build_encoder_element(
            EncoderBackend::Software,
            TuneMode::BestQuality,
            QualityLevel::default(),
        );
        let best_quality_tune = best_quality.property_value("tune").serialize().unwrap();
        assert!(
            !best_quality_tune.to_lowercase().contains("zero"),
            "TuneMode::BestQuality should leave x264enc's `tune` property unset, got '{best_quality_tune}'"
        );
    }

    /// The per-driver `target-usage` table ([`vaapi_target_usage`], #92) is
    /// pure, so it is checked everywhere: Mesa AMD keeps Performance and
    /// Performance in the fast band (2: Mesa's balance preset) and Quality in
    /// the quality preset (4), never 1 (pre-encode + VBAQ, slower and worse on
    /// screen content) or 6-7 (AV1 at ~95 fps); other drivers follow the VA spec
    /// order: 7 / 1 (Performance 7 since #94).
    #[test]
    fn vaapi_target_usage_per_driver() {
        use QualityLevel::*;
        let amd = [Performance, Quality].map(|l| vaapi_target_usage(l, true));
        assert_eq!(amd, [2, 4]);
        let spec = [Performance, Quality].map(|l| vaapi_target_usage(l, false));
        assert_eq!(spec, [7, 1]);
        assert!(amd.iter().chain(spec.iter()).all(|v| (1..=7).contains(v)));
    }

    /// [`QualityLevel`] has a real, direct analogue on both backends:
    /// x264enc's `speed-preset` and vah264enc's `target-usage`.
    #[test]
    fn quality_level_maps_to_speed_preset_and_target_usage() {
        if gst::init().is_err() {
            eprintln!("skipping: gstreamer not available in this environment");
            return;
        }

        let performance = build_encoder_element(
            EncoderBackend::Software,
            TuneMode::default(),
            QualityLevel::Performance,
        );
        // x264enc's `speed-preset` is an enum GEnum; comparing its nick
        // avoids hardcoding the underlying integer value.
        assert_eq!(performance.property_value("speed-preset").serialize().unwrap(), "ultrafast");

        // Quality is the default, so it must cost what the old default (Balanced) cost.
        let quality = build_encoder_element(
            EncoderBackend::Software,
            TuneMode::default(),
            QualityLevel::Quality,
        );
        assert_eq!(quality.property_value("speed-preset").serialize().unwrap(), "medium");

        if gst::ElementFactory::make(VAAPI_ENCODER_ELEMENT).build().is_err() {
            eprintln!("skipping VAAPI half: '{VAAPI_ENCODER_ELEMENT}' is not available in this environment");
            return;
        }

        let amd = va_driver_is_mesa_amd();
        let vaapi_performance = build_encoder_element(
            EncoderBackend::Vaapi,
            TuneMode::default(),
            QualityLevel::Performance,
        );
        assert_eq!(vaapi_performance.property::<u32>("target-usage"), vaapi_target_usage(QualityLevel::Performance, amd));

        let vaapi_quality = build_encoder_element(
            EncoderBackend::Vaapi,
            TuneMode::default(),
            QualityLevel::Quality,
        );
        assert_eq!(vaapi_quality.property::<u32>("target-usage"), vaapi_target_usage(QualityLevel::Quality, amd));
    }

    /// Rate control is always Dynamic: vah264enc gets `rate-control=vbr` (not
    /// literal `qvbr`, see `superdoc/features/stream/rate-control.md`)
    /// with the tuned `target-percentage`/`cpb-size`; x264enc keeps its plain
    /// untouched `bitrate=` (`pass` unset, read back as its default nick).
    #[test]
    fn rate_control_is_always_dynamic_per_backend() {
        if gst::init().is_err() {
            eprintln!("skipping: gstreamer not available in this environment");
            return;
        }

        let x264 = build_encoder_element(EncoderBackend::Software, TuneMode::default(), QualityLevel::default());
        assert_eq!(x264.property_value("pass").serialize().unwrap(), "cbr");

        if gst::ElementFactory::make(VAAPI_ENCODER_ELEMENT).build().is_err() {
            eprintln!("skipping VAAPI half: '{VAAPI_ENCODER_ELEMENT}' is not available in this environment");
            return;
        }

        let vaapi = build_encoder_element(EncoderBackend::Vaapi, TuneMode::default(), QualityLevel::default());
        assert_eq!(vaapi.property_value("rate-control").serialize().unwrap(), "vbr");
        // `target-percentage` well above the element's 66% default, so the
        // real encode target sits close to the configured ceiling.
        assert_eq!(vaapi.property::<u32>("target-percentage"), VBR_TARGET_PERCENTAGE);
        assert!(vaapi.property::<u32>("target-percentage") > 66);
        // `cpb-size` a deliberately tight fraction of the configured bitrate
        // (4000 kbps, per [`build_encoder_element_for_codec`]'s hardcoded test
        // bitrate), not the element's `0` ("auto") default.
        assert_eq!(
            vaapi.property::<u32>("cpb-size"),
            4000 * VBR_CPB_SIZE_NUMERATOR / VBR_CPB_SIZE_DENOMINATOR
        );
    }

    /// Exercises the two mechanisms `pump_loop` relies on for
    /// pause-at-zero-subscribers/keyframe-on-new-subscriber (see this
    /// module's doc comment and [`CaptureControlEvent`]) directly against a
    /// real GStreamer pipeline shaped like the encoder branch [`build_pipeline`]
    /// produces (`valve name=v drop=false ! ... ! x264enc ! ... ! appsink`),
    /// with `videotestsrc` standing in for the real capture source per
    /// [`run_backend_and_expect_encoded_buffer`]'s doc comment:
    ///
    /// 1. With a large `key-int-max` (so only the very first frame is
    ///    naturally a keyframe), confirms encoded output actually contains
    ///    both a keyframe and a later `DELTA_UNIT` (non-keyframe) buffer —
    ///    establishing the delta-frame baseline the rest of the test
    ///    depends on.
    /// 2. Sets the valve's `drop` property to `true` and confirms no further
    ///    encoded buffers reach the appsink while it's closed.
    /// 3. Re-opens the valve, pushes a real
    ///    [`gst_video::UpstreamForceKeyUnitEvent`] on the appsink's sink pad
    ///    (exactly what [`force_keyframe`] does), and confirms the next
    ///    buffer that comes out does *not* carry `DELTA_UNIT` — i.e. is a
    ///    real keyframe, not just whatever the encoder would have produced
    ///    next regardless.
    #[test]
    fn encoder_valve_gates_output_and_force_key_unit_event_forces_a_keyframe() {
        if gst::init().is_err() {
            eprintln!("skipping: gstreamer not available in this environment");
            return;
        }

        let backend = EncoderBackend::Software;
        // A huge GOP so nothing but the very first frame is a keyframe
        // within this test's short run, isolating the force-key-unit
        // event's effect from x264enc's own periodic keyframing.
        //
        // `TuneMode::LowLatency`/`QualityLevel::Performance`, not
        // `::default()`: this is a real-time pipeline mechanics test (valve
        // gating / forced keyframes), not a tuning-knob test — it needs the
        // encoder to emit output immediately and keep up in real time, which
        // `BestQuality`'s lookahead/B-frame buffering and `Balanced`'s
        // `medium` preset were both observed to not reliably do on a plain
        // CI machine (see `small_settings`'s `Why:` note above).
        let encoder = backend.launch_fragment(
            DEFAULT_BITRATE_KBPS,
            10_000,
            TuneMode::LowLatency,
            QualityLevel::Performance,
            VideoCodec::default(),
        );
        let raw_format = backend.raw_format();
        let description = format!(
            "videotestsrc is-live=true \
             ! videoconvert \
             ! valve name=v drop=false \
             ! video/x-raw,format={raw_format} \
             ! {encoder} \
             ! video/x-h264,stream-format=byte-stream,alignment=au \
             ! appsink name=sink emit-signals=false sync=false max-buffers=4 drop=true"
        );

        let element = gst::parse::launch(&description).expect("pipeline should parse and link");
        let pipeline = element.downcast::<gst::Pipeline>().expect("top-level element should be a Pipeline");
        let valve = pipeline.by_name("v").expect("valve element should exist");
        let sink = pipeline
            .by_name("sink")
            .expect("sink element should exist")
            .downcast::<gst_app::AppSink>()
            .expect("sink should be an AppSink");
        let sink_pad = sink.static_pad("sink").expect("appsink should have a sink pad");

        pipeline.set_state(gst::State::Playing).expect("pipeline should reach PLAYING");

        // (1) Baseline: the first buffer is a keyframe, a later one is a
        // plain delta frame (proving the huge key-int-max is actually
        // suppressing automatic re-keyframing, so step 3 below is a real
        // test of the force-key-unit event and not a fluke of timing).
        let mut got_keyframe = false;
        let mut got_delta = false;
        for _ in 0..100 {
            if got_keyframe && got_delta {
                break;
            }
            if let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_mseconds(200)) {
                let buffer = sample.buffer().expect("sample should have a buffer");
                if buffer.flags().contains(gst::BufferFlags::DELTA_UNIT) {
                    got_delta = true;
                } else {
                    got_keyframe = true;
                }
            }
        }
        assert!(got_keyframe, "expected the first encoded buffer to be a keyframe");
        assert!(got_delta, "expected a later buffer to be a non-keyframe delta frame with a large key-int-max");

        // (2) Closing the valve should stop new encoded buffers from
        // reaching the appsink. Drain anything already in flight first, then
        // confirm nothing further shows up.
        valve.set_property("drop", true);
        while sink.try_pull_sample(gst::ClockTime::from_mseconds(50)).is_some() {}
        assert!(
            sink.try_pull_sample(gst::ClockTime::from_mseconds(700)).is_none(),
            "closing the valve should stop new encoded buffers from reaching the appsink"
        );

        // (3) Re-opening the valve and forcing a keyframe (the same
        // `UpstreamForceKeyUnitEvent`-on-the-appsink's-sink-pad mechanism
        // `force_keyframe` uses) must make the very next buffer a keyframe.
        valve.set_property("drop", false);
        let event = gst_video::UpstreamForceKeyUnitEvent::builder().all_headers(true).build();
        assert!(sink_pad.push_event(event), "force-keyframe event should be accepted by the pipeline");

        let mut resumed_keyframe = None;
        for _ in 0..100 {
            if let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_mseconds(200)) {
                let buffer = sample.buffer().expect("sample should have a buffer");
                resumed_keyframe = Some(!buffer.flags().contains(gst::BufferFlags::DELTA_UNIT));
                break;
            }
        }

        pipeline.set_state(gst::State::Null).expect("pipeline should stop cleanly");

        assert_eq!(
            resumed_keyframe,
            Some(true),
            "the first encoded buffer after resuming + a forced keyframe request should not carry DELTA_UNIT"
        );
    }

    /// Sanity-checks the tee's second (preview) branch this module's doc
    /// comment describes: `... ! videoconvert ! tee name=t !` with a
    /// `t. ! queue ... ! videorate ! video/x-raw,framerate=1/1 !
    /// videoconvert ! video/x-raw,format=RGB ! appsink` branch alongside the
    /// main encoder branch — the same structure [`build_pipeline`] produces,
    /// with `videotestsrc` standing in for `pipewiresrc fd=… path=…` per
    /// [`run_backend_and_expect_encoded_buffer`]'s doc comment. Asserts the
    /// preview branch's `appsink` yields a sample that, once stride-corrected
    /// via [`sample_to_raw_frame`] exactly like the real pipeline does, is a
    /// tightly-packed `width * height * 3`-byte RGB8 frame of the source's
    /// negotiated dimensions — i.e. a frame [`preview::spawn_preview_task`]
    /// could actually consume.
    #[test]
    fn pipeline_tee_branch_produces_rgb_preview_frames() {
        if gst::init().is_err() {
            eprintln!("skipping: gstreamer not available in this environment");
            return;
        }

        let backend = EncoderBackend::Software;
        let encoder = backend.launch_fragment(
            DEFAULT_BITRATE_KBPS,
            (DEFAULT_GOP_MILLIS * DEFAULT_FRAMERATE) / 1000,
            TuneMode::default(),
            QualityLevel::default(),
            VideoCodec::default(),
        );
        let raw_format = backend.raw_format();
        let description = format!(
            "videotestsrc num-buffers=40 \
             ! video/x-raw,width=640,height=480 \
             ! videoconvert \
             ! tee name=t \
             t. ! queue \
                ! video/x-raw,format={raw_format} \
                ! {encoder} \
                ! video/x-h264,stream-format=byte-stream,alignment=au \
                ! appsink name=sink emit-signals=false sync=false \
             t. ! queue leaky=downstream max-size-buffers=1 \
                ! videorate \
                ! video/x-raw,framerate={PREVIEW_BRANCH_FRAMERATE}/1 \
                ! videoconvert \
                ! video/x-raw,format=RGB \
                ! appsink name=preview_sink emit-signals=false sync=false max-buffers=1 drop=true wait-on-eos=false"
        );

        let element = gst::parse::launch(&description).expect("tee pipeline should parse and link");
        let pipeline = element.downcast::<gst::Pipeline>().expect("top-level element should be a Pipeline");
        let preview_sink = pipeline
            .by_name("preview_sink")
            .expect("preview_sink element should exist")
            .downcast::<gst_app::AppSink>()
            .expect("preview_sink should be an AppSink");

        pipeline.set_state(gst::State::Playing).expect("pipeline should reach PLAYING");

        let mut raw_frame = None;
        let bus = pipeline.bus().unwrap();
        for msg in bus.iter_timed(gst::ClockTime::from_seconds(10)) {
            match msg.view() {
                gst::MessageView::Eos(_) => break,
                gst::MessageView::Error(e) => panic!("pipeline error: {} ({:?})", e.error(), e.debug()),
                _ => {}
            }
            if let Some(sample) = preview_sink.try_pull_sample(gst::ClockTime::from_mseconds(50)) {
                raw_frame = Some(sample_to_raw_frame(&sample).expect("preview sample should convert to a RawFrame"));
                break;
            }
        }

        pipeline.set_state(gst::State::Null).expect("pipeline should stop cleanly");

        let frame = raw_frame.expect("expected at least one RGB preview frame from the tee branch");
        assert_eq!(frame.width, 640);
        assert_eq!(frame.height, 480);
        assert_eq!(
            frame.rgb.len(),
            640 * 480 * 3,
            "preview frame RGB buffer should be tightly packed with no stride padding"
        );
    }

    /// **Regression (leak on a failed share):** abandoning a capture that
    /// never became a [`CaptureHandle`] must actually stop its pipeline.
    ///
    /// `Why this is worth a test of its own:` `CaptureHandle`'s `Drop` is
    /// what normally guarantees a capture can't outlive its owner, and it
    /// only exists once the handle is *constructed*. When the first
    /// destination failed to come up, `start_sharing_with_source` used to
    /// return `Err` from between those two points — so nothing ever stopped
    /// the pipeline, and the process went on capturing the user's screen
    /// (measured: 38 live threads, ~3.7% CPU, PipeWire stream still open)
    /// for the rest of its life, with no UI affordance to stop something the
    /// user had just been told had failed.
    #[tokio::test]
    async fn abandoning_a_capture_stops_its_pipeline() {
        if gst::init().is_err() {
            eprintln!("skipping: gstreamer not available in this environment");
            return;
        }

        let built = build_pipeline(
            "videotestsrc is-live=true pattern=smpte ! video/x-raw,width=64,height=64,framerate=30/1",
        )
        .expect("pipeline should construct");
        let pipeline = built.pipeline.clone();
        pipeline.set_state(gst::State::Playing).expect("pipeline should reach PLAYING");
        let (state_result, ..) = pipeline.state(gst::ClockTime::from_seconds(5));
        state_result.expect("pipeline should settle into PLAYING");

        let error = abandon_capture(
            built.pipeline,
            CaptureSource::TestSource("videotestsrc".to_string()),
            anyhow!("the first destination failed"),
        )
        .await;

        // The original error survives, so the caller's message still explains
        // what actually went wrong rather than reporting the cleanup.
        assert!(format!("{error:#}").contains("the first destination failed"));

        let (_result, current, _pending) = pipeline.state(gst::ClockTime::from_seconds(5));
        assert_eq!(
            current,
            gst::State::Null,
            "an abandoned capture's pipeline must be stopped, not left running with no owner"
        );
    }

    /// **Regression (the guard itself):** adding a destination branch to a
    /// live `tee` must not send a `RECONFIGURE` event upstream of that tee.
    ///
    /// `Why this asserts on the event rather than on frames:` the damage a
    /// stray reconfigure does is entirely source-specific — it kills a real
    /// portal capture stone dead while a `videotestsrc` renegotiates
    /// instantly and silently (see
    /// [`super::isolate_source_from_branch_renegotiation`] for the measured
    /// before/after). So no `videotestsrc`-fed test can ever observe the
    /// *consequence*, and an assertion on frames would pass with the bug
    /// fully present — which is exactly what happened. What a synthetic
    /// source *can* prove is the mechanism: that the event never gets past
    /// the tee. That is unattended coverage for the one thing the
    /// `#[ignore]`d portal test would otherwise be the only guard for.
    #[test]
    fn adding_a_branch_never_renegotiates_upstream_of_the_tee() {
        if gst::init().is_err() {
            eprintln!("skipping: gstreamer not available in this environment");
            return;
        }

        let built = build_pipeline(
            "videotestsrc is-live=true pattern=smpte ! video/x-raw,width=64,height=64,framerate=30/1",
        )
        .expect("pipeline should construct");

        // Count on the *upstream* side of the guard: the pad feeding the
        // tee's sink pad, i.e. the first thing a forwarded reconfigure would
        // reach on its way to the source.
        let upstream = built
            .tee
            .static_pad("sink")
            .and_then(|sink| sink.peer())
            .expect("the tee's sink pad should be linked to the source chain");
        let seen = Arc::new(AtomicU32::new(0));
        let counter = seen.clone();
        upstream
            .add_probe(gst::PadProbeType::EVENT_UPSTREAM, move |_, info| {
                if let Some(gst::PadProbeData::Event(event)) = &info.data
                    && event.type_() == gst::EventType::Reconfigure
                {
                    counter.fetch_add(1, Ordering::Relaxed);
                }
                gst::PadProbeReturn::Ok
            })
            .expect("probe should install");

        built.pipeline.set_state(gst::State::Playing).expect("pipeline should reach PLAYING");
        let (state_result, ..) = built.pipeline.state(gst::ClockTime::from_seconds(5));
        state_result.expect("pipeline should settle into PLAYING");

        // Two branches, because the first one added to a live tee and every
        // one after it are different code paths as far as pad activation is
        // concerned, and both must stay silent.
        let first = branch::add_branch(&built.pipeline, &built.tee, branch::BranchId(1), branch::EncodeSettings {
            width: 64,
            height: 64,
            framerate: 15,
            bitrate_kbps: 500,
            backend: EncoderBackend::Software,
            tune: TuneMode::default(),
            quality_level: QualityLevel::default(),
            gop_millis: DEFAULT_GOP_MILLIS,
            codec: VideoCodec::default(),
        })
        .expect("first branch should build");
        let second = branch::add_branch(&built.pipeline, &built.tee, branch::BranchId(2), branch::EncodeSettings {
            width: 32,
            height: 32,
            framerate: 10,
            bitrate_kbps: 500,
            backend: EncoderBackend::Software,
            tune: TuneMode::default(),
            quality_level: QualityLevel::default(),
            gop_millis: DEFAULT_GOP_MILLIS,
            codec: VideoCodec::default(),
        })
        .expect("second branch should build");

        let count = seen.load(Ordering::Relaxed);
        drop(first);
        drop(second);
        built.pipeline.set_state(gst::State::Null).expect("pipeline should stop cleanly");

        assert_eq!(
            count, 0,
            "adding a destination branch let {count} RECONFIGURE event(s) reach upstream of the tee — \
             against a real portal source that is what stops the capture producing frames entirely"
        );
    }

    /// Real, measured proof that a destination's configured framerate
    /// actually reaches its encoder's output rate — not just that the
    /// pipeline parses/links (that alone would not have caught either of the
    /// prior bugs in this exact area: the original bitrate-starvation bug
    /// where the `videorate` cap was simply missing, and the general "looks
    /// configured in the UI but isn't actually applied" bug shape).
    ///
    /// The rate is measured **at the destination's own appsink**, which is
    /// where it is now enforced: nothing converts the rate before the tee
    /// (see [`build_pipeline`]'s "Why there is no rate conversion before the
    /// `tee`"), so the branch's own `videorate` is the only thing standing
    /// between a 60fps source and the encoder.
    #[test]
    fn a_destinations_framerate_actually_caps_its_encoder_output_rate() {
        if gst::init().is_err() {
            eprintln!("skipping: gstreamer not available in this environment");
            return;
        }

        // Small resolution and software encoder keep this fast/deterministic
        // on any machine (no VAAPI dependency), while `is-live=true` and a
        // fixed 60/1 source framerate (comfortably above every configured
        // rate under test) makes the branch's `videorate` — not the source's
        // own delivery rate — the thing actually being measured, mirroring
        // how a real portal source can deliver well above the configured rate
        // under motion. `TuneMode::LowLatency`/`QualityLevel::Performance`
        // are pinned explicitly below (not `::default()`) for the same
        // reason: this test measures real-time output rate, and
        // `BestQuality`'s lookahead buffering / `Balanced`'s `medium` preset
        // were observed to starve it of frames on a plain CI machine (see
        // `branch::tests::small_settings`'s `Why:` note).
        let source = "videotestsrc is-live=true pattern=smpte \
             ! video/x-raw,width=64,height=64,framerate=60/1";

        fn measure_output_fps(source: &str, configured_fps: u32) -> f64 {
            let built = build_pipeline(source).expect("pipeline should construct");
            built.pipeline.set_state(gst::State::Playing).expect("pipeline should reach PLAYING");
            let (state_result, ..) = built.pipeline.state(gst::ClockTime::from_seconds(5));
            state_result.expect("pipeline should settle into PLAYING");

            let branch = branch::add_branch(
                &built.pipeline,
                &built.tee,
                branch::BranchId(0),
                branch::EncodeSettings {
                    width: 0,
                    height: 0,
                    framerate: configured_fps,
                    bitrate_kbps: DEFAULT_BITRATE_KBPS,
                    backend: EncoderBackend::Software,
                    tune: TuneMode::LowLatency,
                    quality_level: QualityLevel::Performance,
                    gop_millis: DEFAULT_GOP_MILLIS,
                    codec: VideoCodec::default(),
                },
            )
            .expect("encode branch should build on the live pipeline");

            let window = Duration::from_secs(2);
            let deadline = Instant::now() + window;
            let mut count = 0u32;
            while Instant::now() < deadline {
                if branch.appsink.try_pull_sample(gst::ClockTime::from_mseconds(100)).is_some() {
                    count += 1;
                }
            }

            drop(branch);
            built.pipeline.set_state(gst::State::Null).expect("pipeline should stop cleanly");
            count as f64 / window.as_secs_f64()
        }

        let low_configured = 10u32;
        let high_configured = 25u32;
        let low_measured = measure_output_fps(source, low_configured);
        let high_measured = measure_output_fps(source, high_configured);

        eprintln!(
            "measured encoder output rate: configured {low_configured}fps -> {low_measured:.1}fps measured; \
             configured {high_configured}fps -> {high_measured:.1}fps measured"
        );

        // Generous tolerance (±40%) — this is real wall-clock GStreamer
        // timing on a shared CI/dev machine, not a deterministic simulation —
        // but tight enough that "ignoring the parameter and just passing
        // through whatever the 60fps source delivers" (which would measure
        // close to 60fps at both settings) or "always emitting at some other
        // fixed rate regardless of the parameter" both fail it.
        assert!(
            (low_measured - low_configured as f64).abs() < low_configured as f64 * 0.4,
            "configured {low_configured}fps produced a measured rate of {low_measured:.1}fps, \
             too far off to say the framerate parameter is actually being applied"
        );
        assert!(
            (high_measured - high_configured as f64).abs() < high_configured as f64 * 0.4,
            "configured {high_configured}fps produced a measured rate of {high_measured:.1}fps, \
             too far off to say the framerate parameter is actually being applied"
        );
        assert!(
            high_measured > low_measured * 1.3,
            "changing the configured framerate from {low_configured} to {high_configured} did not \
             meaningfully change the measured output rate ({low_measured:.1}fps vs {high_measured:.1}fps) — \
             looks like the parameter isn't actually reaching the pipeline, just like the bug this test guards against"
        );
    }

    /// A real desktop-capture source fragment for the real-hardware tests
    /// below, or `None` on a machine where `ximagesrc` can't grab a screen.
    ///
    /// `Why `ximagesrc` and not the real portal source:` the portal path
    /// ([`CaptureSource::Portal`]) needs an interactive consent dialog no
    /// automated test can click — but the thing under test here is what the
    /// *branch* does with real, damage-driven, full-resolution desktop frames,
    /// which `ximagesrc` delivers just as genuinely (real pixels, real
    /// 1920x1080 encode cost, real variable arrival rate) while
    /// [`CaptureSource::TestSource`] keeps the rest of the pipeline identical.
    ///
    /// **Region is pinned to the first monitor's 1920x1080 origin block on
    /// purpose** — never a full multi-head X screen grab — so this test can
    /// never capture whatever is on another output.
    #[cfg(unix)]
    fn real_desktop_source() -> Option<String> {
        if gst::ElementFactory::find("ximagesrc").is_none() {
            return None;
        }
        // `Why no `do-timestamp=true` here, unlike the production
        // `pipewiresrc` fragment:` on `ximagesrc` that property stamps buffers
        // off the raw clock instead of pipeline running time, which would make
        // this test's PTS arithmetic wildly unrepresentative of production.
        // Plain `basesrc` timestamping gives running-time PTS starting at ~0 —
        // exactly what `pipewiresrc do-timestamp=true` produces (see
        // [`send_encoded_sample`]).
        Some(
            "ximagesrc startx=0 starty=0 endx=1919 endy=1079 use-damage=false \
             ! video/x-raw,framerate=60/1"
                .to_string(),
        )
    }

    /// What [`drain_branch_like_the_pump`] observed over its window.
    struct DrainStats {
        /// Peak sliding-window encode rate, computed with exactly
        /// [`record_encoder_frame`]'s window and arithmetic — so this is the
        /// same number the destination card's "Captured: N fps" readout shows.
        peak_fps: f64,
        total: u32,
        /// How many frames got a wire PTS only 1µs past the previous one, i.e.
        /// how many fell through [`destination::DestinationRuntime`]'s
        /// monotonic clamp instead of carrying a real timestamp.
        clamped_pts: u32,
    }

    /// Drains `branch` for `window` exactly the way [`destination_pump`]'s
    /// sample arm does — including running every buffer's PTS through the
    /// destination's real wire clock ([`send_encoded_sample`]'s
    /// `wire_pts_from_buffer` call), which is what makes the PTS half of the
    /// swap observable here.
    async fn drain_branch_like_the_pump(
        branch: &mut branch::EncodeBranch,
        runtime: &destination::SharedDestination,
        window: Duration,
    ) -> DrainStats {
        let mut times: VecDeque<Instant> = VecDeque::new();
        let mut stats = DrainStats { peak_fps: 0.0, total: 0, clamped_pts: 0 };
        let mut last_wire_pts: Option<u64> = None;
        let deadline = Instant::now() + window;
        while Instant::now() < deadline {
            let Ok(Some(sample)) = tokio::time::timeout(Duration::from_millis(250), branch.next_sample()).await else {
                continue;
            };
            stats.total += 1;

            let buffer_pts_us = sample.buffer().and_then(|b| b.pts()).map(|t| t.useconds()).unwrap_or(0);
            let wire_pts_us = runtime.lock().unwrap().wire_pts_from_buffer(buffer_pts_us);
            if last_wire_pts.is_some_and(|last| wire_pts_us.saturating_sub(last) <= 1) {
                stats.clamped_pts += 1;
            }
            last_wire_pts = Some(wire_pts_us);

            let now = Instant::now();
            times.push_back(now);
            while let Some(&oldest) = times.front() {
                if now.duration_since(oldest) > ENCODER_FPS_WINDOW {
                    times.pop_front();
                } else {
                    break;
                }
            }
            stats.peak_fps = stats.peak_fps.max(times.len() as f64 / ENCODER_FPS_WINDOW.as_secs_f64());
        }
        stats
    }

    /// Regression test for the reported **"changing the preset makes the FPS
    /// shoot up to 300+ and sometimes crashes the stream"** bug.
    ///
    /// Applying a preset from the Streams tab's edit panel changes `tune` and
    /// `quality_level` in one `edit_destination` call,
    /// which [`destination::classify_change`] turns into a single
    /// [`destination::ChangeTier::BranchSwap`]. The swap is `await`ed inside
    /// [`destination_pump`]'s own loop, so for its entire duration **nothing
    /// drains this destination's appsink** — this test reproduces that exactly
    /// (the `swap_to_new_branch().await` below is the only thing running while
    /// it's in flight, same as in the pump).
    ///
    /// What must hold afterwards: the destination keeps producing at its own
    /// configured framerate. A burst well above it is not cosmetic — every one
    /// of those access units is encrypted, fragmented and pushed at the relay
    /// (see [`destination_pump`]'s send arm), which is what took the live
    /// stream down.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn applying_a_preset_never_bursts_a_branch_above_its_configured_framerate() {
        if gst::init().is_err() {
            eprintln!("skipping: gstreamer not available in this environment");
            return;
        }
        let Some(source) = real_desktop_source() else {
            eprintln!("skipping: no ximagesrc on this machine, can't grab a real desktop");
            return;
        };

        const CONFIGURED_FPS: u32 = 30;

        let built = build_pipeline(&source).expect("pipeline should construct");
        built.pipeline.set_state(gst::State::Playing).expect("pipeline should reach PLAYING");
        let (state_result, ..) = built.pipeline.state(gst::ClockTime::from_seconds(10));
        if state_result.is_err() {
            built.pipeline.set_state(gst::State::Null).ok();
            eprintln!("skipping: real desktop capture pipeline never reached PLAYING here");
            return;
        }

        // The destination as the user had it before touching anything: the
        // "Low-Latency" preset's fields.
        let before = destination::VideoParams {
            width: 1920,
            height: 1080,
            framerate: CONFIGURED_FPS,
            bitrate_kbps: DEFAULT_BITRATE_KBPS,
            // Whatever this machine would really pick, so the test exercises
            // the branch the owner's app actually runs.
            backend: detect_encoder_backend(),
            tune: TuneMode::LowLatency,
            quality_level: QualityLevel::Performance,
            gop_millis: DEFAULT_GOP_MILLIS,
            codec: VideoCodec::default(),
        };
        // Exactly what clicking a preset in the edit panel sends: two
        // fields at once, nothing else changed.
        let after = destination::VideoParams {
            tune: TuneMode::BestQuality,
            quality_level: QualityLevel::Quality,
            ..before
        };
        assert_eq!(
            destination::classify_change(
                destination::SourceCaps { width: 1920, height: 1080, framerate: CONFIGURED_FPS },
                before,
                after
            ),
            destination::ChangeTier::BranchSwap,
            "a preset click must be a tier-2 branch swap — otherwise this test isn't exercising the reported path"
        );

        let runtime = destination::DestinationRuntime::shared(Instant::now(), before);
        let mut branch = branch::add_branch(&built.pipeline, &built.tee, branch::BranchId(0), before.to_encode_settings())
            .expect("encode branch should build on the live pipeline");

        // `Why ten seconds and not one:` the burst this guards against is
        // proportional to how long the capture has been running when the
        // preset is clicked (see [`branch::RateCap`]) — a share that just
        // started has nothing to replay and would pass even while broken.
        let before_stats = drain_branch_like_the_pump(&mut branch, &runtime, Duration::from_secs(10)).await;
        eprintln!(
            "before the preset change: peak {:.1}fps over {} access units, {} clamped PTS",
            before_stats.peak_fps, before_stats.total, before_stats.clamped_pts
        );

        let mut branch = match branch::swap_to_new_branch(&built.pipeline, &built.tee, &runtime, branch, branch::BranchId(1), after).await
        {
            branch::SwapOutcome::Swapped(b) => b,
            branch::SwapOutcome::KeptOld(b, e) => {
                eprintln!("preset swap failed on this machine ({e:#}); nothing to measure");
                drop(b);
                built.pipeline.set_state(gst::State::Null).ok();
                return;
            }
        };

        let after_stats = drain_branch_like_the_pump(&mut branch, &runtime, Duration::from_secs(6)).await;
        eprintln!(
            "after the preset change: peak {:.1}fps over {} access units, {} clamped PTS",
            after_stats.peak_fps, after_stats.total, after_stats.clamped_pts
        );

        drop(branch);
        built.pipeline.set_state(gst::State::Null).expect("pipeline should stop cleanly");

        // 2x the configured rate is already far beyond any legitimate
        // scheduling jitter; the reported bug was ten times the cap.
        assert!(
            after_stats.peak_fps <= CONFIGURED_FPS as f64 * 2.0,
            "after applying a preset the branch burst to {:.1}fps, way above its configured \
             {CONFIGURED_FPS}fps (it was {:.1}fps before the change) — this is the runaway-fps \
             bug: every one of those frames is encrypted, fragmented and pushed at the relay",
            after_stats.peak_fps,
            before_stats.peak_fps
        );

        // The other half of the same bug: the replacement branch brings its
        // own (capture-age-behind) timeline, so without the re-anchor in
        // `swap_to_new_branch` every post-swap frame falls through the
        // monotonic clamp at +1µs and the viewer's pacer gets a stream of
        // effectively simultaneous frames. A handful right at the seam is
        // fine; hundreds is the bug.
        assert!(
            after_stats.clamped_pts <= 2,
            "{} of the {} frames after the preset change got a wire PTS only 1µs past the previous one — \
             the replacement branch's timeline was never re-anchored, so the whole stream is timestamped \
             through DestinationRuntime's monotonic clamp instead of carrying real presentation times",
            after_stats.clamped_pts,
            after_stats.total
        );
    }

    /// Real-hardware proof that VAAPI encode actually works on this machine
    /// (not just that the plugin/element is installed): exercises the exact
    /// `videoconvert ! NV12 ! vah264enc ! byte-stream ! appsink` chain
    /// `start_sharing`'s preferred path uses, and asserts a real encoded
    /// H.264 access unit comes out the other end. Skipped (not failed) with
    /// an explanatory message on machines without a working VAAPI encoder —
    /// [`detect_encoder_backend`]'s probe-then-fall-back-to-software behavior
    /// is what makes that a non-issue for `start_sharing` itself.
    #[test]
    fn vaapi_pipeline_links_and_produces_encoded_output() {
        if gst::init().is_err() {
            eprintln!("skipping: gstreamer not available in this environment");
            return;
        }

        if !probe_vaapi_encoder() {
            eprintln!(
                "skipping: VAAPI encoder '{VAAPI_ENCODER_ELEMENT}' is not available/functional on this machine"
            );
            return;
        }

        assert!(
            run_backend_and_expect_encoded_buffer(EncoderBackend::Vaapi, VideoCodec::H264),
            "VAAPI probe reported available, but the real vah264enc pipeline produced no encoded output"
        );
    }

    /// [`vaapi_pipeline_links_and_produces_encoded_output`]'s H.265 analogue:
    /// real-hardware proof the `videoconvert ! NV12 ! vah265enc !
    /// video/x-h265,stream-format=byte-stream,alignment=au ! appsink` chain
    /// actually links and produces output on this machine — not merely that
    /// `gst-inspect-1.0 vah265enc` lists the element. Gated on
    /// [`probe_vaapi_encoder`] (which only probes `vah264enc`, the baseline
    /// "is VAAPI usable at all" check — see [`supported_codecs`]'s doc
    /// comment on why H.265/AV1 don't get their own separate runtime probe)
    /// rather than skipped independently, since a machine without a working
    /// VAAPI device can't run any of the three VAAPI encoders.
    #[test]
    fn vaapi_h265_pipeline_links_and_produces_encoded_output() {
        if gst::init().is_err() {
            eprintln!("skipping: gstreamer not available in this environment");
            return;
        }

        if !probe_vaapi_encoder() {
            eprintln!("skipping: VAAPI is not available/functional on this machine");
            return;
        }

        if gst::ElementFactory::make(VAAPI_H265_ENCODER_ELEMENT).build().is_err() {
            eprintln!(
                "skipping: '{VAAPI_H265_ENCODER_ELEMENT}' is not available on this machine even though vah264enc is"
            );
            return;
        }

        assert!(
            run_backend_and_expect_encoded_buffer(EncoderBackend::Vaapi, VideoCodec::H265),
            "vah265enc is available, but the real H.265 VAAPI pipeline produced no encoded output"
        );
    }

    /// [`vaapi_pipeline_links_and_produces_encoded_output`]'s AV1 analogue —
    /// see that test's and [`vaapi_h265_pipeline_links_and_produces_encoded_output`]'s
    /// doc comments. This is also real proof that
    /// [`run_backend_and_expect_encoded_buffer`]'s AV1 output caps
    /// (`stream-format=obu-stream,alignment=tu` — no Annex-B start codes,
    /// unlike H.264/H.265) actually negotiate against `vaav1enc`'s real SRC
    /// caps, not just that they're a plausible guess.
    #[test]
    fn vaapi_av1_pipeline_links_and_produces_encoded_output() {
        if gst::init().is_err() {
            eprintln!("skipping: gstreamer not available in this environment");
            return;
        }

        if !probe_vaapi_encoder() {
            eprintln!("skipping: VAAPI is not available/functional on this machine");
            return;
        }

        if gst::ElementFactory::make(VAAPI_AV1_ENCODER_ELEMENT).build().is_err() {
            eprintln!(
                "skipping: '{VAAPI_AV1_ENCODER_ELEMENT}' is not available on this machine even though vah264enc is"
            );
            return;
        }

        assert!(
            run_backend_and_expect_encoded_buffer(EncoderBackend::Vaapi, VideoCodec::Av1),
            "vaav1enc is available, but the real AV1 VAAPI pipeline produced no encoded output"
        );
    }

    /// [`quality_level_maps_to_speed_preset_and_target_usage`]'s H.265/AV1
    /// analogue: `target-usage` maps identically to `vah264enc`'s on both
    /// (confirmed via `gst-inspect-1.0` — same property name, same 1-7
    /// range, same semantics), so this only needs to check one representative
    /// value per codec rather than repeat the full Performance/Balanced/
    /// Quality sweep already covered for `vah264enc`.
    #[test]
    fn quality_level_maps_to_target_usage_on_h265_and_av1() {
        if gst::init().is_err() {
            eprintln!("skipping: gstreamer not available in this environment");
            return;
        }
        if !probe_vaapi_encoder() {
            eprintln!("skipping: VAAPI is not available/functional on this machine");
            return;
        }

        if gst::ElementFactory::make(VAAPI_H265_ENCODER_ELEMENT).build().is_ok() {
            let h265_quality = build_encoder_element_for_codec(
                EncoderBackend::Vaapi,
                TuneMode::default(),
                QualityLevel::Quality,
                VideoCodec::H265,
            );
            assert_eq!(
                h265_quality.property::<u32>("target-usage"),
                vaapi_target_usage(QualityLevel::Quality, va_driver_is_mesa_amd())
            );
        } else {
            eprintln!("skipping H.265 half: '{VAAPI_H265_ENCODER_ELEMENT}' is not available in this environment");
        }

        if gst::ElementFactory::make(VAAPI_AV1_ENCODER_ELEMENT).build().is_ok() {
            let av1_performance = build_encoder_element_for_codec(
                EncoderBackend::Vaapi,
                TuneMode::default(),
                QualityLevel::Performance,
                VideoCodec::Av1,
            );
            assert_eq!(
                av1_performance.property::<u32>("target-usage"),
                vaapi_target_usage(QualityLevel::Performance, va_driver_is_mesa_amd())
            );
        } else {
            eprintln!("skipping AV1 half: '{VAAPI_AV1_ENCODER_ELEMENT}' is not available in this environment");
        }
    }

    /// [`rate_control_is_always_dynamic_per_backend`]'s H.265/AV1 analogue: both
    /// `vah265enc`/`vaav1enc` expose the same `rate-control` enum as
    /// `vah264enc` (confirmed via `gst-inspect-1.0`) and get `vbr` too.
    #[test]
    fn rate_control_is_dynamic_on_h265_and_av1() {
        if gst::init().is_err() {
            eprintln!("skipping: gstreamer not available in this environment");
            return;
        }
        if !probe_vaapi_encoder() {
            eprintln!("skipping: VAAPI is not available/functional on this machine");
            return;
        }

        if gst::ElementFactory::make(VAAPI_H265_ENCODER_ELEMENT).build().is_ok() {
            let h265 = build_encoder_element_for_codec(
                EncoderBackend::Vaapi,
                TuneMode::default(),
                QualityLevel::default(),
                VideoCodec::H265,
            );
            assert_eq!(h265.property_value("rate-control").serialize().unwrap(), "vbr");
        } else {
            eprintln!("skipping H.265 half: '{VAAPI_H265_ENCODER_ELEMENT}' is not available in this environment");
        }

        if gst::ElementFactory::make(VAAPI_AV1_ENCODER_ELEMENT).build().is_ok() {
            let av1 = build_encoder_element_for_codec(
                EncoderBackend::Vaapi,
                TuneMode::default(),
                QualityLevel::default(),
                VideoCodec::Av1,
            );
            assert_eq!(av1.property_value("rate-control").serialize().unwrap(), "vbr");
        } else {
            eprintln!("skipping AV1 half: '{VAAPI_AV1_ENCODER_ELEMENT}' is not available in this environment");
        }
    }

    /// [`EncoderBackend::Software`] only ever produces H.264 — see
    /// [`EncoderBackend::actual_codec`] — regardless of the requested
    /// [`VideoCodec`]. [`supported_codecs`] is what a caller should consult
    /// to avoid ever making this request in the first place; this test locks
    /// in the silent-downgrade behavior for the case something upstream
    /// doesn't.
    #[test]
    fn software_backend_always_produces_h264_regardless_of_requested_codec() {
        assert_eq!(EncoderBackend::Software.actual_codec(VideoCodec::H264), VideoCodec::H264);
        assert_eq!(EncoderBackend::Software.actual_codec(VideoCodec::H265), VideoCodec::H264);
        assert_eq!(EncoderBackend::Software.actual_codec(VideoCodec::Av1), VideoCodec::H264);
        assert_eq!(EncoderBackend::Vaapi.actual_codec(VideoCodec::H265), VideoCodec::H265);
    }

    #[test]
    fn supported_codecs_gates_h265_and_av1_to_vaapi_only() {
        assert_eq!(supported_codecs(EncoderBackend::Software), &[VideoCodec::H264]);
        // VA: H.264 always, H.265/AV1 only with their encoder element (a probe, #95).
        let va = supported_codecs(EncoderBackend::Vaapi);
        assert_eq!(va.first(), Some(&VideoCodec::H264));
        assert!(va.len() <= ALL_CODECS.len());
    }

    /// [`detect_encoder_backend`] must never panic and must always return
    /// *some* usable backend, whichever this machine actually supports.
    #[test]
    fn detect_encoder_backend_returns_without_panicking() {
        if gst::init().is_err() {
            eprintln!("skipping: gstreamer not available in this environment");
            return;
        }

        let backend = detect_encoder_backend();
        eprintln!("detect_encoder_backend() -> {backend:?}");
    }

    /// Verifies the exact backstop `impl Drop for CaptureHandle` performs —
    /// `set_state(Null)` on a still-`Playing` pipeline — actually stops it,
    /// for the case a `CaptureHandle` is dropped bare (crash/panic/a
    /// disconnect path that never awaits `.stop()`). Constructing a full
    /// `CaptureHandle` here isn't practical (it needs a live
    /// `ScreenshareClient`/portal session), so this instead wraps a
    /// `videotestsrc`-based pipeline (per this module's other tests) in a
    /// minimal struct whose `Drop` impl is structurally identical to
    /// `CaptureHandle`'s, and checks — via a cloned `gst::Pipeline` handle
    /// (cheap: it's a ref-counted GObject wrapper, so cloning doesn't clone
    /// the underlying element graph) kept alive past the wrapper's scope —
    /// that the pipeline is `Null` after the wrapper drops without any
    /// explicit teardown call.
    #[test]
    fn drop_backstop_stops_a_playing_pipeline() {
        if gst::init().is_err() {
            eprintln!("skipping: gstreamer not available in this environment");
            return;
        }

        struct DropOnlyPipeline(gst::Pipeline);
        impl Drop for DropOnlyPipeline {
            fn drop(&mut self) {
                let _ = self.0.set_state(gst::State::Null);
            }
        }

        let element = gst::parse::launch("videotestsrc is-live=true ! fakesink").expect("pipeline should parse and link");
        let pipeline = element.downcast::<gst::Pipeline>().expect("top-level element should be a Pipeline");

        pipeline.set_state(gst::State::Playing).expect("pipeline should start reaching PLAYING");
        let (state_result, _current, _pending) = pipeline.state(gst::ClockTime::from_seconds(5));
        state_result.expect("pipeline should settle into PLAYING before the drop-backstop check");

        let pipeline_for_check = pipeline.clone();
        {
            let _wrapper = DropOnlyPipeline(pipeline);
            // `_wrapper` drops here with no `.stop()`-equivalent call ever
            // made — mirrors a bare-dropped `CaptureHandle`.
        }

        let (state_result, current, _pending) = pipeline_for_check.state(gst::ClockTime::from_seconds(5));
        state_result.expect("pipeline should have settled after Drop's set_state(Null) backstop");
        assert_eq!(
            current,
            gst::State::Null,
            "bare-dropping the handle should leave the pipeline Null, not still Playing"
        );
    }

    /// **The real capture path, end to end**: opens a genuine portal
    /// screencast session, builds this module's real pipeline against the
    /// resulting `pipewiresrc`, and brings a destination branch up on it —
    /// i.e. everything `start_sharing` does except the relay/announce half.
    ///
    /// `Why this needs to exist alongside the `videotestsrc` suite:` the whole
    /// unit suite can be green while real screen sharing is broken. It has
    /// been: the restructuring that made every destination a dynamic branch
    /// passed every test and then failed against the real portal, because a
    /// real source differs in ways `videotestsrc` cannot express (a live
    /// remote producer, damage-driven irregular delivery, full-screen-sized
    /// buffers, and caps this pipeline has to renegotiate rather than fix up
    /// front). This is the smallest test that would have caught it.
    ///
    /// The regression it actually caught is documented in full on
    /// [`isolate_source_from_branch_renegotiation`]: adding the first
    /// destination's branch to the live `tee` sent a `RECONFIGURE` upstream
    /// that killed the portal source dead. Measured here as 1 pass in 5 runs
    /// before the guard and 6 in 6 after it.
    ///
    /// `#[ignore]`d: it needs a real desktop session with a portal backend,
    /// and on a backend that prompts it needs a human to approve the dialog.
    /// Run with:
    /// `cargo test capture::tests::live_portal_capture_feeds_a_destination_branch -- --ignored --nocapture`
    #[cfg(unix)]
    #[tokio::test]
    #[ignore]
    async fn live_portal_capture_feeds_a_destination_branch() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        ensure_gstreamer_initialized().expect("gstreamer init");

        let portal = match open_portal_capture().await {
            Ok(portal) => portal,
            Err(e) => {
                eprintln!("skipping: no portal screencast session available here ({e:#})");
                return;
            }
        };
        let source = CaptureSource::Portal(portal);
        let fragment = source.launch_fragment(DEFAULT_FRAMERATE);
        eprintln!("[portal] source fragment: {fragment}");
        if let CaptureSource::Portal(p) = &source {
            eprintln!("[portal] node_id={} position={:?}", p.node_id, p.position);
        }

        let built = start_pipeline(&fragment, CaptureDomain::for_source(&source)).expect("real capture pipeline should start");
        let (width, height) = negotiated_size(&built.tee).unwrap_or((0, 0));
        eprintln!("[portal] negotiated size at the tee: {width}x{height}");

        // Diagnostics, not assertions — when this test fails it fails as
        // "no IDR within 5s" with nothing to distinguish "the source never
        // produced a frame" from "frames arrive but the branch can't
        // negotiate against them", and these two lines are what tell those
        // apart without a GST_DEBUG rerun.
        if let Some(caps) = built.tee.static_pad("sink").and_then(|p| p.current_caps()) {
            eprintln!("[portal] full caps at the tee: {caps}");
        }
        eprintln!(
            "[portal] raw frames off the tee: {:.1} fps",
            branch::tests::tap_tee_rate(&built.pipeline, &built.tee, Duration::from_millis(1500))
        );

        let settings = branch::EncodeSettings {
            width: width as u32,
            height: height as u32,
            framerate: DEFAULT_FRAMERATE,
            bitrate_kbps: DEFAULT_BITRATE_KBPS,
            backend: detect_encoder_backend(),
            tune: TuneMode::default(),
            quality_level: QualityLevel::default(),
            gop_millis: DEFAULT_GOP_MILLIS,
            codec: VideoCodec::default(),
        };
        let idr_started = Instant::now();
        let result = branch::add_branch_live(&built.pipeline, &built.tee, branch::BranchId(0), settings).await;
        eprintln!("[portal] add_branch_live returned after {:?} (ok={})", idr_started.elapsed(), result.is_ok());
        let (branch, _idr) = match result {
            Ok(v) => v,
            Err(e) => {
                let _ = built.pipeline.set_state(gst::State::Null);
                panic!("a destination branch must come up against a real portal capture: {e:#}");
            }
        };
        eprintln!("[portal] first IDR received; branch is live");

        // Keep it running long enough to prove it is not a one-frame fluke.
        // `SSS_LIVE_SECONDS` lengthens the soak (e.g. 60 for the idle-monitor
        // check: the branch must keep producing at its configured rate for the
        // whole time, not just emit the one proving IDR).
        let seconds: u64 = std::env::var("SSS_LIVE_SECONDS").ok().and_then(|v| v.parse().ok()).unwrap_or(3);
        let deadline = Instant::now() + Duration::from_secs(seconds);
        let mut samples = 0u32;
        let mut last_report = Instant::now();
        let mut since_report = 0u32;
        while Instant::now() < deadline {
            if branch.appsink.try_pull_sample(gst::ClockTime::from_mseconds(100)).is_some() {
                samples += 1;
                since_report += 1;
            }
            if last_report.elapsed() >= Duration::from_secs(5) {
                eprintln!("[portal] {:.1} encoded fps over the last 5s", since_report as f64 / 5.0);
                since_report = 0;
                last_report = Instant::now();
            }
        }
        eprintln!("[portal] {samples} encoded access units in {seconds}s");
        // Deliberately a loose floor, not a rate check: a genuinely static
        // desktop produces very little damage, so the honest guarantee here is
        // "frames keep coming after the first IDR", which is what the failure
        // this test exists for (zero, forever) violates. Measured on an
        // ordinarily-active desktop this lands around 90 (~30fps).
        assert!(
            samples as u64 >= seconds.max(3) * 5 / 3,
            "a real capture should keep producing encoded frames, got {samples} in {seconds}s"
        );

        let _ = branch::remove_branch(&built.pipeline, &built.tee, branch).await;
        built.pipeline.set_state(gst::State::Null).expect("pipeline should stop cleanly");
    }

    #[cfg(unix)]
    mod picker_cancel {
        use super::super::*;
        use ashpd::zbus;

        /// The exact error the real portal returned when the picker was
        /// SIGTERMed (captured from `live_portal_probe`).
        fn invalid_session_method_error() -> zbus::Error {
            let call = zbus::Message::method_call("/org/freedesktop/portal/desktop", "Start")
                .unwrap()
                .build(&())
                .unwrap();
            let reply = zbus::Message::error(&call.header(), "org.freedesktop.DBus.Error.AccessDenied")
                .unwrap()
                .build(&"Invalid session")
                .unwrap();
            zbus::Error::MethodError(
                "org.freedesktop.DBus.Error.AccessDenied".try_into().unwrap(),
                Some("Invalid session".to_string()),
                reply,
            )
        }

        #[test]
        fn the_real_dismissed_picker_error_is_a_cancel() {
            let e = ashpd::Error::Portal(ashpd::PortalError::ZBus(invalid_session_method_error()));
            assert!(is_portal_user_cancel(&e));
        }

        #[test]
        fn the_fdo_mapped_form_of_it_is_a_cancel_too() {
            let fdo = zbus::fdo::Error::AccessDenied("Invalid session".to_string());
            let e = ashpd::Error::Portal(ashpd::PortalError::ZBus(zbus::Error::FDO(Box::new(fdo))));
            assert!(is_portal_user_cancel(&e));
        }

        #[test]
        fn the_standard_portal_cancel_codes_are_cancels() {
            assert!(is_portal_user_cancel(&ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled)));
            assert!(is_portal_user_cancel(&ashpd::Error::Portal(ashpd::PortalError::Cancelled("x".into()))));
        }

        #[test]
        fn real_failures_are_not_cancels() {
            assert!(!is_portal_user_cancel(&ashpd::Error::Response(ashpd::desktop::ResponseError::Other)));
            assert!(!is_portal_user_cancel(&ashpd::Error::Portal(ashpd::PortalError::Failed("x".into()))));
            assert!(!is_portal_user_cancel(&ashpd::Error::Portal(ashpd::PortalError::NotAllowed("x".into()))));
            assert!(!is_portal_user_cancel(&ashpd::Error::NoResponse));
            // AccessDenied for some *other* reason is a real denial.
            let other = zbus::fdo::Error::AccessDenied("not on the allow-list".to_string());
            assert!(!is_portal_user_cancel(&ashpd::Error::Portal(ashpd::PortalError::ZBus(zbus::Error::FDO(
                Box::new(other)
            )))));
        }

        #[test]
        fn a_cancel_is_recognised_through_anyhow_context() {
            let e = anyhow::Error::new(PickerCancelled).context("starting capture");
            assert!(is_picker_cancelled(&e));
            assert!(!is_picker_cancelled(&anyhow!("boom")));
        }
    }

    /// **The idle-monitor acceptance test**, against the real portal and a real
    /// relay: share a monitor on which nothing is repainting, and prove a
    /// viewer gets a frame and keeps getting them.
    ///
    /// What it exercises: `capture::start_sharing` must not fail while the
    /// monitor is idle (the compositor delivers nothing until something on it
    /// changes — see [`branch::wait_for_source_frame`]), must come up the
    /// moment something changes, and must then hold a steady rate on
    /// `keepalive-time` alone.
    ///
    /// The "something changes" is a pointer movement onto the picked monitor
    /// (`ydotool`, after `E2E_NUDGE_AFTER_SECS`, default 7 — past both 5s IDR
    /// deadlines the old code burned), restored afterwards via `mmsg get
    /// cursorpos`. Set `E2E_NUDGE_AFTER_SECS=off` to skip it and watch the
    /// share wait. `E2E_NUDGE_X`/`E2E_NUDGE_Y` are the global coordinates to
    /// move onto (default: DP-1's centre on this machine).
    /// `SSS_LIVE_SECONDS` (default 60) is how long the viewer is observed.
    ///
    /// Run via the picker-driving script, never unattended: it opens a portal
    /// dialog, and needs `SSSHARE_SERVER_BIN` pointing at a relay binary.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "opens a real portal picker, moves the pointer, and spawns a real relay"]
    async fn real_portal_idle_monitor_share_reaches_a_viewer_and_stays_alive() {
        use crate::end_to_end_test::{connect_with_retry, pick_free_udp_port, spawn_relay_server};
        use crate::net::ClientEvent;
        use crate::protocol::RoomId;

        const STREAM_ID: u8 = 1;
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();

        let port = pick_free_udp_port().expect("port");
        let _server = spawn_relay_server(port).expect("relay");
        let join = crate::net::format_join_string(
            &format!("127.0.0.1:{port}"),
            &rand::random::<RoomId>(),
            &rand::random::<[u8; 32]>(),
        );
        let (sharer, _s, mut events_a) = connect_with_retry(&join, "sharer").await.expect("sharer joins");
        let (viewer, _s, mut events_b) = connect_with_retry(&join, "viewer").await.expect("viewer joins");
        let owner = sharer.conn_id();

        // The nudge: pointer onto the monitor, then back where it was.
        let nudge_after = std::env::var("E2E_NUDGE_AFTER_SECS").unwrap_or_else(|_| "7".into());
        let nudge = (nudge_after != "off").then(|| nudge_after.parse::<u64>().expect("E2E_NUDGE_AFTER_SECS"));
        let nudge_task = tokio::spawn(async move {
            let Some(after) = nudge else { return None };
            tokio::time::sleep(Duration::from_secs(after)).await;
            let sh = |cmd: &str| {
                let out = std::process::Command::new("sh").arg("-c").arg(cmd).output().unwrap();
                String::from_utf8_lossy(&out.stdout).trim().to_string()
            };
            let before: serde_json::Value = serde_json::from_str(&sh("mmsg get cursorpos")).expect("cursorpos");
            let x: i64 = std::env::var("E2E_NUDGE_X").ok().and_then(|v| v.parse().ok()).unwrap_or(2880);
            let y: i64 = std::env::var("E2E_NUDGE_Y").ok().and_then(|v| v.parse().ok()).unwrap_or(1620);
            // ydotool's absolute y is offset by the layout's -1080 on this machine.
            sh(&format!("ydotool mousemove --absolute -x {x} -y {}", y - 1080));
            let nudged_at = Instant::now();
            tokio::time::sleep(Duration::from_millis(400)).await;
            sh(&format!(
                "ydotool mousemove --absolute -x {} -y {}",
                before["x"].as_i64().unwrap(),
                before["y"].as_i64().unwrap() - 1080
            ));
            Some(nudged_at)
        });

        let begun = Instant::now();
        eprintln!("[idle] t=0 calling start_sharing (real portal)");
        let handle = match start_sharing(&sharer, STREAM_ID, DestKey(0), 8_000, 30).await {
            Ok(h) => h,
            Err(e) => panic!("sharing an idle monitor must not fail: {e:#}"),
        };
        let came_up = begun.elapsed();
        eprintln!("[idle] share came up after {came_up:?}");
        let nudged_at = nudge_task.await.expect("nudge task");
        if let Some(nudged_at) = nudged_at {
            eprintln!("[idle] pointer nudge was at t={:?}", nudged_at.duration_since(begun));
        }

        viewer.subscribe(owner, STREAM_ID).await.expect("viewer subscribe");
        let seconds: u64 = std::env::var("SSS_LIVE_SECONDS").ok().and_then(|v| v.parse().ok()).unwrap_or(60);
        let watch_start = Instant::now();
        let mut decoder = crate::decode::StreamDecoder::new(STREAM_ID).expect("decoder");
        let (mut frames, mut window_frames, mut decoded) = (0u32, 0u32, 0u32);
        let mut first_frame_at: Option<Duration> = None;
        let mut first_decoded_at: Option<Duration> = None;
        let mut window_start = Instant::now();
        let mut min_window_fps = f64::MAX;
        let deadline = tokio::time::sleep(Duration::from_secs(seconds));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => break,
                ev = events_a.recv() => match ev {
                    Some(ClientEvent::SubscriberCount { stream_id, count }) if stream_id == STREAM_ID => {
                        handle.notify_subscriber_count(DestKey(0), count);
                    }
                    Some(ClientEvent::KeyframeRequest { stream_id }) if stream_id == STREAM_ID => {
                        handle.notify_keyframe_request(DestKey(0));
                    }
                    Some(_) => {}
                    None => break,
                },
                ev = events_b.recv() => match ev {
                    Some(ClientEvent::MediaFrame(frame)) if frame.conn_id == owner && frame.stream_id == STREAM_ID => {
                        frames += 1;
                        window_frames += 1;
                        first_frame_at.get_or_insert(watch_start.elapsed());
                        // Decode only until the first picture: a debug-build
                        // 1080p decode + colour conversion per frame is slower
                        // than the stream and would make *this loop* the
                        // bottleneck, reporting a rate the network never had.
                        if first_decoded_at.is_none() {
                            decoder.feed(&frame);
                            if decoder.latest_frame().is_some() {
                                decoded += 1;
                                first_decoded_at = Some(watch_start.elapsed());
                            }
                        }
                    }
                    Some(_) => {}
                    None => break,
                },
            }
            if window_start.elapsed() >= Duration::from_secs(5) {
                let fps = window_frames as f64 / window_start.elapsed().as_secs_f64();
                eprintln!("[idle] t={:?} viewer media fps over the last 5s: {fps:.1}", watch_start.elapsed());
                // The first window includes the subscribe/keyframe round trip.
                if watch_start.elapsed() > Duration::from_secs(6) {
                    min_window_fps = min_window_fps.min(fps);
                }
                window_frames = 0;
                window_start = Instant::now();
            }
        }
        eprintln!(
            "[idle] viewer: {frames} media frames, {decoded} decoded; first frame {first_frame_at:?} and first \
             decoded frame {first_decoded_at:?} after subscribing; slowest 5s window {min_window_fps:.1} fps; \
             sharer encoder fps {}",
            handle.encoder_fps(DestKey(0))
        );
        handle.stop().await.expect("the share should stop cleanly");
        drop(viewer);

        assert!(first_decoded_at.is_some_and(|t| t < Duration::from_secs(5)), "viewer decoded nothing promptly: {first_decoded_at:?}");
        if seconds > 12 {
            assert!(min_window_fps >= 10.0, "the share did not stay alive on a static screen: {min_window_fps:.1} fps");
        }
    }

    /// Exercises the real xdg-desktop-portal `ScreenCast` flow end to end,
    /// including the interactive permission dialog — not runnable
    /// unattended/in CI, hence `#[ignore]`. Run manually with:
    /// `cargo test capture::tests::live_portal_probe -- --ignored --nocapture`
    /// and click "Share" in the dialog that appears; a `node_id` printed to
    /// stderr means the whole portal handshake (session creation, source
    /// selection, start, PipeWire remote fd) worked.
    #[cfg(unix)]
    #[tokio::test]
    #[ignore]
    async fn live_portal_probe() {
        match open_portal_capture().await {
            Ok(p) => eprintln!("portal succeeded: node_id={}", p.node_id),
            Err(e) => eprintln!("portal failed: {e:#}"),
        }
    }

    /// LIVE end to end for a rotated monitor: real portal -> encoder -> relay
    /// -> a viewer's native decoder. Writes the first picture the viewer
    /// decodes to `$SSS_DUMP_PPM` (binary PPM) so it can be compared with
    /// `grim -o <output>`. Needs a relay binary (`SSSHARE_SERVER_BIN`) and a
    /// human or script to drive the portal picker.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "opens a real portal picker and spawns a real relay"]
    async fn real_portal_viewer_frame_dump() {
        use crate::end_to_end_test::{connect_with_retry, pick_free_udp_port, spawn_relay_server};
        use crate::net::ClientEvent;
        use crate::protocol::RoomId;

        const STREAM_ID: u8 = 1;
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let port = pick_free_udp_port().expect("port");
        let _server = spawn_relay_server(port).expect("relay");
        let join = crate::net::format_join_string(
            &format!("127.0.0.1:{port}"),
            &rand::random::<RoomId>(),
            &rand::random::<[u8; 32]>(),
        );
        let (sharer, _s, mut events_a) = connect_with_retry(&join, "sharer").await.expect("sharer joins");
        let (viewer, _s, mut events_b) = connect_with_retry(&join, "viewer").await.expect("viewer joins");
        let owner = sharer.conn_id();
        let handle = start_sharing(&sharer, STREAM_ID, DestKey(0), 8_000, 30).await.expect("share starts");
        viewer.subscribe(owner, STREAM_ID).await.expect("viewer subscribe");

        let mut decoder = crate::decode::StreamDecoder::new(STREAM_ID).expect("decoder");
        let deadline = tokio::time::sleep(Duration::from_secs(20));
        tokio::pin!(deadline);
        let mut picture = None;
        while picture.is_none() {
            tokio::select! {
                _ = &mut deadline => break,
                ev = events_a.recv() => match ev {
                    Some(ClientEvent::SubscriberCount { stream_id, count }) if stream_id == STREAM_ID => {
                        handle.notify_subscriber_count(DestKey(0), count);
                    }
                    Some(ClientEvent::KeyframeRequest { stream_id }) if stream_id == STREAM_ID => {
                        handle.notify_keyframe_request(DestKey(0));
                    }
                    Some(_) => {}
                    None => break,
                },
                ev = events_b.recv() => match ev {
                    Some(ClientEvent::MediaFrame(frame)) if frame.conn_id == owner && frame.stream_id == STREAM_ID => {
                        decoder.feed(&frame);
                        picture = decoder.latest_frame();
                    }
                    Some(_) => {}
                    None => break,
                },
            }
        }
        handle.stop().await.expect("the share should stop cleanly");
        drop(viewer);
        let picture = picture.expect("the viewer decoded a picture");
        let [w, h] = picture.size;
        eprintln!("[viewer] decoded picture {w}x{h}");
        if let Ok(path) = std::env::var("SSS_DUMP_PPM") {
            let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
            for px in &picture.pixels {
                out.extend_from_slice(&[px.r(), px.g(), px.b()]);
            }
            std::fs::write(&path, out).expect("write ppm");
            eprintln!("[viewer] wrote {path}");
        }
    }

    /// After a reconnect the session hands the capture a *new* client for the
    /// rebuilt destination; the room-preview task must move over to it instead
    /// of failing forever on the dead connection
    /// ([`CaptureHandle::ensure_preview_task`]).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "spawns a real relay server (SSSHARE_SERVER_BIN)"]
    async fn preview_task_moves_to_the_new_client_after_a_reconnect() {
        use crate::end_to_end_test::{connect_with_retry, pick_free_udp_port, spawn_relay_server};
        use crate::protocol::RoomId;

        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let port = pick_free_udp_port().expect("port");
        let _server = spawn_relay_server(port).expect("relay");
        let join = crate::net::format_join_string(
            &format!("127.0.0.1:{port}"),
            &rand::random::<RoomId>(),
            &rand::random::<[u8; 32]>(),
        );
        let (first, _s, _e1) = connect_with_retry(&join, "sharer").await.expect("sharer joins");
        let mut handle = start_sharing_from_test_source(
            &first,
            1,
            DEFAULT_BITRATE_KBPS,
            DEFAULT_FRAMERATE,
            "videotestsrc is-live=true ! video/x-raw,width=320,height=180",
        )
        .await
        .expect("share starts");
        assert_eq!(handle.preview_client.as_ref().map(|c| c.conn_id()), Some(first.conn_id()));

        // Same client again (e.g. a second room on a live connection): untouched.
        let params = handle.destination_runtime(DestKey(0)).expect("runtime").lock().unwrap().params();
        let same = handle
            .spawn_add_destination(&first, 2, DestKey(1), params.clone())
            .await
            .expect("channel")
            .expect("destination");
        handle.register_destination(Some(&first), same);
        assert_eq!(handle.preview_client.as_ref().map(|c| c.conn_id()), Some(first.conn_id()));

        // The connection dies; a new client takes over.
        first.connection().close(0u32.into(), b"test drop");
        let (second, _s, _e2) = connect_with_retry(&join, "sharer").await.expect("sharer rejoins");
        assert_ne!(first.conn_id(), second.conn_id());
        let rebuilt = handle
            .spawn_add_destination(&second, 3, DestKey(2), params)
            .await
            .expect("channel")
            .expect("destination");
        handle.register_destination(Some(&second), rebuilt);
        assert_eq!(
            handle.preview_client.as_ref().map(|c| c.conn_id()),
            Some(second.conn_id()),
            "the preview task must be restarted on the new client"
        );
        assert!(handle.preview_handle.is_some());
        handle.stop().await.expect("stops");
    }

    // ----- orientation stage ([`orientation_fragment`]) -----

    /// An RGB picture as rows of pixels, for the orientation tests.
    type Pic = Vec<Vec<[u8; 3]>>;

    fn transpose(p: &Pic) -> Pic {
        (0..p[0].len()).map(|x| p.iter().map(|row| row[x]).collect()).collect()
    }
    fn flip_h(p: &Pic) -> Pic {
        p.iter().map(|row| row.iter().rev().copied().collect()).collect()
    }
    fn flip_v(p: &Pic) -> Pic {
        p.iter().rev().cloned().collect()
    }

    /// How an `image-orientation` tag value must change the picture to make it
    /// upright: the map [`orientation_fragment`]'s doc comment says this crate
    /// deliberately does not own. It lives here only to pin down what
    /// `video-direction=auto` does with each of the eight values `pipewiresrc`
    /// can send (one per `wl_output` transform). `rotate-N` turns the picture N
    /// degrees clockwise. `flip-rotate-N` is EXIF's mirrored orientations.
    fn expected_upright(tag: &str, p: &Pic) -> Pic {
        let cw = |p: &Pic| flip_h(&transpose(p));
        match tag {
            "rotate-0" => p.clone(),
            "rotate-90" => cw(p),
            "rotate-180" => flip_v(&flip_h(p)),
            "rotate-270" => flip_v(&transpose(p)),
            "flip-rotate-0" => flip_h(p),
            "flip-rotate-90" => flip_v(&flip_h(&transpose(p))),
            "flip-rotate-180" => flip_v(p),
            "flip-rotate-270" => transpose(p),
            other => panic!("unknown orientation tag {other}"),
        }
    }

    fn pull_rgb(sink: &gst_app::AppSink) -> Pic {
        pull_rgb_sample(&sink.try_pull_sample(gst::ClockTime::from_seconds(10)).expect("a preview frame"))
    }

    fn pull_rgb_sample(sample: &gst::Sample) -> Pic {
        let caps = sample.caps().expect("caps");
        let info = gst_video::VideoInfo::from_caps(caps).expect("video info");
        let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(sample.buffer().expect("buffer"), &info)
            .expect("map frame");
        let (w, h) = (frame.width() as usize, frame.height() as usize);
        let stride = frame.plane_stride()[0] as usize;
        let data = frame.plane_data(0).expect("plane");
        (0..h).map(|y| (0..w).map(|x| [data[y * stride + 3 * x], data[y * stride + 3 * x + 1], data[y * stride + 3 * x + 2]]).collect()).collect()
    }

    /// A 96x48 picture with no mirror or rotation symmetry (an "F" in the top
    /// left, a block bottom right, a dot top right), as a looping source
    /// fragment. A JPEG so no extra decoder crate is needed; shapes are
    /// multiples of 16 px so chroma subsampling cannot smear them.
    fn asymmetric_test_source() -> String {
        let (w, h) = (96u32, 48u32);
        let mut rgb = vec![0u8; (w * h * 3) as usize];
        let mut fill = |x0: u32, y0: u32, x1: u32, y1: u32, c: [u8; 3]| {
            for y in y0..y1 {
                for x in x0..x1 {
                    rgb[((y * w + x) * 3) as usize..][..3].copy_from_slice(&c);
                }
            }
        };
        fill(0, 0, 16, 48, [255, 0, 0]);
        fill(0, 0, 48, 16, [255, 0, 0]);
        fill(0, 16, 32, 32, [255, 0, 0]);
        fill(64, 32, 96, 48, [0, 255, 0]);
        fill(80, 0, 96, 16, [0, 0, 255]);
        let path = std::env::temp_dir().join(format!("sss-orientation-test-{}.jpg", std::process::id()));
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 100)
            .encode(&rgb, w, h, image::ExtendedColorType::Rgb8)
            .expect("encode jpeg");
        std::fs::write(&path, jpeg).expect("write jpeg");
        format!(
            // Forward slashes: in gst-launch syntax a backslash is an escape, which
            // mangled `C:\Users\...` into a path that does not exist on Windows.
            "filesrc location={} ! jpegdec ! imagefreeze num-buffers=30 ! video/x-raw,framerate=30/1",
            path.display().to_string().replace('\\', "/")
        )
    }

    /// Runs the capture pipeline over a test pattern carrying `tag` (what
    /// `pipewiresrc` sends for a rotated output) and returns the frame the
    /// preview branch sees, i.e. what every branch hanging off the `tee` gets.
    fn frame_through_orientation_stage(orientation: &str, tag: &str) -> Pic {
        let source = format!("{} ! taginject tags=image-orientation={tag}", asymmetric_test_source());
        let built = build_pipeline_with_orientation(&source, orientation).expect("pipeline builds");
        let elements_before = built.pipeline.children().len();
        built.pipeline.set_state(gst::State::Playing).expect("playing");
        let pic = pull_rgb(&built.preview_sink);
        let spliced = built.pipeline.children().len() - elements_before;
        built.pipeline.set_state(gst::State::Null).expect("null");
        assert_eq!(spliced, usize::from(tag != "rotate-0"), "{orientation}: stage spliced in iff the tag says rotated ({tag})");
        pic
    }

    fn mean_abs_diff(a: &Pic, b: &Pic) -> f64 {
        if a.len() != b.len() || a[0].len() != b[0].len() {
            return f64::MAX;
        }
        let mut sum = 0u64;
        for (ra, rb) in a.iter().zip(b) {
            for (pa, pb) in ra.iter().zip(rb) {
                for c in 0..3 {
                    sum += (pa[c] as i32 - pb[c] as i32).unsigned_abs() as u64;
                }
            }
        }
        sum as f64 / (a.len() * a[0].len() * 3) as f64
    }

    const ORIENTATION_TAGS: [&str; 8] = [
        "rotate-0",
        "rotate-90",
        "rotate-180",
        "rotate-270",
        "flip-rotate-0",
        "flip-rotate-90",
        "flip-rotate-180",
        "flip-rotate-270",
    ];

    /// The `image-orientation` tag `pipewiresrc` sends for a rotated output
    /// must come out upright for all eight transforms, with width and height
    /// swapped for the 90/270 family, through both implementations of the
    /// stage. `vapostproc` round-trips through a YUV format, so frames are
    /// compared by nearest match (smaller mean error than every other
    /// transform) instead of bit-exactly.
    fn assert_orientation_stage_uprights_every_transform(orientation: &str) {
        if gst::init().is_err() {
            eprintln!("skipping: GStreamer unavailable");
            return;
        }
        let first = orientation.split_whitespace().next().unwrap();
        if gst::ElementFactory::find(first).is_none() {
            eprintln!("skipping: {first} is not installed");
            return;
        }
        let reference = frame_through_orientation_stage(orientation, "rotate-0");
        assert_eq!((reference[0].len(), reference.len()), (96, 48), "rotate-0 must not change the size");
        let all: Vec<Pic> = ORIENTATION_TAGS.iter().map(|t| expected_upright(t, &reference)).collect();
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                assert!(mean_abs_diff(a, b) > 10.0, "the test pattern must tell the eight orientations apart");
            }
        }
        for (tag, expected) in ORIENTATION_TAGS.iter().zip(&all) {
            let got = frame_through_orientation_stage(orientation, tag);
            let (ew, eh) = (expected[0].len(), expected.len());
            assert_eq!((got[0].len(), got.len()), (ew, eh), "{orientation}: {tag} must {} width and height", if ew == 48 { "swap" } else { "keep" });
            let best = ORIENTATION_TAGS
                .iter()
                .zip(&all)
                .map(|(t, e)| (mean_abs_diff(&got, e), *t))
                .min_by(|a, b| a.0.partial_cmp(&b.0).unwrap())
                .unwrap();
            assert_eq!(best.1, *tag, "{orientation}: tag {tag} produced a picture that looks like {} (err {:.1})", best.1, best.0);
        }
    }

    #[test]
    fn videoflip_orientation_stage_uprights_every_transform() {
        assert_orientation_stage_uprights_every_transform(ORIENTATION_VIDEOFLIP);
    }

    #[test]
    fn vapostproc_orientation_stage_uprights_every_transform() {
        // Needs a working VA device, exactly like the stage's own selection.
        if detect_encoder_backend() != EncoderBackend::Vaapi {
            eprintln!("skipping: no VA device");
            return;
        }
        assert_orientation_stage_uprights_every_transform(ORIENTATION_VAPOSTPROC);
    }

    /// An un-rotated output (no tag at all, which is what a compositor with a
    /// normal transform produces) must pass through the stage untouched and
    /// keep its size.
    #[test]
    fn untagged_source_passes_through_the_orientation_stage_unchanged() {
        if gst::init().is_err() {
            return;
        }
        for orientation in [ORIENTATION_VIDEOFLIP, ORIENTATION_VAPOSTPROC] {
            if gst::ElementFactory::find(orientation.split_whitespace().next().unwrap()).is_none() {
                continue;
            }
            if orientation == ORIENTATION_VAPOSTPROC && detect_encoder_backend() != EncoderBackend::Vaapi {
                continue;
            }
            let built = build_pipeline_with_orientation(&asymmetric_test_source(), orientation).expect("pipeline builds");
            let elements_before = built.pipeline.children().len();
            built.pipeline.set_state(gst::State::Playing).expect("playing");
            let pic = pull_rgb(&built.preview_sink);
            // Nothing was spliced in: an un-rotated source pays nothing.
            assert_eq!(built.pipeline.children().len(), elements_before, "{orientation}: no stage without a rotation tag");
            built.pipeline.set_state(gst::State::Null).expect("null");
            let tagged = frame_through_orientation_stage(orientation, "rotate-0");
            assert_eq!((pic[0].len(), pic.len()), (96, 48));
            assert!(mean_abs_diff(&pic, &tagged) < 1.0, "{orientation}: untagged and rotate-0 must agree");
        }
    }

    /// LIVE: shares one monitor through the real portal and writes the frame
    /// the `tee` carries to `$SSS_DUMP_PPM` (a binary PPM), logging every
    /// orientation tag `pipewiresrc` sends. This is the check that a rotated
    /// output really arrives upright: compare the dump with `grim -o <output>`.
    /// Run: `SSS_DUMP_PPM=/path/frame.ppm cargo test
    /// capture::tests::live_portal_frame_dump -- --ignored --nocapture`.
    #[cfg(unix)]
    #[tokio::test]
    #[ignore]
    async fn live_portal_frame_dump() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        ensure_gstreamer_initialized().expect("gstreamer init");
        let source = CaptureSource::Portal(open_portal_capture().await.expect("portal session"));
        let fragment = source.launch_fragment(DEFAULT_FRAMERATE);
        // `SSS_ORIENT=identity|videoflip|vapostproc` swaps the stage for A/B
        // cost measurements on the same rotated output; default = production.
        let stage = match std::env::var("SSS_ORIENT").as_deref() {
            Ok("identity") => "identity",
            Ok("videoflip") => ORIENTATION_VIDEOFLIP,
            Ok("vapostproc") => ORIENTATION_VAPOSTPROC,
            _ => orientation_fragment(),
        };
        let built = build_pipeline_with_orientation(&fragment, stage).expect("capture pipeline builds");
        built.pipeline.set_state(gst::State::Playing).expect("playing");

        // Log every orientation tag that reaches the tee, and what the stage chose.
        if let Some(pad) = built.tee.static_pad("sink") {
            pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, |_, info| {
                if let Some(gst::PadProbeData::Event(ev)) = &info.data
                    && let gst::EventView::Tag(t) = ev.view()
                    && let Some(o) = t.tag().get::<gst::tags::ImageOrientation>()
                {
                    eprintln!("[dump] image-orientation tag at the tee: {}", o.get());
                }
                gst::PadProbeReturn::Ok
            });
        }
        let (w, h) = {
            let mut tries = 0;
            loop {
                if let Some(s) = negotiated_size(&built.tee) {
                    break s;
                }
                tries += 1;
                assert!(tries < 100, "no caps at the tee");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        eprintln!("[dump] tee size {w}x{h}; stage = {stage}");

        // Take the *last* frame within a couple of seconds so that a tag sent
        // with the first buffers has long since been applied.
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut pic = None;
        while Instant::now() < deadline {
            if let Some(s) = built.preview_sink.try_pull_sample(gst::ClockTime::from_mseconds(200)) {
                pic = Some(pull_rgb_sample(&s));
            }
        }
        let pic = pic.expect("a frame from the portal");
        let (ph, pw) = (pic.len(), pic[0].len());
        eprintln!("[dump] frame {pw}x{ph}");
        if let Ok(path) = std::env::var("SSS_DUMP_PPM") {
            let mut out = format!("P6\n{pw} {ph}\n255\n").into_bytes();
            for row in &pic {
                for px in row {
                    out.extend_from_slice(px);
                }
            }
            std::fs::write(&path, out).expect("write ppm");
            eprintln!("[dump] wrote {path}");
        }
        if let Ok(secs) = std::env::var("SSS_RATE_SECS") {
            let secs: u64 = secs.parse().unwrap_or(5);
            eprintln!(
                "[dump] raw frames off the tee with stage '{stage}': {:.1} fps",
                branch::tests::tap_tee_rate(&built.pipeline, &built.tee, Duration::from_secs(secs))
            );
        }
        built.pipeline.set_state(gst::State::Null).expect("null");
    }
}

/// Row 148: the no-video ladder, the encoder floor and the shape check.
#[cfg(test)]
mod resize_recovery_tests {
    use super::*;

    #[test]
    #[cfg(unix)]
    fn portal_source_types_offers_windows_only_when_asked() {
        assert_eq!(portal_source_types_for(false), SourceType::Monitor);
        assert_eq!(portal_source_types_for(true), SourceType::Monitor | SourceType::Window);
    }
    use destination::{SourceCaps, VideoParams};

    fn params(w: u32, h: u32) -> VideoParams {
        VideoParams {
            width: w,
            height: h,
            framerate: 30,
            bitrate_kbps: 4000,
            backend: EncoderBackend::Software,
            tune: TuneMode::default(),
            quality_level: QualityLevel::default(),
            gop_millis: DEFAULT_GOP_MILLIS,
            codec: VideoCodec::default(),
        }
    }

    #[test]
    fn the_watchdog_climbs_one_step_per_silence_and_never_starts_over_on_one_frame() {
        let t0 = Instant::now();
        let mut dog = Watchdog::new(t0);
        assert_eq!(dog.due(t0 + WATCHDOG_AFTER - Duration::from_secs(1), true), None);
        assert_eq!(dog.due(t0 + WATCHDOG_AFTER, true), Some(0), "rebuild first");
        // the rebuilt branch emits one IDR and goes quiet again: that must not reset the ladder
        dog.fed(t0 + WATCHDOG_AFTER + Duration::from_millis(500));
        let t1 = t0 + WATCHDOG_AFTER * 2 + Duration::from_millis(500);
        assert_eq!(dog.due(t1, true), Some(1), "then restart the capture");
        assert_eq!(dog.due(t1 + WATCHDOG_AFTER, true), Some(2), "then a visible failure");
        assert_eq!(dog.due(t1 + WATCHDOG_AFTER * 2, true), Some(3), "and it keeps counting past the end");
    }

    #[test]
    fn the_watchdog_starts_over_only_after_sustained_frames() {
        let t0 = Instant::now();
        let mut dog = Watchdog::new(t0);
        assert_eq!(dog.due(t0 + WATCHDOG_AFTER, true), Some(0));
        let mut t = t0 + WATCHDOG_AFTER;
        while t < t0 + WATCHDOG_AFTER + WATCHDOG_HEALTHY + Duration::from_secs(1) {
            t += Duration::from_millis(33);
            dog.fed(t);
        }
        assert_eq!(dog.due(t + WATCHDOG_AFTER, true), Some(0), "healthy for long enough: the ladder is reset");
    }

    #[test]
    fn the_watchdog_skips_the_rebuild_when_there_is_no_branch_to_rebuild() {
        let t0 = Instant::now();
        let mut dog = Watchdog::new(t0);
        assert_eq!(dog.due(t0 + WATCHDOG_AFTER, false), Some(1), "a swap that never ends goes straight to a capture restart");
    }

    #[test]
    fn an_idle_destination_does_not_run_the_clock() {
        let t0 = Instant::now();
        let mut dog = Watchdog::new(t0);
        dog.idle(t0 + WATCHDOG_AFTER * 3);
        assert_eq!(dog.due(t0 + WATCHDOG_AFTER * 3 + Duration::from_secs(1), true), None);
    }

    #[test]
    fn a_tiny_source_is_encoded_at_the_encoders_floor_not_at_its_own_size() {
        let source = SourceCaps { width: 80, height: 60, framerate: 30 };
        let out = destination::clamp_to_source(params(80, 60), source);
        assert_eq!((out.width, out.height), (MIN_ENCODE_DIM, MIN_ENCODE_DIM));
        let source = SourceCaps { width: 1920, height: 100, framerate: 30 };
        let out = destination::clamp_to_source(params(1920, 100), source);
        assert_eq!((out.width, out.height), (1920, MIN_ENCODE_DIM), "only the short axis is raised");
        let source = SourceCaps { width: 1920, height: 1080, framerate: 30 };
        assert_eq!(destination::clamp_to_source(params(3840, 2160), source).width, 1920, "never upscale above the floor");
    }

    #[test]
    fn in_shape_follows_the_aspect_and_the_floor() {
        let wide = SourceCaps { width: 1600, height: 900, framerate: 30 };
        assert!(destination::in_shape(params(1600, 900), wide));
        assert!(destination::in_shape(params(800, 450), wide));
        assert!(!destination::in_shape(params(1280, 720), SourceCaps { width: 900, height: 1000, framerate: 30 }));
        let tiny = SourceCaps { width: 60, height: 50, framerate: 30 };
        assert!(destination::in_shape(params(MIN_ENCODE_DIM, MIN_ENCODE_DIM), tiny), "the floored size is the right shape for a tiny source");
        assert!(destination::in_shape(params(0, 0), wide), "a destination that follows the source is always in shape");
    }
}
