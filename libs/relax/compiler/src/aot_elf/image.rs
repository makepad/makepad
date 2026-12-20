//! A position-independent Linux ELF64 executable (`ET_DYN`). All addresses supplied by
//! the linker are offsets from the load base. Segments follow each other in the file
//! without padding: each one's address is on a fresh page at its file offset within that
//! page, so a page of the file can be mapped twice but no address is writable and executable.
#![forbid(unsafe_code)]

use relax_base::sha256::sha256;

pub(super) const EHDR: usize = 64;
pub(super) const PHDR: usize = 56;
pub(super) const SYM: usize = 24;
pub(super) const RELA: usize = 24;
pub(super) const BUILD_ID: usize = 32;
/// The smallest page a supported kernel maps, so the largest alignment a load base keeps.
pub(super) const MIN_PAGE: usize = 4096;
const LIBC: &str = "libc.so.6";

pub(super) const PT_LOAD: u32 = 1;
pub(super) const PT_DYNAMIC: u32 = 2;
pub(super) const PT_INTERP: u32 = 3;
pub(super) const PT_NOTE: u32 = 4;
pub(super) const PT_PHDR: u32 = 6;
pub(super) const PT_GNU_STACK: u32 = 0x6474_e551;
pub(super) const PT_GNU_RELRO: u32 = 0x6474_e552;
pub(super) const PF_X: u32 = 1;
pub(super) const PF_W: u32 = 2;
pub(super) const PF_R: u32 = 4;

pub(super) const DT_NEEDED: u64 = 1;
pub(super) const DT_HASH: u64 = 4;
pub(super) const DT_STRTAB: u64 = 5;
pub(super) const DT_SYMTAB: u64 = 6;
pub(super) const DT_RELA: u64 = 7;
pub(super) const DT_RELASZ: u64 = 8;
pub(super) const DT_RELAENT: u64 = 9;
pub(super) const DT_STRSZ: u64 = 10;
pub(super) const DT_SYMENT: u64 = 11;
pub(super) const DT_DEBUG: u64 = 21;
pub(super) const DT_FLAGS: u64 = 30;
pub(super) const DT_VERSYM: u64 = 0x6fff_fff0;
pub(super) const DT_RELACOUNT: u64 = 0x6fff_fff9;
pub(super) const DT_FLAGS_1: u64 = 0x6fff_fffb;
pub(super) const DT_VERNEED: u64 = 0x6fff_fffe;
pub(super) const DT_VERNEEDNUM: u64 = 0x6fff_ffff;
pub(super) const DF_BIND_NOW: u64 = 8;
pub(super) const DF_1_NOW: u64 = 1;
pub(super) const DF_1_PIE: u64 = 0x0800_0000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ElfArch { X86_64, Aarch64 }

impl ElfArch {
    pub(super) fn machine(self) -> u16 {
        match self { Self::X86_64 => 62, Self::Aarch64 => 183 }
    }

    /// AArch64 kernels use pages of 4, 16 or 64 KiB.
    pub(super) fn page(self) -> usize {
        match self { Self::X86_64 => 0x1000, Self::Aarch64 => 0x10000 }
    }

    pub(super) fn interpreter(self) -> &'static str {
        match self { Self::X86_64 => "/lib64/ld-linux-x86-64.so.2", Self::Aarch64 => "/lib/ld-linux-aarch64.so.1" }
    }

    /// `R_*_RELATIVE` and `R_*_GLOB_DAT`.
    pub(super) fn relocations(self) -> (u32, u32) {
        match self { Self::X86_64 => (8, 6), Self::Aarch64 => (1027, 1025) }
    }

    fn code_align(self) -> usize {
        match self { Self::X86_64 => 1, Self::Aarch64 => 4 }
    }

    fn stub(self) -> usize {
        match self { Self::X86_64 => 6, Self::Aarch64 => 12 }
    }
}

/// A dynamic symbol of libc. An object is only reached through its GOT slot;
/// a function also gets a stub, which is its address in this image.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Import {
    pub name: String,
    pub object: bool,
    /// The version to bind. A symbol without one binds to the first version libc gave it.
    pub version: Option<&'static str>,
}

/// Bytes with the alignment their start needs.
#[derive(Default)]
pub struct Section {
    pub bytes: Vec<u8>,
    pub align: usize,
}

