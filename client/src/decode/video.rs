//! The video decode pipeline thread: codec detection, VA-first pipeline
//! construction with software fallback, and the feed loop.
//!
//! See `decode.rs`'s module docs for the big picture; this file is the
//! mechanism.
//!
//! # Pipelines
//!
//! ```text
//! HW:  appsrc ! <h264|h265|av1>parse ! va<h264|h265|av1>dec ! video/x-raw,format=NV12 ! appsink
//! SW:  appsrc ! <h264|h265|av1>parse ! <avdec_h264|avdec_h265|av1dec> ! videoconvert ! video/x-raw,format=NV12 ! appsink
//! ```
//!
//! `Why the caps filter says plain `video/x-raw,format=NV12`:` the VA
//! decoders' src pads offer `video/x-raw(memory:VAMemory)`, `(memory:DMABuf)`
//! and plain system-memory `video/x-raw`. A filter without a memory feature
//! only matches the last one, so negotiation lands on system-memory NV12 (the
//! GPU-uploadable layout the renderer wants) and the VA decoder does the
//! surface download itself. Whether the VA element is really the one running
//! is observable: [`DecoderInfo`] reports the active factory name, and the
//! decoder logs it at `info` on every (re)build.
//!
//! # Hardware first, software on failure
//!
//! For each codec the VA decoder is tried first. It is demoted to software
//! (and remembered, so a later switch back to the same codec does not retry)
//! when
//!
//! * the element can't be created or linked (no VA device, no VA support for
//!   the codec/profile), or the pipeline refuses to start;
//! * the pipeline posts a bus `Error` while the HW decoder is active; or
//! * (probation) it produced no frame within [`HW_PROBATION`] of being fed its
//!   first keyframe.
//!
//! During probation every access unit pushed is also kept so the software
//! pipeline can be replayed from the keyframe on and the picture appears
//! immediately. A failure *after* probation can't be replayed (frames since
//! the failure are gone), so the software pipeline starts at the next
//! keyframe instead.
//!
//! # Codec detection and switching
//!
//! No codec is assumed. Access units are dropped until a *keyframe-flagged*
//! one sniffs as a known codec ([`codec::sniff`]); then the pipeline for that
//! codec is built. On any later keyframe the sniff is repeated, and if the
//! codec changed (the sender edited a destination to a different codec) the
//! pipeline is torn down and rebuilt for the new one. Delta frames are never
//! sniffed — their codec can't be told reliably and costs time at 240 fps.

use std::collections::{HashSet, VecDeque};
use std::sync::mpsc as std_mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use gstreamer::prelude::*;
use gstreamer::{Bus, Buffer, BufferFlags, Caps, ClockTime, Element, ElementFactory, MessageView, Pipeline, State};
use gstreamer_app::{AppSink, AppSinkCallbacks, AppSrc};
use gstreamer_video::{VideoFrame, VideoInfo};

use super::codec::{self, VideoCodec};
use super::frame::{DecodedFrame, DecoderInfo, Shared};
use super::playout::{Limits, Playout};

/// Message sent from `feed()`/`Drop` to the pipeline-owning thread.
pub(super) enum PipelineMsg {
    AccessUnit { arrived: Instant, pts_us: u64, keyframe: bool, data: Vec<u8> },
    /// Viewer recovery (L2, `decode/recovery.rs`): drop everything queued, rebuild the
    /// pipeline of the current codec and drop deltas until the next keyframe.
    Reset,
    Shutdown,
}

/// How many access units may sit in `appsrc`'s own queue (not yet pushed into
/// the parser) before the pipeline thread stops pushing and holds further ones
/// in its own backlog.
///
/// `Why the backlog is ours and not a leaky `queue`/`appsrc`:` the old design
/// (a leaky-downstream `queue` in front of the parser) fixed the "big FPS jump
/// freezes the viewer" bug (a *blocking* queue made `push_buffer` stall and
/// replay seconds of stale input) by dropping the *oldest* queued access unit
/// when full. But it can't tell a keyframe from a delta frame, and the oldest
/// entry is very often the keyframe that a freshly built pipeline is about to
/// start from: while a VA decoder initialises (tens of ms, i.e. ~20 access
/// units at 240 fps) the keyframe was the first thing the leak threw away,
/// leaving the stream undecodable until the next GOP (measured: 15 of 30
/// frames decoded in the unit tests, 0 of 30 for HEVC). Holding the backlog in
/// our own deque lets [`trim_backlog`] drop *intelligently* (jump to the newest
/// keyframe) and keeps `appsrc` shallow so nothing is hidden inside it.
///
/// 3 = one buffer being decoded + two ready, enough to keep a 500 fps decoder
/// fed without adding noticeable latency.
const APPSRC_MAX_QUEUED: u64 = 3;

/// Upper bound on access units held in the pipeline thread's backlog (about
/// 270 ms at 240 fps). Beyond it [`trim_backlog`] drops. Together with the
/// ingest channel (`VIDEO_INGEST_CHANNEL_CAPACITY`) this bounds how stale the
/// decoder can be.
const BACKLOG_MAX_AUS: usize = 64;

type Au = (u64, bool, Vec<u8>);

/// Keep a backlog under `cap`: first jump forward to the newest keyframe in it
/// (a keyframe resets decoder state, so everything older is irrelevant and the
/// picture stays clean); if that is not enough, drop the oldest access units,
/// sparing a keyframe at the very front. Returns how many were dropped.
///
/// A burst after pipeline start-up (keyframe at the front, 20-30 deltas
/// behind it) is *not* touched while under `cap`.
fn trim_backlog(backlog: &mut VecDeque<Au>, cap: usize) -> usize {
    if backlog.len() <= cap {
        return 0;
    }
    let before = backlog.len();
    if let Some(k) = backlog.iter().rposition(|(_, keyframe, _)| *keyframe) {
        backlog.drain(..k);
    }
    if backlog.len() > cap {
        let excess = backlog.len() - cap;
        let start = usize::from(backlog.front().is_some_and(|(_, keyframe, _)| *keyframe));
        backlog.drain(start..start + excess);
    }
    before - backlog.len()
}

