//! The arm64 Linux machine on the mock hypervisor, cold boot to power-off: the guest's side of
//! each exit is scripted as the MakepadOS hypervisor reports it, and the VMM's answer is what
//! the next entry carries back (a completion's `data`, the `VCPU_ARM64_*` lines).
#![forbid(unsafe_code)]

use makepad_os_core::arm64::{icc_sgi1r, ImageHeader, IMAGE_FLAGS_4K_ANYWHERE, PSCI_AFFINITY_INFO_64, PSCI_CPU_OFF,
    PSCI_CPU_ON_64, PSCI_FEATURES, PSCI_SYSTEM_OFF, PSCI_SYSTEM_RESET, PSCI_VERSION};
use makepad_os_core::dtb::DtbView;
use makepad_os_core::hv::{sysreg_key, VcpuExitReason, VcpuRegsArm64, VcpuRunState, VCPU_ARM64_VIRQ, VCPU_ARM64_VTIMER_MASKED,
    VM_MEM_EXEC, VM_MEM_READ, VM_MEM_WRITE};
use makepad_os_vmm::boot_linux_arm64::{GICD_BASE, GICR_BASE, RAM_BASE, UART_BASE, VIRTIO_BASE};
use makepad_os_vmm::machine::{LinuxDevices, LinuxMachineArm64, LinuxVmConfig, VcpuStep};
use makepad_os_vmm::virtio_blk::VecBlockBackend;
use makepad_os_vmm::virtio_mmio::{reg, status, MMIO_MAGIC, VIRTIO_ID_BLOCK, VIRTIO_ID_CONSOLE, VIRTIO_ID_VSOCK};
use makepad_os_vmm::{HvBackendKind, MockHypervisor, VmmError};

const COUNTER_HZ: u64 = 24_000_000;
const RAM: u64 = 256 << 20;
const DTB: u64 = RAM_BASE + (4 << 20);
const HVC: u64 = (0x16 << 26) | (1 << 25);
const SMC: u64 = (0x17 << 26) | (1 << 25);
const SGI_FRAME: u64 = 0x1_0000;
const GICR_STRIDE: u64 = 0x2_0000;
// Interrupt ids: the UART, the vsock slot and an SGI.
const UART_IRQ: u64 = 36;
const VSOCK_IRQ: u64 = 37;
const IPI: u64 = 1;
const VTIMER: u64 = 27;
// GICv3 CPU interface registers as (CRn, CRm, op2) with op0 = 3, op1 = 0.
const ICC_PMR: (u8, u8, u8) = (4, 6, 0);
const ICC_IAR1: (u8, u8, u8) = (12, 12, 0);
const ICC_EOIR1: (u8, u8, u8) = (12, 12, 1);
const ICC_SGI1R: (u8, u8, u8) = (12, 11, 5);
const ICC_CTLR: (u8, u8, u8) = (12, 12, 4);
const ICC_SRE: (u8, u8, u8) = (12, 12, 5);
const ICC_IGRPEN0: (u8, u8, u8) = (12, 12, 6);
const ICC_IGRPEN1: (u8, u8, u8) = (12, 12, 7);

/// A 3 MiB kernel that starts with the EFI stub's `MZ` instruction, as distribution kernels do.
fn kernel() -> Vec<u8> {
    let mut image = ImageHeader { code0: 0x9100_5a4d, text_offset: 0, image_size: 3 << 20, flags: IMAGE_FLAGS_4K_ANYWHERE }.encode().to_vec();
    image.extend_from_slice(&0xd503_207fu32.to_le_bytes());
    image
}

fn exit(reason: VcpuExitReason) -> VcpuRunState {
    VcpuRunState { exit_reason: reason as u32, ..VcpuRunState::default() }
}

fn mmio(reason: VcpuExitReason, gpa: u64, size: u8, data: u64) -> VcpuRunState {
    VcpuRunState { gpa_or_port: gpa, access_size: size, data, ..exit(reason) }
}

