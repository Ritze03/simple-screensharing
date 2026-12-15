//! The frame-generation library on wgpu's own Vulkan device, in command buffers of its own.
//!
//! # Why this is correct (the three rules)
//!
//! The library (`framegen::Viewer`) records raw Vulkan commands. wgpu does not know what they do, so three things have
//! to hold for wgpu's own bookkeeping to stay true.
//!
//! 1. **Image layouts.** The library needs its views (`prev`, `curr`, `out`) in `GENERAL`. wgpu derives a layout from how
//!    an image is used in a pass: any storage use is `GENERAL`, a sampled use is `SHADER_READ_ONLY_OPTIMAL`, and wgpu
//!    only inserts a barrier when its recorded state changes. So every image the library touches is also used as
//!    *storage* by a wgpu pass ([`Gpu::touch`], a compute pass whose stores never run) immediately before the library
//!    records. After that pass wgpu believes `GENERAL` and the image really is `GENERAL`; the library leaves it
//!    `GENERAL`; wgpu's next transition (to sampled, for display) starts from the right layout. The conversion pass
//!    ([`Gpu::convert`]) writes the ring images as storage as well. `Why a touch pass and not a raw layout barrier:` a
//!    raw barrier would change the real layout behind wgpu's back, leaving wgpu's tracker wrong for the next frame; the
//!    pass keeps both sides in agreement by construction, whatever state the previous frame left (a frame that only
//!    displayed a real frame leaves `SHADER_READ_ONLY_OPTIMAL`).
//! 2. **Memory dependencies.** wgpu's barriers cover wgpu's own passes. The conversion/touch writes must be visible to
//!    the library: one raw global memory barrier ([`record_library`]) is recorded first. Library writes to `out` reach
//!    the display pass through wgpu's own `GENERAL -> shader-read` transition (its source scope is storage writes in
//!    compute, which is what the library does).
//! 3. **Where raw commands may go.** Into an encoder that holds NOTHING else. wgpu-core (27) only notes down passes and
//!    copies and encodes them in `finish()`, while `CommandEncoder::as_hal_mut` records at once: raw commands run before
//!    every pass of the same encoder, wherever they were called. Recorded into egui's encoder after the conversion, the
//!    library ran BEFORE it: its search compared a frame with the three frames older picture that was still in the ring
//!    slot (motion backwards), in layouts that were not `GENERAL`. So: one encoder for the conversion and touch passes, a
//!    second one for the library, submitted in that order.
//! 4. **Submitted at once, not with egui's encoder.** egui drops a paint's commands when the surface has no image for it
//!    (a resize). The ring and the library's estimate would then hold less than `run.rs` believes. Our two command buffers
//!    are submitted inside `prepare`, so they run before egui's render pass and always.
//!
//! The library keeps every estimate in its own memory, so one estimate per real pair serves all outputs of that pair,
//! recorded in whichever paint first needs it (later paints record only the synthesis).
//!
//! Retirement and teardown: see `run.rs` (a `Viewer` is dropped only after the device went idle for all submissions
//! made while it was alive).

use ash::vk;
use eframe::egui_wgpu::wgpu;
use super::framegen::{DriverWork, Error, Field, UiSource, Viewer};
use wgpu::hal::api::Vulkan;

use super::super::render::{chroma_size, chroma_tc_scale, yuv_to_rgb_rows};
use super::super::{DecodedFrame, YuvMatrix};

/// Real frames kept converted. The pacer (Smoothness) never needs more than its three-frame history.
pub(super) const RING: usize = 3;
const PARAMS_SIZE: u64 = 64;

/// The raw Vulkan handles of wgpu's device, cloned out (the function tables are `Clone`; the objects stay wgpu's).
#[derive(Clone)]
pub(super) struct HalHandles {
    pub instance: ash::Instance,
    pub phys: vk::PhysicalDevice,
    pub device: ash::Device,
}

/// `None` if the adapter is not Vulkan.
pub(super) fn hal_handles(device: &wgpu::Device) -> Option<HalHandles> {
    let d = unsafe { device.as_hal::<Vulkan>() }?;
    Some(HalHandles { instance: d.shared_instance().raw_instance().clone(), phys: d.raw_physical_device(), device: d.raw_device().clone() })
}

/// What the display pass needs to show a picture of this module (owned by the video renderer, which also owns the
/// pipeline that uses `layout`).
pub(crate) struct ShowKit {
    pub layout: wgpu::BindGroupLayout,
    pub sampler: wgpu::Sampler,
    /// `extra.z` = 1 when the render target is an sRGB format (see `render_rgba.wgsl`).
    pub params: wgpu::Buffer,
}

