//! VA encoders in a child process (row 228): a driver crash in a hardware encoder kills only that
//! encoder, never the app.
//!
//! `Why a process and not a watchdog:` when the GPU's video engine (AMD VCN) hangs, the kernel resets
//! the ring and marks the hung job's GPU context guilty. Mesa's VA driver then calls `abort()` on its
//! command-submission thread (`cs0`, a thread with only driver frames on its stack): nothing in this
//! process can catch that, and parking the thread from a SIGABRT handler would freeze every other VA
//! user of the process (that one thread submits for all of them, while holding driver locks). The
//! only reliable boundary is a process. So every VA encode branch runs its encoder in a helper: this
//! same binary started with [`HELPER_ARG`]. Design and measurements:
//! `superdoc/features/stream/encoder-isolation.md`.
//!
//! The parent side ([`spawn`]) lives inside an encode branch: the branch's `vapostproc` hands
//! DMA-BUF NV12 frames to an `appsink`, whose callback sends each frame's DMA-BUF file descriptors
//! (plus its layout) over a `SOCK_SEQPACKET` socket; the helper wraps them back into a buffer, encodes
//! with the same `va*enc` element and properties, and writes the access units to its stdout, which a
//! reader thread pushes into an `appsrc` in front of the branch's real `appsink`. Nothing is copied:
//! the frame stays in GPU memory. The parent holds each frame buffer until an access unit with a
//! later timestamp comes back, so `vapostproc` cannot reuse a surface the helper still reads.
//!
//! When the helper dies (any exit the parent did not ask for), [`Callbacks::died`] runs with the
//! reason, and the branch's input callback returns a flow error from then on: the destination pump
//! sees an ordinary branch failure and rebuilds the destination on H.264 (see
//! `capture::note_encoder_crash`).

use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_allocators as gst_allocators;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;

/// The hidden command-line switch that turns the binary into an encoder helper (`main.rs`).
pub const HELPER_ARG: &str = "--encode-helper";

/// Most frames the parent keeps alive for the helper at once. A frame arriving while this many are
/// still out is dropped (the encoder is behind), never sent: a frame let go early could be rewritten by
/// `vapostproc` while the helper still encodes it. It is also the whole backlog past the branch's input:
/// the parent's output appsrc blocks when full (`block=true`), so a slow consumer backs up into here and
/// new frames are dropped before they are encoded, like the in-process branch's leaky queue does. Kept
/// small so a stall never turns into seconds of stale access units.
const MAX_IN_FLIGHT: usize = 6;

/// Most DMA-BUF memories (planes) one frame may have.
const MAX_FDS: usize = 4;

// Parent -> helper messages (one datagram each, first byte = tag).
const TAG_CONFIG: u8 = b'C';
const TAG_INPUT_CAPS: u8 = b'I';
const TAG_FRAME: u8 = b'F';
const TAG_KEYFRAME: u8 = b'K';
const TAG_BITRATE: u8 = b'B';
const TAG_EOS: u8 = b'E';
// Helper -> parent records on its stdout (tag, u32 length, payload).
const OUT_CAPS: u8 = b'C';
const OUT_SAMPLE: u8 = b'S';
/// Bytes before the access unit in an [`OUT_SAMPLE`] record: pts, dts, duration, flags, and the PTS of the input frame it was made from.
/// `Why the last one:` VA encoders move their output PTS ahead by a large constant (1000 h). Motion data is paired by the input's PTS and the
/// held input buffers are released by it, so it is carried over exactly. Guessing the constant from the spacing of the first frames cannot
/// work: with an even frame rate every alignment fits, and it is wrong by a frame whenever the first frame makes no access unit.
const SAMPLE_HEAD: usize = 36;
const OUT_EOS: u8 = b'E';
/// The encoder failed by itself (a flow error, a bus error): the payload is the reason as text. Sent instead of [`OUT_EOS`] and
/// followed by a prompt exit. `Why not an EOS:` GStreamer ends the stream after a flow error (an `appsrc` pushes an EOS behind its
/// error), and an EOS that reaches the parent reads as a clean drain: the branch ended silently and nothing rebuilt it (the 20 s
/// black screen of 2026-12-15, `superdoc/features/stream/encoder-failures.md`).
const OUT_ERROR: u8 = b'X';
/// The helper runs (GStreamer is up, the configuration was read): a death before it means the helper itself cannot
/// start, not that the encoder failed.
const OUT_READY: u8 = b'R';

/// Set for the rest of the session once a helper could not start (it ended before it was ready, not by a signal):
/// [`enabled`] is then `false` and encoders run in the app process, as before row 228. `Why:` without it a broken
/// helper binary moved every share to software x264 through the ordinary failure ladder (tested with
/// `SSS_ENC_HELPER_EXE=/bin/false`, row 229).
static HELPER_UNUSABLE: AtomicBool = AtomicBool::new(false);

const NONE_TS: u64 = u64::MAX;

/// Whether VA encode branches use a helper process. On by default on Linux; `SSS_ENC_HELPER=0` turns it
/// off (the encoder then runs in the app process, as before row 228). In unit tests the running binary is
/// the test harness, which has no `--encode-helper`, so it is off there unless `SSS_ENC_HELPER_EXE` names
/// the app binary.
pub fn enabled() -> bool {
    if cfg!(test) && std::env::var_os("SSS_ENC_HELPER_EXE").is_none() {
        return false;
    }
    if HELPER_UNUSABLE.load(Ordering::Relaxed) {
        return false;
    }
    std::env::var("SSS_ENC_HELPER").map(|v| v != "0").unwrap_or(true)
}

/// The `drm-format` string of NV12 that `encoder_element` imports as DMA-BUF (from its sink pad
/// template, e.g. `NV12:0x0200000028a01f04` on AMD), or `None` if it takes no DMA-BUF NV12. The branch
/// asks `vapostproc` for exactly this, so the helper's encoder imports the frame as-is.
pub fn dmabuf_nv12_format(encoder_element: &str) -> Option<String> {
    let factory = gst::ElementFactory::find(encoder_element)?;
    for template in factory.static_pad_templates() {
        if template.direction() != gst::PadDirection::Sink {
            continue;
        }
        let caps = template.caps();
        for (s, features) in caps.iter_with_features() {
            if !features.contains("memory:DMABuf") {
                continue;
            }
            let Ok(value) = s.value("drm-format") else { continue };
            let candidates: Vec<String> = if let Ok(list) = value.get::<gst::List>() {
                list.iter().filter_map(|v| v.get::<String>().ok()).collect()
            } else {
                value.get::<String>().ok().into_iter().collect()
            };
            if let Some(nv12) = candidates.into_iter().find(|f| f.starts_with("NV12:") || f == "NV12") {
                return Some(nv12);
            }
        }
    }
    None
}

/// What the helper is asked to run.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Config {
    /// The encoder element and its properties, exactly as an in-process branch would launch it.
    pub encoder: String,
    /// The caps after the encoder (`video/x-av1,stream-format=obu-stream,alignment=tu`, ...).
    pub output_caps: String,
    /// Stamped onto the input caps: the encoder's rate control needs the real rate.
    pub framerate: u32,
    /// For log lines only.
    pub label: String,
}

/// What the parent does with the helper's output and its death.
pub struct Callbacks {
    /// The helper ended without being asked to: the reason, for the branch failure.
    pub died: Box<dyn Fn(String) + Send + Sync>,
}

