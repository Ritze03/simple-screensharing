//! Turns the encoder's input frame into a [`TapFrame`]: the NV12 DMA-BUF's modifier and plane layout, plus a reference to the buffer.
//! Called on the encoder's streaming thread, so it only reads metadata (microseconds); the pixels are never touched here.

use std::os::fd::AsRawFd;

use gstreamer as gst;
use gstreamer_allocators as gst_allocators;
use gstreamer_video as gst_video;

use super::dest::TapFrame;

/// What the Vulkan engine needs from the buffer besides the layout: the buffer itself (kept alive until the estimate is done) and the
/// caps it came with (for the verification download).
pub struct Keep {
    pub buffer: gst::Buffer,
    pub caps: gst::Caps,
}

/// The modifier of a `drm-format=NV12:0x...` caps field (no modifier = linear = 0).
pub fn modifier_of(drm_format: &str) -> Option<u64> {
    match drm_format.split_once(':') {
        None => (drm_format == "NV12").then_some(0),
        Some((fourcc, m)) if fourcc == "NV12" => u64::from_str_radix(m.trim_start_matches("0x"), 16).ok(),
        Some(_) => None,
    }
}

/// `None` when this frame cannot be handed to the estimator (not a DMA-BUF NV12, a layout the importer refuses): the caller then
/// marks a gap.
pub fn frame_from_sample(sample: &gst::Sample, buffer: &gst::Buffer, generation: u64, after_gap: bool) -> Option<TapFrame> {
    let pts_us = buffer.pts()?.useconds();
    let caps = sample.caps()?;
    let modifier = modifier_of(caps.structure(0)?.get::<&str>("drm-format").ok()?)?;
    let meta = buffer.meta::<gst_video::VideoMeta>()?;
    if meta.n_planes() < 2 || meta.format() != gst_video::VideoFormat::Nv12 {
        return None;
    }
    let mut planes = [(0i32, 0u32, 0u32); 2];
    for p in 0..2 {
        let offset = *meta.offset().get(p)?;
        let stride = *meta.stride().get(p)?;
        let (range, skip) = buffer.find_memory(offset..offset + 1)?;
        let mem = buffer.peek_memory(range.start);
        let dmabuf = mem.downcast_memory_ref::<gst_allocators::DmaBufMemory>()?;
        planes[p] = (dmabuf.fd().as_raw_fd(), u32::try_from(mem.offset() + skip).ok()?, u32::try_from(stride).ok()?);
    }
    Some(TapFrame {
        pts_us,
        generation,
        after_gap,
        width: meta.width(),
        height: meta.height(),
        modifier,
        planes,
        keep: Box::new(Keep { buffer: buffer.clone(), caps: caps.to_owned() }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modifiers_are_read_from_the_drm_format() {
        assert_eq!(modifier_of("NV12:0x0200000028a01f04"), Some(0x0200_0000_28a0_1f04));
        assert_eq!(modifier_of("NV12:0x0"), Some(0));
        assert_eq!(modifier_of("NV12"), Some(0));
        assert_eq!(modifier_of("P010:0x0"), None);
        assert_eq!(modifier_of("NV12:zz"), None);
    }
}