impl ShowKit {
    pub(crate) fn new(device: &wgpu::Device, queue: &wgpu::Queue, srgb_target: bool) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("video rgba"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: wgpu::BufferSize::new(16),
                    },
                    count: None,
                },
            ],
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("video rgba"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("video rgba params"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut bytes = [0u8; 16];
        bytes[8..12].copy_from_slice(&(if srgb_target { 1.0f32 } else { 0.0 }).to_le_bytes());
        queue.write_buffer(&params, 0, &bytes);
        Self { layout, sampler, params }
    }
}

/// The compute pipelines (created once per device, lazily).
pub(super) struct Shaders {
    conv: wgpu::ComputePipeline,
    conv_layout: wgpu::BindGroupLayout,
    touch: wgpu::ComputePipeline,
    touch_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
}

impl Shaders {
    pub(super) fn new(device: &wgpu::Device) -> Self {
        let tex = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let storage = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::StorageTexture {
                access: wgpu::StorageTextureAccess::WriteOnly,
                format: wgpu::TextureFormat::Rgba8Unorm,
                view_dimension: wgpu::TextureViewDimension::D2,
            },
            count: None,
        };
        let conv_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("fg convert"),
            entries: &[
                tex(0),
                tex(1),
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: wgpu::BufferSize::new(PARAMS_SIZE),
                    },
                    count: None,
                },
                storage(4),
            ],
        });
        let touch_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("fg touch"),
            entries: &[storage(0), storage(1), storage(2), storage(3)],
        });
        let pipeline = |label, layout: &wgpu::BindGroupLayout, src: &str| {
            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some(label), source: wgpu::ShaderSource::Wgsl(src.into()) });
            let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor { label: Some(label), bind_group_layouts: &[layout], push_constant_ranges: &[] });
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(label),
                layout: Some(&pl),
                module: &module,
                entry_point: Some("cs_main"),
                compilation_options: Default::default(),
                cache: None,
            })
        };
        let conv = pipeline("fg convert", &conv_layout, include_str!("convert.wgsl"));
        let touch = pipeline("fg touch", &touch_layout, include_str!("touch.wgsl"));
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("fg convert"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self { conv, conv_layout, touch, touch_layout, sampler }
    }
}

/// One RGBA8 picture the library can read or write and the display can sample.
pub(super) struct Img {
    pub tex: wgpu::Texture,
    pub view: wgpu::TextureView,
    pub show: wgpu::BindGroup,
}

fn new_img(device: &wgpu::Device, kit: &ShowKit, w: u32, h: u32, label: &str) -> Img {
    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        // STORAGE_BINDING only for library images (the conversion writes it, the library reads or writes it): that is
        // what makes wgpu put them in GENERAL (see the module docs). COPY_SRC: the dev dump of outputs.
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = tex.create_view(&Default::default());
    let show = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some(label),
        layout: &kit.layout,
        entries: &[
            wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&view) },
            wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&kit.sampler) },
            wgpu::BindGroupEntry { binding: 2, resource: kit.params.as_entire_binding() },
        ],
    });
    Img { tex, view, show }
}

/// A converted real frame: its NV12 upload textures, the RGBA picture, and which frame it holds.
pub(super) struct Slot {
    pub img: Img,
    y: wgpu::Texture,
    uv: wgpu::Texture,
    params: wgpu::Buffer,
    conv: wgpu::BindGroup,
    params_key: Option<(YuvMatrix, bool, u32, u32)>,
    /// `DecodedFrame::seq` (0 = empty).
    pub id: u64,
    pub pts_us: u64,
}

/// Everything size-dependent on the GPU side: the ring, the output image and the touch group.
pub(super) struct Gpu {
    pub size: (u32, u32),
    pub slots: [Slot; RING],
    pub out: Img,
    touch: wgpu::BindGroup,
    next: usize,
}

