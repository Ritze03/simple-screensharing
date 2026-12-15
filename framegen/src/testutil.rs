//! Helpers for the tests and the validation example: a headless Vulkan device with RGBA8 images, upload / download and a synchronous submit.
//! Hidden from the docs; not used by the library itself.
use crate::error::{Error, vk_err};
use crate::gpu::{Context, GpuSelector};
use ash::vk;

pub struct Img {
    dev: ash::Device,
    pub img: vk::Image,
    pub mem: vk::DeviceMemory,
    pub view: vk::ImageView,
    pub w: u32,
    pub h: u32,
}

impl Drop for Img {
    fn drop(&mut self) {
        unsafe {
            self.dev.destroy_image_view(self.view, None);
            self.dev.destroy_image(self.img, None);
            self.dev.free_memory(self.mem, None);
        }
    }
}

pub struct TestGpu {
    pub ctx: Context,
    pool: vk::CommandPool,
    cb: vk::CommandBuffer,
    fence: vk::Fence,
    qpool: vk::QueryPool,
}

impl TestGpu {
    /// `None` when there is no usable GPU (tests skip).
    pub fn new(validation: bool) -> Option<TestGpu> {
        let sel = match std::env::var("FG_TEST_RENDER_NODE") {
            Ok(p) if !p.is_empty() => GpuSelector::RenderNode(p.into()),
            _ => GpuSelector::Any,
        };
        let ctx = Context::new(&sel, validation).ok()?;
        let d = &ctx.device;
        let pool = unsafe { d.create_command_pool(&vk::CommandPoolCreateInfo::default().queue_family_index(ctx.qfi).flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER), None) }.ok()?;
        let cb = unsafe { d.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(pool).command_buffer_count(1)) }.ok()?[0];
        let fence = unsafe { d.create_fence(&vk::FenceCreateInfo::default(), None) }.ok()?;
        let qpool = unsafe { d.create_query_pool(&vk::QueryPoolCreateInfo::default().query_type(vk::QueryType::TIMESTAMP).query_count(2), None) }.ok()?;
        Some(TestGpu { ctx, pool, cb, fence, qpool })
    }

    pub fn image_rgba8(&self, w: u32, h: u32) -> Result<Img, Error> {
        let d = &self.ctx.device;
        let ici = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk::Format::R8G8B8A8_UNORM)
            .extent(vk::Extent3D { width: w, height: h, depth: 1 })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::STORAGE | vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::TRANSFER_DST)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        let img = unsafe { d.create_image(&ici, None) }.map_err(vk_err("vkCreateImage"))?;
        let req = unsafe { d.get_image_memory_requirements(img) };
        let ty = self.ctx.memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL, vk::MemoryPropertyFlags::empty()).ok_or_else(|| Error::Unsupported("memory".into()))?;
        let mem = unsafe { d.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(ty), None) }.map_err(vk_err("vkAllocateMemory"))?;
        unsafe { d.bind_image_memory(img, mem, 0) }.map_err(vk_err("vkBindImageMemory"))?;
        let vci = vk::ImageViewCreateInfo::default().image(img).view_type(vk::ImageViewType::TYPE_2D).format(vk::Format::R8G8B8A8_UNORM).subresource_range(color_range());
        let view = unsafe { d.create_image_view(&vci, None) }.map_err(vk_err("vkCreateImageView"))?;
        let im = Img { dev: d.clone(), img, mem, view, w, h };
        self.submit(|cb| self.transition(cb, im.img, vk::ImageLayout::UNDEFINED, vk::ImageLayout::GENERAL))?;
        Ok(im)
    }

    pub fn destroy_img(&self, i: Img) {
        drop(i);
    }

    fn transition(&self, cb: vk::CommandBuffer, img: vk::Image, from: vk::ImageLayout, to: vk::ImageLayout) {
        let b = [vk::ImageMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::MEMORY_WRITE)
            .dst_access_mask(vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE)
            .old_layout(from)
            .new_layout(to)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(img)
            .subresource_range(color_range())];
        unsafe { self.ctx.device.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::ALL_COMMANDS, vk::PipelineStageFlags::ALL_COMMANDS, vk::DependencyFlags::empty(), &[], &[], &b) };
    }

    fn host_buffer(&self, size: u64, usage: vk::BufferUsageFlags) -> Result<(vk::Buffer, vk::DeviceMemory, *mut u8), Error> {
        let d = &self.ctx.device;
        let buf = unsafe { d.create_buffer(&vk::BufferCreateInfo::default().size(size).usage(usage), None) }.map_err(vk_err("vkCreateBuffer"))?;
        let req = unsafe { d.get_buffer_memory_requirements(buf) };
        let ty = self
            .ctx
            .memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT, vk::MemoryPropertyFlags::empty())
            .ok_or_else(|| Error::Unsupported("host memory".into()))?;
        let mem = unsafe { d.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(ty), None) }.map_err(vk_err("vkAllocateMemory"))?;
        unsafe { d.bind_buffer_memory(buf, mem, 0) }.map_err(vk_err("vkBindBufferMemory"))?;
        let p = unsafe { d.map_memory(mem, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty()) }.map_err(vk_err("vkMapMemory"))? as *mut u8;
        Ok((buf, mem, p))
    }

    /// Uploads tightly packed RGBA8 (`w * h * 4` bytes) and leaves the image GENERAL.
    pub fn upload(&self, im: &Img, rgba: &[u8]) -> Result<(), Error> {
        assert_eq!(rgba.len(), (im.w * im.h * 4) as usize);
        let (buf, mem, p) = self.host_buffer(rgba.len() as u64, vk::BufferUsageFlags::TRANSFER_SRC)?;
        unsafe { std::ptr::copy_nonoverlapping(rgba.as_ptr(), p, rgba.len()) };
        let r = self.submit(|cb| {
            self.transition(cb, im.img, vk::ImageLayout::GENERAL, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
            let reg = [vk::BufferImageCopy::default().image_subresource(color_layers()).image_extent(vk::Extent3D { width: im.w, height: im.h, depth: 1 })];
            unsafe { self.ctx.device.cmd_copy_buffer_to_image(cb, buf, im.img, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &reg) };
            self.transition(cb, im.img, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::GENERAL);
        });
        unsafe {
            self.ctx.device.destroy_buffer(buf, None);
            self.ctx.device.free_memory(mem, None);
        }
        r
    }

    pub fn download(&self, im: &Img) -> Result<Vec<u8>, Error> {
        let n = (im.w * im.h * 4) as usize;
        let (buf, mem, p) = self.host_buffer(n as u64, vk::BufferUsageFlags::TRANSFER_DST)?;
        let r = self.submit(|cb| {
            self.transition(cb, im.img, vk::ImageLayout::GENERAL, vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
            let reg = [vk::BufferImageCopy::default().image_subresource(color_layers()).image_extent(vk::Extent3D { width: im.w, height: im.h, depth: 1 })];
            unsafe { self.ctx.device.cmd_copy_image_to_buffer(cb, im.img, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, buf, &reg) };
            self.transition(cb, im.img, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, vk::ImageLayout::GENERAL);
        });
        let out = if r.is_ok() { unsafe { std::slice::from_raw_parts(p, n) }.to_vec() } else { vec![] };
        unsafe {
            self.ctx.device.destroy_buffer(buf, None);
            self.ctx.device.free_memory(mem, None);
        }
        r.map(|_| out)
    }

    /// Records with `f` into one command buffer, submits it and waits (10 s at most).
    pub fn submit<F: FnOnce(vk::CommandBuffer)>(&self, f: F) -> Result<(), Error> {
        self.submit_timed(f).map(|_| ())
    }

    /// As `submit`, returning the GPU time (ms) between the start and the end of the recorded work.
    pub fn submit_timed<F: FnOnce(vk::CommandBuffer)>(&self, f: F) -> Result<f64, Error> {
        let d = &self.ctx.device;
        let cb = self.cb;
        unsafe {
            d.reset_command_buffer(cb, vk::CommandBufferResetFlags::empty()).map_err(vk_err("vkResetCommandBuffer"))?;
            d.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT)).map_err(vk_err("vkBeginCommandBuffer"))?;
            d.cmd_reset_query_pool(cb, self.qpool, 0, 2);
            d.cmd_write_timestamp(cb, vk::PipelineStageFlags::TOP_OF_PIPE, self.qpool, 0);
        }
        f(cb);
        unsafe {
            d.cmd_write_timestamp(cb, vk::PipelineStageFlags::BOTTOM_OF_PIPE, self.qpool, 1);
            d.end_command_buffer(cb).map_err(vk_err("vkEndCommandBuffer"))?;
            d.reset_fences(&[self.fence]).map_err(vk_err("vkResetFences"))?;
            let cbs = [cb];
            d.queue_submit(self.ctx.queue, &[vk::SubmitInfo::default().command_buffers(&cbs)], self.fence).map_err(vk_err("vkQueueSubmit"))?;
            d.wait_for_fences(&[self.fence], true, 10_000_000_000).map_err(vk_err("vkWaitForFences"))?;
            let mut ts = [0u64; 2];
            d.get_query_pool_results(self.qpool, 0, &mut ts, vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WAIT).map_err(vk_err("vkGetQueryPoolResults"))?;
            Ok((ts[1] - ts[0]) as f64 * self.ctx.timestamp_period as f64 * 1e-6)
        }
    }
}