fn sysreg((crn, crm, op2): (u8, u8, u8), read: bool, value: u64) -> VcpuRunState {
    let esr = (0x18 << 26) | (1 << 25) | (3 << 20) | (u64::from(op2) << 17) | (u64::from(crn) << 10)
        | (5 << 5) | (u64::from(crm) << 1) | u64::from(read);
    VcpuRunState { gpa_or_port: u64::from(sysreg_key(3, 0, crn, crm, op2)), access_size: 8, data: value, raw_exit_code: esr, ..exit(VcpuExitReason::SysRegTrap) }
}

struct Guest {
    hv: MockHypervisor,
    machine: LinuxMachineArm64,
    now_ns: u64,
}

impl Guest {
    fn boot(cpus: u32, devices: LinuxDevices) -> Self {
        let mut hv = MockHypervisor::new(cpus);
        hv.caps.backend = HvBackendKind::Arm64El2 as u32;
        let cfg = LinuxVmConfig { ram_bytes: RAM, vcpu_count: cpus, cmdline: "console=ttyS0 earlycon".into(), ..LinuxVmConfig::default() };
        let machine = LinuxMachineArm64::new(&mut hv, &cfg, &kernel(), Some(b"initramfs"), devices, COUNTER_HZ).unwrap();
        Self { hv, machine, now_ns: 0 }
    }

    fn step(&mut self, cpu: u32, exit: VcpuRunState) -> VcpuStep {
        self.hv.push_exit(cpu, exit);
        self.machine.run_vcpu_once(&mut self.hv, cpu, self.now_ns).unwrap()
    }

    fn entries(&self, cpu: u32) -> usize {
        self.hv.vcpus[cpu as usize].entries.len()
    }

    /// The guest takes `exit`, then the VMM's answer comes back on the next entry.
    fn call(&mut self, cpu: u32, exit_with: VcpuRunState) -> VcpuRunState {
        assert_eq!(self.step(cpu, exit_with), VcpuStep::Continue);
        assert_eq!(self.step(cpu, exit(VcpuExitReason::Interrupted)), VcpuStep::Continue);
        *self.hv.vcpus[cpu as usize].entries.last().unwrap()
    }

    /// The `VCPU_ARM64_*` lines of the latest entry.
    fn lines(&self, cpu: u32) -> u8 {
        self.hv.vcpus[cpu as usize].entries.last().unwrap().request_irq_window
    }

    fn read(&mut self, cpu: u32, gpa: u64, size: u8) -> u64 {
        let entry = self.call(cpu, mmio(VcpuExitReason::MmioRead, gpa, size, 0));
        assert_eq!(entry.complete_pending, 1);
        entry.data
    }

    fn write(&mut self, cpu: u32, gpa: u64, size: u8, value: u64) {
        assert_eq!(self.call(cpu, mmio(VcpuExitReason::MmioWrite, gpa, size, value)).complete_pending, 0);
    }

    fn mrs(&mut self, cpu: u32, reg: (u8, u8, u8)) -> u64 {
        let entry = self.call(cpu, sysreg(reg, true, 0));
        assert_eq!(entry.complete_pending, 1);
        entry.data
    }

    fn msr(&mut self, cpu: u32, reg: (u8, u8, u8), value: u64) {
        assert_eq!(self.call(cpu, sysreg(reg, false, value)).complete_pending, 0);
    }

    /// An SMCCC call with function id `x[0]`; returns X0.
    fn smccc(&mut self, cpu: u32, esr: u64, x: [u64; 4]) -> u64 {
        let call = VcpuRunState { gpa_or_port: x[0], data: x[1], data_hi: x[2], raw_exit_info1: x[3], raw_exit_code: esr, ..exit(VcpuExitReason::Hvc) };
        let call = if esr == SMC { VcpuRunState { exit_reason: VcpuExitReason::Smc as u32, ..call } } else { call };
        let entry = self.call(cpu, call);
        assert_eq!(entry.complete_pending, 1);
        entry.data
    }

    fn psci(&mut self, cpu: u32, function: u32, a: u64, b: u64, c: u64) -> u64 {
        self.smccc(cpu, HVC, [u64::from(function), a, b, c])
    }

    /// Group 1 on, priority mask 0xf0 and the private interrupts `ppis` enabled.
    fn cpu_interface(&mut self, cpu: u32, ppis: u64) {
        let sgi_frame = GICR_BASE + u64::from(cpu) * GICR_STRIDE + SGI_FRAME;
        self.write(cpu, sgi_frame + 0x80, 4, 0xffff_ffff);
        self.write(cpu, sgi_frame + 0x100, 4, ppis);
        self.msr(cpu, ICC_PMR, 0xf0);
        self.msr(cpu, ICC_IGRPEN1, 1);
    }

