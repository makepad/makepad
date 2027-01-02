//! ACPI 6.4 tables for x86_64 and ARM64 guests.
//!
//! [`Machine::tables`] builds a complete set: RSDP, XSDT, FADT, MADT (local APICs or GICv3),
//! MCFG and a DSDT with the processors, the PCI root and the board's devices, plus FACS, HPET,
//! GTDT and TPM2 where the machine has what they describe. [`Machine::firmware_files`] is the
//! same set for a firmware that places the tables itself. The Linux boot loader uses the same
//! builders with its own short list.

use std::ops::Range;

use crate::boot_linux::{PM1A_CNT_PORT, PM1A_EVT_PORT, RESET_PORT, SCI_GSI};
use crate::guest_mem::{IOAPIC_BASE, LAPIC_BASE};
use crate::irqchip::PM_TIMER_PORT;
use crate::rtc::{CENTURY, RTC_PORT};
use crate::serial::{COM1_BASE, COM1_GSI};
use crate::vtpm::TPM_SIZE;

const OEM: &[u8; 6] = b"MKPDOS";
const OEM_TABLE: &[u8; 8] = b"MKPADVMM";
/// Tables start on this boundary. The FACS needs it.
const ALIGN: usize = 64;

/// Sets byte `at` so that `table` sums to 0 mod 256.
fn fix_checksum(table: &mut [u8], at: usize) {
    table[at] = 0;
    let sum = table.iter().fold(0u8, |a, &b| a.wrapping_add(b));
    table[at] = 0u8.wrapping_sub(sum);
}

fn put(table: &mut [u8], at: usize, bytes: &[u8]) {
    table[at..at + bytes.len()].copy_from_slice(bytes);
}

fn sdt_header(signature: &[u8; 4], revision: u8) -> Vec<u8> {
    let mut t = vec![0u8; 36];
    put(&mut t, 0, signature);
    t[8] = revision;
    put(&mut t, 10, OEM);
    put(&mut t, 16, OEM_TABLE);
    put(&mut t, 24, &1u32.to_le_bytes());
    put(&mut t, 28, b"MKPD");
    put(&mut t, 32, &1u32.to_le_bytes());
    t
}

/// Fills in a table's length and checksum.
fn seal(mut table: Vec<u8>) -> Vec<u8> {
    let len = table.len() as u32;
    put(&mut table, 4, &len.to_le_bytes());
    fix_checksum(&mut table, 9);
    table
}

/// A Generic Address Structure: system I/O space.
fn gas_io(bits: u8, port: u16) -> [u8; 12] {
    let mut g = [0u8; 12];
    g[0] = 1;
    g[1] = bits;
    g[3] = if bits >= 32 { 3 } else if bits >= 16 { 2 } else { 1 };
    g[4..12].copy_from_slice(&u64::from(port).to_le_bytes());
    g
}

pub fn rsdp(xsdt: u64) -> Vec<u8> {
    let mut rsdp = vec![0u8; 36];
    put(&mut rsdp, 0, b"RSD PTR ");
    put(&mut rsdp, 9, OEM);
    rsdp[15] = 2;
    put(&mut rsdp, 20, &36u32.to_le_bytes());
    put(&mut rsdp, 24, &xsdt.to_le_bytes());
    fix_checksum(&mut rsdp[..20], 8);
    fix_checksum(&mut rsdp, 32);
    rsdp
}

pub fn xsdt(tables: &[u64]) -> Vec<u8> {
    let mut xsdt = sdt_header(b"XSDT", 1);
    xsdt.extend(tables.iter().flat_map(|table| table.to_le_bytes()));
    seal(xsdt)
}

/// A local APIC per vCPU, the IOAPIC, ISA IRQ 0 -> GSI 2, the SCI level/high, NMI on LINT1.
pub fn madt_x86(vcpus: u32) -> Vec<u8> {
    let mut madt = sdt_header(b"APIC", 4);
    madt.extend_from_slice(&(LAPIC_BASE as u32).to_le_bytes());
    madt.extend_from_slice(&1u32.to_le_bytes()); // PCAT_COMPAT
    for i in 0..vcpus as u8 {
        madt.extend_from_slice(&[0, 8, i, i, 1, 0, 0, 0]);
    }
    madt.extend_from_slice(&[1, 12, 0, 0]);
    madt.extend_from_slice(&(IOAPIC_BASE as u32).to_le_bytes());
    madt.extend_from_slice(&0u32.to_le_bytes());
    madt.extend_from_slice(&[2, 10, 0, 0]);
    madt.extend_from_slice(&2u32.to_le_bytes());
    madt.extend_from_slice(&0u16.to_le_bytes());
    madt.extend_from_slice(&[2, 10, 0, SCI_GSI as u8]);
    madt.extend_from_slice(&SCI_GSI.to_le_bytes());
    madt.extend_from_slice(&0x000Du16.to_le_bytes()); // active high, level
    madt.extend_from_slice(&[4, 6, 0xFF, 0, 0, 1]);
    seal(madt)
}

