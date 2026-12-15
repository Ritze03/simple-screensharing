//! Sender tests (own Vulkan device, NV12). Skip when there is no GPU / no DMA-BUF support.
#![cfg(target_os = "linux")]
use simple_screensharing_framegen::gpu::validation_count;
use simple_screensharing_framegen::testutil::*;
use simple_screensharing_framegen::{Error, Sender, SenderConfig};

fn validation() -> bool {
    std::env::var("FG_VALIDATION").map(|v| v == "1").unwrap_or(false)
}

fn sender() -> Option<Sender> {
    match Sender::new(&SenderConfig { validation: validation(), ..Default::default() }) {
        Ok(s) => Some(s),
        Err(e) => {
            eprintln!("SKIP: {e}");
            None
        }
    }
}

const W: u32 = 640;
const H: u32 = 360;

fn nv12(d: i32) -> (Vec<u8>, Vec<u8>) {
    rgba_to_nv12(W, H, &synthetic_frame(W, H, 2 * d, d))
}

#[test]
fn first_frame_gives_none_then_fields_and_reset_works() {
    let Some(mut s) = sender() else { return };
    let (y0, uv0) = nv12(0);
    let (y1, uv1) = nv12(4);
    assert!(s.estimate_memory(W, H, &y0, W as usize, &uv0, W as usize).unwrap().is_none());
    let f = s.estimate_memory(W, H, &y1, W as usize, &uv1, W as usize).unwrap().expect("a field");
    assert_eq!((f.gw as u32, f.gh as u32), (((W + 2) / 4 + 7) / 8, ((H + 2) / 4 + 7) / 8));
    // the typical vector of dir 0 is the motion of the frame pair: (8, 4) full pixels, in the middle of the picture
    let mid = f.dirs[0][(f.gh as usize / 2) * f.gw as usize + f.gw as usize / 2];
    eprintln!("middle block v1 = {:?}, camera = {:?}", mid.v1, f.camera);
    assert!((mid.v1[0] - 8).abs() <= 2 && (mid.v1[1] - 4).abs() <= 2, "{:?}", mid.v1);
    s.reset();
    assert!(s.estimate_memory(W, H, &y0, W as usize, &uv0, W as usize).unwrap().is_none());
    // a size change resets by itself, and a bad plane is an error value
    assert!(s.estimate_memory(W, H, &y0[..100], W as usize, &uv0, W as usize).is_err());
    let (y2, uv2) = rgba_to_nv12(320, 180, &synthetic_frame(320, 180, 0, 0));
    assert!(s.estimate_memory(320, 180, &y2, 320, &uv2, 320).unwrap().is_none());
    assert!(matches!(s.prepare(4, 4), Err(Error::InvalidFrame(_))));
    if validation() {
        assert_eq!(validation_count(), 0, "{:?}", simple_screensharing_framegen::gpu::validation_messages());
    }
}

#[test]
fn dmabuf_import_gives_the_same_field_as_a_memory_upload() {
    let Some(mut s) = sender() else { return };
    let Some(gpu) = TestGpu::new(validation()) else { return };
    if !s.supports_dmabuf() {
        eprintln!("SKIP: no DMA-BUF import");
        return;
    }
    for prefer_linear in [true, false] {
        let (y0, uv0) = nv12(0);
        let (y1, uv1) = nv12(4);
        let (Some(a), Some(b)) = (gpu.export_nv12(W, H, &y0, &uv0, prefer_linear).unwrap(), gpu.export_nv12(W, H, &y1, &uv1, prefer_linear).unwrap()) else {
            eprintln!("SKIP: cannot export NV12 DMA-BUFs");
            return;
        };
        eprintln!("modifier {:#x}, planes {:?}", a.frame.modifier, a.frame.planes);
        s.reset();
        assert!(s.estimate_dmabuf(&a.frame).unwrap().is_none());
        let via_dmabuf = s.estimate_dmabuf(&b.frame).unwrap().unwrap();
        s.reset();
        s.estimate_memory(W, H, &y0, W as usize, &uv0, W as usize).unwrap();
        let via_memory = s.estimate_memory(W, H, &y1, W as usize, &uv1, W as usize).unwrap().unwrap();
        assert_eq!(via_dmabuf, via_memory, "modifier {:#x}", a.frame.modifier);
    }
    // a wrong modifier is an error value, not a crash; the sender keeps working
    let (y0, uv0) = nv12(0);
    if let Some(mut a) = gpu.export_nv12(W, H, &y0, &uv0, true).unwrap() {
        a.frame.modifier = 0x00ff_ffff_ffff_ffff;
        assert!(s.estimate_dmabuf(&a.frame).is_err());
        a.frame.modifier = 0;
        a.frame.planes[1].fd = -1;
        assert!(s.estimate_dmabuf(&a.frame).is_err());
    }
    if validation() {
        assert_eq!(validation_count(), 0, "{:?}", simple_screensharing_framegen::gpu::validation_messages());
    }
}

#[test]
fn field_from_the_sender_drives_the_viewer() {
    let Some(mut s) = sender() else { return };
    let Some(mut r) = Rig::new(W, H, validation()).unwrap() else { return };
    let (a, b) = (synthetic_frame(W, H, 0, 0), synthetic_frame(W, H, 8, 4));
    let (y0, uv0) = rgba_to_nv12(W, H, &a);
    let (y1, uv1) = rgba_to_nv12(W, H, &b);
    s.estimate_memory(W, H, &y0, W as usize, &uv0, W as usize).unwrap();
    let field = s.estimate_memory(W, H, &y1, W as usize, &uv1, W as usize).unwrap().unwrap();
    r.set_frames(&a, &b).unwrap();
    let (normal, _) = r.normal(0.5).unwrap();
    let (imported, _) = r.import(&field, 0.5).unwrap();
    let truth = synthetic_frame(W, H, 4, 2);
    let (pn, pi, pd) = (psnr(&normal, &truth), psnr(&imported, &truth), psnr(&imported, &normal));
    eprintln!("vs truth: normal {pn:.2} dB, imported (sender field, NV12) {pi:.2} dB; imported vs normal {pd:.2} dB");
    assert!(pi > pn - 3.0);
}