impl Section {
    /// Appends `bytes` and returns their offset in the section.
    pub fn push(&mut self, bytes: &[u8], align: usize) -> usize {
        let at = self.bytes.len().next_multiple_of(align);
        self.align = self.align.max(align);
        self.bytes.resize(at, 0);
        self.bytes.extend_from_slice(bytes);
        at
    }
}

#[derive(Default)]
pub struct Contents {
    pub rodata: Section,
    pub text: Section,
    /// Constants holding pointers, read-only once the loader has relocated them.
    pub relro: Section,
    pub data: Section,
    pub bss_len: usize,
    pub bss_align: usize,
}

/// A part of the image: `addr` is congruent to `offset` modulo the page size.
#[derive(Clone, Copy, Default)]
struct Part { offset: usize, addr: usize, len: usize }

impl Part {
    fn end(self) -> usize { self.addr + self.len }
}

/// Assigns file offsets and addresses in ascending order.
struct Cursor { offset: usize, addr: usize, page: usize }

impl Cursor {
    fn place(&mut self, len: usize, align: usize) -> Part {
        let align = align.max(1);
        let pad = self.offset.next_multiple_of(align) - self.offset;
        let part = Part { offset: self.offset + pad, addr: self.addr + pad, len };
        self.offset = part.offset + len;
        self.addr = part.addr + len;
        part
    }

    /// Continues on the next page, keeping the offset within a page.
    fn segment(&mut self) {
        self.addr = self.addr.next_multiple_of(self.page) + self.offset % self.page;
    }
}

pub struct Layout {
    arch: ElfArch,
    imports: Vec<Import>,
    relatives: usize,
    phnum: usize,
    note: Part,
    dynsym: Part,
    rela: Part,
    hash: Part,
    verneed: Part,
    versym: Part,
    interp: Part,
    dynstr: Part,
    rodata: Part,
    text: Part,
    stubs: Part,
    relro: Part,
    dynamic: Part,
    got: Part,
    data: Part,
    bss: Part,
    tables: Tables,
}

/// The tables that name the imports. They hold no addresses.
#[derive(Default)]
struct Tables {
    dynsym: Vec<u8>,
    dynstr: Vec<u8>,
    hash: Vec<u8>,
    versym: Vec<u8>,
    verneed: Vec<u8>,
}

impl Tables {
    fn new(imports: &[Import]) -> Result<Self, String> {
        let mut t = Tables { dynsym: vec![0; SYM], dynstr: vec![0], versym: vec![0; 2], ..Default::default() };
        t.string(LIBC);
        let mut versions: Vec<&str> = Vec::new();
        for (i, import) in imports.iter().enumerate() {
            let name = import.name.as_str();
            if name.is_empty() || name.contains('\0') { return Err(format!("invalid libc import {name:?}")); }
            if imports[..i].iter().any(|other| other.name == name) { return Err(format!("duplicate libc import {name}")); }
            let name = t.string(name);
            // STB_GLOBAL, STT_OBJECT or STT_FUNC, SHN_UNDEF.
            put32(&mut t.dynsym, &[name, 0x10 | if import.object { 1 } else { 2 }]);
            put64(&mut t.dynsym, &[0, 0]);
            // Indices 0 and 1 are reserved (local, unversioned).
            let version = import.version.map_or(1, |v| 2 + versions.iter().position(|&o| o == v).unwrap_or_else(|| {
                versions.push(v);
                versions.len() - 1
            }));
            t.versym.extend_from_slice(&(version as u16).to_le_bytes());
        }
        // One bucket and an empty chain: this image defines no symbol another object could find.
        // The chain count is the only place that gives the number of symbols.
        let count = imports.len() as u32 + 1;
        put32(&mut t.hash, &[1, count, 0]);
        t.hash.resize(t.hash.len() + count as usize * 4, 0);
        if versions.is_empty() {
            t.versym.clear();
            return Ok(t);
        }
        // Verneed { version 1, count, file, aux, next }, then a Vernaux for each version.
        put32(&mut t.verneed, &[1 | (versions.len() as u32) << 16, 1, 16, 0]);
        for (i, version) in versions.iter().enumerate() {
            let name = t.string(version);
            let next = if i + 1 == versions.len() { 0 } else { 16 };
            put32(&mut t.verneed, &[elf_hash(version), (i as u32 + 2) << 16, name, next]);
        }
        Ok(t)
    }

