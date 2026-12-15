use super::*;
use crate::motion::{Field, decode, encode};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

const W: u16 = 1920;
const H: u16 = 1080;

fn put(b: &mut [u32], w: u16, x: usize, y: usize, on: bool) {
    let i = y * stride(w) + x / 32;
    if on { b[i] |= 1 << (x % 32) } else { b[i] &= !(1 << (x % 32)) }
}

/// Letter-like 8x12 glyphs: strokes, not noise.
fn glyph(b: &mut [u32], x: usize, y: usize, c: usize) {
    for gy in 0..12usize {
        for gx in 0..8usize {
            let on = match c % 10 {
                0 => gx < 2 || gx > 5 || gy < 2 || gy > 9,
                1 => (3..5).contains(&gx),
                2 => gy % 5 < 2,
                3 => gx > 5 || gy % 5 < 2,
                4 => gx > 5 || (gy > 5 && gy < 8) || (gx < 2 && gy < 8),
                5 => gx < 2 || gy > 9,
                6 => (gx * 12 / 8).abs_diff(gy) < 2,
                7 => gy < 2 || (3..5).contains(&gx),
                8 => gx < 2 || (gy > 4 && gy < 7) || gx > 5,
                _ => gx < 2 || gy < 2 || (gy > 4 && gy < 7),
            };
            put(b, W, x + gx, y + gy, on);
        }
    }
}

fn hud() -> Vec<u32> {
    let mut b = vec![0; stride(W) * H as usize];
    for i in 0..9 {
        put(&mut b, W, 960 + i, 540, true);
        put(&mut b, W, 964, 536 + i, true);
    }
    for (x, y, n) in [(40, 30, 30), (40, 50, 22), (1500, 30, 34), (1500, 50, 30), (60, 1000, 16), (1700, 1000, 18), (800, 1040, 26)] {
        for i in 0..n {
            glyph(&mut b, x + i * 10, y, i * 7 + x + y);
        }
    }
    for x in 40..300 {
        for y in [960, 961, 980, 981] {
            put(&mut b, W, x, y, true);
        }
    }
    b
}

fn packet(u: UiUpdate, w: u16, h: u16) -> Vec<u8> {
    let mut f = Field::zeroed(w, h);
    f.prev_delta_us = 16_667;
    f.ui = Some(u);
    let b = encode(&f);
    assert_eq!(decode(&b).unwrap(), f);
    b
}

fn subset(v: &UiView, truth: &[u32], what: &str) {
    assert!(v.bits().iter().zip(truth).all(|(a, b)| a & !b == 0), "{what}: the viewer holds a pixel that is no interface");
}

#[test]
fn a_still_hud_arrives_whole_and_is_cheap() {
    let (b, mut s, mut v) = (hud(), UiSender::new(W, H, 7), UiView::new(W, H));
    let base = encode(&Field { prev_delta_us: 16_667, ..Field::zeroed(W, H) }).len();
    let (mut whole_at, mut later) = (None, 0);
    for i in 0..240 {
        let p = packet(s.update(&b).unwrap(), W, H);
        v.apply(decode(&p).unwrap().ui.as_ref().unwrap());
        subset(&v, &b, "still");
        if v.bits() == b && whole_at.is_none() {
            whole_at = Some(i);
        }
        if i >= 60 {
            later += p.len() - base;
        }
    }
    let kbit = later as f64 / 180.0 * 8.0 * 60.0 / 1000.0;
    eprintln!("whole after {whole_at:?} packets; steady {kbit:.0} kbit/s at 60 fps");
    assert!(whole_at.unwrap() < 20 && v.bits() == b);
    assert!(kbit < 200.0, "{kbit}");
}

