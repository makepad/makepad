//! What this machine can hold and move per frame, as budgets for the subsystems that size their
//! caches, queues and worker counts to it.
//!
//! [`HardwareCaps`] is what the platform measured: physical memory, the GPU's working set and
//! kind, the cores. [`HardwareBudgets::from_caps`] turns those caps into budgets. It is a pure
//! function: monotonic in memory and cores, saturating, never zero, the same on every platform.
//! Read the budgets with [`crate::Cx::hardware_budgets`] (this context's GPU) or
//! [`hardware_budgets_current`] (from any thread, lock-free). Both are a few atomic loads and
//! some arithmetic, cheap enough to ask every frame.
//!
//! Until the GPU reports its working set, the GPU budgets are the long-standing fixed ones (a
//! 64 MiB texture cache, 8 MiB of uploads a frame): they shrink on a small machine and grow
//! only on a device that measured it can take more. A unified-memory GPU with the CPU's
//! bandwidth uploads the most per frame; a GPU behind a bus, a phone, a virtual GPU or a
//! software rasterizer less.
#![forbid(unsafe_code)]

use crate::gpu_admission::GpuBudget;
use crate::gpu_info::{GpuDeviceKind, GpuInfo};
use std::sync::atomic::{AtomicU64, Ordering};

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

/// The GPU memory assumed while the device has not reported its own: the fixed budgets used
/// before budgets followed the hardware correspond to it.
const UNMEASURED_GPU_BYTES: u64 = 2 * GIB;

/// The host memory assumed while the OS does not report it, per class: what the fixed host
/// budgets (media buffers, retained snapshots) were sized for.
const UNMEASURED_DESKTOP_RAM_BYTES: u64 = 8 * GIB;
const UNMEASURED_SMALL_RAM_BYTES: u64 = 2 * GIB;

/// The most memory a desktop build is still a constrained machine with: a single-board computer
/// or a thin client, without room for the desktop budgets' floors.
const CONSTRAINED_RAM_BYTES: u64 = 4 * GIB;

/// The kind of machine a build runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlatformClass {
    Desktop,
    /// A phone, tablet or headset: the OS reclaims a foreground app well before memory is full.
    Mobile,
    /// WebAssembly: memory is the module's heap, the machine's size is not reported.
    Web,
    Embedded,
}

impl PlatformClass {
    /// The class this build runs as.
    pub const fn current() -> Self {
        if cfg!(target_arch = "wasm32") {
            Self::Web
        } else if cfg!(any(target_os = "ios", target_os = "tvos", target_os = "android")) {
            Self::Mobile
        } else {
            Self::Desktop
        }
    }
}

/// What the platform measured of the machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HardwareCaps {
    pub platform: PlatformClass,
    /// 0 if unknown.
    pub physical_memory_bytes: u64,
    /// The memory the GPU works in (`gpu_info::gpu_working_set_bytes`); 0 if unknown.
    pub gpu_working_set_bytes: u64,
    /// The largest single GPU buffer; 0 if unknown.
    pub max_gpu_buffer_bytes: u64,
    /// The longest texture side; 0 if unknown.
    pub max_texture_size: usize,
    pub gpu_device_kind: GpuDeviceKind,
    /// A unified-memory GPU with the CPU's bandwidth ([`GpuInfo::unified_high_bandwidth`]).
    pub high_bandwidth_unified_gpu: bool,
    /// At least 1.
    pub cpu_cores: usize,
}

impl HardwareCaps {
    /// Nothing measured on a machine of `platform`'s class, with one core.
    pub const fn unknown(platform: PlatformClass) -> Self {
        Self {
            platform,
            physical_memory_bytes: 0,
            gpu_working_set_bytes: 0,
            max_gpu_buffer_bytes: 0,
            max_texture_size: 0,
            gpu_device_kind: GpuDeviceKind::Unknown,
            high_bandwidth_unified_gpu: false,
            cpu_cores: 1,
        }
    }

