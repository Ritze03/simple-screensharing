//! VA decoders in a child process (row 229): a driver crash in a hardware decoder kills only that
//! decoder, never the app.
//!
//! `Why a process:` the same as for the encoders (`enc_helper.rs`, row 228). After a VCN ring reset
//! Mesa's VA driver `abort()`s on its command-submission thread for the context that ran the hung job,
//! and that can be a decoder's as well as an encoder's. Nothing in-process can catch it.
//!
//! # Transport
//!
//! ```text
//! parent decoder thread --(stdin pipe: records, access units)--> helper: appsrc ! parse ! va*dec ! NV12 ! appsink
//! parent reader thread  <--(stdout: SOCK_SEQPACKET, frame records + memfd descriptors)-- helper
//! ```
//!
//! The decoded NV12 picture travels in **shared memory**: the helper owns [`SLOTS`] memfd slots, copies
//! each frame's two planes into a free one and sends the slot number (plus the memfd itself the first time,
//! or when a bigger frame needs a bigger slot). The parent maps the slot and wraps it in a `GstBuffer`
//! with a `GstVideoMeta`, so [`DecodedFrame`](super::DecodedFrame) and the renderer see exactly what an
//! in-process decoder produced. The slot is handed back when the last reference to that frame is dropped
//! (an atomic in the slot's first page), with no message.
//!
//! `Why a copy into shared memory and not DMA-BUF:` the renderer uploads system-memory NV12
//! (`queue.write_texture`), and the in-process VA decoder already downloads each surface to system memory
//! (the caps filter asks for plain `video/x-raw`). A DMA-BUF would have to be imported into wgpu (no API
//! for it) or mapped by the CPU (an uncached read of VRAM). One extra `memcpy` in the helper is the whole
//! cost: see `superdoc/features/video/decoder-isolation.md` for the measurements.
//!
//! The parent's backpressure (`APPSRC_MAX_QUEUED` in `video.rs`) needs the helper's `appsrc` level: the
//! helper reports how many access units have left its `appsrc` ([`OUT_TAKEN`]), and
//! [`DecodeHelper::queued`] is "sent minus taken".

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use gstreamer as gst;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gstreamer_video::prelude::*;

use super::codec::VideoCodec;
use super::frame::Shared;
use super::video::{Failure, OutputInfo, publish_decoded};
use crate::enc_helper::{describe_status, recv_with_fds, send_with_fds_blocking, seqpacket_pair, wait_for_exit};

/// The hidden command-line switch that turns the binary into a decoder helper (`main.rs`).
pub const HELPER_ARG: &str = "--decode-helper";

/// Shared-memory frame slots per helper. The parent holds at most the published frame and one the renderer
/// is uploading; the rest give the helper room. With none free the helper drops the frame (counted).
const SLOTS: usize = 6;
/// The first page of a slot holds its state (`0` free, `1` held by the parent); the picture starts after it.
const SLOT_HEADER: usize = 4096;
/// Access units queued for the writer thread. Only fills when the helper stops reading (stuck in the driver):
/// then access units are dropped instead of blocking the decoder thread.
const WRITE_QUEUE: usize = 16;

// Parent -> helper records on its stdin (tag, u32 length, body).
const IN_CONFIG: u8 = b'C';
const IN_AU: u8 = b'A';
// Helper -> parent datagrams on its stdout socket.
const OUT_CAPS: u8 = b'V';
const OUT_FRAME: u8 = b'F';
const OUT_TAKEN: u8 = b'T';
/// The helper runs (GStreamer is up, the configuration was read). A death before it, not by a signal, means the
/// helper cannot start at all.
const OUT_READY: u8 = b'R';

/// Set for the rest of the session once a helper could not start: [`enabled`] is then `false` and VA decoders run
/// in the app process, as before row 229. `Why:` otherwise a broken helper binary would demote every stream to
/// software decoding (tested with `SSS_DEC_HELPER_EXE=/bin/false`).
static HELPER_UNUSABLE: AtomicBool = AtomicBool::new(false);

const NONE_TS: u64 = u64::MAX;

