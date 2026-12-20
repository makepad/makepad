//! The Linux machine: guest RAM, the devices on their buses, and the vCPU run loop.
//!
//! [`LinuxMachine::new`] maps RAM through the [`HypervisorBackend`], builds the devices the
//! configuration and the host's disks ask for, loads the kernel and creates the vCPUs (vCPU 0
//! in long mode at the kernel entry, the others waiting for INIT/SIPI). The host then calls
//! [`LinuxMachine::run_vcpu_once`] per vCPU: it advances the timers, injects the next interrupt
//! (or asks for an interrupt window), enters the guest and routes the exit:
//! port I/O to the UART, PIC, PIT, PM timer, ACPI PM1 and PCI; MMIO to the LAPIC, IOAPIC, ECAM
//! and VirtIO slots; MSRs to the x2APIC; CPUID through a hypervisor-leaf patch.
//!
//! [`LinuxMachine::attach_inbox`] adds the devices a guest without VirtIO drivers needs: an
//! NVMe disk, an Intel network controller, the Hyper-V interface, a TPM and a CMOS clock.
//!
//! [`LinuxMachine::into_smp`] moves register and completion state to the owning
//! [`LinuxVcpu`]. Ordinary guest entry takes no bus lock. Timers and device
//! completions run on notifications, independently of vCPU exits.
//!
//! [`LinuxMachineArm64`] is the arm64 machine of [`crate::boot_linux_arm64`]'s memory map, with
//! the same VirtIO devices: the interrupt controller is the emulated GICv3 of [`crate::arm64`].

use crate::acpi;
use crate::arm64::fdt::UART_REG_SHIFT;
use crate::arm64::{cpu_index, psci, Effect, Gic, Psci};
use crate::boot_linux::{load_linux, LinuxBootSpec, PM1A_CNT_PORT, PM1A_EVT_PORT, RESET_PORT};
use crate::boot_linux_arm64::{
    boot_regs, load_linux_arm64, virtio_intid, virtio_slot_at, LinuxBootSpecArm64, GICD_BASE, GICR_BASE, RAM_BASE,
    UART_BASE, UART_INTID, UART_SIZE,
};
use crate::e1000e::E1000e;
use crate::guest_mem::{GuestMemory, RamLayout, ACPI_RSDP_GPA, CMDLINE_GPA, CMDLINE_MAX, ECAM_BASE, ECAM_SIZE, HIGH_RAM_START, IOAPIC_BASE, LAPIC_BASE, VIRTIO_MMIO_BASE, VIRTIO_MMIO_SLOTS, VIRTIO_MMIO_STRIDE};
use crate::hyperv::{apic_register, GuestTsc, HyperV};
use crate::irqchip::{ApicMessage, IrqChip, LAPIC_LDR, LAPIC_PPR};
use crate::nvme::{NvmeConfig, NvmeController};
use crate::pci::{PciHost, PCI_WINDOW};
use crate::rtc::{CmosRtc, RtcSource};
use crate::serial::{Uart16550, COM1_BASE, COM1_GSI};
use crate::snapshot::{state_fields, Header, MachineState, SaveState, SnapError, StateReader};
use crate::virtio_blk::{AsyncBlkDevice, BlockBackend};
use crate::virtio_console::VirtioConsoleDevice;
use crate::virtio_fs::{FsBackend, VirtioFsDevice, FS_TAG};
use crate::virtio_gpu::{ScanoutSink, ShmMapper, VirtioGpu};
use crate::virtio_gpu_pci::VirtioGpuPci;
use crate::virtio_input::{VirtioInputDevice, VirtioInputEvent};
use crate::virtio_mmio::{reg, DeviceSlot, MmioDevice, VirtioMmio};
use crate::virtio_net::{default_net_config, NetBackend, NetPolicy, VirtioNetDevice};
use crate::virtio_vsock::{VirtioVsockDevice, VSOCK_GUEST_CID};
use crate::vsock_bridge::Notify;
use crate::vtpm::{Entropy, Vtpm, TPM_BASE, TPM_SIZE};
use crate::{HypervisorBackend, RamBacking, VcpuHandle, VmmError};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use makepad_os_core::hv::{HvBackendKind, IrqInject, VcpuDtable, VcpuExitReason, VcpuRegs, VcpuRunState, VcpuSegment, VcpuSregs, VcpuXstate, HV_ABI_VERSION, HV_MAX_VCPUS_PER_VM, IRQ_KIND_INTR, IRQ_KIND_NMI, VCPU_ARM64_VIRQ, VCPU_ARM64_VTIMER_MASKED, VM_MEM_EXEC, VM_MEM_READ, VM_MEM_WRITE};

const MSR_APIC_BASE: u32 = 0x1B;
const APIC_BASE_X2APIC: u64 = 1 << 10;
const APIC_BASE_BSP: u64 = 1 << 8;
const PM1_SLP_EN: u32 = 1 << 13;
const PM1_SCI_EN: u32 = 1;
/// `"MakepadOSVMM"` in CPUID leaf 0x4000_0000's EBX, ECX, EDX.
const HV_SIGNATURE: &[u8; 12] = b"MakepadOSVMM";

// Optional window input follows the fixed boot devices in the reserved MMIO hole.
const INPUT_SLOT: u32 = 6;
const _: () = assert!(DeviceSlot::ALL.len() == INPUT_SLOT as usize && (INPUT_SLOT as u64) < VIRTIO_MMIO_SLOTS);
pub const INPUT_GPA: u64 = VIRTIO_MMIO_BASE + INPUT_SLOT as u64 * VIRTIO_MMIO_STRIDE;
pub const INPUT_GSI: u32 = DeviceSlot::FIRST_GSI + INPUT_SLOT;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Slot {
    Fixed(DeviceSlot),
    Input,
}

impl Slot {
    fn at(gpa: u64) -> Option<(Self, u64)> {
        if (INPUT_GPA..INPUT_GPA + VIRTIO_MMIO_STRIDE).contains(&gpa) {
            return Some((Self::Input, gpa - INPUT_GPA));
        }
        DeviceSlot::at(gpa).map(|(slot, offset)| (Self::Fixed(slot), offset))
    }

    fn all() -> impl Iterator<Item = Self> {
        DeviceSlot::ALL.into_iter().map(Self::Fixed).chain([Self::Input])
    }

    fn gsi(self) -> u32 {
        match self {
            Self::Fixed(slot) => slot.gsi(),
            Self::Input => INPUT_GSI,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinuxVmConfig {
    pub ram_bytes: u64,
    pub vcpu_count: u32,
    /// The caller's part of the command line; the VirtIO-MMIO devices are appended.
    pub cmdline: String,
    /// The `hvc0` console.
    pub enable_console: bool,
    /// virtio-net with the policy gate. Off unless a configuration turns it on.
    pub enable_net: bool,
    pub net_policy: NetPolicy,
    /// The root disk (`vda`) is read-only.
    pub rootfs_read_only: bool,
}

impl Default for LinuxVmConfig {
    fn default() -> Self {
        Self {
            ram_bytes: 1 << 30,
            vcpu_count: 1,
            cmdline: "console=ttyS0 console=hvc0 reboot=k panic=1".to_string(),
            enable_console: true,
            enable_net: false,
            net_policy: NetPolicy::default(),
            rootfs_read_only: true,
        }
    }
}

impl LinuxVmConfig {
    /// The VirtIO-MMIO slots the machine fills, in slot order.
    pub fn device_slots(&self, root_disk: bool, data_disk: bool, fs: bool) -> Vec<DeviceSlot> {
        let wanted = |slot: &DeviceSlot| match slot {
            DeviceSlot::Vsock => true,
            DeviceSlot::Console => self.enable_console,
            DeviceSlot::BlkRoot => root_disk,
            DeviceSlot::BlkData => data_disk,
            DeviceSlot::Fs => fs,
            DeviceSlot::Net => self.enable_net,
        };
        DeviceSlot::ALL.iter().copied().filter(wanted).collect()
    }
}

/// The host side of the guest's storage.
#[derive(Default)]
pub struct LinuxDevices {
    pub root_disk: Option<Box<dyn BlockBackend>>,
    pub data_disk: Option<Box<dyn BlockBackend>>,
    pub fs: Option<Box<dyn FsBackend>>,
}

/// Devices that an operating system's installer has drivers for. Each is optional.
#[derive(Default)]
pub struct InboxDevices {
    pub disk: Option<(NvmeConfig, Box<dyn BlockBackend>)>,
    /// The controller's address and what it is wired to.
    pub network: Option<([u8; 6], Box<dyn NetBackend>)>,
    pub hyperv: Option<GuestTsc>,
    pub tpm: Option<Entropy>,
    pub rtc: Option<RtcSource>,
}

impl InboxDevices {
    /// Their bits in a snapshot's device map, above the VirtIO slots.
    fn slots(&self) -> u32 {
        let present = [self.disk.is_some(), self.network.is_some(), self.hyperv.is_some(), self.tpm.is_some(), self.rtc.is_some()];
        (VIRTIO_MMIO_SLOTS as u32..).zip(present).fold(0, |map, (bit, present)| map | u32::from(present) << bit)
    }
}

type Blk = VirtioMmio<AsyncBlkDevice>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Power {
    #[default]
    Running = 0,
    Halted = 1,
    WaitForSipi = 2,
}

#[derive(Clone, Copy, Default)]
struct VcpuState {
    recheck: bool,
    run: VcpuRunState,
    power: Power,
    ready_for_irq: bool,
    apic_base: u64,
}

impl SaveState for Power {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        (*self as u8).save(out)
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        *self = match r.read::<u8>()? {
            0 => Self::Running,
            1 => Self::Halted,
            2 => Self::WaitForSipi,
            _ => return Err(SnapError::Invalid),
        };
        Ok(())
    }
}

state_fields!(VcpuState { recheck, run, power, ready_for_irq, apic_base });
state_fields!(PowerManagement { status, enable, control });
state_fields!(Startup { init, page });

#[derive(Default)]
struct SavedVcpu {
    state: VcpuState,
    regs: VcpuRegs,
    sregs: VcpuSregs,
    xstate: VcpuXstate,
}

state_fields!(SavedVcpu { state, regs, sregs, xstate });

/// What one turn of a vCPU ended in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VcpuStep {
    /// Run it again.
    Continue,
    /// `HLT`: run it again when an interrupt is due (at the latest at `wake_at_ns`, or when
    /// the host pushes data to a device).
    Halted { wake_at_ns: Option<u64> },
    /// An application processor not started yet (x86 INIT and SIPI, arm64 PSCI `CPU_ON`), or
    /// an arm64 vCPU that called `CPU_OFF`.
    WaitingForSipi,
    /// The guest powered off (ACPI S5) or triple-faulted.
    Shutdown,
    /// The guest asked for a reset (`0xCF9`, the 8042 pulse).
    Reset,
    /// The hypervisor reported an exit it could not handle.
    Failed { raw_exit_code: u64 },
}

pub struct LinuxMachine {
    pub mem: GuestMemory,
    pub irq: IrqChip,
    pub serial: Uart16550,
    pub pci: PciHost,
    pub vsock: VirtioMmio<VirtioVsockDevice>,
    pub console: Option<VirtioMmio<VirtioConsoleDevice>>,
    pub blk_root: Option<Blk>,
    pub blk_data: Option<Blk>,
    pub fs: Option<VirtioMmio<VirtioFsDevice>>,
    pub net: Option<VirtioMmio<VirtioNetDevice>>,
    input: Option<VirtioInputDevice>,
    hyperv: Option<HyperV>,
    tpm: Option<Vtpm>,
    rtc: Option<CmosRtc>,
    // Only a freshly loaded, unstarted kernel can accept more boot arguments.
    cmdline_limit: Option<usize>,
    vcpus: Vec<VcpuState>,
    header: Header,
    startup: [Startup; HV_MAX_VCPUS_PER_VM],
    stop: Option<VcpuStep>,
    pm: PowerManagement,
    notify: Arc<Notify>,
    /// MSR accesses nobody models (read as 0, writes dropped).
    pub unhandled_msrs: u64,
}

/// The VirtIO-MMIO devices that a configuration and the host's storage ask for, in either machine.
struct VirtioDevices {
    vsock: VirtioMmio<VirtioVsockDevice>,
    console: Option<VirtioMmio<VirtioConsoleDevice>>,
    blk_root: Option<Blk>,
    blk_data: Option<Blk>,
    fs: Option<VirtioMmio<VirtioFsDevice>>,
    net: Option<VirtioMmio<VirtioNetDevice>>,
}

impl VirtioDevices {
    fn new(cfg: &LinuxVmConfig, devices: LinuxDevices, notify: &Arc<Notify>) -> Result<Self, VmmError> {
        let mut vsock = VirtioMmio::new(VirtioVsockDevice::new(VSOCK_GUEST_CID));
        for port in crate::virtio_vsock::VSOCK_ALLOWED_PORTS {
            vsock.device_mut().listen(port);
        }
        let disk = |backend: Box<dyn BlockBackend>, read_only, serial: &str| {
            let notify = notify.clone();
            AsyncBlkDevice::new(backend, read_only, serial, Arc::new(move || notify.notify()))
                .map(VirtioMmio::new).map_err(|_| VmmError::Config("cannot start block I/O worker"))
        };
        Ok(Self {
            vsock,
            console: cfg.enable_console.then(|| VirtioMmio::new(VirtioConsoleDevice::new())),
            blk_root: devices.root_disk.map(|d| disk(d, cfg.rootfs_read_only, "rootfs")).transpose()?,
            blk_data: devices.data_disk.map(|d| disk(d, false, "data")).transpose()?,
            fs: devices.fs.map(|fs| VirtioMmio::new(VirtioFsDevice::new(FS_TAG, fs))),
            net: cfg.enable_net.then(|| VirtioMmio::new(VirtioNetDevice::new(default_net_config(), cfg.net_policy))),
        })
    }
}

fn slot_bitmap(slots: &[DeviceSlot]) -> u32 {
    slots.iter().fold(0, |mask, &slot| mask | (1 << slot as u32))
}

fn guest_ram(layout: RamLayout, mut slot: impl FnMut(u64, u64) -> Result<Box<dyn RamBacking>, VmmError>) -> Result<GuestMemory, VmmError> {
    let mut mem = GuestMemory::new();
    for (gpa, len) in [(0, layout.low_end), (HIGH_RAM_START, layout.high_len)] {
        if len != 0 {
            let backing = slot(gpa, len)?;
            if backing.len() as u64 != len {
                return Err(VmmError::Layout("wrong RAM slot length"));
            }
            mem.add_slot(gpa, backing)?;
        }
    }
    Ok(mem)
}

impl LinuxMachine {
    pub fn new(backend: &mut dyn HypervisorBackend, cfg: &LinuxVmConfig, kernel: &[u8], initrd: Option<&[u8]>, devices: LinuxDevices) -> Result<Self, VmmError> {
        Self::new_with_notify(backend, cfg, kernel, initrd, devices, Arc::default())
    }

    pub fn new_with_notify(backend: &mut dyn HypervisorBackend, cfg: &LinuxVmConfig, kernel: &[u8], initrd: Option<&[u8]>, devices: LinuxDevices, notify: Arc<Notify>) -> Result<Self, VmmError> {
        let caps = backend.caps()?;
        if caps.abi_version != HV_ABI_VERSION {
            return Err(VmmError::Config("unsupported hypervisor ABI"));
        }
        if cfg.vcpu_count == 0 || cfg.vcpu_count as usize > HV_MAX_VCPUS_PER_VM {
            return Err(VmmError::Config("invalid vCPU count"));
        }
        if caps.max_vcpus < cfg.vcpu_count || caps.backend == 0 {
            return Err(VmmError::Config("the hypervisor cannot run this many vCPUs"));
        }
        let layout = RamLayout::for_ram_bytes(cfg.ram_bytes);
        let rwx = VM_MEM_READ | VM_MEM_WRITE | VM_MEM_EXEC;
        let mem = guest_ram(layout, |gpa, len| backend.map_ram(gpa, len, rwx))?;
        let slots = cfg.device_slots(devices.root_disk.is_some(), devices.data_disk.is_some(), devices.fs.is_some());
        let header = Header { backend: caps.backend, vcpus: cfg.vcpu_count, layout, slots: slot_bitmap(&slots), now_ns: 0 };
        let mut machine = Self::with_devices(header, cfg, devices, notify)?;
        machine.mem = mem;
        let mmio: Vec<(u64, u32)> = slots.iter().map(|s| (s.gpa(), s.gsi())).collect();
        let spec = LinuxBootSpec { kernel, initrd, cmdline: &cfg.cmdline, ram_bytes: cfg.ram_bytes, vcpu_count: cfg.vcpu_count, virtio_mmio: &mmio };
        let loaded = load_linux(&mut machine.mem, &spec)?;
        machine.cmdline_limit = Some(if kernel.starts_with(b"\x7fELF") {
            CMDLINE_MAX
        } else {
            // bzImage setup_header.cmdline_size, validated by load_linux.
            let size = kernel.get(0x238..0x23c).and_then(|b| b.try_into().ok())
                .ok_or(VmmError::BadKernel("missing command line size"))?;
            CMDLINE_MAX.min(u32::from_le_bytes(size) as usize)
        });
        for id in 0..cfg.vcpu_count {
            backend.create_vcpu(id)?;
            let bsp = id == 0;
            if bsp {
                backend.set_regs(id, &loaded.initial_regs)?;
                backend.set_sregs(id, &loaded.initial_sregs)?;
            }
            machine.vcpus.push(VcpuState {
                recheck: false,
                run: VcpuRunState::default(),
                power: if bsp { Power::Running } else { Power::WaitForSipi },
                ready_for_irq: false,
                apic_base: LAPIC_BASE | (1 << 11) | if bsp { APIC_BASE_BSP } else { 0 },
            });
        }
        Ok(machine)
    }