    /// Takes the interrupt the GIC signals and deactivates it.
    fn take_irq(&mut self, cpu: u32) -> u64 {
        assert_ne!(self.lines(cpu) & VCPU_ARM64_VIRQ, 0);
        let irq = self.mrs(cpu, ICC_IAR1);
        self.msr(cpu, ICC_EOIR1, irq);
        irq
    }

    /// Runs `cpu` (halted until now, or past an exit that raised an interrupt) and takes the
    /// interrupt it enters with.
    fn wake_and_take(&mut self, cpu: u32) -> u64 {
        assert_ne!(self.call(cpu, exit(VcpuExitReason::Interrupted)).request_irq_window & VCPU_ARM64_VIRQ, 0);
        self.take_irq(cpu)
    }
}

#[test]
fn arm64_linux_cold_boot_on_the_mock_hypervisor() {
    let devices = LinuxDevices { root_disk: Some(Box::new(VecBlockBackend::new(vec![0; 1 << 20]))), ..LinuxDevices::default() };
    let mut g = Guest::boot(2, devices);

    // RAM is one slot, vCPU 0 enters the kernel with X0 = the device tree, vCPU 1 waits.
    assert_eq!(g.hv.mapped, [(RAM_BASE, RAM, VM_MEM_READ | VM_MEM_WRITE | VM_MEM_EXEC)]);
    let regs = g.hv.vcpus[0].regs_arm64;
    assert_eq!((regs.pc, regs.x[0], regs.pstate, regs.mpidr_el1), (RAM_BASE, DTB, 0x3c5, 0x8000_0000));
    assert_eq!(g.hv.vcpus[1].regs_arm64, VcpuRegsArm64::default());
    assert_eq!(g.machine.mem.read_u32(RAM_BASE).unwrap(), 0x9100_5a4d);
    let mut blob = vec![0; 0x1_0000];
    g.machine.mem.read_bytes(DTB, &mut blob).unwrap();
    let tree = DtbView::parse(&blob).unwrap();
    assert_eq!(tree.chosen_bootargs(), Some("console=ttyS0 earlycon"));
    let (start, end) = tree.chosen_initrd().unwrap();
    let mut initrd = vec![0; (end - start) as usize];
    g.machine.mem.read_bytes(start, &mut initrd).unwrap();
    assert_eq!(initrd, b"initramfs");
    let mut ids = [u64::MAX; 2];
    assert_eq!(tree.collect_cpu_mpidrs(&mut ids), 2);
    let mut virtio = Vec::new();
    tree.find_node(|n| {
        if n.is_compatible("virtio,mmio") {
            virtio.push((n.reg(0).unwrap().0, tree.interrupts(n).next().unwrap().gic_intid().unwrap()));
        }
        false
    });
    // The vsock, console and root disk slots; no data disk, file system or network.
    assert_eq!(virtio, [(VIRTIO_BASE, 37), (VIRTIO_BASE + 0x1000, 38), (VIRTIO_BASE + 0x2000, 39)]);

    // PSCI 1.0 over HVC and SMC.
    assert_eq!(g.psci(0, PSCI_VERSION, 0, 0, 0), 0x1_0000);
    assert_eq!(g.smccc(0, SMC, [u64::from(PSCI_VERSION), 0, 0, 0]), 0x1_0000);
    assert_eq!(g.psci(0, PSCI_FEATURES, u64::from(PSCI_CPU_ON_64), 0, 0), 0);
    assert_eq!(g.psci(0, PSCI_FEATURES, 0x8000_0000, 0, 0) as i64, -1); // SMCCC_VERSION
    assert_eq!(g.psci(0, 0xc400_0001, 0, 0, 0) as i64, -1); // CPU_SUSPEND
    assert_eq!(g.smccc(0, HVC | 1, [u64::from(PSCI_VERSION), 0, 0, 0]) as i64, -1); // not SMCCC

    // The GICv3 as Linux probes and enables it.
    assert_eq!(g.read(0, GICD_BASE + 0xffe8, 4), 0x30);
    assert_eq!(g.read(0, GICD_BASE + 4, 4), 1);
    g.write(0, GICD_BASE, 4, 0x13);
    assert_eq!(g.read(0, GICR_BASE + 0xffe8, 4), 0x30);
    assert_eq!(g.read(0, GICR_BASE + 8, 8), 0);
    assert_eq!(g.read(0, GICR_BASE + GICR_STRIDE + 8, 8), 0x1_0000_0110);
    g.write(0, GICD_BASE + 0x84, 4, 0xffff_ffff);
    g.write(0, GICD_BASE + 0x104, 4, (1 << (UART_IRQ - 32)) | (1 << (VSOCK_IRQ - 32)));
    assert_eq!(g.mrs(0, ICC_SRE), 1);
    assert_eq!(g.mrs(0, ICC_CTLR), 0);
    g.cpu_interface(0, (1 << VTIMER) | (1 << IPI));
    assert_eq!(g.mrs(0, ICC_PMR), 0xf0);
    assert_eq!(g.mrs(0, ICC_IAR1), 1023);
    assert_eq!(g.lines(0), 0);

    // Console output, then the UART's transmit interrupt.
    g.write(0, UART_BASE, 4, u64::from(b'O'));
    g.write(0, UART_BASE, 4, u64::from(b'K'));
    assert_eq!(g.machine.serial.take_tx(), b"OK");
    g.write(0, UART_BASE + 4, 4, 0x02); // IER: THRE
    assert_eq!(g.lines(0), VCPU_ARM64_VIRQ);
    assert_eq!(g.mrs(0, ICC_IAR1), UART_IRQ);
    assert_eq!(g.read(0, UART_BASE + 8, 4) & 0x0f, 0x02); // IIR: THRE, now cleared
    g.msr(0, ICC_EOIR1, UART_IRQ);
    assert_eq!(g.lines(0), 0);

    // VirtIO-MMIO: the devices in their slots and vsock's feature negotiation.
    assert_eq!(g.read(0, VIRTIO_BASE + reg::MAGIC, 4) as u32, MMIO_MAGIC);
    assert_eq!(g.read(0, VIRTIO_BASE + reg::VERSION, 4), 2);
    assert_eq!(g.read(0, VIRTIO_BASE + reg::DEVICE_ID, 4) as u32, VIRTIO_ID_VSOCK);
    assert_eq!(g.read(0, VIRTIO_BASE + 0x1000 + reg::DEVICE_ID, 4) as u32, VIRTIO_ID_CONSOLE);
    assert_eq!(g.read(0, VIRTIO_BASE + 0x2000 + reg::DEVICE_ID, 4) as u32, VIRTIO_ID_BLOCK);
    assert_eq!(g.read(0, VIRTIO_BASE + 0x3000 + reg::MAGIC, 4), 0); // no data disk
    let negotiated = u64::from(status::ACKNOWLEDGE | status::DRIVER);
    g.write(0, VIRTIO_BASE + reg::STATUS, 4, negotiated);
    let mut features = [0; 2];
    for (sel, half) in features.iter_mut().enumerate() {
        g.write(0, VIRTIO_BASE + reg::DEVICE_FEATURES_SEL, 4, sel as u64);
        *half = g.read(0, VIRTIO_BASE + reg::DEVICE_FEATURES, 4);
        g.write(0, VIRTIO_BASE + reg::DRIVER_FEATURES_SEL, 4, sel as u64);
        g.write(0, VIRTIO_BASE + reg::DRIVER_FEATURES, 4, *half);
    }
    assert_ne!(features[1] & 1, 0, "VIRTIO_F_VERSION_1");
    g.write(0, VIRTIO_BASE + reg::STATUS, 4, negotiated | u64::from(status::FEATURES_OK));
    assert_ne!(g.read(0, VIRTIO_BASE + reg::STATUS, 4) as u32 & status::FEATURES_OK, 0);

    // The virtual timer fires: its interrupt is delivered and holds the timer masked until EOI.
    assert_eq!(g.call(0, exit(VcpuExitReason::VtimerActivated)).request_irq_window, VCPU_ARM64_VIRQ | VCPU_ARM64_VTIMER_MASKED);
    assert_eq!(g.mrs(0, ICC_IAR1), VTIMER);
    assert_eq!(g.lines(0), VCPU_ARM64_VTIMER_MASKED);
    g.msr(0, ICC_EOIR1, VTIMER);
    assert_eq!(g.lines(0), 0);

    // vCPU 1 comes up with PSCI CPU_ON, takes an SGI from vCPU 0 and powers off.
    let entry = RAM_BASE + 0x40;
    assert_eq!(g.machine.run_vcpu_once(&mut g.hv, 1, 0).unwrap(), VcpuStep::WaitingForSipi);
    assert_eq!(g.entries(1), 0);
    assert_eq!(g.psci(0, PSCI_AFFINITY_INFO_64, 1, 0, 0), 1);
    assert_eq!(g.psci(0, PSCI_CPU_ON_64, 1, 0x1000, 0) as i64, -9);
    assert_eq!(g.psci(0, PSCI_CPU_ON_64, 1, entry, 0x77), 0);
    assert_eq!(g.psci(0, PSCI_CPU_ON_64, 1, entry, 0x77) as i64, -5);
    assert_eq!(g.psci(0, PSCI_CPU_ON_64, 0, entry, 0) as i64, -4);
    assert_eq!(g.psci(0, PSCI_CPU_ON_64, 2, entry, 0) as i64, -2);
    assert_eq!(g.psci(0, PSCI_AFFINITY_INFO_64, 1, 0, 0), 2);
    assert_eq!(g.psci(1, PSCI_VERSION, 0, 0, 0), 0x1_0000);
    let regs = g.hv.vcpus[1].regs_arm64;
    assert_eq!((regs.pc, regs.x[0], regs.pstate, regs.mpidr_el1), (entry, 0x77, 0x3c5, 0x8000_0001));
    assert_eq!(g.psci(0, PSCI_AFFINITY_INFO_64, 1, 0, 0), 0);
    g.cpu_interface(1, 1 << IPI);
    g.msr(0, ICC_SGI1R, icc_sgi1r(1, IPI as u8).unwrap());
    assert_eq!(g.lines(0), 0);
    assert_eq!(g.call(1, exit(VcpuExitReason::Interrupted)).request_irq_window, VCPU_ARM64_VIRQ);
    assert_eq!(g.take_irq(1), IPI);
    assert_eq!(g.step(1, VcpuRunState { gpa_or_port: u64::from(PSCI_CPU_OFF), raw_exit_code: HVC, ..exit(VcpuExitReason::Hvc) }), VcpuStep::WaitingForSipi);
    let entered = g.entries(1);
    assert_eq!(g.machine.run_vcpu_once(&mut g.hv, 1, 0).unwrap(), VcpuStep::WaitingForSipi);
    assert_eq!(g.entries(1), entered);
    assert_eq!(g.psci(0, PSCI_AFFINITY_INFO_64, 1, 0, 0), 1);

    // WFI with the virtual timer due in 1 ms: halted until then, then woken by its interrupt.
    let wfi = |ctl: u64, cval: u64| VcpuRunState { data: ctl, data_hi: cval, ..exit(VcpuExitReason::Hlt) };
    assert_eq!(g.step(0, wfi(1, COUNTER_HZ / 1000)), VcpuStep::Halted { wake_at_ns: Some(1_000_000) });
    let entered = g.entries(0);
    g.now_ns = 999_999;
    assert_eq!(g.machine.run_vcpu_once(&mut g.hv, 0, g.now_ns).unwrap(), VcpuStep::Halted { wake_at_ns: Some(1_000_000) });
    assert_eq!(g.entries(0), entered);
    g.now_ns = 1_000_000;
    assert_eq!(g.call(0, exit(VcpuExitReason::Interrupted)).request_irq_window, VCPU_ARM64_VIRQ | VCPU_ARM64_VTIMER_MASKED);
    assert_eq!(g.entries(0), entered + 2);
    assert_eq!(g.take_irq(0), VTIMER);
    // The timer's condition was already met when the guest waited: no halt.
    assert_eq!(g.step(0, wfi(5, 0)), VcpuStep::Continue);
    assert_eq!(g.wake_and_take(0), VTIMER);
    // A deadline between nanoseconds rounds up, so the counter has reached it.
    assert_eq!(g.step(0, wfi(1, COUNTER_HZ + 1)), VcpuStep::Halted { wake_at_ns: Some(1_000_000_042) });
    g.now_ns = 1_000_000_041;
    assert_eq!(g.machine.run_vcpu_once(&mut g.hv, 0, g.now_ns).unwrap(), VcpuStep::Halted { wake_at_ns: Some(1_000_000_042) });
    g.now_ns = 1_000_000_042;
    assert_eq!(g.wake_and_take(0), VTIMER);

    // A masked timer and no interrupt: halted until the host types into the UART.
    g.write(0, UART_BASE + 4, 4, 0x01); // IER: received data
    assert_eq!(g.step(0, wfi(3, 0)), VcpuStep::Halted { wake_at_ns: None });
    assert_eq!(g.machine.push_serial_input(b"y"), 1);
    assert_eq!(g.call(0, exit(VcpuExitReason::Interrupted)).request_irq_window, VCPU_ARM64_VIRQ);
    assert_eq!(g.mrs(0, ICC_IAR1), UART_IRQ);
    assert_eq!(g.read(0, UART_BASE, 4), u64::from(b'y'));
    g.msr(0, ICC_EOIR1, UART_IRQ);

    // Registers and addresses nobody models read as zero.
    assert_eq!(g.mrs(0, ICC_IGRPEN0), 0);
    assert_eq!(g.machine.unhandled_sysregs, 1);
    assert_eq!(g.read(0, 0x0c00_0000, 4), 0);

    // SYSTEM_OFF stops the machine for good.
    let off = VcpuRunState { gpa_or_port: u64::from(PSCI_SYSTEM_OFF), raw_exit_code: HVC, ..exit(VcpuExitReason::Hvc) };
    assert_eq!(g.step(0, off), VcpuStep::Shutdown);
    let entered = g.entries(0);
    assert_eq!(g.machine.run_vcpu_once(&mut g.hv, 0, g.now_ns).unwrap(), VcpuStep::Shutdown);
    assert_eq!(g.machine.run_vcpu_once(&mut g.hv, 1, g.now_ns).unwrap(), VcpuStep::Shutdown);
    assert_eq!(g.entries(0), entered);
}

