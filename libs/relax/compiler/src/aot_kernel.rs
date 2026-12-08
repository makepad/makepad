//! Bare-metal kernel compilation. Addresses remain symbolic until the final target layout.

use crate::ast::{AsmDir, AsmOp, ExprKind, ItemKind, ASM_ATT_SYNTAX, ASM_RAW, NO_MAC_ARGS};
use crate::cfg::CfgSet;
use crate::jit::{FnKey, Unit};
use crate::program::{DefId, DefKind, Program};
use crate::syms::SymKind;
use relax_backend::{asm, rir, standalone};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum KernelArch { Aarch64, X86_64 }

impl KernelArch {
    fn triple(self) -> &'static str {
        match self { Self::Aarch64 => "aarch64-unknown-none", Self::X86_64 => "x86_64-unknown-none" }
    }
    fn asm(self) -> asm::TargetArch {
        match self { Self::Aarch64 => asm::TargetArch::Arm64, Self::X86_64 => asm::TargetArch::X64 }
    }
    fn emitter(self) -> standalone::AotArch {
        match self { Self::Aarch64 => standalone::AotArch::Aarch64, Self::X86_64 => standalone::AotArch::X86_64 }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum KernelFormat { Elf64, Arm64LinuxImage }

#[derive(Clone, Debug)]
pub struct KernelDep {
    pub name: String,
    pub root: String,
    pub edition: u32,
    pub deps: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct KernelBuildSpec {
    pub arch: KernelArch,
    pub format: KernelFormat,
    pub link_base: u64,
    pub entry_symbol: String,
    pub root_crate_name: String,
    pub root_path: String,
    pub edition: u32,
    pub extra_cfgs: Vec<String>,
    pub deps: Vec<KernelDep>,
    pub core_root: Option<String>,
    pub alloc_root: Option<String>,
    pub linker_symbols: BTreeMap<String, u64>,
}

pub struct KernelArtifact {
    pub bytes: Vec<u8>,
    pub entry_va: u64,
    pub link_base: u64,
    pub image_size: u64,
    pub functions_compiled_o3: usize,
    pub asm_blocks_assembled: usize,
    pub sections: Vec<SectionSummary>,
    pub symbols: BTreeMap<String, u64>,
    pub sha256: [u8; 32],
}

/// Counts body instances only once. Parsed definitions include the dependency graph.
#[derive(Debug, Default)]
pub struct KernelAuditReport {
    pub functions_parsed: usize,
    pub functions_typechecked: usize,
    /// Analysis MIR bodies that built and validated. Native emission consumes the typed body.
    pub functions_built_mir: usize,
    pub mir_diagnostics: Vec<String>,
    pub functions_lowered: usize,
    pub functions_emitted_o3: usize,
    pub asm_blocks_assembled: usize,
    pub asm_blocks_failed: usize,
    pub gaps: Vec<String>,
}

fn kernel_cfg(session: &Arc<crate::Session>, spec: &KernelBuildSpec) -> Result<CfgSet, String> {
    let mut set: Vec<String> = ["target_os=none", "target_env=", "target_abi=", "target_vendor=unknown",
        "target_pointer_width=64", "target_endian=little", "panic=abort"].iter().map(|s| s.to_string()).collect();
    let arch = match spec.arch {
        KernelArch::Aarch64 => ["target_arch=aarch64", "target_feature=neon"],
        KernelArch::X86_64 => ["target_arch=x86_64", "target_feature=fxsr"],
    };
    set.extend(arch.map(String::from));
    for n in ["8", "16", "32", "64", "ptr", "128"] {
        if n == "128" && spec.arch == KernelArch::X86_64 { continue; }
        set.push(format!("target_has_atomic={n}"));
        set.push(format!("target_has_atomic_primitive_alignment={n}"));
    }
    for cfg in &spec.extra_cfgs {
        let cfg = match cfg.split_once('=') {
            Some((name, value)) => format!("{}={}", name.trim(), value.trim().trim_matches('"')),
            None => cfg.trim().to_owned(),
        };
        let name = cfg.split('=').next().unwrap();
        if (name.starts_with("target_") || matches!(name, "panic" | "unix" | "windows")) && !set.contains(&cfg) {
            return Err(format!("cfg {cfg:?} conflicts with {}", spec.arch.triple()));
        }
        if !cfg.is_empty() && !set.contains(&cfg) { set.push(cfg); }
    }
    Ok(CfgSet { session: session.clone(), set })
}

fn load_graph(session: &Arc<crate::Session>, spec: &KernelBuildSpec) -> Result<(Program, Option<u32>, u32), String> {
    if matches!(spec.root_crate_name.as_str(), "" | "core" | "alloc") { return Err("the kernel needs a distinct root crate name".into()); }
    let cfg = kernel_cfg(session, spec)?;
    let mut prog = Program::new(session);
    let mut libraries = Vec::new();
    let mut loaded = BTreeMap::new();
    let core = spec.core_root.as_ref().map(|path| {
        prog.load_crate_deferred("core", path, 2021, cfg.clone(), Vec::new())
    }).transpose()?;
    if let Some(id) = core {
        libraries.push((prog.syms.intern("core"), id));
        loaded.insert("core", id);
    }
    if let Some(path) = &spec.alloc_root {
        if core.is_none() { return Err("alloc requires a core crate".into()); }
        let id = prog.load_crate_deferred("alloc", path, 2021, cfg.clone(), libraries.clone())?;
        libraries.push((prog.syms.intern("alloc"), id));
        loaded.insert("alloc", id);
    }
    let mut names = BTreeSet::from(["core", "alloc", spec.root_crate_name.as_str()]);
    for dep in &spec.deps {
        if !names.insert(&dep.name) { return Err(format!("duplicate kernel crate {}", dep.name)); }
    }
    let mut remaining: Vec<_> = spec.deps.iter().collect();
    while !remaining.is_empty() {
        let i = remaining.iter().position(|dep| dep.deps.iter().all(|n| loaded.contains_key(n.as_str())))
            .ok_or_else(|| format!("unresolved or cyclic kernel crate dependencies: {}", remaining.iter().map(|d| format!("{} -> {:?}", d.name, d.deps)).collect::<Vec<_>>().join(", ")))?;
        let dep = remaining.remove(i);
        let mut deps = libraries.clone();
        for n in &dep.deps {
            let item = (prog.syms.intern(n), loaded[n.as_str()]);
            if !deps.contains(&item) { deps.push(item); }
        }
        let ed = edition(&dep.name, dep.edition)?;
        let id = prog.load_crate_deferred(&dep.name, &dep.root, ed, cfg.clone(), deps)?;
        loaded.insert(dep.name.as_str(), id);
    }
    let deps = loaded.into_iter().map(|(n, id)| (prog.syms.intern(n), id)).collect();
    let id = prog.load_crate_deferred(&spec.root_crate_name, &spec.root_path, edition(&spec.root_crate_name, spec.edition)?, cfg, deps)?;
    prog.prelude_crate = core;
    prog.resolve_imports();
    Ok((prog, core, id))
}

fn edition(name: &str, value: u32) -> Result<u16, String> {
    match value {
        2015 | 2018 | 2021 | 2024 => Ok(value as u16),
        _ => Err(format!("{name}: invalid edition {value}")),
    }
}

/// Attributes as collected on the actual item, including Rust 2024 unsafe attributes.
fn attr(prog: &Program, d: DefId, key: &str) -> Option<String> {
    let def = prog.def(d);
    let file = &prog.files[def.file as usize];
    for a in file.ast.list(file.ast.item(def.item).attrs) {
        let mut pos = a.toks.lo;
        if file.tok_text(pos) == "unsafe" && file.tok_text(pos + 1) == "(" { pos += 2; }
        if pos >= a.toks.hi || file.tok_text(pos) != key { continue; }
        if pos + 2 < a.toks.hi && file.tok_text(pos + 1) == "=" {
            return Some(crate::lit::unescape_str(file.tok_text(pos + 2)));
        }
        return Some(String::new());
    }
    None
}

fn def_symbol(prog: &Program, d: DefId) -> String {
    attr(prog, d, "export_name").or_else(|| attr(prog, d, "no_mangle").map(|_| prog.name(d).to_owned()))
        .unwrap_or_else(|| format!(".Lrust.{}", d.0))
}

fn slot_symbol(u: &Unit, id: u32) -> String {
    match &u.fns[id as usize].key {
        FnKey::Inst(d, args) if args.is_empty() => def_symbol(&u.prog, *d),
        _ => format!(".Lrust.fn.{id}"),
    }
}

fn asm_path(prog: &Program, file: u32, module: u32, expr: crate::ast::ExprId) -> Result<DefId,String> {
    let f = &prog.files[file as usize];
    let ExprKind::Path(path) = f.ast.expr(expr).kind() else { return Err("expected an assembly symbol path".into()); };
    let segments = crate::program::path_segs(prog, file, &path);
    let (last, prefix) = segments.split_last().ok_or("empty assembly symbol path")?;
    let def = if prefix.is_empty() && !path.global() {
        prog.lookup_in_scope(module, last.1, false)
    } else {
        prog.resolve_mod_path(module, path.global(), prefix, false, false).and_then(|d| prog.lookup_in_container(d, last.1, false))
    };
    def.ok_or_else(|| format!("undefined assembly operand {}", String::from_utf8_lossy(f.bytes(f.ast.expr(expr).lo, f.ast.expr_hi(expr)))))
}

/// A linked output section, including its zero-filled memory when applicable.
#[derive(Clone, Debug)]
pub struct SectionSummary {
    pub name: String,
    pub address: u64,
    pub size: u64,
    pub alignment: u64,
}

mod linker {
    use super::{KernelArch, KernelArtifact, KernelBuildSpec, KernelFormat, SectionSummary};
    use relax_backend::{asm, rir, standalone::AotObject};
    use std::collections::{BTreeMap, BTreeSet};

    #[derive(Default)]
    pub(super) struct Inputs {
        pub objects: Vec<asm::Output>,
        pub functions: Vec<(String, String, AotObject)>,
        pub slots: BTreeMap<u32, String>,
        pub rir_symbols: BTreeMap<u32, String>,
        pub asm_blocks: usize,
    }

    fn named_object(name: String, section: String, bytes: Vec<u8>, align: u32, exec: bool) -> asm::Output {
        let bss = section == ".bss" || section.starts_with(".bss.");
        asm::Output {
            sections: vec![asm::Section { name: section, bytes, align, exec, bss }],
            defs: vec![asm::Def { name, section: 0, offset: 0, global: true }],
            fixups: Vec::new(), seh: Vec::new(),
        }
    }

    const PAGE: u64 = 4096;
    const HEAD: usize = 0;
    const VECTORS: usize = 1;
    const TEXT: usize = 2;
    const RODATA: usize = 3;
    const DATA: usize = 4;
    const BSS: usize = 5;
    const NAMES: [&str; 6] = [".head.text", ".text.vectors", ".text", ".rodata", ".data", ".bss"];

    fn group(section: &asm::Section) -> Result<usize, String> {
        let name = &section.name;
        if section.exec {
            return Ok(match name.as_str() {
                ".head.text" => HEAD,
                ".text.vectors" => VECTORS,
                _ => TEXT,
            });
        }
        let family = |stem: &str| name == stem || name.strip_prefix(stem).is_some_and(|s| s.starts_with('.'));
        if section.bss || family(".bss") || family(".sbss") {
            if section.bytes.iter().any(|b| *b != 0) {
                return Err(format!("initialized bytes in zero-fill section {name}"));
            }
            return Ok(BSS);
        }
        if family(".rodata") || family(".srodata") || family(".data.rel.ro") {
            return Ok(RODATA);
        }
        if family(".data") || family(".sdata") || family(".got") {
            return Ok(DATA);
        }
        Err(format!("unknown kernel section {name}"))
    }

    fn plus(a: u64, b: u64) -> Result<u64, String> {
        a.checked_add(b).ok_or_else(|| "kernel address overflow".into())
    }

    fn align(address: u64, alignment: u64) -> Result<u64, String> {
        if !alignment.is_power_of_two() {
            return Err(format!("invalid section alignment {alignment}"));
        }
        plus(address, address.wrapping_neg() & (alignment - 1))
    }

    fn offset(address: u64, addend: i64) -> Result<u64, String> {
        address.checked_add_signed(addend).ok_or_else(|| format!("address {address:#x} plus {addend} overflows"))
    }

    // Layout by output section first, retaining an address for each original input section.
    // In particular, identically named local labels in different objects never alias.
    struct Layout {
        addresses: Vec<Vec<u64>>,
        groups: Vec<SectionSummary>,
        end: u64,
        page_size: u64,
    }

    fn layout(spec: &KernelBuildSpec, objects: &[asm::Output]) -> Result<Layout, String> {
        let mut members: [Vec<(usize, usize)>; 6] = Default::default();
        let vector_align = if spec.arch == KernelArch::Aarch64 { 2048 } else { 1 };
        let large_pages = spec.arch == KernelArch::Aarch64 && spec.extra_cfgs.iter().any(|s| {
            s.split_once('=').is_some_and(|(key, value)| key.trim() == "feature" && value.trim().trim_matches('"') == "page-16k")
        });
        let page_size = if large_pages { 16384 } else { PAGE };
        let mut aligns = [1, vector_align, 1, page_size, page_size, page_size];
        let mut addresses = Vec::new();
        for (oi, object) in objects.iter().enumerate() {
            addresses.push(vec![0; object.sections.len()]);
            for (si, section) in object.sections.iter().enumerate() {
                let g = group(section)?;
                if !section.align.is_power_of_two() {
                    return Err(format!("invalid alignment in {}", section.name));
                }
                members[g].push((oi, si));
                aligns[g] = aligns[g].max(u64::from(section.align));
            }
        }
        let mut cursor = spec.link_base;
        let mut groups = Vec::with_capacity(NAMES.len());
        for (g, list) in members.into_iter().enumerate() {
            let start = align(cursor, aligns[g])?;
            if g == HEAD && !list.is_empty() && start != spec.link_base {
                return Err("link base does not satisfy .head.text alignment".into());
            }
            let mut here = start;
            for (oi, si) in list {
                let s = &objects[oi].sections[si];
                here = align(here, s.align.into())?;
                addresses[oi][si] = here;
                here = plus(here, s.bytes.len() as u64)?;
            }
            // The ARM bootstrap clears BSS with paired 64-bit stores.
            if g == BSS && spec.arch == KernelArch::Aarch64 { here = align(here, 16)?; }
            let size = here - start;
            if size > 0 || g >= RODATA { cursor = here; }
            groups.push(SectionSummary { name: NAMES[g].into(), address: start, size, alignment: aligns[g] });
        }
        Ok(Layout { addresses, groups, end: align(cursor, page_size)?, page_size })
    }

    fn symbol(table: &BTreeMap<String, u64>, name: &str) -> Result<u64, String> {
        table.get(name).copied().ok_or_else(|| format!("undefined kernel symbol `{name}`"))
    }

    fn insert(table: &mut BTreeMap<String, u64>, name: &str, value: u64) -> Result<(), String> {
        if table.insert(name.to_owned(), value).is_some() {
            return Err(format!("multiple definitions of kernel symbol `{name}`"));
        }
        Ok(())
    }

    // Keep an actual immutable pointer cell for a call emitted through a slot/body
    // word. Its pool relocation must point at the cell, whereas a direct call or a
    // function pointer (Thunk) resolves straight to the function's entry.
    fn make_cells(ids: BTreeSet<u32>, slots: &BTreeMap<u32, String>) -> Result<(asm::Output, BTreeMap<u32, u32>), String> {
        let mut offsets = BTreeMap::new();
        let mut bytes = Vec::new();
        let mut fixups = Vec::new();
        for id in ids {
            let name = slots.get(&id).ok_or_else(|| format!("no kernel function for slot {id}"))?.clone();
            let at = u32::try_from(bytes.len()).map_err(|_| "function pointer table exceeds relocation range")?;
            offsets.insert(id, at);
            bytes.extend_from_slice(&0u64.to_le_bytes());
            fixups.push(asm::Fixup { section: 0, at, kind: asm::FixKind::Abs64, target: asm::Value::Sym(asm::SymRef::Name(name), 0) });
        }
        let sections = vec![asm::Section { name: ".rodata".into(), align: 8, bytes, exec: false, bss: false }];
        Ok((asm::Output { sections, fixups, defs: Vec::new(), seh: Vec::new() }, offsets))
    }

    struct Symbols<'a> {
        globals: BTreeMap<String, u64>,
        locals: Vec<BTreeMap<String, u64>>,
        slots: &'a BTreeMap<u32, String>,
        rir_symbols: &'a BTreeMap<u32, String>,
        cells: BTreeMap<u32, u64>,
    }

    impl Symbols<'_> {
        fn rir(&self, reloc: rir::Reloc) -> Result<u64, String> {
            use rir::Reloc::*;
            match reloc {
                Sym(s) => {
                    let n = self.rir_symbols.get(&s.id).ok_or_else(|| format!("no kernel symbol for RIR symbol {}", s.id))?;
                    offset(symbol(&self.globals, n)?, s.off)
                }
                Slot(id) | Body(id) => self.cells.get(&id).copied().ok_or_else(|| format!("unresolved function cell {id}")),
                Thunk(id) | Call(id) => {
                    let n = self.slots.get(&id).ok_or_else(|| format!("no kernel function for slot {id}"))?;
                    symbol(&self.globals, n)
                }
                // Bare-metal code cannot inherit a pointer, TLS model, or exception
                // trampoline from the JIT process that is building the image.
                Value(_) | TlsKey | TlsSlow | Resume => Err(format!("host runtime relocation {reloc:?} in kernel code")),
            }
        }

        fn asm(&self, target: &asm::Value, oi: usize, layout: &Layout) -> Result<u64, String> {
            match target {
                asm::Value::Const(n) if *n >= i64::MIN as i128 && *n <= u64::MAX as i128 => Ok(*n as u64),
                asm::Value::Const(n) => Err(format!("assembly constant {n} exceeds an ELF64 word")),
                asm::Value::Sym(asm::SymRef::Sym(s), k) => offset(self.rir(rir::Reloc::Sym(*s))?, *k),
                asm::Value::Sym(asm::SymRef::Name(n), k) => offset(symbol(&self.globals, n)?, *k),
                asm::Value::Label(asm::LabelId::Named(n), k) => offset(symbol(&self.locals[oi], n)?, *k),
                asm::Value::Label(asm::LabelId::At(s, o), k) => {
                    let section = layout.addresses[oi].get(*s as usize).ok_or("bad section reference")?;
                    offset(plus(*section, u64::from(*o))?, *k)
                }
                asm::Value::Label(asm::LabelId::Local(n, _), _) => Err(format!("unresolved assembler local label {n}")),
            }
        }
    }

    fn write_u16(buf: &mut [u8], at: usize, v: u16) { buf[at..at + 2].copy_from_slice(&v.to_le_bytes()); }
    fn write_u32(buf: &mut [u8], at: usize, v: u32) { buf[at..at + 4].copy_from_slice(&v.to_le_bytes()); }
    fn write_u64(buf: &mut [u8], at: usize, v: u64) { buf[at..at + 8].copy_from_slice(&v.to_le_bytes()); }

    fn zeros(len: u64) -> Result<Vec<u8>, String> {
        let len = usize::try_from(len).map_err(|_| "kernel file exceeds host address space")?;
        let mut buf = Vec::new();
        buf.try_reserve_exact(len).map_err(|e| format!("cannot allocate kernel file: {e}"))?;
        buf.resize(len, 0);
        Ok(buf)
    }

    fn copy_sections(objects: &[asm::Output], layout: &Layout, base: u64, image: &mut [u8]) -> Result<(), String> {
        for (oi, obj) in objects.iter().enumerate() {
            for (si, sec) in obj.sections.iter().enumerate() {
                if sec.bytes.is_empty() || group(sec)? == BSS { continue; }
                let at = usize::try_from(layout.addresses[oi][si] - base).map_err(|_| "section exceeds host address space")?;
                let dest = image.get_mut(at..).and_then(|b| b.get_mut(..sec.bytes.len())).ok_or("section exceeds kernel file")?;
                dest.copy_from_slice(&sec.bytes);
            }
        }
        Ok(())
    }

    fn elf(spec: &KernelBuildSpec, layout: &Layout, entry: u64, objects: &[asm::Output]) -> Result<Vec<u8>, String> {
        let s = &layout.groups;
        let mut text_end = spec.link_base;
        for sec in &s[..=TEXT] {
            if sec.size > 0 { text_end = text_end.max(plus(sec.address, sec.size)?); }
        }
        let data = s[DATA].address;
        let data_len = s[DATA].size;
        let rw_end = layout.end;
        let segments = [
            (5u32, spec.link_base, text_end - spec.link_base, text_end - spec.link_base),
            (4, s[RODATA].address, s[RODATA].size, s[RODATA].size),
            (6, data, data_len, rw_end - data),
        ];
        // Put the ELF header outside the loaded image. Keeping a single offset
        // bias makes all segment offsets congruent to their VAs modulo PAGE.
        let bias = layout.page_size + (spec.link_base & (layout.page_size - 1));
        let mut file_size = bias;
        for &(_, addr, filesz, _) in &segments {
            file_size = file_size.max(plus(plus(bias, addr - spec.link_base)?, filesz)?);
        }
        let mut out = zeros(file_size)?;
        out[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        write_u16(&mut out, 16, 2);
        write_u16(&mut out, 18, if spec.arch == KernelArch::Aarch64 { 183 } else { 62 });
        write_u32(&mut out, 20, 1);
        write_u64(&mut out, 24, entry);
        write_u64(&mut out, 32, 64);
        write_u16(&mut out, 52, 64);
        write_u16(&mut out, 54, 56);
        write_u16(&mut out, 56, segments.len() as u16);
        for (i, (flags, addr, filesz, memsz)) in segments.into_iter().enumerate() {
            let ph = 64 + i * 56;
            write_u32(&mut out, ph, 1);
            write_u32(&mut out, ph + 4, flags);
            write_u64(&mut out, ph + 8, plus(bias, addr - spec.link_base)?);
            write_u64(&mut out, ph + 16, addr);
            write_u64(&mut out, ph + 24, addr);
            write_u64(&mut out, ph + 32, filesz);
            write_u64(&mut out, ph + 40, memsz);
            write_u64(&mut out, ph + 48, layout.page_size);
        }
        copy_sections(objects, layout, spec.link_base, &mut out[bias as usize..])?;
        Ok(out)
    }

    pub(super) fn link(spec: &KernelBuildSpec, inputs: Inputs) -> Result<KernelArtifact, String> {
        let Inputs { mut objects, functions, slots, rir_symbols, asm_blocks } = inputs;
        let count = functions.len();
        let mut emitted = Vec::with_capacity(count);
        let mut indirect = BTreeSet::new();
        for (name, section, obj) in functions {
            if obj.text_len == 0 || obj.text_len as usize > obj.code.len() {
                return Err(format!("invalid emitted text length for {name}"));
            }
            for r in &obj.relocs {
                if let rir::Reloc::Slot(id) | rir::Reloc::Body(id) = r.target {
                    if r.kind != rir::RelocKind::Note { indirect.insert(id); }
                }
            }
            emitted.push((objects.len(), obj.relocs));
            objects.push(named_object(name, section, obj.code, 16, true));
        }
        let cell_object = objects.len();
        let (table, cell_offsets) = make_cells(indirect, &slots)?;
        if !cell_offsets.is_empty() { objects.push(table); }

        let layout = layout(spec, &objects)?;
        let mut symbols = Symbols { globals: BTreeMap::new(), locals: Vec::new(), slots: &slots, rir_symbols: &rir_symbols, cells: BTreeMap::new() };
        for (id, o) in cell_offsets {
            symbols.cells.insert(id, plus(layout.addresses[cell_object][0], o.into())?);
        }
        for (oi, object) in objects.iter().enumerate() {
            let mut locals = BTreeMap::new();
            for d in &object.defs {
                let sec = object.sections.get(d.section as usize).ok_or("invalid symbol section index")?;
                if d.offset as usize > sec.bytes.len() { return Err(format!("symbol {} outside {}", d.name, sec.name)); }
                let addr = plus(layout.addresses[oi][d.section as usize], d.offset.into())?;
                insert(&mut locals, &d.name, addr)?;
                if d.global { insert(&mut symbols.globals, &d.name, addr)?; }
            }
            symbols.locals.push(locals);
        }
        let groups = &layout.groups;
        let last_instruction = groups[..=TEXT].iter().filter(|s| s.size > 0).map(|s| s.address + s.size).max().unwrap_or(spec.link_base);
        let text_end = if spec.arch == KernelArch::Aarch64 { groups[RODATA].address } else { last_instruction };
        let rodata_end = if spec.arch == KernelArch::Aarch64 { groups[DATA].address } else { groups[RODATA].address + groups[RODATA].size };
        let image_size = layout.end - spec.link_base;
        for (name, val) in [
            ("__kernel_start", spec.link_base), ("__text_start", spec.link_base), ("__text_end", text_end),
            ("__rodata_start", groups[RODATA].address), ("__rodata_end", rodata_end),
            ("__data_start", groups[DATA].address), ("__data_end", groups[DATA].address + groups[DATA].size),
            ("__bss_start", groups[BSS].address), ("__bss_end", groups[BSS].address + groups[BSS].size),
            ("__kernel_end", layout.end), ("__image_size", image_size),
        ] { insert(&mut symbols.globals, name, val)?; }
        symbols.globals.extend(spec.linker_symbols.clone());
        let entry_va = symbol(&symbols.globals, &spec.entry_symbol)?;
        let in_code = objects.iter().enumerate().any(|(oi, obj)| obj.sections.iter().enumerate().any(|(si, sec)| {
            let start = layout.addresses[oi][si];
            sec.exec && entry_va >= start && entry_va - start < sec.bytes.len() as u64
        }));
        if !in_code || spec.arch == KernelArch::Aarch64 && entry_va % 4 != 0 {
            return Err(format!("kernel entry {} is outside aligned executable code", spec.entry_symbol));
        }
        for (oi, object) in objects.iter_mut().enumerate() {
            for f in &object.fixups {
                let sec = object.sections.get_mut(f.section as usize).ok_or("invalid fixup section index")?;
                if group(sec)? == BSS { return Err(format!("relocation in BSS section {}", sec.name)); }
                let pc = plus(layout.addresses[oi][f.section as usize], f.at.into())?;
                let target = symbols.asm(&f.target, oi, &layout)?;
                asm::patch(&mut sec.bytes, f.at as usize, f.kind, target as i64, pc as i64)
                    .map_err(|e| format!("{}+{:#x}: {e}", sec.name, f.at))?;
            }
        }
        for (oi, relocs) in emitted {
            let code = &mut objects[oi].sections[0].bytes;
            let base = layout.addresses[oi][0];
            for r in relocs {
                if r.kind == rir::RelocKind::Note { continue; }
                let value = symbols.rir(r.target)?;
                rir::link(code, base, std::slice::from_ref(&r), &|_| value)?;
            }
        }
        let bytes = match spec.format {
            KernelFormat::Elf64 => elf(spec, &layout, entry_va, &objects)?,
            KernelFormat::Arm64LinuxImage => {
                if spec.arch != KernelArch::Aarch64 { return Err("Linux Image requires AArch64".into()); }
                if entry_va != spec.link_base {
                    return Err(format!("ARM64 Linux Image entry {} must be at offset zero", spec.entry_symbol));
                }
                let file_end = groups[..BSS].iter().filter(|s| s.size > 0).map(|s| s.address + s.size).max().unwrap_or(spec.link_base);
                let mut bytes = zeros(file_end - spec.link_base)?;
                copy_sections(&objects, &layout, spec.link_base, &mut bytes)?;
                if groups[HEAD].size < 64 || bytes.get(56..60) != Some(b"ARM\x64") {
                    return Err("invalid ARM64 Linux Image header in .head.text".into());
                }
                let size = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
                if size != 0 && size != image_size {
                    return Err(format!("ARM64 Image header size {size} differs from linked size {image_size}"));
                }
                write_u64(&mut bytes, 16, image_size);
                bytes
            }
        };
        let sha256 = relax_base::sha256::sha256(&bytes);
        Ok(KernelArtifact { bytes, link_base: spec.link_base, entry_va, image_size,
            functions_compiled_o3: count, asm_blocks_assembled: asm_blocks, symbols: symbols.globals, sha256, sections: layout.groups })
    }
}

fn asm_integer(unit: &Unit, file: u32, module: u32, expr: crate::ast::ExprId) -> Result<i128, String> {
    let f = &unit.prog.files[file as usize];
    let node = f.ast.expr(expr);
    let integer_value = |d: DefId| -> Result<i128, String> {
        let t = unit.tcx.const_ty(&unit.prog, d).ok_or("assembly constant has no inferred type")?;
        let crate::types::TyKind::Int(p) = unit.tcx.tys.kind(t) else { return Err("assembly constant must have an integer type".into()); };
        let (size, signed) = unit.tcx.tys.int_info(*p);
        let env = crate::tcx::TypingEnv::fully_monomorphized(&unit.prog);
        let value = unit.tcx.const_eval_resolve(&unit.prog, env, d, &[]).map_err(|e| format!("assembly constant {}: {e:?}", unit.prog.def_path(d)))?;
        let bits = value.try_to_leaf().ok_or("assembly constant is not a scalar")?.to_bits(size as u8) as i128;
        Ok(if signed { let shift = 128 - size * 8; (bits << shift) >> shift } else { bits })
    };
    let block_value = |block| match f.ast.stmts(block) {
        [crate::ast::Stmt::Expr(false, tail)] => asm_integer(unit, file, module, *tail),
        _ => Err("assembly constant block requires typed constant evaluation".into()),
    };
    let literal = |id| crate::const_fold::parse_int_lit(&String::from_utf8_lossy(f.bytes(f.ast.expr(id).lo, f.ast.expr_hi(id))));
    match node.kind() {
        ExprKind::Lit(crate::ast::LitKind::Int) => literal(expr).map(|v| v as i128).ok_or("invalid assembly integer".into()),
        ExprKind::Unary(crate::ast::UnOp::Neg, inner) => literal(inner).and_then(|v| i128::try_from(v).ok()).and_then(i128::checked_neg).ok_or("invalid signed assembly integer".into()),
        ExprKind::Path(_) => integer_value(asm_path(&unit.prog, file, module, expr)?),
        ExprKind::Paren(e) => asm_integer(unit, file, module, e),
        ExprKind::Block(b, _) => block_value(b),
        ExprKind::If(cond, yes, no) => {
            let yes_taken = match f.ast.expr(cond).kind() {
                ExprKind::Lit(crate::ast::LitKind::Bool(v)) => v,
                ExprKind::Mac(r) => {
                    let m = f.ast.row(r);
                    if !f.ast.segs(m.path.segs).last().is_some_and(|s| f.seg_text(*s) == "cfg") { return Err("unsupported assembly constant condition".into()); }
                    let krate = unit.prog.mods[module as usize].krate;
                    crate::cfg::eval_tokens(f.src_view(), m.toks.lo as usize, m.toks.hi as usize, &unit.prog.crates[krate as usize].cfg)
                }
                _ => return Err("unsupported assembly constant condition".into()),
            };
            if yes_taken { block_value(yes) } else { asm_integer(unit, file, module, no.get().ok_or("assembly constant needs an else expression")?) }
        }
        _ => {
            let d = unit.prog.node_def_in_owner(None, file, crate::def_collector::NodeId::AnonConst(expr));
            d.map(integer_value).unwrap_or_else(|| Err(format!("unsupported global_asm! constant expression `{}`", String::from_utf8_lossy(f.bytes(node.lo, f.ast.expr_hi(expr))))))
        }
    }
}

struct AssemblyBlock {
    pieces: Vec<asm::Piece>,
    args: Vec<asm::Arg>,
    att: bool,
    location: String,
}

fn gather_block(unit: &Unit, file: u32, item: crate::ast::ItemId, module: u32, location: String) -> Result<AssemblyBlock, String> {
    let f = &unit.prog.files[file as usize];
    let ItemKind::Mac(m) = f.ast.item(item).kind else { return Err("expected global_asm!".into()); };
    let m = f.ast.row(m);
    if m.args == NO_MAC_ARGS { return Err("unparsed global_asm! arguments".into()); }
    let mac = f.ast.mac_arg(m.args);
    let template = mac.asm.get().ok_or("expected global_asm! template")?;
    let exprs = f.ast.list(mac.exprs);
    let mut strings = Vec::new();
    for &e in &exprs[..template.templates as usize] {
        let ex = f.ast.expr(e);
        if !matches!(ex.kind(), ExprKind::Lit(_)) { return Err("unexpanded global_asm! template literal".into()); }
        strings.push(crate::lit::unescape_str(&String::from_utf8_lossy(f.bytes(ex.lo, f.ast.expr_hi(e)))));
    }
    let mut args = Vec::new();
    let mut names = Vec::new();
    let ops: &[AsmOp] = f.ast.list(template.ops);
    for (i, op) in ops.iter().enumerate() {
        if let Some(name) = op.name.get() { names.push((f.text(name).to_owned(), i as u32)); }
        let x = op.input.get().ok_or("missing global_asm! operand")?;
        args.push(match op.dir {
            AsmDir::Const => asm::Arg::Const(asm_integer(unit, file, module, x)?),
            AsmDir::Sym => {
                let d = asm_path(&unit.prog, file, module, x)?;
                let symbol = match unit.prog.def(d).kind {
                    DefKind::Fn | DefKind::Static => def_symbol(&unit.prog, d),
                    DefKind::ForeignFn | DefKind::ForeignStatic => crate::global_asm::foreign_link_name(&unit.prog, d),
                    _ => return Err(format!("{} is not an assembly fn or static symbol", unit.prog.def_path(d))),
                };
                asm::Arg::Sym(asm::SymRef::Name(symbol))
            }
            _ => return Err("global_asm! requires sym or const operands".into()),
        });
    }
    let positional = ops.iter().take_while(|op| op.name.is_none()).count() as u32;
    let strings: Vec<_> = strings.iter().map(String::as_str).collect();
    let pieces = asm::parse_template(&strings, &names, positional, ops.len() as u32, template.options & ASM_RAW != 0)?;
    Ok(AssemblyBlock { pieces, args, att: template.options & ASM_ATT_SYNTAX != 0, location })
}

fn assemble_crate(arch: KernelArch, blocks: &[AssemblyBlock]) -> Result<asm::Output, String> {
    let mut pieces = Vec::new();
    let mut args = Vec::new();
    let mut locations = Vec::new();
    let mut line = 1u32;
    for block in blocks {
        let header = match (arch, block.att) {
            (KernelArch::X86_64, true) => "\n.text\n.att_syntax\n",
            (KernelArch::X86_64, false) => "\n.text\n.intel_syntax noprefix\n",
            (KernelArch::Aarch64, _) => "\n.text\n",
        };
        line += header.matches('\n').count() as u32;
        locations.push((line, &block.location));
        pieces.push(asm::Piece::Text(header.into()));
        let base = args.len() as u32;
        for piece in &block.pieces {
            pieces.push(match piece {
                asm::Piece::Text(t) => { line += t.matches('\n').count() as u32; asm::Piece::Text(t.clone()) }
                asm::Piece::Op(i, m) => asm::Piece::Op(base + i, *m),
            });
        }
        args.extend_from_slice(&block.args);
    }
    asm::assemble(arch.asm(), asm::Format::Elf, asm::Kind::Object, &pieces, &args, false).map_err(|e| {
        let (first, file) = locations.iter().rev().find(|(first, _)| *first <= e.line).unwrap_or(&locations[0]);
        format!("{file}: global_asm! template line {}: {}", e.line.saturating_sub(*first) + 1, e.msg)
    })
}

// Until the JIT initializer fallback has a target-only mode, evaluate only
// initializers whose expression tree cannot read another static or call code.
fn literal_initializer(ast: &crate::ast::Ast, id: crate::ast::ExprId) -> bool {
    match ast.expr(id).kind() {
        ExprKind::Lit(_) => true,
        ExprKind::Paren(e) | ExprKind::Cast(e, _) | ExprKind::Unary(crate::ast::UnOp::Neg | crate::ast::UnOp::Not, e) => literal_initializer(ast, e),
        ExprKind::Array(elements) | ExprKind::Tuple(elements) => ast.list(elements).iter().all(|&e| literal_initializer(ast, e)),
        ExprKind::Binary(_, a, b) | ExprKind::Repeat(a, b) => literal_initializer(ast, a) && literal_initializer(ast, b),
        ExprKind::Struct(row) => {
            let r = ast.row(row);
            r.base.get().is_none() && !r.rest() && ast.list(r.fields()).iter().all(|f| literal_initializer(ast, f.expr))
        }
        _ => false,
    }
}

fn prepare_static(unit: &mut Unit, d: DefId) -> Result<u64, String> {
    if let Some(&address) = unit.statics.get(&d) { return Ok(address); }
    let expr = relax_types::const_eval::const_body(&unit.prog, d);
    let ast = &unit.prog.files[unit.prog.def(d).file as usize].ast;
    if !expr.is_some_and(|e| literal_initializer(ast, e)) {
        return Err(format!("{}: static requires target-only evaluation of nested initializers", unit.prog.def_path(d)));
    }
    let ty = unit.tcx.const_ty(&unit.prog, d).ok_or_else(|| format!("{}: static type unavailable", unit.prog.def_path(d)))?;
    let l = unit.layout_of(ty);
    let (size, align) = (u64::from(l.size), u64::from(l.align));
    let address = unit.rw_data(size.max(1), align.max(1));
    if !crate::ctfe::eval_into(unit, d, &[], address) {
        return Err(format!("{}: static initializer cannot be evaluated by target-independent CTFE", unit.prog.def_path(d)));
    }
    // Other audit roots can rediscover this static after an initializer fails.
    // Only publish its address once its bytes are valid.
    unit.statics.insert(d, address);
    unit.syms.insert_static_span(address, d, size);
    Ok(address)
}

fn symbol_name(unit: &Unit, id: u32) -> Result<String, String> {
    Ok(match unit.syms.kind(id).ok_or_else(|| format!("unknown RIR symbol {id}"))? {
        SymKind::Static(d) | SymKind::StaticAddr(d) => def_symbol(&unit.prog, d),
        SymKind::Data(_) | SymKind::Rw(_) => format!(".Ldata.{id}"),
        SymKind::Thunk(slot) => slot_symbol(unit, slot),
        SymKind::Foreign(n) => n,
        SymKind::Rt(name) if matches!(name, "memcpy" | "memset" | "memmove") => name.into(),
        SymKind::Site(_) => return Err("kernel panic-site metadata requires a target panic runtime".into()),
        kind => return Err(format!("kernel cannot bind JIT runtime symbol {kind:?}")),
    })
}

fn capture_data(unit: &Unit, id: u32, kind: &SymKind) -> Result<(asm::Output, Vec<u32>), String> {
    let start = unit.syms.addr(rir::Sym::new(id));
    let (len, align, mutable, section) = match *kind {
        SymKind::Static(d) | SymKind::StaticAddr(d) => {
            let ty = unit.tcx.const_ty(&unit.prog, d).ok_or("missing static type")?;
            let l = unit.layout_of(ty);
            let def = unit.prog.def(d);
            let mutable = matches!(unit.prog.files[def.file as usize].ast.item(def.item).kind, ItemKind::Static(true, _, _)) ||
                !unit.tcx.is_freeze(&unit.prog, crate::tcx::TypingEnv::fully_monomorphized(&unit.prog), ty);
            (u64::from(l.size), u64::from(l.align), mutable, attr(&unit.prog, d, "link_section"))
        }
        SymKind::Data(index) => {
            let (base, size, align, mutable) = unit.syms.obj_info(index).ok_or("unregistered data object")?;
            if base != start { return Err("data symbol does not name its registered start".into()); }
            (size, align, mutable, None)
        }
        SymKind::Rw(index) => {
            let (len, align) = unit.syms.rw_blocks.lock().unwrap_or_else(|e| e.into_inner()).get(index as usize).copied().ok_or("unknown mutable object")?;
            (len as u64, align as u64, true, None)
        }
        _ => return Err("expected data symbol".into()),
    };
    if start == 0 { return Err(format!("{} has no initializer image", symbol_name(unit, id)?)); }
    let mut bytes = unsafe { std::slice::from_raw_parts(start as *const u8, usize::try_from(len).map_err(|_| "data too large")?) }.to_vec();
    let mut fixups = Vec::new();
    let mut refs = Vec::new();
    let positions = crate::syms::pointer_offsets(unit, start, &bytes).ok_or_else(|| format!("unknown pointer layout in {}", symbol_name(unit, id).unwrap_or_default()))?;
    for off in positions {
        let i = off as usize;
        let word = bytes.get_mut(i..i + 8).ok_or("data relocation past end of object")?;
        let ptr = u64::from_le_bytes((&*word).try_into().unwrap());
        if ptr == 0 { continue; }
        // The general JIT provenance query can search loaded dynamic libraries.
        // Pointers in an artifact may resolve only to objects owned by this build.
        let dest = unit.syms.data_words(word).pop()
            .or_else(|| unit.static_sym_at(ptr))
            .or_else(|| unit.syms.rw_sym_at(ptr))
            .or_else(|| unit.thunk_slot(ptr).map(|slot| unit.syms.intern(SymKind::Thunk(slot), ptr)))
            .ok_or_else(|| format!("unregistered constant pointer in {} at +{off}", symbol_name(unit, id).unwrap_or_default()))?;
        fixups.push(asm::Fixup { section: 0, at: off, kind: asm::FixKind::Abs64, target: asm::Value::Sym(asm::SymRef::Name(symbol_name(unit, dest.id)?), dest.off) });
        refs.push(dest.id);
        word.fill(0);
    }
    let name = section.unwrap_or_else(|| if !mutable { ".rodata" } else if fixups.is_empty() && bytes.iter().all(|&b| b == 0) { ".bss" } else { ".data" }.into());
    let bss = name == ".bss" || name.starts_with(".bss.");
    if bss && (!fixups.is_empty() || bytes.iter().any(|&v| v != 0)) { return Err("nonzero initializer in BSS".into()); }
    let addr = asm::Def { name: symbol_name(unit, id)?, section: 0, offset: 0, global: true };
    Ok((asm::Output { sections: vec![asm::Section { name, bytes, exec: false, bss, align: u32::try_from(align).map_err(|_| "data alignment too large")? }], defs: vec![addr], fixups, seh: vec![] }, refs))
}

/// The host lowering path can execute promoted initializers. Check the places
/// where it can request one, before giving it a target body.
fn preflight_constants(unit: &mut Unit, body: &crate::typeck::Body) -> Result<(), String> {
    for (node, r) in body.res.iter().map(|(e, r)| (*e, r)).chain(body.pat_res.iter().map(|(p, r)| (*p | crate::typeck::PAT_KEY, r))) {
        let crate::typeck::Res::Def(d) = r else { continue; };
        let kind = unit.prog.def(*d).kind;
        if !matches!(kind, DefKind::Const | DefKind::AssocConst | DefKind::AnonConst) { continue; }
        let args = body.res_args.get(&node).copied().unwrap_or_default();
        let fallback = || format!("constant `{}` requires target-only initializer evaluation", unit.prog.def_path(*d));
        if kind != DefKind::Const || !unit.tcx.tys.list(args).is_empty() { return Err(fallback()); }
        if unit.consts.contains_key(&(*d, Vec::new())) { continue; }
        let env = crate::tcx::TypingEnv::fully_monomorphized(&unit.prog);
        let ty = unit.tcx.const_ty(&unit.prog, *d).ok_or_else(fallback)?;
        if !matches!(unit.tcx.tys.kind(ty), crate::types::TyKind::Int(_) | crate::types::TyKind::Bool | crate::types::TyKind::Char) { return Err(fallback()); }
        let value = relax_types::const_eval::fold_without_execution(&unit.tcx, &unit.prog, env, *d)
            .and_then(Result::ok).and_then(|v| v.try_to_leaf()).ok_or_else(fallback)?;
        let layout = unit.layout_of(ty);
        if u32::from(value.size()) != layout.size { return Err(fallback()); }
        let bytes = value.to_bits(value.size()).to_le_bytes();
        let address = unit.data(&bytes[..value.size() as usize], u64::from(layout.align), crate::syms::DataKind::Typed(ty));
        unit.put_const(*d, vec![], address);
    }
    let ast = &unit.prog.files[body.file as usize].ast;
    fn place(unit: &Unit, b: &crate::typeck::Body, ast: &crate::ast::Ast, id: crate::ast::ExprId) -> bool {
        match ast.expr(id).kind() {
            ExprKind::Path(_) => match b.res.get(&id.0) {
                Some(crate::typeck::Res::Local(_)) => true,
                Some(crate::typeck::Res::Def(d)) => matches!(unit.prog.def(*d).kind, DefKind::Static | DefKind::ForeignStatic),
                _ => false,
            },
            ExprKind::Unary(crate::ast::UnOp::Deref, _) => true,
            ExprKind::Field(base, _) | ExprKind::TupleField(base, _) | ExprKind::Index(base, _) | ExprKind::Paren(base) => place(unit, b, ast, base),
            _ => false,
        }
    }
    if !body.struct_defaults.is_empty() || !body.pat_bind_ref.is_empty() {
        return Err("struct field defaults or reference patterns require target-only constant evaluation".into());
    }
    for p in body.pat_local.keys() {
        if matches!(ast.pat(crate::ast::PatId(*p)), crate::ast::Pat::Ident { by_ref: true, .. }) {
            return Err("reference pattern requires target-only constant promotion".into());
        }
    }
    for i in 0..body.expr_ty.len() {
        if !body.expr_typed.get(i) { continue; }
        let e = body.expr_at(i);
        let base = match ast.expr(e).kind() {
            ExprKind::ConstBlock(_) => return Err("inline const requires target-only constant evaluation".into()),
            ExprKind::AddrOf(_, _, base) | ExprKind::Field(base, _) | ExprKind::TupleField(base, _) | ExprKind::Index(base, _) => base,
            ExprKind::MethodCall(base, _) if body.methods.get(&e.0).is_some_and(|m| m.autoref == 1) => base,
            _ => continue,
        };
        if !place(unit, body, ast, base) { return Err("borrow or projection of temporary requires target-only constant promotion".into()); }
    }
    Ok(())
}

// A foreign symbol operand is already symbolic in target-explicit assembly.
// An ordinary foreign reference still goes through Unit::foreign_sym. Record
// operand expression IDs so another use of the same symbol is checked.
fn preflight_foreign(unit: &Unit, body: &crate::typeck::Body) -> Result<(), String> {
    let foreign: Vec<_> = body.res.iter().filter_map(|(e, r)| match r {
        crate::typeck::Res::Def(d) if matches!(unit.prog.def(*d).kind, DefKind::ForeignStatic | DefKind::ForeignFn) => Some((*e, *d)),
        _ => None,
    }).collect();
    if foreign.is_empty() { return Ok(()); }
    let file = &unit.prog.files[body.file as usize];
    let ast = &file.ast;
    let mut operands = BTreeSet::new();
    let mut calls = BTreeSet::new();
    for i in 0..body.expr_ty.len() {
        if !body.expr_typed.get(i) { continue; }
        match ast.expr(body.expr_at(i)).kind() {
            ExprKind::Mac(r) => {
                let m = ast.row(r);
                if m.args == NO_MAC_ARGS || !ast.segs(m.path.segs).last().is_some_and(|s| matches!(file.seg_text(*s), "asm" | "naked_asm")) { continue; }
                if let Some(spec) = ast.mac_arg(m.args).asm.get() {
                    operands.extend(ast.list(spec.ops).iter().filter(|op: &&AsmOp| op.dir == AsmDir::Sym)
                        .filter_map(|op| op.input.get().map(|x| x.0)));
                }
            }
            ExprKind::Call(callee, _) => { calls.insert(callee.0); }
            _ => {}
        }
    }
    for (at, d) in foreign {
        if operands.contains(&at) { continue; }
        if calls.contains(&at) && unit.tcx.fn_item_sig(&unit.prog, d).is_some_and(|s| s.header.abi == crate::types::Abi::RelaxIntrinsic || s.rustc_intrinsic()) {
            if unit.prog.name(d).strip_prefix("rust_").is_some_and(|op| matches!(op, "alloc" | "alloc_zeroed" | "realloc" | "dealloc" | "loader_alloc" | "loader_alloc_zeroed" | "loader_dealloc")) {
                return Err("allocator intrinsic requires the target kernel's allocator shim".into());
            }
            continue;
        }
        return Err(format!("ordinary extern `{}` needs target-symbol lowering before host-library lookup", crate::global_asm::foreign_link_name(&unit.prog, d)));
    }
    Ok(())
}

fn audit_mir(unit: &Unit, body: &crate::typeck::Body, instance: &FnKey) -> Result<(), String> {
    use relax_types::borrowck::body::{BodyKind, CheckedBody};
    use relax_types::mir::{build, validate};
    use crate::tcx::{EvalCx, EvalState, RecursionLimit, TypingEnv, TypingMode};
    let owner = match *instance {
        FnKey::Inst(d, _) => CheckedBody::item(&unit.prog, d).ok_or("missing MIR function owner")?,
        FnKey::Closure(_, e, _) => CheckedBody { owner: body.def, kind: BodyKind::Closure(crate::ast::ExprId(e)) },
        _ => return Err("unsupported MIR owner".into()),
    };
    let _scratch = unit.tcx.tys.enter_scratch();
    let env = TypingEnv { limit: RecursionLimit::for_item(&unit.prog, body.def),
        param_env: body.param_env.unwrap_or_default(), mode: TypingMode::borrowck(&unit.tcx, &unit.prog, body.def) };
    let state = EvalState::new();
    let eval = EvalCx::new(&unit.prog, &unit.tcx, env, &state);
    let root = build::BuildRoot::new(build::BuildCx { prog: &unit.prog, tcx: &unit.tcx, env, eval: &eval }, body)?;
    let mir = build::build_mir(&root, owner).map_err(|e| format!("{:?} at {:?}", e.reason, e.span))?;
    let errors = validate::validate(&mir, &unit.tcx);
    if errors.is_empty() { Ok(()) } else { Err(format!("{errors:?}")) }
}

fn lower_instance(unit: &mut Unit, spec: &KernelBuildSpec, id: u32, audit: bool, report: &mut KernelAuditReport) -> Result<(String, standalone::AotObject), String> {
    let key = unit.fns[id as usize].key.clone();
    let plain = match key { FnKey::Plain(base) => unit.fns[base as usize].key.clone(), key => key };
    let (body, section) = match &plain {
        FnKey::Inst(d, args) => {
            let b = crate::typeck::try_codegen_body(&unit.prog, &unit.tcx, *d, args).ok_or("cannot monomorphize function")?;
            (b, attr(&unit.prog, *d, "link_section").unwrap_or_else(|| ".text".into()))
        },
        FnKey::Closure(file, _, parent) => (unit.body_of(*parent, *file).cloned().ok_or("missing closure parent")?, ".text".into()),
        _ => return Err(format!("unsupported kernel function instance {plain:?}")),
    };
    if let Some(e) = body.errors.first() { return Err(e.clone()); }
    report.functions_typechecked += 1;
    if audit {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| audit_mir(unit, &body, &plain)));
        match result {
            Ok(Ok(())) => report.functions_built_mir += 1,
            Ok(Err(reason)) => report.mir_diagnostics.push(format!("{}: {reason}", unit.fns[id as usize].name)),
            Err(error) if crate::preempt::is_cancelled(&*error) => std::panic::resume_unwind(error),
            Err(_) => report.mir_diagnostics.push(format!("{}: analysis MIR query unwound", unit.fns[id as usize].name)),
        }
    }
    preflight_constants(unit, &body)?;
    preflight_foreign(unit, &body)?;
    let statics: BTreeSet<_> = body.res.values().filter_map(|r| match r {
        crate::typeck::Res::Def(d) if unit.prog.def(*d).kind == DefKind::Static => Some(d.0), _ => None,
    }).collect();
    for d in statics { prepare_static(unit, DefId(d))?; }
    let mut lcx = crate::lower::Lcx::new(unit, &body, unit.fns[id as usize].name.to_string(), id);
    lcx.asm_target = Some((spec.arch.asm(), asm::Format::Elf));
    lcx.fold = false;
    match plain {
        FnKey::Inst(d, _) => lcx.lower_fn_body(d),
        FnKey::Closure(_, ce, _) => lcx.lower_closure_body(ce),
        _ => unreachable!(),
    }
    lcx.finish();
    if let Some(e) = lcx.errors.first() { return Err(e.clone()); }
    let closures = !lcx.new_closures.is_empty();
    let mut func = lcx.f;
    if closures { unit.put_body(id, body); }
    report.functions_lowered += 1;
    let object = standalone::compile_o3_for(&unit.prog.session.options, &mut func, spec.arch.emitter())?;
    report.functions_emitted_o3 += 1;
    Ok((section, object))
}

