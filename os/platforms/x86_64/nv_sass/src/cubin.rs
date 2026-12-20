//! A minimal ELF64 `EM_CUDA` image (CUBIN) of one kernel, for the tests' `cuModuleLoadData`
//! oracle (Slice 3B launches `CompiledSass` itself, without any ELF), and a reader for it.
//!
//! The layout repeats what the driver's own linker writes for sm_120 (dumped by
//! `examples/sm120_probe.rs`): the section order, flags, links and infos, the `.nv.info`
//! records in the driver's order, `.nv.compat`, the program headers (the header table, one
//! read/execute segment over the constant bank and the code, a read/write segment over the
//! shared section), the `STO_CUDA_ENTRY` symbol and the reserved shared-memory symbols. The
//! toolkit notes, debug frames and relocation actions are left out.

/// `e_machine` of a CUBIN.
pub const EM_CUDA: u16 = 190;

/// One section of an ELF64 image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ElfSection {
    pub name: String,
    pub sh_type: u32,
    pub flags: u64,
    pub addr: u64,
    pub offset: u64,
    pub size: u64,
    pub link: u32,
    pub info: u32,
    pub align: u64,
    pub entsize: u64,
}

/// One ELF64 symbol.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ElfSymbol {
    pub name: String,
    pub info: u8,
    pub other: u8,
    pub shndx: u16,
    pub value: u64,
    pub size: u64,
}

/// A parsed ELF64 little-endian image (header fields, sections, symbols).
#[derive(Clone, Debug)]
pub struct ElfView<'a> {
    pub bytes: &'a [u8],
    pub osabi: u8,
    pub abi_version: u8,
    pub e_type: u16,
    pub machine: u16,
    pub version: u32,
    pub flags: u32,
    pub phoff: u64,
    pub phnum: u16,
    pub sections: Vec<ElfSection>,
    pub symbols: Vec<ElfSymbol>,
}

fn rd<const N: usize>(b: &[u8], at: usize) -> Result<[u8; N], String> {
    b.get(at..).and_then(|b| b.get(..N)).and_then(|s| s.try_into().ok()).ok_or_else(|| format!("ELF read past the end at {at:#x}"))
}
pub(crate) fn u16_at(b: &[u8], at: usize) -> Result<u16, String> {
    Ok(u16::from_le_bytes(rd(b, at)?))
}
pub(crate) fn u32_at(b: &[u8], at: usize) -> Result<u32, String> {
    Ok(u32::from_le_bytes(rd(b, at)?))
}
pub(crate) fn u64_at(b: &[u8], at: usize) -> Result<u64, String> {
    Ok(u64::from_le_bytes(rd(b, at)?))
}
fn cstr(b: &[u8], at: usize) -> String {
    let s = b.get(at..).unwrap_or(&[]);
    let n = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    String::from_utf8_lossy(&s[..n]).into_owned()
}