    fn with_devices(header: Header, cfg: &LinuxVmConfig, devices: LinuxDevices, notify: Arc<Notify>) -> Result<Self, VmmError> {
        let VirtioDevices { vsock, console, blk_root, blk_data, fs, net } = VirtioDevices::new(cfg, devices, &notify)?;
        Ok(Self {
            mem: GuestMemory::new(),
            irq: IrqChip::new(cfg.vcpu_count as usize),
            serial: Uart16550::new(),
            pci: PciHost::new(),
            vsock,
            console,
            blk_root,
            blk_data,
            fs,
            net,
            input: None,
            hyperv: None,
            tpm: None,
            rtc: None,
            cmdline_limit: None,
            vcpus: Vec::new(),
            header,
            startup: [Startup::default(); HV_MAX_VCPUS_PER_VM],
            stop: None,
            pm: PowerManagement::default(),
            notify,
            unhandled_msrs: 0,
        })
    }

    /// Restore a newly spawned clone with fresh host resources. Install a new UART
    /// sink with `machine.serial.set_tx_sink(...)` before starting the vCPUs.
    pub fn restore(backend: &mut dyn HypervisorBackend, state: &MachineState, devices: LinuxDevices) -> Result<Self, VmmError> {
        Self::restore_with_notify(backend, state, devices, Arc::default())
    }

    pub fn restore_with_notify(backend: &mut dyn HypervisorBackend, state: &MachineState, devices: LinuxDevices, notify: Arc<Notify>) -> Result<Self, VmmError> {
        Self::restore_with_inbox(backend, state, devices, InboxDevices::default(), notify)
    }

    /// The same for a machine that had inbox devices. `inbox` names the same ones again.
    pub fn restore_with_inbox(backend: &mut dyn HypervisorBackend, state: &MachineState, devices: LinuxDevices, inbox: InboxDevices, notify: Arc<Notify>) -> Result<Self, VmmError> {
        let (header, mut r) = state.reader()?;
        let caps = backend.caps()?;
        if caps.abi_version != HV_ABI_VERSION {
            return Err(SnapError::Version.into());
        }
        let cfg = LinuxVmConfig {
            vcpu_count: header.vcpus,
            enable_console: header.slots & (1 << DeviceSlot::Console as u32) != 0,
            ..LinuxVmConfig::default()
        };
        let slots = cfg.device_slots(devices.root_disk.is_some(), devices.data_disk.is_some(), devices.fs.is_some());
        if header.backend == 0 || header.backend != caps.backend || header.vcpus > caps.max_vcpus
            || header.slots & !(1 << INPUT_SLOT) != slot_bitmap(&slots) | inbox.slots() {
            return Err(SnapError::Layout.into());
        }
        let mut cpus = Vec::with_capacity(header.vcpus as usize);
        for _ in 0..header.vcpus {
            let cpu: SavedVcpu = r.read()?;
            let run = &cpu.state.run;
            if run.complete_pending != 0 || run.request_irq_window > 1 || run.ready_for_irq > 1
                || run.exit_reason > VcpuExitReason::InternalError as u32 {
                return Err(SnapError::Invalid.into());
            }
            cpus.push(cpu);
        }
        let mut machine = Self::with_devices(header, &cfg, devices, notify)?;
        machine.install(inbox, caps.phys_addr_bits.into())?;
        machine.startup.load(&mut r)?;
        machine.irq.load(&mut r)?;
        machine.stop = match r.read::<u8>()? {
            DeviceBus::RUNNING => None,
            DeviceBus::SHUTDOWN => Some(VcpuStep::Shutdown),
            DeviceBus::RESET => Some(VcpuStep::Reset),
            _ => return Err(SnapError::Invalid.into()),
        };
        machine.pm.load(&mut r)?;
        machine.unhandled_msrs.load(&mut r)?;
        machine.serial.load(&mut r)?;
        machine.pci.load(&mut r)?;
        machine.vsock.load(&mut r)?;
        if let Some(console) = &mut machine.console {
            console.load(&mut r)?;
        }
        for disk in [&mut machine.blk_root, &mut machine.blk_data].into_iter().flatten() {
            disk.load(&mut r)?;
        }
        if let Some(fs) = &mut machine.fs {
            fs.load(&mut r)?;
        }
        if header.slots & (1 << INPUT_SLOT) != 0 {
            machine.input = Some(r.read()?);
        }
        if let Some(hyperv) = &mut machine.hyperv {
            hyperv.load(&mut r)?;
        }
        if let Some(tpm) = &mut machine.tpm {
            tpm.load(&mut r)?;
        }
        if let Some(rtc) = &mut machine.rtc {
            rtc.load(&mut r)?;
        }
        r.finish()?;

        // The entire stream, including disk identity, has passed validation.
        machine.mem = guest_ram(header.layout, |gpa, len| backend.attach_ram(gpa, len))?;
        for (id, cpu) in cpus.into_iter().enumerate() {
            let id = id as u32;
            backend.create_vcpu(id)?;
            backend.set_regs(id, &cpu.regs)?;
            backend.set_sregs(id, &cpu.sregs)?;
            backend.set_xstate(id, &cpu.xstate)?;
            machine.vcpus.push(cpu.state);
        }
        machine.connect_inbox();
        Ok(machine)
    }

    fn install(&mut self, inbox: InboxDevices, phys_bits: u32) -> Result<(), VmmError> {
        self.header.slots |= inbox.slots();
        let wake = || {
            let notify = self.notify.clone();
            Arc::new(move || notify.notify())
        };
        if let Some((config, disk)) = inbox.disk {
            let nvme = NvmeController::new(config, disk, wake())
                .ok_or(VmmError::Config("the disk is not made of this many whole NVMe blocks"))?
                .map_err(|_| VmmError::Config("cannot start NVMe I/O worker"))?;
            self.pci.nvme = Some(Box::new(nvme));
        }
        self.pci.nic = inbox.network.map(|(mac, backend)| Box::new(E1000e::new(mac, backend, wake())));
        if let Some(tsc) = inbox.hyperv {
            let hyperv = HyperV::new(tsc, self.header.vcpus, phys_bits).ok_or(VmmError::Config("TSC too slow for a reference clock"))?;
            self.hyperv = Some(hyperv);
        }
        self.tpm = inbox.tpm.map(Vtpm::new);
        self.rtc = inbox.rtc.map(CmosRtc::new);
        Ok(())
    }

    /// Gives the devices that reach guest RAM on their own a view of it.
    fn connect_inbox(&mut self) {
        if let Some(nvme) = &mut self.pci.nvme {
            nvme.connect(&mut self.mem);
        }
        if let Some(nic) = &mut self.pci.nic {
            nic.connect(&mut self.mem);
        }
        if let Some(hyperv) = &mut self.hyperv {
            hyperv.connect(&mut self.mem);
        }
    }

    /// Adds devices before the first vCPU entry, and ACPI tables that list them.
    pub fn attach_inbox(&mut self, hv: &mut dyn HypervisorBackend, inbox: InboxDevices) -> Result<(), VmmError> {
        if self.cmdline_limit.is_none() || self.header.slots >> VIRTIO_MMIO_SLOTS != 0 {
            return Err(VmmError::Config("the machine has started or has its inbox devices"));
        }
        let phys_bits = u32::from(hv.caps()?.phys_addr_bits);
        self.install(inbox, phys_bits)?;
        self.connect_inbox();
        let high_ram_end = HIGH_RAM_START + self.header.layout.high_len;
        let tables = acpi::Machine {
            platform: acpi::Platform::X86 { vcpus: self.header.vcpus, rtc: self.rtc.is_some() },
            ecam: ECAM_BASE,
            pci_memory: vec![PCI_WINDOW, high_ram_end..1u64.checked_shl(phys_bits).unwrap_or(0)],
            tpm: self.tpm.is_some().then_some(TPM_BASE),
            hpet: None,
        }.tables(ACPI_RSDP_GPA);
        self.mem.write_bytes(ACPI_RSDP_GPA, &tables)?;
        Ok(())
    }

    /// Starts the guest's reference clock. Every way to run a vCPU comes through here first.
    fn resume_clock(&self) {
        if let Some(hyperv) = &self.hyperv {
            hyperv.resume();
        }
    }

    /// Guest time at which to start the host's monotonic clock.
    pub fn now_ns(&self) -> u64 {
        self.header.now_ns
    }

    /// Install before starting the vCPUs. GPU retirement wakes the same
    /// supervisor that serves block I/O completions on an SMP machine.
    pub fn attach_gpu(&mut self, hv: &mut dyn HypervisorBackend, venus: crate::venus::VenusBackend, mapper: Box<dyn ShmMapper>) -> Result<(), VmmError> {
        if self.pci.gpu.is_some() {
            return Err(VmmError::Config("GPU already attached"));
        }
        let notify = self.notify.clone();
        let gpu = VirtioGpu::new(Box::new(venus.with_wake(Arc::new(move || notify.notify()))), mapper);
        let bits = u32::from(hv.caps()?.phys_addr_bits);
        self.pci.gpu = Some(Box::new(VirtioGpuPci::new(gpu, &mut self.mem, self.header.layout, bits)?));
        Ok(())
    }

    /// Publish a new preferred mode and immediately route any unmasked MSI-X.
    pub fn set_display_mode(&mut self, width: u32, height: u32, refresh_hz: u32) -> bool {
        Bus::Local(self).set_display_mode(width, height, refresh_hz)
    }

    pub fn set_scanout_sink(&mut self, sink: Option<Arc<dyn ScanoutSink>>) -> Result<(), VmmError> {
        let gpu = self.pci.gpu.as_mut().ok_or(VmmError::Config("no GPU attached"))?;
        gpu.set_scanout_sink(sink);
        Ok(())
    }

    /// Install one input preset before the first vCPU entry. The boot loader
    /// has already placed the other device arguments and their terminating NUL.
    pub fn attach_input(&mut self, input: VirtioInputDevice) -> Result<(), VmmError> {
        if self.input.is_some() {
            return Err(VmmError::Config("input already attached"));
        }
        let limit = self.cmdline_limit.ok_or(VmmError::Config("boot command line is sealed"))?;
        let mut bytes = [0; CMDLINE_MAX + 1];
        self.mem.read_bytes(CMDLINE_GPA, &mut bytes[..=limit])?;
        let arg = format!(" virtio_mmio.device=4K@{INPUT_GPA:#x}:{INPUT_GSI}\0");
        let end = bytes[..=limit].iter().position(|&b| b == 0)
            .filter(|&n| n + arg.len() <= limit + 1)
            .ok_or(VmmError::Layout("input device exceeds kernel command line limit"))?;
        self.mem.write_bytes(CMDLINE_GPA + end as u64, arg.as_bytes())?;
        self.header.slots |= 1 << INPUT_SLOT;
        self.input = Some(input);
        Ok(())
    }

    pub fn input(&self) -> Option<&VirtioInputDevice> { self.input.as_ref() }

    /// Returns false if input is absent. Surplus events wait for a queue kick.
    pub fn inject_events(&mut self, events: &[VirtioInputEvent]) -> bool {
        let Some(input) = &mut self.input else { return false };
        input.inject_events(events);
        let raised = input.poll(&mut self.mem);
        self.signal(Slot::Input, raised);
        true
    }

    /// The device in `slot` (if the machine has one) and guest RAM, borrowed together.
    fn device_and_mem(&mut self, slot: Slot) -> (Option<&mut dyn MmioDevice>, &mut GuestMemory) {
        let dev: Option<&mut dyn MmioDevice> = match slot {
            Slot::Fixed(DeviceSlot::Vsock) => Some(&mut self.vsock),
            Slot::Fixed(DeviceSlot::Console) => self.console.as_mut().map(|d| d as &mut dyn MmioDevice),
            Slot::Fixed(DeviceSlot::BlkRoot) => self.blk_root.as_mut().map(|d| d as &mut dyn MmioDevice),
            Slot::Fixed(DeviceSlot::BlkData) => self.blk_data.as_mut().map(|d| d as &mut dyn MmioDevice),
            Slot::Fixed(DeviceSlot::Fs) => self.fs.as_mut().map(|d| d as &mut dyn MmioDevice),
            Slot::Fixed(DeviceSlot::Net) => self.net.as_mut().map(|d| d as &mut dyn MmioDevice),
            Slot::Input => self.input.as_mut().map(|d| d as &mut dyn MmioDevice),
        };
        (dev, &mut self.mem)
    }

    /// Lets every device place what the host queued for the guest (vsock data, console
    /// input, frames). Call it after feeding a device; the run loop calls it every turn.
    pub fn poll_devices(&mut self) {
        Bus::Local(self).poll_pci();
        for slot in Slot::all() {
            let (dev, mem) = self.device_and_mem(slot);
            if let Some(raised) = dev.map(|d| d.poll(mem)) {
                self.signal(slot, raised);
            }
        }
    }

    /// Updates a device's interrupt line after it may have raised it.
    fn signal(&mut self, slot: Slot, raised: bool) {
        let pending = self.device_and_mem(slot).0.is_some_and(|d| d.irq_pending());
        if raised {
            self.irq.pulse_irq(slot.gsi());
        }
        if !pending {
            self.irq.set_irq_line(slot.gsi(), false);
        }
    }

    /// Hands bytes to the UART's receive FIFO; returns how many it took.
    pub fn push_serial_input(&mut self, bytes: &[u8]) -> usize {
        let taken = self.serial.push_rx(bytes);
        self.irq.set_irq_line(COM1_GSI, self.serial.irq_level());
        taken
    }

    /// Transfer each vCPU once. Neither the VM backend nor a device lock follows it
    /// into guest mode. A single event loop services timers and host-side queues.
    pub fn into_smp(self, backend: &mut dyn HypervisorBackend) -> Result<(Arc<DeviceBus>, Vec<LinuxVcpu>), VmmError> {
        let mut handles = Vec::with_capacity(self.vcpus.len());
        for v in 0..self.header.vcpus {
            handles.push(backend.take_vcpu(v)?);
        }
        self.resume_clock();
        let mut mem = self.mem;
        let bus = Arc::new(DeviceBus {
            header: self.header,
            stopped: AtomicU8::new(match self.stop {
                Some(VcpuStep::Reset) => DeviceBus::RESET,
                Some(_) => DeviceBus::SHUTDOWN,
                None => DeviceBus::RUNNING,
            }),
            irq: Mutex::new(Controllers { chip: self.irq, startup: self.startup }),
            serial: Mutex::new(self.serial),
            pci: Mutex::new(self.pci),
            pm: Mutex::new(self.pm),
            vsock: Port::new(self.vsock, &mut mem),
            console: self.console.map(|d| Port::new(d, &mut mem)),
            blk_root: self.blk_root.map(|d| Port::new(d, &mut mem)),
            blk_data: self.blk_data.map(|d| Port::new(d, &mut mem)),
            fs: self.fs.map(|d| Port::new(d, &mut mem)),
            net: self.net.map(|d| Port::new(d, &mut mem)),
            input: self.input.map(|d| MmioPort::new(d, &mut mem)),
            hyperv: self.hyperv,
            tpm: self.tpm.map(Mutex::new),
            rtc: self.rtc.map(Mutex::new),
            wake: handles.iter().map(|h| Wake {
                state: AtomicU8::new(Wake::PENDING),
                thread: OnceLock::new(),
                kick: h.kicker(),
            }).collect(),
            notify: self.notify,
            unhandled_msrs: AtomicU64::new(self.unhandled_msrs),
        });
        let cpus = self.vcpus.into_iter().zip(handles).enumerate()
            .map(|(id, (state, handle))| LinuxVcpu { id, state, handle, bus: bus.clone() }).collect();
        Ok((bus, cpus))
    }