    fn string(&mut self, s: &str) -> u32 {
        let at = self.dynstr.len() as u32;
        self.dynstr.extend_from_slice(s.as_bytes());
        self.dynstr.push(0);
        at
    }
}

impl Layout {
    /// `relatives` is the number of pointers in `relro` and `data`.
    pub fn new(arch: ElfArch, contents: &Contents, imports: &[Import], relatives: usize) -> Result<Self, String> {
        let Contents { rodata, text, relro, data, .. } = contents;
        if text.bytes.is_empty() { return Err("empty ELF text".into()); }
        for align in [rodata.align, text.align, relro.align, data.align, contents.bss_align] {
            if align != 0 && (!align.is_power_of_two() || align > MIN_PAGE) {
                return Err(format!("unsupported ELF section alignment {align}"));
            }
        }
        // Keeps the arithmetic below within usize; the final check is on the whole image.
        for len in [rodata.bytes.len(), text.bytes.len(), relro.bytes.len(), data.bytes.len(), contents.bss_len,
            imports.len().saturating_mul(64), relatives.saturating_mul(RELA)] {
            if len > i32::MAX as usize { return Err("ELF section exceeds 2 GiB".into()); }
        }
        let tables = Tables::new(imports)?;
        let writable = !data.bytes.is_empty() || contents.bss_len != 0;
        let phnum = 9 + usize::from(writable);
        let mut at = Cursor { offset: EHDR + phnum * PHDR, addr: EHDR + phnum * PHDR, page: arch.page() };
        let note = at.place(16 + BUILD_ID, 4);
        let dynsym = at.place(tables.dynsym.len(), 8);
        let rela = at.place((relatives + imports.len()) * RELA, 8);
        let hash = at.place(tables.hash.len(), 4);
        let verneed = at.place(tables.verneed.len(), 4);
        let versym = at.place(tables.versym.len(), 2);
        let interp = at.place(arch.interpreter().len() + 1, 1);
        let dynstr = at.place(tables.dynstr.len(), 1);
        let rodata = at.place(rodata.bytes.len(), rodata.align);

        // Align the offset before choosing the address, which has to agree with it.
        at.place(0, text.align.max(arch.code_align()));
        at.segment();
        let text = at.place(text.bytes.len(), text.align);
        let functions = imports.iter().filter(|i| !i.object).count();
        let stubs = at.place(functions * arch.stub(), arch.code_align());

        at.place(0, relro.align.max(8));
        at.segment();
        let relro = at.place(relro.bytes.len(), relro.align.max(8));
        let mut layout = Layout {
            arch, imports: imports.to_vec(), relatives, phnum, note, dynsym, rela, hash, verneed, versym, interp, dynstr,
            rodata, text, stubs, relro, dynamic: Part::default(), got: Part::default(), data: Part::default(),
            bss: Part::default(), tables,
        };
        layout.dynamic = at.place(layout.dynamic().len() * 16, 8);
        layout.got = at.place(imports.len() * 8, 8);

        at.place(0, data.align);
        at.segment();
        layout.data = at.place(data.bytes.len(), data.align);
        // Zero-fill has addresses but no bytes in the file.
        let bss = at.addr.next_multiple_of(contents.bss_align.max(1));
        layout.bss = Part { offset: at.offset, addr: bss, len: contents.bss_len };
        if layout.bss.end() > i32::MAX as usize { return Err("ELF image exceeds 2 GiB".into()); }
        Ok(layout)
    }

    pub fn rodata(&self) -> usize { self.rodata.addr }
    pub fn text(&self) -> usize { self.text.addr }
    pub fn relro(&self) -> usize { self.relro.addr }
    pub fn data(&self) -> usize { self.data.addr }
    pub fn bss(&self) -> usize { self.bss.addr }

    /// The address of import `index` as a function.
    pub fn stub(&self, index: usize) -> Option<usize> {
        if self.imports.get(index)?.object { return None; }
        let before = self.imports[..index].iter().filter(|i| !i.object).count();
        Some(self.stubs.addr + before * self.arch.stub())
    }

    /// The slot holding the address of import `index` once the loader has bound it.
    pub fn got(&self, index: usize) -> usize {
        self.got.addr + index * 8
    }

