//! The guest on MakepadOS's own hypervisor: [`MakepadOsVmBackend`] runs the userspace VMM
//! (`os/vmm`) on a [`HypervisorBackend`] and serves the guest's closed vsock ports
//! through [`VsockBridge`]: the agent protocol on 5000 (the supervisor's transport), the
//! browser gate on 5001, the clipboard on 5002, the workspace on 5003 (plus virtio-fs) and,
//! with a broker in [`BridgeHosts::aios`], the AI services gate on 5004.
//!
//! Where the hypervisor comes from: the MakepadOS host registers a factory
//! ([`register_hypervisor`]; `relax_host`'s `PalHypervisor` over the PAL v6 entries), and the app
//! picks this backend when one is registered ([`hypervisor_available`]). Tests hand a
//! `MockHypervisor` straight to [`MakepadOsVmBackend::start_with_hypervisor`].
//!
//! Each vCPU owns its handle on a long-lived thread. An event thread services
//! the bridge, device completions and timer deadlines. A halted vCPU parks
//! until its interrupt controller or a stop request wakes it.

mod smp;
use smp::SmpBus;
#[cfg(any(all(test, unix), target_arch = "aarch64"))]
use makepad_os_vmm::machine::{ArmDeviceBus, LinuxMachineArm64};
use crate::backend::{Isolation, VmConfig, VmState};
use crate::proxy::{EgressProxy, ProxyPolicy};
use crate::supervisor::{HostSession, HostTransport};
use makepad_os_arm64_softvm_host::OsEntropySource;
use makepad_os_vmm::guest_mem::{RamLayout, RAM_MIN};
use makepad_os_vmm::machine::{DeviceBus, LinuxDevices, LinuxMachine, LinuxVcpu, LinuxVmConfig, VcpuStep};
use makepad_os_vmm::virtio_blk::BlockBackend;
use makepad_os_vmm::vsock_bridge::{
    AiosGate, AiosTarget, BridgeServices, BrowserRemoteGate, BrowserRemoteTarget, ClipboardBridge, ClipboardHost, ClipboardPolicy, HostPipe, RemoteGatePolicy, VsockBridge, VsockCapabilities, WorkspaceBridge,
};
pub use makepad_os_vmm::{clear_hypervisor, hypervisor_available, register_hypervisor, HypervisorFactory};
use makepad_os_vmm::{hypervisor_factory, HvBackendKind, HvRamStats, HypervisorBackend, MachineState, SnapError, VmTemplate, VmmError};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{channel, sync_channel, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn vmm_error(err: VmmError) -> io::Error {
    io::Error::other(format!("the VMM refused: {err:?}"))
}

/// The hardware engine behind the VM, as the status line names it.
pub fn engine_name(kind: HvBackendKind) -> &'static str {
    match kind {
        HvBackendKind::AmdSvm => "SVM+NPT",
        HvBackendKind::IntelVmx => "VMX+EPT",
        HvBackendKind::Arm64El2 => "EL2",
        HvBackendKind::None => "none",
    }
}

/// The VM's name towards the host services; the guest cannot set it.
const VM_NAME: &str = "linux-1";

/// The host services the bridge puts behind ports 5001, 5002 and 5004, with their policies.
#[derive(Clone)]
pub struct BridgeHosts {
    pub browser: Option<Arc<dyn BrowserRemoteTarget>>,
    pub gate_policy: RemoteGatePolicy,
    pub clipboard: Option<Arc<dyn ClipboardHost>>,
    pub clipboard_policy: ClipboardPolicy,
    /// The AI services broker. Giving one opens port 5004
    /// ([`VsockCapabilities::AIOS`]); without one the port stays closed.
    pub aios: Option<Arc<dyn AiosTarget>>,
}

impl Default for BridgeHosts {
    fn default() -> Self {
        Self { browser: None, gate_policy: RemoteGatePolicy::browser(VM_NAME), clipboard: None, clipboard_policy: ClipboardPolicy::default(), aios: None }
    }
}

/// A root image read in place (the device keeps it read-only).
struct FileDisk {
    file: File,
    len: u64,
}

impl BlockBackend for FileDisk {
    fn len(&self) -> u64 {
        self.len
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> bool {
        self.file.seek(SeekFrom::Start(offset)).is_ok() && self.file.read_exact(buf).is_ok()
    }
    fn write_at(&mut self, _offset: u64, _data: &[u8]) -> bool {
        false
    }
}

const STATE_STOPPED: u8 = 0;
const STATE_RUNNING: u8 = 2;
const STATE_STOPPING: u8 = 3;
const STATE_ERROR: u8 = 4;

/// How a guest stopped when the host did not stop it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VmExitKind {
    /// The guest powered off (ACPI S5) or triple-faulted: the VMM sees one exit for both.
    Shutdown,
    /// The guest reset itself (`0xCF9`, the 8042 pulse), as a Linux panic with `panic=N` does.
    Reset,
    /// The hypervisor reported an exit the VMM cannot handle.
    Failed,
    /// The hypervisor could not run the vCPU.
    HostError(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestArch { X86_64, Arm64 }

/// Why a guest died, as the vCPU that saw it first reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VmCrashReport {
    pub arch: GuestArch,
    pub vcpu: usize,
    pub exit_kind: VmExitKind,
    /// The hypervisor's own exit code (SVM EXITCODE, VMX basic reason) of a failed exit.
    pub raw_exit_code: Option<u64>,
    /// The guest's RIP (PC) at the exit, when the VMM exposes it.
    pub rip_or_pc: Option<u64>,
    /// The vCPU's registers at the exit, one per line; empty when the VMM exposes none.
    pub regs_dump: String,
}

impl VmCrashReport {
    /// The report of `cpu`'s exit, with the registers that exit left when the hypervisor still
    /// gives them.
    fn of(cpu: &mut LinuxVcpu, exit_kind: VmExitKind, raw_exit_code: Option<u64>) -> Self {
        let mut report = Self { arch: GuestArch::X86_64, vcpu: cpu.id, exit_kind, raw_exit_code, rip_or_pc: None, regs_dump: String::new() };
        if let Ok(r) = cpu.regs() {
            report.rip_or_pc = Some(r.rip);
            report.regs_dump = format!(
                "rax={:#018x} rbx={:#018x} rcx={:#018x} rdx={:#018x}\n\
                 rsi={:#018x} rdi={:#018x} rsp={:#018x} rbp={:#018x}\n\
                 r8={:#018x} r9={:#018x} r10={:#018x} r11={:#018x}\n\
                 r12={:#018x} r13={:#018x} r14={:#018x} r15={:#018x}\n\
                 rip={:#018x} rflags={:#018x}",
                r.rax, r.rbx, r.rcx, r.rdx, r.rsi, r.rdi, r.rsp, r.rbp, r.r8, r.r9, r.r10, r.r11, r.r12, r.r13, r.r14, r.r15,
                r.rip, r.rflags,
            );
        }
        report
    }
}

impl std::fmt::Display for VmCrashReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "vCPU {}: ", self.vcpu)?;
        match &self.exit_kind {
            VmExitKind::Shutdown if self.arch == GuestArch::Arm64 => write!(f, "guest shutdown")?,
            VmExitKind::Shutdown => write!(f, "guest shutdown (power-off or triple fault)")?,
            VmExitKind::Reset => write!(f, "guest reset")?,
            VmExitKind::Failed => write!(f, "an exit the VMM cannot handle")?,
            VmExitKind::HostError(why) => write!(f, "the hypervisor could not run it: {why}")?,
        }
        if let Some(code) = self.raw_exit_code {
            write!(f, ", raw exit code {code:#x}")?;
        }
        let name = match self.arch { GuestArch::X86_64 => "rip", GuestArch::Arm64 => "pc" };
        match self.rip_or_pc {
            Some(pc) => write!(f, ", {name} {pc:#x}")?,
            None => write!(f, ", {name} unknown")?,
        }
        if !self.regs_dump.is_empty() {
            write!(f, "\n{}", self.regs_dump.trim_end())?;
        }
        Ok(())
    }
}

struct Shared {
    state: AtomicU8,
    error: Mutex<Option<String>>,
    crash: OnceLock<VmCrashReport>,
    clock: smp::Clock,
}

impl Shared {
    fn now(&self) -> u64 {
        self.clock.now()
    }

    fn fail(&self, why: String) {
        *lock(&self.error) = Some(why);
        self.state.store(STATE_ERROR, Ordering::Release);
    }

    /// The first vCPU to see the guest die reports it; the others only saw the stop.
    fn crashed(&self, report: VmCrashReport) {
        let _ = self.crash.set(report);
    }
}

/// How a [`LinuxDevices::swap_disk`] starts for a build guest that is to swap to its first `bytes`
/// bytes. The guest formats it when it mounts its target, and leaves a disk without this alone.
pub fn swap_offer(bytes: u64) -> [u8; 16] {
    let mut head = [0; 16];
    head[..8].copy_from_slice(b"MKPSWAP1");
    head[8..].copy_from_slice(&bytes.to_le_bytes());
    head
}
#[cfg(target_os = "linux")]
const _: () = assert!(makepad_agent_vm_init::boot::SWAP_LABEL == u64::from_le_bytes(*b"MKPSWAP1"));

/// The build guest has no network device or host services besides the agent.
/// Both machine types use the same VirtIO backends and workspace tag.
pub struct BuildGuest {
    pub config: LinuxVmConfig,
    pub devices: LinuxDevices,
}

impl BuildGuest {
    #[cfg(target_arch = "aarch64")]
    pub const KERNEL: &'static str = "/vm/Image-arm64";
    #[cfg(not(target_arch = "aarch64"))]
    pub const KERNEL: &'static str = "/vm/vmlinux";

    /// Keep a quarter of the admitted amount for the private target overlay.
    /// Never let the loader round an undersized reservation up to its minimum.
    pub fn ram_bytes(charge: u64) -> u64 {
        let bytes = charge / 4 * 3;
        if bytes < RAM_MIN { 0 } else { RamLayout::for_ram_bytes(bytes).total() }
    }

    /// Choose once using the smallest guest RAM the pool can offer. Keep two
    /// cores for host work and allow at least one minimum guest per build CPU.
    pub fn vcpus(host_cores: u32, backend_max: u32, ram_bytes: u64) -> u32 {
        let memory_limit = ram_bytes / RAM_MIN;
        let cpus = host_cores.saturating_sub(2).clamp(1, 8).min(backend_max);
        u64::from(cpus).min(memory_limit) as u32
    }

