use crate::error::{Error, vk_err};
use crate::ffi::*;
use crate::field::Field;
use crate::gpu::Context;
use crate::ui::ui_stride;
pub use crate::gpu::GpuSelector;
use ash::vk::{self, Handle};
use std::os::fd::{AsRawFd, RawFd};
use std::os::raw::c_char;
use std::path::PathBuf;
use std::time::Duration;

/// What the sender needs to be told once.
#[derive(Clone, Debug)]
pub struct SenderConfig {
    /// The GPU to run on: the one that holds the DMA-BUFs (the encoder's DRM render node), so an import never crosses devices.
    pub gpu: GpuSelector,
    /// A file the Vulkan pipeline cache is loaded from and saved to (creating all pipelines takes hundreds of ms without it). Missing / corrupt = a
    /// cold start; written once after the pipelines exist. Atomic (temp file + rename).
    pub pipeline_cache: Option<PathBuf>,
    /// Also search every frame for the interface (HUD, crosshair): see [`Sender::ui_mask`]. Costs 16 bytes of GPU memory per pixel.
    pub ui: bool,
    /// Enable the validation layer if installed (tests).
    pub validation: bool,
}

impl Default for SenderConfig {
    fn default() -> Self {
        SenderConfig { gpu: GpuSelector::Any, pipeline_cache: None, ui: true, validation: false }
    }
}

/// One memory plane of a DMA-BUF.
#[derive(Clone, Copy, Debug)]
pub struct DmabufPlane {
    /// The file descriptor of the buffer object this plane lives in. Duplicated internally; the caller keeps ownership of its own.
    pub fd: RawFd,
    /// Byte offset of the plane in the buffer object, and its row pitch in bytes.
    pub offset: u32,
    pub stride: u32,
}

/// An NV12 (8-bit 4:2:0, Y plane then interleaved CbCr plane) DMA-BUF. `planes[0]` = Y, `planes[1]` = CbCr. Both planes must live in the SAME buffer
/// object (the same file, as VA-API and GStreamer export NV12); a modifier that needs more than two memory planes (compression metadata) is refused.
#[derive(Clone, Copy, Debug)]
pub struct DmabufNv12 {
    pub width: u32,
    pub height: u32,
    /// The DRM format modifier (`DRM_FORMAT_MOD_LINEAR` = 0, or the driver's tiling).
    pub modifier: u64,
    pub planes: [DmabufPlane; 2],
}

struct Slot {
    y: vk::Image,
    y_mem: vk::DeviceMemory,
    y_view: vk::ImageView,
    c: vk::Image,
    c_mem: vk::DeviceMemory,
    c_view: vk::ImageView,
    fresh: bool, // layout still UNDEFINED
}

struct HostBuf {
    buf: vk::Buffer,
    mem: vk::DeviceMemory,
    ptr: *mut u8,
    size: u64,
}

struct Imported {
    img: vk::Image,
    mem: vk::DeviceMemory,
}

/// The streamer's motion estimator: a Vulkan device of its own, on the GPU that holds the encoder's frames. Each frame goes in as an NV12 DMA-BUF
/// (or plain memory); it is copied into the sender's own images and released at once (the call returns only after the GPU copy and estimate
/// finished, so no producer buffer is held), the motion search runs against the previous frame, and the result comes back as a [`Field`].
///
/// # Rules
/// * Slow parts: [`Sender::new`] (instance and device) and [`Sender::prepare`] / the first frame (pipelines; with a pipeline cache file about 10x
///   faster the second time) take 100s of ms: run them on the estimator thread. `Sender` is `Send`, not `Sync`; every call blocks until the GPU is done
///   (a few ms per 1080p pair) and needs `&mut self`: one estimator thread owns it.
/// * The first frame after `new`, [`reset`](Sender::reset), a size change or an error returns `Ok(None)` (no previous frame to compare); each later
///   one `Ok(Some(field))` for the pair (previous frame, this frame), `field.dirs[0]` = previous -> this.
/// * Reset on every discontinuity (a dropped frame, an encoder restart, a branch swap, a resize): estimating across a gap yields a field for a pair
///   the viewer does not see. Frames of different sizes reset on their own.
/// * The DMA-BUF's content must be complete when the call is made (the producer's work finished: Vulkan does not wait for implicit fences of an
///   imported buffer). The fds are only read during the call.
/// * After an `Err` the sender stays usable except `Error::Unsupported("device lost")`; callers treat any error as "no motion data for this frame".
pub struct Sender {
    ctx: Context,
    cache: vk::PipelineCache,
    cache_path: Option<PathBuf>,
    pool: vk::CommandPool,
    cb: vk::CommandBuffer,
    fence: vk::Fence,
    h: *mut Fgc,
    size: (u32, u32),
    slots: Vec<Slot>,
    cur: usize,
    have_prev: bool,
    out: Option<HostBuf>,
    ui: bool,
    ui_out: Option<HostBuf>,
    mask: Vec<u32>,
    staging: Option<HostBuf>,
    field_words: usize,
    grid: (u16, u16),
    broken: bool,
    /// The modifier found usable last (asked once, not per frame).
    checked_modifier: std::cell::Cell<Option<u64>>,
}

