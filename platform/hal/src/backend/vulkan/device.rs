//! Device creation and long-lived driver workers. Binding calls follow os/linux/vulkan.rs
//! and vulkan_linux.rs; no Cx objects or platform window handles enter this module.

use super::super::log_enabled;
use crate::types::HalSamplerDesc;
use makepad_vulkan::{vk, Entry};
use std::collections::{HashSet, VecDeque};
use std::ffi::CStr;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};

relax_api::option_layouts! {
    MemoryBudget,
}

pub(super) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub(super) fn error(e: vk::Result) -> String { format!("Vulkan: {e:?}") }

#[cfg(target_os = "linux")]
pub struct VideoQueue {
    pub family: u32,
    pub queue: vk::Queue,
    /// Its queue family's timestamp bits (0: no timestamps on it).
    pub timestamp_bits: u32,
    /// The family's further queues: one per further encode engine (a GPU-A has two engines and
    /// exposes two queues), so tiles of a picture encode at once.
    pub more: Vec<(vk::Queue, Mutex<()>)>,
    pub lock: Mutex<()>,
    /// The encoder also takes H.265 (VK_KHR_video_encode_h265 enabled).
    pub h265: bool,
    /// The encoder takes a QP delta per region of a picture (VK_KHR_video_encode_quantization_map
    /// and its feature enabled): foveated encode.
    pub qp_map: bool,
}

pub struct Device {
    pub instance: makepad_vulkan::Instance,
    pub raw: makepad_vulkan::Device,
    pub physical: vk::PhysicalDevice,
    pub queue: vk::Queue,
    /// vkQueueSubmit/Present/WaitIdle need external synchronisation, and every Hal's submit worker
    /// (and swapchain retirement) drives this one queue.
    pub queue_lock: Mutex<()>,
    pub family: u32,
    pub properties: vk::PhysicalDeviceProperties,
    pub memory: vk::PhysicalDeviceMemoryProperties,
    pub features: vk::PhysicalDeviceFeatures,
    pub formats: [vk::FormatProperties; crate::types::format::COUNT as usize],
    pub timestamp_bits: u32,
    /// The device's timestamps can be sampled together with the host clock
    /// (VK_KHR/EXT_calibrated_timestamps with the device and CLOCK_MONOTONIC domains): the GPU
    /// profiler places its pass times on the HAL clock with them ([`Device::calibrate`]).
    pub calibrated: bool,
    pub extensions: HashSet<String>,
    #[cfg(target_os = "linux")]
    pub present_wait: bool,
    /// Multiview render passes (Vulkan 1.1 `multiview`, enabled when the device has it).
    pub multiview: bool,
    pub compute: bool,
    /// Fragment density maps (VK_EXT_fragment_density_map: a target's coarser shading where
    /// its map says, an XR runtime's foveation), enabled when the device has them.
    pub fdm: bool,
    /// The sample counts an MSAA pass may use (`HalInfo::msaa`: bit n = 2^n samples per pixel;
    /// 1: none but single sampling): the framebuffer colour and depth counts, up to 8, when the
    /// device resolves depth (VK_KHR_create_renderpass2 + VK_KHR_depth_stencil_resolve).
    pub msaa: u32,
    /// The device's pipeline cache, primed from its file of the last run (the driver checks the
    /// header: another device's or driver's data is ignored), so a relaunch does not compile
    /// every pipeline variant from SPIR-V again (`save_pipeline_cache` writes it back).
    pub pipeline_cache: vk::PipelineCache,
    pipeline_cache_file: Option<PipelineCacheFile>,
    /// The cache started without this app build's pipelines (`info_flags::PIPELINE_CACHE_COLD`).
    pub pipeline_cache_cold: bool,
    /// Pipelines made since the cache was last saved, and when the last one was (clock_ns).
    pub pipelines_made: AtomicU32,
    pub pipeline_made_ns: AtomicU64,
    /// The queue of the GPU's hardware video encoder (VK_KHR_video_encode_queue + H.264), when
    /// it has one: `video_encode::Stream` submits there. Its own lock: video submits never wait
    /// for the graphics queue's.
    #[cfg(target_os = "linux")]
    pub video_encode: Option<VideoQueue>,
    /// The instance, destroyed after the last device made on it (display peers and a device
    /// that replaced a lost one share it).
    life: Arc<InstanceLife>,
    /// What the backend made for itself (arenas, staging, leases, multisample and window
    /// copies): the ledger's backend rows.
    pub pools: Arc<crate::ledger::Pools>,
    /// The device memory retained buffers take their ranges of (`Buffer::unzeroed`).
    pub(super) blocks: Mutex<super::blocks::Blocks>,
    /// The driver reported VK_ERROR_DEVICE_LOST (or a simulated loss): the backend replaces
    /// the device. Nothing else marks a device lost; running out of memory never does.
    pub lost: AtomicBool,
    /// A submission or fence wait ran out of memory and waits for room: the backend raises
    /// GPU pressure at once (the host asks the AI hub to yield) instead of after a sustained
    /// shortage.
    pub starved: AtomicBool,
    /// An out-of-memory answer at the open-file limit was reported (`refused`); cleared by the
    /// next refusal below the limit, so each episode logs once.
    files_reported: AtomicBool,
    /// Whether `Buffer::new` has already logged falling back from `DEVICE_LOCAL|HOST_VISIBLE|HOST_COHERENT`
    /// to host memory on this device, so a non-ReBAR or exhausted BAR heap logs once per device.
    pub rebar_fallback_logged: AtomicBool,
    /// Whether the route of this device's APPEND writes (staged or mapped) has been logged.
    pub append_route_logged: AtomicBool,
    /// The last device budget read (`memory_budget`) and when.
    budget: Mutex<Option<(std::time::Instant, MemoryBudget)>>,
    /// Sampler Y'CbCr conversion (core 1.1 `samplerYcbcrConversion`, enabled when the device has
    /// it): a decoder's external-format pictures can be sampled.
    pub ycbcr: bool,
    /// The samplers of video textures (`Device::video_sampler`), by external format (0: an
    /// ordinary image's), destroyed with the device.
    video_samplers: Mutex<std::collections::HashMap<u64, VideoSampler>>,
    /// The blend-free twins of draw samplers (`Device::unfiltered_sampler`), by the sampler
    /// they stand in for, made when a draw first needs one and destroyed with the device.
    unfiltered_samplers: Mutex<std::collections::HashMap<crate::spirv::SpirvSampler, vk::Sampler>>,
    /// The samplers a draw names itself (`DrawExt::samplers`: a web page's sampler objects and
    /// texture parameters), by description and whether it is the blend-free twin; made at the
    /// first draw that needs one and destroyed with the device.
    draw_samplers: Mutex<std::collections::HashMap<(HalSamplerDesc, bool), vk::Sampler>>,
}

/// The immutable sampler of a video texture slot: a linear clamp-to-edge one for an ordinary
/// image, or one through the Y'CbCr conversion of a decoder's external format (sampling then
/// gives the raw codes: .g = Y', .b = Cb, .r = Cr).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct VideoSampler {
    pub conversion: vk::SamplerYcbcrConversion,
    pub sampler: vk::Sampler,
}

/// The device-local heaps as the driver accounts them (VK_EXT_memory_budget): `budget` is what
/// this process may use with every other process's usage taken into account, `usage` what it
/// uses, `size` the heaps' total. Free for the process = `budget - usage`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryBudget {
    pub budget: u64,
    pub usage: u64,
    pub size: u64,
    /// what the driver says this process holds in every heap (device-local and host memory)
    pub process: u64,
}

impl MemoryBudget {
    pub fn free(&self) -> u64 { self.budget.saturating_sub(self.usage) }
}

/// The device-local heaps' free bytes for this process and their size (VK_EXT_memory_budget),
/// read before a device exists.
fn device_local_free(instance: &makepad_vulkan::Instance, physical: vk::PhysicalDevice) -> Option<(u64, u64)> {
    let mut heaps = vk::PhysicalDeviceMemoryBudgetPropertiesEXT::default();
    let mut props = vk::PhysicalDeviceMemoryProperties2::default().next_physical_device_memory_budget_properties_ext(&mut heaps);
    unsafe { instance.get_physical_device_memory_properties2(physical, &mut props); }
    let m = props.memory_properties;
    let (mut free, mut size) = (0u64, 0u64);
    for i in 0..(m.memory_heap_count as usize).min(m.memory_heaps.len()) {
        if m.memory_heaps[i].flags.as_raw() & 1 == 0 { continue; } // VK_MEMORY_HEAP_DEVICE_LOCAL_BIT
        free += heaps.heap_budget[i].saturating_sub(heaps.heap_usage[i]);
        size += m.memory_heaps[i].size;
    }
    (size > 0).then_some((free, size))
}

/// Tells the GPU profiler what this device can time: whole render passes and copies with
/// timestamp queries (no stage lanes), placed on the host clock by calibration where offered.
fn report_profiling(name: &CStr, properties: &vk::PhysicalDeviceProperties, bits: u32, calibrated: bool) {
    let period = properties.limits.timestamp_period;
    let mut notes = vec!["render passes and copies are timed whole with timestamp queries (no vertex / fragment lanes)".to_string(),
        "no shader cost hints: pipelines arrive as SPIR-V".to_string()];
    if bits == 0 { notes.push("the graphics queue has no timestamps: nothing is timed".into()); }
    if !calibrated { notes.push("no calibrated timestamps: GPU times are placed on the host clock where each frame's fence was seen (late by the completion worker's wake-up)".into()); }
    crate::gpu_prof::set_device(crate::gpu_prof::DeviceInfo {
        name: name.to_string_lossy().into_owned(),
        counter_sets: vec![format!("timestamp ({bits} valid bits, {period} ns per tick)")],
        sampling: vec!["pass boundary".into(), if calibrated { "calibrated device/host clock".into() } else { "fence-time clock anchor".into() }],
        notes,
    });
}

/// How long a device creation out of memory waits before it tries again.
const DEVICE_RETRY: std::time::Duration = std::time::Duration::from_millis(100);

/// How long a budget read is reused: it answers every submit, and the driver call is not free.
const BUDGET_REUSE: std::time::Duration = std::time::Duration::from_millis(250);

static SHARED: Mutex<Option<(Vec<String>, Arc<Device>)>> = Mutex::new(None);

/// Owns a VkInstance: destroyed when the last device on it is gone. `creator` is the runtime
/// that made it (and makes its devices, a replacement after a loss too), with the loader's
/// `vkGetInstanceProcAddr` it was given.
struct InstanceLife(makepad_vulkan::Instance, Option<(Arc<dyn super::surface::VkCreator>, makepad_vulkan::commands::PfnGetInstanceProcAddr)>);
impl Drop for InstanceLife {
    fn drop(&mut self) { unsafe { self.0.destroy_instance(None) } }
}