/// The GICv3 distributor, a CPU interface per vCPU, the redistributors and the ITS.
fn madt_arm64(arm: &Arm64) -> Vec<u8> {
    const PMU_PPI: u32 = 23;
    let mut madt = sdt_header(b"APIC", 5);
    madt.extend([0; 8]); // no local APIC, no PIC
    for (n, mpidr) in (0u32..).zip(&arm.mpidrs) {
        let mut gicc = [0; 80];
        put(&mut gicc, 0, &[0x0B, 80]);
        put(&mut gicc, 4, &n.to_le_bytes());
        put(&mut gicc, 8, &n.to_le_bytes()); // the processor device's _UID
        put(&mut gicc, 12, &1u32.to_le_bytes()); // enabled
        put(&mut gicc, 20, &PMU_PPI.to_le_bytes());
        put(&mut gicc, 68, &mpidr.to_le_bytes());
        madt.extend(gicc);
    }
    let mut gicd = [0; 24];
    put(&mut gicd, 0, &[0x0C, 24]);
    put(&mut gicd, 8, &arm.gic_distributor.to_le_bytes());
    gicd[20] = 3; // GICv3
    madt.extend(gicd);
    let mut gicr = [0; 16];
    put(&mut gicr, 0, &[0x0E, 16]);
    put(&mut gicr, 4, &arm.gic_redistributors.start.to_le_bytes());
    put(&mut gicr, 12, &((arm.gic_redistributors.end - arm.gic_redistributors.start) as u32).to_le_bytes());
    madt.extend(gicr);
    if let Some(base) = arm.gic_its {
        let mut its = [0; 20];
        put(&mut its, 0, &[0x0F, 20]);
        put(&mut its, 8, &base.to_le_bytes());
        madt.extend(its);
    }
    seal(madt)
}

const FADT_LEN: usize = 276;
const FADT_FLAGS: usize = 112;

fn fadt(dsdt: u64) -> Vec<u8> {
    let mut fadt = sdt_header(b"FACP", 6);
    fadt.resize(FADT_LEN, 0);
    fadt[131] = 4; // minor version 6.4
    put(&mut fadt, 140, &dsdt.to_le_bytes());
    put(&mut fadt, 268, OEM_TABLE); // the hypervisor's vendor
    fadt
}

/// PM1a event/control, the PM timer, the reset register; no 8042, no CMOS RTC, no VGA.
fn fadt_x86_fields(dsdt: u64) -> Vec<u8> {
    let mut fadt = fadt(dsdt);
    put(&mut fadt, 40, &(dsdt as u32).to_le_bytes());
    put(&mut fadt, 46, &(SCI_GSI as u16).to_le_bytes());
    put(&mut fadt, 56, &u32::from(PM1A_EVT_PORT).to_le_bytes());
    put(&mut fadt, 64, &u32::from(PM1A_CNT_PORT).to_le_bytes());
    put(&mut fadt, 76, &u32::from(PM_TIMER_PORT).to_le_bytes());
    fadt[88] = 4; // PM1_EVT_LEN
    fadt[89] = 2; // PM1_CNT_LEN
    fadt[91] = 4; // PM_TMR_LEN
    put(&mut fadt, 109, &(BOOT_NO_VGA | BOOT_NO_RTC).to_le_bytes());
    put(&mut fadt, FADT_FLAGS, &((1u32 << 0) | (1 << 8) | (1 << 10)).to_le_bytes()); // WBINVD, TMR_VAL_EXT, RESET_REG_SUP
    put(&mut fadt, 116, &gas_io(8, RESET_PORT));
    fadt[128] = 0x06;
    put(&mut fadt, 148, &gas_io(32, PM1A_EVT_PORT));
    put(&mut fadt, 172, &gas_io(16, PM1A_CNT_PORT));
    put(&mut fadt, 208, &gas_io(32, PM_TIMER_PORT));
    fadt
}

const BOOT_NO_VGA: u16 = 1 << 2;
const BOOT_NO_RTC: u16 = 1 << 5;

pub fn fadt_x86(dsdt: u64) -> Vec<u8> {
    seal(fadt_x86_fields(dsdt))
}

/// The same for a desktop system, which also has a FACS and perhaps a real-time clock.
fn fadt_x86_desktop(dsdt: u64, facs: u64, rtc: bool) -> Vec<u8> {
    const NO_BUTTONS: u8 = 1 << 4 | 1 << 5;
    const NO_RTC_WAKE: u8 = 1 << 6;
    let mut fadt = fadt_x86_fields(dsdt);
    put(&mut fadt, 36, &(facs as u32).to_le_bytes());
    fadt[45] = 1; // desktop
    put(&mut fadt, 96, &101u16.to_le_bytes()); // no C2
    put(&mut fadt, 98, &1001u16.to_le_bytes()); // no C3
    if rtc {
        fadt[108] = CENTURY;
        put(&mut fadt, 109, &BOOT_NO_VGA.to_le_bytes());
    }
    fadt[FADT_FLAGS] |= NO_BUTTONS | NO_RTC_WAKE;
    seal(fadt)
}

