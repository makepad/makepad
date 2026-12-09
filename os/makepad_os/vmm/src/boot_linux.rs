//! The Linux x86_64 direct boot loader: a `bzImage` (boot protocol 2.06 or later with a 64-bit
//! entry) or a 64-bit `vmlinux` ELF, started directly in long mode on vCPU 0 (Linux
//! `Documentation/arch/x86/boot.rst`, "64-bit Boot Protocol"). No real-mode code runs.
//!
//! What the loader writes into guest RAM (layout in [`crate::guest_mem`]):
//! * the kernel (`bzImage` payload at `pref_address`, at least 16 MiB, 2 MiB aligned; or each
//!   ELF `PT_LOAD` at its physical address, `.bss` zeroed),
//! * the initrd, page-aligned at the top of low RAM,
//! * the command line, with a `virtio_mmio.device=4K@<gpa>:<gsi>` per device appended,
//! * `boot_params` with the E820 map (sorted, non-overlapping) and the RSDP address,
//! * ACPI tables: RSDP v2 -> XSDT -> MADT, FADT (-> DSDT), MCFG, every checksum valid,
//! * a 64-bit GDT and identity page tables for `0..4 GiB` in 2 MiB pages.
//!
//! The ELF path validates its own program headers instead of `makepad_os_core::elf`'s
//! `ParsedElf64`: that one checks the virtual layout with W^X and a virtual entry, and a real
//! `vmlinux` has a physical entry (`phys_startup_64`), an RWX init segment and (with a
//! zero-based per-CPU area) a segment at virtual address 0. This loader places segments by
//! `p_paddr`, rejects overlapping or out-of-RAM segments and enters at the physical entry.

use std::fmt::Write as _;

use crate::guest_mem::{
    GuestMemory, RamLayout, ACPI_RSDP_GPA, CMDLINE_GPA, CMDLINE_MAX, EBDA_START, ECAM_BASE, ECAM_SIZE, GDT_GPA, HIGH_RAM_START, HIMEM_START, IOAPIC_BASE,
    KERNEL_DEFAULT_LOAD, LAPIC_BASE, PAGE_TABLES_END, PD_GPA, PDPT_GPA, PML4_GPA, ZERO_PAGE_GPA,
};
use crate::VmmError;
use makepad_os_core::elf::{EM_X86_64, ET_EXEC, MAX_ELF_SEGMENTS, PT_LOAD};
use makepad_os_core::hv::{VcpuDtable, VcpuRegs, VcpuSegment, VcpuSregs, GUEST_DEFAULT_APIC_BASE, GUEST_DEFAULT_PAT, HV_MAX_VCPUS_PER_VM};

pub struct LinuxBootSpec<'a> {
    /// A `bzImage` or a 64-bit `vmlinux` ELF.
    pub kernel: &'a [u8],
    pub initrd: Option<&'a [u8]>,
    /// The VMM appends a `virtio_mmio.device=4K@<gpa>:<gsi>` per entry of `virtio_mmio`.
    pub cmdline: &'a str,
    /// Clamped to 256 MiB .. 8 GiB and rounded down to 2 MiB ([`RamLayout`]).
    pub ram_bytes: u64,
    /// 1..=8.
    pub vcpu_count: u32,
    /// The VirtIO-MMIO devices, `(gpa, gsi)`.
    pub virtio_mmio: &'a [(u64, u32)],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoadedLinux {
    pub initial_regs: VcpuRegs,
    pub initial_sregs: VcpuSregs,
    pub kernel_load_gpa: u64,
    /// `[start, end)` of the initrd in guest RAM.
    pub initrd_range: Option<(u64, u64)>,
}

/// E820 entry types.
pub const E820_RAM: u32 = 1;
pub const E820_RESERVED: u32 = 2;

/// Where the ACPI tables go, after the RSDP at `ACPI_RSDP_GPA`.
pub const ACPI_XSDT_GPA: u64 = ACPI_RSDP_GPA + 0x40;
pub const ACPI_MADT_GPA: u64 = ACPI_RSDP_GPA + 0x100;
pub const ACPI_FADT_GPA: u64 = ACPI_RSDP_GPA + 0x400;
pub const ACPI_DSDT_GPA: u64 = ACPI_RSDP_GPA + 0x600;
pub const ACPI_MCFG_GPA: u64 = ACPI_RSDP_GPA + 0x700;
/// The ACPI PM1 blocks the FADT names (the PM timer is `0x608`).
pub const PM1A_EVT_PORT: u16 = 0x600;
pub const PM1A_CNT_PORT: u16 = 0x604;
pub const RESET_PORT: u16 = 0xCF9;
pub const SCI_GSI: u32 = 9;

/// `boot_params` offsets (`arch/x86/include/uapi/asm/bootparam.h`).
mod bp {
    pub const ACPI_RSDP_ADDR: u64 = 0x070;
    pub const EXT_RAMDISK_IMAGE: u64 = 0x0C0;
    pub const EXT_RAMDISK_SIZE: u64 = 0x0C4;
    pub const EXT_CMD_LINE_PTR: u64 = 0x0C8;
    pub const E820_ENTRIES: u64 = 0x1E8;
    pub const SETUP_SECTS: usize = 0x1F1;
    pub const BOOT_FLAG: usize = 0x1FE;
    pub const JUMP: usize = 0x200;
    pub const HEADER: usize = 0x202;
    pub const VERSION: usize = 0x206;
    pub const TYPE_OF_LOADER: u64 = 0x210;
    pub const LOADFLAGS: u64 = 0x211;
    pub const CODE32_START: u64 = 0x214;
    pub const RAMDISK_IMAGE: u64 = 0x218;
    pub const RAMDISK_SIZE: u64 = 0x21C;
    pub const HEAP_END_PTR: u64 = 0x224;
    pub const CMD_LINE_PTR: u64 = 0x228;
    pub const INITRD_ADDR_MAX: usize = 0x22C;
    pub const XLOADFLAGS: usize = 0x236;
    pub const CMDLINE_SIZE: usize = 0x238;
    pub const PREF_ADDRESS: usize = 0x258;
    pub const INIT_SIZE: usize = 0x260;
    pub const HEADER_LEN_MIN: usize = 0x264;
    pub const SETUP_HEADER_MAX_END: usize = 0x290;
    pub const E820_TABLE: u64 = 0x2D0;
    pub const E820_MAX: usize = 128;
}