    pub fn new(ram_bytes: u64, vcpu_count: u32, root: Box<dyn BlockBackend>, target: Box<dyn BlockBackend>,
        source: &makepad_os_vmm::src_pack_fs::SourceMount, lease: &makepad_os_vmm::virtio_fs::LeaseMount) -> Self {
        let config = LinuxVmConfig {
            ram_bytes, vcpu_count, rootfs_read_only: true, enable_net: false, enable_console: true,
            cmdline: "console=ttyS0 console=hvc0 root=/dev/vda ro rootwait panic=1 makepad.devhub=1 init=/init".into(),
            ..LinuxVmConfig::default()
        };
        let devices = LinuxDevices {
            root_disk: Some(root), data_disk: Some(target), swap_disk: None,
            fs: Some(Box::new(source.fs())), lease_fs: Some(Box::new(lease.fs())),
        };
        Self { config, devices }
    }

    /// Embedded runs always enforce offline, including requests without an explicit flag.
    pub fn proxy() -> Arc<EgressProxy> {
        Arc::new(EgressProxy::new(ProxyPolicy::deny_all()))
    }

    /// A gated image needs a fresh seed even when its host fell back to warm boot.
    pub fn seed(session: &HostSession, generation: u64) -> io::Result<()> {
        let mut entropy = [0; 64];
        OsEntropySource::new().try_fill(&mut entropy)?;
        let wall = SystemTime::now().duration_since(UNIX_EPOCH).map_err(io::Error::other)?;
        let epoch_ns = u64::try_from(wall.as_nanos()).map_err(io::Error::other)?;
        session.send_resume_seed(entropy, epoch_ns, generation).map_err(|err| io::Error::other(format!("resume seed: {err:?}")))
    }

    #[cfg(any(all(test, unix), target_arch = "aarch64"))]
    fn arm_machine(self, hv: &mut dyn HypervisorBackend, kernel: &[u8], initrd: Option<&[u8]>,
        hz: u64, bridge: &VsockBridge) -> io::Result<LinuxMachineArm64> {
        use makepad_os_vmm::boot_linux_arm64;
        // Reject a wrong-architecture image before allocating guest RAM.
        boot_linux_arm64::image_header(kernel).map_err(vmm_error)?;
        // The guest enumerates an empty root during boot. A GPU lease
        // rescans the bus only after a private device has been installed.
        let boot = if hv.shared_frames().is_some() {
            LinuxMachineArm64::new_with_pcie
        } else {
            LinuxMachineArm64::new_with_notify
        };
        boot(hv, &self.config, kernel, initrd, self.devices, hz, bridge.notifier()).map_err(vmm_error)
    }

    #[cfg(not(target_arch = "aarch64"))]
    pub fn boot(self, hv: Box<dyn HypervisorBackend + Send>, kernel: &[u8], initrd: Option<&[u8]>) -> io::Result<MakepadOsVmBackend> {
        MakepadOsVmBackend::start_for_template(hv, &self.config, kernel, initrd, self.devices)
    }

    #[cfg(target_arch = "aarch64")]
    pub fn boot(self, hv: Box<dyn HypervisorBackend + Send>, kernel: &[u8], initrd: Option<&[u8]>) -> io::Result<ArmBuildVm> {
        self.boot_arm(hv, kernel, initrd, None)
    }

    /// The GPU uses the same event notifier as the vsock bridge, including
    /// while every guest CPU is waiting for an interrupt.
    #[cfg(any(all(test, unix), target_arch = "aarch64"))]
    pub fn boot_arm(self, mut hv: Box<dyn HypervisorBackend + Send>, kernel: &[u8], initrd: Option<&[u8]>,
        gpu: Option<Box<dyn FnOnce(&VsockBridge) -> makepad_os_vmm::virtio_gpu::VirtioGpu>>,
    ) -> io::Result<ArmBuildVm> {
        use makepad_os_vmm::boot_linux_arm64::{image_header, GpuMachine};
        check_build_config(&self.config, &self.devices)?;
        let hz = smp::counter_hz();
        let ram = self.config.ram_bytes;
        let (bridge, agents) = VsockBridge::new(VsockCapabilities::AGENT, BridgeServices::default());
        let template = gpu.is_none();
        let machine = if let Some(make_gpu) = gpu {
            image_header(kernel).map_err(vmm_error)?;
            GpuMachine::new(&mut *hv, &self.config, kernel, initrd, self.devices,
                hz, bridge.notifier(), make_gpu(&bridge)).map_err(vmm_error)?.machine
        } else {
            self.arm_machine(&mut *hv, kernel, initrd, hz, &bridge)?
        };
        let mut vm = ArmBuildVm::launch(&mut *hv, machine, ram, bridge, agents, None, None)?;
        if template { vm.template_backend = Some(hv); }
        Ok(vm)
    }
}

#[cfg(any(all(test, unix), target_arch = "aarch64"))]
pub type ArmBuildVm = MakepadOsVmBackend<ArmDeviceBus>;

/// An in-memory template of a guest waiting for its resume seed. The host
/// services, disk overlays and workspace backends all belong to individual VMs.
pub struct MakepadOsVmTemplate<B: SmpBus = DeviceBus> {
    ram: Arc<dyn VmTemplate>,
    state: B::State,
    generation: AtomicU64,
}

fn check_build_config(config: &LinuxVmConfig, devices: &LinuxDevices) -> io::Result<()> {
    if config.enable_net || !config.rootfs_read_only {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "a disposable VM requires no virtio-net and a read-only root"));
    }
    check_disposable_devices(devices)
}

fn check_disposable_devices(devices: &LinuxDevices) -> io::Result<()> {
    if devices.data_disk.is_none() || devices.fs.is_none() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "a disposable VM needs a data disk and a workspace"));
    }
    Ok(())
}

/// Whether a clone could resume from the joined machine: it is still quiesced, and its one stream
/// is the agent's.
fn check_resumable(machine: &impl SmpBus, bridge: &VsockBridge) -> io::Result<()> {
    if !machine.quiesced() {
        return Err(io::Error::other("the template VM failed to quiesce"));
    }
    // A replacement connection, even reusing the same guest port, did
    // not supply the TemplateReady that the freeze observed.
    if bridge.stats().accepted != 1 {
        return Err(vmm_error(VmmError::Snapshot(SnapError::Busy)));
    }
    machine.vsock().dev.device().saved_agent().map_err(|err| vmm_error(VmmError::Snapshot(err)))?;
    Ok(())
}

/// Saves a machine whose threads are joined. The save completes each vCPU's last exit, and the
/// device write that can follow may stop the machine or reset the agent's stream.
fn save_template<B: SmpBus>(machine: &B, bridge: &VsockBridge, cpus: &mut [B::Cpu], now: u64) -> io::Result<B::State> {
    check_resumable(machine, bridge)?;
    let state = machine.save(cpus, now).map_err(vmm_error)?;
    check_resumable(machine, bridge)?;
    Ok(state)
}

fn transport(pipe: HostPipe) -> HostTransport {
    HostTransport { reader: Box::new(pipe.reader()), writer: Box::new(pipe.writer()), closer: Box::new(pipe.closer()) }
}

impl<B: SmpBus> MakepadOsVmTemplate<B> {
    /// Verify that both halves of the PAL snapshot interface are available.
    pub fn check_clone(&self) -> io::Result<()> {
        let mut vm = self.ram.spawn().map_err(vmm_error)?;
        if vm.caps().map_err(vmm_error)?.max_vcpus < B::vcpus(&self.state) {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "clone cannot restore all vCPUs"));
        }
        Ok(())
    }
}

pub struct MakepadOsVmBackend<B: SmpBus = DeviceBus> {
    machine: Arc<B>,
    cpus: Vec<JoinHandle<B::Cpu>>,
    devices: Option<JoinHandle<()>>,
    template_backend: Option<Box<dyn HypervisorBackend + Send>>,
    shared: Arc<Shared>,
    console_rx: Option<Receiver<Vec<u8>>>,
    bridge: Arc<VsockBridge>,
    agents: Receiver<HostPipe>,
    workspace: Option<Arc<WorkspaceBridge>>,
    clipboard: Option<Arc<ClipboardBridge>>,
    engine: &'static str,
    resources: String,
}

impl MakepadOsVmBackend {
    /// Boots `config` on the registered hypervisor.
    pub fn start(config: &VmConfig, capabilities: VsockCapabilities, hosts: BridgeHosts) -> io::Result<Self> {
        let factory = hypervisor_factory().ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "no hypervisor on this host"))?;
        let hypervisor = factory().map_err(vmm_error)?;
        Self::start_with_hypervisor(hypervisor, config, capabilities, hosts)
    }

    /// Boots `config` on `hypervisor`: loads the kernel, builds the devices and the bridge,
    /// and starts the vCPU and event threads. The guest's agent stream arrives through
    /// [`accept_agent`](Self::accept_agent).
    pub fn start_with_hypervisor(mut hypervisor: Box<dyn HypervisorBackend + Send>, config: &VmConfig, capabilities: VsockCapabilities, hosts: BridgeHosts) -> io::Result<Self> {
        let kernel = std::fs::read(&config.images.kernel)?;
        let initrd = config.images.initrd.as_ref().map(std::fs::read).transpose()?;
        let mut devices = LinuxDevices::default();
        if let Some(rootfs) = &config.images.rootfs {
            let file = File::open(rootfs)?;
            let len = file.metadata()?.len();
            devices.root_disk = Some(Box::new(FileDisk { file, len }));
        }
        let workspace = match capabilities.allows(makepad_os_vmm::vsock_bridge::PORT_WORKSPACE) {
            true => Some(Arc::new(WorkspaceBridge::new(&config.workspace, config.workspace_read_only)?)),
            false => None,
        };
        if let Some(workspace) = &workspace {
            devices.fs = Some(Box::new(workspace.fs_backend()));
        }
        // The generic preview driver has smaller limits. Use the hardware layout
        // and let this hypervisor validate the requested CPU count.
        let vm_config = LinuxVmConfig {
            ram_bytes: RamLayout::for_ram_bytes(config.memory_bytes).total(),
            vcpu_count: config.cpus.max(1),
            cmdline: config.cmdline.clone(),
            ..LinuxVmConfig::default()
        };
        let gate = hosts.browser.map(|target| Arc::new(BrowserRemoteGate::new(hosts.gate_policy, target)));
        let clipboard = hosts.clipboard.map(|host| Arc::new(ClipboardBridge::new(host, hosts.clipboard_policy)));
        let services = BridgeServices { browser: gate, clipboard: clipboard.clone(), workspace: workspace.clone() };
        let aios = hosts.aios.map(|target| Arc::new(AiosGate::new(VM_NAME, target)));
        let capabilities = match aios {
            Some(_) => capabilities.with(VsockCapabilities::AIOS),
            None => capabilities,
        };
        let (bridge, agents) = VsockBridge::new_with_aios(capabilities, services, aios);

        let machine = LinuxMachine::new_with_notify(&mut *hypervisor, &vm_config, &kernel, initrd.as_deref(), devices, bridge.notifier()).map_err(vmm_error)?;
        Self::launch(&mut *hypervisor, machine, vm_config.ram_bytes, bridge, agents, workspace, clipboard)
    }

    /// Boot a gated PID 1 with only the agent service. Call `freeze` on a worker
    /// to wait for TemplateReady before the guest mounts its workspace.
    pub fn start_for_template(
        mut hypervisor: Box<dyn HypervisorBackend + Send>, config: &LinuxVmConfig, kernel: &[u8],
        initrd: Option<&[u8]>, devices: LinuxDevices,
    ) -> io::Result<Self> {
        check_build_config(config, &devices)?;
        let (bridge, agents) = VsockBridge::new(VsockCapabilities::AGENT, BridgeServices::default());
        let machine = LinuxMachine::new_with_notify(&mut *hypervisor, config, kernel, initrd, devices, bridge.notifier()).map_err(vmm_error)?;
        let mut vm = Self::launch(&mut *hypervisor, machine, config.ram_bytes, bridge, agents, None, None)?;
        vm.template_backend = Some(hypervisor);
        Ok(vm)
    }

}

