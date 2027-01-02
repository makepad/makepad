//! MakepadOS userspace Linux VMM: boots an x86_64 Linux guest (`bzImage` or `vmlinux`) or an
//! arm64 one (`Image`) on the kernel hypervisor (`makepad_os_core::hv`, KernelPalTable v6) and
//! gives it its devices.
//!
//! * [`guest_mem`]: the guest-physical memory map and bounds-checked access to guest RAM.
//! * [`boot_linux`]: the direct boot loader (zero page, E820, ACPI, long-mode page tables).
//! * [`boot_linux_arm64`]: the arm64 loader and memory map (device tree, PSCI CPUs, GICv3).
//! * [`arm64`]: the arm64 guest core shared with `os/vm_runner`: `Image` layout, device tree
//!   writer, PSCI, the emulated GICv3 and `ESR_EL2` decoding.
//! * [`irqchip`]: 8259A PIC, IOAPIC, per-vCPU local APICs, PIT and the ACPI PM timer.
//! * [`serial`]: the 16550A UART on COM1.
//! * [`pci`]: the PCI host bridge and its optional endpoints: the [`virtio_gpu_pci`] display
//!   controller, and the [`nvme`] and [`e1000e`] controllers for guests without VirtIO drivers.
//! * [`cow_block`] and [`vgpt`]: a copy-on-write disk overlay, and a disk that shows the guest
//!   chosen host partitions and nothing else.
//! * [`hyperv`], [`rtc`] and [`vtpm`]: the Hyper-V guest interface, the CMOS clock and a TPM 2.0.
//! * [`acpi`]: firmware tables for x86_64 and ARM64 guests.
//! * [`boot_uefi`]: a machine that starts UEFI firmware at the reset vector, for Windows. Its
//!   devices are [`pflash`] (the firmware's variables), [`fw_cfg`] (the ACPI, memory and
//!   [`smbios`] tables it asks for) and [`gop`] (a framebuffer display).
//! * [`virtio_gpu`] and [`venus`]: GPU resources, timelines and Vulkan command streams.
//! * [`virtio_mmio`]: the VirtIO-MMIO v2 transport and split virtqueues; the devices are
//!   [`virtio_blk`], [`virtio_console`], [`virtio_vsock`], [`virtio_net`], [`virtio_fs`] and [`virtio_input`].
//! * [`virtio_balloon`]: gives RAM the guest does not use back to the host.
//! * [`machine`]: the machines that tie them together and the vCPU run loops.
//! * [`snapshot`]: the state saved alongside a frozen VM's guest RAM.
//! * [`vsock_bridge`]: the host services behind the guest's vsock ports (agent protocol,
//!   [`vsock_gate`] browser gate, [`vsock_clip`] clipboard, [`vsock_fs`] workspace,
//!   [`vsock_aios`] AI services).
//!
//! The guest is untrusted. Every guest address, length, descriptor index and register value
//! is checked; a guest that breaks a queue gets `NEEDS_RESET`, never a panic. The crate
//! forbids `unsafe`: guest RAM reaches it by bounded copies through [`guest_mem::RamBacking`],
//! and the hypervisor through [`HypervisorBackend`].

#![forbid(unsafe_code)]

pub mod acpi;
pub mod arm64;
pub mod boot_linux;
pub mod boot_linux_arm64;
pub mod boot_uefi;
pub mod cow_block;
pub mod e1000e;
mod fast_hash;
pub mod fw_cfg;
pub mod gop;
pub mod guest_mem;
pub mod hyperv;
pub mod irqchip;
pub mod machine;
pub mod nvme;
pub mod pci;
pub mod pflash;
pub mod rtc;
pub mod serial;
pub mod smbios;
pub mod snapshot;
pub mod src_pack_fs;
#[cfg(test)]
mod test_bus;
pub mod venus;
pub mod vgpt;
pub mod virtio_balloon;
pub mod virtio_blk;
pub mod virtio_console;
pub mod virtio_fs;
pub mod virtio_gpu;
pub mod virtio_gpu_pci;
pub mod virtio_input;
pub mod virtio_mmio;
pub mod virtio_net;
pub mod virtio_vsock;
pub mod vsock_aios;
pub mod vsock_bridge;
pub mod vsock_clip;
pub mod vsock_fs;
pub mod vsock_gate;
pub mod vtpm;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use makepad_os_core::elf::ElfError;
use makepad_os_core::hv::{HvCaps, IrqInject, VcpuRegs, VcpuRunState, VcpuSregs, VcpuXstate, HV_ABI_VERSION, HV_DISCARD_MAX, HV_MAX_MEM_SLOTS, HV_MAX_MEM_SLOT_BYTES, HV_MAX_VCPUS_PER_VM};
pub use makepad_os_core::hv::{HvMemRange, HvRamStats, HvSharedFrame, VcpuRegsArm64};

