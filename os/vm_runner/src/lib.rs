//! Native MakepadOS monitor. Start a session on a worker, retain the input and
//! display handles on the UI thread, and wait for its verdict on the worker.

use makepad_os_vmm::{GuestMemory, RamBacking};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub mod devices;
pub mod image_loader;
#[cfg(target_os = "linux")]
pub mod kvm_linux;
#[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
pub mod hvf_macos;
#[cfg(test)]
mod tests;

pub use makepad_os_core::abi::VirtioInputEvent;
pub use metrics::{BootMetrics, ExpectLaunch, SerialSink};
use devices::DeviceBus;

pub const FB_PHYS: u64 = 0xe000_0000;
pub const FB_WIDTH: u32 = 640;
pub const FB_HEIGHT: u32 = 480;
const FB_BYTES: usize = (FB_WIDTH * FB_HEIGHT * 4) as usize;
const FB_SLOT: usize = 2 << 20;
const GICD: u64 = 0x0800_0000;
const GICR: u64 = 0x080a_0000;
const ARM_RAM: u64 = 0x4000_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmArch {
    X86_64,
    Aarch64,
}

#[derive(Clone, Debug)]
pub struct VmRunConfig {
    pub image_path: PathBuf,
    pub arch: VmArch,
    pub cpus: u32,
    pub mem_mb: usize,
    pub app_override: Option<String>,
    pub headless: bool,
    /// Zero disables the deadline for interactive sessions.
    pub timeout_secs: u64,
    pub expect_boot_secs: Option<u64>,
    pub expect_launch: ExpectLaunch,
}

impl Default for VmRunConfig {
    fn default() -> Self {
        Self {
            image_path: PathBuf::new(),
            arch: if cfg!(target_arch = "aarch64") { VmArch::Aarch64 } else { VmArch::X86_64 },
            cpus: 1, mem_mb: 2048, app_override: None, headless: false, timeout_secs: 0,
            expect_boot_secs: None, expect_launch: ExpectLaunch::Any,
        }
    }
}

impl VmRunConfig {
    fn ram(&self) -> Result<(u64, usize), String> {
        if !(1..=64).contains(&self.cpus) {
            return Err("vcpu count must fit the kernel's 64 per-CPU slots".into());
        }
        let base = if self.arch == VmArch::Aarch64 { ARM_RAM } else { 0 };
        let len = self.mem_mb.checked_mul(1 << 20).ok_or("guest RAM size overflow")?;
        if len == 0 || len as u64 > makepad_os_core::abi::VIRTIO_MMIO_BLK_PHYS - base {
            return Err("guest RAM must be nonempty and end below the VirtIO MMIO window".into());
        }
        Ok((base, len))
    }
}

/// A single publisher and any number of readers. No borrowed view of live
/// guest RAM escapes. Odd sequence numbers mean a publication is in progress.
#[derive(Clone)]
pub struct DisplaySurface(Arc<Frame>);

struct Frame {
    sequence: AtomicU64,
    pixels: Vec<AtomicU32>,
}

impl Default for DisplaySurface {
    fn default() -> Self { Self::new() }
}

impl DisplaySurface {
    pub fn new() -> Self {
        Self(Arc::new(Frame {
            sequence: AtomicU64::new(0),
            pixels: (0..FB_BYTES / 4).map(|_| AtomicU32::new(0)).collect(),
        }))
    }

    pub fn generation(&self) -> u64 { self.0.sequence.load(Ordering::Acquire) >> 1 }

    pub(crate) fn publish(&self, bgra: &[u8]) {
        assert_eq!(bgra.len(), FB_BYTES);
        // Only this worker writes pixels. Keep an idle guest from triggering
        // a full UI-side copy and texture upload on every refresh tick.
        if self.0.sequence.load(Ordering::Relaxed) != 0
            && self.0.pixels.iter().zip(bgra.chunks_exact(4))
                .all(|(pixel, bytes)| pixel.load(Ordering::Relaxed).to_le_bytes() == bytes)
        {
            return;
        }
        self.0.sequence.fetch_add(1, Ordering::AcqRel);
        std::sync::atomic::fence(Ordering::Release);
        for (pixel, bytes) in self.0.pixels.iter().zip(bgra.chunks_exact(4)) {
            pixel.store(u32::from_le_bytes(bytes.try_into().unwrap()), Ordering::Relaxed);
        }
        self.0.sequence.fetch_add(1, Ordering::Release);
    }

