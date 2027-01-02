//! Devhub commands run on MAVM PTYs. Each guest has one event consumer,
//! independent of the number of leases and runs it serves.

#![forbid(unsafe_code)]

#[path = "devhub_vm/volumes.rs"]
mod volumes;

use super::console_tail::ConsoleTail;
use super::crash_reports::{self, CrashDir};
use crate::pal_hypervisor::{Reclaims, RECLAIMS};
use makepad_agent_vm::makepados_vm::{BuildGuest, MakepadOsVmBackend};
use makepad_agent_vm::proxy::EgressProxy;
use makepad_agent_vm::vmm::src_pack_fs::SourceMount;
use makepad_agent_vm::vmm::virtio_fs::LeaseMount;
use makepad_agent_vm::supervisor::{HostEvent, HostSession, HostTransport, SendError, SessionEvent, SpawnRequest};
#[cfg(not(target_arch = "aarch64"))]
pub(crate) use makepad_agent_vm::vmm::machine::{DeviceBus, LinuxMachine as Machine};
#[cfg(target_arch = "aarch64")]
pub(crate) use makepad_agent_vm::vmm::machine::{ArmDeviceBus as DeviceBus, LinuxMachineArm64 as Machine};
use makepad_agent_vm_proto::{BUILD_ENV, BUILD_MOUNTS, BUILD_ROOT, BUILD_TMP_VARS, SIGKILL, SIGTERM, STREAM_SURFACE};
use makepad_devhub::lease::runner::{RunId, RunLane, RunPoll, RunSpec, Runner, VmGpu};
use makepad_devhub::lease::sched::RAM_MARGIN_SHARE;
use makepad_devhub::lease::VmPool;
use makepad_devhub::node::CrashReport;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Write};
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
/// Why there is no [`NODE_VM`], for the node's caps.
pub static NO_VM: OnceLock<String> = OnceLock::new();

/// Each disposable machine has its own mounts, even when RAM and disks
/// start from the same frozen template.
#[derive(Clone, Default)]
pub struct BuildMounts {
    pub source: SourceMount,
    pub lease: LeaseMount,
    /// The disk behind `/target`, where that is a volume of the store.
    pub target: Option<Arc<volumes::Target>>,
}

type Wake = Arc<dyn Fn() + Send + Sync>;
type VmGuard = Box<dyn Send>;
/// The host RAM only this guest holds, by the hypervisor's count.
type Resident = Box<dyn Fn() -> u64 + Send + Sync>;
type CloneVm = dyn Fn(&str, BuildMounts, Wake) -> io::Result<CloneSession> + Send + Sync;

struct CloneSession {
    /// Cold boots publish this before waiting for the agent.
    guard: Option<VmGuard>,
    host: HostSession,
    owner: Box<dyn GuestOwner>,
    console: Option<ConsoleTail>,
    resident: Resident,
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

/// What the leased guests were granted, and what tells how much of it each holds already.
#[derive(Default)]
struct Held {
    reserved: u64,
    guests: Vec<Resident>,
}

/// The host's RAM and its guests' as they were at one time.
struct Measured {
    /// With the RAM the leased guests hold counted as free.
    budget: Budget,
    /// What the pool's own warm guest holds.
    warm: u64,
}

trait VmLeaseBackend: Send + Sync {
    fn idle(&self) {}
    fn healthy(&self) -> bool { true }
    /// The RAM a guest it keeps ready was measured to hold.
    fn resident(&self) -> u64 { 0 }
    fn reserve(&self, _held: &Held, _gpu: VmGpu) -> Result<u64, String> { Ok(0) }
    fn capacity(&self, _held: &Held, _exclusive: Option<&ExclusiveBoot>) -> Option<(f64, VmPool)> { None }
    /// What a guest said of itself, once one was asked.
    fn facts(&self) -> Option<&GuestFacts> { None }
    fn acquire_gpu(&self, _lease: &str) -> Result<Arc<Guest>, String> { Err("VM GPU unavailable".into()) }
    fn acquire(&self, lease: &str) -> Result<Arc<Guest>, String>;
}

/// The refusal while guests give RAM back faster than it can be measured.
const UNSETTLED: &str = "busy: guests are giving RAM back";
const BOOT: Duration = Duration::from_secs(60);
/// How long a guest gets to give its `/target` back, processes and all.
const GIVE_BACK: Duration = Duration::from_secs(10);
const GIB: u64 = 1 << 30;
/// What the host keeps for a guest whose disk is in the store, beside that disk's index: its
/// second-stage page tables, device queues and threads.
#[cfg(any(not(test), unix))]
const HOST_SIDE: u64 = 64 << 20;
const RESERVE: u64 = 2 * GIB;
const RECLAIM: u64 = 3 * GIB;
/// The least RAM of a host whose VM pool grows while no native domain runs.
const GROWS: u64 = 24 * GIB;
/// What a frozen template keeps of the host's RAM where that is taken page by page: the kernel and
/// PID 1 touched little more than half of this.
const TEMPLATE: u64 = 256 << 20;

#[derive(Clone, Copy)]
struct Budget {
    total: u64,
    free: u64,
    compiling: bool,
    /// A guest takes only the RAM it touches, and its disk is in the store: a template costs next to
    /// nothing, so that a small host has the room for one large guest.
    lean: bool,
    /// The bytes of the guests' kernel and initrd.
    images: u64,
    /// The node's dev switch. While it is off no guest boots, and an idle one gives its RAM back.
    dev: bool,
}

impl Budget {
    fn size(self) -> u64 {
        if self.one_large() { return (self.total / 5 * 2).min(6 * GIB) & !((2 << 20) - 1); }
        // Preserve room for the desktop and a native domain on smaller hosts. Those keep
        // one size: each domain would evict the larger template and force a boot.
        let small = self.compiling || self.total < GROWS;
        let share = if small { self.total / 4 } else { self.total / 8 * 3 };
        share.min(if small { 4 * GIB } else { 6 * GIB }) & !((2 << 20) - 1)
    }

    /// Whether all that this host can spare goes to a single guest.
    fn one_large(self) -> bool { self.lean && self.total < GROWS }

    /// What a lean host's template keeps, with the kernel and initrd that were copied into it.
    fn template(self) -> u64 { TEMPLATE.saturating_add(self.images) }

    /// The RAM it takes to get a guest ready. The host holds the images too until it has booted.
    fn boot(self) -> u64 { (if self.lean { self.template() } else { self.size() }).saturating_add(self.images) }

    fn admit(self, additional: u64) -> Result<(), String> {
        if !self.dev { return Err("busy: this node's dev switch is off".into()); }
        if self.size() < makepad_agent_vm::vmm::guest_mem::RAM_MIN || self.free.min(self.total) < additional.saturating_add(RESERVE) {
            return Err("busy: VM would leave less than 2 GiB available".into());
        }
        Ok(())
    }
}

/// The guest RAM in a boot allowance of `bytes`: all of it where the disk is in the store
/// (`stored`), else what a disk in RAM leaves.
fn guest_ram(bytes: u64, stored: bool) -> u64 {
    use makepad_agent_vm::vmm::guest_mem::{RamLayout, RAM_MIN};
    if !stored { return BuildGuest::ram_bytes(bytes); }
    if bytes < RAM_MIN { 0 } else { RamLayout::for_ram_bytes(bytes).total() }
}

/// What a guest with a GPU takes beside its RAM: the frame provider, guest roots and BAR backing.
fn gpu_share(bytes: u64) -> u64 { (bytes / 4) & !((2 << 20) - 1) }

/// Whether a guest kernel has the VirtIO GPU driver, by the driver's name in its image. Only an
/// uncompressed image can be searched, an arm64 `Image` or a `vmlinux`: an x86 `bzImage`
/// is taken to have it. A guest without it is not asked for a GPU.
fn drives_gpu(kernel: &[u8]) -> bool {
    const NAME: &[u8] = b"virtio_gpu";
    let raw = kernel.starts_with(b"\x7fELF") || makepad_os_core::arm64::ImageHeader::parse(kernel).is_ok();
    !raw || kernel.windows(NAME.len()).any(|w| w == NAME)
}

/// The bytes of the guest kernel that [`restore_kernel`] makes of a file of `stored` bytes. Reads no
/// more of `file` than a packed one's tables, so that the RAM for it can be asked for first.
fn kernel_len(mut file: impl Read, stored: u64, budget: u64) -> io::Result<u64> {
    use makepad_os_core::lz4_boot::{is_mkplz4, parse_header_prefix, prefix_len, Lz4BootError, MKPLZ4_HEADER_LEN};
    let damaged = |e: Lz4BootError| io::Error::new(io::ErrorKind::InvalidData, format!("damaged VM kernel: {e:?}"));
    let mut head = Vec::new();
    file.by_ref().take(MKPLZ4_HEADER_LEN as u64).read_to_end(&mut head)?;
    if !is_mkplz4(&head) { return Ok(stored); }
    let tables = prefix_len(&head, budget).map_err(damaged)? - head.len();
    file.take(tables as u64).read_to_end(&mut head)?;
    Ok(parse_header_prefix(&head, stored as usize, budget).map_err(damaged)?.uncompressed_len)
}

/// The guest kernel as the VMM loads it, restored if the file is packed. `budget` is the RAM
/// admitted for the VM, which no kernel may exceed.
fn restore_kernel(stored: Vec<u8>, budget: u64) -> io::Result<Vec<u8>> {
    let (start, len, packed) = (Instant::now(), stored.len(), makepad_os_core::lz4_boot::is_mkplz4(&stored));
    let kernel = makepad_os_core::lz4_boot::unpack(stored, budget)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("damaged VM kernel: {e:?}")))?;
    if packed { eprintln!("[devhub] VM kernel: {len} bytes restored to {} in {:?}", kernel.len(), start.elapsed()); }
    Ok(kernel)
}

/// The vCPUs of a guest that `BuildGuest::vcpus` allows `cpus`. An arm64 host's cores are not
/// alike: the guest gets three in five, 6 of a 10-core M4, and the host keeps the rest.
fn guest_cpus(cpus: u32, host_cores: u32, arm: bool) -> u32 {
    if arm { cpus.min((host_cores * 3 / 5).max(1)) } else { cpus }
}

/// `stored`: the disk is in the store, and `overlay` all that the host needs beside the RAM.
#[cfg(any(test, all(target_arch = "x86_64", feature = "gpu-pci")))]
fn exclusive_ram(reserved: u64, overlay: u64, stored: bool) -> u64 {
    let left = reserved.saturating_sub(overlay);
    guest_ram(if stored { left } else { BuildGuest::ram_bytes(reserved).min(left) }, true)
}

#[cfg(not(test))]
use makepad_agent_vm::vmm::{HypervisorBackend, vsock_bridge::VsockBridge};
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
        on_a_clone("GPU probe", "gpu-probe", &self.open, |session, state, events| session.probe_gpu(state, events, BOOT, None))
    }
}

/// Runs `check` on a clone of the template that serves no lease, and drops the clone.
fn on_a_clone<T>(what: &str, id: &str, open: &Arc<CloneVm>,
    check: impl FnOnce(&Session, &State, &Receiver<()>) -> io::Result<T>) -> io::Result<T> {
    let (guest, events) = Guest::new(BuildMounts::default());
    let CloneSession { guard, host, mut owner, console, .. } = open(id, guest.mount.clone(), guest.wake.clone())?;
    let session = Session::new(host, guest.wake.clone());
    let result = session.resume(&guest.state, &events, BOOT).and_then(|()| check(&session, &guest.state, &events));
    session.host.close();
    drop(guard);
    let crash = owner.stop();
    drop(owner);
    result.map_err(|e| {
        let tail = console.map_or_else(Vec::new, ConsoleTail::finish);
        io::Error::other(crash_reports::vm_report(what, &[], &e.to_string(), crash.as_deref(), &tail))
    })
}

/// What a guest's own programs say of its images. Nothing on the host names these.
#[derive(Debug, Default, PartialEq)]
struct GuestFacts {
    /// The release of its rustc, empty without one.
    rustc: String,
    /// The targets that rustc has a std for, by the same sign as on any other node.
    targets: Vec<String>,
    /// Its kernel and PID 1 took up the swap disk they were offered.
    swaps: bool,
}

impl GuestFacts {
    /// Fails where a rustc that is there does: only an image without one has none. A kernel without
    /// swap has no list of it.
    const ASK: &str = r#"set -e
if command -v rustc >/dev/null 2>&1; then
    version=$(rustc -vV)
    root=$(rustc --print sysroot)
    echo "$version" | while read -r key value; do [ "$key" != release: ] || echo "rustc $value"; done
    for core in "$root"/lib/rustlib/*/lib/libcore-*.rlib; do
        [ ! -f "$core" ] || { dir=${core%/lib/*}; echo "target ${dir##*/}"; }
    done