unsafe impl Send for Sender {}

const NV12: vk::Format = vk::Format::G8_B8R8_2PLANE_420_UNORM;

fn frame(s: &Slot) -> FgcFrame {
    FgcFrame { view: s.y_view.as_raw(), chroma: s.c_view.as_raw() }
}

impl Sender {
    /// Creates the Vulkan instance and device (no pipelines yet). `Err(Unsupported)` when there is no Vulkan loader, no matching GPU, or the GPU
    /// lacks the features the NV12 path needs.
    pub fn new(cfg: &SenderConfig) -> Result<Sender, Error> {
        let ctx = Context::new(&cfg.gpu, cfg.validation)?;
        if !ctx.has_nv12 {
            return Err(Error::Unsupported("the device lacks shaderStorageImageExtendedFormats / samplerYcbcrConversion".into()));
        }
        let d = &ctx.device;
        let mut cache_data = Vec::new();
        if let Some(p) = &cfg.pipeline_cache {
            if let Ok(b) = std::fs::read(p) {
                cache_data = b;
            }
        }
        let mk_cache = |data: &[u8]| unsafe { d.create_pipeline_cache(&vk::PipelineCacheCreateInfo::default().initial_data(data), None) };
        let cache = match mk_cache(&cache_data) {
            Ok(c) => c,
            Err(_) => mk_cache(&[]).map_err(vk_err("vkCreatePipelineCache"))?, // a corrupt file: cold start
        };
        let pool = unsafe { d.create_command_pool(&vk::CommandPoolCreateInfo::default().queue_family_index(ctx.qfi).flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER), None) }
            .map_err(vk_err("vkCreateCommandPool"))?;
        let cb = unsafe { d.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(pool).command_buffer_count(1)) }
            .map_err(vk_err("vkAllocateCommandBuffers"))?[0];
        let fence = unsafe { d.create_fence(&vk::FenceCreateInfo::default(), None) }.map_err(vk_err("vkCreateFence"))?;
        Ok(Sender {
            ctx,
            cache,
            cache_path: cfg.pipeline_cache.clone(),
            pool,
            cb,
            fence,
            h: std::ptr::null_mut(),
            size: (0, 0),
            slots: Vec::new(),
            cur: 0,
            have_prev: false,
            out: None,
            ui: cfg.ui,
            ui_out: None,
            mask: Vec::new(),
            staging: None,
            field_words: 0,
            grid: (0, 0),
            broken: false,
            checked_modifier: Default::default(),
        })
    }

    /// The GPU this sender runs on.
    pub fn device_name(&self) -> &str {
        &self.ctx.device_name
    }
    /// Whether DMA-BUF import is available on this device (otherwise only [`estimate_memory`](Sender::estimate_memory) works).
    pub fn supports_dmabuf(&self) -> bool {
        self.ctx.has_dmabuf
    }
    /// The level-0 grid of the fields for the current size (0 x 0 before the first frame / `prepare`).
    pub fn grid(&self) -> (u16, u16) {
        self.grid
    }
    /// The context (tests).
    #[doc(hidden)]
    pub fn context(&self) -> &Context {
        &self.ctx
    }

    /// Creates the library's pipelines and buffers for `width` x `height` (the first frame would do so on its own). Call it from the estimator
    /// thread before the first frame to take the pipeline-creation time out of the frame path.
    pub fn prepare(&mut self, width: u32, height: u32) -> Result<(), Error> {
        self.ensure_size(width, height)
    }

    /// Forgets the previous frame: the next call returns `Ok(None)`.
    pub fn reset(&mut self) {
        self.have_prev = false;
    }

    /// The interface pixels of the newest frame, found on every frame given so far (`None` without [`SenderConfig::ui`] or before the first frame).
    /// One bit per pixel ([`ui_stride`]). A pixel counts after 8 still frames and stops after 4 that changed; one that changed against the frame before is left out.
    pub fn ui_mask(&self) -> Option<&[u32]> {
        self.ui_out.is_some().then_some(&self.mask[..])
    }

    /// Turns the library's GPU timestamps on (the next estimate is profiled).
    pub fn set_profiling(&mut self, on: bool) -> bool {
        !self.h.is_null() && unsafe { fgc_set_profiling(self.h, on as i32) != 0 }
    }
    /// The last profiled estimate's stamps as (name, ms).
    pub fn read_timings(&mut self) -> Vec<(String, f64)> {
        if self.h.is_null() {
            return vec![];
        }
        let mut names = [[0 as c_char; 32]; 64];
        let mut ticks = [0u64; 64];
        let n = unsafe { fgc_read_timings(self.h, 64, names.as_mut_ptr(), ticks.as_mut_ptr()) };
        (0..n)
            .map(|i| {
                let b: Vec<u8> = names[i].iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
                (String::from_utf8_lossy(&b).into_owned(), ticks[i] as f64 * self.ctx.timestamp_period as f64 * 1e-6)
            })
            .collect()
    }

    fn check_alive(&self) -> Result<(), Error> {
        if self.broken {
            Err(Error::Unsupported("device lost".into()))
        } else {
            Ok(())
        }
    }

    fn ensure_size(&mut self, w: u32, h: u32) -> Result<(), Error> {
        self.check_alive()?;
        if self.size == (w, h) && !self.h.is_null() {
            return Ok(());
        }
        if w < 16 || h < 16 || w > 16384 || h > 16384 {
            return Err(Error::InvalidFrame(format!("frame size {w}x{h}")));
        }
        self.have_prev = false;
        self.free_slots();
        self.size = (0, 0);
        let fmt = vk::Format::R8_UNORM.as_raw() as u32;
        if self.h.is_null() {
            let table = self.ctx.lib_table(self.cache);
            let mut err = [0 as c_char; 256];
            let hh = unsafe { fgc_create(&table, w, h, fmt, self.ui as i32, 0.0, err.as_mut_ptr(), err.len()) };
            if hh.is_null() {
                let b: Vec<u8> = err.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
                return Err(Error::Library(String::from_utf8_lossy(&b).into_owned()));
            }
            self.h = hh;
            self.save_cache();
        } else if unsafe { fgc_resize(self.h, w, h, fmt) } == 0 {
            return Err(Error::Library(format!("cannot hold {w}x{h}")));
        }
        let (mut gw, mut gh, mut bytes) = (0u32, 0u32, 0u64);
        if unsafe { fgc_field_layout(self.h, &mut gw, &mut gh, &mut bytes) } == 0 {
            return Err(Error::Library("this size does not support motion fields".into()));
        }
        self.free_host_bufs();
        self.out = Some(self.alloc_host(bytes.max(64), vk::BufferUsageFlags::TRANSFER_DST)?);
        if self.ui {
            let bytes = unsafe { fgc_ui_plane_bytes(self.h) };
            self.ui_out = Some(self.alloc_host(bytes, vk::BufferUsageFlags::STORAGE_BUFFER)?);
            self.mask = vec![0; ui_stride(w) * h as usize];
        }
        self.field_words = (bytes / 4) as usize;
        self.grid = (gw as u16, gh as u16);
        for _ in 0..2 {
            let s = self.alloc_slot(w, h)?;
            self.slots.push(s);
        }
        self.size = (w, h);
        self.cur = 0;
        Ok(())
    }

    fn save_cache(&self) {
        let Some(p) = &self.cache_path else { return };
        let Ok(data) = (unsafe { self.ctx.device.get_pipeline_cache_data(self.cache) }) else { return };
        if data.is_empty() {
            return;
        }
        let tmp = p.with_extension("tmp");
        if std::fs::write(&tmp, &data).is_ok() && std::fs::rename(&tmp, p).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }

    // ---------------------------------------------------------------- resources
    fn alloc_host(&self, size: u64, usage: vk::BufferUsageFlags) -> Result<HostBuf, Error> {
        let d = &self.ctx.device;
        let buf = unsafe { d.create_buffer(&vk::BufferCreateInfo::default().size(size).usage(usage), None) }.map_err(vk_err("vkCreateBuffer"))?;
        let req = unsafe { d.get_buffer_memory_requirements(buf) };
        let want = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        // The CPU reads the field from here: from write-combined memory (the first type on most drivers) that is many times slower.
        let cached = self.ctx.memory_type(req.memory_type_bits, want | vk::MemoryPropertyFlags::HOST_CACHED, vk::MemoryPropertyFlags::empty());
        let Some(ty) = cached.or_else(|| self.ctx.memory_type(req.memory_type_bits, want, vk::MemoryPropertyFlags::empty())) else {
            unsafe { d.destroy_buffer(buf, None) };
            return Err(Error::Unsupported("no host-visible coherent memory".into()));
        };
        let mem = match unsafe { d.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(ty), None) } {
            Ok(m) => m,
            Err(e) => {
                unsafe { d.destroy_buffer(buf, None) };
                return Err(Error::Vulkan("vkAllocateMemory", e));
            }
        };
        let bad = |e, call| {
            unsafe {
                d.free_memory(mem, None);
                d.destroy_buffer(buf, None);
            }
            Error::Vulkan(call, e)
        };
        if let Err(e) = unsafe { d.bind_buffer_memory(buf, mem, 0) } {
            return Err(bad(e, "vkBindBufferMemory"));
        }
        let ptr = match unsafe { d.map_memory(mem, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty()) } {
            Ok(p) => p as *mut u8,
            Err(e) => return Err(bad(e, "vkMapMemory")),
        };
        Ok(HostBuf { buf, mem, ptr, size })
    }

    fn free_host(&self, b: HostBuf) {
        unsafe {
            self.ctx.device.unmap_memory(b.mem);
            self.ctx.device.destroy_buffer(b.buf, None);
            self.ctx.device.free_memory(b.mem, None);
        }
    }

    fn free_host_bufs(&mut self) {
        if let Some(b) = self.out.take() {
            self.free_host(b);
        }
        if let Some(b) = self.ui_out.take() {
            self.free_host(b);
        }
        if let Some(b) = self.staging.take() {
            self.free_host(b);
        }
    }

    fn make_image(&self, fmt: vk::Format, w: u32, h: u32) -> Result<(vk::Image, vk::DeviceMemory, vk::ImageView), Error> {
        let d = &self.ctx.device;
        let ici = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(fmt)
            .extent(vk::Extent3D { width: w, height: h, depth: 1 })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        let img = unsafe { d.create_image(&ici, None) }.map_err(vk_err("vkCreateImage"))?;
        let req = unsafe { d.get_image_memory_requirements(img) };
        let Some(ty) = self.ctx.memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL, vk::MemoryPropertyFlags::empty()) else {
            unsafe { d.destroy_image(img, None) };
            return Err(Error::Unsupported("no device-local memory".into()));
        };
        let mem = match unsafe { d.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(ty), None) } {
            Ok(m) => m,
            Err(e) => {
                unsafe { d.destroy_image(img, None) };
                return Err(Error::Vulkan("vkAllocateMemory", e));
            }
        };
        let cleanup = |e, call| {
            unsafe {
                d.destroy_image(img, None);
                d.free_memory(mem, None);
            }
            Error::Vulkan(call, e)
        };
        if let Err(e) = unsafe { d.bind_image_memory(img, mem, 0) } {
            return Err(cleanup(e, "vkBindImageMemory"));
        }
        let vci = vk::ImageViewCreateInfo::default()
            .image(img)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(fmt)
            .subresource_range(vk::ImageSubresourceRange { aspect_mask: vk::ImageAspectFlags::COLOR, base_mip_level: 0, level_count: 1, base_array_layer: 0, layer_count: 1 });
        match unsafe { d.create_image_view(&vci, None) } {
            Ok(v) => Ok((img, mem, v)),
            Err(e) => Err(cleanup(e, "vkCreateImageView")),
        }
    }

    fn alloc_slot(&self, w: u32, h: u32) -> Result<Slot, Error> {
        let (y, y_mem, y_view) = self.make_image(vk::Format::R8_UNORM, w, h)?;
        match self.make_image(vk::Format::R8G8_UNORM, w.div_ceil(2), h.div_ceil(2)) {
            Ok((c, c_mem, c_view)) => Ok(Slot { y, y_mem, y_view, c, c_mem, c_view, fresh: true }),
            Err(e) => {
                unsafe {
                    self.ctx.device.destroy_image_view(y_view, None);
                    self.ctx.device.destroy_image(y, None);
                    self.ctx.device.free_memory(y_mem, None);
                }
                Err(e)
            }
        }
    }

    fn free_slots(&mut self) {
        let d = &self.ctx.device;
        for s in self.slots.drain(..) {
            unsafe {
                let _ = d.device_wait_idle();
                d.destroy_image_view(s.y_view, None);
                d.destroy_image_view(s.c_view, None);
                d.destroy_image(s.y, None);
                d.destroy_image(s.c, None);
                d.free_memory(s.y_mem, None);
                d.free_memory(s.c_mem, None);
            }
        }
    }

    // ---------------------------------------------------------------- frames in
    /// Imports `frame` (an NV12 DMA-BUF), copies it into the sender's own images, releases the import, and estimates against the previous frame.
    pub fn estimate_dmabuf(&mut self, frame: &DmabufNv12) -> Result<Option<Field>, Error> {
        self.check_alive()?;
        if !self.ctx.has_dmabuf {
            return Err(Error::Unsupported("the device cannot import DMA-BUFs".into()));
        }
        if frame.planes[0].fd < 0 || frame.planes[1].fd < 0 {
            return Err(Error::InvalidFrame("negative fd".into()));
        }
        self.ensure_size(frame.width, frame.height)?;
        // the same buffer object: compare inodes of the two fds (two fds of one dma-buf share st_ino)
        if !same_file(frame.planes[0].fd, frame.planes[1].fd) {
            return Err(Error::InvalidFrame("the two planes are in different buffer objects (not supported)".into()));
        }
        let fd = dup_cloexec(frame.planes[0].fd).map_err(|e| Error::InvalidFrame(format!("dup: {e}")))?;
        let imp = self.import(frame, fd)?; // takes ownership of fd (closed on failure)
        let r = self.run(Some(&imp), None);
        // (after a lost device or a wait that timed out the GPU may still be reading it: leak it, like everything else then)
        if !self.broken {
            unsafe {
                self.ctx.device.destroy_image(imp.img, None);
                self.ctx.device.free_memory(imp.mem, None);
            }
        }
        r
    }

    /// The same as [`estimate_dmabuf`](Sender::estimate_dmabuf) for frames in ordinary memory: `y` is `height` rows of `y_stride` bytes, `uv` is
    /// `ceil(height / 2)` rows of `uv_stride` bytes (interleaved CbCr, `uv_stride` even, at least `2 * ceil(width / 2)`). Used when no DMA-BUF is
    /// available and as the reference of the tests.
    pub fn estimate_memory(&mut self, width: u32, height: u32, y: &[u8], y_stride: usize, uv: &[u8], uv_stride: usize) -> Result<Option<Field>, Error> {
        self.check_alive()?;
        let (cw, ch) = (width.div_ceil(2) as usize, height.div_ceil(2) as usize);
        if y_stride < width as usize || uv_stride < 2 * cw || uv_stride % 2 != 0 || y.len() < y_stride * (height as usize - 1) + width as usize || uv.len() < uv_stride * (ch - 1) + 2 * cw {
            return Err(Error::InvalidFrame("plane too small for the size and stride".into()));
        }
        self.ensure_size(width, height)?;
        let need = y_stride * height as usize + uv_stride * ch;
        if self.staging.as_ref().is_none_or(|s| (s.size as usize) < need) {
            if let Some(s) = self.staging.take() {
                self.free_host(s);
            }
            self.staging = Some(self.alloc_host(need as u64, vk::BufferUsageFlags::TRANSFER_SRC)?);
        }
        let st = self.staging.as_ref().unwrap();
        unsafe {
            std::ptr::copy_nonoverlapping(y.as_ptr(), st.ptr, y_stride * (height as usize - 1) + width as usize);
            std::ptr::copy_nonoverlapping(uv.as_ptr(), st.ptr.add(y_stride * height as usize), uv_stride * (ch - 1) + 2 * cw);
        }
        self.run(None, Some((y_stride, uv_stride)))
    }

    /// Is the modifier usable for NV12 + TRANSFER_SRC with 2 memory planes?
    fn check_modifier(&self, modifier: u64) -> Result<(), Error> {
        let mut mods = vk::DrmFormatModifierPropertiesListEXT::default();
        let mut fp2 = vk::FormatProperties2::default().push_next(&mut mods);
        unsafe { self.ctx.instance.get_physical_device_format_properties2(self.ctx.phys, NV12, &mut fp2) };
        let mut list = vec![vk::DrmFormatModifierPropertiesEXT::default(); mods.drm_format_modifier_count as usize];
        let mut mods = vk::DrmFormatModifierPropertiesListEXT::default().drm_format_modifier_properties(&mut list);
        let mut fp2 = vk::FormatProperties2::default().push_next(&mut mods);
        unsafe { self.ctx.instance.get_physical_device_format_properties2(self.ctx.phys, NV12, &mut fp2) };
        match list.iter().find(|m| m.drm_format_modifier == modifier) {
            Some(m) if m.drm_format_modifier_plane_count != 2 => {
                Err(Error::InvalidFrame(format!("modifier {modifier:#x} has {} memory planes (only 2 supported)", m.drm_format_modifier_plane_count)))
            }
            Some(m) if m.drm_format_modifier_tiling_features.contains(vk::FormatFeatureFlags::TRANSFER_SRC) => Ok(()),
            _ => Err(Error::InvalidFrame(format!("modifier {modifier:#x} is not usable for NV12 on this device"))),
        }
    }

    fn import(&self, f: &DmabufNv12, fd: RawFd) -> Result<Imported, Error> {
        let close = |fd: RawFd| unsafe {
            libc::close(fd);
        };
        let (Some(drm), Some(efd)) = (self.ctx.drm_mod.as_ref(), self.ctx.ext_mem_fd.as_ref()) else {
            close(fd);
            return Err(Error::Unsupported("DMA-BUF extensions missing".into()));
        };
        let _ = drm;
        let d = &self.ctx.device;
        if self.checked_modifier.get() != Some(f.modifier) {
            if let Err(e) = self.check_modifier(f.modifier) {
                close(fd);
                return Err(e);
            }
            self.checked_modifier.set(Some(f.modifier));
        }
        let layouts = [
            vk::SubresourceLayout { offset: f.planes[0].offset as u64, size: 0, row_pitch: f.planes[0].stride as u64, array_pitch: 0, depth_pitch: 0 },
            vk::SubresourceLayout { offset: f.planes[1].offset as u64, size: 0, row_pitch: f.planes[1].stride as u64, array_pitch: 0, depth_pitch: 0 },
        ];
        let mut mod_info = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default().drm_format_modifier(f.modifier).plane_layouts(&layouts);
        let mut ext_info = vk::ExternalMemoryImageCreateInfo::default().handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let ici = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(NV12)
            .extent(vk::Extent3D { width: f.width, height: f.height, depth: 1 })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::TRANSFER_SRC)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut ext_info)
            .push_next(&mut mod_info);
        let img = match unsafe { d.create_image(&ici, None) } {
            Ok(i) => i,
            Err(e) => {
                close(fd);
                return Err(Error::Vulkan("vkCreateImage(dma-buf)", e));
            }
        };
        let req = unsafe { d.get_image_memory_requirements(img) };
        let mut fdp = vk::MemoryFdPropertiesKHR::default();
        if let Err(e) = unsafe { efd.get_memory_fd_properties(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT, fd, &mut fdp) } {
            unsafe { d.destroy_image(img, None) };
            close(fd);
            return Err(Error::Vulkan("vkGetMemoryFdPropertiesKHR", e));
        }
        let bits = req.memory_type_bits & fdp.memory_type_bits;
        let Some(ty) = (0..self.ctx.mem_props.memory_type_count).find(|&i| bits & (1 << i) != 0) else {
            unsafe { d.destroy_image(img, None) };
            close(fd);
            return Err(Error::InvalidFrame("no memory type for the DMA-BUF".into()));
        };
        let size = unsafe {
            let end = libc::lseek(fd, 0, libc::SEEK_END);
            libc::lseek(fd, 0, libc::SEEK_SET);
            if end > 0 { end as u64 } else { req.size }
        };
        let mut ded = vk::MemoryDedicatedAllocateInfo::default().image(img);
        let mut imp = vk::ImportMemoryFdInfoKHR::default().handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT).fd(fd);
        let mai = vk::MemoryAllocateInfo::default().allocation_size(size.max(req.size)).memory_type_index(ty).push_next(&mut ded).push_next(&mut imp);
        let mem = match unsafe { d.allocate_memory(&mai, None) } {
            Ok(m) => m, // the fd now belongs to Vulkan
            Err(e) => {
                unsafe { d.destroy_image(img, None) };
                close(fd);
                return Err(Error::Vulkan("vkAllocateMemory(dma-buf)", e));
            }
        };
        if let Err(e) = unsafe { d.bind_image_memory(img, mem, 0) } {
            unsafe {
                d.destroy_image(img, None);
                d.free_memory(mem, None);
            }
            return Err(Error::Vulkan("vkBindImageMemory(dma-buf)", e));
        }
        Ok(Imported { img, mem })
    }

    // ---------------------------------------------------------------- the one submission
    fn run(&mut self, imp: Option<&Imported>, upload: Option<(usize, usize)>) -> Result<Option<Field>, Error> {
        let (w, h) = self.size;
        let d = self.ctx.device.clone();
        let cur = self.cur;
        let have_prev = self.have_prev;
        let cb = self.cb;
        let range = |aspect| vk::ImageSubresourceRange { aspect_mask: aspect, base_mip_level: 0, level_count: 1, base_array_layer: 0, layer_count: 1 };
        unsafe {
            d.reset_command_buffer(cb, vk::CommandBufferResetFlags::empty()).map_err(vk_err("vkResetCommandBuffer"))?;
            d.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT)).map_err(vk_err("vkBeginCommandBuffer"))?;
            let slot = &self.slots[cur];
            let mut pre = vec![];
            // own images -> TRANSFER_DST (their content is overwritten completely)
            for img in [slot.y, slot.c] {
                pre.push(
                    vk::ImageMemoryBarrier::default()
                        .src_access_mask(vk::AccessFlags::SHADER_READ)
                        .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                        .old_layout(vk::ImageLayout::UNDEFINED)
                        .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .image(img)
                        .subresource_range(range(vk::ImageAspectFlags::COLOR)),
                );
            }
            if let Some(i) = imp {
                let foreign = if self.ctx.has_foreign { vk::QUEUE_FAMILY_FOREIGN_EXT } else { vk::QUEUE_FAMILY_EXTERNAL };
                pre.push(
                    vk::ImageMemoryBarrier::default()
                        .src_access_mask(vk::AccessFlags::empty())
                        .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                        .old_layout(vk::ImageLayout::UNDEFINED)
                        .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                        .src_queue_family_index(foreign)
                        .dst_queue_family_index(self.ctx.qfi)
                        .image(i.img)
                        .subresource_range(range(vk::ImageAspectFlags::PLANE_0 | vk::ImageAspectFlags::PLANE_1)),
                );
            }
            d.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::ALL_COMMANDS, vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[], &[], &pre);
            let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
            let sub = |aspect| vk::ImageSubresourceLayers { aspect_mask: aspect, mip_level: 0, base_array_layer: 0, layer_count: 1 };
            if let Some(i) = imp {
                let ry = [vk::ImageCopy::default().src_subresource(sub(vk::ImageAspectFlags::PLANE_0)).dst_subresource(sub(vk::ImageAspectFlags::COLOR)).extent(vk::Extent3D { width: w, height: h, depth: 1 })];
                let rc = [vk::ImageCopy::default().src_subresource(sub(vk::ImageAspectFlags::PLANE_1)).dst_subresource(sub(vk::ImageAspectFlags::COLOR)).extent(vk::Extent3D { width: cw, height: ch, depth: 1 })];
                d.cmd_copy_image(cb, i.img, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, slot.y, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &ry);
                d.cmd_copy_image(cb, i.img, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, slot.c, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &rc);
            } else if let (Some((ys, uvs)), Some(st)) = (upload, self.staging.as_ref()) {
                let ry = [vk::BufferImageCopy::default().buffer_offset(0).buffer_row_length(ys as u32).image_subresource(sub(vk::ImageAspectFlags::COLOR)).image_extent(vk::Extent3D { width: w, height: h, depth: 1 })];
                let rc = [vk::BufferImageCopy::default()
                    .buffer_offset((ys * h as usize) as u64)
                    .buffer_row_length((uvs / 2) as u32)
                    .image_subresource(sub(vk::ImageAspectFlags::COLOR))
                    .image_extent(vk::Extent3D { width: cw, height: ch, depth: 1 })];
                d.cmd_copy_buffer_to_image(cb, st.buf, slot.y, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &ry);
                d.cmd_copy_buffer_to_image(cb, st.buf, slot.c, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &rc);
            }
            // own images -> GENERAL for the library (and, for the previous slot, nothing changes: it is GENERAL already)
            let post: Vec<_> = [slot.y, slot.c]
                .iter()
                .map(|&img| {
                    vk::ImageMemoryBarrier::default()
                        .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                        .dst_access_mask(vk::AccessFlags::SHADER_READ)
                        .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                        .new_layout(vk::ImageLayout::GENERAL)
                        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .image(img)
                        .subresource_range(range(vk::ImageAspectFlags::COLOR))
                })
                .collect();
            d.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::COMPUTE_SHADER, vk::DependencyFlags::empty(), &[], &[], &post);
            let mut estimated = true;
            fgc_begin_frame(self.h);
            if let Some(o) = &self.ui_out {
                // every frame, also the first after a gap: a pixel that looks the same on both sides of the gap is still
                estimated = fgc_ui_export(self.h, cb.as_raw(), frame(&self.slots[cur]), o.buf.as_raw()) != 0;
            }
            if have_prev && estimated {
                let prev = &self.slots[1 - cur];
                let out = self.out.as_ref().unwrap();
                estimated = fgc_estimate_export(self.h, cb.as_raw(), frame(prev), frame(&self.slots[cur]), out.buf.as_raw(), 0, 1) != 0;
            }
            d.end_command_buffer(cb).map_err(vk_err("vkEndCommandBuffer"))?;
            if !estimated {
                // Nothing is submitted, so this frame's copy is not made either: start over with the next one.
                self.have_prev = false;
                return Err(Error::Library("the estimate was refused".into()));
            }
            d.reset_fences(&[self.fence]).map_err(vk_err("vkResetFences"))?;
            let cbs = [cb];
            let si = [vk::SubmitInfo::default().command_buffers(&cbs)];
            if let Err(e) = d.queue_submit(self.ctx.queue, &si, self.fence) {
                if e == vk::Result::ERROR_DEVICE_LOST {
                    self.broken = true;
                }
                return Err(Error::Vulkan("vkQueueSubmit", e));
            }
            match d.wait_for_fences(&[self.fence], true, Duration::from_secs(2).as_nanos() as u64) {
                Ok(()) => {}
                Err(e) => {
                    self.broken = true; // (a stuck GPU: resources may still be in use, so nothing is freed from here on)
                    return Err(Error::Vulkan("vkWaitForFences", e));
                }
            }
        }
        self.slots[cur].fresh = false;
        if let Some(o) = &self.ui_out {
            let n = self.mask.len();
            self.mask.copy_from_slice(unsafe { std::slice::from_raw_parts(o.ptr as *const u32, n) });
        }
        self.cur = 1 - cur;
        let was_prev = self.have_prev;
        self.have_prev = true;
        if !was_prev {
            return Ok(None);
        }
        let out = self.out.as_ref().unwrap();
        let words = unsafe { std::slice::from_raw_parts(out.ptr as *const u32, self.field_words) };
        Field::from_words(words).map(Some)
    }
}

