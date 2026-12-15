//! A Vulkan instance and device of our own (ash, libvulkan loaded at run time): the sender's device, and what the tests run the viewer on.
//! Hidden from the docs: only [`crate::Sender`] and the tests use it.
use crate::error::{Error, vk_err};
use ash::{Entry, Instance, ext, khr, vk};
use std::ffi::{CStr, CString, c_char, c_void};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Which GPU the sender's device must be.
#[derive(Clone, Debug)]
pub enum GpuSelector {
    /// The first physical device that has a compute queue (tests).
    Any,
    /// The GPU behind this DRM render node (`/dev/dri/renderD128`) or its primary node.
    RenderNode(PathBuf),
    /// The GPU of this `dev_t` (`st_rdev` of a DRM node).
    DevId(u64),
}

static VALIDATION_ERRORS: AtomicUsize = AtomicUsize::new(0);
static VALIDATION_LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Number of validation-layer errors and warnings seen so far in this process (0 unless a [`Context`] was created with validation on).
pub fn validation_count() -> usize {
    VALIDATION_ERRORS.load(Ordering::Relaxed)
}
/// The messages of those (at most the first 50).
pub fn validation_messages() -> Vec<String> {
    VALIDATION_LOG.lock().map(|l| l.clone()).unwrap_or_default()
}

unsafe extern "system" fn debug_cb(
    sev: vk::DebugUtilsMessageSeverityFlagsEXT,
    _ty: vk::DebugUtilsMessageTypeFlagsEXT,
    data: *const vk::DebugUtilsMessengerCallbackDataEXT<'_>,
    _user: *mut c_void,
) -> vk::Bool32 {
    if sev.intersects(vk::DebugUtilsMessageSeverityFlagsEXT::ERROR | vk::DebugUtilsMessageSeverityFlagsEXT::WARNING) {
        let n = VALIDATION_ERRORS.fetch_add(1, Ordering::Relaxed);
        if n < 50 && !data.is_null() {
            let m = unsafe { (*data).p_message };
            if !m.is_null() {
                if let Ok(mut l) = VALIDATION_LOG.lock() {
                    l.push(unsafe { CStr::from_ptr(m) }.to_string_lossy().into_owned());
                }
            }
        }
    }
    vk::FALSE
}

pub struct Context {
    pub entry: Entry,
    pub instance: Instance,
    pub phys: vk::PhysicalDevice,
    pub device: ash::Device,
    pub queue: vk::Queue,
    pub qfi: u32,
    pub mem_props: vk::PhysicalDeviceMemoryProperties,
    pub timestamp_period: f32,
    pub device_name: String,
    /// The device has what importing an NV12 DMA-BUF needs (external memory fd, dma-buf, DRM format modifiers).
    pub has_dmabuf: bool,
    /// `VK_EXT_queue_family_foreign` is enabled.
    pub has_foreign: bool,
    /// `shaderStorageImageExtendedFormats` and the sampler-ycbcr feature are enabled (the Nv12 library path).
    pub has_nv12: bool,
    pub ext_mem_fd: Option<khr::external_memory_fd::Device>,
    pub drm_mod: Option<ext::image_drm_format_modifier::Device>,
    debug: Option<(ext::debug_utils::Instance, vk::DebugUtilsMessengerEXT)>,
}

fn cstr_eq(raw: &[c_char], name: &CStr) -> bool {
    unsafe { CStr::from_ptr(raw.as_ptr()) == name }
}