impl<B: SmpBus> MakepadOsVmBackend<B> {
    /// Consume the template VM at the pre-mount handshake. The bridge closes
    /// the host pipe without resetting the guest end of the stream.
    pub fn freeze(mut self, timeout: Duration) -> io::Result<MakepadOsVmTemplate<B>> {
        let backend = self.template_backend.take().ok_or_else(|| io::Error::other("not a template VM"))?;
        let start = Instant::now();
        let timed_out = || io::Error::new(io::ErrorKind::TimedOut, "waiting for TemplateReady");
        let pipe = self.accept_agent(timeout)?.ok_or_else(timed_out)?;
        let (wake, ready) = sync_channel(1);
        let session = HostSession::start_with_resume_gate(
            pipe, Arc::new(EgressProxy::new(ProxyPolicy::deny_all())), Arc::new(move || { let _ = wake.try_send(()); }), None,
        )?;
        while !session.template_ready() {
            if session.is_closed() || session.try_event().is_some() {
                return Err(io::Error::other("guest did not reach TemplateReady"));
            }
            ready.recv_timeout(timeout.checked_sub(start.elapsed()).ok_or_else(timed_out)?).map_err(|_| timed_out())?;
        }
        self.machine.quiesce();
        let mut cpus = self.join_threads();
        if self.shared.state.load(Ordering::Acquire) == STATE_ERROR {
            return Err(io::Error::other("the template VM failed to quiesce"));
        }
        let state = save_template(&*self.machine, &self.bridge, &mut cpus, self.shared.now())?;
        drop(cpus);
        drop(self);
        let ram = backend.freeze().map_err(vmm_error)?;
        Ok(MakepadOsVmTemplate { ram, state, generation: AtomicU64::new(0) })
    }

    /// Supply a fresh writable data overlay over the template's original disk
    /// bytes and a fresh `SrcPackFs` or workspace lease. Host sessions start
    /// gated, and only the restored agent stream can receive the seed.
    pub fn start_from_template(
        template: &MakepadOsVmTemplate<B>, devices: LinuxDevices, proxy: Arc<EgressProxy>, wake: Arc<dyn Fn() + Send + Sync>,
    ) -> io::Result<(Self, HostSession)> {
        Self::start_from_template_with(template, devices, proxy, wake, |_, _, _| Ok(()))
    }

    /// Install clone-private hardware after RAM and the saved bus have been
    /// restored, before queuing the seed or transferring any vCPU.
    pub fn start_from_template_with(
        template: &MakepadOsVmTemplate<B>, devices: LinuxDevices, proxy: Arc<EgressProxy>, wake: Arc<dyn Fn() + Send + Sync>,
        attach: impl FnOnce(&mut dyn HypervisorBackend, &mut B::Machine, &VsockBridge) -> io::Result<()>,
    ) -> io::Result<(Self, HostSession)> {
        check_disposable_devices(&devices)?;
        let mut hypervisor = template.ram.spawn().map_err(vmm_error)?;
        let (bridge, agents) = VsockBridge::new(VsockCapabilities::AGENT, BridgeServices::default());
        let (mut machine, ram) = B::restore(&mut *hypervisor, &template.state, devices, bridge.notifier()).map_err(vmm_error)?;
        attach(&mut *hypervisor, &mut machine, &bridge)?;
        B::adopt(&machine, &bridge).map_err(|err| vmm_error(VmmError::Snapshot(err)))?;
        let pipe = agents.try_recv().map_err(io::Error::other)?;
        let previous = loop {
            let cur = template.generation.load(Ordering::Relaxed);
            let Some(next) = cur.checked_add(1) else {
                return Err(io::Error::other("VM template generation exhausted"));
            };
            if template.generation.compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
                break cur;
            }
        };
        let session = HostSession::start_with_resume_gate(transport(pipe), proxy, wake, None)?;
        BuildGuest::seed(&session, previous + 1)?;
        let vm = Self::launch(&mut *hypervisor, machine, ram, bridge, agents, None, None)?;
        Ok((vm, session))
    }

    fn launch(
        hypervisor: &mut dyn HypervisorBackend, machine: B::Machine, ram_bytes: u64, bridge: Arc<VsockBridge>,
        agents: Receiver<HostPipe>, workspace: Option<Arc<WorkspaceBridge>>, clipboard: Option<Arc<ClipboardBridge>>,
    ) -> io::Result<Self> {
        let engine = engine_name(HvBackendKind::from_u32(hypervisor.caps().map_err(vmm_error)?.backend));
        let clock = B::clock(&machine);
        let (machine, cpus) = B::split(machine, hypervisor).map_err(vmm_error)?;
        let shared = Arc::new(Shared { state: AtomicU8::new(STATE_RUNNING), error: Mutex::new(None), crash: OnceLock::new(), clock });
        let (console_tx, console_rx) = channel();
        let resources = format!("{engine}, {} vCPU, {} MiB", cpus.len(), ram_bytes >> 20);
        // Construct the owner before spawning. If any spawn fails, Drop stops
        // and joins every thread that was already started.
        let mut vm = Self {
            machine, cpus: Vec::new(), devices: None, template_backend: None, shared,
            console_rx: Some(console_rx), bridge, agents, workspace, clipboard, engine, resources,
        };
        let (bus, shared, bridge) = (vm.machine.clone(), vm.shared.clone(), vm.bridge.clone());
        vm.devices = Some(std::thread::Builder::new().name("agent-vm-devices".into()).spawn(move || {
            let _guard = StopOnExit { bus: &*bus, shared: &shared, bridge: Some(&bridge) };
            device_loop(&*bus, &bridge, &console_tx, &shared);
            if bus.quiesced() {
                bridge.shutdown(None);
            } else {
                bridge.shutdown(Some(bus.vsock().dev.device_mut()));
            }
            let _ = shared.state.compare_exchange(STATE_RUNNING, STATE_STOPPED, Ordering::AcqRel, Ordering::Acquire);
        })?);
        for cpu in cpus {
            let (bus, shared) = (vm.machine.clone(), vm.shared.clone());
            vm.cpus.push(std::thread::Builder::new().name(format!("agent-vm-cpu-{}", B::id(&cpu))).spawn(move || {
                let _guard = StopOnExit { bus: &*bus, shared: &shared, bridge: None };
                let mut cpu = cpu;
                vcpu_loop::<B>(&mut cpu, &shared);
                cpu
            })?);
        }
        Ok(vm)
    }

    pub fn isolation(&self) -> Isolation {
        Isolation::HardwareVm
    }

    /// `SVM+NPT`, `VMX+EPT` or `EL2`.
    pub fn engine(&self) -> &'static str {
        self.engine
    }

    /// The engine, vCPUs and memory, for the status line.
    pub fn resources(&self) -> &str {
        &self.resources
    }

    pub fn state(&self) -> VmState {
        match self.shared.state.load(Ordering::Acquire) {
            STATE_RUNNING => VmState::Running,
            STATE_STOPPING => VmState::Stopping,
            STATE_ERROR => VmState::Error(lock(&self.shared.error).clone().unwrap_or_default()),
            _ => VmState::Stopped,
        }
    }

    /// The host RAM this VM holds, and what it was given. `None` on a hypervisor without demand
    /// RAM, where the guest has all of it from the start.
    pub fn ram_stats(&self) -> Option<HvRamStats> {
        self.machine.ram_stats()
    }

    /// Asks the guest to do without `bytes` of its RAM, which then go back to the host. False
    /// without a balloon. The guest may keep them, or take them back when it runs short.
    pub fn set_balloon(&self, bytes: u64) -> bool {
        self.machine.set_balloon(bytes)
    }

    /// Why the guest died, if it stopped on its own: a failed exit, or a shutdown or reset
    /// the host did not ask for. None while it runs and after a stop by the host.
    pub fn last_crash_report(&self) -> Option<VmCrashReport> {
        self.shared.crash.get().cloned()
    }

    /// The shared devices. Each transport has its own lock and guest memory view.
    pub fn machine(&self) -> &Arc<B> {
        &self.machine
    }

    /// The guest console (`hvc0` and COM1) output, as it arrives.
    pub fn take_console(&mut self) -> Option<Receiver<Vec<u8>>> {
        self.console_rx.take()
    }

    pub fn bridge(&self) -> &Arc<VsockBridge> {
        &self.bridge
    }

    pub fn workspace(&self) -> Option<&Arc<WorkspaceBridge>> {
        self.workspace.as_ref()
    }

    /// The clipboard bridge: the host's copy events go to [`ClipboardBridge::host_copied`],
    /// the user's toggle to [`ClipboardBridge::set_policy`].
    pub fn clipboard(&self) -> Option<&Arc<ClipboardBridge>> {
        self.clipboard.as_ref()
    }

    /// The next agent stream the guest's init opened on port 5000, waiting up to `timeout`.
    pub fn accept_agent(&self, timeout: Duration) -> io::Result<Option<HostTransport>> {
        match self.agents.recv_timeout(timeout) {
            Ok(pipe) => Ok(Some(transport(pipe))),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(io::Error::new(io::ErrorKind::BrokenPipe, "the VM is gone")),
        }
    }

    fn join_threads(&mut self) -> Vec<B::Cpu> {
        if self.devices.take().is_some_and(|thread| thread.join().is_err()) {
            self.shared.fail("device thread panicked".into());
        }
        let mut cpus = Vec::with_capacity(self.cpus.len());
        for thread in self.cpus.drain(..) {
            match thread.join() {
                Ok(cpu) => cpus.push(cpu),
                Err(_) => self.shared.fail("vCPU thread panicked".into()),
            }
        }
        cpus
    }

    /// Stops the vCPUs, resets every guest stream (the host side reads end of file) and
    /// joins the vCPU and event threads. Returns how long that took.
    pub fn stop_force(&mut self) -> Duration {
        let started = Instant::now();
        let _ = self.shared.state.compare_exchange(STATE_RUNNING, STATE_STOPPING, Ordering::AcqRel, Ordering::Acquire);
        self.machine.stop();
        drop(self.join_threads());
        self.machine.join_io();
        if self.shared.state.load(Ordering::Acquire) != STATE_ERROR {
            self.shared.state.store(STATE_STOPPED, Ordering::Release);
        }
        started.elapsed()
    }
}

