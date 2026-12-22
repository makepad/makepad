//! Direct boot of an arm64 Linux `Image`, and the guest-physical memory map that the device
//! tree it writes describes:
//!
//! | GPA | Device | Interrupt id |
//! |---|---|---|
//! | `0x0800_0000` | GICv3 distributor, then from `0x080a_0000` one redistributor per vCPU | |
//! | | or, where guests have no `ICC_*_EL1`, a GICv2: its CPU interface from `0x0801_0000` | |
//! | `0x0900_0000` | 16550A UART with 32-bit registers (`ttyS0`) | 36 |
//! | `0x0a00_0000` | VirtIO-MMIO: one 4 KiB window per [`DeviceSlot`], in slot order | 37 + slot |
//! | `0x0b00_0000` | optional PCI ECAM, bus 0 | |
//! | `0x1000_0000` | optional PCI register window | 43 (INTA) |
//! | `0x4000_0000` | RAM: the kernel, its device tree and the initrd ([`BootLayout`]) | |
//! | above RAM | optional 4 GiB host-visible GPU aperture | |
//!
//! A device's SPI number is the x86 machine's GSI for it. vCPU 0 starts at the kernel with
//! `X0` the device tree, the MMU off and DAIF masked at EL1h; the others start with PSCI
//! `CPU_ON` ([`boot_regs`]).

use crate::arm64::fdt::{serial_path, Fdt, GIC_PHANDLE};
use crate::arm64::gic::{Version, GICC_SIZE, GICD_V2_SIZE, GICR_STRIDE};
use crate::arm64::image::{BootLayout, DTB_MAX};
use crate::arm64::pci::{PcieRoot, ECAM_BASE, INTX};
use crate::guest_mem::{GuestMemory, VIRTIO_MMIO_SLOTS, VIRTIO_MMIO_STRIDE};
use crate::machine::{LinuxDevices, LinuxMachineArm64, LinuxVmConfig, VcpuStep};
use crate::serial::COM1_GSI;
use crate::virtio_gpu::VirtioGpu;
use crate::virtio_mmio::DeviceSlot;
use crate::vsock_bridge::Notify;
use crate::{HypervisorBackend, VmmError};
use makepad_os_core::arm64::{ImageHeader, SCTLR_EL1_MMU_OFF};
use makepad_os_core::hv::{vcpu_mpidr, VcpuRegsArm64, HV_MAX_VCPUS_PER_VM};
use std::sync::Arc;

pub const GICD_BASE: u64 = 0x0800_0000;
pub const GICC_BASE: u64 = 0x0801_0000;
pub const GICR_BASE: u64 = 0x080a_0000;
pub const UART_BASE: u64 = 0x0900_0000;
pub const UART_SIZE: u64 = 0x1000;
pub const UART_INTID: u32 = SPI_BASE + COM1_GSI;
pub const VIRTIO_BASE: u64 = 0x0a00_0000;
pub const RAM_BASE: u64 = 0x4000_0000;
/// EL1h with D, A, I and F masked.
pub const PSTATE_EL1H_DAIF: u64 = 0x3c5;
/// The first SPI's interrupt id.
const SPI_BASE: u32 = 32;
/// Linux's arm64 `COMMAND_LINE_SIZE`, the terminating NUL included.
const CMDLINE_SIZE: usize = 2048;
/// Linux's console before its drivers: the UART `stdout-path` names.
const EARLYCON: &str = "earlycon";

const _: () = assert!(GICD_BASE + GICD_V2_SIZE <= GICC_BASE && GICC_BASE + GICC_SIZE <= GICR_BASE);
const _: () = assert!(GICR_BASE + GICR_STRIDE * HV_MAX_VCPUS_PER_VM as u64 <= UART_BASE);
const _: () = assert!(UART_BASE + UART_SIZE <= VIRTIO_BASE);
const _: () = assert!(VIRTIO_BASE + VIRTIO_MMIO_SLOTS * VIRTIO_MMIO_STRIDE <= ECAM_BASE);
const _: () = assert!(virtio_intid(DeviceSlot::Net) < INTX && INTX < virtio_intid(DeviceSlot::LeaseFs) && virtio_intid(DeviceSlot::LeaseFs) < 64);

pub const fn virtio_gpa(slot: DeviceSlot) -> u64 {
    VIRTIO_BASE + slot as u64 * VIRTIO_MMIO_STRIDE
}

pub const fn virtio_intid(slot: DeviceSlot) -> u32 {
    SPI_BASE + slot.gsi()
}