    fn dynamic(&self) -> Vec<(u64, usize)> {
        let mut tags = vec![
            (DT_NEEDED, 1), // the first string
            (DT_HASH, self.hash.addr),
            (DT_STRTAB, self.dynstr.addr),
            (DT_SYMTAB, self.dynsym.addr),
            (DT_STRSZ, self.dynstr.len),
            (DT_SYMENT, SYM),
            (DT_DEBUG, 0),
        ];
        if self.rela.len != 0 {
            tags.extend([(DT_RELA, self.rela.addr), (DT_RELASZ, self.rela.len), (DT_RELAENT, RELA)]);
        }
        if self.relatives != 0 { tags.push((DT_RELACOUNT, self.relatives)); }
        if self.verneed.len != 0 {
            tags.extend([(DT_VERSYM, self.versym.addr), (DT_VERNEED, self.verneed.addr), (DT_VERNEEDNUM, 1)]);
        }
        tags.extend([(DT_FLAGS, DF_BIND_NOW as usize), (DT_FLAGS_1, (DF_1_NOW | DF_1_PIE) as usize), (0, 0)]);
        tags
    }

    /// `entry` is an address in the text. Each relative is the address of an 8-byte pointer
    /// in `relro` or `data` and the address it holds.
    pub fn emit(&self, contents: &Contents, entry: usize, relatives: &[(usize, usize)]) -> Result<Vec<u8>, String> {
        let Contents { rodata, text, relro, data, .. } = contents;
        let sections = [(self.rodata, rodata), (self.text, text), (self.relro, relro), (self.data, data)];
        if sections.iter().any(|(part, s)| part.len != s.bytes.len()) || self.bss.len != contents.bss_len ||
            self.relatives != relatives.len() {
            return Err("ELF layout does not match input".into());
        }
        if entry < self.text.addr || entry >= self.text.end() || entry % self.arch.code_align() != 0 {
            return Err(format!("invalid ELF entry point {entry:#x}"));
        }
        let mut out = vec![0; self.data.offset + self.data.len];
        let mut write = |part: Part, bytes: &[u8]| out[part.offset..part.offset + part.len].copy_from_slice(bytes);
        for (part, section) in sections { write(part, &section.bytes); }
        let t = &self.tables;
        for (part, bytes) in [(self.dynsym, &t.dynsym), (self.dynstr, &t.dynstr), (self.hash, &t.hash),
            (self.versym, &t.versym), (self.verneed, &t.verneed), (self.rela, &self.relocations(relatives)?),
            (self.stubs, &self.stub_code()?)] {
            write(part, bytes);
        }
        let mut dynamic = Vec::new();
        for (tag, value) in self.dynamic() { put64(&mut dynamic, &[tag, value as u64]); }
        write(self.dynamic, &dynamic);
        let mut interp = self.arch.interpreter().as_bytes().to_vec();
        interp.push(0);
        write(self.interp, &interp);
        let mut note = Vec::new();
        put32(&mut note, &[4, BUILD_ID as u32, 3, u32::from_le_bytes(*b"GNU\0")]); // NT_GNU_BUILD_ID
        let id = self.note.offset + note.len();
        out[self.note.offset..id].copy_from_slice(&note);
        let headers = self.headers(entry);
        out[..headers.len()].copy_from_slice(&headers);
        // The build ID is the hash of the finished image while the ID itself is zero.
        let digest = sha256(&out);
        out[id..id + BUILD_ID].copy_from_slice(&digest);
        Ok(out)
    }

