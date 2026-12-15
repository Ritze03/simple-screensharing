//! The real [`Engine`]: framegen's `Sender` on a Vulkan device of its own, on the GPU that encodes.
//!
//! # How the encoder's frames reach it
//! The frame the tap sees is the VA post-processor's output: an NV12 DMA-BUF (one buffer object, both planes, the AMD tiled modifier on
//! this stack). The `Sender` imports it with a dup of the fd, copies it into its own images, estimates and releases the import, all before
//! `estimate` returns; the encoder's buffer is held by the [`TapFrame`] only that long.
//!
//! # The producer's writes
//! Vulkan does not wait for the implicit fence of an imported DMA-BUF, so before importing, [`wait_written`] polls the fd: a poll for
//! `POLLIN` on a dma-buf is ready when its write fences have signalled (and at once when it has none). A frame that is not ready within
//! [`FENCE_TIMEOUT`] is skipped (a gap), never estimated half written.

use std::os::fd::RawFd;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use simple_screensharing_framegen as fg;

use super::dest::{Engine, EngineFactory, EngineOut, Estimated, TapFrame};
use super::packet;
use super::tap::Keep;

/// Longest the estimator waits for the producer's write fence (a frame takes about 1 ms to post-process).
pub const FENCE_TIMEOUT: Duration = Duration::from_millis(20);

/// The DRM render node of the GPU that encodes: `SSS_MOTION_RENDER_NODE`, else the `device-path` of the VA encoder element (what the
/// encoder helper opens), else the first render node.
pub fn encoder_render_node() -> PathBuf {
    if let Some(p) = std::env::var_os("SSS_MOTION_RENDER_NODE") {
        return PathBuf::from(p);
    }
    use gstreamer::prelude::*;
    let from_element = || -> Option<String> {
        gstreamer::init().ok()?;
        let enc = gstreamer::ElementFactory::make("vah264enc").build().ok()?;
        enc.find_property("device-path")?;
        Some(enc.property::<String>("device-path"))
    };
    PathBuf::from(from_element().unwrap_or_else(|| "/dev/dri/renderD128".to_string()))
}

/// Pipeline cache file of the sender's Vulkan pipelines (about 10x faster start from the second run on).
pub fn pipeline_cache_path() -> Option<PathBuf> {
    let dir = dirs::cache_dir()?.join("simple-screensharing");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join("motion-sender-pipelines.bin"))
}

/// Waits until the producer's writes into the DMA-BUF are done; `false` on timeout.
pub fn wait_written(fd: RawFd, timeout: Duration) -> bool {
    let mut p = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    loop {
        let r = unsafe { libc::poll(&mut p, 1, ms) };
        if r < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return r > 0 && p.revents & libc::POLLIN != 0;
    }
}

struct VulkanEngine {
    /// `ManuallyDrop`: freeing it calls the driver, which an exiting process must not do any more (see [`fg::DriverWork`]).
    sender: std::mem::ManuallyDrop<fg::Sender>,
    /// Longest fence wait seen, for the log.
    fence_max: Duration,
    /// `SSS_MOTION_VERIFY=1`: the same frames through a CPU download, to prove the DMA-BUF import reads the real pixels.
    verify: Option<Verify>,
}

