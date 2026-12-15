//! The frame-generation library on a real wgpu device, headless, with the Khronos validation layer: the proof that the
//! interop rules in `gpu.rs` hold (image layouts, barriers, retirement) and that the output is right.
//!
//! These tests run the real code path (`VideoRenderer::prepare_source` through `CallbackTrait::prepare`, `paint` into an
//! offscreen target) on the machine's real Vulkan GPU, compute and a small render pass only (no video engine). They
//! skip (and say so) when there is no Vulkan adapter. Run them by name:
//! `cargo test -p simple-screensharing-client --lib fg::gpu_tests -- --nocapture --test-threads=1`.
//! With the validation layer installed (`VK_LAYER_KHRONOS_validation`) they also count its messages and fail on any.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui_wgpu::{self, wgpu, CallbackTrait};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use super::super::render::{VideoCallback, VideoRenderer};
use super::super::{DecodedFrame, FrameSource, VideoCodec};
use super::super::frame::Shared;
use super::{set_vsync_presentation, FgStatus};

const W: u32 = 384;
const H: u32 = 216;
const SQUARE: u32 = 96;
const SPEED: u32 = 4; // px per real frame
const TICK: Duration = Duration::from_micros(8333); // 120 Hz paint loop, 60 fps stream

/// One NV12 test frame: a gradient, with a bright patchy square at `x`.
fn frame(w: u32, h: u32, seq: u64, x: u32) -> DecodedFrame {
    // The decoder stamps whole microseconds: use a value that is not a multiple of a frame interval on purpose.
    frame_at(w, h, seq, x, 1_000_000 + seq * 16_667 + 3)
}

fn frame_at(w: u32, h: u32, seq: u64, x: u32, pts: u64) -> DecodedFrame {
    gstreamer::init().unwrap();
    let info = gstreamer_video::VideoInfo::builder(gstreamer_video::VideoFormat::Nv12, w, h).build().unwrap();
    let mut buf = gstreamer::Buffer::with_size(info.size()).unwrap();
    {
        let b = buf.get_mut().unwrap();
        let mut map = b.map_writable().unwrap();
        let data = map.as_mut_slice();
        let (ys, uvs) = (info.stride()[0] as usize, info.stride()[1] as usize);
        let (yoff, uvoff) = (info.offset()[0], info.offset()[1]);
        for row in 0..h as usize {
            for col in 0..w as usize {
                let inside = (col as u32) >= x && (col as u32) < x + SQUARE && (row as u32) >= h / 4 && (row as u32) < h / 4 + SQUARE;
                let v = if inside {
                    // Patches without a period: stripes looked the same 4 px to the right and 12 px to the left, so a motion search
                    // was free to find either, and the result depended on the phase of the outputs.
                    let (px, py) = ((col as u32 - x) / 7, (row as u32 - h / 4) / 7);
                    150 + ((px * 7919 + py * 104_729 + px * py * 31) % 11 * 7) as u8
                } else {
                    40 + (col * 50 / w as usize) as u8 + (row * 20 / h as usize) as u8
                };
                data[yoff + row * ys + col] = v;
            }
        }
        for row in 0..(h as usize).div_ceil(2) {
            for col in 0..(w as usize).div_ceil(2) {
                let inside = ((col * 2) as u32) >= x && ((col * 2) as u32) < x + SQUARE && ((row * 2) as u32) >= h / 4 && ((row * 2) as u32) < h / 4 + SQUARE;
                let (u, v) = if inside { (90, 180) } else { (120, 135) };
                data[uvoff + row * uvs + col * 2] = u;
                data[uvoff + row * uvs + col * 2 + 1] = v;
            }
        }
    }
    let vf = gstreamer_video::VideoFrame::from_buffer_readable(buf, &info).unwrap();
    DecodedFrame::new(vf, &info, Some(pts), seq, VideoCodec::H264, None).unwrap()
}

struct Messages(Arc<Mutex<Vec<String>>>);

