//! Relay side of Motion streams (frame generation, spec §4.1.2): the hello/ack handshake, who may see
//! and subscribe to a Motion stream, what it does not do (keyframe request, cache, count as a share),
//! and above all that a peer without `CAP_MOTION` is sent exactly the bytes it was sent before Motion
//! streams existed.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;

use crate::protocol::{
    CAP_MOTION, ClientInfo, ClientToRelay, ConnId, MEDIA_HEADER_LEN, MOTION_TAG_ACK, MOTION_TAG_HELLO, MediaHeader, PresenceEvent,
    RelayToClient, RoomId, StreamKind, WIRE_VERSION, decode_control_payload, encode_control_frame, encode_control_frame_with_trailer,
};
use crate::relay::tests::{await_room_state, insecure_client_endpoint, send_ctrl};
use crate::relay::{build_endpoint, serve};
use crate::room::Registry;

const SHARER: ConnId = 0xA000_0000_0000_0001;
const VIEWER: ConnId = 0xB000_0000_0000_0002;
const OLD: ConnId = 0xC000_0000_0000_0003;
const OLD2: ConnId = 0xC000_0000_0000_0004;
const VIDEO: u8 = 0;
const MOTION: u8 = 5;

/// A test client. `raw` keeps every control frame payload as the relay wrote it.
struct Peer {
    conn: quinn::Connection,
    send: quinn::SendStream,
    recv: quinn::RecvStream,
}

#[derive(Clone, Copy, PartialEq)]
enum Join {
    /// No trailer at all: the client from before the trailer existed.
    Bare,
    /// A trailer without capabilities: client 0.1.1 and the browser.
    Caps0,
    /// A trailer announcing `CAP_MOTION`.
    Motion,
}

async fn connect(client: &quinn::Endpoint, addr: std::net::SocketAddr, id: ConnId, room_id: RoomId, how: Join) -> Peer {
    let conn = client.connect(addr, "localhost").unwrap().await.unwrap();
    let (mut send, recv) = conn.open_bi().await.unwrap();
    let join = ClientToRelay::Join { conn_id: id, room_id, display_name: format!("{id:x}") };
    let frame = match how {
        Join::Bare => encode_control_frame(&join).unwrap(),
        Join::Caps0 => encode_control_frame_with_trailer(&join, &ClientInfo::new("linux", "0.1.1").trailer()).unwrap(),
        Join::Motion => {
            let info = ClientInfo { caps: CAP_MOTION, ..ClientInfo::new("linux", "0.2.0") };
            encode_control_frame_with_trailer(&join, &info.trailer()).unwrap()
        }
    };
    send.write_all(&frame).await.unwrap();
    Peer { conn, send, recv }
}

impl Peer {
    /// The next control frame payload (without the length prefix), `None` after `wait` of silence.
    async fn raw(&mut self, wait: Duration) -> Option<Vec<u8>> {
        tokio::time::timeout(wait, async {
            let mut len = [0u8; 4];
            self.recv.read_exact(&mut len).await.ok()?;
            let mut payload = vec![0u8; u32::from_be_bytes(len) as usize];
            self.recv.read_exact(&mut payload).await.ok()?;
            Some(payload)
        })
        .await
        .ok()
        .flatten()
    }

    /// Every control frame that arrives until 300 ms of silence.
    async fn drain(&mut self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        while let Some(f) = self.raw(Duration::from_millis(300)).await {
            out.push(f);
        }
        out
    }

    async fn drain_msgs(&mut self) -> Vec<RelayToClient> {
        self.drain().await.iter().map(|f| decode_control_payload(f).unwrap()).collect()
    }

    async fn announce(&mut self, id: u8, kind: StreamKind, width: u16) {
        send_ctrl(&mut self.send, &ClientToRelay::AnnounceStream { stream_id: id, kind, label: "Screen".into(), width, height: 0 }).await;
    }

    async fn subscribe(&mut self, id: u8) {
        send_ctrl(&mut self.send, &ClientToRelay::Subscribe { target: SHARER, stream_id: id }).await;
    }

    /// Datagrams until 300 ms of silence.
    async fn datagrams(&self) -> Vec<Bytes> {
        let mut out = Vec::new();
        while let Ok(Ok(d)) = tokio::time::timeout(Duration::from_millis(300), self.conn.read_datagram()).await {
            out.push(d);
        }
        out
    }