#[test]
fn arm64_machine_checks_its_hypervisor_and_stops_on_reset_or_failure() {
    let cfg = LinuxVmConfig { ram_bytes: RAM, ..LinuxVmConfig::default() };
    let new = |hv: &mut MockHypervisor, cfg: &LinuxVmConfig, hz| LinuxMachineArm64::new(hv, cfg, &kernel(), None, LinuxDevices::default(), hz).err();
    let mut x86 = MockHypervisor::new(1);
    assert_eq!(new(&mut x86, &cfg, COUNTER_HZ), Some(VmmError::Config("the hypervisor does not run arm64 guests")));
    let mut arm = MockHypervisor::new(1);
    arm.caps.backend = HvBackendKind::Arm64El2 as u32;
    assert!(matches!(new(&mut arm, &cfg, 0), Some(VmmError::Config(_))));
    assert!(matches!(new(&mut arm, &LinuxVmConfig { vcpu_count: 2, ..cfg.clone() }, COUNTER_HZ), Some(VmmError::Config(_))));
    assert!(arm.mapped.is_empty());

    let mut g = Guest::boot(1, LinuxDevices::default());
    let failed = VcpuRunState { raw_exit_code: 0x8600_0007, ..exit(VcpuExitReason::InternalError) };
    assert_eq!(g.step(0, failed), VcpuStep::Failed { raw_exit_code: 0x8600_0007 });
    assert!(matches!(g.machine.run_vcpu_once(&mut g.hv, 1, 0), Err(VmmError::Config(_))));
    let reset = VcpuRunState { gpa_or_port: u64::from(PSCI_SYSTEM_RESET), raw_exit_code: SMC, ..exit(VcpuExitReason::Smc) };
    assert_eq!(g.step(0, reset), VcpuStep::Reset);
    assert_eq!(g.machine.run_vcpu_once(&mut g.hv, 0, 0).unwrap(), VcpuStep::Reset);
}