/// A hardware-reduced system that starts processors and powers off through PSCI.
fn fadt_arm64(dsdt: u64, psci_hvc: bool) -> Vec<u8> {
    const HW_REDUCED: u32 = 1 << 20;
    let mut fadt = fadt(dsdt);
    fadt[45] = 1;
    put(&mut fadt, FADT_FLAGS, &HW_REDUCED.to_le_bytes());
    fadt[129] = 1 | u8::from(psci_hvc) << 1;
    seal(fadt)
}

fn facs() -> Vec<u8> {
    let mut facs = vec![0; 64];
    put(&mut facs, 0, b"FACS");
    put(&mut facs, 4, &64u32.to_le_bytes());
    facs[32] = 2; // version; this table has no checksum
    facs
}

/// The ECAM window of segment 0, buses `0..=255`.
pub fn mcfg(ecam: u64) -> Vec<u8> {
    let mut mcfg = sdt_header(b"MCFG", 1);
    mcfg.extend_from_slice(&[0; 8]);
    mcfg.extend_from_slice(&ecam.to_le_bytes());
    mcfg.extend_from_slice(&[0, 0, 0, 0xFF, 0, 0, 0, 0]);
    seal(mcfg)
}

/// A 64-bit HPET at `base` with the id register value `id`.
fn hpet(base: u64, id: u32) -> Vec<u8> {
    let mut hpet = sdt_header(b"HPET", 1);
    hpet.extend(id.to_le_bytes());
    hpet.extend([0, 64, 0, 0]); // system memory
    hpet.extend(base.to_le_bytes());
    hpet.extend([0, 0x80, 0, 0]); // number 0, at least 128 ticks between interrupts
    seal(hpet)
}

/// The architected timers, at their standard private interrupts.
fn gtdt() -> Vec<u8> {
    const LEVEL_LOW_ALWAYS_ON: u32 = 1 << 1 | 1 << 2;
    let [secure, physical, virtual_timer, hypervisor, virtual_hypervisor] = [29u32, 30, 27, 26, 28];
    let mut gtdt = sdt_header(b"GTDT", 3);
    gtdt.extend([0xFF; 8]); // no memory-mapped counter
    gtdt.extend([0; 4]);
    for timer in [secure, physical, virtual_timer, hypervisor] {
        gtdt.extend(timer.to_le_bytes());
        gtdt.extend(LEVEL_LOW_ALWAYS_ON.to_le_bytes());
    }
    gtdt.extend([0xFF; 8]);
    gtdt.extend([0; 8]); // no platform timers
    gtdt.extend(virtual_hypervisor.to_le_bytes());
    gtdt.extend(LEVEL_LOW_ALWAYS_ON.to_le_bytes());
    seal(gtdt)
}

/// A TPM 2.0 with a command response buffer whose registers are at `base`.
fn tpm2(base: u64) -> Vec<u8> {
    const CONTROL_AREA: u64 = 0x40;
    const COMMAND_RESPONSE_BUFFER: u32 = 7;
    let mut tpm2 = sdt_header(b"TPM2", 4);
    tpm2.extend([0; 4]); // a client platform
    tpm2.extend((base + CONTROL_AREA).to_le_bytes());
    tpm2.extend(COMMAND_RESPONSE_BUFFER.to_le_bytes());
    seal(tpm2)
}

/// A definition block without objects.
pub fn empty_dsdt() -> Vec<u8> {
    seal(sdt_header(b"DSDT", 2))
}

/// ACPI Machine Language, as much of it as the DSDT needs.
mod aml {
    /// An operator with a package length, which counts its own bytes.
    fn sized(op: &[u8], body: &[u8]) -> Vec<u8> {
        let mut out = op.to_vec();
        if body.len() + 1 < 1 << 6 {
            out.push(body.len() as u8 + 1);
        } else {
            let more = if body.len() + 2 < 1 << 12 { 1 } else if body.len() + 3 < 1 << 20 { 2 } else { 3 };
            let len = body.len() + 1 + more;
            out.push((more << 6 | len & 15) as u8);
            out.extend((0..more).map(|n| (len >> (4 + 8 * n)) as u8));
        }
        out.extend(body);
        out
    }

    pub fn integer(value: u64) -> Vec<u8> {
        let bytes = value.to_le_bytes();
        match value {
            0 | 1 => vec![value as u8],
            2..=0xFF => [&[0x0A], &bytes[..1]].concat(),
            0x100..=0xFFFF => [&[0x0B], &bytes[..2]].concat(),
            0x1_0000..=0xFFFF_FFFF => [&[0x0C], &bytes[..4]].concat(),
            _ => [&[0x0E], &bytes[..]].concat(),
        }
    }

    pub fn string(text: &str) -> Vec<u8> {
        [&[0x0D], text.as_bytes(), &[0]].concat()
    }

    /// A hardware id of three letters and four hex digits, compressed.
    pub fn eisa(id: &[u8; 7]) -> Vec<u8> {
        let letters = id[..3].iter().fold(0, |v, c| v << 5 | u32::from(c & 31));
        let digits = id[3..].iter().fold(0, |v, &c| v << 4 | char::from(c).to_digit(16).unwrap_or(0));
        [&[0x0C][..], &(letters << 16 | digits).to_be_bytes()].concat()
    }