impl Engine for VulkanEngine {
    fn estimate(&mut self, f: &TapFrame) -> Result<EngineOut, String> {
        let Some(_work) = fg::DriverWork::begin() else {
            return Ok(EngineOut::Skipped("the app is closing".into()));
        };
        let t = Instant::now();
        if !wait_written(f.planes[0].0, FENCE_TIMEOUT) {
            return Ok(EngineOut::Skipped("the encoder's frame was still being written".into()));
        }
        self.fence_max = self.fence_max.max(t.elapsed());
        let frame = fg::DmabufNv12 {
            width: f.width,
            height: f.height,
            modifier: f.modifier,
            planes: [
                fg::DmabufPlane { fd: f.planes[0].0, offset: f.planes[0].1, stride: f.planes[0].2 },
                fg::DmabufPlane { fd: f.planes[1].0, offset: f.planes[1].1, stride: f.planes[1].2 },
            ],
        };
        let field = self.sender.estimate_dmabuf(&frame).map_err(|e| e.to_string())?;
        let reference = match (&mut self.verify, f.keep.downcast_ref::<Keep>()) {
            (Some(v), Some(keep)) => Some(v.estimate(keep, f)),
            _ => None,
        };
        let Some(field) = field else {
            return Ok(EngineOut::NoPair);
        };
        if let (Some(v), Some(Ok(Some(cpu)))) = (&mut self.verify, &reference) {
            v.compare(&field, cpu, f.pts_us);
        } else if let Some(Err(e)) = &reference {
            tracing::warn!("motion verify: the CPU reference failed: {e}");
        }
        let wire = packet::to_wire(&field, f.width, f.height).ok_or_else(|| format!("the estimator's grid {}x{} does not fit a {}x{} frame", field.gw, field.gh, f.width, f.height))?;
        Ok(EngineOut::Pair(Box::new(Estimated { field: wire, ui: self.sender.ui_mask().map(<[u32]>::to_vec) })))
    }

    fn reset(&mut self) {
        self.sender.reset();
        if let Some(v) = &mut self.verify {
            v.sender.reset();
        }
    }
}

impl Drop for VulkanEngine {
    fn drop(&mut self) {
        if let Some(_work) = fg::DriverWork::begin() {
            // SAFETY: dropped once, here.
            unsafe { std::mem::ManuallyDrop::drop(&mut self.sender) };
        }
        tracing::info!("motion estimator released (longest producer-fence wait {:.2} ms)", self.fence_max.as_secs_f64() * 1000.0);
    }
}

// ---------------------------------------------------------------------------------------------------------------------------------
// Verification: the same frames through a CPU download
// ---------------------------------------------------------------------------------------------------------------------------------

/// A new `GstBuffer` over dups of the frame's fds, for another VA pipeline in this process.
///
/// `Why never the capture's own buffer:` the VA elements cache the surface they made from a DMA-BUF on the `GstMemory` itself. A second
/// pipeline has its own VA display, so it overwrites that with a surface id of ITS display; the buffer then returns to the capture's pool
/// and the capture's post-processor uses the foreign id: a segfault in the VA driver within seconds. (Outside this dev mode the frame's
/// memory is only ever given to other processes or to Vulkan as an fd, which cannot cause it.)
fn private_copy(f: &TapFrame, like: &gstreamer::BufferRef) -> Result<gstreamer::Buffer, String> {
    use gstreamer_allocators::prelude::DmaBufAllocatorExtManual;
    use std::os::fd::{FromRawFd, OwnedFd};
    let alloc = gstreamer_allocators::DmaBufAllocator::new();
    let mut out = gstreamer::Buffer::new();
    let b = out.get_mut().ok_or("new buffer is shared")?;
    for m in like.iter_memories() {
        let d = m.downcast_memory_ref::<gstreamer_allocators::DmaBufMemory>().ok_or("not a DMA-BUF")?;
        let fd = unsafe { libc::fcntl(d.fd(), libc::F_DUPFD_CLOEXEC, 3) };
        if fd < 0 {
            return Err("dup failed".into());
        }
        // SAFETY: `fd` is a fresh descriptor nobody else owns; the memory takes it over.
        b.append_memory(unsafe { alloc.alloc_dmabuf(OwnedFd::from_raw_fd(fd), m.maxsize()) }.map_err(|e| e.to_string())?);
    }
    let (offsets, strides) = (f.planes.map(|p| p.1 as usize), f.planes.map(|p| p.2 as i32));
    gstreamer_video::VideoMeta::add_full(b, gstreamer_video::VideoFrameFlags::empty(), gstreamer_video::VideoFormat::Nv12, f.width, f.height, &offsets, &strides)
        .map_err(|e| e.to_string())?;
    b.set_pts(like.pts());
    Ok(out)
}

