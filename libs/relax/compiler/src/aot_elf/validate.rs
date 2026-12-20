//! Checks a linked image the way the kernel and the dynamic loader read it: from the
//! program headers and the dynamic table only, sharing no state with the writer.
#![forbid(unsafe_code)]

use super::image::*;
use relax_base::sha256::sha256;
use std::collections::BTreeMap;
use std::ops::Range;

/// What a valid image contains.
#[derive(Debug)]
pub struct Summary {
    pub arch: ElfArch,
    pub relatives: usize,
    /// The dynamic symbols in table order, each with the version it binds.
    pub imports: Vec<(String, Option<String>)>,
    pub build_id: [u8; BUILD_ID],
}

#[derive(Clone, Copy)]
struct Segment { kind: u32, flags: u32, offset: u64, addr: u64, file: u64, memory: u64, align: u64 }

impl Segment {
    fn covers(&self, addr: u64, len: u64) -> bool {
        addr >= self.addr && addr.checked_add(len).is_some_and(|end| end <= self.addr + self.memory)
    }
}

struct Image<'a> { bytes: &'a [u8], segments: Vec<Segment> }

fn field<const N: usize>(bytes: &[u8], at: usize) -> Result<[u8; N], String> {
    at.checked_add(N).and_then(|end| bytes.get(at..end)).map(|b| b.try_into().unwrap())
        .ok_or_else(|| format!("truncated ELF structure at {at:#x}"))
}

fn half(bytes: &[u8], at: usize) -> Result<u16, String> { field(bytes, at).map(u16::from_le_bytes) }
fn word(bytes: &[u8], at: usize) -> Result<u32, String> { field(bytes, at).map(u32::from_le_bytes) }
fn quad(bytes: &[u8], at: usize) -> Result<u64, String> { field(bytes, at).map(u64::from_le_bytes) }

macro_rules! ensure {
    ($ok:expr, $($why:tt)*) => { if !$ok { return Err(format!($($why)*)); } };
}

impl<'a> Image<'a> {
    fn loads(&self) -> impl Iterator<Item = &Segment> {
        self.segments.iter().filter(|s| s.kind == PT_LOAD)
    }

    fn one(&self, kind: u32, name: &str) -> Result<Segment, String> {
        let mut found = self.segments.iter().filter(|s| s.kind == kind);
        match (found.next(), found.next()) {
            (Some(s), None) => Ok(*s),
            (None, _) => Err(format!("missing {name}")),
            _ => Err(format!("more than one {name}")),
        }
    }

    /// The file offsets of `len` mapped bytes that the program can only read.
    fn read_only(&self, addr: u64, len: u64, what: &str) -> Result<Range<usize>, String> {
        let load = self.loads().find(|s| s.covers(addr, len) && addr + len <= s.addr + s.file)
            .ok_or_else(|| format!("{what} is not in the file image"))?;
        ensure!(load.flags == PF_R, "{what} is not in a read-only segment");
        let start = (load.offset + (addr - load.addr)) as usize;
        Ok(start..start + len as usize)
    }

    /// The file offsets of a read-only segment, which names the same bytes by offset and by address.
    fn contents(&self, s: &Segment, name: &str) -> Result<Range<usize>, String> {
        let range = self.read_only(s.addr, s.file, name)?;
        ensure!(range.start as u64 == s.offset && s.file == s.memory, "{name} is not mapped from its file offset");
        Ok(range)
    }

    fn table(&self, addr: u64, len: u64, what: &str) -> Result<&'a [u8], String> {
        Ok(&self.bytes[self.read_only(addr, len, what)?])
    }
}

fn string(table: &[u8], at: u32) -> Result<String, String> {
    let rest = table.get(at as usize..).ok_or("string offset outside DT_STRTAB")?;
    let len = rest.iter().position(|&b| b == 0).ok_or("unterminated string in DT_STRTAB")?;
    String::from_utf8(rest[..len].to_vec()).map_err(|_| "invalid name in DT_STRTAB".into())
}