struct Shared {
    sock: OwnedFd,
    pid: u32,
    label: String,
    /// Set by [`HelperGuard`]'s drop: an exit from now on is ours, not a crash.
    stopping: AtomicBool,
    /// The helper is gone: the input callback fails every frame.
    dead: AtomicBool,
    /// The branch asked for the end: an EOS reached the input appsink (every drain and removal sends one, see `capture::branch::remove_branch_with`).
    /// An EOS from the helper without this is a failure, whatever the helper says.
    drain_requested: AtomicBool,
    /// Why the helper's output ended by itself ([`OUT_ERROR`], or an EOS nobody asked for).
    failure_text: Mutex<Option<String>>,
    /// Set when the helper was killed by a signal we did not send (a driver `abort()`, a segfault):
    /// the reason. An ordinary error exit (the encoder refused a frame) leaves it `None`, so the
    /// pump's usual failure ladder handles that one.
    crash: Mutex<Option<String>>,
    /// The helper said it runs ([`OUT_READY`]).
    ready: AtomicBool,
    /// It ended before that, not by a signal: the helper cannot start (see [`HELPER_UNUSABLE`]).
    unusable: AtomicBool,
    /// Frames sent and not yet answered, by PTS (see [`MAX_IN_FLIGHT`]).
    in_flight: Mutex<VecDeque<(u64, gst::Buffer)>>,
    last_caps: Mutex<Option<gst::Caps>>,
    bitrate: AtomicU32,
    sent: AtomicU32,
    dropped_busy: AtomicU32,
    /// The motion tap of this branch (row 241): the destination's motion data and this branch's generation. Set once, after the branch
    /// exists ([`HelperGuard::attach_motion`]).
    motion: std::sync::OnceLock<(Arc<crate::motion::MotionDest>, u64)>,
}

impl Shared {
    fn send(&self, data: &[u8], fds: &[RawFd]) -> io::Result<()> {
        send_with_fds(self.sock.as_raw_fd(), data, fds)
    }

    fn release_up_to(&self, pts: u64) {
        let mut held = self.in_flight.lock().unwrap();
        while held.front().is_some_and(|(p, _)| *p <= pts) {
            held.pop_front();
        }
    }
}

/// The parent's handle on one helper: what an encode branch keeps. Dropping it stops the helper.
pub struct HelperGuard {
    shared: Arc<Shared>,
    child: Arc<Mutex<Option<Child>>>,
}

impl HelperGuard {
    pub fn pid(&self) -> u32 {
        self.shared.pid
    }

    /// Writes the encoder's bitrate live (kbit/s, the `bitrate` property of `va*enc`).
    pub fn set_bitrate_kbps(&self, kbps: u32) {
        self.shared.bitrate.store(kbps, Ordering::Relaxed);
        let mut msg = vec![TAG_BITRATE];
        msg.extend_from_slice(&kbps.to_le_bytes());
        if let Err(e) = self.shared.send(&msg, &[]) {
            tracing::warn!("encoder helper {} ({}): bitrate change not sent: {e}", self.shared.pid, self.shared.label);
        }
    }

    pub fn bitrate_kbps(&self) -> u32 {
        self.shared.bitrate.load(Ordering::Relaxed)
    }

    /// Connects this branch's frames to the destination's motion data (row 241): every frame handed to the encoder from now on is offered
    /// to the estimator when somebody wants motion data (`MotionDest::wants_frames`, one atomic load otherwise). `generation` is what
    /// `MotionDest::set_branch` returned for this branch.
    pub fn attach_motion(&self, dest: Arc<crate::motion::MotionDest>, generation: u64) {
        let _ = self.shared.motion.set((dest, generation));
    }

    /// Why the helper crashed (killed by a signal it was not sent), once it did: what the destination
    /// pump reads to move the destination to H.264 at once.
    pub fn crash(&self) -> Option<String> {
        self.shared.crash.lock().unwrap().clone()
    }

    /// Whether the helper could not start at all (it ended before it was ready, not by a signal). From then on
    /// [`enabled`] is `false`; the caller retries the same encoder in process.
    pub fn unusable(&self) -> bool {
        self.shared.unusable.load(Ordering::Relaxed)
    }
}

impl Drop for HelperGuard {
    fn drop(&mut self) {
        self.shared.stopping.store(true, Ordering::Relaxed);
        self.shared.in_flight.lock().unwrap().clear();
        if let Some(mut child) = self.child.lock().unwrap().take() {
            // SIGKILL, not a polite end: the branch is already drained or dead, and a helper stuck in
            // the driver would not answer anything else. Reaped on a thread so a drop never blocks.
            let _ = child.kill();
            let _ = std::thread::Builder::new().name("enc-helper-reap".into()).spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

/// Starts a helper for one encode branch and wires it to `input` (the branch's DMA-BUF appsink) and
/// `output` (the `appsrc` in front of the branch's encoded-sample appsink).
pub fn spawn(
    config: Config,
    input: &gst_app::AppSink,
    output: &gst_app::AppSrc,
    initial_bitrate_kbps: u32,
    callbacks: Callbacks,
) -> Result<HelperGuard> {
    let (parent_sock, child_sock) = seqpacket_pair().context("encoder helper socket pair")?;
    // `SSS_ENC_HELPER_EXE`: the binary to run as the helper (tests run in a test binary, which has no
    // helper mode; they point this at the app).
    let exe = match std::env::var_os("SSS_ENC_HELPER_EXE") {
        Some(p) => std::path::PathBuf::from(p),
        None => std::env::current_exe().context("finding this program's path for the encoder helper")?,
    };
    let mut cmd = Command::new(exe);
    cmd.arg(HELPER_ARG).stdin(Stdio::from(child_sock)).stdout(Stdio::piped()).stderr(Stdio::piped());
    // The helper must not write the app's GStreamer debug or tracer file (it would truncate it).
    cmd.env_remove("GST_DEBUG_FILE").env_remove("GST_TRACERS");
    // No `PR_SET_PDEATHSIG`: it fires when the *thread* that forked exits (a tokio blocking thread,
    // gone after 10 s idle), not the process. The helper ends when its socket closes instead, which
    // the kernel does when the app dies in any way.
    // SAFETY: only an async-signal-safe call (setrlimit) between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            // A driver abort in the helper is expected and handled: no core file for it.
            let zero = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            libc::setrlimit(libc::RLIMIT_CORE, &zero);
            Ok(())
        });
    }
    let mut child = cmd.spawn().context("starting the encoder helper process")?;
    let pid = child.id();
    let stdout = child.stdout.take().ok_or_else(|| anyhow!("encoder helper has no stdout"))?;
    let stderr = child.stderr.take().ok_or_else(|| anyhow!("encoder helper has no stderr"))?;
    let shared = Arc::new(Shared {
        sock: parent_sock,
        pid,
        label: config.label.clone(),
        stopping: AtomicBool::new(false),
        dead: AtomicBool::new(false),
        drain_requested: AtomicBool::new(false),
        failure_text: Mutex::new(None),
        crash: Mutex::new(None),
        ready: AtomicBool::new(false),
        unusable: AtomicBool::new(false),
        in_flight: Mutex::new(VecDeque::new()),
        last_caps: Mutex::new(None),
        bitrate: AtomicU32::new(initial_bitrate_kbps),
        sent: AtomicU32::new(0),
        dropped_busy: AtomicU32::new(0),
        motion: std::sync::OnceLock::new(),
    });
    let child = Arc::new(Mutex::new(Some(child)));
    let guard = HelperGuard { shared: shared.clone(), child: child.clone() };

    let mut msg = vec![TAG_CONFIG];
    msg.extend_from_slice(serde_json::to_string(&config)?.as_bytes());
    shared.send(&msg, &[]).context("sending the encoder helper its configuration")?;
    tracing::info!("encoder helper {pid} started for {}: {}", config.label, config.encoder);

    // Log the helper's stderr: its own lines and the driver's (`amdgpu: The CS has cancelled ...`).
    {
        let label = config.label.clone();
        std::thread::Builder::new().name("enc-helper-err".into()).spawn(move || {
            for line in BufReader::new(stderr).lines() {
                let Ok(line) = line else { break };
                tracing::warn!("encoder helper {pid} ({label}): {line}");
            }
        })?;
    }

    // `vapostproc` only hands out DMA-BUF frames to a peer that takes `GstVideoMeta` (the plane layout of a
    // tiled surface is not derivable from the caps): `DMABuf caps negotiated without the mandatory support of
    // VideoMeta`, a not-negotiated flow error. An `appsink` does not say so on its own; we read the meta.
    if let Some(pad) = input.static_pad("sink") {
        pad.add_probe(gst::PadProbeType::QUERY_DOWNSTREAM, |_pad, info| {
            if let Some(query) = info.query_mut()
                && let gst::QueryViewMut::Allocation(q) = query.view_mut()
            {
                q.add_allocation_meta::<gst_video::VideoMeta>(None);
            }
            gst::PadProbeReturn::Ok
        });
    }