/// Stream time (sender PTS span) that must be waiting in the backlog before the decoder counts as
/// *behind* (task #133).
const BEHIND_START: Duration = Duration::from_millis(250);
/// The episode ends once the backlog holds no more than this.
const BEHIND_END: Duration = Duration::from_millis(40);
/// A larger span is a PTS discontinuity (sharer restart, codec switch), not lag.
const BEHIND_IMPLAUSIBLE: Duration = Duration::from_secs(10);
/// Shorter episodes are not reported: a decoder warming up at 240 fps briefly holds a quarter
/// second (seen in the rig), which nobody notices as slow motion.
const BEHIND_MIN: Duration = Duration::from_millis(500);
/// An episode still running after this long is reported without waiting for its end.
const BEHIND_LONG: Duration = Duration::from_secs(5);
/// At most one report per this long; episodes in between are folded into the next one.
const BEHIND_REPORT_INTERVAL: Duration = Duration::from_secs(30);

/// What one "decoder fell behind" log line says (task #133).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct LagSummary {
    /// Episodes that ended since the last report.
    pub episodes: u32,
    /// The longest of them.
    pub longest: Duration,
    /// Most stream time that was waiting in the backlog (how late the picture was).
    pub max_lag: Duration,
    /// Access units `trim_backlog` dropped during them.
    pub dropped: u64,
    /// How long the episode still running at report time has lasted (only past [`BEHIND_LONG`]).
    pub ongoing: Option<Duration>,
}

#[derive(Debug, Clone, Copy)]
struct LagEpisode {
    since: Instant,
    max_lag: Duration,
    dropped: u64,
    reported_ongoing: bool,
}

/// Notices when the decoder output falls behind the stream and says so in the log (task #133).
///
/// `Why:` the native viewer shows each frame the moment it is decoded (no playout pacing), so a
/// decoder slower than the stream does not drop frames, it queues them: the picture lags more and
/// more (slow motion, up to [`BACKLOG_MAX_AUS`]) and then plays the queue out at decoder speed when
/// it catches up (fast-forward). The user reported exactly that ("the share keeps going faster and
/// slower", 2026-11-03), and nothing in the log showed it: the only trace was a `debug!` on a
/// trim. Why the decoder slowed down there is still open (`features/video/decode-and-display.md` "Decoder
/// falling behind"); this line is what the next report needs. Pure (`now` injected) so the rules
/// are unit-tested without sleeping.
#[derive(Debug, Default)]
pub(super) struct LagWatch {
    episode: Option<LagEpisode>,
    pending: LagSummary,
    last_report: Option<Instant>,
}

impl LagWatch {
    /// One look at the backlog: `lag` is the stream time waiting in it, `dropped` what
    /// `trim_backlog` dropped this round. Returns a summary when one is due.
    pub(super) fn observe(&mut self, now: Instant, lag: Duration, dropped: u64) -> Option<LagSummary> {
        let lag = if lag > BEHIND_IMPLAUSIBLE { Duration::ZERO } else { lag };
        match &mut self.episode {
            None => {
                // A trim is proof of falling behind even when the capped backlog spans less than
                // BEHIND_START (64 access units are 180 ms at 360 fps).
                if lag >= BEHIND_START || dropped > 0 {
                    self.episode = Some(LagEpisode { since: now, max_lag: lag, dropped, reported_ongoing: false });
                }
            }
            Some(ep) => {
                ep.max_lag = ep.max_lag.max(lag);
                ep.dropped += dropped;
                if lag <= BEHIND_END {
                    let lasted = now.saturating_duration_since(ep.since);
                    // Dropped access units always count: a decoder that never keeps up has its
                    // episodes cut short by every jump to a keyframe (rig, software AV1 at 240 fps).
                    if lasted >= BEHIND_MIN || ep.dropped > 0 || ep.reported_ongoing {
                        let p = &mut self.pending;
                        p.episodes += 1;
                        p.longest = p.longest.max(lasted);
                        p.max_lag = p.max_lag.max(ep.max_lag);
                        p.dropped += ep.dropped;
                    }
                    self.episode = None;
                }
            }
        }
        let long = self
            .episode
            .filter(|ep| !ep.reported_ongoing && now.saturating_duration_since(ep.since) >= BEHIND_LONG);
        let due = self.last_report.is_none_or(|t| now.saturating_duration_since(t) >= BEHIND_REPORT_INTERVAL);
        if !due || (self.pending.episodes == 0 && long.is_none()) {
            return None;
        }
        let mut summary = std::mem::take(&mut self.pending);
        if let (Some(ep), Some(cur)) = (long, self.episode.as_mut()) {
            summary.ongoing = Some(now.saturating_duration_since(ep.since));
            summary.max_lag = summary.max_lag.max(ep.max_lag);
            cur.reported_ongoing = true;
        }
        self.last_report = Some(now);
        Some(summary)
    }
}

/// Stream time waiting in the backlog: newest minus oldest PTS.
fn backlog_lag(backlog: &VecDeque<Au>) -> Duration {
    match (backlog.front(), backlog.back()) {
        (Some(front), Some(back)) => Duration::from_micros(back.0.saturating_sub(front.0)),
        _ => Duration::ZERO,
    }
}

/// How long a hardware decoder may take to emit its first frame, measured from
/// the first keyframe being pushed, before it is declared broken and replaced
/// by software. VA decoders emit within tens of milliseconds when they work.
const HW_PROBATION: Duration = Duration::from_millis(2000);

/// Upper bound on access units kept for replay during probation (2 s at
/// 240 fps is 480; round up).
const REPLAY_MAX_AUS: usize = 600;

/// Which implementation runs a codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Backend {
    Hardware,
    Software,
}

/// Element factory names for one codec, per backend.
struct Chain {
    appsrc_caps: Caps,
    parse: &'static str,
    hw_decoder: &'static str,
    sw_decoder: &'static str,
}

/// The hardware decoder factory for this platform: VA on Linux and other
/// Unixes, Direct3D 11 (`d3d11*dec`, gst-plugins-bad's `d3d11` plugin) on
/// Windows. Both are tried first and demoted to the software decoder by the
/// same probation logic, so a machine without a usable GPU decoder (a VM with
/// only a basic display adapter, say) still plays everything through libav.
///
/// Why D3D11 and not D3D12 (`d3d12h264dec`): the D3D11 decoders have shipped
/// in every GStreamer 1.2x Windows build and work on every vendor's driver;
/// the D3D12 ones are newer and need a D3D12 video-decode capable adapter.
const fn hw(va: &'static str, d3d11: &'static str) -> &'static str {
    if cfg!(windows) { d3d11 } else { va }
}

