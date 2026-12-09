//! FDT v17 for the board: one CPU, GICv2, Generic Timer, PL011 and exactly
//! two virtio-mmio slots. The blob round-trips through `DtbView::parse`.
use crate::{
    bus::{
        GICC_BASE, GICC_SIZE, GICD_BASE, GICD_SIZE, PL011_BASE, PL011_IRQ, PL011_SIZE, VIRTIO_CONSOLE_BASE,
        VIRTIO_CONSOLE_IRQ, VIRTIO_FS_BASE, VIRTIO_FS_IRQ, VIRTIO_SLOT_SIZE,
    },
    dev::timer::CNTFRQ_HZ,
    SoftVmError,
};
use alloc::vec::Vec;

const FDT_MAGIC: u32 = 0xd00d_feed;
const FDT_BEGIN_NODE: u32 = 1;
const FDT_END_NODE: u32 = 2;
const FDT_PROP: u32 = 3;
const FDT_END: u32 = 9;
const HEADER_LEN: usize = 40;
const RSVMAP_LEN: usize = 16;
const GIC_PHANDLE: u32 = 1;
const CLOCK_PHANDLE: u32 = 2;
const SPI: u32 = 0;
const PPI: u32 = 1;
const LEVEL_HIGH: u32 = 4;
const PPI_CPU0_LEVEL_HIGH: u32 = 0x104;

pub struct FdtParams<'a> {
    pub ram_base: u64,
    pub ram_size: u64,
    pub bootargs: &'a str,
    /// `(start, end)` of the initramfs in guest physical memory.
    pub initrd: Option<(u64, u64)>,
    pub rng_seed: Option<&'a [u8]>,
}

/// Every property name, in strings-table order. The table always holds all
/// of them, so its size is fixed and measuring a tree allocates nothing.
const NAMES: [&str; 24] = [
    "#address-cells",
    "#size-cells",
    "compatible",
    "interrupt-parent",
    "bootargs",
    "stdout-path",
    "linux,initrd-start",
    "linux,initrd-end",
    "rng-seed",
    "device_type",
    "reg",
    "enable-method",
    "#interrupt-cells",
    "interrupt-controller",
    "phandle",
    "always-on",
    "interrupts",
    "method",
    "#clock-cells",
    "clock-frequency",
    "clock-output-names",
    "clocks",
    "clock-names",
    "dma-coherent",
];

fn strings_len() -> usize {
    NAMES.iter().map(|name| name.len() + 1).sum()
}

fn name_offset(name: &str) -> u32 {
    let mut off = 0;
    for known in NAMES {
        if known == name {
            break;
        }
        off += known.len() + 1;
    }
    debug_assert!(off < strings_len(), "property name {name} missing from NAMES");
    off as u32
}

/// Emits the structure block. A measuring pass only counts its bytes
/// (saturating, so an oversized input cannot wrap); the writing pass appends
/// them to a blob already reserved at its exact size.
struct Builder {
    blob: Vec<u8>,
    write: bool,
    structs: usize,
}

fn reg_pair(base: u64, size: u64) -> [u32; 4] {
    [(base >> 32) as u32, base as u32, (size >> 32) as u32, size as u32]
}

fn spi(irq: u32) -> [u32; 3] {
    [SPI, irq - 32, LEVEL_HIGH]
}

impl Builder {
    fn bytes(&mut self, bytes: &[u8]) {
        self.structs = self.structs.saturating_add(bytes.len());
        if self.write {
            self.blob.extend_from_slice(bytes);
        }
    }

    fn word(&mut self, value: u32) {
        self.bytes(&value.to_be_bytes());
    }

    fn pad(&mut self) {
        let n = self.structs.wrapping_neg() & 3;
        self.bytes(&[0; 3][..n]);
    }

    fn begin(&mut self, name: &str) {
        self.word(FDT_BEGIN_NODE);
        self.bytes(name.as_bytes());
        self.bytes(&[0]);
        self.pad();
    }

    fn end(&mut self) {
        self.word(FDT_END_NODE);
    }

    // Lengths narrow to u32 only in the writing pass, after the whole blob was
    // measured to fit in u32, so no value length can be truncated.
    fn prop_header(&mut self, name: &str, len: usize) {
        self.word(FDT_PROP);
        self.word(len as u32);
        self.word(name_offset(name));
    }

    fn prop(&mut self, name: &str, value: &[u8]) {
        self.prop_header(name, value.len());
        self.bytes(value);
        self.pad();
    }

    fn cells(&mut self, name: &str, cells: &[u32]) {
        self.prop_header(name, cells.len() * 4);
        for &cell in cells {
            self.word(cell);
        }
    }

    fn u32(&mut self, name: &str, value: u32) {
        self.cells(name, &[value]);
    }

    fn u64(&mut self, name: &str, value: u64) {
        self.cells(name, &[(value >> 32) as u32, value as u32]);
    }

    /// One or more NUL-terminated strings, given as `"a\0b"`.
    fn strs(&mut self, name: &str, value: &str) {
        self.prop_header(name, value.len().saturating_add(1));
        self.bytes(value.as_bytes());
        self.bytes(&[0]);
        self.pad();
    }

    fn virtio(&mut self, name: &str, base: u64, irq: u32) {
        self.begin(name);
        self.strs("compatible", "virtio,mmio");
        self.cells("reg", &reg_pair(base, VIRTIO_SLOT_SIZE));
        self.cells("interrupts", &spi(irq));
        self.prop("dma-coherent", &[]);
        self.end();
    }
}