/// Whether VA decoders run in a helper process. On by default on Linux; `SSS_DEC_HELPER=0` turns it off (the
/// decoder then runs in the app process, as before row 229). Off in unit tests unless `SSS_DEC_HELPER_EXE`
/// names the app binary (the test harness has no `--decode-helper`).
pub(super) fn enabled() -> bool {
    if cfg!(test) && std::env::var_os("SSS_DEC_HELPER_EXE").is_none() {
        return false;
    }
    if HELPER_UNUSABLE.load(Ordering::Relaxed) {
        return false;
    }
    std::env::var("SSS_DEC_HELPER").map(|v| v != "0").unwrap_or(true)
}

/// What the helper is asked to run: the same elements an in-process hardware pipeline would use.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct Config {
    /// For log lines.
    pub codec: String,
    pub appsrc_caps: String,
    pub parse: String,
    pub decoder: String,
    /// For log lines.
    pub stream: u64,
    /// `SSS_DEC_HELPER_FAULT`: abort after this many decoded frames.
    pub fault_after: Option<u64>,
}

struct State {
    pid: u32,
    stream: u64,
    /// Access units handed to the writer thread.
    sent: AtomicU64,
    /// Access units that have left the helper's `appsrc` (its last report).
    taken: AtomicU64,
    /// Set by the drop: an exit from now on is ours.
    stopping: AtomicBool,
    dead: AtomicBool,
    /// The helper said it runs ([`OUT_READY`]).
    ready: AtomicBool,
    failure: Mutex<Option<Failure>>,
    frames: AtomicU64,
}

/// The parent's handle on one decoder helper. Dropping it stops the helper.
pub(crate) struct DecodeHelper {
    state: Arc<State>,
    tx: Option<mpsc::SyncSender<(u64, bool, Vec<u8>)>>,
    child: Arc<Mutex<Option<Child>>>,
}

impl DecodeHelper {
    /// Starts a helper for one stream's hardware decoder; its frames are published into `shared`.
    pub(super) fn spawn(mut config: Config, codec: VideoCodec, shared: Arc<Shared>) -> Result<Self> {
        config.fault_after = super::video::fault_after(codec);
        let (parent_sock, child_sock) = seqpacket_pair().context("decoder helper socket pair")?;
        let exe = match std::env::var_os("SSS_DEC_HELPER_EXE") {
            Some(p) => std::path::PathBuf::from(p),
            None => std::env::current_exe().context("finding this program's path for the decoder helper")?,
        };
        let mut cmd = Command::new(exe);
        cmd.arg(HELPER_ARG).stdin(Stdio::piped()).stdout(Stdio::from(child_sock)).stderr(Stdio::piped());
        // The helper must not write the app's GStreamer debug or tracer file (it would truncate it).
        cmd.env_remove("GST_DEBUG_FILE").env_remove("GST_TRACERS");
        // No `pre_exec` (the helper sets its own core limit): without one, std can use `posix_spawn`, which
        // does not copy the app's page tables. The decoder thread spawns this on a codec change or reset.
        let started = Instant::now();
        let mut child = cmd.spawn().context("starting the decoder helper process")?;
        drop(cmd); // closes our copy of the child's socket end, so its death reads as EOF
        let pid = child.id();
        let stdin = child.stdin.take().ok_or_else(|| anyhow!("decoder helper has no stdin"))?;
        let stderr = child.stderr.take().ok_or_else(|| anyhow!("decoder helper has no stderr"))?;
        let state = Arc::new(State {
            pid,
            stream: config.stream,
            sent: AtomicU64::new(0),
            taken: AtomicU64::new(0),
            stopping: AtomicBool::new(false),
            dead: AtomicBool::new(false),
            ready: AtomicBool::new(false),
            failure: Mutex::new(None),
            frames: AtomicU64::new(0),
        });
        let child = Arc::new(Mutex::new(Some(child)));
        tracing::info!(
            "stream {}: decoder helper {pid} started for {} ({}) in {:.1} ms",
            config.stream,
            config.codec,
            config.decoder,
            started.elapsed().as_secs_f64() * 1000.0
        );

        // Access units in, on their own thread: a write never blocks the decoder thread.
        let (tx, rx) = mpsc::sync_channel::<(u64, bool, Vec<u8>)>(WRITE_QUEUE);
        let config_json = serde_json::to_vec(&config)?;
        std::thread::Builder::new().name("dec-helper-in".into()).spawn(move || {
            let mut w = io::BufWriter::with_capacity(1 << 16, stdin);
            if write_record(&mut w, IN_CONFIG, &[&config_json]).and_then(|()| w.flush()).is_err() {
                return;
            }
            for (pts, key, data) in rx {
                let mut head = [0u8; 9];
                head[..8].copy_from_slice(&pts.to_le_bytes());
                head[8] = u8::from(key);
                if write_record(&mut w, IN_AU, &[&head, &data]).and_then(|()| w.flush()).is_err() {
                    break;
                }
            }
            // Dropping `w` closes the helper's stdin: it ends.
        })?;

        // The helper's stderr into the app log (its own lines and the driver's).
        {
            let stream = config.stream;
            std::thread::Builder::new().name("dec-helper-err".into()).spawn(move || {
                for line in BufReader::new(stderr).lines() {
                    let Ok(line) = line else { break };
                    tracing::warn!("decoder helper {pid} (stream {stream}): {line}");
                }
            })?;
        }

        // Frames out; the helper's end.
        {
            let state = state.clone();
            let child = child.clone();
            std::thread::Builder::new().name("dec-helper-out".into()).spawn(move || {
                let ended = read_frames(&parent_sock, &state, codec, &shared);
                state.dead.store(true, Ordering::Relaxed);
                if state.stopping.load(Ordering::Relaxed) {
                    tracing::debug!("decoder helper {}: stopped ({ended:?})", state.pid);
                    return;
                }
                let status = wait_for_exit(&child);
                if state.stopping.load(Ordering::Relaxed) {
                    return;
                }
                let text = match status {
                    Some(s) => format!("the decoder process ended ({})", describe_status(s)),
                    None => format!("the decoder process stopped answering ({ended:?})"),
                };
                let crashed = status.is_some_and(|s| s.signal().is_some());
                let unusable = !crashed && !state.ready.load(Ordering::Relaxed);
                if unusable {
                    HELPER_UNUSABLE.store(true, Ordering::Relaxed);
                }
                tracing::error!(
                    "decoder helper {} (stream {}): {text}; {} access units sent, {} frames decoded",
                    state.pid,
                    state.stream,
                    state.sent.load(Ordering::Relaxed),
                    state.frames.load(Ordering::Relaxed)
                );
                *state.failure.lock().unwrap() = Some(Failure { text, crashed, unusable });
            })?;
        }
        Ok(Self { state, tx: Some(tx), child })
    }