/// What a logical device was made with on its physical device, to make it again after a loss.
struct Wanted<'a> {
    instance_extensions: &'a [&'a CStr],
    optional: &'a [&'a CStr],
}

impl Device {
    /// The process's Vulkan device if a backend made it already (code outside any session,
    /// such as the DMA-BUF copies of `crate::dmabuf::copy`, uses it and never makes one).
    #[cfg(target_os = "linux")]
    pub(crate) fn existing() -> Option<Arc<Self>> {
        lock(&SHARED).as_ref().map(|(_, device)| device.clone())
    }

    /// The process's one Vulkan device (HAL.md: one device per process, shared by every session
    /// and every Hal). The first backend chooses the instance/device extensions; a later one that
    /// needs an extension the device was not created with is an error, never a second device
    /// (concurrent instance creation crashed inside the loader).
    pub(crate) fn shared(instance_extensions: &[&CStr], optional: &[&CStr], source: &mut dyn super::surface::VkSurfaceSource, system_gpu: bool) -> Result<Arc<Self>, String> {
        let mut shared = lock(&SHARED);
        if let Some((instance_names, device)) = shared.as_ref() {
            if let Some(missing) = instance_extensions.iter().map(|n| n.to_string_lossy().into_owned()).find(|n| !instance_names.contains(n)) {
                return Err(format!("the process's Vulkan device was created without instance extension {missing}"));
            }
            return Ok(device.clone());
        }
        let device = Device::new(instance_extensions, optional, source, system_gpu)?;
        *shared = Some((instance_extensions.iter().map(|n| n.to_string_lossy().into_owned()).collect(), device.clone()));
        Ok(device)
    }

    /// The process is done with Vulkan (Android's GLES fallback), so its device goes with the
    /// last backend holding it.
    #[cfg(target_os = "android")]
    pub(crate) fn release_shared() {
        lock(&SHARED).take();
    }

    fn new(instance_extensions: &[&CStr], optional: &[&CStr], source: &mut dyn super::surface::VkSurfaceSource, system_gpu: bool) -> Result<Arc<Self>, String> {
        if log_enabled() { eprintln!("[hal-vulkan] opening loader; required instance extensions={instance_extensions:?}"); }
        let entry = loader().map_err(|e| format!("Vulkan loader: {e}"))?;
        let available = unsafe { entry.enumerate_instance_extension_properties(None) }
            .map_err(|e| format!("vkEnumerateInstanceExtensionProperties: {e:?}"))?;
        for name in instance_extensions {
            if !available.iter().any(|e| unsafe { CStr::from_ptr(e.extension_name.as_ptr()) == *name }) {
                return Err(format!("instance extension {} unavailable", name.to_string_lossy()));
            }
        }
        let names: Vec<_> = instance_extensions.iter().map(|n| n.as_ptr()).collect();
        let app = vk::ApplicationInfo::default().application_name(c"Makepad HAL").api_version(vk::API_VERSION_1_1);
        let info = vk::InstanceCreateInfo::default().application_info(&app).enabled_extension_names(&names);
        let creator = source.creator();
        let (instance, creator) = match creator {
            Some(creator) => {
                let gipa = entry.table.get_instance_proc_addr.ok_or("Vulkan loader lacks vkGetInstanceProcAddr")?;
                let handle = unsafe { creator.create_instance(gipa, &info) }?;
                (unsafe { makepad_vulkan::Instance::from_handle(&entry, handle) }, Some((creator, gipa)))
            }
            None => (unsafe { entry.create_instance(&info, None) }.map_err(|e| format!("vkCreateInstance: {e:?}"))?, None),
        };
        if log_enabled() { eprintln!("[hal-vulkan] vkCreateInstance succeeded"); }
        let life = Arc::new(InstanceLife(instance.clone(), creator));
        // a runtime that makes the device names its GPU
        let devices = match &life.1 {
            Some((creator, _)) => vec![unsafe { creator.physical_device(instance.handle()) }?],
            None => {
                let mut devices = unsafe { instance.enumerate_physical_devices() }
                    .map_err(|e| format!("vkEnumeratePhysicalDevices: {e:?}"))?;
                devices.sort_by_key(|p| match unsafe { instance.get_physical_device_properties(*p) }.device_type {
                    vk::PhysicalDeviceType::DISCRETE_GPU => 0,
                    vk::PhysicalDeviceType::INTEGRATED_GPU if system_gpu => 0,
                    vk::PhysicalDeviceType::INTEGRATED_GPU => 1,
                    _ => 2,
                });
                source.order_devices(&instance, &mut devices)?;
                devices
            }
        };
        let wanted = Wanted { instance_extensions, optional };
        for physical in devices {
            if let Some(device) = Self::open(&life, physical, &wanted)? { return Ok(device); }
        }
        Err("no Vulkan 1.1 graphics device".into())
    }

    /// A new logical device on the physical device of `lost`, with the same instance,
    /// extensions and features: the replacement after a device loss (`Vulkan::replace_device`).
    /// The process's shared device becomes the new one.
    pub(crate) fn replace(lost: &Arc<Self>, instance_extensions: &[&CStr], optional: &[&CStr]) -> Result<Arc<Self>, String> {
        let wanted = Wanted { instance_extensions, optional };
        let device = Self::open(&lost.life, lost.physical, &wanted)?.ok_or("the GPU no longer offers a Vulkan 1.1 graphics queue")?;
        if let Some((_, shared)) = lock(&SHARED).as_mut() { *shared = device.clone(); }
        Ok(device)
    }

    /// The queue family a logical device draws and presents with: the first that has graphics.
    pub(crate) fn graphics_queue(queues: &[vk::QueueFamilyProperties]) -> Option<(usize, &vk::QueueFamilyProperties)> {
        queues.iter().enumerate().find(|(_, q)| q.queue_count > 0 && q.queue_flags.contains(vk::QueueFlags::GRAPHICS))
    }

