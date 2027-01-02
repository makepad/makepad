#![forbid(unsafe_code)]
//! Address-independent JIT metadata from a static, little-endian ELF64. The resident image
//! holds references resolved by the linker. The reader never casts file data to Rust values.

use alloc::{collections::{BTreeMap, BTreeSet}, format, string::String, vec::Vec};
use crate::abi::{VA_JIT_HOST_BASE, VA_JIT_HOST_END};
use crate::elf::{self, ParsedElf64, EM_AARCH64, EM_X86_64};
use crate::self_update::CompatTuple;

pub const MKP_JIT_ID_MAGIC: [u8; 8] = *b"MKPJID01";
pub const MKP_JIT_ID_VERSION: u32 = 1;
pub use crate::boot_identity::{RESIDENT_ARCH_AARCH64 as ARCH_AARCH64, RESIDENT_ARCH_X86_64 as ARCH_X86_64};

#[repr(C)]
pub struct MkpProvidedCrateMeta {
    pub name: &'static str,
    pub source_hash: u64,
    pub manifest: &'static [u8],
}

#[repr(C)]
pub struct MkpMacroSet {
    pub name: &'static str,
    pub stamp: [u8; 16],
}

/// The v1 descriptor. All slices in these tables are pairs of 64-bit words (VA, count).
/// Keep the full front and layout fingerprints, including their high halves.
#[repr(C)]
pub struct MkpJitIdentity {
    pub magic: [u8; 8],
    pub version: u32,
    pub pal_version: u32,
    pub arch_id: u32,
    pub store_format_version: u32,
    pub borrowck_version: u32,
    pub front_layout_epoch: u32,
    pub cfg_relax: u8,
    pub vec_words: [u8; 3],
    pub entry_size: u16,
    pub metadata_size: u16,
    pub vec_none_word: u64,
    pub relax_front_id: [u8; 16],
    pub correctness_id: [u8; 16],
    pub pod_layout_hash: [u8; 16],
    pub std_digest: &'static str,
    pub rustc_version: &'static str,
    pub crates: &'static [MkpProvidedCrateMeta],
    pub macro_sets: &'static [MkpMacroSet],
}

/// The ELF section that carries a resident's [`CompatTuple`] ([`CompatTuple::to_section`]).
pub const COMPAT_SECTION: &str = "mkp_jit_compat";
const COMPAT_MAGIC: [u8; 8] = *b"MKPJCT01";

impl CompatTuple {
    pub const SECTION_SIZE: usize = COMPAT_MAGIC.len() + Self::SIZE;

    /// The contents of [`COMPAT_SECTION`], for a static in the resident.
    pub const fn to_section(&self) -> [u8; Self::SECTION_SIZE] {
        let tuple = self.to_bytes();
        let mut out = [0; Self::SECTION_SIZE];
        let mut i = 0;
        while i < out.len() {
            out[i] = if i < COMPAT_MAGIC.len() { COMPAT_MAGIC[i] } else { tuple[i - COMPAT_MAGIC.len()] };
            i += 1;
        }
        out
    }

    /// What [`Self::to_section`] wrote.
    pub fn from_section(data: &[u8; Self::SECTION_SIZE]) -> Option<Self> {
        let tuple = data.strip_prefix(&COMPAT_MAGIC)?.try_into().ok().map(Self::from_bytes)?;
        (tuple.pal_version != 0).then_some(tuple)
    }

    /// The tuple of a resident ELF, `None` for one built before it had one.
    pub fn of_resident(elf: &[u8]) -> Result<Option<Self>, &'static str> {
        crate::resident_pal::resident_compat(elf.len(), &mut |off, out| {
            off.checked_add(out.len()).and_then(|end| elf.get(off..end)).map(|b| out.copy_from_slice(b)).is_some()
        })
    }
}