fn same_file(a: RawFd, b: RawFd) -> bool {
    if a == b {
        return true;
    }
    let mut sa: libc::stat = unsafe { std::mem::zeroed() };
    let mut sb: libc::stat = unsafe { std::mem::zeroed() };
    unsafe { libc::fstat(a, &mut sa) == 0 && libc::fstat(b, &mut sb) == 0 && sa.st_ino == sb.st_ino && sa.st_dev == sb.st_dev }
}

fn dup_cloexec(fd: RawFd) -> std::io::Result<RawFd> {
    let r = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
    if r < 0 { Err(std::io::Error::last_os_error()) } else { Ok(r) }
}

impl Drop for Sender {
    fn drop(&mut self) {
        if self.broken {
            // a stuck GPU: leaking is safer than destroying objects it may still use (the process is about to drop the whole device anyway)
            std::mem::forget(std::mem::replace(&mut self.slots, Vec::new()));
            return;
        }
        unsafe {
            let _ = self.ctx.device.device_wait_idle();
            if !self.h.is_null() {
                fgc_destroy(self.h);
            }
        }
        self.free_slots();
        self.free_host_bufs();
        unsafe {
            self.ctx.device.destroy_fence(self.fence, None);
            self.ctx.device.destroy_command_pool(self.pool, None);
            self.save_cache();
            self.ctx.device.destroy_pipeline_cache(self.cache, None);
        }
    }
}

#[allow(dead_code)]
fn _assert_send<T: Send>() {}
#[allow(dead_code)]
fn _check() {
    _assert_send::<Sender>();
    let _ = std::os::fd::OwnedFd::as_raw_fd;
}