    /// A logical device on `physical`; `None` when that GPU does not qualify.
    fn open(life: &Arc<InstanceLife>, physical: vk::PhysicalDevice, wanted_by: &Wanted) -> Result<Option<Arc<Self>>, String> {
        let instance = &life.0;
        let (instance_extensions, optional) = (wanted_by.instance_extensions, wanted_by.optional);
        let properties = unsafe { instance.get_physical_device_properties(physical) };
        let name = unsafe { CStr::from_ptr(properties.device_name.as_ptr()) };
        if log_enabled() { eprintln!("[hal-vulkan] device candidate={name:?} handle={physical:?} type={:?} api={:#x} driver={:#x}", properties.device_type, properties.api_version, properties.driver_version); }
        if properties.api_version < vk::API_VERSION_1_1 {
            if log_enabled() { eprintln!("[hal-vulkan] skipping {name:?}: Vulkan 1.1 required"); }
            return Ok(None);
        }
        let queues = unsafe { instance.get_physical_device_queue_family_properties(physical) };
        let Some((family, queue)) = Self::graphics_queue(&queues) else {
            if log_enabled() { eprintln!("[hal-vulkan] skipping {name:?}: no graphics queue"); }
            return Ok(None);
        };
        let available = unsafe { instance.enumerate_device_extension_properties(physical) }
            .map_err(|e| format!("vkEnumerateDeviceExtensionProperties device={name:?}: {e:?}"))?;
        let supported = |name: &CStr| available.iter().any(|e| unsafe { CStr::from_ptr(e.extension_name.as_ptr()) == name });
        if instance_extensions.contains(&vk::KHR_SURFACE_NAME) && !supported(vk::KHR_SWAPCHAIN_NAME) {
            if log_enabled() { eprintln!("[hal-vulkan] skipping {name:?}: VK_KHR_swapchain unavailable"); }
            return Ok(None);
        }
        // External-image extensions form one capability, including their dependencies.
        let mut wanted = if optional.iter().all(|n| supported(n)) { optional.to_vec() } else { Vec::new() };
        #[cfg(target_os = "android")]
        if supported(vk::KHR_EXTERNAL_SEMAPHORE_FD_NAME) { wanted.push(vk::KHR_EXTERNAL_SEMAPHORE_FD_NAME); }
        #[cfg(target_os = "linux")]
        let mut timeline = vk::PhysicalDeviceTimelineSemaphoreFeatures::default();
        #[cfg(target_os = "linux")]
        {
            // OPAQUE_FD hosted imports and sync are independent of modifier support.
            if supported(vk::KHR_EXTERNAL_MEMORY_FD_NAME) { wanted.push(vk::KHR_EXTERNAL_MEMORY_FD_NAME); }
            if supported(vk::KHR_EXTERNAL_SEMAPHORE_FD_NAME) { wanted.push(vk::KHR_EXTERNAL_SEMAPHORE_FD_NAME); }
            if supported(vk::KHR_TIMELINE_SEMAPHORE_NAME) {
                let mut features = vk::PhysicalDeviceFeatures2::default().next_physical_device_timeline_semaphore_features(&mut timeline);
                unsafe { instance.get_physical_device_features2(physical, &mut features); }
                if timeline.timeline_semaphore != 0 { wanted.push(vk::KHR_TIMELINE_SEMAPHORE_NAME); }
            }
        }
        if instance_extensions.contains(&vk::KHR_SURFACE_NAME) { wanted.push(vk::KHR_SWAPCHAIN_NAME); }
        let mut present_id = vk::PhysicalDevicePresentIdFeaturesKHR::default();
        let mut present_wait = vk::PhysicalDevicePresentWaitFeaturesKHR::default();
        let wants_display_clock = instance_extensions.contains(&vk::KHR_DISPLAY_NAME);
        let pacing = wants_display_clock && supported(vk::KHR_PRESENT_ID_NAME) && supported(vk::KHR_PRESENT_WAIT_NAME);
        if pacing {
            let mut query = vk::PhysicalDeviceFeatures2::default()
                .next_physical_device_present_id_features_khr(&mut present_id)
                .next_physical_device_present_wait_features_khr(&mut present_wait);
            unsafe { instance.get_physical_device_features2(physical, &mut query); }
        }
        let pacing = pacing && present_id.present_id != 0 && present_wait.present_wait != 0;
        // These were chained for the feature query. Reusing that chain while
        // prepending the same structures would make a cyclic pNext list.
        present_id.p_next = std::ptr::null_mut();
        present_wait.p_next = std::ptr::null_mut();
        if pacing { wanted.extend([vk::KHR_PRESENT_ID_NAME, vk::KHR_PRESENT_WAIT_NAME]); }
        // the device's real budget (other processes included), for the UI's memory reserve
        if supported(vk::EXT_MEMORY_BUDGET_NAME) { wanted.push(vk::EXT_MEMORY_BUDGET_NAME); }
        // the GPU profiler's clock: device timestamps sampled with the host's CLOCK_MONOTONIC (the
        // HAL clock on Linux and Android); the KHR name first, the EXT one is the same functions
        let calibration = [vk::KHR_CALIBRATED_TIMESTAMPS_NAME, vk::EXT_CALIBRATED_TIMESTAMPS_NAME].into_iter().find(|n| supported(n))
            .filter(|_| instance.table.get_physical_device_calibrateable_time_domains_khr.is_some())
            .filter(|_| unsafe { instance.get_physical_device_calibrateable_time_domains(physical) }
                .is_ok_and(|d| d.contains(&vk::TimeDomainKHR::DEVICE) && d.contains(&vk::TimeDomainKHR::CLOCK_MONOTONIC)));
        if let Some(name) = calibration { wanted.push(name); }
        // The hardware video encoder: its queue family and the four extensions it takes, when the
        // GPU has all of them (nothing else changes on a GPU without them).
        let video_names = [vk::KHR_SYNCHRONIZATION_2_NAME, vk::KHR_VIDEO_QUEUE_NAME, vk::KHR_VIDEO_ENCODE_QUEUE_NAME, vk::KHR_VIDEO_ENCODE_H264_NAME];
        let video_family = if video_names.iter().all(|n| supported(n)) {
            queues.iter().position(|q| q.queue_count > 0 && q.queue_flags.contains(vk::QueueFlags::VIDEO_ENCODE_KHR))
                .filter(|f| *f != family)
        } else { None };
        if video_family.is_some() { wanted.extend(video_names); }
        let h265 = video_family.is_some() && supported(vk::KHR_VIDEO_ENCODE_H265_NAME);
        if h265 { wanted.push(vk::KHR_VIDEO_ENCODE_H265_NAME); }
        // 4:4:4 encode source images (G8_B8R8_2PLANE_444): an extension below Vulkan 1.3, and a
        // feature
        let mut plane444 = vk::PhysicalDeviceYcbcr2Plane444FormatsFeaturesEXT::default();
        if video_family.is_some() && supported(vk::EXT_YCBCR_2PLANE_444_FORMATS_NAME) {
            let mut query = vk::PhysicalDeviceFeatures2::default().next_physical_device_ycbcr2_plane444_formats_features_ext(&mut plane444);
            unsafe { instance.get_physical_device_features2(physical, &mut query); }
            plane444.p_next = std::ptr::null_mut();
            if plane444.ycbcr2plane444_formats != 0 { wanted.push(vk::EXT_YCBCR_2PLANE_444_FORMATS_NAME); }
        }
        // QP delta maps for the encoder (a QP per region of the picture); below Vulkan 1.3 (the
        // device runs 1.1) the extension requires VK_KHR_format_feature_flags2 enabled with it
        let mut qp_map = vk::PhysicalDeviceVideoEncodeQuantizationMapFeaturesKHR::default();
        if video_family.is_some() && supported(vk::KHR_VIDEO_ENCODE_QUANTIZATION_MAP_NAME) && supported(vk::KHR_FORMAT_FEATURE_FLAGS_2_NAME) {
            let mut query = vk::PhysicalDeviceFeatures2::default().next_physical_device_video_encode_quantization_map_features_khr(&mut qp_map);
            unsafe { instance.get_physical_device_features2(physical, &mut query); }
            qp_map.p_next = std::ptr::null_mut();
            if qp_map.video_encode_quantization_map != 0 { wanted.extend([vk::KHR_VIDEO_ENCODE_QUANTIZATION_MAP_NAME, vk::KHR_FORMAT_FEATURE_FLAGS_2_NAME]); }
        }
        let has_qp_map = qp_map.video_encode_quantization_map != 0;
        // fragment density maps (an XR runtime's foveation of its swapchains)
        let mut fdm = vk::PhysicalDeviceFragmentDensityMapFeaturesEXT::default();
        if supported(vk::EXT_FRAGMENT_DENSITY_MAP_NAME) && instance.table.get_physical_device_features2.is_some() {
            let mut query = vk::PhysicalDeviceFeatures2::default().next_physical_device_fragment_density_map_features_ext(&mut fdm);
            unsafe { instance.get_physical_device_features2(physical, &mut query); }
            fdm.p_next = std::ptr::null_mut();
            if fdm.fragment_density_map != 0 { wanted.push(vk::EXT_FRAGMENT_DENSITY_MAP_NAME); }
        }
        let has_fdm = fdm.fragment_density_map != 0;
        // MSAA passes: multisampled attachments resolved at the end of the subpass, depth (its
        // sample 0) too
        let msaa = if supported(vk::KHR_CREATE_RENDERPASS_2_NAME) && supported(vk::KHR_DEPTH_STENCIL_RESOLVE_NAME) {
            wanted.push(vk::KHR_CREATE_RENDERPASS_2_NAME);
            wanted.push(vk::KHR_DEPTH_STENCIL_RESOLVE_NAME);
            let l = &properties.limits;
            (l.framebuffer_color_sample_counts & l.framebuffer_depth_sample_counts).0 & 0b1111 | 1
        } else { 1 };
        let mut fdm = vk::PhysicalDeviceFragmentDensityMapFeaturesEXT::default().fragment_density_map(has_fdm);
        // KHR buffer-device-address works with the existing Vulkan 1.1 instance.
        // A graphics-only 1.1 device remains usable, with compute unadvertised.
        let supported_features = unsafe { instance.get_physical_device_features(physical) };
        let mut address = vk::PhysicalDeviceBufferDeviceAddressFeatures::default();
        let mut compute = supported(vk::KHR_BUFFER_DEVICE_ADDRESS_NAME) && queue.queue_flags.contains(vk::QueueFlags::COMPUTE);
        if compute {
            let mut query = vk::PhysicalDeviceFeatures2::default().next_physical_device_buffer_device_address_features(&mut address);
            unsafe { instance.get_physical_device_features2(physical, &mut query); }
            compute = address.buffer_device_address != 0 && supported_features.shader_int64 == vk::TRUE;
        }
        address = vk::PhysicalDeviceBufferDeviceAddressFeatures::default().buffer_device_address(compute);
        if compute { wanted.push(vk::KHR_BUFFER_DEVICE_ADDRESS_NAME); }
        wanted.sort_by(|a, b| a.to_bytes().cmp(b.to_bytes()));
        wanted.dedup();
        if log_enabled() { eprintln!("[hal-vulkan] vkCreateDevice device={name:?} queue_family={family} extensions={wanted:?}"); }
        let extensions = wanted.iter().map(|n| n.to_string_lossy().into_owned()).collect();
        let wanted: Vec<_> = wanted.iter().map(|n| n.as_ptr()).collect();
        // multiview (core in 1.1): a stereo view renders both eyes in one pass
        let mut multiview = vk::PhysicalDeviceMultiviewFeatures::default();
        {
            let mut query = vk::PhysicalDeviceFeatures2::default().next_physical_device_multiview_features(&mut multiview);
            unsafe { instance.get_physical_device_features2(physical, &mut query); }
        }
        multiview.p_next = std::ptr::null_mut();
        let has_multiview = multiview.multiview != 0;
        let mut multiview = vk::PhysicalDeviceMultiviewFeatures::default().multiview(has_multiview);
        // sampler Y'CbCr conversion (core in 1.1): a decoder's pictures sampled where they are
        let mut ycbcr = vk::PhysicalDeviceSamplerYcbcrConversionFeatures::default();
        {
            let mut query = vk::PhysicalDeviceFeatures2::default().next_physical_device_sampler_ycbcr_conversion_features(&mut ycbcr);
            unsafe { instance.get_physical_device_features2(physical, &mut query); }
        }
        ycbcr.p_next = std::ptr::null_mut();
        let has_ycbcr = ycbcr.sampler_ycbcr_conversion != 0 && instance.table.get_physical_device_features2.is_some();
        let mut ycbcr = vk::PhysicalDeviceSamplerYcbcrConversionFeatures::default().sampler_ycbcr_conversion(has_ycbcr);

        let features = vk::PhysicalDeviceFeatures::default()
            .sampler_anisotropy(supported_features.sampler_anisotropy == vk::TRUE)
            .independent_blend(supported_features.independent_blend == vk::TRUE)
            .shader_storage_image_extended_formats(supported_features.shader_storage_image_extended_formats == vk::TRUE)
            .shader_int64(compute && supported_features.shader_int64 == vk::TRUE)
            .fragment_stores_and_atomics(supported_features.fragment_stores_and_atomics == vk::TRUE)
            .depth_clamp(supported_features.depth_clamp == vk::TRUE)
            .sample_rate_shading(supported_features.sample_rate_shading == vk::TRUE)
            .occlusion_query_precise(supported_features.occlusion_query_precise == vk::TRUE)
            .texture_compression_bc(supported_features.texture_compression_bc == vk::TRUE)
            .texture_compression_astc_ldr(supported_features.texture_compression_astc_ldr == vk::TRUE)
            // line fill: frame capture's wireframe view (`Draw::WIREFRAME`)
            .fill_mode_non_solid(supported_features.fill_mode_non_solid == vk::TRUE)
            // an MSAA pass's alpha to coverage stores alpha 1 (the resolve then holds the coverage)
            .alpha_to_one(supported_features.alpha_to_one == vk::TRUE);
        let priorities = [1.0];
        // every encode engine's queue (up to 4)
        let video_count = video_family.map_or(0, |f| queues[f].queue_count.min(4));
        let video_priorities = [1.0; 4];
        let mut queue_infos = vec![vk::DeviceQueueCreateInfo::default().queue_family_index(family as u32).queue_priorities(&priorities)];
        if let Some(video) = video_family { queue_infos.push(vk::DeviceQueueCreateInfo::default().queue_family_index(video as u32).queue_priorities(&video_priorities[..video_count as usize])); }
        #[cfg(target_os = "linux")]
        let video_timestamp_bits = video_family.map_or(0, |f| queues[f].timestamp_valid_bits);
        let queues = queue_infos;
        let mut create = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queues).enabled_extension_names(&wanted).enabled_features(&features);
        #[cfg(target_os = "linux")]
        if timeline.timeline_semaphore != 0 { create = create.next_physical_device_timeline_semaphore_features(&mut timeline); }
        if pacing { create = create.next_physical_device_present_id_features_khr(&mut present_id)
            .next_physical_device_present_wait_features_khr(&mut present_wait); }
        if plane444.ycbcr2plane444_formats != 0 { create = create.next_physical_device_ycbcr2_plane444_formats_features_ext(&mut plane444); }
        if compute { create = create.next_physical_device_buffer_device_address_features(&mut address); }
        if has_multiview { create = create.next_physical_device_multiview_features(&mut multiview); }
        if has_ycbcr { create = create.next_physical_device_sampler_ycbcr_conversion_features(&mut ycbcr); }
        if has_fdm { create = create.next_physical_device_fragment_density_map_features_ext(&mut fdm); }
        if has_qp_map { create = create.next_physical_device_video_encode_quantization_map_features_khr(&mut qp_map); }
        // A GPU full of other work (an AI model) has no room for a device yet: the app waits
        // for room -- the desktop's owner asks the hub to yield on the sustained shortage --
        // instead of falling back to another renderer. It never fails for want of memory.
        // (NVIDIA answers a full GPU with ERROR_INITIALIZATION_FAILED as well: that counts as
        // out of memory while the GPU's free memory is under the UI's reserve.)
        let budget = supported(vk::EXT_MEMORY_BUDGET_NAME);
        let short_of_memory = |e: vk::Result| match e {
            vk::Result::ERROR_OUT_OF_DEVICE_MEMORY | vk::Result::ERROR_OUT_OF_HOST_MEMORY => true,
            vk::Result::ERROR_INITIALIZATION_FAILED => budget && device_local_free(instance, physical)
                .is_some_and(|(free, size)| free < crate::gpu_pressure::ui_reserve(size)),
            _ => false,
        };
        let mut waited = 0u64;
        let raw = loop {
            let made = match &life.1 {
                Some((creator, gipa)) => unsafe { creator.create_device(*gipa, physical, &create) }
                    .map(|handle| unsafe { makepad_vulkan::Device::from_handle(instance, handle) }),
                None => unsafe { instance.create_device(physical, &create, None) },
            };
            match made {
                Ok(raw) => break raw,
                Err(e) if short_of_memory(e) => {
                    if waited == 0 { eprintln!("[hal-vulkan] vkCreateDevice device={name:?}: {e:?}; waiting for GPU memory"); }
                    waited += 1;
                    std::thread::sleep(DEVICE_RETRY);
                }
                Err(e) => return Err(format!("vkCreateDevice device={name:?} queue_family={family}: {e:?}")),
            }
        };
        if waited > 0 { eprintln!("[hal-vulkan] vkCreateDevice device={name:?}: made after {waited} tries out of GPU memory"); }
        if log_enabled() { eprintln!("[hal-vulkan] vkCreateDevice succeeded device={name:?} queue_family={family}"); }
        let memory = unsafe { instance.get_physical_device_memory_properties(physical) };
        let formats = std::array::from_fn(|f| unsafe {
            instance.get_physical_device_format_properties(physical, super::resources::vk_format(f as u32).unwrap())
        });
        let calibrated = calibration.is_some() && raw.table.get_calibrated_timestamps_khr.is_some();
        report_profiling(name, &properties, queue.timestamp_valid_bits, calibrated);
        #[cfg(target_os = "linux")]
        let video_encode = video_family.map(|f| VideoQueue { family: f as u32, queue: unsafe { raw.get_device_queue(f as u32, 0) }, timestamp_bits: video_timestamp_bits,
            more: (1..video_count).map(|i| (unsafe { raw.get_device_queue(f as u32, i) }, Mutex::new(()))).collect(), lock: Mutex::new(()), h265, qp_map: has_qp_map });
        if let Some(family) = video_family { if log_enabled() { eprintln!("[hal-vulkan] hardware video encode queue family={family}"); } }
        let (pipeline_cache, pipeline_cache_file, pipeline_cache_cold) = open_pipeline_cache(&raw, &properties);
        Ok(Some(Arc::new(Self {
            queue: unsafe { raw.get_device_queue(family as u32, 0) }, queue_lock: Mutex::new(()), raw, instance: instance.clone(),
            physical, family: family as u32, properties, memory, features, formats,
            timestamp_bits: queue.timestamp_valid_bits, calibrated, extensions, multiview: has_multiview, compute, fdm: has_fdm, msaa, life: life.clone(),
            #[cfg(target_os = "linux")]
            present_wait: pacing,
            #[cfg(target_os = "linux")]
            video_encode,
            pools: Default::default(), blocks: Default::default(), lost: AtomicBool::new(false), starved: AtomicBool::new(false), files_reported: AtomicBool::new(false), rebar_fallback_logged: AtomicBool::new(false), append_route_logged: AtomicBool::new(false), budget: Mutex::new(None),
            ycbcr: has_ycbcr, video_samplers: Mutex::new(Default::default()), unfiltered_samplers: Mutex::new(Default::default()), draw_samplers: Mutex::new(Default::default()),
            pipeline_cache, pipeline_cache_file, pipeline_cache_cold, pipelines_made: AtomicU32::new(0), pipeline_made_ns: AtomicU64::new(0),
        })))
    }

    pub fn memory_type(&self, bits: u32, required: vk::MemoryPropertyFlags) -> Result<u32, String> {
        (0..self.memory.memory_type_count).find(|i| bits & (1 << i) != 0 && self.memory.memory_types[*i as usize].property_flags.contains(required))
            .ok_or_else(|| format!("no memory type for {required:?} ({bits:#x})"))
    }

    /// The sampler of a video texture slot: an ordinary image's (`external_format` 0) or one
    /// through the Y'CbCr conversion of a decoder's external format (`props`: its format's
    /// properties), made once per format. Model RGB identity, full range: sampling gives the raw
    /// codes (.g = Y', .b = Cb, .r = Cr); the shader converts with the picture's own colour.
    pub fn video_sampler(&self, external_format: u64, props: Option<&vk::AndroidHardwareBufferFormatPropertiesANDROID>) -> Result<VideoSampler, String> {
        let mut samplers = lock(&self.video_samplers);
        if let Some(v) = samplers.get(&external_format) { return Ok(*v); }
        let mut info = vk::SamplerCreateInfo::default().mag_filter(vk::Filter::LINEAR).min_filter(vk::Filter::LINEAR)
            .mipmap_mode(vk::SamplerMipmapMode::NEAREST).address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
            .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE).address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
            .min_lod(0.0).max_lod(0.0);
        let mut conversion = vk::SamplerYcbcrConversion::null();
        let mut conversion_info = vk::SamplerYcbcrConversionInfo::default();
        if external_format != 0 {
            if !self.ycbcr { return Err("the device has no sampler Y'CbCr conversion".into()); }
            let props = props.ok_or("an external format's properties are needed")?;
            // VK_FORMAT_FEATURE_SAMPLED_IMAGE_YCBCR_CONVERSION_LINEAR_FILTER_BIT
            let linear = props.format_features.contains(vk::FormatFeatureFlags::from_raw(1 << 18));
            let mut external = vk::ExternalFormatANDROID { external_format, ..Default::default() };
            let create = vk::SamplerYcbcrConversionCreateInfo::default().next_external_format_android(&mut external).format(vk::Format::UNDEFINED)
                .ycbcr_model(vk::SamplerYcbcrModelConversion::from_raw(0 /* RGB_IDENTITY */)).ycbcr_range(vk::SamplerYcbcrRange::from_raw(0 /* ITU_FULL */))
                .components(vk::ComponentMapping::default()).x_chroma_offset(props.suggested_x_chroma_offset).y_chroma_offset(props.suggested_y_chroma_offset)
                .chroma_filter(if linear { vk::Filter::LINEAR } else { vk::Filter::NEAREST }).force_explicit_reconstruction(false);
            conversion = unsafe { self.raw.create_sampler_ycbcr_conversion(&create, None) }.map_err(error)?;
            conversion_info = conversion_info.conversion(conversion);
            info = info.next_sampler_ycbcr_conversion_info(&mut conversion_info);
            if !linear { info = info.mag_filter(vk::Filter::NEAREST).min_filter(vk::Filter::NEAREST); }
        }
        let sampler = match unsafe { self.raw.create_sampler(&info, None) } {
            Ok(s) => s,
            Err(e) => {
                if conversion != vk::SamplerYcbcrConversion::null() { unsafe { self.raw.destroy_sampler_ycbcr_conversion(conversion, None); } }
                return Err(error(e));
            }
        };
        let v = VideoSampler { conversion, sampler };
        samplers.insert(external_format, v);
        Ok(v)
    }

    /// The twin of draw sampler `s` that blends nothing (nearest within and between mip
    /// levels): what a texture whose format lacks `SAMPLED_IMAGE_FILTER_LINEAR` is read through
    /// instead of a sampler that blends (Vulkan allows no linear filter or mip blend on it).
    /// Made once per sampler and logged then.
    pub fn unfiltered_sampler(&self, s: &crate::spirv::SpirvSampler) -> Result<vk::Sampler, String> {
        let mut samplers = lock(&self.unfiltered_samplers);
        if let Some(v) = samplers.get(s) { return Ok(*v); }
        let v = super::pipeline::sampler(self, s, true)?;
        eprintln!("[hal-vulkan] a texture whose format the device cannot filter is read through a blending sampler ({s:?}); it reads through a nearest twin");
        samplers.insert(*s, v);
        Ok(v)
    }

    /// The sampler draw sampler `s` describes (`DrawExt::samplers`); `unfiltered`: its twin that
    /// blends nothing, for a bound texture whose format the device cannot filter. Made once per
    /// description.
    pub fn draw_sampler(&self, s: HalSamplerDesc, unfiltered: bool) -> Result<vk::Sampler, String> {
        let mut samplers = lock(&self.draw_samplers);
        if let Some(v) = samplers.get(&(s, unfiltered)) { return Ok(*v); }
        let v = super::pipeline::draw_sampler(self, &s, unfiltered)?;
        samplers.insert((s, unfiltered), v);
        Ok(v)
    }

    pub fn supports(&self, extension: &CStr) -> bool { self.extensions.contains(extension.to_string_lossy().as_ref()) }

    /// A device timestamp and the HAL clock's ns sampled together (`None` without calibrated
    /// timestamps): the GPU profiler's anchor for a batch's query results.
    pub fn calibrate(&self) -> Option<(u64, u64)> {
        if !self.calibrated { return None; }
        let infos = [vk::CalibratedTimestampInfoKHR::default().time_domain(vk::TimeDomainKHR::DEVICE),
            vk::CalibratedTimestampInfoKHR::default().time_domain(vk::TimeDomainKHR::CLOCK_MONOTONIC)];
        let mut t = [0u64; 2];
        unsafe { self.raw.get_calibrated_timestamps(&infos, &mut t) }.ok()?;
        Some((t[0], t[1]))
    }

    /// The device-local budget; `fresh` reads the driver now (after a failed allocation),
    /// otherwise a read younger than `BUDGET_REUSE` is reused. `None` without the extension.
    pub fn memory_budget(&self, fresh: bool) -> Option<MemoryBudget> {
        if !self.supports(vk::EXT_MEMORY_BUDGET_NAME) { return None; }
        let now = std::time::Instant::now();
        let mut cached = lock(&self.budget);
        if let Some((at, b)) = *cached {
            if !fresh && now.duration_since(at) < BUDGET_REUSE { return Some(b); }
        }
        let mut heaps = vk::PhysicalDeviceMemoryBudgetPropertiesEXT::default();
        let mut props = vk::PhysicalDeviceMemoryProperties2::default().next_physical_device_memory_budget_properties_ext(&mut heaps);
        unsafe { self.instance.get_physical_device_memory_properties2(self.physical, &mut props); }
        let m = props.memory_properties;
        let mut b = MemoryBudget::default();
        for i in 0..(m.memory_heap_count as usize).min(m.memory_heaps.len()) {
            b.process += heaps.heap_usage[i];
            // VK_MEMORY_HEAP_DEVICE_LOCAL_BIT
            if m.memory_heaps[i].flags.as_raw() & 1 == 0 { continue; }
            b.budget += heaps.heap_budget[i];
            b.usage += heaps.heap_usage[i];
            b.size += m.memory_heaps[i].size;
        }
        *cached = Some((now, b));
        Some(b)
    }

    /// A create or wait on this device answered out of memory (`what` names it) while the
    /// process is at its open-file limit: the driver needs a descriptor per allocation and has
    /// none left, so it is not a full GPU, and asking the host and the AI hub for GPU memory
    /// frees nothing. Reported once per episode with the numbers; `true` at the limit.
    pub fn out_of_files(&self, what: &str) -> bool {
        if let Some((open, soft)) = crate::open_files().filter(|(open, soft)| crate::at_file_limit(*open, *soft)) {
            if !self.files_reported.swap(true, Ordering::AcqRel) {
                eprintln!("[hal-vulkan] {what}: out of memory at the open-file limit ({open} of {soft} descriptors; the driver holds one per allocation), not a full GPU");
            }
            return true;
        }
        self.files_reported.store(false, Ordering::Release);
        false
    }

    /// A submission, fence wait, arena or compile out of memory: below the open-file limit the
    /// backend asks for room at once (`starved`); at it, see `out_of_files`.
    pub fn refused(&self, what: &str) {
        if !self.out_of_files(what) { self.starved.store(true, Ordering::Release); }
    }


    /// A display-only peer on another GPU. Rendering remains on the process's compositor
    /// device; this queue only reads imported images and drives that GPU's KMS outputs.
    #[cfg(target_os = "linux")]
    pub(crate) fn display_peer(owner: Arc<Self>, physical: vk::PhysicalDevice) -> Result<Arc<Self>, String> {
        if physical == owner.physical { return Ok(owner); }
        let instance = &owner.instance;
        let properties = unsafe { instance.get_physical_device_properties(physical) };
        if properties.api_version < vk::API_VERSION_1_1 { return Err("display GPU requires Vulkan 1.1".into()); }
        let queues = unsafe { instance.get_physical_device_queue_family_properties(physical) };
        let (family, queue) = queues.iter().enumerate().find(|(_, q)| q.queue_count > 0 && q.queue_flags.contains(vk::QueueFlags::GRAPHICS))
            .ok_or("display GPU has no graphics queue")?;
        let available = unsafe { instance.enumerate_device_extension_properties(physical) }.map_err(error)?;
        let supported = |n: &CStr| available.iter().any(|e| unsafe { CStr::from_ptr(e.extension_name.as_ptr()) == n });
        if !supported(vk::KHR_SWAPCHAIN_NAME) { return Err("display GPU lacks VK_KHR_swapchain".into()); }
        let mut present_id = vk::PhysicalDevicePresentIdFeaturesKHR::default();
        let mut present_wait = vk::PhysicalDevicePresentWaitFeaturesKHR::default();
        if supported(vk::KHR_PRESENT_ID_NAME) && supported(vk::KHR_PRESENT_WAIT_NAME) {
            let mut query = vk::PhysicalDeviceFeatures2::default()
                .next_physical_device_present_id_features_khr(&mut present_id)
                .next_physical_device_present_wait_features_khr(&mut present_wait);
            unsafe { instance.get_physical_device_features2(physical, &mut query); }
        }
        let pacing = present_id.present_id != 0 && present_wait.present_wait != 0;
        present_id.p_next = std::ptr::null_mut();
        present_wait.p_next = std::ptr::null_mut();
        let sharing = <super::NativeImages as super::VkExternalImages>::device_extensions(&super::NativeImages::default());
        let mut wanted = vec![vk::KHR_SWAPCHAIN_NAME];
        if sharing.iter().all(|n| supported(n)) { wanted.extend(sharing); }
        if supported(vk::KHR_EXTERNAL_SEMAPHORE_FD_NAME) { wanted.push(vk::KHR_EXTERNAL_SEMAPHORE_FD_NAME); }
        if pacing { wanted.extend([vk::KHR_PRESENT_ID_NAME, vk::KHR_PRESENT_WAIT_NAME]); }
        let extensions = wanted.iter().map(|n| n.to_string_lossy().into_owned()).collect();
        let names: Vec<_> = wanted.iter().map(|n| n.as_ptr()).collect();
        let priorities = [1.0];
        let queue_info = [vk::DeviceQueueCreateInfo::default().queue_family_index(family as u32).queue_priorities(&priorities)];
        let features = vk::PhysicalDeviceFeatures::default();
        let mut create = vk::DeviceCreateInfo::default().queue_create_infos(&queue_info).enabled_extension_names(&names).enabled_features(&features);
        if pacing { create = create.next_physical_device_present_id_features_khr(&mut present_id)
            .next_physical_device_present_wait_features_khr(&mut present_wait); }
        let raw = unsafe { instance.create_device(physical, &create, None) }.map_err(error)?;
        let memory = unsafe { instance.get_physical_device_memory_properties(physical) };
        let formats = std::array::from_fn(|f| unsafe { instance.get_physical_device_format_properties(physical, super::resources::vk_format(f as u32).unwrap()) });
        let (pipeline_cache, pipeline_cache_file, pipeline_cache_cold) = open_pipeline_cache(&raw, &properties);
        Ok(Arc::new(Self { instance: instance.clone(), queue: unsafe { raw.get_device_queue(family as u32, 0) },
            raw, physical, queue_lock: Mutex::new(()), family: family as u32, properties, memory, features, formats,
            // a display peer only scans out: the GPU profiler times the rendering device
            timestamp_bits: queue.timestamp_valid_bits, calibrated: false, extensions, multiview: false, compute: false, fdm: false, msaa: 1, life: owner.life.clone(),
            #[cfg(target_os = "linux")]
            present_wait: pacing,
            #[cfg(target_os = "linux")]
            video_encode: None,
            pools: Default::default(), blocks: Default::default(), lost: AtomicBool::new(false), starved: AtomicBool::new(false), files_reported: AtomicBool::new(false), rebar_fallback_logged: AtomicBool::new(false), append_route_logged: AtomicBool::new(false), budget: Mutex::new(None),
            ycbcr: false, video_samplers: Mutex::new(Default::default()), unfiltered_samplers: Mutex::new(Default::default()), draw_samplers: Mutex::new(Default::default()),
            pipeline_cache, pipeline_cache_file, pipeline_cache_cold, pipelines_made: AtomicU32::new(0), pipeline_made_ns: AtomicU64::new(0) }))
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // Every in-flight submission and resource owns an Arc<Device>. The last one is gone; the
        // instance goes with the last device made on it (`life`).
        unsafe {
            for (_, v) in lock(&self.video_samplers).drain() {
                self.raw.destroy_sampler(v.sampler, None);
                if v.conversion != vk::SamplerYcbcrConversion::null() { self.raw.destroy_sampler_ycbcr_conversion(v.conversion, None); }
            }
            for (_, s) in lock(&self.unfiltered_samplers).drain() { self.raw.destroy_sampler(s, None); }
            for (_, s) in lock(&self.draw_samplers).drain() { self.raw.destroy_sampler(s, None); }
            if self.pipeline_cache != vk::PipelineCache::null() { self.raw.destroy_pipeline_cache(self.pipeline_cache, None); }
            lock(&self.blocks).release(self);
            self.raw.destroy_device(None);
        }
    }
}