impl Gpu {
    pub(super) fn new(device: &wgpu::Device, sh: &Shaders, kit: &ShowKit, w: u32, h: u32) -> Gpu {
        let (cw, ch) = chroma_size(w, h);
        let upload = |label: &str, w, h, format| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            })
        };
        let slots: [Slot; RING] = std::array::from_fn(|i| {
            let img = new_img(device, kit, w, h, &format!("fg ring {i}"));
            let y = upload("fg Y", w, h, wgpu::TextureFormat::R8Unorm);
            let uv = upload("fg UV", cw, ch, wgpu::TextureFormat::Rg8Unorm);
            let params = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("fg convert params"),
                size: PARAMS_SIZE,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let yv = y.create_view(&Default::default());
            let uvv = uv.create_view(&Default::default());
            let conv = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("fg convert"),
                layout: &sh.conv_layout,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&yv) },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&uvv) },
                    wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(&sh.sampler) },
                    wgpu::BindGroupEntry { binding: 3, resource: params.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(&img.view) },
                ],
            });
            Slot { img, y, uv, params, conv, params_key: None, id: 0, pts_us: 0 }
        });
        let out = new_img(device, kit, w, h, "fg out");
        let touch = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("fg touch"),
            layout: &sh.touch_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&slots[0].img.view) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&slots[1].img.view) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(&slots[2].img.view) },
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(&out.view) },
            ],
        });
        Gpu { size: (w, h), slots, out, touch, next: 0 }
    }

    /// The slot holding frame `id`.
    pub(super) fn find(&self, id: u64) -> Option<usize> {
        (id != 0).then(|| self.slots.iter().position(|s| s.id == id)).flatten()
    }

    /// Forgets every converted frame (a discontinuity).
    pub(super) fn forget(&mut self) {
        for s in &mut self.slots {
            s.id = 0;
        }
    }

    /// Uploads `frame` and converts it into the oldest slot (an NV12 -> RGBA compute pass, the colours of `render.wgsl`).
    /// Returns the slot index.
    pub(super) fn convert(&mut self, queue: &wgpu::Queue, encoder: &mut wgpu::CommandEncoder, sh: &Shaders, frame: &DecodedFrame) -> usize {
        let i = self.next;
        self.next = (self.next + 1) % RING;
        let (w, h) = self.size;
        let slot = &mut self.slots[i];
        let (cw, ch) = chroma_size(w, h);
        let plane = |texture: &wgpu::Texture, data: &[u8], stride: usize, pw: u32, ph: u32| {
            queue.write_texture(
                wgpu::TexelCopyTextureInfo { texture, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
                data,
                wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(stride as u32), rows_per_image: Some(ph) },
                wgpu::Extent3d { width: pw, height: ph, depth_or_array_layers: 1 },
            );
        };
        plane(&slot.y, frame.y(), frame.y_stride, w, h);
        plane(&slot.uv, frame.uv(), frame.uv_stride, cw, ch);
        let key = (frame.matrix, frame.full_range, w, h);
        if slot.params_key != Some(key) {
            queue.write_buffer(&slot.params, 0, &params_bytes(frame));
            slot.params_key = Some(key);
        }
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("fg convert"), timestamp_writes: None });
            pass.set_pipeline(&sh.conv);
            pass.set_bind_group(0, &slot.conv, &[]);
            pass.dispatch_workgroups(w.div_ceil(8), h.div_ceil(8), 1);
        }
        slot.id = frame.seq;
        slot.pts_us = frame.pts_us;
        i
    }

    /// The touch pass: every library image as storage (rule 1 of the module docs). Its encoder is submitted right before [`record_library`]'s.
    pub(super) fn touch(&self, encoder: &mut wgpu::CommandEncoder, sh: &Shaders) {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("fg touch"), timestamp_writes: None });
        pass.set_pipeline(&sh.touch);
        pass.set_bind_group(0, &self.touch, &[]);
        pass.dispatch_workgroups(1, 1, 1);
    }
}

fn params_bytes(frame: &DecodedFrame) -> [u8; PARAMS_SIZE as usize] {
    let rows = yuv_to_rgb_rows(frame.matrix, frame.full_range);
    let [sx, sy] = chroma_tc_scale(frame.width, frame.height);
    let extra = [sx, sy, 0.0, 0.0];
    let mut out = [0u8; PARAMS_SIZE as usize];
    for (i, v) in rows.iter().flatten().chain(extra.iter()).enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    out
}

/// How a pair's motion is found.
pub(super) enum Estimate<'a> {
    /// The pair's estimate is already in the library (recorded by an earlier paint).
    Keep,
    /// The library's own search on the two frames.
    Local,
    /// The sender's motion field, and the interface mask it sent for the pair.
    Import(&'a Field, Option<&'a [u32]>),
}

/// One output picture.
pub(super) struct LibJob<'a> {
    pub estimate: Estimate<'a>,
    pub prev: usize,
    pub curr: usize,
    /// `t` of the synthesis into `out`.
    pub t: f32,
}