    /// Access units sent and not yet taken by the helper's decoder (the in-process `appsrc` level).
    pub(super) fn queued(&self) -> u64 {
        self.state.sent.load(Ordering::Relaxed).saturating_sub(self.state.taken.load(Ordering::Relaxed))
    }

    pub(super) fn push(&self, pts_us: u64, keyframe: bool, data: Vec<u8>) {
        if self.state.dead.load(Ordering::Relaxed) {
            return;
        }
        let Some(tx) = &self.tx else { return };
        match tx.try_send((pts_us, keyframe, data)) {
            Ok(()) => {
                self.state.sent.fetch_add(1, Ordering::Relaxed);
            }
            Err(mpsc::TrySendError::Full(_)) => {
                tracing::debug!("decoder helper {}: not reading; access unit dropped", self.state.pid);
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {}
        }
    }

    /// The helper's death (once), as a pipeline failure.
    pub(super) fn failure(&self) -> Option<Failure> {
        self.state.failure.lock().unwrap().take()
    }
}

impl Drop for DecodeHelper {
    fn drop(&mut self) {
        self.state.stopping.store(true, Ordering::Relaxed);
        // Closing its stdin lets the helper stop its pipeline itself (gentler on the driver than a kill);
        // one that does not end within 2 s (stuck in the driver) is killed.
        self.tx.take();
        if let Some(mut child) = self.child.lock().unwrap().take() {
            let _ = std::thread::Builder::new().name("dec-helper-reap".into()).spawn(move || {
                for _ in 0..100 {
                    if let Ok(Some(_)) = child.try_wait() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                let _ = child.kill();
                let _ = child.wait();
            });
        }
    }
}

/// A frame slot as the parent maps it.
struct SlotMap {
    ptr: *mut u8,
    len: usize,
}

// SAFETY: a plain shared mapping; the parent only reads the picture and writes the state atomic.
unsafe impl Send for SlotMap {}
unsafe impl Sync for SlotMap {}

impl SlotMap {
    fn map(fd: &OwnedFd, len: usize) -> io::Result<Self> {
        // SAFETY: mapping a memfd we received, `len` bytes as the helper sized it.
        let ptr = unsafe {
            libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd.as_raw_fd(), 0)
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { ptr: ptr.cast(), len })
    }