/// The pipeline cache file of this device and driver, under the app's cache directory
/// (MAKEPAD_HAL_CACHE_DIR; Android: the app's cache dir, else TMPDIR; Apple: Library/Caches; else
/// XDG_CACHE_HOME, LOCALAPPDATA or ~/.cache). None: pipelines are not kept across runs.
fn pipeline_cache_file(properties: &vk::PhysicalDeviceProperties) -> Option<PathBuf> {
    // from the Activity's params, since Android 9 and older don't set TMPDIR
    #[cfg(target_os = "android")]
    let android = Some(crate::backend::android::AndroidBackend::params().cache_path).filter(|d| !d.is_empty());
    #[cfg(not(target_os = "android"))]
    let android: Option<String> = None;
    let dir = if let Some(d) = std::env::var_os("MAKEPAD_HAL_CACHE_DIR") { PathBuf::from(d) }
        else if cfg!(target_os = "android") { android.map(PathBuf::from).or_else(|| std::env::var_os("TMPDIR").map(PathBuf::from))? }
        else if let Some(d) = std::env::var_os("XDG_CACHE_HOME") { PathBuf::from(d) }
        else if let Some(d) = std::env::var_os("LOCALAPPDATA") { PathBuf::from(d) }
        else { PathBuf::from(std::env::var_os("HOME")?).join(".cache") };
    // outside Android, apps share the user's cache dir, so each app's file has its name in it: its
    // executable's, which under the JIT is the program's own, not the loader's that every app
    // runs (relax-api current_exe), so two apps at once each keep their own file
    let app = if cfg!(target_os = "android") { None }
        else { relax_api::env::current_exe().ok().and_then(|exe| Some(format!("{}-", exe.file_stem()?.to_string_lossy()))) };
    Some(dir.join("makepad-hal").join(format!("pipelines-{}{:x}-{:x}-{:x}.bin", app.unwrap_or_default(), properties.vendor_id, properties.device_id, properties.driver_version)))
}