    /// This machine as measured so far: the GPU from `gpu` (a Cx's) or, without one, as the
    /// backend last published it.
    pub fn probe_current(gpu: Option<&GpuInfo>) -> Self {
        let (gpu_device_kind, high_bandwidth_unified_gpu, max_texture_size) = match gpu {
            Some(gpu) => (gpu.device_kind, gpu.unified_high_bandwidth(), gpu.max_texture_size),
            None => (crate::gpu_info::gpu_device_kind(), crate::gpu_info::gpu_unified_high_bandwidth(), 0),
        };
        Self {
            platform: PlatformClass::current(),
            physical_memory_bytes: physical_memory_bytes(),
            gpu_working_set_bytes: crate::gpu_info::gpu_working_set_bytes(),
            max_gpu_buffer_bytes: crate::gpu_info::max_gpu_buffer_bytes(),
            max_texture_size,
            gpu_device_kind,
            high_bandwidth_unified_gpu,
            cpu_cores: crate::thread::available_parallelism().get(),
        }
    }
}

/// `system_info::physical_memory_bytes`, asked of the OS once (a file read on Linux), so that
/// budgets can be read every frame.
fn physical_memory_bytes() -> u64 {
    static PHYSICAL_MEMORY_BYTES: AtomicU64 = AtomicU64::new(u64::MAX);
    match PHYSICAL_MEMORY_BYTES.load(Ordering::Relaxed) {
        u64::MAX => {
            let bytes = crate::system_info::physical_memory_bytes().unwrap_or(0).min(u64::MAX - 1);
            PHYSICAL_MEMORY_BYTES.store(bytes, Ordering::Relaxed);
            bytes
        }
        bytes => bytes,
    }
}

/// The budgets of one machine, from [`HardwareBudgets::from_caps`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HardwareBudgets {
    /// GPU admission ledger limits (device, per-document, per-submission bytes and draws).
    pub gpu_device_bytes: u64,
    pub gpu_document_bytes: u64,
    pub gpu_submission_bytes: u64,
    pub gpu_submission_draws: u64,

    /// Texture / decoded-image upload throughput per frame (bytes): high on a unified-memory
    /// GPU with the CPU's bandwidth, moderate across a bus, low on phones and software GPUs.
    pub texture_upload_bytes_per_frame: usize,
    /// Resident GPU texture/image cache (bytes).
    pub texture_cache_bytes: usize,
    /// Encoded image bytes kept in host RAM to decode evicted pictures again (bytes).
    pub compressed_image_cache_bytes: usize,
    /// Decoded pixels waiting for their upload (bytes): at least two frames' uploads, so the
    /// decoders keep the upload budget fed.
    pub decoded_staging_bytes: usize,

    /// Offscreen render targets one frame's compositing may hold (bytes), and its passes.
    pub offscreen_surface_bytes: usize,
    pub offscreen_pass_budget: usize,

    /// Streaming media buffers, all streams together (host RAM, bytes): a thirty-second of RAM
    /// within 256-512 MiB on a desktop, a sixty-fourth within 32-64 MiB elsewhere.
    pub media_buffer_bytes: usize,
    /// Retained snapshots of views no longer shown (host RAM bytes, count): 64 MiB and six on an
    /// 8 GB desktop, more with more RAM; two to four on a phone.
    pub retained_snapshot_bytes: usize,
    pub retained_snapshot_count: usize,
    /// Caches in host RAM of what can be read or computed again, all together (bytes): 128 MiB on
    /// a desktop, a sixty-fourth of RAM within 32-64 MiB on a phone or a constrained machine.
    pub rebuildable_cache_bytes: usize,

    /// Worker concurrency for decoding, encoding and I/O.
    pub decode_concurrency: usize,
    pub encode_concurrency: usize,
    pub io_concurrency: usize,
}

fn to_usize(bytes: u64) -> usize {
    usize::try_from(bytes).unwrap_or(usize::MAX)
}