    /// Copy to staging storage only when new. Upload only on Some(generation).
    /// A concurrent update can leave partial data in staging and returns None.
    pub fn copy_if_changed(&self, last: u64, bgra: &mut [u8]) -> Option<u64> {
        let start = self.0.sequence.load(Ordering::Acquire);
        if start & 1 != 0 || start >> 1 == last || bgra.len() != FB_BYTES { return None; }
        for (pixel, out) in self.0.pixels.iter().zip(bgra.chunks_exact_mut(4)) {
            out.copy_from_slice(&pixel.load(Ordering::Relaxed).to_le_bytes());
        }
        std::sync::atomic::fence(Ordering::Acquire);
        (self.0.sequence.load(Ordering::Relaxed) == start).then_some(start >> 1)
    }
}

/// Each producer claims a ticket, stores one whole evdev record and publishes
/// its sequence. A delayed producer can never be overtaken by a later key-up.
#[derive(Clone)]
pub struct InputSink(Arc<InputQueue>);

struct InputQueue {
    slots: Vec<(AtomicUsize, AtomicU64)>,
    head: AtomicUsize,
    tail: AtomicUsize,
    worker: OnceLock<thread::Thread>,
}

impl Default for InputSink {
    fn default() -> Self {
        // Match the existing KVM input backlog. A full ring returns ownership.
        Self(Arc::new(InputQueue {
            slots: (0..4096).map(|i| (AtomicUsize::new(i), AtomicU64::new(0))).collect(),
            head: AtomicUsize::new(0), tail: AtomicUsize::new(0), worker: OnceLock::new(),
        }))
    }
}

impl InputSink {
    /// Retain the returned event and retry on the next UI tick on contention or full.
    pub fn try_push(&self, event: VirtioInputEvent) -> Result<(), VirtioInputEvent> {
        let q = &self.0;
        let pos = q.tail.load(Ordering::Relaxed);
        let (seq, slot) = &q.slots[pos % q.slots.len()];
        let next = pos.wrapping_add(1);
        if seq.load(Ordering::Acquire) != pos
            || q.tail.compare_exchange(pos, next, Ordering::Relaxed, Ordering::Relaxed).is_err()
        {
            return Err(event);
        }
        slot.store(u64::from_le_bytes(event.to_le_bytes()), Ordering::Relaxed);
        seq.store(next, Ordering::Release);
        if let Some(worker) = q.worker.get() { worker.unpark(); }
        Ok(())
    }

    pub(crate) fn pop(&self) -> Option<VirtioInputEvent> {
        let q = &self.0;
        let pos = q.head.load(Ordering::Relaxed);
        let (seq, slot) = &q.slots[pos % q.slots.len()];
        let next = pos.wrapping_add(1);
        if seq.load(Ordering::Acquire) != next
            || q.head.compare_exchange(pos, next, Ordering::Relaxed, Ordering::Relaxed).is_err()
        {
            return None;
        }
        let bytes = slot.load(Ordering::Relaxed).to_le_bytes();
        seq.store(pos.wrapping_add(q.slots.len()), Ordering::Release);
        Some(VirtioInputEvent::from_le_bytes(bytes))
    }
}

mod metrics {
    #![forbid(unsafe_code)]
    use makepad_os_core::pool_wire::{LaunchVerdict, WireError};
    use std::sync::{Arc, Mutex};

    /// What a run must see of the guest's launch. Each admits less than the one before it.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
    pub enum ExpectLaunch {
        #[default]
        Any,
        /// All of it from stored code: nothing missing, compiled or hydrated, and no failed front.
        /// Calls may link what the startup set lacks.
        Stored,
        /// A [`LaunchVerdict::strict_warm`] launch, which links nothing on demand either.
        Strict,
    }

    impl ExpectLaunch {
        fn admits(self, v: &LaunchVerdict) -> bool {
            match self {
                Self::Any => true,
                Self::Stored => LaunchVerdict { demand: 0, ..*v }.strict_warm(),
                Self::Strict => v.strict_warm(),
            }
        }

