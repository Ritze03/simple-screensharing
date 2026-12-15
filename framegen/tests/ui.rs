//! "Whole screen V2": a still HUD and crosshair over a fast pan stay whole in the generated pictures, with the mask from the streamer's clean frames
//! and the viewer's frames damaged like a lossy codec does. Skips without a Vulkan GPU; `FG_VALIDATION=1` fails on any validation message.
#![cfg(target_os = "linux")]
use simple_screensharing_framegen::gpu::{validation_count, validation_messages};
use simple_screensharing_framegen::testutil::*;
use simple_screensharing_framegen::{Error, Field, Sender, SenderConfig, UiSource, Viewer, ui_stride};

fn validation() -> bool {
    std::env::var("FG_VALIDATION").map(|v| v == "1").unwrap_or(false)
}
fn checked() {
    if validation() {
        assert_eq!(validation_count(), 0, "{:?}", validation_messages());
    }
}

/// Is (x, y) a HUD pixel: a crosshair with a gap in the middle, two rows of glyph-like strokes, a thin frame.
fn hud(w: i32, h: i32, x: i32, y: i32) -> bool {
    let (cx, cy) = (x - w / 2, y - h / 2);
    let cross = (cx.abs() <= 1 && (4..14).contains(&cy.abs())) || (cy.abs() <= 1 && (4..14).contains(&cx.abs()));
    let text = (40..400).contains(&x) && [(100, 0), (h - 60, 1)].iter().any(|&(top, k)| {
        let (gx, gy, c) = ((x - 40) % 12, y - top, (x - 40) / 12 * 7 + k);
        (0..14).contains(&gy) && gx < 9 && match c % 5 {
            0 => !(2..7).contains(&gx) || !(2..12).contains(&gy),
            1 => (4..6).contains(&gx),
            2 => gy % 6 < 2,
            3 => gx < 2 || (6..8).contains(&gy),
            _ => gx > 6 || gy < 2,
        }
    });
    let (bx, by) = (x - (w - 220), y - (h - 70));
    let frame = (0..180).contains(&bx) && (0..24).contains(&by) && (bx < 2 || bx >= 178 || by < 2 || by >= 22);
    cross || text || frame
}

/// Picture `i` of a pan of (`dx`, 2) pixels per frame with the HUD on top.
fn picture(w: u32, h: u32, i: i32, dx: i32) -> Vec<u8> {
    let mut p = synthetic_frame(w, h, i * dx, i * 2);
    for (k, px) in p.chunks_exact_mut(4).enumerate() {
        if hud(w as i32, h as i32, (k as u32 % w) as i32, (k as u32 / w) as i32) {
            px.copy_from_slice(&[245, 250, 240, 255]);
        }
    }
    p
}

/// What a lossy codec leaves: an error of up to 6 levels per pixel plus one per 8x8 block, new in every frame.
fn lossy(p: &[u8], w: u32, seed: u32) -> Vec<u8> {
    let hash = |a: u32, b: u32| {
        let mut v = a.wrapping_mul(0x9E37_79B1) ^ b.wrapping_mul(0x85EB_CA77) ^ seed.wrapping_mul(0xC2B2_AE3D);
        v ^= v >> 15;
        v = v.wrapping_mul(0x2C1B_3C6D);
        v ^ (v >> 13)
    };
    let mut o = p.to_vec();
    for (k, px) in o.chunks_exact_mut(4).enumerate() {
        let (x, y) = (k as u32 % w, k as u32 / w);
        let e = (hash(x, y) % 13) as i32 - 6 + (hash(x / 8 + 9000, y / 8) % 7) as i32 - 3;
        px[..3].iter_mut().for_each(|c| *c = (*c as i32 + e).clamp(0, 255) as u8);
    }
    o
}

/// (share of broken HUD pixels, share of pixels around the crosshair that are far brighter than the true picture: a second crosshair)
fn defects(out: &[u8], truth: &[u8], w: u32, h: u32) -> (f64, f64) {
    let (mut n, mut bad, mut near, mut ghost) = (0u32, 0u32, 0u32, 0u32);
    for (k, (o, t)) in out.chunks_exact(4).zip(truth.chunks_exact(4)).enumerate() {
        let (x, y) = ((k as u32 % w) as i32, (k as u32 / w) as i32);
        let d = (0..3).map(|c| (o[c] as i32 - t[c] as i32).abs()).max().unwrap();
        if hud(w as i32, h as i32, x, y) {
            n += 1;
            bad += u32::from(d > 24);
        } else if (x - w as i32 / 2).abs() < 70 && (y - h as i32 / 2).abs() < 30 {
            near += 1;
            ghost += u32::from(o[..3].iter().zip(t).all(|(a, b)| *a as i32 - *b as i32 > 60));
        }
    }
    (bad as f64 / n as f64, ghost as f64 / near as f64)
}

fn rig(w: u32, h: u32, ui: UiSource) -> Option<Rig> {
    match Rig::with_ui(w, h, validation(), ui) {
        Ok(Some(r)) => Some(r),
        Ok(None) => {
            eprintln!("SKIP: no Vulkan GPU");
            None
        }
        Err(e) => panic!("rig: {e}"),
    }
}

