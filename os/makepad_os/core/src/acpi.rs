//! ACPI 2.0 RSDP -> XSDT/RSDT -> the fixed tables the kernel reads: MADT (processors and
//! interrupt controllers), MCFG (PCI Express), HPET and FADT (clocks and the reset register)
//! and IVRS (the IOMMU). No AML. Reads physical memory only through the closure it is given,
//! so it runs over the kernel's direct map and over a byte buffer in host tests.

use crate::hal::HalError;

pub const MAX_MADT_CPUS: usize = 64;
pub const MAX_MADT_IOAPICS: usize = 8;
pub const MAX_MADT_ISOS: usize = 24;

pub const RSDP_SIGNATURE: [u8; 8] = *b"RSD PTR ";
pub const SDT_HEADER_LEN: usize = 36;
const MAX_TABLE_LEN: usize = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MadtCpu {
    pub acpi_uid: u32,
    pub apic_id: u32,
    pub enabled: bool,
    pub is_x2apic: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MadtIoApic {
    pub id: u8,
    pub phys_addr: u32,
    pub gsi_base: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MadtIso {
    pub bus: u8,
    pub source_irq: u8,
    pub gsi: u32,
    pub flags: u16,
}

pub struct MadtInfo {
    pub lapic_phys_addr: u64,
    pub has_legacy_pic: bool,
    pub cpus: [MadtCpu; MAX_MADT_CPUS],
    pub cpu_count: usize,
    pub ioapics: [MadtIoApic; MAX_MADT_IOAPICS],
    pub ioapic_count: usize,
    pub isos: [MadtIso; MAX_MADT_ISOS],
    pub iso_count: usize,
}

impl MadtInfo {
    pub const fn empty() -> Self {
        Self {
            lapic_phys_addr: 0,
            has_legacy_pic: false,
            cpus: [MadtCpu { acpi_uid: 0, apic_id: 0, enabled: false, is_x2apic: false }; MAX_MADT_CPUS],
            cpu_count: 0,
            ioapics: [MadtIoApic { id: 0, phys_addr: 0, gsi_base: 0 }; MAX_MADT_IOAPICS],
            ioapic_count: 0,
            isos: [MadtIso { bus: 0, source_irq: 0, gsi: 0, flags: 0 }; MAX_MADT_ISOS],
            iso_count: 0,
        }
    }
}

/// Sum of all bytes modulo 256; a valid ACPI structure sums to 0.
pub fn checksum8(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |a, &b| a.wrapping_add(b))
}

fn le16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}
fn le32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}
fn le64(b: &[u8], off: usize) -> u64 {
    u64::from(le32(b, off)) | u64::from(le32(b, off + 4)) << 32
}

fn read_table<'a, F>(phys: u64, read_phys: &F) -> Result<&'a [u8], HalError>
where
    F: Fn(u64, usize) -> Option<&'a [u8]>,
{
    let header = read_phys(phys, SDT_HEADER_LEN).ok_or(HalError::NotMapped)?;
    let len = le32(header, 4) as usize;
    if !(SDT_HEADER_LEN..=MAX_TABLE_LEN).contains(&len) {
        return Err(HalError::InvalidArg);
    }
    let table = read_phys(phys, len).ok_or(HalError::NotMapped)?;
    if checksum8(table) != 0 {
        return Err(HalError::InvalidArg);
    }
    Ok(table)
}

fn parse_madt(table: &[u8]) -> Result<MadtInfo, HalError> {
    if table.len() < 44 {
        return Err(HalError::InvalidArg);
    }
    let mut info = MadtInfo::empty();
    info.lapic_phys_addr = u64::from(le32(table, 36));
    info.has_legacy_pic = le32(table, 40) & 1 != 0;
    let mut off = 44;
    while off + 2 <= table.len() {
        let kind = table[off];
        let len = table[off + 1] as usize;
        if len < 2 || off + len > table.len() {
            return Err(HalError::InvalidArg);
        }
        let e = &table[off..off + len];
        match kind {
            0 if len >= 8 => {
                if info.cpu_count < MAX_MADT_CPUS {
                    info.cpus[info.cpu_count] =
                        MadtCpu { acpi_uid: u32::from(e[2]), apic_id: u32::from(e[3]), enabled: le32(e, 4) & 1 != 0, is_x2apic: false };
                    info.cpu_count += 1;
                }
            }
            1 if len >= 12 => {
                if info.ioapic_count < MAX_MADT_IOAPICS {
                    info.ioapics[info.ioapic_count] = MadtIoApic { id: e[2], phys_addr: le32(e, 4), gsi_base: le32(e, 8) };
                    info.ioapic_count += 1;
                }
            }
            2 if len >= 10 => {
                if info.iso_count < MAX_MADT_ISOS {
                    info.isos[info.iso_count] = MadtIso { bus: e[2], source_irq: e[3], gsi: le32(e, 4), flags: le16(e, 8) };
                    info.iso_count += 1;
                }
            }
            5 if len >= 12 => info.lapic_phys_addr = le64(e, 4),
            9 if len >= 16 => {
                if info.cpu_count < MAX_MADT_CPUS {
                    info.cpus[info.cpu_count] =
                        MadtCpu { acpi_uid: le32(e, 12), apic_id: le32(e, 4), enabled: le32(e, 8) & 1 != 0, is_x2apic: true };
                    info.cpu_count += 1;
                }
            }
            _ => {}
        }
        off += len;
    }
    Ok(info)
}