        /// The most `launch` lives up to.
        fn met_by(launch: &Result<LaunchVerdict, WireError>) -> Self {
            let Ok(v) = launch else { return Self::Any };
            [Self::Strict, Self::Stored].into_iter().find(|e| e.admits(v)).unwrap_or_default()
        }
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct BootMetrics {
        /// A rejected record must never look absent.
        pub launch: Option<Result<LaunchVerdict, WireError>>,
        pub pool_link_ms: Option<u64>,
        /// Kept for older installer views. No snapshot timing is collected.
        pub code_snap_ms: Option<u64>,
        pub compiled: Option<u64>,
        pub demand_compiles: Option<u64>,
        pub missing_slots: u64,
        pub frame1_ms: Option<u64>,
        pub hydration_ms: Option<u64>,
        pub warm_hit: bool,
        pub pool_failed: bool,
        pub hydration_failed: bool,
    }

    fn number(text: &str) -> Option<u64> {
        let token = text.split_whitespace().next()?.trim_end_matches([',', ')']);
        token.trim_end_matches("ms").parse().ok()
    }

    impl BootMetrics {
        pub fn observe(&mut self, line: &str) {
            if let Some((_, fields)) = line.split_once(LaunchVerdict::LOG_TAG) {
                // A later front update can report failure. Never let a subsequent
                // hit erase a rejected or a lesser verdict from the same boot.
                let launch = if fields.as_bytes().first().is_some_and(u8::is_ascii_whitespace) {
                    LaunchVerdict::parse(line)
                } else {
                    Err(WireError::Invalid { field: "launch tag" })
                };
                let met = ExpectLaunch::met_by(&launch);
                if launch.is_err() || self.launch.is_none_or(|old| {
                    let old = ExpectLaunch::met_by(&old);
                    old != ExpectLaunch::Any && met <= old
                }) {
                    self.launch = Some(launch);
                }
            } else {
                self.observe_boot_profile(line);
            }
            self.warm_hit = self.legacy_failure().is_none() && matches!(self.launch, Some(Ok(v)) if v.strict_warm());
        }

        fn observe_boot_profile(&mut self, line: &str) {
            if line.contains("jit-boot") && (line.contains("front restore failed") || line.contains("background hydration failed")) {
                self.hydration_failed = true;
            }
            let phase = line.contains("[boot-prof]") && line.contains("jit-phases:");
            if !line.contains("[boot-prof]") && !line.contains("[jit-boot]") { return; }
            if line.contains("PoolV2 launch refused") || line.contains(": cold boot ") {
                self.pool_failed = true;
            }
            if line.contains(": front requested (Some(Slot(") {
                self.missing_slots = self.missing_slots.saturating_add(1);
            }
            if let Some((_, rest)) = line.split_once("background hydration complete in ")
                .or_else(|| line.split_once("CodeDB demand attached in ")) {
                self.hydration_ms = number(rest);
            }
            if let Some((_, rest)) = line.split_once(" first frame ") {
                self.frame1_ms = self.frame1_ms.or_else(|| number(rest));
            }
            for token in line.split_whitespace() {
                let Some((key, raw)) = token.split_once('=') else { continue };
                let Some(n) = number(raw) else { continue };
                match key {
                    "pool_link" if phase => self.pool_link_ms = Some(n),
                    "compiled" => self.compiled = Some(n.max(self.compiled.unwrap_or(0))),
                    "demand_compiles" => self.demand_compiles = Some(n.max(self.demand_compiles.unwrap_or(0))),
                    "missing_slots" => self.missing_slots = self.missing_slots.max(n),
                    "frame1_ms" | "total" if phase || key == "frame1_ms" => {
                        self.frame1_ms.get_or_insert(n);
                    }
                    "hydration_ms" => self.hydration_ms = Some(n),
                    "errors" if n > 0 && line.contains("hydration") => self.hydration_failed = true,
                    _ => {}
                }
            }
        }

        /// Explicit startup failures still veto a warm verdict.
        pub fn legacy_failure(&self) -> Option<&'static str> {
            if self.hydration_failed { return Some("Background hydration failed"); }
            if self.pool_failed { return Some("Pool launch failed or fell back"); }
            if self.missing_slots != 0 { return Some("Missing pool slots"); }
            if self.compiled.is_some_and(|n| n != 0) { return Some("Compiled during startup"); }
            if self.demand_compiles.is_some_and(|n| n != 0) { return Some("Compiled on demand"); }
            None
        }