impl HardwareBudgets {
    pub fn from_caps(caps: &HardwareCaps) -> Self {
        let desktop = caps.platform == PlatformClass::Desktop;
        let ram = caps.physical_memory_bytes;
        // A desktop build on a small machine gets a phone's budgets, whatever its OS. Only a GPU
        // with memory of its own keeps to that memory instead of a share of RAM.
        let constrained = desktop && ram != 0 && ram <= CONSTRAINED_RAM_BYTES;
        let small = !desktop || constrained;
        let own_memory = constrained && caps.gpu_device_kind == GpuDeviceKind::Discrete;
        let software = matches!(caps.gpu_device_kind, GpuDeviceKind::Software | GpuDeviceKind::Virtual);
        let unified = caps.high_bandwidth_unified_gpu && !software;
        let working_set = caps.gpu_working_set_bytes;
        // The share of RAM a GPU sharing it may fill: half on a desktop, a quarter where the
        // OS reclaims a foreground app long before RAM is full.
        let ram_share = if small { ram / 4 } else { ram / 2 };
        // The memory GPU-resident budgets size against.
        let gpu_memory = match (working_set, ram) {
            (0, 0) => UNMEASURED_GPU_BYTES,
            (0, _) => ram_share.min(UNMEASURED_GPU_BYTES),
            (working_set, ram) if small && ram != 0 && !own_memory => working_set.min(ram_share),
            (working_set, _) => working_set,
        };

        let texture_cache_max = if software { 64 * MIB } else if small { 128 * MIB } else { 512 * MIB };
        let texture_cache = (gpu_memory / 32).clamp(32 * MIB, texture_cache_max);
        let upload = if software {
            (gpu_memory / 512).clamp(4 * MIB, 8 * MIB)
        } else {
            let max = if small { 16 * MIB } else if unified { 128 * MIB } else { 48 * MIB };
            (gpu_memory / if unified { 128 } else { 256 }).clamp(8 * MIB, max)
        };
        let offscreen_max = if software { 128 * MIB } else if small { 256 * MIB } else { 2 * GIB };
        let offscreen = (gpu_memory / 8).clamp(64 * MIB, offscreen_max);

        let host_ram = match ram {
            0 if small => UNMEASURED_SMALL_RAM_BYTES,
            0 => UNMEASURED_DESKTOP_RAM_BYTES,
            ram => ram,
        };
        let (media, snapshot_bytes, snapshot_count) = if small {
            let snapshots = if constrained { host_ram / 128 } else { host_ram / 64 };
            ((host_ram / 64).clamp(32 * MIB, 64 * MIB), snapshots.clamp(32 * MIB, 64 * MIB), (host_ram / GIB).clamp(2, 4))
        } else {
            ((host_ram / 32).clamp(256 * MIB, 512 * MIB), (host_ram / 256).clamp(64 * MIB, 512 * MIB), (host_ram / (4 * GIB)).clamp(6, 8))
        };

        let rebuildable_cache = if small { (host_ram / 64).clamp(32 * MIB, 64 * MIB) } else { 128 * MIB };

        // Workers leave half the cores, up to four, to the UI thread and the rest of the app.
        let cores = caps.cpu_cores.max(1);
        let decode = (cores - (cores / 2).min(4)).clamp(1, 8);

        let gpu = match working_set {
            0 => GpuBudget::default(),
            device => GpuBudget {
                device_bytes: device,
                document_bytes: (device / 4).max(1),
                submission_bytes: (device / 2).max(1),
                submission_draws: GpuBudget::default().submission_draws,
            },
        };

        Self {
            gpu_device_bytes: gpu.device_bytes,
            gpu_document_bytes: gpu.document_bytes,
            gpu_submission_bytes: gpu.submission_bytes,
            gpu_submission_draws: gpu.submission_draws,
            texture_upload_bytes_per_frame: to_usize(upload),
            texture_cache_bytes: to_usize(texture_cache),
            compressed_image_cache_bytes: to_usize(texture_cache / 2),
            decoded_staging_bytes: to_usize((2 * upload).clamp(32 * MIB, 256 * MIB)),
            offscreen_surface_bytes: to_usize(offscreen),
            offscreen_pass_budget: if software { 64 } else if small { 128 } else { 256 },
            media_buffer_bytes: to_usize(media),
            retained_snapshot_bytes: to_usize(snapshot_bytes),
            retained_snapshot_count: to_usize(snapshot_count),
            rebuildable_cache_bytes: to_usize(rebuildable_cache),
            decode_concurrency: decode,
            encode_concurrency: (decode / 2).max(1),
            io_concurrency: cores.clamp(2, 8),
        }
    }
}

