//! Stage-1 image packer: a position-independent AArch64 ELF64 becomes the flat binary that
//! `kmutil configure-boot --raw --entry-point 2048 --lowest-virtual-address 0` takes, or the
//! six-segment BootKC Mach-O kmutil reads on SPTM Macs (M4 on). Both share every byte from 0x1000.
//!
//! Layout contract (offsets are file offsets, ELF virtual addresses and Mach-O `fileoff` alike):
//! - `__TEXT` (R): `[0x000, 0x1000)` is header space, zero in the ELF, then a `b _start` at both
//!   0x000 and 0x800 (raw) or the 752-byte Mach-O header (macho); then `.rodata`, the dynamic
//!   tables and the RELA table.
//! - `__TEXT_EXEC` (R|X): the exception vectors and `.text`.
//! - `__TEXT_BOOT_EXEC` (R|X): one 16 KiB page with `_start` (`e_entry`) at its first byte.
//! - `__PRELINK_INFO` (R|W): one zero page, absent from the ELF.
//! - `__DATA` (R|W): every writable byte, file-backed (`filesz == memsz`), so nothing iBoot
//!   places after the image can overlap stack or scratch.
//! - `__LINKEDIT` (R): one zero page the packer appends.
//!
//! kmutil derives its SPTM tags from these offsets alone (`kcrz = __TEXT_EXEC.fileoff`,
//! `kcxz`, `kcbz`, `kcwf/kcwz = [__PRELINK_INFO, __LINKEDIT)`, ...), so `__DATA` between
//! `__PRELINK_INFO` and `__LINKEDIT` is writable and nothing else is. Dynamic relocations are
//! all `R_AARCH64_RELATIVE` writing aligned words inside `__DATA`; stage-1 applies them itself.
#![forbid(unsafe_code)]

/// Header space before the first byte both formats share.
pub const STAGE1_HEADER_PAD: u64 = 0x1000;
/// Second raw entry (`kcep = 0x800`): a `b _start` sits here as well as at 0x000.
pub const STAGE1_RAW_ALT_ENTRY: u64 = 0x800;
pub const STAGE1_PAGE_SIZE: u64 = 0x4000;
/// `__TEXT.vmaddr` (`kclo`): 16 KiB aligned, canonical high half, the value macOS 26.2 uses on
/// M4. Stage-1 is position independent, so this only tells iBoot `kcep - kclo`.
pub const STAGE1_VMA_BASE: u64 = 0xfffffe00_07004000;
/// mach_header_64 (32) + 6 * LC_SEGMENT_64 (432) + LC_UNIXTHREAD (288) = 752 bytes (< 0x800).
pub const MACHO_HEADER_LEN: usize = 32 + 6 * 72 + 288;
pub const R_AARCH64_RELATIVE: u32 = 1027;
/// `_start` addresses the image with `adr` (+-1 MiB).
const ADR_REACH: u64 = 1 << 20;

const EM_AARCH64: u16 = 183;
const ET_DYN: u16 = 3;
const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PT_INTERP: u32 = 3;
const PT_TLS: u32 = 7;
const PF_X: u32 = 1;
const PF_W: u32 = 2;
const DT_NULL: u64 = 0;
const DT_NEEDED: u64 = 1;
const DT_PLTRELSZ: u64 = 2;
const DT_RELA: u64 = 7;
const DT_RELASZ: u64 = 8;
const DT_RELAENT: u64 = 9;
const DT_RELSZ: u64 = 18;
const DT_RELRSZ: u64 = 35;
const RELA_ENTRY: usize = 24;
const MAX_LOADS: usize = 8;