/// Walks RSDP -> XSDT (or RSDT) and returns the first table with signature `sig`, checksum
/// verified.
pub fn find_sdt<'a, F>(rsdp_phys: u64, read_phys: &F, sig: &[u8; 4]) -> Result<&'a [u8], HalError>
where
    F: Fn(u64, usize) -> Option<&'a [u8]>,
{
    let rsdp = read_phys(rsdp_phys, 20).ok_or(HalError::NotMapped)?;
    if rsdp[0..8] != RSDP_SIGNATURE || checksum8(rsdp) != 0 {
        return Err(HalError::InvalidArg);
    }
    let revision = rsdp[15];
    let mut root_phys = u64::from(le32(rsdp, 16));
    let mut entry_size = 4;
    if revision >= 2 {
        let len = le32(read_phys(rsdp_phys, 36).ok_or(HalError::NotMapped)?, 20) as usize;
        if !(36..=4096).contains(&len) {
            return Err(HalError::InvalidArg);
        }
        let full = read_phys(rsdp_phys, len).ok_or(HalError::NotMapped)?;
        if checksum8(full) != 0 {
            return Err(HalError::InvalidArg);
        }
        let xsdt = le64(full, 24);
        if xsdt != 0 {
            root_phys = xsdt;
            entry_size = 8;
        }
    }
    let root = read_table(root_phys, read_phys)?;
    let want: &[u8; 4] = if entry_size == 8 { b"XSDT" } else { b"RSDT" };
    if &root[0..4] != want {
        return Err(HalError::InvalidArg);
    }
    let mut off = SDT_HEADER_LEN;
    while off + entry_size <= root.len() {
        let phys = if entry_size == 8 { le64(root, off) } else { u64::from(le32(root, off)) };
        off += entry_size;
        let Some(header) = read_phys(phys, SDT_HEADER_LEN) else { continue };
        if &header[0..4] == sig {
            return read_table(phys, read_phys);
        }
    }
    Err(HalError::NotMapped)
}

/// Finds and parses the MADT, starting at the RSDP.
///
/// # Safety
/// `read_phys(phys, len)` must return memory that stays valid and unchanged for `'a`.
pub unsafe fn parse_madt_from_rsdp<'a, F>(rsdp_phys: u64, read_phys: F) -> Result<MadtInfo, HalError>
where
    F: Fn(u64, usize) -> Option<&'a [u8]>,
{
    parse_madt(find_sdt(rsdp_phys, &read_phys, b"APIC")?)
}

/// ECAM windows kept from one MCFG; a table with more sets `McfgInfo::truncated`.
pub const MAX_MCFG_ENTRIES: usize = 32;

/// One PCIe segment's ECAM window: buses `bus_start..=bus_end` at `base`, 1 MiB per bus.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct McfgEntry {
    pub base: u64,
    pub segment: u16,
    pub bus_start: u8,
    pub bus_end: u8,
}

