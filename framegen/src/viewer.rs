use crate::error::{Error, vk_err};
use crate::ffi::*;
use crate::field::Field;
use crate::ui::{UiSource, ui_stride};
use ash::vk::{self, Handle};
use std::os::raw::c_char;

/// One timestamp interval of the library's last profiled estimate or synthesis (see [`Viewer::set_profiling`]).
#[derive(Clone, Debug, PartialEq)]
pub struct ViewerTimings {
    pub name: String,
    /// GPU time between the previous stamp and this one, milliseconds.
    pub ms: f64,
}

const FIELD_RING: usize = 8;

struct Staging {
    buf: vk::Buffer,
    mem: vk::DeviceMemory,
    ptr: *mut u32,
}

/// The frame-generation library recorded on a Vulkan device that belongs to somebody else (the client's wgpu device).
///
/// The preset is fixed: V3.5, Fluidity blend, flow scale 4, HUD bonus 2.5; UI protection as the [`UiSource`] given to `new` says; views are `R8G8B8A8_UNORM`.
///
/// # Rules (the caller keeps them; every function below that records is `unsafe` for that reason)
/// * **Creation is slow** (pipeline creation, hundreds of ms): call [`Viewer::new`] on a worker thread, never on the UI thread. The `Viewer` is
///   `Send` (move it where it records), not `Sync`.
/// * **Device lifetime:** the `ash::Device` / `ash::Instance` behind the handles must outlive the `Viewer`. It stores raw handles only.
/// * **One queue, recording order:** all command buffers recorded through one `Viewer` go to ONE queue and are submitted in the order they were
///   recorded (a pending estimate's results are read by the synthesis recorded after it).
/// * **Frame protocol per command buffer:** [`begin_frame`](Viewer::begin_frame), then any number of estimates (at most 32 per `begin_frame`)
///   each followed by its syntheses `synth(t)` (at most 32 per `begin_frame` as well; the library counts descriptor sets).
/// * **Views:** `prev`, `curr`: SAMPLED usage, `out`: STORAGE usage, all `R8G8B8A8_UNORM` (never `_SRGB`), 2D, one mip and layer, exactly the size
///   given to `new` / `resize`, in `VK_IMAGE_LAYOUT_GENERAL` when the recorded work executes. The library ends an estimate with a compute
///   barrier and a synthesis with `SHADER_WRITE -> SHADER_READ` (compute); anyone else reading `out` (fragment, transfer) adds its own barrier.
/// * **Retirement:** `resize` and `drop` free GPU resources the earlier records use: every command buffer recorded through this `Viewer` must have
///   finished executing (fence / `device_wait_idle`) first. `estimate_import` copies the field into one of [`FIELD_RING`](Viewer::FIELD_RING)
///   host-visible buffers in turn: at most that many imports may be un-retired at a time.
/// * **UI protection:** with [`UiSource::Mask`] call [`import_ui`](Viewer::import_ui) before each pair's estimate, in the same command buffer (or
///   [`no_ui`](Viewer::no_ui) when there is nothing to import); with [`UiSource::Search`] call [`observe`](Viewer::observe) once per new real frame, in
///   order, also for frames no pair is made of. `prev` / `curr` then also need STORAGE usage.
/// * **Estimate, then synth:** `synth` uses the latest estimate and must get the same `prev`/`curr` views; it fails (returns `Err`) otherwise.
pub struct Viewer {
    h: *mut Fgc,
    device: ash::Device,
    mem_props: vk::PhysicalDeviceMemoryProperties,
    width: u32,
    height: u32,
    gw: u16,
    gh: u16,
    field_words: usize,
    ring: Vec<Staging>,
    ring_pos: usize,
    export: Option<Staging>,
    ui: UiSource,
    ui_ring: Vec<Staging>,
    ui_pos: usize,
    timestamp_period: f32,
}

unsafe impl Send for Viewer {}