const XLF_KERNEL_64: u16 = 1 << 0;
const LOADED_HIGH: u8 = 1 << 0;
const CAN_USE_HEAP: u8 = 1 << 7;
const BOOT_PROTOCOL_MIN: u16 = 0x0206;
const BOOT_PROTOCOL_64BIT: u16 = 0x020C;
const MB2: u64 = 2 << 20;
const PAGE: u64 = 4096;

const CR0_PE: u64 = 1 << 0;
const CR0_MP: u64 = 1 << 1;
const CR0_ET: u64 = 1 << 4;
const CR0_NE: u64 = 1 << 5;
const CR0_WP: u64 = 1 << 16;
const CR0_PG: u64 = 1 << 31;
const CR4_PAE: u64 = 1 << 5;
const CR4_OSFXSR: u64 = 1 << 9;
const CR4_OSXMMEXCPT: u64 = 1 << 10;
const EFER_LME: u64 = 1 << 8;
const EFER_LMA: u64 = 1 << 10;
const EFER_NXE: u64 = 1 << 11;
pub const BOOT_CS: u16 = 0x10;
pub const BOOT_DS: u16 = 0x18;

fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn le64(b: &[u8], at: usize) -> u64 {
    u64::from(le32(b, at)) | (u64::from(le32(b, at + 4)) << 32)
}

fn align_up(v: u64, align: u64) -> Option<u64> {
    Some(v.checked_add(align - 1)? & !(align - 1))
}

/// What the kernel image put where.
struct KernelPlacement {
    entry: u64,
    load_gpa: u64,
    end_gpa: u64,
    /// Highest address the initrd may end at (`initrd_addr_max + 1`).
    initrd_top: u64,
}

pub fn load_linux(mem: &mut GuestMemory, spec: &LinuxBootSpec<'_>) -> Result<LoadedLinux, VmmError> {
    if spec.vcpu_count == 0 || spec.vcpu_count as usize > HV_MAX_VCPUS_PER_VM {
        return Err(VmmError::Config("vcpu_count must be 1..=8"));
    }
    let layout = RamLayout::for_ram_bytes(spec.ram_bytes);
    if !mem.contains(0, layout.low_end) || (layout.high_len != 0 && !mem.contains(HIGH_RAM_START, layout.high_len)) {
        return Err(VmmError::Layout("guest memory does not hold the configured RAM"));
    }
    let cmdline = full_cmdline(spec)?;
    mem.fill(ZERO_PAGE_GPA, PAGE, 0)?;

    let placed = if spec.kernel.starts_with(b"\x7fELF") { load_vmlinux(mem, spec.kernel, &layout)? } else { load_bzimage(mem, spec.kernel, &layout, cmdline.len())? };
    let zp = ZERO_PAGE_GPA;
    mem.write_u8(zp + bp::TYPE_OF_LOADER, 0xFF)?;
    let loadflags = mem.read_u8(zp + bp::LOADFLAGS)?;
    mem.write_u8(zp + bp::LOADFLAGS, loadflags | LOADED_HIGH | CAN_USE_HEAP)?;
    mem.write_u16(zp + bp::HEAP_END_PTR, 0xFE00)?;
    mem.write_u32(zp + bp::CODE32_START, placed.load_gpa as u32)?;

    // The command line, NUL-terminated.
    mem.fill(CMDLINE_GPA, CMDLINE_MAX as u64 + 1, 0)?;
    mem.write_bytes(CMDLINE_GPA, cmdline.as_bytes())?;
    mem.write_u32(zp + bp::CMD_LINE_PTR, CMDLINE_GPA as u32)?;
    mem.write_u32(zp + bp::EXT_CMD_LINE_PTR, (CMDLINE_GPA >> 32) as u32)?;

    // The initrd, page-aligned at the top of low RAM, above the kernel.
    let initrd_range = match spec.initrd.filter(|i| !i.is_empty()) {
        None => None,
        Some(initrd) => {
            let len = initrd.len() as u64;
            let top = placed.initrd_top.min(layout.low_end);
            let gpa = top.checked_sub(len).ok_or(VmmError::Layout("initrd larger than RAM"))? & !(PAGE - 1);
            if gpa < align_up(placed.end_gpa, PAGE).ok_or(VmmError::Layout("kernel end wraps"))? {
                return Err(VmmError::Layout("initrd does not fit between the kernel and the top of RAM"));
            }
            mem.write_bytes(gpa, initrd)?;
            mem.write_u32(zp + bp::RAMDISK_IMAGE, gpa as u32)?;
            mem.write_u32(zp + bp::EXT_RAMDISK_IMAGE, (gpa >> 32) as u32)?;
            mem.write_u32(zp + bp::RAMDISK_SIZE, len as u32)?;
            mem.write_u32(zp + bp::EXT_RAMDISK_SIZE, (len >> 32) as u32)?;
            Some((gpa, gpa + len))
        }
    };

    mem.write_u64(zp + bp::ACPI_RSDP_ADDR, ACPI_RSDP_GPA)?;
    let e820 = e820_map(&layout);
    mem.write_u8(zp + bp::E820_ENTRIES, e820.len() as u8)?;
    for (i, &(addr, size, kind)) in e820.iter().enumerate() {
        let at = zp + bp::E820_TABLE + 20 * i as u64;
        mem.write_u64(at, addr)?;
        mem.write_u64(at + 8, size)?;
        mem.write_u32(at + 16, kind)?;
    }
    write_acpi(mem, spec.vcpu_count)?;
    write_gdt_and_page_tables(mem)?;

    let initial_regs = VcpuRegs { rip: placed.entry, rsi: ZERO_PAGE_GPA, rsp: ZERO_PAGE_GPA - 0x10, rbp: ZERO_PAGE_GPA - 0x10, rflags: 0x2, ..VcpuRegs::default() };
    Ok(LoadedLinux { initial_regs, initial_sregs: long_mode_sregs(), kernel_load_gpa: placed.load_gpa, initrd_range })
}