pub use guest_mem::{GuestMemory, MemFault, RamBacking};
pub use makepad_os_core::hv::HvBackendKind;
pub use snapshot::{ArmMachineState, MachineState, SnapError};

/// Validate whole split-ring regions before walking guest-controlled indices.
pub(crate) fn validate_ring(q: &virtio_mmio::Virtqueue, mem: &GuestMemory) -> Result<(), virtio_mmio::QueueError> {
    use virtio_mmio::{QueueError, QUEUE_MAX_SIZE};
    if !q.size.is_power_of_two() || q.size > QUEUE_MAX_SIZE {
        return Err(QueueError::BadChain);
    }
    let n = u64::from(q.size);
    let areas = [(q.desc, 16 * n, 16), (q.avail, 6 + 2 * n, 2), (q.used, 6 + 8 * n, 4)];
    for (i, &(start, len, align)) in areas.iter().enumerate() {
        if start % align != 0 || !mem.contains(start, len)
            || areas[..i].iter().any(|&(other, size, _)| start < other + size && other < start + len)
        {
            return Err(QueueError::BadChain);
        }
    }
    Ok(())
}

/// Check every advertised byte before DMA, including unused buffer tails.
pub(crate) fn validate_chain(chain: &virtio_mmio::DescChain, mem: &GuestMemory) -> Result<u64, virtio_mmio::QueueError> {
    let mut total = 0u64;
    for segment in chain.readable.iter().chain(&chain.writable) {
        let len = u64::from(segment.len);
        total += len; // at most QUEUE_MAX_SIZE u32 lengths
        if total > 1 << 32 || !mem.contains(segment.gpa, len) {
            return Err(virtio_mmio::QueueError::BadChain);
        }
    }
    Ok(total)
}