impl<'a> ElfView<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<ElfView<'a>, String> {
        if bytes.len() < 64 || &bytes[..4] != b"\x7fELF" {
            return Err("not an ELF image".into());
        }
        if bytes[4] != 2 || bytes[5] != 1 {
            return Err("not a little-endian ELF64 image".into());
        }
        let shoff = usize::try_from(u64_at(bytes, 0x28)?).map_err(|_| "ELF section offset overflow")?;
        let shentsize = u16_at(bytes, 0x3a)? as usize;
        let shnum = u16_at(bytes, 0x3c)? as usize;
        let shstrndx = u16_at(bytes, 0x3e)? as usize;
        let table_len = shnum.checked_mul(shentsize).ok_or("ELF section table overflow")?;
        if shentsize < 64 || bytes.get(shoff..).and_then(|b| b.get(..table_len)).is_none() {
            return Err("invalid ELF section table bounds".into());
        }
        let mut raw = Vec::new();
        for i in 0..shnum {
            let at = shoff + i * shentsize;
            raw.push((
                u32_at(bytes, at)?,
                ElfSection {
                    name: String::new(),
                    sh_type: u32_at(bytes, at + 4)?,
                    flags: u64_at(bytes, at + 8)?,
                    addr: u64_at(bytes, at + 16)?,
                    offset: u64_at(bytes, at + 24)?,
                    size: u64_at(bytes, at + 32)?,
                    link: u32_at(bytes, at + 40)?,
                    info: u32_at(bytes, at + 44)?,
                    align: u64_at(bytes, at + 48)?,
                    entsize: u64_at(bytes, at + 56)?,
                },
            ));
        }
        let data = |section: &ElfSection| -> Result<&[u8], String> {
            let offset = usize::try_from(section.offset).map_err(|_| "ELF offset overflow")?;
            let size = usize::try_from(section.size).map_err(|_| "ELF size overflow")?;
            bytes.get(offset..).and_then(|b| b.get(..size)).ok_or_else(|| "ELF section exceeds image".into())
        };
        let names = data(&raw.get(shstrndx).ok_or("invalid ELF section name table")?.1)?;
        let mut sections = Vec::with_capacity(raw.len());
        for (name, mut section) in raw {
            if section.sh_type != 8 { data(&section)?; }
            section.name = cstr(names, name as usize);
            sections.push(section);
        }
        let mut symbols = Vec::new();
        if let Some(symtab) = sections.iter().find(|s| s.sh_type == 2) {
            let strs = data(sections.get(symtab.link as usize).ok_or("invalid ELF symbol name table")?)?;
            let records = data(symtab)?.chunks_exact(24);
            if !records.remainder().is_empty() { return Err("partial ELF symbol record".into()); }
            for record in records {
                symbols.push(ElfSymbol {
                    name: cstr(strs, u32_at(record, 0)? as usize),
                    info: record[4],
                    other: record[5],
                    shndx: u16_at(record, 6)?,
                    value: u64_at(record, 8)?,
                    size: u64_at(record, 16)?,
                });
            }
        }
        Ok(ElfView {
            bytes,
            osabi: bytes[7],
            abi_version: bytes[8],
            e_type: u16_at(bytes, 0x10)?,
            machine: u16_at(bytes, 0x12)?,
            version: u32_at(bytes, 0x14)?,
            flags: u32_at(bytes, 0x30)?,
            phoff: u64_at(bytes, 0x20)?,
            phnum: u16_at(bytes, 0x38)?,
            sections,
            symbols,
        })
    }

    pub fn section(&self, name: &str) -> Option<&ElfSection> {
        self.sections.iter().find(|s| s.name == name)
    }

    pub fn data(&self, s: &ElfSection) -> &'a [u8] {
        if s.sh_type == 8 {
            return &[];
        }
        usize::try_from(s.offset).ok().and_then(|at| self.bytes.get(at..))
            .and_then(|b| b.get(..usize::try_from(s.size).ok()?)).unwrap_or(&[])
    }
}

/// One `.nv.info` attribute record: format byte, attribute id, payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NvInfoAttr {
    pub format: u8,
    pub attr: u8,
    pub payload: Vec<u8>,
}

/// Splits an `.nv.info` section into its records (formats 1..3: two payload bytes, so every
/// record is 4 bytes; format 4: a u16 size, then that many bytes).
pub fn parse_nv_info(data: &[u8]) -> Result<Vec<NvInfoAttr>, String> {
    let mut out = Vec::new();
    let mut at = 0;
    while at + 2 <= data.len() {
        let (format, attr) = (data[at], data[at + 1]);
        at += 2;
        let len = match format {
            1..=3 => 2,
            4 => {
                let n = u16_at(data, at)? as usize;
                at += 2;
                n
            }
            f => return Err(format!("unknown .nv.info record format {f:#x} at {:#x}", at - 2)),
        };
        let payload = data.get(at..at + len).ok_or("truncated .nv.info record")?.to_vec();
        at += len;
        out.push(NvInfoAttr { format, attr, payload });
    }
    Ok(out)
}

// ---- emitter ------------------------------------------------------------------------------

/// `.nv.info` attribute ids (the driver's `EIATTR_*` numbering).
pub mod eiattr {
    pub const FRAME_SIZE: u8 = 0x11;
    pub const MIN_STACK_SIZE: u8 = 0x12;
    pub const KPARAM_INFO: u8 = 0x17;
    pub const CBANK_PARAM_SIZE: u8 = 0x19;
    pub const MAXREG_COUNT: u8 = 0x1b;
    pub const EXIT_INSTR_OFFSETS: u8 = 0x1c;
    pub const REGCOUNT: u8 = 0x2f;
    pub const CUDA_API_VERSION: u8 = 0x37;
    pub const PARAM_CBANK: u8 = 0x0a;
    pub const NUM_BARRIERS: u8 = 0x4c;
}