    // Frames in.
    {
        let shared = shared.clone();
        let shared_eos = shared.clone();
        let output = output.clone();
        input.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    // Never fail the flow here: a send that fails means the helper is gone, and only the
                    // output thread may report that, after it has read the exit status. A flow error from
                    // here would reach the pump first, before the crash is known, and it would rebuild on the
                    // same codec (seen in the rig with SSS_ENC_HELPER_FAULT).
                    if shared.dead.load(Ordering::Relaxed) {
                        return Ok(gst::FlowSuccess::Ok);
                    }
                    if let Err(e) = send_frame(&shared, &sample)
                        && !shared.stopping.load(Ordering::Relaxed)
                    {
                        tracing::debug!("encoder helper {}: frame {} not sent ({e:?})", shared.pid, shared.sent.load(Ordering::Relaxed));
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .eos({
                    let shared = shared_eos;
                    move |_| {
                        // Drain: the helper ends its pipeline and answers with its own EOS, which ends
                        // `output`. A dead helper answers nothing, so end `output` here.
                        shared.drain_requested.store(true, Ordering::Relaxed);
                        if shared.dead.load(Ordering::Relaxed) || shared.send(&[TAG_EOS], &[]).is_err() {
                            let _ = output.end_of_stream();
                        }
                    }
                })
                .build(),
        );
    }

    // Keyframe requests travel upstream from the branch's appsink and stop at `output`: forward them.
    if let Some(pad) = output.static_pad("src") {
        let shared = shared.clone();
        pad.add_probe(gst::PadProbeType::EVENT_UPSTREAM, move |_pad, info| {
            let Some(gst::PadProbeData::Event(event)) = &info.data else { return gst::PadProbeReturn::Ok };
            if gst_video::UpstreamForceKeyUnitEvent::parse(event).is_ok() {
                let _ = shared.send(&[TAG_KEYFRAME], &[]);
                return gst::PadProbeReturn::Handled;
            }
            gst::PadProbeReturn::Ok
        });
    }

    // Access units out; the helper's end.
    {
        let shared = shared.clone();
        let output = output.clone();
        std::thread::Builder::new().name("enc-helper-out".into()).spawn(move || {
            let ended = read_output(stdout, &shared, &output);
            tracing::debug!("encoder helper {}: output ended ({ended:?}), stopping={}", shared.pid, shared.stopping.load(Ordering::Relaxed));
            shared.dead.store(true, Ordering::Relaxed);
            shared.in_flight.lock().unwrap().clear();
            if shared.stopping.load(Ordering::Relaxed) {
                tracing::info!("encoder helper {} ({}): stopped", shared.pid, shared.label);
                return;
            }
            let status = wait_for_exit(&child);
            let told = shared.failure_text.lock().unwrap().take();
            let reason = match (ended, status) {
                (Ok(()), _) => {
                    // A clean EOS that the branch asked for (`drain_requested`): it is being removed.
                    tracing::info!("encoder helper {} ({}): drained and ended", shared.pid, shared.label);
                    return;
                }
                (Err(_), _) if told.is_some() => format!("the encoder failed: {}", told.unwrap_or_default()),
                (Err(_), Some(status)) => format!("the encoder process ended ({})", describe_status(status)),
                (Err(e), None) => format!("the encoder process stopped answering ({e})"),
            };
            if shared.stopping.load(Ordering::Relaxed) {
                return;
            }
            if status.is_some_and(|s| s.signal().is_some()) {
                *shared.crash.lock().unwrap() = Some(reason.clone());
            } else if !shared.ready.load(Ordering::Relaxed) {
                shared.unusable.store(true, Ordering::Relaxed);
                HELPER_UNUSABLE.store(true, Ordering::Relaxed);
                tracing::warn!("encoder helper {} could not start; encoders run in the app process for the rest of this session", shared.pid);
            }
            tracing::error!(
                "encoder helper {} ({}): {reason}; {} frames sent, {} dropped while it was busy",
                shared.pid,
                shared.label,
                shared.sent.load(Ordering::Relaxed),
                shared.dropped_busy.load(Ordering::Relaxed)
            );
            (callbacks.died)(reason);
        })?;
    }
    Ok(guard)
}

/// The hidden switch that runs the start-up VA encoder probe (`capture::run_va_probe`) in a child (row 231).
pub const PROBE_ARG: &str = "--va-probe";
/// Exit codes of a [`PROBE_ARG`] child. Anything else (a signal, `/bin/false`'s 1) is not an answer.
pub const PROBE_AVAILABLE: i32 = 10;
pub const PROBE_UNAVAILABLE: i32 = 11;
/// Longest a probe child may take (its pipeline waits at most 3 s for PAUSED, GStreamer start-up ~0.1-0.3 s).
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// Runs the VA encoder probe in a child process, like the encoders themselves (row 231). `Some(answer)` from
/// a child that answered (or crashed or hung: VA unusable, so `Some(false)`); `None` when no child could run
/// it (spawn failure, an exit code that is no answer): the caller then probes in this process, as before.
///
/// `Why:` the probe encodes one frame with `vah264enc`, i.e. submits work to the video engine (VCN) from the
/// app's own GPU context. A VCN hang during that frame would make *that* context guilty and Mesa would
/// `abort()` the app, the one in-process VCN user left after rows 228/229
/// (`features/stream/encoder-isolation.md` "In-process VA users").
pub fn probe_in_child() -> Option<bool> {
    let exe = match std::env::var_os("SSS_ENC_HELPER_EXE") {
        Some(p) => std::path::PathBuf::from(p),
        None => std::env::current_exe().ok()?,
    };
    probe_with(&exe)
}

fn probe_with(exe: &std::path::Path) -> Option<bool> {
    let mut cmd = Command::new(exe);
    cmd.arg(PROBE_ARG).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    cmd.env_remove("GST_DEBUG_FILE").env_remove("GST_TRACERS");
    let started = std::time::Instant::now();
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("the VA probe process could not be started ({e}); probing in this process");
            return None;
        }
    };
    let pid = child.id();
    let stderr = child.stderr.take();
    let log = std::thread::spawn(move || {
        if let Some(stderr) = stderr {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                tracing::info!("VA probe {pid}: {line}");
            }
        }
    });
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() < PROBE_TIMEOUT => std::thread::sleep(Duration::from_millis(5)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let _ = log.join();
    let ms = started.elapsed().as_millis();
    match status {
        None => {
            tracing::warn!("the VA probe process hung for {ms} ms and was killed; using software encoder");
            Some(false)
        }
        Some(s) if s.code() == Some(PROBE_AVAILABLE) => {
            tracing::info!("VA probe process {pid}: the VA H.264 encoder works ({ms} ms)");
            Some(true)
        }
        Some(s) if s.code() == Some(PROBE_UNAVAILABLE) => Some(false),
        Some(s) if s.signal().is_some() => {
            tracing::warn!("the VA probe process crashed ({}); using software encoder", describe_status(s));
            Some(false)
        }
        Some(s) => {
            tracing::warn!("the VA probe process gave no answer ({}); probing in this process", describe_status(s));
            None
        }
    }
}

pub(crate) fn wait_for_exit(child: &Arc<Mutex<Option<Child>>>) -> Option<std::process::ExitStatus> {
    // Its stdout closed: it is exiting. Give it a moment, then make sure it is gone.
    for _ in 0..50 {
        let mut slot = child.lock().unwrap();
        let c = slot.as_mut()?;
        if let Ok(Some(status)) = c.try_wait() {
            slot.take();
            return Some(status);
        }
        drop(slot);
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut slot = child.lock().unwrap();
    let mut c = slot.take()?;
    let _ = c.kill();
    c.wait().ok()
}

pub(crate) fn describe_status(status: std::process::ExitStatus) -> String {
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("exit code {code}"),
        (None, Some(sig)) => {
            let name = match sig {
                libc::SIGABRT => "SIGABRT",
                libc::SIGSEGV => "SIGSEGV",
                libc::SIGBUS => "SIGBUS",
                libc::SIGKILL => "SIGKILL",
                libc::SIGTERM => "SIGTERM",
                _ => "",
            };
            format!("killed by signal {sig} {name}").trim_end().to_string()
        }
        _ => "unknown status".to_string(),
    }
}