fn chain(codec: VideoCodec) -> Chain {
    let annex_b = |media: &str| {
        Caps::builder(media)
            .field("stream-format", "byte-stream")
            .field("alignment", "au")
            .build()
    };
    match codec {
        VideoCodec::H264 => Chain {
            appsrc_caps: annex_b("video/x-h264"),
            parse: "h264parse",
            hw_decoder: hw("vah264dec", "d3d11h264dec"),
            sw_decoder: "avdec_h264",
        },
        VideoCodec::H265 => Chain {
            appsrc_caps: annex_b("video/x-h265"),
            parse: "h265parse",
            hw_decoder: hw("vah265dec", "d3d11h265dec"),
            sw_decoder: "avdec_h265",
        },
        VideoCodec::Av1 => Chain {
            appsrc_caps: Caps::builder("video/x-av1")
                .field("stream-format", "obu-stream")
                .field("alignment", "tu")
                .build(),
            parse: "av1parse",
            hw_decoder: hw("vaav1dec", "d3d11av1dec"),
            // Linux: libaom, wrapped by gst-plugins-bad's `av1`. (No dav1d on
            // that machine; if `dav1ddec` is ever present it is the faster
            // choice.) Windows: the official GStreamer MSVC build ships dav1d
            // (`dav1ddec`, gst-plugins-rs) but not the libaom wrapper `av1dec`
            // (checked with gst-inspect on 1.26.9), so dav1d is the only
            // software AV1 decoder there.
            sw_decoder: if cfg!(windows) { "dav1ddec" } else { "av1dec" },
        },
    }
}

/// Where a pipeline runs.
enum Runner {
    /// In this process.
    Local { pipeline: Pipeline, appsrc: AppSrc, bus: Bus },
    /// A VA decoder in a helper process (row 229, `decode/helper.rs`): a driver `abort()` kills only it.
    #[cfg(target_os = "linux")]
    Helper(super::helper::DecodeHelper),
}

/// Why a pipeline failed, from its bus or its helper process.
pub(super) struct Failure {
    pub text: String,
    /// The helper process was killed by a signal (a driver abort): remembered for the session.
    pub crashed: bool,
    /// The helper process could not start at all: the same decoder is rebuilt in this process.
    pub unusable: bool,
}

/// A built, running pipeline for one codec on one backend.
struct Active {
    runner: Runner,
    codec: VideoCodec,
    backend: Backend,
    decoder_name: &'static str,
    built_at: Instant,
    /// `Shared::decoded_total` when this pipeline started, to tell whether
    /// *it* has produced anything yet.
    decoded_at_build: u64,
    /// Access units pushed since the first keyframe while the HW decoder is
    /// still on probation; `None` once it has proven itself (or for software).
    replay: Option<Vec<(u64, bool, Vec<u8>)>>,
    /// For the log lines only.
    stream: u64,
}

impl Active {
    /// Access units sitting in `appsrc`'s queue, not yet pushed downstream.
    fn queued(&self) -> u64 {
        match &self.runner {
            // The typed getter is behind gstreamer-app's `v1_20` feature; the
            // property itself exists on every GStreamer >= 1.20.
            Runner::Local { appsrc, .. } if appsrc.has_property("current-level-buffers") => appsrc.property::<u64>("current-level-buffers"),
            Runner::Local { .. } => 0,
            #[cfg(target_os = "linux")]
            Runner::Helper(h) => h.queued(),
        }
    }

    fn push(&self, pts_us: u64, keyframe: bool, data: Vec<u8>) {
        let appsrc = match &self.runner {
            Runner::Local { appsrc, .. } => appsrc,
            #[cfg(target_os = "linux")]
            Runner::Helper(h) => return h.push(pts_us, keyframe, data),
        };
        let mut buffer = Buffer::from_slice(data);
        if let Some(b) = buffer.get_mut() {
            b.set_pts(ClockTime::from_useconds(pts_us));
            if !keyframe {
                b.set_flags(BufferFlags::DELTA_UNIT);
            }
        }
        // A push failure (flushing during teardown, a decoder choking on a
        // corrupt access unit) is the "glitch and continue" case.
        if let Err(e) = appsrc.push_buffer(buffer) {
            tracing::debug!("appsrc rejected an access unit: {e:?}");
        }
    }

    /// A pipeline error (bus `Error`) or the helper's death, if one happened.
    fn failure(&self) -> Option<Failure> {
        match &self.runner {
            Runner::Local { bus, .. } => {
                let mut failure: Option<Failure> = None;
                while let Some(msg) = bus.pop() {
                    match msg.view() {
                        MessageView::Error(e) => {
                            let text = format!("{} ({:?})", e.error(), e.debug());
                            // `text` (with the debug string) can carry paths: it feeds the failure, the log gets the message only.
                            tracing::warn!("decode pipeline error from {:?}: {}", e.src().map(|s| s.path_string()), e.error());
                            failure.get_or_insert(Failure { text, crashed: false, unusable: false });
                        }
                        MessageView::Warning(w) => {
                            tracing::warn!("decode pipeline warning from {:?}: {}", w.src().map(|s| s.path_string()), w.error());
                        }
                        _ => {}
                    }
                }
                failure
            }
            #[cfg(target_os = "linux")]
            Runner::Helper(h) => h.failure(),
        }
    }

    // Off Linux there is no helper, so the pattern is irrefutable there.
    #[cfg_attr(not(target_os = "linux"), allow(irrefutable_let_patterns))]
    fn end_of_stream(&self) {
        if let Runner::Local { appsrc, .. } = &self.runner {
            let _ = appsrc.end_of_stream();
        }
    }
}

impl Drop for Active {
    #[cfg_attr(not(target_os = "linux"), allow(irrefutable_let_patterns))]
    fn drop(&mut self) {
        tracing::info!(
            "stream {}: {} decoder pipeline ({}, {}) being torn down",
            self.stream,
            self.codec.name(),
            self.decoder_name,
            if self.backend == Backend::Hardware { "hardware" } else { "software" }
        );
        if let Runner::Local { pipeline, .. } = &self.runner {
            let _ = pipeline.set_state(State::Null);
        }
        // A helper is stopped by its own drop.
    }
}

/// VA decoders whose helper process *crashed* (died of a signal) this session, one bit per codec (row 229).
/// Every later pipeline of that codec, on any stream, uses software. `Why session-only:` the same reasoning as
/// the encoders' `capture::VA_CRASHED_CODECS` (a hang depends on driver, kernel and load; a saved flag would
/// outlive a driver fix).
static VA_DECODER_CRASHED: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

fn codec_bit(codec: VideoCodec) -> u8 {
    match codec {
        VideoCodec::H264 => 1,
        VideoCodec::H265 => 2,
        VideoCodec::Av1 => 4,
    }
}