/// Where a device's pipeline cache is kept between runs.
struct PipelineCacheFile {
    path: PathBuf,
    /// What the file starts with, naming the app build that saved it. The driver data's length
    /// and hash come next.
    header: Vec<u8>,
    /// The driver's cache size when it was opened or last saved. A save only writes past that,
    /// since a launch that found all its pipelines in the cache doesn't grow it.
    saved: AtomicUsize,
}

/// How big `cache` is right now, without copying its data out.
fn pipeline_cache_size(raw: &makepad_vulkan::Device, cache: vk::PipelineCache) -> usize {
    let Some(call) = raw.table.get_pipeline_cache_data else { return 0 };
    let mut size = 0;
    unsafe { call(raw.handle(), cache, &mut size, std::ptr::null_mut()) }.result().map_or(0, |_| size)
}

/// The device's pipeline cache, primed from its file when there is one. On a phone's GPU
/// an app's warm start spent seconds of its HAL thread in vkCreateGraphicsPipelines
/// (every variant compiled from SPIR-V, every launch) before this.
fn open_pipeline_cache(raw: &makepad_vulkan::Device, properties: &vk::PhysicalDeviceProperties) -> (vk::PipelineCache, Option<PipelineCacheFile>, bool) {
    // Persist only caches the device can identify and round-trip. Pipeline
    // creation also accepts a null cache on devices with no cache identity.
    if properties.pipeline_cache_uuid == [0; 16] || raw.table.create_pipeline_cache.is_none()
        || raw.table.destroy_pipeline_cache.is_none() || raw.table.get_pipeline_cache_data.is_none() {
        return (vk::PipelineCache::null(), None, false);
    }
    let path = pipeline_cache_file(properties);
    // we delete files no launch will read: temp files of saves that died midway, and this app's files
    // for other drivers of its GPU (or on Android, where the folder is the app's own, every other file)
    if let Some((dir, name)) = path.as_ref().and_then(|p| Some((p.parent()?, p.file_name()?.to_str()?))) {
        let app_gpu = name.rsplit_once('-').map_or(name, |(app_gpu, _)| app_gpu);
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let file = entry.file_name();
            let Some(file) = file.to_str().filter(|f| f.starts_with("pipelines-") && *f != name) else { continue };
            let stale = match file.strip_suffix(".tmp") {
                Some(tmp) => tmp.rsplit_once('.').and_then(|(_, n)| n.split_once('-')).is_some_and(|(pid, _)| !Path::new("/proc").join(pid).exists()),
                None => file.ends_with(".bin") && (cfg!(target_os = "android") || file.rsplit_once('-').is_some_and(|(other, _)| other == app_gpu)),
            };
            if stale {
                let _ = std::fs::remove_file(entry.path());
                if log_enabled() { eprintln!("[hal-vulkan] pipeline cache: deleted stale {file}"); }
            }
        }
    }
    // what changes with each new build of the app, so it starts a fresh cache: on Android the
    // package's version and last update time, elsewhere the executable's size and mtime
    #[cfg(target_os = "android")]
    let build = crate::backend::android::AndroidBackend::params().app_build;
    #[cfg(not(target_os = "android"))]
    let build = {
        // an AppImage runs from a new mount folder each launch, so there we key on the image file,
        // but only from inside it (APPDIR), since APPIMAGE leaks into the programs an AppImage starts
        let exe = std::env::current_exe().ok();
        let appimage = std::env::var_os("APPDIR").filter(|dir| exe.as_ref().is_some_and(|exe| exe.starts_with(dir)))
            .and_then(|_| std::env::var_os("APPIMAGE")).map(PathBuf::from);
        let meta = appimage.clone().or(exe).and_then(|f| f.metadata().ok());
        let mtime = meta.as_ref().and_then(|m| m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()).unwrap_or_default();
        format!("{} {} {}", appimage.unwrap_or_default().display(), meta.map_or(0, |m| m.len()), mtime.as_nanos())
    };
    let header = format!("makepad pipeline cache: {build}\0").into_bytes();
    let read = path.as_ref().and_then(|p| std::fs::read(p).ok()).unwrap_or_default();
    let data = read.strip_prefix(header.as_slice()).filter(|rest| rest.len() >= 16).map(|rest| rest.split_at(16))
        .filter(|(check, data)| check[..8] == (data.len() as u64).to_le_bytes() && check[8..] == fxhash::hash64(*data).to_le_bytes());
    let data = match data {
        Some((_, data)) => data,
        None => {
            // another build's file, or a damaged one, counts as no cache, so we drop it and this build saves its own
            if let Some(p) = path.as_ref().filter(|_| !read.is_empty()) {
                let _ = std::fs::remove_file(p);
                if log_enabled() { eprintln!("[hal-vulkan] pipeline cache: {} is from another build or damaged, dropped", p.display()); }
            }
            &[]
        }
    };
    let mut info = vk::PipelineCacheCreateInfo::default();
    if !data.is_empty() { info.initial_data_size = data.len(); info.p_initial_data = data.as_ptr() as *const std::ffi::c_void; }
    // the driver ignores data whose header names another device or cache UUID, and a header
    // alone has no pipelines in it
    let warm = data.len() > 32 && data[8..12] == properties.vendor_id.to_le_bytes()
        && data[12..16] == properties.device_id.to_le_bytes() && data[16..32] == properties.pipeline_cache_uuid;
    let made = unsafe { raw.create_pipeline_cache(&info, None) }.map(|cache| (cache, !warm))
        .or_else(|_| unsafe { raw.create_pipeline_cache(&vk::PipelineCacheCreateInfo::default(), None) }.map(|cache| (cache, true)));
    match made {
        Ok((cache, cold)) => {
            // without a file nothing is kept for the next launch, so no launch counts as cold
            let cold = cold && path.is_some();
            if log_enabled() { eprintln!("[hal-vulkan] pipeline cache: {} bytes from {} (cold: {cold})", data.len(), path.as_ref().map_or("nowhere".into(), |p| p.display().to_string())); }
            (cache, path.map(|path| PipelineCacheFile { path, header, saved: AtomicUsize::new(pipeline_cache_size(raw, cache)) }), cold)
        }
        Err(e) => { eprintln!("[hal-vulkan] pipeline cache: {e:?}; pipelines are compiled every run"); (vk::PipelineCache::null(), None, false) }
    }
}