/// The exact size in bytes of the blob `build_fdt` makes for `params`, or
/// `None` when it would not fit the FDT's 32-bit sizes and offsets (which
/// also bounds the bootargs and rng-seed lengths). Allocates nothing.
pub fn exact_fdt_len(params: &FdtParams) -> Option<usize> {
    let mut b = Builder { blob: Vec::new(), write: false, structs: 0 };
    emit(&mut b, params);
    let total = (HEADER_LEN + RSVMAP_LEN).checked_add(b.structs)?.checked_add(strings_len())?;
    u32::try_from(total).is_ok().then_some(total)
}

fn emit(b: &mut Builder, params: &FdtParams) {
    b.begin("");
    b.u32("#address-cells", 2);
    b.u32("#size-cells", 2);
    b.strs("compatible", "linux,dummy-virt");
    b.u32("interrupt-parent", GIC_PHANDLE);

    b.begin("chosen");
    b.strs("bootargs", params.bootargs);
    b.strs("stdout-path", "/pl011@9000000");
    if let Some((start, end)) = params.initrd {
        b.u64("linux,initrd-start", start);
        b.u64("linux,initrd-end", end);
    }
    if let Some(seed) = params.rng_seed {
        b.prop("rng-seed", seed);
    }
    b.end();

    b.begin("memory@40000000");
    b.strs("device_type", "memory");
    b.cells("reg", &reg_pair(params.ram_base, params.ram_size));
    b.end();

    b.begin("cpus");
    b.u32("#address-cells", 1);
    b.u32("#size-cells", 0);
    b.begin("cpu@0");
    b.strs("device_type", "cpu");
    b.strs("compatible", "arm,armv8");
    b.strs("enable-method", "psci");
    b.u32("reg", 0);
    b.end();
    b.end();

    b.begin("intc@8000000");
    b.strs("compatible", "arm,cortex-a15-gic");
    b.u32("#interrupt-cells", 3);
    b.prop("interrupt-controller", &[]);
    let (gicd, gicc) = (reg_pair(GICD_BASE, GICD_SIZE), reg_pair(GICC_BASE, GICC_SIZE));
    b.cells("reg", &[gicd[0], gicd[1], gicd[2], gicd[3], gicc[0], gicc[1], gicc[2], gicc[3]]);
    b.u32("phandle", GIC_PHANDLE);
    b.end();

    b.begin("timer");
    b.strs("compatible", "arm,armv8-timer");
    b.prop("always-on", &[]);
    let ppi = PPI_CPU0_LEVEL_HIGH;
    b.cells("interrupts", &[PPI, 13, ppi, PPI, 14, ppi, PPI, 11, ppi, PPI, 10, ppi]);
    b.end();

    b.begin("psci");
    b.strs("compatible", "arm,psci-1.0\0arm,psci-0.2");
    b.strs("method", "hvc");
    b.end();

    b.begin("apb-pclk");
    b.strs("compatible", "fixed-clock");
    b.u32("#clock-cells", 0);
    b.u32("clock-frequency", CNTFRQ_HZ as u32);
    b.strs("clock-output-names", "clk24mhz");
    b.u32("phandle", CLOCK_PHANDLE);
    b.end();

    b.begin("pl011@9000000");
    b.strs("compatible", "arm,pl011\0arm,primecell");
    b.cells("reg", &reg_pair(PL011_BASE, PL011_SIZE));
    b.cells("interrupts", &spi(PL011_IRQ));
    b.cells("clocks", &[CLOCK_PHANDLE, CLOCK_PHANDLE]);
    b.strs("clock-names", "uartclk\0apb_pclk");
    b.end();

    b.virtio("virtio_mmio@a000000", VIRTIO_CONSOLE_BASE, VIRTIO_CONSOLE_IRQ);
    b.virtio("virtio_mmio@a001000", VIRTIO_FS_BASE, VIRTIO_FS_IRQ);
    b.end();
    b.word(FDT_END);
}

/// Builds the device tree blob for `params`. Its size is measured and checked
/// against the FDT's 32-bit limits before the one exact allocation.
pub fn build_fdt(params: &FdtParams) -> Result<Vec<u8>, SoftVmError> {
    let total = exact_fdt_len(params).ok_or(SoftVmError::InvalidImage("device tree exceeds FDT limits"))?;
    let strings_off = total - strings_len();
    let struct_off = HEADER_LEN + RSVMAP_LEN;
    let mut b = Builder { blob: Vec::new(), write: true, structs: 0 };
    b.blob.try_reserve_exact(total).map_err(|_| SoftVmError::OutOfMemory)?;
    let header = [
        FDT_MAGIC,
        total as u32,
        struct_off as u32,
        strings_off as u32,
        HEADER_LEN as u32,
        17,
        16,
        0,
        strings_len() as u32,
        (strings_off - struct_off) as u32,
    ];
    for word in header {
        b.blob.extend_from_slice(&word.to_be_bytes());
    }
    b.blob.extend_from_slice(&[0; RSVMAP_LEN]);
    emit(&mut b, params);
    for name in NAMES {
        b.blob.extend_from_slice(name.as_bytes());
        b.blob.push(0);
    }
    debug_assert_eq!(b.blob.len(), total);
    Ok(b.blob)
}