        /// What of the boot profile rules out `expect`. Demand counts the calls that waited for
        /// their code, linked or compiled; `compiled` tells of the latter.
        fn profile_failure(&self, expect: ExpectLaunch) -> Option<&'static str> {
            match expect {
                ExpectLaunch::Any => None,
                ExpectLaunch::Stored => Self { demand_compiles: None, ..*self }.legacy_failure(),
                ExpectLaunch::Strict => self.legacy_failure(),
            }
        }

        pub(super) fn ready(&self, expect: ExpectLaunch) -> bool {
            self.launch.is_some() || (self.frame1_ms.is_some() && (expect == ExpectLaunch::Any || self.profile_failure(expect).is_some()))
        }

        pub fn check(&self, seconds: Option<u64>, expect: ExpectLaunch) -> Result<(), String> {
            if expect == ExpectLaunch::Any && seconds.is_none() { return Ok(()); }
            if let Some(launch) = self.launch {
                let v = launch.map_err(|e| format!("invalid launch verdict: {e}"))?;
                if !expect.admits(&v) {
                    let what = if expect == ExpectLaunch::Strict { "a strict warm launch" } else { "a launch from stored code" };
                    return Err(format!("expected {what}, observed {v}"));
                }
                if let Some(seconds) = seconds {
                    let us = v.first_present_us.ok_or("no first present in launch verdict")?;
                    if us > seconds.saturating_mul(1_000_000) {
                        return Err(format!("first present took {us} us, limit {seconds} s"));
                    }
                }
            } else if let Some(seconds) = seconds {
                let ms = self.frame1_ms.ok_or("no first frame in boot log")?;
                if ms > seconds.saturating_mul(1000) {
                    return Err(format!("first frame took {ms} ms, limit {seconds} s"));
                }
            }
            if expect != ExpectLaunch::Any {
                if let Some(reason) = self.profile_failure(expect) { return Err(reason.into()); }
                if self.launch.is_none() { return Err("missing PoolV2 launch verdict".into()); }
            }
            Ok(())
        }
    }

    #[derive(Default)]
    struct Log {
        bytes: Vec<u8>,
        start: usize,
        metrics: BootMetrics,
    }

    #[derive(Clone, Default)]
    pub struct SerialSink(Arc<Mutex<Log>>);

    impl SerialSink {
        pub fn push(&self, bytes: &[u8]) {
            let mut log = self.0.lock().unwrap();
            let log = &mut *log;
            for &byte in bytes {
                if matches!(byte, b'\n' | b'\r') {
                    log.metrics.observe(&String::from_utf8_lossy(&log.bytes[log.start..]));
                    log.start = log.bytes.len() + 1;
                }
                log.bytes.push(byte);
            }
        }

        pub fn bytes(&self) -> Vec<u8> { self.0.lock().unwrap().bytes.clone() }

        /// A UI reader skips a busy tick and keeps its cursor unchanged.
        pub fn try_read(&self, cursor: &mut usize, out: &mut Vec<u8>) -> bool {
            let Ok(log) = self.0.try_lock() else { return false };
            out.extend_from_slice(&log.bytes[(*cursor).min(log.bytes.len())..]);
            *cursor = log.bytes.len();
            true
        }

        pub fn metrics(&self) -> BootMetrics { self.0.lock().unwrap().metrics.clone() }

        pub(super) fn finish(&self) -> BootMetrics {
            let mut log = self.0.lock().unwrap();
            let log = &mut *log;
            log.metrics.observe(&String::from_utf8_lossy(&log.bytes[log.start..]));
            log.start = log.bytes.len();
            log.metrics.clone()
        }
    }
}

/// Shared by the native backends. Only the hypervisor gets a base pointer.
/// Device copies use atomics even if the guest races a descriptor or pixel.
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
mod ram {
    use makepad_os_vmm::RamBacking;
    use std::alloc::{alloc_zeroed, dealloc, Layout};
    use std::ptr::NonNull;
    use std::sync::{atomic::{AtomicU64, Ordering}, Arc};

    struct Allocation {
        ptr: NonNull<u8>,
        layout: Layout,
    }

    // SAFETY: the allocation stays at one address until the last owner drops.
    // The host never aliases a guest write through a reference to plain bytes.
    unsafe impl Send for Allocation {}
    // SAFETY: all host accesses use the same aligned atomic word size.
    unsafe impl Sync for Allocation {}