fn send_frame(shared: &Shared, sample: &gst::Sample) -> Result<gst::FlowSuccess, gst::FlowError> {
    let buffer = sample.buffer_owned().ok_or(gst::FlowError::Error)?;
    if let Some(caps) = sample.caps() {
        let mut last = shared.last_caps.lock().unwrap();
        if last.as_ref().is_none_or(|l| l.as_ref() != caps) {
            let mut msg = vec![TAG_INPUT_CAPS];
            msg.extend_from_slice(caps.to_string().as_bytes());
            if let Err(e) = shared.send(&msg, &[]) {
                tracing::warn!("encoder helper {}: input caps not sent: {e}", shared.pid);
                return Err(gst::FlowError::Error);
            }
            *last = Some(caps.to_owned());
        }
    }
    if shared.in_flight.lock().unwrap().len() >= MAX_IN_FLIGHT {
        shared.dropped_busy.fetch_add(1, Ordering::Relaxed);
        return Ok(gst::FlowSuccess::Ok);
    }
    let n_mem = buffer.n_memory();
    if n_mem == 0 || n_mem > MAX_FDS {
        tracing::warn!("encoder helper {}: a frame with {n_mem} memories cannot be sent", shared.pid);
        return Err(gst::FlowError::NotSupported);
    }
    let mut msg = Vec::with_capacity(160);
    msg.push(TAG_FRAME);
    let ts = |t: Option<gst::ClockTime>| t.map(|t| t.nseconds()).unwrap_or(NONE_TS);
    msg.extend_from_slice(&ts(buffer.pts()).to_le_bytes());
    msg.extend_from_slice(&ts(buffer.dts()).to_le_bytes());
    msg.extend_from_slice(&ts(buffer.duration()).to_le_bytes());
    msg.extend_from_slice(&buffer.flags().bits().to_le_bytes());
    msg.push(n_mem as u8);
    let mut fds = Vec::with_capacity(n_mem);
    for i in 0..n_mem {
        let mem = buffer.peek_memory(i);
        let Some(dmabuf) = mem.downcast_memory_ref::<gst_allocators::DmaBufMemory>() else {
            tracing::warn!("encoder helper {}: frame memory {i} is not a DMA-BUF", shared.pid);
            return Err(gst::FlowError::NotSupported);
        };
        fds.push(dmabuf.fd());
        msg.extend_from_slice(&(mem.offset() as u64).to_le_bytes());
        msg.extend_from_slice(&(mem.size() as u64).to_le_bytes());
        msg.extend_from_slice(&(mem.maxsize() as u64).to_le_bytes());
    }
    match buffer.meta::<gst_video::VideoMeta>() {
        Some(meta) => {
            // SAFETY: reading plain fields of a meta the buffer owns, while we hold the buffer.
            let raw = unsafe { &*meta.as_ptr() };
            msg.push(1);
            msg.extend_from_slice(&raw.flags.to_le_bytes());
            msg.extend_from_slice(&raw.format.to_le_bytes());
            msg.extend_from_slice(&raw.width.to_le_bytes());
            msg.extend_from_slice(&raw.height.to_le_bytes());
            msg.extend_from_slice(&raw.n_planes.to_le_bytes());
            for o in raw.offset {
                msg.extend_from_slice(&(o as u64).to_le_bytes());
            }
            for s in raw.stride {
                msg.extend_from_slice(&s.to_le_bytes());
            }
        }
        None => msg.push(0),
    }
    match shared.send(&msg, &fds) {
        Ok(()) => {
            shared.sent.fetch_add(1, Ordering::Relaxed);
            // The motion tap: exactly the frames the encoder got (after every drop above). Never waits; with nothing wanted it is one
            // OnceLock read and one atomic load.
            if let Some((dest, generation)) = shared.motion.get()
                && dest.wants_frames()
            {
                dest.tap(*generation, |after_gap| crate::motion::tap::frame_from_sample(sample, &buffer, *generation, after_gap));
            }
            shared.in_flight.lock().unwrap().push_back((ts(buffer.pts()), buffer));
            Ok(gst::FlowSuccess::Ok)
        }
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
            shared.dropped_busy.fetch_add(1, Ordering::Relaxed);
            Ok(gst::FlowSuccess::Ok)
        }
        Err(e) => {
            if !shared.stopping.load(Ordering::Relaxed) {
                tracing::warn!("encoder helper {}: frame not sent: {e}", shared.pid);
            }
            Err(gst::FlowError::Error)
        }
    }
}