    /// The original sequential interface uses the same exit handlers as the SMP path.
    pub fn run_vcpu_once(&mut self, backend: &mut dyn HypervisorBackend, vcpu: u32, now_ns: u64) -> Result<VcpuStep, VmmError> {
        let v = vcpu as usize;
        let mut state = *self.vcpus.get(v).ok_or(VmmError::Config("no such vCPU"))?;
        if let Some(step) = self.stop {
            return Ok(step);
        }
        self.cmdline_limit = None;
        self.resume_clock();
        self.irq.tick(now_ns);
        self.poll_devices();
        let mut entry = Entry::Local(backend, vcpu);
        let step = state.step(v, &mut Bus::Local(self), &mut entry, || now_ns, true)?;
        self.vcpus[v] = state;
        if matches!(step, VcpuStep::Shutdown | VcpuStep::Reset) {
            self.stop = Some(step);
        }
        Ok(step)
    }
}

#[derive(Default)]
struct PowerManagement {
    status: u16,
    enable: u16,
    control: u16,
}

/// A transport and its own address map over the shared RAM. Device locks are
/// independent. When both are needed, acquire the device before the IRQ chip.
pub struct MmioPort<D: MmioDevice> {
    pub dev: D,
    pub mem: GuestMemory,
}

pub type Port<D> = MmioPort<VirtioMmio<D>>;

impl<D: MmioDevice> MmioPort<D> {
    fn new(dev: D, mem: &mut GuestMemory) -> Mutex<Self> {
        Mutex::new(Self { dev, mem: mem.shared_view() })
    }
}

#[repr(align(64))]
struct Wake {
    state: AtomicU8,
    thread: OnceLock<std::thread::Thread>,
    kick: Box<dyn Fn() + Send + Sync>,
}

impl Wake {
    const PENDING: u8 = 0;
    const RUNNING: u8 = 1;
    const PARKED: u8 = 2;

    fn signal(&self) {
        // A parked processor needs only an unpark. A PAL kick there would
        // force an extra Interrupted exit on the next entry.
        match self.state.swap(Self::PENDING, Ordering::AcqRel) {
            Self::RUNNING => (self.kick)(),
            Self::PARKED => self.thread.get().unwrap().unpark(),
            _ => {}
        }
    }
}

/// Only the last INIT and the first subsequent SIPI matter. A guest cannot grow
/// an unbounded queue by sending IPIs faster than an AP can be scheduled.
#[derive(Clone, Copy, Default)]
struct Startup {
    init: bool,
    page: Option<u8>,
}

impl Startup {
    fn accept(&mut self, mode: u8, vector: u8) {
        match mode {
            5 => *self = Self { init: true, page: None },
            6 if self.page.is_none() => self.page = Some(vector),
            _ => {}
        }
    }
}

struct Controllers {
    chip: IrqChip,
    startup: [Startup; HV_MAX_VCPUS_PER_VM],
}

pub struct DeviceBus {
    header: Header,
    stopped: AtomicU8,
    irq: Mutex<Controllers>,
    serial: Mutex<Uart16550>,
    pci: Mutex<PciHost>,
    pm: Mutex<PowerManagement>,
    vsock: Mutex<Port<VirtioVsockDevice>>,
    console: Option<Mutex<Port<VirtioConsoleDevice>>>,
    blk_root: Option<Mutex<Port<AsyncBlkDevice>>>,
    blk_data: Option<Mutex<Port<AsyncBlkDevice>>>,
    fs: Option<Mutex<Port<VirtioFsDevice>>>,
    net: Option<Mutex<Port<VirtioNetDevice>>>,
    input: Option<Mutex<MmioPort<VirtioInputDevice>>>,
    hyperv: Option<HyperV>,
    tpm: Option<Mutex<Vtpm>>,
    rtc: Option<Mutex<CmosRtc>>,
    wake: Vec<Wake>,
    notify: Arc<Notify>,
    pub unhandled_msrs: AtomicU64,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl DeviceBus {
    const RUNNING: u8 = 0;
    const SHUTDOWN: u8 = 1;
    const RESET: u8 = 2;
    const QUIESCED: u8 = 3;

    pub fn notifier(&self) -> &Arc<Notify> {
        &self.notify
    }

    pub fn vsock(&self) -> std::sync::MutexGuard<'_, Port<VirtioVsockDevice>> {
        lock(&self.vsock)
    }

    /// The supervisor can resize a running display after the move to SMP.
    pub fn set_display_mode(&self, width: u32, height: u32, refresh_hz: u32) -> bool {
        Bus::Shared(self).set_display_mode(width, height, refresh_hz)
    }

    /// Queue a batch without waiting on vCPU or DMA access. If the input
    /// port is busy, return false so the caller can retain the batch.
    pub fn inject_events(&self, events: &[VirtioInputEvent]) -> bool {
        let Some(port) = &self.input else { return false };
        let Ok(mut input) = port.try_lock() else { return false };
        input.dev.inject_events(events);
        drop(input);
        self.notify.notify();
        true
    }

    /// Stop wakes both parked and running vCPUs, including those between a
    /// stop check and guest entry.
    pub fn stop(&self) {
        self.request_stop(Self::SHUTDOWN);
    }

    /// Stop the owner threads for a snapshot without powering off the guest.
    pub fn quiesce(&self) {
        self.request_stop(Self::QUIESCED);
    }

    pub fn quiesced(&self) -> bool {
        self.stopped.load(Ordering::Acquire) == Self::QUIESCED
    }

    fn request_stop(&self, reason: u8) {
        if self.stopped.compare_exchange(Self::RUNNING, reason, Ordering::AcqRel, Ordering::Acquire).is_err() {
            return;
        }
        for wake in &self.wake {
            wake.signal();
        }
        self.notify.notify();
    }

    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire) != Self::RUNNING
    }

    /// Save a quiescent machine after joining the vCPU and device threads. The
    /// caller freezes its backend only after this succeeds and drops the handles.
    pub fn save_state(&self, cpus: &mut [LinuxVcpu], now_ns: u64) -> Result<MachineState, VmmError> {
        if self.net.is_some() || self.header.slots & (1 << DeviceSlot::Net as u32) != 0 {
            return Err(SnapError::Invalid.into());
        }
        if cpus.len() != self.wake.len() || cpus.iter().enumerate().any(|(id, cpu)| {
            cpu.id != id || !std::ptr::eq(self, &*cpu.bus)
        }) {
            return Err(SnapError::Layout.into());
        }
        for cpu in &mut *cpus {
            cpu.state.drain(&mut *cpu.handle)?;
        }
        lock(&self.pci).settle();
        let header = Header { now_ns, ..self.header };
        let mut out = header.begin()?;
        for cpu in cpus {
            SavedVcpu {
                state: cpu.state,
                regs: cpu.handle.get_regs()?,
                sregs: cpu.handle.get_sregs()?,
                xstate: cpu.handle.get_xstate()?,
            }.save(&mut out)?;
        }
        {
            let controllers = lock(&self.irq);
            controllers.startup.save(&mut out)?;
            controllers.chip.save(&mut out)?;
        }
        let stop = self.stopped.load(Ordering::Acquire);
        (if stop == Self::QUIESCED { Self::RUNNING } else { stop }).save(&mut out)?;
        lock(&self.pm).save(&mut out)?;
        self.unhandled_msrs.load(Ordering::Relaxed).save(&mut out)?;
        lock(&self.serial).save(&mut out)?;
        lock(&self.pci).save(&mut out)?;
        lock(&self.vsock).dev.save(&mut out)?;
        if let Some(console) = &self.console {
            lock(console).dev.save(&mut out)?;
        }
        for disk in [&self.blk_root, &self.blk_data].into_iter().flatten() {
            lock(disk).dev.save(&mut out)?;
        }
        if let Some(fs) = &self.fs {
            lock(fs).dev.save(&mut out)?;
        }
        if let Some(input) = &self.input {
            lock(input).dev.save(&mut out)?;
        }
        if let Some(hyperv) = &self.hyperv {
            hyperv.save(&mut out)?;
        }
        if let Some(tpm) = &self.tpm {
            lock(tpm).save(&mut out)?;
        }
        if let Some(rtc) = &self.rtc {
            lock(rtc).save(&mut out)?;
        }
        Ok(header.finish(out)?)
    }

    /// The supervisor calls this after joining all guest and device threads.
    pub fn join_io(&self) {
        for disk in [&self.blk_root, &self.blk_data].into_iter().flatten() {
            lock(disk).dev.device_mut().shutdown();
        }
        lock(&self.pci).stop();
    }

    /// Plugs or pulls the inbox network controller's cable. After a restore, a short pull
    /// makes the guest renew its address and drop connections the host no longer knows.
    pub fn set_network_link(&self, up: bool) {
        Bus::Shared(self).pci(|pci| {
            if let Some(nic) = &mut pci.nic {
                nic.set_link(up);
            }
        });
    }

    /// Route an interrupt under the controller lock. Never call into the PAL
    /// while holding it. Coalesce pending notifications until the target drains them.
    fn route<R>(&self, update: impl FnOnce(&mut IrqChip) -> R) -> R {
        let mut controllers = lock(&self.irq);
        let Controllers { chip: irq, startup } = &mut *controllers;
        let result = update(irq);
        let mut targets = 0u32;
        for (v, lapic) in irq.lapics.iter().enumerate() {
            if lapic.nmi_pending || lapic.next_pending_irq().is_some() {
                targets |= 1 << v;
            }
        }
        for (v, mode, page) in irq.startup.drain(..) {
            if v != 0 {
                startup[v].accept(mode, page);
                targets |= 1 << v;
            }
        }
        drop(controllers);
        while targets != 0 {
            self.wake[targets.trailing_zeros() as usize].signal();
            targets &= targets - 1;
        }
        result
    }

    fn device<R>(&self, slot: Slot, access: impl FnOnce(&mut dyn MmioDevice, &mut GuestMemory) -> R) -> Option<R> {
        fn visit<D: MmioDevice, R>(port: &Mutex<MmioPort<D>>, access: impl FnOnce(&mut dyn MmioDevice, &mut GuestMemory) -> R) -> R {
            let mut port = lock(port);
            let MmioPort { dev, mem } = &mut *port;
            access(dev, mem)
        }
        Some(match slot {
            Slot::Fixed(DeviceSlot::Vsock) => visit(&self.vsock, access),
            Slot::Fixed(DeviceSlot::Console) => visit(self.console.as_ref()?, access),
            Slot::Fixed(DeviceSlot::BlkRoot) => visit(self.blk_root.as_ref()?, access),
            Slot::Fixed(DeviceSlot::BlkData) => visit(self.blk_data.as_ref()?, access),
            Slot::Fixed(DeviceSlot::Fs) => visit(self.fs.as_ref()?, access),
            Slot::Fixed(DeviceSlot::Net) => visit(self.net.as_ref()?, access),
            Slot::Input => visit(self.input.as_ref()?, access),
        })
    }

    fn signal(&self, slot: Slot, raised: bool, pending: bool) {
        if raised {
            self.route(|irq| irq.pulse_irq(slot.gsi()));
        }
        if !pending {
            lock(&self.irq).chip.set_irq_line(slot.gsi(), false);
        }
    }

    /// Returns true if there may be new guest data for the vsock bridge.
    pub fn poll_devices(&self) -> bool {
        Bus::Shared(self).poll_pci();
        let mut vsock_work = false;
        for slot in Slot::all() {
            self.device(slot, |d, mem| {
                if d.poll(mem) {
                    vsock_work |= slot == Slot::Fixed(DeviceSlot::Vsock);
                    self.route(|irq| irq.pulse_irq(slot.gsi()));
                }
            });
        }
        vsock_work
    }

    pub fn take_console(&self) -> Vec<u8> {
        let mut out = lock(&self.serial).take_tx();
        if let Some(port) = &self.console {
            out.extend(lock(port).dev.device_mut().take_output());
        }
        out
    }

    pub fn push_serial_input(&self, bytes: &[u8]) -> usize {
        Bus::Shared(self).uart(|uart| uart.push_rx(bytes))
    }

    /// Called by the event loop on timer expiry or a device notification.
    pub fn tick(&self, now_ns: u64) -> Option<u64> {
        self.route(|irq| {
            irq.tick(now_ns);
            irq.next_deadline()
        })
    }
}

pub struct LinuxVcpu {
    pub id: usize,
    state: VcpuState,
    handle: Box<dyn VcpuHandle>,
    bus: Arc<DeviceBus>,
}

impl LinuxVcpu {
    /// Step on the owning thread. Sample the guest clock after the potentially
    /// long guest entry, so newly programmed timers start at the actual exit.
    pub fn run_once(&mut self, now_ns: impl FnOnce() -> u64) -> Result<VcpuStep, VmmError> {
        let wake = &self.bus.wake[self.id];
        wake.thread.get_or_init(std::thread::current);
        let pending = wake.state.swap(Wake::RUNNING, Ordering::AcqRel) == Wake::PENDING;
        match self.bus.stopped.load(Ordering::Acquire) {
            DeviceBus::RUNNING => {}
            DeviceBus::RESET => return Ok(VcpuStep::Reset),
            _ => return Ok(VcpuStep::Shutdown),
        }
        let step = self.state.step(self.id, &mut Bus::Shared(&self.bus), &mut Entry::Owned(&mut *self.handle), now_ns, pending)?;
        if matches!(step, VcpuStep::Shutdown | VcpuStep::Reset) {
            let reason = if step == VcpuStep::Reset { DeviceBus::RESET } else { DeviceBus::SHUTDOWN };
            self.bus.request_stop(reason);
            // An actual guest power-off racing the freeze still invalidates it.
            let _ = self.bus.stopped.compare_exchange(DeviceBus::QUIESCED, reason, Ordering::AcqRel, Ordering::Acquire);
        }
        if matches!(step, VcpuStep::Halted { .. } | VcpuStep::WaitingForSipi) {
            // Do not overwrite an interrupt or stop that raced the halt.
            let _ = wake.state.compare_exchange(Wake::RUNNING, Wake::PARKED, Ordering::AcqRel, Ordering::Acquire);
        }
        Ok(step)
    }

    /// The general registers as the last exit left them: what a guest that died shows of its
    /// end.
    pub fn regs(&mut self) -> Result<VcpuRegs, VmmError> {
        self.handle.get_regs()
    }

    /// The event loop handles deadlines. A signal arriving before park leaves
    /// a token, and the flag also survives an unrelated consumer of that token.
    pub fn wait(&self) {
        while self.bus.wake[self.id].state.load(Ordering::Acquire) == Wake::PARKED {
            std::thread::park();
        }
    }
}

enum Entry<'a> {
    Local(&'a mut dyn HypervisorBackend, u32),
    Owned(&'a mut dyn VcpuHandle),
}

impl Entry<'_> {
    fn start(&mut self, vector: u8, apic_base: u64) -> Result<(), VmmError> {
        let regs = VcpuRegs { rflags: 0x2, ..VcpuRegs::default() };
        let sregs = real_mode_sregs(vector, apic_base);
        match self {
            Self::Local(hv, id) => {
                hv.set_regs(*id, &regs)?;
                hv.set_sregs(*id, &sregs)
            }
            Self::Owned(h) => {
                h.set_regs(&regs)?;
                h.set_sregs(&sregs)
            }
        }
    }

    fn inject(&mut self, irq: &IrqInject) -> Result<(), VmmError> {
        match self {
            Self::Local(hv, id) => hv.inject_irq(*id, irq),
            Self::Owned(h) => h.inject_irq(irq),
        }
    }

    fn run(&mut self, run: &mut VcpuRunState) -> Result<(), VmmError> {
        match self {
            Self::Local(hv, id) => hv.run(*id, run),
            Self::Owned(h) => h.run(run),
        }
    }
}