    fn media(&self, id: ConnId, stream: u8, frame: u32) {
        let h = MediaHeader { version: WIRE_VERSION, flags: 0, conn_id: id, stream_id: stream, frame_id: frame, fragment_index: 0, fragment_count: 1 };
        let mut b = h.pack().to_vec();
        b.extend_from_slice(&[stream; 24]);
        self.conn.send_datagram(Bytes::from(b)).unwrap();
    }

    /// Say the motion hello and wait for the ack.
    async fn motion_hello(&self) {
        self.conn.send_datagram(Bytes::from_static(&[MOTION_TAG_HELLO])).unwrap();
        let d = tokio::time::timeout(Duration::from_secs(3), self.conn.read_datagram()).await.expect("ack").unwrap();
        assert_eq!(d.as_ref(), &[MOTION_TAG_ACK]);
    }
}

async fn start(registry: Registry) -> (Arc<Registry>, std::net::SocketAddr, quinn::Endpoint, RoomId) {
    let registry = Arc::new(registry);
    let endpoint = build_endpoint((IpAddr::V4(Ipv4Addr::LOCALHOST), 0).into()).unwrap();
    let addr = endpoint.local_addr().unwrap();
    tokio::spawn(serve(registry.clone(), endpoint));
    (registry, addr, insecure_client_endpoint(), [9u8; 16])
}

fn new_registry() -> Registry {
    Registry::new((Ipv4Addr::LOCALHOST, 0).into())
}

/// Decode a snapshot, sort its members (the relay iterates a hash map) and re-encode it: equal bytes
/// for equal content.
fn canonical(frame: &[u8]) -> Vec<u8> {
    match decode_control_payload::<RelayToClient>(frame).unwrap() {
        RelayToClient::PresenceSnapshot { mut members, mut streams } => {
            members.sort_by_key(|m| m.conn_id);
            streams.sort_by_key(|s| (s.owner, s.stream_id));
            postcard::to_stdvec(&RelayToClient::PresenceSnapshot { members, streams }).unwrap()
        }
        other => postcard::to_stdvec(&other).unwrap(),
    }
}

/// Everything an old peer (`how`) is sent in a room where a sharer announces a video stream and, if
/// `with_motion`, a Motion stream too, which a capable viewer watches; plus what it receives as late
/// joiner. Returns (control frames of the early old peer, its datagrams, snapshot of a late old peer).
async fn old_peer_view(how: Join, with_motion: bool) -> (Vec<Vec<u8>>, Vec<Bytes>, Vec<u8>) {
    let (registry, addr, client, room_id) = start(new_registry()).await;
    let mut old = connect(&client, addr, OLD, room_id, how).await;
    let snap = old.raw(Duration::from_secs(3)).await.expect("snapshot");
    let mut frames = vec![canonical(&snap)];
    let mut sharer = connect(&client, addr, SHARER, room_id, Join::Motion).await;
    sharer.raw(Duration::from_secs(3)).await.expect("snapshot");
    let mut viewer = connect(&client, addr, VIEWER, room_id, Join::Motion).await;
    viewer.raw(Duration::from_secs(3)).await.expect("snapshot");
    sharer.motion_hello().await;
    sharer.announce(VIDEO, StreamKind::Video, 1920).await;
    await_room_state(&registry, room_id, "video", |r| r.streams.contains_key(&(SHARER, VIDEO))).await;
    if with_motion {
        sharer.announce(MOTION, StreamKind::Motion, u16::from(VIDEO)).await;
        await_room_state(&registry, room_id, "motion", |r| r.streams.contains_key(&(SHARER, MOTION))).await;
    }
    old.subscribe(VIDEO).await;
    viewer.subscribe(VIDEO).await;
    if with_motion {
        viewer.subscribe(MOTION).await;
        old.subscribe(MOTION).await; // does not exist for it: ignored
    }
    await_room_state(&registry, room_id, "subscribed", |r| {
        r.streams.get(&(SHARER, VIDEO)).is_some_and(|s| s.subscribers.len() == 2)
    })
    .await;
    for f in 0..4 {
        sharer.media(SHARER, VIDEO, f);
        if with_motion {
            sharer.media(SHARER, MOTION, f);
        }
    }
    // a late old peer sees the room as it is now
    let mut late = connect(&client, addr, OLD2, room_id, how).await;
    let late_snap = canonical(&late.raw(Duration::from_secs(3)).await.expect("snapshot"));
    if with_motion {
        sharer.send_stop(MOTION).await;
    }
    sharer.send_stop(VIDEO).await;
    drop(sharer);
    for f in old.drain().await {
        frames.push(canonical(&f));
    }
    let dgrams = old.datagrams().await;
    let _ = late.drain().await;
    let _ = viewer.drain().await;
    (frames, dgrams, late_snap)
}