/// Reads the helper's records until it ends: `Ok` on its EOS, `Err` when the pipe closed without one.
fn read_output(stdout: std::process::ChildStdout, shared: &Shared, output: &gst_app::AppSrc) -> io::Result<()> {
    let mut r = BufReader::with_capacity(1 << 20, stdout);
    let mut shift_us = None;
    loop {
        let mut head = [0u8; 5];
        r.read_exact(&mut head)?;
        let len = u32::from_le_bytes(head[1..5].try_into().unwrap()) as usize;
        let mut body = vec![0u8; len];
        r.read_exact(&mut body)?;
        match head[0] {
            OUT_CAPS => match String::from_utf8_lossy(&body).parse::<gst::Caps>() {
                Ok(caps) => output.set_caps(Some(&caps)),
                Err(e) => tracing::warn!("encoder helper {}: bad output caps: {e}", shared.pid),
            },
            OUT_SAMPLE if body.len() >= SAMPLE_HEAD => {
                let u = |i: usize| u64::from_le_bytes(body[i..i + 8].try_into().unwrap());
                let (pts, dts, dur) = (u(0), u(8), u(16));
                let flags = u32::from_le_bytes(body[24..28].try_into().unwrap());
                let input_pts = u(28);
                let mut buffer = gst::Buffer::from_mut_slice(body[SAMPLE_HEAD..].to_vec());
                {
                    let b = buffer.get_mut().unwrap();
                    let t = |v: u64| (v != NONE_TS).then(|| gst::ClockTime::from_nseconds(v));
                    b.set_pts(t(pts));
                    b.set_dts(t(dts));
                    b.set_duration(t(dur));
                    b.set_flags(gst::BufferFlags::from_bits_truncate(flags));
                }
                if pts != NONE_TS && input_pts != NONE_TS {
                    let shift = (pts as i64 - input_pts as i64) / 1000;
                    if shift_us != Some(shift)
                        && let Some((dest, _)) = shared.motion.get()
                    {
                        dest.set_pts_shift_us(shift);
                        shift_us = Some(shift);
                    }
                }
                // By the INPUT's PTS: the output's runs 1000 h ahead, so comparing that one gave every held buffer back at the first access
                // unit, also those the encoder had not read yet.
                if input_pts != NONE_TS {
                    shared.release_up_to(input_pts);
                } else {
                    shared.in_flight.lock().unwrap().pop_front();
                }
                if let Err(e) = output.push_buffer(buffer)
                    && !shared.stopping.load(Ordering::Relaxed)
                {
                    tracing::debug!("encoder helper {}: access unit not taken ({e:?})", shared.pid);
                }
            }
            OUT_EOS => {
                if !shared.drain_requested.load(Ordering::Relaxed) && !shared.stopping.load(Ordering::Relaxed) {
                    // The parent's own safeguard: nobody asked for an end, so this is a failure however the helper put it.
                    let text = "the encoder ended its output without being asked to".to_string();
                    *shared.failure_text.lock().unwrap() = Some(text.clone());
                    return Err(io::Error::other(text));
                }
                let _ = output.end_of_stream();
                return Ok(());
            }
            OUT_ERROR => {
                let text = String::from_utf8_lossy(&body).to_string();
                *shared.failure_text.lock().unwrap() = Some(text.clone());
                return Err(io::Error::other(text));
            }
            OUT_READY => shared.ready.store(true, Ordering::Relaxed),
            other => tracing::warn!("encoder helper {}: unknown record {other}", shared.pid),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The helper process.
// ---------------------------------------------------------------------------------------------

/// The helper's `main`: fd 0 is the socket from the parent, stdout carries the access units.
pub fn run_helper() -> i32 {
    match helper_main() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("encoder helper failed: {e:#}");
            1
        }
    }
}

/// Fault injection for tests (`SSS_ENC_HELPER_FAULT=<codec>:<frames>`, e.g. `av1:150`): a helper whose
/// encoder is that codec's `va*enc` calls `abort()` after that many access units, the way Mesa's VA
/// driver does after a VCN ring reset. `any:<frames>` matches every codec.
fn fault_after(encoder: &str) -> Option<u64> {
    let spec = std::env::var("SSS_ENC_HELPER_FAULT").ok()?;
    let (codec, frames) = spec.split_once(':')?;
    let element = encoder.split_whitespace().next().unwrap_or("");
    let hit = match codec {
        "any" => true,
        "av1" => element == "vaav1enc",
        "h265" => element == "vah265enc",
        "h264" => element == "vah264enc",
        _ => false,
    };
    hit.then(|| frames.parse().ok()).flatten()
}

fn helper_main() -> Result<()> {
    // The records get their own descriptor, and fd 1 becomes stderr: a library that prints to stdout
    // must not corrupt the record stream.
    // SAFETY: plain descriptor syscalls on fds 1 and 2, which this process owns.
    let records = unsafe {
        let fd = libc::fcntl(1, libc::F_DUPFD_CLOEXEC, 3);
        if fd < 0 {
            return Err(io::Error::last_os_error()).context("duplicating stdout");
        }
        libc::dup2(2, 1);
        std::fs::File::from_raw_fd(fd)
    };
    let records_eos = records.try_clone().context("record stream")?;
    gst::init().context("gstreamer init")?;
    // SAFETY: fd 0 was set up by the parent as our end of the socket pair, and nothing else owns it.
    let sock = unsafe { OwnedFd::from_raw_fd(0) };
    let mut buf = vec![0u8; 64 * 1024];
    let mut fds = Vec::new();

    let n = recv_with_fds(sock.as_raw_fd(), &mut buf, &mut fds)?;
    if n == 0 || buf[0] != TAG_CONFIG {
        return Err(anyhow!("the first message was not a configuration"));
    }
    let config: Config = serde_json::from_slice(&buf[1..n]).context("configuration")?;
    let fault = fault_after(&config.encoder);
    // Tests only: replaces the VA conversion in front of the encoder, so a software encoder can be driven without the GPU.
    let preproc = std::env::var("SSS_ENC_HELPER_PREPROC").unwrap_or_else(|_| "vapostproc ! video/x-raw(memory:VAMemory),format=NV12".to_string());
    {
        let mut out = &records_eos;
        write_record(&mut out, OUT_READY, &[]).context("announcing the helper")?;
    }

    let description = format!(
        "appsrc name=src is-live=true format=time do-timestamp=false block=false max-buffers=4 \
         ! {preproc} \
         ! {} name=enc ! {} ! appsink name=sink sync=false async=false emit-signals=false max-buffers=0 drop=false",
        config.encoder, config.output_caps
    );
    let pipeline = gst::parse::launch(&description)
        .with_context(|| format!("encoder pipeline: {description}"))?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("not a pipeline"))?;
    let src = pipeline.by_name("src").and_then(|e| e.downcast::<gst_app::AppSrc>().ok()).ok_or_else(|| anyhow!("no appsrc"))?;
    let sink = pipeline.by_name("sink").and_then(|e| e.downcast::<gst_app::AppSink>().ok()).ok_or_else(|| anyhow!("no appsink"))?;
    let enc = pipeline.by_name("enc").ok_or_else(|| anyhow!("no encoder"))?;
    let mut playing = false;
    // The parent asked for the end ([`TAG_EOS`]); set before the EOS is pushed. Any other end of the stream is a failure.
    let eos_requested = Arc::new(AtomicBool::new(false));
    // The first bus error the main loop popped (the writer thread may find the bus empty by then).
    let bus_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let bus = pipeline.bus().ok_or_else(|| anyhow!("no bus"))?;

    // Access units to stdout, on their own thread, started once the pipeline plays. `Why not earlier:` an
    // appsink that is not PAUSED/PLAYING fails `pull_sample` at once and reports `is_eos()`, so a writer
    // started first would announce the end of the stream before the first frame.
    let mut start_writer = Some({
        let sink = sink.clone();
        let (eos_requested, bus_error, bus, src) = (eos_requested.clone(), bus_error.clone(), bus.clone(), src.clone());
        move || std::thread::Builder::new().name("enc-out".into()).spawn(move || -> Result<()> {
            let mut out = io::BufWriter::with_capacity(1 << 20, records);
            let mut last_caps: Option<gst::Caps> = None;
            let mut count = 0u64;
            while let Ok(sample) = sink.pull_sample() {
                if let Some(caps) = sample.caps()
                    && last_caps.as_ref().is_none_or(|l| l.as_ref() != caps)
                {
                    write_record(&mut out, OUT_CAPS, caps.to_string().as_bytes())?;
                    last_caps = Some(caps.to_owned());
                }
                let Some(buffer) = sample.buffer() else { continue };
                let map = buffer.map_readable().map_err(|_| anyhow!("unreadable access unit"))?;
                let ts = |t: Option<gst::ClockTime>| t.map(|t| t.nseconds()).unwrap_or(NONE_TS);
                // The encoder moves its segment by the same constant as its PTS, so the running time is still the input's PTS (the appsrc's
                // segment starts at 0).
                let input_pts = sample.segment().and_then(|s| s.downcast_ref::<gst::ClockTime>()?.to_running_time(buffer.pts()));
                let mut rec = Vec::with_capacity(SAMPLE_HEAD + map.len());
                rec.extend_from_slice(&ts(buffer.pts()).to_le_bytes());
                rec.extend_from_slice(&ts(buffer.dts()).to_le_bytes());
                rec.extend_from_slice(&ts(buffer.duration()).to_le_bytes());
                rec.extend_from_slice(&buffer.flags().bits().to_le_bytes());
                rec.extend_from_slice(&ts(input_pts).to_le_bytes());
                rec.extend_from_slice(map.as_slice());
                write_record(&mut out, OUT_SAMPLE, &rec)?;
                out.flush()?;
                count += 1;
                if fault.is_some_and(|n| count >= n) {
                    eprintln!("SSS_ENC_HELPER_FAULT: aborting after {count} access units (test fault injection)");
                    std::process::abort();
                }
            }
            if sink.is_eos() && !eos_requested.load(Ordering::Relaxed) {
                // The stream ended and the parent did not ask for it: the encoder (or something before it) failed. Say why and go, at once:
                // the parent rebuilds this branch as soon as it hears.
                let reason = failure_text(&bus, &bus_error, &src);
                eprintln!("the encoder failed after {count} access units: {reason}");
                let _ = write_record(&mut out, OUT_ERROR, reason.as_bytes());
                let _ = out.flush();
                std::process::exit(1);
            } else if sink.is_eos() {
                write_record(&mut out, OUT_EOS, &[])?;
                out.flush()?;
            } else {
                eprintln!("the encoder output stopped after {count} access units (not at its end)");
            }
            Ok(())
        })
    });
    let mut writer: Option<std::thread::JoinHandle<Result<()>>> = None;

    loop {
        fds.clear();
        let n = recv_with_fds(sock.as_raw_fd(), &mut buf, &mut fds)?;
        if n == 0 {
            // The parent closed the socket: it is gone or done with us.
            eprintln!("the app closed the socket; ending");
            break;
        }
        if let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error])
            && let gst::MessageView::Error(err) = msg.view()
        {
            let text = format!("{}: {} ({:?})", msg.src().map(|s| s.path_string().to_string()).unwrap_or_default(), err.error(), err.debug());
            *bus_error.lock().unwrap() = Some(text.clone());
            return Err(anyhow!("encoder pipeline error: {text}"));
        }
        match buf[0] {
            TAG_INPUT_CAPS => {
                let text = String::from_utf8_lossy(&buf[1..n]).to_string();
                let mut caps: gst::Caps = text.parse().map_err(|e| anyhow!("input caps {text}: {e}"))?;
                if let Some(s) = caps.make_mut().structure_mut(0) {
                    s.set("framerate", gst::Fraction::new(config.framerate.max(1) as i32, 1));
                }
                src.set_caps(Some(&caps));
                if !playing {
                    pipeline.set_state(gst::State::Playing).context("starting the encoder pipeline")?;
                    playing = true;
                    if let Some(start) = start_writer.take() {
                        writer = Some(start().context("starting the output thread")?);
                    }
                }
            }
            TAG_FRAME => {
                let buffer = frame_from_message(&buf[1..n], std::mem::take(&mut fds))?;
                if let Err(e) = src.push_buffer(buffer) {
                    return Err(anyhow!("the encoder pipeline refused a frame: {e:?}"));
                }
            }
            TAG_KEYFRAME => {
                let event = gst_video::UpstreamForceKeyUnitEvent::builder().all_headers(true).build();
                if let Some(pad) = sink.static_pad("sink") {
                    pad.push_event(event);
                }
            }
            TAG_BITRATE if n >= 5 => {
                let kbps = u32::from_le_bytes(buf[1..5].try_into().unwrap());
                enc.set_property("bitrate", kbps);
            }
            TAG_EOS => {
                eos_requested.store(true, Ordering::Relaxed);
                let _ = src.end_of_stream();
                if !playing {
                    // Nothing was ever encoded: answer the drain at once.
                    let mut out = &records_eos;
                    write_record(&mut out, OUT_EOS, &[])?;
                    return Ok(());
                }
                // Wait for the drain (bounded), then end.
                let _ = bus.timed_pop_filtered(gst::ClockTime::from_seconds(3), &[gst::MessageType::Eos, gst::MessageType::Error]);
                let _ = pipeline.set_state(gst::State::Null);
                if let Some(w) = writer.take() {
                    let _ = w.join();
                }
                return Ok(());
            }
            other => eprintln!("unknown message {other}"),
        }
    }
    let _ = pipeline.set_state(gst::State::Null);
    Ok(())
}