pub fn validate(bytes: &[u8]) -> Result<Summary, String> {
    ensure!(field::<8>(bytes, 0)? == *b"\x7fELF\x02\x01\x01\0", "not a little-endian ELF64 file");
    ensure!(half(bytes, 16)? == 3, "not an ET_DYN image");
    let arch = match half(bytes, 18)? {
        62 => ElfArch::X86_64,
        183 => ElfArch::Aarch64,
        other => return Err(format!("unsupported ELF machine {other}")),
    };
    ensure!(word(bytes, 20)? == 1 && half(bytes, 52)? as usize == EHDR && half(bytes, 54)? as usize == PHDR,
        "invalid ELF header");
    let (entry, phoff, phnum) = (quad(bytes, 24)?, quad(bytes, 32)?, half(bytes, 56)? as usize);
    ensure!(phoff == EHDR as u64, "program headers do not follow the ELF header");
    let mut segments = Vec::new();
    for i in 0..phnum {
        let at = EHDR + i * PHDR;
        let [offset, addr, physical, file, memory, align] = [8, 16, 24, 32, 40, 48].map(|o| quad(bytes, at + o));
        let s = Segment { kind: word(bytes, at)?, flags: word(bytes, at + 4)?, offset: offset?, addr: addr?,
            file: file?, memory: memory?, align: align? };
        ensure!(physical? == s.addr, "segment {i} has different physical and virtual addresses");
        ensure!(s.offset.checked_add(s.file).is_some_and(|end| end <= bytes.len() as u64),
            "segment {i} extends past the end of the file");
        ensure!(s.memory >= s.file && s.addr.checked_add(s.memory).is_some_and(|end| end <= i32::MAX as u64),
            "segment {i} has an invalid memory size");
        ensure!(s.align <= 1 || s.align.is_power_of_two(), "segment {i} has an invalid alignment");
        segments.push(s);
    }
    let image = Image { bytes, segments };
    check_loads(&image, arch)?;
    ensure!(image.loads().any(|s| s.flags & PF_X != 0 && entry >= s.addr && entry < s.addr + s.file),
        "entry point {entry:#x} is not in executable code");
    ensure!(arch == ElfArch::X86_64 || entry % 4 == 0, "misaligned entry point {entry:#x}");

    let phdr = image.one(PT_PHDR, "PT_PHDR")?;
    ensure!(phdr.offset == phoff && phdr.file == (phnum * PHDR) as u64, "PT_PHDR does not describe the program headers");
    image.contents(&phdr, "PT_PHDR")?;
    let interp = image.one(PT_INTERP, "PT_INTERP")?;
    let path = &bytes[image.contents(&interp, "PT_INTERP")?];
    ensure!(path.strip_suffix(&[0]) == Some(arch.interpreter().as_bytes()), "PT_INTERP does not name the {arch:?} loader");
    let stack = image.one(PT_GNU_STACK, "PT_GNU_STACK")?;
    ensure!(stack.flags & PF_X == 0, "PT_GNU_STACK is executable");
    ensure!(stack.flags == PF_R | PF_W, "PT_GNU_STACK is not readable and writable");

    let relro = image.one(PT_GNU_RELRO, "PT_GNU_RELRO")?;
    ensure!((relro.addr + relro.memory) % MIN_PAGE as u64 == 0, "PT_GNU_RELRO ends inside a page");
    ensure!(image.loads().any(|s| s.flags == PF_R | PF_W && s.covers(relro.addr, relro.memory)),
        "PT_GNU_RELRO is not in a writable segment");
    let (relatives, imports) = check_dynamic(&image, arch, &relro)?;
    let build_id = check_build_id(&image)?;
    Ok(Summary { arch, relatives, imports, build_id })
}

fn check_loads(image: &Image, arch: ElfArch) -> Result<(), String> {
    let mut end = 0;
    let mut loads = image.loads().peekable();
    while let Some(s) = loads.next() {
        let at = s.addr;
        ensure!(s.align == arch.page() as u64, "PT_LOAD at {at:#x} is not aligned to a page");
        ensure!(s.offset % s.align == s.addr % s.align, "PT_LOAD at {at:#x} is not congruent to its file offset");
        ensure!(s.flags & (PF_W | PF_X) != PF_W | PF_X, "PT_LOAD at {at:#x} is writable and executable");
        ensure!(s.flags & PF_R != 0, "PT_LOAD at {at:#x} is not readable");
        // Protection applies to pages, so segments may not share one either.
        ensure!(s.addr / s.align * s.align >= end, "PT_LOAD at {at:#x} overlaps the previous one");
        end = (s.addr + s.memory).next_multiple_of(s.align);
        // Only the last segment relies on the kernel to add pages of zeros.
        ensure!(loads.peek().is_none() || s.addr + s.memory <= (s.addr + s.file).next_multiple_of(MIN_PAGE as u64),
            "PT_LOAD at {at:#x} has pages without file bytes before the next one");
    }
    Ok(())
}

