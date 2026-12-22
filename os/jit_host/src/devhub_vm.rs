//! Devhub commands run on MAVM PTYs. Each guest has one event consumer,
//! independent of the number of leases and runs it serves.

#![forbid(unsafe_code)]

use super::console_tail::ConsoleTail;
use super::crash_reports::{self, CrashDir};
use makepad_agent_vm::makepados_vm::{BuildGuest, MakepadOsVmBackend, MakepadOsVmTemplate};
use makepad_agent_vm::proxy::EgressProxy;
use makepad_agent_vm::vmm::src_pack_fs::SourceMount;
use makepad_agent_vm::vmm::virtio_fs::LeaseMount;
use makepad_agent_vm::supervisor::{HostEvent, HostSession, HostTransport, SendError, SessionEvent, SpawnRequest};
use makepad_agent_vm::vmm::{HypervisorBackend, machine::LinuxDevices, vsock_bridge::VsockBridge};
#[cfg(not(target_arch = "aarch64"))]
pub(crate) use makepad_agent_vm::vmm::machine::{DeviceBus, LinuxMachine as Machine};
#[cfg(target_arch = "aarch64")]
pub(crate) use makepad_agent_vm::vmm::machine::{ArmDeviceBus as DeviceBus, LinuxMachineArm64 as Machine};
use makepad_agent_vm_proto::{BUILD_ENV, BUILD_MOUNTS, BUILD_ROOT, SIGKILL, SIGTERM, STREAM_SURFACE};
use makepad_devhub::lease::runner::{RunId, RunLane, RunPoll, RunSpec, Runner, VmGpu};
use makepad_devhub::lease::VmPool;
use makepad_devhub::node::CrashReport;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{sync_channel, Receiver};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

#[cfg(all(not(test), any(
    all(target_arch = "aarch64", feature = "gpu-apple-agx"),
    all(target_arch = "x86_64", feature = "gpu-pci"),
)))]
use crate::makepados_vm;

// Only a provisioned backend can vouch for the guest transport. The host
// display's device name says nothing about Stage-2 or the guest driver.
pub fn vm_vulkan_name(vm: &VmRunner) -> &'static str {
    if vm.capacity().is_some_and(|(_, p)| p.ready(VmGpu::Venus)) { "venus" } else { "" }
}

/// Published only after the provisioned guest or its template is ready.
pub static NODE_VM: OnceLock<Arc<VmRunner>> = OnceLock::new();

/// Each disposable machine has its own mounts, even when RAM and disks
/// start from the same frozen template.
#[derive(Clone, Default)]
pub struct BuildMounts {
    pub source: SourceMount,
    pub lease: LeaseMount,
}

type Wake = Arc<dyn Fn() + Send + Sync>;
type VmGuard = Box<dyn Send>;
type CloneVm = dyn Fn(&str, BuildMounts, Wake) -> io::Result<CloneSession> + Send + Sync;

// Dropping the lease guard stops the machine immediately. Its owner
// stays on the session worker for the potentially slow vCPU and I/O joins.
struct StopVm(Arc<DeviceBus>);

impl Drop for StopVm {
    fn drop(&mut self) { self.0.stop(); }
}

struct CloneSession {
    /// Cold boots publish this before waiting for the agent.
    guard: Option<VmGuard>,
    host: HostSession,
    owner: Box<dyn GuestOwner>,
    console: Option<ConsoleTail>,
}

/// A guest's owner, kept on its session worker. Once the guest died it stops and joins it and
/// says how it died, if the VMM saw it.
trait GuestOwner: Send {
    fn stop(&mut self) -> Option<String>;
}

impl GuestOwner for MakepadOsVmBackend<DeviceBus> {
    fn stop(&mut self) -> Option<String> {
        self.stop_force();
        self.last_crash_report().map(|r| r.to_string())
    }
}

type CrashSink = Arc<dyn Fn(CrashReport) + Send + Sync>;

/// Where a dead guest's report goes: kept in `dir` until the fleet acks it, and handed to the
/// node once one runs ([`VmRunner::on_crash`]); the node uploads one kept before at its start.
#[derive(Clone)]
struct Crashes {
    dir: Arc<CrashDir>,
    sink: Arc<OnceLock<CrashSink>>,
}

impl Crashes {
    fn new(dir: CrashDir) -> Self {
        Self { dir: Arc::new(dir), sink: Arc::default() }
    }
}

/// What a guest's death leaves to report: who it served, its owner and its console.
struct Postmortem {
    guest: String,
    owner: Option<Box<dyn GuestOwner>>,
    console: Option<ConsoleTail>,
    crashes: Crashes,
}

impl Postmortem {
    /// Stops the dead guest, keeps its report (`/cache/crash/vm-<run>.txt`) and hands it to the
    /// node. Returns the report.
    fn file(mut self, runs: &[u32], why: &str) -> String {
        // the console closes once the VM's threads are joined: its tail is whole then
        let vmm = self.owner.as_mut().and_then(|owner| owner.stop());
        let console = self.console.map_or_else(Vec::new, ConsoleTail::finish);
        let text = crash_reports::vm_report(&self.guest, runs, why, vmm.as_deref(), &console);
        static FILED: AtomicU32 = AtomicU32::new(0);
        let run = format!("{}-{}", makepad_devhub::proto::wall_ms(), FILED.fetch_add(1, Ordering::Relaxed));
        let id = self.crashes.dir.save_vm(&run, &text).unwrap_or_else(|e| {
            eprintln!("[devhub] VM crash report not kept: {e}");
            format!("vm-{run}")
        });
        eprintln!("[devhub] {} ({id})", text.lines().next().unwrap_or_default());
        if let Some(sink) = self.crashes.sink.get() {
            sink(CrashReport { id, app: crash_reports::VM_APP.into(), text: text.clone() });
        }
        text
    }
}

trait VmLeaseBackend: Send + Sync {
    fn idle(&self) {}
    fn healthy(&self) -> bool { true }
    fn reserve(&self, _held: u64) -> Result<u64, String> { Ok(0) }
    fn capacity(&self, _held: u64, _exclusive: Option<&ExclusiveBoot>) -> Option<(f64, VmPool)> { None }
    fn acquire_gpu(&self, _lease: &str) -> Result<Arc<Guest>, String> { Err("VM GPU unavailable".into()) }
    fn acquire(&self, lease: &str) -> Result<Arc<Guest>, String>;
}

const BOOT: Duration = Duration::from_secs(60);
const GIB: u64 = 1 << 30;
const RESERVE: u64 = 2 * GIB;
const RECLAIM: u64 = 3 * GIB;
/// The least RAM of a host whose VM pool grows while no native domain runs.
const GROWS: u64 = 24 * GIB;

#[derive(Clone, Copy)]
struct Budget {
    total: u64,
    free: u64,
    compiling: bool,
}

impl Budget {
    fn size(self) -> u64 {
        // Preserve room for the desktop and a native domain on smaller hosts. Those keep
        // one size: each domain would evict the larger template and force a boot.
        let small = self.compiling || self.total < GROWS;
        let share = if small { self.total / 4 } else { self.total / 8 * 3 };
        share.min(if small { 4 * GIB } else { 6 * GIB }) & !((2 << 20) - 1)
    }

    fn admit(self, additional: u64) -> Result<(), String> {
        if self.size() < makepad_agent_vm::vmm::guest_mem::RAM_MIN || self.free.min(self.total) < additional.saturating_add(RESERVE) {
            return Err("busy: VM would leave less than 2 GiB available".into());
        }
        Ok(())
    }
}

/// The frame provider, guest roots and BAR backing must all fit beside
/// the immutable guest RAM and its private target within one reservation.
fn cpu_budget(bytes: u64, gpu: bool) -> u64 {
    if gpu { (bytes / 4 * 3) & !((2 << 20) - 1) } else { bytes }
}

/// Whether a guest kernel has the VirtIO GPU driver, by the driver's name in its image. Only an
/// uncompressed image can be searched, and an arm64 `Image` always is one: an x86 `bzImage`
/// is taken to have it. A guest without it needs no RAM held back for a GPU.
fn drives_gpu(kernel: &[u8]) -> bool {
    const NAME: &[u8] = b"virtio_gpu";
    makepad_os_core::arm64::ImageHeader::parse(kernel).is_err() || kernel.windows(NAME.len()).any(|w| w == NAME)
}

/// The vCPUs of a guest that `BuildGuest::vcpus` allows `cpus`. An arm64 host's cores are not
/// alike: the guest gets two in five, 4 of a 10-core M4, and the host keeps the rest.
fn guest_cpus(cpus: u32, host_cores: u32, arm: bool) -> u32 {
    if arm { cpus.min((host_cores * 2 / 5).max(1)) } else { cpus }
}

#[cfg(any(test, all(target_arch = "x86_64", feature = "gpu-pci")))]
fn exclusive_ram(reserved: u64, overlay: u64) -> u64 {
    use makepad_agent_vm::vmm::guest_mem::{RamLayout, RAM_MIN};
    let bytes = BuildGuest::ram_bytes(reserved).min(reserved.saturating_sub(overlay));
    if bytes < RAM_MIN { 0 } else { RamLayout::for_ram_bytes(bytes).total() }
}

#[cfg(not(test))]
#[derive(Clone, Copy)]
struct GpuHost {
    healthy: fn() -> bool,
    attach: fn(&mut dyn HypervisorBackend, &mut Machine, &VsockBridge, u64) -> io::Result<()>,
}

struct GpuBoot {
    healthy: Box<dyn Fn() -> bool + Send + Sync>,
    verified: OnceLock<bool>,
    open: Arc<CloneVm>,
    crashes: Crashes,
}

impl GpuBoot {
    /// Check PID 1 and the Linux driver on a disposable clone before
    /// announcing the capability. No workspace or target is mounted.
    fn verify(&self) -> io::Result<()> {
        let (guest, events) = Guest::new(BuildMounts::default());
        let CloneSession { guard, host, mut owner, console } =
            (self.open)("gpu-probe", guest.mount.clone(), guest.wake.clone())?;
        let session = Session::new(host, guest.wake.clone());
        let result = session.resume(&guest.state, &events, BOOT)
            .and_then(|()| session.probe_gpu(&guest.state, &events, BOOT, None));
        session.host.close();
        drop(guard);
        let crash = owner.stop();
        drop(owner);
        if let Err(e) = result {
            let tail = console.map_or_else(Vec::new, ConsoleTail::finish);
            return Err(io::Error::other(crash_reports::vm_report("GPU probe", &[], &e.to_string(), crash.as_deref(), &tail)));
        }
        Ok(())
    }
}

/// Only a private boot has stable DMA backing. A cold grant never takes
/// the warm CPU machine, mutates a template or inherits shared GPU frames.
struct ExclusiveBoot {
    ready: Box<dyn Fn() -> bool + Send + Sync>,
    acquire: Box<dyn Fn(&str, u64) -> Result<Arc<Guest>, String> + Send + Sync>,
}

struct Prepared {
    backend: Box<dyn VmLeaseBackend>,
    /// The boot allowance used to size guest RAM and the optional GPU.
    bytes: u64,
    /// RAM needed if the guest writes every block in its private disk.
    overlay: u64,
    template: bool,
    gpu: Option<Arc<GpuBoot>>,
}

impl Prepared {
    fn ram(&self) -> u64 { BuildGuest::ram_bytes(cpu_budget(self.bytes, self.gpu.is_some())) }

    fn reservation(&self) -> u64 {
        // Reuse the disk allowance already in the boot budget. A large
        // target consumes more host RAM, never the guest's advertised RAM.
        let cpu = cpu_budget(self.bytes, self.gpu.is_some());
        self.bytes.saturating_add(self.overlay.saturating_sub(cpu - self.ram()))
    }

    fn slots(&self, budget: Budget) -> u32 {
        // One handle and the immutable backing stay with a template.
        // An unfrozen guest is consumed whole and cannot be shared.
        if !self.template { return u32::from(self.reservation() <= budget.total.saturating_sub(RESERVE)); }
        let count = budget.total.saturating_sub(RESERVE + self.ram()) / self.reservation();
        count.min((makepad_os_core::hv::HV_MAX_VMS - 1) as u64) as u32
    }

    fn admit(&self, budget: Budget, held: u64) -> Result<(), String> {
        if self.bytes == 0 || self.bytes > budget.size() { return Err("busy: VM budget changed".into()); }
        if held >= self.reservation().saturating_mul(self.slots(budget) as u64) { return Err("busy: all VM slots reserved".into()); }
        // Warm RAM is already committed. Two simultaneous clones can
        // both be nearly free at admission, then dirty all their private RAM.
        let resident = if self.template { 0 } else { self.ram() };
        budget.admit(held.saturating_add(self.reservation().saturating_sub(resident)))
    }
}

/// A warm guest is consumed by its first lease. A template gives each
/// lease private RAM and a separate writable view of the same disk base.
struct Pool {
    budget: Arc<dyn Fn() -> Budget + Send + Sync>,
    prepare: Arc<dyn Fn(u64) -> io::Result<Prepared> + Send + Sync>,
    ready: Arc<Mutex<Option<Prepared>>>,
    warming: Arc<AtomicBool>,
}

impl Pool {
    fn boot(budget: Arc<dyn Fn() -> Budget + Send + Sync>,
        prepare: impl Fn(u64) -> io::Result<Prepared> + Send + Sync + 'static) -> io::Result<Self> {
        let initial = budget();
        let bytes = initial.size();
        // Keep the probed pool in the idle path through startup memory
        // pressure. A failed image boot is still reported to the caller.
        let vm = match initial.admit(bytes) {
            Ok(()) => Some(prepare(bytes)?),
            Err(reason) => {
                eprintln!("[devhub] VM boot deferred: {reason}");
                None
            }
        };
        Ok(Self { budget, prepare: Arc::new(prepare), ready: Arc::new(Mutex::new(vm)), warming: Arc::default() })
    }

    fn gpu_ready(&self, vm: &Prepared, budget: Budget) -> bool {
        let Some(gpu) = &vm.gpu else { return false };
        vm.template && !self.warming.load(Ordering::Acquire) && gpu.verified.get() == Some(&true)
            && vm.bytes <= budget.size() && budget.admit(vm.reservation()).is_ok() && vm.backend.healthy() && (gpu.healthy)()
    }