impl Drop for TestGpu {
    fn drop(&mut self) {
        unsafe {
            let d = &self.ctx.device;
            let _ = d.device_wait_idle();
            d.destroy_query_pool(self.qpool, None);
            d.destroy_fence(self.fence, None);
            d.destroy_command_pool(self.pool, None);
        }
    }
}

fn color_range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange { aspect_mask: vk::ImageAspectFlags::COLOR, base_mip_level: 0, level_count: 1, base_array_layer: 0, layer_count: 1 }
}
fn color_layers() -> vk::ImageSubresourceLayers {
    vk::ImageSubresourceLayers { aspect_mask: vk::ImageAspectFlags::COLOR, mip_level: 0, base_array_layer: 0, layer_count: 1 }
}

/// PSNR (dB, over the RGB channels) of two RGBA8 images; inf if identical.
pub fn psnr(a: &[u8], b: &[u8]) -> f64 {
    let mut s = 0f64;
    let mut n = 0f64;
    for (x, y) in a.chunks_exact(4).zip(b.chunks_exact(4)) {
        for c in 0..3 {
            let d = x[c] as f64 - y[c] as f64;
            s += d * d;
            n += 1.0;
        }
    }
    if s == 0.0 { f64::INFINITY } else { 10.0 * (255.0f64 * 255.0 / (s / n)).log10() }
}

