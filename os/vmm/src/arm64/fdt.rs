//! A flattened device tree (DTB version 17) writer, and the nodes of the arm64 virtual
//! platform: memory, PSCI CPUs, the GIC, the generic timer, a 16550A UART and VirtIO-MMIO.

use super::gic::{GICC_SIZE, GICD_SIZE, GICD_V2_SIZE, GICR_STRIDE};
use super::mpidr;

/// The interrupt controller's phandle, the root's `interrupt-parent`.
pub const GIC_PHANDLE: u32 = 1;
/// The UART's registers are 32 bits wide, 4 bytes apart.
pub const UART_REG_SHIFT: u32 = 2;
/// The 16550A's input clock: 115200 baud at divisor 1.
const UART_CLOCK_HZ: u32 = 1_843_200;
/// An SPI's `interrupts` flags: rising edge, as the emulated GIC latches a pulse.
const EDGE_RISING: u32 = 1;
/// The timer PPIs' `interrupts` flags: level high.
const LEVEL_HIGH: u32 = 4;

#[derive(Default)]
pub struct Fdt {
    tree: Vec<u8>,
    names: Vec<u8>,
}

/// The path of the UART node at `base`, for `stdout-path`.
pub fn serial_path(base: u64) -> String {
    format!("/serial@{base:x}")
}

impl Fdt {
    fn word(&mut self, n: u32) { self.tree.extend_from_slice(&n.to_be_bytes()); }

    pub fn node(&mut self, name: &str) {
        self.word(1);
        self.tree.extend_from_slice(name.as_bytes());
        self.tree.push(0);
        self.tree.resize(self.tree.len().next_multiple_of(4), 0);
    }

    pub fn end(&mut self) { self.word(2); }

    pub fn prop(&mut self, name: &str, bytes: &[u8]) {
        self.word(3);
        self.word(bytes.len() as u32);
        self.word(self.names.len() as u32);
        self.names.extend_from_slice(name.as_bytes());
        self.names.push(0);
        self.tree.extend_from_slice(bytes);
        self.tree.resize(self.tree.len().next_multiple_of(4), 0);
    }

    pub fn string(&mut self, name: &str, s: &str) {
        let mut value = s.as_bytes().to_vec();
        value.push(0);
        self.prop(name, &value);
    }

    pub fn cells(&mut self, name: &str, values: &[u32]) {
        self.prop(name, &values.iter().flat_map(|x| x.to_be_bytes()).collect::<Vec<_>>());
    }

    pub fn reg(&mut self, values: &[u64]) {
        self.prop("reg", &values.iter().flat_map(|x| x.to_be_bytes()).collect::<Vec<_>>());
    }

    /// Ends the root node and returns the blob.
    pub fn finish(mut self) -> Vec<u8> {
        self.end();
        self.word(9);
        let names = 56 + self.tree.len() as u32;
        let total = names + self.names.len() as u32;
        let header = [0xd00d_feed, total, 56, names, 40, 17, 16, 0, self.names.len() as u32, names - 56];
        let mut blob: Vec<u8> = header.into_iter().flat_map(u32::to_be_bytes).collect();
        blob.resize(56, 0); // empty memory reservation map
        blob.extend(self.tree);
        blob.extend(self.names);
        blob
    }

    /// Opens the root node: 64-bit addresses and sizes, and the machine's `compatible`.
    pub fn root(&mut self, compatible: &str) {
        self.node("");
        self.cells("#address-cells", &[2]);
        self.cells("#size-cells", &[2]);
        self.string("compatible", compatible);
    }

    /// The command line, the initrd's `[start, end)` and the console.
    pub fn chosen(&mut self, bootargs: &str, initrd: Option<(u64, u64)>, stdout: Option<&str>) {
        self.node("chosen");
        self.string("bootargs", bootargs);
        if let Some((start, end)) = initrd {
            self.prop("linux,initrd-start", &start.to_be_bytes());
            self.prop("linux,initrd-end", &end.to_be_bytes());
        }
        if let Some(path) = stdout {
            self.string("stdout-path", path);
        }
        self.end();
    }

    pub fn memory(&mut self, base: u64, len: u64) {
        self.node(&format!("memory@{base:x}"));
        self.string("device_type", "memory");
        self.reg(&[base, len]);
        self.end();
    }

    /// `count` vCPUs that PSCI starts, named by [`mpidr`].
    pub fn cpus(&mut self, count: u32) {
        self.node("cpus");
        self.cells("#address-cells", &[2]);
        self.cells("#size-cells", &[0]);
        for id in 0..count {
            let affinity = mpidr(id as usize);
            self.node(&format!("cpu@{affinity:x}"));
            self.string("device_type", "cpu");
            self.string("compatible", "arm,arm-v8");
            self.string("enable-method", "psci");
            self.reg(&[affinity]);
            self.end();
        }
        self.end();
    }

    /// PSCI over `HVC`.
    pub fn psci(&mut self) {
        self.node("psci");
        self.string("compatible", "arm,psci-0.2");
        self.string("method", "hvc");
        self.end();
    }

    /// The distributor at `gicd` and `cpus` redistributors from `gicr`.
    pub fn gic_v3(&mut self, gicd: u64, gicr: u64, cpus: u32) {
        self.node(&format!("interrupt-controller@{gicd:x}"));
        self.string("compatible", "arm,gic-v3");
        self.cells("#interrupt-cells", &[3]);
        self.cells("phandle", &[GIC_PHANDLE]);
        self.prop("interrupt-controller", &[]);
        self.reg(&[gicd, GICD_SIZE, gicr, GICR_STRIDE * u64::from(cpus)]);
        self.end();
    }