/// The budgets of this machine for a caller without a Cx: the GPU as the backend last
/// published it.
pub fn hardware_budgets_current() -> HardwareBudgets {
    HardwareBudgets::from_caps(&HardwareCaps::probe_current(None))
}

/// How short of memory the machine is, all its processes together.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum MemoryPressure {
    /// Give back what is only kept for speed and was not used lately.
    Moderate,
    /// Give back everything that can be made again.
    Critical,
}

impl MemoryPressure {
    /// An eighth of the memory left, at most 512 MiB, is moderate; half of that critical.
    #[cfg(any(target_os = "linux", target_os = "android", test))]
    fn of(total: u64, available: u64) -> Option<Self> {
        let moderate = (total / 8).min(512 * MIB);
        if available <= moderate / 2 { Some(Self::Critical) } else { (available <= moderate).then_some(Self::Moderate) }
    }

    #[cfg(any(target_os = "linux", target_os = "android", test))]
    fn of_meminfo(text: &str) -> Option<Self> {
        let bytes = |name: &str| {
            let line = text.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))?;
            line.trim().strip_suffix("kB")?.trim_end().parse::<u64>().ok()?.checked_mul(1024)
        };
        Self::of(bytes("MemTotal")?, bytes("MemAvailable")?)
    }
}

/// How short of memory the machine is now; `None` with enough, or where the OS does not say.
/// It asks the OS, so ask before something large is made, not every frame.
pub fn memory_pressure() -> Option<MemoryPressure> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    { MemoryPressure::of_meminfo(&std::fs::read_to_string("/proc/meminfo").ok()?) }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    { None }
}