struct Verify {
    sender: fg::Sender,
    pipe: gstreamer::Pipeline,
    src: gstreamer_app::AppSrc,
    sink: gstreamer_app::AppSink,
    pairs: u64,
    identical: u64,
    different: u64,
    frames: u64,
    last_log: Instant,
}

impl Verify {
    fn new(cfg: &fg::SenderConfig) -> Result<Verify, String> {
        use gstreamer::prelude::*;
        let sender = fg::Sender::new(cfg).map_err(|e| e.to_string())?;
        let pipe = gstreamer::parse::launch("appsrc name=src is-live=true format=time block=false max-buffers=2 ! vapostproc ! video/x-raw,format=NV12,colorimetry=bt709 ! appsink name=sink sync=false max-buffers=2 drop=false")
            .map_err(|e| e.to_string())?
            .downcast::<gstreamer::Pipeline>()
            .map_err(|_| "no pipeline".to_string())?;
        let src = pipe.by_name("src").and_then(|e| e.downcast::<gstreamer_app::AppSrc>().ok()).ok_or("no appsrc")?;
        let sink = pipe.by_name("sink").and_then(|e| e.downcast::<gstreamer_app::AppSink>().ok()).ok_or("no appsink")?;
        Ok(Verify { sender, pipe, src, sink, pairs: 0, identical: 0, different: 0, frames: 0, last_log: Instant::now() })
    }