/// What a CUBIN of one kernel holds.
#[derive(Clone, Debug)]
pub struct KernelImage<'a> {
    pub name: &'a str,
    pub text: &'a [u8],
    pub reg_count: u8,
    pub param_cbank_offset: u16,
    pub param_size: u32,
    /// `(offset, size)` of each kernel parameter in the block.
    pub params: Vec<(u32, u32)>,
    pub exit_offsets: &'a [u32],
    /// Shared bytes past the reserved window.
    pub shared_bytes: u32,
    pub reserved_shared: u32,
    pub barriers: u8,
    pub abi_version: u8,
    pub elf_flags: u32,
}

/// Sections the driver writes that the minimal image may leave out.
#[derive(Clone, Debug, Default)]
pub struct CubinExtras {
    /// `.nv.callgraph` (no calls).
    pub callgraph: bool,
    /// `.nv.rel.action` (the driver's one default action record).
    pub rel_action: bool,
    /// Replaces our `.note.nv.tkinfo` (the probe's variants).
    pub tkinfo: Option<Vec<u8>>,
}

/// One `.note.nv.tkinfo` record (owner "NVIDIA Corp", type 2000): the tool that wrote the
/// image. Its descriptor is a version (2), a reserved word, the string offsets of the object
/// name, the tool name, the tool version, the build and the options, then those strings.
pub fn tkinfo_note(object: &str, tool: &str, version: &str, build: &str, options: &str) -> Vec<u8> {
    let mut strings = Vec::new();
    let mut offs = Vec::new();
    for s in [object, tool, version, build, options] {
        offs.push(strings.len() as u32);
        strings.extend(s.as_bytes());
        strings.push(0);
    }
    let mut desc = Vec::new();
    desc.extend(2u32.to_le_bytes());
    desc.extend(0u32.to_le_bytes());
    for o in &offs[1..] {
        desc.extend(o.to_le_bytes());
    }
    desc.extend(&strings);
    while desc.len() % 4 != 0 {
        desc.push(0);
    }
    let mut n = Vec::new();
    n.extend(12u32.to_le_bytes());
    n.extend((desc.len() as u32).to_le_bytes());
    n.extend(2000u32.to_le_bytes());
    n.extend(b"NVIDIA Corp\0");
    n.extend(desc);
    n
}

/// The CUDA API version the image declares (`.note.nv.cuinfo`, `EIATTR_CUDA_API_VERSION`).
pub const CUDA_API_VERSION: u32 = 0x85;

/// The `.note.nv.cuinfo` note the driver requires (without it `cuModuleLoadData` answers
/// `CUDA_ERROR_INVALID_IMAGE`; probe pass 2): owner "NVIDIA Corp", type 1000, and a descriptor
/// of the note version (2), the SM number and the CUDA API version.
pub fn cuinfo_note(sm: u16) -> Vec<u8> {
    let mut n = Vec::with_capacity(32);
    n.extend(12u32.to_le_bytes());
    n.extend(8u32.to_le_bytes());
    n.extend(1000u32.to_le_bytes());
    n.extend(b"NVIDIA Corp\0");
    n.extend(2u16.to_le_bytes());
    n.extend(sm.to_le_bytes());
    n.extend(CUDA_API_VERSION.to_le_bytes());
    n
}

struct Sec {
    name: String,
    sh_type: u32,
    flags: u64,
    link: u32,
    info: u32,
    align: u64,
    entsize: u64,
    data: Vec<u8>,
    /// NOBITS size.
    nobits: u64,
}

fn rec4(out: &mut Vec<u8>, attr: u8, payload: &[u8]) {
    out.extend([4, attr]);
    out.extend((payload.len() as u16).to_le_bytes());
    out.extend(payload);
}
fn rec3(out: &mut Vec<u8>, attr: u8, v: u16) {
    out.extend([3, attr]);
    out.extend(v.to_le_bytes());
}
fn rec2(out: &mut Vec<u8>, attr: u8, v: u8) {
    out.extend([2, attr, v, 0]);
}