/// Records a crashed VA decoder; `true` if it is the first crash of that codec this session.
pub(super) fn note_decoder_crash(codec: VideoCodec) -> bool {
    VA_DECODER_CRASHED.fetch_or(codec_bit(codec), std::sync::atomic::Ordering::Relaxed) & codec_bit(codec) == 0
}

/// Whether the VA decoder for `codec` crashed this session.
pub(super) fn decoder_crashed(codec: VideoCodec) -> bool {
    VA_DECODER_CRASHED.load(std::sync::atomic::Ordering::Relaxed) & codec_bit(codec) != 0
}

/// Fault injection for tests (`SSS_DEC_HELPER_FAULT=<h264|h265|av1|any>:<frames>`): the *hardware* decoder of
/// that codec calls `abort()` after that many decoded frames, the way Mesa's VA driver does after a VCN ring
/// reset. In a helper that kills the helper; with the helper off (`SSS_DEC_HELPER=0`) it kills the app, which
/// is the behaviour before row 229.
pub(super) fn fault_after(codec: VideoCodec) -> Option<u64> {
    let spec = std::env::var("SSS_DEC_HELPER_FAULT").ok()?;
    let (which, frames) = spec.split_once(':')?;
    let hit = match which {
        "any" => true,
        "h264" => codec == VideoCodec::H264,
        "h265" => codec == VideoCodec::H265,
        "av1" => codec == VideoCodec::Av1,
        _ => false,
    };
    hit.then(|| frames.parse().ok()).flatten()
}

/// Caches the `VideoInfo` of the decoder's output caps (re-parsed only when the caps change).
#[derive(Default)]
pub(super) struct OutputInfo {
    cached: Option<(Caps, VideoInfo)>,
}

impl OutputInfo {
    pub(super) fn get(&mut self, codec: VideoCodec, caps: &gstreamer::CapsRef) -> Option<&VideoInfo> {
        if !self.cached.as_ref().is_some_and(|(c, _)| c.as_ref() == caps) {
            match VideoInfo::from_caps(caps) {
                Ok(info) => {
                    tracing::info!("{} decoder output is {}x{} {:?}", codec.name(), info.width(), info.height(), info.format());
                    self.cached = Some((caps.to_owned(), info));
                }
                Err(e) => {
                    tracing::warn!("decoded sample had unusable caps {caps}: {e}");
                    return None;
                }
            }
        }
        self.cached.as_ref().map(|(_, info)| info)
    }
}

/// Publishes one decoded NV12 buffer (from an in-process appsink or a decoder helper) into `shared`.
pub(super) fn publish_decoded(shared: &Shared, codec: VideoCodec, info: &VideoInfo, buffer: Buffer) {
    let pts_us = buffer.pts().map(|p| p.useconds());
    if let Some(pts) = pts_us {
        shared.note_decoded(pts);
    }
    let mapped = match VideoFrame::from_buffer_readable(buffer, info) {
        Ok(f) => f,
        Err(_) => {
            tracing::warn!("failed to map decoded video buffer readable; dropping frame");
            return;
        }
    };
    match DecodedFrame::new(mapped, info, pts_us, shared.next_seq(), codec, shared.display_hint()) {
        Ok(frame) => shared.publish(frame),
        Err(why) => tracing::warn!("dropping decoded frame: {why}"),
    }
}

/// Build and start the pipeline for `codec` on `backend`. Frames leaving it
/// are published into `shared`.
fn build(codec: VideoCodec, backend: Backend, shared: &Arc<Shared>) -> Result<Active> {
    let spec = chain(codec);
    let decoder_name = match backend {
        Backend::Hardware => spec.hw_decoder,
        Backend::Software => spec.sw_decoder,
    };

    // A VA decoder runs in a helper process (row 229) unless that is switched off or cannot start; then it
    // runs here, as before.
    #[cfg(target_os = "linux")]
    if backend == Backend::Hardware && super::helper::enabled() {
        if ElementFactory::find(decoder_name).is_none() {
            return Err(anyhow!("GStreamer element `{decoder_name}` is unavailable"));
        }
        let config = super::helper::Config {
            codec: codec.name().to_string(),
            appsrc_caps: spec.appsrc_caps.to_string(),
            parse: spec.parse.to_string(),
            decoder: decoder_name.to_string(),
            stream: shared.timing_stream(),
            fault_after: None, // filled by `spawn`
        };
        let decoded_at_build = shared.decoded_total();
        match super::helper::DecodeHelper::spawn(config, codec, shared.clone()) {
            Ok(helper) => {
                return Ok(Active {
                    runner: Runner::Helper(helper),
                    codec,
                    backend,
                    decoder_name,
                    built_at: Instant::now(),
                    decoded_at_build,
                    replay: Some(Vec::new()),
                    stream: shared.timing_stream(),
                });
            }
            Err(e) => tracing::warn!("{} decoder helper could not start, decoding in the app process: {e:#}", codec.name()),
        }
    }

    let make = |factory: &str| -> Result<Element> {
        ElementFactory::make(factory)
            .build()
            .with_context(|| format!("GStreamer element `{factory}` is unavailable"))
    };

    let pipeline = Pipeline::new();
    let appsrc = make("appsrc")?
        .dynamic_cast::<AppSrc>()
        .map_err(|_| anyhow!("appsrc element was not an AppSrc"))?;
    appsrc.set_caps(Some(&spec.appsrc_caps));
    appsrc.set_is_live(true);
    appsrc.set_format(gstreamer::Format::Time);
    // Unbounded and non-blocking: the pipeline thread keeps this queue shallow
    // itself (see APPSRC_MAX_QUEUED), and the default 200 kB `max-bytes` would
    // be smaller than one 1080p keyframe.
    appsrc.set_property("max-bytes", 0u64);

    let parse = make(spec.parse)?;
    let decoder = make(decoder_name)?;
    // Corrupt input (a dropped fragment upstream) must degrade, not abort.
    if decoder.has_property("max-errors") {
        decoder.set_property("max-errors", -1i32);
    }

    let nv12 = ElementFactory::make("capsfilter")
        .property("caps", Caps::builder("video/x-raw").field("format", "NV12").build())
        .build()
        .context("capsfilter element unavailable")?;

    let appsink = make("appsink")?
        .dynamic_cast::<AppSink>()
        .map_err(|_| anyhow!("appsink element was not an AppSink"))?;
    // Never wait for a clock (low latency over smoothness: pacing happens at
    // present time), keep at most the newest frame, and don't let the sink pin
    // an extra "last sample" buffer.
    appsink.set_property("sync", false);
    appsink.set_property("max-buffers", 1u32);
    appsink.set_property("drop", true);
    appsink.set_property("enable-last-sample", false);

    let mut chain_elements: Vec<Element> = vec![appsrc.clone().upcast(), parse, decoder];
    if backend == Backend::Software {
        // libav/libaom emit I420; one videoconvert makes NV12.
        chain_elements.push(make("videoconvert")?);
    }
    chain_elements.push(nv12);
    chain_elements.push(appsink.clone().upcast());

    pipeline
        .add_many(&chain_elements)
        .context("failed to add elements to pipeline")?;
    Element::link_many(&chain_elements).context("failed to link decode chain (caps did not negotiate)")?;

    // Decoded-frame counter at the decoder's output boundary: counts every
    // buffer arriving at the sink, whether or not anything consumes it.
    let sink_pad = appsink.static_pad("sink").ok_or_else(|| anyhow!("appsink has no sink pad"))?;
    let probe_shared = shared.clone();
    sink_pad.add_probe(gstreamer::PadProbeType::BUFFER, move |_, _| {
        probe_shared.record_decoded();
        gstreamer::PadProbeReturn::Ok
    });

    let cb_shared = shared.clone();
    let mut output = OutputInfo::default();
    // Fault injection on the in-process hardware decoder (`SSS_DEC_HELPER_FAULT` with `SSS_DEC_HELPER=0`):
    // aborts the app, as a driver abort here would.
    let fault = (backend == Backend::Hardware).then(|| fault_after(codec)).flatten();
    let mut frames = 0u64;
    appsink.set_callbacks(
        AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gstreamer::FlowError::Eos)?;
                let (Some(buffer), Some(caps)) = (sample.buffer_owned(), sample.caps()) else {
                    return Ok(gstreamer::FlowSuccess::Ok);
                };
                let Some(info) = output.get(codec, caps) else {
                    return Ok(gstreamer::FlowSuccess::Ok);
                };
                publish_decoded(&cb_shared, codec, info, buffer);
                frames += 1;
                if fault.is_some_and(|n| frames >= n) {
                    tracing::error!("SSS_DEC_HELPER_FAULT: aborting the app after {frames} decoded frames (test fault injection, decoder in process)");
                    std::process::abort();
                }
                Ok(gstreamer::FlowSuccess::Ok)
            })
            .build(),
    );

    let bus = pipeline.bus().ok_or_else(|| anyhow!("pipeline has no bus"))?;
    let decoded_at_build = shared.decoded_total();
    pipeline
        .set_state(State::Playing)
        .map_err(|e| anyhow!("{decoder_name}: pipeline failed to start: {e:?}"))?;

    let stream = shared.timing_stream();
    Ok(Active {
        runner: Runner::Local { pipeline, appsrc, bus },
        codec,
        backend,
        decoder_name,
        built_at: Instant::now(),
        decoded_at_build,
        replay: (backend == Backend::Hardware).then(Vec::new),
        stream,
    })
}