    impl Drop for Allocation {
        fn drop(&mut self) {
            // SAFETY: the last owner frees exactly the allocation made by new.
            unsafe { dealloc(self.ptr.as_ptr(), self.layout) };
        }
    }

    #[derive(Clone)]
    pub(crate) struct HostRam(Arc<Allocation>);

    impl HostRam {
        pub fn new(len: usize) -> Result<Self, String> {
            if len == 0 || len % 16384 != 0 { return Err("invalid VM mapping size".into()); }
            let layout = Layout::from_size_align(len, 16384).map_err(|e| e.to_string())?;
            // SAFETY: valid nonempty layout, checked for allocation failure below.
            let ptr = NonNull::new(unsafe { alloc_zeroed(layout) }).ok_or("cannot allocate guest RAM")?;
            Ok(Self(Arc::new(Allocation { ptr, layout })))
        }

        pub fn ptr(&self) -> *mut u8 { self.0.ptr.as_ptr() }

        fn words(&self, offset: usize, len: usize) -> &[AtomicU64] {
            assert!(offset <= self.len() && len <= self.len() - offset);
            let start = offset & !7;
            let count = (offset + len - start).div_ceil(8);
            // SAFETY: the allocation is aligned, initialized and a multiple of
            // 16 KiB. Rounding outwards to whole words stays inside it.
            unsafe { std::slice::from_raw_parts(self.ptr().add(start).cast(), count) }
        }

        // Aligned ring indices must transfer in one operation even at rollover.
        // Partial writes preserve neighboring bytes, including concurrent changes.
        fn store(&self, offset: usize, len: usize, mut copy: impl FnMut(usize, &mut [u8])) {
            let mut start = offset % 8;
            let mut pos = 0;
            for word in self.words(offset, len) {
                let n = (8 - start).min(len - pos);
                if n == 8 {
                    let mut bytes = [0; 8];
                    copy(pos, &mut bytes);
                    word.store(u64::from_ne_bytes(bytes), Ordering::Release);
                } else {
                    let _ = word.try_update(Ordering::AcqRel, Ordering::Acquire, |old| {
                        let mut bytes = old.to_ne_bytes();
                        copy(pos, &mut bytes[start..start + n]);
                        Some(u64::from_ne_bytes(bytes))
                    });
                }
                pos += n;
                start = 0;
            }
        }
    }

    impl RamBacking for HostRam {
        fn len(&self) -> usize { self.0.layout.size() }

        fn read(&self, offset: usize, dst: &mut [u8]) {
            let mut start = offset % 8;
            let mut pos = 0;
            for word in self.words(offset, dst.len()) {
                let n = (8 - start).min(dst.len() - pos);
                let bytes = word.load(Ordering::Acquire).to_ne_bytes();
                dst[pos..pos + n].copy_from_slice(&bytes[start..start + n]);
                pos += n;
                start = 0;
            }
        }

        fn write(&self, offset: usize, src: &[u8]) {
            self.store(offset, src.len(), |pos, out| out.copy_from_slice(&src[pos..pos + out.len()]));
        }

        fn fill(&self, offset: usize, len: usize, value: u8) {
            self.store(offset, len, |_, out| out.fill(value));
        }
    }
}

#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
use ram::HostRam;

#[derive(Clone, Copy, Debug, Default)]
pub struct BootState {
    pub entry: u64,
    pub arg: u64,
    pub cr3: u64,
    pub stack: u64,
}

/// Backends retain the RAM while registered. Each create/run pair lives on
/// the same thread. stop must release parked CPUs as well as running ones.
pub trait VmBackend: Send + Sync + 'static {
    fn map_ram(&mut self, gpa: u64, len: usize) -> Result<Box<dyn RamBacking>, String>;
    fn create_vcpu(&self, id: u32, boot: BootState) -> Result<(), String>;
    fn run_vcpu(&self, id: u32, bus: &Mutex<DeviceBus>) -> Result<(), String>;
    fn pulse_irq(&self, irq: u32) -> Result<(), String>;
    fn kick_vcpu(&self, id: u32);
    fn stop(&self);
}