impl Device {
    /// Writes the pipeline cache when pipelines were made since it was last saved and the cache
    /// grew (the file is replaced whole, through a rename). Called from the compile worker and at exit.
    pub fn save_pipeline_cache(&self) {
        if self.pipeline_cache == vk::PipelineCache::null() { return; }
        let Some(file) = &self.pipeline_cache_file else { return };
        if self.pipelines_made.swap(0, Ordering::AcqRel) == 0 { return; }
        let size = pipeline_cache_size(&self.raw, self.pipeline_cache);
        if size <= file.saved.load(Ordering::Relaxed) {
            if log_enabled() { eprintln!("[hal-vulkan] pipeline cache didn't grow ({size} bytes), not saved"); }
            return;
        }
        let data = match unsafe { self.raw.get_pipeline_cache_data(self.pipeline_cache) } {
            Ok(d) => d,
            Err(e) => { eprintln!("[hal-vulkan] pipeline cache data: {e:?}"); return; }
        };
        // each save writes its own temp file, so two saves at once (ours at exit, or another
        // instance of the app's) can't publish a mix of both. No sync before the rename: a file a
        // crash cut short fails its length and hash at the next open and counts as no cache, while
        // a sync waits for the filesystem's other pending writes (on a test box running three apps
        // it held a compile thread 12.6 s, and an exit waits for this save too).
        static SAVES: AtomicU32 = AtomicU32::new(0);
        let tmp = file.path.with_extension(format!("{}-{}.tmp", std::process::id(), SAVES.fetch_add(1, Ordering::Relaxed)));
        let at = std::time::Instant::now();
        // the write is disk time, not CPU: the thread's CPU token goes back to the budget meanwhile,
        // so the work queued behind it runs (a compile thread's slot held through a disk wait left a
        // budget of a few cores no room for any Background job)
        let lent = makepad_cpu_budget::lend();
        let written = file.path.parent().map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|_| std::fs::File::create(&tmp))
            .and_then(|mut f| {
                f.write_all(&file.header)?;
                f.write_all(&(data.len() as u64).to_le_bytes())?;
                f.write_all(&fxhash::hash64(&data[..]).to_le_bytes())?;
                f.write_all(&data)
            })
            .and_then(|_| std::fs::rename(&tmp, &file.path));
        if lent { makepad_cpu_budget::take_back(); }
        match written {
            Ok(()) => {
                file.saved.store(data.len(), Ordering::Relaxed);
                if log_enabled() { eprintln!("[hal-vulkan] pipeline cache saved: {} bytes in {:.1} ms", data.len(), at.elapsed().as_secs_f64() * 1e3); }
            }
            Err(e) => { let _ = std::fs::remove_file(&tmp); eprintln!("[hal-vulkan] pipeline cache {}: {e}", file.path.display()) }
        }
    }
}

type Job = Box<dyn FnOnce() + Send>;
/// A job the worker runs at a time, on its own thread. `true` = the worker is closing: the job
/// runs now, early, and must not schedule again.
pub(super) type LaterJob = Box<dyn FnOnce(bool) + Send>;
/// The worker's timed jobs. Only jobs running on that worker add to it (no wakeup needed: the
/// worker reads the earliest time after every round).
pub(super) type Later = Arc<Mutex<Vec<(std::time::Instant, LaterJob)>>>;