    fn headers(&self, entry: usize) -> Vec<u8> {
        let mut out = b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0".to_vec();
        put32(&mut out, &[3 | u32::from(self.arch.machine()) << 16, 1]); // ET_DYN
        put64(&mut out, &[entry as u64, EHDR as u64, 0]);
        // No flags and no section headers.
        put32(&mut out, &[0, EHDR as u32 | (PHDR as u32) << 16, self.phnum as u32, 0]);
        let page = self.arch.page();
        let mut segment = |kind: u32, flags: u32, part: Part, memory: usize, align: usize| {
            put32(&mut out, &[kind, flags]);
            let Part { offset, addr, len } = part;
            put64(&mut out, &[offset, addr, addr, len, memory, align].map(|v| v as u64));
        };
        let whole = |kind, part: Part, align| (kind, PF_R, part, part.len, align);
        let span = |first: Part, last: Part| Part { len: last.end() - first.addr, ..first };
        let headers = Part { offset: EHDR, addr: EHDR, len: self.phnum * PHDR };
        let readable = Part { offset: 0, addr: 0, len: self.rodata.end() };
        let code = span(self.text, self.stubs);
        let relro = span(self.relro, self.got);
        // The loader protects whole pages only, so this segment owns its last page. The
        // padding ends with the smallest page, so every page before the next segment has file
        // bytes. Where pages are larger the loader rounds the end down, leaving the last writable.
        let protected = relro.end().next_multiple_of(MIN_PAGE) - relro.addr;
        for (kind, flags, part, memory, align) in [
            whole(PT_PHDR, headers, 8),
            whole(PT_INTERP, self.interp, 1),
            whole(PT_LOAD, readable, page),
            (PT_LOAD, PF_R | PF_X, code, code.len, page),
            (PT_LOAD, PF_R | PF_W, relro, protected, page),
        ] { segment(kind, flags, part, memory, align); }
        if self.data.len != 0 || self.bss.len != 0 {
            segment(PT_LOAD, PF_R | PF_W, self.data, self.bss.end() - self.data.addr, page);
        }
        segment(PT_DYNAMIC, PF_R | PF_W, self.dynamic, self.dynamic.len, 8);
        segment(PT_NOTE, PF_R, self.note, self.note.len, 4);
        segment(PT_GNU_RELRO, PF_R, relro, protected, 1);
        segment(PT_GNU_STACK, PF_R | PF_W, Part::default(), 0, 16);
        out
    }

    fn relocations(&self, relatives: &[(usize, usize)]) -> Result<Vec<u8>, String> {
        let mut sorted = relatives.to_vec();
        sorted.sort_unstable();
        let mut last = 0;
        for &(site, target) in &sorted {
            let inside = |part: Part| site >= part.addr && site.checked_add(8).is_some_and(|end| end <= part.end());
            if site % 8 != 0 || site < last || target > self.bss.end() || !(inside(self.relro) || inside(self.data)) {
                return Err(format!("invalid ELF pointer at {site:#x} to {target:#x}"));
            }
            last = site + 8;
        }
        let (relative, glob_dat) = self.arch.relocations();
        let mut out = Vec::new();
        for (site, target) in sorted { put64(&mut out, &[site as u64, relative.into(), target as u64]); }
        for i in 0..self.imports.len() {
            put64(&mut out, &[self.got(i) as u64, (i as u64 + 1) << 32 | u64::from(glob_dat), 0]);
        }
        Ok(out)
    }

    fn stub_code(&self) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        for i in 0..self.imports.len() {
            let Some(at) = self.stub(i) else { continue };
            let slot = self.got(i);
            match self.arch {
                ElfArch::X86_64 => {
                    // jmp qword ptr [rip + slot]
                    out.extend_from_slice(&[0xff, 0x25]);
                    let delta = i32::try_from(slot as i64 - (at as i64 + 6)).map_err(|_| "ELF import stub out of range")?;
                    out.extend_from_slice(&delta.to_le_bytes());
                }
                ElfArch::Aarch64 => {
                    // adrp x16, slot; ldr x16, [x16, :lo12:slot]; br x16. The image is below
                    // 2 GiB and the GOT follows the text, so the page delta fits.
                    let delta = ((slot >> 12) - (at >> 12)) as u32;
                    put32(&mut out, &[0x90000010 | (delta & 3) << 29 | (delta >> 2) << 5,
                        0xf9400210 | (slot as u32 & 4095) << 7, 0xd61f0200]);
                }
            }
        }
        Ok(out)
    }
}

pub(super) fn elf_hash(name: &str) -> u32 {
    name.bytes().fold(0u32, |h, b| {
        let h = (h << 4).wrapping_add(b.into());
        let high = h & 0xf000_0000;
        (h ^ high >> 24) & !high
    })
}

fn put32(out: &mut Vec<u8>, values: &[u32]) {
    for v in values { out.extend_from_slice(&v.to_le_bytes()); }
}

fn put64(out: &mut Vec<u8>, values: &[u64]) {
    for v in values { out.extend_from_slice(&v.to_le_bytes()); }
}