fn check_dynamic(image: &Image, arch: ElfArch, relro: &Segment) -> Result<(usize, Vec<(String, Option<String>)>), String> {
    let dynamic = image.one(PT_DYNAMIC, "PT_DYNAMIC")?;
    ensure!(relro.covers(dynamic.addr, dynamic.memory), "PT_GNU_RELRO does not cover PT_DYNAMIC");
    ensure!(dynamic.addr % 8 == 0 && dynamic.file % 16 == 0 && dynamic.file == dynamic.memory, "invalid PT_DYNAMIC size");
    ensure!(image.loads().any(|s| s.covers(dynamic.addr, dynamic.file) && dynamic.offset >= s.offset &&
        dynamic.offset - s.offset == dynamic.addr - s.addr && dynamic.offset + dynamic.file <= s.offset + s.file),
        "PT_DYNAMIC is not mapped from its file offset");
    let table = &image.bytes[dynamic.offset as usize..(dynamic.offset + dynamic.file) as usize];
    let mut tags = BTreeMap::new();
    let mut terminated = false;
    for entry in table.chunks_exact(16) {
        let (tag, value) = (quad(entry, 0)?, quad(entry, 8)?);
        if tag == 0 { terminated = true; break; }
        ensure!(tags.insert(tag, value).is_none(), "duplicate dynamic tag {tag:#x}");
    }
    ensure!(terminated, "PT_DYNAMIC has no DT_NULL");
    let get = |tag: u64, name: &str| tags.get(&tag).copied().ok_or_else(|| format!("missing {name}"));
    ensure!(get(DT_FLAGS, "DT_FLAGS")? & DF_BIND_NOW != 0, "DT_FLAGS does not request immediate binding");
    ensure!(get(DT_FLAGS_1, "DT_FLAGS_1")? == DF_1_NOW | DF_1_PIE, "DT_FLAGS_1 is not NOW and PIE");
    // DT_TEXTREL, DT_PLTREL, DT_JMPREL, DT_RELR.
    for tag in [22, 20, 23, 36] { ensure!(!tags.contains_key(&tag), "unexpected dynamic tag {tag}"); }

    let strings = image.table(get(DT_STRTAB, "DT_STRTAB")?, get(DT_STRSZ, "DT_STRSZ")?, "DT_STRTAB")?;
    ensure!(strings.first() == Some(&0) && strings.last() == Some(&0), "DT_STRTAB is not delimited by zeros");
    let name = |at: u64| u32::try_from(at).map_err(|_| "string offset outside DT_STRTAB".to_string()).and_then(|at| string(strings, at));
    ensure!(name(get(DT_NEEDED, "DT_NEEDED")?)? == "libc.so.6", "DT_NEEDED is not libc.so.6");

    let hash = get(DT_HASH, "DT_HASH")?;
    let head = image.table(hash, 8, "DT_HASH")?;
    let (buckets, symbols) = (u64::from(word(head, 0)?), u64::from(word(head, 4)?));
    let chains = image.table(hash, 8 + 4 * (buckets + symbols), "DT_HASH")?;
    ensure!(buckets != 0 && chains[8..].chunks_exact(4).all(|c| u64::from(word(c, 0).unwrap()) < symbols),
        "DT_HASH names a missing symbol");
    ensure!(get(DT_SYMENT, "DT_SYMENT")? == SYM as u64, "invalid DT_SYMENT");
    let symtab = get(DT_SYMTAB, "DT_SYMTAB")?;
    ensure!(symtab % 8 == 0, "misaligned DT_SYMTAB");
    let symtab = image.table(symtab, symbols * SYM as u64, "DT_SYMTAB")?;
    ensure!(symbols != 0 && symtab[..SYM].iter().all(|&b| b == 0), "DT_SYMTAB has no null symbol");
    let versions = check_versions(image, &tags, strings, symbols)?;
    let mut imports = Vec::new();
    for (i, symbol) in symtab.chunks_exact(SYM).enumerate().skip(1) {
        let name = string(strings, word(symbol, 0)?)?;
        ensure!(!name.is_empty() && symbol[4] >> 4 == 1 && symbol[5..].iter().all(|&b| b == 0),
            "dynamic symbol {i} is not an undefined global");
        imports.push((name, versions.get(&i).cloned()));
    }

    let (relative, glob_dat) = arch.relocations();
    let mut relatives = 0;
    if let Some(&rela) = tags.get(&DT_RELA) {
        ensure!(get(DT_RELAENT, "DT_RELAENT")? == RELA as u64, "invalid DT_RELAENT");
        let size = get(DT_RELASZ, "DT_RELASZ")?;
        ensure!(size % RELA as u64 == 0 && rela % 8 == 0, "invalid DT_RELA size or alignment");
        let mut sites = Vec::new();
        for (i, r) in image.table(rela, size, "DT_RELA")?.chunks_exact(RELA).enumerate() {
            let (site, info, addend) = (quad(r, 0)?, quad(r, 8)?, quad(r, 16)?);
            let load = image.loads().find(|s| s.covers(site, 8)).ok_or_else(|| format!("relocation at unmapped {site:#x}"))?;
            ensure!(load.flags & PF_X == 0, "relocation at {site:#x} writes executable memory");
            ensure!(load.flags & PF_W != 0, "relocation at {site:#x} writes read-only memory");
            ensure!(site % 8 == 0, "misaligned relocation at {site:#x}");
            let (symbol, kind) = (info >> 32, info as u32);
            if kind == relative && symbol == 0 {
                ensure!(i == relatives, "relative relocation after a symbolic one");
                ensure!(image.loads().any(|s| s.covers(addend, 0)), "relative relocation to unmapped {addend:#x}");
                relatives += 1;
            } else if kind == glob_dat && symbol != 0 && symbol < symbols && addend == 0 {
                ensure!(relro.covers(site, 8), "PT_GNU_RELRO does not cover the GOT slot at {site:#x}");
            } else {
                return Err(format!("unsupported relocation {info:#x} at {site:#x}"));
            }
            sites.push(site);
        }
        sites.sort_unstable();
        ensure!(sites.windows(2).all(|w| w[1] - w[0] >= 8), "overlapping relocations");
    }
    ensure!(tags.get(&DT_RELACOUNT).copied().unwrap_or(0) == relatives as u64, "DT_RELACOUNT does not match DT_RELA");
    Ok((relatives, imports))
}

