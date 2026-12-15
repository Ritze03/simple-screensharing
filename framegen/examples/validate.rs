//! Manual validation on real footage frames (3 consecutive RGBA frames per clip, raw files; see the report of row 237):
//!   cargo run --release -p simple-screensharing-framegen --example validate -- <dir with NAME.rgba and NAME.lossy.rgba> [W H]
//! For each clip: normal path vs the truth (middle frame), export -> import vs the normal path, the HUD-bit variants, the sender's NV12 field,
//! vectors from clean frames on a lossy copy, and GPU times.
#[cfg(target_os = "linux")]
fn main() {
    use simple_screensharing_framegen::testutil::*;
    use simple_screensharing_framegen::*;
    use std::time::Instant;
    let args: Vec<String> = std::env::args().collect();
    let dir = std::path::PathBuf::from(args.get(1).expect("dir"));
    let (w, h): (u32, u32) = (args.get(2).and_then(|s| s.parse().ok()).unwrap_or(1920), args.get(3).and_then(|s| s.parse().ok()).unwrap_or(1080));
    let vram = || -> Option<u64> {
        for e in std::fs::read_dir("/sys/class/drm").ok()? {
            let p = e.ok()?.path().join("device/mem_info_vram_used");
            if let Ok(s) = std::fs::read_to_string(&p) {
                return s.trim().parse().ok();
            }
        }
        None
    };
    let v0 = vram();
    let t0 = Instant::now();
    let Some(mut r) = Rig::new(w, h, std::env::var("FG_VALIDATION").is_ok()).unwrap() else { println!("no GPU"); return };
    println!("device {}; viewer creation (pipelines, cold, no cache): {:.0} ms", r.gpu.ctx.device_name, t0.elapsed().as_secs_f64() * 1e3);
    if let (Some(a), Some(b)) = (v0, vram()) {
        println!("VRAM used by viewer + 3 RGBA images {}x{}: {:.1} MiB (images alone {:.1} MiB)", w, h, (b as f64 - a as f64) / 1048576.0, 3.0 * (w * h * 4) as f64 / 1048576.0);
    }
    let fsz = (w * h * 4) as usize;
    let mut names: Vec<String> = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(".rgba") && !n.ends_with(".lossy.rgba")).map(|n| n.trim_end_matches(".rgba").to_string()).collect();
    names.sort();
    let mut s = Sender::new(&SenderConfig { validation: std::env::var("FG_VALIDATION").is_ok(), ..Default::default() }).expect("sender");
    let t1 = Instant::now();
    s.prepare(w, h).unwrap();
    println!("sender prepare (Nv12 pipelines, cold): {:.0} ms", t1.elapsed().as_secs_f64() * 1e3);
    let mut sums = [0f64; 4];
    for n in &names {
        let data = std::fs::read(dir.join(format!("{n}.rgba"))).unwrap();
        let lossy = std::fs::read(dir.join(format!("{n}.lossy.rgba"))).unwrap();
        let fr = |d: &[u8], i: usize| d[i * fsz..(i + 1) * fsz].to_vec();
        let (f0, f1, f2) = (fr(&data, 0), fr(&data, 1), fr(&data, 2));
        // pair (f0, f2) with truth f1 (a 120 fps source: f1 is the true middle); also the adjacent pair (f0, f1)
        r.set_frames(&f0, &f2).unwrap();
        let (normal, ms_normal) = r.normal(0.5).unwrap();
        let (field, ms_exp) = r.export(true).unwrap();
        let (imp, ms_imp) = r.import(&field, 0.5).unwrap();
        let mut hud1 = field.clone();
        hud1.dirs.iter_mut().for_each(|d| d.iter_mut().for_each(|b| b.hud = true));
        let mut hud0 = field.clone();
        hud0.dirs.iter_mut().for_each(|d| d.iter_mut().for_each(|b| b.hud = false));
        let (i1, _) = r.import(&hud1, 0.5).unwrap();
        let (i0, _) = r.import(&hud0, 0.5).unwrap();
        let share_hud = field.dirs.iter().flatten().filter(|b| b.hud).count() as f64 / (2 * field.dirs[0].len()) as f64;
        let share_v0 = field.dirs.iter().flatten().filter(|b| b.v0.is_some()).count() as f64 / (2 * field.dirs[0].len()) as f64;
        // the sender's NV12 field
        let (ya, uva) = rgba_to_nv12(w, h, &f0);
        let (yb, uvb) = rgba_to_nv12(w, h, &f2);
        s.reset();
        s.estimate_memory(w, h, &ya, w as usize, &uva, w as usize).unwrap();
        let sf = s.estimate_memory(w, h, &yb, w as usize, &uvb, w as usize).unwrap().unwrap();
        let (isf, _) = r.import(&sf, 0.5).unwrap();
        // lossy images, clean vectors
        let (l0, l2) = (fr(&lossy, 0), fr(&lossy, 2));
        r.set_frames(&l0, &l2).unwrap();
        let (lnormal, _) = r.normal(0.5).unwrap();
        let (limp, _) = r.import(&field, 0.5).unwrap();
        let (lsf, _) = r.import(&sf, 0.5).unwrap();
        let truth = &f1;
        let d = |a: &[u8], b: &[u8]| format!("{:5.2} dB / {:5.2}%", psnr(a, b), 100.0 * diff_share(a, b, 12));
        println!("== {n}: blocks with v0 {:.1}%, hud bit {:.1}%", share_v0 * 100.0, share_hud * 100.0);
        println!("   normal vs truth:            {}", d(&normal, truth));
        println!("   import(RGBA field) vs truth {}", d(&imp, truth));
        println!("   import vs normal:           {}", d(&imp, &normal));
        println!("   import hud=all1 vs normal:  {}   hud=all0 vs normal: {}", d(&i1, &normal), d(&i0, &normal));
        println!("   import(sender NV12 field) vs normal: {}   vs truth {}", d(&isf, &normal), d(&isf, truth));
        println!("   lossy frames: clean-vector import vs lossy normal {}; sender field {}; (lossy normal vs truth {})", d(&limp, &lnormal), d(&lsf, &lnormal), d(&lnormal, truth));
        println!("   GPU ms: normal(est+synth) {ms_normal:.2}, export est-only {ms_exp:.2}, import(est+synth) {ms_imp:.2}");
        sums[0] += psnr(&imp, &normal);
        sums[1] += psnr(&isf, &normal);
        sums[2] += 1.0;
    }
    // timings of the pieces at this size (the last clip's frames, warm)
    let data = std::fs::read(dir.join(format!("{}.rgba", names[0]))).unwrap();
    r.set_frames(&data[0..fsz], &data[2 * fsz..3 * fsz]).unwrap();
    let (field, _) = r.export(true).unwrap();
    let med = |mut v: Vec<f64>| { v.sort_by(|a, b| a.partial_cmp(b).unwrap()); v[v.len() / 2] };
    let mut e = vec![]; let mut i = vec![]; let mut nrm = vec![];
    for _ in 0..21 {
        e.push(r.export(true).unwrap().1);
        i.push(r.import(&field, 0.5).unwrap().1);
        nrm.push(r.normal(0.5).unwrap().1);
    }
    let sy = r.synth_ms(&field, 4).unwrap();
    println!("median GPU ms @{w}x{h}: estimate+export (search only) {:.2}; import estimate+synth {:.2}; synth alone {:.2}; local estimate+synth {:.2}", med(e), med(i), sy, med(nrm));
    r.viewer.set_profiling(true);
    let _ = r.import(&field, 0.5).unwrap();
    println!("import profile: {:?}", r.viewer.read_timings().iter().map(|t| format!("{} {:.2}", t.name, t.ms)).collect::<Vec<_>>());
    let _ = r.normal(0.5).unwrap();
    println!("local profile: {:?}", r.viewer.read_timings().iter().map(|t| format!("{} {:.2}", t.name, t.ms)).collect::<Vec<_>>());
    // sender time
    let (ya, uva) = rgba_to_nv12(w, h, &data[0..fsz]);
    let (yb, uvb) = rgba_to_nv12(w, h, &data[2 * fsz..3 * fsz]);
    s.set_profiling(true);
    let mut wall = vec![];
    for _ in 0..21 {
        s.reset();
        s.estimate_memory(w, h, &ya, w as usize, &uva, w as usize).unwrap();
        let t = Instant::now();
        s.estimate_memory(w, h, &yb, w as usize, &uvb, w as usize).unwrap();
        wall.push(t.elapsed().as_secs_f64() * 1e3);
    }
    println!("sender (NV12, memory upload, copy + estimate-only + readback) wall ms median {:.2}; profile {:?}", med(wall), s.read_timings().iter().map(|(n, m)| format!("{n} {m:.2}")).collect::<Vec<_>>());
    println!("validation messages: {}", simple_screensharing_framegen::gpu::validation_count());
    let _ = sums;
}
#[cfg(not(target_os = "linux"))]
fn main() {}