const HEADER: usize = 160;
const CRATE: usize = 40;
const MACRO_SET: usize = 32;
pub const ENTRY_SIZE: usize = 128;
pub const METADATA_SIZE: usize = 80;

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(core::mem::size_of::<MkpJitIdentity>() == HEADER);
    assert!(core::mem::size_of::<MkpProvidedCrateMeta>() == CRATE);
    assert!(core::mem::size_of::<MkpMacroSet>() == MACRO_SET);
};

#[derive(Debug)]
pub struct ExtractedProvidedCrate {
    pub name: String,
    pub source: u64,
    pub manifest: Vec<u8>,
}

/// In the order of the target's relax_api section, including entries outside the provided
/// set. In particular every Option contributes to *every* crate's binding identity.
#[derive(Debug, PartialEq, Eq)]
pub struct ExtractedEntry {
    pub module: String,
    pub key: String,
    pub sig: String,
    pub kind: u32,
    pub run: bool,
    pub has_shim: bool,
    pub slots: Vec<[u64; 4]>,
    pub size: u64,
    pub align: u64,
    pub offsets: Vec<u64>,
    pub enum_layout: Vec<u64>,
    pub has_drop: bool,
}

#[derive(Debug)]
pub struct ExtractedJitIdentity {
    pub pal_version: u32,
    pub arch_id: u32,
    pub store_format_version: u32,
    pub borrowck_version: u32,
    pub front_layout_epoch: u32,
    pub cfg_relax: bool,
    pub vec_words: [u8; 3],
    pub vec_none_word: u64,
    pub relax_front_id: [u8; 16],
    pub correctness_id: u128,
    pub pod_layout_hash: [u8; 16],
    pub std_digest: String,
    pub rustc_version: String,
    pub crates: Vec<ExtractedProvidedCrate>,
    pub macro_sets: Vec<(String, u128)>,
    pub entries: Vec<ExtractedEntry>,
    pub option_layouts: Vec<(String, [u64; 6])>,
    pub defined_global_symbols: BTreeSet<String>,
}

// These accessors only operate on complete fixed-size records.
fn u16_at(row: &[u8], at: usize) -> u16 { u16::from_le_bytes(row[at..at + 2].try_into().unwrap()) }
fn u32_at(row: &[u8], at: usize) -> u32 { u32::from_le_bytes(row[at..at + 4].try_into().unwrap()) }
fn u64_at(row: &[u8], at: usize) -> u64 { u64::from_le_bytes(row[at..at + 8].try_into().unwrap()) }

struct Image<'a> {
    bytes: &'a [u8],
    elf: ParsedElf64,
}

impl<'a> Image<'a> {
    fn table(&self, name: &str, stride: usize) -> Result<(u64, &'a [u8]), String> {
        let (va, data) = elf::section(self.bytes, name).ok_or_else(|| format!("missing {name}"))?;
        if data.is_empty() || data.len() % stride != 0 || !va.is_multiple_of(8)
            || !self.elf.va_slice(self.bytes, va, data.len() as u64).is_some_and(|b| core::ptr::eq(b, data)) {
            return Err(format!("invalid {name} table"));
        }
        Ok((va, data))
    }