impl McfgEntry {
    /// Physical address of a function's configuration space, if the bus is in this window.
    pub fn config_phys(&self, bus: u8, dev: u8, func: u8) -> Option<u64> {
        (self.bus_start..=self.bus_end).contains(&bus).then(|| self.base + crate::pci::ecam_offset(self.bus_start, bus, dev, func))
    }
    pub fn len(&self) -> u64 {
        (u64::from(self.bus_end) - u64::from(self.bus_start) + 1) * crate::pci::ECAM_BUS_LEN
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct McfgInfo {
    pub entries: [McfgEntry; MAX_MCFG_ENTRIES],
    pub count: usize,
    /// The table listed more than `MAX_MCFG_ENTRIES` windows: the rest were skipped.
    pub truncated: bool,
}

/// The MCFG body: 8 reserved bytes after the header, then 16-byte allocation records.
fn parse_mcfg(table: &[u8]) -> Result<McfgInfo, HalError> {
    if table.len() < SDT_HEADER_LEN + 8 || (table.len() - SDT_HEADER_LEN - 8) % 16 != 0 {
        return Err(HalError::InvalidArg);
    }
    let mut info = McfgInfo::default();
    for record in table[SDT_HEADER_LEN + 8..].chunks_exact(16) {
        let entry = McfgEntry { base: le64(record, 0), segment: le16(record, 8), bus_start: record[10], bus_end: record[11] };
        if entry.bus_end < entry.bus_start || entry.base == 0 {
            return Err(HalError::InvalidArg);
        }
        if info.count < MAX_MCFG_ENTRIES {
            info.entries[info.count] = entry;
            info.count += 1;
        } else {
            info.truncated = true;
        }
    }
    Ok(info)
}

/// Finds and parses the MCFG (PCI Express ECAM windows), starting at the RSDP. `NotMapped` when
/// the machine lists none.
///
/// # Safety
/// `read_phys(phys, len)` must return memory that stays valid and unchanged for `'a`.
pub unsafe fn parse_mcfg_from_rsdp<'a, F>(rsdp_phys: u64, read_phys: F) -> Result<McfgInfo, HalError>
where
    F: Fn(u64, usize) -> Option<&'a [u8]>,
{
    parse_mcfg(find_sdt(rsdp_phys, &read_phys, b"MCFG")?)
}

/// One register of the fixed hardware as ACPI names it (a Generic Address Structure).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AcpiGas {
    /// 0: memory, 1: I/O port. Other spaces (PCI configuration, embedded controller) are not
    /// reached without AML and are reported as they are.
    pub space: u8,
    pub bit_width: u8,
    pub address: u64,
}

pub const GAS_SPACE_MEMORY: u8 = 0;
pub const GAS_SPACE_IO: u8 = 1;

fn gas(table: &[u8], off: usize) -> AcpiGas {
    AcpiGas { space: table[off], bit_width: table[off + 1], address: le64(table, off + 4) }
}

/// The High Precision Event Timer's register block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HpetInfo {
    pub phys_addr: u64,
}

/// The longest tick the HPET specification allows: 100 ns, in femtoseconds.
pub const HPET_MAX_PERIOD_FS: u32 = 100_000_000;

/// The HPET table: the register block's address is the 64-bit field at offset 44, inside a
/// Generic Address Structure that must name memory.
fn parse_hpet(table: &[u8]) -> Result<HpetInfo, HalError> {
    if table.len() < 56 {
        return Err(HalError::InvalidArg);
    }
    let base = gas(table, 40);
    if base.space != GAS_SPACE_MEMORY || base.address == 0 {
        return Err(HalError::InvalidArg);
    }
    Ok(HpetInfo { phys_addr: base.address })
}

/// Finds and parses the HPET table. `NotMapped` when the machine lists none.
///
/// # Safety
/// `read_phys(phys, len)` must return memory that stays valid and unchanged for `'a`.
pub unsafe fn parse_hpet_from_rsdp<'a, F>(rsdp_phys: u64, read_phys: F) -> Result<HpetInfo, HalError>
where
    F: Fn(u64, usize) -> Option<&'a [u8]>,
{
    parse_hpet(find_sdt(rsdp_phys, &read_phys, b"HPET")?)
}

/// The ACPI power-management timer's rate: a fixed 3.579545 MHz.
pub const PM_TIMER_HZ: u64 = 3_579_545;

/// What the kernel reads from the FADT.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FadtInfo {
    /// CMOS register containing the century, or zero when absent.
    pub rtc_century_reg: u8,
    /// The I/O port of the power-management timer, 0 without one.
    pub pm_timer_port: u16,
    /// The timer counts 32 bits; without the flag, 24.
    pub pm_timer_32bit: bool,
    /// The register a reset is asked through, and the byte to write there.
    pub reset: Option<(AcpiGas, u8)>,
}

/// The FADT: the timer's port at offset 76 (four bytes long, at 91), the flags at 112 (bit 8:
/// the timer is 32 bits wide; bit 10: the reset register is there), the reset register at 116
/// and its value at 128. An ACPI 1.0 table ends at 116 and has no reset register.
fn parse_fadt(table: &[u8]) -> Result<FadtInfo, HalError> {
    if table.len() < 116 {
        return Err(HalError::InvalidArg);
    }
    let flags = le32(table, 112);
    let port = le32(table, 76);
    let has_timer = port != 0 && port <= 0xFFFC && table[91] == 4;
    let mut info = FadtInfo { rtc_century_reg: table[108], pm_timer_port: if has_timer { port as u16 } else { 0 }, pm_timer_32bit: has_timer && flags & (1 << 8) != 0, reset: None };
    if table.len() >= 129 && flags & (1 << 10) != 0 {
        let reg = gas(table, 116);
        // The register is one byte wide by definition; a port must be a real port.
        let reachable = match reg.space {
            GAS_SPACE_MEMORY => reg.address != 0,
            GAS_SPACE_IO => reg.address != 0 && reg.address <= 0xFFFF,
            _ => false,
        };
        if reachable && reg.bit_width == 8 {
            info.reset = Some((reg, table[128]));
        }
    }
    Ok(info)
}