    fn state(&self) -> &AtomicU32 {
        // SAFETY: the first page of the mapping is the slot's state word, 4-byte aligned (page aligned).
        unsafe { &*(self.ptr as *const AtomicU32) }
    }
}

impl Drop for SlotMap {
    fn drop(&mut self) {
        // SAFETY: unmapping what `map` mapped.
        unsafe { libc::munmap(self.ptr.cast(), self.len) };
    }
}

/// One frame's bytes inside a slot; dropping it (when the last `GstBuffer` reference goes) frees the slot.
struct SlotView {
    map: Arc<SlotMap>,
    len: usize,
}

impl AsRef<[u8]> for SlotView {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: `SLOT_HEADER + len <= map.len` was checked when the view was made; the helper does not
        // write this slot while its state is 1.
        unsafe { std::slice::from_raw_parts(self.map.ptr.add(SLOT_HEADER), self.len) }
    }
}

impl Drop for SlotView {
    fn drop(&mut self) {
        self.map.state().store(0, Ordering::Release);
    }
}

fn le_u64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

fn le_u32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

/// Frame record: tag, slot, pts (ns), y_len, uv_len, y_stride, uv_stride, map_len, crop flag, crop x/y/w/h.
const FRAME_LEN: usize = 1 + 1 + 8 + 8 + 8 + 4 + 4 + 8 + 1 + 16;

/// Reads the helper's records until its socket closes, publishing every frame into `shared`.
fn read_frames(sock: &OwnedFd, state: &State, codec: VideoCodec, shared: &Shared) -> io::Result<()> {
    let mut buf = vec![0u8; 64 * 1024];
    let mut fds = Vec::new();
    let mut slots: Vec<Option<Arc<SlotMap>>> = vec![None; SLOTS];
    let mut output = OutputInfo::default();
    let mut caps: Option<gst::Caps> = None;
    loop {
        fds.clear();
        let n = recv_with_fds(sock.as_raw_fd(), &mut buf, &mut fds)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let m = &buf[..n];
        match m[0] {
            OUT_TAKEN if n >= 9 => state.taken.store(le_u64(m, 1), Ordering::Relaxed),
            OUT_READY => state.ready.store(true, Ordering::Relaxed),
            OUT_CAPS => match String::from_utf8_lossy(&m[1..]).parse::<gst::Caps>() {
                Ok(c) => caps = Some(c),
                Err(e) => tracing::warn!("decoder helper {}: bad caps: {e}", state.pid),
            },
            OUT_FRAME if n >= FRAME_LEN => {
                let slot = m[1] as usize;
                let pts = le_u64(m, 2);
                let (y_len, uv_len) = (le_u64(m, 10) as usize, le_u64(m, 18) as usize);
                let (y_stride, uv_stride) = (le_u32(m, 26) as i32, le_u32(m, 30) as i32);
                let map_len = le_u64(m, 34) as usize;
                let crop = (m[42] == 1).then(|| (le_u32(m, 43), le_u32(m, 47), le_u32(m, 51), le_u32(m, 55)));
                if slot >= SLOTS {
                    continue;
                }
                if let Some(fd) = fds.first() {
                    match SlotMap::map(fd, map_len) {
                        Ok(map) => slots[slot] = Some(Arc::new(map)),
                        Err(e) => {
                            tracing::warn!("decoder helper {}: mapping a frame slot failed: {e}", state.pid);
                            slots[slot] = None;
                        }
                    }
                }
                let Some(map) = slots[slot].clone() else { continue };
                if SLOT_HEADER + y_len + uv_len > map.len {
                    tracing::warn!("decoder helper {}: a frame larger than its slot", state.pid);
                    map.state().store(0, Ordering::Release);
                    continue;
                }
                state.frames.fetch_add(1, Ordering::Relaxed);
                shared.record_decoded();
                let view = SlotView { map, len: y_len + uv_len };
                let Some(info) = caps.as_ref().and_then(|c| output.get(codec, c.as_ref())) else { continue };
                let mut buffer = gst::Buffer::from_slice(view);
                {
                    let b = buffer.get_mut().expect("a fresh buffer is writable");
                    if pts != NONE_TS {
                        b.set_pts(gst::ClockTime::from_nseconds(pts));
                    }
                    if let Err(e) = gst_video::VideoMeta::add_full(
                        b,
                        gst_video::VideoFrameFlags::empty(),
                        info.format(),
                        info.width(),
                        info.height(),
                        &[0, y_len],
                        &[y_stride, uv_stride],
                    ) {
                        tracing::warn!("decoder helper {}: frame layout rejected: {e}", state.pid);
                        continue;
                    }
                    if let Some(rect) = crop {
                        gst_video::VideoCropMeta::add(b, rect);
                    }
                }
                publish_decoded(shared, codec, info, buffer);
            }
            other => tracing::debug!("decoder helper {}: unknown record {other}", state.pid),
        }
    }
}