#[derive(Clone, Copy)]
enum Needed { Function(u32), Symbol(u32) }

fn prepare(session: &Arc<crate::Session>, spec: &KernelBuildSpec, audit: bool, report: &mut KernelAuditReport) -> Result<linker::Inputs, String> {
    if spec.arch == KernelArch::X86_64 && spec.format == KernelFormat::Arm64LinuxImage {
        return Err("Linux Image requires an AArch64 target".into());
    }
    if session.options.no_codegen { return Err("kernel emission disabled by no_codegen".into()); }
    let mut options = session.options.clone();
    options.check_target = crate::options::CheckTarget::Host;
    options.check_windows = false;
    options.cfgs.clear();
    options.target = spec.arch.triple().into();
    options.unwind = false;
    options.const_fuel = false;
    options.ctfe = crate::options::Ctfe::On;
    options.tyck_ahead = false;
    // A standalone image always uses the complete optimizing pipeline.
    options.opt.clear();
    let session = Arc::new(crate::Session { options, runtime: session.runtime.clone() });
    let (mut prog, core, root) = load_graph(&session, spec)?;
    report.functions_parsed = prog.defs.iter().filter(|d| matches!(d.kind, DefKind::Fn | DefKind::AssocFn)).count();
    report.gaps.extend(prog.errors.iter().map(|e| format!("resolve: {e}")));
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    report.gaps.extend(tcx.errors.iter().map(|e| format!("collect: {e}")));
    if !audit && !report.gaps.is_empty() { return Err(report.gaps.join("\n")); }
    // Module assembly belongs to the target linker. The JIT unit must never
    // try to place these blocks in host executable memory during a lookup.
    let blocks = std::mem::take(&mut prog.global_asms);
    let mut unit = Unit::new(prog, tcx, core.unwrap_or(root));
    unit.aux = true;
    unit.tier1 = None;
    // A type query must never run a target const initializer on the build host.
    unit.tcx.const_eval_provider = None;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crate::owner::call(crate::owner::Class::Program, || compile_unit(&mut unit, &blocks, spec, audit, report))
    }));
    // This unit owns no running code. Reclaim its reservations without stopping
    // borrow checking or invalidating the host application's unit.
    unsafe { crate::jit::retire_unit(&mut *unit) };
    result.unwrap_or_else(|p| {
        let message = p.downcast_ref::<String>().map(String::as_str).or_else(|| p.downcast_ref::<&str>().copied()).unwrap_or("compiler query unwound");
        Err(format!("kernel compilation failed: {message}"))
    })
}