/// What went wrong, for the parent's log and the branch failure: the first bus error (which element, its message), plus the element
/// whose chain function returned the flow error (`vaav1enc` fails to map its coded buffer without posting anything of its own; the bus then
/// only holds the `appsrc`'s "streaming stopped").
fn failure_text(bus: &gst::Bus, popped: &Mutex<Option<String>>, src: &gst_app::AppSrc) -> String {
    let mut text = popped.lock().unwrap().clone();
    if text.is_none()
        && let Some(msg) = bus.timed_pop_filtered(gst::ClockTime::from_mseconds(300), &[gst::MessageType::Error])
        && let gst::MessageView::Error(err) = msg.view()
    {
        text = Some(format!("{}: {} ({:?})", msg.src().map(|s| s.path_string().to_string()).unwrap_or_default(), err.error(), err.debug()));
    }
    let is_error = |pad: &gst::Pad| matches!(pad.last_flow_result(), Err(gst::FlowError::Error | gst::FlowError::NotNegotiated));
    let (mut culprit, mut pad) = (None, src.static_pad("src"));
    while let Some(p) = pad.take().filter(|p| is_error(p)) {
        let Some(next) = p.peer().and_then(|q| q.parent_element()) else { break };
        pad = next.static_pad("src");
        culprit = Some(next);
    }
    let element = culprit.map(|e| format!("{} ({})", e.name(), e.factory().map(|f| f.name().to_string()).unwrap_or_default()));
    match (element, text) {
        (Some(e), Some(t)) => format!("{e} returned a flow error; {t}"),
        (Some(e), None) => format!("{e} returned a flow error"),
        (None, Some(t)) => t,
        (None, None) => "the encoder pipeline ended its stream by itself".to_string(),
    }
}

fn frame_from_message(m: &[u8], fds: Vec<OwnedFd>) -> Result<gst::Buffer> {
    let mut at = 0usize;
    let mut take = |n: usize| -> Result<&[u8]> {
        let s = m.get(at..at + n).ok_or_else(|| anyhow!("short frame message"))?;
        at += n;
        Ok(s)
    };
    let u64_ = |s: &[u8]| u64::from_le_bytes(s.try_into().unwrap());
    let pts = u64_(take(8)?);
    let dts = u64_(take(8)?);
    let dur = u64_(take(8)?);
    let flags = u32::from_le_bytes(take(4)?.try_into().unwrap());
    let n_mem = take(1)?[0] as usize;
    if fds.len() != n_mem {
        return Err(anyhow!("frame with {n_mem} memories came with {} descriptors", fds.len()));
    }
    let allocator = gst_allocators::DmaBufAllocator::new();
    let mut buffer = gst::Buffer::new();
    {
        let b = buffer.get_mut().unwrap();
        for fd in fds {
            let offset = u64_(take(8)?) as usize;
            let size = u64_(take(8)?) as usize;
            let maxsize = u64_(take(8)?) as usize;
            use gst_allocators::prelude::DmaBufAllocatorExtManual;
            // SAFETY: `fd` is a DMA-BUF descriptor we own (received over the socket); the memory takes it.
            let mut mem = unsafe { allocator.alloc_dmabuf(fd, maxsize) }.map_err(|e| anyhow!("wrapping a DMA-BUF: {e}"))?;
            mem.get_mut().ok_or_else(|| anyhow!("fresh memory not writable"))?.resize(offset..offset + size);
            b.append_memory(mem);
        }
        let t = |v: u64| (v != NONE_TS).then(|| gst::ClockTime::from_nseconds(v));
        b.set_pts(t(pts));
        b.set_dts(t(dts));
        b.set_duration(t(dur));
        b.set_flags(gst::BufferFlags::from_bits_truncate(flags) & !gst::BufferFlags::TAG_MEMORY);
        if take(1)?[0] == 1 {
            let vflags = u32::from_le_bytes(take(4)?.try_into().unwrap());
            let format = i32::from_le_bytes(take(4)?.try_into().unwrap());
            let width = u32::from_le_bytes(take(4)?.try_into().unwrap());
            let height = u32::from_le_bytes(take(4)?.try_into().unwrap());
            let n_planes = u32::from_le_bytes(take(4)?.try_into().unwrap());
            let mut offsets = [0usize; 4];
            for o in &mut offsets {
                *o = u64_(take(8)?) as usize;
            }
            let mut strides = [0i32; 4];
            for s in &mut strides {
                *s = i32::from_le_bytes(take(4)?.try_into().unwrap());
            }
            // SAFETY: plain FFI call on a buffer we exclusively own; the arrays outlive the call.
            unsafe {
                gst_video::ffi::gst_buffer_add_video_meta_full(
                    b.as_mut_ptr(),
                    vflags,
                    format,
                    width,
                    height,
                    n_planes,
                    &offsets,
                    &strides,
                );
            }
        }
    }
    Ok(buffer)
}

fn write_record(out: &mut impl Write, tag: u8, body: &[u8]) -> io::Result<()> {
    out.write_all(&[tag])?;
    out.write_all(&(body.len() as u32).to_le_bytes())?;
    out.write_all(body)
}

// ---------------------------------------------------------------------------------------------
// SOCK_SEQPACKET with SCM_RIGHTS.
// ---------------------------------------------------------------------------------------------

pub(crate) fn seqpacket_pair() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: plain syscall writing two descriptors into `fds`.
    let r = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, fds.as_mut_ptr()) };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both descriptors were just created and are owned by nobody else.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// Sends one datagram, non-blocking (a full socket is `WouldBlock`: the caller drops the frame).
pub(crate) fn send_with_fds(sock: RawFd, data: &[u8], fds: &[RawFd]) -> io::Result<()> {
    sendmsg_fds(sock, data, fds, libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL)
}