    fn slice(&self, row: &[u8], at: usize, stride: u64) -> Result<&'a [u8], String> {
        let len = u64_at(row, at + 8).checked_mul(stride).ok_or("oversized identity slice")?;
        if len == 0 { return Ok(&[]); }
        let va = u64_at(row, at);
        if stride != 1 && va % 8 != 0 { return Err("misaligned identity slice".into()); }
        self.elf.va_slice(self.bytes, va, len).ok_or_else(|| format!("unmapped identity slice {va:#x}+{len}"))
    }

    fn text(&self, row: &[u8], at: usize) -> Result<&'a str, String> {
        core::str::from_utf8(self.slice(row, at, 1)?).map_err(|_| "invalid identity string".into())
    }

    fn executable(&self, va: u64) -> bool {
        self.elf.segments().iter().any(|s| s.flags & elf::PF_X != 0 && va >= s.vaddr && va - s.vaddr < s.filesz)
    }

    fn name(&self, meta: &[u8], at: usize, getter: usize) -> Result<&'a str, String> {
        let literal = self.text(meta, at)?;
        let va = u64_at(meta, getter);
        if va == 0 { return Ok(literal); }
        if !literal.is_empty() || !self.executable(va) { return Err("invalid type name descriptor".into()); }
        let pair = match self.elf.machine {
            EM_X86_64 => x86_literal(self, va),
            EM_AARCH64 => arm_literal(self, va),
            _ => None,
        };
        let (addr, len) = pair.ok_or_else(|| format!("unsupported type name constant at {va:#x}: {:02x?}",
            self.elf.va_slice(self.bytes, va, 16).unwrap_or_default()))?;
        let bytes = self.elf.va_slice(self.bytes, addr, len).ok_or("unmapped type name")?;
        core::str::from_utf8(bytes).map_err(|_| "invalid type name".into())
    }

    fn entries(&self) -> Result<Vec<ExtractedEntry>, String> {
        let (start, raw) = self.table("relax_api", ENTRY_SIZE)?;
        let (_, metadata) = self.table("relax_api_meta", METADATA_SIZE)?;
        let mut descriptors = BTreeMap::new();
        for row in metadata.chunks_exact(METADATA_SIZE) {
            if descriptors.insert(u64_at(row, 0), row).is_some() { return Err("duplicate entry metadata".into()); }
        }
        let mut entries = Vec::new();
        for (i, row) in raw.chunks_exact(ENTRY_SIZE).enumerate() {
            let kind = u32_at(row, 0);
            if kind == 0 { continue; } // linker anchor
            let va = start + (i * ENTRY_SIZE) as u64;
            let meta = descriptors.remove(&va).ok_or_else(|| format!("missing metadata for entry {i}"))?;
            let a = self.name(meta, 16, 64)?;
            let b = self.text(meta, 32)?;
            let key = match meta[8] {
                0 if b.is_empty() => a.into(),
                1 if !b.is_empty() => format!("<{a}>::{b}"),
                2 if !b.is_empty() => format!("{}::{b}", a.rsplit_once("::").ok_or("invalid static marker")?.0),
                _ => return Err("invalid key format".into()),
            };
            let words = |at| -> Result<Vec<u64>, String> {
                Ok(self.slice(row, at, 8)?.chunks_exact(8).map(|w| u64_at(w, 0)).collect())
            };
            let e = ExtractedEntry {
                module: self.text(row, 8)?.into(), key, sig: self.name(meta, 48, 72)?.into(),
                kind, run: row[4] == 1, has_shim: u64_at(row, 40) != 0,
                slots: self.slice(row, 48, 32)?.chunks_exact(32).map(|slot| {
                    [u64_at(slot, 0), u64_at(slot, 8), u64_at(slot, 16), u64_at(slot, 24)]
                }).collect(),
                size: u64_at(row, 64), align: u64_at(row, 72),
                offsets: words(80)?, enum_layout: words(96)?, has_drop: u64_at(row, 112) != 0,
            };
            if kind > 7 || row[4] > 1 || (e.run && kind != 1) || e.module.is_empty() || e.key.is_empty()
                || e.has_shim != (kind == 1) || (kind == 5 && u64_at(row, 120) == 0)
                || (matches!(kind, 2 | 3 | 5) && !e.align.is_power_of_two())
                || [40, 112, 120].iter().map(|&off| u64_at(row, off)).any(|p| p != 0 && !self.executable(p)) {
                return Err(format!("invalid relax_api entry {i} ({})", e.key));
            }
            entries.push(e);
        }
        if !descriptors.is_empty() || entries.is_empty() { return Err("inconsistent relax_api sections".into()); }
        Ok(entries)
    }

    fn symbols(&self) -> Result<BTreeSet<String>, String> {
        let mut symbols = elf::read_defined_global_symbols(self.bytes).ok_or("bad ELF symbol table")?;
        // Stripped builds still contain std_shim's dlsym table. Its rows are a string and
        // the address of the linked definition. Reject a layout that no longer matches.
        if elf::section(self.bytes, "mkp_jit_symbols").is_some() {
            let (_, rows) = self.table("mkp_jit_symbols", 24)?;
            for row in rows.chunks_exact(24) {
                let name = self.text(row, 0)?;
                // Data exports may point into the zero-filled tail of a load segment.
                let addr = u64_at(row, 16);
                if name.is_empty() || !self.elf.segments().iter().any(|s| addr >= s.vaddr && addr - s.vaddr < s.memsz) {
                    return Err(format!("invalid host symbol {name}"));
                }
                symbols.insert(name.into());
            }
        }
        if symbols.is_empty() { return Err("no host symbol definitions".into()); }
        Ok(symbols)
    }
}

