use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::net::{build_client_endpoint, ClientEvent, ScreenshareClient};
use crate::protocol::motion as wire;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "lab: needs MOTION_LAB_JOIN (a running room with a sharer that offers motion data)"]
async fn lab_motion_probe() {
    let link = std::env::var("MOTION_LAB_JOIN").expect("MOTION_LAB_JOIN");
    let secs: u64 = std::env::var("MOTION_LAB_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(20);
    let wait_secs: u64 = std::env::var("MOTION_LAB_WAIT").ok().and_then(|s| s.parse().ok()).unwrap_or(60);
    let video_only = std::env::var("MOTION_LAB_VIDEO_ONLY").is_ok_and(|v| v == "1");
    let endpoint = build_client_endpoint().unwrap();
    let (client, snapshot, mut events) = ScreenshareClient::connect(&endpoint, &link, "motion-probe").await.unwrap();
    println!("LAB joined; relay motion support at join: {:?}; streams in the snapshot: {:?}", client.motion_relay_support(), snapshot.streams.iter().map(|s| (s.owner, s.stream_id, s.kind)).collect::<Vec<_>>());
    assert!(snapshot.streams.iter().all(|s| s.kind != crate::protocol::StreamKind::Motion), "a Motion stream leaked into the snapshot");

    // wait for a Motion stream (and note every event meanwhile: none may mention a Motion stream)
    let mut video: Option<(u64, u8)> = snapshot.streams.iter().find(|s| s.kind == crate::protocol::StreamKind::Video).map(|s| (s.owner, s.stream_id));
    let start = Instant::now();
    let target = loop {
        while let Ok(ev) = events.try_recv() {
            if let ClientEvent::PresenceDelta(crate::protocol::PresenceEvent::StreamStarted(info)) = &ev {
                assert_ne!(info.kind, crate::protocol::StreamKind::Motion, "a Motion stream leaked into an event");
                if info.kind == crate::protocol::StreamKind::Video {
                    video = Some((info.owner, info.stream_id));
                }
            }
        }
        if let Some((o, v)) = video
            && let Some(m) = client.motion_stream_of(o, v)
        {
            break Some((o, v, m));
        }
        if start.elapsed() > Duration::from_secs(wait_secs) {
            break None;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let Some((owner, video_id, minfo)) = target else {
        println!("LAB no Motion stream appeared within {wait_secs} s (video stream: {video:?}); directory: {:?}", client.motion().streams());
        if video_only {
            return;
        }
        panic!("no motion stream");
    };
    println!("LAB found: owner {owner:016x} video stream {video_id}, Motion stream {} label {:?}", minfo.stream_id, minfo.label);
    client.subscribe(owner, video_id).await.unwrap();
    let rx = if video_only { None } else { Some(client.subscribe_motion(owner, video_id).await.unwrap()) };

    let video_pts = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(u64, Instant)>::new()));
    let vp = video_pts.clone();
    let drain = tokio::spawn(async move {
        while let Some(ev) = events.recv().await {
            if let ClientEvent::MediaFrame(f) = ev
                && f.stream_id == video_id
                && f.conn_id == owner
            {
                vp.lock().unwrap().push((f.pts, Instant::now()));
            }
        }
    });
    let packets = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(u64, wire::Field, usize, Instant)>::new()));
    let (pk, errors) = (packets.clone(), std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0)));
    let e2 = errors.clone();
    let reader = rx.map(|rx| {
        std::thread::spawn(move || {
            while let Ok(f) = rx.recv() {
                match wire::decode(&f.payload) {
                    Ok(field) => pk.lock().unwrap().push((f.pts_us, field, f.payload.len(), Instant::now())),
                    Err(_) => {
                        e2.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            }
        })
    });
    let t0 = Instant::now();
    tokio::time::sleep(Duration::from_secs(secs)).await;
    let span = t0.elapsed().as_secs_f64();
    if !video_only {
        client.unsubscribe_motion(owner, video_id).await.unwrap();
    }
    client.unsubscribe(owner, video_id).await.unwrap();
    drain.abort();
    drop(client);
    if let Some(r) = reader {
        let _ = r.join();
    }

    let video = video_pts.lock().unwrap().clone();
    let packets = packets.lock().unwrap().clone();
    println!("LAB video frames received: {} ({:.1} fps); motion packets: {} ({:.1} /s); decode errors: {}", video.len(), video.len() as f64 / span, packets.len(), packets.len() as f64 / span, errors.load(std::sync::atomic::Ordering::Relaxed));
    if video_only {
        return;
    }
    // index of every received video frame by wire PTS, in arrival order
    let index: HashMap<u64, usize> = video.iter().enumerate().map(|(i, (p, _))| (*p, i)).collect();
    let (mut both, mut consecutive, mut curr_only, mut none) = (0, 0, 0, 0);
    let mut bytes = Vec::new();
    let mut lag_ms = Vec::new();
    for (curr, f, len, at) in &packets {
        bytes.push(*len);
        let prev = curr.wrapping_sub(f.prev_delta_us as u64);
        match (index.get(&prev), index.get(curr)) {
            (Some(p), Some(c)) => {
                both += 1;
                if *c == *p + 1 {
                    consecutive += 1;
                }
                lag_ms.push(at.duration_since(video[*c].1).as_secs_f64() * 1000.0);
            }
            (_, Some(_)) => curr_only += 1,
            _ => none += 1,
        }
    }
    bytes.sort_unstable();
    let total: usize = bytes.iter().sum();
    lag_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let pct = |n: usize| if packets.is_empty() { 0.0 } else { n as f64 * 100.0 / packets.len() as f64 };
    println!(
        "LAB packets matching two received video frames: {both}/{} ({:.1} %), of them consecutive in arrival order: {consecutive} ({:.1} %); curr only {curr_only}, neither {none}",
        packets.len(),
        pct(both),
        pct(consecutive)
    );
    if !bytes.is_empty() {
        println!(
            "LAB packet size: mean {} B, median {} B, p95 {} B, max {} B; {:.2} Mbit/s over {span:.1} s; packet arrival minus its frame's arrival: median {:.1} ms, p95 {:.1} ms",
            total / bytes.len(),
            bytes[bytes.len() / 2],
            bytes[bytes.len() * 95 / 100],
            bytes[bytes.len() - 1],
            total as f64 * 8.0 / span / 1e6,
            lag_ms.get(lag_ms.len() / 2).copied().unwrap_or(0.0),
            lag_ms.get(lag_ms.len() * 95 / 100).copied().unwrap_or(0.0),
        );
    }
    assert!(consecutive > 0, "no motion packet matched two consecutive video frames");
}