/// The caller's command line with the VirtIO-MMIO devices appended.
fn full_cmdline(spec: &LinuxBootSpec<'_>) -> Result<String, VmmError> {
    let mut cmdline = String::from(spec.cmdline.trim());
    for &(gpa, gsi) in spec.virtio_mmio {
        let _ = write!(cmdline, " virtio_mmio.device=4K@{gpa:#x}:{gsi}");
    }
    let cmdline = cmdline.trim_start().to_string();
    if cmdline.len() > CMDLINE_MAX || cmdline.bytes().any(|b| b == 0) {
        return Err(VmmError::Layout("command line longer than 4095 bytes or holds a NUL"));
    }
    Ok(cmdline)
}

fn load_bzimage(mem: &mut GuestMemory, kernel: &[u8], layout: &RamLayout, cmdline_len: usize) -> Result<KernelPlacement, VmmError> {
    if kernel.len() < bp::HEADER_LEN_MIN {
        return Err(VmmError::BadKernel("truncated bzImage header"));
    }
    if le16(kernel, bp::BOOT_FLAG) != 0xAA55 || &kernel[bp::HEADER..bp::HEADER + 4] != b"HdrS" {
        return Err(VmmError::BadKernel("not a bzImage (boot_flag / HdrS)"));
    }
    let version = le16(kernel, bp::VERSION);
    if version < BOOT_PROTOCOL_MIN {
        return Err(VmmError::BadKernel("boot protocol older than 2.06"));
    }
    // The 64-bit entry at load + 0x200 exists only when the kernel says so (2.12+).
    if version < BOOT_PROTOCOL_64BIT || le16(kernel, bp::XLOADFLAGS) & XLF_KERNEL_64 == 0 {
        return Err(VmmError::BadKernel("bzImage has no 64-bit entry (XLF_KERNEL_64)"));
    }
    if cmdline_len > le32(kernel, bp::CMDLINE_SIZE) as usize {
        return Err(VmmError::Layout("command line longer than the kernel accepts"));
    }
    let setup_sects = match kernel[bp::SETUP_SECTS] {
        0 => 4,
        n => usize::from(n),
    };
    let setup_bytes = (setup_sects + 1) * 512;
    if kernel.len() <= setup_bytes {
        return Err(VmmError::BadKernel("truncated bzImage: no protected-mode payload"));
    }
    let payload = &kernel[setup_bytes..];
    let load_gpa = align_up(le64(kernel, bp::PREF_ADDRESS).max(KERNEL_DEFAULT_LOAD), MB2).ok_or(VmmError::BadKernel("pref_address wraps"))?;
    // The decompressor works in place and needs `init_size` bytes from the load address.
    let need = (payload.len() as u64).max(u64::from(le32(kernel, bp::INIT_SIZE)));
    let end_gpa = load_gpa.checked_add(need).filter(|&end| end <= layout.low_end).ok_or(VmmError::Layout("kernel does not fit in low RAM"))?;
    mem.write_bytes(load_gpa, payload)?;
    // The setup header, as the kernel wrote it (its length is in the jump at 0x200).
    let header_end = (bp::HEADER + usize::from(kernel[bp::JUMP + 1])).min(bp::SETUP_HEADER_MAX_END);
    mem.write_bytes(ZERO_PAGE_GPA + bp::SETUP_SECTS as u64, &kernel[bp::SETUP_SECTS..header_end])?;
    let initrd_top = u64::from(le32(kernel, bp::INITRD_ADDR_MAX)) + 1;
    Ok(KernelPlacement { entry: load_gpa + 0x200, load_gpa, end_gpa, initrd_top })
}