impl Context {
    /// Creates instance + device. `validation`: enable the Khronos validation layer if installed (messages counted by [`validation_count`]).
    /// Errors (`Unsupported`) are the normal case on a machine without a Vulkan GPU: callers disable frame generation.
    pub fn new(sel: &GpuSelector, validation: bool) -> Result<Context, Error> {
        let entry = unsafe { Entry::load() }.map_err(|e| Error::Unsupported(format!("no Vulkan loader: {e}")))?;
        let layer = CString::new("VK_LAYER_KHRONOS_validation").unwrap();
        let mut layers: Vec<*const c_char> = vec![];
        let mut exts: Vec<*const c_char> = vec![];
        let mut debug_on = false;
        if validation {
            let have_layer = unsafe { entry.enumerate_instance_layer_properties() }
                .map(|l| l.iter().any(|p| cstr_eq(&p.layer_name, &layer)))
                .unwrap_or(false);
            let have_ext = unsafe { entry.enumerate_instance_extension_properties(None) }
                .map(|l| l.iter().any(|p| cstr_eq(&p.extension_name, ext::debug_utils::NAME)))
                .unwrap_or(false);
            if have_layer && have_ext {
                layers.push(layer.as_ptr());
                exts.push(ext::debug_utils::NAME.as_ptr());
                debug_on = true;
            }
        }
        let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_2).application_name(c"simple-screensharing framegen");
        let ici = vk::InstanceCreateInfo::default().application_info(&app).enabled_layer_names(&layers).enabled_extension_names(&exts);
        let instance = unsafe { entry.create_instance(&ici, None) }.map_err(vk_err("vkCreateInstance"))?;
        let mut ctx_debug = None;
        if debug_on {
            let du = ext::debug_utils::Instance::new(&entry, &instance);
            let mci = vk::DebugUtilsMessengerCreateInfoEXT::default()
                .message_severity(vk::DebugUtilsMessageSeverityFlagsEXT::ERROR | vk::DebugUtilsMessageSeverityFlagsEXT::WARNING)
                .message_type(
                    vk::DebugUtilsMessageTypeFlagsEXT::VALIDATION | vk::DebugUtilsMessageTypeFlagsEXT::GENERAL | vk::DebugUtilsMessageTypeFlagsEXT::PERFORMANCE,
                )
                .pfn_user_callback(Some(debug_cb));
            if let Ok(m) = unsafe { du.create_debug_utils_messenger(&mci, None) } {
                ctx_debug = Some((du, m));
            }
        }
        match Self::with_instance(entry, instance, sel, ctx_debug) {
            Ok(c) => Ok(c),
            Err(e) => Err(e),
        }
    }

    fn with_instance(entry: Entry, instance: Instance, sel: &GpuSelector, debug: Option<(ext::debug_utils::Instance, vk::DebugUtilsMessengerEXT)>) -> Result<Context, Error> {
        // from here on a failure must destroy the instance: build a half Context-less cleanup closure
        let cleanup = |instance: &Instance, debug: &Option<(ext::debug_utils::Instance, vk::DebugUtilsMessengerEXT)>| unsafe {
            if let Some((d, m)) = debug {
                d.destroy_debug_utils_messenger(*m, None);
            }
            instance.destroy_instance(None);
        };
        let phys_list = match unsafe { instance.enumerate_physical_devices() } {
            Ok(l) => l,
            Err(e) => {
                cleanup(&instance, &debug);
                return Err(Error::Vulkan("vkEnumeratePhysicalDevices", e));
            }
        };
        let want_rdev = match sel {
            GpuSelector::Any => None,
            GpuSelector::DevId(d) => Some(*d),
            GpuSelector::RenderNode(p) => match std::fs::metadata(p) {
                Ok(m) => Some(m.rdev()),
                Err(e) => {
                    cleanup(&instance, &debug);
                    return Err(Error::Unsupported(format!("render node {}: {e}", p.display())));
                }
            },
        };
        let mut chosen = None;
        for &pd in &phys_list {
            let exts = unsafe { instance.enumerate_device_extension_properties(pd) }.unwrap_or_default();
            let has = |n: &CStr| exts.iter().any(|e| cstr_eq(&e.extension_name, n));
            let props = unsafe { instance.get_physical_device_properties(pd) };
            if props.api_version < vk::API_VERSION_1_2 {
                continue;
            }
            let qf = unsafe { instance.get_physical_device_queue_family_properties(pd) };
            // prefer a compute-only family (async compute), else any with compute
            let qfi = qf
                .iter()
                .position(|q| q.queue_flags.contains(vk::QueueFlags::COMPUTE) && !q.queue_flags.contains(vk::QueueFlags::GRAPHICS))
                .or_else(|| qf.iter().position(|q| q.queue_flags.contains(vk::QueueFlags::COMPUTE)));
            let Some(qfi) = qfi else { continue };
            if let Some(rdev) = want_rdev {
                if !has(ext::physical_device_drm::NAME) {
                    continue;
                }
                let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
                let mut p2 = vk::PhysicalDeviceProperties2::default().push_next(&mut drm);
                unsafe { instance.get_physical_device_properties2(pd, &mut p2) };
                let (maj, min) = (libc::major(rdev as libc::dev_t) as i64, libc::minor(rdev as libc::dev_t) as i64);
                let hit = (drm.has_render != 0 && drm.render_major == maj && drm.render_minor == min) || (drm.has_primary != 0 && drm.primary_major == maj && drm.primary_minor == min);
                if !hit {
                    continue;
                }
            }
            chosen = Some((pd, qfi as u32, props, has(khr::external_memory_fd::NAME) && has(ext::external_memory_dma_buf::NAME) && has(ext::image_drm_format_modifier::NAME), has(ext::queue_family_foreign::NAME)));
            break;
        }
        let Some((phys, qfi, props, has_dmabuf, has_foreign)) = chosen else {
            cleanup(&instance, &debug);
            return Err(Error::Unsupported("no Vulkan device matches (no compute queue, or not the requested GPU)".into()));
        };
        let device_name = unsafe { CStr::from_ptr(props.device_name.as_ptr()) }.to_string_lossy().into_owned();
        let mut dexts: Vec<*const c_char> = vec![];
        if has_dmabuf {
            dexts.push(khr::external_memory_fd::NAME.as_ptr());
            dexts.push(ext::external_memory_dma_buf::NAME.as_ptr());
            dexts.push(ext::image_drm_format_modifier::NAME.as_ptr());
        }
        if has_foreign {
            dexts.push(ext::queue_family_foreign::NAME.as_ptr());
        }
        let feats_avail = unsafe { instance.get_physical_device_features(phys) };
        let mut v11_avail = vk::PhysicalDeviceVulkan11Features::default();
        let mut f2_avail = vk::PhysicalDeviceFeatures2::default().push_next(&mut v11_avail);
        unsafe { instance.get_physical_device_features2(phys, &mut f2_avail) };
        let has_nv12 = feats_avail.shader_storage_image_extended_formats != 0 && v11_avail.sampler_ycbcr_conversion != 0;
        let mut v11 = vk::PhysicalDeviceVulkan11Features::default().sampler_ycbcr_conversion(has_nv12);
        let mut f2 = vk::PhysicalDeviceFeatures2::default().features(vk::PhysicalDeviceFeatures::default().shader_storage_image_extended_formats(has_nv12)).push_next(&mut v11);
        let prio = [1.0f32];
        let qci = [vk::DeviceQueueCreateInfo::default().queue_family_index(qfi).queue_priorities(&prio)];
        let dci = vk::DeviceCreateInfo::default().queue_create_infos(&qci).enabled_extension_names(&dexts).push_next(&mut f2);
        let device = match unsafe { instance.create_device(phys, &dci, None) } {
            Ok(d) => d,
            Err(e) => {
                cleanup(&instance, &debug);
                return Err(Error::Vulkan("vkCreateDevice", e));
            }
        };
        let queue = unsafe { device.get_device_queue(qfi, 0) };
        let mem_props = unsafe { instance.get_physical_device_memory_properties(phys) };
        let ext_mem_fd = has_dmabuf.then(|| khr::external_memory_fd::Device::new(&instance, &device));
        let drm_mod = has_dmabuf.then(|| ext::image_drm_format_modifier::Device::new(&instance, &device));
        Ok(Context {
            entry,
            instance,
            phys,
            device,
            queue,
            qfi,
            mem_props,
            timestamp_period: props.limits.timestamp_period,
            device_name,
            has_dmabuf,
            has_foreign,
            has_nv12,
            ext_mem_fd,
            drm_mod,
            debug,
        })
    }

    /// A memory type index allowed by `type_bits` with all of `want` (and, if possible, none of `avoid`).
    pub fn memory_type(&self, type_bits: u32, want: vk::MemoryPropertyFlags, avoid: vk::MemoryPropertyFlags) -> Option<u32> {
        let n = self.mem_props.memory_type_count as usize;
        let fit = |avoid_it: bool| {
            (0..n).find(|&i| {
                type_bits & (1 << i) != 0 && self.mem_props.memory_types[i].property_flags.contains(want) && (!avoid_it || !self.mem_props.memory_types[i].property_flags.intersects(avoid))
            })
        };
        fit(true).or_else(|| fit(false)).map(|i| i as u32)
    }

    /// The function pointers the library needs, for `device`.
    pub(crate) fn lib_table(&self, cache: vk::PipelineCache) -> crate::ffi::FgcVk {
        raw_table(&self.instance, self.phys, &self.device, cache)
    }
}

pub(crate) fn raw_table(instance: &Instance, phys: vk::PhysicalDevice, device: &ash::Device, cache: vk::PipelineCache) -> crate::ffi::FgcVk {
    use ash::vk::Handle;
    let v10 = instance.fp_v1_0();
    let v11 = instance.fp_v1_1();
    crate::ffi::FgcVk {
        get_device_proc_addr: v10.get_device_proc_addr as *const c_void,
        get_phys_mem_props: v10.get_physical_device_memory_properties as *const c_void,
        get_phys_format_props: v10.get_physical_device_format_properties as *const c_void,
        get_phys_props2: v11.get_physical_device_properties2 as *const c_void,
        physical_device: phys.as_raw(),
        device: device.handle().as_raw(),
        pipeline_cache: cache.as_raw(),
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.device_wait_idle();
            self.device.destroy_device(None);
            if let Some((d, m)) = self.debug.take() {
                d.destroy_debug_utils_messenger(m, None);
            }
            self.instance.destroy_instance(None);
        }
    }
}