/// Share (0..1) of pixels whose largest channel difference exceeds `thresh` levels.
pub fn diff_share(a: &[u8], b: &[u8], thresh: u8) -> f64 {
    let mut k = 0usize;
    let n = a.len() / 4;
    for (x, y) in a.chunks_exact(4).zip(b.chunks_exact(4)) {
        if (0..3).any(|c| x[c].abs_diff(y[c]) > thresh) {
            k += 1;
        }
    }
    k as f64 / n.max(1) as f64
}

/// A deterministic textured test frame: a smooth gradient plus noise-like detail that moves by (dx, dy) full pixels, with a bright box moving twice as fast and a
/// static HUD box (the same in every frame).
pub fn synthetic_frame(w: u32, h: u32, dx: i32, dy: i32) -> Vec<u8> {
    let mut v = vec![255u8; (w * h * 4) as usize];
    let hash = |x: i32, y: i32| -> u32 {
        let mut a = (x as u32).wrapping_mul(0x9E3779B1) ^ (y as u32).wrapping_mul(0x85EBCA77);
        a ^= a >> 15;
        a = a.wrapping_mul(0x2C1B3C6D);
        a ^ (a >> 12)
    };
    for y in 0..h as i32 {
        for x in 0..w as i32 {
            let (sx, sy) = (x - dx, y - dy);
            // smooth value noise on an 8-pixel lattice plus fine detail
            let cell = |cx: i32, cy: i32| (hash(cx, cy) & 255) as f32;
            let (fx, fy) = ((sx.rem_euclid(1 << 20) % 8) as f32 / 8.0, (sy.rem_euclid(1 << 20) % 8) as f32 / 8.0);
            let (cx, cy) = (sx.div_euclid(8), sy.div_euclid(8));
            let top = cell(cx, cy) * (1.0 - fx) + cell(cx + 1, cy) * fx;
            let bot = cell(cx, cy + 1) * (1.0 - fx) + cell(cx + 1, cy + 1) * fx;
            let base = top * (1.0 - fy) + bot * fy;
            let fine = (hash(sx, sy) & 31) as f32;
            let mut c = [(base * 0.7 + fine) as u8, (base * 0.5 + 40.0 + fine) as u8, (base * 0.3 + 80.0) as u8];
            // a bright box moving with 2x the motion
            let (bx, by) = (w as i32 / 3 + 2 * dx, h as i32 / 3 + 2 * dy);
            if x >= bx && x < bx + w as i32 / 8 && y >= by && y < by + h as i32 / 8 {
                c = [250, 240, 60];
            }
            // a static HUD box
            if x >= 8 && x < 8 + w as i32 / 6 && y >= 8 && y < 8 + h as i32 / 12 {
                let on = ((x / 4 + y / 4) & 1) == 0;
                c = if on { [30, 200, 30] } else { [10, 10, 10] };
            }
            let o = ((y as u32 * w + x as u32) * 4) as usize;
            v[o] = c[0];
            v[o + 1] = c[1];
            v[o + 2] = c[2];
        }
    }
    v
}