impl Peer {
    async fn send_stop(&mut self, id: u8) {
        send_ctrl(&mut self.send, &ClientToRelay::StopStream { stream_id: id }).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The point of the package: a peer without the capability is sent the same bytes whether or not a
/// Motion stream exists in the room (control frames, snapshot for a late joiner, datagrams).
#[tokio::test]
async fn a_peer_without_the_capability_sees_the_same_bytes_with_and_without_a_motion_stream() {
    for how in [Join::Bare, Join::Caps0] {
        let (plain_frames, plain_dgrams, plain_late) = old_peer_view(how, false).await;
        let (frames, dgrams, late) = old_peer_view(how, true).await;
        assert!(plain_frames.len() >= 4, "snapshot, member joined x2, stream started, stream stopped: {}", plain_frames.len());
        assert_eq!(frames, plain_frames, "control frames differ");
        assert_eq!(plain_dgrams.len(), 4, "the video datagrams arrived");
        assert_eq!(dgrams, plain_dgrams, "datagrams differ");
        assert_eq!(late, plain_late, "late joiner snapshot differs");
        // and none of it ever mentioned stream id 5 or kind 2
        for f in &frames {
            match decode_control_payload::<RelayToClient>(f).unwrap() {
                RelayToClient::PresenceDelta { event: PresenceEvent::StreamStarted(s) } => assert_eq!(s.kind, StreamKind::Video),
                RelayToClient::PresenceDelta { event: PresenceEvent::StreamStopped { stream_id, .. } } => assert_eq!(stream_id, VIDEO),
                _ => {}
            }
        }
    }
}

#[tokio::test]
async fn a_capable_peer_sees_the_motion_stream_which_is_not_a_share() {
    let (registry, addr, client, room_id) = start(new_registry()).await;
    let mut sharer = connect(&client, addr, SHARER, room_id, Join::Motion).await;
    sharer.raw(Duration::from_secs(3)).await.unwrap();
    sharer.motion_hello().await;
    sharer.announce(VIDEO, StreamKind::Video, 1920).await;
    sharer.announce(MOTION, StreamKind::Motion, u16::from(VIDEO)).await;
    await_room_state(&registry, room_id, "both", |r| r.streams.contains_key(&(SHARER, MOTION))).await;
    {
        let rooms = registry.rooms.read().await;
        let room = rooms.get(&room_id).unwrap().lock().await;
        assert_eq!(room.connections[&SHARER].stream_count, 1, "Motion is not counted");
        assert!(room.streams[&(SHARER, VIDEO)].route.cache.is_some());
        assert!(room.streams[&(SHARER, MOTION)].route.cache.is_none(), "no fragment cache for Motion");
    }
    let mut viewer = connect(&client, addr, VIEWER, room_id, Join::Motion).await;
    match decode_control_payload::<RelayToClient>(&viewer.raw(Duration::from_secs(3)).await.unwrap()).unwrap() {
        RelayToClient::PresenceSnapshot { members, streams } => {
            assert_eq!(members.iter().find(|m| m.conn_id == SHARER).unwrap().stream_count, 1);
            assert_eq!(streams.len(), 2);
            let m = streams.iter().find(|s| s.kind == StreamKind::Motion).unwrap();
            assert_eq!((m.stream_id, m.width, m.height), (MOTION, u16::from(VIDEO), 0));
        }
        other => panic!("{other:?}"),
    }
    let mut old = connect(&client, addr, OLD, room_id, Join::Caps0).await;
    match decode_control_payload::<RelayToClient>(&old.raw(Duration::from_secs(3)).await.unwrap()).unwrap() {
        RelayToClient::PresenceSnapshot { streams, .. } => assert!(streams.iter().all(|s| s.kind != StreamKind::Motion) && streams.len() == 1),
        other => panic!("{other:?}"),
    }
    // the viewer is told when it stops, the old peer is not
    let _ = (viewer.drain().await, old.drain().await);
    sharer.send_stop(MOTION).await;
    let stopped = |ms: &[RelayToClient]| ms.iter().any(|m| matches!(m, RelayToClient::PresenceDelta { event: PresenceEvent::StreamStopped { stream_id: MOTION, .. } }));
    assert!(stopped(&viewer.drain_msgs().await));
    assert!(old.drain().await.is_empty(), "the old peer heard nothing");
}

#[tokio::test]
async fn subscribing_to_motion_asks_for_no_keyframe_and_routes_datagrams_with_a_count() {
    let (registry, addr, client, room_id) = start(new_registry()).await;
    let mut sharer = connect(&client, addr, SHARER, room_id, Join::Motion).await;
    sharer.raw(Duration::from_secs(3)).await.unwrap();
    sharer.motion_hello().await;
    sharer.announce(VIDEO, StreamKind::Video, 1920).await;
    sharer.announce(MOTION, StreamKind::Motion, u16::from(VIDEO)).await;
    let mut viewer = connect(&client, addr, VIEWER, room_id, Join::Motion).await;
    viewer.raw(Duration::from_secs(3)).await.unwrap();
    let mut old = connect(&client, addr, OLD, room_id, Join::Caps0).await;
    old.raw(Duration::from_secs(3)).await.unwrap();
    await_room_state(&registry, room_id, "motion", |r| r.streams.contains_key(&(SHARER, MOTION)) && r.connections.len() == 3).await;
    let _ = sharer.drain().await;

    old.subscribe(MOTION).await; // ignored: it does not exist for this peer
    viewer.subscribe(MOTION).await;
    await_room_state(&registry, room_id, "sub", |r| r.streams[&(SHARER, MOTION)].subscribers.len() == 1).await;
    {
        let rooms = registry.rooms.read().await;
        let room = rooms.get(&room_id).unwrap().lock().await;
        assert!(room.streams[&(SHARER, MOTION)].subscribers.contains(&VIEWER));
        assert!(!room.connections[&OLD].subscriptions.contains(&(SHARER, MOTION)));
        assert_eq!(room.watching_count(&room.connections[&VIEWER]), 0, "a Motion subscription is not a watch");
    }
    let msgs = sharer.drain_msgs().await;
    assert_eq!(msgs, vec![RelayToClient::SubscriberCount { stream_id: MOTION, count: 1 }], "a count and no KeyframeRequest");

    // contrast: a video subscribe does ask for a keyframe
    viewer.subscribe(VIDEO).await;
    let msgs = sharer.drain_msgs().await;
    assert!(msgs.contains(&RelayToClient::KeyframeRequest { stream_id: VIDEO }), "{msgs:?}");

    for f in 0..3 {
        sharer.media(SHARER, MOTION, f);
    }
    let got = viewer.datagrams().await;
    assert_eq!(got.len(), 3);
    assert!(got.iter().all(|d| d.len() > MEDIA_HEADER_LEN && MediaHeader::unpack(d).unwrap().0.stream_id == MOTION));
    assert!(old.datagrams().await.is_empty());
    // unsubscribing reports the count as for video
    send_ctrl(&mut viewer.send, &ClientToRelay::Unsubscribe { target: SHARER, stream_id: MOTION }).await;
    let msgs = sharer.drain_msgs().await;
    assert!(msgs.contains(&RelayToClient::SubscriberCount { stream_id: MOTION, count: 0 }), "{msgs:?}");
}

#[tokio::test]
async fn a_motion_announce_without_an_ack_is_ignored_and_a_disabled_relay_never_acks() {
    let (registry, addr, client, room_id) = start(new_registry()).await;
    let mut sharer = connect(&client, addr, SHARER, room_id, Join::Motion).await;
    sharer.raw(Duration::from_secs(3)).await.unwrap();
    let mut viewer = connect(&client, addr, VIEWER, room_id, Join::Motion).await;
    viewer.raw(Duration::from_secs(3)).await.unwrap();
    sharer.announce(MOTION, StreamKind::Motion, 0).await; // never said hello
    sharer.announce(VIDEO, StreamKind::Video, 1920).await;
    await_room_state(&registry, room_id, "video", |r| r.streams.contains_key(&(SHARER, VIDEO))).await;
    {
        let rooms = registry.rooms.read().await;
        let room = rooms.get(&room_id).unwrap().lock().await;
        assert!(!room.streams.contains_key(&(SHARER, MOTION)));
        assert_eq!(room.connections[&SHARER].stream_count, 1);
    }
    // a Motion announce may not take the id of a video stream, nor the reverse
    sharer.motion_hello().await;
    sharer.announce(VIDEO, StreamKind::Motion, 0).await;
    sharer.announce(MOTION, StreamKind::Motion, 0).await;
    sharer.announce(MOTION, StreamKind::Video, 0).await;
    await_room_state(&registry, room_id, "motion", |r| r.streams.contains_key(&(SHARER, MOTION))).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    {
        let rooms = registry.rooms.read().await;
        let room = rooms.get(&room_id).unwrap().lock().await;
        assert_eq!(room.streams[&(SHARER, VIDEO)].kind, StreamKind::Video);
        assert_eq!(room.streams[&(SHARER, MOTION)].kind, StreamKind::Motion);
        assert_eq!(room.connections[&SHARER].stream_count, 1);
    }

    // a relay with Motion switched off: no ack, announces ignored (like a relay from before)
    let mut off = new_registry();
    off.motion_enabled = false;
    let (registry, addr, client, room_id) = start(off).await;
    let mut p = connect(&client, addr, SHARER, room_id, Join::Motion).await;
    p.raw(Duration::from_secs(3)).await.unwrap();
    p.conn.send_datagram(Bytes::from_static(&[MOTION_TAG_HELLO])).unwrap();
    assert!(tokio::time::timeout(Duration::from_millis(400), p.conn.read_datagram()).await.is_err(), "no ack");
    p.announce(MOTION, StreamKind::Motion, 0).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let rooms = registry.rooms.read().await;
    assert!(rooms.get(&room_id).unwrap().lock().await.streams.is_empty());
}

#[tokio::test]
async fn motion_streams_end_with_their_video_stream_and_with_their_owner() {
    let (registry, addr, client, room_id) = start(new_registry()).await;
    let mut sharer = connect(&client, addr, SHARER, room_id, Join::Motion).await;
    sharer.raw(Duration::from_secs(3)).await.unwrap();
    sharer.motion_hello().await;
    let mut viewer = connect(&client, addr, VIEWER, room_id, Join::Motion).await;
    viewer.raw(Duration::from_secs(3)).await.unwrap();
    sharer.announce(VIDEO, StreamKind::Video, 1920).await;
    sharer.announce(MOTION, StreamKind::Motion, u16::from(VIDEO)).await;
    await_room_state(&registry, room_id, "both", |r| r.streams.len() == 2).await;
    let _ = viewer.drain().await;
    viewer.subscribe(MOTION).await;
    sharer.send_stop(VIDEO).await; // the owner forgot to stop the motion stream
    await_room_state(&registry, room_id, "none", |r| r.streams.is_empty()).await;
    let msgs = viewer.drain_msgs().await;
    let ids: Vec<u8> = msgs
        .iter()
        .filter_map(|m| match m {
            RelayToClient::PresenceDelta { event: PresenceEvent::StreamStopped { stream_id, .. } } => Some(*stream_id),
            _ => None,
        })
        .collect();
    assert_eq!(ids, vec![VIDEO, MOTION]);
    await_room_state(&registry, room_id, "unsubscribed", |r| r.connections[&VIEWER].subscriptions.is_empty()).await;

    // the owner leaving takes a Motion stream with it, and only a capable member hears of it
    let mut old = connect(&client, addr, OLD, room_id, Join::Caps0).await;
    old.raw(Duration::from_secs(3)).await.unwrap();
    sharer.announce(MOTION, StreamKind::Motion, 7).await;
    await_room_state(&registry, room_id, "motion", |r| r.streams.contains_key(&(SHARER, MOTION))).await;
    let _ = (viewer.drain().await, old.drain().await);
    sharer.send.finish().ok();
    sharer.conn.close(0u32.into(), b"bye");
    await_room_state(&registry, room_id, "gone", |r| r.streams.is_empty()).await;
    assert!(viewer.drain_msgs().await.iter().any(|m| matches!(m, RelayToClient::PresenceDelta { event: PresenceEvent::StreamStopped { stream_id: MOTION, .. } })));
    let old_msgs = old.drain_msgs().await;
    assert!(old_msgs.iter().all(|m| !matches!(m, RelayToClient::PresenceDelta { event: PresenceEvent::StreamStopped { .. } })), "{old_msgs:?}");
}

/// Lab client for the mixed-version checks (`cargo test -p simple-screensharing-server lab_motion_client -- --ignored
/// --nocapture`, with `MOTION_LAB_JOIN=<join link of a running room>`). It is a plain sharer that announces a Video
/// stream, and a Motion stream when the relay acks `MOTION_TAG_HELLO`, and sends datagrams on both for
/// `MOTION_LAB_SECS` (default 20). Prints what the relay told it. The datagram bodies are opaque filler: this
/// checks the relay and the peers' tolerance, not decoding. Not run by default (needs a relay from outside).
#[tokio::test]
#[ignore = "lab: needs MOTION_LAB_JOIN (a running room)"]
async fn lab_motion_client() {
    let link = std::env::var("MOTION_LAB_JOIN").expect("MOTION_LAB_JOIN");
    let secs: u64 = std::env::var("MOTION_LAB_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(20);
    let caps = if std::env::var("MOTION_LAB_CAPS").is_ok_and(|v| v == "0") { Join::Caps0 } else { Join::Motion };
    let mut parts = link.split('|');
    let addr: std::net::SocketAddr = parts.next().unwrap().parse().expect("server addr");
    let room_hex = parts.next().expect("room id");
    let mut room_id: RoomId = [0; 16];
    for (i, b) in room_id.iter_mut().enumerate() {
        *b = u8::from_str_radix(&room_hex[2 * i..2 * i + 2], 16).unwrap();
    }
    let me: ConnId = rand_id();
    let client = insecure_client_endpoint();
    let p = connect(&client, addr, me, room_id, caps).await;
    println!("LAB joined as {me:016x}, caps {}", if caps == Join::Motion { "CAP_MOTION" } else { "none" });
    // control frames the relay sends are printed as they arrive
    let Peer { conn, mut send, mut recv } = Peer { conn: p.conn.clone(), send: p.send, recv: p.recv };
    let printer = tokio::spawn(async move {
        loop {
            let mut len = [0u8; 4];
            if recv.read_exact(&mut len).await.is_err() {
                println!("LAB control stream ended");
                return;
            }
            let mut payload = vec![0u8; u32::from_be_bytes(len) as usize];
            if recv.read_exact(&mut payload).await.is_err() {
                return;
            }
            match decode_control_payload::<RelayToClient>(&payload) {
                Ok(m) => println!("LAB relay says: {m:?}"),
                Err(e) => println!("LAB undecodable frame ({} bytes): {e}", payload.len()),
            }
        }
    });
    // hello, up to 3 s
    let mut acked = false;
    if caps == Join::Motion {
        for _ in 0..10 {
            conn.send_datagram(Bytes::from_static(&[MOTION_TAG_HELLO])).unwrap();
            if let Ok(Ok(d)) = tokio::time::timeout(Duration::from_millis(300), conn.read_datagram()).await
                && d.as_ref() == [MOTION_TAG_ACK]
            {
                acked = true;
                break;
            }
        }
    }
    println!("LAB motion ack: {acked}{}", if acked { "" } else { " (no ack: announcing the video stream only)" });
    send_ctrl(&mut send, &ClientToRelay::AnnounceStream { stream_id: VIDEO, kind: StreamKind::Video, label: "Screen".into(), width: 1280, height: 720 }).await;
    if acked {
        send_ctrl(&mut send, &ClientToRelay::AnnounceStream { stream_id: MOTION, kind: StreamKind::Motion, label: "Screen".into(), width: u16::from(VIDEO), height: 0 }).await;
    }
    let (mut video_in, mut other_in) = (0u32, 0u32);
    let end = tokio::time::Instant::now() + Duration::from_secs(secs);
    let mut frame = 0u32;
    while tokio::time::Instant::now() < end {
        let mk = |stream: u8, n: usize| {
            let h = MediaHeader { version: WIRE_VERSION, flags: 0, conn_id: me, stream_id: stream, frame_id: frame, fragment_index: 0, fragment_count: 1 };
            let mut b = h.pack().to_vec();
            b.extend(std::iter::repeat_n(0x5a, n));
            Bytes::from(b)
        };
        let _ = conn.send_datagram(mk(VIDEO, 600));
        if acked {
            let _ = conn.send_datagram(mk(MOTION, 300));
        }
        frame += 1;
        let tick = tokio::time::sleep(Duration::from_millis(33));
        tokio::pin!(tick);
        loop {
            tokio::select! {
                _ = &mut tick => break,
                d = conn.read_datagram() => match d {
                    Ok(d) if d.len() > MEDIA_HEADER_LEN => video_in += 1,
                    Ok(_) => other_in += 1,
                    Err(e) => { println!("LAB connection lost: {e}"); return; }
                }
            }
        }
    }
    println!("LAB sent {frame} frames on each announced stream; received {video_in} media-sized and {other_in} short datagrams");
    send_ctrl(&mut send, &ClientToRelay::StopStream { stream_id: VIDEO }).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    printer.abort();
}

fn rand_id() -> ConnId {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64;
    t ^ (u64::from(std::process::id()) << 40) | 1 << 63
}