    fn verify_gpu(&self, vm: &Prepared, budget: Budget) {
        let Some(gpu) = &vm.gpu else { return };
        if !vm.template || gpu.verified.get().is_some() || !(gpu.healthy)()
            || budget.admit(vm.reservation()).is_err() || self.warming.swap(true, Ordering::AcqRel) { return; }
        let (gpu, warming) = (gpu.clone(), self.warming.clone());
        if let Err(e) = std::thread::Builder::new().name("devhub-gpu-probe".into()).spawn(move || {
            let result = gpu.verify();
            let _ = gpu.verified.set(result.is_ok());
            if let Err(e) = result { eprintln!("[devhub] GPU template unavailable: {e}"); }
            warming.store(false, Ordering::Release);
        }) {
            self.warming.store(false, Ordering::Release);
            eprintln!("[devhub] GPU probe worker: {e}");
        }
    }

    fn replenish(&self, budget: Budget) {
        let bytes = budget.size();
        if budget.admit(bytes).is_err() || self.warming.swap(true, Ordering::AcqRel) { return; }
        let (ready, prepare, warming) = (self.ready.clone(), self.prepare.clone(), self.warming.clone());
        if let Err(e) = std::thread::Builder::new().name("devhub-boot".into()).spawn(move || {
            let result = prepare(bytes).map(|vm| *ready.lock().unwrap() = Some(vm));
            warming.store(false, Ordering::Release);
            match result {
                Ok(()) => eprintln!("[devhub] VM pool replenished, reservation {bytes} bytes"),
                Err(e) => eprintln!("[devhub] VM boot: {e}"),
            }
        }) {
            self.warming.store(false, Ordering::Release);
            eprintln!("[devhub] VM worker: {e}");
        }
    }
}

impl VmLeaseBackend for Pool {
    fn reserve(&self, held: u64) -> Result<u64, String> {
        let budget = (self.budget)();
        let ready = self.ready.try_lock().map_err(|_| "busy: VM pool")?;
        let Some(vm) = ready.as_ref() else {
            if held == 0 { self.replenish(budget); }
            return Err("busy: preparing a VM".into());
        };
        // A larger idle allowance does not enlarge an existing guest.
        vm.admit(budget, held)?;
        Ok(vm.reservation())
    }

    fn capacity(&self, held: u64, exclusive: Option<&ExclusiveBoot>) -> Option<(f64, VmPool)> {
        let ready = self.ready.try_lock().ok()?;
        let vm = ready.as_ref()?;
        let budget = (self.budget)();
        if vm.bytes == 0 || vm.bytes > budget.size() { return None; }
        let slots = vm.slots(budget);
        if slots == 0 { return None; }
        let venus = vm.template && vm.gpu.as_ref().is_some_and(|g| g.verified.get() == Some(&true));
        let mut pool = VmPool::new(slots, vm.reservation() as f64 / GIB as f64, venus, exclusive.is_some());
        pool.cpu_ready = !self.warming.load(Ordering::Acquire) && vm.backend.healthy()
            && vm.admit(budget, held).is_ok();
        pool.venus_ready = self.gpu_ready(vm, budget);
        pool.exclusive_ready = held == 0 && !self.warming.load(Ordering::Acquire)
            && budget.admit(vm.reservation()).is_ok() && exclusive.is_some_and(|p| (p.ready)());
        Some((vm.ram() as f64 / GIB as f64, pool))
    }

    fn acquire_gpu(&self, lease: &str) -> Result<Arc<Guest>, String> {
        let ready = self.ready.try_lock().map_err(|_| "busy: VM pool")?;
        let vm = ready.as_ref().filter(|vm| self.gpu_ready(vm, (self.budget)())).ok_or("busy: VM GPU unavailable")?;
        let gpu = vm.gpu.as_ref().ok_or("VM GPU unavailable")?;
        Disposable::spawn(lease, BOOT, gpu.crashes.clone(), GuestSetup::Gpu, gpu.open.clone())
    }

    fn idle(&self) {
        if self.warming.load(Ordering::Acquire) { return; }
        let budget = (self.budget)();
        let mut ready = self.ready.lock().unwrap();
        if budget.free < RECLAIM || ready.as_ref().is_some_and(|v| v.bytes > budget.size() || !v.backend.healthy()) {
            ready.take();
        }
        if let Some(vm) = ready.as_ref() {
            self.verify_gpu(vm, budget);
        } else if budget.free >= budget.size() + RECLAIM {
            self.replenish(budget);
        }
    }

    fn acquire(&self, lease: &str) -> Result<Arc<Guest>, String> {
        if self.warming.load(Ordering::Acquire) { return Err("busy: preparing a VM".into()); }
        let budget = (self.budget)();
        let mut ready = self.ready.lock().unwrap();
        if ready.as_ref().is_some_and(|v| v.bytes > budget.size() || budget.free < RESERVE) {
            ready.take();
        }
        let Some(vm) = ready.as_ref() else {
            budget.admit(budget.size())?;
            self.replenish(budget);
            return Err("busy: preparing a VM".into());
        };
        vm.admit(budget, 0)?;
        let guest = vm.backend.acquire(lease);
        if !vm.template || guest.is_err() { ready.take(); }
        guest
    }
}

impl VmRunner {
    pub(super) fn cores(&self) -> u32 { self.cores }

    /// A busy pool keeps its last measured shape so a waiting request
    /// stays eligible, but cannot obtain a grant from a stale reading.
    pub(super) fn capacity(&self) -> Option<(f64, VmPool)> {
        let mut previous = self.previous.try_lock().ok()?;
        if let Ok(leases) = self.leases.try_lock() {
            let held = leases.values().fold(0u64, |sum, l| sum.saturating_add(l.reserved));
            if let Some((ram, mut pool)) = self.backend.capacity(held, self.exclusive.as_ref()) {
                pool.venus_ready &= leases.is_empty();
                pool.cpu_ready &= leases.len() < pool.slots as usize && leases.values().all(|l| l.gpu == VmGpu::None);
                *previous = Some((ram, pool));
                return *previous;
            }
        }
        previous.map(|(ram, p)| (ram, VmPool { cpu_ready: false, venus_ready: false, exclusive_ready: false, ..p }))
    }

    pub(super) fn idle(&self) {
        if let Ok(leases) = self.leases.try_lock() {
            if leases.is_empty() { self.backend.idle(); }
        }
    }
}

/// `Err` inside says why this node has no VM: no hypervisor, or what `images` misses.
fn probe<T>(create: impl FnOnce() -> Result<T, makepad_agent_vm::vmm::VmmError>, images: impl FnOnce() -> Result<(), String>) -> io::Result<Result<(), String>> {
    match create() {
        Ok(vm) => drop(vm),
        Err(makepad_agent_vm::vmm::VmmError::Hv(-38)) => return Ok(Err("no hypervisor: this boot has no EL2, SVM or VT-x for guests".into())),
        Err(e) => return Err(io::Error::other(format!("vm_create: {e:?}"))),
    }
    Ok(images())
}

#[cfg(not(test))]
pub use provision::Factory;

#[cfg(not(test))]
pub(super) use provision::provision;

#[cfg(not(test))]
mod provision {
    use super::*;
    use makepad_agent_vm::vmm::{HypervisorBackend, VmmError, cow_block::{CowDisk, RamDelta},
        virtio_blk::{BlockBackend, StoreExtentIo, StoreExtentBackend}};
    use makepad_os_core::abi::KernelPalTable;
    use makepad_os_core::store::{VM_ROOTFS_EXTENT_ID as ROOT, VM_TARGET_EXTENT_ID as TARGET};

    pub type Factory = Box<dyn Fn() -> Result<Box<dyn HypervisorBackend + Send>, VmmError> + Send + Sync>;
    type Target = CowDisk<StoreExtentBackend<Store>, RamDelta>;

    #[derive(Clone)]
    struct Store {
        pal: &'static KernelPalTable,
    }

    impl StoreExtentIo for Store {
        fn read_blocks(&mut self, lba: u64, dst: &mut [u8]) -> bool {
            (self.pal.store_read_ext)(lba, dst.as_mut_ptr(), dst.len()) == 0
        }

        // The build service has read-only handles to both provisioned extents.
        fn write_blocks(&mut self, _: u64, src: &[u8], _: bool) -> bool {
            src.is_empty()
        }
    }

    struct Images {
        pal: &'static KernelPalTable,
        cores: u32,
        create: Factory,
        gpu: Option<GpuHost>,
        crashes: Crashes,
    }

    impl Images {
        fn disk(pal: &'static KernelPalTable, id: u64) -> io::Result<StoreExtentBackend<Store>> {
            let (mut lba, mut blocks, mut len) = (0, 0, 0);
            if (pal.store_find_extent)(id, &mut lba, &mut blocks, &mut len) != 0 || len < 512 {
                return Err(io::Error::new(io::ErrorKind::NotFound, "missing VM disk"));
            }
            StoreExtentBackend::new(Store { pal }, lba, blocks, len)
                .ok_or_else(|| io::Error::other("invalid VM extent"))
        }

        fn target(&self) -> io::Result<(Target, u64)> {
            CowDisk::with_full_overlay(Self::disk(self.pal, TARGET)?)
                .ok_or_else(|| io::Error::other("invalid VM target overlay size"))
        }

        fn guest(&self, ram: u64, mount: &BuildMounts, target: impl BlockBackend + 'static) -> io::Result<BuildGuest> {
            if ram < makepad_agent_vm::vmm::guest_mem::RAM_MIN { return Err(io::Error::other("insufficient VM RAM")); }
            Ok(BuildGuest::new(ram, self.cores,
                Box::new(Self::disk(self.pal, ROOT)?), Box::new(target), &mount.source, &mount.lease))
        }

        fn images() -> io::Result<(Vec<u8>, Option<Vec<u8>>)> {
            let kernel = std::fs::read(BuildGuest::KERNEL)?;
            let initrd = match std::fs::read("/vm/initrd") {
                Ok(data) => Some(data),
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => return Err(e),
            };
            Ok((kernel, initrd))
        }