fi
[ ! -r /proc/swaps ] || while read -r disk rest; do case $disk in /dev/*) echo "swap $disk";; esac; done < /proc/swaps"#;

    fn read(said: &str) -> Self {
        let mut facts = Self::default();
        for line in said.lines() {
            match line.trim_end().split_once(' ') {
                Some(("rustc", release)) => facts.rustc = release.into(),
                Some(("target", target)) => facts.targets.push(target.into()),
                Some(("swap", _)) => facts.swaps = true,
                _ => {}
            }
        }
        facts.targets.sort();
        facts.targets.dedup();
        facts
    }
}

/// How a template's guests are asked for their [`GuestFacts`].
struct GuestCheck {
    /// Opens a clone whose disks are in the host's RAM, with a little swap to take up.
    open: Arc<CloneVm>,
    /// The failures so far, and when to ask again.
    failed: Mutex<Option<(usize, Instant)>>,
}

impl GuestCheck {
    /// How long to wait after the first failure, the second and all others.
    const RETRY: [Duration; 3] = [Duration::from_secs(30), Duration::from_secs(60), Duration::from_secs(5 * 60)];

    fn new(open: Arc<CloneVm>) -> Self { Self { open, failed: Mutex::default() } }

    fn due(&self) -> bool { self.failed.lock().unwrap().is_none_or(|(_, again)| Instant::now() >= again) }

    /// Returns how long to wait before the next try.
    fn fail(&self) -> Duration {
        let mut failed = self.failed.lock().unwrap();
        let before = failed.map_or(0, |(times, _)| times);
        let wait = Self::RETRY[before.min(Self::RETRY.len() - 1)];
        *failed = Some((before + 1, Instant::now() + wait));
        wait
    }

    fn ask(&self) -> io::Result<GuestFacts> {
        on_a_clone("toolchain probe", "guest-probe", &self.open, |session, state, events| {
            // Swap comes with `/target`, and commands only run after all mounts.
            session.mount_filesystems(state, events, BOOT)?;
            session.output(events, BOOT, &["/bin/sh", "-c", GuestFacts::ASK]).map(|said| GuestFacts::read(&said))
        })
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
    /// The boot allowance used to size guest RAM.
    bytes: u64,
    /// RAM needed if the guest writes every block in its private disk.
    overlay: u64,
    /// Where the private disks of guests to come are, if not in that RAM. A warm guest has its own
    /// there already, but one with a PCI GPU to itself needs another.
    volumes: Option<Arc<volumes::Volumes>>,
    template: bool,
    gpu: Option<Arc<GpuBoot>>,
    /// For a template.
    check: Option<Arc<GuestCheck>>,
}

impl Prepared {
    fn ram(&self) -> u64 { guest_ram(self.bytes, self.volumes.is_some()) }

    /// What a guest without a GPU can take from its host: its RAM and its private disk.
    fn reservation(&self) -> u64 {
        if self.volumes.is_some() { return self.ram().saturating_add(self.overlay); }
        // Reuse the disk allowance already in the boot budget. A large
        // target consumes more host RAM, never the guest's advertised RAM.
        self.bytes.saturating_add(self.overlay.saturating_sub(self.bytes - self.ram()))
    }

    /// The same with the RAM behind a GPU's frames and mappings.
    fn gpu_reservation(&self) -> u64 {
        self.reservation().saturating_add(if self.gpu.is_some() { gpu_share(self.bytes) } else { 0 })
    }

    /// Whether a volume can be had for one more guest.
    fn disk_room(&self) -> bool { self.volumes.as_ref().is_none_or(|v| v.room()) }

    /// The guests that fit beside what else this host holds, `budget.free` being what they and
    /// the running ones share. A host too full for one now still names one: its lease waits.
    fn slots(&self, budget: Budget) -> u32 {
        let most = self.most(budget);
        if !self.template || most == 0 { return most; }
        // The scheduler grants none of the RAM within this share either.
        let margin = RESERVE.max((budget.total as f64 * RAM_MARGIN_SHARE) as u64);
        let fit = budget.free.min(budget.total).saturating_sub(margin) / self.reservation();
        fit.clamp(1, u64::from(most)) as u32
    }

    /// The guests this host holds with nothing else on it.
    fn most(&self, budget: Budget) -> u32 {
        // One handle and the immutable backing stay with a template.
        // An unfrozen guest is consumed whole and cannot be shared.
        if !self.template { return u32::from(self.reservation() <= budget.total.saturating_sub(RESERVE)); }
        let template = if budget.lean { budget.template() } else { self.ram() };
        let count = budget.total.saturating_sub(RESERVE + template) / self.reservation();
        count.min(if budget.one_large() { 1 } else { (makepad_os_core::hv::HV_MAX_VMS - 1) as u64 }) as u32
    }

    /// What a guest takes from its host.
    fn reserves(&self, gpu: VmGpu) -> u64 {
        if gpu == VmGpu::None { self.reservation() } else { self.gpu_reservation() }
    }

    /// Whether a guest that takes `more` fits beside the ones that were granted `held`. It holds
    /// `resident` of it already, as measured.
    fn admit(&self, budget: Budget, held: u64, more: u64, resident: u64) -> Result<(), String> {
        if self.bytes == 0 || self.bytes > budget.size() { return Err("busy: VM budget changed".into()); }
        if held >= self.reservation().saturating_mul(self.most(budget) as u64) { return Err("busy: all VM slots reserved".into()); }
        if self.template && !self.disk_room() { return Err("busy: no disk space for a VM target".into()); }
        // Guests can be nearly free at admission, then dirty all their private RAM.
        budget.admit(held.saturating_add(more.saturating_sub(resident.min(self.ram()))))
    }
}

/// A warm guest is consumed by its first lease. A template gives each
/// lease private RAM and a separate writable view of the same disk base.
struct Pool {
    budget: Arc<dyn Fn() -> Budget + Send + Sync>,
    prepare: Arc<dyn Fn(u64) -> io::Result<Prepared> + Send + Sync>,
    ready: Arc<Mutex<Option<Prepared>>>,
    warming: Arc<AtomicBool>,
    reclaims: &'static Reclaims,
    /// All templates come from the images this node started with, so one's answer is every one's.
    facts: Arc<OnceLock<GuestFacts>>,
}

/// How often the RAM is measured again when guests gave some back meanwhile.
const MEASURES: u32 = 4;

impl Pool {
    /// The budget with the RAM the leased guests hold counted as free, since `held.reserved`
    /// charges them for all of theirs. Their dirty disk blocks and whatever else the host took
    /// stay taken: only what the hypervisor measured is given back. None while guests keep
    /// giving RAM back: the caller asks again later.
    fn measure(&self, held: &Held, vm: &Prepared) -> Option<Measured> {
        if held.guests.is_empty() && vm.template { return Some(Measured { budget: (self.budget)(), warm: 0 }); }
        let resident = || (held.guests.iter().map(|guest| guest()).collect::<Vec<_>>(), vm.backend.resident());
        (0..MEASURES).find_map(|_| self.reclaims.sample(|| {
            // With no RAM going back a guest only takes more, so its first reading is at most
            // what it held when the free RAM was read. One that ended by then has no second.
            let (first, warm) = resident();
            let budget = (self.budget)();
            let (second, warm_after) = resident();
            let held = first.iter().zip(&second).fold(0u64, |sum, (a, b)| sum.saturating_add(*a.min(b)));
            Measured { budget: Budget { free: budget.free.saturating_add(held), ..budget }, warm: warm.min(warm_after) }
        }))
    }

    fn boot(budget: Arc<dyn Fn() -> Budget + Send + Sync>,
        prepare: impl Fn(u64) -> io::Result<Prepared> + Send + Sync + 'static) -> io::Result<Self> {
        let initial = budget();
        let bytes = initial.size();
        // Keep the probed pool in the idle path through startup memory
        // pressure. A failed image boot is still reported to the caller.
        let vm = match initial.admit(initial.boot()) {
            Ok(()) => Some(prepare(bytes)?),
            Err(reason) => {
                eprintln!("[devhub] VM boot deferred: {reason}");
                None
            }
        };
        Ok(Self { budget, prepare: Arc::new(prepare), ready: Arc::new(Mutex::new(vm)), warming: Arc::default(), reclaims: &RECLAIMS, facts: Arc::default() })
    }

    fn gpu_ready(&self, vm: &Prepared, budget: Budget) -> bool {
        let Some(gpu) = &vm.gpu else { return false };
        vm.template && !self.warming.load(Ordering::Acquire) && gpu.verified.get() == Some(&true)
            && vm.bytes <= budget.size() && vm.disk_room() && self.swap_ready(vm) && budget.admit(vm.gpu_reservation()).is_ok() && vm.backend.healthy() && (gpu.healthy)()
    }

    /// Whether the next guest gets the swap that this node names. A lease was placed by that: it waits
    /// for a guest that ends rather than run short.
    fn swap_ready(&self, vm: &Prepared) -> bool {
        !vm.template || !self.facts.get().is_some_and(|f| f.swaps) || vm.volumes.as_ref().is_none_or(|v| v.swap_ready())
    }

    /// Does `work` on a clone in the background, unless one is under way. No lease starts meanwhile.
    fn probe(&self, work: impl FnOnce() + Send + 'static) {
        if self.warming.swap(true, Ordering::AcqRel) { return; }
        let warming = self.warming.clone();
        if let Err(e) = std::thread::Builder::new().name("devhub-probe".into()).spawn(move || {
            work();
            warming.store(false, Ordering::Release);
        }) {
            self.warming.store(false, Ordering::Release);
            eprintln!("[devhub] VM probe worker: {e}");
        }
    }

    /// Asks until a guest has answered: without an answer the node gets no builds.
    fn ask_guest(&self, vm: &Prepared, budget: Budget) {
        let Some(check) = vm.check.as_ref().filter(|_| self.facts.get().is_none()) else { return };
        // The clone builds nothing: where RAM is taken as it is touched it needs little more than its
        // template did.
        let needs = if budget.lean { budget.template() } else { vm.reservation() };
        if !check.due() || budget.admit(needs).is_err() { return; }
        let (check, facts, volumes) = (check.clone(), self.facts.clone(), vm.volumes.clone());
        self.probe(move || {
            match check.ask() {
                Ok(said) => {
                    eprintln!("[devhub] VM guests: rustc {}, std for {}, {}", if said.rustc.is_empty() { "none" } else { &said.rustc },
                        if said.targets.is_empty() { "no target".into() } else { said.targets.join(" ") }, if said.swaps { "swap" } else { "no swap" });
                    // Before the node names any: a lease that was placed by it gets it.
                    if let Some(volumes) = volumes.filter(|_| said.swaps) { volumes.promise_swap(); }
                    let _ = facts.set(said);
                }
                Err(e) => eprintln!("[devhub] VM guests' toolchain and swap unknown, asked again in {:?}: {e}", check.fail()),
            }
        });
    }

    fn verify_gpu(&self, vm: &Prepared, budget: Budget) {
        let Some(gpu) = &vm.gpu else { return };
        if !vm.template || gpu.verified.get().is_some() || !(gpu.healthy)() || budget.admit(vm.gpu_reservation()).is_err() { return; }
        let gpu = gpu.clone();
        self.probe(move || {
            let result = gpu.verify();
            let _ = gpu.verified.set(result.is_ok());
            if let Err(e) = result { eprintln!("[devhub] GPU template unavailable: {e}"); }
        });
    }

    fn replenish(&self, budget: Budget) {
        let bytes = budget.size();
        if budget.admit(budget.boot()).is_err() || self.warming.swap(true, Ordering::AcqRel) { return; }
        let (ready, prepare, warming) = (self.ready.clone(), self.prepare.clone(), self.warming.clone());
        if let Err(e) = std::thread::Builder::new().name("devhub-boot".into()).spawn(move || {
            let result = prepare(bytes).map(|vm| *ready.lock().unwrap() = Some(vm));
            warming.store(false, Ordering::Release);
            match result {
                Ok(()) => eprintln!("[devhub] VM pool replenished, allowance {bytes} bytes"),
                Err(e) => eprintln!("[devhub] VM boot: {e}"),
            }
        }) {
            self.warming.store(false, Ordering::Release);
            eprintln!("[devhub] VM worker: {e}");
        }
    }
}

impl VmLeaseBackend for Pool {
    fn reserve(&self, held: &Held, gpu: VmGpu) -> Result<u64, String> {
        if self.warming.load(Ordering::Acquire) { return Err("busy: preparing a VM".into()); }
        let ready = self.ready.try_lock().map_err(|_| "busy: VM pool")?;
        let Some(vm) = ready.as_ref() else {
            if held.reserved == 0 { self.replenish((self.budget)()); }
            return Err("busy: preparing a VM".into());
        };
        // A larger idle allowance does not enlarge an existing guest.
        let reserved = vm.reserves(gpu);
        let Measured { budget, warm } = self.measure(held, vm).ok_or(UNSETTLED)?;
        if !self.swap_ready(vm) { return Err("busy: guests hold the swap space".into()); }
        // Only a guest without a GPU is the warm one.
        vm.admit(budget, held.reserved, reserved, if gpu == VmGpu::None { warm } else { 0 })?;
        Ok(reserved)
    }

    fn capacity(&self, held: &Held, exclusive: Option<&ExclusiveBoot>) -> Option<(f64, VmPool)> {
        let ready = self.ready.try_lock().ok()?;
        let vm = ready.as_ref()?;
        let Measured { budget, warm } = self.measure(held, vm)?;
        if vm.bytes == 0 || vm.bytes > budget.size() { return None; }
        let slots = vm.slots(budget);
        if slots == 0 { return None; }
        let venus = vm.template && vm.gpu.as_ref().is_some_and(|g| g.verified.get() == Some(&true));
        let mut pool = VmPool::new(slots, vm.reservation() as f64 / GIB as f64, venus, exclusive.is_some());
        pool.gpu_reserve_gb = vm.gpu_reservation() as f64 / GIB as f64;
        pool.cpu_ready = !self.warming.load(Ordering::Acquire) && vm.backend.healthy() && self.swap_ready(vm)
            && vm.admit(budget, held.reserved, vm.reservation(), warm).is_ok();
        pool.venus_ready = self.gpu_ready(vm, budget);
        pool.exclusive_ready = held.reserved == 0 && vm.disk_room() && self.swap_ready(vm) && !self.warming.load(Ordering::Acquire)
            && budget.admit(vm.gpu_reservation()).is_ok() && exclusive.is_some_and(|p| (p.ready)());
        Some((vm.ram() as f64 / GIB as f64, pool))
    }

    fn facts(&self) -> Option<&GuestFacts> { self.facts.get() }

    fn acquire_gpu(&self, lease: &str) -> Result<Arc<Guest>, String> {
        let ready = self.ready.try_lock().map_err(|_| "busy: VM pool")?;
        let vm = ready.as_ref().filter(|vm| self.gpu_ready(vm, (self.budget)())).ok_or("busy: VM GPU unavailable")?;
        let gpu = vm.gpu.as_ref().ok_or("VM GPU unavailable")?;
        Disposable::spawn(lease, BOOT, gpu.crashes.clone(), GuestSetup::Gpu, vm.volumes.as_ref(), gpu.open.clone())
    }

    fn idle(&self) {
        if self.warming.load(Ordering::Acquire) { return; }
        let budget = (self.budget)();
        let mut ready = self.ready.lock().unwrap();
        if !budget.dev || budget.free < RECLAIM || ready.as_ref().is_some_and(|v| v.bytes > budget.size() || !v.backend.healthy()) {
            ready.take();
        }
        if let Some(vm) = ready.as_ref() {
            if let Some(volumes) = &vm.volumes { volumes.sweep(); }
            self.ask_guest(vm, budget);
            self.verify_gpu(vm, budget);
        } else if budget.dev && budget.free >= budget.boot() + RECLAIM {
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
            budget.admit(budget.boot())?;
            self.replenish(budget);
            return Err("busy: preparing a VM".into());
        };
        let Measured { budget, warm } = self.measure(&Held::default(), vm).ok_or(UNSETTLED)?;
        vm.admit(budget, 0, vm.reservation(), warm)?;
        let guest = vm.backend.acquire(lease);
        // A template outlives a lease that has to wait for disk space.
        if !vm.template || guest.as_ref().is_err_and(|e| !e.starts_with("busy:")) { ready.take(); }
        guest
    }
}

impl VmRunner {
    pub(super) fn cores(&self) -> u32 { self.cores }

    /// The GiB that a guest can swap to in the store, however many run now: a lease that needs them
    /// waits for its turn. 0 until a guest was seen to swap.
    pub(super) fn swap_gb(&self) -> f64 {
        let Some(volumes) = self.volumes.as_ref().filter(|_| self.backend.facts().is_some_and(|f| f.swaps)) else { return 0.0 };
        volumes.swap_share() as f64 / GIB as f64
    }

    /// The release of the guests' rustc, empty until one was asked.
    pub(super) fn rustc(&self) -> &str { self.backend.facts().map_or("", |f| &f.rustc) }

    /// The targets the guests' toolchain has a std for, none until one was asked.
    pub(super) fn rust_targets(&self) -> &[String] { self.backend.facts().map_or(&[], |f| &f.targets) }

    fn held(leases: &HashMap<String, Lease>) -> Held {
        Held {
            reserved: leases.values().fold(0, |sum, l| sum.saturating_add(l.reserved)),
            guests: leases.values().map(|l| -> Resident {
                let (state, reserved) = (l.guest.state.clone(), l.reserved);
                // Never more than the guest was charged for.
                Box::new(move || state.resident_bytes().min(reserved))
            }).collect(),
        }
    }

    /// A busy pool keeps its last measured shape so a waiting request
    /// stays eligible, but cannot obtain a grant from a stale reading.
    pub(super) fn capacity(&self) -> Option<(f64, VmPool)> {
        let mut previous = self.previous.try_lock().ok()?;
        if let Ok(mut leases) = self.leases.try_lock() {
            Self::reap(&mut leases);
            let held = Self::held(&leases);
            if let Some((ram, mut pool)) = self.backend.capacity(&held, self.exclusive.as_ref()) {
                pool.venus_ready &= leases.is_empty();
                pool.cpu_ready &= leases.len() < pool.slots as usize && leases.values().all(|l| l.gpu == VmGpu::None);
                *previous = Some((ram, pool));
                return *previous;
            }
        }
        previous.map(|(ram, p)| (ram, VmPool { cpu_ready: false, venus_ready: false, exclusive_ready: false, ..p }))
    }

    /// Lets go of ended leases whose guests have given their disks back.
    fn reap(leases: &mut HashMap<String, Lease>) {
        leases.retain(|_, l| !(l.guest.state.save.load(Ordering::Acquire) && l.guest.state.done.load(Ordering::Acquire)));
    }

    pub(super) fn idle(&self) {
        if let Ok(mut leases) = self.leases.try_lock() {
            Self::reap(&mut leases);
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
    use super::volumes::{Base, GrownExt2, TargetDisk, VolumeStore, Volumes};
    use makepad_agent_vm::makepados_vm::MakepadOsVmTemplate;
    use makepad_agent_vm::vmm::{VmmError, machine::LinuxDevices, cow_block::{CowDisk, RamDelta},
        virtio_blk::{BlockBackend, StoreExtentIo, StoreExtentBackend}};
    use makepad_os_core::abi::{KernelPalTable, StoreKvSnap};
    use makepad_os_core::hv::HV_FEAT_DEMAND_RAM;
    use makepad_os_core::store::{EXTENT_KIND_VM_SWAP, EXTENT_KIND_VM_VOLUME, VM_ROOTFS_EXTENT_ID as ROOT, VM_SWAPS, VM_SWAP_EXTENT_ID, VM_TARGET_EXTENT_ID as TARGET, VM_VOLUMES, VM_VOLUME_EXTENT_ID};

    pub type Factory = Box<dyn Fn() -> Result<Box<dyn HypervisorBackend + Send>, VmmError> + Send + Sync>;
    type Target = CowDisk<StoreExtentBackend<Store>, RamDelta>;
    /// The most a guest's `/target` holds, on a store with the room.
    const TARGET_MOST: u64 = 32 * GIB;
    /// The most a guest can swap to.
    const SWAP_MOST: u64 = 8 * GIB;

    #[derive(Clone)]
    struct Store {
        pal: &'static KernelPalTable,
        /// A guest's own volume, not one of the provisioned images.
        writable: bool,
    }

    impl StoreExtentIo for Store {
        fn read_blocks(&mut self, lba: u64, dst: &mut [u8]) -> bool {
            (self.pal.store_read_ext)(lba, dst.as_mut_ptr(), dst.len()) == 0
        }

        fn write_blocks(&mut self, lba: u64, src: &[u8], flush: bool) -> bool {
            if !self.writable { return src.is_empty(); }
            (self.pal.store_write_ext)(lba, src.as_ptr(), src.len(), u32::from(flush)) == 0
        }
    }

    /// Guests' disks as extents of one kind, their numbers after `first`.
    struct Extents {
        pal: &'static KernelPalTable,
        first: u64,
        slots: u64,
        kind: u8,
    }

    impl VolumeStore for Extents {
        fn slots(&self) -> u64 { self.slots }

        fn find(&self, slot: u64) -> Result<Option<Box<dyn BlockBackend>>, String> {
            match Images::disk(self.pal, self.first + slot, true) {
                Ok(disk) => Ok(Some(Box::new(disk))),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(format!("VM extent {slot} of kind {}: {e}", self.kind)),
            }
        }

        fn alloc(&self, slot: u64, bytes: u64) -> Result<bool, String> {
            let mut lba = 0;
            match (self.pal.store_alloc_ext)(self.first + slot, bytes, 0, self.kind, &mut lba) {
                0 => Ok(true),
                NO_SPACE => Ok(false),
                e => Err(format!("the store cannot make a VM disk ({e})")),
            }
        }

        fn free(&self, slot: u64) -> Result<bool, String> {
            match (self.pal.store_alloc_ext)(self.first + slot, 0, 0, self.kind, std::ptr::null_mut()) {
                0 => Ok(true),
                NO_ENTRY => Ok(false),
                e => Err(format!("the kernel cannot free an extent ({e})")),
            }
        }

        fn space(&self) -> Option<(u64, u64)> { crate::std_shim::store_free_bytes() }
    }

    /// `-ENOENT`.
    const NO_ENTRY: i32 = -2;
    /// `-ENOSPC`.
    const NO_SPACE: i32 = -28;

    /// A file of the store, read where it is. `File::open` copies all of one below `/vm` into RAM.
    struct Stored {
        pal: &'static KernelPalTable,
        snap: StoreKvSnap,
        at: u64,
    }

    impl Stored {
        fn open(pal: &'static KernelPalTable, path: &str) -> io::Result<Self> {
            let mut snap = StoreKvSnap::default();
            match (pal.store_kv_open)(path.as_ptr(), path.len(), &mut snap) {
                0 => Ok(Self { pal, snap, at: 0 }),
                e => Err(io::Error::other(format!("{path} not opened in the store ({e})"))),
            }
        }
    }

    impl Read for Stored {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = (self.pal.store_read_kv_range)(self.snap.handle, self.at, buf.as_mut_ptr(), buf.len());
            let n = usize::try_from(n).map_err(|_| io::Error::other(format!("the store cannot read a file ({n})")))?;
            self.at += n as u64;
            Ok(n)
        }
    }

    impl Drop for Stored {
        fn drop(&mut self) { (self.pal.store_kv_close)(self.snap.handle); }
    }

    /// The guests' volumes, or why their disks stay in RAM.
    fn volumes(pal: &'static KernelPalTable) -> Result<Arc<Volumes>, String> {
        let mut image = Images::disk(pal, TARGET, false).map_err(|e| e.to_string())?;
        let (_, total) = crate::std_shim::store_free_bytes().ok_or("the store's free space is unknown")?;
        let len = volumes::disk_len(total, image.len(), TARGET_MOST).ok_or("the store is too small")?;
        let open: Box<dyn Fn() -> Box<dyn BlockBackend> + Send + Sync> = match GrownExt2::new(image.clone(), len) {
            Some(grown) => Box::new(move || Box::new(grown.clone())),
            None => { let image = image.clone(); Box::new(move || Box::new(image.clone())) }
        };
        let started = Instant::now();
        let base = Base::new(&mut image, open).ok_or("the target image cannot be read")?;
        eprintln!("[devhub] VM target image read in {:?}", started.elapsed());
        let lanes = makepad_devhub::lease::caps::LeaseConf::load().work.join("dev/lane");
        let targets = Extents { pal, first: VM_VOLUME_EXTENT_ID, slots: VM_VOLUMES, kind: EXTENT_KIND_VM_VOLUME };
        let swaps = Extents { pal, first: VM_SWAP_EXTENT_ID, slots: VM_SWAPS, kind: EXTENT_KIND_VM_SWAP };
        Volumes::start(Box::new(targets), base, lanes, Some((Box::new(swaps), SWAP_MOST)))
    }

    /// The disk a template is frozen with.
    enum Frozen {
        Volume(TargetDisk),
        Ram(Arc<Mutex<Target>>),
    }

    impl Frozen {
        fn device(&self) -> Box<dyn BlockBackend> {
            match self {
                Self::Volume(disk) => Box::new(disk.clone()),
                Self::Ram(disk) => Box::new(disk.clone()),
            }
        }

        /// Makes the disks of the template's clones. The block worker saves the transport and the
        /// disk's identity only: a quiesced overlay belongs beside the frozen RAM.
        fn freeze(self) -> io::Result<Arc<dyn Fn() -> Box<dyn BlockBackend> + Send + Sync>> {
            Ok(match self {
                Self::Volume(disk) => Arc::new(move || Box::new(disk.clone())),
                Self::Ram(disk) => {
                    let frozen = Arc::try_unwrap(disk).map_err(|_| io::Error::other("VM target still active"))?
                        .into_inner().map_err(|_| io::Error::other("VM target failed"))?;
                    Arc::new(move || Box::new(frozen.fork()))
                }
            })
        }
    }

    // Dropping the lease guard stops the machine immediately. Its owner
    // stays on the session worker for the potentially slow vCPU and I/O joins.
    struct StopVm(Arc<DeviceBus>);

    impl Drop for StopVm {
        fn drop(&mut self) { self.0.stop(); }
    }

    fn resident(machine: &Arc<DeviceBus>) -> Resident {
        let machine = Arc::downgrade(machine);
        Box::new(move || machine.upgrade().and_then(|m| m.ram_stats()).map_or(0, |s| s.resident_bytes))
    }

    /// `devices` supplies a fresh disk and workspace per lease.
    fn template_opener(
        template: Arc<MakepadOsVmTemplate<DeviceBus>>,
        devices: impl Fn(&str, BuildMounts) -> io::Result<LinuxDevices> + Send + Sync + 'static,
        attach: impl Fn(&mut dyn HypervisorBackend, &mut Machine, &VsockBridge) -> io::Result<()> + Send + Sync + 'static,
    ) -> Arc<CloneVm> {
        Arc::new(move |lease, mount, wake| {
            let (mut vm, host) = MakepadOsVmBackend::start_from_template_with(
                &template, devices(lease, mount)?, BuildGuest::proxy(), wake, &attach)?;
            let console = vm.take_console().map(ConsoleTail::follow).transpose()?;
            Ok(CloneSession { guard: Some(Box::new(StopVm(vm.machine().clone()))), host,
                resident: resident(vm.machine()), owner: Box::new(vm), console })
        })
    }

    struct Images {
        pal: &'static KernelPalTable,
        cores: u32,
        create: Factory,
        gpu: Option<GpuHost>,
        crashes: Crashes,
        /// Without it each guest's disk is an overlay in RAM.
        volumes: Option<Arc<Volumes>>,
    }

    impl Images {
        fn disk(pal: &'static KernelPalTable, id: u64, writable: bool) -> io::Result<StoreExtentBackend<Store>> {
            let (mut lba, mut blocks, mut len) = (0, 0, 0);
            match (pal.store_find_extent)(id, &mut lba, &mut blocks, &mut len) {
                0 => {}
                NO_ENTRY => return Err(io::Error::new(io::ErrorKind::NotFound, "missing VM disk")),
                e => return Err(io::Error::other(format!("VM disk not looked up ({e})"))),
            }
            if len < 512 { return Err(io::Error::other("empty VM disk")); }
            StoreExtentBackend::new(Store { pal, writable }, lba, blocks, len)
                .ok_or_else(|| io::Error::other("invalid VM extent"))
        }

        fn target(&self) -> io::Result<(Target, u64)> {
            CowDisk::with_full_overlay(Self::disk(self.pal, TARGET, false)?)
                .ok_or_else(|| io::Error::other("invalid VM target overlay size"))
        }

        /// The RAM the host keeps for a guest's volume and its devices.
        fn volume_ram(volumes: &Volumes) -> u64 { volumes.ram() + HOST_SIDE }

        /// `target` serves a guest without a volume to come. The swap disk of one like that offers
        /// nothing, but is there: a clone has the devices of its template.
        fn guest(&self, ram: u64, mount: &BuildMounts, target: impl BlockBackend + 'static) -> io::Result<BuildGuest> {
            if ram < makepad_agent_vm::vmm::guest_mem::RAM_MIN { return Err(io::Error::other("insufficient VM RAM")); }
            mount.lease.report_host_space(crate::std_shim::store_free_bytes);
            let target: Box<dyn BlockBackend> = match &mount.target {
                Some(volume) => Box::new(volume.disk()),
                None => Box::new(target),
            };
            let swap = match &mount.target {
                Some(volume) => volume.swap(),
                None => self.volumes.as_ref().and_then(|v| v.unbound_swap()),
            };
            let mut guest = BuildGuest::new(ram, self.cores,
                Box::new(Self::disk(self.pal, ROOT, false)?), target, &mount.source, &mount.lease);
            guest.devices.swap_disk = swap.map(|s| Box::new(s) as Box<dyn BlockBackend>);
            Ok(guest)
        }

        /// The bytes that [`Self::images`] returns, from the files' sizes and headers alone.
        fn images_len(pal: &'static KernelPalTable, budget: u64) -> io::Result<u64> {
            let kernel = Stored::open(pal, BuildGuest::KERNEL)?;
            let stored = kernel.snap.byte_len;
            let initrd = match std::fs::metadata("/vm/initrd") {
                Ok(file) => file.len(),
                Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
                Err(e) => return Err(e),
            };
            Ok(kernel_len(kernel, stored, budget)? + initrd)
        }

        fn images(budget: u64) -> io::Result<(Vec<u8>, Option<Vec<u8>>)> {
            let kernel = restore_kernel(std::fs::read(BuildGuest::KERNEL)?, budget)?;
            let initrd = match std::fs::read("/vm/initrd") {
                Ok(data) => Some(data),
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => return Err(e),
            };
            Ok((kernel, initrd))
        }

        /// The devices of a clone that no lease has: what it writes stays in the host's RAM, and it
        /// is offered a little of that as swap.
        fn trial(&self, ram: u64, mount: &BuildMounts, target: Box<dyn BlockBackend>) -> io::Result<LinuxDevices> {
            let (target, _) = CowDisk::with_full_overlay(target).ok_or_else(|| io::Error::other("invalid VM target overlay size"))?;
            let mut devices = self.guest(ram, mount, target)?.devices;
            if let Some(swap) = self.volumes.as_ref().and_then(|v| v.trial_swap()) { devices.swap_disk = Some(Box::new(swap)); }
            Ok(devices)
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
                    Disposable::start(lease, BOOT, images.crashes.clone(), setup, images.volumes.clone().as_ref(), move |id, mount, wake, state| {
                        let (kernel, initrd) = Self::images(bytes)?;
                        state.active()?;
                        let guest = if let Some(volumes) = &images.volumes {
                            images.guest(exclusive_ram(bytes, Self::volume_ram(volumes), true), &mount, volumes.unbound())?
                        } else {
                            let (target, overlay) = images.target()?;
                            images.guest(exclusive_ram(bytes, overlay, false), &mount, target)?
                        };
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
                            Ok(host) => Ok(CloneSession { guard: None, host, resident: resident(vm.machine()), owner: Box::new(vm), console }),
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
            let (kernel, initrd) = Self::images(bytes)?;
            let gpu = self.gpu.filter(|_| {
                let drives = drives_gpu(&kernel);
                if !drives { eprintln!("[devhub] VM: the guest kernel has no virtio_gpu, so no guest gets a GPU"); }
                drives
            });
            let ram = guest_ram(bytes, self.volumes.is_some());
            // A template never mounts its disk. A guest that is kept has one of its own from the start:
            // no lease names its lane or takes another, so it is not in the guest's mounts.
            let boot = |template: bool| {
                let mount = BuildMounts::default();
                let mut own = None;
                let (disk, overlay) = match &self.volumes {
                    Some(volumes) if template => (Frozen::Volume(volumes.unbound()), Self::volume_ram(volumes)),
                    Some(volumes) => {
                        let target = volumes.target().map_err(io::Error::other)?;
                        target.want("", "");
                        target.open(&|| true).map_err(io::Error::other)?;
                        let disk = target.disk();
                        own = Some(target);
                        (Frozen::Volume(disk), Self::volume_ram(volumes))
                    }
                    None => {
                        let (target, overlay) = self.target()?;
                        (Frozen::Ram(Arc::new(Mutex::new(target))), overlay)
                    }
                };
                eprintln!("[devhub] VM guest RAM {ram} bytes, target {} bytes, {overlay} bytes of host RAM for it", disk.device().len());
                let mut guest = self.guest(ram, &mount, disk.device())?;
                if let Some(swap) = own.as_ref().and_then(|own| own.swap()) { guest.devices.swap_disk = Some(Box::new(swap)); }
                let hv = (self.create)().map_err(|e| io::Error::other(format!("vm_create: {e:?}")))?;
                let vm = guest.boot(hv, &kernel, initrd.as_deref())?;
                Ok::<_, io::Error>((vm, mount, disk, overlay, own))
            };
            let clones = self.pal.version >= 15;
            let (vm, mount, disk, overlay, own) = boot(clones)?;
            let (mut vm, mount, overlay, own) = if clones {
                match vm.freeze(BOOT).and_then(|template| { template.check_clone()?; Ok(template) }) {
                    Ok(template) => {
                        let fork = disk.freeze()?;
                        let template = Arc::new(template);
                        let (images, unwritten) = (self.clone(), fork.clone());
                        let trial = move |_: &str, mount: BuildMounts| images.trial(ram, &mount, unwritten());
                        let check = GuestCheck::new(template_opener(template.clone(), trial, |_, _, _| Ok(())));
                        let images = self.clone();
                        let devices = move |_: &str, mount: BuildMounts| Ok(images.guest(ram, &mount, fork())?.devices);
                        let open = template_opener(template.clone(), devices.clone(), |_, _, _| Ok(()));
                        let gpu = gpu.map(|host| Arc::new(GpuBoot {
                            healthy: Box::new(host.healthy), verified: OnceLock::new(), crashes: self.crashes.clone(),
                            open: template_opener(template, devices, move |hv, machine, bridge| {
                                (host.attach)(hv, machine, bridge, gpu_share(bytes))
                            }),
                        }));
                        let volumes = self.volumes.clone();
                        let backend = Disposable { open, timeout: BOOT, setup: GuestSetup::Build, crashes: self.crashes.clone(), volumes: volumes.clone() };
                        return Ok(Prepared { backend: Box::new(backend), bytes, overlay, volumes, template: true, gpu, check: Some(Arc::new(check)) });
                    }
                    Err(e) => {
                        eprintln!("[devhub] template unavailable, booting warm: {e}");
                        drop((mount, disk));
                        let (vm, mount, _, overlay, own) = boot(false)?;
                        (vm, mount, overlay, own)
                    }
                }
            } else { (vm, mount, overlay, own) };
            let console = vm.take_console().map(ConsoleTail::follow).transpose()?;
            let transport = vm.accept_agent(BOOT)?.ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "guest agent"))?;
            // Its volume goes last, once the machine has stopped.
            let guard = (StopVm(vm.machine().clone()), own);
            let resident = resident(vm.machine());
            let owner = Postmortem { guest: "the warm guest".into(), owner: Some(Box::new(vm)), console, crashes: self.crashes.clone() };
            let runner = VmRunner::start_warm(owner, Some(mount), guard, transport, BuildGuest::proxy(), resident)?;
            Ok(Prepared { backend: runner.backend, bytes, overlay, volumes: self.volumes.clone(), template: false, gpu: None, check: None })
        }
    }

    /// The provisioned images, or which one is missing.
    fn check_images(pal: &'static KernelPalTable) -> Result<(), String> {
        if !std::path::Path::new(BuildGuest::KERNEL).is_file() { return Err(format!("no guest kernel at {}", BuildGuest::KERNEL)); }
        for (name, id) in [("root", ROOT), ("target", TARGET)] {
            Images::disk(pal, id, false).map_err(|e| format!("no VM {name} disk in the store ({e})"))?;
        }
        Ok(())
    }

    /// `Err` inside says why the node has no VM to offer.
    pub(in super::super) fn provision(pal: &'static KernelPalTable, create: Factory, sources: Arc<super::super::LeaseSources>,
        compiling: impl Fn() -> bool + Send + Sync + 'static) -> io::Result<Result<VmRunner, String>> {
        let crashes = Crashes::new(CrashDir::system());
        let (mut backend_max, mut demand) = (0, false);
        if let Err(why) = probe(|| {
            let mut machine = create()?;
            let caps = machine.caps()?;
            (backend_max, demand) = (caps.max_vcpus, caps.features & HV_FEAT_DEMAND_RAM != 0);
            Ok(machine)
        }, || check_images(pal))? {
            return Ok(Err(why));
        }
        let volumes = volumes(pal).map_err(|why| eprintln!("[devhub] VM targets stay in RAM: {why}")).ok();
        let stored = volumes.is_some();
        let budget = move |images| Budget {
            lean: stored && demand,
            images,
            total: pal.total_ram_bytes,
            free: (pal.free_frames)().saturating_mul(pal.page_size),
            compiling: compiling(),
            dev: makepad_devhub::lease::exec::writes_allowed(),
        };
        let initial = budget(0);
        let minimum = Budget { compiling: true, ..initial }.size();
        // A host too small for a guest is told so below.
        let staged = if minimum < makepad_agent_vm::vmm::guest_mem::RAM_MIN { 0 } else { Images::images_len(pal, minimum)? };
        let ram = guest_ram(minimum, stored);
        let cores = guest_cpus(BuildGuest::vcpus(pal.cpu_count, backend_max, ram), pal.cpu_count, cfg!(target_arch = "aarch64"));
        if cores == 0 {
            return Ok(Err(format!("insufficient RAM: {} MiB in total leave a guest {} MiB, which needs {} MiB",
                initial.total >> 20, ram >> 20, makepad_agent_vm::vmm::guest_mem::RAM_MIN >> 20)));
        }
        eprintln!("[devhub] VM: {} MiB guest RAM, {cores} vCPUs of {} cores", ram >> 20, pal.cpu_count);
        let images = Arc::new(Images { pal, create, cores, gpu: Images::gpu_boot(pal), crashes: crashes.clone(), volumes: volumes.clone() });
        let budget: Arc<dyn Fn() -> Budget + Send + Sync> = Arc::new(move || budget(staged));
        #[cfg(all(target_arch = "x86_64", feature = "gpu-pci"))]
        let exclusive = images.exclusive(budget.clone());
        let pool = Pool::boot(budget, move |bytes| images.prepare(bytes))?;
        let mut runner = VmRunner::new(pool, crashes);
        #[cfg(all(target_arch = "x86_64", feature = "gpu-pci"))]
        { runner.exclusive = exclusive; }
        runner.sources = Some(sources);
        (runner.cores, runner.volumes) = (cores, volumes);
        Ok(Ok(runner))
    }
}

struct Warm(Arc<Guest>);

impl VmLeaseBackend for Warm {
    fn healthy(&self) -> bool { self.0.session().is_ok() }
    fn resident(&self) -> u64 { self.0.state.resident_bytes() }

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
    volumes: Option<Arc<volumes::Volumes>>,
}

impl VmLeaseBackend for Disposable {
    fn acquire(&self, lease: &str) -> Result<Arc<Guest>, String> {
        Self::spawn(lease, self.timeout, self.crashes.clone(), self.setup, self.volumes.as_ref(), self.open.clone())
    }
}

impl Disposable {
    fn spawn(lease: &str, timeout: Duration, crashes: Crashes, setup: GuestSetup, volumes: Option<&Arc<volumes::Volumes>>,
        open: Arc<CloneVm>) -> Result<Arc<Guest>, String> {
        Self::start(lease, timeout, crashes, setup, volumes, move |id, mount, wake, _| open(id, mount, wake))
    }

    fn start(lease: &str, timeout: Duration, crashes: Crashes, setup: GuestSetup, volumes: Option<&Arc<volumes::Volumes>>,
        open: impl FnOnce(&str, BuildMounts, Wake, &State) -> io::Result<CloneSession> + Send + 'static) -> Result<Arc<Guest>, String> {
        let lease = lease.to_string();
        let target = volumes.map(|v| v.target()).transpose()?;
        let (guest, events) = Guest::new(BuildMounts { target: target.clone(), ..BuildMounts::default() });
        let (state, wake, mount) = (guest.state.clone(), guest.wake.clone(), guest.mount.clone());
        std::thread::Builder::new().name("devhub-clone".into()).spawn(move || {
            // Whatever ends this worker, its lease is over then.
            let _done = Done(state.clone());
            // Restore, resume and eventual vCPU joins all belong to this
            // worker. A slow guest cannot stall the lease dispatcher.
            if state.stop.load(Ordering::Acquire) { return; }
            let CloneSession { guard, host, owner, console, resident } = match open(&lease, mount, wake.clone(), &state) {
                Ok(clone) => clone,
                Err(e) => {
                    state.release();
                    eprintln!("[devhub] VM start failed for {lease}: {e}");
                    let _ = state.ready.set(Err(format!("VM start: {e}")));
                    return;
                }
            };
            let _ = state.resident.set(resident);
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
                // The first run names the lane whose volume is to be mounted.
                if target.is_some() { session.hold(); }
                else if setup != GuestSetup::SeedOnly { session.mount_filesystems(&state, &events, timeout)?; }
                Ok(())
            });
            match resumed {
                Ok(()) => {
                    let _ = state.ready.set(Ok(session.clone()));
                    if let Some(target) = &target {
                        if let Err(e) = session.mount_target(&state, &events, target, timeout) {
                            if !state.over() { eprintln!("[devhub] {lease}: {e}"); }
                            session.fail(&format!("VM target: {e}\n"));
                            state.release();
                            target.close(false);
                            return;
                        }
                    }
                    if setup != GuestSetup::SeedOnly { eprintln!("[devhub] {lease}: VM mounted"); }
                    let guest = session.serve(&state, &events, postmortem);
                    if let Some(target) = &target {
                        let whole = state.save.load(Ordering::Acquire) && match session.release_target(&state, &events) {
                            Ok(()) => true,
                            Err(e) => { eprintln!("[devhub] {lease}: VM target not kept: {e}"); false }
                        };
                        session.host.close();
                        state.release();
                        target.close(whole);
                    }
                    drop(guest);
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

/// Marks a guest whose worker has ended.
struct Done(Arc<State>);

impl Drop for Done {
    fn drop(&mut self) { self.0.done.store(true, Ordering::Release); }
}

#[derive(Default)]
struct State {
    /// The build mounts are there, on a volume.
    mounted: AtomicBool,
    /// The lease has ended and its volume is to be kept: the guest gives it back before it stops.
    save: AtomicBool,
    done: AtomicBool,
    ready: OnceLock<Result<Arc<Session>, String>>,
    guard: Mutex<Option<VmGuard>>,
    stop: Arc<AtomicBool>,
    resident: OnceLock<Resident>,
}

impl State {
    /// What the hypervisor measured, 0 where nothing was.
    fn resident_bytes(&self) -> u64 { self.resident.get().map_or(0, |bytes| bytes()) }

    /// The lease has ended, and with it all but a volume's return.
    fn over(&self) -> bool { self.stop.load(Ordering::Acquire) || self.save.load(Ordering::Acquire) }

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

    /// Whether the guest outlives its lease to give a volume back that is to be kept.
    fn save(&self) -> bool {
        let state = &self.state;
        if !state.mounted.load(Ordering::Acquire) || self.session().is_err() || !self.mount.target.as_ref().is_some_and(|t| t.save()) { return false; }
        state.save.store(true, Ordering::Release);
        self.mount.lease.release();
        self.mount.source.release();
        (self.wake)();
        true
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
    /// Commands that wait for the build mounts, in their order.
    held: Option<Vec<(u32, SpawnRequest)>>,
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

    /// What `argv` prints in the guest, which runs nothing else. An error if it fails.
    fn output(&self, events: &Receiver<()>, timeout: Duration, argv: &[&str]) -> io::Result<String> {
        const STREAM: u32 = 1;
        let request = SpawnRequest { bin: argv[0].into(), args: argv[1..].iter().map(|a| a.to_string()).collect(), env: Vec::new(),
            cwd: "/".into(), cols: 120, rows: 40 };
        self.host.spawn_agent(STREAM, &request).map_err(|e| io::Error::other(format!("spawn {}: {e:?}", argv[0])))?;
        let (started, mut said) = (Instant::now(), Vec::new());
        loop {
            match self.host.try_event() {
                Some(HostEvent::PtyOut { stream_id: STREAM, data }) => said.extend(data),
                Some(HostEvent::Exit { stream_id: STREAM, code, .. }) => {
                    let said = String::from_utf8_lossy(&said).into_owned();
                    return if code == 0 { Ok(said) } else { Err(io::Error::other(format!("{} exited {code}: {said}", argv[0]))) };
                }
                Some(HostEvent::Closed { .. }) => return Err(io::Error::other(format!("closed while {} ran", argv[0]))),
                Some(_) => {}
                None => {
                    let left = timeout.saturating_sub(started.elapsed());
                    if left.is_zero() { return Err(io::Error::other(format!("{} timed out", argv[0]))); }
                    let _ = events.recv_timeout(left);
                }
            }
        }
    }

    /// Keeps the commands to come until [`Self::mount_target`] has run.
    fn hold(&self) { self.streams.lock().unwrap().held = Some(Vec::new()); }

    /// Waits for the first run, puts the volume it names behind the guest's disk, mounts and starts
    /// the runs that came meanwhile.
    fn mount_target(&self, state: &State, events: &Receiver<()>, target: &volumes::Target, timeout: Duration) -> io::Result<()> {
        while !target.wanted() {
            state.active()?;
            if self.host.is_closed() { return Err(io::Error::other("the guest died before its first run")); }
            if self.host.try_event().is_none() && events.recv().is_err() { return Err(io::Error::other("no lease")); }
        }
        target.open(&|| !state.stop.load(Ordering::Acquire)).map_err(io::Error::other)?;
        self.mount_filesystems(state, events, timeout)?;
        state.mounted.store(true, Ordering::Release);
        let mut refused = Vec::new();
        {
            let mut streams = self.streams.lock().unwrap();
            for (id, request) in streams.held.take().unwrap_or_default() {
                if let Err(e) = self.host.spawn_agent(id, &request) { refused.push((id, e)); }
            }
        }
        for (id, e) in refused {
            eprintln!("[devhub] VM spawn: {e:?}");
            self.finish(id, -1);
        }
        Ok(())
    }

    /// Has the guest end every process and leave `/target` whole on its disk.
    fn release_target(&self, state: &State, events: &Receiver<()>) -> io::Result<()> {
        self.host.mount_workspace("target", "/target", true).map_err(|e| io::Error::other(format!("{e:?}")))?;
        self.wait_ack(state, events, GIVE_BACK, "MountAck", |event| match event {
            SessionEvent::MountAck { ok: true, .. } => Some(Ok(())),
            SessionEvent::MountAck { reason, .. } => Some(Err(io::Error::other(reason))),
            _ => None,
        })
    }

    /// Ends the session and every run of it, with `why` in their logs.
    fn fail(&self, why: &str) {
        self.host.close();
        let streams = std::mem::take(&mut *self.streams.lock().unwrap());
        for (_, stream) in streams.live {
            if let Err(e) = stream.log.as_ref().write_all(why.as_bytes()) { eprintln!("[devhub] VM log: {e}"); }
            stream.finish(-1);
        }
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
    /// With a volume to save the session is still open afterwards.
    fn serve(&self, state: &State, events: &Receiver<()>, postmortem: Postmortem) -> Option<Postmortem> {
        let mut closed = false;
        while !state.over() {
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
        // The machine goes with its owner: it has a volume to give back first.
        if !closed && state.save.load(Ordering::Acquire) && !state.stop.load(Ordering::Acquire) { return Some(postmortem); }
        self.host.close();
        let streams = std::mem::take(&mut *self.streams.lock().unwrap());
        if closed && !state.over() {
            let mut runs: Vec<u32> = streams.live.keys().copied().collect();
            runs.sort_unstable();
            let report = postmortem.file(&runs, "its agent stream closed while its lease held it");
            for stream in streams.live.values() {
                if let Err(e) = stream.log.as_ref().write_all(report.as_bytes()) { eprintln!("[devhub] VM log: {e}"); }
            }
        }
        for (_, stream) in streams.live { stream.finish(-1); }
        None
    }

    fn spawn(&self, job: Arc<Job>, log: File, request: &SpawnRequest) -> Result<(), String> {
        let mut streams = self.streams.lock().unwrap();
        if self.host.is_closed() { return Err("VM session closed".into()); }
        match &mut streams.held {
            Some(held) => held.push((job.key.id, request.clone())),
            None => self.host.spawn_agent(job.key.id, request).map_err(|e| format!("VM spawn: {e:?}"))?,
        }
        streams.live.insert(job.key.id, Stream { job, log: Arc::new(log), signal: None });
        Ok(())
    }

    fn signal(&self, id: u32, hard: bool) -> bool {
        let mut streams = self.streams.lock().unwrap();
        let signal = if hard { SIGKILL } else { SIGTERM };
        if let Some(at) = streams.held.as_ref().and_then(|held| held.iter().position(|(held, _)| *held == id)) {
            streams.held.as_mut().unwrap().remove(at);
            drop(streams);
            self.finish(id, 128 + signal);
            return true;
        }
        let Some(stream) = streams.live.get_mut(&id) else { return false };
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
    /// Where the guests' disks and swap are, if in the store.
    volumes: Option<Arc<volumes::Volumes>>,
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
        Self { cores: 1, volumes: None, sources: None, backend: Box::new(backend), exclusive: None, previous: Mutex::default(), leases: Mutex::default(), jobs: Mutex::default(), crashes }
    }

    /// Keep a provisioned build guest and its transport until node shutdown.
    pub fn warm(guard: impl Send + 'static, transport: HostTransport, proxy: Arc<EgressProxy>) -> io::Result<Self> {
        Self::warm_with(Crashes::new(CrashDir::system()), None, guard, transport, proxy)
    }

    fn warm_with(crashes: Crashes, mount: Option<BuildMounts>, guard: impl Send + 'static, transport: HostTransport, proxy: Arc<EgressProxy>) -> io::Result<Self> {
        let owner = Postmortem { guest: "the warm guest".into(), owner: None, console: None, crashes };
        Self::start_warm(owner, mount, guard, transport, proxy, Box::new(|| 0))
    }

    fn start_warm(postmortem: Postmortem, mount: Option<BuildMounts>, guard: impl Send + 'static, transport: HostTransport, proxy: Arc<EgressProxy>,
        resident: Resident) -> io::Result<Self> {
        let mount_filesystems = mount.is_some();
        let (guest, events) = Guest::new(mount.unwrap_or_default());
        let host = HostSession::start(transport, proxy, guest.wake.clone())?;
        let session = Arc::new(Session::new(host, guest.wake.clone()));
        let state = guest.state.clone();
        let _ = state.resident.set(resident);
        if mount_filesystems {
            BuildGuest::seed(&session.host, 1)?;
            session.resume(&state, &events, BOOT)?;
            session.mount_filesystems(&state, &events, BOOT)?;
        }
        let _ = state.ready.set(Ok(session.clone()));
        let crashes = postmortem.crashes.clone();
        std::thread::Builder::new().name("devhub-warm".into()).spawn(move || {
            let _guard = guard;
            session.serve(&state, &events, postmortem);
        })?;
        Ok(Self::new(Warm(guest), crashes))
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
        Self::reap(&mut leases);
        if let Some(lease) = leases.get(id) {
            return if lease.gpu == gpu { Ok(()) } else { Err("VM lease GPU requirement changed".into()) };
        }
        if (gpu != VmGpu::None && !leases.is_empty()) || leases.values().any(|l| l.gpu != VmGpu::None) {
            return Err("busy: VM GPU in use".into());
        }
        let held = Self::held(&leases);
        let reserved = self.backend.reserve(&held, gpu)?;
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
        let env = |name: &str| spec.env.iter().find(|(k, _)| k == name).map_or("", |(_, v)| v.as_str());
        // A lane's runs find what its last lease built. `DEVHUB_VM_CLEAN=1` asks for an empty target.
        let lane = if env("DEVHUB_VM_CLEAN") == "1" { "" } else { &spec.owner };
        // Settles the guest's volume and its source's time for good: only for a source it can show.
        let shown_at = || guest.mount.target.as_ref().map_or_else(|| makepad_devhub::proto::wall_ms() / 1000, |t| t.want(lane, spec.source_id()));
        if let Some(sources) = &self.sources {
            let source = sources.source(spec)?;
            // Pin the checked generation, even if a later live ship publishes a new one.
            let view = source.current();
            if view.id != spec.source_id() { return Err("stale VM source".into()); }
            guest.mount.source.bind(&view.id, view.clone(), shown_at())?;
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
            // The guest names its own folder for temporary files: an older image has another one.
            request.env.retain(|(k, _)| !BUILD_ENV.iter().any(|(name, _)| k == name) && !BUILD_TMP_VARS.contains(&k.as_str())
                && !matches!(k.as_str(), "PWD" | "RELAX_VFS" | "RELAX_SPEC" | "RUSTUP_HOME" | "MAKEPAD_CEF_DIST_DIR"));
            request.env.push(("PWD".into(), request.cwd.clone()));
            request.env.extend(BUILD_ENV.iter().map(|&(k, v)| (k.into(), v.into())));
        } else {
            shown_at();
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
        (guest.wake)();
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
        // Its RAM stays charged until its volume is whole again. No lease id has a space in it.
        let ending = format!("{id} (saving)");
        let (guest, ids) = {
            let mut leases = self.leases.lock().unwrap();
            let Some(mut lease) = leases.remove(id) else { return };
            let of = (lease.guest.clone(), std::mem::take(&mut lease.ids));
            leases.insert(ending.clone(), lease);
            of
        };
        for stream in ids {
            let run = self.jobs.lock().unwrap().remove(&stream);
            if let Some((_, session)) = run {
                session.signal(stream, true);
                session.finish(stream, -1);
            }
        }
        // Its commands are told to end before the guest is asked for its disk.
        let ended = if guest.save() { None } else { self.leases.lock().unwrap().remove(&ending) };
        // Last owners for a clone; wake its worker even during resume.
        drop((ended, guest));
    }
}

// Host harness: rustc --test --edition=2021 -Dwarnings os/relax_host/src/devhub_node.rs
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
    use std::sync::atomic::AtomicU64;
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
                log: self.0.join(format!("{lease}-{run}.log")), lane: RunLane::Vm, owner: String::new(), unattended: true,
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

    /// No guest of these tests gives RAM back.
    static QUIET: Reclaims = Reclaims::new();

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
    fn a_guest_kernel_without_the_gpu_driver_is_told_by_its_bytes() {
        use makepad_os_core::arm64::{ImageHeader, IMAGE_FLAGS_4K_ANYWHERE};
        let mut kernel = ImageHeader { code0: 0, text_offset: 0, image_size: 1 << 20, flags: IMAGE_FLAGS_4K_ANYWHERE }.encode().to_vec();
        kernel.extend_from_slice(b"\0virtio_blk\0virtio_console\0");
        assert!(!drives_gpu(&kernel));
        kernel.extend_from_slice(b"virtio_gpu\0");
        assert!(drives_gpu(&kernel));
        assert!(drives_gpu(b"a compressed x86 kernel"));
        assert!(!drives_gpu(b"\x7fELF\0virtio_blk\0"));
        assert!(drives_gpu(b"\x7fELF\0virtio_gpu\0"));
        // The probe and the boot see a packed kernel's own bytes, and never a damaged one's.
        let mut packed = makepad_os_core::lz4_boot::pack(&kernel).unwrap();
        assert_eq!(restore_kernel(packed.clone(), GIB).unwrap(), kernel);
        assert_eq!(restore_kernel(kernel.clone(), GIB).unwrap(), kernel);
        assert!(restore_kernel(packed.clone(), kernel.len() as u64 - 1).is_err());
        // Its size is known from the start of the file, before there is RAM for it.
        struct Tables<'a>(&'a [u8]);
        impl Read for Tables<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                assert!(buf.len() <= self.0.len(), "read past the tables");
                self.0.read(buf)
            }
        }
        let size = |file: &[u8], budget| kernel_len(file, file.len() as u64, budget);
        assert_eq!([&packed, &kernel].map(|file| size(file, GIB).unwrap()), [kernel.len() as u64; 2]);
        assert!(size(&packed, kernel.len() as u64 - 1).is_err() && size(&packed[..80], GIB).is_err());
        let tables = makepad_os_core::lz4_boot::prefix_len(&packed, GIB).unwrap();
        assert_eq!(kernel_len(Tables(&packed[..tables]), packed.len() as u64, GIB).unwrap(), kernel.len() as u64);
        *packed.last_mut().unwrap() ^= 1;
        assert_eq!(restore_kernel(packed, GIB).unwrap_err().kind(), io::ErrorKind::InvalidData);
        // A 16 GiB host whose kernel keeps some for itself.
        let share = Budget { total: 15860 << 20, free: 8 * GIB, compiling: true, lean: false, images: 0, dev: true }.size();
        assert_eq!([false, true].map(|stored| guest_ram(share, stored) >> 20), [2972, 3964]);
        assert_eq!(guest_ram(makepad_agent_vm::vmm::guest_mem::RAM_MIN - 1, true), 0);
        assert_eq!(BuildGuest::vcpus(10, 32, guest_ram(share, false)), 8);
        assert_eq!([10, 8, 2, 1].map(|cores| guest_cpus(8, cores, true)), [6, 4, 1, 1]);
        assert_eq!((guest_cpus(8, 10, false), guest_cpus(0, 10, true)), (8, 0));
    }

    #[test]
    fn large_private_disks_reduce_slots_and_reserve_their_full_size() {
        let logs = Logs::new("disk-charge");
        let (base, _, _) = clones(&logs, STEP);
        let mut vm = Prepared { backend: base.backend, bytes: 4 * GIB, overlay: GIB, volumes: None, template: true, gpu: None, check: None };
        let mut budget = Budget { total: 16 * GIB, free: 12 * GIB, compiling: true, lean: false, images: 0, dev: true };
        assert_eq!((vm.ram(), vm.reservation(), vm.slots(budget)), (3 * GIB, 4 * GIB, 2));
        vm.overlay = 3 * GIB;
        assert_eq!((vm.ram(), vm.reservation(), vm.slots(budget)), (3 * GIB, 6 * GIB, 1));
        assert_eq!(exclusive_ram(vm.reservation(), vm.overlay, false), vm.ram());
        assert_eq!(exclusive_ram(vm.overlay, vm.overlay, false), 0);
        assert_eq!(vm.slots(Budget { total: 10 * GIB, ..budget }), 0);
        vm.admit(budget, 0, vm.reservation(), 0).unwrap();
        assert!(vm.admit(budget, 6 * GIB, vm.reservation(), 0).is_err());
        budget.total = 32 * GIB;
        assert!(vm.admit(budget, 6 * GIB, vm.reservation(), 0).is_err());
        budget.free = 14 * GIB;
        vm.admit(budget, 6 * GIB, vm.reservation(), 0).unwrap();
        vm.template = false;
        budget.free = RESERVE + vm.overlay - 1;
        assert!(vm.admit(budget, 0, vm.reservation(), vm.ram()).is_err());
        budget.free += 1;
        vm.admit(budget, 0, vm.reservation(), vm.ram()).unwrap();
        assert!(vm.admit(budget, 0, vm.reservation(), vm.ram() - 1).is_err(), "RAM the guest has yet to take is not there twice");
        assert!(vm.admit(Budget { free: budget.free - 1, ..budget }, 0, vm.reservation(), u64::MAX).is_err());
    }

    /// A 16 GiB Apple host with the disks in RAM: its kernel keeps some, and the guests drive a GPU.
    #[test]
    fn a_16_gib_host_names_the_guests_that_fit_beside_its_residents() {
        const MIB: u64 = 1 << 20;
        let logs = Logs::new("apple-16");
        let (base, _, _) = clones(&logs, STEP);
        let total = 15860 * MIB;
        let resident = |mib: u64| Budget { total, free: total - mib * MIB, compiling: true, lean: false, images: 0, dev: true };
        let gpu = Arc::new(GpuBoot { healthy: Box::new(|| true), verified: OnceLock::from(true), crashes: logs.crashes(),
            open: Arc::new(|_, _, _| Err(io::Error::other("no clone here"))) });
        // The whole 1 GiB disk dirtied, with its heap blocks' overhead.
        let vm = Prepared { backend: base.backend, bytes: resident(0).size(), overlay: 1312 * MIB, volumes: None, template: true, gpu: Some(gpu), check: None };
        let [cpu, all] = [vm.reservation(), vm.gpu_reservation()];
        assert_eq!([vm.bytes, vm.ram(), cpu, all].map(|b| b / MIB), [3964, 2972, 4284, 5274]);
        assert_eq!(vm.most(resident(0)), 2);
        // The scheduler grants a VM what its margin and the residents leave, less the granted ones.
        let caps = |used: u64, slots| makepad_devhub::lease::Caps { os: "makepados".into(), ram_gb: total as f64 / GIB as f64,
            ram_resident_gb: used as f64 / 1024.0, vm_pool: Some(VmPool::new(slots, cpu as f64 / GIB as f64, false, false)), ..Default::default() };
        for (used, slots) in [(5200, 2), (5300, 1), (7800, 1), (15000, 1)] {
            let budget = resident(used);
            assert_eq!(vm.slots(budget), slots, "{used} MiB resident");
            let caps = caps(used, slots);
            let granted = caps.ram_gb * (1.0 - RAM_MARGIN_SHARE) - caps.ram_resident_gb;
            assert!(used == 15000 || f64::from(slots) * caps.vm_pool.unwrap().reserve_gb <= granted, "{used} MiB resident: {granted} GB");
            // Every named slot is admitted, and none after it.
            for held in 0..u64::from(slots) { assert_eq!(vm.admit(budget, held * cpu, cpu, 0).is_ok(), used != 15000); }
            assert!(vm.admit(budget, u64::from(slots) * cpu, cpu, 0).is_err());
        }

        let budget = Arc::new(Mutex::new(resident(5200)));
        let current = budget.clone();
        let pool = Pool {
            budget: Arc::new(move || *current.lock().unwrap()),
            prepare: Arc::new(|_| panic!("template already available")),
            ready: Arc::new(Mutex::new(Some(vm))), warming: Arc::default(), reclaims: &QUIET, facts: Arc::default(),
        };
        let slots = |held: &Held| pool.capacity(held, None).map(|(_, p)| (p.slots, p.cpu_ready));
        assert_eq!(slots(&Held::default()), Some((2, true)));
        // Something else on the host took 2000 MiB, and the running guest has yet to dirty its RAM:
        // both would not fit once it does.
        budget.lock().unwrap().free -= 2000 * MIB;
        let idle = Held { reserved: cpu, guests: vec![Box::new(|| 0)] };
        assert_eq!(slots(&idle), Some((1, false)));
        assert!(pool.reserve(&idle, VmGpu::None).unwrap_err().starts_with("busy:"));
        // The guest took them itself: they do not count against the next one too.
        let dirty = Held { reserved: cpu, guests: vec![Box::new(|| 2000 * MIB)] };
        assert_eq!((slots(&dirty), pool.reserve(&dirty, VmGpu::None)), (Some((2, true)), Ok(cpu)));
        // Both at once: only the guest's part is given back.
        budget.lock().unwrap().free -= 1000 * MIB;
        assert_eq!(slots(&dirty), Some((1, false)));
        assert!(pool.reserve(&dirty, VmGpu::None).unwrap_err().starts_with("busy:"));
        // A guest with a GPU has to fit with the RAM behind it.
        budget.lock().unwrap().free = RESERVE + all - 1;
        assert_eq!(pool.reserve(&Held::default(), VmGpu::None), Ok(cpu));
        for gpu in [VmGpu::Venus, VmGpu::Exclusive] {
            assert!(pool.reserve(&Held::default(), gpu).unwrap_err().starts_with("busy:"));
        }
        budget.lock().unwrap().free += 1;
        assert_eq!(pool.reserve(&Held::default(), VmGpu::Venus), Ok(all));
    }

    /// The same host with the disks in the store and RAM that is taken as it is touched.
    #[cfg(unix)]
    #[test]
    fn a_16_gib_host_gives_all_it_can_spare_to_one_guest_and_a_large_one_has_several() {
        use makepad_agent_vm::vmm::{cow_block::VolumeDisk, virtio_blk::BlockBackend};
        const MIB: u64 = 1 << 20;
        type Disk = Box<dyn BlockBackend>;
        let logs = Logs::new("lean-16");
        fs::write(logs.0.join("swaps"), "").unwrap();
        let (base, _, _) = clones(&logs, STEP);
        let gpu = Arc::new(GpuBoot { healthy: Box::new(|| true), verified: OnceLock::from(true), crashes: logs.crashes(),
            open: Arc::new(|_, _, _| Err(io::Error::other("no clone here"))) });
        let total = 15860 * MIB;
        let resident = |mib: u64| Budget { total, free: total - mib * MIB, compiling: false, lean: true, images: 0, dev: true };
        assert_eq!((resident(0).size(), Budget { compiling: true, ..resident(0) }.size()), (6 * GIB, 6 * GIB));
        let volumes = volumes::file_tests::volumes(&logs.0, &Arc::new(AtomicU64::new(8)), 3);
        // An 8 GiB target and a bit for each block of 8 GiB of swap.
        let overlay = VolumeDisk::<Disk, Disk>::ram(8 * GIB) + 8 * GIB / 4096 / 8 + HOST_SIDE;
        let vm = Prepared { backend: base.backend, bytes: 6 * GIB, overlay, volumes: Some(volumes.clone()), template: true, gpu: Some(gpu), check: None };
        let [cpu, all] = [vm.reservation(), vm.gpu_reservation()];
        assert_eq!([vm.ram(), cpu, all].map(|b| b / MIB), [6144, 6208, 7744], "the GPU's part comes on top");
        assert_eq!(guest_cpus(BuildGuest::vcpus(10, 32, vm.ram()), 10, true), 6);
        // One guest, whatever is free; it is admitted while 2 GiB stay with the host.
        for (used, runs, renders) in [(0, true, true), (6000, true, true), (6100, true, false), (7600, true, false), (7700, false, false)] {
            let budget = resident(used);
            assert_eq!((vm.most(budget), vm.slots(budget)), (1, 1), "{used} MiB resident");
            assert_eq!([cpu, all].map(|more| vm.admit(budget, 0, more, 0).is_ok()), [runs, renders], "{used} MiB resident");
            assert_eq!(vm.admit(budget, cpu, cpu, 0).unwrap_err(), "busy: all VM slots reserved");
        }
        // A template needs little of that itself.
        assert!(resident(12_000).admit(resident(0).boot()).is_ok() && resident(15_000).admit(resident(0).boot()).is_err());
        // A large initrd is there twice while that boots, in the host's RAM and in the guest's.
        let staged = Budget { images: 170 * MIB, ..resident(0) };
        assert_eq!(staged.boot(), TEMPLATE + 340 * MIB);
        assert!(Budget { free: RESERVE + staged.boot(), ..staged }.admit(staged.boot()).is_ok());
        assert!(Budget { free: RESERVE + staged.boot() - 1, ..staged }.admit(staged.boot()).is_err());
        assert_eq!(Budget { lean: false, ..staged }.boot(), Budget { lean: false, ..staged }.size() + 170 * MIB);
        for (gib, slots) in [(24, 3), (32, 4), (64, 10)] {
            let large = Budget { total: gib * GIB, free: gib * GIB, ..resident(0) };
            assert_eq!((large.size(), vm.most(large)), (6 * GIB, slots), "{gib} GiB");
        }
    }

    /// A node names what one of its guests said, for as long as it runs, and its swap whoever holds it.
    #[cfg(unix)]
    #[test]
    fn a_node_names_the_toolchain_and_the_swap_that_a_guest_was_seen_to_have() {
        let logs = Logs::new("facts");
        fs::write(logs.0.join("swaps"), "").unwrap();
        const TOOLS: &str = "rustc 1.100.0\r\ntarget wasm32-unknown-unknown\r\ntarget aarch64-unknown-linux-gnu\r\n";
        let swaps = format!("{TOOLS}swap /dev/vdc\r\n");
        let both = ["aarch64-unknown-linux-gnu", "wasm32-unknown-unknown"];
        // As it should be; an older root image or kernel; no toolchain; a probe that failed.
        let cases = [(swaps.as_str(), 0, "1.100.0", &both[..], true), (TOOLS, 0, "1.100.0", &both, false),
            ("sh: rustc: command not found\r\n", 0, "", &[], false), (swaps.as_str(), 1, "", &[], false)];
        for (said, code, rustc, targets, swaps) in cases {
            let (base, _, _) = clones(&logs, STEP);
            let (open, opened, _) = scripted_open(Arc::default());
            let check = Arc::new(GuestCheck::new(open));
            let volumes = volumes::file_tests::volumes(&logs.0, &Arc::new(AtomicU64::new(4)), 3);
            let vm = Prepared { backend: base.backend, bytes: 4 * GIB, overlay: HOST_SIDE, volumes: Some(volumes.clone()), template: true, gpu: None, check: Some(check) };
            let pool = Pool {
                budget: Arc::new(|| Budget { total: 32 * GIB, free: 30 * GIB, compiling: true, lean: false, images: 0, dev: true }),
                prepare: Arc::new(|_| panic!("a template is ready")),
                ready: Arc::new(Mutex::new(Some(vm))), warming: Arc::default(), reclaims: &QUIET, facts: Arc::default(),
            };
            let warming = pool.warming.clone();
            let mut runner = VmRunner::new(pool, logs.crashes());
            runner.volumes = Some(volumes.clone());
            let named = |runner: &VmRunner| (runner.rustc().to_string(), runner.rust_targets().to_vec(), runner.swap_gb() > 0.0);
            assert_eq!(named(&runner), (String::new(), vec![], false), "nothing before a guest was asked");
            runner.idle();
            let mut guest = opened.recv_timeout(STEP).unwrap();
            assert!(matches!(guest.next().message, Message::ResumeSeed { .. }));
            guest.ack(17, true);
            guest.mounts(true);
            let Frame { stream_id, message: Message::SpawnAgent { bin, args, .. } } = guest.next() else { panic!("no question") };
            assert_eq!((bin.as_str(), &args[..]), ("/bin/sh", &["-c".to_string(), GuestFacts::ASK.to_string()][..]));
            assert!(!runner.capacity().unwrap().1.cpu_ready, "no lease beside it");
            for gpu in [VmGpu::None, VmGpu::Venus, VmGpu::Exclusive] {
                assert_eq!(runner.backend.reserve(&Held::default(), gpu).unwrap_err(), "busy: preparing a VM");
            }
            let (first, rest) = said.split_at(9);
            guest.output(stream_id, first.as_bytes());
            guest.output(stream_id, rest.as_bytes());
            guest.exit(stream_id, code);
            until(|| (!warming.load(Ordering::Acquire)).then_some(()));
            let seen = (rustc.to_string(), targets.iter().map(|t| t.to_string()).collect::<Vec<_>>(), swaps);
            assert_eq!(named(&runner), seen);
            assert!(runner.capacity().unwrap().1.cpu_ready);
            runner.idle();
            assert!(opened.try_recv().is_err(), "asked once, or not again at once");

            // Two leases take all the swap there is. The node still has it, for the one that waits.
            let claims = [volumes.target().unwrap(), volumes.target().unwrap()];
            assert_eq!((named(&runner), volumes.swap_ready()), (seen, false));
            assert_eq!(runner.capacity().unwrap().1.cpu_ready, !swaps, "guests that do not swap have nothing to wait for");
            if swaps { assert_eq!(runner.grant("next", VmGpu::None).unwrap_err(), "busy: guests hold the swap space"); }
            drop(claims);
            runner.grant("next", VmGpu::None).unwrap();
            runner.lease_end("next");
        }
    }

    /// A 16 GiB host that is almost full asks all the same, and again when a guest gave no answer.
    #[cfg(unix)]
    #[test]
    fn a_guest_is_asked_again_after_a_failure_and_with_little_ram_to_spare() {
        let logs = Logs::new("ask-again");
        fs::write(logs.0.join("swaps"), "").unwrap();
        let volumes = volumes::file_tests::volumes(&logs.0, &Arc::new(AtomicU64::new(4)), 3);
        let (open, opened, _) = scripted_open(Arc::default());
        let check = Arc::new(GuestCheck::new(open.clone()));
        let backend = Disposable { open, timeout: STEP, setup: GuestSetup::SeedOnly, crashes: logs.crashes(), volumes: Some(volumes.clone()) };
        let vm = Prepared { backend: Box::new(backend), bytes: 6 * GIB, overlay: HOST_SIDE, volumes: Some(volumes.clone()), template: true, gpu: None, check: Some(check.clone()) };
        let lean = Budget { total: 16 * GIB, free: 0, compiling: false, lean: true, images: 64 << 20, dev: true };
        let least = RESERVE + lean.template();
        assert!(least < RESERVE + vm.reservation());
        let budget = Arc::new(Mutex::new(Budget { free: least - 1, ..lean }));
        let current = budget.clone();
        let pool = Pool {
            budget: Arc::new(move || *current.lock().unwrap()),
            prepare: Arc::new(|_| panic!("a template is ready")),
            ready: Arc::new(Mutex::new(Some(vm))), warming: Arc::default(), reclaims: &QUIET, facts: Arc::default(),
        };
        let ask = || pool.ask_guest(pool.ready.lock().unwrap().as_ref().unwrap(), (pool.budget)());
        let settle = || until(|| (!pool.warming.load(Ordering::Acquire)).then_some(()));
        let answer = |code| {
            let mut guest = opened.recv_timeout(STEP).unwrap();
            assert!(matches!(guest.next().message, Message::ResumeSeed { .. }));
            guest.ack(17, true);
            guest.mounts(true);
            let stream = guest.next().stream_id;
            guest.output(stream, b"rustc 1.100.0\r\nswap /dev/vdc\r\n");
            guest.exit(stream, code);
            settle();
        };
        ask();
        assert!(opened.try_recv().is_err() && check.due(), "too little RAM is no failure");
        budget.lock().unwrap().free = least;
        for wait in [30, 60, 300, 300].map(Duration::from_secs) {
            ask();
            answer(1);
            assert!(pool.facts.get().is_none() && !check.due());
            ask();
            assert!(opened.try_recv().is_err(), "not before {wait:?}");
            let waited = |by: Duration| check.failed.lock().unwrap().as_mut().unwrap().1 -= by;
            waited(wait - STEP);
            assert!(!check.due(), "{wait:?}");
            waited(STEP);
            assert!(check.due(), "{wait:?}");
        }
        ask();
        answer(0);
        assert_eq!(pool.facts.get(), Some(&GuestFacts { rustc: "1.100.0".into(), targets: vec![], swaps: true }));
        ask();
        assert!(opened.try_recv().is_err(), "it has answered");

        // From then on a lease without its swap waits, and the template with it.
        budget.lock().unwrap().free = 15 * GIB;
        let claims = [volumes.target().unwrap(), volumes.target().unwrap()];
        assert_eq!(pool.acquire("late").err().unwrap(), "busy: guests hold the swap space");
        drop(claims);
        assert!(pool.acquire("late").is_ok());
    }

    /// What a guest is asked runs in a real shell, here with a stand-in for rustc.
    #[cfg(unix)]
    #[test]
    fn the_question_to_a_guest_reads_a_sysroot() {
        use std::os::unix::fs::PermissionsExt;
        let logs = Logs::new("question");
        let lib = |target: &str| logs.0.join("lib/rustlib").join(target).join("lib");
        for target in ["aarch64-unknown-linux-gnu", "etc"] { fs::create_dir_all(lib(target)).unwrap(); }
        fs::write(lib("aarch64-unknown-linux-gnu").join("libcore-0123.rlib"), "").unwrap();
        let rustc = logs.0.join("rustc");
        fs::write(&rustc, format!("#!/bin/sh\nread -r fails < '{0}/fails'\n[ $1 != \"$fails\" ] || exit 1\n[ $1 = -vV ] && printf 'rustc 1.100.0 (x)\\nhost: h\\nrelease: 1.100.0\\n' || echo '{0}'\n", logs.0.display())).unwrap();
        fs::set_permissions(&rustc, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(logs.0.join("fails"), "nothing\n").unwrap();
        // The shell's own commands do for all but rustc.
        let list = logs.0.join("swap-list");
        let ask = |path: &std::path::Path| {
            let question = GuestFacts::ASK.replace("/proc/swaps", list.to_str().unwrap());
            let out = std::process::Command::new("/bin/sh").args(["-c", &question]).env("PATH", path).output().unwrap();
            assert_eq!(String::from_utf8(out.stderr).unwrap(), "");
            out.status.success().then(|| GuestFacts::read(&String::from_utf8(out.stdout).unwrap()))
        };
        // A kernel without swap has no list, and one without a disk to swap to an empty one.
        let toolchain = |swaps| GuestFacts { rustc: "1.100.0".into(), targets: vec!["aarch64-unknown-linux-gnu".into()], swaps };
        assert_eq!(ask(&logs.0), Some(toolchain(false)));
        fs::write(&list, "Filename Type Size Used Priority\n").unwrap();
        assert_eq!(ask(&logs.0), Some(toolchain(false)));
        fs::write(&list, "Filename Type Size Used Priority\n/dev/vdc partition 1020 0 -2\n").unwrap();
        assert_eq!(ask(&logs.0), Some(toolchain(true)));
        // No rustc is an answer, one that fails is none.
        assert_eq!(ask(&logs.0.join("lib")), Some(GuestFacts { swaps: true, ..GuestFacts::default() }));
        for fails in ["-vV", "--print"] {
            fs::write(logs.0.join("fails"), format!("{fails}\n")).unwrap();
            assert_eq!(ask(&logs.0), None, "{fails}");
        }
    }

    /// Admission reads the guests' RAM and the host's one after the other. Whatever moves in between,
    /// no page counts for the next guest twice.
    #[test]
    fn ram_that_moves_while_it_is_measured_is_credited_once_at_most() {
        static BUSY: Reclaims = Reclaims::new();
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Moves { Nothing, Fault, Reclaim, Exit, Reclaims }
        const MOVED: u64 = GIB;
        let logs = Logs::new("moving");
        // `a` was granted 4 GiB and holds 2. The next guest needs its 4 and the host's floor.
        let need = 2 * 4 * GIB + RESERVE;
        let admitted = |moves: Moves, all: u64| {
            let (base, _, _) = clones(&logs, STEP);
            let (held, free) = (Arc::new(AtomicU64::new(2 * GIB)), AtomicU64::new(all - 2 * GIB));
            let (guest, left) = (held.clone(), AtomicU64::new(1));
            let pool = Pool {
                budget: Arc::new(move || {
                    let first = left.swap(0, Ordering::Relaxed) == 1;
                    let give = |bytes| { held.fetch_sub(bytes, Ordering::Relaxed); free.fetch_add(bytes, Ordering::Relaxed); };
                    let take = |bytes| { free.fetch_sub(bytes, Ordering::Relaxed); held.fetch_add(bytes, Ordering::Relaxed); };
                    match moves {
                        Moves::Fault if first => take(MOVED),
                        Moves::Reclaim if first => BUSY.during(|| give(MOVED)),
                        Moves::Exit if first => give(2 * GIB),
                        Moves::Reclaims => BUSY.during(|| {}),
                        _ => {}
                    }
                    let seen = free.load(Ordering::Relaxed);
                    // The guest takes the pages again: both readings of its RAM are the same.
                    if first && moves == Moves::Reclaim { take(MOVED); }
                    Budget { total: 32 * GIB, free: seen, compiling: true, lean: false, images: 0, dev: true }
                }),
                prepare: Arc::new(|_| panic!("template already available")),
                ready: Arc::new(Mutex::new(Some(Prepared { backend: base.backend, bytes: 4 * GIB, overlay: 0, volumes: None, template: true, gpu: None, check: None }))),
                warming: Arc::default(), reclaims: &BUSY, facts: Arc::default(),
            };
            let held = Held { reserved: 4 * GIB, guests: vec![Box::new(move || guest.load(Ordering::Relaxed))] };
            pool.reserve(&held, VmGpu::None).map_err(|e| assert!(e.starts_with("busy:"), "{e}")).is_ok()
        };
        for moves in [Moves::Nothing, Moves::Exit, Moves::Reclaim] {
            assert!(admitted(moves, need) && !admitted(moves, need - 1), "{moves:?}");
        }
        assert!(!admitted(Moves::Fault, need) && admitted(Moves::Fault, need + MOVED), "a page taken meanwhile counts against the next guest");
        assert!(!admitted(Moves::Reclaims, 32 * GIB), "no sample settled");
        BUSY.during(|| assert!(!admitted(Moves::Nothing, 32 * GIB), "a reclaim is under way"));
        assert!(admitted(Moves::Nothing, 32 * GIB));
    }

    #[test]
    fn a_warm_guest_is_credited_with_the_ram_it_was_measured_to_hold() {
        let logs = Logs::new("warm-credit");
        let (transport, _script) = Script::pair();
        let owner = Postmortem { guest: "the warm guest".into(), owner: None, console: None, crashes: logs.crashes() };
        let (resident, free) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        let (bytes, left) = (resident.clone(), free.clone());
        let vm = VmRunner::start_warm(owner, None, (), transport, proxy(), Box::new(move || bytes.load(Ordering::Relaxed))).unwrap();
        let vm = Prepared { backend: vm.backend, bytes: 4 * GIB, overlay: 0, volumes: None, template: false, gpu: None, check: None };
        let pool = Pool {
            budget: Arc::new(move || Budget { total: 16 * GIB, free: left.load(Ordering::Relaxed), compiling: true, lean: false, images: 0, dev: true }),
            prepare: Arc::new(|_| panic!("unexpected rewarm")),
            ready: Arc::new(Mutex::new(Some(vm))), warming: Arc::default(), reclaims: &QUIET, facts: Arc::default(),
        };
        // Its RAM is 3 of the 4 GiB. Demand paging has filled as much of it as was measured.
        for (holds, needs) in [(0, 4 * GIB), (GIB, 3 * GIB), (3 * GIB, GIB), (64 * GIB, GIB)] {
            resident.store(holds, Ordering::Relaxed);
            for (short, ok) in [(1, false), (0, true)] {
                free.store(RESERVE + needs - short, Ordering::Relaxed);
                assert_eq!(pool.reserve(&Held::default(), VmGpu::None).is_ok(), ok, "{holds} held, {short} short");
                assert_eq!(pool.capacity(&Held::default(), None).unwrap().1.cpu_ready, ok);
            }
        }
        assert!(pool.reserve(&Held::default(), VmGpu::Exclusive).is_err(), "another guest does not get the warm one's RAM");
        assert!(pool.acquire("a").is_ok());
    }

    #[test]
    fn a_busy_boot_waits_for_free_memory_without_losing_the_pool() {
        let low = Budget { total: 32 * GIB, free: 7 * GIB, compiling: false, lean: false, images: 0, dev: true };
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
            Ok(Prepared { backend, bytes, overlay: 0, volumes: None, template: false, gpu: None, check: None })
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
    fn a_guest_boots_with_the_dev_switch_on_and_gives_its_ram_back_with_it_off() {
        let on = Budget { total: 32 * GIB, free: 16 * GIB, compiling: false, lean: false, images: 0, dev: true };
        let budget = Arc::new(Mutex::new(Budget { dev: false, ..on }));
        let current = budget.clone();
        let logs = Logs::new("switch");
        let guests = Mutex::new(vec![warm(&logs), warm(&logs)]);
        let scripts = Arc::new(Mutex::new(Vec::new()));
        let kept = scripts.clone();
        let (started, boots) = channel();
        let pool = Pool::boot(Arc::new(move || *current.lock().unwrap()), move |bytes| {
            let (vm, script) = guests.lock().unwrap().pop().expect("one boot a switch-on");
            kept.lock().unwrap().push(script);
            started.send(()).unwrap();
            Ok(Prepared { backend: vm.backend, bytes, overlay: 0, volumes: None, template: false, gpu: None, check: None })
        }).unwrap();
        let (ready, warming) = (pool.ready.clone(), pool.warming.clone());
        let runner = VmRunner::new(pool, logs.crashes());
        let settle = || { while warming.load(Ordering::Acquire) { std::thread::yield_now(); } };
        for _ in 0..2 {
            runner.idle();
            assert!(boots.try_recv().is_err() && ready.lock().unwrap().is_none());
            assert!(runner.lease_start("off").unwrap_err().starts_with("busy:"));
            budget.lock().unwrap().dev = true;
            runner.idle();
            boots.recv_timeout(STEP).unwrap();
            settle();
            assert!(runner.capacity().unwrap().1.cpu_ready);
            // a lease keeps its guest when the switch goes off under it, and no other gets one
            runner.lease_start("held").unwrap();
            budget.lock().unwrap().dev = false;
            runner.idle();
            assert!(!runner.capacity().unwrap().1.cpu_ready);
            assert!(runner.lease_start("late").is_err());
            runner.lease_end("held");
            runner.idle();
            assert!(ready.lock().unwrap().is_none());
        }
    }

    #[test]
    fn a_small_host_keeps_its_template_when_native_work_starts_and_stops() {
        for total in [8 * GIB, 16 * GIB, GROWS - 1] {
            for lean in [false, true] {
                let quiet = Budget { total, free: total, compiling: false, lean, images: 0, dev: true };
                assert_eq!(quiet.size(), Budget { compiling: true, ..quiet }.size(), "{total}");
            }
        }
        let large = Budget { total: GROWS, free: GROWS, compiling: false, lean: false, images: 0, dev: true };
        assert_eq!((large.size(), Budget { compiling: true, ..large }.size()), (6 * GIB, 4 * GIB));

        let budget = Arc::new(Mutex::new(Budget { total: 16 * GIB, free: 12 * GIB, compiling: false, lean: false, images: 0, dev: true }));
        let current = budget.clone();
        let logs = Logs::new("one-size");
        let (base, _, _) = clones(&logs, STEP);
        let once = Mutex::new(Some(base.backend));
        let pool = Pool::boot(Arc::new(move || *current.lock().unwrap()), move |bytes| {
            let backend = once.lock().unwrap().take().expect("only one boot");
            Ok(Prepared { backend, bytes, overlay: 0, volumes: None, template: true, gpu: None, check: None })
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
        let compiling = Budget { total: 32 * GIB, free: 6 * GIB, compiling: true, lean: false, images: 0, dev: true };
        let quiet = Budget { compiling: false, ..compiling };
        assert_eq!((compiling.size(), quiet.size()), (4 * GIB, 6 * GIB));
        assert_eq!(Budget { total: 8 * GIB, ..compiling }.size(), 2 * GIB);
        assert!(compiling.admit(4 * GIB).is_ok());
        assert!(compiling.admit(4 * GIB + 1).unwrap_err().starts_with("busy:"));
        assert!(quiet.admit(6 * GIB).is_err());
        assert!(quiet.admit(0).is_ok());
        let logs = Logs::new("governor");
        let (vm, _script) = warm(&logs);
        let ready = Arc::new(Mutex::new(Some(Prepared { backend: vm.backend, bytes: 4 * GIB, overlay: 0, volumes: None, template: false, gpu: None, check: None })));
        let budget = Arc::new(Mutex::new(compiling));
        let current = budget.clone();
        let pool = Pool {
            budget: Arc::new(move || *current.lock().unwrap()),
            prepare: Arc::new(|_| panic!("must not rewarm under pressure")),
            ready: ready.clone(), warming: Arc::default(), reclaims: &QUIET, facts: Arc::default(),
        };
        let runner = VmRunner::new(pool, logs.crashes());
        assert_eq!(runner.backend.reserve(&Held::default(), VmGpu::None), Ok(4 * GIB));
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
        let vm = Prepared { backend: cpu.backend, bytes: 4 * GIB, overlay: 0, volumes: None, template: false, gpu: None, check: None };
        let pool = Pool {
            budget: Arc::new(|| Budget { total: 16 * GIB, free: 6 * GIB, compiling: true, lean: false, images: 0, dev: true }),
            prepare: Arc::new(|_| panic!("unexpected rewarm")),
            ready: Arc::new(Mutex::new(Some(vm))), warming: Arc::default(), reclaims: &QUIET, facts: Arc::default(),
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
                Ok(CloneSession { guard: Some(Box::new(Guard(id.into(), retired.clone()))), owner: Box::new(()), host, console: None, resident: Box::new(|| 0) })
            }),
        });
        let vm = Prepared { backend: cpu.backend, bytes: 4 * GIB, overlay: 0, volumes: None, template: true, gpu: Some(gpu), check: None };
        let ready = Arc::new(Mutex::new(Some(vm)));
        let budget = Arc::new(Mutex::new(Budget { total: 16 * GIB, free: 7 * GIB, compiling: true, lean: false, images: 0, dev: true }));
        let current = budget.clone();
        let pool = Pool {
            budget: Arc::new(move || *current.lock().unwrap()),
            prepare: Arc::new(|_| panic!("GPU must reuse the CPU template")),
            ready: ready.clone(), warming: Arc::default(), reclaims: &QUIET, facts: Arc::default(),
        };
        let runner = VmRunner::new(pool, logs.crashes());
        assert_eq!(runner.capacity().unwrap().0, 3.0);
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
        assert_eq!((open.reserve_gb, open.gpu_reserve_gb), (4.0, 5.0));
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
                Ok(CloneSession { guard: Some(Box::new(())), owner: Box::new(()), host, console: None, resident: Box::new(|| 0) })
            }),
        });
        let vm = Prepared { backend: cpu.backend, bytes: 4 * GIB, overlay: 0, volumes: None, template: true, gpu: Some(gpu.clone()), check: None };
        let pool = Pool {
            budget: Arc::new(|| Budget { total: 16 * GIB, free: 7 * GIB, compiling: true, lean: false, images: 0, dev: true }),
            prepare: Arc::new(|_| panic!("missing driver must not cause a boot loop")),
            ready: Arc::new(Mutex::new(Some(vm))), warming: Arc::default(), reclaims: &QUIET, facts: Arc::default(),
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
        for name in ["PWD", "DEVHUB_KEEP", "DEVHUB_TOLD", "DEVHUB_YIELD", "TMPDIR", "TMP", "TEMP", "MAKEPAD_TEST_ARTIFACTS",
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
        scripted(logs, timeout, GuestSetup::SeedOnly, Arc::default())
    }

    /// Clones that each hold `resident` bytes of the host's RAM.
    fn scripted(logs: &Logs, timeout: Duration, setup: GuestSetup, resident: Arc<AtomicU64>) -> (VmRunner, Receiver<Script>, Receiver<String>) {
        let (open, incoming, drops) = scripted_open(resident);
        let crashes = logs.crashes();
        (VmRunner::new(Disposable { open, timeout, setup, crashes: crashes.clone(), volumes: None }, crashes), incoming, drops)
    }

    fn scripted_open(resident: Arc<AtomicU64>) -> (Arc<CloneVm>, Receiver<Script>, Receiver<String>) {
        let (scripts, incoming) = channel();
        let (dropped, drops) = channel();
        let open = move |id: &str, _: BuildMounts, wake: Wake| {
            let (transport, script) = Script::pair();
            let host = HostSession::start_with_resume_gate(transport, proxy(), wake, None)?;
            host.send_resume_seed([42; 64], 1234, 17).unwrap();
            scripts.send(script).unwrap();
            let resident = resident.clone();
            Ok(CloneSession { guard: Some(Box::new(Guard(id.into(), dropped.clone()))), host, owner: Box::new(()), console: None,
                resident: Box::new(move || resident.load(Ordering::Relaxed)) })
        };
        (Arc::new(open), incoming, drops)
    }

    /// The host RAM a 16 GiB Apple host sets aside for a guest without a GPU, its `/target` in RAM
    /// and in the store.
    #[cfg(unix)]
    #[test]
    fn a_target_in_the_store_costs_the_host_next_to_no_ram() {
        use makepad_agent_vm::vmm::{cow_block::{CowDisk, VolumeDisk}, virtio_blk::BlockBackend};
        const MIB: u64 = 1 << 20;
        struct Blank(u64);
        impl BlockBackend for Blank {
            fn len(&self) -> u64 { self.0 }
            fn read_at(&mut self, _: u64, buf: &mut [u8]) -> bool { buf.fill(0); true }
            fn write_at(&mut self, _: u64, _: &[u8]) -> bool { false }
        }
        let logs = Logs::new("stored");
        let room = Arc::new(AtomicU64::new(1));
        let (base, _, _) = clones(&logs, STEP);
        let budget = Budget { total: 15860 * MIB, free: 10200 * MIB, compiling: true, lean: false, images: 0, dev: true };
        let (_, overlay) = CowDisk::with_full_overlay(Blank(2 * GIB)).unwrap();
        let mut vm = Prepared { backend: base.backend, bytes: budget.size(), overlay, volumes: None, template: true, gpu: None, check: None };
        let (ram, before, slots) = (vm.ram(), vm.reservation(), vm.slots(budget));
        vm.volumes = Some(volumes::file_tests::volumes(&logs.0, &room, 3));
        assert!(vm.volumes.as_ref().unwrap().ram() < MIB);
        for gib in [16, 32, 64] {
            vm.overlay = VolumeDisk::<Blank, Blank>::ram(gib * GIB) + HOST_SIDE;
            assert_eq!([vm.ram(), vm.reservation()].map(|b| b / MIB), [3964, 3964 + 64], "{gib} GiB");
        }
        let beside = [before - ram, vm.reservation() - vm.ram()];
        assert!(beside[0] - beside[1] > 2 * GIB, "{beside:?}");
        assert_eq!((slots, vm.slots(budget)), (1, 2));
        // Without a GPU nothing is kept for one, and a guest with the machine to itself has the same RAM.
        assert_eq!(vm.gpu_reservation(), vm.reservation());
        assert_eq!(exclusive_ram(vm.reservation(), vm.overlay, true), vm.ram());
        // Without room in the store there is no guest, however much RAM is free.
        vm.admit(budget, 0, vm.reservation(), 0).unwrap();
        room.store(0, Ordering::Relaxed);
        vm.volumes = Some(volumes::file_tests::volumes(&logs.0, &room, 3));
        assert_eq!(vm.admit(budget, 0, vm.reservation(), 0).unwrap_err(), "busy: no disk space for a VM target");
    }

    #[cfg(unix)]
    #[test]
    fn a_warm_guest_has_its_volume_and_an_exclusive_one_needs_another() {
        let logs = Logs::new("warm-volume");
        let budget = Budget { total: 16 * GIB, free: 12 * GIB, compiling: true, lean: false, images: 0, dev: true };
        let pci = ExclusiveBoot { ready: Box::new(|| true), acquire: Box::new(|_, _| Err("no guest here".into())) };
        for (template, room, cpu, exclusive) in [(false, 1, true, true), (false, 0, true, false), (true, 0, false, false)] {
            let (base, _, _) = clones(&logs, STEP);
            let volumes = Some(volumes::file_tests::volumes(&logs.0, &Arc::new(AtomicU64::new(room)), 3));
            let vm = Prepared { backend: base.backend, bytes: 4 * GIB, overlay: HOST_SIDE, volumes, template, gpu: None, check: None };
            let pool = Pool {
                budget: Arc::new(move || budget), prepare: Arc::new(|_| panic!("a guest is ready")),
                ready: Arc::new(Mutex::new(Some(vm))), warming: Arc::default(), reclaims: &QUIET, facts: Arc::default(),
            };
            let (_, shown) = pool.capacity(&Held::default(), Some(&pci)).unwrap();
            assert_eq!((shown.cpu_ready, shown.exclusive_ready), (cpu, exclusive), "template {template}, room {room}");
            assert_eq!(pool.reserve(&Held::default(), VmGpu::None).is_ok(), cpu);
        }
    }

    /// Guests whose `/target` is a volume of `logs`' folder, each with its script and its disk.
    #[cfg(unix)]
    fn stored(logs: &Logs) -> (VmRunner, Receiver<(Script, volumes::TargetDisk)>, Receiver<String>) {
        let (scripts, incoming) = channel();
        let (dropped, drops) = channel();
        let open = move |id: &str, mount: BuildMounts, wake: Wake| {
            let (transport, script) = Script::pair();
            let host = HostSession::start_with_resume_gate(transport, proxy(), wake, None)?;
            host.send_resume_seed([42; 64], 1234, 17).unwrap();
            scripts.send((script, mount.target.unwrap().disk())).unwrap();
            Ok(CloneSession { guard: Some(Box::new(Guard(id.into(), dropped.clone()))), host, owner: Box::new(()), console: None, resident: Box::new(|| 0) })
        };
        let volumes = Some(volumes::file_tests::volumes(&logs.0, &Arc::new(AtomicU64::new(8)), 3));
        let crashes = logs.crashes();
        (VmRunner::new(Disposable { open: Arc::new(open), timeout: STEP, setup: GuestSetup::Build, crashes: crashes.clone(), volumes }, crashes), incoming, drops)
    }

    #[cfg(unix)]
    #[test]
    fn a_lanes_next_lease_mounts_what_its_last_one_gave_back() {
        use makepad_agent_vm::vmm::virtio_blk::BlockBackend;
        const AT: u64 = 100 << 10;
        let logs = Logs::new("lane-volume");
        let (runner, incoming, drops) = stored(&logs);
        let begin = |id: &str| {
            runner.lease_start(id).unwrap();
            let (mut guest, disk) = incoming.recv_timeout(STEP).unwrap();
            assert!(matches!(guest.next().message, Message::ResumeSeed { generation: 17, .. }));
            guest.ack(17, true);
            until(|| runner.pending(id).is_none().then_some(()));
            (guest, disk)
        };
        let spec = |id: &str, run: u32, lane: &str| {
            let mut spec = logs.spec(id, run);
            spec.owner = lane.into();
            // Only what the executor says counts.
            spec.env.push(("MAKEPAD_TEST_LANE".into(), format!("{lane}-of-another")));
            spec
        };
        let release = |guest: &mut Script, ok: bool| {
            assert_eq!(guest.next(), Frame { stream_id: STREAM_CONTROL,
                message: Message::MountWorkspace { tag: "target".into(), target: "/target".into(), read_only: true } });
            guest.send(STREAM_CONTROL, Message::MountAck { ok, reason: if ok { String::new() } else { "unexpected build mount".into() } });
        };
        let content = |disk: &mut volumes::TargetDisk| { let mut b = [0; 512]; assert!(disk.read_at(AT, &mut b)); b[0] };

        // Nothing is mounted before a run names the lane; the runs then start in their order.
        let (mut guest, mut disk) = begin("one");
        assert!(!disk.write_at(AT, &[7; 512]));
        let runs = [1, 2, 3].map(|n| spec("one", n, "lane"));
        let keys = [0, 1, 2].map(|n| runner.start(&runs[n]).unwrap());
        assert!(runner.request_stop(keys[1]));
        exited(&runner, keys[1], 128 + SIGTERM);
        guest.mounts(true);
        let streams = [guest.spawn(&runs[0]), guest.spawn(&runs[2])];
        assert!(disk.write_at(AT, &[7; 512]));
        for (stream, key) in streams.into_iter().zip([keys[0], keys[2]]) { guest.exit(stream, 0); exited(&runner, key, 0); }
        runner.lease_end("one");
        assert!(runner.start(&runs[0]).is_err(), "the lease is over");

        // The lane's next lease waits for the disk, while the ended one still counts.
        let (mut next, mut warm) = begin("two");
        let again = spec("two", 1, "lane");
        let run = runner.start(&again).unwrap();
        assert_eq!(VmRunner::held(&runner.leases.lock().unwrap()).guests.len(), 2);
        assert!(drops.try_recv().is_err());
        release(&mut guest, true);
        assert_eq!(drops.recv_timeout(STEP).unwrap(), "one");
        next.mounts(true);
        let stream = next.spawn(&again);
        assert_eq!(content(&mut warm), 7);
        until(|| { runner.capacity(); (runner.leases.lock().unwrap().len() == 1).then_some(()) });
        // At the same time the lane gets a clean one.
        let (mut other, mut cold) = begin("three");
        let beside = spec("three", 1, "lane");
        runner.start(&beside).unwrap();
        other.mounts(true);
        other.spawn(&beside);
        assert!(content(&mut cold) == 0 && cold.write_at(AT, &[8; 512]));
        assert_eq!(volumes::file_tests::files(&logs.0), 2);
        runner.lease_end("three");
        assert_eq!(drops.recv_timeout(STEP).unwrap(), "three");
        until(|| (volumes::file_tests::files(&logs.0) == 1).then_some(()));
        assert!(!cold.write_at(AT, &[8; 512]));
        // A guest that dies takes its volume along: nobody knows what it left half written.
        assert!(warm.write_at(AT, &[9; 512]));
        next.exit(stream, 0);
        exited(&runner, run, 0);
        drop(next);
        until(|| (volumes::file_tests::files(&logs.0) == 0).then_some(()));
        runner.lease_end("two");
        assert_eq!(logs.kept().len(), 1);

        // So does one whose agent cannot give it back.
        let (mut old, mut disk) = begin("four");
        let mut clean = spec("four", 1, "lane");
        runner.start(&clean).unwrap();
        old.mounts(true);
        let stream = old.spawn(&clean);
        assert!(content(&mut disk) == 0 && disk.write_at(AT, &[9; 512]));
        runner.lease_end("four");
        old.signal(stream, SIGKILL);
        release(&mut old, false);
        until(|| (volumes::file_tests::files(&logs.0) == 0).then_some(()));

        // A clean build asks for a disk of its own, which ends with the lease at once.
        let (mut guest, mut disk) = begin("five");
        clean = spec("five", 1, "lane");
        clean.env.push(("DEVHUB_VM_CLEAN".into(), "1".into()));
        runner.start(&clean).unwrap();
        guest.mounts(true);
        guest.spawn(&clean);
        assert!(disk.write_at(AT, &[9; 512]));
        runner.lease_end("five");
        assert!(runner.leases.lock().unwrap().keys().all(|id| !id.starts_with("five")));
        until(|| (volumes::file_tests::files(&logs.0) == 0).then_some(()));
    }

    #[cfg(unix)]
    #[test]
    fn a_refused_source_names_neither_the_lane_nor_its_time() {
        use super::super::{CacheSite, GitCache, LeaseSourceSink, LeaseSources, Pin};
        let logs = Logs::new("refused");
        let (mut runner, incoming, _drops) = stored(&logs);
        let sources = Arc::new(LeaseSources {
            cache: Mutex::new(GitCache::new(CacheSite::Store, logs.0.join("git"), u64::MAX)),
            leases: Mutex::default(), notify: Box::new(|_, _| {}),
        });
        runner.sources = Some(sources.clone());
        let (tip, pack) = super::super::tests::commit_pack(b"base");
        sources.lease_start("one").unwrap();
        sources.git_put_pack("one", "makepad", &pack).unwrap();
        let id = sources.ship_commit("one", &Pin::at(&tip.to_string()), &[], &[], false).unwrap();
        runner.lease_start("one").unwrap();
        let (mut guest, _disk) = incoming.recv_timeout(STEP).unwrap();
        guest.next();
        guest.ack(17, true);
        until(|| runner.pending("one").is_none().then_some(()));
        let wanted = || runner.leases.lock().unwrap()["one"].guest.mount.target.as_ref().unwrap().wanted();
        for (id, ok) in [("an older one", false), (id.as_str(), true)] {
            let mut spec = logs.spec("one", 1);
            (spec.cwd, spec.owner) = (".".into(), "lane".into());
            spec.env.push(("DEVHUB_SOURCE_ID".into(), id.into()));
            assert_eq!((runner.start(&spec).is_ok(), wanted()), (ok, ok));
        }
        guest.mounts(true);
        runner.lease_end("one");
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_target_mount_ends_the_runs_that_wait_for_it_with_the_reason() {
        let logs = Logs::new("no-target");
        let (runner, incoming, drops) = stored(&logs);
        runner.lease_start("one").unwrap();
        let (mut guest, _) = incoming.recv_timeout(STEP).unwrap();
        guest.next();
        guest.ack(17, true);
        until(|| runner.pending("one").is_none().then_some(()));
        let spec = logs.spec("one", 1);
        let run = runner.start(&spec).unwrap();
        guest.mounts(false);
        exited(&runner, run, -1);
        assert_eq!(fs::read_to_string(&spec.log).unwrap(), "VM target: mount /lease: scratch unavailable\n");
        assert_eq!(drops.recv_timeout(STEP).unwrap(), "one");
        assert!(runner.start(&logs.spec("one", 2)).is_err());
        until(|| (volumes::file_tests::files(&logs.0) == 0).then_some(()));
        // A lease that ends before its first run leaves nothing either.
        runner.lease_end("one");
        runner.lease_start("two").unwrap();
        runner.lease_end("two");
        assert_eq!(volumes::file_tests::files(&logs.0), 0);
    }

    #[test]
    fn cancelling_before_the_agent_connects_stops_the_vm_and_rejects_late_guards() {
        let logs = Logs::new("waiting");
        for early in [true, false] {
            let (send, ready) = channel();
            let (end, finish) = channel();
            let (stopped, done) = channel();
            let guest = Disposable::start("waiting", STEP, logs.crashes(), GuestSetup::Build, None, move |id, _, _, state| {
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
        let (pci, incoming, drops) = scripted(&logs, STEP, GuestSetup::Exclusive(0x1234, 0x5678), Arc::default());
        let pool = Pool {
            budget: Arc::new(|| Budget { total: 16 * GIB, free: 10 * GIB, compiling: true, lean: false, images: 0, dev: true }),
            prepare: Arc::new(|_| panic!("physical grants never restore a template")),
            ready: Arc::new(Mutex::new(Some(Prepared { backend: base.backend, bytes: 4 * GIB, overlay: 0, volumes: None, template: true, gpu: None, check: None }))),
            warming: Arc::default(), reclaims: &QUIET, facts: Arc::default(),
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
        let resident = Arc::new(AtomicU64::new(0));
        let (base, incoming, drops) = scripted(&logs, STEP, GuestSetup::SeedOnly, resident.clone());
        let ready = Prepared { backend: base.backend, bytes: 4 * GIB, overlay: 0, volumes: None, template: true, gpu: None, check: None };
        let budget = Arc::new(Mutex::new(Budget { total: 16 * GIB, free: 10 * GIB, compiling: true, lean: false, images: 0, dev: true }));
        let current = budget.clone();
        let pool = Pool {
            budget: Arc::new(move || *current.lock().unwrap()),
            prepare: Arc::new(|_| panic!("template already available")),
            ready: Arc::new(Mutex::new(Some(ready))), warming: Arc::default(), reclaims: &QUIET, facts: Arc::default(),
        };
        let runner = VmRunner::new(pool, logs.crashes());
        let capacity = VmPool::new(2, 4.0, false, false);
        assert_eq!(runner.capacity(), Some((3.0, capacity)));
        runner.lease_start("a").unwrap();
        let mut a = incoming.recv_timeout(STEP).unwrap();
        budget.lock().unwrap().compiling = false;
        assert_eq!(budget.lock().unwrap().size(), 4 * GIB);
        assert_eq!(runner.capacity(), Some((3.0, capacity)));
        // The host lost 3 GiB. Only the RAM `a` holds of its 4 makes room for `b`.
        let ready = || runner.capacity().is_some_and(|(_, p)| p.cpu_ready);
        budget.lock().unwrap().free = 7 * GIB;
        assert!(!ready() && runner.lease_start("b").unwrap_err().starts_with("busy:"));
        resident.store(3 * GIB, Ordering::Relaxed);
        until(|| ready().then_some(()));
        budget.lock().unwrap().free = 5 * GIB;
        resident.store(64 * GIB, Ordering::Relaxed);
        assert!(!ready(), "a guest gives back more than it was charged");
        resident.store(0, Ordering::Relaxed);
        budget.lock().unwrap().free = 10 * GIB;
        runner.lease_start("b").unwrap();
        assert_eq!(runner.capacity(), Some((3.0, VmPool { cpu_ready: false, ..capacity })));
        let mut b = incoming.recv_timeout(STEP).unwrap();
        budget.lock().unwrap().free = 16 * GIB;
        assert!(runner.backend.reserve(&Held { reserved: 8 * GIB, guests: Vec::new() }, VmGpu::None).unwrap_err().contains("slots"));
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
            Ok(CloneSession { guard: Some(Box::new(())), host, owner: Box::new(Dying(Some(console))), console: Some(ConsoleTail::follow(output)?),
                resident: Box::new(|| 0) })
        };
        let crashes = logs.crashes();
        let runner = VmRunner::new(Disposable { open: Arc::new(open), timeout: STEP, setup: GuestSetup::SeedOnly, crashes: crashes.clone(), volumes: None }, crashes);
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