/// The two ownership modes share all exit decoding and device semantics.
enum Bus<'a> {
    Local(&'a mut LinuxMachine),
    Shared(&'a DeviceBus),
}

/// PCI messages bypass the IOAPIC. The virtual MSI aperture carries an
/// eight-bit destination and permits fixed, lowest priority and NMI only.
fn deliver_msi(irq: &mut IrqChip, m: ApicMessage) {
    let mut lowest = None;
    for (index, lapic) in irq.lapics.iter_mut().enumerate() {
        let matches = if m.logical {
            let ldr = lapic.read(LAPIC_LDR, 0);
            if lapic.x2apic() { ldr >> 16 == 0 && ldr & m.dest != 0 } else { (ldr >> 24) & m.dest != 0 }
        } else {
            m.dest == 0xff || m.dest == lapic.id()
        };
        if matches {
            match m.mode {
                0 => lapic.accept(m.vector, m.level),
                1 => {
                    let candidate = (lapic.read(LAPIC_PPR, 0), index);
                    if lowest.is_none_or(|old| candidate < old) {
                        lowest = Some(candidate);
                    }
                }
                4 => lapic.nmi_pending = true,
                _ => {}
            }
        }
    }
    if let Some((_, index)) = lowest {
        irq.lapics[index].accept(m.vector, m.level);
    }
}

impl Bus<'_> {
    fn irq<R>(&mut self, f: impl FnOnce(&mut IrqChip) -> R) -> R {
        match self {
            Self::Local(m) => f(&mut m.irq),
            Self::Shared(b) => f(&mut lock(&b.irq).chip),
        }
    }

    fn incoming(&mut self, v: usize) -> (Startup, bool, Option<u8>) {
        match self {
            Self::Local(m) => {
                let mut startup = std::mem::take(&mut m.startup[v]);
                m.irq.startup.retain(|&(target, mode, page)| {
                    if target == v && v != 0 {
                        startup.accept(mode, page);
                    }
                    target != 0 && target != v
                });
                (startup, m.irq.lapics[v].nmi_pending, m.irq.next_pending_irq(v))
            }
            Self::Shared(b) => {
                let mut irq = lock(&b.irq);
                (std::mem::take(&mut irq.startup[v]), irq.chip.lapics[v].nmi_pending, irq.chip.next_pending_irq(v))
            }
        }
    }

    fn route<R>(&mut self, f: impl FnOnce(&mut IrqChip) -> R) -> R {
        match self {
            Self::Local(m) => f(&mut m.irq),
            Self::Shared(b) => b.route(f),
        }
    }

    fn uart<R>(&mut self, f: impl FnOnce(&mut Uart16550) -> R) -> R {
        match self {
            Self::Local(m) => {
                let r = f(&mut m.serial);
                m.irq.set_irq_line(COM1_GSI, m.serial.irq_level());
                r
            }
            Self::Shared(b) => {
                let mut uart = lock(&b.serial);
                let r = f(&mut uart);
                b.route(|irq| irq.set_irq_line(COM1_GSI, uart.irq_level()));
                r
            }
        }
    }

    fn pci<R>(&mut self, f: impl FnOnce(&mut PciHost) -> R) -> R {
        let access = |pci: &mut PciHost| {
            let value = f(pci);
            (value, pci.take_msix())
        };
        let (value, messages) = match self {
            Self::Local(m) => access(&mut m.pci),
            Self::Shared(b) => access(&mut lock(&b.pci)),
        };
        // Release the device lock before acquiring the interrupt controller.
        for message in messages {
            self.route(|irq| deliver_msi(irq, message));
        }
        value
    }

    fn hyperv(&self) -> Option<&HyperV> {
        match self {
            Self::Local(m) => m.hyperv.as_ref(),
            Self::Shared(b) => b.hyperv.as_ref(),
        }
    }

    /// The device behind `f`, if the machine has it.
    fn tpm<R>(&mut self, f: impl FnOnce(&mut Vtpm) -> R) -> Option<R> {
        match self {
            Self::Local(m) => m.tpm.as_mut().map(f),
            Self::Shared(b) => b.tpm.as_ref().map(|tpm| f(&mut lock(tpm))),
        }
    }

    fn rtc<R>(&mut self, f: impl FnOnce(&mut CmosRtc) -> R) -> Option<R> {
        match self {
            Self::Local(m) => m.rtc.as_mut().map(f),
            Self::Shared(b) => b.rtc.as_ref().map(|rtc| f(&mut lock(rtc))),
        }
    }

    fn set_display_mode(&mut self, width: u32, height: u32, refresh_hz: u32) -> bool {
        self.pci(|pci| pci.gpu.as_mut().is_some_and(|gpu| gpu.set_display_mode(width, height, refresh_hz)))
    }

    fn poll_pci(&mut self) {
        self.pci(PciHost::poll);
    }

    fn pm<R>(&mut self, f: impl FnOnce(&mut PowerManagement) -> R) -> R {
        match self {
            Self::Local(m) => f(&mut m.pm),
            Self::Shared(b) => f(&mut lock(&b.pm)),
        }
    }

    fn notify(&self) {
        if let Self::Shared(b) = self {
            b.notify.notify();
        }
    }

    fn unhandled_msr(&mut self) {
        match self {
            Self::Local(m) => m.unhandled_msrs = m.unhandled_msrs.wrapping_add(1),
            Self::Shared(b) => { b.unhandled_msrs.fetch_add(1, Ordering::Relaxed); }
        }
    }

    fn pio_read(&mut self, port: u16, size: u8, now_ns: u64) -> u32 {
        let mask = if size >= 4 { u32::MAX } else { (1u32 << (8 * u32::from(size))) - 1 };
        let value = match port {
            p if (COM1_BASE..COM1_BASE + 8).contains(&p) => self.uart(|u| u32::from(u.read(p - COM1_BASE))),
            p if IrqChip::handles_port(p) => self.irq(|irq| irq.pio_read(p, size, now_ns)),
            p if PciHost::handles_port(p) => self.pci(|pci| pci.pio_read(p, size)),
            p if p == PM1A_EVT_PORT => self.pm(|pm| u32::from(pm.status) | (u32::from(pm.enable) << 16)),
            p if p == PM1A_EVT_PORT + 2 => self.pm(|pm| u32::from(pm.enable)),
            p if p == PM1A_CNT_PORT => self.pm(|pm| u32::from(pm.control) | PM1_SCI_EN),
            p if CmosRtc::handles_port(p) => self.rtc(|rtc| rtc.read(p).into()).unwrap_or(u32::MAX),
            _ => u32::MAX,
        };
        value & mask
    }

    fn pio_write(&mut self, port: u16, size: u8, value: u32, now_ns: u64) -> VcpuStep {
        match port {
            p if (COM1_BASE..COM1_BASE + 8).contains(&p) => {
                self.uart(|u| u.write(p - COM1_BASE, value as u8));
                self.notify();
            }
            p if IrqChip::handles_port(p) => {
                self.irq(|irq| irq.pio_write(p, value, now_ns));
                self.notify();
            }
            p if PciHost::handles_port(p) => self.pci(|pci| pci.pio_write(p, size, value)),
            p if p == PM1A_EVT_PORT => self.pm(|pm| {
                pm.status &= !(value as u16);
                if size >= 4 {
                    pm.enable = (value >> 16) as u16;
                }
            }),
            p if p == PM1A_EVT_PORT + 2 => self.pm(|pm| pm.enable = value as u16),
            p if p == PM1A_CNT_PORT => {
                self.pm(|pm| pm.control = (value & !PM1_SLP_EN) as u16);
                if value & PM1_SLP_EN != 0 {
                    return VcpuStep::Shutdown;
                }
            }
            p if p == RESET_PORT && value & 0x04 != 0 => return VcpuStep::Reset,
            0x64 if value as u8 == 0xFE => return VcpuStep::Reset,
            p if CmosRtc::handles_port(p) => {
                self.rtc(|rtc| rtc.write(p, value as u8));
            }
            _ => {}
        }
        VcpuStep::Continue
    }

    fn mmio_read(&mut self, vcpu: usize, gpa: u64, size: u8, now_ns: u64) -> u64 {
        let ones = if size >= 8 { u64::MAX } else { (1u64 << (8 * u32::from(size))) - 1 };
        let value = if (LAPIC_BASE..LAPIC_BASE + 0x1000).contains(&gpa) {
            self.irq(|irq| u64::from(irq.lapic_read(vcpu, gpa - LAPIC_BASE, now_ns)))
        } else if (IOAPIC_BASE..IOAPIC_BASE + 0x1000).contains(&gpa) {
            self.irq(|irq| u64::from(irq.ioapic_read(gpa - IOAPIC_BASE)))
        } else if (ECAM_BASE..ECAM_BASE + ECAM_SIZE).contains(&gpa) {
            self.pci(|pci| pci.ecam_read(gpa - ECAM_BASE, size))
        } else if let Some((slot, offset)) = Slot::at(gpa) {
            match self {
                Self::Local(m) => m.device_and_mem(slot).0.map(|d| d.mmio_read(offset, size)),
                Self::Shared(b) => b.device(slot, |d, _| d.mmio_read(offset, size)),
            }.unwrap_or(u64::MAX)
        } else if (TPM_BASE..TPM_BASE + TPM_SIZE).contains(&gpa) {
            self.tpm(|tpm| tpm.mmio_read(gpa - TPM_BASE, size)).unwrap_or(u64::MAX)
        } else {
            self.pci(|pci| pci.mmio_read(gpa, size))
        };
        value & ones
    }

    fn mmio_write(&mut self, vcpu: usize, gpa: u64, size: u8, value: u64, now_ns: u64) {
        if (LAPIC_BASE..LAPIC_BASE + 0x1000).contains(&gpa) {
            self.route(|irq| irq.lapic_write(vcpu, gpa - LAPIC_BASE, value as u32, now_ns));
            self.timer_changed(gpa - LAPIC_BASE);
        } else if (IOAPIC_BASE..IOAPIC_BASE + 0x1000).contains(&gpa) {
            self.route(|irq| irq.ioapic_write(gpa - IOAPIC_BASE, value as u32));
        } else if (ECAM_BASE..ECAM_BASE + ECAM_SIZE).contains(&gpa) {
            self.pci(|pci| pci.ecam_write(gpa - ECAM_BASE, size, value));
        } else if let Some((slot, offset)) = Slot::at(gpa) {
            match self {
                Self::Local(m) => {
                    let (dev, mem) = m.device_and_mem(slot);
                    if let Some(dev) = dev {
                        let raised = dev.mmio_write(offset, size, value, mem);
                        m.signal(slot, raised);
                    }
                }
                Self::Shared(b) => {
                    // Queue service can copy a large payload. The event thread
                    // owns block submissions, completions and file requests.
                    if offset == reg::QUEUE_NOTIFY && size == 4 && matches!(slot, Slot::Fixed(DeviceSlot::BlkRoot | DeviceSlot::BlkData | DeviceSlot::Fs)) {
                        b.notify.notify();
                        return;
                    }
                    b.device(slot, |d, mem| {
                        let raised = d.mmio_write(offset, size, value, mem);
                        b.signal(slot, raised, d.irq_pending());
                    });
                    if matches!(slot, Slot::Fixed(DeviceSlot::Vsock | DeviceSlot::Console)) && offset == reg::QUEUE_NOTIFY {
                        self.notify();
                    }
                }
            }
        } else if (TPM_BASE..TPM_BASE + TPM_SIZE).contains(&gpa) {
            self.tpm(|tpm| tpm.mmio_write(gpa - TPM_BASE, size, value));
        } else {
            self.pci(|pci| pci.mmio_write(gpa, size, value));
        }
    }

    fn timer_changed(&self, offset: u64) {
        use crate::irqchip::{LAPIC_LVT_TIMER, LAPIC_TIMER_DCR, LAPIC_TIMER_ICR};
        if matches!(offset & 0xFF0, LAPIC_LVT_TIMER | LAPIC_TIMER_DCR | LAPIC_TIMER_ICR) {
            self.notify();
        }
    }

    fn msr_read(&mut self, vcpu: usize, msr: u32, now_ns: u64, apic_base: u64) -> u64 {
        if msr == MSR_APIC_BASE {
            return apic_base;
        }
        if let Some(hyperv) = self.hyperv() {
            if let Some(register) = apic_register(msr) {
                return self.irq(|irq| irq.synthetic_read(vcpu, register, now_ns));
            }
            if let Some(value) = hyperv.msr_read(vcpu, msr) {
                return value;
            }
        }
        self.irq(|irq| irq.x2apic_msr_read(vcpu, msr, now_ns)).unwrap_or_else(|| {
            self.unhandled_msr();
            0
        })
    }

    fn msr_write(&mut self, vcpu: usize, msr: u32, value: u64, now_ns: u64, apic_base: &mut u64) {
        if msr == MSR_APIC_BASE {
            *apic_base = LAPIC_BASE | (value & ((1 << 11) | APIC_BASE_X2APIC)) | (*apic_base & APIC_BASE_BSP);
            self.irq(|irq| irq.lapics[vcpu].set_x2apic(value & APIC_BASE_X2APIC != 0));
        } else if self.route(|irq| irq.x2apic_msr_write(vcpu, msr, value, now_ns)) {
            self.timer_changed(u64::from(msr & 0xFF) << 4);
        } else if let Some(register) = apic_register(msr).filter(|_| self.hyperv().is_some()) {
            self.route(|irq| irq.synthetic_write(vcpu, register, value, now_ns));
        } else if !self.hyperv().is_some_and(|hyperv| hyperv.msr_write(vcpu, msr, value)) {
            self.unhandled_msr();
        }
    }

    /// The hypervisor's CPUID answer, patched: the hypervisor leaves, this vCPU's APIC id, the
    /// vCPU count, x2APIC on; TSC-deadline and MONITOR off (not modelled).
    fn cpuid(&self, vcpu: usize, leaf: u32, data: &mut u64, data_hi: &mut u64) {
        let count = match self {
            Self::Local(m) => m.header.vcpus,
            Self::Shared(b) => b.wake.len() as u32,
        };
        let (mut eax, mut ebx) = (*data as u32, (*data >> 32) as u32);
        let (mut ecx, mut edx) = (*data_hi as u32, (*data_hi >> 32) as u32);
        let sig = |i: usize| u32::from_le_bytes([HV_SIGNATURE[i], HV_SIGNATURE[i + 1], HV_SIGNATURE[i + 2], HV_SIGNATURE[i + 3]]);
        match leaf {
            1 => {
                ebx = (ebx & 0xFFFF) | ((count & 0xFF) << 16) | ((vcpu as u32) << 24);
                ecx = (ecx | (1 << 31) | (1 << 21)) & !((1 << 24) | (1 << 3));
                edx |= 1 << 9;
            }
            0xB | 0x1F => edx = vcpu as u32,
            0x4000_0000..=0x4000_00FF => {
                [eax, ebx, ecx, edx] = match self.hyperv() {
                    Some(hyperv) => hyperv.cpuid(leaf).unwrap_or_default(),
                    None if leaf == 0x4000_0000 => [0x4000_0001, sig(0), sig(4), sig(8)],
                    None => [0; 4],
                };
            }
            _ => {}
        }
        *data = u64::from(eax) | (u64::from(ebx) << 32);
        *data_hi = u64::from(ecx) | (u64::from(edx) << 32);
    }
}

impl VcpuState {
    fn drain(&mut self, handle: &mut dyn VcpuHandle) -> Result<(), VmmError> {
        if self.run.complete_pending != 0 {
            // Both backends complete the previous exit before testing the kick
            // and before executing another guest instruction.
            handle.kicker()();
            handle.run(&mut self.run)?;
            if self.run.exit_reason != VcpuExitReason::Interrupted as u32 || self.run.complete_pending != 0 {
                return Err(SnapError::Busy.into());
            }
            self.ready_for_irq = self.run.ready_for_irq != 0;
        }
        Ok(())
    }

    /// Consume only this processor's startup messages. INIT supersedes a
    /// previous SIPI and the first SIPI while waiting selects the start page.
    fn prepare(&mut self, v: usize, bus: &mut Bus<'_>, entry: &mut Entry<'_>) -> Result<(), VmmError> {
        let (startup, nmi, vector) = bus.incoming(v);
        if startup.init {
            self.power = Power::WaitForSipi;
        }
        if self.power == Power::WaitForSipi {
            let Some(page) = startup.page else { return Ok(()) };
            entry.start(page, self.apic_base)?;
            self.power = Power::Running;
            self.ready_for_irq = false;
            self.run = VcpuRunState::default();
        }
        self.recheck = false;
        let event = if nmi {
            IrqInject { vector: 2, kind: IRQ_KIND_NMI, ..IrqInject::default() }
        } else if let Some(vector) = vector {
            IrqInject { vector, kind: IRQ_KIND_INTR, ..IrqInject::default() }
        } else {
            return Ok(());
        };
        self.power = Power::Running;
        self.recheck = true;
        if !nmi && !self.ready_for_irq {
            self.run.request_irq_window = 1;
            return Ok(());
        }
        // A full kernel inbox leaves the event pending. Re-enter to drain it
        // and retry on the next exit, without acknowledging an undelivered IRQ.
        match entry.inject(&event) {
            Ok(()) if nmi => bus.irq(|irq| irq.lapics[v].nmi_pending = false),
            Ok(()) => bus.irq(|irq| irq.ack_irq(v, event.vector)),
            Err(VmmError::Hv(-28)) => self.run.request_irq_window = 1,
            Err(e) => return Err(e),
        }
        Ok(())
    }