/// Read a resident image, optionally wrapped in MKPLZ401. No code or address from the
/// target image is installed in the host process.
pub fn extract_jit_identity(bytes: &[u8]) -> Result<ExtractedJitIdentity, String> {
    let bytes = elf::unpack(bytes).ok_or("invalid compressed JIT image")?;
    let machine = bytes.get(18..20).map(|b| u16_at(b, 0)).ok_or("truncated ELF")?;
    let arch_id = match machine {
        EM_AARCH64 => ARCH_AARCH64,
        EM_X86_64 => ARCH_X86_64,
        _ => return Err("unsupported JIT target".into()),
    };
    let elf = ParsedElf64::parse_in_range(&bytes, machine, VA_JIT_HOST_BASE, VA_JIT_HOST_END)
        .map_err(|e| format!("invalid JIT ELF: {e:?}"))?;
    let image = Image { bytes: &bytes, elf };
    let (_, h) = image.table("mkp_jit_id", HEADER)?;
    if h.len() != HEADER || h[..8] != MKP_JIT_ID_MAGIC || u32_at(h, 8) != MKP_JIT_ID_VERSION
        || u32_at(h, 16) != arch_id || h[32] > 1
        || u16_at(h, 36) as usize != ENTRY_SIZE || u16_at(h, 38) as usize != METADATA_SIZE {
        return Err("incompatible MKPJID01 descriptor".into());
    }
    let vec_words = [h[33], h[34], h[35]];
    let mut sorted = vec_words;
    sorted.sort_unstable();
    if sorted != [0, 1, 2] { return Err("invalid target Vec layout".into()); }

    let mut crates = Vec::<ExtractedProvidedCrate>::new();
    for row in image.slice(h, 128, CRATE as u64)?.chunks_exact(CRATE) {
        let name = image.text(row, 0)?;
        if name.is_empty() || crates.iter().any(|c| c.name == name) { return Err("invalid provided crate name".into()); }
        crates.push(ExtractedProvidedCrate {
            name: name.into(), source: u64_at(row, 16), manifest: image.slice(row, 24, 1)?.to_vec(),
        });
    }
    if crates.is_empty() { return Err("missing provided crates".into()); }
    let mut macro_sets = Vec::new();
    for row in image.slice(h, 144, MACRO_SET as u64)?.chunks_exact(MACRO_SET) {
        macro_sets.push((image.text(row, 0)?.into(), u128::from_le_bytes(row[16..].try_into().unwrap())));
    }
    let entries = image.entries()?;
    // A provided crate binds only its listed entries: with none, its ops would compile from source.
    if let Some(c) = crates.iter().find(|c| !entries.iter().any(|e| e.module.split("::").next() == Some(c.name.as_str()))) {
        return Err(format!("no relax_api entries of provided crate {}: the image's build dropped its table", c.name));
    }
    let mut option_layouts = Vec::new();
    for e in entries.iter().filter(|e| e.kind == 6) {
        option_layouts.push((e.key.clone(), e.enum_layout.as_slice().try_into().map_err(|_| "invalid Option layout")?));
    }
    Ok(ExtractedJitIdentity {
        pal_version: u32_at(h, 12), arch_id, store_format_version: u32_at(h, 20),
        borrowck_version: u32_at(h, 24), front_layout_epoch: u32_at(h, 28), cfg_relax: h[32] != 0,
        vec_words, vec_none_word: u64_at(h, 40), relax_front_id: h[48..64].try_into().unwrap(),
        correctness_id: u128::from_le_bytes(h[64..80].try_into().unwrap()),
        pod_layout_hash: h[80..96].try_into().unwrap(),
        std_digest: image.text(h, 96)?.into(), rustc_version: image.text(h, 112)?.into(),
        crates, macro_sets, entries, option_layouts, defined_global_symbols: image.symbols()?,
    })
}