pub(super) struct Worker {
    shared: Arc<Shared>,
    active: Option<Active>,
    /// Codecs whose VA decoder failed; they go straight to software.
    hw_failed: HashSet<VideoCodec>,
    /// After a mid-stream HW failure the software decoder must start on a
    /// keyframe; delta frames are dropped until one arrives.
    need_keyframe: bool,
    /// `Shared::decoded_total` at the last [`Self::reset`]: a second reset with
    /// no output in between means the hardware decoder itself is the problem.
    decoded_at_last_reset: Option<u64>,
    /// The codec of the last pipeline that ran, so a reset (which tears the pipeline down) can
    /// still rebuild for it if its keyframe carries no parameter sets to sniff.
    last_codec: Option<VideoCodec>,
    /// Access units handed to a pipeline so far. Lets a test assert what the gate let through
    /// synchronously, instead of watching `Shared::decoded_total`, which also counts frames
    /// that were already in flight inside the decoder (a race under load).
    #[cfg(test)]
    pushed: u64,
}

impl Worker {
    pub(super) fn new(shared: Arc<Shared>, allow_hardware: bool) -> Self {
        // "Software only" is "every codec's VA decoder has already failed".
        let hw_failed = if allow_hardware {
            HashSet::new()
        } else {
            [VideoCodec::H264, VideoCodec::H265, VideoCodec::Av1].into_iter().collect()
        };
        Self {
            shared,
            active: None,
            hw_failed,
            need_keyframe: false,
            decoded_at_last_reset: None,
            last_codec: None,
            #[cfg(test)]
            pushed: 0,
        }
    }

    /// Set [`Self::need_keyframe`] and mirror it to `Shared`, where viewer recovery
    /// reads it as "this decoder cannot continue without a keyframe".
    fn set_need_keyframe(&mut self, v: bool) {
        self.need_keyframe = v;
        self.shared.set_needs_keyframe(v);
    }

    /// L2 recovery: tear the pipeline down and wait for a keyframe, which builds a fresh
    /// one (the keyframe branch of [`Self::handle_access_unit`] starts a pipeline whenever
    /// none is active).
    ///
    /// `Why the rebuild waits for the keyframe:` the hardware probation window
    /// ([`HW_PROBATION`]) is measured from the pipeline's creation; building at reset time
    /// would start that clock with no keyframe coming for another second or two (the request
    /// is still in flight) and demote a perfectly good VA decoder to software for "no frame"
    /// (seen in the first rig run).
    ///
    /// A hardware decoder that was reset after it *had* been given a keyframe, and produced
    /// nothing since the previous reset either, is the problem itself: demoted to software
    /// (the existing fallback) so a wedged VA decoder cannot keep eating resets.
    pub(super) fn reset(&mut self) {
        self.shared.fg.note_discontinuity();
        let codec = self.active.as_ref().map(|a| a.codec).or(self.last_codec);
        let decoded = self.shared.decoded_total();
        let keyframe_was_fed = !self.need_keyframe;
        let repeated = self.decoded_at_last_reset == Some(decoded);
        self.decoded_at_last_reset = Some(decoded);
        if let Some(codec) = codec {
            tracing::info!("{} decoder reset (viewer recovery)", codec.name());
            if keyframe_was_fed && repeated && !self.hw_failed.contains(&codec) {
                tracing::warn!("{} decoder produced nothing across two resets; using software", codec.name());
                self.hw_failed.insert(codec);
            }
        }
        self.active = None; // tears the old pipeline down
        self.set_need_keyframe(true);
    }