const MH_MAGIC_64: u32 = 0xfeed_facf;
const CPU_TYPE_ARM64: u32 = 0x0100_000c;
const MH_EXECUTE: u32 = 2;
const MH_NOUNDEFS: u32 = 1;
const LC_SEGMENT_64: u32 = 0x19;
const LC_UNIXTHREAD: u32 = 0x5;
const ARM_THREAD_STATE64: u32 = 6;
const ARM_THREAD_STATE64_COUNT: u32 = 68;
const VM_PROT_READ: u32 = 1;
const VM_PROT_RX: u32 = 5;
const VM_PROT_RW: u32 = 3;
/// The six segments in file order with their protections.
const SEGMENTS: [(&[u8], u32); 6] = [
    (b"__TEXT", VM_PROT_READ),
    (b"__TEXT_EXEC", VM_PROT_RX),
    (b"__TEXT_BOOT_EXEC", VM_PROT_RX),
    (b"__PRELINK_INFO", VM_PROT_RW),
    (b"__DATA", VM_PROT_RW),
    (b"__LINKEDIT", VM_PROT_READ),
];
const THREAD_AT: usize = 32 + 6 * 72;
/// `pc` in LC_UNIXTHREAD: x0..x28, fp, lr, sp, then pc at state + 32 * 8.
const THREAD_PC_AT: usize = THREAD_AT + 16 + 32 * 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage1Format {
    Raw,
    Macho,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MachoError {
    /// A header, table or segment extends past the end of the input.
    Truncated,
    NotElf64Le,
    NotAarch64,
    /// `e_type` is not `ET_DYN`: stage-1 must be linked `-pie`.
    NotPie,
    /// `e_entry` is not the first byte of `__TEXT_BOOT_EXEC`, or out of `adr` reach.
    BadEntry(u64),
    /// `PT_INTERP`, `PT_TLS` or `DT_NEEDED`: stage-1 runs with no loader, TLS or libraries.
    UnsupportedFeature,
    NoLoadSegments,
    TooManyLoadSegments,
    /// A load is not 16 KiB aligned, the first does not start at 0, or loads overlap.
    MisalignedSegment(u64),
    /// A `PT_LOAD` is both writable and executable.
    WritableExecutable(u64),
    /// The loads are not R, R|X, R|X, R|W in that order.
    TextDataOrder,
    /// `__TEXT_BOOT_EXEC` is not one 16 KiB page, or `__DATA` does not start one page after it.
    BootExecLayout(u64),
    /// `filesz != memsz`: BSS would not be backed by the file.
    NotFileBacked(u64),
    /// `[0, 0x1000)` holds code or data instead of zeroed header space.
    HeaderPadNotEmpty,
    /// A relocation targets a read-only segment.
    TextRelocation(u64),
    /// Not `R_AARCH64_RELATIVE`; carries the relocation type.
    UnsupportedRelocation(u32),
    /// `DT_REL`, `DT_JMPREL` or `DT_RELR` tables, or a RELA entry size other than 24.
    UnsupportedRelocationTable,
    /// The RELA table itself is not inside `__TEXT`.
    RelaNotInText,
    /// A relocation's target is misaligned or past `__DATA`, or its addend past `__DATA`.
    RelocationOutOfRange(u64),
    OutputTooSmall { needed: usize },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Load {
    flags: u32,
    offset: u64,
    vaddr: u64,
    size: u64,
}

/// A validated stage-1 ELF: the four loads and the six segment offsets they become.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stage1Layout {
    loads: [Load; 4],
    /// `__TEXT`: `[0, ro_bytes)`.
    pub ro_bytes: usize,
    /// `__TEXT_EXEC`: `[ro_bytes, boot_exec_offset)`.
    pub exec_bytes: usize,
    /// `__TEXT_BOOT_EXEC`, also `e_entry` and `kcep - kclo`.
    pub boot_exec_offset: u64,
    pub boot_exec_bytes: usize,
    /// `__PRELINK_INFO`: one zero page.
    pub prelink_offset: u64,
    pub data_offset: u64,
    pub data_bytes: usize,
    /// `__LINKEDIT`: one zero page, the end of the image.
    pub linkedit_offset: u64,
    pub total_bytes: usize,
    pub rela_count: usize,
}

fn bytes_at(b: &[u8], at: u64, len: u64) -> Result<&[u8], MachoError> {
    let start = usize::try_from(at).map_err(|_| MachoError::Truncated)?;
    let len = usize::try_from(len).map_err(|_| MachoError::Truncated)?;
    b.get(start..start.checked_add(len).ok_or(MachoError::Truncated)?).ok_or(MachoError::Truncated)
}

fn u16_at(b: &[u8], at: u64) -> Result<u16, MachoError> {
    Ok(u16::from_le_bytes(bytes_at(b, at, 2)?.try_into().map_err(|_| MachoError::Truncated)?))
}

fn u32_at(b: &[u8], at: u64) -> Result<u32, MachoError> {
    Ok(u32::from_le_bytes(bytes_at(b, at, 4)?.try_into().map_err(|_| MachoError::Truncated)?))
}

fn u64_at(b: &[u8], at: u64) -> Result<u64, MachoError> {
    Ok(u64::from_le_bytes(bytes_at(b, at, 8)?.try_into().map_err(|_| MachoError::Truncated)?))
}

fn round_page(v: u64) -> Option<u64> {
    v.checked_next_multiple_of(STAGE1_PAGE_SIZE)
}

fn usize_of(v: u64) -> Result<usize, MachoError> {
    usize::try_from(v).map_err(|_| MachoError::MisalignedSegment(v))
}

impl Stage1Layout {
    /// The six segments as `(fileoff, size)`, in file order.
    pub fn segments(&self) -> [(u64, u64); 6] {
        let page = STAGE1_PAGE_SIZE;
        [
            (0, self.ro_bytes as u64),
            (self.ro_bytes as u64, self.exec_bytes as u64),
            (self.boot_exec_offset, self.boot_exec_bytes as u64),
            (self.prelink_offset, page),
            (self.data_offset, self.data_bytes as u64),
            (self.linkedit_offset, page),
        ]
    }

    /// File bytes behind `[vaddr, vaddr + len)` when it lies inside `__TEXT`.
    fn ro_bytes_at<'e>(&self, elf: &'e [u8], vaddr: u64, len: u64) -> Option<&'e [u8]> {
        let l = self.loads[0];
        (vaddr.checked_add(len)? <= l.size).then(|| bytes_at(elf, l.offset + vaddr, len).ok()).flatten()
    }
}