/// The VirtIO slot whose window holds `gpa`, with the offset into it.
pub fn virtio_slot_at(gpa: u64) -> Option<(DeviceSlot, u64)> {
    DeviceSlot::from_offset(gpa.checked_sub(VIRTIO_BASE)?)
}

pub struct LinuxBootSpecArm64<'a> {
    pub kernel: &'a [u8],
    pub initrd: Option<&'a [u8]>,
    pub cmdline: &'a str,
    /// Bytes of RAM from [`RAM_BASE`], one slot of the guest's memory.
    pub ram_bytes: u64,
    pub vcpu_count: u32,
    pub gic: Version,
    /// The VirtIO-MMIO slots the machine fills.
    pub virtio: &'a [DeviceSlot],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoadedLinuxArm64 {
    pub layout: BootLayout,
    /// `[start, end)` of the initrd.
    pub initrd: Option<(u64, u64)>,
    /// vCPU 0's registers.
    pub regs: VcpuRegsArm64,
}

/// The header of an `Image` this loader boots: little-endian, and from Linux 3.17 on, which
/// states the size it needs including its BSS.
pub fn image_header(kernel: &[u8]) -> Result<ImageHeader, VmmError> {
    let header = ImageHeader::parse(kernel).map_err(|_| VmmError::BadKernel("not an arm64 Image"))?;
    if header.flags & 1 != 0 {
        return Err(VmmError::BadKernel("big-endian Image"));
    }
    if header.image_size == 0 {
        return Err(VmmError::BadKernel("Image without image_size (before Linux 3.17)"));
    }
    Ok(header)
}

/// Copies the kernel, the initrd and the device tree into RAM and returns vCPU 0's registers.
pub fn load_linux_arm64(mem: &mut GuestMemory, spec: &LinuxBootSpecArm64<'_>) -> Result<LoadedLinuxArm64, VmmError> {
    load_with_pcie(mem, spec, None)
}

pub(crate) fn load_with_pcie(mem: &mut GuestMemory, spec: &LinuxBootSpecArm64<'_>, pci: Option<&PcieRoot>) -> Result<LoadedLinuxArm64, VmmError> {
    let (boot, tree) = boot_data(mem, spec, pci)?;
    mem.write_bytes(boot.layout.kernel, spec.kernel)?;
    if let (Some(bytes), Some((start, _))) = (spec.initrd, boot.initrd) {
        mem.write_bytes(start, bytes)?;
    }
    mem.write_bytes(boot.layout.dtb, &tree)?;
    Ok(boot)
}

fn boot_data(mem: &GuestMemory, spec: &LinuxBootSpecArm64<'_>, pci: Option<&PcieRoot>) -> Result<(LoadedLinuxArm64, Vec<u8>), VmmError> {
    let header = image_header(spec.kernel)?;
    if spec.cmdline.len() >= CMDLINE_SIZE || spec.cmdline.contains('\0') {
        return Err(VmmError::Layout("command line exceeds Linux's 2047 bytes"));
    }
    if spec.vcpu_count == 0 || spec.vcpu_count as usize > HV_MAX_VCPUS_PER_VM {
        return Err(VmmError::Config("invalid vCPU count"));
    }
    if !mem.contains(RAM_BASE, spec.ram_bytes) {
        return Err(VmmError::Layout("RAM is not mapped"));
    }
    let layout = BootLayout::new(&header, spec.kernel.len() as u64, RAM_BASE).ok_or(VmmError::Layout("kernel exceeds RAM"))?;
    let initrd = spec.initrd.map(|bytes| (layout.initrd, layout.initrd.saturating_add(bytes.len() as u64)));
    let cmdline = with_earlycon(spec.cmdline);
    let tree = device_tree(spec, &cmdline, initrd, pci);
    if tree.len() as u64 > DTB_MAX {
        return Err(VmmError::Layout("device tree exceeds 2 MiB"));
    }
    let top = initrd.map_or(layout.dtb + tree.len() as u64, |(_, end)| end);
    if top > RAM_BASE + spec.ram_bytes {
        return Err(VmmError::Layout("kernel, device tree and initrd exceed RAM"));
    }
    Ok((LoadedLinuxArm64 { layout, initrd, regs: boot_regs(0, layout.kernel, layout.dtb) }, tree))
}