    /// (Re)build the pipeline for `codec`, hardware first unless it has
    /// already failed for this codec.
    fn start(&mut self, codec: VideoCodec) {
        self.active = None; // tears the old pipeline down
        // Frame generation must not pair frames from before and after a pipeline change.
        self.shared.fg.note_discontinuity();
        self.last_codec = Some(codec);
        if !self.hw_failed.contains(&codec) && !decoder_crashed(codec) {
            match build(codec, Backend::Hardware, &self.shared) {
                Ok(active) => return self.adopt(active),
                Err(e) => {
                    tracing::info!("{} hardware decode unavailable, using software: {e:#}", codec.name());
                    self.hw_failed.insert(codec);
                }
            }
        }
        match build(codec, Backend::Software, &self.shared) {
            Ok(active) => self.adopt(active),
            Err(e) => {
                tracing::error!("no usable {} decoder: {e:#}", codec.name());
                self.shared.set_info(DecoderInfo { codec: Some(codec), decoder_name: None, hardware: false });
            }
        }
    }

    /// Backend of the running pipeline, if any (tests).
    #[cfg(test)]
    pub(super) fn backend(&self) -> Option<Backend> {
        self.active.as_ref().map(|a| a.backend)
    }

    #[cfg(test)]
    pub(super) fn hw_failed_contains(&self, codec: VideoCodec) -> bool {
        self.hw_failed.contains(&codec)
    }

    fn adopt(&mut self, active: Active) {
        let hardware = active.backend == Backend::Hardware;
        tracing::info!(
            "stream {}: {} decoder pipeline built: decoding via {} ({})",
            active.stream,
            active.codec.name(),
            active.decoder_name,
            if hardware { "hardware" } else { "software" }
        );
        self.shared.set_info(DecoderInfo {
            codec: Some(active.codec),
            decoder_name: Some(active.decoder_name.to_string()),
            hardware,
        });
        self.active = Some(active);
    }

    /// Replace a failed HW decoder with software. If it never produced a
    /// frame the access units pushed so far are replayed into the new
    /// pipeline; otherwise decoding resumes at the next keyframe.
    pub(super) fn fall_back_to_software(&mut self, why: &str) {
        self.rebuild(why, true);
    }

    /// Replaces a failed hardware pipeline: with software (`software`), or with the same hardware decoder again
    /// (its helper could not start; `start` now builds it in process). Replays like [`Self::fall_back_to_software`].
    fn rebuild(&mut self, why: &str, software: bool) {
        let Some(mut old) = self.active.take() else { return };
        if old.backend != Backend::Hardware {
            self.active = Some(old);
            return;
        }
        if software {
            tracing::warn!("{} hardware decoder {} failed ({why}); falling back to software", old.codec.name(), old.decoder_name);
        }
        let codec = old.codec;
        let replay = old.replay.take();
        drop(old);
        if software {
            self.hw_failed.insert(codec);
        }
        self.start(codec);
        match (replay, &self.active) {
            (Some(aus), Some(active)) => {
                for (pts, key, data) in aus {
                    active.push(pts, key, data);
                }
            }
            _ => self.set_need_keyframe(true),
        }
    }

    fn poll_bus(&mut self) {
        let Some(failure) = self.active.as_ref().and_then(Active::failure) else { return };
        if failure.crashed
            && let Some(active) = &self.active
        {
            // A driver abort (row 229): this codec decodes in software for the rest of the session, on every
            // stream, and the user hears about it once.
            let codec = active.codec;
            tracing::error!(
                "stream {}: the {} hardware decoder crashed ({}); this stream goes on with software decoding",
                active.stream,
                codec.name(),
                failure.text
            );
            if note_decoder_crash(codec) {
                super::push_decoder_notice(super::DecoderNotice::CrashFallback { codec });
            }
        }
        if failure.unusable {
            tracing::warn!(
                "the decoder helper could not start ({}); VA decoders run in the app process for the rest of this session",
                failure.text
            );
            return self.rebuild(&failure.text, false);
        }
        self.fall_back_to_software(&failure.text);
    }

    /// Probation bookkeeping for a HW decoder: close it once the first frame
    /// is out, give up on it if none shows up in time.
    fn check_probation(&mut self) {
        let Some(active) = &mut self.active else { return };
        if active.replay.is_none() {
            return;
        }
        if self.shared.decoded_total() > active.decoded_at_build {
            active.replay = None;
        } else if active.built_at.elapsed() > HW_PROBATION {
            self.fall_back_to_software("no frame within the probation window");
        }
    }

    /// Whether the next access unit can be handed over now: always when no
    /// pipeline exists yet (it is then just sniffed/dropped or starts one),
    /// otherwise only while `appsrc`'s own queue is shallow.
    fn can_accept(&self) -> bool {
        self.active.as_ref().is_none_or(|a| a.queued() < APPSRC_MAX_QUEUED)
    }

    pub(super) fn handle_access_unit(&mut self, pts_us: u64, keyframe: bool, data: Vec<u8>) {
        self.poll_bus();

        if keyframe {
            // After a reset there is no pipeline: a keyframe whose parameter sets cannot be sniffed
            // rebuilds for the codec that ran before.
            let sniffed = codec::sniff(&data).or_else(|| self.active.is_none().then_some(self.last_codec).flatten());
            if let Some(found) = sniffed {
                if self.active.as_ref().map(|a| a.codec) != Some(found) {
                    if let Some(a) = &self.active {
                        tracing::info!("codec changed {} -> {}; rebuilding decoder", a.codec.name(), found.name());
                    }
                    self.start(found);
                }
            }
            self.set_need_keyframe(false);
        } else if self.need_keyframe {
            return;
        } else if let Some(a) = &self.active
            && !codec::family_matches(a.codec, &data)
        {
            // The other bitstream family (Annex-B vs OBU): the sender switched codec and the
            // keyframe that announces it was lost. Feeding the old decoder this is pure garbage;
            // wait for the keyframe (viewer recovery asks for one).
            tracing::info!("{} decoder is being fed a different codec family; waiting for a keyframe", a.codec.name());
            self.set_need_keyframe(true);
            return;
        }

        self.check_probation();
        let Some(active) = &mut self.active else {
            return; // codec not known yet: drop
        };
        if let Some(replay) = &mut active.replay {
            if replay.len() >= REPLAY_MAX_AUS {
                // Far past any sane probation; stop hoarding.
                active.replay = None;
            } else {
                replay.push((pts_us, keyframe, data.clone()));
            }
        }
        active.push(pts_us, keyframe, data);
        #[cfg(test)]
        {
            self.pushed += 1;
        }
    }