    /// The CPU reference: the same buffer downloaded to system memory by `vapostproc`, estimated by a second sender.
    fn estimate(&mut self, keep: &Keep, f: &TapFrame) -> Result<Option<fg::Field>, String> {
        use gstreamer::prelude::*;
        use gstreamer_video::prelude::*;
        // The caps carry no colorimetry, so `vapostproc` would pick defaults on both sides and convert; naming the same one on both
        // sides makes the download a plain copy of the NV12 bytes.
        let mut caps = keep.caps.clone();
        caps.make_mut().structure_mut(0).ok_or("caps")?.set("colorimetry", "bt709");
        if self.src.caps().as_ref() != Some(&caps) {
            self.src.set_caps(Some(&caps));
        }
        if self.pipe.current_state() != gstreamer::State::Playing {
            self.pipe.set_state(gstreamer::State::Playing).map_err(|e| e.to_string())?;
        }
        self.src.push_buffer(private_copy(f, &keep.buffer)?).map_err(|e| format!("push: {e:?}"))?;
        let sample = self.sink.try_pull_sample(gstreamer::ClockTime::from_seconds(2)).ok_or("no downloaded frame within 2 s")?;
        let buffer = sample.buffer().ok_or("downloaded sample without buffer")?;
        let info = gstreamer_video::VideoInfo::from_caps(sample.caps().ok_or("no caps")?).map_err(|e| e.to_string())?;
        let frame = gstreamer_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info).map_err(|_| "cannot map the downloaded frame")?;
        let y = frame.plane_data(0).map_err(|e| e.to_string())?;
        let uv = frame.plane_data(1).map_err(|e| e.to_string())?;
        let (ys, uvs) = (frame.plane_stride()[0] as usize, frame.plane_stride()[1] as usize);
        self.frames += 1;
        if self.frames == 1 || self.frames % 120 == 0 {
            // the pixel-level proof: the same buffer read back through the Vulkan import and through the VA download
            match vulkan_readback(self.sender.context(), f) {
                Ok((vy, vuv)) => {
                    let (w, h) = (f.width as usize, f.height as usize);
                    let (mut dy, mut maxy, mut duv, mut maxuv) = (0usize, 0u8, 0usize, 0u8);
                    for r in 0..h {
                        for (a, b) in vy[r * w..(r + 1) * w].iter().zip(&y[r * ys..r * ys + w]) {
                            if a != b {
                                dy += 1;
                                maxy = maxy.max(a.abs_diff(*b));
                            }
                        }
                    }
                    for r in 0..h / 2 {
                        for (a, b) in vuv[r * w..(r + 1) * w].iter().zip(&uv[r * uvs..r * uvs + w]) {
                            if a != b {
                                duv += 1;
                                maxuv = maxuv.max(a.abs_diff(*b));
                            }
                        }
                    }
                    tracing::info!("motion verify pixels: input caps {}; download caps {:?}", keep.caps, sample.caps());
                    tracing::info!(
                        "motion verify pixels: layout modifier {:#x} planes {:?} frame {}x{}; VA-download strides y {ys} uv {uvs}; Vulkan readback vs VA download: Y differs in {dy} of {} bytes (max {maxy}), CbCr in {duv} of {} (max {maxuv})",
                        f.modifier,
                        f.planes,
                        w,
                        h,
                        w * h,
                        w * h / 2
                    );
                    if self.frames == 1 {
                        let _ = std::fs::write(std::env::temp_dir().join("motion-verify-y-vulkan.pgm"), [format!("P5\n{w} {h}\n255\n").into_bytes(), vy].concat());
                        let mut tight = Vec::with_capacity(w * h);
                        for r in 0..h {
                            tight.extend_from_slice(&y[r * ys..r * ys + w]);
                        }
                        let _ = std::fs::write(std::env::temp_dir().join("motion-verify-y-va.pgm"), [format!("P5\n{w} {h}\n255\n").into_bytes(), tight].concat());
                    }
                }
                Err(e) => tracing::warn!("motion verify pixels: Vulkan readback failed: {e}"),
            }
        }
        self.sender.estimate_memory(f.width, f.height, y, ys, uv, uvs).map_err(|e| e.to_string())
    }

    fn compare(&mut self, dma: &fg::Field, cpu: &fg::Field, pts_us: u64) {
        self.pairs += 1;
        if dma == cpu {
            self.identical += 1;
        } else {
            self.different += 1;
            if self.different <= 5 {
                let blocks = dma.dirs.iter().zip(&cpu.dirs).map(|(a, b)| a.iter().zip(b).filter(|(x, y)| x != y).count()).sum::<usize>();
                tracing::warn!("motion verify: pair at pts {pts_us} differs: {blocks} blocks differ, camera equal {}", dma.camera == cpu.camera);
            }
        }
        if self.last_log.elapsed() > Duration::from_secs(5) {
            self.last_log = Instant::now();
            tracing::info!("motion verify: DMA-BUF import vs CPU download: {} pairs, {} identical, {} different", self.pairs, self.identical, self.different);
        }
    }
}

impl Drop for Verify {
    fn drop(&mut self) {
        use gstreamer::prelude::*;
        tracing::info!("motion verify: DMA-BUF import vs CPU download (final): {} pairs, {} identical, {} different", self.pairs, self.identical, self.different);
        let _ = self.pipe.set_state(gstreamer::State::Null);
    }
}

