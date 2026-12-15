//! The control side of a destination's motion data: announcing and stopping the Motion stream next to the video stream, feeding the
//! relay's answer, the frame rate and the subscriber count into [`MotionDest`], and sending packets through the room's connection.

use std::sync::Arc;
use std::time::Duration;

use super::dest::{Action, MotionDest, PacketSink, SendOutcome};
use crate::capture::destination::SharedDestination;
use crate::net::ScreenshareClient;
use crate::protocol::StreamKind;

/// How often the control task looks at the inputs even when nothing woke it (the frame rate and the relay's answer have no event).
const TICK: Duration = Duration::from_millis(250);

/// Motion packets go out only while the connection's datagram queue is at most this full: quinn drops the OLDEST queued datagram
/// when the queue is full, and that would be a video fragment. Half of the queue (the video's own pacing keeps it near empty) leaves
/// the video all the room it ever uses.
const QUEUE_LIMIT_PERCENT: usize = 50;
const QUINN_DATAGRAM_BUFFER: usize = 1024 * 1024;

/// Sends through a room's connection, never paced and never in front of the video: see [`QUEUE_LIMIT_PERCENT`].
pub struct ClientSink(pub ScreenshareClient);

impl PacketSink for ClientSink {
    fn send(&self, motion_stream_id: u8, curr_wire_pts_us: u64, packet: &[u8]) -> SendOutcome {
        let used = QUINN_DATAGRAM_BUFFER.saturating_sub(self.0.connection().datagram_send_buffer_space());
        if used * 100 > QUINN_DATAGRAM_BUFFER * QUEUE_LIMIT_PERCENT {
            return SendOutcome::Busy;
        }
        match self.0.send_motion_frame(motion_stream_id, curr_wire_pts_us, packet) {
            Ok(()) => SendOutcome::Sent,
            Err(e) => {
                tracing::debug!("motion packet not sent: {e:#}");
                SendOutcome::Failed
            }
        }
    }
}

/// The control task of one destination (spawn it on the tokio runtime, abort or [`finish`] it with the destination).
pub async fn run(dest: Arc<MotionDest>, client: ScreenshareClient, runtime: SharedDestination) {
    let mut blocked_log: Option<String> = None;
    loop {
        dest.set_fps(runtime.lock().unwrap().params().framerate);
        dest.set_relay(client.motion().support());
        // With the offer on but impossible, say why once per reason (the settings page will show it; until then the log does).
        let reason = dest.blocker().filter(|_| dest.offer()).map(|b| b.to_string());
        if reason != blocked_log {
            if let Some(r) = &reason {
                tracing::info!("motion data not offered for stream {}: {r}", dest.video_stream_id());
            }
            blocked_log = reason;
        }
        match dest.reconcile() {
            Action::None => {}
            Action::Announce => announce(&dest, &client).await,
            Action::Stop(id) => stop(&dest, &client, id).await,
        }
        tokio::select! {
            _ = dest.changed_wait() => {}
            _ = tokio::time::sleep(TICK) => {}
        }
    }
}

async fn announce(dest: &Arc<MotionDest>, client: &ScreenshareClient) {
    let id = client.motion().alloc_stream_id();
    // Registered before the announce: the relay's first SubscriberCount can follow it immediately.
    let d = dest.clone();
    client.motion().register_own(id, Arc::new(move |n| d.on_subscribers(n)));
    match client.announce_stream(id, StreamKind::Motion, dest.label(), dest.video_stream_id() as u16, 0).await {
        Ok(()) => {
            tracing::info!("motion data offered for stream {}: Motion stream {id} announced", dest.video_stream_id());
            dest.set_announced(Some(id));
        }
        Err(e) => {
            client.motion().unregister_own(id);
            tracing::warn!("could not announce the Motion stream of stream {}: {e:#}", dest.video_stream_id());
            // retry at the next tick instead of spinning
        }
    }
}

async fn stop(dest: &Arc<MotionDest>, client: &ScreenshareClient, id: u8) {
    dest.set_announced(None);
    client.motion().unregister_own(id);
    if let Err(e) = client.stop_stream(id).await {
        tracing::debug!("stopping the Motion stream {id}: {e:#}");
    }
    tracing::info!("motion data of stream {} no longer offered: Motion stream {id} stopped", dest.video_stream_id());
}

/// The destination is going away: stop the Motion stream (before the video stream's own stop) and the worker.
pub async fn finish(dest: &Arc<MotionDest>, client: &ScreenshareClient) {
    dest.shutdown(); // first: the control task must not announce again
    if let Some(id) = dest.motion_stream_id() {
        stop(dest, client, id).await;
    }
}