fn frame(v: vk::ImageView) -> FgcFrame {
    FgcFrame { view: v.as_raw(), chroma: 0 }
}

const VIEW_FORMAT: u32 = vk::Format::R8G8B8A8_UNORM.as_raw() as u32;

impl Viewer {
    /// Estimates and imports kept in flight at once (see the retirement rule).
    pub const FIELD_RING: usize = FIELD_RING;

    /// Creates the library for frames of `width` x `height` on this device.
    ///
    /// `pipeline_cache`: an optional `VkPipelineCache` of the same device that speeds up the second start (the caller owns it).
    ///
    /// # Safety
    /// `instance`, `phys` and `device` must belong together and stay alive for the life of the returned `Viewer`; the device must be able to run
    /// 8-bit RGBA storage images and compute (every Vulkan 1.2 GPU).
    pub unsafe fn new(
        instance: &ash::Instance,
        phys: vk::PhysicalDevice,
        device: &ash::Device,
        width: u32,
        height: u32,
        pipeline_cache: Option<vk::PipelineCache>,
        ui: UiSource,
    ) -> Result<Viewer, Error> {
        let table = crate::gpu::raw_table(instance, phys, device, pipeline_cache.unwrap_or(vk::PipelineCache::null()));
        let mut err = [0 as c_char; 256];
        let h = unsafe { fgc_create(&table, width, height, VIEW_FORMAT, (ui != UiSource::Off) as i32, if let UiSource::Search { threshold } = ui { threshold } else { 0.0 }, err.as_mut_ptr(), err.len()) };
        if h.is_null() {
            return Err(Error::Library(cstr(&err)));
        }
        let mem_props = unsafe { instance.get_physical_device_memory_properties(phys) };
        let period = unsafe { instance.get_physical_device_properties(phys) }.limits.timestamp_period;
        let mut v = Viewer {
            h,
            device: device.clone(),
            mem_props,
            width,
            height,
            gw: 0,
            gh: 0,
            field_words: 0,
            ring: Vec::new(),
            ring_pos: 0,
            export: None,
            ui,
            ui_ring: Vec::new(),
            ui_pos: 0,
            timestamp_period: period,
        };
        v.after_size()?;
        Ok(v)
    }

    fn after_size(&mut self) -> Result<(), Error> {
        let (mut gw, mut gh, mut bytes) = (0u32, 0u32, 0u64);
        if unsafe { fgc_field_layout(self.h, &mut gw, &mut gh, &mut bytes) } == 0 {
            return Err(Error::Library("this size does not support motion fields".into()));
        }
        self.gw = gw as u16;
        self.gh = gh as u16;
        self.field_words = (bytes / 4) as usize;
        debug_assert_eq!(self.field_words, Field::word_count(self.gw, self.gh));
        self.free_ring();
        for _ in 0..FIELD_RING {
            let s = self.alloc_staging(bytes, vk::BufferUsageFlags::TRANSFER_SRC)?;
            self.ring.push(s);
        }
        self.ring_pos = 0;
        if self.ui == UiSource::Mask {
            let bytes = unsafe { fgc_ui_plane_bytes(self.h) };
            for _ in 0..FIELD_RING {
                let s = self.alloc_staging(bytes, vk::BufferUsageFlags::STORAGE_BUFFER)?;
                self.ui_ring.push(s);
            }
        }
        self.ui_pos = 0;
        if let Some(e) = self.export.take() {
            self.free_one(e);
        }
        Ok(())
    }