    fn step(&mut self, v: usize, bus: &mut Bus<'_>, entry: &mut Entry<'_>, now_ns: impl FnOnce() -> u64, pending: bool) -> Result<VcpuStep, VmmError> {
        if pending || self.recheck {
            self.prepare(v, bus, entry)?;
        }
        match self.power {
            Power::WaitForSipi => return Ok(VcpuStep::WaitingForSipi),
            Power::Halted => return Ok(VcpuStep::Halted { wake_at_ns: bus.irq(|irq| irq.next_deadline()) }),
            Power::Running => {}
        }

        let mut run = self.run;
        entry.run(&mut run)?;
        let now_ns = now_ns();
        self.ready_for_irq = run.ready_for_irq != 0;
        run.complete_pending = 0;
        run.request_irq_window = 0;
        let (port, gpa, size) = (run.gpa_or_port as u16, run.gpa_or_port, run.access_size.clamp(1, 8));
        let step = match run.exit_reason {
            r if r == VcpuExitReason::IoIn as u32 => {
                run.data = u64::from(bus.pio_read(port, size, now_ns));
                run.complete_pending = 1;
                VcpuStep::Continue
            }
            r if r == VcpuExitReason::IoOut as u32 => bus.pio_write(port, size, run.data as u32, now_ns),
            r if r == VcpuExitReason::MmioRead as u32 => {
                run.data = bus.mmio_read(v, gpa, size, now_ns);
                run.complete_pending = 1;
                VcpuStep::Continue
            }
            r if r == VcpuExitReason::MmioWrite as u32 => {
                bus.mmio_write(v, gpa, size, run.data, now_ns);
                VcpuStep::Continue
            }
            r if r == VcpuExitReason::Cpuid as u32 => {
                let (mut data, mut data_hi) = (run.data, run.data_hi);
                bus.cpuid(v, run.gpa_or_port as u32, &mut data, &mut data_hi);
                (run.data, run.data_hi, run.complete_pending) = (data, data_hi, 1);
                VcpuStep::Continue
            }
            r if r == VcpuExitReason::Rdmsr as u32 => {
                run.data = bus.msr_read(v, run.gpa_or_port as u32, now_ns, self.apic_base);
                run.complete_pending = 1;
                VcpuStep::Continue
            }
            r if r == VcpuExitReason::Wrmsr as u32 => {
                bus.msr_write(v, run.gpa_or_port as u32, run.data, now_ns, &mut self.apic_base);
                VcpuStep::Continue
            }
            r if r == VcpuExitReason::Hlt as u32 => bus.irq(|irq| {
                if irq.lapics[v].nmi_pending || irq.next_pending_irq(v).is_some() {
                    self.recheck = true;
                    VcpuStep::Continue
                } else {
                    self.power = Power::Halted;
                    VcpuStep::Halted { wake_at_ns: irq.next_deadline() }
                }
            }),
            r if r == VcpuExitReason::Shutdown as u32 => VcpuStep::Shutdown,
            r if r == VcpuExitReason::InternalError as u32 => VcpuStep::Failed { raw_exit_code: run.raw_exit_code },
            _ => VcpuStep::Continue,
        };
        self.run = run;
        Ok(step)
    }
}

/// An application processor's state after SIPI `vector`: real mode at `vector << 12`.
fn real_mode_sregs(vector: u8, apic_base: u64) -> VcpuSregs {
    let data = VcpuSegment { base: 0, limit: 0xFFFF, selector: 0, attrib: 0x93 };
    VcpuSregs {
        cs: VcpuSegment { base: u64::from(vector) << 12, limit: 0xFFFF, selector: u16::from(vector) << 8, attrib: 0x9B },
        ds: data,
        es: data,
        fs: data,
        gs: data,
        ss: data,
        tr: VcpuSegment { base: 0, limit: 0xFFFF, selector: 0, attrib: 0x8B },
        ldt: VcpuSegment { base: 0, limit: 0xFFFF, selector: 0, attrib: 0x82 },
        gdt: VcpuDtable { base: 0, limit: 0xFFFF, _pad: [0; 3] },
        idt: VcpuDtable { base: 0, limit: 0xFFFF, _pad: [0; 3] },
        cr0: 0x6000_0010,
        apic_base,
        pat: makepad_os_core::hv::GUEST_DEFAULT_PAT,
        ..VcpuSregs::default()
    }
}

/// One arm64 vCPU between turns.
#[derive(Clone, Copy, Default)]
struct VcpuArm64 {
    run: VcpuRunState,
    /// `Halted` in `WFI`; `WaitForSipi` while off, until PSCI `CPU_ON`.
    power: Power,
    /// `CPU_ON`'s entry point and context, until the vCPU starts there.
    start: Option<(u64, u64)>,
    /// `CNTV_CTL_EL0` and `CNTV_CVAL_EL0` when it last entered `WFI`.
    timer: (u64, u64),
}

impl VcpuArm64 {
    fn psci_power(&self) -> psci::Power {
        match (self.power, self.start) {
            (Power::WaitForSipi, None) => psci::Power::Off,
            (Power::WaitForSipi, Some(_)) => psci::Power::OnPending,
            _ => psci::Power::On,
        }
    }
}

/// The counter value `ticks` of a `hz` generic timer in nanoseconds, rounded up so the
/// counter has reached it.
fn counter_ns(ticks: u64, hz: u64) -> u64 {
    (u128::from(ticks) * 1_000_000_000).div_ceil(u128::from(hz)).min(u128::from(u64::MAX)) as u64
}

/// The arm64 Linux machine: RAM, the emulated GICv3, the UART and the VirtIO-MMIO devices of
/// the memory map in [`crate::boot_linux_arm64`].
///
/// [`LinuxMachineArm64::new`] maps RAM through the [`HypervisorBackend`], builds the devices,
/// loads the kernel and creates the vCPUs (vCPU 0 at the kernel entry, the others off until
/// PSCI `CPU_ON`). The host then calls [`LinuxMachineArm64::run_vcpu_once`] per vCPU: it lets
/// the devices work, sets the vCPU's virtual IRQ line and timer mask from the GIC, enters the
/// guest and routes the exit: `HVC` and `SMC` to PSCI, `ICC_*_EL1` traps to the GIC's CPU
/// interface, MMIO to the GIC, the UART and the VirtIO slots, and `WFI` to a halt until an
/// interrupt is due.
pub struct LinuxMachineArm64 {
    pub mem: GuestMemory,
    pub gic: Gic,
    pub serial: Uart16550,
    pub vsock: VirtioMmio<VirtioVsockDevice>,
    pub console: Option<VirtioMmio<VirtioConsoleDevice>>,
    pub blk_root: Option<Blk>,
    pub blk_data: Option<Blk>,
    pub fs: Option<VirtioMmio<VirtioFsDevice>>,
    pub net: Option<VirtioMmio<VirtioNetDevice>>,
    vcpus: Vec<VcpuArm64>,
    counter_hz: u64,
    /// The UART's interrupt output, so each rising edge pulses its SPI.
    uart_irq: bool,
    stop: Option<VcpuStep>,
    /// Trapped system registers nobody models (read as 0, writes dropped).
    pub unhandled_sysregs: u64,
}

impl LinuxMachineArm64 {
    pub fn new(backend: &mut dyn HypervisorBackend, cfg: &LinuxVmConfig, kernel: &[u8], initrd: Option<&[u8]>, devices: LinuxDevices, counter_hz: u64) -> Result<Self, VmmError> {
        Self::new_with_notify(backend, cfg, kernel, initrd, devices, counter_hz, Arc::default())
    }

    /// `counter_hz` is the generic timer's frequency (`CNTFRQ_EL0`). The guest's virtual counter
    /// is the host's physical one, and [`Self::run_vcpu_once`]'s `now_ns` is that counter in
    /// nanoseconds. Block I/O completions call `notify`.
    pub fn new_with_notify(backend: &mut dyn HypervisorBackend, cfg: &LinuxVmConfig, kernel: &[u8], initrd: Option<&[u8]>, devices: LinuxDevices, counter_hz: u64, notify: Arc<Notify>) -> Result<Self, VmmError> {
        let caps = backend.caps()?;
        if caps.abi_version != HV_ABI_VERSION {
            return Err(VmmError::Config("unsupported hypervisor ABI"));
        }
        if caps.backend != HvBackendKind::Arm64El2 as u32 {
            return Err(VmmError::Config("the hypervisor does not run arm64 guests"));
        }
        if cfg.vcpu_count == 0 || cfg.vcpu_count as usize > HV_MAX_VCPUS_PER_VM || caps.max_vcpus < cfg.vcpu_count {
            return Err(VmmError::Config("the hypervisor cannot run this many vCPUs"));
        }
        if counter_hz == 0 {
            return Err(VmmError::Config("the generic timer has no frequency"));
        }
        let ram_bytes = RamLayout::for_ram_bytes(cfg.ram_bytes).total();
        let ram = backend.map_ram(RAM_BASE, ram_bytes, VM_MEM_READ | VM_MEM_WRITE | VM_MEM_EXEC)?;
        if ram.len() as u64 != ram_bytes {
            return Err(VmmError::Layout("wrong RAM slot length"));
        }
        let mut mem = GuestMemory::new();
        mem.add_slot(RAM_BASE, ram)?;
        let slots = cfg.device_slots(devices.root_disk.is_some(), devices.data_disk.is_some(), devices.fs.is_some());
        let spec = LinuxBootSpecArm64 { kernel, initrd, cmdline: &cfg.cmdline, ram_bytes, vcpu_count: cfg.vcpu_count, virtio: &slots };
        let loaded = load_linux_arm64(&mut mem, &spec)?;
        let VirtioDevices { vsock, console, blk_root, blk_data, fs, net } = VirtioDevices::new(cfg, devices, &notify)?;
        for id in 0..cfg.vcpu_count {
            backend.create_vcpu(id)?;
        }
        backend.set_regs_arm64(0, &loaded.regs)?;
        let mut vcpus = vec![VcpuArm64 { power: Power::WaitForSipi, ..VcpuArm64::default() }; cfg.vcpu_count as usize];
        vcpus[0].power = Power::Running;
        Ok(Self {
            mem,
            gic: Gic::new(vcpus.len(), GICD_BASE, GICR_BASE),
            serial: Uart16550::new(),
            vsock,
            console,
            blk_root,
            blk_data,
            fs,
            net,
            vcpus,
            counter_hz,
            uart_irq: false,
            stop: None,
            unhandled_sysregs: 0,
        })
    }

    /// The device in `slot` (if the machine has one) and guest RAM, borrowed together.
    fn device_and_mem(&mut self, slot: DeviceSlot) -> (Option<&mut dyn MmioDevice>, &mut GuestMemory) {
        let dev: Option<&mut dyn MmioDevice> = match slot {
            DeviceSlot::Vsock => Some(&mut self.vsock),
            DeviceSlot::Console => self.console.as_mut().map(|d| d as &mut dyn MmioDevice),
            DeviceSlot::BlkRoot => self.blk_root.as_mut().map(|d| d as &mut dyn MmioDevice),
            DeviceSlot::BlkData => self.blk_data.as_mut().map(|d| d as &mut dyn MmioDevice),
            DeviceSlot::Fs => self.fs.as_mut().map(|d| d as &mut dyn MmioDevice),
            DeviceSlot::Net => self.net.as_mut().map(|d| d as &mut dyn MmioDevice),
        };
        (dev, &mut self.mem)
    }

    /// Lets every device place what the host queued for the guest (vsock data, console
    /// input, block completions). Call it after feeding a device; the run loop calls it every turn.
    pub fn poll_devices(&mut self) {
        for slot in DeviceSlot::ALL {
            let (dev, mem) = self.device_and_mem(slot);
            if dev.is_some_and(|d| d.poll(mem)) {
                self.gic.pulse(virtio_intid(slot));
            }
        }
    }

    /// Hands bytes to the UART's receive FIFO; returns how many it took.
    pub fn push_serial_input(&mut self, bytes: &[u8]) -> usize {
        let taken = self.serial.push_rx(bytes);
        self.uart_edge();
        taken
    }

    fn uart_edge(&mut self) {
        let level = self.serial.irq_level();
        if level && !self.uart_irq {
            self.gic.pulse(UART_INTID);
        }
        self.uart_irq = level;
    }

    /// One turn of vCPU `vcpu`, at guest time `now_ns`.
    pub fn run_vcpu_once(&mut self, backend: &mut dyn HypervisorBackend, vcpu: u32, now_ns: u64) -> Result<VcpuStep, VmmError> {
        let v = vcpu as usize;
        if v >= self.vcpus.len() {
            return Err(VmmError::Config("no such vCPU"));
        }
        if let Some(step) = self.stop {
            return Ok(step);
        }
        self.poll_devices();
        let power = self.vcpus[v].power;
        match power {
            Power::Running => {}
            Power::Halted if self.wakes(v, now_ns) => self.vcpus[v].power = Power::Running,
            Power::Halted => return Ok(VcpuStep::Halted { wake_at_ns: self.timer_deadline(v) }),
            Power::WaitForSipi => {
                let Some((pc, context)) = self.vcpus[v].start else { return Ok(VcpuStep::WaitingForSipi) };
                // Every PSCI power cycle starts with fresh architectural state.
                backend.set_regs_arm64(vcpu, &boot_regs(vcpu, pc, context))?;
                self.vcpus[v] = VcpuArm64::default();
            }
        }
        let mut run = self.vcpus[v].run;
        run.request_irq_window = self.irq_lines(v);
        backend.run(vcpu, &mut run)?;
        run.complete_pending = 0;
        run.request_irq_window = 0;
        let size = run.access_size.clamp(1, 8);
        let step = match VcpuExitReason::from_u32(run.exit_reason) {
            Some(VcpuExitReason::MmioRead) => {
                run.data = self.mmio(run.gpa_or_port, size, None);
                run.complete_pending = 1;
                VcpuStep::Continue
            }
            Some(VcpuExitReason::MmioWrite) => {
                self.mmio(run.gpa_or_port, size, Some(run.data));
                VcpuStep::Continue
            }
            Some(VcpuExitReason::Hvc | VcpuExitReason::Smc) => self.psci(v, &mut run),
            Some(VcpuExitReason::SysRegTrap) => {
                self.sysreg(v, &mut run);
                VcpuStep::Continue
            }
            Some(VcpuExitReason::VtimerActivated) => {
                self.gic.timer(v);
                VcpuStep::Continue
            }
            Some(VcpuExitReason::Hlt) => self.wfi(v, run.data, run.data_hi, now_ns),
            Some(VcpuExitReason::None | VcpuExitReason::Interrupted | VcpuExitReason::IrqWindowOpen) => VcpuStep::Continue,
            Some(VcpuExitReason::Shutdown) => VcpuStep::Shutdown,
            _ => VcpuStep::Failed { raw_exit_code: run.raw_exit_code },
        };
        self.vcpus[v].run = run;
        if matches!(step, VcpuStep::Shutdown | VcpuStep::Reset) {
            self.stop = Some(step);
        }
        Ok(step)
    }

    /// The `VCPU_ARM64_*` lines for vCPU `v`'s next entry.
    fn irq_lines(&self, v: usize) -> u8 {
        let mut lines = 0;
        if self.gic.pending(v).is_some() {
            lines |= VCPU_ARM64_VIRQ;
        }
        if self.gic.timer_in_flight(v) {
            lines |= VCPU_ARM64_VTIMER_MASKED;
        }
        lines
    }

    fn mmio(&mut self, gpa: u64, size: u8, write: Option<u64>) -> u64 {
        if let Some(value) = self.gic.mmio(gpa, usize::from(size), write) {
            return value;
        }
        if let Some(offset) = gpa.checked_sub(UART_BASE).filter(|&offset| offset < UART_SIZE) {
            let reg = (offset >> UART_REG_SHIFT) as u16;
            let value = match write {
                _ if offset % (1 << UART_REG_SHIFT) != 0 || reg >= 8 => 0,
                Some(value) => {
                    self.serial.write(reg, value as u8);
                    0
                }
                None => u64::from(self.serial.read(reg)),
            };
            self.uart_edge();
            return value;
        }
        let Some((slot, offset)) = virtio_slot_at(gpa) else { return 0 };
        let (dev, mem) = self.device_and_mem(slot);
        let Some(dev) = dev else { return 0 };
        let Some(value) = write else { return dev.mmio_read(offset, size) };
        if dev.mmio_write(offset, size, value, mem) {
            self.gic.pulse(virtio_intid(slot));
        }
        0
    }

    /// An SMCCC call: `X0..X3` arrive in `gpa_or_port`, `data`, `data_hi` and `raw_exit_info1`,
    /// and the completion's `data` is `X0`.
    fn psci(&mut self, v: usize, run: &mut VcpuRunState) -> VcpuStep {
        let args = [run.gpa_or_port, run.data, run.data_hi, run.raw_exit_info1];
        let result = match psci(run.raw_exit_code, args).map(|(call, _)| call) {
            None => psci::NOT_SUPPORTED as u64,
            Some(Psci::Return(value)) => value,
            Some(Psci::CpuOn { target, pc, context }) => self.cpu_on(target, pc, context) as u64,
            Some(Psci::Affinity(target)) => {
                let cpu = cpu_index(target).and_then(|id| self.vcpus.get(id));
                cpu.map_or(psci::INVALID_PARAMETERS, |cpu| cpu.psci_power().affinity_info()) as u64
            }
            Some(Psci::CpuOff) => {
                self.gic.power_off(v);
                self.vcpus[v].power = Power::WaitForSipi;
                return VcpuStep::WaitingForSipi;
            }
            Some(Psci::Off) => return VcpuStep::Shutdown,
            Some(Psci::Reset) => return VcpuStep::Reset,
        };
        run.data = result;
        run.complete_pending = 1;
        VcpuStep::Continue
    }

    fn cpu_on(&mut self, target: u64, pc: u64, context: u64) -> i64 {
        let entry_ok = pc % 4 == 0 && self.mem.contains(pc, 4);
        let Some(cpu) = cpu_index(target).and_then(|id| self.vcpus.get_mut(id)) else { return psci::INVALID_PARAMETERS };
        let result = cpu.psci_power().cpu_on(entry_ok);
        if result == 0 {
            cpu.start = Some((pc, context));
        }
        result
    }

