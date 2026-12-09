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
//! Performance: an exit costs one bus lookup (a few range compares) plus the device's own
//! work; `poll_devices` reads one avail index per queue. Nothing allocates per exit except
//! the IOAPIC's delivery list when an interrupt fires.

use crate::boot_linux::{load_linux, LinuxBootSpec, PM1A_CNT_PORT, PM1A_EVT_PORT, RESET_PORT};
use crate::guest_mem::{GuestMemory, RamLayout, ECAM_BASE, ECAM_SIZE, HIGH_RAM_START, IOAPIC_BASE, LAPIC_BASE};
use crate::irqchip::IrqChip;
use crate::pci::PciHost;
use crate::serial::{Uart16550, COM1_BASE, COM1_GSI};
use crate::virtio_blk::{BlockBackend, VirtioBlkDevice};
use crate::virtio_console::VirtioConsoleDevice;
use crate::virtio_fs::{FsBackend, VirtioFsDevice, FS_TAG};
use crate::virtio_mmio::{DeviceSlot, MmioDevice, VirtioMmio};
use crate::virtio_net::{default_net_config, NetPolicy, VirtioNetDevice};
use crate::virtio_vsock::{VirtioVsockDevice, VSOCK_GUEST_CID};
use crate::{HypervisorBackend, VmmError};
use makepad_os_core::hv::{IrqInject, VcpuDtable, VcpuExitReason, VcpuRegs, VcpuRunState, VcpuSegment, VcpuSregs, IRQ_KIND_INTR, IRQ_KIND_NMI, VM_MEM_EXEC, VM_MEM_READ, VM_MEM_WRITE};

const MSR_APIC_BASE: u32 = 0x1B;
const APIC_BASE_X2APIC: u64 = 1 << 10;
const APIC_BASE_BSP: u64 = 1 << 8;
const PM1_SLP_EN: u32 = 1 << 13;
const PM1_SCI_EN: u32 = 1;
/// `"MakepadOSVMM"` in CPUID leaf 0x4000_0000's EBX, ECX, EDX.
const HV_SIGNATURE: &[u8; 12] = b"MakepadOSVMM";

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

type Blk = VirtioMmio<VirtioBlkDevice<Box<dyn BlockBackend>>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Power {
    Running,
    Halted,
    WaitForSipi,
}

struct VcpuState {
    run: VcpuRunState,
    power: Power,
    ready_for_irq: bool,
    apic_base: u64,
}

/// What one turn of a vCPU ended in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VcpuStep {
    /// Run it again.
    Continue,
    /// `HLT`: run it again when an interrupt is due (at the latest at `wake_at_ns`, or when
    /// the host pushes data to a device).
    Halted { wake_at_ns: Option<u64> },
    /// An application processor not started yet.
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
    vcpus: Vec<VcpuState>,
    vcpu_count: u32,
    stop: Option<VcpuStep>,
    pm1_status: u16,
    pm1_enable: u16,
    pm1_control: u16,
    /// MSR accesses nobody models (read as 0, writes dropped).
    pub unhandled_msrs: u64,
}