    pub fn package(elements: &[Vec<u8>]) -> Vec<u8> {
        sized(&[0x12], &[&[elements.len() as u8], &elements.concat()[..]].concat())
    }

    /// Resource descriptors with their end tag, in a buffer.
    pub fn resources(descriptors: &[Vec<u8>]) -> Vec<u8> {
        let mut bytes = descriptors.concat();
        bytes.extend([0x79, 0]);
        sized(&[0x11], &[integer(bytes.len() as u64), bytes].concat())
    }

    pub fn name(name: &[u8; 4], value: Vec<u8>) -> Vec<u8> {
        [&[0x08][..], name, &value].concat()
    }

    pub fn scope(path: &[u8], objects: &[Vec<u8>]) -> Vec<u8> {
        sized(&[0x10], &[path, &objects.concat()].concat())
    }

    pub fn device(name: &[u8; 4], objects: &[Vec<u8>]) -> Vec<u8> {
        sized(&[0x5B, 0x82], &[&name[..], &objects.concat()].concat())
    }

    /// `_OSC` that grants the operating system every feature it asks to control.
    pub fn grant_all_osc() -> Vec<u8> {
        const RETURN_ARG3: [u8; 2] = [0xA4, 0x6B];
        sized(&[0x14], &[&b"_OSC\x04"[..], &RETURN_ARG3].concat())
    }

    /// I/O ports at a fixed place.
    pub fn ports(first: u16, count: u8) -> Vec<u8> {
        let at = first.to_le_bytes();
        vec![0x47, 1, at[0], at[1], at[0], at[1], 1, count]
    }

    /// An edge-triggered ISA interrupt.
    pub fn isa_irq(irq: u32) -> Vec<u8> {
        [&[0x22][..], &(1u16 << irq).to_le_bytes()].concat()
    }

    /// A level-triggered, active-high interrupt by its global number.
    pub fn interrupt(gsi: u32) -> Vec<u8> {
        [&[0x89, 6, 0, 1, 1][..], &gsi.to_le_bytes()].concat()
    }

    /// Writable memory at a fixed 32-bit address.
    pub fn memory32(base: u64, len: u64) -> Vec<u8> {
        [&[0x86, 9, 0, 1][..], &(base as u32).to_le_bytes(), &(len as u32).to_le_bytes()].concat()
    }

    pub enum Window {
        Memory,
        Prefetchable,
        Ports,
        Buses,
    }

    /// Addresses `first..=last` that a bridge passes on, as they are.
    pub fn window(kind: Window, first: u64, last: u64) -> Vec<u8> {
        const FIXED: u8 = 1 << 2 | 1 << 3;
        let (resource, flags) = match kind {
            Window::Memory => (0, 1), // writable, not cacheable
            Window::Prefetchable => (0, 1 | (3 << 1)),
            Window::Ports => (1, 3),
            Window::Buses => (2, 0),
        };
        let (tag, width) = match (resource, last) {
            (0, 0x1_0000_0000..) => (0x8A, 8),
            (0, _) => (0x87, 4),
            _ => (0x88, 2),
        };
        let mut out = vec![tag, 3 + 5 * width as u8, 0, resource, FIXED, flags];
        for field in [0, first, last, 0, last - first + 1] {
            out.extend(&field.to_le_bytes()[..width]);
        }
        out
    }
}

/// The processor and interrupt side of an ARM64 guest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Arm64 {
    /// Each vCPU's affinity register.
    pub mpidrs: Vec<u64>,
    pub gic_distributor: u64,
    pub gic_redistributors: Range<u64>,
    pub gic_its: Option<u64>,
    /// A PL011 and its interrupt.
    pub uart: Option<(u64, u32)>,
    /// PSCI is called with `hvc`, not `smc`.
    pub psci_hvc: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Platform {
    /// The local APICs, IOAPIC, UART and power ports this crate emulates.
    X86 { vcpus: u32, rtc: bool },
    Arm64(Arm64),
}

/// The names of [`FirmwareFiles`] in the firmware configuration device.
pub const RSDP_FILE: &str = "etc/acpi/rsdp";
pub const TABLES_FILE: &str = "etc/acpi/tables";
pub const LOADER_FILE: &str = "etc/table-loader";

pub struct FirmwareFiles {
    pub rsdp: Vec<u8>,
    pub tables: Vec<u8>,
    /// The commands that link the other two, 128 bytes each.
    pub loader: Vec<u8>,
}

/// A table that points at others: its place, and the offset and width of each pointer.
struct Linked {
    start: usize,
    len: usize,
    pointers: Vec<(usize, u8)>,
}

struct Body {
    bytes: Vec<u8>,
    xsdt: u64,
    linked: Vec<Linked>,
}

/// Commands of the table loader. Integers are little-endian, file names NUL-padded to 56 bytes.
#[derive(Default)]
struct Loader(Vec<u8>);

impl Loader {
    const ANYWHERE: u8 = 1;
    /// The segment at `0xF_0000`, where an operating system looks for an RSDP.
    const BIOS_AREA: u8 = 2;

