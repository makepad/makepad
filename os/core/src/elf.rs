//! Strict ELF64 `ET_EXEC` validator and loader: one implementation for the UEFI loader, the KVM
//! VMM and the in-kernel kexec. Zero allocation, checked arithmetic throughout, and W^X decided
//! per segment before a single byte is copied.

use crate::abi::{PhysSpan, MAX_BOOT_RESERVED, VA_KERNEL_BASE};
use crate::hal::{HalError, PageFlags, PhysAddr, VirtAddr};

pub const MAX_ELF_SEGMENTS: usize = 16;
pub const ET_EXEC: u16 = 2;
pub const EM_X86_64: u16 = 0x3E;
pub const EM_AARCH64: u16 = 0xB7;
pub const PT_LOAD: u32 = 1;
pub const PT_TLS: u32 = 7;
pub const PT_GNU_EH_FRAME: u32 = 0x6474_E550;
pub const PF_X: u32 = 1;
pub const PF_W: u32 = 2;
pub const PF_R: u32 = 4;

const EHDR_LEN: usize = 64;
const PHDR_LEN: usize = 56;
const PAGE_4K: u64 = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ElfError {
    TooShort,
    BadMagic,
    UnsupportedClassOrEndian,
    NotStaticExec,
    WrongMachine,
    BadProgramHeaders,
    TooManySegments,
    SegmentOutOfBounds,
    InvalidVirtualAddress,
    EntryOutsideExecutableSegment,
    WxViolation,
    OverlappingSegments,
    OutOfMemory,
    MapFailed(HalError),
    /// A `PT_TLS` or `PT_GNU_EH_FRAME` header that does not describe bytes of a loaded segment.
    BadAuxHeader,
}

/// The thread-local template of an image (`PT_TLS`): `.tdata` to copy, `.tbss` to zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ElfTlsInfo {
    pub vaddr: u64,  // template .tdata VA in the loaded image (0 if absent)
    pub filesz: u64, // .tdata byte length
    pub memsz: u64,  // .tdata + .tbss byte length
    pub align: u64,  // >= 1, a power of two
}

impl ElfTlsInfo {
    pub const NONE: Self = Self { vaddr: 0, filesz: 0, memsz: 0, align: 1 };