/// Sends one datagram, waiting while the socket is full (the decoder helper's records: losing one would
/// desynchronise the parent's counters).
pub(crate) fn send_with_fds_blocking(sock: RawFd, data: &[u8], fds: &[RawFd]) -> io::Result<()> {
    loop {
        match sendmsg_fds(sock, data, fds, libc::MSG_NOSIGNAL) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            r => return r,
        }
    }
}

fn sendmsg_fds(sock: RawFd, data: &[u8], fds: &[RawFd], flags: libc::c_int) -> io::Result<()> {
    let mut iov = libc::iovec { iov_base: data.as_ptr() as *mut libc::c_void, iov_len: data.len() };
    // SAFETY: `msghdr` is plain data; every pointer set below points into locals that outlive `sendmsg`.
    let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
    hdr.msg_iov = &mut iov;
    hdr.msg_iovlen = 1;
    let space = unsafe { libc::CMSG_SPACE((MAX_FDS * size_of::<RawFd>()) as u32) } as usize;
    let mut cbuf = vec![0u8; space];
    if !fds.is_empty() {
        let len = std::mem::size_of_val(fds);
        hdr.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
        hdr.msg_controllen = unsafe { libc::CMSG_SPACE(len as u32) } as usize;
        // SAFETY: the control buffer is large enough for one SCM_RIGHTS header with `fds.len()` descriptors.
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&hdr);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(len as u32) as usize;
            std::ptr::copy_nonoverlapping(fds.as_ptr() as *const u8, libc::CMSG_DATA(cmsg), len);
        }
    }
    // SAFETY: `hdr` is fully initialised above.
    let r = unsafe { libc::sendmsg(sock, &hdr, flags) };
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// Receives one datagram (blocking) and the descriptors that came with it.
pub(crate) fn recv_with_fds(sock: RawFd, buf: &mut [u8], fds: &mut Vec<OwnedFd>) -> io::Result<usize> {
    let mut iov = libc::iovec { iov_base: buf.as_mut_ptr() as *mut libc::c_void, iov_len: buf.len() };
    // SAFETY: as in `send_with_fds`.
    let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
    hdr.msg_iov = &mut iov;
    hdr.msg_iovlen = 1;
    let space = unsafe { libc::CMSG_SPACE((MAX_FDS * size_of::<RawFd>()) as u32) } as usize;
    let mut cbuf = vec![0u8; space];
    hdr.msg_control = cbuf.as_mut_ptr() as *mut libc::c_void;
    hdr.msg_controllen = space;
    let n = loop {
        // SAFETY: `hdr` points at live buffers.
        let r = unsafe { libc::recvmsg(sock, &mut hdr, libc::MSG_CMSG_CLOEXEC) };
        if r < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        break r as usize;
    };
    // SAFETY: walking the control messages the kernel just wrote.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&hdr);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(cmsg);
                let count = ((*cmsg).cmsg_len as usize - libc::CMSG_LEN(0) as usize) / size_of::<RawFd>();
                for i in 0..count {
                    let fd = std::ptr::read_unaligned((data as *const RawFd).add(i));
                    fds.push(OwnedFd::from_raw_fd(fd));
                }
            }
            cmsg = libc::CMSG_NXTHDR(&hdr, cmsg);
        }
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Descriptors survive the trip through the socket pair, and a full socket reports `WouldBlock`
    /// instead of blocking the caller (a streaming thread).
    #[test]
    fn seqpacket_carries_descriptors_and_never_blocks() {
        let (a, b) = seqpacket_pair().unwrap();
        let file = std::fs::File::open("/proc/self/exe").unwrap();
        send_with_fds(a.as_raw_fd(), b"Fhello", &[file.as_raw_fd()]).unwrap();
        let mut buf = vec![0u8; 64];
        let mut fds = Vec::new();
        let n = recv_with_fds(b.as_raw_fd(), &mut buf, &mut fds).unwrap();
        assert_eq!(&buf[..n], b"Fhello");
        assert_eq!(fds.len(), 1);
        let mut sent = 0;
        let err = loop {
            match send_with_fds(a.as_raw_fd(), &[0u8; 4096], &[]) {
                Ok(()) => sent += 1,
                Err(e) => break e,
            }
            assert!(sent < 100_000, "the socket never filled");
        };
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
    }

    /// The whole round trip on the real VA stack: `vapostproc` DMA-BUF frames into a helper (the release
    /// binary, `SSS_ENC_HELPER_EXE`), H.264 access units back. Hardware, so ignored; run it by name:
    /// `SSS_ENC_HELPER_EXE=<target>/release/simple-screensharing-client cargo test -p simple-screensharing-client --lib
    /// enc_helper::tests::va_round_trip -- --ignored`.
    #[test]
    #[ignore = "needs a VA encoder and the app binary (SSS_ENC_HELPER_EXE)"]
    fn va_round_trip() {
        // Both feeds a branch has: GPU frames (VAMemory, the portal case) and system-memory frames (a webcam).
        for upstream in ["vapostproc ! video/x-raw(memory:VAMemory),format=NV12 ! queue", "videoconvert ! video/x-raw,format=NV12 ! queue"] {
            round_trip(upstream);
        }
    }

    fn round_trip(upstream: &str) {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        gst::init().unwrap();
        let drm = dmabuf_nv12_format("vah264enc").expect("vah264enc takes DMA-BUF NV12");
        let desc = format!(
            "videotestsrc is-live=true pattern=smpte ! video/x-raw,width=1280,height=720,framerate=60/1 ! {upstream} ! vapostproc \
             ! video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=(string)\"{drm}\" \
             ! appsink name=in sync=false async=false max-buffers=1 drop=false \
             appsrc name=out is-live=true format=time do-timestamp=false block=false \
             ! video/x-h264,stream-format=byte-stream,alignment=au ! tee name=t \
             t. ! queue ! appsink name=sink sync=false async=false \
             t. ! queue ! h264parse ! vah264dec ! vapostproc ! video/x-raw,format=BGRx,width=1280,height=720 \
             ! appsink name=pic sync=false async=false"
        );
        let pipeline = gst::parse::launch(&desc).unwrap().downcast::<gst::Pipeline>().unwrap();
        let input = pipeline.by_name("in").unwrap().downcast::<gst_app::AppSink>().unwrap();
        let output = pipeline.by_name("out").unwrap().downcast::<gst_app::AppSrc>().unwrap();
        let sink = pipeline.by_name("sink").unwrap().downcast::<gst_app::AppSink>().unwrap();
        let pic = pipeline.by_name("pic").unwrap().downcast::<gst_app::AppSink>().unwrap();
        let died = Arc::new(Mutex::new(None::<String>));
        let config = Config {
            encoder: "vah264enc rate-control=vbr bitrate=4000 key-int-max=60".into(),
            output_caps: "video/x-h264,stream-format=byte-stream,alignment=au".into(),
            framerate: 60,
            label: "test".into(),
        };
        let d = died.clone();
        let guard =
            spawn(config, &input, &output, 4000, Callbacks { died: Box::new(move |r| *d.lock().unwrap() = Some(r)) }).unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let (mut keyframes, mut frames) = (0, 0);
        let mut bright = 0usize;
        let bus = pipeline.bus().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while frames < 120 && std::time::Instant::now() < deadline {
            if let Some(m) = bus.pop_filtered(&[gst::MessageType::Error]) {
                panic!("pipeline error: {m:?}");
            }
            if let Some(s) = sink.try_pull_sample(gst::ClockTime::from_mseconds(100)) {
                frames += 1;
                if !s.buffer().unwrap().flags().contains(gst::BufferFlags::DELTA_UNIT) {
                    keyframes += 1;
                }
            }
            if let Some(s) = pic.try_pull_sample(gst::ClockTime::ZERO) {
                let map = s.buffer().unwrap().map_readable().unwrap();
                // SMPTE bars: the top-left bar is light grey; a black picture would be ~0.
                bright = bright.max(map.as_slice()[(100 * 1280 + 50) * 4] as usize);
            }
        }
        let _ = pipeline.set_state(gst::State::Null);
        assert!(died.lock().unwrap().is_none(), "helper died: {:?}", died.lock().unwrap());
        assert!(frames >= 120 && keyframes >= 2, "{upstream}: {frames} access units, {keyframes} keyframes in 5 s");
        assert!(bright > 100, "{upstream}: the decoded picture is dark (max {bright}): the frames did not reach the encoder");
        drop(guard);
    }

    /// A software run of the whole parent/helper path, no GPU (`SSS_ENC_HELPER_PREPROC` swaps the VA conversion for `videoconvert`):
    /// `frames` NV12 frames from memfd-backed "DMA-BUFs" at 60 fps into [`spawn`], an `x264enc` in the helper, optionally preceded by an
    /// `identity error-after=N` that fails the encoder's chain like `vaav1enc` does on an overflowing coded buffer. Needs the app binary:
    /// `SSS_ENC_HELPER_EXE=target/debug/simple-screensharing-client cargo test -p simple-screensharing-client enc_helper::tests::software
    /// -- --ignored`. Returns (reason of `died`, ms from the failing frame to it, access units, whether the output reached EOS).
    fn software_run(fail_after: Option<u32>, frames: u32, end_input: bool) -> (Option<String>, Option<u128>, u32, bool) {
        use gst_allocators::prelude::DmaBufAllocatorExtManual;
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        gst::init().unwrap();
        // SAFETY: tests of this module set it before any helper starts and nothing else reads it concurrently.
        unsafe { std::env::set_var("SSS_ENC_HELPER_PREPROC", "videoconvert ! video/x-raw,format=I420") };
        let desc = "appsrc name=feed is-live=true format=time do-timestamp=false block=false \
                    caps=video/x-raw,format=NV12,width=320,height=240,framerate=60/1 \
                    ! appsink name=in sync=false async=false max-buffers=1 drop=false \
                    appsrc name=out is-live=true format=time do-timestamp=false block=false \
                    ! video/x-h264,stream-format=byte-stream,alignment=au ! appsink name=sink sync=false async=false";
        let pipeline = gst::parse::launch(desc).unwrap().downcast::<gst::Pipeline>().unwrap();
        let get = |n: &str| pipeline.by_name(n).unwrap();
        let feed = get("feed").downcast::<gst_app::AppSrc>().unwrap();
        let input = get("in").downcast::<gst_app::AppSink>().unwrap();
        let output = get("out").downcast::<gst_app::AppSrc>().unwrap();
        let sink = get("sink").downcast::<gst_app::AppSink>().unwrap();
        let encoder = match fail_after {
            Some(n) => format!("identity error-after={n} ! x264enc tune=zerolatency speed-preset=ultrafast bitrate=2000 key-int-max=30"),
            None => "x264enc tune=zerolatency speed-preset=ultrafast bitrate=2000 key-int-max=30".into(),
        };
        let config = Config {
            encoder,
            output_caps: "video/x-h264,stream-format=byte-stream,alignment=au".into(),
            framerate: 60,
            label: "software test".into(),
        };
        let died: Arc<Mutex<Option<(String, std::time::Instant)>>> = Arc::new(Mutex::new(None));
        let d = died.clone();
        let guard = spawn(
            config,
            &input,
            &output,
            2000,
            Callbacks { died: Box::new(move |r| *d.lock().unwrap() = Some((r, std::time::Instant::now()))) },
        )
        .unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let allocator = gst_allocators::DmaBufAllocator::new();
        let size = 320 * 240 * 3 / 2;
        let mut failing_frame_at = None;
        let started = std::time::Instant::now();
        let mut units = 0;
        let mut eos = false;
        let pulled = |units: &mut u32, eos: &mut bool| {
            while let Some(s) = sink.try_pull_sample(gst::ClockTime::ZERO) {
                let _ = s;
                *units += 1;
            }
            if sink.is_eos() {
                *eos = true;
            }
        };
        for i in 0..frames {
            // SAFETY: a fresh memfd, owned by the memory from here on.
            let fd = unsafe {
                let fd = libc::memfd_create(c"frame".as_ptr(), libc::MFD_CLOEXEC);
                assert!(fd >= 0 && libc::ftruncate(fd, size as i64) == 0);
                let mut data = vec![(i * 4) as u8; size];
                data[..16].fill(255);
                assert_eq!(libc::write(fd, data.as_ptr().cast(), size), size as isize);
                OwnedFd::from_raw_fd(fd)
            };
            // SAFETY: `fd` is a memfd we own; the memory takes it.
            let mem = unsafe { allocator.alloc_dmabuf(fd, size) }.unwrap();
            let mut buffer = gst::Buffer::new();
            {
                let b = buffer.get_mut().unwrap();
                b.append_memory(mem);
                b.set_pts(gst::ClockTime::from_mseconds(i as u64 * 1000 / 60));
                b.set_duration(gst::ClockTime::from_mseconds(16));
            }
            if fail_after.is_some_and(|n| i + 1 == n) {
                failing_frame_at = Some(std::time::Instant::now());
            }
            let _ = feed.push_buffer(buffer);
            std::thread::sleep(Duration::from_millis(16));
            pulled(&mut units, &mut eos);
        }
        if end_input {
            let _ = feed.end_of_stream();
        }
        let until = started.elapsed() + Duration::from_secs(4);
        while started.elapsed() < until && !eos && died.lock().unwrap().is_none() {
            std::thread::sleep(Duration::from_millis(20));
            pulled(&mut units, &mut eos);
        }
        let (reason, ms) = match died.lock().unwrap().clone() {
            Some((r, at)) => (Some(r), failing_frame_at.map(|t| at.duration_since(t).as_millis())),
            None => (None, None),
        };
        drop(guard);
        let _ = pipeline.set_state(gst::State::Null);
        (reason, ms, units, eos)
    }

    /// The 2026-12-15 bug: an encoder that fails by itself must reach `died` (with its reason, fast), never read as a drain.
    #[test]
    #[ignore = "needs the app binary (SSS_ENC_HELPER_EXE); software only, no GPU"]
    fn software_an_encoder_failure_is_reported_not_drained() {
        let (reason, ms, units, eos) = software_run(Some(20), 80, false);
        eprintln!("RESULT failure: reason={reason:?} died_after_ms={ms:?} access_units={units} output_eos={eos}");
        let reason = reason.expect("the failure must reach `died`");
        assert!(reason.contains("identity"), "the failing element is named: {reason}");
        assert!(!eos, "a failed encoder must not end the output as a clean EOS");
        assert!(ms.unwrap_or(u128::MAX) < 1500, "died {ms:?} ms after the failing frame");
    }

    /// A drain the branch asked for (an EOS into the input) stays a clean end: no `died`.
    #[test]
    #[ignore = "needs the app binary (SSS_ENC_HELPER_EXE); software only, no GPU"]
    fn software_a_requested_drain_is_not_a_failure() {
        let (reason, _, units, eos) = software_run(None, 40, true);
        eprintln!("RESULT drain: reason={reason:?} access_units={units} output_eos={eos}");
        assert!(reason.is_none(), "a drain is not a failure: {reason:?}");
        assert!(eos && units > 0, "the drain ended the output cleanly ({units} access units, eos {eos})");
    }

    #[test]
    fn fault_injection_matches_the_encoder_element() {
        // SAFETY: tests in this module do not read the variable concurrently with another writer.
        unsafe { std::env::set_var("SSS_ENC_HELPER_FAULT", "av1:5") };
        assert_eq!(fault_after("vaav1enc rate-control=vbr"), Some(5));
        assert_eq!(fault_after("vah264enc rate-control=vbr"), None);
        unsafe { std::env::remove_var("SSS_ENC_HELPER_FAULT") };
        assert_eq!(fault_after("vaav1enc"), None);
    }

    /// A probe child that gives no answer (spawn failure, an exit code that is not one of the two) leaves the
    /// probe to the app process (row 231).
    #[test]
    fn a_probe_child_without_an_answer_is_no_answer() {
        assert_eq!(probe_with(std::path::Path::new("/nonexistent/simple-screensharing")), None);
        assert_eq!(probe_with(std::path::Path::new("/bin/false")), None);
        assert_eq!(probe_with(std::path::Path::new("/bin/true")), None);
    }
}