impl crate::cx::Cx {
    /// This context's budgets: its GPU as the backend reported it, the machine's memory and cores.
    pub fn hardware_budgets(&self) -> HardwareBudgets {
        HardwareBudgets::from_caps(&HardwareCaps::probe_current(Some(&self.gpu_info)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(platform: PlatformClass, ram: u64, working_set: u64, kind: GpuDeviceKind, unified: bool, cores: usize) -> HardwareCaps {
        HardwareCaps {
            platform,
            physical_memory_bytes: ram,
            gpu_working_set_bytes: working_set,
            gpu_device_kind: kind,
            high_bandwidth_unified_gpu: unified,
            cpu_cores: cores,
            ..HardwareCaps::unknown(platform)
        }
    }

    struct Profile {
        name: &'static str,
        caps: HardwareCaps,
        /// Upload, texture cache, compressed, staging and offscreen MiB, passes, media and
        /// snapshot MiB, snapshots.
        budgets: [u64; 9],
        /// Decode, encode and I/O workers.
        workers: [usize; 3],
    }

    fn profiles() -> [Profile; 11] {
        use GpuDeviceKind::*;
        use PlatformClass::*;
        // A 16 GiB Mac's working set is two thirds of its RAM; a 64 GiB one's three quarters.
        let mac16 = 16 * GIB * 2 / 3;
        let p = |name, caps, budgets, workers| Profile { name, caps, budgets, workers };
        [
            p("Apple Silicon 64 GB", caps(Desktop, 64 * GIB, 48 * GIB, Integrated, true, 12), [128, 512, 256, 256, 2048, 256, 512, 256, 8], [8, 4, 8]),
            p("Apple Silicon 16 GB", caps(Desktop, 16 * GIB, mac16, Integrated, true, 10),
                [mac16 / 128 / MIB, mac16 / 32 / MIB, mac16 / 64 / MIB, mac16 / 64 / MIB, mac16 / 8 / MIB, 256, 512, 64, 6], [6, 3, 8]),
            p("Discrete 16 GB / 8 GB", caps(Desktop, 16 * GIB, 8 * GIB, Discrete, false, 8), [32, 256, 128, 64, 1024, 256, 512, 64, 6], [4, 2, 8]),
            p("Low-end 8 GB / 2 GB eGPU", caps(Desktop, 8 * GIB, 2 * GIB, Discrete, false, 4), [8, 64, 32, 32, 256, 256, 256, 64, 6], [2, 1, 4]),
            p("Software rasterizer 8 GB", caps(Desktop, 8 * GIB, 0, Software, false, 4), [4, 64, 32, 32, 128, 64, 256, 64, 6], [2, 1, 4]),
            p("Virtual GPU 8 GB / 8 GB", caps(Desktop, 8 * GIB, 8 * GIB, Virtual, false, 4), [8, 64, 32, 32, 128, 64, 256, 64, 6], [2, 1, 4]),
            p("Mobile 4 GB", caps(Mobile, 4 * GIB, 0, Integrated, false, 4), [8, 32, 16, 32, 128, 128, 64, 64, 4], [2, 1, 4]),
            p("Linux board 4 GB, shared memory", caps(Desktop, 3900 * MIB, 3900 * MIB, Integrated, false, 6), [8, 32, 16, 32, 121, 128, 60, 32, 3], [3, 1, 6]),
            p("Desktop 4 GB / 8 GB", caps(Desktop, 4 * GIB, 8 * GIB, Discrete, false, 4), [16, 128, 64, 32, 256, 128, 64, 32, 4], [2, 1, 4]),
            p("Web, nothing measured", caps(Web, 0, 0, Unknown, false, 4), [8, 64, 32, 32, 256, 128, 32, 32, 2], [2, 1, 4]),
            p("Unknown desktop", caps(Desktop, 0, 0, Unknown, false, 8), [8, 64, 32, 32, 256, 256, 256, 64, 6], [4, 2, 8]),
        ]
    }

    #[test]
    fn budgets_fit_each_class_of_machine() {
        for Profile { name, caps, budgets, workers } in profiles() {
            let b = HardwareBudgets::from_caps(&caps);
            let mib = |bytes: usize| bytes as u64 / MIB;
            let got = [mib(b.texture_upload_bytes_per_frame), mib(b.texture_cache_bytes), mib(b.compressed_image_cache_bytes),
                mib(b.decoded_staging_bytes), mib(b.offscreen_surface_bytes), b.offscreen_pass_budget as u64,
                mib(b.media_buffer_bytes), mib(b.retained_snapshot_bytes), b.retained_snapshot_count as u64];
            assert_eq!(got, budgets, "{name}");
            assert_eq!([b.decode_concurrency, b.encode_concurrency, b.io_concurrency], workers, "{name}");
            assert!(b.decoded_staging_bytes >= (2 * b.texture_upload_bytes_per_frame).min(256 << 20), "{name}: decoders starve the uploads");
            assert!(b.texture_cache_bytes >= b.texture_upload_bytes_per_frame, "{name}");
        }
        // Unmeasured, the GPU budgets are the fixed ones they replace.
        let unknown = HardwareBudgets::from_caps(&profiles()[10].caps);
        assert_eq!(GpuBudget::from_hardware(&unknown), GpuBudget::default());
        let mac = HardwareBudgets::from_caps(&profiles()[0].caps);
        assert_eq!((mac.gpu_device_bytes, mac.gpu_document_bytes, mac.gpu_submission_bytes), (48 * GIB, 12 * GIB, 24 * GIB));
    }

    #[test]
    fn budgets_grow_with_memory_and_cores_and_never_reach_zero() {
        use GpuDeviceKind::*;
        // 0 means unknown, not none: growth is checked between measured sizes.
        let sizes = [1, 512 * MIB, 2 * GIB, 3 * GIB, 4 * GIB, 4 * GIB + 1, 8 * GIB, 24 * GIB, 128 * GIB, 1 << 50, u64::MAX];
        let fields = |b: HardwareBudgets| [
            b.gpu_device_bytes, b.gpu_document_bytes, b.gpu_submission_bytes, b.gpu_submission_draws,
            b.texture_upload_bytes_per_frame as u64, b.texture_cache_bytes as u64, b.compressed_image_cache_bytes as u64,
            b.decoded_staging_bytes as u64, b.offscreen_surface_bytes as u64, b.offscreen_pass_budget as u64,
            b.media_buffer_bytes as u64, b.retained_snapshot_bytes as u64, b.retained_snapshot_count as u64, b.rebuildable_cache_bytes as u64,
            b.decode_concurrency as u64, b.encode_concurrency as u64, b.io_concurrency as u64,
        ];
        let grows = |a: HardwareBudgets, b: HardwareBudgets| fields(a).iter().zip(fields(b)).all(|(a, b)| *a <= b);
        for platform in [PlatformClass::Desktop, PlatformClass::Mobile, PlatformClass::Web, PlatformClass::Embedded] {
            for kind in [Unknown, Integrated, Discrete, Virtual, Software] {
                for unified in [false, true] {
                    for cores in [0, 1, 4, 9, usize::MAX] {
                        let at = |ram, ws, cores| HardwareBudgets::from_caps(&caps(platform, ram, ws, kind, unified, cores));
                        for ram in std::iter::once(0).chain(sizes) {
                            for ws in std::iter::once(0).chain(sizes) {
                                let b = at(ram, ws, cores);
                                let at_case = format!("{platform:?} {kind:?} unified {unified} cores {cores} RAM {ram} ws {ws}");
                                assert!(fields(b).iter().all(|v| *v > 0), "{at_case}: {b:?}");
                                assert!(grows(b, at(ram, ws, cores.saturating_add(1))), "{at_case}: more cores");
                                if let Some(&more) = sizes.iter().find(|&&more| more > ram).filter(|_| ram != 0) {
                                    assert!(grows(b, at(more, ws, cores)), "{at_case}: RAM {more}");
                                }
                                if let Some(&more) = sizes.iter().find(|&&more| more > ws).filter(|_| ws != 0) {
                                    assert!(grows(b, at(ram, more, cores)), "{at_case}: ws {more}");
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_small_machine_keeps_smaller_caches_and_says_when_memory_runs_out() {
        let cache = |ram| HardwareBudgets::from_caps(&caps(PlatformClass::Desktop, ram, 0, GpuDeviceKind::Integrated, false, 6)).rebuildable_cache_bytes as u64 / MIB;
        assert_eq!([0, GIB, 4 * GIB, 8 * GIB, 64 * GIB].map(cache), [128, 32, 64, 128, 128]);
        let meminfo = |total: u64, available: u64| MemoryPressure::of_meminfo(&format!(
            "MemTotal:       {total:8} kB\nMemFree:        {:8} kB\nMemAvailable:   {available:8} kB\n", available / 2));
        let (gib, mib) = (1 << 20, 1 << 10);
        assert_eq!(meminfo(4 * gib, 2 * gib), None);
        assert_eq!(meminfo(4 * gib, 400 * mib), Some(MemoryPressure::Moderate));
        assert_eq!(meminfo(4 * gib, 200 * mib), Some(MemoryPressure::Critical));
        assert_eq!(meminfo(64 * gib, gib), None, "a gigabyte is enough on a large machine too");
        assert_eq!(MemoryPressure::of_meminfo("MemTotal: 1 kB\n"), None, "an old kernel does not say");
    }

    #[test]
    fn the_current_machine_is_probed_without_a_cx() {
        let caps = HardwareCaps::probe_current(None);
        assert_eq!(caps.platform, PlatformClass::current());
        assert!(caps.cpu_cores >= 1);
        assert_eq!(caps.physical_memory_bytes, physical_memory_bytes(), "the second read is the first's");
        let gpu = GpuInfo { device_kind: GpuDeviceKind::Discrete, max_texture_size: 16_384, ..Default::default() };
        let with_gpu = HardwareCaps::probe_current(Some(&gpu));
        assert_eq!((with_gpu.gpu_device_kind, with_gpu.max_texture_size), (GpuDeviceKind::Discrete, 16_384));
        assert!(hardware_budgets_current().texture_cache_bytes >= 32 << 20);
    }
}