impl<B: SmpBus> Drop for MakepadOsVmBackend<B> {
    fn drop(&mut self) {
        self.stop_force();
    }
}

struct StopOnExit<'a, B: SmpBus> {
    bus: &'a B,
    shared: &'a Shared,
    bridge: Option<&'a VsockBridge>,
}

impl<B: SmpBus> Drop for StopOnExit<'_, B> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.shared.fail("VM thread panicked".into());
            // A device thread unwinding before shutdown must still release
            // the supervisor blocked on the agent's first connection.
            if let Some(bridge) = self.bridge { bridge.shutdown(None); }
        }
        self.bus.stop();
    }
}

fn vcpu_loop<B: SmpBus>(cpu: &mut B::Cpu, shared: &Shared) {
    let id = B::id(cpu);
    loop {
        let Some(step) = B::run(cpu, || shared.now()).transpose() else { return };
        match step {
            Ok(VcpuStep::Continue) => {}
            Ok(VcpuStep::Halted { .. } | VcpuStep::WaitingForSipi) => B::wait(cpu),
            Ok(step @ (VcpuStep::Shutdown | VcpuStep::Reset)) => {
                let kind = if step == VcpuStep::Reset { VmExitKind::Reset } else { VmExitKind::Shutdown };
                shared.crashed(B::report(cpu, kind, None));
                return;
            }
            Ok(VcpuStep::Failed { raw_exit_code }) => {
                shared.crashed(B::report(cpu, VmExitKind::Failed, Some(raw_exit_code)));
                return shared.fail(format!("vCPU {id} stopped on an exit the VMM cannot handle ({raw_exit_code:#x})"));
            }
            Err(err) => {
                shared.crashed(B::report(cpu, VmExitKind::HostError(format!("{err:?}")), None));
                return shared.fail(format!("vCPU {id}: {err:?}"));
            }
        }
    }
}