/// RGBA8 -> NV12 (BT.709, limited range, 2x2 box chroma): (Y plane `w * h`, CbCr plane `2 * ceil(w/2) * ceil(h/2)`), tightly packed.
pub fn rgba_to_nv12(w: u32, h: u32, rgba: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let (w, h) = (w as usize, h as usize);
    let mut y = vec![0u8; w * h];
    for i in 0..w * h {
        let (r, g, b) = (rgba[i * 4] as f32, rgba[i * 4 + 1] as f32, rgba[i * 4 + 2] as f32);
        y[i] = (16.0 + 0.18259 * r + 0.61423 * g + 0.06201 * b + 0.5) as u8;
    }
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let mut uv = vec![0u8; 2 * cw * ch];
    for cy in 0..ch {
        for cx in 0..cw {
            let (mut r, mut g, mut b, mut n) = (0f32, 0f32, 0f32, 0f32);
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let (x, yy) = ((2 * cx + dx).min(w - 1), (2 * cy + dy).min(h - 1));
                let o = (yy * w + x) * 4;
                r += rgba[o] as f32;
                g += rgba[o + 1] as f32;
                b += rgba[o + 2] as f32;
                n += 1.0;
            }
            let (r, g, b) = (r / n, g / n, b / n);
            uv[2 * (cy * cw + cx)] = (128.0 - 0.10064 * r - 0.33857 * g + 0.43922 * b + 0.5).clamp(0.0, 255.0) as u8;
            uv[2 * (cy * cw + cx) + 1] = (128.0 + 0.43922 * r - 0.39894 * g - 0.04027 * b + 0.5).clamp(0.0, 255.0) as u8;
        }
    }
    (y, uv)
}