/// Finds and parses the FADT (signature `FACP`). `NotMapped` when the machine lists none.
///
/// # Safety
/// `read_phys(phys, len)` must return memory that stays valid and unchanged for `'a`.
pub unsafe fn parse_fadt_from_rsdp<'a, F>(rsdp_phys: u64, read_phys: F) -> Result<FadtInfo, HalError>
where
    F: Fn(u64, usize) -> Option<&'a [u8]>,
{
    parse_fadt(find_sdt(rsdp_phys, &read_phys, b"FACP")?)
}

/// IOMMUs kept from one IVRS; a table with more sets `IvrsInfo::truncated`.
pub const MAX_IVRS_IOMMUS: usize = 8;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IvrsInfo {
    /// The register base of each IOMMU, each once.
    pub bases: [u64; MAX_IVRS_IOMMUS],
    pub count: usize,
    pub truncated: bool,
}

/// The IVRS: 48 bytes of header, then blocks of `type: u8, flags: u8, length: u16`. The
/// hardware definition blocks (types 0x10, 0x11 and 0x40) carry the IOMMU's register base at
/// offset 8; one IOMMU is usually described by two of them. Memory definition blocks are
/// skipped by their length.
fn parse_ivrs(table: &[u8]) -> Result<IvrsInfo, HalError> {
    if table.len() < 48 {
        return Err(HalError::InvalidArg);
    }
    let mut info = IvrsInfo::default();
    let mut off = 48;
    while off + 4 <= table.len() {
        let kind = table[off];
        let len = le16(table, off + 2) as usize;
        if len < 4 || off + len > table.len() {
            return Err(HalError::InvalidArg);
        }
        if matches!(kind, 0x10 | 0x11 | 0x40) {
            if len < 24 {
                return Err(HalError::InvalidArg);
            }
            let base = le64(table, off + 8);
            if base != 0 && !info.bases[..info.count].contains(&base) {
                if info.count < MAX_IVRS_IOMMUS {
                    info.bases[info.count] = base;
                    info.count += 1;
                } else {
                    info.truncated = true;
                }
            }
        }
        off += len;
    }
    Ok(info)
}

/// Finds and parses the IVRS (the I/O virtualization table of a machine with an IOMMU of the
/// AMD kind). `NotMapped` when the machine lists none.
///
/// # Safety
/// `read_phys(phys, len)` must return memory that stays valid and unchanged for `'a`.
pub unsafe fn parse_ivrs_from_rsdp<'a, F>(rsdp_phys: u64, read_phys: F) -> Result<IvrsInfo, HalError>
where
    F: Fn(u64, usize) -> Option<&'a [u8]>,
{
    parse_ivrs(find_sdt(rsdp_phys, &read_phys, b"IVRS")?)
}

