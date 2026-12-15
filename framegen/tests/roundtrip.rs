//! Viewer-side GPU tests on a device of our own. They skip (pass) when there is no Vulkan GPU. Validation layers are used when installed
//! (`FG_VALIDATION=1`, and the test then fails on any validation message).
#![cfg(target_os = "linux")]
use simple_screensharing_framegen::gpu::validation_count;
use simple_screensharing_framegen::testutil::*;
use simple_screensharing_framegen::{Block, Field};

fn validation() -> bool {
    std::env::var("FG_VALIDATION").map(|v| v == "1").unwrap_or(false)
}

fn rig(w: u32, h: u32) -> Option<Rig> {
    match Rig::new(w, h, validation()) {
        Ok(Some(r)) => Some(r),
        Ok(None) => {
            eprintln!("SKIP: no Vulkan GPU");
            None
        }
        Err(e) => panic!("rig: {e}"),
    }
}

fn pair(w: u32, h: u32, d: i32) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    (synthetic_frame(w, h, 0, 0), synthetic_frame(w, h, 2 * d, d), synthetic_frame(w, h, d, d / 2))
}

#[test]
fn normal_path_makes_a_plausible_middle_frame() {
    let Some(mut r) = rig(640, 360) else { return };
    let (a, b, truth) = pair(640, 360, 6);
    r.set_frames(&a, &b).unwrap();
    let (mid, _) = r.normal(0.5).unwrap();
    let p = psnr(&mid, &truth);
    eprintln!("normal path vs truth: {p:.2} dB");
    assert!(p > 20.0, "psnr {p}");
    assert_eq!(validation_count(), 0, "{:?}", simple_screensharing_framegen::gpu::validation_messages());
}

#[test]
fn export_import_round_trip_matches_the_normal_path() {
    let Some(mut r) = rig(640, 360) else { return };
    let (a, b, _) = pair(640, 360, 6);
    r.set_frames(&a, &b).unwrap();
    let (normal, _) = r.normal(0.5).unwrap();
    for only in [false, true] {
        let (field, _) = r.export(only).unwrap();
        assert_eq!((field.gw, field.gh), r.viewer.grid());
        let (imp, _) = r.import(&field, 0.5).unwrap();
        let p = psnr(&imp, &normal);
        let share = diff_share(&imp, &normal, 12);
        eprintln!("estimate_only={only}: import vs normal {p:.2} dB, {:.3}% pixels differ by > 12", share * 100.0);
        assert!(p > 30.0, "psnr {p}");
    }
    assert_eq!(validation_count(), 0, "{:?}", simple_screensharing_framegen::gpu::validation_messages());
}

#[test]
fn estimate_only_export_equals_full_export() {
    let Some(mut r) = rig(640, 360) else { return };
    let (a, b, _) = pair(640, 360, 6);
    r.set_frames(&a, &b).unwrap();
    let (f1, _) = r.export(false).unwrap();
    let (f2, _) = r.export(true).unwrap();
    assert_eq!(f1, f2);
    // a synthesis after an estimate-only record is refused (no estimate is held)
    let (p, c, o) = (r.prev.view, r.curr.view, r.out.view);
    let v = &mut r.viewer;
    let mut res = Ok(());
    r.gpu
        .submit(|cb| {
            v.begin_frame();
            res = unsafe { v.export_field(cb, p, c, true) }.and_then(|_| unsafe { v.synth(cb, p, c, o, 0.5) });
        })
        .unwrap();
    assert!(res.is_err());
}

#[test]
fn wrong_grid_and_garbage_fields_do_not_crash() {
    let Some(mut r) = rig(640, 360) else { return };
    let (a, b, _) = pair(640, 360, 6);
    r.set_frames(&a, &b).unwrap();
    let (gw, gh) = r.viewer.grid();
    // wrong grid: refused as a value, nothing recorded
    let wrong = Field::zero(gw + 1, gh);
    assert!(matches!(r.import(&wrong, 0.5), Err(simple_screensharing_framegen::Error::WrongGrid { .. })));
    // inconsistent field
    let mut bad = Field::zero(gw, gh);
    bad.dirs[1].pop();
    assert!(r.import(&bad, 0.5).is_err());
    // garbage values: extreme vectors, NaN / inf camera, every flag
    let mut g = Field::zero(gw, gh);
    let mut seed = 0x1234_5678u32;
    let mut rnd = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed
    };
    for d in 0..2 {
        for blk in g.dirs[d].iter_mut() {
            let x = rnd();
            *blk = Block { v1: [(x & 0xFFFF) as u16 as i16, (x >> 16) as u16 as i16], v0: (rnd() & 1 == 1).then(|| [i16::MIN, i16::MAX]), hud: rnd() & 1 == 1 };
        }
    }
    for cam in [[f32::NAN; 6], [f32::INFINITY, 0.0, 0.0, f32::NEG_INFINITY, 1e30, -1e30], [1e9; 6], [0.0; 6]] {
        g.camera = simple_screensharing_framegen::Camera { valid: true, aff: cam };
        let (out, _) = r.import(&g, 0.5).unwrap();
        assert_eq!(out.len(), 640 * 360 * 4);
    }
    // all-extreme corners
    for v in [[i16::MAX, i16::MAX], [i16::MIN, i16::MIN], [i16::MIN, i16::MAX]] {
        for d in 0..2 {
            for blk in g.dirs[d].iter_mut() {
                *blk = Block { v1: v, v0: Some(v), hud: true };
            }
        }
        r.import(&g, 0.25).unwrap();
    }
    // the viewer still works afterwards
    let (n, _) = r.normal(0.5).unwrap();
    assert_eq!(n.len(), 640 * 360 * 4);
    assert_eq!(validation_count(), 0, "{:?}", simple_screensharing_framegen::gpu::validation_messages());
}

#[test]
fn resize_keeps_working() {
    let Some(mut r) = rig(640, 360) else { return };
    for (w, h) in [(640u32, 360u32), (320, 180), (1281, 721), (64, 64), (640, 360)] {
        // new images of the new size
        unsafe { r.viewer.resize(w, h).unwrap() };
        let (p, c, o) = (r.gpu.image_rgba8(w, h).unwrap(), r.gpu.image_rgba8(w, h).unwrap(), r.gpu.image_rgba8(w, h).unwrap());
        let (a, b, _) = pair(w, h, 3);
        r.gpu.upload(&p, &a).unwrap();
        r.gpu.upload(&c, &b).unwrap();
        let v = &mut r.viewer;
        let mut res = Ok(());
        r.gpu
            .submit(|cb| {
                v.begin_frame();
                res = unsafe { v.estimate_local(cb, p.view, c.view) }.and_then(|_| unsafe { v.synth(cb, p.view, c.view, o.view, 0.5) });
            })
            .unwrap();
        res.unwrap();
        let (gw, gh) = r.viewer.grid();
        assert_eq!((gw as u32, gh as u32), (((w + 2) / 4 + 7) / 8, ((h + 2) / 4 + 7) / 8).clone(), "grid for {w}x{h}");
        for i in [p, c, o] {
            r.gpu.destroy_img(i);
        }
    }
    // too small / absurd sizes are errors, not crashes
    assert!(unsafe { r.viewer.resize(8, 8) }.is_err());
    unsafe { r.viewer.resize(640, 360).unwrap() };
    assert_eq!(validation_count(), 0, "{:?}", simple_screensharing_framegen::gpu::validation_messages());
}