    /// A trapped `MRS` or `MSR`: its `ESR_EL2` is `raw_exit_code`, a write's value `data`.
    fn sysreg(&mut self, v: usize, run: &mut VcpuRunState) {
        let value = match self.gic.sysreg(v, run.raw_exit_code, run.data) {
            Some(Effect::Value(value)) => value,
            // The timer's mask follows the GIC on the next entry.
            Some(Effect::TimerEoi) => 0,
            // A target runs or wakes on its next turn and finds the SGI pending.
            Some(Effect::SendSgi(request)) => {
                self.gic.sgi(v, request, |_| {});
                0
            }
            None => {
                self.unhandled_sysregs += 1;
                0
            }
        };
        if run.raw_exit_code & 1 != 0 {
            run.data = value;
            run.complete_pending = 1;
        }
    }

    /// `WFI` with the virtual timer's `CNTV_CTL_EL0` and `CNTV_CVAL_EL0`.
    fn wfi(&mut self, v: usize, ctl: u64, cval: u64, now_ns: u64) -> VcpuStep {
        self.vcpus[v].timer = (ctl, cval);
        // ENABLE and ISTATUS set, IMASK clear: it fired before the guest waited.
        if ctl & 7 == 5 && !self.gic.timer_in_flight(v) {
            self.gic.timer(v);
        }
        if self.wakes(v, now_ns) {
            return VcpuStep::Continue;
        }
        self.vcpus[v].power = Power::Halted;
        VcpuStep::Halted { wake_at_ns: self.timer_deadline(v) }
    }

    /// Whether halted vCPU `v` has an interrupt to take, once its timer fired if it is due.
    fn wakes(&mut self, v: usize, now_ns: u64) -> bool {
        if self.timer_deadline(v).is_some_and(|at| now_ns >= at) {
            self.gic.timer(v);
        }
        self.gic.pending(v).is_some()
    }