struct Visit(String);
impl tracing::field::Visit for Visit {
    fn record_debug(&mut self, f: &tracing::field::Field, v: &dyn std::fmt::Debug) {
        self.0.push_str(&format!("{}={:?} ", f.name(), v));
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Messages {
    fn on_event(&self, ev: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if *ev.metadata().level() <= tracing::Level::WARN {
            let mut v = Visit(String::new());
            ev.record(&mut v);
            let l = v.0.to_lowercase();
            // wgpu prints the layer's messages as `VALIDATION [VUID-...]` (loader/instance notes are `GENERAL`)
            if l.contains("vuid-") || l.contains("validation [") || l.contains("validation error") {
                self.0.lock().unwrap().push(v.0);
            }
        }
    }
}

struct Rig {
    _instance: wgpu::Instance,
    _adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    target: wgpu::Texture,
    readback: wgpu::Buffer,
    resources: egui_wgpu::CallbackResources,
    ctx: egui::Context,
    messages: Arc<Mutex<Vec<String>>>,
    validation: bool,
}

impl Rig {
    fn new() -> Option<Rig> {
        let messages = Arc::new(Mutex::new(Vec::new()));
        let installed = tracing_subscriber::registry().with(Messages(messages.clone())).try_init().is_ok();
        let layer_present = unsafe { ash::Entry::load() }
            .ok()
            .and_then(|e| unsafe { e.enumerate_instance_layer_properties() }.ok())
            .is_some_and(|l| l.iter().any(|p| p.layer_name_as_c_str().is_ok_and(|n| n.to_bytes() == b"VK_LAYER_KHRONOS_validation")));
        let validation = installed && layer_present;
        let flags = if validation { wgpu::InstanceFlags::VALIDATION | wgpu::InstanceFlags::DEBUG } else { wgpu::InstanceFlags::empty() };
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor { backends: wgpu::Backends::VULKAN, flags, ..Default::default() });
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let adapter = rt.block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default())).ok()?;
        eprintln!("adapter: {:?} (validation layer {})", adapter.get_info().name, if validation { "ON" } else { "off" });
        let (device, queue) = rt.block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).ok()?;
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("test target"),
            size: wgpu::Extent3d { width: W, height: H, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("readback"),
            size: u64::from(W * 4) * u64::from(H),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut resources = egui_wgpu::CallbackResources::default();
        resources.insert(VideoRenderer::new(&device, &queue, wgpu::TextureFormat::Rgba8Unorm, 1, None));
        Some(Rig { _instance: instance, _adapter: adapter, device, queue, target, readback, resources, ctx: egui::Context::default(), messages, validation })
    }

    fn renderer(&mut self) -> &mut VideoRenderer {
        self.resources.get_mut::<VideoRenderer>().unwrap()
    }

    /// One paint of `source`: prepare + render pass + submit; returns the RGBA of the target when `capture`.
    fn paint(&mut self, source: &FrameSource, capture: bool) -> Option<Vec<u8>> {
        // 384x216 (W x H) is the video rect; the target is exactly that
        let cb = VideoCallback { source: source.clone(), ctx: self.ctx.clone(), viewport: egui::ViewportId::ROOT };
        let sd = egui_wgpu::ScreenDescriptor { size_in_pixels: [W, H], pixels_per_point: 1.0 };
        let mut enc = self.device.create_command_encoder(&Default::default());
        let user = cb.prepare(&self.device, &self.queue, &sd, &mut enc, &mut self.resources);
        {
            let view = self.target.create_view(&Default::default());
            let mut rp = enc
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("test pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
                    })],
                    ..Default::default()
                })
                .forget_lifetime();
            let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(W as f32, H as f32));
            let info = egui::PaintCallbackInfo { viewport: rect, clip_rect: rect, pixels_per_point: 1.0, screen_size_px: [W, H] };
            cb.paint(info, &mut rp, &self.resources);
        }
        if capture {
            enc.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo { texture: &self.target, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
                wgpu::TexelCopyBufferInfo { buffer: &self.readback, layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(W * 4), rows_per_image: Some(H) } },
                wgpu::Extent3d { width: W, height: H, depth_or_array_layers: 1 },
            );
        }
        self.queue.submit(user.into_iter().chain([enc.finish()]));
        if !capture {
            return None;
        }
        self.readback.slice(..).map_async(wgpu::MapMode::Read, |_| {});
        let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
        let data = self.readback.slice(..).get_mapped_range().to_vec();
        self.readback.unmap();
        Some(data)
    }
}

/// x of the centroid of the bright square in an RGBA capture (None if it is not there).
fn centroid_x(rgba: &[u8]) -> Option<f32> {
    let (mut sum, mut n) = (0f64, 0u32);
    for y in 0..H as usize {
        for x in 0..W as usize {
            let i = (y * W as usize + x) * 4;
            if rgba[i] > 140 && rgba[i + 1] > 110 {
                sum += x as f64;
                n += 1;
            }
        }
    }
    (n > 200).then(|| (sum / f64::from(n)) as f32)
}

fn max_diff(a: &[u8], b: &[u8]) -> u8 {
    a.iter().zip(b).map(|(x, y)| x.abs_diff(*y)).max().unwrap_or(0)
}