/// The bounded channel carries wakeups only. Work spills into an owned FIFO and is never
/// discarded on saturation. No driver call or job runs while the FIFO lock is held.
pub(crate) struct Worker {
    jobs: Arc<Mutex<VecDeque<Job>>>,
    later: Later,
    /// the wakeup sender: `None` once the worker was let go (`Drop`) or stopped (`stop`)
    tx: Mutex<Option<SyncSender<()>>>,
    /// joined by `stop` (the end of the process); a dropped worker runs out on its own
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Worker {
    pub fn new(name: &str) -> Result<Self, String> {
        let jobs = Arc::new(Mutex::new(VecDeque::<Job>::new()));
        let work = jobs.clone();
        let later: Later = Arc::new(Mutex::new(Vec::new()));
        let timed = later.clone();
        let (tx, rx) = sync_channel(1);
        let thread = std::thread::Builder::new().name(name.into()).spawn(move || {
            loop {
                let next = lock(&timed).iter().map(|(at, _)| *at).min();
                let alive = match next {
                    None => rx.recv().is_ok(),
                    Some(at) => !matches!(rx.recv_timeout(at.saturating_duration_since(std::time::Instant::now())), Err(RecvTimeoutError::Disconnected)),
                };
                let ready = std::mem::take(&mut *lock(&work));
                for job in ready { job(); }
                let now = std::time::Instant::now();
                let due: Vec<LaterJob> = {
                    let mut list = lock(&timed);
                    let mut due = Vec::new();
                    let mut i = 0;
                    while i < list.len() {
                        if !alive || list[i].0 <= now { due.push(list.swap_remove(i).1); } else { i += 1; }
                    }
                    due
                };
                for job in due { job(!alive); }
                if !alive { break; }
            }
        }).map_err(|e| e.to_string())?;
        Ok(Self { jobs, later, tx: Mutex::new(Some(tx)), thread: Mutex::new(Some(thread)) })
    }

    /// The timed-job list, for jobs of this worker that continue later on it.
    pub fn later(&self) -> Later { self.later.clone() }

    /// Queues `job`. On a stopped worker (the process is ending, `stop`) the job is abandoned:
    /// dropped here, never run.
    pub fn push(&self, job: impl FnOnce() + Send + 'static) {
        let tx = lock(&self.tx);
        let Some(wake) = tx.as_ref() else {
            drop(tx);
            drop(job);
            return;
        };
        lock(&self.jobs).push_back(Box::new(job));
        match wake.try_send(()) {
            Ok(()) | Err(TrySendError::Full(())) => {} // an existing wake drains the FIFO
            Err(TrySendError::Disconnected(())) => panic!("Vulkan driver worker stopped"),
        }
    }

    /// Waits (up to `limit`) until the worker ran every job pushed before this call.
    pub fn settle(&self, limit: std::time::Duration) -> bool {
        let (done, wait) = std::sync::mpsc::sync_channel(1);
        self.push(move || { let _ = done.send(()); });
        wait.recv_timeout(limit).is_ok()
    }

    /// The end of the process (`Vulkan::before_exit`): the worker runs every job queued so far,
    /// its timed jobs early (closing), and its thread ends; this returns once it has. Jobs pushed
    /// afterwards are abandoned (`push`). Never on the worker's own thread.
    pub fn stop(&self) {
        lock(&self.tx).take();
        let thread = lock(&self.thread).take();
        if let Some(thread) = thread {
            debug_assert!(thread.thread().id() != std::thread::current().id(), "a Vulkan worker cannot stop itself");
            if thread.join().is_err() { eprintln!("[hal-vulkan] a driver worker panicked"); }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        lock(&self.tx).take();
        // The worker drains the FIFO and exits. Jobs retain their device/resources; dropping
        // the HAL on a UI thread must not join a thread that can be waiting for a GPU fence
        // (only the end of the process joins it: `stop`).
    }
}

/// A pipeline compile's place in the queue (`Compilers`): lower goes first.
pub(crate) mod compile_rank {
    /// a submitted frame or compute pass waits for it
    pub const WAITED: u8 = 0;
    /// a draw program: the first frame is held until every one is ready
    pub const DRAW: u8 = 1;
    /// a compute kernel: the platform makes it for the first pass that dispatches it and holds
    /// that pass until it is ready, so the pass never reaches `compute_ready` to lower this
    pub const KERNEL: u8 = 2;
    /// the pipeline cache written to its file (`Device::save_pipeline_cache`): nothing waits for
    /// it, so it runs after every compile
    pub const SAVE: u8 = 3;
}

/// The pipeline compiles, on up to `Compilers::threads` threads sharing one queue: Vulkan
/// creates pipelines on any thread at once, and the driver compiles on the calling thread
/// (NVIDIA with a cold shader cache: a large app's cold first frame waited 19.8 s for 183 pipelines on
/// one thread, 7.7 s on eight). Each job carries its rank (`compile_rank`), which a waiting frame lowers
/// (`Compilers::waited`); a free thread takes the lowest-ranked job, the oldest first. A job runs
/// inside the process CPU budget, so compiles and the JIT do not oversubscribe the cores, and in
/// its interactive class: something waits for every compile (a frame for its draw programs, a
/// held pass for its kernel), and none is made ahead of need. A thread takes its slot of the budget
/// before it takes a job: one waiting for the CPU holds no job, so when a slot frees, the job a
/// frame waits for is the one that runs, whatever was queued before it.
pub(crate) struct Compilers {
    shared: Arc<CompileShared>,
    threads: Mutex<Vec<std::thread::JoinHandle<()>>>,
}

struct CompileShared {
    budget: CompileBudget,
    queue: Mutex<CompileQueue>,
    /// a job was queued, or the pool closed
    work: std::sync::Condvar,
    /// a job ended (`settle`)
    ended: std::sync::Condvar,
}

/// The CPU budget a compile pool admits its jobs through.
enum CompileBudget {
    /// the process's: a device's compiles share the cores with the app's other work and the JIT
    Process,
    /// one of its own (a pool under test, sized for its test)
    #[cfg(test)]
    Own(Arc<tests::Slots>),
}

impl CompileBudget {
    fn cores(&self) -> usize {
        match self {
            Self::Process => makepad_cpu_budget::cores() as usize,
            #[cfg(test)]
            Self::Own(slots) => slots.cores,
        }
    }

    fn admit(&self) -> u32 {
        match self {
            Self::Process => makepad_cpu_budget::admit(makepad_cpu_budget::INTERACTIVE, makepad_cpu_budget::HAL, "pipeline compile"),
            #[cfg(test)]
            Self::Own(slots) => slots.admit(),
        }
    }

    fn release(&self, permit: u32) {
        match self {
            Self::Process => makepad_cpu_budget::release(permit),
            #[cfg(test)]
            Self::Own(slots) => slots.release(),
        }
    }
}

#[derive(Default)]
struct CompileQueue {
    jobs: VecDeque<(Arc<std::sync::atomic::AtomicU8>, Job)>,
    /// threads started, and those waiting for a job
    started: usize,
    idle: usize,
    running: usize,
    /// `stop` or `Drop`: the queued jobs run, then the threads end; later pushes are dropped
    closed: bool,
}

impl Compilers {
    pub fn new() -> Self {
        Self::with_budget(CompileBudget::Process)
    }

    fn with_budget(budget: CompileBudget) -> Self {
        Self { shared: Arc::new(CompileShared { budget, queue: Mutex::new(CompileQueue::default()), work: std::sync::Condvar::new(), ended: std::sync::Condvar::new() }),
            threads: Mutex::new(Vec::new()) }
    }

    /// Half the budget's cores, 2 to 8, and never more than it has: a thread the budget cannot
    /// admit would only wait. The budget's, not the machine's: a run granted part of the box
    /// (`MAKEPAD_CPU_CORES`) started eight threads for a budget of two.
    fn threads(&self) -> usize {
        let cores = self.shared.budget.cores().max(1);
        (cores / 2).clamp(2, 8).min(cores)
    }

    /// A rank a job is queued with and its waiters lower (`waited`).
    pub fn rank(rank: u8) -> Arc<std::sync::atomic::AtomicU8> {
        Arc::new(std::sync::atomic::AtomicU8::new(rank))
    }

    /// A frame or pass waits for the job queued with `rank`: it goes before every job not waited for.
    pub fn waited(rank: &std::sync::atomic::AtomicU8) {
        rank.fetch_min(compile_rank::WAITED, Ordering::Relaxed);
    }

    /// Queues `job` at `rank`; a thread is started for it when none is free (up to `threads()`).
    pub fn push(&self, rank: Arc<std::sync::atomic::AtomicU8>, job: impl FnOnce() + Send + 'static) {
        let mut q = lock(&self.shared.queue);
        if q.closed { return; }
        q.jobs.push_back((rank, Box::new(job)));
        // an idle thread takes one queued job: woken, it counts as idle until it takes it, so
        // the jobs queued past the idle threads are the ones without a thread
        if q.jobs.len() > q.idle && q.started < self.threads() {
            q.started += 1;
            let n = q.started;
            let shared = self.shared.clone();
            match std::thread::Builder::new().name(format!("makepad-vulkan-compile-{n}")).spawn(move || Self::run(&shared)) {
                Ok(t) => lock(&self.threads).push(t),
                Err(e) => { q.started -= 1; eprintln!("[hal-vulkan] compile thread: {e}"); }
            }
        } else {
            self.shared.work.notify_one();
        }
    }

    fn run(shared: &CompileShared) {
        let mut q = lock(&shared.queue);
        loop {
            if q.jobs.is_empty() {
                if q.closed { return; }
                q.idle += 1;
                q = shared.work.wait(q).unwrap_or_else(|e| e.into_inner());
                q.idle -= 1;
                continue;
            }
            // a job is queued: the slot first, then the job, the best one when it can run (an idle
            // thread holds no slot; one admitted to an emptied queue gives it back at once)
            drop(q);
            let permit = shared.budget.admit();
            q = lock(&shared.queue);
            let at = q.jobs.iter().enumerate().min_by_key(|(_, (r, _))| r.load(Ordering::Relaxed)).map(|(i, _)| i);
            let Some((_, job)) = at.and_then(|i| q.jobs.remove(i)) else {
                // another thread took the last one meanwhile
                shared.budget.release(permit);
                continue;
            };
            q.running += 1;
            drop(q);
            job();
            shared.budget.release(permit);
            q = lock(&shared.queue);
            q.running -= 1;
            shared.ended.notify_all();
        }
    }

    /// Waits (up to `limit`) until every job pushed before this call ran.
    pub fn settle(&self, limit: std::time::Duration) -> bool {
        let end = std::time::Instant::now() + limit;
        let mut q = lock(&self.shared.queue);
        while !q.jobs.is_empty() || q.running > 0 {
            let left = end.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() { return false; }
            q = self.shared.ended.wait_timeout(q, left).unwrap_or_else(|e| e.into_inner()).0;
        }
        true
    }

    /// The end of the process (`Vulkan::before_exit`): the queued jobs run, the threads end, and
    /// this returns once they have. Jobs pushed afterwards are dropped. Never on a compile thread.
    pub fn stop(&self) {
        lock(&self.shared.queue).closed = true;
        self.shared.work.notify_all();
        for t in std::mem::take(&mut *lock(&self.threads)) {
            debug_assert!(t.thread().id() != std::thread::current().id(), "a Vulkan compile thread cannot stop the pool");
            if t.join().is_err() { eprintln!("[hal-vulkan] a compile thread panicked"); }
        }
    }
}

impl Drop for Compilers {
    fn drop(&mut self) {
        // the threads run the queued jobs and end on their own (only the end of the process
        // joins them: `stop`)
        lock(&self.shared.queue).closed = true;
        self.shared.work.notify_all();
    }
}

/// The Vulkan loader. makepad-vulkan opens it once per process and never closes it (ICDs register
/// process-exit and thread-exit handlers that must not outlive their library).
fn loader() -> Result<Entry, String> { unsafe { Entry::load() } }

/// The vendor and device ids and driver version of the Vulkan 1.1 GPU a backend would open, read
/// from an instance that's dropped right away, without making a device.
#[cfg(target_os = "android")]
pub fn first_gpu_driver() -> Option<[u32; 3]> {
    let entry = loader().ok()?;
    let app = vk::ApplicationInfo::default().application_name(c"Makepad HAL").api_version(vk::API_VERSION_1_1);
    let instance = unsafe { entry.create_instance(&vk::InstanceCreateInfo::default().application_info(&app), None) }.ok()?;
    let life = InstanceLife(instance.clone(), None);
    let mut gpus: Vec<_> = unsafe { instance.enumerate_physical_devices() }.ok()?.into_iter()
        .map(|p| unsafe { instance.get_physical_device_properties(p) })
        .filter(|p| p.api_version >= vk::API_VERSION_1_1).collect();
    drop(life);
    gpus.sort_by_key(|p| match p.device_type { vk::PhysicalDeviceType::DISCRETE_GPU => 0, vk::PhysicalDeviceType::INTEGRATED_GPU => 1, _ => 2 });
    gpus.first().map(|p| [p.vendor_id, p.device_id, p.driver_version])
}

#[cfg(test)]
mod tests {
    use super::{vk, Device, Worker};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// A device draws and presents with one queue family, the one a display server is asked about.
    #[test]
    fn the_graphics_queue_is_the_first_family_with_graphics_and_a_queue() {
        let family = |flags, count| vk::QueueFamilyProperties::default().queue_flags(flags).queue_count(count);
        let queues = [
            family(vk::QueueFlags::COMPUTE, 4),
            family(vk::QueueFlags::GRAPHICS, 0),
            family(vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE, 2),
            family(vk::QueueFlags::GRAPHICS, 1),
        ];
        assert_eq!(Device::graphics_queue(&queues).map(|(family, queue)| (family, queue.queue_count)), Some((2, 2)));
        assert!(Device::graphics_queue(&queues[..2]).is_none());
    }

    /// The end of the process stops a driver worker: every job queued before `stop` ran, its
    /// timed jobs ran early (closing), its thread is gone when `stop` returns, and a job pushed
    /// afterwards is abandoned (dropped, never run, no panic).
    #[test]
    fn stop_runs_the_queued_jobs_and_joins_the_thread() {
        let worker = Worker::new("makepad-vulkan-test").expect("worker");
        let ran = Arc::new(AtomicUsize::new(0));
        let closing = Arc::new(AtomicUsize::new(0));
        let thread_name = Arc::new(std::sync::Mutex::new(None));
        {
            let (later, closing, name) = (worker.later(), closing.clone(), thread_name.clone());
            worker.push(move || {
                *name.lock().unwrap() = std::thread::current().name().map(str::to_owned);
                // a retry far in the future: only the stop runs it, as closing
                later.lock().unwrap().push((std::time::Instant::now() + std::time::Duration::from_secs(3600), Box::new(move |c: bool| {
                    if c { closing.fetch_add(1, Ordering::SeqCst); }
                })));
            });
        }
        for _ in 0..100 {
            let ran = ran.clone();
            worker.push(move || { ran.fetch_add(1, Ordering::SeqCst); });
        }
        worker.stop();
        assert_eq!(ran.load(Ordering::SeqCst), 100, "every queued job ran before stop returned");
        assert_eq!(closing.load(Ordering::SeqCst), 1, "the timed job ran early, closing");
        assert_eq!(thread_name.lock().unwrap().as_deref(), Some("makepad-vulkan-test"));
        assert!(super::lock(&worker.thread).is_none(), "the thread was joined");
        let late = ran.clone();
        worker.push(move || { late.fetch_add(1, Ordering::SeqCst); });
        assert_eq!(ran.load(Ordering::SeqCst), 100, "a job after stop never runs");
        assert_eq!(Arc::strong_count(&ran), 1, "the abandoned job was dropped");
        // stopping again (a second before_exit) is a no-op
        worker.stop();
    }

    /// The compile threads run at once (a pipeline each), and a free thread takes the job a
    /// frame waits for first, then the draw programs, then the kernels made ahead.
    #[test]
    fn compiles_run_at_once_waited_first() {
        use super::{compile_rank, CompileBudget, Compilers};
        use std::sync::mpsc::{channel, sync_channel};
        // a budget of its own: the other tests of the process hold slots of its budget
        let pool = Compilers::with_budget(CompileBudget::Own(Slots::new(8)));
        let n = pool.threads();
        let (started_tx, started) = channel();
        let gates: Vec<_> = (0..n).map(|_| {
            let (gate, wait) = sync_channel::<()>(0);
            let started = started_tx.clone();
            pool.push(Compilers::rank(compile_rank::DRAW), move || { started.send(()).unwrap(); let _ = wait.recv(); });
            gate
        }).collect();
        for _ in 0..n {
            started.recv_timeout(std::time::Duration::from_secs(10)).expect("every compile thread runs at once");
        }
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let push = |name: &'static str, rank: u8| {
            let (order, rank) = (order.clone(), Compilers::rank(rank));
            pool.push(rank.clone(), move || order.lock().unwrap().push(name));
            rank
        };
        push("kernel", compile_rank::KERNEL);
        push("draw", compile_rank::DRAW);
        Compilers::waited(&push("waited", compile_rank::KERNEL));
        // one thread free: it takes the three in rank order (the others are held until it did)
        gates[0].send(()).unwrap();
        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while order.lock().unwrap().len() < 3 && std::time::Instant::now() < end { std::thread::yield_now(); }
        for gate in &gates[1..] { gate.send(()).unwrap(); }
        assert!(pool.settle(std::time::Duration::from_secs(10)), "the queue ran out");
        assert_eq!(*order.lock().unwrap(), ["waited", "draw", "kernel"]);
        pool.stop();
        assert!(super::lock(&pool.threads).is_empty(), "the threads were joined");
    }

    /// Compiles pushed together while a thread idles run side by side: the woken thread takes
    /// one, and the others each get a thread of their own instead of queueing behind it.
    #[test]
    fn pushes_past_an_idle_thread_start_threads() {
        use super::{compile_rank, CompileBudget, Compilers};
        use std::sync::mpsc::{channel, sync_channel};
        let pool = Compilers::with_budget(CompileBudget::Own(Slots::new(4)));
        pool.push(Compilers::rank(compile_rank::KERNEL), || {});
        assert!(pool.settle(std::time::Duration::from_secs(10)), "the first job ran");
        assert_eq!(super::lock(&pool.shared.queue).idle, 1, "its thread idles");
        let (started_tx, started) = channel();
        let gates: Vec<_> = (0..2).map(|_| {
            let (gate, wait) = sync_channel::<()>(0);
            let started = started_tx.clone();
            pool.push(Compilers::rank(compile_rank::KERNEL), move || { started.send(()).unwrap(); let _ = wait.recv(); });
            gate
        }).collect();
        for _ in 0..2 {
            started.recv_timeout(std::time::Duration::from_secs(10)).expect("both compiles run at once");
        }
        drop(gates);
        pool.stop();
    }

    /// A pool has as many threads as its budget admits, and a thread takes its slot before it
    /// takes a job: while the app's other work holds every slot of a 2-core budget, both threads
    /// wait holding no job, and when slots free the job a frame waits for runs first.
    #[test]
    fn a_compile_takes_its_cpu_slot_before_its_job() {
        use super::{compile_rank, CompileBudget, Compilers};
        let budget = Slots::new(2);
        let pool = Compilers::with_budget(CompileBudget::Own(budget.clone()));
        assert_eq!(pool.threads(), 2, "as many threads as the budget's cores");
        // the app's other work holds both slots
        for _ in 0..2 { budget.admit(); }
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let push = |name: &'static str, rank: u8| {
            let (order, rank) = (order.clone(), Compilers::rank(rank));
            pool.push(rank.clone(), move || order.lock().unwrap().push(name));
            rank
        };
        push("kernel", compile_rank::KERNEL);
        push("draw", compile_rank::DRAW);
        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while budget.waiting() < 2 && std::time::Instant::now() < end { std::thread::yield_now(); }
        assert_eq!(budget.waiting(), 2, "both threads wait for a slot");
        assert_eq!(super::lock(&pool.shared.queue).started, 2, "no thread past the budget's cores");
        assert_eq!(super::lock(&pool.shared.queue).jobs.len(), 2, "a thread waiting for a slot holds no job");
        Compilers::waited(&push("waited", compile_rank::KERNEL));
        // one slot frees: the three run on it one by one, in rank order
        budget.release();
        while order.lock().unwrap().len() < 3 && std::time::Instant::now() < end { std::thread::yield_now(); }
        assert_eq!(*order.lock().unwrap(), ["waited", "draw", "kernel"]);
        budget.release();
        assert!(pool.settle(std::time::Duration::from_secs(10)), "the queue ran out");
        // an idle thread holds no slot: the app's other work has every core while nothing compiles
        while super::lock(&pool.shared.queue).idle < 2 && std::time::Instant::now() < end { std::thread::yield_now(); }
        assert_eq!(super::lock(&pool.shared.queue).idle, 2, "both threads idle");
        assert_eq!(budget.held(), 0, "with no job queued the pool holds no slot");
        pool.stop();
    }