#[test]
fn counters_loss_joins_and_late_packets_never_leave_a_wrong_pixel() {
    let mut r = Rng(0x1234_5678_9ABC);
    let mut b = hud();
    let mut s = UiSender::new(W, H, u32::MAX - 40); // the number wraps on the way
    let mut views: Vec<UiView> = (0..4).map(|_| UiView::new(W, H)).collect();
    let mut old: Option<UiUpdate> = None;
    let mut bytes = 0;
    for i in 0..1500usize {
        if i % 6 == 0 {
            glyph(&mut b, 1700, 1000, r.below(10)); // a timer
            glyph(&mut b, 1710, 1000, r.below(10));
        }
        if i % 90 == 0 {
            let on = i % 180 == 0; // a panel opens and closes
            for y in 300..420 {
                for x in 300..500 {
                    put(&mut b, W, x, y, on && (x % 9 < 2 || y % 13 < 2));
                }
            }
        }
        let u = s.update(&b).unwrap();
        bytes += packet(u.clone(), W, H).len();
        for (k, v) in views.iter_mut().enumerate() {
            let lost = match k {
                0 => false,
                1 => r.below(20) == 0,
                2 => i % 100 < 10 + (i / 100) * 5, // holes of 10 to 80 packets, the first also a late join
                _ => r.below(2) == 0,
            };
            if !lost {
                v.apply(&u);
                subset(v, &b, &format!("view {k} packet {i}"));
            }
        }
        if let Some(o) = &old {
            views[0].apply(o); // a late one
            subset(&views[0], &b, "late");
        }
        old = Some(u);
    }
    eprintln!("busy HUD: {:.0} kbit/s at 60 fps with the empty field", bytes as f64 / 1500.0 * 480.0 / 1000.0);
    for _ in 0..=REFRESH + WAITED as usize {
        let u = s.update(&b).unwrap();
        views.iter_mut().for_each(|v| v.apply(&u));
    }
    for (k, v) in views.iter().enumerate() {
        assert!(v.bits() == b, "view {k} is not whole again a second after the last loss");
    }
}

#[test]
fn a_restarted_sender_never_mixes_with_the_run_before() {
    let a = hud();
    let empty = vec![0; a.len()];
    let (mut s, mut v) = (UiSender::new(W, H, 1000), UiView::new(W, H));
    (0..100).for_each(|_| v.apply(&s.update(&a).unwrap()));
    assert!(v.bits() == a);
    let mut s = UiSender::new(W, H, 90_000);
    v.apply(&s.update(&empty).unwrap());
    assert!(v.bits() == empty);
}

/// The camera stands still, the whole textured scene counts as interface; then it moves again.
#[test]
fn the_budget_holds_whatever_the_picture_does() {
    let mut r = Rng(99);
    let n = stride(W) * H as usize;
    let noise: Vec<u32> = (0..n).map(|_| r.next() as u32).collect();
    let h = hud();
    let (mut s, mut v) = (UiSender::new(W, H, 0), UiView::new(W, H));
    let base = encode(&Field { prev_delta_us: 16_667, ..Field::zeroed(W, H) }).len();
    let (mut sum, mut max) = (0, 0);
    for i in 0..600 {
        let b: Vec<u32> = match i / 100 % 3 {
            0 => h.clone(),
            1 => noise.iter().zip(&h).enumerate().map(|(k, (a, b))| if k < n / 2 { a | b } else { *b }).collect(),
            _ => (0..n).map(|k| noise[(k + i) % n]).collect(),
        };
        let p = packet(s.update(&b).unwrap(), W, H);
        v.apply(decode(&p).unwrap().ui.as_ref().unwrap());
        subset(&v, &b, "flood");
        sum += p.len() - base;
        max = max.max(p.len() - base);
    }
    eprintln!("worst case: {} B per packet, at most {max} B", sum / 600);
    assert!(sum / 600 < REFILL as usize * 2 && max < 9000, "{} {max}", sum / 600);
}