fn deliver_irqs(backend: &dyn VmBackend, mut pending: u64) -> Result<(), String> {
    while pending != 0 {
        backend.pulse_irq(pending.trailing_zeros())?;
        pending &= pending - 1;
    }
    Ok(())
}

pub struct VmSession {
    pub display: DisplaySurface,
    pub input: InputSink,
    pub serial: SerialSink,
    bus: Arc<Mutex<DeviceBus>>,
    stopping: Arc<AtomicBool>,
    worker: Option<JoinHandle<Result<BootMetrics, String>>>,
}

impl VmSession {
    /// Load the unified GPT image, attaching the whole disk read/write.
    pub fn start(config: VmRunConfig) -> Result<Self, String> {
        let (_, len) = config.ram()?;
        let image = image_loader::BootImage::open(&config.image_path, config.arch, len)?;
        Self::launch(config, image)
    }

    /// Direct --kernel, optional --disk and optional raw or MKPLZ401 JIT ELF.
    pub fn direct(config: VmRunConfig, kernel: &Path, disk: Option<&Path>, jit: Option<&Path>) -> Result<Self, String> {
        let (_, len) = config.ram()?;
        let image = image_loader::BootImage::direct(kernel, disk, jit, len)?;
        Self::launch(config, image)
    }

    fn launch(config: VmRunConfig, image: image_loader::BootImage) -> Result<Self, String> {
        if config.arch != VmRunConfig::default().arch {
            return Err("a native VM requires the same architecture as the host".into());
        }
        #[cfg(target_os = "linux")]
        let backend = kvm_linux::Kvm::new(config.cpus)?;
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let backend = hvf_macos::Hvf::new(config.cpus)?;
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        return Self::with_backend(config, image, backend);
        #[cfg(not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))))]
        {
            drop(image);
            Err("native runner requires Linux KVM or Apple Silicon macOS".into())
        }
    }

    pub fn with_backend(config: VmRunConfig, image: image_loader::BootImage, mut backend: impl VmBackend) -> Result<Self, String> {
        let (base, len) = config.ram()?;
        let mut mem = GuestMemory::new();
        for (addr, size) in [(base, len), (FB_PHYS, FB_SLOT)] {
            mem.add_slot(addr, backend.map_ram(addr, size)?).map_err(|e| format!("RAM slot: {e:?}"))?;
        }
        let boot = match config.arch {
            VmArch::Aarch64 => image.arm_boot(&mut mem, &config, len)?,
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            VmArch::X86_64 => kvm_linux::x86_boot(&mut mem, &image, &config, len)?,
            #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
            VmArch::X86_64 => return Err("x86_64 boot requires Linux x86_64".into()),
        };
        let display = DisplaySurface::new();
        let serial = SerialSink::default();
        let input = InputSink::default();
        let bus = DeviceBus::new(config.arch, mem, image.disk, serial.clone(), input.clone(), display.clone())?;
        let bus = Arc::new(Mutex::new(bus));
        let devices = bus.clone();
        let stopping = Arc::new(AtomicBool::new(false));
        let stop = stopping.clone();
        let log = serial.clone();
        let worker = thread::Builder::new().name("vm-devices".into()).spawn(move || {
            run(&config, &backend, boot, &devices, &log, &stop)
        }).map_err(|e| e.to_string())?;
        let _ = input.0.worker.set(worker.thread().clone());
        Ok(Self { display, input, serial, bus, stopping, worker: Some(worker) })
    }

    /// Only accepted bytes are consumed. Retain the remainder for retry.
    pub fn try_serial_rx(&self, bytes: &[u8]) -> usize {
        let n = self.bus.try_lock().map_or(0, |mut bus| bus.push_serial(bytes));
        if n > 0 { self.wake(); }
        n
    }

    /// The bridge owns a frame until accepted. No network I/O runs under a VM lock.
    pub fn try_net_rx(&self, frame: &[u8]) -> bool {
        let accepted = self.bus.try_lock().is_ok_and(|mut bus| bus.network().push_frame(frame));
        if accepted { self.wake(); }
        accepted
    }

    pub fn try_net_tx(&self) -> Option<Vec<Vec<u8>>> {
        Some(self.bus.try_lock().ok()?.network().take_egress())
    }

    fn wake(&self) {
        if let Some(worker) = &self.worker { worker.thread().unpark(); }
    }