    /// A CPU budget of a test's own, `cores` slots: the pool admits through it as through the
    /// process budget (a slot before a job, given back when the job ends), and the slots the
    /// process's other tests hold cannot starve it. Not a second `makepad_cpu_budget` budget: under
    /// Relax that crate runs in the loader, where JIT-compiled code reaches only its ops (the
    /// process budget's own rules are its tests).
    pub(super) struct Slots {
        pub(super) cores: usize,
        /// held, waiting
        state: std::sync::Mutex<[usize; 2]>,
        freed: std::sync::Condvar,
    }

    impl Slots {
        pub(super) fn new(cores: usize) -> Arc<Self> {
            Arc::new(Self { cores, state: Default::default(), freed: Default::default() })
        }

        /// Waits for a slot (counted as waiting meanwhile).
        pub(super) fn admit(&self) -> u32 {
            let mut s = self.state.lock().unwrap();
            s[1] += 1;
            while s[0] == self.cores { s = self.freed.wait(s).unwrap(); }
            s[1] -= 1;
            s[0] += 1;
            0
        }

        pub(super) fn release(&self) {
            self.state.lock().unwrap()[0] -= 1;
            self.freed.notify_all();
        }

        fn held(&self) -> usize { self.state.lock().unwrap()[0] }

        fn waiting(&self) -> usize { self.state.lock().unwrap()[1] }
    }
}