        fn gpu_boot(_pal: &'static KernelPalTable) -> Option<GpuHost> {
            #[cfg(any(
                all(target_arch = "aarch64", feature = "gpu-apple-agx"),
                all(target_arch = "x86_64", feature = "gpu-pci"),
            ))]
            if crate::pal_hypervisor::PalHypervisor::supports_frames(_pal)
                && (cfg!(target_arch = "aarch64") || makepados_vm::healthy())
            {
                return Some(GpuHost { healthy: makepados_vm::healthy, attach: makepados_vm::attach_venus });
            }
            None
        }

        #[cfg(all(target_arch = "x86_64", feature = "gpu-pci"))]
        fn exclusive(self: &Arc<Self>, budget: Arc<dyn Fn() -> Budget + Send + Sync>) -> Option<ExclusiveBoot> {
            use crate::{gpu_registry::GPU_REGISTRY, pal_hypervisor::PalHypervisor};
            let registry = GPU_REGISTRY.get()?;
            let candidates = PalHypervisor::pci_candidates(self.pal, registry);
            if candidates.is_empty() { return None; }
            let eligible = candidates.clone();
            let images = self.clone();
            Some(ExclusiveBoot {
                ready: Box::new(move || eligible.iter().any(|&i| registry.exclusive_available(i))),
                acquire: Box::new(move |lease, bytes| {
                    budget().admit(bytes)?;
                    let reserved = candidates.iter().find_map(|&i| registry.try_exclusive_vm(i).ok())
                        .ok_or("busy: no isolated PCI GPU available")?;
                    let adapter = registry.pci(reserved.index()).ok_or("PCI adapter disappeared")?;
                    let setup = GuestSetup::Exclusive(adapter.desc.vendor_id, adapter.desc.device_id);
                    let images = images.clone();
                    Disposable::start(lease, BOOT, images.crashes.clone(), setup, move |id, mount, wake, state| {
                        let (kernel, initrd) = Self::images()?;
                        state.active()?;
                        let (target, overlay) = images.target()?;
                        let guest = images.guest(exclusive_ram(bytes, overlay), &mount, target)?;
                        let hv = PalHypervisor::create_exclusive(images.pal, reserved, state.stop.clone())
                            .map_err(|e| io::Error::other(format!("private VM: {e:?}")))?;
                        let mut vm = guest.boot(Box::new(hv), &kernel, initrd.as_deref())?;
                        state.arm(Box::new(StopVm(vm.machine().clone())))?;
                        let console = vm.take_console().map(ConsoleTail::follow).transpose()?;
                        let connect = || {
                            let transport = vm.accept_agent(BOOT)?.ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "PCI guest agent"))?;
                            state.active()?;
                            let host = HostSession::start(transport, BuildGuest::proxy(), wake)?;
                            BuildGuest::seed(&host, 1)?;
                            Ok::<_, io::Error>(host)
                        };
                        match connect() {
                            Ok(host) => Ok(CloneSession { guard: None, host, owner: Box::new(vm), console }),
                            Err(e) => {
                                if state.active().is_ok() {
                                    let report = Postmortem { guest: format!("lease {id}"), owner: Some(Box::new(vm)),
                                        console, crashes: images.crashes.clone() };
                                    report.file(&[], &format!("PCI VM boot: {e}"));
                                }
                                Err(e)
                            }
                        }
                    })
                }),
            })
        }

        fn prepare(self: &Arc<Self>, bytes: u64) -> io::Result<Prepared> {
            let (kernel, initrd) = Self::images()?;
            let cpu = cpu_budget(bytes, self.gpu.is_some());
            let ram = BuildGuest::ram_bytes(cpu);
            let boot = || {
                let mount = BuildMounts::default();
                let (target, overlay) = self.target()?;
                eprintln!("[devhub] VM guest RAM {ram} bytes, target {} bytes, private disk reservation {overlay} bytes", target.len());
                let target = Arc::new(Mutex::new(target));
                let guest = self.guest(ram, &mount, target.clone())?;
                let hv = (self.create)().map_err(|e| io::Error::other(format!("vm_create: {e:?}")))?;
                let vm = guest.boot(hv, &kernel, initrd.as_deref())?;
                Ok::<_, io::Error>((vm, mount, target, overlay))
            };
            let (vm, mount, target, overlay) = boot()?;
            let (mut vm, mount, overlay) = if self.pal.version >= 15 {
                match vm.freeze(BOOT).and_then(|template| { template.check_clone()?; Ok(template) }) {
                    Ok(template) => {
                        // The block worker saves the transport and disk identity only.
                        // Its quiesced overlay belongs beside the frozen RAM.
                        let frozen = Arc::try_unwrap(target).map_err(|_| io::Error::other("VM target still active"))?
                            .into_inner().map_err(|_| io::Error::other("VM target failed"))?;
                        let template = Arc::new(template);
                        let images = self.clone();
                        let frozen = Arc::new(frozen);
                        let devices = move |_: &str, mount: BuildMounts| Ok(images.guest(ram, &mount, frozen.fork())?.devices);
                        let runner = VmRunner::from_template(template.clone(), devices.clone(), BOOT);
                        let gpu = self.gpu.map(|host| Arc::new(GpuBoot {
                            healthy: Box::new(host.healthy), verified: OnceLock::new(), crashes: self.crashes.clone(),
                            open: VmRunner::template_opener(template, devices, move |hv, machine, bridge| {
                                (host.attach)(hv, machine, bridge, bytes - cpu)
                            }),
                        }));
                        let crashes = self.crashes.clone();
                        runner.on_crash(move |report| { if let Some(sink) = crashes.sink.get() { sink(report); } });
                        return Ok(Prepared { backend: runner.backend, bytes, overlay, template: true, gpu });
                    }
                    Err(e) => {
                        eprintln!("[devhub] template unavailable, booting warm: {e}");
                        drop((mount, target));
                        let (vm, mount, _, overlay) = boot()?;
                        (vm, mount, overlay)
                    }
                }
            } else { (vm, mount, overlay) };
            let console = vm.take_console().map(ConsoleTail::follow).transpose()?;
            let transport = vm.accept_agent(BOOT)?.ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "guest agent"))?;
            let guard = StopVm(vm.machine().clone());
            let owner = Postmortem { guest: "the warm guest".into(), owner: Some(Box::new(vm)), console, crashes: self.crashes.clone() };
            let runner = VmRunner::start_warm(owner, Some(mount), guard, transport, BuildGuest::proxy())?;
            Ok(Prepared { backend: runner.backend, bytes: cpu, overlay, template: false, gpu: None })
        }
    }

    /// The provisioned images, or which one is missing.
    fn check_images(pal: &'static KernelPalTable) -> Result<(), String> {
        if !std::path::Path::new(BuildGuest::KERNEL).is_file() { return Err(format!("no guest kernel at {}", BuildGuest::KERNEL)); }
        for (name, id) in [("root", ROOT), ("target", TARGET)] {
            Images::disk(pal, id).map_err(|e| format!("no VM {name} disk in the store ({e})"))?;
        }
        Ok(())
    }

    /// `None`, with the reason in the log, on a node that has no VM to offer.
    pub(in super::super) fn provision(pal: &'static KernelPalTable, create: Factory, sources: Arc<super::super::LeaseSources>,
        compiling: impl Fn() -> bool + Send + Sync + 'static) -> io::Result<Option<VmRunner>> {
        let crashes = Crashes::new(CrashDir::system());
        let mut backend_max = 0;
        if let Err(why) = probe(|| {
            let mut machine = create()?;
            backend_max = machine.caps()?.max_vcpus;
            Ok(machine)
        }, || check_images(pal))? {
            eprintln!("[devhub] no VM: {why}");
            return Ok(None);
        }
        let budget = move || Budget {
            total: pal.total_ram_bytes,
            free: (pal.free_frames)().saturating_mul(pal.page_size),
            compiling: compiling(),
        };
        let initial = budget();
        let minimum = Budget { compiling: true, ..initial }.size();
        let gpu = Images::gpu_boot(pal);
        let gpu = if gpu.is_some() && !drives_gpu(&std::fs::read(BuildGuest::KERNEL)?) {
            eprintln!("[devhub] VM: the guest kernel has no virtio_gpu, so its GPU share stays guest RAM");
            None
        } else { gpu };
        let ram = BuildGuest::ram_bytes(cpu_budget(minimum, gpu.is_some()));
        let cores = guest_cpus(BuildGuest::vcpus(pal.cpu_count, backend_max, ram), pal.cpu_count, cfg!(target_arch = "aarch64"));
        if cores == 0 {
            eprintln!("[devhub] no VM: insufficient RAM: {} MiB in total leave a guest {} MiB, which needs {} MiB",
                initial.total >> 20, ram >> 20, makepad_agent_vm::vmm::guest_mem::RAM_MIN >> 20);
            return Ok(None);
        }
        eprintln!("[devhub] VM: {} MiB guest RAM, {cores} vCPUs of {} cores", ram >> 20, pal.cpu_count);
        let images = Arc::new(Images { pal, create, cores, gpu, crashes: crashes.clone() });
        let budget: Arc<dyn Fn() -> Budget + Send + Sync> = Arc::new(budget);
        #[cfg(all(target_arch = "x86_64", feature = "gpu-pci"))]
        let exclusive = images.exclusive(budget.clone());
        let pool = Pool::boot(budget, move |bytes| images.prepare(bytes))?;
        let mut runner = VmRunner::new(pool, crashes);
        #[cfg(all(target_arch = "x86_64", feature = "gpu-pci"))]
        { runner.exclusive = exclusive; }
        runner.sources = Some(sources);
        runner.cores = cores;
        Ok(Some(runner))
    }
}

struct Warm(Arc<Guest>);

impl VmLeaseBackend for Warm {
    fn healthy(&self) -> bool { self.0.session().is_ok() }

    fn acquire(&self, _: &str) -> Result<Arc<Guest>, String> {
        // Only the backend and its current lease hold the guest. The
        // permanent event worker holds the session separately.
        if Arc::strong_count(&self.0) != 1 { return Err("warm VM already leased".into()); }
        self.0.session()?;
        Ok(self.0.clone())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GuestSetup {
    SeedOnly, Build, Gpu,
    #[cfg(all(target_arch = "x86_64", feature = "gpu-pci"))]
    Exclusive(u16, u16),
}

struct Disposable {
    open: Arc<CloneVm>,
    timeout: Duration,
    setup: GuestSetup,
    crashes: Crashes,
}

impl VmLeaseBackend for Disposable {
    fn acquire(&self, lease: &str) -> Result<Arc<Guest>, String> {
        Self::spawn(lease, self.timeout, self.crashes.clone(), self.setup, self.open.clone())
    }
}

impl Disposable {
    fn spawn(lease: &str, timeout: Duration, crashes: Crashes, setup: GuestSetup, open: Arc<CloneVm>) -> Result<Arc<Guest>, String> {
        Self::start(lease, timeout, crashes, setup, move |id, mount, wake, _| open(id, mount, wake))
    }

    fn start(lease: &str, timeout: Duration, crashes: Crashes, setup: GuestSetup,
        open: impl FnOnce(&str, BuildMounts, Wake, &State) -> io::Result<CloneSession> + Send + 'static) -> Result<Arc<Guest>, String> {
        let lease = lease.to_string();
        let (guest, events) = Guest::new(BuildMounts::default());
        let (state, wake, mount) = (guest.state.clone(), guest.wake.clone(), guest.mount.clone());
        std::thread::Builder::new().name("devhub-clone".into()).spawn(move || {
            // Restore, resume and eventual vCPU joins all belong to this
            // worker. A slow guest cannot stall the lease dispatcher.
            if state.stop.load(Ordering::Acquire) { return; }
            let CloneSession { guard, host, owner, console } = match open(&lease, mount, wake.clone(), &state) {
                Ok(clone) => clone,
                Err(e) => {
                    state.release();
                    eprintln!("[devhub] VM start failed for {lease}: {e}");
                    let _ = state.ready.set(Err(format!("VM start: {e}")));
                    return;
                }
            };
            if let Some(guard) = guard {
                if state.arm(guard).is_err() { return; }
            }
            let session = Arc::new(Session::new(host, wake));
            let postmortem = Postmortem { guest: format!("lease {lease}"), owner: Some(owner), console, crashes };
            let resumed = session.resume(&state, &events, timeout).and_then(|()| {
                match setup {
                    GuestSetup::Gpu => session.probe_gpu(&state, &events, timeout, None)?,
                    #[cfg(all(target_arch = "x86_64", feature = "gpu-pci"))]
                    GuestSetup::Exclusive(vendor, device) => session.probe_gpu(&state, &events, timeout, Some((vendor, device)))?,
                    GuestSetup::SeedOnly | GuestSetup::Build => {}
                }
                if setup != GuestSetup::SeedOnly { session.mount_filesystems(&state, &events, timeout)?; }
                Ok(())
            });
            match resumed {
                Ok(()) => {
                    let _ = state.ready.set(Ok(session.clone()));
                    if setup != GuestSetup::SeedOnly { eprintln!("[devhub] {lease}: VM mounted"); }
                    session.serve(&state, events, postmortem);
                }
                Err(e) => {
                    // A guest that never came up is reported too, unless its lease ended first.
                    let why = format!("VM resume: {e}");
                    eprintln!("[devhub] VM start failed for {lease}: {why}");
                    if !state.stop.load(Ordering::Acquire) { postmortem.file(&[], &why); }
                    let _ = state.ready.set(Err(why));
                }
            }
            state.release();
        }).map_err(|e| e.to_string())?;
        Ok(guest)
    }
}

#[derive(Default)]
struct State {
    ready: OnceLock<Result<Arc<Session>, String>>,
    guard: Mutex<Option<VmGuard>>,
    stop: Arc<AtomicBool>,
}

impl State {
    fn active(&self) -> io::Result<()> {
        if self.stop.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "VM lease ended"));
        }
        Ok(())
    }

    fn arm(&self, guard: VmGuard) -> io::Result<()> {
        let mut slot = self.guard.lock().unwrap();
        self.active()?;
        *slot = Some(guard);
        Ok(())
    }

    fn release(&self) {
        let guard = self.guard.lock().unwrap().take();
        drop(guard);
    }
}

struct Guest {
    mount: BuildMounts,
    state: Arc<State>,
    wake: Wake,
}

impl Guest {
    fn new(mount: BuildMounts) -> (Arc<Self>, Receiver<()>) {
        // Coalescing notifications is safe: the actual events stay in
        // HostSession's bounded queues until the worker takes them.
        let (tx, events) = sync_channel(1);
        let wake = Arc::new(move || { let _ = tx.try_send(()); });
        (Arc::new(Self { mount, state: Arc::default(), wake }), events)
    }

    fn session(&self) -> Result<&Arc<Session>, String> {
        let session = self.state.ready.get().ok_or("VM waiting for ResumeAck")?.as_ref().map_err(Clone::clone)?;
        if session.host.is_closed() { return Err("VM session closed".into()); }
        Ok(session)
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        self.state.stop.store(true, Ordering::Release);
        let _ = self.state.ready.set(Err("VM lease ended".into()));
        self.state.release();
        self.mount.lease.release();
        self.mount.source.release();
        (self.wake)();
    }
}

struct Job {
    key: RunId,
    told: Option<std::path::PathBuf>,
    exit: OnceLock<i32>,
}

struct Stream {
    job: Arc<Job>,
    log: Arc<File>,
    signal: Option<i32>,
}

impl Stream {
    fn finish(self, code: i32) {
        let flushed = self.log.as_ref().flush();
        drop(self.log);
        let code = if flushed.is_ok() { code } else { -1 };
        let _ = self.job.exit.set(code);
        eprintln!("[devhub] VM stream {} exited {code}", self.job.key.id);
    }
}

#[derive(Default)]
struct Streams {
    live: HashMap<u32, Stream>,
    retry: HashMap<u32, i32>,
}

struct Session {
    host: HostSession,
    streams: Mutex<Streams>,
    wake: Wake,
}

impl Session {
    fn new(host: HostSession, wake: Wake) -> Self {
        Self { host, streams: Mutex::default(), wake }
    }

    fn resume(&self, state: &State, events: &Receiver<()>, timeout: Duration) -> io::Result<()> {
        self.wait_ack(state, events, timeout, "ResumeAck", |event| match event {
            SessionEvent::ResumeAck { rng_ok: true, .. } if !self.host.awaiting_resume() => Some(Ok(())),
            SessionEvent::ResumeAck { .. } => Some(Err(io::Error::other("ResumeAck rejected"))),
            _ => None,
        })
    }

    fn probe_gpu(&self, state: &State, events: &Receiver<()>, timeout: Duration, pci: Option<(u16, u16)>) -> io::Result<()> {
        match pci {
            None => self.host.probe_gpu(),
            Some((vendor, device)) => self.host.probe_pci_gpu(vendor, device),
        }.map_err(|e| io::Error::other(format!("probe GPU: {e:?}")))?;
        self.wait_ack(state, events, timeout, "GpuAck", |event| match event {
            SessionEvent::GpuAck { ok: true, .. } => Some(Ok(())),
            SessionEvent::GpuAck { reason, .. } => Some(Err(io::Error::other(format!("guest GPU: {reason}")))),
            _ => None,
        })
    }

    fn mount_filesystems(&self, state: &State, events: &Receiver<()>, timeout: Duration) -> io::Result<()> {
        for &(tag, path, read_only) in BUILD_MOUNTS {
            self.host.mount_workspace(tag, path, read_only)
                .map_err(|e| io::Error::other(format!("mount {path}: {e:?}")))?;
            self.wait_ack(state, events, timeout, "MountAck", |event| match event {
                SessionEvent::MountAck { ok: true, .. } => Some(Ok(())),
                SessionEvent::MountAck { reason, .. } => Some(Err(io::Error::other(format!("mount {path}: {reason}")))),
                _ => None,
            })?;
        }
        Ok(())
    }

    fn wait_ack(&self, state: &State, events: &Receiver<()>, timeout: Duration, name: &str,
        accept: impl Fn(SessionEvent) -> Option<io::Result<()>>) -> io::Result<()> {
        let started = Instant::now();
        loop {
            let left = timeout.saturating_sub(started.elapsed());
            if left.is_zero() { return Err(io::Error::other(format!("{name} timed out"))); }
            if state.stop.load(Ordering::Acquire) || self.host.is_closed() {
                return Err(io::Error::other(format!("closed before {name}")));
            }
            if let Some(event) = self.host.try_session_event() {
                if let Some(result) = accept(event) { return result; }
                continue;
            }
            // The same transport reader feeds both bounded queues.
            if self.host.try_event().is_none() {
                let _ = events.recv_timeout(left);
            }
        }
    }