    pub fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
        self.wake();
    }

    pub fn is_finished(&self) -> bool {
        self.worker.as_ref().is_none_or(JoinHandle::is_finished)
    }

    pub fn wait(mut self) -> Result<BootMetrics, String> {
        self.worker.take().unwrap().join().map_err(|_| "VM worker panicked")?
    }
}

impl Drop for VmSession {
    fn drop(&mut self) {
        self.stop();
        if let Some(worker) = self.worker.take() { let _ = worker.join(); }
    }
}

fn run(config: &VmRunConfig, backend: &dyn VmBackend, boot: BootState, bus: &Mutex<DeviceBus>,
    serial: &SerialSink, stopping: &AtomicBool) -> Result<BootMetrics, String>
{
    let start = Instant::now();
    let deadline = Duration::from_secs(config.timeout_secs);
    let frame = Duration::from_secs_f64(1.0 / 60.0);
    let mut next_frame = start;
    let ready = OnceLock::<bool>::new();
    let result = thread::scope(|scope| {
        let mut result = Ok(());
        let mut cpus = Vec::new();
        let ready = &ready;
        // Release the BSP only after every secondary is ready for INIT/SIPI
        // or CPU_ON. A failed worker drops its sender, unblocking startup.
        let (created, initialized) = std::sync::mpsc::sync_channel(config.cpus as usize);
        for id in 0..config.cpus {
            let supervisor = thread::current();
            let created = created.clone();
            let spawn = thread::Builder::new().name(format!("vcpu-{id}")).spawn_scoped(scope, move || {
                let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    backend.create_vcpu(id, boot)?;
                    let _ = created.send(());
                    drop(created);
                    if !*ready.wait() { return Ok(()); }
                    backend.run_vcpu(id, bus)
                })).unwrap_or_else(|_| Err(format!("vcpu {id} panicked")));
                stopping.store(true, Ordering::Release);
                supervisor.unpark();
                done
            });
            match spawn {
                Ok(handle) => cpus.push(handle),
                Err(e) => { result = Err(e.to_string()); break; }
            }
        }
        drop(created);
        let all_ready = initialized.iter().count() == config.cpus as usize;
        let _ = ready.set(all_ready);
        if !all_ready { stopping.store(true, Ordering::Release); }
        while result.is_ok() && !stopping.load(Ordering::Acquire) {
            let now = Instant::now();
            let elapsed = now.duration_since(start);
            if !deadline.is_zero() && elapsed >= deadline {
                result = Err(format!("VM timeout after {} s: {:?}", config.timeout_secs, serial.metrics()));
                break;
            }
            let refresh = now >= next_frame;
            if refresh { next_frame = now + frame; }
            if refresh && config.headless && (config.expect_boot_secs.is_some() || config.expect_launch != ExpectLaunch::Any) {
                if serial.metrics().ready(config.expect_launch) { break; }
            }
            // A device panic must not leave the scope waiting for a CPU that
            // can only exit after the supervisor stops the backend.
            result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut bus = bus.lock().map_err(|_| "device bus poisoned")?;
                bus.service(refresh && !config.headless)?;
                let pending = bus.take_irqs();
                drop(bus);
                deliver_irqs(backend, pending)
            })).unwrap_or_else(|_| Err("VM device worker panicked".into()));
            if result.is_ok() {
                let mut wait = next_frame.saturating_duration_since(Instant::now());
                if !deadline.is_zero() { wait = wait.min(deadline.saturating_sub(elapsed)); }
                thread::park_timeout(wait);
            }
        }
        backend.stop();
        // Cover a kick that raced the transition from the stop check to guest
        // entry. Never drop a mapping or detach a thread on partial startup.
        while cpus.iter().any(|cpu| !cpu.is_finished()) {
            for (id, cpu) in cpus.iter().enumerate() {
                if !cpu.is_finished() { backend.kick_vcpu(id as u32); }
            }
            thread::park_timeout(Duration::from_millis(1));
        }
        for cpu in cpus {
            result = result.and(cpu.join().unwrap_or_else(|_| Err("vcpu join failed".into())));
        }
        result
    });
    let flush = bus.lock().map_err(|_| "device bus poisoned")?.flush();
    result?;
    flush?;
    let metrics = serial.finish();
    metrics.check(config.expect_boot_secs, config.expect_launch)?;
    Ok(metrics)
}