    fn command(&mut self, code: u32, files: &[&str], fields: &[u8]) {
        const LEN: usize = 128;
        const NAME: usize = 56;
        let end = self.0.len() + LEN;
        self.0.extend(code.to_le_bytes());
        for file in files {
            self.0.extend(file.bytes().chain(std::iter::repeat(0)).take(NAME));
        }
        self.0.extend(fields);
        self.0.resize(end, 0);
    }

    fn allocate(&mut self, file: &str, align: u32, zone: u8) {
        self.command(1, &[file], &[&align.to_le_bytes()[..], &[zone]].concat());
    }

    /// Adds the address of the tables file to the pointer at `at`.
    fn add_pointer(&mut self, file: &str, at: usize, size: u8) {
        self.command(2, &[file, TABLES_FILE], &[&(at as u32).to_le_bytes()[..], &[size]].concat());
    }

    fn add_checksum(&mut self, file: &str, at: usize, start: usize, len: usize) {
        self.command(3, &[file], &[at, start, len].map(|v| (v as u32).to_le_bytes()).concat());
    }
}

/// What the tables describe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Machine {
    pub platform: Platform,
    /// The ECAM window, 1 MiB for each of 256 buses.
    pub ecam: u64,
    /// The memory the PCI root passes on. BARs live in it.
    pub pci_memory: Vec<Range<u64>>,
    /// The TPM's registers.
    pub tpm: Option<u64>,
    /// An HPET's base and its id register.
    pub hpet: Option<(u64, u32)>,
}

impl Machine {
    /// All tables for guest memory at `gpa` (aligned to 64 bytes), the RSDP first.
    pub fn tables(&self, gpa: u64) -> Vec<u8> {
        let body = self.body(gpa + ALIGN as u64);
        let mut image = rsdp(body.xsdt);
        image.resize(ALIGN, 0);
        image.extend(body.bytes);
        image
    }

    /// Every table but the RSDP, for guest memory at `gpa`.
    fn body(&self, gpa: u64) -> Body {
        let mut bytes = Vec::new();
        let mut place = |table: Vec<u8>| {
            let at = gpa + bytes.len() as u64;
            bytes.extend(table);
            bytes.resize(bytes.len().next_multiple_of(ALIGN), 0);
            at
        };
        let dsdt = place(self.dsdt(None));
        let (fadt, fadt_pointers, mut tables) = match &self.platform {
            Platform::X86 { vcpus, rtc } => {
                let facs = place(facs());
                let fadt = place(fadt_x86_desktop(dsdt, facs, *rtc));
                (fadt, &[(36, 4), (40, 4), (140, 8)][..], vec![fadt, place(madt_x86(*vcpus))])
            }
            Platform::Arm64(arm) => {
                let fadt = place(fadt_arm64(dsdt, arm.psci_hvc));
                (fadt, &[(140, 8)][..], vec![fadt, place(madt_arm64(arm)), place(gtdt())])
            }
        };
        tables.push(place(mcfg(self.ecam)));
        if let Some((base, id)) = self.hpet {
            tables.push(place(hpet(base, id)));
        }
        if let Some(base) = self.tpm {
            tables.push(place(tpm2(base)));
        }
        let xsdt_pointers = (0..tables.len()).map(|n| (36 + 8 * n, 8)).collect();
        let xsdt = place(xsdt(&tables));
        let linked = vec![
            Linked { start: (fadt - gpa) as usize, len: FADT_LEN, pointers: fadt_pointers.to_vec() },
            Linked { start: (xsdt - gpa) as usize, len: 36 + 8 * tables.len(), pointers: xsdt_pointers },
        ];
        Body { bytes, xsdt, linked }
    }

    /// The same tables for a firmware that chooses their addresses itself: pointers count from
    /// the start of the tables file, and checksums that depend on them are zero, until the
    /// firmware runs the loader's commands.
    pub fn firmware_files(&self) -> FirmwareFiles {
        let Body { bytes: mut tables, xsdt, linked } = self.body(0);
        let mut loader = Loader::default();
        loader.allocate(TABLES_FILE, ALIGN as u32, Loader::ANYWHERE);
        loader.allocate(RSDP_FILE, 16, Loader::BIOS_AREA);
        for table in linked {
            for (at, size) in table.pointers {
                loader.add_pointer(TABLES_FILE, table.start + at, size);
            }
            tables[table.start + 9] = 0;
            loader.add_checksum(TABLES_FILE, table.start + 9, table.start, table.len);
        }
        let mut rsdp = rsdp(xsdt);
        loader.add_pointer(RSDP_FILE, 24, 8);
        for (at, len) in [(8, 20), (32, rsdp.len())] {
            rsdp[at] = 0;
            loader.add_checksum(RSDP_FILE, at, 0, len);
        }
        FirmwareFiles { rsdp, tables, loader: loader.0 }
    }