/// The picture in the middle of the pair in `r`, with or without a mask, and its GPU time.
fn middle(r: &mut Rig, f: &Field, mask: Option<&[u32]>) -> (Vec<u8>, f64) {
    let (p, c, o) = (r.prev.view, r.curr.view, r.out.view);
    let v = &mut r.viewer;
    let mut res = Ok(());
    let ms = r
        .gpu
        .submit_timed(|cb| {
            v.begin_frame();
            res = (|| -> Result<(), Error> {
                match mask {
                    Some(m) => unsafe { v.import_ui(cb, p, c, m, Viewer::RIM_THRESHOLD)? },
                    None => v.no_ui(p, c),
                }
                unsafe { v.estimate_import(cb, p, c, f)? };
                unsafe { v.synth(cb, p, c, o, 0.5) }
            })();
        })
        .unwrap();
    res.unwrap();
    (r.gpu.download(&r.out).unwrap(), ms)
}

#[test]
fn a_still_hud_over_a_fast_pan_stays_whole() {
    let (w, h, dx) = (1280u32, 720u32, 22);
    let Ok(mut s) = Sender::new(&SenderConfig { validation: validation(), ..Default::default() }) else { return eprintln!("SKIP: no sender") };
    let Some(mut r) = rig(w, h, UiSource::Mask) else { return };
    let Some(mut plain) = rig(w, h, UiSource::Off) else { return };
    let mut field = None;
    for i in 0..16 {
        let (y, uv) = rgba_to_nv12(w, h, &picture(w, h, 2 * i, dx));
        field = s.estimate_memory(w, h, &y, w as usize, &uv, w as usize).unwrap();
    }
    let field = field.unwrap();
    let mask = s.ui_mask().unwrap().to_vec();
    // what the streamer found: (almost) the whole HUD and nothing else
    let (mut found, mut total, mut other) = (0, 0, 0);
    for y in 0..h as i32 {
        for x in 0..w as i32 {
            let m = mask[y as usize * ui_stride(w) + x as usize / 32] >> (x & 31) & 1 != 0;
            let near = (-1..=1).any(|a| (-1..=1).any(|b| hud(w as i32, h as i32, x + a, y + b)));
            total += usize::from(hud(w as i32, h as i32, x, y));
            found += usize::from(m && hud(w as i32, h as i32, x, y));
            // (`synthetic_frame` has a still chequered box of its own in the corner)
            let corner = x <= 8 + w as i32 / 6 && y <= 8 + h as i32 / 12;
            other += usize::from(m && !near && !corner);
        }
    }
    let (a, b) = (lossy(&picture(w, h, 28, dx), w, 1), lossy(&picture(w, h, 30, dx), w, 2));
    let truth = picture(w, h, 29, dx);
    r.set_frames(&a, &b).unwrap();
    plain.set_frames(&a, &b).unwrap();
    let (with, _) = middle(&mut r, &field, Some(&mask));
    let (without, _) = middle(&mut r, &field, None);
    let (off, _) = plain.import(&field, 0.5).unwrap();
    if let Some(d) = std::env::var_os("FG_TEST_DUMP") {
        for (n, p) in [("with", &with), ("off", &off), ("truth", &truth)] {
            std::fs::write(std::path::Path::new(&d).join(format!("{n}.rgba")), p).unwrap();
        }
    }
    let (dw, d0) = (defects(&with, &truth, w, h), defects(&off, &truth, w, h));
    eprintln!("mask: {found} of {total} HUD pixels, {other} others; broken HUD pixels {:.2} % (off {:.2} %), second crosshair {:.2} % (off {:.2} %)", dw.0 * 100.0, d0.0 * 100.0, dw.1 * 100.0, d0.1 * 100.0);
    assert!(found * 100 >= total * 97, "{found} of {total}");
    assert!(other * 1000 < total, "{other} pixels that are no HUD");
    assert!(without == off, "a pair without a mask must be exactly the unprotected picture");
    assert!(d0.0 > 0.05, "the unprotected picture should show the defect this test is about: {d0:?}");
    assert!(dw.0 < 0.01 && dw.1 < 0.005, "{dw:?}");
    // the picture outside the HUD is not touched by the protection
    assert!(psnr(&with, &truth) > psnr(&off, &truth));
    checked();
}

/// The viewer's own search (the dev switch `SSS_FG_SOURCE=local`): every frame observed in order, in turn in two images.
#[test]
fn the_viewers_own_search_protects_too() {
    let (w, h, dx) = (960u32, 540u32, 18);
    let Some(mut r) = rig(w, h, UiSource::Search { threshold: 10.0 }) else { return };
    for i in 0..12 {
        std::mem::swap(&mut r.prev, &mut r.curr);
        r.gpu.upload(&r.curr, &picture(w, h, 2 * i, dx)).unwrap();
        let (v, c) = (&mut r.viewer, r.curr.view);
        let mut res = Ok(());
        r.gpu.submit(|cb| {
            v.begin_frame();
            res = unsafe { v.observe(cb, c) };
        }).unwrap();
        res.unwrap();
    }
    let (mid, _) = r.normal(0.5).unwrap();
    let d = defects(&mid, &picture(w, h, 21, dx), w, h);
    eprintln!("own search: broken HUD pixels {:.2} %, second crosshair {:.2} %", d.0 * 100.0, d.1 * 100.0);
    assert!(d.0 < 0.01 && d.1 < 0.005, "{d:?}");
    checked();
}