/// A viewer on the test device with three RGBA8 images (prev, curr, out): the harness of the round-trip tests.
pub struct Rig {
    // (drop order: the viewer and the images go before the device they live on)
    pub viewer: crate::Viewer,
    pub prev: Img,
    pub curr: Img,
    pub out: Img,
    pub gpu: TestGpu,
}

impl Rig {
    pub fn new(w: u32, h: u32, validation: bool) -> Result<Option<Rig>, Error> {
        Self::with_ui(w, h, validation, crate::UiSource::Off)
    }

    pub fn with_ui(w: u32, h: u32, validation: bool, ui: crate::UiSource) -> Result<Option<Rig>, Error> {
        let Some(gpu) = TestGpu::new(validation) else { return Ok(None) };
        let viewer = unsafe { crate::Viewer::new(&gpu.ctx.instance, gpu.ctx.phys, &gpu.ctx.device, w, h, None, ui)? };
        let (prev, curr, out) = (gpu.image_rgba8(w, h)?, gpu.image_rgba8(w, h)?, gpu.image_rgba8(w, h)?);
        Ok(Some(Rig { viewer, prev, curr, out, gpu }))
    }

    pub fn set_frames(&self, prev: &[u8], curr: &[u8]) -> Result<(), Error> {
        self.gpu.upload(&self.prev, prev)?;
        self.gpu.upload(&self.curr, curr)
    }

    /// The library's own search + synthesis at `t`: (output, GPU ms of the whole command buffer).
    pub fn normal(&mut self, t: f32) -> Result<(Vec<u8>, f64), Error> {
        let (p, c, o) = (self.prev.view, self.curr.view, self.out.view);
        let v = &mut self.viewer;
        let mut res = Ok(());
        let ms = self.gpu.submit_timed(|cb| {
            v.begin_frame();
            res = unsafe { v.estimate_local(cb, p, c) }.and_then(|_| unsafe { v.synth(cb, p, c, o, t) });
        })?;
        res?;
        Ok((self.gpu.download(&self.out)?, ms))
    }

    /// The library's own search with export (what a sender sends): (field, GPU ms).
    pub fn export(&mut self, estimate_only: bool) -> Result<(crate::Field, f64), Error> {
        let (p, c) = (self.prev.view, self.curr.view);
        let v = &mut self.viewer;
        let mut res = Ok(());
        let ms = self.gpu.submit_timed(|cb| {
            v.begin_frame();
            res = unsafe { v.export_field(cb, p, c, estimate_only) };
        })?;
        res?;
        Ok((self.viewer.read_exported()?, ms))
    }

    /// The import path at `t`: (output, GPU ms).
    pub fn import(&mut self, field: &crate::Field, t: f32) -> Result<(Vec<u8>, f64), Error> {
        let (p, c, o) = (self.prev.view, self.curr.view, self.out.view);
        let v = &mut self.viewer;
        let mut res = Ok(());
        let ms = self.gpu.submit_timed(|cb| {
            v.begin_frame();
            res = unsafe { v.estimate_import(cb, p, c, field) }.and_then(|_| unsafe { v.synth(cb, p, c, o, t) });
        })?;
        res?;
        Ok((self.gpu.download(&self.out)?, ms))
    }

    /// Synthesis only, after an estimate in the same command buffer: GPU ms of the synthesis alone (estimate recorded, then `n` syntheses; returns (total - estimate-only) / n).
    pub fn synth_ms(&mut self, field: &crate::Field, n: usize) -> Result<f64, Error> {
        let (p, c, o) = (self.prev.view, self.curr.view, self.out.view);
        let v = &mut self.viewer;
        let mut r1 = Ok(());
        let base = self.gpu.submit_timed(|cb| {
            v.begin_frame();
            r1 = unsafe { v.estimate_import(cb, p, c, field) };
        })?;
        r1?;
        let mut r2 = Ok(());
        let full = self.gpu.submit_timed(|cb| {
            v.begin_frame();
            r2 = unsafe { v.estimate_import(cb, p, c, field) };
            for k in 0..n {
                if r2.is_ok() {
                    r2 = unsafe { v.synth(cb, p, c, o, (k as f32 + 1.0) / (n as f32 + 1.0)) };
                }
            }
        })?;
        r2?;
        Ok((full - base) / n as f64)
    }
}