fn write_record(w: &mut impl Write, tag: u8, parts: &[&[u8]]) -> io::Result<()> {
    let len: usize = parts.iter().map(|p| p.len()).sum();
    w.write_all(&[tag])?;
    w.write_all(&(len as u32).to_le_bytes())?;
    for p in parts {
        w.write_all(p)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// The helper process.
// ---------------------------------------------------------------------------------------------

/// The helper's `main`: stdin carries access units, fd 1 is the socket to the parent.
pub fn run_helper() -> i32 {
    match helper_main() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("decoder helper failed: {e:#}");
            1
        }
    }
}

/// A slot as the helper maps it.
struct HelperSlot {
    fd: OwnedFd,
    ptr: *mut u8,
    len: usize,
}

// SAFETY: the mapping is only touched from the appsink's streaming thread (behind a mutex).
unsafe impl Send for HelperSlot {}

impl HelperSlot {
    fn new(len: usize) -> Result<Self> {
        // SAFETY: plain syscalls; the descriptor is owned right away.
        unsafe {
            let fd = libc::memfd_create(c"sss-decoded-frame".as_ptr(), libc::MFD_CLOEXEC);
            if fd < 0 {
                return Err(io::Error::last_os_error()).context("memfd_create");
            }
            let fd = OwnedFd::from_raw_fd(fd);
            if libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) != 0 {
                return Err(io::Error::last_os_error()).context("sizing a frame slot");
            }
            let ptr = libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd.as_raw_fd(), 0);
            if ptr == libc::MAP_FAILED {
                return Err(io::Error::last_os_error()).context("mapping a frame slot");
            }
            Ok(Self { fd, ptr: ptr.cast(), len })
        }
    }

    fn state(&self) -> &AtomicU32 {
        // SAFETY: as in `SlotMap::state`.
        unsafe { &*(self.ptr as *const AtomicU32) }
    }
}

impl Drop for HelperSlot {
    fn drop(&mut self) {
        // SAFETY: unmapping what `new` mapped.
        unsafe { libc::munmap(self.ptr.cast(), self.len) };
    }
}

/// The helper's output side: frames into slots, records to the parent.
struct Out {
    sock: Arc<OwnedFd>,
    slots: Vec<Option<HelperSlot>>,
    caps: Option<gst::Caps>,
    info: Option<gst_video::VideoInfo>,
    frames: u64,
    no_slot: u64,
    fault_after: Option<u64>,
}