    pub const fn is_present(&self) -> bool {
        self.memsz != 0
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ElfSegment {
    pub vaddr: u64,
    pub offset: u64,
    pub filesz: u64,
    pub memsz: u64,
    pub align: u64,
    pub flags: u32,
}

impl ElfSegment {
    /// The mapping flags of this segment. PF_W|PF_X is refused. Kernel segments are global
    /// (they are the same in every address space); anything below the kernel is not.
    pub fn page_flags(&self) -> Result<PageFlags, ElfError> {
        if self.flags & PF_W != 0 && self.flags & PF_X != 0 {
            return Err(ElfError::WxViolation);
        }
        let mut f = PageFlags::READ.union(PageFlags::CACHE_WB);
        if self.vaddr >= VA_KERNEL_BASE {
            f = f.union(PageFlags::GLOBAL);
        }
        if self.flags & PF_W != 0 {
            f = f.union(PageFlags::WRITE);
        }
        if self.flags & PF_X != 0 {
            f = f.union(PageFlags::EXEC);
        }
        Ok(f)
    }

    pub fn aligned_vaddr(&self, page_size: u64) -> u64 {
        self.vaddr & !(page_size - 1)
    }

    pub fn page_count(&self, page_size: u64) -> Result<usize, ElfError> {
        let span = (self.vaddr & (page_size - 1)).checked_add(self.memsz).ok_or(ElfError::InvalidVirtualAddress)?;
        Ok(span.div_ceil(page_size) as usize)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ParsedElf64 {
    pub machine: u16,
    pub entry_va: u64,
    pub segments: [ElfSegment; MAX_ELF_SEGMENTS],
    pub segment_count: usize,
    pub total_pages_4k: usize,
    pub tls: ElfTlsInfo,
    pub eh_frame_hdr_va: u64, // 0 if absent
    pub eh_frame_hdr_len: u64,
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

impl ParsedElf64 {
    /// A kernel image: `parse_in_range` with every address at or above `VA_KERNEL_BASE`.
    pub fn parse(bytes: &[u8], expected_machine: u16) -> Result<Self, ElfError> {
        Self::parse_in_range(bytes, expected_machine, VA_KERNEL_BASE, u64::MAX)
    }

    /// Parses an `ET_EXEC` or `ET_DYN` (self-relocating PIE) ELF64 for bare-metal Image packing.
    pub fn parse_pie(bytes: &[u8], expected_machine: u16) -> Result<Self, ElfError> {
        Self::parse_inner(bytes, expected_machine, 0, u64::MAX, true)
    }

    /// Validates the whole image: magic, 64-bit little-endian, `ET_EXEC`, machine, program
    /// header bounds, `p_filesz <= p_memsz`, file bounds, every segment inside
    /// `[min_va, max_va)`, no writable+executable segment, no two segments on one page, an
    /// entry point inside an executable segment, and a `PT_TLS` template and
    /// `PT_GNU_EH_FRAME` table that lie inside loaded segments.
    pub fn parse_in_range(bytes: &[u8], expected_machine: u16, min_va: u64, max_va: u64) -> Result<Self, ElfError> {
        Self::parse_inner(bytes, expected_machine, min_va, max_va, false)
    }

    fn parse_inner(bytes: &[u8], expected_machine: u16, min_va: u64, max_va: u64, allow_dyn: bool) -> Result<Self, ElfError> {
        if bytes.len() < EHDR_LEN {
            return Err(ElfError::TooShort);
        }
        if &bytes[0..4] != b"\x7fELF" {
            return Err(ElfError::BadMagic);
        }
        if bytes[4] != 2 || bytes[5] != 1 {
            return Err(ElfError::UnsupportedClassOrEndian);
        }
        let e_type = le16(bytes, 16);
        if e_type != ET_EXEC && !(allow_dyn && e_type == 3) {
            return Err(ElfError::NotStaticExec);
        }
        let machine = le16(bytes, 18);
        if machine != expected_machine {
            return Err(ElfError::WrongMachine);
        }
        let entry_va = le64(bytes, 24);
        let phoff = le64(bytes, 32);
        let phentsize = le16(bytes, 54) as u64;
        let phnum = le16(bytes, 56) as u64;
        let ph_end = phnum.checked_mul(PHDR_LEN as u64).and_then(|n| n.checked_add(phoff));
        if phentsize != PHDR_LEN as u64 || phnum == 0 || ph_end.is_none_or(|end| end > bytes.len() as u64) {
            return Err(ElfError::BadProgramHeaders);
        }

        let mut parsed = Self {
            machine,
            entry_va,
            segments: [ElfSegment::default(); MAX_ELF_SEGMENTS],
            segment_count: 0,
            total_pages_4k: 0,
            tls: ElfTlsInfo::NONE,
            eh_frame_hdr_va: 0,
            eh_frame_hdr_len: 0,
        };
        let mut entry_ok = false;
        for i in 0..phnum as usize {
            let ph = &bytes[phoff as usize + i * PHDR_LEN..][..PHDR_LEN];
            let seg = ElfSegment { flags: le32(ph, 4), offset: le64(ph, 8), vaddr: le64(ph, 16), filesz: le64(ph, 32), memsz: le64(ph, 40), align: le64(ph, 48) };
            match le32(ph, 0) {
                PT_LOAD => {}
                PT_TLS if seg.memsz != 0 => {
                    let align = seg.align.max(1);
                    if parsed.tls.is_present() || seg.filesz > seg.memsz || !align.is_power_of_two() {
                        return Err(ElfError::BadAuxHeader);
                    }
                    parsed.tls = ElfTlsInfo { vaddr: seg.vaddr, filesz: seg.filesz, memsz: seg.memsz, align };
                    continue;
                }
                PT_GNU_EH_FRAME if seg.memsz != 0 => {
                    (parsed.eh_frame_hdr_va, parsed.eh_frame_hdr_len) = (seg.vaddr, seg.memsz);
                    continue;
                }
                _ => continue,
            }
            if seg.memsz == 0 {
                continue;
            }
            if parsed.segment_count == MAX_ELF_SEGMENTS {
                return Err(ElfError::TooManySegments);
            }
            if seg.filesz > seg.memsz || seg.offset.checked_add(seg.filesz).is_none_or(|end| end > bytes.len() as u64) {
                return Err(ElfError::SegmentOutOfBounds);
            }
            let end = seg.vaddr.checked_add(seg.memsz).ok_or(ElfError::InvalidVirtualAddress)?;
            if seg.vaddr < min_va || end > max_va {
                return Err(ElfError::InvalidVirtualAddress);
            }
            seg.page_flags()?;
            let lo = seg.aligned_vaddr(PAGE_4K);
            let hi = end.div_ceil(PAGE_4K).checked_mul(PAGE_4K).ok_or(ElfError::InvalidVirtualAddress)?;
            for other in &parsed.segments[..parsed.segment_count] {
                let o_lo = other.aligned_vaddr(PAGE_4K);
                let o_hi = (other.vaddr + other.memsz).div_ceil(PAGE_4K) * PAGE_4K;
                if lo < o_hi && o_lo < hi {
                    return Err(ElfError::OverlappingSegments);
                }
            }
            if seg.flags & PF_X != 0 && entry_va >= seg.vaddr && entry_va < end {
                entry_ok = true;
            }
            parsed.total_pages_4k += seg.page_count(PAGE_4K)?;
            parsed.segments[parsed.segment_count] = seg;
            parsed.segment_count += 1;
        }
        if parsed.segment_count == 0 {
            return Err(ElfError::BadProgramHeaders);
        }
        if !entry_ok {
            return Err(ElfError::EntryOutsideExecutableSegment);
        }
        // The template's initialised part and the unwind table are read from the loaded image,
        // so each must be file-backed bytes of one segment.
        if (parsed.tls.filesz != 0 && !parsed.is_file_backed(parsed.tls.vaddr, parsed.tls.filesz))
            || (parsed.eh_frame_hdr_len != 0 && !parsed.is_file_backed(parsed.eh_frame_hdr_va, parsed.eh_frame_hdr_len))
        {
            return Err(ElfError::BadAuxHeader);
        }
        Ok(parsed)
    }

    fn file_offset(&self, va: u64, len: u64) -> Option<u64> {
        va.checked_add(len)?;
        self.segments().iter().find_map(|s| {
            let offset = va.checked_sub(s.vaddr)?;
            if offset.checked_add(len)? > s.filesz { return None; }
            s.offset.checked_add(offset)
        })
    }

    fn is_file_backed(&self, va: u64, len: u64) -> bool {
        self.file_offset(va, len).is_some()
    }

    /// Resolve a virtual address only within the file-backed part of one PT_LOAD.
    pub fn va_slice<'a>(&self, elf: &'a [u8], va: u64, len: u64) -> Option<&'a [u8]> {
        let off = self.file_offset(va, len)?;
        elf.get(usize::try_from(off).ok()?..usize::try_from(off.checked_add(len)?).ok()?)
    }

    pub fn segments(&self) -> &[ElfSegment] {
        &self.segments[..self.segment_count]
    }
}

/// Section tables are optional for the boot loader. Host tools use them to inspect a linked
/// image without trusting any virtual address, string offset or table length in the file.
#[cfg(any(test, feature = "alloc"))]
mod inspect {
    #![forbid(unsafe_code)]
    use super::*;
    use alloc::{borrow::Cow, collections::BTreeSet, string::String, vec::Vec};

    const SHDR_LEN: usize = 64;
    const SHT_SYMTAB: u32 = 2;
    const SHT_STRTAB: u32 = 3;
    const SHT_NOBITS: u32 = 8;
    const SHT_DYNSYM: u32 = 11;

    pub(crate) fn unpack(elf: &[u8]) -> Option<Cow<'_, [u8]>> {
        use crate::lz4_boot::{is_mkplz4, parse_header, decompress_image};
        if !is_mkplz4(elf) { return Some(Cow::Borrowed(elf)); }
        // Each LZ4 match-length extension byte adds at most 255 output bytes.
        // Bound allocation by the input before trusting a claimed raw length.
        let header = parse_header(elf, (elf.len() as u64).saturating_mul(255)).ok()?;
        let n = usize::try_from(header.uncompressed_len).ok()?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(n).ok()?;
        bytes.resize(n, 0);
        decompress_image(elf, &mut bytes, header.uncompressed_len).ok()?;
        Some(Cow::Owned(bytes))
    }

    fn sections(elf: &[u8]) -> Option<&[u8]> {
        if elf.len() < EHDR_LEN || !elf.starts_with(b"\x7fELF\x02\x01") || le16(elf, 58) as usize != SHDR_LEN {
            return None;
        }
        let start = usize::try_from(le64(elf, 40)).ok()?;
        let count = le16(elf, 60) as usize;
        elf.get(start..start.checked_add(count.checked_mul(SHDR_LEN)?)?)
    }

    fn data<'a>(elf: &'a [u8], header: &[u8]) -> Option<&'a [u8]> {
        if le32(header, 4) == SHT_NOBITS { return None; }
        let start = usize::try_from(le64(header, 24)).ok()?;
        let len = usize::try_from(le64(header, 32)).ok()?;
        elf.get(start..start.checked_add(len)?)
    }