fn compile_unit(unit: &mut Unit, blocks: &[(u32, crate::ast::ItemId, u32)], spec: &KernelBuildSpec, audit: bool, report: &mut KernelAuditReport) -> Result<linker::Inputs, String> {
    let mut input = linker::Inputs::default();
    let mut required = BTreeSet::from([spec.entry_symbol.clone()]);
    let mut failed_asm_crates = BTreeSet::new();
    let mut crates = BTreeMap::<u32, Vec<AssemblyBlock>>::new();
    for &(file, item, module) in blocks {
        let f = &unit.prog.files[file as usize];
        let (line, col) = f.line_col(f.ast.item(item).lo);
        let location = format!("{}:{line}:{col}", unit.prog.file_paths[file as usize]);
        let krate = unit.prog.mods[module as usize].krate;
        let block = if unit.prog.session.options.no_asm { Err("assembly disabled by session".into()) }
            else { gather_block(unit, file, item, module, location.clone()) };
        match block {
            Ok(block) => crates.entry(krate).or_default().push(block),
            Err(e) => {
                report.gaps.push(format!("{location}: global_asm!: {e}"));
                report.asm_blocks_failed += 1;
                failed_asm_crates.insert(krate);
            }
        }
    }
    let mut add_object = |object: asm::Output| {
        for fix in &object.fixups {
            if let asm::Value::Sym(asm::SymRef::Name(name), _) = &fix.target { required.insert(name.clone()); }
        }
        input.objects.push(object);
    };
    for (krate, blocks) in crates {
        match assemble_crate(spec.arch, &blocks) {
            Ok(object) => {
                add_object(object);
                report.asm_blocks_assembled += blocks.len();
            }
            Err(e) => {
                report.gaps.push(e);
                failed_asm_crates.insert(krate);
                if audit && blocks.len() > 1 {
                    // Preserve the crate-level failure. Probe the independent blocks to
                    // find more assembler gaps and Rust roots in the same audit.
                    for block in &blocks {
                        match assemble_crate(spec.arch, std::slice::from_ref(block)) {
                            Ok(o) => { add_object(o); report.asm_blocks_assembled += 1; }
                            Err(e) => { report.gaps.push(e); report.asm_blocks_failed += 1; }
                        }
                    }
                } else { report.asm_blocks_failed += blocks.len(); }
            }
        }
    }
    input.asm_blocks = report.asm_blocks_assembled;
    let mut queue = VecDeque::new();
    let mut exports = BTreeMap::<String, Vec<DefId>>::new();
    let probe_sources = audit && !report.gaps.is_empty();
    for di in 0..unit.prog.defs.len() {
        let d = DefId(di as u32);
        let def = unit.prog.def(d);
        let function = matches!(def.kind, DefKind::Fn | DefKind::AssocFn);
        if !function && def.kind != DefKind::Static { continue; }
        let name = def_symbol(&unit.prog, d);
        if attr(&unit.prog, d, "no_mangle").is_some() || attr(&unit.prog, d, "export_name").is_some() {
            exports.entry(name.clone()).or_default().push(d);
        }
        let kept = match def.kind {
            DefKind::Fn | DefKind::AssocFn => attr(&unit.prog, d, "panic_handler").is_some() ||
                (probe_sources && !matches!(unit.prog.syms.str(unit.prog.crates[def.krate as usize].name), "core" | "alloc")
                    && unit.tcx.fn_item_sig(&unit.prog, d).is_some_and(|s| s.n_generics == 0)
                    && unit.prog.fn_body(def.file, def.item).is_ok_and(|b| b.is_some())) ||
                (audit && failed_asm_crates.contains(&def.krate) && (attr(&unit.prog, d, "no_mangle").is_some() || attr(&unit.prog, d, "export_name").is_some())),
            _ => attr(&unit.prog, d, "global_allocator").is_some() || attr(&unit.prog, d, "used").is_some(),
        };
        if !required.contains(&name) && !kept { continue; }
        if function {
            let slot = unit.fn_id(FnKey::Inst(d, Vec::new()));
            queue.push_back(Needed::Function(slot));
        } else {
            match prepare_static(unit, d) {
                Ok(address) => queue.push_back(Needed::Symbol(unit.syms.intern(SymKind::Static(d), address).id)),
                Err(e) => report.gaps.push(e),
            }
        }
    }
    let mut slots = BTreeSet::new();
    let mut symbols = BTreeSet::new();
    let mut data_names = BTreeMap::new();
    while let Some(needed) = queue.pop_front() {
        let result = match needed {
            Needed::Function(id) => {
                if !slots.insert(id) { continue; }
                let name = slot_symbol(unit, id);
                input.slots.insert(id, name.clone());
                lower_instance(unit, spec, id, audit, report).map(|(section, object)| {
                    for r in &object.relocs {
                        if r.kind == rir::RelocKind::Note { continue; }
                        match r.target {
                            rir::Reloc::Sym(s) => queue.push_back(Needed::Symbol(s.id)),
                            rir::Reloc::Slot(id) | rir::Reloc::Thunk(id) | rir::Reloc::Call(id) | rir::Reloc::Body(id) => queue.push_back(Needed::Function(id)),
                            _ => {}
                        }
                    }
                    input.functions.push((name, section, object));
                }).map_err(|e| format!("{}: {e}", unit.fns[id as usize].name))
            }
            Needed::Symbol(id) => {
                if !symbols.insert(id) { continue; }
                symbol_name(unit, id).and_then(|name| {
                    input.rir_symbols.insert(id, name.clone());
                    let kind = unit.syms.kind(id).ok_or("missing symbol")?;
                    match kind {
                        SymKind::Static(_) | SymKind::StaticAddr(_) | SymKind::Data(_) | SymKind::Rw(_) => {
                            let address = unit.syms.addr(rir::Sym::new(id));
                            match data_names.entry(name) {
                                std::collections::btree_map::Entry::Vacant(entry) => {
                                    let (obj, refs) = capture_data(unit, id, &kind)?;
                                    input.objects.push(obj);
                                    queue.extend(refs.into_iter().map(Needed::Symbol));
                                    entry.insert(address);
                                }
                                std::collections::btree_map::Entry::Occupied(entry) if *entry.get() != address => {
                                    return Err(format!("duplicate kernel data symbol `{}`", entry.key()));
                                }
                                _ => {}
                            }
                        }
                        SymKind::Thunk(slot) => queue.push_back(Needed::Function(slot)),
                        SymKind::Foreign(_) | SymKind::Rt(_) => {
                            if let Some(defs) = exports.get(&name) {
                                let [d] = defs.as_slice() else { return Err(format!("duplicate kernel export `{name}`")); };
                                if unit.prog.def(*d).kind == DefKind::Static {
                                    let address = prepare_static(unit, *d)?;
                                    queue.push_back(Needed::Symbol(unit.syms.intern(SymKind::Static(*d), address).id));
                                } else {
                                    queue.push_back(Needed::Function(unit.fn_id(FnKey::Inst(*d, vec![]))));
                                }
                            }
                        }
                        _ => {}
                    }
                    Ok(())
                })
            }
        };
        if let Err(e) = result {
            report.gaps.push(e);
            if !audit { break; }
        }
    }
    unit.flush_query_errors(true);
    report.gaps.extend(unit.errors.iter().cloned());
    Ok(input)
}

pub fn compile_kernel_o3(session: &Arc<crate::Session>, spec: &KernelBuildSpec) -> Result<KernelArtifact, String> {
    let mut report = KernelAuditReport::default();
    let input = prepare(session, spec, false, &mut report)?;
    if !report.gaps.is_empty() { return Err(report.gaps.join("\n")); }
    linker::link(spec, input)
}

/// Walk the same target graph as the build and keep independent diagnostics.
/// An unassembled entry can obscure the entire call graph. In that case also
/// probe concrete function definitions in the application and its explicit dependencies.
pub fn audit_kernel_crate(session: &Arc<crate::Session>, spec: &KernelBuildSpec) -> KernelAuditReport {
    let mut report = KernelAuditReport::default();
    let outcome = prepare(session, spec, true, &mut report).and_then(|input| linker::link(spec, input).map(|_| ()));
    if let Err(err) = outcome { report.gaps.push(err); }
    report.mir_diagnostics.sort();
    report.mir_diagnostics.dedup();
    report.gaps.sort();
    report.gaps.dedup();
    report
}