    pub(crate) fn dsdt(&self, prefetchable: Option<Range<u64>>) -> Vec<u8> {
        use aml::*;
        const ECAM_SIZE: u64 = 256 << 20;
        let resources_of = |list: &[Vec<u8>]| name(b"_CRS", resources(list));
        let vcpus = match &self.platform {
            Platform::X86 { vcpus, .. } => u64::from(*vcpus),
            Platform::Arm64(arm) => arm.mpidrs.len() as u64,
        };
        let mut objects: Vec<Vec<u8>> = (0..vcpus).map(|n| {
            let digit = |shift: u64| char::from_digit((n >> shift & 15) as u32, 16).unwrap_or('0').to_ascii_uppercase() as u8;
            device(&[b'C', digit(8), digit(4), digit(0)], &[name(b"_HID", string("ACPI0007")), name(b"_UID", integer(n))])
        }).collect();

        let mut windows = vec![window(Window::Buses, 0, 255)];
        if matches!(self.platform, Platform::X86 { .. }) {
            // The root keeps the configuration ports for itself.
            windows.extend([ports(0xCF8, 8), window(Window::Ports, 0, 0xCF7), window(Window::Ports, 0xD00, 0xFFFF)]);
        }
        windows.extend(self.pci_memory.iter().filter(|w| !w.is_empty()).map(|w| window(Window::Memory, w.start, w.end - 1)));
        if let Some(w) = prefetchable {
            windows.push(window(Window::Prefetchable, w.start, w.end - 1));
        }
        objects.push(device(b"PCI0", &[
            name(b"_HID", eisa(b"PNP0A08")), name(b"_CID", eisa(b"PNP0A03")), name(b"_UID", integer(0)),
            name(b"_SEG", integer(0)), name(b"_BBN", integer(0)), name(b"_CCA", integer(1)),
            resources_of(&windows), grant_all_osc(),
        ]));
        // Windows uses the ECAM window only if the board claims it.
        let ecam = if self.ecam + ECAM_SIZE <= 1 << 32 { memory32(self.ecam, ECAM_SIZE) } else { window(Window::Memory, self.ecam, self.ecam + ECAM_SIZE - 1) };
        objects.push(device(b"MBRD", &[name(b"_HID", eisa(b"PNP0C02")), name(b"_UID", integer(0)), resources_of(&[ecam])]));
        match &self.platform {
            Platform::X86 { rtc, .. } => {
                objects.push(device(b"COM1", &[
                    name(b"_HID", eisa(b"PNP0501")), name(b"_UID", integer(1)), resources_of(&[ports(COM1_BASE, 8), isa_irq(COM1_GSI)]),
                ]));
                if *rtc {
                    objects.push(device(b"RTC0", &[name(b"_HID", eisa(b"PNP0B00")), resources_of(&[ports(RTC_PORT, 2)])]));
                }
            }
            Platform::Arm64(arm) => objects.extend(arm.uart.map(|(base, gsi)| device(b"COM1", &[
                name(b"_HID", string("ARMH0011")), name(b"_UID", integer(1)), resources_of(&[memory32(base, 0x1000), interrupt(gsi)]),
            ]))),
        }
        if let Some((base, _)) = self.hpet {
            objects.push(device(b"HPET", &[name(b"_HID", eisa(b"PNP0103")), resources_of(&[memory32(base, 0x400)])]));
        }
        if let Some(base) = self.tpm {
            objects.push(device(b"TPM0", &[name(b"_HID", string("MSFT0101")), resources_of(&[memory32(base, TPM_SIZE)])]));
        }

        let mut dsdt = sdt_header(b"DSDT", 2);
        if matches!(self.platform, Platform::X86 { .. }) {
            const SOFT_OFF: u64 = 5;
            dsdt.extend(name(b"_S5_", package(&[integer(SOFT_OFF), integer(SOFT_OFF), integer(0), integer(0)])));
        }
        dsdt.extend(scope(b"\\_SB_", &objects));
        seal(dsdt)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::guest_mem::{ACPI_RSDP_GPA, ECAM_BASE, HIMEM_START};
    use crate::vtpm::{TPM_BASE, TPM_CONTROL_AREA};
    use makepad_os_core::acpi::{checksum8, find_sdt};
    use makepad_os_core::acpi_aml::{eval_s5_from_sdt, S5SleepTypes};
    use makepad_os_core::tpm2::{parse_tpm2_acpi_table, Tpm2AcpiInfo, TPM_START_METHOD_CRB};

    fn u32_at(table: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(table[at..at + 4].try_into().unwrap())
    }

    fn u64_at(table: &[u8], at: usize) -> u64 {
        u64::from_le_bytes(table[at..at + 8].try_into().unwrap())
    }

    /// Finds a table the way an operating system does: RSDP, XSDT, checksums.
    fn find<'a>(image: &'a [u8], gpa: u64, signature: &[u8; 4]) -> Option<&'a [u8]> {
        let read = |at: u64, len: usize| image.get(at.checked_sub(gpa)? as usize..)?.get(..len);
        find_sdt(gpa, &read, signature).ok()
    }

    fn dsdt(image: &[u8], gpa: u64) -> &[u8] {
        let table = &image[(u64_at(find(image, gpa, b"FACP").unwrap(), 140) - gpa) as usize..];
        let table = &table[..u32_at(table, 4) as usize];
        assert_eq!((&table[..4], checksum8(table)), (&b"DSDT"[..], 0));
        table
    }

    /// The MADT's entries of one type.
    fn entries(madt: &[u8], kind: u8) -> Vec<&[u8]> {
        let (mut rest, mut found) = (&madt[44..], Vec::new());
        while !rest.is_empty() {
            let (entry, next) = rest.split_at(rest[1].into());
            if entry[0] == kind {
                found.push(entry);
            }
            rest = next;
        }
        found
    }

    /// Walks AML packages so that every length must fit its parent; returns the devices.
    fn devices(mut aml: &[u8], found: &mut Vec<String>) {
        let length = |aml: &[u8]| {
            let more = usize::from(aml[0] >> 6);
            let low = usize::from(aml[0] & if more == 0 { 63 } else { 15 });
            (1 + more, (0..more).fold(low, |len, n| len | usize::from(aml[1 + n]) << (4 + 8 * n)))
        };
        while !aml.is_empty() {
            let op = if aml[0] == 0x5B { 2 } else { 1 };
            aml = match aml[0] {
                0x10 | 0x5B => {
                    let (start, len) = length(&aml[op..]);
                    let name = if aml[0] == 0x10 { 5 } else { 4 };
                    let body = &aml[op + start..op + len];
                    if aml[0] == 0x5B {
                        found.push(String::from_utf8(body[..4].to_vec()).unwrap());
                    }
                    devices(&body[name..], found);
                    &aml[op + len..]
                }
                0x14 => &aml[1 + length(&aml[1..]).1..],
                0x08 => {
                    let value = &aml[5..];
                    &value[match value[0] {
                        0 | 1 => 1,
                        0x0A => 2,
                        0x0B => 3,
                        0x0C => 5,
                        0x0D => value.iter().position(|&b| b == 0).unwrap() + 1,
                        0x0E => 9,
                        0x11 | 0x12 => 1 + length(&value[1..]).1,
                        op => panic!("value {op:#x}"),
                    }..]
                }
                op => panic!("object {op:#x}"),
            };
        }
    }

    #[test]
    fn x86_tables_describe_the_machine() {
        let machine = Machine {
            platform: Platform::X86 { vcpus: 32, rtc: true }, ecam: ECAM_BASE,
            pci_memory: vec![0xC000_0000..0xD000_0000, 0x20_0000_0000..0x30_0000_0000],
            tpm: Some(TPM_BASE), hpet: Some((0xFED0_0000, 0x8086_A201)),
        };
        let image = machine.tables(ACPI_RSDP_GPA);
        assert!(ACPI_RSDP_GPA + image.len() as u64 <= HIMEM_START);
        assert_eq!((checksum8(&image[..20]), checksum8(&image[..36])), (0, 0));
        let table = |signature| find(&image, ACPI_RSDP_GPA, signature);
        assert_eq!(entries(table(b"APIC").unwrap(), 0).len(), 32);
        assert_eq!(u32_at(entries(table(b"APIC").unwrap(), 1)[0], 4) as u64, IOAPIC_BASE);
        assert_eq!(u64_at(table(b"MCFG").unwrap(), 44), ECAM_BASE);
        assert_eq!(u64_at(table(b"HPET").unwrap(), 44), 0xFED0_0000);
        assert_eq!(table(b"HPET").unwrap().len(), 56);
        assert_eq!(parse_tpm2_acpi_table(table(b"TPM2").unwrap()), Some(Tpm2AcpiInfo { control_area_phys: TPM_CONTROL_AREA, start_method: TPM_START_METHOD_CRB }));
        assert!(table(b"GTDT").is_none());

        let fadt = table(b"FACP").unwrap();
        assert_eq!((fadt.len(), fadt[108], fadt[109] & BOOT_NO_RTC as u8), (FADT_LEN, CENTURY, 0));
        let facs = &image[u32_at(fadt, 36) as usize - ACPI_RSDP_GPA as usize..];
        assert_eq!((&facs[..4], u32_at(fadt, 36) % 64), (&b"FACS"[..], 0));
        let dsdt = dsdt(&image, ACPI_RSDP_GPA);
        assert_eq!(eval_s5_from_sdt(dsdt), Ok(S5SleepTypes { slp_typ_a: 5, slp_typ_b: 5 }));
        let mut found = Vec::new();
        devices(&dsdt[36..], &mut found);
        assert_eq!((found[0].as_str(), found[31].as_str()), ("C000", "C01F"));
        assert_eq!(found[32..], ["PCI0", "MBRD", "COM1", "RTC0", "HPET", "TPM0"]);
        // The compressed PNP0A08, and the upper window's last byte.
        assert!(dsdt.windows(5).any(|w| w == [0x0C, 0x41, 0xD0, 0x0A, 0x08]));
        assert!(dsdt.windows(8).any(|w| w == 0x2F_FFFF_FFFFu64.to_le_bytes()));

        let plain = Machine { platform: Platform::X86 { vcpus: 1, rtc: false }, pci_memory: Vec::new(), tpm: None, hpet: None, ..machine }.tables(0x8000);
        assert!(find(&plain, 0x8000, b"TPM2").is_none() && find(&plain, 0x8000, b"HPET").is_none());
        assert_ne!(find(&plain, 0x8000, b"FACP").unwrap()[109] & BOOT_NO_RTC as u8, 0);
    }

    /// Does what a firmware does with the loader's commands, for files at the addresses `place` gives.
    pub(crate) fn link(files: &FirmwareFiles, place: impl Fn(&str) -> u64) -> [Vec<u8>; 2] {
        let mut blobs = [files.rsdp.clone(), files.tables.clone()];
        let index = |name: &str| [RSDP_FILE, TABLES_FILE].iter().position(|&f| f == name).unwrap();
        let mut allocated = Vec::new();
        assert_eq!(files.loader.len() % 128, 0);
        for command in files.loader.chunks(128) {
            let name = |at: usize| std::str::from_utf8(&command[at..at + 56]).unwrap().trim_end_matches('\0');
            let file = name(4);
            match u32_at(command, 0) {
                1 => {
                    assert_eq!((place(file) % u64::from(u32_at(command, 60)), matches!(command[64], 1 | 2)), (0, true));
                    allocated.push(file.to_string());
                }
                2 => {
                    assert!([file, name(60)].iter().all(|f| allocated.iter().any(|a| a == f)));
                    let (at, size) = (u32_at(command, 116) as usize, command[120] as usize);
                    let pointer = &mut blobs[index(file)][at..at + size];
                    let mut value = [0; 8];
                    value[..size].copy_from_slice(pointer);
                    assert!(u64::from_le_bytes(value) < files.tables.len() as u64);
                    pointer.copy_from_slice(&(u64::from_le_bytes(value) + place(name(60))).to_le_bytes()[..size]);
                }
                3 => {
                    let [at, start, len] = [60, 64, 68].map(|n| u32_at(command, n) as usize);
                    let blob = &mut blobs[index(file)];
                    assert_eq!(blob[at], 0);
                    blob[at] = 0u8.wrapping_sub(checksum8(&blob[start..start + len]));
                }
                code => panic!("command {code}"),
            }
        }
        blobs
    }

    #[test]
    fn a_firmware_links_the_same_tables_wherever_it_puts_them() {
        let machine = Machine {
            platform: Platform::X86 { vcpus: 4, rtc: true }, ecam: 0xE000_0000,
            pci_memory: vec![0xC000_0000..0xE000_0000], tpm: Some(TPM_BASE), hpet: None,
        };
        let files = machine.firmware_files();
        for at in [ACPI_RSDP_GPA, 0x7F00_0000] {
            let [mut image, tables] = link(&files, |file| if file == RSDP_FILE { at } else { at + 64 });
            image.resize(64, 0);
            image.extend(tables);
            assert!(image == machine.tables(at), "at {at:#x}");
        }
    }

    #[test]
    fn arm64_tables_describe_a_gicv3_machine() {
        const AT: u64 = 0x4000_0000;
        let arm = Arm64 {
            mpidrs: vec![0, 1, 0x100, 0x101], gic_distributor: 0x0800_0000, gic_redistributors: 0x080A_0000..0x0812_0000,
            gic_its: Some(0x0808_0000), uart: Some((0x0900_0000, 33)), psci_hvc: true,
        };
        let machine = Machine {
            platform: Platform::Arm64(arm), ecam: 0x40_1000_0000, pci_memory: vec![0x1000_0000..0x3000_0000],
            tpm: Some(0x0C00_0000), hpet: None,
        };
        let image = machine.tables(AT);
        let madt = find(&image, AT, b"APIC").unwrap();
        let cpus = entries(madt, 0x0B);
        assert_eq!(cpus.iter().map(|c| (u32_at(c, 8), u32_at(c, 12), u64_at(c, 68))).collect::<Vec<_>>(), [(0, 1, 0), (1, 1, 1), (2, 1, 0x100), (3, 1, 0x101)]);
        let distributor = entries(madt, 0x0C)[0];
        assert_eq!((u64_at(distributor, 8), distributor[20]), (0x0800_0000, 3));
        let redistributors = entries(madt, 0x0E)[0];
        assert_eq!((u64_at(redistributors, 4), u32_at(redistributors, 12)), (0x080A_0000, 0x8_0000));
        assert_eq!(u64_at(entries(madt, 0x0F)[0], 8), 0x0808_0000);
        let gtdt = find(&image, AT, b"GTDT").unwrap();
        assert_eq!((gtdt.len(), u32_at(gtdt, 64), u32_at(gtdt, 56)), (104, 27, 30));
        let fadt = find(&image, AT, b"FACP").unwrap();
        assert_eq!((u32_at(fadt, FADT_FLAGS) >> 20 & 1, fadt[129], u32_at(fadt, 36)), (1, 3, 0));
        assert_eq!(u64_at(find(&image, AT, b"MCFG").unwrap(), 44), 0x40_1000_0000);
        assert!(find(&image, AT, b"TPM2").is_some());
        let mut found = Vec::new();
        devices(&dsdt(&image, AT)[36..], &mut found);
        assert_eq!(found, ["C000", "C001", "C002", "C003", "PCI0", "MBRD", "COM1", "TPM0"]);
    }
}