fn load_vmlinux(mem: &mut GuestMemory, image: &[u8], layout: &RamLayout) -> Result<KernelPlacement, VmmError> {
    const EHDR: usize = 64;
    const PHDR: usize = 56;
    if image.len() < EHDR || image[4] != 2 || image[5] != 1 {
        return Err(VmmError::BadKernel("not a little-endian ELF64"));
    }
    if le16(image, 16) != ET_EXEC || le16(image, 18) != EM_X86_64 {
        return Err(VmmError::BadKernel("ELF is not an x86_64 executable"));
    }
    let entry = le64(image, 24);
    let phoff = le64(image, 32) as usize;
    let (phentsize, phnum) = (usize::from(le16(image, 54)), usize::from(le16(image, 56)));
    if phentsize != PHDR || phnum == 0 || phoff.checked_add(phnum * PHDR).is_none_or(|end| end > image.len()) {
        return Err(VmmError::BadKernel("ELF program headers out of bounds"));
    }
    // (paddr, vaddr, offset, filesz, memsz) of each PT_LOAD.
    let mut segments: Vec<(u64, u64, u64, u64, u64)> = Vec::new();
    for i in 0..phnum {
        let ph = &image[phoff + i * PHDR..][..PHDR];
        let (offset, vaddr, paddr, filesz, memsz) = (le64(ph, 8), le64(ph, 16), le64(ph, 24), le64(ph, 32), le64(ph, 40));
        if le32(ph, 0) != PT_LOAD || memsz == 0 {
            continue;
        }
        if segments.len() == MAX_ELF_SEGMENTS {
            return Err(VmmError::BadKernel("too many PT_LOAD segments"));
        }
        if filesz > memsz || offset.checked_add(filesz).is_none_or(|end| end > image.len() as u64) {
            return Err(VmmError::BadKernel("PT_LOAD outside the file"));
        }
        let end = paddr.checked_add(memsz).ok_or(VmmError::Layout("PT_LOAD wraps"))?;
        if paddr < HIMEM_START || end > layout.low_end {
            return Err(VmmError::Layout("PT_LOAD outside guest RAM"));
        }
        if segments.iter().any(|&(p, _, _, _, m)| paddr < p + m && p < end) {
            return Err(VmmError::BadKernel("overlapping PT_LOAD segments"));
        }
        segments.push((paddr, vaddr, offset, filesz, memsz));
    }
    if segments.is_empty() {
        return Err(VmmError::BadKernel("ELF has no PT_LOAD segment"));
    }
    // The entry is physical (vmlinux) or virtual inside a segment (translated).
    let entry = segments
        .iter()
        .find(|&&(p, _, _, _, m)| entry >= p && entry < p + m)
        .map(|_| entry)
        .or_else(|| segments.iter().find(|&&(_, v, _, _, m)| entry >= v && entry - v < m).map(|&(p, v, ..)| p + (entry - v)))
        .ok_or(VmmError::BadKernel("ELF entry outside every PT_LOAD"))?;
    for &(paddr, _, offset, filesz, memsz) in &segments {
        mem.write_bytes(paddr, &image[offset as usize..(offset + filesz) as usize])?;
        mem.fill(paddr + filesz, memsz - filesz, 0)?;
    }
    let load_gpa = segments.iter().map(|s| s.0).min().unwrap_or(HIMEM_START);
    let end_gpa = segments.iter().map(|s| s.0 + s.4).max().unwrap_or(HIMEM_START);
    // No setup header in an ELF: write the fields the kernel reads from one.
    let zp = ZERO_PAGE_GPA;
    mem.write_u16(zp + bp::BOOT_FLAG as u64, 0xAA55)?;
    mem.write_bytes(zp + bp::HEADER as u64, b"HdrS")?;
    mem.write_u16(zp + bp::VERSION as u64, 0x020F)?;
    Ok(KernelPlacement { entry, load_gpa, end_gpa, initrd_top: layout.low_end })
}

/// The E820 map: sorted and non-overlapping.
pub fn e820_map(layout: &RamLayout) -> Vec<(u64, u64, u32)> {
    let mut map = vec![(0, EBDA_START, E820_RAM), (EBDA_START, HIMEM_START - EBDA_START, E820_RESERVED), (HIMEM_START, layout.low_end - HIMEM_START, E820_RAM), (ECAM_BASE, ECAM_SIZE, E820_RESERVED)];
    if layout.high_len != 0 {
        map.push((HIGH_RAM_START, layout.high_len, E820_RAM));
    }
    debug_assert!(map.len() <= bp::E820_MAX);
    map
}

/// Sets byte `at` so that `table` sums to 0 mod 256.
fn fix_checksum(table: &mut [u8], at: usize) {
    table[at] = 0;
    let sum = table.iter().fold(0u8, |a, &b| a.wrapping_add(b));
    table[at] = 0u8.wrapping_sub(sum);
}

fn sdt_header(signature: &[u8; 4], revision: u8) -> Vec<u8> {
    let mut t = vec![0u8; 36];
    t[0..4].copy_from_slice(signature);
    t[8] = revision;
    t[10..16].copy_from_slice(b"MKPDOS");
    t[16..24].copy_from_slice(b"MKPADVMM");
    t[24..28].copy_from_slice(&1u32.to_le_bytes());
    t[28..32].copy_from_slice(b"MKPD");
    t[32..36].copy_from_slice(&1u32.to_le_bytes());
    t
}