/// Validates every layout invariant of a stage-1 ELF without writing anything.
pub fn validate_stage1(elf: &[u8]) -> Result<Stage1Layout, MachoError> {
    if bytes_at(elf, 0, 64).is_err() {
        return Err(MachoError::Truncated);
    }
    if elf[..4] != *b"\x7fELF" || elf[4] != 2 || elf[5] != 1 {
        return Err(MachoError::NotElf64Le);
    }
    if u16_at(elf, 18)? != EM_AARCH64 {
        return Err(MachoError::NotAarch64);
    }
    if u16_at(elf, 16)? != ET_DYN {
        return Err(MachoError::NotPie);
    }
    let entry = u64_at(elf, 24)?;
    let phoff = u64_at(elf, 32)?;
    let phentsize = u64::from(u16_at(elf, 54)?);
    let phnum = u64::from(u16_at(elf, 56)?);
    if phentsize < 56 {
        return Err(MachoError::Truncated);
    }
    bytes_at(elf, phoff, phentsize.checked_mul(phnum).ok_or(MachoError::Truncated)?)?;

    let mut loads = [Load::default(); MAX_LOADS];
    let mut load_count = 0;
    let mut dynamic = None;
    for i in 0..phnum {
        let ph = phoff + i * phentsize;
        let kind = u32_at(elf, ph)?;
        let flags = u32_at(elf, ph + 4)?;
        let offset = u64_at(elf, ph + 8)?;
        let vaddr = u64_at(elf, ph + 16)?;
        let filesz = u64_at(elf, ph + 32)?;
        let memsz = u64_at(elf, ph + 40)?;
        match kind {
            PT_INTERP | PT_TLS => return Err(MachoError::UnsupportedFeature),
            PT_DYNAMIC => dynamic = Some((offset, filesz)),
            PT_LOAD => {
                if load_count == MAX_LOADS {
                    return Err(MachoError::TooManyLoadSegments);
                }
                if flags & (PF_W | PF_X) == PF_W | PF_X {
                    return Err(MachoError::WritableExecutable(vaddr));
                }
                if filesz != memsz {
                    return Err(MachoError::NotFileBacked(vaddr));
                }
                let prev_end = if load_count == 0 { 0 } else { loads[load_count - 1].vaddr + loads[load_count - 1].size };
                if vaddr % STAGE1_PAGE_SIZE != 0 || vaddr < prev_end || (load_count == 0 && vaddr != 0) {
                    return Err(MachoError::MisalignedSegment(vaddr));
                }
                vaddr.checked_add(memsz).ok_or(MachoError::MisalignedSegment(vaddr))?;
                bytes_at(elf, offset, filesz)?;
                loads[load_count] = Load { flags, offset, vaddr, size: memsz };
                load_count += 1;
            }
            _ => {}
        }
    }
    if load_count == 0 {
        return Err(MachoError::NoLoadSegments);
    }
    // R, R|X (__TEXT_EXEC), R|X (__TEXT_BOOT_EXEC), R|W, nothing else.
    let kinds = loads[..load_count].iter().map(|l| l.flags & (PF_W | PF_X));
    if load_count != 4 || !kinds.eq([0, PF_X, PF_X, PF_W]) {
        return Err(MachoError::TextDataOrder);
    }
    let [ro, exec, boot, data] = [loads[0], loads[1], loads[2], loads[3]];
    if entry != boot.vaddr || entry >= ADR_REACH {
        return Err(MachoError::BadEntry(entry));
    }
    let prelink = boot.vaddr + STAGE1_PAGE_SIZE;
    if boot.size != STAGE1_PAGE_SIZE || data.vaddr != prelink + STAGE1_PAGE_SIZE {
        return Err(MachoError::BootExecLayout(boot.vaddr));
    }
    let data_end = data.vaddr + data.size;
    let image_end = round_page(data_end).ok_or(MachoError::MisalignedSegment(data.vaddr))?;
    let mut layout = Stage1Layout {
        loads: [ro, exec, boot, data],
        ro_bytes: usize_of(exec.vaddr)?,
        exec_bytes: usize_of(boot.vaddr - exec.vaddr)?,
        boot_exec_offset: boot.vaddr,
        boot_exec_bytes: usize_of(STAGE1_PAGE_SIZE)?,
        prelink_offset: prelink,
        data_offset: data.vaddr,
        data_bytes: usize_of(image_end - data.vaddr)?,
        linkedit_offset: image_end,
        total_bytes: usize_of(image_end.checked_add(STAGE1_PAGE_SIZE).ok_or(MachoError::Truncated)?)?,
        rela_count: 0,
    };
    let pad = layout.ro_bytes_at(elf, 0, STAGE1_HEADER_PAD).ok_or(MachoError::HeaderPadNotEmpty)?;
    if pad.iter().any(|&b| b != 0) {
        return Err(MachoError::HeaderPadNotEmpty);
    }

    let Some((dyn_off, dyn_len)) = dynamic else { return Ok(layout) };
    let table = bytes_at(elf, dyn_off, dyn_len)?;
    let (mut rela, mut relasz, mut relaent) = (None, 0u64, RELA_ENTRY as u64);
    for tag in table.chunks_exact(16) {
        let (d_tag, d_val) = (u64_at(tag, 0)?, u64_at(tag, 8)?);
        match d_tag {
            DT_NULL => break,
            DT_NEEDED => return Err(MachoError::UnsupportedFeature),
            // `DT_TEXTREL` / `DF_TEXTREL` only say a relocated input section was read-only (the
            // prebuilt core's .rodata, linked into __DATA with -z notext); every relocation's
            // target is checked against __DATA below.
            DT_RELA => rela = Some(d_val),
            DT_RELASZ => relasz = d_val,
            DT_RELAENT => relaent = d_val,
            DT_RELSZ | DT_PLTRELSZ | DT_RELRSZ if d_val != 0 => return Err(MachoError::UnsupportedRelocationTable),
            _ => {}
        }
    }
    if relasz == 0 {
        return Ok(layout);
    }
    let rela = rela.ok_or(MachoError::UnsupportedRelocationTable)?;
    if relaent != RELA_ENTRY as u64 || relasz % RELA_ENTRY as u64 != 0 {
        return Err(MachoError::UnsupportedRelocationTable);
    }
    let entries = layout.ro_bytes_at(elf, rela, relasz).ok_or(MachoError::RelaNotInText)?;
    for r in entries.chunks_exact(RELA_ENTRY) {
        let (offset, info, addend) = (u64_at(r, 0)?, u64_at(r, 8)?, u64_at(r, 16)?);
        let kind = info as u32;
        if kind != R_AARCH64_RELATIVE {
            return Err(MachoError::UnsupportedRelocation(kind));
        }
        if offset < data.vaddr {
            return Err(MachoError::TextRelocation(offset));
        }
        if offset % 8 != 0 || offset.checked_add(8).is_none_or(|end| end > data_end) || addend > data_end {
            return Err(MachoError::RelocationOutOfRange(offset));
        }
    }
    layout.rela_count = entries.len() / RELA_ENTRY;
    Ok(layout)
}