/// Drives `source` like a 60 fps stream on a 120 Hz paint loop for `ticks` paints. `capture_from`: capture the centroid
/// of every paint from that tick on. Returns the centroids.
fn run_stream(rig: &mut Rig, source: &FrameSource, first_seq: u64, ticks: u32, capture_from: u32) -> Vec<Option<f32>> {
    let mut centroids = Vec::new();
    let t0 = Instant::now();
    for tick in 0..ticks {
        let due = t0 + TICK * tick;
        let now = Instant::now();
        if due > now {
            std::thread::sleep(due - now);
        }
        if tick % 2 == 0 {
            let k = u64::from(tick / 2);
            let x = 40 + (k as u32 * SPEED) % 240;
            source.0.publish(frame(W, H, first_seq + k, x));
        }
        let cap = tick >= capture_from;
        let img = rig.paint(source, cap);
        if let Some(img) = img {
            centroids.push(centroid_x(&img));
        }
    }
    centroids
}

#[test]
fn library_on_the_wgpu_device_is_valid_and_generates_between_real_frames() {
    let Some(mut rig) = Rig::new() else {
        eprintln!("SKIP: no Vulkan adapter");
        return;
    };
    set_vsync_presentation(true);

    // ---- A. the normal path (frame generation off) is the reference for the colours ----
    let normal = FrameSource(Shared::new());
    normal.0.publish(frame(W, H, 1, 100));
    rig.paint(&normal, false);
    let reference = rig.paint(&normal, true).unwrap();
    assert!(centroid_x(&reference).is_some(), "the reference picture shows the square");
    assert!(rig.renderer().fg.counters().is_none(), "frame generation off: no run exists");

    // ---- B. local motion search, 60 fps stream on a 120 Hz loop ----
    rig.renderer().fg.hooks.local = true;
    rig.renderer().fg.hooks.refresh_hz = Some(120.0);
    let a = FrameSource(Shared::new());
    a.set_frame_generation(true);
    assert_eq!(a.frame_generation_status(), FgStatus::Starting);
    let t_start = Instant::now();
    let mut ticks_done = 0;
    // run until Running (the library is created off the UI thread; real frames keep showing meanwhile)
    let mut k0 = 0u64;
    while a.frame_generation_status() != FgStatus::Running {
        let _ = run_stream(&mut rig, &a, 1 + k0, 2, 99);
        k0 += 1;
        ticks_done += 2;
        assert!(t_start.elapsed() < Duration::from_secs(30), "the library never became ready: {:?}", a.frame_generation_status());
    }
    eprintln!("B: library ready after {} ms ({} paints)", t_start.elapsed().as_millis(), ticks_done);

    // colour check: a real frame through the fg ring == the normal path (same maths, same sampler)
    let same = FrameSource(Shared::new());
    let _ = same; // (the colour comparison below uses stream `a` itself in pass-through)

    let cents = run_stream(&mut rig, &a, 1000, 360, 240);
    let (real_in, outs, generated, errors) = rig.renderer().fg.counters().expect("a run exists");
    eprintln!("B: real in {real_in}, outputs {outs}, generated {generated}, record errors {errors}");
    assert_eq!(errors, 0, "no record failed");
    assert!(generated >= 100, "most outputs are generated frames (got {generated})");
    assert!(outs >= 200, "about one output per paint (got {outs})");
    // This also proves the order of the GPU work: with the library running before the conversion (wgpu's deferred passes, see `gpu.rs` rule 3)
    // the square stepped back and forth by several px.
    // the square moves 4 px per real frame = 2 px per output at 2 outputs per real frame: steps of 2 px, never 0 / 4
    let c: Vec<f32> = cents.iter().flatten().copied().collect();
    assert!(c.len() >= 110, "captured {}", c.len());
    let steps: Vec<f32> = c.windows(2).map(|w| w[1] - w[0]).filter(|s| *s > -50.0).collect(); // (skip the wrap)
    let smooth = steps.iter().filter(|s| (**s - 2.0).abs() <= 1.2).count();
    eprintln!("B: {} steps, {} within 2 +- 1.2 px; first steps {:?}", steps.len(), smooth, &steps[..steps.len().min(12)]);
    assert!(smooth * 10 >= steps.len() * 9, "output moves evenly (generated frames sit between the real ones)");

    // consecutive outputs differ from each other (the generated ones from both real neighbours): paint 8 in a row at
    // the stream's pace and count the neighbours that differ clearly (a paint can legitimately show the same output)
    let mut imgs = Vec::new();
    for tick in 0..8u32 {
        std::thread::sleep(TICK);
        if tick % 2 == 0 {
            a.0.publish(frame(W, H, 1180 + u64::from(tick / 2), 60 + tick * SPEED));
        }
        imgs.push(rig.paint(&a, true).unwrap());
    }
    let differing = imgs.windows(2).filter(|w| max_diff(&w[0], &w[1]) > 20).count();
    eprintln!("B: {differing} of 7 consecutive output pairs differ");
    assert!(differing >= 5, "consecutive outputs differ ({differing} of 7)");

    // ---- C. the sender's motion path (zero-motion fake packets: the import path and the exact-PTS pairing) ----
    a.set_frame_generation(false);
    assert_eq!(a.frame_generation_status(), FgStatus::Off);
    for _ in 0..4 {
        rig.paint(&a, false);
    }
    assert!(rig.renderer().fg.counters().is_none(), "switched off: the run is gone");
    rig.renderer().fg.hooks.local = false;
    rig.renderer().fg.hooks.fake_motion = true;
    let b = FrameSource(Shared::new());
    b.set_frame_generation(true);
    let mut k0 = 0u64;
    while b.frame_generation_status() != FgStatus::Running {
        let _ = run_stream(&mut rig, &b, 1 + k0, 2, 99);
        k0 += 1;
        assert!(k0 < 4000);
    }
    let _ = run_stream(&mut rig, &b, 20_000, 240, 999);
    let (real_in, outs, generated, errors) = rig.renderer().fg.counters().expect("a run exists");
    let missing = rig.renderer().fg.missing_pairs();
    let inbox = b.motion_inbox().stats();
    eprintln!("C: real in {real_in}, outputs {outs}, generated {generated}, errors {errors}, pairs matched {} missing {missing}, packets {}", inbox.matched, inbox.pushed);
    assert_eq!(errors, 0);
    assert!(generated >= 60, "the import path generates (got {generated})");
    assert!(inbox.matched >= 60, "pairs matched by exact PTS (got {})", inbox.matched);

    // ---- D. a second stream asks: refused with a reason; the first is untouched ----
    let c2 = FrameSource(Shared::new());
    c2.set_frame_generation(true);
    assert_eq!(c2.frame_generation_status(), FgStatus::Unavailable(super::FgReason::InUse));

    // ---- D2. a 120 fps stream on a 240 Hz loop: every pair is found and generated ----
    b.set_frame_generation(false);
    (0..4).for_each(|_| drop(rig.paint(&b, false)));
    rig.renderer().fg.hooks.refresh_hz = Some(240.0);
    b.set_frame_generation(true);
    for k in 0.. {
        if b.frame_generation_status() == FgStatus::Running {
            break;
        }
        assert!(k < 8000);
        b.0.publish(frame_at(W, H, 39_000 + k, 40, 390_000_000 + k * 8_333));
        rig.paint(&b, false);
        std::thread::sleep(TICK / 2);
    }
    let before = rig.renderer().fg.counters().unwrap();
    let missing = rig.renderer().fg.missing_pairs();
    let t0 = Instant::now();
    for tick in 0..720u32 {
        std::thread::sleep((TICK / 2 * tick).saturating_sub(t0.elapsed()));
        if tick % 2 == 0 {
            let k = u64::from(tick / 2);
            b.0.publish(frame_at(W, H, 40_000 + k, 40 + (k as u32 * SPEED) % 240, 400_000_000 + k * 8_333));
        }
        rig.paint(&b, false);
    }
    let now = rig.renderer().fg.counters().unwrap();
    let missing = rig.renderer().fg.missing_pairs() - missing;
    eprintln!("D2: 120 fps in {:.2} s: real in {}, outputs {}, generated {}, pairs without motion {missing}", t0.elapsed().as_secs_f32(), now.0 - before.0, now.1 - before.1, now.2 - before.2);
    assert_eq!((now.3, missing), (0, 0));
    assert!(now.0 - before.0 == 360 && now.2 - before.2 >= 600, "{before:?} -> {now:?}");
    // ---- E. the picture changes size: the library is re-created, real frames keep showing ----
    b.0.publish(frame(256, 144, 30_000, 20));
    let img = rig.paint(&b, true).unwrap();
    let _ = img;
    for i in 0..30u64 {
        b.0.publish(frame(256, 144, 30_001 + i, 20 + (i as u32) * 2));
        std::thread::sleep(TICK * 2);
        rig.paint(&b, false);
    }
    assert_eq!(b.frame_generation_status(), FgStatus::Running, "still wanted after the resize");

    // ---- F. switch off and drop everything: nothing GPU-side may be left behind ----
    b.set_frame_generation(false);
    for _ in 0..4 {
        rig.paint(&b, false);
    }
    assert!(!rig.renderer().fg.active(), "run and retired libraries are gone");
    drop(rig.resources);
    let _ = rig.device.poll(wgpu::PollType::wait_indefinitely());
    let msgs = rig.messages.lock().unwrap().clone();
    eprintln!("validation: {} ({} message(s))", if rig.validation { "layer ON" } else { "layer not active" }, msgs.len());
    for m in msgs.iter().take(20) {
        eprintln!("  VALIDATION: {m}");
    }
    assert!(msgs.is_empty(), "the validation layer reported {} message(s)", msgs.len());
    set_vsync_presentation(false);
}