impl LinuxMachine {
    pub fn new(backend: &mut dyn HypervisorBackend, cfg: &LinuxVmConfig, kernel: &[u8], initrd: Option<&[u8]>, devices: LinuxDevices) -> Result<Self, VmmError> {
        let caps = backend.caps()?;
        if caps.max_vcpus < cfg.vcpu_count || caps.backend == 0 {
            return Err(VmmError::Config("the hypervisor cannot run this many vCPUs"));
        }
        let layout = RamLayout::for_ram_bytes(cfg.ram_bytes);
        let mut mem = GuestMemory::new();
        let rwx = VM_MEM_READ | VM_MEM_WRITE | VM_MEM_EXEC;
        mem.add_slot(0, backend.map_ram(0, layout.low_end, rwx)?)?;
        if layout.high_len != 0 {
            mem.add_slot(HIGH_RAM_START, backend.map_ram(HIGH_RAM_START, layout.high_len, rwx)?)?;
        }
        let slots = cfg.device_slots(devices.root_disk.is_some(), devices.data_disk.is_some(), devices.fs.is_some());
        let mut vsock = VirtioMmio::new(VirtioVsockDevice::new(VSOCK_GUEST_CID));
        for port in crate::virtio_vsock::VSOCK_ALLOWED_PORTS {
            vsock.device_mut().listen(port);
        }
        let mut machine = Self {
            mem,
            irq: IrqChip::new(cfg.vcpu_count as usize),
            serial: Uart16550::new(),
            pci: PciHost::new(),
            vsock,
            console: cfg.enable_console.then(|| VirtioMmio::new(VirtioConsoleDevice::new())),
            blk_root: devices.root_disk.map(|d| VirtioMmio::new(VirtioBlkDevice::new(d, cfg.rootfs_read_only, "rootfs"))),
            blk_data: devices.data_disk.map(|d| VirtioMmio::new(VirtioBlkDevice::new(d, false, "data"))),
            fs: devices.fs.map(|fs| VirtioMmio::new(VirtioFsDevice::new(FS_TAG, fs))),
            net: cfg.enable_net.then(|| VirtioMmio::new(VirtioNetDevice::new(default_net_config(), cfg.net_policy))),
            vcpus: Vec::new(),
            vcpu_count: cfg.vcpu_count,
            stop: None,
            pm1_status: 0,
            pm1_enable: 0,
            pm1_control: 0,
            unhandled_msrs: 0,
        };
        let mmio: Vec<(u64, u32)> = slots.iter().map(|s| (s.gpa(), s.gsi())).collect();
        let spec = LinuxBootSpec { kernel, initrd, cmdline: &cfg.cmdline, ram_bytes: cfg.ram_bytes, vcpu_count: cfg.vcpu_count, virtio_mmio: &mmio };
        let loaded = load_linux(&mut machine.mem, &spec)?;
        for id in 0..cfg.vcpu_count {
            backend.create_vcpu(id)?;
            let bsp = id == 0;
            if bsp {
                backend.set_regs(id, &loaded.initial_regs)?;
                backend.set_sregs(id, &loaded.initial_sregs)?;
            }
            machine.vcpus.push(VcpuState {
                run: VcpuRunState::default(),
                power: if bsp { Power::Running } else { Power::WaitForSipi },
                ready_for_irq: false,
                apic_base: LAPIC_BASE | (1 << 11) | if bsp { APIC_BASE_BSP } else { 0 },
            });
        }
        Ok(machine)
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
    /// input, frames). Call it after feeding a device; the run loop calls it every turn.
    pub fn poll_devices(&mut self) {
        for slot in DeviceSlot::ALL {
            let (dev, mem) = self.device_and_mem(slot);
            if let Some(raised) = dev.map(|d| d.poll(mem)) {
                self.signal(slot, raised);
            }
        }
    }

    /// Updates a device's interrupt line after it may have raised it.
    fn signal(&mut self, slot: DeviceSlot, raised: bool) {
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

    fn pio_read(&mut self, port: u16, size: u8, now_ns: u64) -> u32 {
        let mask = if size >= 4 { u32::MAX } else { (1u32 << (8 * u32::from(size))) - 1 };
        let value = match port {
            p if (COM1_BASE..COM1_BASE + 8).contains(&p) => {
                let v = u32::from(self.serial.read(p - COM1_BASE));
                self.irq.set_irq_line(COM1_GSI, self.serial.irq_level());
                v
            }
            p if IrqChip::handles_port(p) => self.irq.pio_read(p, size, now_ns),
            p if PciHost::handles_port(p) => self.pci.pio_read(p, size),
            p if p == PM1A_EVT_PORT => u32::from(self.pm1_status) | (u32::from(self.pm1_enable) << 16),
            p if p == PM1A_EVT_PORT + 2 => u32::from(self.pm1_enable),
            // SMI_CMD is 0 in the FADT: ACPI is always on.
            p if p == PM1A_CNT_PORT => u32::from(self.pm1_control) | PM1_SCI_EN,
            _ => u32::MAX,
        };
        value & mask
    }

    fn pio_write(&mut self, port: u16, size: u8, value: u32, now_ns: u64) {
        match port {
            p if (COM1_BASE..COM1_BASE + 8).contains(&p) => {
                self.serial.write(p - COM1_BASE, value as u8);
                self.irq.set_irq_line(COM1_GSI, self.serial.irq_level());
            }
            p if IrqChip::handles_port(p) => self.irq.pio_write(p, value, now_ns),
            p if PciHost::handles_port(p) => self.pci.pio_write(p, size, value),
            p if p == PM1A_EVT_PORT => {
                self.pm1_status &= !(value as u16); // write 1 to clear
                if size >= 4 {
                    self.pm1_enable = (value >> 16) as u16;
                }
            }
            p if p == PM1A_EVT_PORT + 2 => self.pm1_enable = value as u16,
            p if p == PM1A_CNT_PORT => {
                self.pm1_control = (value & !PM1_SLP_EN) as u16;
                if value & PM1_SLP_EN != 0 {
                    self.stop = Some(VcpuStep::Shutdown);
                }
            }
            p if p == RESET_PORT && value & 0x04 != 0 => self.stop = Some(VcpuStep::Reset),
            0x64 if value as u8 == 0xFE => self.stop = Some(VcpuStep::Reset),
            _ => {}
        }
    }

    fn mmio_read(&mut self, vcpu: usize, gpa: u64, size: u8, now_ns: u64) -> u64 {
        let ones = if size >= 8 { u64::MAX } else { (1u64 << (8 * u32::from(size))) - 1 };
        let value = if (LAPIC_BASE..LAPIC_BASE + 0x1000).contains(&gpa) {
            u64::from(self.irq.lapic_read(vcpu, gpa - LAPIC_BASE, now_ns))
        } else if (IOAPIC_BASE..IOAPIC_BASE + 0x1000).contains(&gpa) {
            u64::from(self.irq.ioapic_read(gpa - IOAPIC_BASE))
        } else if (ECAM_BASE..ECAM_BASE + ECAM_SIZE).contains(&gpa) {
            self.pci.ecam_read(gpa - ECAM_BASE, size)
        } else if let Some((slot, offset)) = DeviceSlot::at(gpa) {
            self.device_and_mem(slot).0.map_or(u64::MAX, |d| d.mmio_read(offset, size))
        } else {
            u64::MAX
        };
        value & ones
    }

    fn mmio_write(&mut self, vcpu: usize, gpa: u64, size: u8, value: u64, now_ns: u64) {
        if (LAPIC_BASE..LAPIC_BASE + 0x1000).contains(&gpa) {
            self.irq.lapic_write(vcpu, gpa - LAPIC_BASE, value as u32, now_ns);
        } else if (IOAPIC_BASE..IOAPIC_BASE + 0x1000).contains(&gpa) {
            self.irq.ioapic_write(gpa - IOAPIC_BASE, value as u32);
        } else if (ECAM_BASE..ECAM_BASE + ECAM_SIZE).contains(&gpa) {
            self.pci.ecam_write(gpa - ECAM_BASE, size, value);
        } else if let Some((slot, offset)) = DeviceSlot::at(gpa) {
            let (dev, mem) = self.device_and_mem(slot);
            let raised = dev.map(|d| d.mmio_write(offset, size, value, mem));
            if let Some(raised) = raised {
                self.signal(slot, raised);
            }
        }
    }

    fn msr_read(&mut self, vcpu: usize, msr: u32, now_ns: u64) -> u64 {
        if msr == MSR_APIC_BASE {
            return self.vcpus[vcpu].apic_base;
        }
        self.irq.x2apic_msr_read(vcpu, msr, now_ns).unwrap_or_else(|| {
            self.unhandled_msrs += 1;
            0
        })
    }

    fn msr_write(&mut self, vcpu: usize, msr: u32, value: u64, now_ns: u64) {
        if msr == MSR_APIC_BASE {
            // The base stays at 0xFEE0_0000; enable, x2APIC mode and the BSP bit are kept.
            let state = &mut self.vcpus[vcpu];
            state.apic_base = LAPIC_BASE | (value & ((1 << 11) | APIC_BASE_X2APIC)) | (state.apic_base & APIC_BASE_BSP);
            if let Some(lapic) = self.irq.lapics.get_mut(vcpu) {
                lapic.set_x2apic(value & APIC_BASE_X2APIC != 0);
            }
        } else if !self.irq.x2apic_msr_write(vcpu, msr, value, now_ns) {
            self.unhandled_msrs += 1;
        }
    }

    /// The hypervisor's CPUID answer, patched: the hypervisor leaves, this vCPU's APIC id, the
    /// vCPU count, x2APIC on; TSC-deadline and MONITOR off (not modelled).
    fn cpuid(&self, vcpu: usize, leaf: u32, data: &mut u64, data_hi: &mut u64) {
        let (mut eax, mut ebx) = (*data as u32, (*data >> 32) as u32);
        let (mut ecx, mut edx) = (*data_hi as u32, (*data_hi >> 32) as u32);
        let sig = |i: usize| u32::from_le_bytes([HV_SIGNATURE[i], HV_SIGNATURE[i + 1], HV_SIGNATURE[i + 2], HV_SIGNATURE[i + 3]]);
        match leaf {
            1 => {
                ebx = (ebx & 0xFFFF) | ((self.vcpu_count & 0xFF) << 16) | ((vcpu as u32) << 24);
                ecx = (ecx | (1 << 31) | (1 << 21)) & !((1 << 24) | (1 << 3));
                edx |= 1 << 9;
            }
            0xB | 0x1F => edx = vcpu as u32,
            0x4000_0000 => (eax, ebx, ecx, edx) = (0x4000_0001, sig(0), sig(4), sig(8)),
            0x4000_0001..=0x4000_00FF => (eax, ebx, ecx, edx) = (0, 0, 0, 0),
            _ => {}
        }
        *data = u64::from(eax) | (u64::from(ebx) << 32);
        *data_hi = u64::from(ecx) | (u64::from(edx) << 32);
    }

    /// Acts on INIT and SIPI messages: an AP that got INIT waits; a SIPI starts it in real
    /// mode at `vector << 12`.
    fn startup_aps(&mut self, backend: &mut dyn HypervisorBackend) -> Result<(), VmmError> {
        for (vcpu, mode, vector) in std::mem::take(&mut self.irq.startup) {
            let Some(state) = self.vcpus.get_mut(vcpu).filter(|_| vcpu != 0) else { continue };
            match mode {
                5 => state.power = Power::WaitForSipi,
                6 if state.power == Power::WaitForSipi => {
                    backend.set_regs(vcpu as u32, &VcpuRegs { rflags: 0x2, ..VcpuRegs::default() })?;
                    backend.set_sregs(vcpu as u32, &real_mode_sregs(vector, state.apic_base))?;
                    state.power = Power::Running;
                    state.run = VcpuRunState::default();
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Runs `vcpu` once: timers, interrupt injection, guest entry, exit routing.
    pub fn run_vcpu_once(&mut self, backend: &mut dyn HypervisorBackend, vcpu: u32, now_ns: u64) -> Result<VcpuStep, VmmError> {
        let v = vcpu as usize;
        if v >= self.vcpus.len() {
            return Err(VmmError::Config("no such vCPU"));
        }
        self.startup_aps(backend)?;
        if let Some(stop) = self.stop {
            return Ok(stop);
        }
        if self.vcpus[v].power == Power::WaitForSipi {
            return Ok(VcpuStep::WaitingForSipi);
        }
        self.irq.tick(now_ns);
        self.poll_devices();

        let mut run = self.vcpus[v].run;
        let lapic = &mut self.irq.lapics[v];
        if lapic.nmi_pending {
            lapic.nmi_pending = false;
            backend.inject_irq(vcpu, &IrqInject { vector: 2, kind: IRQ_KIND_NMI, ..IrqInject::default() })?;
            self.vcpus[v].power = Power::Running;
        }
        if let Some(vector) = self.irq.next_pending_irq(v) {
            if self.vcpus[v].ready_for_irq {
                backend.inject_irq(vcpu, &IrqInject { vector, kind: IRQ_KIND_INTR, ..IrqInject::default() })?;
                self.irq.ack_irq(v, vector);
                self.vcpus[v].ready_for_irq = false;
            } else {
                run.request_irq_window = 1;
            }
            self.vcpus[v].power = Power::Running;
        }
        if self.vcpus[v].power == Power::Halted {
            return Ok(VcpuStep::Halted { wake_at_ns: self.irq.next_deadline() });
        }

        backend.run(vcpu, &mut run)?;
        self.vcpus[v].ready_for_irq = run.ready_for_irq != 0;
        run.complete_pending = 0;
        run.request_irq_window = 0;
        let (port, gpa, size) = (run.gpa_or_port as u16, run.gpa_or_port, run.access_size.clamp(1, 8));
        let step = match run.exit_reason {
            r if r == VcpuExitReason::IoIn as u32 => {
                run.data = u64::from(self.pio_read(port, size, now_ns));
                run.complete_pending = 1;
                VcpuStep::Continue
            }
            r if r == VcpuExitReason::IoOut as u32 => {
                self.pio_write(port, size, run.data as u32, now_ns);
                VcpuStep::Continue
            }
            r if r == VcpuExitReason::MmioRead as u32 => {
                run.data = self.mmio_read(v, gpa, size, now_ns);
                run.complete_pending = 1;
                VcpuStep::Continue
            }
            r if r == VcpuExitReason::MmioWrite as u32 => {
                self.mmio_write(v, gpa, size, run.data, now_ns);
                VcpuStep::Continue
            }
            r if r == VcpuExitReason::Cpuid as u32 => {
                let (mut data, mut data_hi) = (run.data, run.data_hi);
                self.cpuid(v, run.gpa_or_port as u32, &mut data, &mut data_hi);
                (run.data, run.data_hi, run.complete_pending) = (data, data_hi, 1);
                VcpuStep::Continue
            }
            r if r == VcpuExitReason::Rdmsr as u32 => {
                run.data = self.msr_read(v, run.gpa_or_port as u32, now_ns);
                run.complete_pending = 1;
                VcpuStep::Continue
            }
            r if r == VcpuExitReason::Wrmsr as u32 => {
                self.msr_write(v, run.gpa_or_port as u32, run.data, now_ns);
                VcpuStep::Continue
            }
            r if r == VcpuExitReason::Hlt as u32 => {
                if self.irq.next_pending_irq(v).is_some() {
                    VcpuStep::Continue
                } else {
                    self.vcpus[v].power = Power::Halted;
                    VcpuStep::Halted { wake_at_ns: self.irq.next_deadline() }
                }
            }
            r if r == VcpuExitReason::Shutdown as u32 => {
                self.stop = Some(VcpuStep::Shutdown);
                VcpuStep::Shutdown
            }
            r if r == VcpuExitReason::InternalError as u32 => VcpuStep::Failed { raw_exit_code: run.raw_exit_code },
            _ => VcpuStep::Continue,
        };
        self.vcpus[v].run = run;
        Ok(self.stop.unwrap_or(step))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boot_linux::tests::bzimage;
    use crate::irqchip::{LAPIC_ISR, LAPIC_SVR};
    use crate::virtio_mmio::{MMIO_MAGIC, VIRTIO_ID_CONSOLE, VIRTIO_ID_VSOCK};
    use crate::MockHypervisor;
    use std::sync::{Arc, Mutex};

    fn exit(reason: VcpuExitReason, gpa_or_port: u64, size: u8, data: u64, ready: bool) -> VcpuRunState {
        VcpuRunState { exit_reason: reason as u32, gpa_or_port, access_size: size, data, ready_for_irq: u8::from(ready), ..VcpuRunState::default() }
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