impl Out {
    fn write(&mut self, sample: &gst::Sample) -> Result<()> {
        let (Some(buffer), Some(caps)) = (sample.buffer_owned(), sample.caps()) else { return Ok(()) };
        if self.caps.as_ref().is_none_or(|c| c.as_ref() != caps) {
            let mut msg = vec![OUT_CAPS];
            msg.extend_from_slice(caps.to_string().as_bytes());
            send_with_fds_blocking(self.sock.as_raw_fd(), &msg, &[])?;
            self.info = Some(gst_video::VideoInfo::from_caps(caps).map_err(|e| anyhow!("decoder output caps {caps}: {e}"))?);
            self.caps = Some(caps.to_owned());
        }
        let info = self.info.as_ref().expect("set above");
        let crop = buffer.meta::<gst_video::VideoCropMeta>().map(|m| m.rect());
        let pts = buffer.pts().map_or(NONE_TS, |t| t.nseconds());
        let frame = gst_video::VideoFrame::from_buffer_readable(buffer, info).map_err(|_| anyhow!("a decoded frame is not readable"))?;
        let y = frame.plane_data(0).map_err(|_| anyhow!("no Y plane"))?;
        let uv = frame.plane_data(1).map_err(|_| anyhow!("no UV plane"))?;
        let strides = frame.info().stride();
        let need = SLOT_HEADER + y.len() + uv.len();
        let Some(i) = self.slots.iter().position(|s| s.as_ref().is_none_or(|s| s.state().load(Ordering::Acquire) == 0)) else {
            self.no_slot += 1;
            if self.no_slot.is_power_of_two() {
                eprintln!("no free frame slot ({} frames dropped so far): the app holds them all", self.no_slot);
            }
            return Ok(());
        };
        let mut new_fd = None;
        if self.slots[i].as_ref().is_none_or(|s| s.len < need) {
            self.slots[i] = Some(HelperSlot::new(need)?);
            new_fd = self.slots[i].as_ref().map(|s| s.fd.as_raw_fd());
        }
        let slot = self.slots[i].as_ref().expect("filled above");
        // SAFETY: the slot is free (state 0, the parent dropped its view) and at least `need` bytes long.
        unsafe {
            std::ptr::copy_nonoverlapping(y.as_ptr(), slot.ptr.add(SLOT_HEADER), y.len());
            std::ptr::copy_nonoverlapping(uv.as_ptr(), slot.ptr.add(SLOT_HEADER + y.len()), uv.len());
        }
        slot.state().store(1, Ordering::Relaxed); // published by the send below
        let mut msg = Vec::with_capacity(FRAME_LEN);
        msg.push(OUT_FRAME);
        msg.push(i as u8);
        msg.extend_from_slice(&pts.to_le_bytes());
        msg.extend_from_slice(&(y.len() as u64).to_le_bytes());
        msg.extend_from_slice(&(uv.len() as u64).to_le_bytes());
        msg.extend_from_slice(&(strides[0] as u32).to_le_bytes());
        msg.extend_from_slice(&(strides[1] as u32).to_le_bytes());
        msg.extend_from_slice(&(slot.len as u64).to_le_bytes());
        let (flag, (cx, cy, cw, ch)) = match crop {
            Some(r) => (1u8, r),
            None => (0u8, (0, 0, 0, 0)),
        };
        msg.push(flag);
        for v in [cx, cy, cw, ch] {
            msg.extend_from_slice(&v.to_le_bytes());
        }
        let fds: Vec<_> = new_fd.into_iter().collect();
        send_with_fds_blocking(self.sock.as_raw_fd(), &msg, &fds)?;
        self.frames += 1;
        if self.fault_after.is_some_and(|n| self.frames >= n) {
            eprintln!("SSS_DEC_HELPER_FAULT: aborting after {} decoded frames (test fault injection)", self.frames);
            std::process::abort();
        }
        Ok(())
    }
}

fn read_record(r: &mut impl Read) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut head = [0u8; 5];
    match r.read_exact(&mut head) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(head[1..5].try_into().unwrap()) as usize;
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    Ok(Some((head[0], body)))
}

/// An access-unit record whose first 9 bytes (pts, keyframe flag) are not part of the access unit.
struct AuBody(Vec<u8>);

impl AsRef<[u8]> for AuBody {
    fn as_ref(&self) -> &[u8] {
        &self.0[9..]
    }
}