    /// The GICv2 distributor at `gicd` and CPU interface at `gicc`.
    pub fn gic_v2(&mut self, gicd: u64, gicc: u64) {
        self.node(&format!("interrupt-controller@{gicd:x}"));
        self.string("compatible", "arm,cortex-a15-gic");
        self.cells("#interrupt-cells", &[3]);
        self.cells("phandle", &[GIC_PHANDLE]);
        self.prop("interrupt-controller", &[]);
        self.reg(&[gicd, GICD_V2_SIZE, gicc, GICC_SIZE]);
        self.end();
    }

    /// The generic timer's secure, non-secure, virtual and hypervisor PPIs (ids 29, 30, 27, 26).
    pub fn timer(&mut self) {
        self.node("timer");
        self.string("compatible", "arm,armv8-timer");
        self.cells("interrupts", &[1, 13, LEVEL_HIGH, 1, 14, LEVEL_HIGH, 1, 11, LEVEL_HIGH, 1, 10, LEVEL_HIGH]);
        self.end();
    }

    /// A 16550A at `base`, `len` bytes of 32-bit registers, on interrupt id `intid`.
    pub fn ns16550a(&mut self, base: u64, len: u64, intid: u32) {
        self.node(&format!("serial@{base:x}"));
        self.string("compatible", "ns16550a");
        self.reg(&[base, len]);
        self.cells("reg-shift", &[UART_REG_SHIFT]);
        self.cells("reg-io-width", &[4]);
        self.cells("clock-frequency", &[UART_CLOCK_HZ]);
        self.cells("interrupts", &[0, intid - 32, EDGE_RISING]);
        self.end();
    }

    /// A VirtIO-MMIO transport at `base`, `len` bytes, on interrupt id `intid`.
    pub fn virtio_mmio(&mut self, base: u64, len: u64, intid: u32) {
        self.node(&format!("virtio_mmio@{base:x}"));
        self.string("compatible", "virtio,mmio");
        self.reg(&[base, len]);
        self.cells("interrupts", &[0, intid - 32, EDGE_RISING]);
        self.prop("dma-coherent", &[]);
        self.end();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::dtb::DtbView;

    #[test]
    fn fdt_platform_nodes_parse_back() {
        let mut f = Fdt::default();
        f.root("makepad,test");
        f.cells("interrupt-parent", &[GIC_PHANDLE]);
        f.chosen("console=ttyS0", Some((0x4060_0000, 0x4060_0010)), Some(&serial_path(0x0900_0000)));
        f.memory(0x4000_0000, 64 << 20);
        f.cpus(18);
        f.psci();
        f.gic_v3(0x0800_0000, 0x080a_0000, 18);
        f.timer();
        f.ns16550a(0x0900_0000, 0x1000, 36);
        f.virtio_mmio(0x0a00_0000, 0x1000, 37);
        let blob = f.finish();
        let tree = DtbView::parse(&blob).unwrap();
        assert_eq!(tree.total_size(), blob.len());
        assert_eq!(tree.root().unwrap().prop("compatible").unwrap().as_str(), Some("makepad,test"));
        assert_eq!(tree.chosen_bootargs(), Some("console=ttyS0"));
        assert_eq!(tree.chosen_stdout_path(), Some("/serial@9000000"));
        assert_eq!(tree.chosen_initrd(), Some((0x4060_0000, 0x4060_0010)));
        assert_eq!(tree.memory_regions().total_bytes(), 64 << 20);
        let mut ids = [0; 18];
        assert_eq!(tree.collect_cpu_mpidrs(&mut ids), 18);
        assert_eq!((ids[15], ids[16], ids[17]), (15, 0x100, 0x101));
        let psci = tree.find_by_compatible("arm,psci-0.2").unwrap();
        assert_eq!(psci.prop("method").unwrap().as_str(), Some("hvc"));
        let gic = tree.find_by_compatible("arm,gic-v3").unwrap();
        assert_eq!((gic.reg(0), gic.reg(1)), (Some((0x0800_0000, 0x1_0000)), Some((0x080a_0000, 18 * 0x2_0000))));
        assert_eq!(gic.phandle(), Some(GIC_PHANDLE));
        assert!(gic.prop("interrupt-controller").is_some());
        let timer = tree.find_by_compatible("arm,armv8-timer").unwrap();
        let ppis: Vec<_> = tree.interrupts(&timer).map(|irq| (irq.gic_intid(), irq.gic_flags())).collect();
        assert_eq!(ppis, [(Some(29), Some(4)), (Some(30), Some(4)), (Some(27), Some(4)), (Some(26), Some(4))]);
        let uart = tree.find_by_compatible("ns16550a").unwrap();
        assert_eq!(uart.reg(0), Some((0x0900_0000, 0x1000)));
        assert_eq!(uart.prop("clock-frequency").unwrap().as_u32(), Some(1_843_200));
        assert_eq!(uart.prop("reg-shift").unwrap().as_u32(), Some(2));
        assert_eq!(tree.interrupts(&uart).next().unwrap().gic_intid(), Some(36));
        let virtio = tree.find_by_compatible("virtio,mmio").unwrap();
        assert_eq!(virtio.reg(0), Some((0x0a00_0000, 0x1000)));
        let irq = tree.interrupts(&virtio).next().unwrap();
        assert_eq!((irq.gic_intid(), irq.gic_flags()), (Some(37), Some(1)));
        assert!(virtio.prop("dma-coherent").is_some());
    }
}