#[test]
fn wrong_masks_are_refused() {
    let Some(mut r) = rig(320, 180, UiSource::Mask) else { return };
    let mut res = Ok(());
    let (p, c) = (r.prev.view, r.curr.view);
    let v = &mut r.viewer;
    r.gpu.submit(|cb| res = unsafe { v.import_ui(cb, p, c, &[0; 5], 12.0) }).unwrap();
    assert!(matches!(res, Err(Error::InvalidField(_))));
}

/// 120 frames per second at 1080p, as they would come from a 120 fps share, with the interface search: how long each takes, and that the mean fits.
#[test]
fn it_keeps_up_with_120_pairs_per_second() {
    let (w, h) = (1920u32, 1080u32);
    let Ok(mut s) = Sender::new(&SenderConfig { validation: validation(), ..Default::default() }) else { return eprintln!("SKIP: no sender") };
    let frames: Vec<_> = (0..6).map(|i| rgba_to_nv12(w, h, &picture(w, h, i, 8))).collect();
    let tick = std::time::Duration::from_micros(8333);
    let t0 = std::time::Instant::now();
    let mut ms = vec![];
    for i in 0..360u32 {
        std::thread::sleep((tick * i).saturating_sub(t0.elapsed()));
        let (y, uv) = &frames[i as usize % 6];
        let t = std::time::Instant::now();
        let pair = s.estimate_memory(w, h, y, w as usize, uv, w as usize).unwrap();
        if i > 0 {
            assert!(pair.is_some());
            ms.push(t.elapsed().as_secs_f64() * 1e3);
        }
    }
    let secs = t0.elapsed().as_secs_f64();
    ms.sort_by(f64::total_cmp);
    let mean = ms.iter().sum::<f64>() / ms.len() as f64;
    eprintln!("{} pairs in {secs:.2} s; wall per pair incl. upload and readback: mean {mean:.2} ms, 99 % {:.2}, max {:.2}", ms.len(), ms[ms.len() * 99 / 100], ms[ms.len() - 1]);
    assert!(cfg!(debug_assertions) || mean < 8.3, "{mean} ms per pair");
    checked();
}

/// Prints what it costs, at 1080p and 1440p. Short: 24 frames each.
#[test]
fn cost() {
    for (w, h) in [(1920u32, 1080u32), (2560, 1440)] {
        let frames: Vec<_> = (0..6).map(|i| rgba_to_nv12(w, h, &picture(w, h, i, 16))).collect();
        let med = |mut v: Vec<f64>| { v.sort_by(f64::total_cmp); v[v.len() / 2] };
        let mut gpu = [0.0; 2];
        let mut wall = [0.0; 2];
        let mut last = None;
        for ui in [false, true] {
            let Ok(mut s) = Sender::new(&SenderConfig { ui, validation: validation(), ..Default::default() }) else { return eprintln!("SKIP") };
            let (mut g, mut t) = (vec![], vec![]);
            for i in 0..24 {
                if i == 1 {
                    assert!(s.set_profiling(true));
                }
                let (y, uv) = &frames[i % 6];
                let at = std::time::Instant::now();
                last = s.estimate_memory(w, h, y, w as usize, uv, w as usize).unwrap().or(last);
                if i > 2 {
                    t.push(at.elapsed().as_secs_f64() * 1e3);
                    g.push(s.read_timings().iter().map(|x| x.1).sum::<f64>());
                }
            }
            (gpu[ui as usize], wall[ui as usize]) = (med(g), med(t));
            if ui {
                eprintln!("{w}x{h} streamer stages {:?}", s.read_timings().iter().map(|(n, m)| format!("{n} {m:.2}")).collect::<Vec<_>>());
            }
        }
        let field = last.unwrap();
        let Some(mut r) = rig(w, h, UiSource::Mask) else { return };
        r.set_frames(&picture(w, h, 4, 16), &picture(w, h, 5, 16)).unwrap();
        let mut mask = vec![0u32; ui_stride(w) * h as usize];
        for y in 0..h as i32 {
            for x in 0..w as i32 {
                mask[y as usize * ui_stride(w) + x as usize / 32] |= u32::from(hud(w as i32, h as i32, x, y)) << (x & 31);
            }
        }
        let (mut with, mut without) = (vec![], vec![]);
        for _ in 0..12 {
            without.push(middle(&mut r, &field, None).1);
            with.push(middle(&mut r, &field, Some(&mask)).1);
        }
        eprintln!(
            "{w}x{h}: streamer GPU {:.2} -> {:.2} ms per frame, wall incl. upload {:.2} -> {:.2} ms; viewer GPU per pair with one picture {:.2} -> {:.2} ms",
            gpu[0], gpu[1], wall[0], wall[1], med(without), med(with)
        );
    }
    checked();
}