    fn strings<'a>(elf: &'a [u8], table: &[u8], idx: usize) -> Option<&'a [u8]> {
        let header = table.get(idx.checked_mul(SHDR_LEN)?..)?.get(..SHDR_LEN)?;
        if le32(header, 4) != SHT_STRTAB { return None; }
        data(elf, header)
    }

    fn name_at(strings: &[u8], idx: u32) -> Option<&str> {
        let bytes = strings.get(idx as usize..)?;
        core::str::from_utf8(&bytes[..bytes.iter().position(|&b| b == 0)?]).ok()
    }

    pub(crate) fn section<'a>(elf: &'a [u8], name: &str) -> Option<(u64, &'a [u8])> {
        let table = sections(elf)?;
        let names = strings(elf, table, le16(elf, 62) as usize)?;
        for header in table.chunks_exact(SHDR_LEN) {
            if name_at(names, le32(header, 0))? == name {
                return Some((le64(header, 16), data(elf, header)?));
            }
        }
        None
    }

    /// The file bytes of a named section. Only a compressed MKPLZ401 input requires a copy.
    pub fn find_section_by_name<'a>(elf: &'a [u8], name: &str) -> Option<Cow<'a, [u8]>> {
        match unpack(elf)? {
            Cow::Borrowed(bytes) => Some(Cow::Borrowed(section(bytes, name)?.1)),
            Cow::Owned(bytes) => Some(Cow::Owned(section(&bytes, name)?.1.to_vec())),
        }
    }

    /// ELF64 STB_GLOBAL and STB_WEAK definitions. A stripped ELF has an empty set.
    pub fn read_defined_global_symbols(elf: &[u8]) -> Option<BTreeSet<String>> {
        let bytes = unpack(elf)?;
        let table = sections(&bytes)?;
        let mut names = BTreeSet::new();
        for header in table.chunks_exact(SHDR_LEN) {
            if !matches!(le32(header, 4), SHT_SYMTAB | SHT_DYNSYM) { continue; }
            let strings = strings(&bytes, table, le32(header, 40) as usize)?;
            let symbols = data(&bytes, header)?;
            if le64(header, 56) != 24 || symbols.len() % 24 != 0 { return None; }
            for sym in symbols.chunks_exact(24) {
                if le16(sym, 6) == 0 || !matches!(sym[4] >> 4, 1 | 2) { continue; }
                let name = name_at(strings, le32(sym, 0))?;
                if !name.is_empty() { names.insert(name.into()); }
            }
        }
        Some(names)
    }
}