/// An NV12 image on the test device exported as a DMA-BUF (no video engine: filled with a plain copy). `frame` is what `Sender::estimate_dmabuf` takes;
/// the fd stays open until this is dropped.
pub struct ExportedNv12 {
    dev: ash::Device,
    img: vk::Image,
    mem: vk::DeviceMemory,
    pub fd: std::os::fd::OwnedFd,
    pub frame: crate::DmabufNv12,
}

impl Drop for ExportedNv12 {
    fn drop(&mut self) {
        unsafe {
            self.dev.destroy_image(self.img, None);
            self.dev.free_memory(self.mem, None);
        }
    }
}

impl TestGpu {
    /// Creates an NV12 DMA-BUF of `w` x `h` with a modifier this device can export, holding (y, uv) as made by [`rgba_to_nv12`]. `prefer_linear`: take
    /// `DRM_FORMAT_MOD_LINEAR` when offered, else the first 2-plane modifier. `Ok(None)` if the device cannot export NV12 DMA-BUFs.
    pub fn export_nv12(&self, w: u32, h: u32, y: &[u8], uv: &[u8], prefer_linear: bool) -> Result<Option<ExportedNv12>, Error> {
        use std::os::fd::FromRawFd;
        let (Some(efd), true) = (self.ctx.ext_mem_fd.as_ref(), self.ctx.has_dmabuf) else { return Ok(None) };
        let d = &self.ctx.device;
        let fmt = vk::Format::G8_B8R8_2PLANE_420_UNORM;
        let mut mods = vk::DrmFormatModifierPropertiesListEXT::default();
        let mut fp2 = vk::FormatProperties2::default().push_next(&mut mods);
        unsafe { self.ctx.instance.get_physical_device_format_properties2(self.ctx.phys, fmt, &mut fp2) };
        let mut list = vec![vk::DrmFormatModifierPropertiesEXT::default(); mods.drm_format_modifier_count as usize];
        let mut mods = vk::DrmFormatModifierPropertiesListEXT::default().drm_format_modifier_properties(&mut list);
        let mut fp2 = vk::FormatProperties2::default().push_next(&mut mods);
        unsafe { self.ctx.instance.get_physical_device_format_properties2(self.ctx.phys, fmt, &mut fp2) };
        let want = vk::FormatFeatureFlags::TRANSFER_DST | vk::FormatFeatureFlags::TRANSFER_SRC;
        let ok: Vec<_> = list.iter().filter(|m| m.drm_format_modifier_plane_count == 2 && m.drm_format_modifier_tiling_features.contains(want)).collect();
        let pick = if prefer_linear { ok.iter().find(|m| m.drm_format_modifier == 0).or(ok.first()) } else { ok.iter().find(|m| m.drm_format_modifier != 0).or(ok.first()) };
        let Some(pick) = pick else { return Ok(None) };
        let modifier = pick.drm_format_modifier;
        let mods_arr = [modifier];
        let mut mod_list = vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(&mods_arr);
        let mut ext_info = vk::ExternalMemoryImageCreateInfo::default().handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let ici = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(fmt)
            .extent(vk::Extent3D { width: w, height: h, depth: 1 })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut ext_info)
            .push_next(&mut mod_list);
        let img = unsafe { d.create_image(&ici, None) }.map_err(vk_err("vkCreateImage(export)"))?;
        let req = unsafe { d.get_image_memory_requirements(img) };
        let Some(ty) = self.ctx.memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::empty(), vk::MemoryPropertyFlags::HOST_VISIBLE) else {
            unsafe { d.destroy_image(img, None) };
            return Ok(None);
        };
        let mut ded = vk::MemoryDedicatedAllocateInfo::default().image(img);
        let mut exp = vk::ExportMemoryAllocateInfo::default().handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mem = unsafe { d.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(ty).push_next(&mut ded).push_next(&mut exp), None) }
            .map_err(vk_err("vkAllocateMemory(export)"))?;
        unsafe { d.bind_image_memory(img, mem, 0) }.map_err(vk_err("vkBindImageMemory(export)"))?;
        // fill: staging buffer -> the two planes
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let mut data = y.to_vec();
        data.extend_from_slice(uv);
        let (buf, bmem, p) = self.host_buffer(data.len() as u64, vk::BufferUsageFlags::TRANSFER_SRC)?;
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len()) };
        let sub = |a| vk::ImageSubresourceLayers { aspect_mask: a, mip_level: 0, base_array_layer: 0, layer_count: 1 };
        let rng = vk::ImageSubresourceRange { aspect_mask: vk::ImageAspectFlags::PLANE_0 | vk::ImageAspectFlags::PLANE_1, base_mip_level: 0, level_count: 1, base_array_layer: 0, layer_count: 1 };
        let r = self.submit(|cb| unsafe {
            let b = |from, to, sa, da| {
                vk::ImageMemoryBarrier::default()
                    .src_access_mask(sa)
                    .dst_access_mask(da)
                    .old_layout(from)
                    .new_layout(to)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(img)
                    .subresource_range(rng)
            };
            d.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TOP_OF_PIPE, vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[], &[], &[b(vk::ImageLayout::UNDEFINED, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::AccessFlags::empty(), vk::AccessFlags::TRANSFER_WRITE)]);
            let regs = [
                vk::BufferImageCopy::default().buffer_offset(0).buffer_row_length(w).image_subresource(sub(vk::ImageAspectFlags::PLANE_0)).image_extent(vk::Extent3D { width: w, height: h, depth: 1 }),
                vk::BufferImageCopy::default().buffer_offset(y.len() as u64).buffer_row_length(cw).image_subresource(sub(vk::ImageAspectFlags::PLANE_1)).image_extent(vk::Extent3D { width: cw, height: ch, depth: 1 }),
            ];
            d.cmd_copy_buffer_to_image(cb, buf, img, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &regs);
            d.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::ALL_COMMANDS, vk::DependencyFlags::empty(), &[], &[], &[b(vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::GENERAL, vk::AccessFlags::TRANSFER_WRITE, vk::AccessFlags::MEMORY_READ)]);
        });
        unsafe {
            d.destroy_buffer(buf, None);
            d.free_memory(bmem, None);
        }
        r?;
        let raw = unsafe { efd.get_memory_fd(&vk::MemoryGetFdInfoKHR::default().memory(mem).handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)) }.map_err(vk_err("vkGetMemoryFdKHR"))?;
        let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) };
        let lay = |a| unsafe { d.get_image_subresource_layout(img, vk::ImageSubresource { aspect_mask: a, mip_level: 0, array_layer: 0 }) };
        let (l0, l1) = (lay(vk::ImageAspectFlags::MEMORY_PLANE_0_EXT), lay(vk::ImageAspectFlags::MEMORY_PLANE_1_EXT));
        use std::os::fd::AsRawFd;
        let rawfd = fd.as_raw_fd();
        Ok(Some(ExportedNv12 {
            dev: d.clone(),
            img,
            mem,
            fd,
            frame: crate::DmabufNv12 {
                width: w,
                height: h,
                modifier,
                planes: [
                    crate::DmabufPlane { fd: rawfd, offset: l0.offset as u32, stride: l0.row_pitch as u32 },
                    crate::DmabufPlane { fd: rawfd, offset: l1.offset as u32, stride: l1.row_pitch as u32 },
                ],
            },
        }))
    }
}