// Stable Rust can take the address of type_name::<T> in a const but cannot call it.
// Recognize only constant pointer/length pairs, without running target code.
fn x86_literal(image: &Image<'_>, va: u64) -> Option<(u64, u64)> {
    let code = |len| image.elf.va_slice(image.bytes, va, len);
    // Relax: mov rax, [rip + literal]; mov edx, len; ret
    if let Some(b @ [0x48, 0x8b, 0x05, _, _, _, _, 0xba, _, _, _, _, 0xc3]) = code(13) {
        let literal = va.checked_add(7)?.checked_add_signed(u32_at(b, 3) as i32 as i64)?;
        return Some((u64_at(image.elf.va_slice(image.bytes, literal, 8)?, 0), u64::from(u32_at(b, 8))));
    }
    let b = code(11)?;
    // LLVM may materialize either register first. For short strings it optimizes
    // mov edx, len to push imm8 / pop rdx in size-optimized builds.
    let pair = match b {
        [0xb8, _, _, _, _, 0xba, _, _, _, _, 0xc3] => (u32_at(b, 1), u32_at(b, 6)),
        [0xba, _, _, _, _, 0xb8, _, _, _, _, 0xc3] => (u32_at(b, 6), u32_at(b, 1)),
        [0xb8, _, _, _, _, 0x6a, n, 0x5a, 0xc3, ..] if *n < 128 => (u32_at(b, 1), u32::from(*n)),
        [0x6a, n, 0x5a, 0xb8, _, _, _, _, 0xc3, ..] if *n < 128 => (u32_at(b, 4), u32::from(*n)),
        _ => return None,
    };
    Some((u64::from(pair.0), u64::from(pair.1)))
}