fn device_loop(bus: &impl SmpBus, bridge: &VsockBridge, console: &std::sync::mpsc::Sender<Vec<u8>>, shared: &Shared) {
    let now = || shared.now();
    let mut devices_ready = true;
    while !bus.stopped() {
        let deadline = bus.tick(now());
        if devices_ready {
            let busy = bridge.pump(bus.vsock().dev.device_mut());
            devices_ready = bus.poll_devices() || busy;
            let out = bus.take_console();
            if !out.is_empty() {
                let _ = console.send(out);
            }
        }
        if !devices_ready && !bus.stopped() {
            let wait = deadline.map_or(Duration::MAX, |ns| Duration::from_nanos(ns.saturating_sub(now())));
            devices_ready = bus.notifier().wait(wait);
        }
    }
    // The last lines a dying guest wrote (its panic) are still in the UART.
    let out = bus.take_console();
    if !out.is_empty() {
        let _ = console.send(out);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::backend::VmImages;
    use crate::supervisor::{HostEvent, SendError, SessionEvent, SpawnRequest, NOT_RESUMED};
    use makepad_agent_vm_init::aios_relay::AiosRelay;
    use makepad_agent_vm_init::remote_proxy::{run_mcp_browser, unix_connector, HostStream, RemoteProxy};
    use makepad_agent_vm_init::{run_guest, GuestConfig, GuestTransport};
    use makepad_os_vmm::virtio_mmio::{reg, status, MmioDevice, VIRTIO_F_VERSION_1};
    use makepad_os_vmm::virtio_vsock::{VsockHdr, VSOCK_CID_HOST, VSOCK_GUEST_CID, VSOCK_HDR_LEN, VSOCK_OP_REQUEST, VSOCK_OP_RST, VSOCK_OP_RW, VSOCK_OP_SHUTDOWN, VSOCK_TYPE_STREAM};
    use makepad_os_vmm::vsock_bridge::{AiosCall, AiosReply, BrowserToolCall, BrowserToolInfo, PORT_AGENT, PORT_AIOS, PORT_BROWSER};
    use makepad_os_vmm::MockHypervisor;
    use std::io::{BufReader, ErrorKind, Write};
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicBool;

    #[test]
    fn build_guest_reserves_target_memory_and_bounds_cores() {
        let ram = BuildGuest::ram_bytes(4 << 30);
        assert_eq!(ram, 3 << 30);
        assert_eq!(BuildGuest::ram_bytes(256 << 20), 0);
        assert_eq!(BuildGuest::ram_bytes((4 << 30) + 1), ram);
        assert_eq!(BuildGuest::vcpus(16, 0, ram), 0);
        assert_eq!(BuildGuest::vcpus(16, 8, 0), 0);
        assert_eq!(BuildGuest::vcpus(2, 8, ram), 1);
        let limit = 8;
        assert_eq!(BuildGuest::vcpus(32, 32, ram), limit);
        assert_eq!(BuildGuest::vcpus(6, 8, ram), limit.min(4));
        assert_eq!(BuildGuest::vcpus(8, 3, ram), limit.min(3));
        assert_eq!(BuildGuest::vcpus(8, 8, 512 << 20), limit.min(2));
    }

    #[test]
    fn build_guest_uses_native_loader_and_offline_source_devices() {
        use makepad_os_vmm::src_pack_fs::{SourceMount, SourceTree, SourceEntry};
        use makepad_os_vmm::virtio_blk::VecBlockBackend;
        use makepad_os_vmm::virtio_mmio::DeviceSlot;
        struct Empty;
        impl SourceTree for Empty {
            fn entry(&self, path: &str) -> io::Result<SourceEntry> {
                if path.is_empty() { Ok(SourceEntry::Dir) } else { Err(ErrorKind::NotFound.into()) }
            }
            fn read(&self, _: &str) -> io::Result<Arc<[u8]>> { Err(ErrorKind::NotFound.into()) }
            fn children(&self, _: &str) -> io::Result<Vec<(String, bool)>> { Ok(Vec::new()) }
        }
        let disk = || Box::new(VecBlockBackend::new(vec![0; 4096]));
        let mount = SourceMount::default();
        let mut guest = BuildGuest::new(4 << 30, 4, disk(), disk(), &mount, &Default::default());
        assert_eq!(BuildGuest::KERNEL, if cfg!(target_arch = "aarch64") { "/vm/Image-arm64" } else { "/vm/vmlinux" });
        assert!(guest.config.rootfs_read_only && !guest.config.enable_net);
        assert_eq!(guest.config.ram_bytes, 4 << 30);
        assert_eq!(guest.config.vcpu_count, 4);
        for arg in ["makepad.devhub=1", "init=/init"] {
            assert!(guest.config.cmdline.split_whitespace().any(|word| word == arg));
        }
        assert_eq!(guest.config.device_slots(&guest.devices),
            [DeviceSlot::Vsock, DeviceSlot::Console, DeviceSlot::BlkRoot, DeviceSlot::BlkData, DeviceSlot::Fs, DeviceSlot::LeaseFs]);
        // A swap disk comes last: the guest knows its target disk as /dev/vdb.
        guest.devices.swap_disk = Some(disk());
        assert_eq!(guest.config.device_slots(&guest.devices).last(), Some(&DeviceSlot::BlkSwap));
        assert!(DeviceSlot::BlkSwap.gpa() > DeviceSlot::BlkData.gpa());
        assert!(!guest.devices.lease_fs.as_ref().unwrap().read_only());
        let fs = guest.devices.fs.as_mut().unwrap();
        assert!(fs.read_only());
        mount.bind("source", Arc::new(Empty), 73).unwrap();
        let stamp = fs.getattr(1).unwrap().times.mtime;
        assert_eq!((stamp.secs, stamp.nanos), (73, 0));
        let proxy = BuildGuest::proxy();
        assert!(proxy.policy().allow_list().is_empty());
        assert!(!proxy.policy().allows_host("example.com"));
    }

    fn arm_image() -> [u8; 64] {
        let mut image = [0u8; 64];
        image[16..24].copy_from_slice(&(3u64 << 20).to_le_bytes());
        image[56..60].copy_from_slice(b"ARM\x64");
        image
    }

    fn arm_hv(cpus: u32) -> MockHypervisor {
        let mut hv = MockHypervisor::new(cpus);
        hv.caps.backend = HvBackendKind::Arm64El2 as u32;
        hv
    }

    #[test]
    fn arm_build_image_loads_the_native_registers_and_both_disks() {
        use makepad_os_vmm::{boot_linux_arm64::RAM_BASE, src_pack_fs::SourceMount, virtio_blk::VecBlockBackend};
        let disk = || Box::new(VecBlockBackend::new(vec![0; 4096]));
        let build = || BuildGuest::new(256 << 20, 1, disk(), disk(), &SourceMount::default(), &Default::default());
        let mut hv = arm_hv(1);
        let (bridge, _) = VsockBridge::new(VsockCapabilities::AGENT, BridgeServices::default());
        assert!(build().arm_machine(&mut hv, b"wrong", None, 24_000_000, &bridge).is_err());
        assert!(hv.mapped.is_empty());
        let vm = build().arm_machine(&mut hv, &arm_image(), Some(b"initrd"), smp::counter_hz(), &bridge).unwrap();
        assert_eq!(hv.vcpus[0].regs_arm64.pc, RAM_BASE);
        assert_eq!(hv.vcpus[0].regs_arm64.x[0], RAM_BASE + (4 << 20));
        assert!(vm.blk_root.unwrap().device().read_only());
        assert!(!vm.blk_data.unwrap().device().read_only());
        assert!(vm.fs.is_some() && vm.lease_fs.is_some() && vm.console.is_some() && vm.net.is_none() && vm.balloon.is_none());

        let mut hv = arm_hv(1);
        hv.ram_control = Some(Arc::new(makepad_os_vmm::MockRamControl::new(16 << 10)));
        let vm = build().arm_machine(&mut hv, &arm_image(), None, smp::counter_hz(), &bridge).unwrap();
        assert!(vm.balloon.is_some());
    }

    type GuestPort = makepad_os_vmm::machine::Port<makepad_os_vmm::virtio_vsock::VirtioVsockDevice>;

    const QSIZE: u16 = 16;
    const RINGS: u64 = 0x400_0000;
    const RX_OFFSET: u64 = 0x10_0000;
    const TX_OFFSET: u64 = 0x20_0000;
    const BUF: u64 = 0x1_0000;
    const RX_POSTED: u16 = 4;

    #[derive(Clone, Copy)]
    struct Ring {
        base: u64,
        avail_idx: u16,
        used_seen: u16,
    }

    impl Ring {
        fn publish(&mut self, m: &mut GuestPort, head: u16) {
            m.mem.write_u16(self.base + 0x1000 + 4 + 2 * u64::from(self.avail_idx % QSIZE), head).unwrap();
            self.avail_idx = self.avail_idx.wrapping_add(1);
            m.mem.write_u16(self.base + 0x1000 + 2, self.avail_idx).unwrap();
        }
        fn desc(m: &mut GuestPort, base: u64, index: u16, gpa: u64, len: u32, writable: bool) {
            let entry = base + 16 * u64::from(index);
            m.mem.write_u64(entry, gpa).unwrap();
            m.mem.write_u32(entry + 8, len).unwrap();
            m.mem.write_u16(entry + 12, if writable { 2 } else { 0 }).unwrap();
        }
        fn pop_used(&mut self, m: &GuestPort) -> Option<u16> {
            let used = self.base + 0x2000;
            if m.mem.read_u16(used + 2).unwrap() == self.used_seen {
                return None;
            }
            let head = m.mem.read_u32(used + 4 + 8 * u64::from(self.used_seen % QSIZE)).unwrap() as u16;
            self.used_seen = self.used_seen.wrapping_add(1);
            Some(head)
        }
    }

    struct GuestConn {
        guest_port: u32,
        host_port: u32,
        app: UnixStream,
        fwd_cnt: u32,
    }

    /// The guest's virtio-vsock driver, as Linux would drive it: rings in guest RAM, MMIO
    /// writes to the device, and one Unix socket pair per stream for the code above it.
    struct GuestDriver<B: SmpBus> {
        machine: Arc<B>,
        rx: Ring,
        tx: Ring,
        tx_next: u16,
        conns: Vec<GuestConn>,
        next_port: u32,
    }

    impl<B: SmpBus> GuestDriver<B> {
        fn bring_up(machine: Arc<B>) -> Self {
            let mut guard = machine.vsock();
            let m = &mut *guard;
            let rings = if m.mem.contains(RINGS, 1) { RINGS } else { makepad_os_vmm::boot_linux_arm64::RAM_BASE + RINGS };
            let wr = |m: &mut GuestPort, r: u64, v: u64| {
                m.dev.mmio_write(r, 4, v, &mut m.mem);
            };
            wr(m, reg::STATUS, u64::from(status::ACKNOWLEDGE | status::DRIVER));
            wr(m, reg::DRIVER_FEATURES_SEL, 1);
            wr(m, reg::DRIVER_FEATURES, VIRTIO_F_VERSION_1 >> 32);
            wr(m, reg::STATUS, u64::from(status::ACKNOWLEDGE | status::DRIVER | status::FEATURES_OK));
            for q in 0..3u64 {
                let base = rings + q * 0x4000;
                wr(m, reg::QUEUE_SEL, q);
                wr(m, reg::QUEUE_NUM, u64::from(QSIZE));
                for (r, addr) in [(reg::QUEUE_DESC_LOW, base), (reg::QUEUE_DRIVER_LOW, base + 0x1000), (reg::QUEUE_DEVICE_LOW, base + 0x2000)] {
                    wr(m, r, addr);
                    wr(m, r + 4, 0);
                }
                wr(m, reg::QUEUE_READY, 1);
            }
            wr(m, reg::STATUS, u64::from(status::ACKNOWLEDGE | status::DRIVER | status::FEATURES_OK | status::DRIVER_OK));
            let mut rx = Ring { base: rings, avail_idx: 0, used_seen: 0 };
            for i in 0..RX_POSTED {
                Ring::desc(m, rings, i, rings + RX_OFFSET + u64::from(i) * BUF, BUF as u32, true);
                rx.publish(m, i);
            }
            drop(guard);
            Self { machine, rx, tx: Ring { base: rings + 0x4000, avail_idx: 0, used_seen: 0 }, tx_next: 0, conns: Vec::new(), next_port: 50000 }
        }

        fn send(&mut self, m: &mut GuestPort, op: u16, guest_port: u32, host_port: u32, fwd_cnt: u32, payload: &[u8]) {
            let hdr = VsockHdr { src_cid: VSOCK_GUEST_CID, dst_cid: VSOCK_CID_HOST, src_port: guest_port, dst_port: host_port, len: payload.len() as u32, kind: VSOCK_TYPE_STREAM, op, flags: 0, buf_alloc: 256 * 1024, fwd_cnt };
            let (index, gpa) = (self.tx_next, self.rx.base + TX_OFFSET + u64::from(self.tx_next) * BUF);
            self.tx_next = (self.tx_next + 1) % QSIZE;
            m.mem.write_bytes(gpa, &hdr.encode()).unwrap();
            m.mem.write_bytes(gpa + VSOCK_HDR_LEN as u64, payload).unwrap();
            Ring::desc(m, self.tx.base, index, gpa, (VSOCK_HDR_LEN + payload.len()) as u32, false);
            self.tx.publish(m, index);
            m.dev.mmio_write(reg::QUEUE_NOTIFY, 4, 1, &mut m.mem);
            while self.tx.pop_used(m).is_some() {}
            self.machine.notifier().notify();
        }

        /// Opens a stream to `host_port`; the returned socket is the guest program's end.
        fn connect(&mut self, host_port: u32) -> UnixStream {
            let (app, ours) = UnixStream::pair().unwrap();
            ours.set_nonblocking(true).unwrap();
            let guest_port = self.next_port;
            self.next_port += 1;
            let machine = self.machine.clone();
            self.send(&mut machine.vsock(), VSOCK_OP_REQUEST, guest_port, host_port, 0, &[]);
            self.conns.push(GuestConn { guest_port, host_port, app: ours, fwd_cnt: 0 });
            app
        }

        /// One round of moving bytes both ways.
        fn shuttle(&mut self) {
            let machine = self.machine.clone();
            let mut guard = machine.vsock();
            let m = &mut *guard;
            let mut buf = [0u8; 16 * 1024];
            for i in 0..self.conns.len() {
                let (guest_port, host_port, fwd_cnt) = (self.conns[i].guest_port, self.conns[i].host_port, self.conns[i].fwd_cnt);
                match self.conns[i].app.read(&mut buf) {
                    Ok(0) => self.send(m, VSOCK_OP_SHUTDOWN, guest_port, host_port, fwd_cnt, &[]),
                    Ok(n) => self.send(m, VSOCK_OP_RW, guest_port, host_port, fwd_cnt, &buf[..n]),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(_) => {}
                }
            }
            m.dev.poll(&mut m.mem);
            while let Some(head) = self.rx.pop_used(m) {
                let gpa = self.rx.base + RX_OFFSET + u64::from(head) * BUF;
                let mut raw = [0u8; VSOCK_HDR_LEN];
                m.mem.read_bytes(gpa, &mut raw).unwrap();
                let hdr = VsockHdr::decode(&raw);
                let mut payload = vec![0u8; hdr.len as usize];
                m.mem.read_bytes(gpa + VSOCK_HDR_LEN as u64, &mut payload).unwrap();
                self.rx.publish(m, head);
                self.machine.notifier().notify();
                let Some(conn) = self.conns.iter_mut().find(|c| c.guest_port == hdr.dst_port) else { continue };
                match hdr.op {
                    VSOCK_OP_RW => {
                        conn.fwd_cnt = conn.fwd_cnt.wrapping_add(hdr.len);
                        let mut rest = payload.as_slice();
                        while !rest.is_empty() {
                            match conn.app.write(rest) {
                                Ok(n) => rest = &rest[n..],
                                Err(e) if e.kind() == ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(1)),
                                Err(_) => break,
                            }
                        }
                    }
                    VSOCK_OP_RST => {
                        let _ = conn.app.shutdown(std::net::Shutdown::Both);
                        conn.guest_port = 0;
                    }
                    _ => {}
                }
            }
            self.conns.retain(|c| c.guest_port != 0);
        }
    }

    /// The driver on a thread of its own until `stop`; streams are opened through `open`.
    fn drive(machine: Arc<DeviceBus>, stop: Arc<AtomicBool>) -> (std::sync::mpsc::Sender<(u32, std::sync::mpsc::Sender<UnixStream>)>, JoinHandle<()>) {
        drive_guest(GuestDriver::bring_up(machine), stop)
    }

    fn drive_guest<B: SmpBus>(mut driver: GuestDriver<B>, stop: Arc<AtomicBool>) -> (std::sync::mpsc::Sender<(u32, std::sync::mpsc::Sender<UnixStream>)>, JoinHandle<()>) {
        let (open_tx, open_rx) = channel::<(u32, std::sync::mpsc::Sender<UnixStream>)>();
        let thread = std::thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                while let Ok((port, reply)) = open_rx.try_recv() {
                    let _ = reply.send(driver.connect(port));
                }
                driver.shuttle();
                std::thread::sleep(Duration::from_micros(200));
            }
        });
        (open_tx, thread)
    }

    fn open(opener: &std::sync::mpsc::Sender<(u32, std::sync::mpsc::Sender<UnixStream>)>, port: u32) -> UnixStream {
        let (tx, rx) = channel();
        opener.send((port, tx)).unwrap();
        rx.recv().unwrap()
    }

    /// A minimal `bzImage` (boot protocol 2.15, 64-bit entry) and a VM config around it.
    fn vm_config(dir: &Path) -> VmConfig {
        let mut k = vec![0u8; 5 * 512 + 4096];
        k[0x1F1] = 4;
        k[0x1FE..0x200].copy_from_slice(&0xAA55u16.to_le_bytes());
        k[0x200] = 0xEB;
        k[0x201] = 0x66;
        k[0x202..0x206].copy_from_slice(b"HdrS");
        k[0x206..0x208].copy_from_slice(&0x020Fu16.to_le_bytes());
        k[0x211] = 1;
        k[0x22C..0x230].copy_from_slice(&0x7FFF_FFFFu32.to_le_bytes());
        k[0x236..0x238].copy_from_slice(&1u16.to_le_bytes());
        k[0x238..0x23C].copy_from_slice(&2048u32.to_le_bytes());
        k[0x258..0x260].copy_from_slice(&0x100_0000u64.to_le_bytes());
        k[0x260..0x264].copy_from_slice(&0x40_0000u32.to_le_bytes());
        let kernel = dir.join("bzImage");
        std::fs::write(&kernel, k).unwrap();
        let workspace = dir.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut config = VmConfig::new(VmImages { kernel, initrd: None, rootfs: None }, workspace);
        config.memory_bytes = 256 << 20;
        config
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("agent-vm-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn restored_agent_stream_requires_its_own_seed_ack() {
        check_restored_stream("makepados-template", |guest, config| {
            MakepadOsVmBackend::start_for_template(Box::new(MockHypervisor::new(4)), &guest.config,
                &std::fs::read(config.images.kernel).unwrap(), None, guest.devices).unwrap()
        });
    }

    #[test]
    fn arm_smp_restores_the_agent_with_private_disks_and_a_fresh_seed() {
        check_restored_stream("arm-template", |guest, _| {
            guest.boot_arm(Box::new(arm_hv(4)), &arm_image(), None, None).unwrap()
        });
    }

    /// The write half of a string copy goes out while the machine is saved.
    #[test]
    fn a_guest_that_stops_or_drops_its_agent_during_the_save_leaves_no_template() {
        use makepad_os_vmm::virtio_mmio::DeviceSlot;
        let dir = scratch("makepados-save");
        let kernel = std::fs::read(vm_config(&dir).images.kernel).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        let cfg = LinuxVmConfig { ram_bytes: RamLayout::for_ram_bytes(256 << 20).total(), enable_net: false, ..LinuxVmConfig::default() };
        let quiesce = Some("failed to quiesce");
        // (reason, port or GPA, size, data): the hypervisor ABI's numbering
        for (write, refused) in [
            ((11, 0, 0, 0), None), // interrupted: no second half
            ((2, 0x3F8, 1, 0x41), None),
            ((2, 0x64, 1, 0xFE), quiesce),
            ((2, 0x604, 2, 1 << 13), quiesce),
            ((4, DeviceSlot::Vsock.gpa() + reg::STATUS, 4, 0), Some("Snapshot(Invalid)")),
        ] {
            let mut hv = MockHypervisor::new(1);
            let (bridge, _agents) = VsockBridge::new(VsockCapabilities::AGENT, BridgeServices::default());
            let machine = LinuxMachine::new_with_notify(&mut hv, &cfg, &kernel, None, LinuxDevices::default(), bridge.notifier()).unwrap();
            let bsp = hv.vcpu(0).unwrap();
            bsp.exits.resize(1, Default::default());
            (bsp.exits[0].exit_reason, bsp.exits[0].gpa_or_port, bsp.exits[0].access_size) = (1, 0x3F8, 1);
            bsp.completions.resize(1, Default::default());
            let second = &mut bsp.completions[0];
            (second.exit_reason, second.gpa_or_port, second.access_size, second.data) = write;
            let (machine, mut cpus) = DeviceBus::split(machine, &mut hv).unwrap();
            let _guest = GuestDriver::bring_up(machine.clone()).connect(PORT_AGENT);
            bridge.pump(machine.vsock().dev.device_mut());
            assert_eq!(cpus[0].run_active(|| 0).unwrap(), Some(VcpuStep::Continue));
            machine.quiesce();
            check_resumable(&*machine, &bridge).unwrap();
            let saved = save_template(&*machine, &bridge, &mut cpus, 0).map(|_| ()).map_err(|err| err.to_string());
            match refused {
                None => assert_eq!(saved, Ok(()), "{write:x?}"),
                Some(why) => assert!(saved.as_ref().is_err_and(|err| err.contains(why)), "{write:x?}: {saved:?}"),
            }
        }
    }

    fn check_restored_stream<B: SmpBus>(name: &str, boot: impl FnOnce(BuildGuest, VmConfig) -> MakepadOsVmBackend<B>) {
        use crate::proto::io::{read_frame, write_frame};
        use crate::proto::{FrameDecoder, Message, STREAM_CONTROL, STREAM_PROXY_BASE};
        use makepad_os_vmm::cow_block::CowDisk;
        use makepad_os_vmm::virtio_blk::VecBlockBackend;
        use makepad_os_vmm::virtio_fs::LeaseMount;

        let timeout = Duration::from_secs(3);
        let dir = scratch(name);
        let config = vm_config(&dir);
        let ram = config.memory_bytes;
        let build = |name, target: Box<dyn BlockBackend>| {
            let path = dir.join(name);
            std::fs::create_dir_all(&path).unwrap();
            let lease = LeaseMount::default();
            lease.bind(&path).unwrap();
            let root = Box::new(VecBlockBackend::new(vec![0; 4096]));
            BuildGuest::new(ram, 4, root, target, &Default::default(), &lease)
        };
        let target = CowDisk::with_ram_budget(VecBlockBackend::new(vec![0; 4096]), 1 << 20).unwrap();
        let target = Arc::new(Mutex::new(target));
        let prepared = build("template", Box::new(target.clone()));
        let vm = boot(prepared, config);
        assert_eq!(vm.cpus.len(), 4);
        assert!(vm.devices.is_some());
        assert!(target.lock().unwrap().write_at(0, b"boot"));
        let mut original = GuestDriver::bring_up(vm.machine.clone());
        let mut guest = original.connect(PORT_AGENT);
        write_frame(&mut guest, STREAM_CONTROL, &Message::TemplateReady).unwrap();
        original.shuttle();
        let template = vm.freeze(timeout).unwrap();
        let frozen = Arc::try_unwrap(target).ok().unwrap().into_inner().unwrap();
        assert_eq!(B::vcpus(&template.state), 4);
        template.check_clone().unwrap();

        let proxy = || Arc::new(EgressProxy::new(ProxyPolicy::deny_all()));
        for missing in ["data", "fs", "lease_fs"] {
            let mut incomplete = build(missing, Box::new(frozen.fork())).devices;
            match missing {
                "data" => incomplete.data_disk = None,
                "fs" => incomplete.fs = None,
                _ => incomplete.lease_fs = None,
            }
            assert!(MakepadOsVmBackend::start_from_template(&template, incomplete, proxy(), Arc::new(|| {})).is_err());
        }
        let devices = build("failed-attach", Box::new(frozen.fork())).devices;
        let failed = MakepadOsVmBackend::start_from_template_with(
            &template, devices, proxy(), Arc::new(|| {}), |_, _, bridge| {
                assert_eq!(bridge.stream_count(), 0);
                Err(io::Error::other("no private device"))
            });
        assert_eq!(failed.err().unwrap().to_string(), "no private device");
        assert_eq!(template.generation.load(Ordering::Acquire), 0);
        let mut previous = 0;
        for (name, rng_ok) in [("first", false), ("second", true)] {
            let (wake, event) = sync_channel(1);
            let mut disk = Arc::new(Mutex::new(frozen.fork()));
            let devices = build(name, Box::new(disk.clone())).devices;
            let (mut vm, session) = MakepadOsVmBackend::start_from_template(
                &template, devices, proxy(), Arc::new(move || { let _ = wake.try_send(()); }),
            ).unwrap();
            assert_eq!(vm.cpus.len(), 4);
            assert!(vm.devices.is_some());
            let mut prefix = [0; 4];
            assert!(disk.read_at(0, &mut prefix));
            assert_eq!(&prefix, b"boot");
            assert!(disk.write_at(0, name.as_bytes()) && disk.flush());
            assert_eq!(vm.bridge.stream_count(), 1);
            let spawn = SpawnRequest { bin: "/bin/sh".into(), ..SpawnRequest::default() };
            assert_eq!(session.spawn_agent(1, &spawn), Err(SendError::Full));

            assert_eq!(session.probe_gpu(), Err(SendError::Full));
            // Resume at the old ring indices and connection, without a new REQUEST.
            let (mut guest, app) = UnixStream::pair().unwrap();
            guest.set_read_timeout(Some(timeout)).unwrap();
            app.set_nonblocking(true).unwrap();
            let conn = &original.conns[0];
            let driver = GuestDriver {
                machine: vm.machine.clone(), rx: original.rx, tx: original.tx, tx_next: original.tx_next,
                next_port: original.next_port,
                conns: vec![GuestConn { guest_port: conn.guest_port, host_port: conn.host_port, app, fwd_cnt: conn.fwd_cnt }],
            };
            let stop = Arc::new(AtomicBool::new(false));
            let (_, driver) = drive_guest(driver, stop.clone());
            let mut decoder = FrameDecoder::new();
            let seed = read_frame(&mut guest, &mut decoder).unwrap().unwrap();
            assert_eq!(seed.stream_id, STREAM_CONTROL);
            let Message::ResumeSeed { entropy, epoch_ns, generation } = seed.message else { panic!("missing resume seed") };
            assert_ne!(entropy, [0; 64]);
            assert!(epoch_ns > 0 && generation > previous);
            write_frame(&mut guest, STREAM_CONTROL, &Message::ResumeAck { generation: previous, clock_ok: true, rng_ok: true }).unwrap();
            // The reply proves that the previous generation's ack was processed.
            write_frame(&mut guest, STREAM_PROXY_BASE, &Message::ProxyConnect { host: "example.com".into(), port: 443 }).unwrap();
            let refused = read_frame(&mut guest, &mut decoder).unwrap().unwrap();
            assert_eq!(refused.stream_id, STREAM_PROXY_BASE);
            assert_eq!(refused.message, Message::ProxyConnectAck { ok: false, reason: NOT_RESUMED.into() });
            assert_eq!(session.proxy_stream_count(), 0);
            assert_eq!(session.spawn_agent(1, &spawn), Err(SendError::Full));
            write_frame(&mut guest, STREAM_CONTROL, &Message::ResumeAck { generation, clock_ok: true, rng_ok }).unwrap();
            event.recv_timeout(timeout).unwrap();
            assert_eq!(session.try_session_event(), Some(SessionEvent::ResumeAck { generation, clock_ok: true, rng_ok }));
            assert_eq!(session.awaiting_resume(), !rng_ok);
            assert_eq!(session.spawn_agent(1, &spawn), if rng_ok { Ok(()) } else { Err(SendError::Full) });
            if rng_ok {
                assert!(matches!(read_frame(&mut guest, &mut decoder).unwrap().unwrap().message, Message::SpawnAgent { .. }));
            }
            write_frame(&mut guest, STREAM_PROXY_BASE + 1, &Message::ProxyConnect { host: "example.com".into(), port: 443 }).unwrap();
            let reply = read_frame(&mut guest, &mut decoder).unwrap().unwrap();
            assert_eq!(reply.stream_id, STREAM_PROXY_BASE + 1);
            let Message::ProxyConnectAck { ok: false, reason } = reply.message else { panic!("deny-all proxy accepted a request") };
            assert_eq!(reason == NOT_RESUMED, !rng_ok, "only a seeded clone reaches the deny-all policy");
            previous = generation;
            vm.stop_force();
            assert!(vm.last_crash_report().is_none());
            stop.store(true, Ordering::Release);
            driver.join().unwrap();
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn makepados_vm_backend_lifecycle_and_stop_force() {
        let dir = scratch("makepados-lifecycle");
        let config = vm_config(&dir);
        let hv = Box::new(MockHypervisor::new(4));
        let mut vm = MakepadOsVmBackend::start_with_hypervisor(hv, &config, VsockCapabilities::ALL, BridgeHosts::default()).unwrap();
        assert_eq!(vm.isolation(), Isolation::HardwareVm);
        assert_eq!(vm.isolation().badge(), "[EL2 HARDWARE VM]");
        assert_eq!((vm.engine(), vm.resources()), ("SVM+NPT", "SVM+NPT, 2 vCPU, 256 MiB"));
        assert_eq!(vm.state(), VmState::Running);
        assert!(vm.take_console().is_some() && vm.take_console().is_none());
        assert!(vm.accept_agent(Duration::from_millis(10)).unwrap().is_none(), "no agent stream before the guest opens one");

        // The guest init, over the guest's own vsock driver, on port 5000.
        let stop_driver = Arc::new(AtomicBool::new(false));
        let (opener, driver) = drive(vm.machine.clone(), stop_driver.clone());
        let init_end = open(&opener, PORT_AGENT);
        let guest = std::thread::spawn(move || run_guest(GuestTransport::Unix(init_end), GuestConfig::local()));
        let transport = vm.accept_agent(Duration::from_secs(5)).unwrap().expect("the guest's agent stream");
        let session = HostSession::start(transport, Arc::new(EgressProxy::new(ProxyPolicy::deny_all())), Arc::new(|| {})).unwrap();
        session.ping(7).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let pong = loop {
            match session.try_event() {
                Some(HostEvent::Pong { seq, .. }) => break seq,
                Some(_) => {}
                None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(1)),
                None => panic!("no pong over vsock port 5000"),
            }
        };
        assert_eq!(pong, 7, "the MAVM handshake crossed the virtqueues");

        // stop_force: the VMM stops, the guest's streams are reset, the host reads EOF.
        let took = vm.stop_force();
        assert!(took < Duration::from_secs(2), "stop_force took {took:?}");
        assert_eq!(vm.state(), VmState::Stopped);
        assert_eq!(vm.last_crash_report(), None, "the host's stop is no crash");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !session.is_closed() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(session.is_closed(), "the host session sees the VM go");
        stop_driver.store(true, Ordering::Release);
        driver.join().unwrap();
        session.close();
        let _ = guest.join();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[derive(Default)]
    struct FakeBrowser {
        calls: Mutex<Vec<BrowserToolCall>>,
    }

    impl BrowserRemoteTarget for FakeBrowser {
        fn list_tools(&self) -> Vec<BrowserToolInfo> {
            ["page", "tabs", "navigate", "new_tab", "cookies"]
                .iter()
                .map(|name| BrowserToolInfo { service: "browser".into(), name: name.to_string(), description: format!("{name} tool"), parameters_json: "{\"type\":\"object\"}".into(), risk: "read".into() })
                .collect()
        }
        fn call(&self, call: &BrowserToolCall) -> Result<String, String> {
            lock(&self.calls).push(call.clone());
            Ok("title: Example\nurl: https://example.org".to_string())
        }
    }

    fn stream(socket: UnixStream) -> io::Result<HostStream> {
        let (reader, closer) = (socket.try_clone()?, socket.try_clone()?);
        Ok(HostStream { reader: Box::new(reader), writer: Box::new(socket), closer: Box::new(move || drop(closer.shutdown(std::net::Shutdown::Both))) })
    }

    #[test]
    fn guest_mcp_through_browser_remote_gate_roundtrip() {
        let dir = scratch("makepados-mcp");
        let config = vm_config(&dir);
        let browser = Arc::new(FakeBrowser::default());
        let hosts = BridgeHosts { browser: Some(browser.clone()), ..BridgeHosts::default() };
        let mut vm = MakepadOsVmBackend::start_with_hypervisor(Box::new(MockHypervisor::new(4)), &config, VsockCapabilities::ALL, hosts).unwrap();
        let stop_driver = Arc::new(AtomicBool::new(false));
        let (opener, driver) = drive(vm.machine.clone(), stop_driver.clone());

        // The guest's browser.sock, each client a fresh vsock stream to port 5001.
        let socket = dir.join("browser.sock");
        let vsock_opener = Mutex::new(opener);
        let to_5001: makepad_agent_vm_init::remote_proxy::Connector = Arc::new(move || stream(open(&lock(&vsock_opener), PORT_BROWSER)));
        let proxy = RemoteProxy::start(vec![(socket.clone(), to_5001)]).unwrap();
        let input = [
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"browser__page","arguments":{}}}"#,
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"browser__cookies","arguments":{}}}"#,
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"browser__navigate","arguments":{"url":"file:///etc/passwd"}}}"#,
        ]
        .join("\n");
        let mut output = Vec::new();
        run_mcp_browser(&unix_connector(socket.clone()), BufReader::new(input.as_bytes()), &mut output).unwrap();
        let output = String::from_utf8(output).unwrap();
        let lines: Vec<&str> = output.lines().collect();
        assert_eq!(lines.len(), 5, "{output}");
        assert!(lines[1].contains("browser__page") && lines[1].contains("browser__new_tab"), "{}", lines[1]);
        assert!(!lines[1].contains("cookies"), "tools off the allow-list are stripped from tools/list");
        assert!(lines[2].contains("title: Example") && lines[2].contains("\"isError\":false"), "{}", lines[2]);
        for (i, what) in [(3, "a tool off the allow-list"), (4, "a file:// URL")] {
            assert!(lines[i].contains("\"isError\":true") && lines[i].contains("permission denied"), "{what}: {}", lines[i]);
        }
        let calls = lock(&browser.calls).clone();
        assert_eq!(calls.len(), 1, "only the allowed call reached the browser");
        assert_eq!((calls[0].tool.as_str(), calls[0].caller.as_str()), ("page", "vm:linux-1"), "stamped with the VM's caller token");

        proxy.stop();
        vm.stop_force();
        stop_driver.store(true, Ordering::Release);
        driver.join().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[derive(Default)]
    struct FakeAios {
        calls: Mutex<Vec<(String, AiosCall)>>,
    }

    impl AiosTarget for FakeAios {
        fn handle_call(&self, vm_id: &str, call: AiosCall) -> AiosReply {
            let value_json = call.args_json.clone();
            lock(&self.calls).push((vm_id.to_string(), call));
            AiosReply::Ok { value_json }
        }
        fn on_stream_close(&self, _vm_id: &str) {}
    }

    #[test]
    fn guest_aios_relay_reaches_the_broker_only_when_one_is_given() {
        let dir = scratch("makepados-aios");
        let config = vm_config(&dir);
        let target = Arc::new(FakeAios::default());
        let body = r#"{"req_id":"1","bearer_token":"t","service":"files","tool":"list","args":{"n":1}}"#;
        let request = [&(body.len() as u32).to_le_bytes()[..], body.as_bytes()].concat();

        // `default()` leaves AIOS out; a broker turns it on. `ALL` without one stays shut.
        for (name, capabilities, aios) in [
            ("open", VsockCapabilities::default(), Some(target.clone() as Arc<dyn AiosTarget>)),
            ("shut", VsockCapabilities::ALL, None),
        ] {
            let open_port = aios.is_some();
            let hosts = BridgeHosts { aios, ..BridgeHosts::default() };
            let mut vm = MakepadOsVmBackend::start_with_hypervisor(Box::new(MockHypervisor::new(4)), &config, capabilities, hosts).unwrap();
            assert_eq!(vm.bridge.capabilities().allows(PORT_AIOS), open_port || capabilities.allows(PORT_AIOS));
            let stop_driver = Arc::new(AtomicBool::new(false));
            let (opener, driver) = drive(vm.machine.clone(), stop_driver.clone());
            let opener = Mutex::new(opener);
            let upstream = move || stream(open(&lock(&opener), PORT_AIOS));
            let socket = dir.join(format!("{name}.sock"));
            let mut relay = AiosRelay::start(&socket, Arc::new(upstream)).unwrap();

            let mut client = UnixStream::connect(&socket).unwrap();
            client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            // A shut port may close the client before this is written.
            let sent = client.write_all(&request);
            let mut header = [0; 4];
            if open_port {
                sent.unwrap();
                client.read_exact(&mut header).unwrap();
                let mut reply = vec![0; u32::from_le_bytes(header) as usize];
                client.read_exact(&mut reply).unwrap();
                assert_eq!(String::from_utf8(reply).unwrap(), r#"{"req_id":"1","ok":{"n":1}}"#);
            } else {
                let err = client.read_exact(&mut header).unwrap_err();
                assert!(matches!(err.kind(), ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset), "{err}");
                assert_eq!(vm.bridge.stats().refused, 1);
            }
            relay.stop();
            vm.stop_force();
            stop_driver.store(true, Ordering::Release);
            driver.join().unwrap();
        }
        let calls = lock(&target.calls);
        assert_eq!(calls.len(), 1);
        assert_eq!((calls[0].0.as_str(), calls[0].1.tool.as_str()), ("linux-1", "list"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hardware_vm_spawns_and_joins_every_requested_cpu() {
        let dir = scratch("makepados-smp");
        let mut config = vm_config(&dir);
        config.cpus = 9;
        let hv = Box::new(MockHypervisor::new(32));
        let mut vm = MakepadOsVmBackend::start_with_hypervisor(hv, &config, VsockCapabilities::ALL, BridgeHosts::default()).unwrap();
        assert_eq!(vm.resources(), "SVM+NPT, 9 vCPU, 256 MiB");
        assert!(vm.devices.is_some());
        assert_eq!(vm.cpus.len(), 9);
        vm.stop_force();
        assert_eq!(vm.state(), VmState::Stopped);
        assert!(vm.devices.is_none() && vm.cpus.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A guest that dies while the host still wants it (a triple fault, a reset, an exit the VMM
    /// cannot handle) leaves a report of how, read once its threads are joined.
    #[test]
    fn a_guest_that_dies_on_its_own_leaves_a_crash_report() {
        let dir = scratch("makepados-crash");
        let kernel = std::fs::read(vm_config(&dir).images.kernel).unwrap();
        // (reason, port or GPA, size, data, raw exit code): the hypervisor ABI's numbering
        let triple_fault = (9, 0, 0, 0, 0);
        let reset = (2, 0x64, 1, 0xFE, 0);
        let failed = (12, 0, 0, 0, 0x7b);
        for (exit, kind, raw) in [(triple_fault, VmExitKind::Shutdown, None), (reset, VmExitKind::Reset, None), (failed, VmExitKind::Failed, Some(0x7b))] {
            let mut hv = MockHypervisor::new(4);
            let cfg = LinuxVmConfig { ram_bytes: RamLayout::for_ram_bytes(256 << 20).total(), ..LinuxVmConfig::default() };
            let (bridge, agents) = VsockBridge::new(VsockCapabilities::AGENT, BridgeServices::default());
            let machine = LinuxMachine::new_with_notify(&mut hv, &cfg, &kernel, None, LinuxDevices::default(), bridge.notifier()).unwrap();
            // the BSP's first entry ends in that exit (the run state's type comes with the queue)
            let bsp = hv.vcpu(0).unwrap();
            // where the guest died, as the hypervisor's register file shows it
            (bsp.regs.rip, bsp.regs.rsi, bsp.regs.rsp, bsp.regs.rbp, bsp.regs.r15) = (0xffff_ffff_8100_0abc, 0x51, 0xffff_c900_0001_7f00, 0xffff_c900_0001_7f40, 0x0f15);
            let exits = &mut bsp.exits;
            exits.resize(1, Default::default());
            (exits[0].exit_reason, exits[0].gpa_or_port, exits[0].access_size, exits[0].data, exits[0].raw_exit_code) = exit;
            let mut vm = MakepadOsVmBackend::<DeviceBus>::launch(&mut hv, machine, cfg.ram_bytes, bridge, agents, None, None).unwrap();
            let err = vm.accept_agent(Duration::from_secs(3)).err().expect("pre-agent failure must disconnect the accept");
            assert_eq!(err.kind(), ErrorKind::BrokenPipe);
            assert!(vm.machine().stopped(), "{kind:?}: the guest's own stop never came");
            vm.stop_force();
            let report = vm.last_crash_report().unwrap_or_else(|| panic!("{kind:?}: no report"));
            assert_eq!((report.vcpu, &report.exit_kind, report.raw_exit_code, report.rip_or_pc), (0, &kind, raw, Some(0xffff_ffff_8100_0abc)));
            assert_eq!(matches!(vm.state(), VmState::Error(_)), kind == VmExitKind::Failed, "{kind:?}: {:?}", vm.state());
            let said = report.to_string();
            assert!(said.contains("\nrsi=0x0000000000000051 rdi=0x0000000000000000 rsp=0xffffc90000017f00 rbp=0xffffc90000017f40\n"), "{said}");
            assert!(said.contains(" r15=0x0000000000000f15\nrip=0xffffffff81000abc rflags="), "{said}");
            if kind == VmExitKind::Shutdown {
                assert!(said.starts_with("vCPU 0: guest shutdown (power-off or triple fault), rip 0xffffffff81000abc\nrax="), "{said}");
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn arm_crash_captures_el1_fault_registers_and_the_failing_pc() {
        let (bridge, agents) = VsockBridge::new(VsockCapabilities::AGENT, BridgeServices::default());
        let mut hv = arm_hv(2);
        let cfg = LinuxVmConfig { ram_bytes: 256 << 20, vcpu_count: 2, ..LinuxVmConfig::default() };
        let machine = LinuxMachineArm64::new_with_notify(&mut hv, &cfg, &arm_image(), None, LinuxDevices::default(),
            smp::counter_hz(), bridge.notifier()).unwrap();
        let cpu = hv.vcpu(0).unwrap();
        let r = &mut cpu.regs_arm64;
        (r.pc, r.elr_el1, r.esr_el1, r.far_el1, r.sp_el1, r.x[30]) = (0x1234, 0x4560, 0x9000_0004, 0x7f00, 0x8400, 0x5678);
        cpu.exits.resize(1, Default::default());
        cpu.exits[0].exit_reason = 12; // InternalError
        cpu.exits[0].raw_exit_code = 0x24;
        let mut vm = ArmBuildVm::launch(&mut hv, machine, cfg.ram_bytes, bridge, agents, None, None).unwrap();
        let console = vm.take_console().unwrap();
        assert_eq!(console.recv_timeout(Duration::from_secs(2)), Err(RecvTimeoutError::Disconnected));
        vm.stop_force();
        let report = vm.last_crash_report().unwrap();
        assert_eq!((report.arch, report.vcpu, &report.exit_kind), (GuestArch::Arm64, 0, &VmExitKind::Failed));
        assert_eq!((report.rip_or_pc, report.raw_exit_code), (Some(0x1234), Some(0x24)));
        for value in [", pc 0x1234", "esr_el1=0x0000000090000004", "far_el1=0x0000000000007f00",
            "elr_el1=0x0000000000004560", "sp_el1=0x0000000000008400", "x30=0x0000000000005678"] {
            assert!(report.to_string().contains(value), "{report}");
        }
        assert!(vm.devices.is_none() && vm.cpus.is_empty());
    }

    #[test]
    fn the_registry_starts_vms_on_the_host_hypervisor() {
        // The only test touching the process-wide registry.
        clear_hypervisor();
        assert!(!hypervisor_available());
        let dir = scratch("makepados-registry");
        let config = vm_config(&dir);
        let err = MakepadOsVmBackend::start(&config, VsockCapabilities::ALL, BridgeHosts::default()).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        register_hypervisor(Box::new(|| Ok(Box::new(MockHypervisor::new(4)) as Box<dyn HypervisorBackend + Send>)));
        assert!(hypervisor_available());
        let mut vm = MakepadOsVmBackend::start(&config, VsockCapabilities::ALL, BridgeHosts::default()).unwrap();
        assert_eq!(vm.state(), VmState::Running);
        vm.stop_force();
        clear_hypervisor();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn clipboard_wire_matches_the_proto_codec() {
        use makepad_agent_vm_proto::clipboard as proto;
        use makepad_os_vmm::vsock_clip::{encode_clip_frame, parse_clip_frame, ClipParse, ClipWireHeader, ClipWireMsg, ClipWireTag, CLIPBOARD_MAX_BYTES};
        let entries = vec![("text/plain;charset=utf-8".to_string(), b"copied".to_vec()), ("image/png".to_string(), vec![0x89, b'P', b'N', b'G'])];
        let hdr = proto::ClipWireHeader { tag: proto::ClipWireTag::Data, flags: 0, generation: 3, content_hash: 0xfeed, origin_nonce: 0xbeef };
        let theirs = proto::encode_clip_frame(&proto::ClipWireMsg::Data { hdr: hdr.clone(), entries: entries.clone() }).unwrap();
        let ours = ClipWireMsg::Data { hdr: ClipWireHeader { tag: ClipWireTag::Data, flags: 0, generation: 3, content_hash: 0xfeed, origin_nonce: 0xbeef }, entries };
        assert_eq!(encode_clip_frame(&ours), theirs, "byte for byte the proto's MKPC v1");
        assert_eq!(parse_clip_frame(&theirs, CLIPBOARD_MAX_BYTES), ClipParse::Frame(ours, theirs.len()));
        for msg in [
            proto::ClipWireMsg::Announce { hdr: proto::ClipWireHeader { tag: proto::ClipWireTag::Announce, ..hdr }, mimes: vec!["image/png".into()] },
            proto::ClipWireMsg::RequestData { hdr: proto::ClipWireHeader { tag: proto::ClipWireTag::RequestData, ..hdr }, wanted_mimes: vec![] },
            proto::ClipWireMsg::Clear { hdr: proto::ClipWireHeader { tag: proto::ClipWireTag::Clear, ..hdr } },
            proto::ClipWireMsg::Reject { hdr: proto::ClipWireHeader { tag: proto::ClipWireTag::Reject, ..hdr }, reason: "no".into() },
        ] {
            let bytes = proto::encode_clip_frame(&msg).unwrap();
            let ClipParse::Frame(parsed, used) = parse_clip_frame(&bytes, CLIPBOARD_MAX_BYTES) else { panic!("{msg:?} did not parse") };
            assert_eq!((encode_clip_frame(&parsed), used), (bytes.clone(), bytes.len()), "{msg:?} round-trips");
            let mut decoder = proto::ClipFrameDecoder::new();
            decoder.push(&encode_clip_frame(&parsed)).unwrap();
            assert_eq!(decoder.next_frame().unwrap(), Some(msg), "the proto reads what the bridge writes");
        }
    }
}