/// The version of each versioned symbol, by symbol index.
fn check_versions(image: &Image, tags: &BTreeMap<u64, u64>, strings: &[u8], symbols: u64) -> Result<BTreeMap<usize, String>, String> {
    let (versym, verneed) = match (tags.get(&DT_VERSYM), tags.get(&DT_VERNEED), tags.get(&DT_VERNEEDNUM)) {
        (None, None, None) => return Ok(BTreeMap::new()),
        (Some(&versym), Some(&verneed), Some(1)) => (versym, verneed),
        _ => return Err("incomplete symbol version tables".into()),
    };
    let head = image.table(verneed, 16, "DT_VERNEED")?;
    let count = u64::from(half(head, 2)?);
    ensure!(half(head, 0)? == 1 && count != 0 && word(head, 8)? == 16 && word(head, 12)? == 0, "invalid DT_VERNEED");
    ensure!(string(strings, word(head, 4)?)? == "libc.so.6", "DT_VERNEED is not for libc.so.6");
    let mut names = BTreeMap::new();
    let table = image.table(verneed + 16, count * 16, "DT_VERNEED")?;
    for (i, aux) in table.chunks_exact(16).enumerate() {
        let name = string(strings, word(aux, 8)?)?;
        let next = if i as u64 + 1 == count { 0 } else { 16 };
        ensure!(word(aux, 0)? == elf_hash(&name) && word(aux, 12)? == next, "invalid version requirement {name}");
        let index = half(aux, 6)?;
        ensure!(index >= 2 && names.insert(index, name).is_none(), "invalid version index {index}");
    }
    let mut versions = BTreeMap::new();
    for (i, index) in image.table(versym, symbols * 2, "DT_VERSYM")?.chunks_exact(2).enumerate() {
        match half(index, 0)? {
            0 | 1 => {}
            index => { versions.insert(i, names.get(&index).ok_or("symbol has an undefined version")?.clone()); }
        }
    }
    Ok(versions)
}