fn arm_literal(image: &Image<'_>, va: u64) -> Option<(u64, u64)> {
    let b = image.elf.va_slice(image.bytes, va, 16)?;
    let mut addr = None;
    let mut len = None;
    for (i, code) in b.chunks_exact(4).enumerate() {
        let op = u32_at(code, 0);
        let imm = ((op >> 5) & 0xffff) as u64;
        match op {
            0xd65f03c0 => return Some((addr?, len?)), // ret
            0xd503201f => {} // linker relaxation nop
            // LLVM outlines repeated "mov w1, length; ret" suffixes. Only accept
            // that exact pair at the destination of a direct B after the address.
            _ if i == 2 && len.is_none() && op & 0xfc000000 == 0x14000000 => {
                let delta = ((op << 6) as i32 >> 4) as i64; // signed imm26, scaled by four
                let dest = va.checked_add(8)?.checked_add_signed(delta)?;
                if !image.executable(dest) { return None; }
                let suffix = image.elf.va_slice(image.bytes, dest, 8)?;
                let mov = u32_at(suffix, 0);
                if mov & 0xffe0001f != 0x52800001 || u32_at(suffix, 4) != 0xd65f03c0 { return None; }
                return Some((addr?, u64::from((mov >> 5) & 0xffff)));
            }
            // mov w1, and Relax's mov x1
            _ if op & 0x7fe0001f == 0x52800001 => len = Some(imm),
            // Relax: ldr x0 of a literal after the code
            _ if op & 0xff00001f == 0x58000000 => {
                let delta = ((op << 8) as i32 >> 13) as i64 * 4;
                let literal = va.checked_add(4 * i as u64)?.checked_add_signed(delta)?;
                addr = Some(u64_at(image.elf.va_slice(image.bytes, literal, 8)?, 0));
            }
            _ if op & 0xffe0001f == 0x52800000 => addr = Some(imm), // mov w0
            _ if op & 0xffe0001f == 0x72a00000 => addr = Some(addr? | imm << 16), // movk w0
            _ if op & 0x9f00001f == 0x10000000 || op & 0x9f00001f == 0x90000000 => {
                let pc = va.checked_add(4 * i as u64)?;
                let offset = (((op >> 5) & 0x7ffff) << 2) | ((op >> 29) & 3);
                let delta = ((offset << 11) as i32 >> 11) as i64;
                addr = Some(if op >> 31 == 0 { pc.checked_add_signed(delta)? }
                    else { (pc & !4095).checked_add_signed(delta << 12)? }); // adr/adrp x0
            }
            _ if op & 0xffc003ff == 0x91000000 => addr = Some(addr?.checked_add(((op >> 10) & 4095) as u64)?),
            _ => return None,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use crate::{elf::find_section_by_name, lz4_boot::*, ota::Sha256};

    fn put16(b: &mut [u8], i: usize, n: u16) { b[i..i+2].copy_from_slice(&n.to_le_bytes()); }
    fn put32(b: &mut [u8], i: usize, n: u32) { b[i..i+4].copy_from_slice(&n.to_le_bytes()); }
    fn put64(b: &mut [u8], i: usize, n: u64) { b[i..i+8].copy_from_slice(&n.to_le_bytes()); }
    fn pair(b: &mut [u8], i: usize, off: u64, len: u64) {
        put64(b, i, VA_JIT_HOST_BASE + off);
        put64(b, i + 8, len);
    }

    // One file-backed segment, a provided static, one Option, and a linked symbol table.
    fn image(machine: u16) -> Vec<u8> {
        let mut b = vec![0; 2048];
        b[..6].copy_from_slice(b"\x7fELF\x02\x01");
        put16(&mut b, 16, elf::ET_EXEC);
        put16(&mut b, 18, machine);
        put64(&mut b, 24, VA_JIT_HOST_BASE);
        put64(&mut b, 32, 64);
        put64(&mut b, 40, 1536);
        for (off, value) in [(52, 64), (54, 56), (56, 1), (58, 64), (60, 7), (62, 1)] {
            put16(&mut b, off, value);
        }
        put32(&mut b, 64, elf::PT_LOAD);
        put32(&mut b, 68, elf::PF_R | elf::PF_X);
        put64(&mut b, 80, VA_JIT_HOST_BASE);
        put64(&mut b, 96, 1536);
        put64(&mut b, 104, 4096);
        let mut next = 1;
        for (i, (name, kind, off, len)) in [
            (".shstrtab", 3, 1280, 256), ("mkp_jit_id", 1, 128, HEADER),
            ("relax_api", 1, 352, 2 * ENTRY_SIZE), ("relax_api_meta", 1, 608, 2 * METADATA_SIZE),
            (".strtab", 3, 960, 64), (".symtab", 2, 1024, 120),
        ].into_iter().enumerate() {
            let at = 1536 + 64 * (i + 1);
            put32(&mut b, at, next as u32);
            b[1280 + next..1280 + next + name.len()].copy_from_slice(name.as_bytes());
            next += name.len() + 1;
            put32(&mut b, at + 4, kind);
            put64(&mut b, at + 16, VA_JIT_HOST_BASE + off);
            put64(&mut b, at + 24, off);
            put64(&mut b, at + 32, len as u64);
        }
        put32(&mut b, 1536 + 6 * 64 + 40, 5);
        put64(&mut b, 1536 + 6 * 64 + 56, 24);
        let names = b"\0defined\0weak\0local\0undefined\0";
        b[960..960 + names.len()].copy_from_slice(names);
        for (i, (name, info, section)) in [(1, 0x12, 2), (9, 0x22, 2), (14, 2, 2), (20, 0x12, 0)].into_iter().enumerate() {
            let at = 1024 + (i + 1) * 24;
            put32(&mut b, at, name);
            b[at + 4] = info;
            put16(&mut b, at + 6, section);
        }

        b[128..136].copy_from_slice(&MKP_JIT_ID_MAGIC);
        put32(&mut b, 136, MKP_JIT_ID_VERSION);
        put32(&mut b, 140, 15);
        put32(&mut b, 144, if machine == EM_X86_64 { ARCH_X86_64 } else { ARCH_AARCH64 });
        b[161..164].copy_from_slice(&[1, 0, 2]);
        put16(&mut b, 164, ENTRY_SIZE as u16);
        put16(&mut b, 166, METADATA_SIZE as u16);
        put64(&mut b, 168, 1 << 63);
        pair(&mut b, 224, 800, 3);
        pair(&mut b, 240, 804, 5);
        pair(&mut b, 256, 288, 1);
        pair(&mut b, 288, 810, 3);
        put64(&mut b, 304, 61);
        pair(&mut b, 312, 800, 3);
        let text = b"std rustc dep::marker ITEM Option";
        b[800..800 + text.len()].copy_from_slice(text);
        put32(&mut b, 352, 4);
        put32(&mut b, 480, 6);
        pair(&mut b, 360, 810, 3);
        pair(&mut b, 488, 810, 3);
        pair(&mut b, 576, 864, 6);
        put64(&mut b, 864, 42);
        // Reverse the companions to prove that the join is by address.
        put64(&mut b, 608, VA_JIT_HOST_BASE + 480);
        pair(&mut b, 624, 827, 6);
        put64(&mut b, 688, VA_JIT_HOST_BASE + 352);
        b[696] = 2;
        pair(&mut b, 704, 810, 11);
        pair(&mut b, 720, 822, 4);
        b
    }

    #[test]
    fn jit_identity_reads_both_targets_and_rejects_bad_ranges() {
        for machine in [EM_X86_64, EM_AARCH64] {
            let elf = image(machine);
            let id = extract_jit_identity(&elf).unwrap();
            assert_eq!(id.crates[0].name, "dep");
            assert_eq!(id.crates[0].source, 61);
            assert_eq!(id.crates[0].manifest, b"std");
            assert_eq!(id.entries[0].key, "dep::ITEM");
            assert_eq!(id.option_layouts, [("Option".into(), [42, 0, 0, 0, 0, 0])]);
            assert_eq!(id.vec_words, [1, 0, 2]);
            assert_eq!(id.vec_none_word, 1 << 63);
            assert_eq!(id.defined_global_symbols, BTreeSet::from(["defined".into(), "weak".into()]));
            assert!(find_section_by_name(&elf, "relax").is_none());
            for n in [0, 48, 64, 128, 1536, 1983] { assert!(extract_jit_identity(&elf[..n]).is_err()); }
            for at in [40, 128, 144, 161, 164, 256, 264, 360, 576, 584, 608, 696, 1536 + 64 + 24, 1536 + 384 + 40] {
                let mut bad = elf.clone();
                put64(&mut bad, at, u64::MAX);
                assert!(extract_jit_identity(&bad).is_err(), "offset {at}");
            }
        }
    }

    #[test]
    fn a_resident_without_a_compatibility_section_is_an_older_one() {
        let elf = image(EM_AARCH64);
        assert_eq!(CompatTuple::of_resident(&elf), Ok(None));
        let tuple = CompatTuple { pal_version: 26, handoff_version: 1, video_version: 3, hv_version: 2 };
        let section = tuple.to_section();
        assert_eq!((&section[..8], CompatTuple::from_bytes(section[8..].try_into().unwrap())), (&COMPAT_MAGIC[..], tuple));
    }

    #[test]
    fn jit_identity_refuses_a_provided_crate_without_entries() {
        let mut elf = image(EM_AARCH64);
        // The crate row names `rustc`; every entry belongs to `dep`.
        pair(&mut elf, 288, 804, 5);
        assert_eq!(extract_jit_identity(&elf).unwrap_err(),
            "no relax_api entries of provided crate rustc: the image's build dropped its table");
    }

    #[test]
    fn type_name_pairs_are_constants_only() {
        for machine in [EM_X86_64, EM_AARCH64] {
            let mut elf = image(machine);
            pair(&mut elf, 624, 0, 0);
            put64(&mut elf, 672, VA_JIT_HOST_BASE + 1160);
            // Relax: load the address from the literal after the code, which must be in the file
            put64(&mut elf, 1176, VA_JIT_HOST_BASE + 827);
            if machine == EM_X86_64 {
                elf[1160..1173].copy_from_slice(&[0x48, 0x8b, 5, 9, 0, 0, 0, 0xba, 6, 0, 0, 0, 0xc3]);
            } else {
                for (i, op) in [0x58000080, 0xd28000c1, 0xd65f03c0].into_iter().enumerate() { put32(&mut elf, 1160 + i * 4, op); }
            }
            assert_eq!(extract_jit_identity(&elf).unwrap().entries[1].key, "Option");
            elf[if machine == EM_X86_64 { 1165 } else { 1162 }] = 0x7f;
            assert!(extract_jit_identity(&elf).is_err());
            if machine == EM_X86_64 {
                elf[1160..1171].copy_from_slice(&[0xb8, 0x3b, 3, 0, 0x40, 0xba, 6, 0, 0, 0, 0xc3]);
                assert_eq!(extract_jit_identity(&elf).unwrap().entries[1].key, "Option");
                elf[1160..1169].copy_from_slice(&[0x6a, 6, 0x5a, 0xb8, 0x3b, 3, 0, 0x40, 0xc3]);
            } else {
                // mov w0, #827; mov w1, #6; movk w0, #0x4000, lsl #16; ret
                for (i, op) in [0x52800000 | (827 << 5), 0x528000c1, 0x72a80000, 0xd65f03c0].into_iter().enumerate() {
                    put32(&mut elf, 1160 + i * 4, op);
                }
                assert_eq!(extract_jit_identity(&elf).unwrap().entries[1].key, "Option");
                // adrp x0, this page; add x0, x0, #827; b to a shared length and return
                put32(&mut elf, 1160, 0x90000000);
                put32(&mut elf, 1164, 0x91000000 | (827 << 10));
                put32(&mut elf, 1168, 0x17fffffc);
                put32(&mut elf, 1152, 0x528000c1);
                put32(&mut elf, 1156, 0x14000000);
                assert!(extract_jit_identity(&elf).is_err());
                put32(&mut elf, 1156, 0xd65f03c0);
            }
            assert_eq!(extract_jit_identity(&elf).unwrap().entries[1].key, "Option");
            put32(&mut elf, 1160, 0);
            assert!(extract_jit_identity(&elf).is_err());
        }
    }

    #[test]
    fn jit_identity_checks_compressed_image_before_reading_sections() {
        let elf = image(EM_AARCH64);
        let mut hash = Sha256::new();
        hash.update(&elf);
        let mut header = [0; MKPLZ4_HEADER_LEN];
        Lz4BootHeader {
            version: MKPLZ4_VERSION, flags: MKPLZ4_FLAG_SHA256 | MKPLZ4_FLAG_BLOCK_CRC,
            uncompressed_len: elf.len() as u64, block_size: MKPLZ4_MIN_BLOCK_SIZE, block_count: 1,
            payload_sha256: hash.finalize(),
        }.write_to(&mut header);
        let len = elf.len() as u32;
        let mut packed = header.to_vec();
        packed.extend_from_slice(&encode_block_entry(len | MKPLZ4_COMP_RAW_BIT, len, crc32_ieee(&elf)));
        packed.extend_from_slice(&elf);
        assert_eq!(find_section_by_name(&packed, "mkp_jit_id"), find_section_by_name(&elf, "mkp_jit_id"));
        assert_eq!(extract_jit_identity(&packed).unwrap().entries, extract_jit_identity(&elf).unwrap().entries);
        *packed.last_mut().unwrap() ^= 1;
        assert!(extract_jit_identity(&packed).is_err());
    }
}