/// Reads an NV12 DMA-BUF back through Vulkan (the same import the Sender does), for the pixel-level proof: (Y, CbCr) tightly packed.
fn vulkan_readback(ctx: &fg::gpu::Context, f: &TapFrame) -> Result<(Vec<u8>, Vec<u8>), String> {
    use ash::vk;
    let d = &ctx.device;
    let (drm, efd) = (ctx.drm_mod.as_ref().ok_or("no drm modifier ext")?, ctx.ext_mem_fd.as_ref().ok_or("no external memory fd")?);
    let _ = drm;
    let (w, h) = (f.width, f.height);
    let fd = unsafe { libc::fcntl(f.planes[0].0, libc::F_DUPFD_CLOEXEC, 3) };
    if fd < 0 {
        return Err("dup".into());
    }
    let layouts = [
        vk::SubresourceLayout { offset: f.planes[0].1 as u64, size: 0, row_pitch: f.planes[0].2 as u64, array_pitch: 0, depth_pitch: 0 },
        vk::SubresourceLayout { offset: f.planes[1].1 as u64, size: 0, row_pitch: f.planes[1].2 as u64, array_pitch: 0, depth_pitch: 0 },
    ];
    let mut mod_info = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default().drm_format_modifier(f.modifier).plane_layouts(&layouts);
    let mut ext_info = vk::ExternalMemoryImageCreateInfo::default().handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let ici = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(vk::Format::G8_B8R8_2PLANE_420_UNORM)
        .extent(vk::Extent3D { width: w, height: h, depth: 1 })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
        .usage(vk::ImageUsageFlags::TRANSFER_SRC)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .push_next(&mut ext_info)
        .push_next(&mut mod_info);
    unsafe {
        let img = d.create_image(&ici, None).map_err(|e| format!("create_image {e:?}"))?;
        let req = d.get_image_memory_requirements(img);
        let mut fdp = vk::MemoryFdPropertiesKHR::default();
        efd.get_memory_fd_properties(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT, fd, &mut fdp).map_err(|e| format!("fd props {e:?}"))?;
        let bits = req.memory_type_bits & fdp.memory_type_bits;
        let ty = (0..ctx.mem_props.memory_type_count).find(|&i| bits & (1 << i) != 0).ok_or("no memory type")?;
        let mut ded = vk::MemoryDedicatedAllocateInfo::default().image(img);
        let mut imp = vk::ImportMemoryFdInfoKHR::default().handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT).fd(fd);
        let mem = d
            .allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(ty).push_next(&mut ded).push_next(&mut imp), None)
            .map_err(|e| format!("allocate {e:?}"))?;
        d.bind_image_memory(img, mem, 0).map_err(|e| format!("bind {e:?}"))?;
        let size = (w * h * 3 / 2) as u64;
        let buf = d.create_buffer(&vk::BufferCreateInfo::default().size(size).usage(vk::BufferUsageFlags::TRANSFER_DST), None).map_err(|e| format!("buffer {e:?}"))?;
        let breq = d.get_buffer_memory_requirements(buf);
        let bty = ctx
            .memory_type(breq.memory_type_bits, vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT, vk::MemoryPropertyFlags::empty())
            .ok_or("no host memory")?;
        let bmem = d.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(breq.size).memory_type_index(bty), None).map_err(|e| format!("alloc buf {e:?}"))?;
        d.bind_buffer_memory(buf, bmem, 0).map_err(|e| format!("bind buf {e:?}"))?;
        let pool = d.create_command_pool(&vk::CommandPoolCreateInfo::default().queue_family_index(ctx.qfi), None).map_err(|e| format!("pool {e:?}"))?;
        let cb = d.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(pool).command_buffer_count(1)).map_err(|e| format!("cb {e:?}"))?[0];
        d.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT)).map_err(|e| format!("begin {e:?}"))?;
        let foreign = if ctx.has_foreign { vk::QUEUE_FAMILY_FOREIGN_EXT } else { vk::QUEUE_FAMILY_EXTERNAL };
        let barrier = vk::ImageMemoryBarrier::default()
            .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
            .old_layout(vk::ImageLayout::UNDEFINED)
            .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
            .src_queue_family_index(foreign)
            .dst_queue_family_index(ctx.qfi)
            .image(img)
            .subresource_range(vk::ImageSubresourceRange { aspect_mask: vk::ImageAspectFlags::PLANE_0 | vk::ImageAspectFlags::PLANE_1, base_mip_level: 0, level_count: 1, base_array_layer: 0, layer_count: 1 });
        d.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::ALL_COMMANDS, vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[], &[], &[barrier]);
        let sub = |a| vk::ImageSubresourceLayers { aspect_mask: a, mip_level: 0, base_array_layer: 0, layer_count: 1 };
        let regions = [
            vk::BufferImageCopy::default().buffer_offset(0).buffer_row_length(w).image_subresource(sub(vk::ImageAspectFlags::PLANE_0)).image_extent(vk::Extent3D { width: w, height: h, depth: 1 }),
            vk::BufferImageCopy::default()
                .buffer_offset((w * h) as u64)
                .buffer_row_length(w / 2)
                .image_subresource(sub(vk::ImageAspectFlags::PLANE_1))
                .image_extent(vk::Extent3D { width: w / 2, height: h / 2, depth: 1 }),
        ];
        d.cmd_copy_image_to_buffer(cb, img, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, buf, &regions);
        d.end_command_buffer(cb).map_err(|e| format!("end {e:?}"))?;
        let fence = d.create_fence(&vk::FenceCreateInfo::default(), None).map_err(|e| format!("fence {e:?}"))?;
        let cbs = [cb];
        d.queue_submit(ctx.queue, &[vk::SubmitInfo::default().command_buffers(&cbs)], fence).map_err(|e| format!("submit {e:?}"))?;
        d.wait_for_fences(&[fence], true, 2_000_000_000).map_err(|e| format!("wait {e:?}"))?;
        let ptr = d.map_memory(bmem, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty()).map_err(|e| format!("map {e:?}"))? as *const u8;
        let all = std::slice::from_raw_parts(ptr, size as usize).to_vec();
        d.unmap_memory(bmem);
        d.destroy_fence(fence, None);
        d.destroy_command_pool(pool, None);
        d.destroy_buffer(buf, None);
        d.free_memory(bmem, None);
        d.destroy_image(img, None);
        d.free_memory(mem, None);
        let ysz = (w * h) as usize;
        Ok((all[..ysz].to_vec(), all[ysz..].to_vec()))
    }
}