#[cfg(any(test, feature = "alloc"))]
pub use inspect::{find_section_by_name, read_defined_global_symbols};
#[cfg(any(test, feature = "alloc"))]
pub(crate) use inspect::{section, unpack};

/// Where a loader puts segments: physical pages it allocates, and its page tables.
pub trait ElfLoadTarget {
    /// `page_count` contiguous zeroed 4 KiB pages: their physical address and a pointer the
    /// loader can write through.
    fn alloc_zeroed_pages(&mut self, page_count: usize) -> Result<(PhysAddr, *mut u8), ElfError>;
    fn map_4k(&mut self, va: VirtAddr, pa: PhysAddr, flags: PageFlags) -> Result<(), ElfError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoadedElf64 {
    pub entry_va: u64,
    pub phys_base: u64,
    pub phys_end: u64,
    pub total_pages: usize,
    pub segment_spans: [PhysSpan; MAX_BOOT_RESERVED], // the physical range of each PT_LOAD
    pub segment_span_count: usize,
    pub tls: ElfTlsInfo,
    pub eh_frame_hdr_va: u64, // 0 if absent
    pub eh_frame_hdr_len: u64,
}

/// Loads a kernel image: `load_elf64_in_range` at or above `VA_KERNEL_BASE`.
pub fn load_elf64<T: ElfLoadTarget>(bytes: &[u8], expected_machine: u16, target: &mut T) -> Result<LoadedElf64, ElfError> {
    load_elf64_in_range(bytes, expected_machine, VA_KERNEL_BASE, u64::MAX, target)
}

/// Validates `bytes` against `[min_va, max_va)`, then copies every `PT_LOAD` into fresh zeroed
/// pages and maps each page with its segment's exact permissions.
///
/// * a kernel image: `[VA_KERNEL_BASE, u64::MAX)`
/// * the resident JIT host: `[VA_JIT_HOST_BASE, VA_JIT_HOST_END)`
pub fn load_elf64_in_range<T: ElfLoadTarget>(bytes: &[u8], expected_machine: u16, min_va: u64, max_va: u64, target: &mut T) -> Result<LoadedElf64, ElfError> {
    let parsed = ParsedElf64::parse_in_range(bytes, expected_machine, min_va, max_va)?;
    if parsed.segment_count > MAX_BOOT_RESERVED {
        return Err(ElfError::TooManySegments);
    }
    let mut loaded = LoadedElf64 {
        entry_va: parsed.entry_va,
        phys_base: u64::MAX,
        phys_end: 0,
        total_pages: 0,
        segment_spans: [PhysSpan::EMPTY; MAX_BOOT_RESERVED],
        segment_span_count: 0,
        tls: parsed.tls,
        eh_frame_hdr_va: parsed.eh_frame_hdr_va,
        eh_frame_hdr_len: parsed.eh_frame_hdr_len,
    };
    for seg in parsed.segments() {
        let flags = seg.page_flags()?;
        let pages = seg.page_count(PAGE_4K)?;
        let (pa, ptr) = target.alloc_zeroed_pages(pages)?;
        let src = &bytes[seg.offset as usize..(seg.offset + seg.filesz) as usize];
        unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), ptr.add((seg.vaddr & (PAGE_4K - 1)) as usize), src.len()) };
        let va = seg.aligned_vaddr(PAGE_4K);
        for i in 0..pages as u64 {
            target.map_4k(VirtAddr(va + i * PAGE_4K), PhysAddr(pa.0 + i * PAGE_4K), flags)?;
        }
        let len = pages as u64 * PAGE_4K;
        loaded.segment_spans[loaded.segment_span_count] = PhysSpan::new(pa.0, len);
        loaded.segment_span_count += 1;
        loaded.phys_base = loaded.phys_base.min(pa.0);
        loaded.phys_end = loaded.phys_end.max(pa.0 + len);
        loaded.total_pages += pages;
    }
    Ok(loaded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;
    use std::vec::Vec;

    struct Ph {
        flags: u32,
        vaddr: u64,
        data: Vec<u8>,
        memsz: u64,
    }

    /// A header that is not a `PT_LOAD`: it names bytes of the image by address only.
    struct Aux {
        kind: u32,
        vaddr: u64,
        filesz: u64,
        memsz: u64,
        align: u64,
    }

    fn build(entry: u64, phs: &[Ph]) -> Vec<u8> {
        build_with(entry, phs, &[])
    }

    /// A minimal ELF64: header, program headers, then each segment's bytes page-aligned in the
    /// file so `p_offset` and `p_vaddr` agree modulo 4 KiB. `aux` headers follow the loads.
    fn build_with(entry: u64, phs: &[Ph], aux: &[Aux]) -> Vec<u8> {
        let mut out = vec![0u8; EHDR_LEN + (phs.len() + aux.len()) * PHDR_LEN];
        out[0..4].copy_from_slice(b"\x7fELF");
        out[4] = 2;
        out[5] = 1;
        out[6] = 1;
        out[16..18].copy_from_slice(&ET_EXEC.to_le_bytes());
        out[18..20].copy_from_slice(&EM_X86_64.to_le_bytes());
        out[24..32].copy_from_slice(&entry.to_le_bytes());
        out[32..40].copy_from_slice(&(EHDR_LEN as u64).to_le_bytes());
        out[54..56].copy_from_slice(&(PHDR_LEN as u16).to_le_bytes());
        out[56..58].copy_from_slice(&((phs.len() + aux.len()) as u16).to_le_bytes());
        for (i, a) in aux.iter().enumerate() {
            let h = &mut out[EHDR_LEN + (phs.len() + i) * PHDR_LEN..][..PHDR_LEN];
            h[0..4].copy_from_slice(&a.kind.to_le_bytes());
            h[4..8].copy_from_slice(&PF_R.to_le_bytes());
            h[16..24].copy_from_slice(&a.vaddr.to_le_bytes());
            h[32..40].copy_from_slice(&a.filesz.to_le_bytes());
            h[40..48].copy_from_slice(&a.memsz.to_le_bytes());
            h[48..56].copy_from_slice(&a.align.to_le_bytes());
        }
        for (i, ph) in phs.iter().enumerate() {
            let offset = out.len().next_multiple_of(4096) + (ph.vaddr & 0xFFF) as usize;
            out.resize(offset, 0);
            out.extend_from_slice(&ph.data);
            let h = &mut out[EHDR_LEN + i * PHDR_LEN..][..PHDR_LEN];
            h[0..4].copy_from_slice(&PT_LOAD.to_le_bytes());
            h[4..8].copy_from_slice(&ph.flags.to_le_bytes());
            h[8..16].copy_from_slice(&(offset as u64).to_le_bytes());
            h[16..24].copy_from_slice(&ph.vaddr.to_le_bytes());
            h[32..40].copy_from_slice(&(ph.data.len() as u64).to_le_bytes());
            h[40..48].copy_from_slice(&ph.memsz.to_le_bytes());
            h[48..56].copy_from_slice(&4096u64.to_le_bytes());
        }
        out
    }

    fn kernel_like() -> Vec<Ph> {
        vec![
            Ph { flags: PF_R | PF_X, vaddr: VA_KERNEL_BASE, data: (0..5000u32).map(|i| i as u8).collect(), memsz: 5000 },
            Ph { flags: PF_R, vaddr: VA_KERNEL_BASE + 0x2000, data: vec![0xAB; 100], memsz: 100 },
            Ph { flags: PF_R | PF_W, vaddr: VA_KERNEL_BASE + 0x3010, data: vec![0xCD; 32], memsz: 0x3000 },
        ]
    }

    /// "Physical memory" is a Vec; frame `i` is at physical `0x20_0000 + i * 4096`.
    struct MockTarget {
        ram: Vec<u8>,
        next_page: usize,
        maps: Vec<(u64, u64, PageFlags)>,
        fail_map_at: Option<usize>,
    }

    impl ElfLoadTarget for MockTarget {
        fn alloc_zeroed_pages(&mut self, page_count: usize) -> Result<(PhysAddr, *mut u8), ElfError> {
            if (self.next_page + page_count) * 4096 > self.ram.len() {
                return Err(ElfError::OutOfMemory);
            }
            let off = self.next_page * 4096;
            self.next_page += page_count;
            Ok((PhysAddr(0x20_0000 + off as u64), unsafe { self.ram.as_mut_ptr().add(off) }))
        }
        fn map_4k(&mut self, va: VirtAddr, pa: PhysAddr, flags: PageFlags) -> Result<(), ElfError> {
            if self.fail_map_at == Some(self.maps.len()) {
                return Err(ElfError::MapFailed(HalError::OutOfMemory));
            }
            self.maps.push((va.0, pa.0, flags));
            Ok(())
        }
    }

    #[test]
    fn elf64_validates_wx_bounds_and_loads_segments() {
        let entry = VA_KERNEL_BASE + 0x40;
        let image = build(entry, &kernel_like());
        let parsed = ParsedElf64::parse(&image, EM_X86_64).expect("valid image parses");
        assert_eq!((parsed.segment_count, parsed.entry_va, parsed.total_pages_4k), (3, entry, 2 + 1 + 4));
        assert_eq!(parsed.segments()[2].page_count(4096), Ok(4), "0x10 + 0x3000 bytes span four pages");

        assert_eq!(parsed.va_slice(&image, entry, 2), Some(&[64, 65][..]));
        assert_eq!(parsed.va_slice(&image, VA_KERNEL_BASE + 0x3010, 32), Some(&[0xCD; 32][..]));
        assert_eq!(parsed.va_slice(&image, VA_KERNEL_BASE + 0x3010, 33), None);
        assert_eq!(parsed.va_slice(&image, entry, u64::MAX), None);
        assert_eq!(parsed.va_slice(&image[..64], entry, 1), None);

        // Load: bytes land at their in-page offset, bss stays zero, every page gets its flags.
        let mut target = MockTarget { ram: vec![0; 16 * 4096], next_page: 0, maps: Vec::new(), fail_map_at: None };
        let loaded = load_elf64(&image, EM_X86_64, &mut target).expect("valid image loads");
        assert_eq!(loaded.entry_va, entry);
        assert_eq!((loaded.phys_base, loaded.phys_end, loaded.total_pages), (0x20_0000, 0x20_0000 + 7 * 4096, 7));
        assert_eq!(loaded.segment_span_count, 3);
        assert_eq!(loaded.segment_spans[0], PhysSpan::new(0x20_0000, 2 * 4096));
        assert_eq!(loaded.segment_spans[2], PhysSpan::new(0x20_0000 + 3 * 4096, 4 * 4096));
        assert!((0..5000).all(|i| target.ram[i] == i as u8), "text bytes are copied");
        assert!(target.ram[5000..2 * 4096].iter().all(|&b| b == 0), "the tail of the last text page is zero");
        assert_eq!(&target.ram[2 * 4096..2 * 4096 + 100], &[0xAB; 100][..]);
        assert_eq!(&target.ram[3 * 4096 + 0x10..3 * 4096 + 0x30], &[0xCD; 32][..], "data lands at its in-page offset");
        assert!(target.ram[3 * 4096 + 0x30..7 * 4096].iter().all(|&b| b == 0), "bss is zero");
        assert_eq!(target.maps.len(), 7);
        let base = PageFlags::READ.union(PageFlags::GLOBAL);
        assert_eq!(target.maps[0], (VA_KERNEL_BASE, 0x20_0000, base.union(PageFlags::EXEC)), "text is R+X");
        assert_eq!(target.maps[2], (VA_KERNEL_BASE + 0x2000, 0x20_2000, base), "rodata is R only");
        assert_eq!(target.maps[6], (VA_KERNEL_BASE + 0x6000, 0x20_6000, base.union(PageFlags::WRITE)), "data is R+W");
        assert!(target.maps.iter().all(|m| m.2.validate_wx().is_ok()), "no page is writable and executable");

        // A target that runs out of memory or fails to map reports it.
        let mut small = MockTarget { ram: vec![0; 2 * 4096], next_page: 0, maps: Vec::new(), fail_map_at: None };
        assert_eq!(load_elf64(&image, EM_X86_64, &mut small), Err(ElfError::OutOfMemory));
        let mut failing = MockTarget { ram: vec![0; 16 * 4096], next_page: 0, maps: Vec::new(), fail_map_at: Some(3) };
        assert_eq!(load_elf64(&image, EM_X86_64, &mut failing), Err(ElfError::MapFailed(HalError::OutOfMemory)));

        // Rejections, each for its own reason.
        let reject = |image: &[u8]| ParsedElf64::parse(image, EM_X86_64).err();
        assert_eq!(reject(&image[..40]), Some(ElfError::TooShort));
        let mut bad = image.clone();
        bad[1] = b'X';
        assert_eq!(reject(&bad), Some(ElfError::BadMagic));
        let mut bad = image.clone();
        bad[4] = 1;
        assert_eq!(reject(&bad), Some(ElfError::UnsupportedClassOrEndian), "32-bit class");
        let mut bad = image.clone();
        bad[16] = 3;
        assert_eq!(reject(&bad), Some(ElfError::NotStaticExec), "ET_DYN");
        assert_eq!(ParsedElf64::parse(&image, EM_AARCH64).err(), Some(ElfError::WrongMachine));
        let mut bad = image.clone();
        bad[32..40].copy_from_slice(&(image.len() as u64 - 60).to_le_bytes());
        assert_eq!(reject(&bad), Some(ElfError::BadProgramHeaders), "program headers past the end of the file");

        let mut phs = kernel_like();
        phs[2].flags = PF_R | PF_W | PF_X;
        assert_eq!(reject(&build(entry, &phs)), Some(ElfError::WxViolation), "PF_W|PF_X");

        let mut bad = image.clone();
        let ph0 = EHDR_LEN;
        bad[ph0 + 8..ph0 + 16].copy_from_slice(&(image.len() as u64 - 100).to_le_bytes());
        assert_eq!(reject(&bad), Some(ElfError::SegmentOutOfBounds), "p_offset + p_filesz past the file");

        let mut phs = kernel_like();
        phs[1].memsz = 50;
        assert_eq!(reject(&build(entry, &phs)), Some(ElfError::SegmentOutOfBounds), "p_filesz > p_memsz");

        let mut phs = kernel_like();
        phs[1].vaddr = VA_KERNEL_BASE + 0x1800;
        assert_eq!(reject(&build(entry, &phs)), Some(ElfError::OverlappingSegments), "two segments on one page");

        let mut phs = kernel_like();
        phs[0].vaddr = 0x40_0000;
        assert_eq!(reject(&build(0x40_0040, &phs)), Some(ElfError::InvalidVirtualAddress), "below the kernel base");

        assert_eq!(reject(&build(VA_KERNEL_BASE + 0x2010, &kernel_like())), Some(ElfError::EntryOutsideExecutableSegment), "entry in rodata");
        assert_eq!(reject(&build(VA_KERNEL_BASE + 0x9000, &kernel_like())), Some(ElfError::EntryOutsideExecutableSegment), "entry in no segment");

        let many: Vec<Ph> = (0..17).map(|i| Ph { flags: PF_R, vaddr: VA_KERNEL_BASE + i * 0x1000, data: vec![1], memsz: 1 }).collect();
        assert_eq!(reject(&build(entry, &many)), Some(ElfError::TooManySegments));
    }

    #[test]
    fn elf64_loads_jit_host_range_and_parses_pt_tls() {
        use crate::abi::{VA_JIT_HOST_BASE, VA_JIT_HOST_END};
        let base = VA_JIT_HOST_BASE;
        // Text, rodata (with the unwind table), data whose head is the TLS template.
        let host = || {
            vec![
                Ph { flags: PF_R | PF_X, vaddr: base, data: vec![0x90; 3000], memsz: 3000 },
                Ph { flags: PF_R, vaddr: base + 0x1000, data: vec![0xEE; 0x200], memsz: 0x200 },
                Ph { flags: PF_R | PF_W, vaddr: base + 0x2000, data: (0..0x180u32).map(|i| i as u8).collect(), memsz: 0x5000 },
            ]
        };
        let tls = Aux { kind: PT_TLS, vaddr: base + 0x2040, filesz: 0x100, memsz: 0x1240, align: 64 };
        let eh = Aux { kind: PT_GNU_EH_FRAME, vaddr: base + 0x1080, filesz: 0x9C, memsz: 0x9C, align: 4 };
        let entry = base + 0x10;
        let image = build_with(entry, &host(), &[tls, eh]);
        let (lo, hi) = (VA_JIT_HOST_BASE, VA_JIT_HOST_END);

        let parsed = ParsedElf64::parse_in_range(&image, EM_X86_64, lo, hi).expect("the JIT host image parses in its range");
        assert_eq!(parsed.segment_count, 3, "PT_TLS and PT_GNU_EH_FRAME are not load segments");
        assert_eq!(parsed.tls, ElfTlsInfo { vaddr: base + 0x2040, filesz: 0x100, memsz: 0x1240, align: 64 }, "exact PT_TLS fields");
        assert_eq!((parsed.eh_frame_hdr_va, parsed.eh_frame_hdr_len), (base + 0x1080, 0x9C), "exact PT_GNU_EH_FRAME fields");
        assert_eq!(ParsedElf64::parse(&image, EM_X86_64).err(), Some(ElfError::InvalidVirtualAddress), "a kernel loader refuses a low image");

        let mut target = MockTarget { ram: vec![0; 16 * 4096], next_page: 0, maps: Vec::new(), fail_map_at: None };
        let loaded = load_elf64_in_range(&image, EM_X86_64, lo, hi, &mut target).expect("the JIT host image loads");
        assert_eq!((loaded.entry_va, loaded.total_pages, loaded.segment_span_count), (entry, 1 + 1 + 5, 3));
        assert_eq!((loaded.tls, loaded.eh_frame_hdr_va, loaded.eh_frame_hdr_len), (parsed.tls, base + 0x1080, 0x9C), "the loader hands TLS and unwind info on");
        assert_eq!(target.maps[0], (base, 0x20_0000, PageFlags::READ.union(PageFlags::EXEC)), "low text is R+X and not global");
        assert_eq!(target.maps[2].2, PageFlags::READ.union(PageFlags::WRITE), "low data is R+W and not global");
        assert!(target.maps.iter().all(|m| (lo..hi).contains(&m.0) && m.2.validate_wx().is_ok()), "every page is in range and W^X");
        // The TLS template is where PT_TLS says: 0x40 into the data segment's first page.
        assert_eq!(&target.ram[2 * 4096 + 0x40..2 * 4096 + 0x48], &[0x40, 0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47][..]);

        // An image without the two headers reports none.
        let plain = ParsedElf64::parse_in_range(&build(entry, &host()), EM_X86_64, lo, hi).unwrap();
        assert_eq!((plain.tls, plain.tls.is_present(), plain.eh_frame_hdr_va), (ElfTlsInfo::NONE, false, 0));

        // Rejections, each for its own reason.
        let reject = |phs: &[Ph], aux: &[Aux]| ParsedElf64::parse_in_range(&build_with(entry, phs, aux), EM_X86_64, lo, hi).err();
        let mut phs = host();
        phs[2].vaddr = VA_JIT_HOST_END - 0x1000;
        assert_eq!(reject(&phs, &[]), Some(ElfError::InvalidVirtualAddress), "a segment that runs past the range end");
        let mut phs = host();
        phs[0].vaddr = base - 0x1000;
        assert_eq!(ParsedElf64::parse_in_range(&build(base - 0xFF0, &phs), EM_X86_64, lo, hi).err(), Some(ElfError::InvalidVirtualAddress), "below the range");
        let aux = |kind, vaddr, filesz, memsz, align| [Aux { kind, vaddr, filesz, memsz, align }];
        assert_eq!(reject(&host(), &aux(PT_TLS, base + 0x2040, 0x100, 0x80, 8)), Some(ElfError::BadAuxHeader), "TLS filesz > memsz");
        assert_eq!(reject(&host(), &aux(PT_TLS, base + 0x2040, 0x100, 0x200, 24)), Some(ElfError::BadAuxHeader), "TLS alignment is not a power of two");
        assert_eq!(reject(&host(), &aux(PT_TLS, base + 0x2100, 0x100, 0x200, 8)), Some(ElfError::BadAuxHeader), "TLS template past the segment's file bytes");
        assert_eq!(reject(&host(), &aux(PT_GNU_EH_FRAME, base + 0x8000, 0x10, 0x10, 4)), Some(ElfError::BadAuxHeader), "unwind table outside every segment");
        let two = [Aux { kind: PT_TLS, vaddr: base + 0x2040, filesz: 8, memsz: 8, align: 8 }, Aux { kind: PT_TLS, vaddr: base + 0x2080, filesz: 8, memsz: 8, align: 8 }];
        assert_eq!(reject(&host(), &two), Some(ElfError::BadAuxHeader), "two PT_TLS headers");
        // A TLS header with no initialised data (all .tbss) needs no file bytes.
        let bss_only = ParsedElf64::parse_in_range(&build_with(entry, &host(), &aux(PT_TLS, base + 0x7000, 0, 0x40, 0)), EM_X86_64, lo, hi).unwrap();
        assert_eq!(bss_only.tls, ElfTlsInfo { vaddr: base + 0x7000, filesz: 0, memsz: 0x40, align: 1 }, "align 0 means 1");
    }
}