fn check_build_id(image: &Image) -> Result<[u8; BUILD_ID], String> {
    let note = image.one(PT_NOTE, "PT_NOTE")?;
    let range = image.contents(&note, "PT_NOTE")?;
    ensure!(range.len() == 16 + BUILD_ID, "invalid NT_GNU_BUILD_ID size");
    let bytes = &image.bytes[range.clone()];
    ensure!(word(bytes, 0)? == 4 && word(bytes, 4)? as usize == BUILD_ID && word(bytes, 8)? == 3 && bytes[12..16] == *b"GNU\0",
        "invalid NT_GNU_BUILD_ID note");
    let id = field(bytes, 16)?;
    let mut unsigned = image.bytes.to_vec();
    unsigned[range.start + 16..range.end].fill(0);
    ensure!(sha256(&unsigned) == id, "NT_GNU_BUILD_ID does not match the image");
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ARCHES: [ElfArch; 2] = [ElfArch::X86_64, ElfArch::Aarch64];

    fn import(name: &str, object: bool, version: Option<&'static str>) -> Import {
        Import { name: name.into(), object, version }
    }

    /// An image using every kind of section, with pointers between them.
    fn sample(arch: ElfArch) -> (Layout, Vec<u8>) {
        let mut contents = Contents { bss_len: 100, bss_align: 64, ..Default::default() };
        contents.text.push(&[0x90; 8], 4);
        contents.rodata.push(b"constant", 1);
        contents.rodata.push(&[7; 16], 32);
        contents.relro.push(&[0; 24], 8);
        contents.data.push(&[0; 40], 16);
        let imports = [import("write", false, None), import("environ", true, None), import("realpath", false, Some("GLIBC_2.3")),
            import("posix_spawnp", false, Some("GLIBC_2.15"))];
        let layout = Layout::new(arch, &contents, &imports, 3).unwrap();
        let relatives = [(layout.data() + 8, layout.bss()), (layout.relro(), layout.text()), (layout.relro() + 16, layout.rodata() + 32)];
        let image = layout.emit(&contents, layout.text() + 4, &relatives).unwrap();
        (layout, image)
    }

    fn header(bytes: &[u8], kind: u32, flags: u32) -> usize {
        (0..bytes[56] as usize).map(|i| EHDR + i * PHDR)
            .find(|&at| word(bytes, at).unwrap() == kind && word(bytes, at + 4).unwrap() == flags).unwrap()
    }

    /// The file offset of the value of `tag`.
    fn dynamic(bytes: &[u8], tag: u64) -> usize {
        let start = quad(bytes, header(bytes, PT_DYNAMIC, PF_R | PF_W) + 8).unwrap() as usize;
        (start..).step_by(16).find(|&at| quad(bytes, at).unwrap() == tag).unwrap() + 8
    }

    #[test]
    fn accepts_images_for_both_architectures() {
        for arch in ARCHES {
            let (layout, bytes) = sample(arch);
            let summary = validate(&bytes).unwrap();
            assert_eq!(summary.arch, arch);
            assert_eq!(summary.relatives, 3);
            let imports: Vec<_> = summary.imports.iter().map(|(n, v)| (n.as_str(), v.as_deref())).collect();
            assert_eq!(imports, [("write", None), ("environ", None), ("realpath", Some("GLIBC_2.3")), ("posix_spawnp", Some("GLIBC_2.15"))]);
            assert_eq!(layout.rodata() % 32, 0);
            assert_eq!(layout.bss() % 64, 0);
            // The file holds no padding between segments and no bytes for the zero-fill.
            assert!(bytes.len() < 2048, "{}", bytes.len());
            assert_eq!(&bytes[layout.rodata()..layout.rodata() + 8], b"constant");

            // A function import's stub reads its GOT slot; an object has none.
            assert_eq!(layout.stub(1), None);
            let code = quad(&bytes, header(&bytes, PT_LOAD, PF_R | PF_X) + 8).unwrap() as usize;
            let stub = layout.stub(2).unwrap();
            let at = code + (stub - layout.text());
            match arch {
                ElfArch::X86_64 => {
                    assert_eq!(bytes[at..at + 2], [0xff, 0x25]);
                    assert_eq!(stub + 6 + word(&bytes, at + 2).unwrap() as usize, layout.got(2));
                }
                ElfArch::Aarch64 => {
                    let [adrp, ldr, br] = [0, 4, 8].map(|o| word(&bytes, at + o).unwrap() as usize);
                    assert_eq!(adrp & 0x9f00001f, 0x90000010);
                    let pages = (adrp >> 29 & 3) | (adrp >> 5 & 0x7ffff) << 2;
                    assert_eq!(ldr & !(0xfff << 10), 0xf9400210);
                    assert_eq!(((stub >> 12) + pages << 12) + ((ldr >> 10 & 0xfff) << 3), layout.got(2));
                    assert_eq!(br, 0xd61f0200);
                }
            }
        }
    }

    #[test]
    fn an_image_without_data_or_imports_is_valid() {
        for arch in ARCHES {
            let mut contents = Contents::default();
            contents.text.push(&[0; 4], 4);
            let layout = Layout::new(arch, &contents, &[], 0).unwrap();
            let summary = validate(&layout.emit(&contents, layout.text(), &[]).unwrap()).unwrap();
            assert!(summary.imports.is_empty() && summary.relatives == 0);
        }
    }

    #[test]
    fn rejects_damaged_images() {
        for arch in ARCHES {
            let (layout, good) = sample(arch);
            let rejects = |why: &str, damage: &dyn Fn(&mut Vec<u8>)| {
                let mut bytes = good.clone();
                damage(&mut bytes);
                let error = validate(&bytes).unwrap_err();
                assert!(error.contains(why), "{arch:?}: expected {why:?}, got {error:?}");
            };
            let set = |at: usize, value: u64| move |b: &mut Vec<u8>| b[at..at + 8].copy_from_slice(&value.to_le_bytes());
            let phdr = |kind, flags| header(&good, kind, flags);
            let (code, data) = (phdr(PT_LOAD, PF_R | PF_X), phdr(PT_LOAD, PF_R | PF_W));
            let (dyn_phdr, relro) = (phdr(PT_DYNAMIC, PF_R | PF_W), phdr(PT_GNU_RELRO, PF_R));
            let get = |at| quad(&good, at).unwrap();

            rejects("PT_GNU_STACK is executable", &|b| b[phdr(PT_GNU_STACK, PF_R | PF_W) + 4] |= 1);
            rejects("missing PT_GNU_STACK", &|b| b[phdr(PT_GNU_STACK, PF_R | PF_W)] = 0);
            rejects("is writable and executable", &|b| b[code + 4] |= 2);
            rejects("is writable and executable", &|b| b[data + 4] |= 1);
            rejects("is not congruent", &|b| b[code + 8] ^= 1);
            rejects("is not aligned to a page", &set(code + 48, 16));
            rejects("overlaps the previous one", &|b| {
                for field in [16, 24] { set(code + field, get(code + 8))(b); }
            });
            rejects("is not in executable code", &set(24, layout.rodata() as u64));
            rejects("unsupported ELF machine", &|b| b[18] = 3);
            rejects("not an ET_DYN image", &|b| b[16] = 2);
            rejects("does not name", &|b| b[get(phdr(PT_INTERP, PF_R) + 8) as usize] = b'x');
            rejects("does not name", &|b| {
                let at = phdr(PT_INTERP, PF_R);
                for field in [32, 40] { set(at + field, get(at + field) - 1)(b); }
            });
            for (name, kind) in [("PT_PHDR", PT_PHDR), ("PT_INTERP", PT_INTERP), ("PT_NOTE", PT_NOTE)] {
                let (at, why) = (phdr(kind, PF_R), format!("{name} is not mapped from its file offset"));
                rejects(&why, &set(at + 40, get(at + 40) + 1));
                rejects(&why, &|b| for field in [16, 24] { set(at + field, get(at + field) + 1)(b); });
            }

            // The first relocation is the pointer at the start of the RELRO data.
            let rela = layout_offset(&good, DT_RELA);
            rejects("writes executable memory", &set(rela, layout.text() as u64));
            rejects("writes read-only memory", &set(rela, layout.rodata() as u64 & !7));
            rejects("at unmapped", &set(rela, 1 << 40));
            rejects("misaligned relocation", &set(rela, layout.relro() as u64 + 1));
            rejects("overlapping relocations", &set(rela, layout.relro() as u64 + 16));
            rejects("to unmapped", &set(rela + 16, 1 << 40));
            rejects("unsupported relocation", &|b| b[rela + 8] = 0xff);
            rejects("does not cover the GOT slot", &set(rela + 3 * RELA, layout.data() as u64 + 16));

            rejects("has no DT_NULL", &|b| {
                for field in [32, 40] { set(dyn_phdr + field, get(dyn_phdr + field) - 16)(b); }
            });
            rejects("extends past the end", &|b| b.truncate(get(dyn_phdr + 8) as usize + 32));
            rejects("does not cover PT_DYNAMIC", &|b| {
                let moved = get(relro + 16) + (get(relro + 40) & !7);
                for field in [16, 24] { set(relro + field, moved)(b); }
                set(relro + 32, 0)(b);
                set(relro + 40, get(relro + 16) + get(relro + 40) - moved)(b);
            });
            rejects("ends inside a page", &set(relro + 40, get(relro + 32)));
            // On AArch64 this stays within the 64 KiB page, so it overlaps nothing.
            rejects("has pages without file bytes", &|b| {
                for at in [data, relro] { set(at + 40, get(at + 40) + MIN_PAGE as u64)(b); }
            });
            rejects("does not request immediate binding", &set(dynamic(&good, DT_FLAGS), 0));
            rejects("DT_RELACOUNT", &set(dynamic(&good, DT_RELACOUNT), 2));
            rejects("DT_SYMTAB is not in the file image", &set(dynamic(&good, DT_SYMTAB), 1 << 30));
            rejects("DT_STRTAB", &set(dynamic(&good, DT_STRSZ), 4));
            rejects("invalid NT_GNU_BUILD_ID note", &|b| b[get(phdr(PT_NOTE, PF_R) + 8) as usize + 8] = 1);
            rejects("does not match the image", &|b| *b.last_mut().unwrap() ^= 1);
            for len in [0, 40, EHDR + PHDR] { assert!(validate(&good[..len]).is_err()); }
        }
    }

    #[test]
    fn rejects_every_changed_byte() {
        for arch in ARCHES {
            let (_, mut bytes) = sample(arch);
            for at in 0..bytes.len() {
                for change in [1, 0xff] {
                    bytes[at] ^= change;
                    assert!(validate(&bytes).is_err(), "{arch:?}: {at:#x} ^ {change:#x}");
                    bytes[at] ^= change;
                }
            }
            validate(&bytes).unwrap();
        }
    }

    fn layout_offset(bytes: &[u8], tag: u64) -> usize {
        // The first segment maps the file from its start.
        quad(bytes, dynamic(bytes, tag)).unwrap() as usize
    }

    #[test]
    fn the_writer_refuses_invalid_input() {
        let contents = || {
            let mut c = Contents::default();
            c.text.push(&[0; 8], 4);
            c.relro.push(&[0; 16], 8);
            c
        };
        let write = [import("write", false, None)];
        let new = |c: &Contents, imports: &[Import]| Layout::new(ElfArch::Aarch64, c, imports, 1).map(|_| ());
        assert!(new(&contents(), &write).is_ok());
        assert!(new(&Contents::default(), &write).is_err());
        assert!(new(&contents(), &[import("a\0b", false, None)]).is_err());
        assert!(new(&contents(), &[write[0].clone(), write[0].clone()]).is_err());
        for align in [3, 8192] {
            let mut c = contents();
            c.data.align = align;
            assert!(new(&c, &write).unwrap_err().contains("alignment"));
        }
        let mut c = contents();
        c.bss_len = i32::MAX as usize;
        assert!(new(&c, &write).unwrap_err().contains("2 GiB"));

        let c = contents();
        let layout = Layout::new(ElfArch::Aarch64, &c, &write, 1).unwrap();
        let (text, relro) = (layout.text(), layout.relro());
        let emit = |entry, site, target| layout.emit(&c, entry, &[(site, target)]);
        assert!(emit(text, relro + 8, text).is_ok());
        for entry in [0, text + 2, text + 8] { assert!(emit(entry, relro, text).is_err(), "{entry:#x}"); }
        for site in [0, text, relro + 4, relro + 16, layout.got(0), usize::MAX - 7] {
            assert!(emit(text, site, text).is_err(), "{site:#x}");
        }
        assert!(emit(text, relro, 1 << 40).is_err());
        assert!(layout.emit(&c, text, &[]).is_err());
        let two = Layout::new(ElfArch::Aarch64, &c, &write, 2).unwrap();
        assert!(two.emit(&c, two.text(), &[(two.relro(), 0), (two.relro(), 0)]).is_err());
    }
}