    fn alloc_staging(&self, bytes: u64, usage: vk::BufferUsageFlags) -> Result<Staging, Error> {
        let d = &self.device;
        let bci = vk::BufferCreateInfo::default().size(bytes).usage(usage).sharing_mode(vk::SharingMode::EXCLUSIVE);
        let buf = unsafe { d.create_buffer(&bci, None) }.map_err(vk_err("vkCreateBuffer"))?;
        let req = unsafe { d.get_buffer_memory_requirements(buf) };
        let want = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        let ty = (0..self.mem_props.memory_type_count).find(|&i| req.memory_type_bits & (1 << i) != 0 && self.mem_props.memory_types[i as usize].property_flags.contains(want));
        let Some(ty) = ty else {
            unsafe { d.destroy_buffer(buf, None) };
            return Err(Error::Unsupported("no host-visible coherent memory".into()));
        };
        let mai = vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(ty);
        let mem = match unsafe { d.allocate_memory(&mai, None) } {
            Ok(m) => m,
            Err(e) => {
                unsafe { d.destroy_buffer(buf, None) };
                return Err(Error::Vulkan("vkAllocateMemory", e));
            }
        };
        let fail = |e: vk::Result, call: &'static str| {
            unsafe {
                d.free_memory(mem, None);
                d.destroy_buffer(buf, None);
            }
            Error::Vulkan(call, e)
        };
        if let Err(e) = unsafe { d.bind_buffer_memory(buf, mem, 0) } {
            return Err(fail(e, "vkBindBufferMemory"));
        }
        let ptr = match unsafe { d.map_memory(mem, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty()) } {
            Ok(p) => p as *mut u32,
            Err(e) => return Err(fail(e, "vkMapMemory")),
        };
        Ok(Staging { buf, mem, ptr })
    }

    fn free_one(&self, s: Staging) {
        unsafe {
            self.device.unmap_memory(s.mem);
            self.device.destroy_buffer(s.buf, None);
            self.device.free_memory(s.mem, None);
        }
    }

    fn free_ring(&mut self) {
        let ring: Vec<Staging> = self.ring.drain(..).chain(self.ui_ring.drain(..)).collect();
        for s in ring {
            self.free_one(s);
        }
    }

    /// The level-0 block grid `(gw, gh)` a [`Field`] for this viewer must have (60 x 34 at 1080p).
    pub fn grid(&self) -> (u16, u16) {
        (self.gw, self.gh)
    }
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Changes the frame size. Slow (re-creates the library's size-dependent buffers, not its pipelines). On `Err` the viewer holds no size: every
    /// record fails until a later `resize` succeeds.
    ///
    /// # Safety
    /// The retirement rule: no command buffer recorded through this viewer may still be executing.
    pub unsafe fn resize(&mut self, width: u32, height: u32) -> Result<(), Error> {
        self.width = width;
        self.height = height;
        if unsafe { fgc_resize(self.h, width, height, VIEW_FORMAT) } == 0 {
            self.gw = 0;
            self.gh = 0;
            return Err(Error::Library(format!("cannot hold {width}x{height}")));
        }
        self.after_size()
    }

    /// Call once per command buffer, before its first `estimate_*`.
    pub fn begin_frame(&mut self) {
        unsafe { fgc_begin_frame(self.h) }
    }

    /// Records an estimate that runs the library's own motion search on `prev` / `curr` (the dev option `SSS_FG_SOURCE=local`, and the
    /// fallback for a pair without motion data).
    ///
    /// # Safety
    /// The views and command buffer must be valid and obey the rules on [`Viewer`].
    pub unsafe fn estimate_local(&mut self, cb: vk::CommandBuffer, prev: vk::ImageView, curr: vk::ImageView) -> Result<(), Error> {
        if unsafe { fgc_estimate_local(self.h, cb.as_raw(), frame(prev), frame(curr)) } == 0 {
            return Err(Error::Library("estimate refused (no size held, views null, or more than 32 estimates since begin_frame)".into()));
        }
        Ok(())
    }

    /// Records an estimate whose motion search is replaced by `field` (the sender's), the rest running on `prev` / `curr`. The field is
    /// copied into a host-visible staging buffer immediately (see the ring rule on [`Viewer`]), so `field` need not outlive the call.
    ///
    /// Errors: [`Error::WrongGrid`] if `field`'s grid is not [`grid()`](Viewer::grid) (nothing is recorded: skip frame generation for this
    /// pair), [`Error::InvalidField`] for an inconsistent field. Extreme or garbage vector values are accepted (the shaders clamp them).
    ///
    /// # Safety
    /// As [`estimate_local`](Viewer::estimate_local).
    pub unsafe fn estimate_import(&mut self, cb: vk::CommandBuffer, prev: vk::ImageView, curr: vk::ImageView, field: &Field) -> Result<(), Error> {
        if (field.gw, field.gh) != (self.gw, self.gh) {
            return Err(Error::WrongGrid { expected: (self.gw, self.gh), got: (field.gw, field.gh) });
        }
        let words = field.to_words()?;
        if words.len() != self.field_words || self.ring.is_empty() {
            return Err(Error::InvalidField("size mismatch".into()));
        }
        let s = &self.ring[self.ring_pos];
        unsafe { std::ptr::copy_nonoverlapping(words.as_ptr(), s.ptr, words.len()) };
        let buf = s.buf;
        self.ring_pos = (self.ring_pos + 1) % self.ring.len();
        if unsafe { fgc_estimate_import(self.h, cb.as_raw(), frame(prev), frame(curr), buf.as_raw(), 0) } == 0 {
            return Err(Error::Library("import refused (no size held, views null, or more than 32 estimates since begin_frame)".into()));
        }
        Ok(())
    }

    /// Records the masks of a pair from the streamer's `mask` (one bit per pixel, [`ui_stride`]) ([`UiSource::Mask`]), before the pair's estimate. Copied at once, like a field.
    /// `rim_threshold`: see [`RIM_THRESHOLD`](Viewer::RIM_THRESHOLD).
    ///
    /// # Safety
    /// As [`estimate_local`](Viewer::estimate_local); the views also need STORAGE usage.
    pub unsafe fn import_ui(&mut self, cb: vk::CommandBuffer, prev: vk::ImageView, curr: vk::ImageView, mask: &[u32], rim_threshold: f32) -> Result<(), Error> {
        if mask.len() != ui_stride(self.width) * self.height as usize || self.ui_ring.is_empty() {
            return Err(Error::InvalidField("a UI mask of another size, or not created for one".into()));
        }
        let s = &self.ui_ring[self.ui_pos];
        unsafe { std::ptr::copy_nonoverlapping(mask.as_ptr(), s.ptr, mask.len()) };
        let buf = s.buf.as_raw();
        self.ui_pos = (self.ui_pos + 1) % self.ui_ring.len();
        // `prev` gets the same mask: it only says which of its pixels are interface, so that the warp does not smear them
        let ok = unsafe { fgc_ui_import(self.h, cb.as_raw(), frame(prev), frame(curr), buf, rim_threshold) != 0 && fgc_ui_import(self.h, cb.as_raw(), frame(curr), frame(prev), buf, rim_threshold) != 0 };
        if !ok {
            return Err(Error::Library("UI import refused (no size held, or the descriptor ring is full)".into()));
        }
        Ok(())
    }

    /// How much a pixel of the 1 px rim around the interface may differ between the two decoded frames and still be pasted (8-bit levels).
    pub const RIM_THRESHOLD: f32 = 12.0;

    /// The next pair of these views has no masks: it is interpolated unprotected.
    pub fn no_ui(&mut self, prev: vk::ImageView, curr: vk::ImageView) {
        unsafe {
            fgc_ui_forget(self.h, frame(prev));
            fgc_ui_forget(self.h, frame(curr));
        }
    }

    /// Records the search for still pixels on a new real frame ([`UiSource::Search`]).
    ///
    /// # Safety
    /// As [`estimate_local`](Viewer::estimate_local).
    pub unsafe fn observe(&mut self, cb: vk::CommandBuffer, view: vk::ImageView) -> Result<(), Error> {
        if unsafe { fgc_ui_observe(self.h, cb.as_raw(), frame(view)) } == 0 {
            return Err(Error::Library("observe refused (no size held, or the descriptor ring is full)".into()));
        }
        Ok(())
    }

    /// Where this viewer's masks come from.
    pub fn ui_source(&self) -> UiSource {
        self.ui
    }

    /// Test / dev aid: records an estimate with the library's own search on `prev` / `curr` that also exports its block field (what a sender would
    /// send) into an internal host-visible buffer; [`read_exported`](Viewer::read_exported) reads it once the command buffer finished. With
    /// `estimate_only` the estimate stops after the search (no synthesis may follow it).
    ///
    /// # Safety
    /// As [`estimate_local`](Viewer::estimate_local). One export may be pending at a time.
    #[doc(hidden)]
    pub unsafe fn export_field(&mut self, cb: vk::CommandBuffer, prev: vk::ImageView, curr: vk::ImageView, estimate_only: bool) -> Result<(), Error> {
        if self.export.is_none() {
            let b = self.alloc_staging(self.field_words as u64 * 4, vk::BufferUsageFlags::TRANSFER_DST)?;
            self.export = Some(b);
        }
        let buf = self.export.as_ref().unwrap().buf;
        if unsafe { fgc_estimate_export(self.h, cb.as_raw(), frame(prev), frame(curr), buf.as_raw(), 0, estimate_only as i32) } == 0 {
            return Err(Error::Library("export refused".into()));
        }
        Ok(())
    }

    /// The field of the last [`export_field`](Viewer::export_field), after its command buffer finished.
    #[doc(hidden)]
    pub fn read_exported(&self) -> Result<Field, Error> {
        let Some(e) = &self.export else { return Err(Error::InvalidField("nothing exported".into())) };
        let words = unsafe { std::slice::from_raw_parts(e.ptr as *const u32, self.field_words) };
        Field::from_words(words)
    }

    /// Records the generated frame at `t` in (0, 1) between the latest estimate's `prev` and `curr` into `out`.
    ///
    /// # Safety
    /// As [`estimate_local`](Viewer::estimate_local); `out` is STORAGE `R8G8B8A8_UNORM`, GENERAL, distinct from `prev` / `curr`.
    pub unsafe fn synth(&mut self, cb: vk::CommandBuffer, prev: vk::ImageView, curr: vk::ImageView, out: vk::ImageView, t: f32) -> Result<(), Error> {
        if unsafe { fgc_synth(self.h, cb.as_raw(), frame(prev), frame(curr), frame(out), t) } == 0 {
            return Err(Error::Library("synthesis refused (t outside (0, 1), no matching estimate, or more than 32 syntheses since begin_frame)".into()));
        }
        Ok(())
    }

    /// Turns the library's GPU timestamps on or off (needs a `timestamp_period`-capable queue; false if unavailable).
    pub fn set_profiling(&mut self, on: bool) -> bool {
        unsafe { fgc_set_profiling(self.h, on as i32) != 0 }
    }

    /// The stamps of the last profiled record, after its command buffer finished (empty if none).
    pub fn read_timings(&mut self) -> Vec<ViewerTimings> {
        let mut names = [[0 as c_char; 32]; 64];
        let mut ticks = [0u64; 64];
        let n = unsafe { fgc_read_timings(self.h, 64, names.as_mut_ptr(), ticks.as_mut_ptr()) };
        let mut out = Vec::new();
        for i in 0..n {
            // (the library already reports the ticks of each interval)
            out.push(ViewerTimings { name: cstr(&names[i]), ms: ticks[i] as f64 * self.timestamp_period as f64 * 1e-6 });
        }
        out
    }
}

fn cstr(b: &[c_char]) -> String {
    let bytes: Vec<u8> = b.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

impl Drop for Viewer {
    fn drop(&mut self) {
        // (the retirement rule: the caller finished every record)
        unsafe { fgc_destroy(self.h) };
        self.free_ring();
        if let Some(e) = self.export.take() {
            self.free_one(e);
        }
    }
}