#[test]
fn odd_sizes_and_wrong_masks() {
    let mut r = Rng(5);
    for (w, h) in [(16u16, 16u16), (33, 47), (1366, 768), (1920, 17), (8192, 4320)] {
        let mut b = vec![0u32; stride(w) * h as usize];
        for _ in 0..500 {
            put(&mut b, w, r.below(w as usize), r.below(h as usize), true);
        }
        let (mut s, mut v) = (UiSender::new(w, h, 0), UiView::new(w, h));
        assert!(s.update(&b[1..]).is_none());
        for _ in 0..150 {
            let p = packet(s.update(&b).unwrap(), w, h);
            v.apply(decode(&p).unwrap().ui.as_ref().unwrap());
            subset(&v, &b, "odd");
        }
        assert!(w == 8192 || v.bits() == b, "{w}x{h}");
        // bits a foreign sender sets outside the picture stay out
        let t = tiles_for(w, h);
        v.apply(&UiUpdate { seq: 9_000_000, tiles: vec![((t.0 * t.1 - 1) as u16, [u32::MAX; TILE])], lost: vec![] });
        let inside: u32 = v.bits().iter().map(|x| x.count_ones()).sum();
        assert_eq!(inside as usize, (w as usize - (t.0 - 1) * TILE) * (h as usize - (t.1 - 1) * TILE));
    }
}

#[test]
fn truncated_flipped_and_random_masks_never_panic() {
    let mut r = Rng(0xFEED_BEEF);
    let mut s = UiSender::new(W, H, 3);
    let mut b = hud();
    for i in 0..12 {
        glyph(&mut b, 60, 1000, i);
        s.update(&b).unwrap();
    }
    glyph(&mut b, 60, 1000, 3);
    let good = packet(s.update(&b).unwrap(), W, H);
    assert_eq!(good[0], super::super::VERSION);
    for len in 0..good.len() {
        assert!(decode(&good[..len]).is_err(), "{len} of {}", good.len());
    }
    let mut v = UiView::new(W, H);
    let (mut ok, mut worst) = (0, std::time::Duration::ZERO);
    for i in 0..6000usize {
        let mut p = good.clone();
        if i % 3 == 0 {
            p.truncate(18 + r.below(good.len() - 18));
            (0..r.below(3000)).for_each(|_| p.push(r.next() as u8));
        }
        for _ in 0..1 + r.below(4) {
            let k = 14 + r.below(p.len() - 14);
            p[k] = r.next() as u8;
        }
        let t = std::time::Instant::now();
        let d = decode(&p);
        worst = worst.max(t.elapsed());
        if let Ok(f) = d {
            ok += 1;
            let u = f.ui.expect("version 2 carries a mask");
            assert!(u.tiles.len() <= MAX_TILES);
            v.apply(&u);
        }
    }
    eprintln!("{ok} of 6000 damaged packets still decoded; slowest {worst:?}");
}

#[test]
fn timing() {
    let mut r = Rng(1);
    let (mut b, mut s, mut v) = (hud(), UiSender::new(W, H, 0), UiView::new(W, H));
    let mut t = [0f64; 4];
    for _ in 0..300 {
        glyph(&mut b, 1700, 1000, r.below(10));
        let c = std::time::Instant::now();
        let u = s.update(&b).unwrap();
        t[0] += c.elapsed().as_secs_f64();
        let f = Field { ui: Some(u), ..Field::zeroed(W, H) };
        let c = std::time::Instant::now();
        let p = encode(&f);
        t[1] += c.elapsed().as_secs_f64();
        let c = std::time::Instant::now();
        let g = decode(&p).unwrap();
        t[2] += c.elapsed().as_secs_f64();
        let c = std::time::Instant::now();
        v.apply(&g.ui.unwrap());
        t[3] += c.elapsed().as_secs_f64();
    }
    eprintln!("ms per packet: update {:.3}, encode {:.3}, decode {:.3}, apply {:.3}", t[0] / 0.3, t[1] / 0.3, t[2] / 0.3, t[3] / 0.3);
}