/// Why the VMM could not do what it was asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmmError {
    /// A PAL call failed with this negative errno.
    Hv(i32),
    /// An access outside guest RAM.
    Mem(MemFault),
    /// The kernel image is not one this loader boots.
    BadKernel(&'static str),
    /// The ELF image failed validation.
    Elf(ElfError),
    /// The guest-physical layout cannot hold what was asked (kernel, initrd, command line).
    Layout(&'static str),
    /// The configuration asks for something unsupported.
    Config(&'static str),
    /// State could not be captured or restored.
    Snapshot(SnapError),
}

impl From<SnapError> for VmmError {
    fn from(err: SnapError) -> Self {
        Self::Snapshot(err)
    }
}

impl From<MemFault> for VmmError {
    fn from(fault: MemFault) -> Self {
        VmmError::Mem(fault)
    }
}

impl From<ElfError> for VmmError {
    fn from(err: ElfError) -> Self {
        VmmError::Elf(err)
    }
}

/// Exclusive register and run state of one vCPU. Its kicker can be called from any
/// thread, including while the owner is in guest mode.
pub trait VcpuHandle: Send {
    // Architecture-specific operations report ENOSYS on the other architecture.
    fn get_regs(&mut self) -> Result<VcpuRegs, VmmError> { Err(VmmError::Hv(-38)) }
    fn set_regs(&mut self, _regs: &VcpuRegs) -> Result<(), VmmError> { Err(VmmError::Hv(-38)) }
    fn get_sregs(&mut self) -> Result<VcpuSregs, VmmError> { Err(VmmError::Hv(-38)) }
    fn set_sregs(&mut self, _sregs: &VcpuSregs) -> Result<(), VmmError> { Err(VmmError::Hv(-38)) }
    fn get_xstate(&mut self) -> Result<VcpuXstate, VmmError> { Err(VmmError::Hv(-38)) }
    fn set_xstate(&mut self, _xstate: &VcpuXstate) -> Result<(), VmmError> { Err(VmmError::Hv(-38)) }
    fn get_regs_arm64(&mut self) -> Result<VcpuRegsArm64, VmmError> { Err(VmmError::Hv(-38)) }
    fn set_regs_arm64(&mut self, _regs: &VcpuRegsArm64) -> Result<(), VmmError> { Err(VmmError::Hv(-38)) }
    fn run(&mut self, run: &mut VcpuRunState) -> Result<(), VmmError>;
    fn inject_irq(&mut self, _irq: &IrqInject) -> Result<(), VmmError> { Err(VmmError::Hv(-38)) }
    fn kicker(&self) -> Box<dyn Fn() + Send + Sync>;
}

/// The registry lives here so both the PAL host and an agent VM can use it.
pub type HypervisorFactory = Box<dyn Fn() -> Result<Box<dyn HypervisorBackend + Send>, VmmError> + Send + Sync>;

static HYPERVISOR: Mutex<Option<Arc<HypervisorFactory>>> = Mutex::new(None);

pub fn register_hypervisor(factory: HypervisorFactory) {
    *HYPERVISOR.lock().unwrap() = Some(Arc::new(factory));
}

pub fn clear_hypervisor() {
    *HYPERVISOR.lock().unwrap() = None;
}

pub fn hypervisor_factory() -> Option<Arc<HypervisorFactory>> {
    HYPERVISOR.lock().unwrap().clone()
}

pub fn hypervisor_available() -> bool {
    HYPERVISOR.lock().unwrap().is_some()
}

/// Frozen guest RAM. Each clone starts with the same bytes and no vCPUs.
pub trait VmTemplate: Send + Sync {
    fn spawn(&self) -> Result<Box<dyn HypervisorBackend + Send>, VmmError>;
}

/// A clone's frame pins and second-stage mappings. Keeping the handle
/// alive keeps the VM alive, even after the vCPU handles have gone away.
pub trait VmFrames: std::any::Any + Send + Sync {
    fn allocate(&self) -> Result<HvSharedFrame, VmmError>;
    fn import(&self, gpa: u64, pin: &HvSharedFrame) -> Result<(), VmmError>;
    fn revoke(&self, gpa: u64, len: u64) -> Result<(), VmmError>;
    fn free(&self, pin: &HvSharedFrame) -> Result<(), VmmError>;
    fn faulted(&self) -> bool;
    fn record_fault(&self, rc: i32);
}

/// Demand RAM of one VM (`VM_MEM_DEMAND`): what it holds, and pages it no longer needs. Like
/// [`VmFrames`], the handle keeps the VM alive.
pub trait RamControl: Send + Sync {
    /// The unit in which RAM goes back.
    fn page_size(&self) -> u64;
    /// Gives back at most `HV_DISCARD_MAX` ranges of whole pages, all of them demand RAM. They
    /// read as zero or, where the VM still borrows from its template, as the template's.
    fn discard(&self, ranges: &[HvMemRange]) -> Result<(), VmmError>;
    fn stats(&self) -> Result<HvRamStats, VmmError>;
}

/// The hypervisor as the VMM uses it: one VM, created when the backend is.
///
/// In MakepadOS `relax_host` implements it over the PAL v6 entries (`vm_map_mem`, `vm_vcpu_ctl`,
/// `vm_vcpu_run`, `vm_inject_irq`); host tests use [`MockHypervisor`].
pub trait HypervisorBackend {
    /// Consume the requested physical function after private guest RAM is
    /// final and before boot. A refused assignment must abort this launch.
    fn take_pci(&mut self, _notify: Arc<vsock_bridge::Notify>) -> Result<Option<Box<dyn pci::AssignedDevice>>, VmmError> {
        Ok(None)
    }
    /// Absent on backends without revocable second-stage mappings.
    fn shared_frames(&self) -> Option<Arc<dyn VmFrames>> { None }
    /// Offered if this VM can have demand RAM. The machine then maps its RAM so, and gives the
    /// guest a balloon. A clone of a VM that had one must offer it too.
    fn ram_control(&self) -> Option<Arc<dyn RamControl>> { None }
    fn caps(&mut self) -> Result<HvCaps, VmmError>;
    /// Maps `len` bytes of zeroed RAM at `gpa` (`VM_MEM_*` flags) and returns the host view.
    fn map_ram(&mut self, gpa: u64, len: u64, flags: u32) -> Result<Box<dyn RamBacking>, VmmError>;
    /// Attaches an existing slot in a clone without clearing its contents.
    fn attach_ram(&mut self, gpa: u64, len: u64) -> Result<Box<dyn RamBacking>, VmmError>;
    /// Freezes the RAM of a quiesced machine after saving its [`MachineState`].
    fn freeze(self: Box<Self>) -> Result<Arc<dyn VmTemplate>, VmmError>;
    fn create_vcpu(&mut self, vcpu_id: u32) -> Result<(), VmmError>;
    /// Transfers a created vCPU to its own thread. A second take must fail.
    fn take_vcpu(&mut self, vcpu_id: u32) -> Result<Box<dyn VcpuHandle>, VmmError>;
    fn get_regs(&mut self, vcpu_id: u32) -> Result<VcpuRegs, VmmError>;
    fn set_regs(&mut self, vcpu_id: u32, regs: &VcpuRegs) -> Result<(), VmmError>;
    fn get_sregs(&mut self, vcpu_id: u32) -> Result<VcpuSregs, VmmError>;
    fn set_sregs(&mut self, vcpu_id: u32, sregs: &VcpuSregs) -> Result<(), VmmError>;
    fn get_xstate(&mut self, vcpu_id: u32) -> Result<VcpuXstate, VmmError>;
    fn set_xstate(&mut self, vcpu_id: u32, xstate: &VcpuXstate) -> Result<(), VmmError>;
    /// An arm64 vCPU's registers (`VCPU_CTL_GET_REGS_ARM64`). `ENOSYS` on an x86 hypervisor.
    fn get_regs_arm64(&mut self, _vcpu_id: u32) -> Result<VcpuRegsArm64, VmmError> {
        Err(VmmError::Hv(-38))
    }
    /// Sets an arm64 vCPU's registers (`VCPU_CTL_SET_REGS_ARM64`). `ENOSYS` on an x86 hypervisor.
    fn set_regs_arm64(&mut self, _vcpu_id: u32, _regs: &VcpuRegsArm64) -> Result<(), VmmError> {
        Err(VmmError::Hv(-38))
    }
    /// The GIC an arm64 guest of this CPU can use, by vCPU 0 before it boots
    /// ([`arm64::gic::discover`]). `ram` is mapped in `mem`.
    fn guest_gic(&mut self, mem: &mut guest_mem::GuestMemory, ram: std::ops::Range<u64>) -> Result<arm64::gic::Version, VmmError> {
        arm64::gic::discover(self, mem, ram)
    }
    /// Runs the vCPU until an exit userspace handles (`run` is in/out, see `VcpuRunState`).
    fn run(&mut self, vcpu_id: u32, run: &mut VcpuRunState) -> Result<(), VmmError>;
    fn inject_irq(&mut self, vcpu_id: u32, irq: &IrqInject) -> Result<(), VmmError>;
    /// Makes a vCPU in guest mode exit with `Interrupted`.
    fn kick(&mut self, vcpu_id: u32) -> Result<(), VmmError>;
}

const MOCK_PAGE_SIZE: usize = 4096;
type MockPage = [u8; MOCK_PAGE_SIZE];

/// Handles in one VM share a slot. Freezing and spawning each copy only the
/// page references, so even an old host view cannot mutate the template.
#[derive(Clone)]
struct MockRam {
    gpa: u64,
    len: usize,
    flags: u32,
    pages: Arc<RwLock<Vec<Arc<MockPage>>>>,
}

impl MockRam {
    fn fork(&self) -> Self {
        let pages = self.pages.read().unwrap().clone();
        Self { pages: Arc::new(RwLock::new(pages)), ..*self }
    }

    fn visit(&self, offset: usize, len: usize, mut access: impl FnMut(usize, std::ops::Range<usize>, std::ops::Range<usize>)) {
        assert!(offset <= self.len && len <= self.len - offset);
        let mut done = 0;
        while done < len {
            let at = offset + done;
            let start = at % MOCK_PAGE_SIZE;
            let count = (MOCK_PAGE_SIZE - start).min(len - done);
            access(at / MOCK_PAGE_SIZE, start..start + count, done..done + count);
            done += count;
        }
    }
}

impl RamBacking for MockRam {
    fn len(&self) -> usize {
        self.len
    }

    fn read(&self, offset: usize, dst: &mut [u8]) {
        let pages = self.pages.read().unwrap();
        self.visit(offset, dst.len(), |page, bytes, chunk| dst[chunk].copy_from_slice(&pages[page][bytes]));
    }

    fn write(&self, offset: usize, src: &[u8]) {
        let mut pages = self.pages.write().unwrap();
        self.visit(offset, src.len(), |page, bytes, chunk| Arc::make_mut(&mut pages[page])[bytes].copy_from_slice(&src[chunk]));
    }

    fn fill(&self, offset: usize, len: usize, byte: u8) {
        let mut pages = self.pages.write().unwrap();
        self.visit(offset, len, |page, bytes, _| Arc::make_mut(&mut pages[page])[bytes].fill(byte));
    }
}

/// Frozen mock RAM with scriptable clones for transport and boot tests.
pub struct MockTemplate {
    caps: HvCaps,
    ram: Vec<MockRam>,
}

impl MockTemplate {
    pub fn spawn_mock(&self) -> MockHypervisor {
        let mut vm = MockHypervisor::new(self.caps.max_vcpus);
        vm.caps = self.caps;
        vm.ram = self.ram.iter().map(MockRam::fork).collect();
        vm.mapped = self.ram.iter().map(|slot| (slot.gpa, slot.len as u64, slot.flags)).collect();
        vm
    }
}

impl VmTemplate for MockTemplate {
    fn spawn(&self) -> Result<Box<dyn HypervisorBackend + Send>, VmmError> {
        Ok(Box::new(self.spawn_mock()))
    }
}

/// Records what a machine gives back.
pub struct MockRamControl {
    page: u64,
    pub discarded: Mutex<Vec<HvMemRange>>,
    pub calls: AtomicU32,
    pub fail: AtomicBool,
    pub stats: Mutex<HvRamStats>,
}

impl MockRamControl {
    pub fn new(page: u64) -> Self {
        Self { page, discarded: Mutex::default(), calls: AtomicU32::new(0), fail: AtomicBool::new(false), stats: Mutex::default() }
    }
}

impl RamControl for MockRamControl {
    fn page_size(&self) -> u64 { self.page }

    fn discard(&self, ranges: &[HvMemRange]) -> Result<(), VmmError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        if self.fail.load(Ordering::Relaxed) || ranges.is_empty() || ranges.len() > HV_DISCARD_MAX
            || ranges.iter().any(|r| r.len == 0 || (r.gpa | r.len) % self.page != 0) {
            return Err(VmmError::Hv(-22));
        }
        self.discarded.lock().unwrap().extend_from_slice(ranges);
        Ok(())
    }

    fn stats(&self) -> Result<HvRamStats, VmmError> { Ok(*self.stats.lock().unwrap()) }
}

/// A scripted hypervisor for host tests. Each `run` returns the next exit queued
/// for that vCPU (`Hlt` when none is left).
pub struct MockHypervisor {
    pub caps: HvCaps,
    /// `None` runs the guest that asks, as on hardware.
    pub gic: Option<arm64::gic::Version>,
    /// An injected provider belongs to this VM only. A template never copies it.
    pub frames: Option<Arc<dyn VmFrames>>,
    pub ram_control: Option<Arc<dyn RamControl>>,
    pub assigned: Option<Box<dyn pci::AssignedDevice>>,
    pub mapped: Vec<(u64, u64, u32)>,
    pub vcpus: Vec<MockVcpu>,
    ram: Vec<MockRam>,
    taken: u32,
}

#[derive(Default)]
pub struct MockVcpu {
    pub regs: VcpuRegs,
    pub regs_arm64: VcpuRegsArm64,
    pub sregs: VcpuSregs,
    pub xstate: VcpuXstate,
    pub exits: VecDeque<VcpuRunState>,
    /// What entries with a completion exit with, before they see a kick. Empty: they go on.
    pub completions: VecDeque<VcpuRunState>,
    /// The `run` state as each `run` call received it (completions, IRQ window requests).
    pub entries: Vec<VcpuRunState>,
    pub injected: Vec<IrqInject>,
    pub kicks: u32,
    kicked: Arc<AtomicBool>,
}

impl MockHypervisor {
    /// Keep access to the mock's exit script on each CoW clone.
    pub fn freeze_mock(self) -> MockTemplate {
        MockTemplate { caps: self.caps, ram: self.ram.iter().map(MockRam::fork).collect() }
    }

    pub fn new(max_vcpus: u32) -> Self {
        let caps = HvCaps {
            abi_version: HV_ABI_VERSION,
            backend: HvBackendKind::AmdSvm as u32,
            max_vcpus: max_vcpus.min(HV_MAX_VCPUS_PER_VM as u32),
            max_asid_or_vpid: 1,
            features: 0b1111,
            phys_addr_bits: 48,
            _pad: 0,
        };
        Self { caps, gic: Some(arm64::gic::Version::V3), frames: None, ram_control: None, assigned: None, mapped: Vec::new(), vcpus: Vec::new(), ram: Vec::new(), taken: 0 }
    }

    pub fn vcpu(&mut self, vcpu_id: u32) -> Result<&mut MockVcpu, VmmError> {
        let vcpu = self.vcpus.get_mut(vcpu_id as usize).ok_or(VmmError::Hv(-22))?;
        if self.taken & (1 << vcpu_id) != 0 {
            return Err(VmmError::Hv(-16));
        }
        Ok(vcpu)
    }

    /// Queues an exit `run` returns for `vcpu_id`.
    pub fn push_exit(&mut self, vcpu_id: u32, exit: VcpuRunState) {
        if let Ok(vcpu) = self.vcpu(vcpu_id) {
            vcpu.exits.push_back(exit);
        }
    }
}

impl HypervisorBackend for MockHypervisor {
    fn take_pci(&mut self, _: Arc<vsock_bridge::Notify>) -> Result<Option<Box<dyn pci::AssignedDevice>>, VmmError> {
        Ok(self.assigned.take())
    }

    fn shared_frames(&self) -> Option<Arc<dyn VmFrames>> { self.frames.clone() }

    fn ram_control(&self) -> Option<Arc<dyn RamControl>> { self.ram_control.clone() }

    fn caps(&mut self) -> Result<HvCaps, VmmError> {
        Ok(self.caps)
    }

    fn guest_gic(&mut self, mem: &mut guest_mem::GuestMemory, ram: std::ops::Range<u64>) -> Result<arm64::gic::Version, VmmError> {
        self.gic.map_or_else(|| arm64::gic::discover(self, mem, ram), Ok)
    }

    fn map_ram(&mut self, gpa: u64, len: u64, flags: u32) -> Result<Box<dyn RamBacking>, VmmError> {
        let end = gpa.checked_add(len).ok_or(VmmError::Hv(-22))?;
        if len == 0 || len > HV_MAX_MEM_SLOT_BYTES || self.ram.len() >= HV_MAX_MEM_SLOTS
            || self.ram.iter().any(|slot| slot.gpa < end && gpa < slot.gpa + slot.len as u64)
        {
            return Err(VmmError::Hv(-22));
        }
        let len = usize::try_from(len).map_err(|_| VmmError::Hv(-12))?;
        let pages = vec![Arc::new([0; MOCK_PAGE_SIZE]); len.div_ceil(MOCK_PAGE_SIZE)];
        let slot = MockRam { gpa, len, flags, pages: Arc::new(RwLock::new(pages)) };
        self.mapped.push((gpa, len as u64, flags));
        self.ram.push(slot.clone());
        Ok(Box::new(slot))
    }

    fn attach_ram(&mut self, gpa: u64, len: u64) -> Result<Box<dyn RamBacking>, VmmError> {
        let slot = self.ram.iter().find(|slot| slot.gpa == gpa && slot.len as u64 == len).ok_or(VmmError::Hv(-22))?;
        Ok(Box::new(slot.clone()))
    }

    fn freeze(self: Box<Self>) -> Result<Arc<dyn VmTemplate>, VmmError> {
        Ok(Arc::new(self.freeze_mock()))
    }

    fn create_vcpu(&mut self, vcpu_id: u32) -> Result<(), VmmError> {
        if vcpu_id as usize != self.vcpus.len() || vcpu_id >= self.caps.max_vcpus {
            return Err(VmmError::Hv(-22));
        }
        self.vcpus.push(MockVcpu::default());
        Ok(())
    }

    fn take_vcpu(&mut self, vcpu_id: u32) -> Result<Box<dyn VcpuHandle>, VmmError> {
        let vcpu = std::mem::take(self.vcpu(vcpu_id)?);
        self.taken |= 1 << vcpu_id;
        Ok(Box::new(vcpu))
    }

    fn get_regs(&mut self, vcpu_id: u32) -> Result<VcpuRegs, VmmError> {
        self.vcpu(vcpu_id)?.get_regs()
    }

    fn set_regs(&mut self, vcpu_id: u32, regs: &VcpuRegs) -> Result<(), VmmError> {
        self.vcpu(vcpu_id)?.set_regs(regs)
    }

    fn get_sregs(&mut self, vcpu_id: u32) -> Result<VcpuSregs, VmmError> {
        self.vcpu(vcpu_id)?.get_sregs()
    }

    fn set_sregs(&mut self, vcpu_id: u32, sregs: &VcpuSregs) -> Result<(), VmmError> {
        self.vcpu(vcpu_id)?.set_sregs(sregs)
    }

    fn get_xstate(&mut self, vcpu_id: u32) -> Result<VcpuXstate, VmmError> {
        self.vcpu(vcpu_id)?.get_xstate()
    }

    fn set_xstate(&mut self, vcpu_id: u32, xstate: &VcpuXstate) -> Result<(), VmmError> {
        self.vcpu(vcpu_id)?.set_xstate(xstate)
    }

    fn get_regs_arm64(&mut self, vcpu_id: u32) -> Result<VcpuRegsArm64, VmmError> {
        Ok(self.vcpu(vcpu_id)?.regs_arm64)
    }

    fn set_regs_arm64(&mut self, vcpu_id: u32, regs: &VcpuRegsArm64) -> Result<(), VmmError> {
        self.vcpu(vcpu_id)?.regs_arm64 = *regs;
        Ok(())
    }

    fn run(&mut self, vcpu_id: u32, run: &mut VcpuRunState) -> Result<(), VmmError> {
        self.vcpu(vcpu_id)?.run(run)
    }

    fn inject_irq(&mut self, vcpu_id: u32, irq: &IrqInject) -> Result<(), VmmError> {
        self.vcpu(vcpu_id)?.inject_irq(irq)
    }

    fn kick(&mut self, vcpu_id: u32) -> Result<(), VmmError> {
        self.vcpu(vcpu_id)?.kicks += 1;
        Ok(())
    }
}

impl VcpuHandle for MockVcpu {
    fn get_regs_arm64(&mut self) -> Result<VcpuRegsArm64, VmmError> {
        Ok(self.regs_arm64)
    }

    fn set_regs_arm64(&mut self, regs: &VcpuRegsArm64) -> Result<(), VmmError> {
        self.regs_arm64 = *regs;
        Ok(())
    }

    fn get_regs(&mut self) -> Result<VcpuRegs, VmmError> {
        Ok(self.regs)
    }

    fn set_regs(&mut self, regs: &VcpuRegs) -> Result<(), VmmError> {
        self.regs = *regs;
        Ok(())
    }

    fn get_sregs(&mut self) -> Result<VcpuSregs, VmmError> {
        Ok(self.sregs)
    }

    fn set_sregs(&mut self, sregs: &VcpuSregs) -> Result<(), VmmError> {
        self.sregs = *sregs;
        Ok(())
    }

    fn get_xstate(&mut self) -> Result<VcpuXstate, VmmError> {
        Ok(self.xstate)
    }

    fn set_xstate(&mut self, xstate: &VcpuXstate) -> Result<(), VmmError> {
        if xstate.pending_len as usize > xstate.pending.len() {
            return Err(VmmError::Hv(-22));
        }
        self.xstate = *xstate;
        Ok(())
    }

    fn run(&mut self, run: &mut VcpuRunState) -> Result<(), VmmError> {
        self.entries.push(*run);
        if run.complete_pending != 0 {
            if let Some(exit) = self.completions.pop_front() {
                *run = exit;
                return Ok(());
            }
        }
        if self.kicked.swap(false, Ordering::AcqRel) {
            self.kicks += 1;
            *run = VcpuRunState {
                exit_reason: makepad_os_core::hv::VcpuExitReason::Interrupted as u32,
                ready_for_irq: run.ready_for_irq,
                ..VcpuRunState::default()
            };
            return Ok(());
        }
        *run = self.exits.pop_front().unwrap_or(VcpuRunState {
            exit_reason: makepad_os_core::hv::VcpuExitReason::Hlt as u32,
            ready_for_irq: 1,
            ..VcpuRunState::default()
        });
        Ok(())
    }

    fn inject_irq(&mut self, irq: &IrqInject) -> Result<(), VmmError> {
        self.injected.push(*irq);
        Ok(())
    }

    fn kicker(&self) -> Box<dyn Fn() + Send + Sync> {
        let kicked = self.kicked.clone();
        Box::new(move || kicked.store(true, Ordering::Release))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::hv::{VM_MEM_READ, VM_MEM_WRITE};

    #[test]
    fn mock_clones_share_pages_until_a_cross_page_write() {
        let mut origin = Box::new(MockHypervisor::new(1));
        let gpa = 1u64 << 32;
        let len = 3 * MOCK_PAGE_SIZE as u64;
        let ram = origin.map_ram(gpa, len, VM_MEM_READ | VM_MEM_WRITE).unwrap();
        let start = MOCK_PAGE_SIZE - 2;
        ram.write(start, &[1, 2, 3, 4]);
        ram.write(2 * MOCK_PAGE_SIZE, &[5]);
        let pages: Vec<_> = origin.ram[0].pages.read().unwrap().iter().map(Arc::downgrade).collect();
        let template = origin.freeze().unwrap();
        // A stale pre-freeze mapping must also break sharing on write.
        ram.fill(start, 4, 0);
        drop(ram);

        let mut a = template.spawn().unwrap();
        let mut b = template.spawn().unwrap();
        assert!(a.attach_ram(gpa, len - 1).is_err());
        assert!(a.attach_ram(0, len).is_err());
        let view_a = a.attach_ram(gpa, len).unwrap();
        let view_b = b.attach_ram(gpa, len).unwrap();
        assert!(pages.iter().all(|page| page.strong_count() == 3));
        view_a.write(start, &[8, 7, 6, 5]);
        assert_eq!(pages[0].strong_count(), 2);
        assert_eq!(pages[1].strong_count(), 2);
        assert_eq!(pages[2].strong_count(), 3);

        let mut bytes = [0; 6];
        template.spawn().unwrap().attach_ram(gpa, len).unwrap().read(start - 1, &mut bytes);
        assert_eq!(bytes, [0, 1, 2, 3, 4, 0]);
        drop(template);
        view_b.read(start - 1, &mut bytes);
        assert_eq!(bytes, [0, 1, 2, 3, 4, 0]);
        view_a.read(start - 1, &mut bytes);
        assert_eq!(bytes, [0, 8, 7, 6, 5, 0]);
        view_b.fill(2 * MOCK_PAGE_SIZE - 1, 2, 9);
        view_a.read(2 * MOCK_PAGE_SIZE - 1, &mut bytes[..2]);
        assert_eq!(bytes[..2], [0, 5]);
        drop((a, b, view_a, view_b));
        assert!(pages.iter().all(|page| page.strong_count() == 0));
    }

    #[test]
    fn mock_xstate_moves_with_the_vcpu() {
        let mut vm = MockHypervisor::new(1);
        vm.create_vcpu(0).unwrap();
        let mut state = VcpuXstate { dr6: 33, pending_len: 1, ..VcpuXstate::default() };
        state.fxsave[511] = 17;
        state.pending[0].vector = 42;
        vm.set_xstate(0, &state).unwrap();
        assert_eq!(vm.get_xstate(0), Ok(state));
        let mut handle = vm.take_vcpu(0).unwrap();
        assert_eq!(vm.get_xstate(0), Err(VmmError::Hv(-16)));
        assert_eq!(handle.get_xstate(), Ok(state));
        state.dr7 = 13;
        handle.set_xstate(&state).unwrap();
        assert!(handle.set_xstate(&VcpuXstate { pending_len: 9, ..state }).is_err());
        assert_eq!(handle.get_xstate(), Ok(state));
    }
}