/// Records the search for interface pixels on the frames just converted (`fresh`, in order; only with [`UiSource::Search`]) and then the job into `encoder`, which must be otherwise empty (rule 3) and submitted right after the one with [`Gpu::touch`]. `Err` means nothing of the job was recorded (a raw barrier may have been).
pub(super) fn record_library(h: &HalHandles, encoder: &mut wgpu::CommandEncoder, gpu: &Gpu, viewer: &mut Viewer, fresh: &[usize], job: Option<&LibJob<'_>>) -> Result<(), String> {
    // One guard at a time: each `as_hal` holds wgpu's snatch lock, which must not be taken recursively.
    let raw = |view: &wgpu::TextureView, what: &str| -> Result<vk::ImageView, String> {
        let g = unsafe { view.as_hal::<Vulkan>() }.ok_or_else(|| format!("{what} view is not a Vulkan view"))?;
        Ok(unsafe { g.raw_handle() })
    };
    let slot = |i: usize| raw(&gpu.slots[i].img.view, "ring");
    let fresh = fresh.iter().map(|&i| slot(i)).collect::<Result<Vec<_>, _>>()?;
    let views = job.map(|j| Ok::<_, String>((slot(j.prev)?, slot(j.curr)?, raw(&gpu.out.view, "out")?))).transpose()?;
    let dev = &h.device;
    unsafe {
        encoder.as_hal_mut::<Vulkan, _, Result<(), String>>(|enc| {
            let enc = enc.ok_or("encoder is not a Vulkan encoder")?;
            let cb = enc.raw_handle();
            // Rule 2: make the conversion's and the touch pass's writes visible to the library's compute work.
            let mb = vk::MemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::MEMORY_WRITE)
                .dst_access_mask(vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE);
            dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::ALL_COMMANDS, vk::PipelineStageFlags::COMPUTE_SHADER, vk::DependencyFlags::empty(), &[mb], &[], &[]);
            viewer.begin_frame();
            let r: Result<(), Error> = (|| {
                for v in fresh {
                    viewer.observe(cb, v)?;
                }
                let (Some(job), Some((pv, cv, ov))) = (job, views) else { return Ok(()) };
                match job.estimate {
                    Estimate::Keep => {}
                    Estimate::Local => viewer.estimate_local(cb, pv, cv)?,
                    Estimate::Import(f, ui) => {
                        match ui {
                            Some(m) if viewer.ui_source() == UiSource::Mask => viewer.import_ui(cb, pv, cv, m, Viewer::RIM_THRESHOLD)?,
                            _ => viewer.no_ui(pv, cv),
                        }
                        viewer.estimate_import(cb, pv, cv, f)?
                    }
                }
                viewer.synth(cb, pv, cv, ov, job.t)
            })();
            r.map_err(|e| e.to_string())
        })
    }
}

/// Starts creating the library for `w` x `h` on a worker thread (hundreds of ms to ~1.6 s cold). `keep` is a clone of
/// the wgpu device: the worker holds it until the `Viewer` is dropped, so a result nobody collects is still released
/// while the device lives.
pub(super) fn spawn_create(
    h: HalHandles,
    keep: wgpu::Device,
    w: u32,
    hgt: u32,
    cache: std::sync::Arc<PipelineCache>,
    ui: UiSource,
) -> std::sync::mpsc::Receiver<Result<Viewer, Error>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new().name("fg-create".into()).spawn(move || {
        // Closing the app meanwhile waits for this (see `DriverWork`).
        let Some(work) = DriverWork::begin() else { return };
        let r = unsafe { Viewer::new(&h.instance, h.phys, &h.device, w, hgt, cache.get(), ui) };
        if let Err(back) = tx.send(r) {
            // nobody is waiting any more: free it here, before the device clone goes
            drop(back);
        }
        drop(cache);
        drop(keep);
        drop(work);
    });
    if let Err(e) = spawned {
        let (tx2, rx2) = std::sync::mpsc::channel();
        let _ = tx2.send(Err(Error::Unsupported(format!("cannot start the creation thread: {e}"))));
        return rx2;
    }
    rx
}

/// A process-lifetime in-memory pipeline cache (a re-creation after a resize or a switch is then warm).
///
/// `Why shared ownership:` the creation thread compiles with it. The manager may be dropped meanwhile (the app closes), so whoever lets go
/// last destroys it.
pub(super) struct PipelineCache {
    raw: vk::PipelineCache,
    device: ash::Device,
    /// The VkDevice must outlive the cache.
    _keep: wgpu::Device,
}

impl PipelineCache {
    pub(super) fn new(h: &HalHandles, keep: wgpu::Device) -> Self {
        let raw = unsafe { h.device.create_pipeline_cache(&vk::PipelineCacheCreateInfo::default(), None) }.unwrap_or(vk::PipelineCache::null());
        Self { raw, device: h.device.clone(), _keep: keep }
    }

    fn get(&self) -> Option<vk::PipelineCache> {
        (self.raw != vk::PipelineCache::null()).then_some(self.raw)
    }
}

impl Drop for PipelineCache {
    fn drop(&mut self) {
        // (destroying a null cache is allowed)
        unsafe { self.device.destroy_pipeline_cache(self.raw, None) };
    }
}