fn put32(out: &mut [u8], at: usize, v: u32) {
    out[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

fn put64(out: &mut [u8], at: usize, v: u64) {
    out[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

/// Writes the stage-1 image into `out[..layout.total_bytes]`.
pub fn pack_stage1(elf: &[u8], fmt: Stage1Format, out: &mut [u8]) -> Result<Stage1Layout, MachoError> {
    let layout = validate_stage1(elf)?;
    let total = layout.total_bytes;
    let out = out.get_mut(..total).ok_or(MachoError::OutputTooSmall { needed: total })?;
    out.fill(0);
    for l in layout.loads {
        // Validated: in bounds of the ELF and of the image.
        let src = bytes_at(elf, l.offset, l.size)?;
        out[l.vaddr as usize..l.vaddr as usize + src.len()].copy_from_slice(src);
    }
    match fmt {
        Stage1Format::Raw => {
            put32(out, 0, crate::arm64::branch_to(layout.boot_exec_offset as i64));
            put32(
                out,
                STAGE1_RAW_ALT_ENTRY as usize,
                crate::arm64::branch_to((layout.boot_exec_offset - STAGE1_RAW_ALT_ENTRY) as i64),
            );
        }
        Stage1Format::Macho => {
            put32(out, 0, MH_MAGIC_64);
            put32(out, 4, CPU_TYPE_ARM64);
            put32(out, 8, 0); // CPU_SUBTYPE_ARM64_ALL
            put32(out, 12, MH_EXECUTE);
            put32(out, 16, 7); // ncmds
            put32(out, 20, (MACHO_HEADER_LEN - 32) as u32);
            put32(out, 24, MH_NOUNDEFS);
            for (i, ((name, prot), (off, size))) in SEGMENTS.iter().zip(layout.segments()).enumerate() {
                let at = 32 + 72 * i;
                put32(out, at, LC_SEGMENT_64);
                put32(out, at + 4, 72);
                out[at + 8..at + 8 + name.len()].copy_from_slice(name);
                put64(out, at + 24, STAGE1_VMA_BASE + off); // vmaddr
                put64(out, at + 32, size); // vmsize
                put64(out, at + 40, off); // fileoff: the file is the memory image
                put64(out, at + 48, size); // filesize
                put32(out, at + 56, *prot); // maxprot
                put32(out, at + 60, *prot); // initprot
            }
            put32(out, THREAD_AT, LC_UNIXTHREAD);
            put32(out, THREAD_AT + 4, 288);
            put32(out, THREAD_AT + 8, ARM_THREAD_STATE64);
            put32(out, THREAD_AT + 12, ARM_THREAD_STATE64_COUNT);
            // x16 stays 0, so kmutil's kcev is 0.
            put64(out, THREAD_PC_AT, STAGE1_VMA_BASE + layout.boot_exec_offset);
        }
    }
    Ok(layout)
}

/// The target of a forward `b` at `pc`, or `None` when `word` is not one.
fn decode_forward_branch(word: u32, pc: u64) -> Option<u64> {
    if word & 0xfe00_0000 != 0x1400_0000 {
        return None;
    }
    pc.checked_add(u64::from(word & 0x01ff_ffff) * 4)
}

/// Recognises a packed stage-1 image and re-checks its fixed header contract.
pub fn identify_stage1(image: &[u8]) -> Result<Stage1Format, MachoError> {
    let len = image.len() as u64;
    if len < STAGE1_HEADER_PAD + 4 || len % STAGE1_PAGE_SIZE != 0 {
        return Err(MachoError::Truncated);
    }
    let word = u32_at(image, 0)?;
    if let Some(target) = decode_forward_branch(word, 0) {
        // Both raw entries (0x000 and 0x800) must branch to the same page-aligned `_start`.
        let alt = decode_forward_branch(u32_at(image, STAGE1_RAW_ALT_ENTRY)?, STAGE1_RAW_ALT_ENTRY);
        if alt != Some(target) || target < STAGE1_PAGE_SIZE || target % STAGE1_PAGE_SIZE != 0 || target >= len {
            return Err(MachoError::BadEntry(target));
        }
        return Ok(Stage1Format::Raw);
    }
    if word != MH_MAGIC_64 || u32_at(image, 4)? != CPU_TYPE_ARM64 || u32_at(image, 16)? != 7 {
        return Err(MachoError::NotElf64Le);
    }
    let mut next = 0;
    let mut boot = 0;
    for (i, (name, prot)) in SEGMENTS.iter().enumerate() {
        let at = 32 + 72 * i as u64;
        let mut padded = [0u8; 16];
        padded[..name.len()].copy_from_slice(name);
        if u32_at(image, at)? != LC_SEGMENT_64 || bytes_at(image, at + 8, 16)? != padded {
            return Err(MachoError::TextDataOrder);
        }
        let (va, vsize, off, fsize) = (u64_at(image, at + 24)?, u64_at(image, at + 32)?, u64_at(image, at + 40)?, u64_at(image, at + 48)?);
        if (u32_at(image, at + 56)?, u32_at(image, at + 60)?) != (*prot, *prot) {
            return Err(MachoError::WritableExecutable(off));
        }
        let single = matches!(i, 2 | 3 | 5);
        if off != next || va != STAGE1_VMA_BASE.wrapping_add(off) || vsize != fsize || fsize == 0
            || fsize % STAGE1_PAGE_SIZE != 0 || (single && fsize != STAGE1_PAGE_SIZE)
        {
            return Err(MachoError::MisalignedSegment(off));
        }
        if i == 2 {
            boot = off;
        }
        next = off + fsize;
    }
    if next != len {
        return Err(MachoError::MisalignedSegment(next));
    }
    let pc = u64_at(image, THREAD_PC_AT as u64)?;
    if u32_at(image, THREAD_AT as u64)? != LC_UNIXTHREAD || pc != STAGE1_VMA_BASE + boot {
        return Err(MachoError::BadEntry(pc));
    }
    Ok(Stage1Format::Macho)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    const NOP: u32 = 0xd503_201f;
    const RELA_VA: u64 = 0x2000;
    const BOOT_VA: u64 = 0x8000;
    const DATA_VA: u64 = 0x10000;
    const DYN_VA: u64 = 0x11000;
    /// Program header `i`: the four loads, then PT_DYNAMIC.
    const fn ph(i: usize) -> usize {
        64 + 56 * i
    }

    struct Elf {
        bytes: Vec<u8>,
    }

    impl Elf {
        fn w16(&mut self, at: usize, v: u16) {
            self.bytes[at..at + 2].copy_from_slice(&v.to_le_bytes());
        }
        fn w32(&mut self, at: usize, v: u32) {
            self.bytes[at..at + 4].copy_from_slice(&v.to_le_bytes());
        }
        fn w64(&mut self, at: usize, v: u64) {
            self.bytes[at..at + 8].copy_from_slice(&v.to_le_bytes());
        }
        /// File offset of virtual address `va`: every load sits 0x4000 past its address.
        fn file(va: u64) -> usize {
            0x4000 + va as usize
        }
        fn rela(&mut self, index: usize, offset: u64, kind: u32, addend: u64) {
            let at = Self::file(RELA_VA) + index * 24;
            self.w64(at, offset);
            self.w64(at + 8, u64::from(kind));
            self.w64(at + 16, addend);
        }
    }

    /// A minimal stage-1 PIE as the linker script lays it out: R `[0, 0x4000)` with a RELA
    /// table at 0x2000, R|X `[0x4000, 0x8000)`, R|X `_start` page at 0x8000, the
    /// `__PRELINK_INFO` gap, R|W `[0x10000, 0x14000)` holding `.dynamic` at 0x11000.
    fn stage1_elf() -> Elf {
        let mut e = Elf { bytes: std::vec![0u8; 0x18000] };
        e.bytes[..6].copy_from_slice(b"\x7fELF\x02\x01");
        e.bytes[6] = 1;
        e.w16(16, ET_DYN);
        e.w16(18, EM_AARCH64);
        e.w32(20, 1);
        e.w64(24, BOOT_VA);
        e.w64(32, 64);
        e.w16(52, 64);
        e.w16(54, 56);
        e.w16(56, 5);
        let headers = [(PT_LOAD, 4, 0, 0x4000), (PT_LOAD, 5, 0x4000, 0x4000), (PT_LOAD, 5, BOOT_VA, 0x4000), (PT_LOAD, 6, DATA_VA, 0x4000), (PT_DYNAMIC, 6, DYN_VA, 64)];
        for (i, (kind, flags, va, size)) in headers.into_iter().enumerate() {
            e.w32(ph(i), kind);
            e.w32(ph(i) + 4, flags);
            e.w64(ph(i) + 8, Elf::file(va) as u64);
            e.w64(ph(i) + 16, va);
            e.w64(ph(i) + 24, va);
            e.w64(ph(i) + 32, size);
            e.w64(ph(i) + 40, size);
            e.w64(ph(i) + 48, 0x4000);
        }
        for i in 0..16 {
            e.w32(Elf::file(BOOT_VA) + 4 * i, NOP);
        }
        e.rela(0, DATA_VA, R_AARCH64_RELATIVE, 0x900);
        e.rela(1, DATA_VA + 8, R_AARCH64_RELATIVE, 0x12000);
        let d = Elf::file(DYN_VA);
        for (i, (tag, val)) in [(DT_RELA, RELA_VA), (DT_RELASZ, 48), (DT_RELAENT, 24), (DT_NULL, 0)].into_iter().enumerate() {
            e.w64(d + 16 * i, tag);
            e.w64(d + 16 * i + 8, val);
        }
        e.bytes[Elf::file(0x13ff0)] = 0xAB; // last bytes of the file-backed stack
        e
    }

    fn pack(elf: &[u8], fmt: Stage1Format) -> Result<(Stage1Layout, Vec<u8>), MachoError> {
        let mut out = std::vec![0xCC; 0x20000];
        let layout = pack_stage1(elf, fmt, &mut out)?;
        out.truncate(layout.total_bytes);
        Ok((layout, out))
    }

    fn r32(b: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
    }
    fn r64(b: &[u8], at: usize) -> u64 {
        u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
    }
    /// `(vmaddr, vmsize, fileoff, filesize, maxprot, initprot)` of the segment named `name`.
    fn segment(macho: &[u8], name: &str) -> Option<(u64, u64, u64, u64, u32, u32)> {
        (0..r32(macho, 16) as usize).map(|i| 32 + 72 * i).filter(|&at| r32(macho, at) == LC_SEGMENT_64).find_map(|at| {
            let n = &macho[at + 8..at + 24];
            (&n[..n.iter().position(|&b| b == 0).unwrap_or(16)] == name.as_bytes())
                .then(|| (r64(macho, at + 24), r64(macho, at + 32), r64(macho, at + 40), r64(macho, at + 48), r32(macho, at + 56), r32(macho, at + 60)))
        })
    }

    #[test]
    fn packs_sptm_six_segment_macho_and_raw_with_identical_body_after_0x1000() {
        let elf = stage1_elf();
        let (raw_layout, raw) = pack(&elf.bytes, Stage1Format::Raw).unwrap();
        let (layout, macho) = pack(&elf.bytes, Stage1Format::Macho).unwrap();
        assert_eq!(raw_layout, layout, "one layout for both formats");
        assert_eq!((layout.ro_bytes, layout.exec_bytes, layout.boot_exec_offset, layout.boot_exec_bytes), (0x4000, 0x4000, 0x8000, 0x4000));
        assert_eq!((layout.prelink_offset, layout.data_offset, layout.data_bytes), (0xc000, 0x10000, 0x4000), "__PRELINK_INFO gap before __DATA");
        assert_eq!((layout.linkedit_offset, layout.total_bytes, layout.rela_count), (0x14000, 0x18000, 2), "__LINKEDIT page appended");
        assert_eq!(raw[0x1000..], macho[0x1000..], "identical bytes after the header pad");
        assert_eq!(r32(&raw, 0x8000), NOP, "_start opens __TEXT_BOOT_EXEC");
        assert_eq!(raw[0x13ff0], 0xAB, "file-backed stack copied");
        assert!(raw[0xc000..0x10000].iter().chain(&raw[0x14000..]).all(|&b| b == 0), "__PRELINK_INFO and __LINKEDIT are zero pages");

        assert_eq!(r32(&raw, 0), 0x1400_2000, "raw: b 0x8000");
        assert_eq!(r32(&raw, 0), crate::arm64::branch_to(0x8000), "raw: b _start at 0x000");
        assert_eq!(r32(&raw, 0x800), crate::arm64::branch_to(0x7800), "raw: b _start at 0x800 (kcep 2048)");
        assert!(raw[4..0x800].iter().chain(&raw[0x804..0x1000]).all(|&b| b == 0), "raw header pad zero");
        assert_eq!(identify_stage1(&raw), Ok(Stage1Format::Raw));
        let mut bad_alt = raw.clone();
        bad_alt[0x800..0x804].copy_from_slice(&crate::arm64::branch_to(0x7000).to_le_bytes());
        assert_eq!(identify_stage1(&bad_alt), Err(MachoError::BadEntry(0x8000)), "0x800 branch must reach _start too");
        bad_alt[0x800..0x804].fill(0);
        assert_eq!(identify_stage1(&bad_alt), Err(MachoError::BadEntry(0x8000)), "0x800 branch required");

        assert_eq!(MACHO_HEADER_LEN, 752, "header size");
        assert_eq!((r32(&macho, 0), r32(&macho, 4), r32(&macho, 12)), (MH_MAGIC_64, CPU_TYPE_ARM64, MH_EXECUTE));
        assert_eq!((r32(&macho, 16), r32(&macho, 20), r32(&macho, 24)), (7, 720, MH_NOUNDEFS), "ncmds / sizeofcmds / flags");
        let v = STAGE1_VMA_BASE;
        for (name, off, size, prot) in [
            ("__TEXT", 0, 0x4000, 1),
            ("__TEXT_EXEC", 0x4000, 0x4000, 5),
            ("__TEXT_BOOT_EXEC", 0x8000, 0x4000, 5),
            ("__PRELINK_INFO", 0xc000, 0x4000, 3),
            ("__DATA", 0x10000, 0x4000, 3),
            ("__LINKEDIT", 0x14000, 0x4000, 1),
        ] {
            assert_eq!(segment(&macho, name), Some((v + off, size, off, size, prot, prot)), "{name}");
        }
        assert_eq!((r32(&macho, 464), r32(&macho, 468), r32(&macho, 472), r32(&macho, 476)), (5, 288, 6, 68), "LC_UNIXTHREAD ARM_THREAD_STATE64");
        assert_eq!((r64(&macho, 480 + 16 * 8), r64(&macho, 480 + 32 * 8)), (0, v + 0x8000), "x16 = 0 (kcev 0), pc = kclo + _start");
        assert!(macho[MACHO_HEADER_LEN..0x1000].iter().all(|&b| b == 0), "header fits before the header pad end");
        assert_eq!(identify_stage1(&macho), Ok(Stage1Format::Macho));

        let mut tampered = macho.clone();
        tampered[32 + 72 + 60] = 7; // __TEXT_EXEC initprot RWX
        assert!(identify_stage1(&tampered).is_err(), "W|X Mach-O refused");
        let mut renamed = macho.clone();
        renamed[32 + 2 * 72 + 8..32 + 2 * 72 + 24].copy_from_slice(b"__TEXT_EXEC\0\0\0\0\0");
        assert_eq!(identify_stage1(&renamed), Err(MachoError::TextDataOrder), "every segment name checked");
        let mut moved = macho.clone();
        moved[THREAD_PC_AT] = 4;
        assert!(identify_stage1(&moved).is_err(), "pc must be kclo + __TEXT_BOOT_EXEC");
        assert!(identify_stage1(&raw[..0xc000]).is_ok(), "raw check needs only the branch and its target");
        assert!(identify_stage1(&raw[..0x8000]).is_err(), "raw branch past the image");
        assert!(identify_stage1(&macho[..0x14000]).is_err(), "Mach-O segments must cover the file");
        let mut small = std::vec![0u8; 0x14000];
        assert_eq!(pack_stage1(&elf.bytes, Stage1Format::Raw, &mut small), Err(MachoError::OutputTooSmall { needed: 0x18000 }));
    }

    /// kmutil's `MachOBootProperties` tags (macOS 26.2), computed from the packed segments the
    /// way kmutil does: every span is a difference of `fileoff`s that must not underflow.
    #[test]
    fn kmutil_tag_formulas_hold_for_both_split_ro_rx_and_legacy() {
        let elf = stage1_elf();
        let (layout, macho) = pack(&elf.bytes, Stage1Format::Macho).unwrap();
        let seg = |name| segment(&macho, name).unwrap_or_else(|| panic!("{name} missing"));
        let (text, exec, boot, prelink, linkedit) = (seg("__TEXT"), seg("__TEXT_EXEC"), seg("__TEXT_BOOT_EXEC"), seg("__PRELINK_INFO"), seg("__LINKEDIT"));
        assert_eq!(text.2, 0, "Offset to __TEXT segment must be 0x0");
        assert!(segment(&macho, "__DATA_SPTM").is_none(), "no __DATA_SPTM: kcsf = kcsz = 0");
        let span = |to: (u64, u64, u64, u64, u32, u32), from: (u64, u64, u64, u64, u32, u32)| to.2.checked_sub(from.2).expect("fileoff underflow");
        let pc = r64(&macho, THREAD_PC_AT);
        let x16 = r64(&macho, 480 + 16 * 8);
        let kcev = if x16 == 0 { 0 } else { x16 - text.0 };
        let sptm = [
            ("kclo", text.0),
            ("kcep", pc),
            ("kcev", kcev),
            ("kcrf", 0),
            ("kcrz", exec.2),
            ("kcsf", 0),
            ("kcsz", 0),
            ("kcxf", exec.2),
            ("kcxz", span(boot, exec)),
            ("kcbf", boot.2),
            ("kcbz", span(prelink, boot)),
            ("kcwf", prelink.2),
            ("kcwz", span(linkedit, prelink)),
            ("kclf", linkedit.2),
            ("kclz", linkedit.3),
        ];
        let v = STAGE1_VMA_BASE;
        let expected = [v, v + 0x8000, 0, 0, 0x4000, 0, 0, 0x4000, 0x4000, 0x8000, 0x4000, 0xc000, 0x8000, 0x14000, 0x4000];
        for ((tag, got), want) in sptm.iter().zip(expected) {
            assert_eq!(*got, want, "SPTM {tag}");
        }
        assert_eq!(pc - text.0, layout.boot_exec_offset, "kcep - kclo is _start's offset");
        // R-- [0, kcrz), R-X [kcxf, kcbf + kcbz), RW- [kcwf, kclf), R-- __LINKEDIT: the whole file once.
        assert_eq!((exec.2 + span(boot, exec), boot.2 + span(prelink, boot)), (boot.2, prelink.2), "RX spans tile");
        assert_eq!((prelink.2 + span(linkedit, prelink), layout.data_offset + layout.data_bytes as u64), (linkedit.2, linkedit.2), "kcwf/kcwz covers __PRELINK_INFO and __DATA exactly");
        assert_eq!(linkedit.2 + linkedit.3, macho.len() as u64);

        let legacy = [("kclo", text.0), ("kcep", pc), ("kcrf", 0), ("kcrz", prelink.2), ("kcwf", prelink.2), ("kcwz", span(linkedit, prelink)), ("kclf", linkedit.2), ("kclz", linkedit.3)];
        let expected = [v, v + 0x8000, 0, 0xc000, 0xc000, 0x8000, 0x14000, 0x4000];
        for ((tag, got), want) in legacy.iter().zip(expected) {
            assert_eq!(*got, want, "legacy {tag}");
        }
    }

    #[test]
    fn rejects_wx_text_missing_boot_exec_or_out_of_order_loads() {
        let mut e = stage1_elf();
        e.w32(ph(1) + 4, PF_W | PF_X | 4);
        assert_eq!(validate_stage1(&e.bytes), Err(MachoError::WritableExecutable(0x4000)), "W|X __TEXT_EXEC");

        let mut e = stage1_elf();
        e.w32(ph(2), 4); // PT_NOTE: no __TEXT_BOOT_EXEC load
        assert_eq!(validate_stage1(&e.bytes), Err(MachoError::TextDataOrder), "missing __TEXT_BOOT_EXEC");
        let mut e = stage1_elf();
        e.w32(ph(1) + 4, 6); // R, RW, RX, RW
        assert_eq!(validate_stage1(&e.bytes), Err(MachoError::TextDataOrder), "writable before executable");
        let mut e = stage1_elf();
        e.w32(ph(0) + 4, 5); // RX, RX, RX, RW: __TEXT executable
        assert_eq!(validate_stage1(&e.bytes), Err(MachoError::TextDataOrder), "executable __TEXT");

        let mut e = stage1_elf();
        e.w64(24, 0x4000);
        assert_eq!(validate_stage1(&e.bytes), Err(MachoError::BadEntry(0x4000)), "entry outside __TEXT_BOOT_EXEC");
        let mut e = stage1_elf();
        e.w64(ph(2) + 32, 0x2000);
        e.w64(ph(2) + 40, 0x2000);
        assert_eq!(validate_stage1(&e.bytes), Err(MachoError::BootExecLayout(0x8000)), "__TEXT_BOOT_EXEC not one page");
        let mut e = stage1_elf();
        for at in [ph(3) + 16, ph(3) + 24] {
            e.w64(at, 0xc000); // __DATA right after _start: no __PRELINK_INFO page
        }
        assert_eq!(validate_stage1(&e.bytes), Err(MachoError::BootExecLayout(0x8000)));

        let mut e = stage1_elf();
        e.rela(1, 0x3000, R_AARCH64_RELATIVE, 0x900); // .rodata in __TEXT
        assert_eq!(validate_stage1(&e.bytes), Err(MachoError::TextRelocation(0x3000)));
        let mut e = stage1_elf();
        e.rela(1, DATA_VA + 0x10, 257, 0x900); // R_AARCH64_ABS64 into .data
        assert_eq!(validate_stage1(&e.bytes), Err(MachoError::UnsupportedRelocation(257)));
        let mut e = stage1_elf();
        e.rela(1, DATA_VA + 4, R_AARCH64_RELATIVE, 0x900);
        assert_eq!(validate_stage1(&e.bytes), Err(MachoError::RelocationOutOfRange(DATA_VA + 4)), "misaligned target");
        let mut e = stage1_elf();
        e.rela(1, DATA_VA + 8, R_AARCH64_RELATIVE, 0x14001);
        assert_eq!(validate_stage1(&e.bytes), Err(MachoError::RelocationOutOfRange(DATA_VA + 8)), "addend past __DATA");
        let mut e = stage1_elf();
        e.w64(Elf::file(DYN_VA) + 8, 0x4100); // RELA table moved into __TEXT_EXEC
        assert_eq!(validate_stage1(&e.bytes), Err(MachoError::RelaNotInText));
        let mut e = stage1_elf();
        e.w64(ph(3) + 32, 0x2000); // data filesz < memsz: BSS
        assert_eq!(validate_stage1(&e.bytes), Err(MachoError::NotFileBacked(DATA_VA)));
        let mut e = stage1_elf();
        e.w64(ph(3) + 16, 0x10800); // data load not 16 KiB aligned
        assert_eq!(validate_stage1(&e.bytes), Err(MachoError::MisalignedSegment(0x10800)));
        let mut e = stage1_elf();
        e.bytes[Elf::file(0x10)] = 1;
        assert_eq!(validate_stage1(&e.bytes), Err(MachoError::HeaderPadNotEmpty));
        let mut e = stage1_elf();
        e.w16(16, 2); // ET_EXEC
        assert_eq!(validate_stage1(&e.bytes), Err(MachoError::NotPie));
        let mut e = stage1_elf();
        e.w64(Elf::file(DYN_VA) + 48, 22); // DT_TEXTREL, with every relocation in __DATA
        assert!(validate_stage1(&e.bytes).is_ok(), "DT_TEXTREL alone is not a text relocation");
        let e = stage1_elf();
        assert_eq!(validate_stage1(&e.bytes[..0x15000]), Err(MachoError::Truncated));
    }
}