    /// When vCPU `v`'s virtual timer fires, if it is enabled, unmasked and not in flight.
    fn timer_deadline(&self, v: usize) -> Option<u64> {
        let (ctl, cval) = self.vcpus[v].timer;
        (ctl & 3 == 1 && !self.gic.timer_in_flight(v)).then(|| counter_ns(cval, self.counter_hz))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boot_linux::tests::bzimage;
    use crate::irqchip::{LAPIC_ISR, LAPIC_SVR};
    use crate::snapshot::seal;
    use crate::virtio_mmio::{MMIO_MAGIC, VIRTIO_ID_CONSOLE, VIRTIO_ID_VSOCK};
    use crate::MockHypervisor;
    use std::sync::{Arc, Mutex};

    fn exit(reason: VcpuExitReason, gpa_or_port: u64, size: u8, data: u64, ready: bool) -> VcpuRunState {
        VcpuRunState { exit_reason: reason as u32, gpa_or_port, access_size: size, data, ready_for_irq: u8::from(ready), ..VcpuRunState::default() }
    }

    #[test]
    fn window_input_and_pci_display_use_separate_addresses_and_interrupts() {
        use crate::virtio_mmio::test_driver::bring_up;
        use makepad_os_core::virtio::{EV_ABS, EV_SYN};
        let cfg = LinuxVmConfig { ram_bytes: 256 << 20, enable_net: true, ..LinuxVmConfig::default() };
        let mut hv = MockHypervisor::new(1);
        let mut m = LinuxMachine::new(&mut hv, &cfg, &bzimage(4096), None, LinuxDevices::default()).unwrap();
        assert!(!m.inject_events(&[]));
        assert!(!m.set_display_mode(2560, 1440, 120));
        assert_eq!(Bus::Local(&mut m).mmio_read(0, INPUT_GPA, 4, 0), 0xffff_ffff);
        m.attach_gpu(&mut hv, crate::venus::VenusBackend::soft(1 << 20), Box::new(crate::virtio_gpu::EmulatedShm)).unwrap();
        m.attach_input(VirtioInputDevice::default()).unwrap();
        assert!(m.attach_input(VirtioInputDevice::keyboard()).is_err());
        let mut args = [0; CMDLINE_MAX + 1];
        m.mem.read_bytes(CMDLINE_GPA, &mut args).unwrap();
        let args = std::str::from_utf8(args.split(|&b| b == 0).next().unwrap()).unwrap();
        assert!(args.starts_with(&cfg.cmdline));
        assert!(args.ends_with(&format!(" virtio_mmio.device=4K@{INPUT_GPA:#x}:{INPUT_GSI}")));
        assert_eq!(args.matches("virtio_mmio.device=").count(), 4);
        for slot in DeviceSlot::ALL {
            assert_ne!(slot.gpa(), INPUT_GPA);
            assert_ne!(slot.gsi(), INPUT_GSI);
        }
        let endpoint = ECAM_BASE + (1 << 15);
        let mut io = Bus::Local(&mut m);
        assert_eq!(io.mmio_read(0, INPUT_GPA + reg::DEVICE_ID, 4, 0), 18);
        assert_eq!(io.mmio_read(0, endpoint, 4, 0), 0x1050_1af4);
        let regs = io.mmio_read(0, endpoint + 0x10, 4, 0) & !15;
        let msix = io.mmio_read(0, endpoint + 0x18, 4, 0) & !15;
        assert!(regs + 0x4000 <= INPUT_GPA && msix + 0x2000 <= INPUT_GPA);
        assert!(io.mmio_read(0, endpoint + 0x24, 4, 0) >= 2);
        io.mmio_write(0, endpoint + 4, 2, 6, 0);
        io.mmio_write(0, endpoint + 0x42, 2, 0x8000, 0);
        io.mmio_write(0, msix, 8, 0xfee0_0000, 0);
        io.mmio_write(0, msix + 8, 8, 0x51, 0);
        io.mmio_write(0, regs + 0x10, 2, 0, 0);
        m.irq.lapic_write(0, LAPIC_SVR, 0x1ff, 0);
        m.irq.ioapic_write(0, 0x10 + 2 * INPUT_GSI);
        m.irq.ioapic_write(0x10, 0x61);
        assert!(m.set_display_mode(2560, 1440, 120));
        assert_eq!(m.irq.next_pending_irq(0), Some(0x51));

        let mut q = bring_up(m.input.as_mut().unwrap(), &mut m.mem, 2, 0x400_0000).remove(0);
        let buf = 0x410_0000;
        let head = q.push(&mut m.mem, &[(buf, 8, true)]);
        let abs = VirtioInputEvent::new(EV_ABS, 0, 32767);
        assert!(m.inject_events(&[abs]));
        assert_eq!(q.pop_used(&m.mem), Some((head, 8)));
        assert_eq!(m.mem.read_u64(buf).unwrap().to_le_bytes(), abs.to_le_bytes());
        assert_eq!(m.irq.next_pending_irq(0), Some(0x61));
        let head = q.push(&mut m.mem, &[(buf, 8, true)]);
        let (bus, _cpus) = m.into_smp(&mut hv).unwrap();
        let mut io = Bus::Shared(&bus);
        io.mmio_write(0, INPUT_GPA + reg::INTERRUPT_ACK, 4, 1, 0);
        assert_eq!(io.mmio_read(0, INPUT_GPA + reg::INTERRUPT_STATUS, 4, 0), 0);
        assert!(bus.inject_events(&[VirtioInputEvent::new(EV_SYN, 0, 0)]));
        bus.poll_devices();
        assert_eq!(q.pop_used(&bus.vsock().mem), Some((head, 8)));
        assert_eq!(bus.vsock().mem.read_u64(buf).unwrap(), 0);
        assert_eq!(io.mmio_read(0, INPUT_GPA + reg::INTERRUPT_STATUS, 4, 0), 1);
        assert!(bus.set_display_mode(1920, 1080, 60));
        assert_eq!(io.mmio_read(0, regs + 0x15, 1, 0), 2);
    }

    #[test]
    fn input_attachment_respects_kernel_argument_limit_and_boot_boundary() {
        let cfg = LinuxVmConfig { ram_bytes: 256 << 20, ..LinuxVmConfig::default() };
        let mut hv = MockHypervisor::new(1);
        let mut image = bzimage(4096);
        image[0x238..0x23c].copy_from_slice(&128u32.to_le_bytes());
        let mut m = LinuxMachine::new(&mut hv, &cfg, &image, None, LinuxDevices::default()).unwrap();
        assert!(matches!(m.attach_input(VirtioInputDevice::default()), Err(VmmError::Layout(_))));
        assert!(m.input().is_none());
        m.run_vcpu_once(&mut hv, 0, 0).unwrap();
        assert!(matches!(m.attach_input(VirtioInputDevice::default()), Err(VmmError::Config(_))));
    }

    #[test]
    fn optional_gpu_routes_msix_to_selected_vcpu_and_blocks_freeze() {
        let cfg = LinuxVmConfig { ram_bytes: 256 << 20, vcpu_count: 2, ..LinuxVmConfig::default() };
        let mut hv = MockHypervisor::new(2);
        let mut m = LinuxMachine::new(&mut hv, &cfg, &bzimage(4096), None, LinuxDevices::default()).unwrap();
        let endpoint = ECAM_BASE + (1 << 15);
        assert_eq!(Bus::Local(&mut m).mmio_read(0, endpoint, 4, 0), 0xffff_ffff);
        m.attach_gpu(&mut hv, crate::venus::VenusBackend::soft(1 << 20), Box::new(crate::virtio_gpu::EmulatedShm)).unwrap();
        m.irq.lapic_write(1, LAPIC_SVR, 0x1ff, 0);
        let (bus, mut cpus) = m.into_smp(&mut hv).unwrap();
        let mut io = Bus::Shared(&bus);
        assert_eq!(io.mmio_read(0, endpoint, 4, 0), 0x1050_1af4);
        let regs = io.mmio_read(0, endpoint + 0x10, 4, 0) & !15;
        let msix = io.mmio_read(0, endpoint + 0x18, 4, 0) & !15;
        assert_eq!(io.mmio_read(0, regs + 0x12, 2, 0), 0xffff);
        io.mmio_write(0, endpoint + 4, 2, 6, 0);
        assert_eq!(io.mmio_read(0, regs + 0x12, 2, 0), 2);
        io.mmio_write(0, endpoint + 0x42, 2, 0x8000, 0);
        io.mmio_write(0, msix, 8, 0xfee0_1000, 0);
        io.mmio_write(0, msix + 8, 8, 0x51, 0);
        io.mmio_write(0, regs + 0x10, 2, 0, 0);
        // A non-power-of-two queue size raises a configuration interrupt.
        io.mmio_write(0, regs + 0x18, 2, 3, 0);
        assert_eq!(io.mmio_read(0, regs + 0x14, 1, 0), 64);
        assert_eq!(lock(&bus.irq).chip.next_pending_irq(1), Some(0x51));
        assert_eq!(lock(&bus.irq).chip.next_pending_irq(0), None);
        bus.quiesce();
        assert_eq!(bus.save_state(&mut cpus, 0), Err(VmmError::Snapshot(SnapError::Busy)));
    }

    #[test]
    fn snapshot_drains_once_without_consuming_the_next_guest_exit() {
        let mut handle = crate::MockVcpu::default();
        let mut state = VcpuState::default();
        state.run = exit(VcpuExitReason::IoIn, COM1_BASE.into(), 1, 0xA5, true);
        state.run.complete_pending = 1;
        let completion = state.run;
        let guest_exit = exit(VcpuExitReason::Hlt, 0, 0, 0, true);
        handle.exits.push_back(guest_exit);
        state.drain(&mut handle).unwrap();
        state.drain(&mut handle).unwrap();
        assert_eq!(handle.kicks, 1);
        assert_eq!(handle.entries, [completion]);
        assert_eq!(handle.exits.front(), Some(&guest_exit));
        assert_eq!(state.run.complete_pending, 0);
        assert_eq!(state.run.exit_reason, VcpuExitReason::Interrupted as u32);
    }

    #[test]
    fn snapshot_round_trips_smp_state_and_armed_deadline() {
        use crate::irqchip::{LAPIC_LVT_TIMER, LAPIC_TIMER_ICR};
        let cfg = LinuxVmConfig { ram_bytes: 256 << 20, vcpu_count: 3, ..LinuxVmConfig::default() };
        let mut hv = MockHypervisor::new(3);
        let mut m = LinuxMachine::new(&mut hv, &cfg, &bzimage(4096), None, LinuxDevices::default()).unwrap();
        m.attach_input(VirtioInputDevice::tablet()).unwrap();
        assert!(m.inject_events(&[VirtioInputEvent::new(3, 0, 123)]));
        let now = 12_345;
        m.mem.write_u32(crate::guest_mem::ZERO_PAGE_GPA, 0x1234).unwrap();
        m.irq.lapic_write(1, LAPIC_SVR, 0x1FF, now);
        m.irq.lapic_write(1, LAPIC_LVT_TIMER, 0x41, now);
        m.irq.lapic_write(1, LAPIC_TIMER_ICR, 100, now);
        m.pm = PowerManagement { status: 0x80, enable: 4, control: 1 };
        m.unhandled_msrs = 23;
        m.push_serial_input(b"xy");
        m.vcpus[1].power = Power::Halted;
        m.vcpus[1].recheck = true;
        for id in 0..cfg.vcpu_count {
            let cpu = hv.vcpu(id).unwrap();
            cpu.regs.r15 = 100 + u64::from(id);
            cpu.sregs.gs.base = 200 + u64::from(id);
            cpu.xstate.fxsave[511] = 30 + id as u8;
            cpu.xstate.dr6 = 40 + u64::from(id);
            cpu.xstate.dr7 = 50 + u64::from(id);
            cpu.xstate.interrupt_shadow = 1;
            cpu.xstate.pending_len = 1;
            cpu.xstate.pending[0].vector = 0x71;
        }
        hv.push_exit(0, exit(VcpuExitReason::IoOut, COM1_BASE.into(), 1, 65, true));
        hv.push_exit(0, exit(VcpuExitReason::IoIn, COM1_BASE.into(), 1, 0, true));
        let (bus, mut cpus) = m.into_smp(&mut hv).unwrap();
        for _ in 0..2 {
            assert_eq!(cpus[0].run_once(|| now).unwrap(), VcpuStep::Continue);
        }
        assert_eq!(cpus[0].state.run.complete_pending, 1);
        lock(&bus.irq).startup[2] = Startup { init: true, page: Some(7) };
        let deadline = bus.tick(now);
        bus.quiesce();
        let saved = bus.save_state(&mut cpus, now).unwrap();
        assert_eq!(cpus[0].state.run.complete_pending, 0);
        drop(cpus);
        drop(bus);
        let template = Box::new(hv).freeze().unwrap();
        let mut clone = template.spawn().unwrap();
        let restored = LinuxMachine::restore(&mut *clone, &saved, LinuxDevices::default()).unwrap();
        assert_eq!(restored.input().unwrap().dropped_events(), 0);
        assert_eq!(restored.mem.read_u32(crate::guest_mem::ZERO_PAGE_GPA).unwrap(), 0x1234);
        assert_eq!(restored.now_ns(), now);
        assert_eq!(restored.unhandled_msrs, 23);
        assert_eq!(restored.pm.status, 0x80);
        assert_eq!(restored.vcpus[1].power, Power::Halted);
        assert_eq!(restored.startup[2].page, Some(7));
        for id in 0..cfg.vcpu_count {
            assert_eq!(clone.get_regs(id).unwrap().r15, 100 + u64::from(id));
            assert_eq!(clone.get_sregs(id).unwrap().gs.base, 200 + u64::from(id));
            let xstate = clone.get_xstate(id).unwrap();
            assert_eq!(xstate.fxsave[511], 30 + id as u8);
            assert_eq!(xstate.pending[0].vector, 0x71);
        }
        let (bus, mut cpus) = restored.into_smp(&mut *clone).unwrap();
        assert!(!bus.stopped());
        assert_eq!(bus.tick(now), deadline);
        assert_eq!(deadline, Some(now + 200));
        assert_eq!(bus.save_state(&mut cpus, now).unwrap(), saved);
        assert_eq!(bus.take_console(), b"A");
        assert!(matches!(cpus[2].run_once(|| now).unwrap(), VcpuStep::Halted { .. }));
        assert_eq!(cpus[2].handle.get_sregs().unwrap().cs.base, 0x7000);
    }

    #[test]
    fn snapshot_preserves_guest_stop_and_reset() {
        let cfg = LinuxVmConfig { ram_bytes: 256 << 20, ..LinuxVmConfig::default() };
        for (exit, step) in [
            (exit(VcpuExitReason::IoOut, RESET_PORT.into(), 1, 4, false), VcpuStep::Reset),
            (exit(VcpuExitReason::Shutdown, 0, 0, 0, false), VcpuStep::Shutdown),
        ] {
            let mut hv = MockHypervisor::new(1);
            let machine = LinuxMachine::new(&mut hv, &cfg, &bzimage(4096), None, LinuxDevices::default()).unwrap();
            hv.push_exit(0, exit);
            let (bus, mut cpus) = machine.into_smp(&mut hv).unwrap();
            assert_eq!(cpus[0].run_once(|| 0).unwrap(), step);
            bus.quiesce();
            assert!(!bus.quiesced());
            let state = bus.save_state(&mut cpus, 0).unwrap();
            drop(cpus);
            drop(bus);
            let mut clone = Box::new(hv).freeze().unwrap().spawn().unwrap();
            let mut restored = LinuxMachine::restore(&mut *clone, &state, LinuxDevices::default()).unwrap();
            assert_eq!(restored.run_vcpu_once(&mut *clone, 0, 0).unwrap(), step);
            let (bus, mut cpus) = restored.into_smp(&mut *clone).unwrap();
            assert!(bus.stopped());
            assert_eq!(bus.save_state(&mut cpus, 0).unwrap(), state);
        }
    }

    #[test]
    fn snapshot_rejects_all_prefixes_bad_headers_and_net() {
        const SLOTS: usize = 52;
        let mut hv = MockHypervisor::new(1);
        let cfg = LinuxVmConfig { ram_bytes: 256 << 20, ..LinuxVmConfig::default() };
        let m = LinuxMachine::new(&mut hv, &cfg, &bzimage(4096), None, LinuxDevices::default()).unwrap();
        let (bus, mut cpus) = m.into_smp(&mut hv).unwrap();
        let state = bus.save_state(&mut cpus, 0).unwrap();
        let mut clone = Box::new(hv).freeze().unwrap().spawn().unwrap();
        let mut restore = |s: &MachineState| LinuxMachine::restore(&mut *clone, s, LinuxDevices::default());
        let mut short = state.clone();
        for n in (0..state.bytes.len()).rev() {
            short.bytes.truncate(n);
            assert!(restore(&short).is_err(), "prefix {n}");
            // Exercise the inner readers even if the outer length was forged.
            if seal(&mut short.bytes).is_ok() {
                assert!(restore(&short).is_err(), "short body {n}");
            }
        }
        // ABI, backend, CPU count, low/high RAM and slots: wrong even when resealed.
        for offset in [24, 28, 32, 36, 44, SLOTS] {
            let mut bad = state.clone();
            bad.bytes[offset] ^= 1;
            assert_eq!(restore(&bad).err(), Some(VmmError::Snapshot(SnapError::Checksum)), "header offset {offset}");
            seal(&mut bad.bytes).unwrap();
            assert!(!matches!(restore(&bad), Ok(_) | Err(VmmError::Snapshot(SnapError::Checksum))), "header offset {offset}");
        }
        // Magic, version, length and checksum.
        for offset in [0, 8, 12, 20] {
            let mut bad = state.clone();
            bad.bytes[offset] ^= 1;
            assert!(restore(&bad).is_err(), "header offset {offset}");
        }
        // Damage anywhere else. A CRC catches any burst this short.
        for offset in (SLOTS..state.bytes.len()).step_by(97) {
            let mut bad = state.clone();
            bad.bytes[offset] ^= 0x10;
            assert_eq!(restore(&bad).err(), Some(VmmError::Snapshot(SnapError::Checksum)), "offset {offset}");
        }
        let cpu = bus.header.begin().unwrap().len();
        // The VMM fields are recheck, run, power, IRQ readiness and APIC base.
        let xstate = cpu + 1 + 64 + 1 + 1 + 8 + 144 + 288;
        for (offset, value) in [(cpu, 2), (cpu + 1 + 5, 1), (cpu + 1 + 64, 3), (xstate + 529, 9)] {
            let mut bad = state.clone();
            bad.bytes[offset] = value;
            seal(&mut bad.bytes).unwrap();
            assert!(matches!(restore(&bad), Err(VmmError::Snapshot(SnapError::Invalid))));
        }
        let mut bad = state.clone();
        bad.bytes[SLOTS] |= 1 << DeviceSlot::Net as u8;
        seal(&mut bad.bytes).unwrap();
        assert!(matches!(restore(&bad), Err(VmmError::Snapshot(SnapError::Invalid))));
        let mut trailing = state.clone();
        trailing.bytes.push(0);
        seal(&mut trailing.bytes).unwrap();
        assert!(matches!(restore(&trailing), Err(VmmError::Snapshot(SnapError::Invalid))));
        assert!(restore(&state).is_ok(), "bad snapshots must not create vCPUs");
    }

    #[test]
    fn inbox_devices_survive_save_change_and_restore() {
        use crate::cow_block::RamDelta;
        use crate::e1000e::tests::{frame, Raw, Wire, MAC};
        use crate::hyperv::tests::{manual_tsc, page_time, TSC_HZ};
        use crate::hyperv::{MSR_GUEST_OS_ID, MSR_REFERENCE_TSC, MSR_TIME_REF_COUNT, MSR_TPR, MSR_VP_INDEX};
        use crate::irqchip::{LAPIC_IRR, LAPIC_TPR};
        use crate::nvme::tests::{config, overlay, Driver};
        use crate::rtc::RTC_PORT;
        use crate::test_bus::{shared_disk, GuestBus, SharedDisk};
        use crate::vgpt::tests::host_disk;
        use crate::vtpm::tests::{counting, extend, pcr, start};
        use makepad_os_core::acpi::find_sdt;
        use std::cell::RefCell;
        use std::ops::Range;

        const NOON: u64 = 1_800_014_400; // 2027-01-15 12:00:00 UTC
        const DRIVERS: Range<u64> = 64 << 20..80 << 20;
        const TIME_PAGE: u64 = 80 << 20;
        const DATA: u64 = 8 << 20;

        /// What a host gives one machine, and its own handles to it.
        struct Host {
            ticks: Arc<AtomicU64>,
            wire: Arc<Mutex<Wire>>,
            delta: Arc<Mutex<RamDelta>>,
        }

        fn host_for(disk: &SharedDisk, tsc: u64, now: u64, delta: RamDelta) -> (InboxDevices, Host) {
            let (clock, ticks) = manual_tsc(tsc);
            let host = Host { ticks, wire: Arc::default(), delta: Arc::new(Mutex::new(delta)) };
            let inbox = InboxDevices {
                disk: Some((config(), overlay(disk, host.delta.clone()))),
                network: Some((MAC, Box::new(host.wire.clone()))),
                hyperv: Some(clock),
                tpm: Some(counting(1)),
                rtc: Some(Arc::new(move || now)),
            };
            (inbox, host)
        }

        /// The guest's side of devices borrowed from the machine until [`put_back`].
        fn borrow(m: &mut LinuxMachine, free: Range<u64>) -> GuestBus {
            GuestBus::over(std::mem::take(&mut m.pci), m.mem.shared_view(), free, m.notify.clone())
        }

        fn put_back(m: &mut LinuxMachine, bus: &GuestBus) {
            m.pci = bus.pci.take();
        }

        fn tpm<R>(m: &mut LinuxMachine, f: impl FnOnce(&RefCell<Vtpm>) -> R) -> R {
            let tpm = RefCell::new(m.tpm.take().unwrap());
            let result = f(&tpm);
            m.tpm = Some(tpm.into_inner());
            result
        }

        fn hour(m: &mut LinuxMachine) -> u32 {
            let mut bus = Bus::Local(m);
            bus.pio_write(RTC_PORT, 1, 4, 0);
            bus.pio_read(RTC_PORT + 1, 1, 0)
        }

        /// The state of the PCI devices, and of the rest.
        fn state(m: &LinuxMachine) -> [Vec<u8>; 2] {
            let (mut pci, mut rest) = (Vec::new(), Vec::new());
            m.pci.save(&mut pci).unwrap();
            m.hyperv.as_ref().unwrap().save(&mut rest).unwrap();
            m.tpm.as_ref().unwrap().save(&mut rest).unwrap();
            m.rtc.as_ref().unwrap().save(&mut rest).unwrap();
            [pci, rest]
        }

        let disk = shared_disk(host_disk(512));
        let cfg = LinuxVmConfig { ram_bytes: 256 << 20, vcpu_count: 2, ..LinuxVmConfig::default() };
        let mut hv = MockHypervisor::new(2);
        let mut m = LinuxMachine::new(&mut hv, &cfg, &bzimage(4096), None, LinuxDevices::default()).unwrap();
        let (inbox, original) = host_for(&disk, 9 * TSC_HZ, NOON, RamDelta::new(1 << 20));
        m.attach_inbox(&mut hv, inbox).unwrap();
        assert!(m.attach_inbox(&mut hv, InboxDevices::default()).is_err(), "once");

        // The guest finds every device where firmware and CPUID say.
        let mut ram = vec![0; 1 << 20];
        m.mem.read_bytes(0, &mut ram).unwrap();
        let read = |at: u64, len: usize| ram.get(at as usize..)?.get(..len);
        for table in [b"FACP", b"APIC", b"MCFG", b"TPM2"] {
            assert!(find_sdt(ACPI_RSDP_GPA, &read, table).is_ok(), "{table:?}");
        }
        let mut apic_base = m.vcpus[1].apic_base;
        let mut bus = Bus::Local(&mut m);
        let (mut low, mut high) = (0, 0);
        bus.cpuid(1, 0x4000_0001, &mut low, &mut high);
        assert_eq!((low as u32).to_le_bytes(), *b"Hv#1");
        assert_eq!(bus.msr_read(1, MSR_VP_INDEX, 0, apic_base), 1);
        bus.msr_write(1, MSR_TPR, 0x20, 0, &mut apic_base);
        assert_eq!((bus.mmio_read(1, LAPIC_BASE + LAPIC_TPR, 4, 0), bus.msr_read(1, MSR_TPR, 0, apic_base)), (0x20, 0x20));
        bus.msr_write(0, MSR_GUEST_OS_ID, 0x0001_0A00_0000_4A61, 0, &mut apic_base);
        bus.msr_write(0, MSR_REFERENCE_TSC, TIME_PAGE | 1, 0, &mut apic_base);
        assert_eq!(bus.mmio_read(0, TPM_BASE + 0x30, 4, 0) & 0xF, 1, "a command response buffer");
        bus.mmio_write(0, LAPIC_BASE + LAPIC_SVR, 4, 0x1FF, 0);
        bus.pio_write(RTC_PORT, 1, 4, 0);
        bus.pio_write(RTC_PORT + 1, 1, 0x15, 0);
        assert_eq!(m.unhandled_msrs, 0);
        assert_eq!(hour(&mut m), 0x15, "the guest is three hours ahead");
        m.resume_clock();
        original.ticks.fetch_add(TSC_HZ, Ordering::Relaxed);

        // A command and a frame are under way in every direction.
        original.wire.lock().unwrap().room = 1;
        original.wire.lock().unwrap().incoming.push_back(frame(64, 3));
        let guest = borrow(&mut m, DRIVERS);
        guest.enable(2);
        guest.enable(3);
        let mut nvme = Driver::start(&guest);
        nvme.write(DATA, &[0xA1; 4096], 0).unwrap();
        let mut nic = Raw::start(&guest, 0);
        nic.route_interrupts();
        nic.unmask_interrupts();
        guest.interrupts();
        nic.send(&frame(64, 1));
        nic.send(&frame(64, 2));
        let read = nvme.start_read(DATA);
        put_back(&mut m, &guest);
        assert_eq!(original.wire.lock().unwrap().sent, [frame(64, 1)]);
        let measured = tpm(&mut m, |tpm| {
            start(tpm);
            extend(tpm, 4, [9; 32]);
            pcr(tpm, 4)
        });

        let (bus, mut cpus) = m.into_smp(&mut hv).unwrap();
        bus.quiesce();
        let saved = bus.save_state(&mut cpus, 77).unwrap();
        let time = bus.hyperv.as_ref().unwrap().reference_time();
        assert_eq!(time, 10_000_000);
        assert_eq!(bus.save_state(&mut cpus, 77).unwrap(), saved, "saving changes nothing");
        bus.join_io();
        let frozen = original.delta.lock().unwrap().clone();
        drop(cpus);
        drop(bus);
        let template = Box::new(hv).freeze().unwrap();
        let restore = |tsc: u64, now: u64| {
            let mut clone = template.spawn().unwrap();
            let (inbox, host) = host_for(&disk, tsc, now, frozen.clone());
            let m = LinuxMachine::restore_with_inbox(&mut *clone, &saved, LinuxDevices::default(), inbox, Arc::default()).unwrap();
            let [pci, rest] = state(&m);
            assert!(saved.bytes.ends_with(&rest) && saved.bytes.windows(pci.len()).any(|part| part == pci), "bit-exact");
            (clone, m, host)
        };
        let free = DRIVERS.start + (8 << 20)..DRIVERS.end;

        // One clone changes whatever it can.
        let (_, mut m, _) = restore(5, NOON + 60);
        let before = state(&m);
        m.resume_clock();
        let bus = borrow(&mut m, free.clone());
        let mut d = nvme.on(&bus);
        d.wait(1);
        d.write(DATA, &[0xEE; 8192], 0).unwrap();
        nic.on(&bus).send(&frame(80, 9));
        Raw::start(&bus, 0);
        put_back(&mut m, &bus);
        tpm(&mut m, |tpm| extend(tpm, 4, [1; 32]));
        Bus::Local(&mut m).pio_write(RTC_PORT + 1, 1, 2, 0);
        m.mem.fill(DRIVERS.start, 8 << 20, 0xEE).unwrap();
        let after = state(&m);
        assert!(before[0] != after[0] && before[1] != after[1]);

        // The next one finds everything as it was saved, on a host that has restarted since.
        let (mut clone, mut m, host) = restore(7, NOON + 3600);
        m.resume_clock();
        let reference = |m: &mut LinuxMachine| Bus::Local(m).msr_read(0, MSR_TIME_REF_COUNT, 0, 0);
        assert_eq!((page_time(&m.mem, TIME_PAGE, 7), reference(&mut m)), (Some(time), time));
        host.ticks.fetch_add(TSC_HZ, Ordering::Relaxed);
        assert_eq!((page_time(&m.mem, TIME_PAGE, 7 + TSC_HZ), reference(&mut m)), (Some(time + 10_000_000), time + 10_000_000));
        assert_eq!(hour(&mut m), 0x16);
        assert_eq!(tpm(&mut m, |tpm| pcr(tpm, 4)), measured);
        let bus = borrow(&mut m, free);
        let mut d = nvme.on(&bus);
        assert_eq!(d.wait(1).0, read.0);
        assert_eq!(bus.read(read.1, 4096), [0xA1; 4096]);
        assert_eq!(d.read(DATA, 8192).unwrap(), [[0xA1; 4096], [5; 4096]].concat());
        let raw = nic.on(&bus);
        let buffers = raw.offer(2, 2048);
        assert_eq!((raw.received(0).0, bus.read(buffers[0], 64)), (64, frame(64, 3)));
        bus.interrupts();
        put_back(&mut m, &bus);
        assert_eq!(host.wire.lock().unwrap().sent, [frame(64, 2)]);
        let (bus, cpus) = m.into_smp(&mut *clone).unwrap();
        bus.set_network_link(false);
        assert_eq!(lock(&bus.irq).chip.lapics[0].read(LAPIC_IRR + 0x20, 0), 1 << 2, "vector 0x42 of the link");
        bus.join_io();
        drop(cpus);

        // Other devices than those saved are refused before the clone gets a vCPU.
        for missing in 0..5 {
            let (mut inbox, _) = host_for(&disk, 0, NOON, frozen.clone());
            match missing {
                0 => inbox.disk = None,
                1 => inbox.network = None,
                2 => inbox.hyperv = None,
                3 => inbox.tpm = None,
                _ => inbox.rtc = None,
            }
            let restored = LinuxMachine::restore_with_inbox(&mut *template.spawn().unwrap(), &saved, LinuxDevices::default(), inbox, Arc::default());
            assert_eq!(restored.err(), Some(VmmError::Snapshot(SnapError::Layout)), "{missing}");
        }
    }

    #[test]
    fn restored_data_disks_are_private_to_each_clone() {
        use crate::virtio_blk::{StoreExtentBackend, StoreExtentIo, STORE_BLOCK, VIRTIO_BLK_S_OK, VIRTIO_BLK_T_IN, VIRTIO_BLK_T_OUT};
        use crate::virtio_mmio::test_driver::{bring_up, notify, TestQueue};

        // A one-block store extent. All three disks start on the same base.
        struct Overlay(Arc<[u8; STORE_BLOCK as usize]>);

        impl StoreExtentIo for Overlay {
            fn read_blocks(&mut self, lba: u64, dst: &mut [u8]) -> bool {
                assert_eq!(lba, 0);
                dst.copy_from_slice(&*self.0);
                true
            }

            fn write_blocks(&mut self, lba: u64, src: &[u8], _flush: bool) -> bool {
                assert_eq!(lba, 0);
                Arc::make_mut(&mut self.0).copy_from_slice(src);
                true
            }
        }

        fn transfer(m: &mut LinuxMachine, queue: &mut TestQueue, op: u32) -> u8 {
            let (header, data, status) = (0x410_0000, 0x410_1000, 0x410_2000);
            let read = op == VIRTIO_BLK_T_IN;
            m.mem.write_u32(header, op).unwrap();
            m.mem.fill(data, 512, if read { 0 } else { 0xA5 }).unwrap();
            m.mem.write_u8(status, 0xFF).unwrap();
            let head = queue.push(&mut m.mem, &[(header, 16, false), (data, 512, read), (status, 1, true)]);
            let disk = m.blk_data.as_mut().unwrap();
            notify(disk, &mut m.mem, 0);
            assert!(m.notify.wait(std::time::Duration::from_millis(500)));
            disk.poll(&mut m.mem);
            assert_eq!(queue.pop_used(&m.mem), Some((head, if read { 513 } else { 1 })));
            assert_eq!(m.mem.read_u8(status).unwrap(), VIRTIO_BLK_S_OK);
            m.mem.read_u8(data).unwrap()
        }

        let base = Arc::new([0x42; STORE_BLOCK as usize]);
        let disks = || {
            let disk = StoreExtentBackend::new(Overlay(base.clone()), 0, 1, STORE_BLOCK).unwrap();
            LinuxDevices { data_disk: Some(Box::new(disk)), ..LinuxDevices::default() }
        };
        let cfg = LinuxVmConfig { ram_bytes: 256 << 20, enable_console: false, ..LinuxVmConfig::default() };
        let mut hv = MockHypervisor::new(1);
        let mut m = LinuxMachine::new(&mut hv, &cfg, &bzimage(4096), None, disks()).unwrap();
        let rings = 0x400_0000;
        let mut qa = bring_up(m.blk_data.as_mut().unwrap(), &mut m.mem, 1, rings).remove(0);
        let mut qb = TestQueue::new(rings);
        let (bus, mut cpus) = m.into_smp(&mut hv).unwrap();
        let state = bus.save_state(&mut cpus, 0).unwrap();
        drop(cpus);
        drop(bus);
        let template = Box::new(hv).freeze().unwrap();
        let mut a = template.spawn().unwrap();
        let mut b = template.spawn().unwrap();
        assert!(matches!(LinuxMachine::restore(&mut *a, &state, LinuxDevices::default()), Err(VmmError::Snapshot(SnapError::Layout))));
        let mut a = LinuxMachine::restore(&mut *a, &state, disks()).unwrap();
        let mut b = LinuxMachine::restore(&mut *b, &state, disks()).unwrap();
        assert!(a.console.is_none());
        assert_eq!(Arc::strong_count(&base), 3);
        transfer(&mut a, &mut qa, VIRTIO_BLK_T_OUT);
        assert_eq!(Arc::strong_count(&base), 2);
        assert_eq!(transfer(&mut a, &mut qa, VIRTIO_BLK_T_IN), 0xA5);
        assert_eq!(transfer(&mut b, &mut qb, VIRTIO_BLK_T_IN), 0x42);
    }

    #[test]
    fn last_ap_starts_once_and_wakes_at_its_lapic_deadline() {
        use crate::boot_linux::ACPI_MADT_GPA;
        use crate::irqchip::{LAPIC_ICR_HI, LAPIC_ICR_LO, LAPIC_LVT_TIMER, LAPIC_TIMER_ICR};
        let cfg = LinuxVmConfig { ram_bytes: 256 << 20, vcpu_count: 32, ..LinuxVmConfig::default() };
        let mut hv = MockHypervisor::new(32);
        let machine = LinuxMachine::new(&mut hv, &cfg, &bzimage(4096), None, LinuxDevices::default()).unwrap();
        assert_eq!(machine.mem.read_u8(ACPI_MADT_GPA + 44 + 31 * 8 + 3).unwrap(), 31);
        let write = |reg, data| exit(VcpuExitReason::MmioWrite, LAPIC_BASE + reg, 4, data, true);
        for (reg, data) in [(LAPIC_ICR_HI, 31 << 24), (LAPIC_ICR_LO, 0x4500), (LAPIC_ICR_LO, 0x4607), (LAPIC_ICR_LO, 0x4608)] {
            hv.push_exit(0, write(reg, data));
        }
        for (reg, data) in [(LAPIC_SVR, 0x1FF), (LAPIC_LVT_TIMER, 0x42), (LAPIC_TIMER_ICR, 100)] {
            hv.push_exit(31, write(reg, data));
        }
        let (bus, mut cpus) = machine.into_smp(&mut hv).unwrap();
        for _ in 0..4 {
            assert_eq!(cpus[0].run_once(|| 0).unwrap(), VcpuStep::Continue);
        }
        let ap = &mut cpus[31];
        for _ in 0..3 {
            assert_eq!(ap.run_once(|| 10).unwrap(), VcpuStep::Continue);
        }
        assert_eq!(ap.handle.get_sregs().unwrap().cs.base, 0x7000);
        assert_eq!(ap.run_once(|| 10).unwrap(), VcpuStep::Halted { wake_at_ns: Some(210) });
        assert_eq!(bus.tick(209), Some(210));
        assert_eq!(bus.wake[31].state.load(Ordering::Acquire), Wake::PARKED);
        assert_eq!(bus.tick(210), None);
        assert_eq!(bus.wake[31].state.load(Ordering::Acquire), Wake::PENDING);
        ap.run_once(|| 210).unwrap();
        assert_eq!(lock(&bus.irq).chip.lapic_read(31, LAPIC_ISR + 0x20, 210), 1 << 2);
        bus.stop();
        assert_eq!(ap.run_once(|| 211).unwrap(), VcpuStep::Shutdown);
    }

    #[test]
    fn block_worker_notification_reaches_a_halted_cpu_without_another_exit() {
        use crate::virtio_blk::{VecBlockBackend, VIRTIO_BLK_T_FLUSH};
        use crate::virtio_mmio::test_driver::bring_up;
        let mut hv = MockHypervisor::new(1);
        let cfg = LinuxVmConfig { ram_bytes: 256 << 20, ..LinuxVmConfig::default() };
        let disks = LinuxDevices { data_disk: Some(Box::new(VecBlockBackend::default())), ..LinuxDevices::default() };
        let mut m = LinuxMachine::new(&mut hv, &cfg, &bzimage(4096), None, disks).unwrap();
        let slot = DeviceSlot::BlkData;
        let mut q = bring_up(m.blk_data.as_mut().unwrap(), &mut m.mem, 1, 0x400_0000).remove(0);
        let header = 0x410_0000;
        m.mem.write_u32(header, VIRTIO_BLK_T_FLUSH).unwrap();
        let head = q.push(&mut m.mem, &[(header, 16, false), (header + 16, 1, true)]);
        m.irq.lapic_write(0, LAPIC_SVR, 0x1FF, 0);
        m.irq.ioapic_write(0, 0x10 + 2 * slot.gsi());
        m.irq.ioapic_write(0x10, 0x61);
        hv.push_exit(0, exit(VcpuExitReason::MmioWrite, slot.gpa() + reg::QUEUE_NOTIFY, 4, 0, true));
        let (bus, mut cpus) = m.into_smp(&mut hv).unwrap();
        assert_eq!(cpus[0].run_once(|| 0).unwrap(), VcpuStep::Continue);
        assert!(matches!(cpus[0].run_once(|| 0).unwrap(), VcpuStep::Halted { .. }));
        assert!(bus.notifier().wait(std::time::Duration::ZERO));
        bus.poll_devices();
        assert!(bus.notifier().wait(std::time::Duration::from_millis(500)));
        bus.poll_devices();
        assert_eq!(q.pop_used(&bus.vsock().mem), Some((head, 1)));
        assert_eq!(bus.wake[0].state.load(Ordering::Acquire), Wake::PENDING);
        cpus[0].run_once(|| 1).unwrap();
        assert_eq!(lock(&bus.irq).chip.lapic_read(0, LAPIC_ISR + 0x30, 1), 1 << 1);
    }

    #[test]
    fn concurrent_vcpus_deliver_ipi_to_the_halted_ap() {
        use crate::irqchip::{LAPIC_ICR_HI, LAPIC_ICR_LO, LAPIC_IRR};
        use VcpuExitReason::{Hlt, MmioWrite};
        let cfg = LinuxVmConfig { ram_bytes: 256 << 20, vcpu_count: 2, ..LinuxVmConfig::default() };
        let mut hv = MockHypervisor::new(2);
        let machine = LinuxMachine::new(&mut hv, &cfg, &bzimage(4096), None, LinuxDevices::default()).unwrap();
        let write = |reg, data| exit(MmioWrite, LAPIC_BASE + reg, 4, data, true);
        hv.push_exit(0, write(LAPIC_ICR_HI, 1 << 24));
        hv.push_exit(0, write(LAPIC_ICR_LO, 0x4500));
        hv.push_exit(0, write(LAPIC_ICR_LO, 0x469A));
        hv.push_exit(0, write(LAPIC_ICR_LO, 0x51));
        hv.push_exit(1, write(LAPIC_SVR, 0x1FF));
        hv.push_exit(1, exit(Hlt, 0, 0, 0, true));
        let (bus, mut cpus) = machine.into_smp(&mut hv).unwrap();
        assert!(hv.take_vcpu(1).is_err());
        let mut ap = cpus.pop().unwrap();
        let mut bsp = cpus.pop().unwrap();
        let (halted, ready) = std::sync::mpsc::channel();
        let (delivered, done) = std::sync::mpsc::channel();
        let timeout = std::time::Duration::from_millis(500);
        let other = std::thread::spawn(move || {
            // Race INIT/SIPI with the AP's first step, including an early kick.
            loop {
                match ap.run_once(|| 0).unwrap() {
                    VcpuStep::WaitingForSipi => ap.wait(),
                    VcpuStep::Continue => {}
                    VcpuStep::Halted { .. } => break,
                    step => panic!("unexpected AP step {step:?}"),
                }
            }
            assert_eq!(ap.handle.get_sregs().unwrap().cs.base, 0x9A000);
            halted.send(()).unwrap();
            ap.wait();
            assert_eq!(lock(&ap.bus.irq).chip.lapic_read(1, LAPIC_IRR + 0x20, 1), 1 << 17);
            ap.run_once(|| 1).unwrap();
            delivered.send(()).unwrap();
        });
        for _ in 0..3 {
            assert_eq!(bsp.run_once(|| 0).unwrap(), VcpuStep::Continue);
        }
        ready.recv_timeout(timeout).unwrap();
        assert_eq!(bsp.run_once(|| 1).unwrap(), VcpuStep::Continue);
        done.recv_timeout(timeout).unwrap();
        other.join().unwrap();
        assert_eq!(lock(&bus.irq).chip.lapic_read(1, LAPIC_ISR + 0x20, 1), 1 << 17);
        assert_eq!(lock(&bus.irq).chip.lapic_read(0, LAPIC_ISR + 0x20, 1), 0);
    }

    #[test]
    fn machine_routes_exits_to_devices_and_injects_irqs() {
        let mut hv = MockHypervisor::new(8);
        let cfg = LinuxVmConfig { ram_bytes: 256 << 20, vcpu_count: 2, ..LinuxVmConfig::default() };
        let kernel = bzimage(4096);
        let mut m = LinuxMachine::new(&mut hv, &cfg, &kernel, None, LinuxDevices::default()).unwrap();
        assert_eq!(hv.mapped, vec![(0, 256 << 20, VM_MEM_READ | VM_MEM_WRITE | VM_MEM_EXEC)], "low RAM mapped RWX");
        assert_eq!(hv.vcpus[0].regs.rip, 0x100_0200, "BSP at the kernel entry");
        assert_eq!(hv.vcpus.len(), 2);
        assert!(m.net.is_none() && m.blk_root.is_none() && m.console.is_some(), "devices follow the config");
        assert_eq!(m.run_vcpu_once(&mut hv, 1, 0).unwrap(), VcpuStep::WaitingForSipi, "AP waits for SIPI");

        let sunk = Arc::new(Mutex::new(Vec::new()));
        let sink = sunk.clone();
        m.serial.set_tx_sink(Box::new(move |b| sink.lock().unwrap().extend_from_slice(b)));
        use VcpuExitReason::{Cpuid, Hlt, IoIn, IoOut, IrqWindowOpen, MmioRead, MmioWrite};
        let script = [
            exit(IoOut, 0x3F8, 1, u64::from(b'h'), false),
            exit(MmioRead, DeviceSlot::Vsock.gpa(), 4, 0, false),
            exit(MmioRead, DeviceSlot::Vsock.gpa() + 8, 4, 0, false),
            exit(MmioRead, DeviceSlot::Console.gpa() + 8, 4, 0, false),
            exit(MmioRead, DeviceSlot::Net.gpa(), 4, 0, false),
            exit(Cpuid, 0x4000_0000, 0, 0, false),
            exit(IoIn, 0x608, 4, 0, false),
            exit(IoIn, 0xCFC, 4, 0, false),
        ];
        for e in script {
            hv.push_exit(0, e);
        }
        for _ in 0..script.len() {
            assert_eq!(m.run_vcpu_once(&mut hv, 0, 1_000_000_000).unwrap(), VcpuStep::Continue);
        }
        assert_eq!(sunk.lock().unwrap().as_slice(), b"h", "port 0x3F8 reached the UART");

        // Route COM1 (GSI 4) to vector 0x34 on APIC 0, enable the LAPIC, enable THRE: the
        // guest is not interruptible, so the VMM asks for a window, then injects.
        let entries_before = hv.vcpus[0].entries.len();
        for e in [
            exit(MmioWrite, IOAPIC_BASE, 4, 0x18, false),
            exit(MmioWrite, IOAPIC_BASE + 0x10, 4, 0x34, false),
            exit(MmioWrite, LAPIC_BASE + LAPIC_SVR, 4, 0x1FF, false),
            exit(IoOut, 0x3F9, 1, 0x02, false),
            exit(IrqWindowOpen, 0, 0, 0, true),
            exit(Hlt, 0, 0, 0, true),
        ] {
            hv.push_exit(0, e);
        }
        for _ in 0..5 {
            assert_eq!(m.run_vcpu_once(&mut hv, 0, 2_000_000_000).unwrap(), VcpuStep::Continue);
        }
        // Each read exit is completed on the next entry (exit k -> entry k + 1).
        let completions: Vec<(u8, u64)> = hv.vcpus[0].entries[2..9].iter().map(|e| (e.complete_pending, e.data)).collect();
        assert_eq!(completions[0], (1, u64::from(MMIO_MAGIC)), "VirtIO magic");
        assert_eq!(completions[1], (1, u64::from(VIRTIO_ID_VSOCK)), "slot 0 is vsock");
        assert_eq!(completions[2], (1, u64::from(VIRTIO_ID_CONSOLE)), "slot 1 is the console");
        assert_eq!(completions[3], (1, 0xFFFF_FFFF), "no net device: all ones");
        let cpuid = completions[4];
        assert_eq!((cpuid.0, cpuid.1 as u32, &(((cpuid.1 >> 32) as u32).to_le_bytes())), (1, 0x4000_0001, b"Make"), "hypervisor leaf");
        assert_eq!(completions[5], (1, 3_579_545), "PM timer at 1 s");
        assert_eq!(completions[6], (1, 0xFFFF_FFFF), "PCI config with the enable bit clear reads all ones");
        assert_eq!(hv.vcpus[0].entries[entries_before + 4].request_irq_window, 1, "IRQ window requested while IF=0");
        assert!(hv.vcpus[0].injected.is_empty(), "nothing injected before the window");
        let step = m.run_vcpu_once(&mut hv, 0, 2_000_000_000).unwrap();
        assert_eq!(hv.vcpus[0].injected.iter().map(|i| i.vector).collect::<Vec<_>>(), [0x34], "UART interrupt injected once the window opened");
        assert_eq!(m.irq.lapic_read(0, LAPIC_ISR + 0x10, 0), 1 << 20, "0x34 in service");
        assert!(matches!(step, VcpuStep::Halted { .. }), "HLT with nothing pending halts");

        // SIPI starts the AP in real mode at vector << 12.
        hv.push_exit(0, exit(MmioWrite, LAPIC_BASE + 0x310, 4, 1 << 24, false));
        hv.push_exit(0, exit(MmioWrite, LAPIC_BASE + 0x300, 4, 0x4500, false));
        hv.push_exit(0, exit(MmioWrite, LAPIC_BASE + 0x300, 4, 0x469A, false));
        m.vcpus[0].power = Power::Running; // as if woken
        for _ in 0..3 {
            m.run_vcpu_once(&mut hv, 0, 3_000_000_000).unwrap();
        }
        assert_ne!(m.run_vcpu_once(&mut hv, 1, 3_000_000_000).unwrap(), VcpuStep::WaitingForSipi, "AP running after SIPI");
        assert_eq!((hv.vcpus[1].sregs.cs.selector, hv.vcpus[1].sregs.cs.base), (0x9A00, 0x9A000), "AP in real mode at the SIPI page");

        // ACPI S5 through PM1a_CNT.SLP_EN stops every vCPU.
        hv.push_exit(0, exit(IoOut, u64::from(PM1A_CNT_PORT), 2, u64::from(PM1_SLP_EN | (5 << 10)), true));
        assert_eq!(m.run_vcpu_once(&mut hv, 0, 4_000_000_000).unwrap(), VcpuStep::Shutdown);
        assert_eq!(m.run_vcpu_once(&mut hv, 1, 4_000_000_000).unwrap(), VcpuStep::Shutdown);
    }
}