/// Writes `table` at `gpa` with its length and checksum filled in.
fn put_sdt(mem: &mut GuestMemory, gpa: u64, mut table: Vec<u8>) -> Result<(), VmmError> {
    let len = table.len() as u32;
    table[4..8].copy_from_slice(&len.to_le_bytes());
    fix_checksum(&mut table, 9);
    mem.write_bytes(gpa, &table)?;
    Ok(())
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

fn write_acpi(mem: &mut GuestMemory, vcpus: u32) -> Result<(), VmmError> {
    let mut rsdp = vec![0u8; 36];
    rsdp[0..8].copy_from_slice(b"RSD PTR ");
    rsdp[9..15].copy_from_slice(b"MKPDOS");
    rsdp[15] = 2;
    rsdp[20..24].copy_from_slice(&36u32.to_le_bytes());
    rsdp[24..32].copy_from_slice(&ACPI_XSDT_GPA.to_le_bytes());
    fix_checksum(&mut rsdp[..20], 8);
    fix_checksum(&mut rsdp, 32);
    mem.write_bytes(ACPI_RSDP_GPA, &rsdp)?;

    let mut xsdt = sdt_header(b"XSDT", 1);
    for table in [ACPI_MADT_GPA, ACPI_FADT_GPA, ACPI_MCFG_GPA] {
        xsdt.extend_from_slice(&table.to_le_bytes());
    }
    put_sdt(mem, ACPI_XSDT_GPA, xsdt)?;

    // MADT: a local APIC per vCPU, the IOAPIC, ISA IRQ 0 -> GSI 2, the SCI level/high, NMI on LINT1.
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
    put_sdt(mem, ACPI_MADT_GPA, madt)?;

    // FADT (revision 6): PM1a event/control, the PM timer, the reset register; no 8042, no
    // CMOS RTC, no VGA.
    let mut fadt = sdt_header(b"FACP", 6);
    fadt.resize(276, 0);
    fadt[40..44].copy_from_slice(&(ACPI_DSDT_GPA as u32).to_le_bytes());
    fadt[46..48].copy_from_slice(&(SCI_GSI as u16).to_le_bytes());
    fadt[56..60].copy_from_slice(&u32::from(PM1A_EVT_PORT).to_le_bytes());
    fadt[64..68].copy_from_slice(&u32::from(PM1A_CNT_PORT).to_le_bytes());
    fadt[76..80].copy_from_slice(&u32::from(crate::irqchip::PM_TIMER_PORT).to_le_bytes());
    fadt[88] = 4; // PM1_EVT_LEN
    fadt[89] = 2; // PM1_CNT_LEN
    fadt[91] = 4; // PM_TMR_LEN
    fadt[109..111].copy_from_slice(&((1u16 << 2) | (1 << 5)).to_le_bytes()); // IAPC_BOOT_ARCH: VGA and CMOS RTC not present, no 8042
    fadt[112..116].copy_from_slice(&((1u32 << 0) | (1 << 8) | (1 << 10)).to_le_bytes()); // WBINVD, TMR_VAL_EXT, RESET_REG_SUP
    fadt[116..128].copy_from_slice(&gas_io(8, RESET_PORT));
    fadt[128] = 0x06;
    fadt[131] = 4; // minor version 6.4
    fadt[140..148].copy_from_slice(&ACPI_DSDT_GPA.to_le_bytes());
    fadt[148..160].copy_from_slice(&gas_io(32, PM1A_EVT_PORT));
    fadt[172..184].copy_from_slice(&gas_io(16, PM1A_CNT_PORT));
    fadt[208..220].copy_from_slice(&gas_io(32, crate::irqchip::PM_TIMER_PORT));
    fadt[268..276].copy_from_slice(b"MKPADVMM");
    put_sdt(mem, ACPI_FADT_GPA, fadt)?;

    // An empty DSDT: a valid definition block with no objects.
    put_sdt(mem, ACPI_DSDT_GPA, sdt_header(b"DSDT", 2))?;

    // MCFG: the ECAM window, segment 0, buses 0..=255.
    let mut mcfg = sdt_header(b"MCFG", 1);
    mcfg.extend_from_slice(&[0; 8]);
    mcfg.extend_from_slice(&ECAM_BASE.to_le_bytes());
    mcfg.extend_from_slice(&[0, 0, 0, 0xFF, 0, 0, 0, 0]);
    put_sdt(mem, ACPI_MCFG_GPA, mcfg)?;
    Ok(())
}

fn write_gdt_and_page_tables(mem: &mut GuestMemory) -> Result<(), VmmError> {
    // Null, null, 64-bit code (0x10), data (0x18).
    for (i, entry) in [0u64, 0, 0x00AF_9B00_0000_FFFF, 0x00CF_9300_0000_FFFF].into_iter().enumerate() {
        mem.write_u64(GDT_GPA + 8 * i as u64, entry)?;
    }
    mem.fill(PML4_GPA, PAGE_TABLES_END - PML4_GPA, 0)?;
    mem.write_u64(PML4_GPA, PDPT_GPA | 0x3)?;
    for pd in 0..4u64 {
        mem.write_u64(PDPT_GPA + 8 * pd, (PD_GPA + pd * PAGE) | 0x3)?;
        for i in 0..512u64 {
            // Present, writable, 2 MiB page.
            mem.write_u64(PD_GPA + pd * PAGE + 8 * i, ((pd * 512 + i) * MB2) | 0x83)?;
        }
    }
    Ok(())
}

/// vCPU 0's state at the 64-bit entry: long mode, flat segments, the identity page tables.
pub fn long_mode_sregs() -> VcpuSregs {
    let code = VcpuSegment { base: 0, limit: 0xFFFF_FFFF, selector: BOOT_CS, attrib: 0xA9B };
    let data = VcpuSegment { base: 0, limit: 0xFFFF_FFFF, selector: BOOT_DS, attrib: 0xC93 };
    VcpuSregs {
        cs: code,
        ds: data,
        es: data,
        fs: data,
        gs: data,
        ss: data,
        tr: VcpuSegment { base: 0, limit: 0xFFFF, selector: 0, attrib: 0x08B },
        ldt: VcpuSegment { base: 0, limit: 0xFFFF, selector: 0, attrib: 0x082 },
        gdt: VcpuDtable { base: GDT_GPA, limit: 31, _pad: [0; 3] },
        idt: VcpuDtable::default(),
        cr0: CR0_PE | CR0_MP | CR0_ET | CR0_NE | CR0_WP | CR0_PG,
        cr3: PML4_GPA,
        cr4: CR4_PAE | CR4_OSFXSR | CR4_OSXMMEXCPT,
        efer: EFER_LME | EFER_LMA | EFER_NXE,
        apic_base: GUEST_DEFAULT_APIC_BASE,
        pat: GUEST_DEFAULT_PAT,
        ..VcpuSregs::default()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::guest_mem::LOW_RAM_END_MAX;

    const RAM: u64 = 256 << 20;
    const DEVICES: [(u64, u32); 3] = [(0xD000_0000, 5), (0xD000_1000, 6), (0xD000_2000, 7)];

    pub(crate) fn bzimage(payload_len: usize) -> Vec<u8> {
        let setup_sects = 4usize;
        let mut k = vec![0u8; (setup_sects + 1) * 512 + payload_len];
        k[bp::SETUP_SECTS] = setup_sects as u8;
        k[bp::BOOT_FLAG..bp::BOOT_FLAG + 2].copy_from_slice(&0xAA55u16.to_le_bytes());
        k[bp::JUMP] = 0xEB;
        k[bp::JUMP + 1] = 0x66; // header ends at 0x268
        k[bp::HEADER..bp::HEADER + 4].copy_from_slice(b"HdrS");
        k[bp::VERSION..bp::VERSION + 2].copy_from_slice(&0x020Fu16.to_le_bytes());
        k[bp::LOADFLAGS as usize] = LOADED_HIGH;
        k[bp::INITRD_ADDR_MAX..bp::INITRD_ADDR_MAX + 4].copy_from_slice(&0x7FFF_FFFFu32.to_le_bytes());
        k[bp::XLOADFLAGS..bp::XLOADFLAGS + 2].copy_from_slice(&XLF_KERNEL_64.to_le_bytes());
        k[bp::CMDLINE_SIZE..bp::CMDLINE_SIZE + 4].copy_from_slice(&2048u32.to_le_bytes());
        k[bp::PREF_ADDRESS..bp::PREF_ADDRESS + 8].copy_from_slice(&0x100_0000u64.to_le_bytes());
        k[bp::INIT_SIZE..bp::INIT_SIZE + 4].copy_from_slice(&0x40_0000u32.to_le_bytes());
        for (i, b) in k[(setup_sects + 1) * 512..].iter_mut().enumerate() {
            *b = (i % 253) as u8;
        }
        k
    }

    fn spec<'a>(kernel: &'a [u8], initrd: Option<&'a [u8]>) -> LinuxBootSpec<'a> {
        LinuxBootSpec { kernel, initrd, cmdline: "console=ttyS0 reboot=k panic=1", ram_bytes: RAM, vcpu_count: 2, virtio_mmio: &DEVICES }
    }

    /// An ACPI table at `gpa`: its signature, after checking its checksum over its length.
    fn table(mem: &GuestMemory, gpa: u64) -> (Vec<u8>, [u8; 4]) {
        let len = mem.read_u32(gpa + 4).unwrap() as u64;
        let bytes = mem.slice(gpa, len).unwrap().to_vec();
        let sig: [u8; 4] = bytes[0..4].try_into().unwrap();
        assert_eq!(bytes.iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0, "checksum of {}", String::from_utf8_lossy(&sig));
        (bytes, sig)
    }

    #[test]
    fn bzimage_loader_zero_page_e820_and_acpi_checksums() {
        let layout = RamLayout::for_ram_bytes(RAM);
        let mut mem = GuestMemory::with_layout(&layout);
        let kernel = bzimage(8192);
        let initrd: Vec<u8> = (0..65536u32).map(|i| (i * 31) as u8).collect();
        let loaded = load_linux(&mut mem, &spec(&kernel, Some(&initrd))).unwrap();

        // Entry state.
        let load_gpa = 0x100_0000;
        assert_eq!(loaded.kernel_load_gpa, load_gpa);
        assert_eq!(loaded.initial_regs.rsi, ZERO_PAGE_GPA, "RSI = boot_params");
        assert_eq!(loaded.initial_regs.rip, load_gpa + 0x200, "64-bit entry = load + 0x200");
        let s = loaded.initial_sregs;
        assert_eq!((s.cr3, s.efer & EFER_LMA, s.cs.selector, s.cs.attrib & 0x200), (PML4_GPA, EFER_LMA, BOOT_CS, 0x200), "long mode, 64-bit CS");
        assert_eq!(mem.slice(load_gpa, 8192).unwrap(), &kernel[2560..], "payload at the load address");
        assert_eq!(mem.read_u64(GDT_GPA + 0x10).unwrap(), 0x00AF_9B00_0000_FFFF, "GDT code at 0x10");
        assert_eq!(mem.read_u64(PML4_GPA).unwrap(), PDPT_GPA | 0x3, "PML4 -> PDPT");
        assert_eq!(mem.read_u64(PD_GPA).unwrap(), 0x83, "2 MiB leaves from 0");
        assert_eq!(mem.read_u64(PD_GPA + 3 * PAGE + 8 * 511).unwrap(), ((4u64 << 30) - MB2) | 0x83, "identity map reaches 4 GiB");

        // Zero page.
        let zp = ZERO_PAGE_GPA;
        assert_eq!(mem.read_u16(zp + bp::BOOT_FLAG as u64).unwrap(), 0xAA55, "setup header copied");
        assert_eq!(mem.read_u16(zp + bp::VERSION as u64).unwrap(), 0x020F);
        assert_eq!(mem.read_u8(zp + bp::TYPE_OF_LOADER).unwrap(), 0xFF);
        assert_eq!(mem.read_u8(zp + bp::LOADFLAGS).unwrap() & 0x81, 0x81, "LOADED_HIGH | CAN_USE_HEAP");
        assert_eq!(mem.read_u32(zp + bp::CMD_LINE_PTR).unwrap(), CMDLINE_GPA as u32);
        assert_eq!(mem.read_u64(zp + bp::ACPI_RSDP_ADDR).unwrap(), ACPI_RSDP_GPA);
        let (start, end) = loaded.initrd_range.unwrap();
        assert_eq!((start % PAGE, end - start), (0, initrd.len() as u64), "initrd page-aligned");
        assert!(end <= layout.low_end && layout.low_end - end < PAGE, "initrd at the top of low RAM");
        assert_eq!(mem.read_u32(zp + bp::RAMDISK_IMAGE).unwrap() as u64, start);
        assert_eq!(mem.read_u32(zp + bp::RAMDISK_SIZE).unwrap() as usize, initrd.len());
        assert_eq!(mem.slice(start, initrd.len() as u64).unwrap(), &initrd[..]);

        // Command line: the caller's, then every VirtIO-MMIO device; NUL-terminated.
        let raw = mem.slice(CMDLINE_GPA, CMDLINE_MAX as u64 + 1).unwrap();
        let cmdline = std::str::from_utf8(&raw[..raw.iter().position(|&b| b == 0).unwrap()]).unwrap();
        assert!(cmdline.starts_with("console=ttyS0 reboot=k panic=1 "));
        for (gpa, gsi) in DEVICES {
            assert!(cmdline.contains(&format!("virtio_mmio.device=4K@{gpa:#x}:{gsi}")), "{cmdline}");
        }

        // E820: sorted, non-overlapping; kernel, initrd and boot structures in RAM; ACPI reserved.
        let n = mem.read_u8(zp + bp::E820_ENTRIES).unwrap() as u64;
        let e820: Vec<(u64, u64, u32)> = (0..n).map(|i| {
            let at = zp + bp::E820_TABLE + 20 * i;
            (mem.read_u64(at).unwrap(), mem.read_u64(at + 8).unwrap(), mem.read_u32(at + 16).unwrap())
        }).collect();
        assert!(e820.windows(2).all(|w| w[0].0 + w[0].1 <= w[1].0), "sorted, non-overlapping: {e820:x?}");
        let kind_of = |gpa: u64| e820.iter().find(|e| gpa >= e.0 && gpa < e.0 + e.1).map(|e| e.2);
        for gpa in [ZERO_PAGE_GPA, PML4_GPA, CMDLINE_GPA, load_gpa, start, end - 1] {
            assert_eq!(kind_of(gpa), Some(E820_RAM), "{gpa:#x} is RAM");
        }
        assert_eq!(kind_of(ACPI_RSDP_GPA), Some(E820_RESERVED), "ACPI tables reserved");
        assert_eq!(kind_of(ECAM_BASE), Some(E820_RESERVED), "ECAM reserved");
        assert_eq!(kind_of(layout.low_end), None, "nothing past RAM");

        // ACPI: RSDP (both checksums) -> XSDT -> MADT, FADT -> DSDT, MCFG; all checksums 0.
        let rsdp = mem.slice(ACPI_RSDP_GPA, 36).unwrap();
        assert_eq!(&rsdp[0..8], b"RSD PTR ");
        assert_eq!(rsdp[..20].iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0, "RSDP v1 checksum");
        assert_eq!(rsdp.iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0, "RSDP extended checksum");
        let (xsdt, sig) = table(&mem, le64(rsdp, 24));
        assert_eq!(&sig, b"XSDT");
        let sigs: Vec<[u8; 4]> = xsdt[36..].chunks(8).map(|c| table(&mem, le64(c, 0)).1).collect();
        assert_eq!(sigs, [*b"APIC", *b"FACP", *b"MCFG"]);
        let (madt, _) = table(&mem, ACPI_MADT_GPA);
        let lapics = {
            let (mut at, mut count) = (44, 0);
            while at < madt.len() {
                count += usize::from(madt[at] == 0);
                at += usize::from(madt[at + 1]);
            }
            count
        };
        assert_eq!(lapics, 2, "a LAPIC entry per vCPU");
        let (fadt, _) = table(&mem, ACPI_FADT_GPA);
        assert_eq!(le32(&fadt, 76), 0x608, "PM_TMR_BLK");
        assert_eq!(&table(&mem, le64(&fadt, 140)).1, b"DSDT", "X_DSDT");

        // Rejections leave nothing half-booted behind them as an Ok.
        let mut bad = kernel.clone();
        assert!(matches!(load_linux(&mut mem, &spec(&bad[..0x200], None)), Err(VmmError::BadKernel(_))), "truncated header");
        assert!(matches!(load_linux(&mut mem, &spec(&bad[..2560], None)), Err(VmmError::BadKernel(_))), "no payload");
        bad[bp::HEADER] = b'X';
        assert!(matches!(load_linux(&mut mem, &spec(&bad, None)), Err(VmmError::BadKernel(_))), "bad HdrS");
        let mut old = kernel.clone();
        old[bp::XLOADFLAGS] = 0;
        assert!(matches!(load_linux(&mut mem, &spec(&old, None)), Err(VmmError::BadKernel(_))), "no 64-bit entry");
        let huge = vec![0u8; (RAM - 0x100_0000) as usize];
        assert!(matches!(load_linux(&mut mem, &spec(&kernel, Some(&huge))), Err(VmmError::Layout(_))), "initrd over the kernel");
        let mut cfg = spec(&kernel, None);
        cfg.vcpu_count = 9;
        assert!(matches!(load_linux(&mut mem, &cfg), Err(VmmError::Config(_))), "9 vCPUs");
        assert_eq!(RamLayout::for_ram_bytes(16 << 30), RamLayout { low_end: LOW_RAM_END_MAX, high_len: (8 << 30) - LOW_RAM_END_MAX }, "RAM clamps to 8 GiB, split at the hole");
    }

    /// A minimal x86_64 ELF executable: `(paddr, vaddr, flags, bytes, memsz)` per PT_LOAD.
    fn elf(entry: u64, segments: &[(u64, u64, u32, &[u8], u64)]) -> Vec<u8> {
        let phoff = 64usize;
        let data_at = phoff + 56 * segments.len();
        let mut out = vec![0u8; data_at];
        out[0..4].copy_from_slice(b"\x7fELF");
        out[4] = 2;
        out[5] = 1;
        out[6] = 1;
        out[16..18].copy_from_slice(&ET_EXEC.to_le_bytes());
        out[18..20].copy_from_slice(&EM_X86_64.to_le_bytes());
        out[24..32].copy_from_slice(&entry.to_le_bytes());
        out[32..40].copy_from_slice(&(phoff as u64).to_le_bytes());
        out[52..54].copy_from_slice(&64u16.to_le_bytes());
        out[54..56].copy_from_slice(&56u16.to_le_bytes());
        out[56..58].copy_from_slice(&(segments.len() as u16).to_le_bytes());
        for (i, &(paddr, vaddr, flags, bytes, memsz)) in segments.iter().enumerate() {
            let offset = out.len() as u64;
            out.extend_from_slice(bytes);
            let ph = &mut out[phoff + 56 * i..phoff + 56 * (i + 1)];
            ph[0..4].copy_from_slice(&PT_LOAD.to_le_bytes());
            ph[4..8].copy_from_slice(&flags.to_le_bytes());
            ph[8..16].copy_from_slice(&offset.to_le_bytes());
            ph[16..24].copy_from_slice(&vaddr.to_le_bytes());
            ph[24..32].copy_from_slice(&paddr.to_le_bytes());
            ph[32..40].copy_from_slice(&(bytes.len() as u64).to_le_bytes());
            ph[40..48].copy_from_slice(&memsz.to_le_bytes());
        }
        out
    }

    #[test]
    fn vmlinux_elf_loader_rejects_overlap_and_loads_entry() {
        let mut mem = GuestMemory::with_layout(&RamLayout::for_ram_bytes(RAM));
        let text = [0x90u8; 0x100];
        let data = [0x11u8; 0x10];
        let (text_pa, text_va, data_pa) = (0x100_0000u64, 0xFFFF_FFFF_8100_0000u64, 0x120_0000u64);
        // `.bss` of the data segment must come out zeroed, whatever RAM held before.
        mem.fill(data_pa, 0x2000, 0xCC).unwrap();
        let image = elf(text_pa + 0x40, &[(text_pa, text_va, 5, &text, 0x100), (data_pa, text_va + 0x20_0000, 7, &data, 0x2000)]);
        let loaded = load_linux(&mut mem, &spec(&image, None)).unwrap();
        assert_eq!(loaded.initial_regs.rip, text_pa + 0x40, "physical entry");
        assert_eq!(loaded.initial_regs.rsi, ZERO_PAGE_GPA);
        assert_eq!(loaded.kernel_load_gpa, text_pa);
        assert_eq!(mem.slice(text_pa, 0x100).unwrap(), &text[..], "text at p_paddr");
        assert_eq!(mem.slice(data_pa, 0x10).unwrap(), &data[..], "data at p_paddr");
        assert!(mem.slice(data_pa + 0x10, 0x2000 - 0x10).unwrap().iter().all(|&b| b == 0), ".bss zeroed");
        assert_eq!(mem.read_u16(ZERO_PAGE_GPA + bp::BOOT_FLAG as u64).unwrap(), 0xAA55, "boot_params header for an ELF");

        // A virtual entry inside a segment is translated to its physical address.
        let image = elf(text_va + 0x40, &[(text_pa, text_va, 5, &text, 0x100)]);
        assert_eq!(load_linux(&mut mem, &spec(&image, None)).unwrap().initial_regs.rip, text_pa + 0x40);

        // Rejections: a PT_LOAD past RAM, one over the boot structures, overlapping segments,
        // an entry outside every segment.
        let past_ram = elf(text_pa, &[(text_pa, text_va, 5, &text, 0x100), (RAM - 0x1000, 0, 6, &data, 0x2000)]);
        assert!(matches!(load_linux(&mut mem, &spec(&past_ram, None)), Err(VmmError::Layout(_))), "out-of-RAM PT_LOAD");
        let low = elf(0x8000, &[(0x8000, 0x8000, 5, &text, 0x100)]);
        assert!(matches!(load_linux(&mut mem, &spec(&low, None)), Err(VmmError::Layout(_))), "PT_LOAD over boot structures");
        let overlap = elf(text_pa, &[(text_pa, text_va, 5, &text, 0x1000), (text_pa + 0x800, 0, 6, &data, 0x10)]);
        assert!(matches!(load_linux(&mut mem, &spec(&overlap, None)), Err(VmmError::BadKernel(_))), "overlapping PT_LOAD");
        let lost = elf(0x500_0000, &[(text_pa, text_va, 5, &text, 0x100)]);
        assert!(matches!(load_linux(&mut mem, &spec(&lost, None)), Err(VmmError::BadKernel(_))), "entry outside segments");
    }
}