/// The `.nv.compat` records of an sm_120 image (as the driver writes them).
pub const NV_COMPAT: [u8; 32] = [
    0x02, 0x09, 0x00, 0x00, 0x02, 0x02, 0x01, 0x00, 0x03, 0x0d, 0x01, 0x01, 0x03, 0x07, 0x01, 0x01, 0x02, 0x03, 0x00, 0x00, 0x04, 0x0b, 0x08, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

/// Builds the image.
pub fn emit_cubin(k: &KernelImage, extras: CubinExtras) -> Vec<u8> {
    let shared = k.shared_bytes > 0;
    // section indices
    let mut secs: Vec<Sec> = Vec::new();
    let mk = |name: &str, sh_type: u32, flags: u64, align: u64| Sec { name: name.into(), sh_type, flags, link: 0, info: 0, align, entsize: 0, data: Vec::new(), nobits: 0 };
    secs.push(mk("", 0, 0, 0));
    let i_shstr = secs.len();
    secs.push(mk(".shstrtab", 3, 0, 1));
    let i_str = secs.len();
    secs.push(mk(".strtab", 3, 0, 1));
    let i_sym = secs.len();
    secs.push(mk(".symtab", 2, 0, 8));
    // The driver refuses an image without both notes (probe pass 2: CUDA_ERROR_INVALID_IMAGE);
    // it requires a tool record but not its strings, so ours names this compiler.
    let i_tk = secs.len();
    let mut tk = mk(".note.nv.tkinfo", 7, 0x200_0000, 4);
    tk.data = extras.tkinfo.clone().unwrap_or_else(|| {
        tkinfo_note(k.name, "makepad-os-nv-sass", concat!("makepad-os-nv-sass ", env!("CARGO_PKG_VERSION")), "", "")
    });
    secs.push(tk);
    let i_cu = secs.len();
    let mut cu = mk(".note.nv.cuinfo", 7, 0x100_0040, 4);
    cu.data = cuinfo_note(((k.elf_flags >> 8) & 0xff) as u16);
    secs.push(cu);
    let i_info = secs.len();
    secs.push(mk(".nv.info", 0x7000_0000, 0, 4));
    let i_compat = secs.len();
    secs.push(mk(".nv.compat", 0x7000_0086, 0, 4));
    let i_kinfo = secs.len();
    secs.push(mk(&format!(".nv.info.{}", k.name), 0x7000_0000, 0x40, 4));
    let i_cg = if extras.callgraph {
        secs.push(mk(".nv.callgraph", 0x7000_0001, 0, 4));
        Some(secs.len() - 1)
    } else {
        None
    };
    let i_rel = if extras.rel_action {
        let mut r = mk(".nv.rel.action", 0x7000_000b, 0, 8);
        r.data = vec![0x73, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x11, 0x25, 0, 0x05, 0x36];
        r.entsize = 8;
        secs.push(r);
        Some(secs.len() - 1)
    } else {
        None
    };
    let i_const = secs.len();
    secs.push(mk(&format!(".nv.constant0.{}", k.name), 1, 0x42, 4));
    let i_text = secs.len();
    secs.push(mk(&format!(".text.{}", k.name), 1, 6, 128));
    let i_shared = if shared {
        secs.push(mk(&format!(".nv.shared.{}", k.name), 8, 0x43, 16));
        Some(secs.len() - 1)
    } else {
        None
    };

    // symbols: null, section symbols, then the globals
    let mut strtab = vec![0u8];
    let mut add_str = |s: &str| -> u32 {
        let at = strtab.len() as u32;
        strtab.extend(s.as_bytes());
        strtab.push(0);
        at
    };
    struct Sym {
        name: u32,
        info: u8,
        other: u8,
        shndx: u16,
        value: u64,
        size: u64,
    }
    let mut syms = vec![Sym { name: 0, info: 0, other: 0, shndx: 0, value: 0, size: 0 }];
    let sec_sym = |syms: &mut Vec<Sym>, name: u32, idx: usize| {
        syms.push(Sym { name, info: 3, other: 0, shndx: idx as u16, value: 0, size: 0 });
        syms.len() - 1
    };
    for j in [i_tk, i_cu] {
        let n = add_str(&secs[j].name.clone());
        sec_sym(&mut syms, n, j);
    }
    let n = add_str(&secs[i_text].name.clone());
    sec_sym(&mut syms, n, i_text);
    if let Some(i) = i_shared {
        let n = add_str(&secs[i].name.clone());
        sec_sym(&mut syms, n, i);
    }
    let n = add_str(&secs[i_const].name.clone());
    let sym_const = sec_sym(&mut syms, n, i_const);
    if let Some(i) = i_cg {
        let n = add_str(".nv.callgraph");
        sec_sym(&mut syms, n, i);
    }
    if let Some(i) = i_rel {
        let n = add_str(".nv.rel.action");
        sec_sym(&mut syms, n, i);
    }
    let first_global = syms.len();
    let n = add_str(k.name);
    syms.push(Sym { name: n, info: 0x12, other: 0x10, shndx: i_text as u16, value: 0, size: k.text.len() as u64 });
    let sym_kernel = syms.len() - 1;
    let n = add_str(".nv.reservedSmem.offset0");
    syms.push(Sym { name: n, info: 0x11, other: 0, shndx: 0, value: 0x40, size: 4 });
    if shared {
        let n = add_str(".nv.reservedSmem.cap");
        syms.push(Sym { name: n, info: 0x11, other: 0, shndx: 0, value: k.reserved_shared as u64, size: 4 });
    }

    // .nv.info (per-function resource records)
    let ks = (sym_kernel as u32).to_le_bytes();
    let pair = |v: u32| [ks.as_slice(), &v.to_le_bytes()].concat();
    let info = &mut secs[i_info].data;
    rec4(info, eiattr::FRAME_SIZE, &pair(0));
    rec4(info, eiattr::REGCOUNT, &pair(k.reg_count as u32));
    rec4(info, eiattr::MIN_STACK_SIZE, &pair(0));
    secs[i_info].link = i_sym as u32;
    secs[i_compat].data = NV_COMPAT.to_vec();

    // .nv.info.<kernel>, in the driver's order
    let mut ki = Vec::new();
    rec3(&mut ki, 0x6b, 1);
    rec4(&mut ki, 0x36, &[0, 0, 0, 0]);
    if k.param_size > 0 {
        let mut pc = (sym_const as u32).to_le_bytes().to_vec();
        pc.extend(k.param_cbank_offset.to_le_bytes());
        pc.extend((k.param_size as u16).to_le_bytes());
        rec4(&mut ki, eiattr::PARAM_CBANK, &pc);
        rec3(&mut ki, eiattr::CBANK_PARAM_SIZE, k.param_size as u16);
    }
    let exits: Vec<u8> = k.exit_offsets.iter().flat_map(|o| o.to_le_bytes()).collect();
    rec4(&mut ki, eiattr::EXIT_INSTR_OFFSETS, &exits);
    rec2(&mut ki, 0x4a, 0);
    ki.extend([3, 0x5f, 1, 1]);
    if k.barriers > 0 {
        rec2(&mut ki, eiattr::NUM_BARRIERS, k.barriers);
    }
    rec3(&mut ki, eiattr::MAXREG_COUNT, 0xff);
    rec3(&mut ki, 0x50, 0);
    for (ordinal, &(offset, size)) in k.params.iter().enumerate() {
        let mut p = 0u32.to_le_bytes().to_vec();
        p.extend((ordinal as u16).to_le_bytes());
        p.extend((offset as u16).to_le_bytes());
        p.extend((size << 18 | 0x1f << 12).to_le_bytes());
        rec4(&mut ki, eiattr::KPARAM_INFO, &p);
    }
    rec4(&mut ki, eiattr::CUDA_API_VERSION, &CUDA_API_VERSION.to_le_bytes());
    rec4(&mut ki, 0x66, &3u32.to_le_bytes());
    secs[i_kinfo].data = ki;
    secs[i_kinfo].link = i_sym as u32;
    secs[i_kinfo].info = i_text as u32;
    if let Some(i) = i_cg {
        let mut cg = Vec::new();
        for v in [0xffff_ffffu32, 0xffff_fffe, 0xffff_fffd, 0xffff_fffc] {
            cg.extend(0u32.to_le_bytes());
            cg.extend(v.to_le_bytes());
        }
        secs[i].data = cg;
        secs[i].link = i_sym as u32;
        secs[i].entsize = 8;
    }
    secs[i_cu].link = i_tk as u32;
    secs[i_cu].info = sym_kernel as u32;
    secs[i_const].data = vec![0; (k.param_cbank_offset as u32 + k.param_size) as usize];
    secs[i_const].info = i_text as u32;
    secs[i_text].data = k.text.to_vec();
    secs[i_text].link = i_sym as u32;
    secs[i_text].info = sym_kernel as u32;
    if let Some(i) = i_shared {
        secs[i].nobits = (k.reserved_shared + k.shared_bytes) as u64;
        secs[i].info = i_text as u32;
    }

    let mut symtab = Vec::new();
    for s in &syms {
        symtab.extend(s.name.to_le_bytes());
        symtab.extend([s.info, s.other]);
        symtab.extend(s.shndx.to_le_bytes());
        symtab.extend(s.value.to_le_bytes());
        symtab.extend(s.size.to_le_bytes());
    }
    secs[i_sym].data = symtab;
    secs[i_sym].link = i_str as u32;
    secs[i_sym].info = first_global as u32;
    secs[i_sym].entsize = 24;
    secs[i_str].data = strtab;
    let mut shstr = vec![0u8];
    let mut name_at = Vec::new();
    for s in &secs {
        if s.name.is_empty() {
            name_at.push(0u32);
        } else {
            name_at.push(shstr.len() as u32);
            shstr.extend(s.name.as_bytes());
            shstr.push(0);
        }
    }
    secs[i_shstr].data = shstr;

    // file layout: header, sections in order, section headers, program headers
    let mut out = vec![0u8; 64];
    let mut offsets = vec![0u64; secs.len()];
    for (i, s) in secs.iter().enumerate().skip(1) {
        let align = s.align.max(1) as usize;
        while out.len() % align != 0 {
            out.push(0);
        }
        offsets[i] = out.len() as u64;
        out.extend(&s.data);
    }
    while out.len() % 64 != 0 {
        out.push(0);
    }
    let shoff = out.len() as u64;
    for (i, s) in secs.iter().enumerate() {
        out.extend(name_at[i].to_le_bytes());
        out.extend(s.sh_type.to_le_bytes());
        out.extend(s.flags.to_le_bytes());
        out.extend(0u64.to_le_bytes());
        out.extend(offsets[i].to_le_bytes());
        out.extend((if s.sh_type == 8 { s.nobits } else { s.data.len() as u64 }).to_le_bytes());
        out.extend(s.link.to_le_bytes());
        out.extend(s.info.to_le_bytes());
        out.extend(s.align.to_le_bytes());
        out.extend(s.entsize.to_le_bytes());
    }
    let phoff = out.len() as u64;
    let phnum: u16 = if shared { 4 } else { 3 };
    let ph_size = phnum as u64 * 56;
    let text_end = offsets[i_text] + k.text.len() as u64;
    let phdr = |out: &mut Vec<u8>, p_type: u32, flags: u32, off: u64, filesz: u64, memsz: u64| {
        out.extend(p_type.to_le_bytes());
        out.extend(flags.to_le_bytes());
        out.extend(off.to_le_bytes());
        out.extend(0u64.to_le_bytes());
        out.extend(0u64.to_le_bytes());
        out.extend(filesz.to_le_bytes());
        out.extend(memsz.to_le_bytes());
        out.extend(8u64.to_le_bytes());
    };
    phdr(&mut out, 6, 5, phoff, ph_size, ph_size);
    let seg = text_end - offsets[i_const];
    phdr(&mut out, 1, 5, offsets[i_const], seg, seg);
    if let Some(i) = i_shared {
        phdr(&mut out, 1, 6, offsets[i], 0, secs[i].nobits);
    }
    phdr(&mut out, 1, 5, phoff, ph_size, ph_size);

    let mut h = Vec::with_capacity(64);
    h.extend(b"\x7fELF");
    h.extend([2, 1, 1, 0x41, k.abi_version, 0, 0, 0, 0, 0, 0, 0]);
    h.extend(2u16.to_le_bytes());
    h.extend(EM_CUDA.to_le_bytes());
    h.extend(1u32.to_le_bytes());
    h.extend(0u64.to_le_bytes());
    h.extend(phoff.to_le_bytes());
    h.extend(shoff.to_le_bytes());
    h.extend(k.elf_flags.to_le_bytes());
    h.extend(64u16.to_le_bytes());
    h.extend(56u16.to_le_bytes());
    h.extend(phnum.to_le_bytes());
    h.extend(64u16.to_le_bytes());
    h.extend((secs.len() as u16).to_le_bytes());
    h.extend((i_shstr as u16).to_le_bytes());
    out[..64].copy_from_slice(&h);
    out
}

/// The `.text` bytes of a CUBIN's kernel and their file offset.
pub fn text_of<'a>(cubin: &'a [u8], kernel: &str) -> Result<(usize, &'a [u8]), String> {
    let elf = ElfView::parse(cubin)?;
    let s = elf.section(&format!(".text.{kernel}")).ok_or("no kernel text section")?;
    Ok((s.offset as usize, elf.data(s)))
}