    /// Serves the guest's events until its lease ends or it closes. A close the lease did not
    /// ask for is the guest's death: its report goes to each live run's log before they end.
    fn serve(&self, state: &State, events: Receiver<()>, postmortem: Postmortem) {
        let mut closed = false;
        while !state.stop.load(Ordering::Acquire) {
            let retry = self.retry_signals();
            match self.host.try_event() {
                Some(HostEvent::PtyOut { stream_id, data }) => {
                    let log = self.streams.lock().unwrap().live.get(&stream_id).map(|s| s.log.clone());
                    let Some(log) = log else { continue };
                    if let Err(e) = log.as_ref().write_all(&data) {
                        eprintln!("[devhub] VM log: {e}");
                        self.signal(stream_id, true);
                        self.finish(stream_id, -1);
                    }
                }
                Some(HostEvent::Exit { stream_id, code, .. }) => self.finish(stream_id, code),
                Some(HostEvent::Closed { .. }) => {
                    closed = true;
                    break;
                }
                Some(HostEvent::Surface | HostEvent::Pong { .. }) => {}
                None if retry => { let _ = events.recv_timeout(Duration::from_millis(10)); }
                None => { if events.recv().is_err() { break; } }
            }
        }
        self.host.close();
        let streams = std::mem::take(&mut *self.streams.lock().unwrap());
        if closed && !state.stop.load(Ordering::Acquire) {
            let mut runs: Vec<u32> = streams.live.keys().copied().collect();
            runs.sort_unstable();
            let report = postmortem.file(&runs, "its agent stream closed while its lease held it");
            for stream in streams.live.values() {
                if let Err(e) = stream.log.as_ref().write_all(report.as_bytes()) { eprintln!("[devhub] VM log: {e}"); }
            }
        }
        for (_, stream) in streams.live { stream.finish(-1); }
    }

    fn spawn(&self, job: Arc<Job>, log: File, request: &SpawnRequest) -> Result<(), String> {
        let mut streams = self.streams.lock().unwrap();
        self.host.spawn_agent(job.key.id, request).map_err(|e| format!("VM spawn: {e:?}"))?;
        streams.live.insert(job.key.id, Stream { job, log: Arc::new(log), signal: None });
        Ok(())
    }

    fn signal(&self, id: u32, hard: bool) -> bool {
        let mut streams = self.streams.lock().unwrap();
        let Some(stream) = streams.live.get_mut(&id) else { return false };
        let signal = if hard { SIGKILL } else { SIGTERM };
        if stream.signal == Some(SIGKILL) || stream.signal == Some(signal) { return true; }
        stream.signal = Some(signal);
        match self.host.signal(id, signal) {
            Ok(()) => { streams.retry.remove(&id); }
            Err(SendError::Full) => {
                streams.retry.insert(id, signal);
                (self.wake)();
            }
            Err(_) => return false,
        }
        true
    }

    // Only while the supervisor's control queue is saturated. A hard
    // stop supersedes a pending TERM, even if the lease has since ended.
    fn retry_signals(&self) -> bool {
        let mut streams = self.streams.lock().unwrap();
        streams.retry.retain(|&id, signal| self.host.signal(id, *signal) == Err(SendError::Full));
        !streams.retry.is_empty()
    }

    fn finish(&self, id: u32, code: i32) {
        let stream = self.streams.lock().unwrap().live.remove(&id);
        if let Some(stream) = stream { stream.finish(code); }
    }
}

struct Lease {
    gpu: VmGpu,
    reserved: u64,
    guest: Arc<Guest>,
    ids: Vec<u32>,
}

pub struct VmRunner {
    cores: u32,
    sources: Option<Arc<super::LeaseSources>>,
    backend: Box<dyn VmLeaseBackend>,
    exclusive: Option<ExclusiveBoot>,
    previous: Mutex<Option<(f64, VmPool)>>,
    leases: Mutex<HashMap<String, Lease>>,
    jobs: Mutex<HashMap<u32, (Arc<Job>, Arc<Session>)>>,
    crashes: Crashes,
}

impl VmRunner {
    fn new(backend: impl VmLeaseBackend + 'static, crashes: Crashes) -> Self {
        Self { cores: 1, sources: None, backend: Box::new(backend), exclusive: None, previous: Mutex::default(), leases: Mutex::default(), jobs: Mutex::default(), crashes }
    }

    /// Keep a provisioned build guest and its transport until node shutdown.
    pub fn warm(guard: impl Send + 'static, transport: HostTransport, proxy: Arc<EgressProxy>) -> io::Result<Self> {
        Self::warm_with(Crashes::new(CrashDir::system()), None, guard, transport, proxy)
    }

    fn warm_with(crashes: Crashes, mount: Option<BuildMounts>, guard: impl Send + 'static, transport: HostTransport, proxy: Arc<EgressProxy>) -> io::Result<Self> {
        let owner = Postmortem { guest: "the warm guest".into(), owner: None, console: None, crashes };
        Self::start_warm(owner, mount, guard, transport, proxy)
    }

    fn start_warm(postmortem: Postmortem, mount: Option<BuildMounts>, guard: impl Send + 'static, transport: HostTransport, proxy: Arc<EgressProxy>) -> io::Result<Self> {
        let mount_filesystems = mount.is_some();
        let (guest, events) = Guest::new(mount.unwrap_or_default());
        let host = HostSession::start(transport, proxy, guest.wake.clone())?;
        let session = Arc::new(Session::new(host, guest.wake.clone()));
        let state = guest.state.clone();
        if mount_filesystems {
            BuildGuest::seed(&session.host, 1)?;
            session.resume(&state, &events, BOOT)?;
            session.mount_filesystems(&state, &events, BOOT)?;
        }
        let _ = state.ready.set(Ok(session.clone()));
        let crashes = postmortem.crashes.clone();
        std::thread::Builder::new().name("devhub-warm".into()).spawn(move || {
            let _guard = guard;
            session.serve(&state, events, postmortem);
        })?;
        Ok(Self::new(Warm(guest), crashes))
    }

    /// The provider supplies a fresh disk overlay and workspace per lease.
    pub fn from_template(
        template: Arc<MakepadOsVmTemplate<DeviceBus>>,
        devices: impl Fn(&str, BuildMounts) -> io::Result<LinuxDevices> + Send + Sync + 'static,
        timeout: Duration,
    ) -> Self {
        let open = Self::template_opener(template, devices, |_, _, _| Ok(()));
        let crashes = Crashes::new(CrashDir::system());
        Self::new(Disposable { open, timeout, setup: GuestSetup::Build, crashes: crashes.clone() }, crashes)
    }

    fn template_opener(
        template: Arc<MakepadOsVmTemplate<DeviceBus>>,
        devices: impl Fn(&str, BuildMounts) -> io::Result<LinuxDevices> + Send + Sync + 'static,
        attach: impl Fn(&mut dyn HypervisorBackend, &mut Machine, &VsockBridge) -> io::Result<()> + Send + Sync + 'static,
    ) -> Arc<CloneVm> {
        Arc::new(move |lease, mount, wake| {
            let (mut vm, host) = MakepadOsVmBackend::start_from_template_with(
                &template, devices(lease, mount)?, BuildGuest::proxy(), wake, &attach)?;
            let console = vm.take_console().map(ConsoleTail::follow).transpose()?;
            Ok(CloneSession { guard: Some(Box::new(StopVm(vm.machine().clone()))), host, owner: Box::new(vm), console })
        })
    }

    /// Hands each dead guest's report to `sink` (the node's record of it) from now on.
    pub fn on_crash(&self, sink: impl Fn(CrashReport) + Send + Sync + 'static) {
        let _ = self.crashes.sink.set(Arc::new(sink));
    }

    pub fn exclusive_ready(&self) -> bool {
        self.capacity().is_some_and(|(_, p)| p.ready(VmGpu::Exclusive))
    }

    fn grant(&self, id: &str, gpu: VmGpu) -> Result<(), String> {
        let mut leases = self.leases.lock().unwrap();
        if let Some(lease) = leases.get(id) {
            return if lease.gpu == gpu { Ok(()) } else { Err("VM lease GPU requirement changed".into()) };
        }
        if (gpu != VmGpu::None && !leases.is_empty()) || leases.values().any(|l| l.gpu != VmGpu::None) {
            return Err("busy: VM GPU in use".into());
        }
        let held = leases.values().fold(0u64, |sum, l| sum.saturating_add(l.reserved));
        let reserved = self.backend.reserve(held)?;
        let guest = match gpu {
            VmGpu::None => self.backend.acquire(id)?,
            VmGpu::Venus => self.backend.acquire_gpu(id)?,
            VmGpu::Exclusive => {
                let pci = self.exclusive.as_ref().filter(|p| (p.ready)()).ok_or("busy: exclusive PCI GPU unavailable")?;
                (pci.acquire)(id, reserved)?
            }
        };
        leases.insert(id.into(), Lease { guest, gpu, reserved, ids: Vec::new() });
        Ok(())
    }

    fn lookup(&self, key: RunId) -> Option<(Arc<Job>, Arc<Session>)> {
        self.jobs.lock().unwrap().get(&key.id).filter(|(job, _)| job.key == key).cloned()
    }
}

impl Runner for VmRunner {
    fn lanes(&self) -> &[RunLane] { &[RunLane::Vm] }

    fn lease_start(&self, id: &str) -> Result<(), String> {
        self.grant(id, makepad_devhub::lease::runner::lease_vm_gpu())
    }

    fn pending(&self, lease: &str) -> Option<&'static str> {
        let leases = self.leases.lock().unwrap();
        leases.get(lease)?.guest.state.ready.get().is_none().then_some("waiting for VM resume and mounts")
    }

    fn start(&self, spec: &RunSpec) -> Result<RunId, String> {
        if spec.lane != RunLane::Vm { return Err("expected a VM run".into()); }
        let (bin, args) = spec.argv.split_first().ok_or("empty command")?;
        if bin.is_empty() { return Err("empty program".into()); }
        let mut request = SpawnRequest {
            bin: bin.clone(), args: args.to_vec(), env: spec.env.clone(),
            cwd: spec.cwd.to_str().ok_or("VM cwd must be UTF-8")?.into(), cols: 120, rows: 40,
        };
        let (guest, first) = self.leases.lock().unwrap().get(&spec.lease)
            .map(|lease| (lease.guest.clone(), lease.ids.is_empty())).ok_or("inactive VM lease")?;
        guest.session()?;
        let mut told = None;
        if let Some(sources) = &self.sources {
            let source = sources.source(spec)?;
            // Pin the checked generation, even if a later live ship publishes a new one.
            let view = source.current();
            if view.id != spec.source_id() { return Err("stale VM source".into()); }
            guest.mount.source.bind(&view.id, view.clone(), makepad_devhub::proto::wall_ms() / 1000)?;
            // The executor expands bare makepad to cargo run. Select the same
            // CLI as the shell wrapper even inside a nested Cargo workspace.
            if bin == "cargo" && makepad_devhub::lease::loaders::cargo_run_args(&spec.argv).is_some() {
                request.args.splice(1..1, ["--manifest-path".into(), format!("{BUILD_ROOT}/Cargo.toml")]);
            }
            // Only the executor selects the host directory, never a command's env.
            let tmp = spec.log.parent().filter(|p| !p.as_os_str().is_empty()).ok_or("missing VM lease directory")?;
            for dir in [makepad_devhub::lease::KEEP_DIR, "tmp", "artifacts"] {
                std::fs::create_dir_all(tmp.join(dir)).map_err(|e| e.to_string())?;
            }
            if first {
                let bin = tmp.join("bin");
                std::fs::create_dir_all(&bin).map_err(|e| e.to_string())?;
                let commands = makepad_devhub::lease::exec::shell_commands(
                    "/lease/bin".as_ref(), None, BUILD_ROOT.as_ref(), spec.unattended);
                for (name, text) in commands {
                    std::fs::write(bin.join(name), text).map_err(|e| format!("VM command {name}: {e}"))?;
                }
            }
            guest.mount.lease.bind(tmp).map_err(|e| format!("bind /lease: {e}"))?;
            told = Some(tmp.join(makepad_devhub::lease::TOLD_FILE));
            request.cwd = source.cwd;
            request.env.retain(|(k, _)| !BUILD_ENV.iter().any(|(name, _)| k == name)
                && !matches!(k.as_str(), "PWD" | "RELAX_VFS" | "RELAX_SPEC" | "RUSTUP_HOME" | "MAKEPAD_CEF_DIST_DIR"));
            request.env.push(("PWD".into(), request.cwd.clone()));
            request.env.extend(BUILD_ENV.iter().map(|&(k, v)| (k.into(), v.into())));
        }
        let log = File::options().create(true).append(true).open(&spec.log).map_err(|e| e.to_string())?;
        let mut leases = self.leases.lock().unwrap();
        let lease = leases.get_mut(&spec.lease).filter(|l| Arc::ptr_eq(&l.guest, &guest)).ok_or("VM lease ended")?;
        let session = lease.guest.session()?;
        // Never reuse a PTY id: descendants may write even after ExitStatus.
        static NEXT: AtomicU32 = AtomicU32::new(STREAM_SURFACE + 1);
        let id = NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| "VM stream ids exhausted")?;
        let key = RunId { id, start: makepad_devhub::proto::wall_ms().max(1) };
        let job = Arc::new(Job { key, told, exit: OnceLock::new() });
        session.spawn(job.clone(), log, &request)?;
        lease.ids.push(id);
        self.jobs.lock().unwrap().insert(id, (job, session.clone()));
        Ok(key)
    }

    fn poll(&self, key: RunId) -> RunPoll {
        let Some((job, _)) = self.lookup(key) else { return RunPoll::Exited(-1) };
        job.exit.get().map_or(RunPoll::Running, |&code| RunPoll::Exited(code))
    }

    fn alive(&self, key: RunId) -> bool { self.poll(key) == RunPoll::Running }

    fn activity(&self, _: RunId) -> Option<makepad_devhub::os::Activity> { None }

    fn tell(&self, key: RunId, line: &str) -> Result<(), String> {
        if line.contains(['\n', '\r', '\0']) { return Err("expected one control line".into()); }
        let (job, _) = self.lookup(key).ok_or("unknown VM run")?;
        if job.exit.get().is_some() { return Err("VM run has ended".into()); }
        let path = job.told.as_ref().ok_or("no VM lease mount")?;
        File::options().create(true).append(true).open(path)
            .and_then(|mut file| file.write_all(format!("{line}\n").as_bytes())).map_err(|e| e.to_string())
    }

    fn request_stop(&self, key: RunId) -> bool {
        self.lookup(key).is_some_and(|(_, session)| session.signal(key.id, false))
    }

    fn end(&self, key: RunId, hard: bool) {
        if let Some((_, session)) = self.lookup(key) { session.signal(key.id, hard); }
    }

    fn lease_end(&self, id: &str) {
        let Some(lease) = self.leases.lock().unwrap().remove(id) else { return };
        for stream in lease.ids {
            let run = self.jobs.lock().unwrap().remove(&stream);
            if let Some((_, session)) = run {
                session.signal(stream, true);
                session.finish(stream, -1);
            }
        }
        // Last owner for a clone; wake its worker even during resume.
        drop(lease.guest);
    }
}