/// vCPU `id`'s registers at power-on: at `pc` with `X0` = `x0` (the device tree, or `CPU_ON`'s
/// context), EL1h with DAIF masked and the MMU off.
pub fn boot_regs(id: u32, pc: u64, x0: u64) -> VcpuRegsArm64 {
    let mut regs = VcpuRegsArm64 {
        pc,
        pstate: PSTATE_EL1H_DAIF,
        sctlr_el1: SCTLR_EL1_MMU_OFF,
        mpidr_el1: vcpu_mpidr(id),
        ..VcpuRegsArm64::default()
    };
    regs.x[0] = x0;
    regs
}

/// A kernel that stops before its drivers are up says why only on an early console. A command
/// line that names its own, or has no room left, stays as it is.
fn with_earlycon(cmdline: &str) -> String {
    let named = cmdline.split_ascii_whitespace().any(|arg| arg.split('=').next() == Some(EARLYCON));
    if named || cmdline.len() + 1 + EARLYCON.len() >= CMDLINE_SIZE { return cmdline.into(); }
    format!("{cmdline} {EARLYCON}").trim_start().into()
}

fn device_tree(spec: &LinuxBootSpecArm64<'_>, cmdline: &str, initrd: Option<(u64, u64)>, pci: Option<&PcieRoot>) -> Vec<u8> {
    let mut f = Fdt::default();
    f.root("makepad,linux-arm64");
    f.cells("interrupt-parent", &[GIC_PHANDLE]);
    f.chosen(cmdline, initrd, Some(&serial_path(UART_BASE)));
    f.memory(RAM_BASE, spec.ram_bytes);
    f.cpus(spec.vcpu_count);
    f.psci();
    match spec.gic {
        Version::V2 => f.gic_v2(GICD_BASE, GICC_BASE),
        Version::V3 => f.gic_v3(GICD_BASE, GICR_BASE, spec.vcpu_count),
    }
    f.timer();
    f.ns16550a(UART_BASE, UART_SIZE, UART_INTID);
    for &slot in spec.virtio {
        f.virtio_mmio(virtio_gpa(slot), VIRTIO_MMIO_STRIDE, virtio_intid(slot));
    }
    if let Some(pci) = pci { pci.device_tree(&mut f); }
    f.finish()
}

/// A cold boot with a PCI GPU already installed on the same host bridge
/// that a GPU-capable template publishes while its endpoint is vacant.
pub struct GpuMachine {
    pub machine: LinuxMachineArm64,
}

impl GpuMachine {
    pub fn new(backend: &mut dyn HypervisorBackend, cfg: &LinuxVmConfig, kernel: &[u8], initrd: Option<&[u8]>,
        devices: LinuxDevices, counter_hz: u64, notify: Arc<Notify>, gpu: VirtioGpu) -> Result<Self, VmmError> {
        let mut machine = LinuxMachineArm64::new_with_pcie(backend, cfg, kernel, initrd, devices, counter_hz, notify)?;
        machine.install_gpu(backend, gpu)?;
        Ok(Self { machine })
    }