fn helper_main() -> Result<()> {
    // A driver abort in the helper is expected and handled: no core file for it.
    let zero = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: plain syscall on a local struct.
    unsafe { libc::setrlimit(libc::RLIMIT_CORE, &zero) };
    // The records get their own descriptor, and fd 1 becomes stderr: a library that prints to stdout must not
    // write into the socket.
    // SAFETY: plain descriptor syscalls on fds 1 and 2, which this process owns.
    let sock = unsafe {
        let fd = libc::fcntl(1, libc::F_DUPFD_CLOEXEC, 3);
        if fd < 0 {
            return Err(io::Error::last_os_error()).context("duplicating stdout");
        }
        libc::dup2(2, 1);
        Arc::new(OwnedFd::from_raw_fd(fd))
    };
    gst::init().context("gstreamer init")?;
    let mut input = BufReader::with_capacity(1 << 20, io::stdin().lock());
    let config: Config = match read_record(&mut input)? {
        Some((IN_CONFIG, body)) => serde_json::from_slice(&body).context("configuration")?,
        _ => return Err(anyhow!("the first record was not a configuration")),
    };
    send_with_fds_blocking(sock.as_raw_fd(), &[OUT_READY], &[]).context("announcing the helper")?;

    let make = |factory: &str| gst::ElementFactory::make(factory).build().with_context(|| format!("GStreamer element `{factory}` is unavailable"));
    let pipeline = gst::Pipeline::new();
    let src = make("appsrc")?.downcast::<gst_app::AppSrc>().map_err(|_| anyhow!("not an appsrc"))?;
    let caps: gst::Caps = config.appsrc_caps.parse().map_err(|e| anyhow!("appsrc caps {}: {e}", config.appsrc_caps))?;
    src.set_caps(Some(&caps));
    src.set_is_live(true);
    src.set_format(gst::Format::Time);
    src.set_property("max-bytes", 0u64);
    let parse = make(&config.parse)?;
    let decoder = make(&config.decoder)?;
    if decoder.has_property("max-errors") {
        decoder.set_property("max-errors", -1i32);
    }
    let nv12 = gst::ElementFactory::make("capsfilter")
        .property("caps", gst::Caps::builder("video/x-raw").field("format", "NV12").build())
        .build()?;
    let sink = make("appsink")?.downcast::<gst_app::AppSink>().map_err(|_| anyhow!("not an appsink"))?;
    sink.set_property("sync", false);
    sink.set_property("max-buffers", 1u32);
    sink.set_property("drop", true);
    sink.set_property("enable-last-sample", false);
    let elements: Vec<gst::Element> = vec![src.clone().upcast(), parse, decoder, nv12, sink.clone().upcast()];
    pipeline.add_many(&elements)?;
    gst::Element::link_many(&elements).context("linking the decode chain")?;

    // How many access units left the appsrc: the parent's backpressure.
    if let Some(pad) = src.static_pad("src") {
        let sock = sock.clone();
        let taken = AtomicU64::new(0);
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            let n = taken.fetch_add(1, Ordering::Relaxed) + 1;
            let mut msg = [0u8; 9];
            msg[0] = OUT_TAKEN;
            msg[1..].copy_from_slice(&n.to_le_bytes());
            let _ = send_with_fds_blocking(sock.as_raw_fd(), &msg, &[]);
            gst::PadProbeReturn::Ok
        });
    }
    let out = Mutex::new(Out { sock: sock.clone(), slots: (0..SLOTS).map(|_| None).collect(), caps: None, info: None, frames: 0, no_slot: 0, fault_after: config.fault_after });
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                if let Err(e) = out.lock().unwrap().write(&sample) {
                    eprintln!("decoded frame not delivered: {e:#}");
                    return Err(gst::FlowError::Error);
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    pipeline.set_state(gst::State::Playing).context("starting the decoder pipeline")?;

    // A pipeline error ends the helper; the parent falls back to software, as for an in-process bus error.
    let bus = pipeline.bus().ok_or_else(|| anyhow!("no bus"))?;
    std::thread::Builder::new().name("dec-bus".into()).spawn(move || {
        while let Some(msg) = bus.timed_pop_filtered(gst::ClockTime::NONE, &[gst::MessageType::Error]) {
            if let gst::MessageView::Error(e) = msg.view() {
                eprintln!("decoder pipeline error: {} ({:?})", e.error(), e.debug());
                std::process::exit(3);
            }
        }
    })?;

    while let Some((tag, body)) = read_record(&mut input)? {
        if tag != IN_AU || body.len() < 9 {
            continue;
        }
        let pts = le_u64(&body, 0);
        let key = body[8] != 0;
        // The record's 9-byte head stays out of the access unit, without a copy.
        let mut buffer = gst::Buffer::from_slice(AuBody(body));
        {
            let b = buffer.get_mut().expect("fresh");
            b.set_pts(gst::ClockTime::from_useconds(pts));
            if !key {
                b.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        if let Err(e) = src.push_buffer(buffer) {
            eprintln!("appsrc refused an access unit: {e:?}");
        }
    }
    // The app closed our stdin: it is done with this decoder (or gone).
    let _ = pipeline.set_state(gst::State::Null);
    Ok(())
}