// Host harness: rustc --test --edition=2021 -Dwarnings os/jit_host/src/devhub_node.rs
// with --extern for the three workspace libraries and -L for Cargo's dependency directories.
// This bypasses the resident binary's freestanding linker and PAL entry point.
#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{ActiveLeases, CompositeRunner};
    use makepad_agent_vm::supervisor::NOT_RESUMED;
    use makepad_agent_vm_proto::io::{read_frame, write_frame};
    use makepad_agent_vm_proto::{Frame, FrameDecoder, Message, STREAM_CONTROL, STREAM_PROXY_BASE};
    use makepad_devhub::os::Activity;
    use std::fs;
    use std::net::{Ipv4Addr, TcpListener, TcpStream};
    use std::path::PathBuf;
    use std::sync::mpsc::{channel, Sender};

    const STEP: Duration = Duration::from_secs(3);

    fn until<T>(mut f: impl FnMut() -> Option<T>) -> T {
        let start = Instant::now();
        loop {
            if let Some(value) = f() { return value; }
            assert!(start.elapsed() < STEP, "timed out waiting for VM worker");
            std::thread::yield_now();
        }
    }

    struct Logs(PathBuf);

    impl Logs {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("devhub-vm-{name}-{}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        /// A crash store of its own: `var` the kernel's, `cache` the guests'.
        fn crashes(&self) -> Crashes {
            Crashes::new(CrashDir::new(self.0.join("var"), self.0.join("cache")))
        }

        /// The guest reports kept so far.
        fn kept(&self) -> Vec<String> {
            let dir = CrashDir::new(self.0.join("var"), self.0.join("cache"));
            dir.pending().iter().map(|id| dir.report(id).unwrap().text).collect()
        }

        fn spec(&self, lease: &str, run: u32) -> RunSpec {
            RunSpec {
                lease: lease.into(), run, argv: vec!["cargo".into(), "test".into(), "--lib".into()],
                env: vec![("MODE".into(), "one two".into())], cwd: "/workspace/src".into(),
                log: self.0.join(format!("{lease}-{run}.log")), lane: RunLane::Vm, unattended: true,
            }
        }
    }

    impl Drop for Logs {
        fn drop(&mut self) { fs::remove_dir_all(&self.0).unwrap(); }
    }

    struct Script {
        socket: TcpStream,
        decoder: FrameDecoder,
    }

    impl Script {
        fn pair() -> (HostTransport, Self) {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            socket.set_nodelay(true).unwrap();
            socket.set_read_timeout(Some(STEP)).unwrap();
            socket.set_write_timeout(Some(STEP)).unwrap();
            let host = HostTransport::from_tcp(listener.accept().unwrap().0).unwrap();
            (host, Self { socket, decoder: FrameDecoder::new() })
        }

        fn next(&mut self) -> Frame {
            read_frame(&mut self.socket, &mut self.decoder).unwrap().expect("guest transport closed")
        }

        fn send(&mut self, stream: u32, message: Message) {
            write_frame(&mut self.socket, stream, &message).unwrap();
        }

        fn spawn(&mut self, spec: &RunSpec) -> u32 {
            let frame = self.next();
            let Message::SpawnAgent { bin, args, env, cwd, .. } = frame.message else { panic!("{frame:?}") };
            assert_eq!(bin, spec.argv[0]);
            assert_eq!(args, spec.argv[1..]);
            assert_eq!(env, spec.env);
            assert_eq!(PathBuf::from(cwd), spec.cwd);
            frame.stream_id
        }

        fn output(&mut self, stream: u32, data: &[u8]) {
            self.send(stream, Message::PtyOut { data: data.to_vec() });
        }

        fn exit(&mut self, stream: u32, code: i32) {
            self.send(stream, Message::ExitStatus { code, signal: 0 });
        }

        fn signal(&mut self, stream_id: u32, signum: i32) {
            assert_eq!(self.next(), Frame { stream_id, message: Message::Signal { signum } });
        }

        fn mounts(&mut self, writable: bool) {
            for (name, path, ro) in [("workspace", "/run/devhub/base", true), ("lease", "/lease", false)] {
                assert!(matches!(self.next(), Frame { stream_id: STREAM_CONTROL,
                    message: Message::MountWorkspace { tag, target, read_only } }
                    if tag == name && target == path && read_only == ro));
                self.send(STREAM_CONTROL, Message::MountAck { ok: ro || writable,
                    reason: if ro || writable { String::new() } else { "scratch unavailable".into() } });
            }
        }

        fn ack(&mut self, generation: u64, rng_ok: bool) {
            self.send(STREAM_CONTROL, Message::ResumeAck { generation, clock_ok: true, rng_ok });
        }
    }

    fn proxy() -> Arc<EgressProxy> { BuildGuest::proxy() }

    fn warm(logs: &Logs) -> (VmRunner, Script) {
        let (transport, guest) = Script::pair();
        (VmRunner::warm_with(logs.crashes(), None, (), transport, proxy()).unwrap(), guest)
    }

    fn exited(runner: &dyn Runner, run: RunId, expected: i32) {
        until(|| match runner.poll(run) {
            RunPoll::Running => None,
            RunPoll::Exited(code) => { assert_eq!(code, expected); Some(()) }
        });
        assert!(!runner.alive(run));
        assert_eq!(runner.poll(run), RunPoll::Exited(expected));
    }

    #[test]
    fn unavailable_hypervisor_and_missing_images_leave_the_domain_lane_alone() {
        use makepad_agent_vm::vmm::VmmError;
        let why = probe::<()>(|| Err(VmmError::Hv(-38)), || panic!("no filesystem probe")).unwrap().unwrap_err();
        assert!(why.starts_with("no hypervisor"), "{why}");
        assert!(probe::<()>(|| Err(VmmError::Hv(-12)), || Ok(())).is_err());
        let (dropped, drops) = channel();
        assert_eq!(probe(|| Ok(Guard("probe".into(), dropped)), || {
            assert_eq!(drops.try_recv().unwrap(), "probe");
            Err("no guest kernel".into())
        }).unwrap(), Err("no guest kernel".into()));
        assert_eq!(probe(|| Ok(()), || Ok(())).unwrap(), Ok(()));
        assert!(NODE_VM.get().is_none());
    }

    #[test]
    fn a_guest_without_a_gpu_driver_gets_the_whole_cpu_share() {
        use makepad_os_core::arm64::{ImageHeader, IMAGE_FLAGS_4K_ANYWHERE};
        let mut kernel = ImageHeader { code0: 0, text_offset: 0, image_size: 1 << 20, flags: IMAGE_FLAGS_4K_ANYWHERE }.encode().to_vec();
        kernel.extend_from_slice(b"\0virtio_blk\0virtio_console\0");
        assert!(!drives_gpu(&kernel));
        kernel.extend_from_slice(b"virtio_gpu\0");
        assert!(drives_gpu(&kernel));
        assert!(drives_gpu(b"a compressed x86 kernel"));
        // A 16 GiB host whose kernel keeps some for itself.
        let share = Budget { total: 15860 << 20, free: 8 * GIB, compiling: true }.size();
        let ram = [false, true].map(|gpu| BuildGuest::ram_bytes(cpu_budget(share, gpu)) >> 20);
        assert_eq!(ram, [2972, 2228]);
        assert_eq!(BuildGuest::vcpus(10, 32, ram[0] << 20), 8);
        assert_eq!([10, 8, 2, 1].map(|cores| guest_cpus(8, cores, true)), [4, 3, 1, 1]);
        assert_eq!((guest_cpus(8, 10, false), guest_cpus(0, 10, true)), (8, 0));
    }

    #[test]
    fn large_private_disks_reduce_slots_and_reserve_their_full_size() {
        let logs = Logs::new("disk-charge");
        let (base, _, _) = clones(&logs, STEP);
        let mut vm = Prepared { backend: base.backend, bytes: 4 * GIB, overlay: GIB, template: true, gpu: None };
        let mut budget = Budget { total: 16 * GIB, free: 12 * GIB, compiling: true };
        assert_eq!((vm.ram(), vm.reservation(), vm.slots(budget)), (3 * GIB, 4 * GIB, 2));
        vm.overlay = 3 * GIB;
        assert_eq!((vm.ram(), vm.reservation(), vm.slots(budget)), (3 * GIB, 6 * GIB, 1));
        assert_eq!(exclusive_ram(vm.reservation(), vm.overlay), vm.ram());
        assert_eq!(exclusive_ram(vm.overlay, vm.overlay), 0);
        assert_eq!(vm.slots(Budget { total: 10 * GIB, ..budget }), 0);
        vm.admit(budget, 0).unwrap();
        assert!(vm.admit(budget, 6 * GIB).is_err());
        budget.total = 32 * GIB;
        assert!(vm.admit(budget, 6 * GIB).is_err());
        budget.free = 14 * GIB;
        vm.admit(budget, 6 * GIB).unwrap();
        vm.template = false;
        budget.free = RESERVE + vm.overlay - 1;
        assert!(vm.admit(budget, 0).is_err());
        budget.free += 1;
        vm.admit(budget, 0).unwrap();
    }

    #[test]
    fn a_busy_boot_waits_for_free_memory_without_losing_the_pool() {
        let low = Budget { total: 32 * GIB, free: 7 * GIB, compiling: false };
        let free = Budget { free: 16 * GIB, ..low };
        let budget = Arc::new(Mutex::new(low));
        let current = budget.clone();
        let logs = Logs::new("deferred");
        let (vm, _script) = warm(&logs);
        let once = Mutex::new(Some(vm.backend));
        let (started, rx) = channel();
        let pool = Pool::boot(Arc::new(move || *current.lock().unwrap()), move |bytes| {
            let backend = once.lock().unwrap().take().expect("only one boot");
            started.send(bytes).unwrap();
            Ok(Prepared { backend, bytes, overlay: 0, template: false, gpu: None })
        }).unwrap();
        let runner = VmRunner::new(pool, logs.crashes());
        runner.idle();
        assert_eq!(runner.capacity(), None);
        assert!(runner.lease_start("pressure").unwrap_err().starts_with("busy:"));
        assert!(rx.try_recv().is_err());
        *budget.lock().unwrap() = free;
        runner.idle();
        assert_eq!(rx.recv_timeout(STEP).unwrap(), free.size());
        assert_eq!(Pool::boot(Arc::new(move || free), |_| Err(io::Error::other("image error"))).err().unwrap().to_string(), "image error");
    }

    #[test]
    fn a_small_host_keeps_its_template_when_native_work_starts_and_stops() {
        for total in [8 * GIB, 16 * GIB, GROWS - 1] {
            let quiet = Budget { total, free: total, compiling: false };
            assert_eq!(quiet.size(), Budget { compiling: true, ..quiet }.size(), "{total}");
        }
        let large = Budget { total: GROWS, free: GROWS, compiling: false };
        assert_eq!((large.size(), Budget { compiling: true, ..large }.size()), (6 * GIB, 4 * GIB));

        let budget = Arc::new(Mutex::new(Budget { total: 16 * GIB, free: 12 * GIB, compiling: false }));
        let current = budget.clone();
        let logs = Logs::new("one-size");
        let (base, _, _) = clones(&logs, STEP);
        let once = Mutex::new(Some(base.backend));
        let pool = Pool::boot(Arc::new(move || *current.lock().unwrap()), move |bytes| {
            let backend = once.lock().unwrap().take().expect("only one boot");
            Ok(Prepared { backend, bytes, overlay: 0, template: true, gpu: None })
        }).unwrap();
        for compiling in [true, false, true, false] {
            budget.lock().unwrap().compiling = compiling;
            pool.idle();
            assert_eq!(pool.ready.lock().unwrap().as_ref().map(|vm| vm.bytes), Some(4 * GIB), "compiling {compiling}");
            assert!(!pool.warming.load(Ordering::Acquire));
        }
        // a larger idle allowance does not replace a template that fits it
        budget.lock().unwrap().total = 32 * GIB;
        pool.idle();
        assert_eq!(pool.ready.lock().unwrap().as_ref().map(|vm| vm.bytes), Some(4 * GIB));
    }

    #[test]
    fn memory_budget_counts_only_additional_pages_and_reclaims_idle_guests() {
        let compiling = Budget { total: 32 * GIB, free: 6 * GIB, compiling: true };
        let quiet = Budget { compiling: false, ..compiling };
        assert_eq!((compiling.size(), quiet.size()), (4 * GIB, 6 * GIB));
        assert_eq!(Budget { total: 8 * GIB, ..compiling }.size(), 2 * GIB);
        assert!(compiling.admit(4 * GIB).is_ok());
        assert!(compiling.admit(4 * GIB + 1).unwrap_err().starts_with("busy:"));
        assert!(quiet.admit(6 * GIB).is_err());
        assert!(quiet.admit(0).is_ok());
        let logs = Logs::new("governor");
        let (vm, _script) = warm(&logs);
        let ready = Arc::new(Mutex::new(Some(Prepared { backend: vm.backend, bytes: 4 * GIB, overlay: 0, template: false, gpu: None })));
        let budget = Arc::new(Mutex::new(compiling));
        let current = budget.clone();
        let pool = Pool {
            budget: Arc::new(move || *current.lock().unwrap()),
            prepare: Arc::new(|_| panic!("must not rewarm under pressure")),
            ready: ready.clone(), warming: Arc::default(),
        };
        let runner = VmRunner::new(pool, logs.crashes());
        assert_eq!(runner.backend.reserve(0), Ok(4 * GIB));
        assert_eq!(runner.capacity().unwrap().0, 3.);
        assert_eq!(runner.cores(), 1);
        assert_eq!(vm_vulkan_name(&runner), "");
        assert!(runner.grant("unhealthy", VmGpu::Venus).is_err());
        budget.lock().unwrap().free = RESERVE + GIB - 1;
        assert!(runner.lease_start("sparse").unwrap_err().starts_with("busy:"));
        assert!(runner.leases.lock().unwrap().is_empty());
        budget.lock().unwrap().free = RECLAIM;
        runner.idle();
        assert!(ready.lock().unwrap().is_some());
        budget.lock().unwrap().free -= 1;
        runner.idle();
        assert!(ready.lock().unwrap().is_none());
        assert_eq!(vm_vulkan_name(&runner), "");
        assert!(runner.lease_start("pressure").unwrap_err().starts_with("busy:"));
        assert!(runner.leases.lock().unwrap().is_empty());
    }

    #[test]
    fn a_warm_cpu_guest_retains_its_disk_until_the_cpu_lease_ends() {
        let logs = Logs::new("one-shot");
        let (retired, released) = channel();
        let (transport, _second) = Script::pair();
        let cpu = VmRunner::warm_with(logs.crashes(), None, Guard("disk".into(), retired), transport, proxy()).unwrap();
        let vm = Prepared { backend: cpu.backend, bytes: 4 * GIB, overlay: 0, template: false, gpu: None };
        let pool = Pool {
            budget: Arc::new(|| Budget { total: 16 * GIB, free: 6 * GIB, compiling: true }),
            prepare: Arc::new(|_| panic!("unexpected rewarm")),
            ready: Arc::new(Mutex::new(Some(vm))), warming: Arc::default(),
        };
        let runner = VmRunner::new(pool, logs.crashes());
        assert_eq!(vm_vulkan_name(&runner), "");
        assert!(runner.grant("render", VmGpu::Venus).is_err());
        let (ram, one) = runner.capacity().unwrap();
        assert_eq!((ram, one), (3.0, VmPool::new(1, 4.0, false, false)));
        runner.grant("cpu", VmGpu::None).unwrap();
        assert!(runner.lease_start("another-cpu").unwrap_err().starts_with("busy:"));
        assert_eq!(runner.capacity(), Some((ram, VmPool { cpu_ready: false, ..one })));
        assert!(runner.grant("cpu", VmGpu::Venus).is_err());
        assert!(runner.grant("render", VmGpu::Venus).is_err());
        assert!(released.try_recv().is_err());
        runner.lease_end("cpu");
        assert_eq!(released.recv_timeout(STEP).unwrap(), "disk");
        assert_eq!(vm_vulkan_name(&runner), "");
    }

    #[test]
    fn gpu_leases_probe_once_and_restore_private_devices_without_consuming_the_cpu_template() {
        let logs = Logs::new("venus");
        let (cpu, cpu_sessions, cpu_drops) = clones(&logs, STEP);
        let (started, opened) = channel();
        let (retired, released) = channel();
        let healthy = Arc::new(AtomicBool::new(false));
        let health = healthy.clone();
        let serial = AtomicU32::new(0);
        let gpu = Arc::new(GpuBoot {
            healthy: Box::new(move || health.load(Ordering::Acquire)),
            verified: OnceLock::new(),
            crashes: logs.crashes(),
            open: Arc::new(move |id, _, wake| {
                let (transport, script) = Script::pair();
                let host = HostSession::start_with_resume_gate(transport, proxy(), wake, None)?;
                let generation = u64::from(serial.fetch_add(1, Ordering::Relaxed)) + 1;
                host.send_resume_seed([42; 64], 1234, generation).unwrap();
                started.send((id.to_string(), script)).unwrap();
                Ok(CloneSession { guard: Some(Box::new(Guard(id.into(), retired.clone()))), owner: Box::new(()), host, console: None })
            }),
        });
        let vm = Prepared { backend: cpu.backend, bytes: 4 * GIB, overlay: 0, template: true, gpu: Some(gpu) };
        let ready = Arc::new(Mutex::new(Some(vm)));
        let budget = Arc::new(Mutex::new(Budget { total: 16 * GIB, free: 6 * GIB, compiling: true }));
        let current = budget.clone();
        let pool = Pool {
            budget: Arc::new(move || *current.lock().unwrap()),
            prepare: Arc::new(|_| panic!("GPU must reuse the CPU template")),
            ready: ready.clone(), warming: Arc::default(),
        };
        let runner = VmRunner::new(pool, logs.crashes());
        assert_eq!(runner.capacity().unwrap().0, 2.25);
        assert_eq!(vm_vulkan_name(&runner), "");
        assert!(runner.grant("unhealthy", VmGpu::Venus).is_err());
        healthy.store(true, Ordering::Release);
        assert!(runner.grant("unverified", VmGpu::Venus).is_err());
        budget.lock().unwrap().free -= 1;
        runner.idle();
        assert!(opened.try_recv().is_err(), "probe must fit in the budget");
        budget.lock().unwrap().free += 1;
        runner.idle();
        let serve = |name: &str, generation: u64, ok: bool| {
            let (id, mut guest) = opened.recv_timeout(STEP).unwrap();
            assert_eq!(id, name);
            assert!(matches!(guest.next().message, Message::ResumeSeed { generation: got, .. } if got == generation));
            guest.send(STREAM_CONTROL, Message::GpuAck { ok: true, reason: String::new() });
            guest.ack(generation, true);
            assert_eq!(guest.next(), Frame { stream_id: STREAM_CONTROL, message: Message::ProbeGpu });
            guest.send(STREAM_CONTROL, Message::GpuAck { ok, reason: if ok { String::new() } else { "missing DRM".into() } });
            guest
        };
        let _probe = serve("gpu-probe", 1, true);
        assert_eq!(released.recv_timeout(STEP).unwrap(), "gpu-probe");
        until(|| (vm_vulkan_name(&runner) == "venus").then_some(()));
        let (_, open) = runner.capacity().unwrap();
        assert!(open.venus && open.ready(VmGpu::Venus) && open.ready(VmGpu::None));
        assert_eq!(open.reserve_gb, 4.0);
        {
            let _slot = ready.lock().unwrap();
            assert_eq!(vm_vulkan_name(&runner), "");
            let (_, busy) = runner.capacity().unwrap();
            assert_eq!(busy, VmPool { cpu_ready: false, venus_ready: false, ..open });
        }
        healthy.store(false, Ordering::Release);
        assert_eq!(vm_vulkan_name(&runner), "");
        healthy.store(true, Ordering::Release);
        for (index, id) in ["render", "next"].into_iter().enumerate() {
            runner.idle();
            assert_eq!(vm_vulkan_name(&runner), "venus");
            runner.grant(id, VmGpu::Venus).unwrap();
            runner.grant(id, VmGpu::Venus).unwrap();
            assert_eq!(vm_vulkan_name(&runner), "");
            assert!(runner.grant("other", VmGpu::Venus).is_err());
            let mut guest = serve(id, index as u64 + 2, true);
            assert!(runner.pending(id).is_some());
            guest.mounts(true);
            until(|| runner.pending(id).is_none().then_some(()));
            let spec = logs.spec(id, 1);
            let run = runner.start(&spec).unwrap();
            let stream = guest.spawn(&spec);
            guest.exit(stream, 0);
            exited(&runner, run, 0);
            runner.lease_end(id);
            assert_eq!(released.recv_timeout(STEP).unwrap(), id);
            assert!(ready.lock().unwrap().is_some());
        }
        runner.grant("bad", VmGpu::Venus).unwrap();
        let _guest = serve("bad", 4, false);
        until(|| runner.pending("bad").is_none().then_some(()));
        assert!(runner.start(&logs.spec("bad", 1)).unwrap_err().contains("missing DRM"));
        runner.lease_end("bad");
        assert_eq!(released.recv_timeout(STEP).unwrap(), "bad");
        runner.grant("cpu", VmGpu::None).unwrap();
        let mut cpu = cpu_sessions.recv_timeout(STEP).unwrap();
        assert!(matches!(cpu.next().message, Message::ResumeSeed { generation: 17, .. }));
        cpu.ack(17, true);
        until(|| runner.pending("cpu").is_none().then_some(()));
        assert!(opened.try_recv().is_err());
        runner.lease_end("cpu");
        assert_eq!(cpu_drops.recv_timeout(STEP).unwrap(), "cpu");
    }

    #[test]
    fn guest_without_a_render_driver_never_advertises_venus_or_loses_cpu_service() {
        let logs = Logs::new("no-driver");
        let (cpu, sessions, drops) = clones(&logs, STEP);
        let (probes, opened) = channel();
        let gpu = Arc::new(GpuBoot {
            healthy: Box::new(|| true), verified: OnceLock::new(), crashes: logs.crashes(),
            open: Arc::new(move |id, _, wake| {
                assert_eq!(id, "gpu-probe");
                let (transport, script) = Script::pair();
                let host = HostSession::start_with_resume_gate(transport, proxy(), wake, None)?;
                host.send_resume_seed([42; 64], 1234, 1).unwrap();
                probes.send(script).unwrap();
                Ok(CloneSession { guard: Some(Box::new(())), owner: Box::new(()), host, console: None })
            }),
        });
        let vm = Prepared { backend: cpu.backend, bytes: 4 * GIB, overlay: 0, template: true, gpu: Some(gpu.clone()) };
        let pool = Pool {
            budget: Arc::new(|| Budget { total: 16 * GIB, free: 6 * GIB, compiling: true }),
            prepare: Arc::new(|_| panic!("missing driver must not cause a boot loop")),
            ready: Arc::new(Mutex::new(Some(vm))), warming: Arc::default(),
        };
        let warming = pool.warming.clone();
        let runner = VmRunner::new(pool, logs.crashes());
        runner.idle();
        let mut probe = opened.recv_timeout(STEP).unwrap();
        assert!(matches!(probe.next().message, Message::ResumeSeed { generation: 1, .. }));
        assert!(runner.grant("cpu", VmGpu::None).unwrap_err().starts_with("busy:"));
        assert_eq!(vm_vulkan_name(&runner), "");
        probe.ack(1, true);
        assert_eq!(probe.next().message, Message::ProbeGpu);
        probe.send(STREAM_CONTROL, Message::GpuAck { ok: false, reason: "no DRM".into() });
        until(|| (!warming.load(Ordering::Acquire)).then_some(()));
        assert_eq!(gpu.verified.get(), Some(&false));
        runner.idle();
        assert_eq!(vm_vulkan_name(&runner), "");
        assert!(runner.grant("render", VmGpu::Venus).is_err());
        runner.grant("cpu", VmGpu::None).unwrap();
        let mut session = sessions.recv_timeout(STEP).unwrap();
        assert!(matches!(session.next().message, Message::ResumeSeed { generation: 17, .. }));
        session.ack(17, true);
        until(|| runner.pending("cpu").is_none().then_some(()));
        runner.lease_end("cpu");
        assert_eq!(drops.recv_timeout(STEP).unwrap(), "cpu");
        assert!(opened.try_recv().is_err());
    }

    #[test]
    fn vm_pins_the_sealed_domain_view_and_denies_egress() {
        use super::super::{CacheSite, GitCache, LeaseSourceSink, LeaseSources, Pin};
        use makepad_agent_vm::vmm::virtio_fs::{FsBackend, ENOENT, FS_ROOT_INO};
        let logs = Logs::new("source");
        let (transport, mut agent) = Script::pair();
        let mount = BuildMounts::default();
        let mut fs = mount.source.fs();
        let mut lease = mount.lease.fs();
        let mounted = std::thread::spawn(move || {
            assert!(matches!(agent.next().message, Message::ResumeSeed { generation: 1, .. }));
            agent.ack(1, true);
            agent.mounts(true);
            agent
        });
        let mut runner = VmRunner::warm_with(logs.crashes(), Some(mount), (), transport, BuildGuest::proxy()).unwrap();
        let mut agent = mounted.join().unwrap();
        let sources = Arc::new(LeaseSources {
            cache: Mutex::new(GitCache::new(CacheSite::Store, logs.0.join("git"), u64::MAX)),
            leases: Mutex::default(), notify: Box::new(|_, _| {}),
        });
        runner.sources = Some(sources.clone());
        let (tip, pack) = super::super::tests::commit_pack(b"base");
        let pin = Pin::at(&tip.to_string());
        sources.lease_start("build").unwrap();
        runner.lease_start("build").unwrap();
        let mut spec = logs.spec("build", 1);
        spec.cwd = "new".into();
        assert!(runner.start(&spec).is_err());
        sources.git_put_pack("build", "makepad", &pack).unwrap();
        sources.ship_blob("build", "new/x", 0, b"edit", 4, false).unwrap();
        let id = sources.ship_commit("build", &pin, &["new/x".into()], &["lib.rs".into()], false).unwrap();
        spec.env.push(("DEVHUB_SOURCE_ID".into(), id));
        let trusted = spec.env.len();
        for name in ["PWD", "DEVHUB_KEEP", "DEVHUB_TOLD", "DEVHUB_YIELD", "TMPDIR", "MAKEPAD_TEST_ARTIFACTS",
            "CARGO_TARGET_DIR", "CARGO_HOME", "CARGO_NET_OFFLINE", "HOME", "PATH", "RELAX_VFS"] {
            spec.env.push((name.into(), "/wrong".into()));
        }
        let original = sources.source(&spec).unwrap().current();
        let before = Arc::strong_count(&original);
        let run = runner.start(&spec).unwrap();
        assert_eq!(Arc::strong_count(&original), before + 1);
        spec.cwd = "/src/new".into();
        spec.env.truncate(trusted);
        spec.env.extend([
            ("PWD", "/src/new"), ("RELAX_WORKSPACE", "/src"),
            ("CARGO_TARGET_DIR", "/target/build"), ("CARGO_HOME", "/target/cargo-home"),
            ("CARGO_NET_OFFLINE", "true"), ("HOME", "/tmp"), ("PATH", "/lease/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin:/target/cargo-home/bin"),
            ("DEVHUB_KEEP", "/lease/keep"), ("DEVHUB_YIELD", "/lease/yield"),
            ("DEVHUB_TOLD", "/lease/told"), ("MAKEPAD_TEST_ARTIFACTS", "/lease/artifacts"),
            ("TMPDIR", "/lease/tmp"), ("TMP", "/lease/tmp"), ("TEMP", "/lease/tmp"),
        ].map(|(k, v)| (k.into(), v.into())));
        let stream = agent.spawn(&spec);
        let bin = lease.lookup(FS_ROOT_INO, b"bin").unwrap().ino;
        for (name, expected) in [("makepad", " -p makepad-run --bin makepad -- run --unattended"),
            ("cargo-makepad", "--manifest-path '/src/Cargo.toml' -p cargo-makepad"),
            ("makepad-remote", "exec '/lease/bin/makepad' run makepad-remote")] {
            let cmd = lease.lookup(bin, name.as_bytes()).unwrap();
            assert_eq!(cmd.mode & 0o777, 0o555);
            lease.open(cmd.ino).unwrap();
            let script = String::from_utf8(lease.read(cmd.ino, 0, 4096).unwrap()).unwrap();
            assert!(script.contains(expected) && !script.contains(logs.0.to_str().unwrap()), "{script}");
            lease.release(cmd.ino).unwrap();
        }
        for name in ["keep", "tmp", "artifacts"] {
            let dir = lease.lookup(FS_ROOT_INO, name.as_bytes()).unwrap();
            let output = lease.create(dir.ino, b"saved", 0o600).unwrap();
            assert_eq!(lease.write(output.ino, 0, b"guest").unwrap(), 5);
            assert_eq!(std::fs::read(logs.0.join(name).join("saved")).unwrap(), b"guest");
        }
        assert_eq!(lease.lookup(FS_ROOT_INO, b"build-1.log"), Err(makepad_agent_vm::vmm::vsock_fs::EACCES));
        assert_eq!(lease.lookup(FS_ROOT_INO, b"told"), Err(ENOENT));
        assert!(runner.tell(run, "two\nlines").is_err());
        runner.tell(run, "first").unwrap();
        let told = lease.lookup(FS_ROOT_INO, b"told").unwrap();
        assert_eq!(lease.read(told.ino, 0, 64).unwrap(), b"first\n");
        runner.tell(run, "second").unwrap();
        assert_eq!(lease.read(told.ino, 6, 64).unwrap(), b"second\n");
        std::fs::write(logs.0.join("yield"), b"stop\n").unwrap();
        let signal = lease.lookup(FS_ROOT_INO, b"yield").unwrap();
        assert_eq!(lease.read(signal.ino, 0, 64).unwrap(), b"stop\n");
        let dir = fs.lookup(FS_ROOT_INO, b"new").unwrap();
        let file = fs.lookup(dir.ino, b"x").unwrap();
        assert_eq!(fs.read(file.ino, 0, 4).unwrap(), b"edit");
        assert_eq!(fs.lookup(FS_ROOT_INO, b"lib.rs"), Err(ENOENT));
        // A directory created in the Linux upper isn't in the pinned view.
        let mut next = logs.spec("build", 2);
        next.env.push(("DEVHUB_SOURCE_ID".into(), spec.source_id().into()));
        next.cwd = "./new//generated/".into();
        next.argv = makepad_devhub::lease::loaders::cargo_form(vec!["makepad".into(), "check".into(), "sample".into()]);
        let second = runner.start(&next).unwrap();
        let frame = agent.next();
        let Message::SpawnAgent { bin, args, env, cwd, .. } = frame.message else { panic!("{frame:?}") };
        assert_eq!(bin, "cargo");
        assert_eq!(args, ["run", "--manifest-path", "/src/Cargo.toml", "--profile", "host", "-q",
            "-p", "makepad-run", "--bin", "makepad", "--", "check", "sample"]);
        assert_eq!(cwd, "/src/new/generated");
        assert!(env.contains(&("PWD".into(), cwd)));
        agent.exit(frame.stream_id, 0);
        exited(&runner, second, 0);
        let new_id = sources.ship_commit("build", &pin, &[], &[], true).unwrap();
        spec.cwd = ".".into();
        assert!(runner.start(&spec).unwrap_err().contains("stale"));
        spec.env.iter_mut().find(|(k, _)| k == "DEVHUB_SOURCE_ID").unwrap().1 = new_id;
        assert!(runner.start(&spec).unwrap_err().contains("/src shows"));
        assert_eq!(fs.lookup(FS_ROOT_INO, b"lib.rs"), Err(ENOENT));
        agent.send(STREAM_PROXY_BASE, Message::ProxyConnect { host: "example.com".into(), port: 443 });
        assert!(matches!(agent.next().message, Message::ProxyConnectAck { ok: false, .. }));
        agent.exit(stream, 0);
        exited(&runner, run, 0);
        assert!(runner.tell(run, "late").is_err());
        runner.lease_end("build");
        sources.lease_end("build");
        assert!(runner.tell(run, "late").is_err());
    }

    #[test]
    fn scratch_failure_prevents_warm_guest_publication() {
        let logs = Logs::new("mount-failed");
        let (transport, mut agent) = Script::pair();
        let mounted = std::thread::spawn(move || {
            assert!(matches!(agent.next().message, Message::ResumeSeed { generation: 1, .. }));
            agent.ack(1, true);
            agent.mounts(false);
            agent
        });
        let result = VmRunner::warm_with(logs.crashes(), Some(BuildMounts::default()), (), transport, proxy());
        let _agent = mounted.join().unwrap();
        assert!(result.err().unwrap().to_string().contains("mount /lease: scratch unavailable"));
    }

    #[test]
    fn warm_reuse_preserves_status_and_separates_late_output() {
        let logs = Logs::new("warm");
        let (runner, mut guest) = warm(&logs);
        let a = logs.spec("first", 1);
        assert!(runner.start(&a).is_err());
        assert!(!a.log.exists());
        runner.lease_start(&a.lease).unwrap();
        runner.lease_start(&a.lease).unwrap();
        assert!(runner.lease_start("other").is_err());
        let mut bad = logs.spec("first", 2);
        bad.lane = RunLane::Domain;
        assert!(runner.start(&bad).is_err());
        bad.lane = RunLane::Vm;
        bad.argv.clear();
        assert!(runner.start(&bad).is_err());
        assert!(!bad.log.exists());
        let first = runner.start(&a).unwrap();
        let stream = guest.spawn(&a);
        assert_eq!(runner.poll(first), RunPoll::Running);
        // The PTY merges both file descriptors and may carry non-UTF8 bytes.
        guest.output(stream, b"stdout\n");
        until(|| (fs::read(&a.log).unwrap() == b"stdout\n").then_some(()));
        guest.output(stream, b"stderr\xff\n");
        guest.exit(stream, 0);
        exited(&runner, first, 0);
        assert!(!runner.request_stop(first));
        runner.end(first, true);
        runner.lease_end(&a.lease);
        assert!(runner.start(&a).is_err());

        let b = logs.spec("second", 1);
        runner.lease_start(&b.lease).unwrap();
        let second = runner.start(&b).unwrap();
        let next = guest.spawn(&b);
        assert_ne!(first, second);
        assert_ne!(stream, next);
        guest.output(stream, b"late");
        guest.exit(stream, 7);
        guest.output(next, b"failed");
        guest.exit(next, 101);
        exited(&runner, second, 101);
        runner.lease_end(&b.lease);
        assert_eq!(fs::read(a.log).unwrap(), b"stdout\nstderr\xff\n");
        assert_eq!(fs::read(b.log).unwrap(), b"failed");
        assert!(logs.kept().is_empty(), "runs that end and leases that end leave no report");
        // the warm guest dies between leases: its report says so
        drop(guest);
        let kept = until(|| Some(logs.kept()).filter(|k| !k.is_empty()));
        assert!(kept[0].starts_with("MakepadOS VM crash: its agent stream closed while its lease held it (the warm guest, no run)\n"), "{}", kept[0]);
    }

    #[test]
    fn signals_escalate_once_and_lease_end_kills_only_live_streams() {
        let logs = Logs::new("signals");
        let (runner, mut guest) = warm(&logs);
        let (a, b) = (logs.spec("build", 1), logs.spec("build", 2));
        runner.lease_start("build").unwrap();
        let first = runner.start(&a).unwrap();
        let second = runner.start(&b).unwrap();
        let (one, two) = (guest.spawn(&a), guest.spawn(&b));
        let unknown = RunId { start: first.start + 1, ..first };
        assert!(!runner.request_stop(unknown));
        runner.end(unknown, true);
        assert_eq!(runner.poll(unknown), RunPoll::Exited(-1));
        assert!(runner.request_stop(first));
        runner.end(first, false);
        runner.end(first, true);
        runner.end(first, true);
        guest.signal(one, SIGTERM);
        guest.signal(one, SIGKILL);
        guest.send(one, Message::ExitStatus { code: 137, signal: SIGKILL });
        exited(&runner, first, 137);
        assert!(runner.alive(second));
        runner.lease_end("build");
        runner.lease_end("build");
        guest.signal(two, SIGKILL);
        assert!(!runner.alive(second));
        runner.lease_start("next").unwrap();
        let spec = logs.spec("next", 1);
        let run = runner.start(&spec).unwrap();
        let stream = guest.spawn(&spec);
        drop(guest);
        exited(&runner, run, -1);
        let kept = logs.kept();
        assert_eq!(kept.len(), 1);
        assert!(kept[0].starts_with(&format!("MakepadOS VM crash: its agent stream closed while its lease held it (the warm guest, run {stream})\n")), "{}", kept[0]);
        assert_eq!(fs::read_to_string(&spec.log).unwrap(), kept[0], "the run's log ends with it");
        runner.lease_end("next");
        assert!(runner.lease_start("closed").is_err());
    }

    struct Guard(String, Sender<String>);

    impl Drop for Guard {
        fn drop(&mut self) { let _ = self.1.send(self.0.clone()); }
    }

    impl GuestOwner for () {
        fn stop(&mut self) -> Option<String> { None }
    }

    fn clones(logs: &Logs, timeout: Duration) -> (VmRunner, Receiver<Script>, Receiver<String>) {
        scripted(logs, timeout, GuestSetup::SeedOnly)
    }

    fn scripted(logs: &Logs, timeout: Duration, setup: GuestSetup) -> (VmRunner, Receiver<Script>, Receiver<String>) {
        let (scripts, incoming) = channel();
        let (dropped, drops) = channel();
        let open = move |id: &str, _: BuildMounts, wake: Wake| {
            let (transport, script) = Script::pair();
            let host = HostSession::start_with_resume_gate(transport, proxy(), wake, None)?;
            host.send_resume_seed([42; 64], 1234, 17).unwrap();
            scripts.send(script).unwrap();
            Ok(CloneSession { guard: Some(Box::new(Guard(id.into(), dropped.clone()))), host, owner: Box::new(()), console: None })
        };
        let crashes = logs.crashes();
        (VmRunner::new(Disposable { open: Arc::new(open), timeout, setup, crashes: crashes.clone() }, crashes), incoming, drops)
    }

    #[test]
    fn cancelling_before_the_agent_connects_stops_the_vm_and_rejects_late_guards() {
        let logs = Logs::new("waiting");
        for early in [true, false] {
            let (send, ready) = channel();
            let (end, finish) = channel();
            let (stopped, done) = channel();
            let guest = Disposable::start("waiting", STEP, logs.crashes(), GuestSetup::Build, move |id, _, _, state| {
                let guard = Box::new(Guard(id.into(), stopped));
                if early {
                    state.arm(guard)?;
                    send.send(()).unwrap();
                    finish.recv_timeout(STEP).unwrap();
                } else {
                    send.send(()).unwrap();
                    finish.recv_timeout(STEP).unwrap();
                    assert!(state.arm(guard).is_err());
                }
                assert!(state.active().is_err());
                Err(io::Error::other("no agent"))
            }).unwrap();
            ready.recv_timeout(STEP).unwrap();
            drop(guest);
            if early { assert_eq!(done.recv_timeout(STEP).unwrap(), "waiting"); }
            end.send(()).unwrap();
            if !early { assert_eq!(done.recv_timeout(STEP).unwrap(), "waiting"); }
            assert!(done.recv_timeout(STEP).is_err());
        }
        assert!(logs.kept().is_empty());
    }

    #[cfg(all(target_arch = "x86_64", feature = "gpu-pci"))]
    #[test]
    fn exclusive_pci_grants_require_the_matching_render_node_before_mounts() {
        let logs = Logs::new("pci");
        let (base, cpu_sessions, _) = clones(&logs, STEP);
        let (pci, incoming, drops) = scripted(&logs, STEP, GuestSetup::Exclusive(0x1234, 0x5678));
        let pool = Pool {
            budget: Arc::new(|| Budget { total: 16 * GIB, free: 10 * GIB, compiling: true }),
            prepare: Arc::new(|_| panic!("physical grants never restore a template")),
            ready: Arc::new(Mutex::new(Some(Prepared { backend: base.backend, bytes: 4 * GIB, overlay: 0, template: true, gpu: None }))),
            warming: Arc::default(),
        };
        let mut runner = VmRunner::new(pool, logs.crashes());
        assert!(!runner.exclusive_ready());
        assert!(runner.grant("no-hardware", VmGpu::Exclusive).is_err());
        runner.exclusive = Some(ExclusiveBoot {
            ready: Box::new(|| true),
            acquire: Box::new(move |id, bytes| {
                assert_eq!(bytes, 4 * GIB);
                pci.backend.acquire(id)
            }),
        });
        assert!(runner.exclusive_ready());
        assert!(runner.grant("no-venus", VmGpu::Venus).is_err());
        for (lease, ok) in [("driver-missing", false), ("render", true)] {
            runner.grant(lease, VmGpu::Exclusive).unwrap();
            assert!(!runner.exclusive_ready());
            let (_, busy) = runner.capacity().unwrap();
            assert!(busy.exclusive && !busy.venus && !busy.ready(VmGpu::None) && !busy.ready(VmGpu::Exclusive));
            assert!(runner.grant(lease, VmGpu::Venus).is_err());
            assert!(runner.grant("second", VmGpu::Exclusive).is_err());
            let mut guest = incoming.recv_timeout(STEP).unwrap();
            assert!(matches!(guest.next().message, Message::ResumeSeed { generation: 17, .. }));
            guest.ack(17, true);
            assert_eq!(guest.next(), Frame { stream_id: STREAM_CONTROL,
                message: Message::ProbePciGpu { vendor: 0x1234, device: 0x5678 } });
            assert!(runner.pending(lease).is_some());
            guest.send(STREAM_CONTROL, Message::GpuAck { ok, reason: if ok { String::new() } else { "wrong GPU".into() } });
            if ok { guest.mounts(true); }
            until(|| runner.pending(lease).is_none().then_some(()));
            let spec = logs.spec(lease, 1);
            if ok {
                let run = runner.start(&spec).unwrap();
                let stream = guest.spawn(&spec);
                guest.exit(stream, 0);
                exited(&runner, run, 0);
            } else {
                assert!(runner.start(&spec).unwrap_err().contains("wrong GPU"));
            }
            runner.lease_end(lease);
            assert_eq!(drops.recv_timeout(STEP).unwrap(), lease);
            assert!(runner.exclusive_ready());
            assert!(cpu_sessions.try_recv().is_err());
        }
    }

    #[test]
    fn template_leases_overlap_with_independent_guards_and_ram_reservations() {
        let logs = Logs::new("overlap");
        let (base, incoming, drops) = clones(&logs, STEP);
        let ready = Prepared { backend: base.backend, bytes: 4 * GIB, overlay: 0, template: true, gpu: None };
        let budget = Arc::new(Mutex::new(Budget { total: 16 * GIB, free: 10 * GIB, compiling: true }));
        let current = budget.clone();
        let pool = Pool {
            budget: Arc::new(move || *current.lock().unwrap()),
            prepare: Arc::new(|_| panic!("template already available")),
            ready: Arc::new(Mutex::new(Some(ready))), warming: Arc::default(),
        };
        let runner = VmRunner::new(pool, logs.crashes());
        let capacity = VmPool::new(2, 4.0, false, false);
        assert_eq!(runner.capacity(), Some((3.0, capacity)));
        runner.lease_start("a").unwrap();
        let mut a = incoming.recv_timeout(STEP).unwrap();
        budget.lock().unwrap().compiling = false;
        assert_eq!(budget.lock().unwrap().size(), 4 * GIB);
        assert_eq!(runner.backend.reserve(4 * GIB), Ok(4 * GIB));
        assert_eq!(runner.capacity(), Some((3.0, capacity)));
        runner.lease_start("b").unwrap();
        assert_eq!(runner.capacity(), Some((3.0, VmPool { cpu_ready: false, ..capacity })));
        let mut b = incoming.recv_timeout(STEP).unwrap();
        budget.lock().unwrap().free = 16 * GIB;
        assert!(runner.backend.reserve(8 * GIB).unwrap_err().contains("slots"));
        assert!(runner.lease_start("c").unwrap_err().starts_with("busy:"));
        assert!(runner.pending("a").is_some() && runner.pending("b").is_some());
        for guest in [&mut a, &mut b] {
            assert!(matches!(guest.next().message, Message::ResumeSeed { generation: 17, .. }));
            guest.ack(17, true);
        }
        until(|| (runner.pending("a").is_none() && runner.pending("b").is_none()).then_some(()));
        let (sa, sb) = (logs.spec("a", 1), logs.spec("b", 1));
        let (ra, rb) = (runner.start(&sa).unwrap(), runner.start(&sb).unwrap());
        let (pa, pb) = (a.spawn(&sa), b.spawn(&sb));
        assert_ne!(pa, pb);
        a.exit(pa, 0);
        exited(&runner, ra, 0);
        runner.lease_end("a");
        assert_eq!(drops.recv_timeout(STEP).unwrap(), "a");
        assert!(runner.alive(rb));
        assert!(runner.lease_start("c").is_ok());
        let _c = incoming.recv_timeout(STEP).unwrap();
        runner.lease_end("c");
        assert_eq!(drops.recv_timeout(STEP).unwrap(), "c");
        b.exit(pb, 3);
        exited(&runner, rb, 3);
        runner.lease_end("b");
        assert_eq!(drops.recv_timeout(STEP).unwrap(), "b");
    }

    #[test]
    fn clone_requires_matching_resume_ack_and_is_destroyed_at_lease_end() {
        let logs = Logs::new("clone");
        let (runner, incoming, drops) = clones(&logs, STEP);
        for id in ["one", "two"] {
            let spec = logs.spec(id, 1);
            runner.lease_start(id).unwrap();
            runner.lease_start(id).unwrap();
            let mut guest = incoming.recv_timeout(STEP).unwrap();
            assert!(matches!(guest.next(), Frame { stream_id: STREAM_CONTROL, message: Message::ResumeSeed { generation: 17, .. } }));
            assert!(runner.start(&spec).unwrap_err().contains("waiting"));
            guest.ack(16, true);
            // The reply proves that the supervisor consumed the stale ack.
            guest.send(STREAM_PROXY_BASE, Message::ProxyConnect { host: "invalid".into(), port: 1 });
            assert_eq!(guest.next().message, Message::ProxyConnectAck { ok: false, reason: NOT_RESUMED.into() });
            assert!(runner.start(&spec).unwrap_err().contains("waiting"));
            assert!(!spec.log.exists());
            guest.ack(17, true);
            let run = until(|| match runner.start(&spec) {
                Err(e) if e.contains("waiting") => None,
                result => Some(result.unwrap()),
            });
            let stream = guest.spawn(&spec);
            guest.exit(stream, 0);
            exited(&runner, run, 0);
            assert!(drops.try_recv().is_err());
            runner.lease_end(id);
            assert_eq!(drops.try_recv().unwrap(), id);
            assert!(read_frame(&mut guest.socket, &mut guest.decoder).unwrap().is_none());
        }
        assert!(logs.kept().is_empty(), "a lease's own end is no crash");
    }

    #[test]
    fn clone_rejection_timeout_and_early_release_never_start_commands() {
        let logs = Logs::new("gate");
        for (id, timeout) in [("rejected", STEP), ("timeout", Duration::from_millis(40)), ("release", STEP)] {
            let (runner, incoming, drops) = clones(&logs, timeout);
            let spec = logs.spec(id, 1);
            runner.lease_start(id).unwrap();
            let mut guest = incoming.recv_timeout(STEP).unwrap();
            assert!(matches!(guest.next().message, Message::ResumeSeed { generation: 17, .. }));
            if id == "rejected" { guest.ack(17, false); }
            if id == "release" { runner.lease_end(id); }
            assert_eq!(drops.recv_timeout(STEP).unwrap(), id);
            if id != "release" {
                let err = until(|| {
                    let err = runner.start(&spec).unwrap_err();
                    (!err.contains("waiting")).then_some(err)
                });
                assert!(err.contains(if id == "rejected" { "rejected" } else { "timed out" }), "{err}");
            }
            assert!(!spec.log.exists());
            assert!(read_frame(&mut guest.socket, &mut guest.decoder).unwrap().is_none());
            runner.lease_end(id);
        }
        // a guest that never came up is reported; one whose lease ended first is not
        let kept = logs.kept();
        assert_eq!(kept.len(), 2, "{kept:?}");
        assert!(kept[0].starts_with("MakepadOS VM crash: VM resume: ResumeAck rejected (lease rejected, no run)\n"), "{}", kept[0]);
        assert!(kept[1].starts_with("MakepadOS VM crash: VM resume: ResumeAck timed out (lease timeout, no run)\n"), "{}", kept[1]);
    }

    /// A clone's owner that says, once stopped, how its guest died; its console closes then.
    struct Dying(Option<std::sync::mpsc::Sender<Vec<u8>>>);

    impl GuestOwner for Dying {
        fn stop(&mut self) -> Option<String> {
            self.0.take();
            Some("vCPU 0: guest shutdown (power-off or triple fault), rip unknown".into())
        }
    }

    /// A guest that dies mid-run (its agent stream closes while its lease holds it) leaves its
    /// report, with the VMM's exit and its console's last words, in each live run's log, in the
    /// crash store until the fleet acks it, and with the node; its runs end -1.
    #[test]
    fn a_guest_that_dies_mid_run_leaves_its_report_with_its_runs_and_the_node() {
        let logs = Logs::new("crash");
        let (scripts, incoming) = channel();
        let open = move |_: &str, _: BuildMounts, wake: Wake| {
            let (transport, script) = Script::pair();
            let host = HostSession::start_with_resume_gate(transport, proxy(), wake, None)?;
            host.send_resume_seed([42; 64], 1234, 17).unwrap();
            let (console, output) = channel();
            console.send(b"[    0.100000] booting\n".to_vec()).unwrap();
            console.send(b"Kernel panic - not syncing: Attempted to kill init!\n".to_vec()).unwrap();
            scripts.send(script).unwrap();
            Ok(CloneSession { guard: Some(Box::new(())), host, owner: Box::new(Dying(Some(console))), console: Some(ConsoleTail::follow(output)?) })
        };
        let crashes = logs.crashes();
        let runner = VmRunner::new(Disposable { open: Arc::new(open), timeout: STEP, setup: GuestSetup::SeedOnly, crashes: crashes.clone() }, crashes);
        let told = Arc::new(Mutex::new(Vec::new()));
        let t = told.clone();
        runner.on_crash(move |report| t.lock().unwrap().push(report));
        runner.lease_start("doomed").unwrap();
        let mut guest = incoming.recv_timeout(STEP).unwrap();
        assert!(matches!(guest.next().message, Message::ResumeSeed { generation: 17, .. }));
        guest.ack(17, true);
        let (a, b) = (logs.spec("doomed", 1), logs.spec("doomed", 2));
        let first = until(|| match runner.start(&a) {
            Err(e) if e.contains("waiting") => None,
            result => Some(result.unwrap()),
        });
        let second = runner.start(&b).unwrap();
        let (one, two) = (guest.spawn(&a), guest.spawn(&b));
        guest.output(one, b"compiling\n");
        until(|| (fs::read(&a.log).unwrap() == b"compiling\n").then_some(()));
        drop(guest);
        exited(&runner, first, -1);
        exited(&runner, second, -1);
        let kept = logs.kept();
        assert_eq!(kept.len(), 1);
        let report = &kept[0];
        let console = "[    0.100000] booting\nKernel panic - not syncing: Attempted to kill init!\n";
        assert_eq!(*report, format!(
            "MakepadOS VM crash: vCPU 0: guest shutdown (power-off or triple fault), rip unknown (lease doomed, run {one}, {two})\n\
             its agent stream closed while its lease held it\n\
             VMM: vCPU 0: guest shutdown (power-off or triple fault), rip unknown\n\
             console: its last {} bytes\n{console}", console.len()));
        assert_eq!(fs::read_to_string(&a.log).unwrap(), format!("compiling\n{report}"), "each live run's log ends with it");
        assert_eq!(fs::read_to_string(&b.log).unwrap(), *report);
        let told = told.lock().unwrap();
        assert_eq!(told.len(), 1, "the node is told once");
        assert_eq!((told[0].app.as_str(), &told[0].text), (crash_reports::VM_APP, report));
        assert!(told[0].id.starts_with("vm-") && CrashDir::new(logs.0.join("var"), logs.0.join("cache")).pending() == [told[0].id.clone()]);
        runner.lease_end("doomed");
    }

    #[derive(Default)]
    struct Domain {
        active: Mutex<ActiveLeases>,
        changes: Mutex<Vec<&'static str>>,
        key: OnceLock<RunId>,
        stopped: AtomicBool,
    }

    impl Runner for Domain {
        fn lanes(&self) -> &[RunLane] { &[RunLane::Domain] }

        fn lease_start(&self, id: &str) -> Result<(), String> {
            self.active.lock().unwrap().start(id, || self.changes.lock().unwrap().push("pause"));
            Ok(())
        }

        fn lease_end(&self, id: &str) {
            self.active.lock().unwrap().end(id, || self.changes.lock().unwrap().push("resume"));
        }

        fn start(&self, spec: &RunSpec) -> Result<RunId, String> {
            assert_eq!(spec.lane, RunLane::Domain);
            assert!(self.active.lock().unwrap().ids.contains(&spec.lease));
            Ok(*self.key.get().unwrap())
        }

        fn poll(&self, id: RunId) -> RunPoll {
            if self.alive(id) { RunPoll::Running } else { RunPoll::Exited(23) }
        }

        fn end(&self, id: RunId, _: bool) {
            assert_eq!(self.key.get(), Some(&id));
            self.stopped.store(true, Ordering::Release);
        }

        fn activity(&self, id: RunId) -> Option<Activity> {
            assert_eq!(self.key.get(), Some(&id));
            Some(Activity { io_bytes: 17, ..Activity::default() })
        }

        fn alive(&self, id: RunId) -> bool {
            assert_eq!(self.key.get(), Some(&id));
            !self.stopped.load(Ordering::Acquire)
        }
    }

    #[test]
    fn composite_routes_colliding_ids_and_shares_one_prewarm_pause() {
        let logs = Logs::new("composite");
        let (vm, mut guest) = warm(&logs);
        let domain = Arc::new(Domain::default());
        let mut runner = CompositeRunner { domain: domain.clone(), vm: None, lease_lane: RunLane::Domain };
        let build = logs.spec("build", 1);
        assert_eq!(runner.lanes(), [RunLane::Domain]);
        assert!(runner.start(&build).is_err());
        let mut command = std::process::Command::new("unsupported");
        for backend in [&vm as &dyn Runner, &runner] {
            assert!(matches!(backend.spawn(&mut command, None), Err(e) if e.kind() == io::ErrorKind::Unsupported));
        }
        let vm = Arc::new(vm);
        runner.vm = Some(vm.clone());
        let vm_lane = CompositeRunner { lease_lane: RunLane::Vm, ..runner.clone() };
        assert_eq!(runner.lanes(), [RunLane::Domain, RunLane::Vm]);
        runner.lease_start("jit").unwrap();
        vm_lane.lease_start("build").unwrap();
        vm_lane.lease_start("build").unwrap();
        assert!(vm_lane.lease_start("overlap").is_err());
        let guest_run = runner.start(&build).unwrap();
        let stream = guest.spawn(&build);
        // Force identical backend-local identities, including the timestamp.
        let raw = vm.jobs.lock().unwrap()[&stream].0.key;
        domain.key.set(raw).unwrap();
        let mut jit = logs.spec("jit", 1);
        jit.lane = RunLane::Process;
        assert!(runner.start(&jit).is_err());
        jit.lane = RunLane::Domain;
        let local = runner.start(&jit).unwrap();
        assert_ne!(local, guest_run);
        assert_eq!(runner.activity(local).unwrap().io_bytes, 17);
        assert!(runner.activity(guest_run).is_none());
        assert!(runner.alive(local) && runner.alive(guest_run));
        assert!(runner.request_stop(guest_run));
        guest.signal(stream, SIGTERM);
        runner.end(local, true);
        exited(&runner, local, 23);
        assert_eq!(runner.poll(guest_run), RunPoll::Running);
        runner.lease_end("jit");
        assert_eq!(*domain.changes.lock().unwrap(), ["pause"]);
        runner.end(guest_run, true);
        guest.signal(stream, SIGKILL);
        guest.exit(stream, 137);
        exited(&runner, guest_run, 137);
        vm_lane.lease_end("build");
        assert_eq!(*domain.changes.lock().unwrap(), ["pause", "resume"]);
        vm_lane.lease_start("only-vm").unwrap();
        vm_lane.lease_end("only-vm");
        assert_eq!(*domain.changes.lock().unwrap(), ["pause", "resume", "pause", "resume"]);
        drop(guest);
        until(|| (logs.kept().len() == 1).then_some(()));
    }
}