/// Does the machine list a table with this signature (checksum verified)?
///
/// # Safety
/// `read_phys(phys, len)` must return memory that stays valid and unchanged for `'a`.
pub unsafe fn table_present<'a, F>(rsdp_phys: u64, read_phys: F, sig: &[u8; 4]) -> bool
where
    F: Fn(u64, usize) -> Option<&'a [u8]>,
{
    find_sdt(rsdp_phys, &read_phys, sig).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;
    use std::vec::Vec;

    const BASE: u64 = 0xE_0000;

    fn sdt(sig: &[u8; 4], rev: u8, body: &[u8]) -> Vec<u8> {
        let mut t = vec![0u8; SDT_HEADER_LEN];
        t[0..4].copy_from_slice(sig);
        t[4..8].copy_from_slice(&((SDT_HEADER_LEN + body.len()) as u32).to_le_bytes());
        t[8] = rev;
        t[10..16].copy_from_slice(b"MKPDOS");
        t.extend_from_slice(body);
        t[9] = 0u8.wrapping_sub(checksum8(&t));
        t
    }

    /// RSDP v2 at BASE, XSDT at BASE+0x100, MADT at BASE+0x200.
    fn build_image() -> Vec<u8> {
        let mut madt_body = Vec::new();
        madt_body.extend_from_slice(&0xFEE0_0000u32.to_le_bytes());
        madt_body.extend_from_slice(&1u32.to_le_bytes()); // PCAT_COMPAT
        madt_body.extend_from_slice(&[0, 8, 0, 0, 1, 0, 0, 0]); // LAPIC uid 0, id 0, enabled
        madt_body.extend_from_slice(&[0, 8, 1, 1, 1, 0, 0, 0]); // LAPIC uid 1, id 1, enabled
        madt_body.extend_from_slice(&[0, 8, 9, 9, 0, 0, 0, 0]); // LAPIC uid 9, disabled
        for (uid, id) in [(2u32, 0x102u32), (3, 0x103)] {
            madt_body.extend_from_slice(&[9, 16, 0, 0]);
            madt_body.extend_from_slice(&id.to_le_bytes());
            madt_body.extend_from_slice(&1u32.to_le_bytes());
            madt_body.extend_from_slice(&uid.to_le_bytes());
        }
        madt_body.extend_from_slice(&[1, 12, 4, 0]);
        madt_body.extend_from_slice(&0xFEC0_0000u32.to_le_bytes());
        madt_body.extend_from_slice(&0u32.to_le_bytes());
        for (src, gsi, flags) in [(0u8, 2u32, 0u16), (9, 9, 0x000D)] {
            madt_body.extend_from_slice(&[2, 10, 0, src]);
            madt_body.extend_from_slice(&gsi.to_le_bytes());
            madt_body.extend_from_slice(&flags.to_le_bytes());
        }
        madt_body.extend_from_slice(&[0x7F, 6, 1, 2, 3, 4]); // unknown entry: skipped
        let madt = sdt(b"APIC", 3, &madt_body);
        let xsdt = sdt(b"XSDT", 1, &(BASE + 0x200).to_le_bytes());

        let mut rsdp = vec![0u8; 36];
        rsdp[0..8].copy_from_slice(&RSDP_SIGNATURE);
        rsdp[9..15].copy_from_slice(b"MKPDOS");
        rsdp[15] = 2;
        rsdp[20..24].copy_from_slice(&36u32.to_le_bytes());
        rsdp[24..32].copy_from_slice(&(BASE + 0x100).to_le_bytes());
        rsdp[8] = 0u8.wrapping_sub(checksum8(&rsdp[..20]));
        rsdp[32] = 0u8.wrapping_sub(checksum8(&rsdp));

        let mut image = vec![0u8; 0x400];
        image[..rsdp.len()].copy_from_slice(&rsdp);
        image[0x100..0x100 + xsdt.len()].copy_from_slice(&xsdt);
        image[0x200..0x200 + madt.len()].copy_from_slice(&madt);
        image
    }

    /// `build_image` plus an MCFG at BASE+0x400 listed second in the XSDT: segment 0 buses
    /// 0..=1 at 0xB000_0000 and segment 1 buses 0x10..=0x1F at 0x40_0000_0000.
    fn build_image_with_mcfg() -> Vec<u8> {
        let mut image = build_image();
        let mut body = vec![0u8; 8];
        for (base, seg, start, end) in [(0xB000_0000u64, 0u16, 0u8, 1u8), (0x40_0000_0000, 1, 0x10, 0x1F)] {
            body.extend_from_slice(&base.to_le_bytes());
            body.extend_from_slice(&seg.to_le_bytes());
            body.extend_from_slice(&[start, end, 0, 0, 0, 0]);
        }
        let mcfg = sdt(b"MCFG", 1, &body);
        let mut entries = (BASE + 0x200).to_le_bytes().to_vec();
        entries.extend_from_slice(&(BASE + 0x400).to_le_bytes());
        let xsdt = sdt(b"XSDT", 1, &entries);
        image.resize(0x500, 0);
        image[0x100..0x100 + xsdt.len()].copy_from_slice(&xsdt);
        image[0x400..0x400 + mcfg.len()].copy_from_slice(&mcfg);
        image
    }

    fn read_in<'a>(image: &'a [u8]) -> impl Fn(u64, usize) -> Option<&'a [u8]> {
        move |phys: u64, len: usize| {
            let off = phys.checked_sub(BASE)? as usize;
            image.get(off..off.checked_add(len)?)
        }
    }

    #[test]
    fn mcfg_parses_ecam_segments_and_rejects_bad_checksum() {
        let image = build_image_with_mcfg();
        let mcfg = unsafe { parse_mcfg_from_rsdp(BASE, read_in(&image)) }.expect("valid MCFG parses");
        assert_eq!(mcfg.count, 2);
        assert!(!mcfg.truncated);
        assert_eq!(mcfg.entries[0], McfgEntry { base: 0xB000_0000, segment: 0, bus_start: 0, bus_end: 1 });
        assert_eq!(mcfg.entries[1], McfgEntry { base: 0x40_0000_0000, segment: 1, bus_start: 0x10, bus_end: 0x1F });
        assert_eq!(mcfg.entries[0].config_phys(0, 1, 0), Some(0xB000_8000), "00:01.0 is 32 KiB into the window");
        assert_eq!(mcfg.entries[1].config_phys(0x11, 0, 0), Some(0x40_0010_0000), "a window counts buses from its first");
        assert_eq!(mcfg.entries[0].config_phys(2, 0, 0), None, "a bus outside the window has no address");
        assert_eq!((mcfg.entries[0].len(), mcfg.entries[1].len()), (2 << 20, 16 << 20));
        // The MADT still parses through the shared root walk, now with two XSDT entries.
        assert_eq!(unsafe { parse_madt_from_rsdp(BASE, read_in(&image)) }.map(|m| m.cpu_count).ok(), Some(5));

        let mut bad = image.clone();
        bad[0x400 + 44] ^= 0x01; // one bit of the first record's base
        assert_eq!(unsafe { parse_mcfg_from_rsdp(BASE, read_in(&bad)) }.err(), Some(HalError::InvalidArg), "a bad checksum is refused");
        assert_eq!(unsafe { parse_mcfg_from_rsdp(BASE, read_in(&build_image())) }.err(), Some(HalError::NotMapped), "no MCFG: none listed");
        let mut torn = image.clone();
        torn[0x400 + 4] = 52; // a length that is no whole record
        let fix = 0u8.wrapping_sub(checksum8(&torn[0x400..0x400 + 52]).wrapping_sub(torn[0x409]));
        torn[0x409] = fix;
        assert_eq!(unsafe { parse_mcfg_from_rsdp(BASE, read_in(&torn)) }.err(), Some(HalError::InvalidArg), "a torn record is refused");
    }

    #[test]
    fn mcfg_32_segments_and_truncation_flag() {
        let mcfg_of = |segments: u16| {
            let mut body = vec![0u8; 8];
            for seg in 0..segments {
                body.extend_from_slice(&(0xB000_0000u64 + (u64::from(seg) << 28)).to_le_bytes());
                body.extend_from_slice(&seg.to_le_bytes());
                body.extend_from_slice(&[0, 0xFF, 0, 0, 0, 0]);
            }
            parse_mcfg(&sdt(b"MCFG", 1, &body))
        };
        let two = mcfg_of(2).expect("2 segments parse");
        assert_eq!((two.count, two.truncated), (2, false), "a small table is kept whole");
        let full = mcfg_of(MAX_MCFG_ENTRIES as u16).expect("32 segments parse");
        assert_eq!((full.count, full.truncated), (32, false), "exactly 32 segments fit");
        let many = mcfg_of(35).expect("35 segments parse");
        assert_eq!((many.count, many.truncated), (32, true), "the first 32 of 35 are kept, and the loss is reported");
        for (i, e) in many.entries.iter().enumerate() {
            assert_eq!(*e, McfgEntry { base: 0xB000_0000 + ((i as u64) << 28), segment: i as u16, bus_start: 0, bus_end: 0xFF }, "entry {i} kept in order");
        }
    }

    /// `build_image` plus an HPET at BASE+0x400, a FADT at BASE+0x500 and an IVRS at BASE+0x700,
    /// all listed in the XSDT after the MADT.
    fn build_image_with_clocks_and_iommu(fadt_flags: u32, fadt_len: usize) -> Vec<u8> {
        let mut image = build_image();
        image.resize(0x900, 0);
        let mut put = |at: usize, table: &[u8]| image[at..at + table.len()].copy_from_slice(table);

        let mut hpet = vec![0u8; 20];
        hpet[0..4].copy_from_slice(&0x0001_A201u32.to_le_bytes()); // event timer block id
        hpet[5] = 64; // register bit width; space id 0 = memory
        hpet[8..16].copy_from_slice(&0xFED0_0000u64.to_le_bytes());
        put(0x400, &sdt(b"HPET", 1, &hpet));

        let mut fadt = vec![0u8; fadt_len - SDT_HEADER_LEN];
        let at = |off: usize| off - SDT_HEADER_LEN;
        fadt[at(76)..at(80)].copy_from_slice(&0x0608u32.to_le_bytes());
        fadt[at(91)] = 4;
        fadt[at(112)..at(116)].copy_from_slice(&fadt_flags.to_le_bytes());
        if fadt_len >= 129 {
            fadt[at(116)] = GAS_SPACE_IO;
            fadt[at(117)] = 8;
            fadt[at(120)..at(128)].copy_from_slice(&0x0CF9u64.to_le_bytes());
            fadt[at(128)] = 0x06;
        }
        put(0x500, &sdt(b"FACP", 6, &fadt));

        // IVinfo and 8 reserved bytes, then: a type 0x10 and a type 0x11 block for one IOMMU, a
        // memory definition block, and a type 0x10 block for a second IOMMU.
        let mut ivrs = vec![0u8; 12];
        let ivhd = |kind: u8, len: u16, base: u64| {
            let mut b = vec![0u8; len as usize];
            b[0] = kind;
            b[2..4].copy_from_slice(&len.to_le_bytes());
            b[4..6].copy_from_slice(&0x0002u16.to_le_bytes()); // the IOMMU's own device id
            b[8..16].copy_from_slice(&base.to_le_bytes());
            b
        };
        ivrs.extend(ivhd(0x10, 28, 0xFEB8_0000));
        ivrs.extend(ivhd(0x11, 44, 0xFEB8_0000));
        ivrs.extend(ivhd(0x21, 32, 0x1234_5000)); // IVMD: its offset 8 is no register base
        ivrs.extend(ivhd(0x10, 24, 0x1_F000_0000));
        put(0x700, &sdt(b"IVRS", 2, &ivrs));

        let mut entries = Vec::new();
        for at in [0x200u64, 0x400, 0x500, 0x700] {
            entries.extend_from_slice(&(BASE + at).to_le_bytes());
        }
        put(0x100, &sdt(b"XSDT", 1, &entries));
        image
    }

    #[test]
    fn fadt_parses_rtc_century_register() {
        let mut table = [0; 116]; // The original, shortest FADT includes the century byte.
        assert_eq!(parse_fadt(&table).unwrap().rtc_century_reg, 0);
        table[108] = 0x32;
        assert_eq!(parse_fadt(&table).unwrap().rtc_century_reg, 0x32);
    }

    #[test]
    fn acpi_hpet_fadt_ivrs_parse_and_reject_bad_checksum() {
        let image = build_image_with_clocks_and_iommu(1 << 8 | 1 << 10, 276);
        let read = read_in(&image);
        assert_eq!(unsafe { parse_hpet_from_rsdp(BASE, &read) }, Ok(HpetInfo { phys_addr: 0xFED0_0000 }));
        let fadt = unsafe { parse_fadt_from_rsdp(BASE, &read) }.expect("the FADT parses");
        assert_eq!((fadt.pm_timer_port, fadt.pm_timer_32bit), (0x608, true), "the timer's port and its 32-bit flag");
        assert_eq!(fadt.reset, Some((AcpiGas { space: GAS_SPACE_IO, bit_width: 8, address: 0xCF9 }, 0x06)), "the reset register and its value");
        let ivrs = unsafe { parse_ivrs_from_rsdp(BASE, &read) }.expect("the IVRS parses");
        assert_eq!((ivrs.count, ivrs.truncated), (2, false), "two IOMMUs: the one named twice counts once, the memory block not at all");
        assert_eq!(ivrs.bases[..2], [0xFEB8_0000, 0x1_F000_0000], "a register base above 4 GiB is kept whole");
        assert!(unsafe { table_present(BASE, &read, b"IVRS") } && !unsafe { table_present(BASE, &read, b"DMAR") });
        assert_eq!(unsafe { parse_madt_from_rsdp(BASE, &read) }.map(|m| m.cpu_count).ok(), Some(5), "the MADT still parses beside them");
        assert_eq!(PM_TIMER_HZ * 10 / 1000, 35_795, "ticks of the timer in 10 ms");

        // One flipped bit in each table fails its checksum; the other tables still parse.
        for (at, sig) in [(0x400 + 44, b"HPET"), (0x500 + 76, b"FACP"), (0x700 + 56, b"IVRS")] {
            let mut bad = image.clone();
            bad[at] ^= 0x04;
            let read = read_in(&bad);
            let results = [
                unsafe { parse_hpet_from_rsdp(BASE, &read) }.err(),
                unsafe { parse_fadt_from_rsdp(BASE, &read) }.err(),
                unsafe { parse_ivrs_from_rsdp(BASE, &read) }.err(),
            ];
            let want = [b"HPET", b"FACP", b"IVRS"].map(|s| (s == sig).then_some(HalError::InvalidArg));
            assert_eq!(results, want, "a bit flip in {} is caught there and nowhere else", core::str::from_utf8(sig).unwrap());
            assert!(!unsafe { table_present(BASE, &read, sig) });
        }
        // A machine without the tables says so.
        let plain = build_image();
        let read = read_in(&plain);
        assert_eq!(unsafe { parse_hpet_from_rsdp(BASE, &read) }.err(), Some(HalError::NotMapped));
        assert_eq!(unsafe { parse_fadt_from_rsdp(BASE, &read) }.err(), Some(HalError::NotMapped));
        assert_eq!(unsafe { parse_ivrs_from_rsdp(BASE, &read) }.err(), Some(HalError::NotMapped));

        // A 24-bit timer, no reset register flagged; an ACPI 1.0 table that ends at 116.
        let narrow = build_image_with_clocks_and_iommu(0, 276);
        let fadt = unsafe { parse_fadt_from_rsdp(BASE, read_in(&narrow)) }.expect("the FADT parses");
        assert_eq!((fadt.pm_timer_port, fadt.pm_timer_32bit, fadt.reset), (0x608, false, None));
        let short = build_image_with_clocks_and_iommu(1 << 10, 116);
        let fadt = unsafe { parse_fadt_from_rsdp(BASE, read_in(&short)) }.expect("a 116-byte FADT parses");
        assert_eq!((fadt.pm_timer_port, fadt.reset), (0x608, None), "a table too short for the reset register has none");

        // Structure errors inside a table whose checksum is right.
        let refit = |table: &mut Vec<u8>| {
            table[9] = 0;
            table[9] = 0u8.wrapping_sub(checksum8(table));
        };
        let mut hpet = image[0x400..0x400 + 56].to_vec();
        hpet[40] = GAS_SPACE_IO;
        refit(&mut hpet);
        assert_eq!(parse_hpet(&hpet).err(), Some(HalError::InvalidArg), "an HPET behind I/O ports is refused");
        hpet[40] = GAS_SPACE_MEMORY;
        hpet[44..52].fill(0);
        assert_eq!(parse_hpet(&hpet).err(), Some(HalError::InvalidArg), "and so is one at address 0");
        assert_eq!(parse_hpet(&image[0x400..0x400 + 55]).err(), Some(HalError::InvalidArg), "and a table cut short");
        let mut ivrs = image[0x700..0x700 + 48 + 28].to_vec();
        ivrs[48 + 2] = 29; // a block that runs past the table
        assert_eq!(parse_ivrs(&ivrs).err(), Some(HalError::InvalidArg), "a block past the table's end is refused");
        ivrs[48 + 2] = 2;
        assert_eq!(parse_ivrs(&ivrs).err(), Some(HalError::InvalidArg), "a block shorter than its own header is refused");
        let mut many = image[0x700..0x700 + 48].to_vec();
        for i in 0..MAX_IVRS_IOMMUS as u64 + 2 {
            let mut b = vec![0u8; 24];
            b[0] = 0x10;
            b[2] = 24;
            b[8..16].copy_from_slice(&(0xFEB0_0000 + (i << 16)).to_le_bytes());
            many.extend(b);
        }
        let info = parse_ivrs(&many).expect("ten IOMMUs parse");
        assert_eq!((info.count, info.truncated), (MAX_IVRS_IOMMUS, true), "the first eight are kept and the loss is reported");
    }

    fn parse(image: &[u8]) -> Result<MadtInfo, HalError> {
        let read = |phys: u64, len: usize| {
            let off = phys.checked_sub(BASE)? as usize;
            image.get(off..off.checked_add(len)?)
        };
        unsafe { parse_madt_from_rsdp(BASE, read) }
    }

    #[test]
    fn acpi_madt_parses_x2apic_lapic_ioapic_and_iso() {
        let image = build_image();
        let madt = parse(&image).ok().expect("valid tables parse");
        assert_eq!(madt.lapic_phys_addr, 0xFEE0_0000);
        assert!(madt.has_legacy_pic);
        assert_eq!(madt.cpu_count, 5, "three LAPIC entries and two x2APIC entries");
        assert_eq!(madt.cpus[0], MadtCpu { acpi_uid: 0, apic_id: 0, enabled: true, is_x2apic: false });
        assert_eq!(madt.cpus[1], MadtCpu { acpi_uid: 1, apic_id: 1, enabled: true, is_x2apic: false });
        assert!(!madt.cpus[2].enabled, "a disabled LAPIC is reported as disabled");
        assert_eq!(madt.cpus[3], MadtCpu { acpi_uid: 2, apic_id: 0x102, enabled: true, is_x2apic: true });
        assert_eq!(madt.cpus[4], MadtCpu { acpi_uid: 3, apic_id: 0x103, enabled: true, is_x2apic: true });
        assert_eq!(madt.cpus[..madt.cpu_count].iter().filter(|c| c.enabled).count(), 4, "four usable CPUs");
        assert_eq!(madt.ioapic_count, 1);
        assert_eq!(madt.ioapics[0], MadtIoApic { id: 4, phys_addr: 0xFEC0_0000, gsi_base: 0 });
        assert_eq!(madt.iso_count, 2);
        assert_eq!(madt.isos[0], MadtIso { bus: 0, source_irq: 0, gsi: 2, flags: 0 });
        assert_eq!(madt.isos[1], MadtIso { bus: 0, source_irq: 9, gsi: 9, flags: 0x000D });

        // One flipped bit in any of the three structures fails its checksum.
        for off in [0x0Ausize, 0x21, 0x100 + 20, 0x200 + 50] {
            let mut bad = image.clone();
            bad[off] ^= 0x10;
            assert_eq!(parse(&bad).err(), Some(HalError::InvalidArg), "bit flip at {off:#x} is caught");
        }
        // A bad signature and an unmapped RSDP are refused too.
        let mut bad = image.clone();
        bad[0] = b'X';
        assert_eq!(parse(&bad).err(), Some(HalError::InvalidArg));
        let read_nothing = |_: u64, _: usize| -> Option<&'static [u8]> { None };
        assert_eq!(unsafe { parse_madt_from_rsdp(BASE, read_nothing) }.err(), Some(HalError::NotMapped));
    }
}