    /// Retire asynchronous Venus completions before sampling interrupt lines
    /// or deciding to stay in WFI. The Venus wake callback must notify the VM.
    pub fn run_vcpu_once(&mut self, backend: &mut dyn HypervisorBackend, vcpu: u32, now_ns: u64) -> Result<VcpuStep, VmmError> {
        self.machine.run_vcpu_once(backend, vcpu, now_ns)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::arm64::IMAGE_FLAGS_4K_ANYWHERE;
    use makepad_os_core::dtb::DtbView;

    const RAM: u64 = 32 << 20;

    /// A 3 MiB kernel whose first word is the EFI stub's `MZ` instruction, not a branch.
    fn image(flags: u64, image_size: u64) -> Vec<u8> {
        let mut kernel = ImageHeader { code0: 0x9100_5a4d, text_offset: 0, image_size, flags }.encode().to_vec();
        kernel.extend_from_slice(&0xd503_207fu32.to_le_bytes());
        kernel
    }

    fn ram() -> GuestMemory {
        let mut mem = GuestMemory::new();
        mem.add_slot(RAM_BASE, Box::new(vec![0; RAM as usize])).unwrap();
        mem
    }

    fn spec<'a>(kernel: &'a [u8], initrd: Option<&'a [u8]>, cmdline: &'a str, virtio: &'a [DeviceSlot]) -> LinuxBootSpecArm64<'a> {
        LinuxBootSpecArm64 { kernel, initrd, cmdline, ram_bytes: RAM, vcpu_count: 3, gic: Version::V3, virtio }
    }

    #[test]
    fn linux_image_loads_with_device_tree_initrd_and_boot_registers() {
        let kernel = image(IMAGE_FLAGS_4K_ANYWHERE, 3 << 20);
        let slots = [DeviceSlot::Vsock, DeviceSlot::Console, DeviceSlot::BlkRoot, DeviceSlot::Fs];
        let mut mem = ram();
        let loaded = load_linux_arm64(&mut mem, &spec(&kernel, Some(b"initrd"), "console=ttyS0", &slots)).unwrap();
        let dtb = RAM_BASE + (4 << 20);
        assert_eq!(loaded.layout, BootLayout { kernel: RAM_BASE, end: RAM_BASE + (3 << 20), dtb, initrd: dtb + (2 << 20) });
        assert_eq!(loaded.initrd, Some((dtb + (2 << 20), dtb + (2 << 20) + 6)));
        assert_eq!(mem.slice(RAM_BASE, kernel.len() as u64).unwrap(), &kernel[..]);
        assert_eq!(mem.slice(dtb + (2 << 20), 6).unwrap(), b"initrd");
        let regs = loaded.regs;
        assert_eq!((regs.pc, regs.x[0], regs.pstate, regs.sctlr_el1, regs.mpidr_el1), (RAM_BASE, dtb, 0x3c5, SCTLR_EL1_MMU_OFF, 1 << 31));
        assert!(regs.x[1..].iter().all(|&x| x == 0));
        assert_eq!(boot_regs(17, 0x4100_0000, 7).mpidr_el1, 0x8000_0101);

        let tree = DtbView::parse(mem.slice(dtb, DTB_MAX).unwrap()).unwrap();
        assert!(tree.find_by_compatible("pci-host-ecam-generic").is_none());
        assert!(tree.root().unwrap().is_compatible("makepad,linux-arm64"));
        assert_eq!(tree.root().unwrap().prop("interrupt-parent").unwrap().as_u32(), Some(GIC_PHANDLE));
        assert_eq!(tree.chosen_bootargs(), Some("console=ttyS0 earlycon"));
        assert_eq!(tree.chosen_stdout_path(), Some("/serial@9000000"));
        assert_eq!(tree.chosen_initrd(), loaded.initrd);
        let regions = tree.memory_regions();
        assert_eq!(regions.as_slice().iter().map(|r| (r.base, r.size)).collect::<Vec<_>>(), [(RAM_BASE, RAM)]);
        let mut ids = [u64::MAX; 4];
        assert_eq!(tree.collect_cpu_mpidrs(&mut ids), 3);
        assert_eq!(ids[..3], [0, 1, 2]);
        let cpu = tree.find_node(|n| n.parent_name() == "cpus" && n.prop("reg").and_then(|r| r.as_u64()) == Some(1)).unwrap();
        assert_eq!(cpu.prop("enable-method").unwrap().as_str(), Some("psci"));
        let psci = tree.find_by_compatible("arm,psci-0.2").unwrap();
        assert_eq!(psci.prop("method").unwrap().as_str(), Some("hvc"));
        let gic = tree.find_by_compatible("arm,gic-v3").unwrap();
        assert_eq!((gic.reg(0), gic.reg(1)), (Some((GICD_BASE, 0x1_0000)), Some((GICR_BASE, 3 * GICR_STRIDE))));
        assert_eq!(gic.prop("#interrupt-cells").unwrap().as_u32(), Some(3));
        let timer = tree.find_by_compatible("arm,armv8-timer").unwrap();
        // Linux at EL1 takes the virtual timer, PPI 11: interrupt id 27.
        assert_eq!(tree.interrupts(&timer).nth(2).unwrap().gic_intid(), Some(27));
        let uart = tree.find_by_compatible("ns16550a").unwrap();
        assert_eq!(uart.reg(0), Some((UART_BASE, UART_SIZE)));
        assert_eq!(tree.interrupts(&uart).next().unwrap().gic_intid(), Some(36));
        assert_eq!(uart.prop("reg-io-width").unwrap().as_u32(), Some(4));
        let mut virtio = Vec::new();
        tree.find_node(|n| {
            if n.is_compatible("virtio,mmio") {
                virtio.push((n.reg(0).unwrap(), tree.interrupts(n).next().unwrap().gic_intid().unwrap()));
            }
            false
        });
        assert_eq!(virtio, [
            ((0x0a00_0000, 0x1000), 37), ((0x0a00_1000, 0x1000), 38), ((0x0a00_2000, 0x1000), 39), ((0x0a00_4000, 0x1000), 41),
        ]);
        assert_eq!(virtio_slot_at(0x0a00_4010), Some((DeviceSlot::Fs, 0x10)));
        assert_eq!(virtio_slot_at(0x0a00_6000), None);
        assert_eq!(virtio_slot_at(0x0a00_7010), Some((DeviceSlot::LeaseFs, 0x10)));
        assert_eq!(virtio_slot_at(0x09ff_ffff), None);
    }

    #[test]
    fn a_gicv2_guest_finds_its_cpu_interface_in_the_device_tree() {
        let kernel = image(IMAGE_FLAGS_4K_ANYWHERE, 3 << 20);
        let mut mem = ram();
        let spec = LinuxBootSpecArm64 { gic: Version::V2, ..spec(&kernel, None, "", &[]) };
        let loaded = load_linux_arm64(&mut mem, &spec).unwrap();
        let tree = DtbView::parse(mem.slice(loaded.layout.dtb, DTB_MAX).unwrap()).unwrap();
        assert!(tree.find_by_compatible("arm,gic-v3").is_none());
        let gic = tree.find_by_compatible("arm,cortex-a15-gic").unwrap();
        assert_eq!((gic.reg(0), gic.reg(1)), (Some((GICD_BASE, 0x1000)), Some((GICC_BASE, 0x2000))));
        assert_eq!((gic.phandle(), gic.prop("#interrupt-cells").unwrap().as_u32()), (Some(GIC_PHANDLE), Some(3)));
        assert!(gic.prop("interrupt-controller").is_some());
        let uart = tree.find_by_compatible("ns16550a").unwrap();
        assert_eq!(tree.interrupts(&uart).next().unwrap().gic_intid(), Some(36));
    }

    #[test]
    fn earlycon_joins_a_command_line_that_names_none() {
        assert_eq!(with_earlycon(""), "earlycon");
        assert_eq!(with_earlycon("console=ttyS0 panic=1"), "console=ttyS0 panic=1 earlycon");
        for own in ["earlycon", "earlycon=uart8250,mmio32,0x9000000 quiet"] {
            assert_eq!(with_earlycon(own), own);
        }
        assert_eq!(with_earlycon(&"x".repeat(2038)).len(), 2047);
        assert_eq!(with_earlycon(&"x".repeat(2039)).len(), 2039);
    }

    #[test]
    fn linux_image_loader_refuses_what_it_cannot_boot() {
        let load = |kernel: &[u8], initrd: Option<&[u8]>, cmdline: &str| load_linux_arm64(&mut ram(), &spec(kernel, initrd, cmdline, &[]));
        let good = image(IMAGE_FLAGS_4K_ANYWHERE, 3 << 20);
        assert!(load(&good, None, "").is_ok());
        assert_eq!(load(&good[..63], None, ""), Err(VmmError::BadKernel("not an arm64 Image")));
        assert_eq!(load(&image(IMAGE_FLAGS_4K_ANYWHERE | 1, 3 << 20), None, ""), Err(VmmError::BadKernel("big-endian Image")));
        assert!(matches!(load(&image(IMAGE_FLAGS_4K_ANYWHERE, 0), None, ""), Err(VmmError::BadKernel(_))));
        assert!(matches!(load(&good, None, &"x".repeat(2048)), Err(VmmError::Layout(_))));
        assert!(load(&good, None, &"x".repeat(2047)).is_ok());
        assert!(matches!(load(&good, None, "a\0b"), Err(VmmError::Layout(_))));
        // A 31 MiB kernel leaves no room for its device tree in 32 MiB.
        assert!(matches!(load(&image(IMAGE_FLAGS_4K_ANYWHERE, 31 << 20), None, ""), Err(VmmError::Layout(_))));
        // The initrd starts at 6 MiB: 26 MiB fit, one byte more does not.
        let initrd = vec![7; 26 << 20];
        assert!(load(&good, Some(&initrd), "").is_ok());
        assert!(matches!(load(&good, Some(&vec![7; (26 << 20) + 1]), ""), Err(VmmError::Layout(_))));
        let unmapped = LinuxBootSpecArm64 { ram_bytes: RAM + 4096, ..spec(&good, None, "", &[]) };
        assert_eq!(load_linux_arm64(&mut ram(), &unmapped), Err(VmmError::Layout("RAM is not mapped")));
        let no_cpus = LinuxBootSpecArm64 { vcpu_count: 0, ..spec(&good, None, "", &[]) };
        assert!(matches!(load_linux_arm64(&mut ram(), &no_cpus), Err(VmmError::Config(_))));
    }
}