    /// Access units handed to a pipeline so far (tests).
    #[cfg(test)]
    pub(super) fn pushed(&self) -> u64 {
        self.pushed
    }
}

/// Pipeline thread body: runs until `Shutdown` or the sender side is gone.
///
/// Access units arrive on `rx`, wait in a local backlog, and are handed to the
/// decoder only while `appsrc`'s queue is shallow (see [`APPSRC_MAX_QUEUED`]).
pub(super) fn run(rx: std_mpsc::Receiver<PipelineMsg>, shared: Arc<Shared>, allow_hardware: bool) -> Result<()> {
    let mut worker = Worker::new(shared.clone(), allow_hardware);
    let mut backlog: VecDeque<Au> = VecDeque::new();
    // The playout buffer (row 136, `decode/playout.rs`): access units wait here for their measured
    // delay before joining the backlog.
    let mut playout: Playout<Au> = Playout::new();
    let mut lag_watch = LagWatch::default();
    'run: loop {
        // Idle: block (briefly, so bus/probation housekeeping still runs).
        // Backed up: just a short nap until the decoder has room again.
        // Holding frames: sleep until the head is due, a real wake-up (no polling, no repaint loop).
        let lim = Limits::current();
        let mut wait = if backlog.is_empty() { Duration::from_millis(20) } else { Duration::from_micros(150) };
        if let Some(due) = playout.next_due(Instant::now(), lim) {
            wait = wait.min(due.max(Duration::from_micros(50)));
        }
        let mut next = rx.recv_timeout(wait);
        loop {
            match next {
                Ok(PipelineMsg::AccessUnit { arrived, pts_us, keyframe, data }) => {
                    playout.push(arrived, pts_us, (pts_us, keyframe, data), Limits::current());
                }
                Ok(PipelineMsg::Reset) => {
                    // Everything queued before the reset is pre-reset input.
                    backlog.clear();
                    playout.clear();
                    worker.reset();
                }
                Ok(PipelineMsg::Shutdown) | Err(std_mpsc::RecvTimeoutError::Disconnected) => break 'run,
                Err(std_mpsc::RecvTimeoutError::Timeout) => {
                    worker.poll_bus();
                    worker.check_probation();
                    break;
                }
            }
            // Drain whatever else is already waiting without blocking.
            next = match rx.try_recv() {
                Ok(msg) => Ok(msg),
                Err(std_mpsc::TryRecvError::Empty) => break,
                Err(std_mpsc::TryRecvError::Disconnected) => Err(std_mpsc::RecvTimeoutError::Disconnected),
            };
        }
        let lim = Limits::current();
        let due = playout.poll(Instant::now(), lim);
        if !due.is_empty() {
            shared.set_playout_ms(playout.applied_ms());
        }
        backlog.extend(due);

        let dropped = trim_backlog(&mut backlog, BACKLOG_MAX_AUS);
        if dropped > 0 {
            shared.add_dropped(dropped as u64);
            tracing::debug!("decoder is behind: dropped {dropped} queued access units");
        }
        while !backlog.is_empty() && worker.can_accept() {
            let (pts_us, keyframe, data) = backlog.pop_front().expect("checked non-empty");
            worker.handle_access_unit(pts_us, keyframe, data);
        }
        if let Some(s) = lag_watch.observe(Instant::now(), backlog_lag(&backlog), dropped as u64) {
            let decoder = worker.active.as_ref().map_or("none", |a| a.decoder_name);
            let ongoing = s.ongoing.map(|d| format!(", one still running for {:.1} s", d.as_secs_f32())).unwrap_or_default();
            tracing::warn!(
                "video decoder fell behind the stream {} time(s) since the last report (longest {:.1} s{ongoing}): \
                 up to {} ms late, {} access units dropped, decoder {decoder}",
                s.episodes,
                s.longest.as_secs_f32(),
                s.max_lag.as_millis(),
                s.dropped,
            );
        }
    }
    if let Some(active) = &worker.active {
        active.end_of_stream();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn au(id: u64, keyframe: bool) -> Au {
        (id, keyframe, vec![])
    }

    fn ids(b: &VecDeque<Au>) -> Vec<u64> {
        b.iter().map(|a| a.0).collect()
    }

    #[test]
    fn a_backlog_under_the_cap_is_left_alone_even_with_the_keyframe_first() {
        // The start-up burst: keyframe, then deltas while the decoder warms up.
        let mut b: VecDeque<Au> = (0..30).map(|i| au(i, i == 0)).collect();
        assert_eq!(trim_backlog(&mut b, 64), 0);
        assert_eq!(b.len(), 30);
    }

    #[test]
    fn over_the_cap_it_jumps_to_the_newest_keyframe() {
        let mut b: VecDeque<Au> = (0..100).map(|i| au(i, i == 0 || i == 50)).collect();
        let dropped = trim_backlog(&mut b, 64);
        assert_eq!(dropped, 50);
        assert_eq!(ids(&b).first(), Some(&50), "must start at the newest keyframe");
        assert_eq!(b.len(), 50);
    }

    #[test]
    fn over_the_cap_without_a_keyframe_it_drops_the_oldest() {
        let mut b: VecDeque<Au> = (0..80).map(|i| au(i, false)).collect();
        assert_eq!(trim_backlog(&mut b, 64), 16);
        assert_eq!(ids(&b).first(), Some(&16));
        assert_eq!(b.len(), 64);
    }

    #[test]
    fn a_keyframe_at_the_front_survives_trimming() {
        let mut b: VecDeque<Au> = (0..80).map(|i| au(i, i == 0)).collect();
        assert_eq!(trim_backlog(&mut b, 64), 16);
        assert_eq!(ids(&b)[..3], [0, 17, 18], "keyframe kept, oldest deltas after it dropped");
        assert_eq!(b.len(), 64);
    }

    fn ms(v: u64) -> Duration {
        Duration::from_millis(v)
    }

    /// Feeds `lags` (ms) one per 20 ms tick (the idle loop's period) and returns every report.
    fn run_lags(w: &mut LagWatch, t0: Instant, start_ms: u64, lags: &[u64]) -> Vec<(u64, LagSummary)> {
        lags.iter()
            .enumerate()
            .filter_map(|(i, &lag)| {
                let at = start_ms + 20 * i as u64;
                w.observe(t0 + ms(at), ms(lag), 0).map(|s| (at, s))
            })
            .collect()
    }

    #[test]
    fn backlog_lag_is_the_pts_span() {
        let b: VecDeque<Au> = [(1_000_000, true, vec![]), (1_011_111, false, vec![]), (1_700_000, false, vec![])].into();
        assert_eq!(backlog_lag(&b), ms(700));
        assert_eq!(backlog_lag(&VecDeque::new()), Duration::ZERO);
    }

    #[test]
    fn a_decoder_that_keeps_up_is_never_reported() {
        let mut w = LagWatch::default();
        // Normal jitter: a few frames queued now and then, never 250 ms.
        let lags: Vec<u64> = (0..3000).map(|i| [0, 11, 33, 0, 200, 0][i % 6]).collect();
        assert!(run_lags(&mut w, Instant::now(), 0, &lags).is_empty());
    }

    #[test]
    fn the_133_slow_motion_episode_is_reported_when_it_ends() {
        // #133 shape: the backlog grows ~50 frames/s at 90 fps (0 -> 700 ms in 1.3 s), sits at the
        // cap, then drains when the decoder catches up.
        let mut w = LagWatch::default();
        let t0 = Instant::now();
        let mut lags: Vec<u64> = (0..65).map(|i| i * 11).collect(); // 1.3 s of growth to 704 ms
        lags.extend(std::iter::repeat_n(700, 100)); // 2 s at the cap
        lags.extend([500, 300, 100, 30, 0]); // drain
        let reports = run_lags(&mut w, t0, 0, &lags);
        assert_eq!(reports.len(), 1, "{reports:?}");
        let (at, s) = reports[0];
        assert_eq!(at, 20 * (lags.len() as u64 - 2), "reported on the tick the backlog emptied");
        assert_eq!(s.episodes, 1);
        assert_eq!(s.max_lag, ms(704));
        assert!(s.longest >= ms(2900) && s.longest <= ms(3100), "{:?}", s.longest);
        assert_eq!(s.ongoing, None);
    }

    #[test]
    fn dropped_access_units_are_counted_into_the_episode() {
        let mut w = LagWatch::default();
        let t0 = Instant::now();
        assert_eq!(w.observe(t0, ms(300), 0), None);
        assert_eq!(w.observe(t0 + ms(20), ms(700), 16), None);
        assert_eq!(w.observe(t0 + ms(40), ms(700), 4), None);
        let s = w.observe(t0 + ms(60), ms(0), 0).expect("episode ended");
        assert_eq!(s.dropped, 20);
    }

    #[test]
    fn episodes_closer_than_the_report_interval_are_folded_into_one_line() {
        let mut w = LagWatch::default();
        let t0 = Instant::now();
        let mut episode = vec![300u64; 30]; // 0.6 s behind
        episode.extend([400, 0]);
        // First episode: reported at once.
        assert_eq!(run_lags(&mut w, t0, 0, &episode).len(), 1);
        // Three more within the next 30 s: nothing...
        for start in [5_000, 10_000, 15_000] {
            assert!(run_lags(&mut w, t0, start, &episode).is_empty());
        }
        // ...until the interval has passed, then all three in one summary.
        // (The first report went out when that episode ended, at 620 ms.)
        assert!(w.observe(t0 + ms(30_600), ms(0), 0).is_none());
        let s = w.observe(t0 + ms(30_620), ms(0), 0).expect("due");
        assert_eq!(s.episodes, 3);
        assert_eq!(s.max_lag, ms(400));
    }

    #[test]
    fn a_decoder_that_never_catches_up_is_reported_while_it_lasts() {
        let mut w = LagWatch::default();
        let t0 = Instant::now();
        let lags = vec![700u64; 400]; // 8 s at the cap
        let reports = run_lags(&mut w, t0, 0, &lags);
        assert_eq!(reports.len(), 1, "once, not on every tick: {reports:?}");
        let (at, s) = reports[0];
        assert_eq!(at, 5_000);
        assert_eq!(s.ongoing, Some(ms(5_000)));
        assert_eq!(s.episodes, 0);
        // When it finally ends (after the interval), the whole episode is reported.
        let end = w.observe(t0 + ms(40_000), ms(0), 0).expect("ended and due");
        assert_eq!((end.episodes, end.ongoing), (1, None));
        assert_eq!(end.longest, ms(40_000));
    }

    #[test]
    fn a_short_blip_without_drops_is_not_reported_but_one_with_drops_is() {
        let mut w = LagWatch::default();
        let t0 = Instant::now();
        // 0.3 s at 300 ms, nothing dropped (a decoder warming up): not worth a line.
        let mut blip = vec![300u64; 15];
        blip.push(0);
        assert!(run_lags(&mut w, t0, 0, &blip).is_empty());
        // The same length, but the backlog hit its cap and was trimmed: reported.
        assert_eq!(w.observe(t0 + ms(1_000), ms(300), 0), None);
        assert_eq!(w.observe(t0 + ms(1_020), ms(266), 18), None);
        let s = w.observe(t0 + ms(1_300), ms(0), 0).expect("dropped access units count");
        assert_eq!((s.episodes, s.dropped), (1, 18));
    }

    #[test]
    fn a_trim_alone_starts_an_episode() {
        // 64 access units at 360 fps span only 178 ms: the cap is hit below BEHIND_START.
        let mut w = LagWatch::default();
        let t0 = Instant::now();
        assert_eq!(w.observe(t0, ms(178), 3), None);
        assert_eq!(w.observe(t0 + ms(20), ms(178), 2), None);
        let s = w.observe(t0 + ms(40), ms(0), 0).expect("episode with drops ended");
        assert_eq!((s.episodes, s.dropped, s.max_lag), (1, 5, ms(178)));
    }

    #[test]
    fn a_pts_discontinuity_is_not_lag() {
        let mut w = LagWatch::default();
        let t0 = Instant::now();
        // A sharer restart puts a 20 s PTS jump between two queued access units.
        let lags = vec![20_000u64; 500];
        assert!(run_lags(&mut w, t0, 0, &lags).is_empty());
    }

    #[test]
    fn jumping_to_a_keyframe_that_still_leaves_too_many_trims_further() {
        // Keyframe near the front of a long run.
        let mut b: VecDeque<Au> = (0..200).map(|i| au(i, i == 10)).collect();
        trim_backlog(&mut b, 64);
        assert_eq!(b.len(), 64);
        assert_eq!(b.front().map(|a| a.0), Some(10), "keyframe still first");
    }
}