// ---------------------------------------------------------------------------------------------------------------------------------
// Fault injection and the factory
// ---------------------------------------------------------------------------------------------------------------------------------

/// `SSS_MOTION_FAIL=<n>`: the estimator fails on its n-th frame (`0`: while it is created). A test aid for "the share goes on".
struct FailAfter {
    inner: Box<dyn Engine>,
    left: u32,
}

impl Engine for FailAfter {
    fn estimate(&mut self, f: &TapFrame) -> Result<EngineOut, String> {
        if self.left == 0 {
            return Err("forced estimator failure (SSS_MOTION_FAIL)".into());
        }
        self.left -= 1;
        self.inner.estimate(f)
    }
    fn reset(&mut self) {
        self.inner.reset()
    }
}

/// The engine factory of production: creates the Sender on the worker thread, on the encoder's GPU.
pub fn vulkan_factory() -> EngineFactory {
    Box::new(|| {
        let fail_after = std::env::var("SSS_MOTION_FAIL").ok().and_then(|v| v.parse::<u32>().ok());
        if fail_after == Some(0) {
            return Err("forced estimator failure at start-up (SSS_MOTION_FAIL=0)".into());
        }
        let _work = fg::DriverWork::begin().ok_or("the app is closing")?;
        let node = encoder_render_node();
        let cfg = fg::SenderConfig { gpu: fg::GpuSelector::RenderNode(node.clone()), pipeline_cache: pipeline_cache_path(), ui: crate::motion::ui_protection(), validation: false };
        let t = Instant::now();
        let sender = fg::Sender::new(&cfg).map_err(|e| e.to_string())?;
        if !sender.supports_dmabuf() {
            return Err(format!("the GPU {} cannot import DMA-BUFs", sender.device_name()));
        }
        tracing::info!("motion estimator: Vulkan device {} on {} ready in {} ms", sender.device_name(), node.display(), t.elapsed().as_millis());
        let verify = (std::env::var("SSS_MOTION_VERIFY").as_deref() == Ok("1")).then(|| Verify::new(&cfg)).transpose()?;
        let engine: Box<dyn Engine> = Box::new(VulkanEngine { sender: std::mem::ManuallyDrop::new(sender), fence_max: Duration::ZERO, verify });
        Ok(match fail_after {
            Some(n) => Box::new(FailAfter { inner: engine, left: n }),
            None => engine,
        })
    })
}
