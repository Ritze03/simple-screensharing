//! Motion data for frame generation, the streamer side and the wire state of both ends (row 241, package E).
//!
//! A share may OFFER motion data: for every pair of consecutive streamed frames the sender estimates the block motion (framegen's `Sender`,
//! on the GPU that encodes, from the very frames the encoder was given) and sends it as a Motion stream next to the video stream
//! (`protocol/src/motion.rs`, spec §4.1.2). A viewer that turns frame generation on subscribes to that Motion stream; with nobody
//! subscribed nothing is estimated or sent.
//!
//! * [`dest::MotionDest`]: one per video destination; the switch ([`MotionDest::set_offer`], default off, `SSS_MOTION_OFFER=1` turns it on at
//!   the start), its state ([`state::OfferState`]), the encoder tap, the estimator worker, the pair matching and the packet sending.
//! * [`pairs::Matcher`]: which field belongs to which two frames the viewer really receives (PTS ring).
//! * [`wire::MotionNet`]: per-connection state shared with `net.rs` (relay support, other people's Motion streams, receivers).
//! * `ctl`: announce/stop of the Motion stream with the video stream's life; `estimator`/`tap`/`packet`: Linux only.
//!
//! # Why it is built this way (the rationale the docs package will want)
//! * **The tap sits in the encoder helper's `send_frame`**, after the frames the encoder will not get were dropped: "exactly the encoder's
//!   frames". It never waits: a full hand-over slot skips the frame and marks the next one as following a gap, so the estimator resets and
//!   no field is made across the hole.
//! * **Pairs are matched by wire PTS in stamping order** ([`pairs`]): the encoder may drop a frame the tap saw, and its output is a few
//!   frames late, so adjacency is decided where the pump stamps the access units, which is what the viewer receives.
//! * **A failure of the estimator only switches motion data off** ([`dest::MotionDest::fail`]): it never touches the video stream, the
//!   encoder fallback ladder or the stall recovery, because nothing of motion data is on their path (no shared lock, no error return).
//! * **Motion packets bypass the pacing and the NACK ring** and are skipped (not queued) while the connection's datagram queue is half
//!   full ([`ctl::ClientSink`]): quinn drops the OLDEST queued datagram when full, which would be a video fragment.
//! * **One estimator per destination**: two destinations of one capture have their own frame rate caps and encoders, so their frame
//!   sequences differ; a field is only valid for the exact pair of frames it was made from.

pub mod ctl;
pub mod dest;
pub mod pairs;
pub mod state;
pub mod wire;

#[cfg(target_os = "linux")]
pub mod estimator;
#[cfg(target_os = "linux")]
pub mod packet;
#[cfg(target_os = "linux")]
pub mod tap;

pub use dest::{MotionDest, StatsSnapshot};
pub use state::{Blocker, MotionSupport, OfferState, MAX_FPS};
pub use wire::{MotionFrame, MotionNet, MotionStreamInfo};

use std::sync::Arc;

/// The switch's initial position for a new share: off, unless `SSS_MOTION_OFFER=1` (until the settings package has a real switch).
pub fn offer_default() -> bool {
    std::env::var("SSS_MOTION_OFFER").as_deref() == Ok("1")
}

/// `SSS_MOTION_VERIFY=1`: estimate every frame without subscribers and compare the DMA-BUF import with a CPU download (the proof run).
pub fn verify_mode() -> bool {
    cfg!(target_os = "linux") && std::env::var("SSS_MOTION_VERIFY").as_deref() == Ok("1")
}

/// The interface protection of frame generation ("Whole screen V2") is on unless `SSS_FG_UI=off` (a dev aid, to compare). Read by both ends: the
/// streamer then neither searches nor sends the mask, the viewer ignores it.
pub fn ui_protection() -> bool {
    std::env::var("SSS_FG_UI").as_deref() != Ok("off")
}

/// The motion data of a new video destination (not yet running: [`ctl::run`] is spawned by the capture).
pub fn new_dest(client: &crate::net::ScreenshareClient, video_stream_id: u8, label: &str) -> Arc<MotionDest> {
    #[cfg(target_os = "linux")]
    let factory = estimator::vulkan_factory();
    #[cfg(not(target_os = "linux"))]
    let factory: dest::EngineFactory = Box::new(|| Err("motion data exists on Linux only".to_string()));
    MotionDest::new(label, video_stream_id, offer_default(), Arc::new(ctl::ClientSink(client.clone())), factory, verify_mode())
}

/// The rig's test subscriber (ignored; `cargo test --release -p simple-screensharing-client --lib lab_motion_probe -- --ignored --nocapture`
/// with `MOTION_LAB_JOIN=<join link>`): joins a room as a viewer, watches the first video stream that offers motion data and subscribes to
/// both. Over `MOTION_LAB_SECS` (default 20) it records the PTS of every video frame and decodes every motion packet, then prints how many
/// packets name two video frames that really arrived one after the other. Prints `LAB ...` lines; fails when no packet matched.
#[cfg(test)]
mod lab;
