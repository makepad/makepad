//! The link sections of an ahead-of-time image, planned from the program alone: the same plan for
//! a target on every host. An emitter places each section as one block, resolves a bound to that
//! block's start or end, and writes the constructor table the platform's start code runs.
//!
//! A plan covers what the program crate links, by the linker's rules for the target's object
//! format (`SectionFormat`), as the JIT lays out the same sections for its host (sections.rs).
//! What an image could not honour is an error, never left out: a terminator table, a constructor
//! that takes arguments, a name the format has no section for, a static whose type has no layout.
#![forbid(unsafe_code)]

use super::{bound_of, group_of, item_section, linked_crates, plain_ctor, startup_of, written_link_name, SectionFormat, Startup};
use crate::ast::ItemId;
use crate::jit::Unit;
use crate::layout::Layout;
use crate::parser::ParsedFile;
use crate::program::{DefId, DefKind};
use crate::tcx::TypingEnv;
use crate::types::{TyId, TyKind};
use std::collections::{BTreeMap, BTreeSet, HashSet};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum AotSectionKind {
    /// A table the program reads itself, between the section's bounds or its COFF markers.
    Data,
    /// A constructor table, run before the program's entry (`AotSectionPlan::ctors`).
    InitArray,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct AotSectionMember {
    pub(crate) def: DefId,
    /// The `#[link_section]` as written.
    pub(crate) raw_section: String,
    /// From the section's start.
    pub(crate) offset: u64,
    pub(crate) size: u64,
    pub(crate) align: u64,
    pub(crate) used: bool,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct AotOutputSection {
    /// Mach-O's `segment,section`, ELF's whole name, COFF's name before `$`.
    pub(crate) group: String,
    pub(crate) kind: AotSectionKind,
    pub(crate) align: u64,
    pub(crate) size: u64,
    /// In layout order.
    pub(crate) members: Vec<AotSectionMember>,
    /// The foreign statics that name the section's start, and its end. A section that only its
    /// bounds name is empty: both are one address.
    pub(crate) start_bounds: Vec<DefId>,
    pub(crate) end_bounds: Vec<DefId>,
}

/// A static of fn pointers the start code calls, in their order in the static.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct AotCtorEntry {
    pub(crate) def: DefId,
    pub(crate) rank: u32,
    pub(crate) key: String,
    pub(crate) raw_section: String,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct AotSectionPlan {
    pub(crate) format: SectionFormat,
    /// By group name.
    pub(crate) sections: Vec<AotOutputSection>,
    /// In the order they run, across ELF's `.preinit_array`, `.init_array.<priority>` and
    /// `.init_array`.
    pub(crate) ctors: Vec<AotCtorEntry>,
    /// The `#[used]` statics, in a link section or not.
    pub(crate) used_roots: Vec<DefId>,
}

impl AotSectionPlan {
    /// The statics an image keeps though no code names them, in definition order: the `#[used]`
    /// ones, the constructors, and every member of a section that has a `#[used]` member or a
    /// bound. A section outside these is still one block: code that names one of its members
    /// needs them all.
    pub(crate) fn retained_roots(&self) -> Vec<DefId> {
        let mut roots: BTreeSet<DefId> = self.used_roots.iter().copied().chain(self.ctors.iter().map(|c| c.def)).collect();
        for s in &self.sections {
            if !s.start_bounds.is_empty() || !s.end_bounds.is_empty() || s.members.iter().any(|m| m.used) {
                roots.extend(s.members.iter().map(|m| m.def));
            }
        }
        roots.into_iter().collect()
    }
}

/// Whether static `item` is `#[used]`, or `#[used(linker)]` or `#[used(compiler)]`: which of the
/// two keeps it does not matter to an image Relax both compiles and links.
pub(crate) fn item_used(f: &ParsedFile, item: ItemId) -> bool {
    f.ast.list(f.ast.item(item).attrs).iter().any(|a| {
        let (lo, hi) = (a.toks.lo, a.toks.hi);
        hi > lo && f.tok_text(lo) == "used"
            && (hi == lo + 1 || hi == lo + 4 && f.tok_text(lo + 1) == "(" && matches!(f.tok_text(lo + 2), "linker" | "compiler"))
    })
}

/// The `#[link_section]` of static `item`, also as `#[unsafe(link_section = "..")]` (edition
/// 2024's only form, which the JIT does not read). Err: it is no string literal.
fn written_section(f: &ParsedFile, item: ItemId) -> Result<Option<String>, String> {
    if let Some(s) = item_section(f, item) {
        return Ok(Some(s));
    }
    for a in f.ast.list(f.ast.item(item).attrs) {
        let (lo, hi) = (a.toks.lo, a.toks.hi);
        if hi < lo + 3 || f.tok_text(lo) != "unsafe" || f.tok_text(lo + 2) != "link_section" {
            continue;
        }
        // `unsafe ( link_section = ".." )`
        if hi != lo + 6 || f.tok_text(lo + 3) != "=" || !f.tok_text(lo + 4).ends_with(['"', '#']) {
            return Err("has an `unsafe(link_section)` that is not one string literal".into());
        }
        return Ok(Some(crate::lit::unescape_str(f.tok_text(lo + 4))));
    }
    Ok(None)
}

/// The place (rank, key) section `raw` has in the order the start code runs constructor tables
/// (None: it runs nothing there). Err: why no image of `format` can hold the section.
fn startup(format: SectionFormat, raw: &str) -> Result<Option<(u32, String)>, String> {
    let run = match startup_of(format, raw) {
        Some(Startup::Refuse(why)) => return Err(format!("{why}, which no Relax image runs")),
        Some(Startup::Run(rank, key)) => Some((rank, key)),
        None => None,
    };
    if raw.contains('\0') || group_of(format, raw).is_empty() {
        return Err("it names no section".into());
    }
    match format {
        SectionFormat::MachO => check_macho(raw, run.is_some())?,
        // ld and the C runtime run these too, in an order their names do not tell
        SectionFormat::Elf if run.is_none() && (raw.starts_with(".init_array") || raw.starts_with(".preinit_array")) => {
            return Err("a constructor table without a priority number".into());
        }
        SectionFormat::Coff if run.is_none() && group_of(format, raw) == ".CRT" => {
            return Err("a table of the C runtime's other than its constructors".into());
        }
        SectionFormat::Elf | SectionFormat::Coff => {}
    }
    Ok(run)
}

/// Checks Mach-O's `segment,section[,type[,attributes]]`. `ctors`: the section is named as the
/// constructor table, which dyld runs for its type: the linker gives it that one in these segments.
fn check_macho(raw: &str, ctors: bool) -> Result<(), String> {
    let mut fields = raw.split(',').map(str::trim);
    let (Some(segment), Some(section)) = (fields.next(), fields.next()) else {
        return Err("Mach-O names a section `segment,section`".into());
    };
    for (what, name) in [("segment", segment), ("section", section)] {
        if !(1..=16).contains(&name.len()) {
            return Err(format!("Mach-O's {what} name `{name}` is {} bytes long, not 1 to 16", name.len()));
        }
    }
    if ctors && !matches!(segment, "__DATA" | "__DATA_CONST") {
        return Err("a constructor table outside __DATA and __DATA_CONST, which dyld does not run".into());
    }
    match fields.next() {
        None | Some("") => Ok(()),
        Some("regular") if !ctors => Ok(()),
        Some("mod_init_funcs") if ctors => Ok(()),
        Some(other) => Err(format!("Mach-O's section type `{other}` is not what Relax lays out there")),
    }
}

/// Plans the link sections of the image whose program crate is `root`, for `format`. Err: every
/// static it cannot place, each with its reason.
///
/// Only opened definitions are planned. A body that declares statics is opened by the load, so
/// lowering adds no member; a program that loads further modules later is planned again.
pub(crate) fn plan_aot_sections(u: &Unit, root: u32, format: SectionFormat) -> Result<AotSectionPlan, Vec<String>> {
    let prog = &u.prog;
    if prog.ptr_bytes == 4 {
        return Err(vec!["a wasm32 program's link sections are custom sections, not memory: they have no plan".into()]);
    }
    let linked = linked_crates(prog, root);
    let current: HashSet<u32> = prog.mods.iter().map(|m| m.file).collect();
    let mut sections: BTreeMap<String, AotOutputSection> = BTreeMap::new();
    let (mut ctors, mut used_roots, mut errors) = (Vec::new(), Vec::new(), Vec::new());
    for (i, def) in prog.defs.iter().enumerate() {
        if !matches!(def.kind, DefKind::Static | DefKind::ForeignStatic) || !linked[def.krate as usize] || !current.contains(&def.file) {
            continue;
        }
        let d = DefId(i as u32);
        let f = &prog.files[def.file as usize];
        let mut refuse = |why: String| errors.push(format!("{}: static `{}` {why}", u.pos_str(def.file, f.ast.item(def.item).lo), prog.def_path(d)));
        if def.kind == DefKind::ForeignStatic {
            let Some((raw, end)) = bound_of(format, &written_link_name(u, d)) else { continue };
            match startup(format, &raw) {
                Ok(run) => {
                    let s = section_of(&mut sections, format, &raw, run.is_some());
                    if end { s.end_bounds.push(d) } else { s.start_bounds.push(d) }
                }
                Err(why) => refuse(format!("bounds link section `{raw}`: {why}")),
            }
            continue;
        }
        let used = item_used(f, def.item);
        if used {
            used_roots.push(d);
        }
        let raw = match written_section(f, def.item) {
            Ok(Some(raw)) => raw,
            Ok(None) => continue,
            Err(why) => {
                refuse(why);
                continue;
            }
        };
        let run = match startup(format, &raw) {
            Ok(run) => run,
            Err(why) => {
                refuse(format!("is in link section `{raw}`: {why}"));
                continue;
            }
        };
        let Some((t, l)) = static_layout(u, d) else {
            refuse(format!("is in link section `{raw}`, but its type has no layout"));
            continue;
        };
        if run.is_some() && !plain_ctor(u, t) {
            refuse(format!("is in link section `{raw}`, a constructor table, but is not a fn pointer taking nothing (or an array of them)"));
            continue;
        }
        section_of(&mut sections, format, &raw, run.is_some()).members.push(AotSectionMember {
            def: d, raw_section: raw.clone(), offset: 0, size: l.size as u64, align: (l.align as u64).max(1), used,
        });
        if let Some((rank, key)) = run {
            ctors.push(AotCtorEntry { def: d, rank, key, raw_section: raw });
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    // both sorts are stable: definition order stands for the link order where names do not tell
    ctors.sort_by(|a, b| (a.rank, &a.key).cmp(&(b.rank, &b.key)));
    let mut sections: Vec<_> = sections.into_values().collect();
    for s in &mut sections {
        if format == SectionFormat::Coff {
            s.members.sort_by(|a, b| a.raw_section.cmp(&b.raw_section));
        }
        // an empty table is read as an empty slice, whose start is aligned too
        s.align = if s.members.is_empty() { prog.ptr_bytes as u64 } else { 1 };
        for m in &mut s.members {
            m.offset = s.size.next_multiple_of(m.align);
            s.size = m.offset + m.size;
            s.align = s.align.max(m.align);
        }
    }
    Ok(AotSectionPlan { format, sections, ctors, used_roots })
}

/// Static `d`'s type and layout. None where `layout_of` answers with another size than the
/// static's: nothing for an erroneous type or an array length without a value, less for 4 GiB and up.
fn static_layout(u: &Unit, d: DefId) -> Option<(TyId, &'static Layout)> {
    let tys = &u.tcx.tys;
    let t = u.tcx.normalize_erasing_regions(&u.prog, TypingEnv::fully_monomorphized(&u.prog), u.tcx.const_ty(&u.prog, d)?);
    let mut element = t;
    while let TyKind::Array(e, n) = tys.kind(element) {
        n.try_to_target_usize(tys)?;
        element = *e;
    }
    if tys.has_error(t) {
        return None;
    }
    let l = u.layout_of(t);
    (l.size != u32::MAX).then_some((t, l))
}

/// The section `raw` lands in, opened by the first static that names it. `ctors`: the start code
/// runs it (`startup`), which is the same for every name of one section.
fn section_of<'a>(sections: &'a mut BTreeMap<String, AotOutputSection>, format: SectionFormat, raw: &str, ctors: bool) -> &'a mut AotOutputSection {
    let group = group_of(format, raw).into_owned();
    sections.entry(group.clone()).or_insert_with(|| AotOutputSection {
        group,
        kind: if ctors { AotSectionKind::InitArray } else { AotSectionKind::Data },
        align: 1,
        size: 0,
        members: Vec::new(),
        start_bounds: Vec::new(),
        end_bounds: Vec::new(),
    })
}

/// The layout and the ELF file of a hosted static image (`aot_resident`): segments by access,
/// one output section per section name, the thread-local template, and the section headers tools
/// and the kernel find the image's tables by.
#[cfg(feature = "cross-backends")]
pub(crate) mod image {
    use crate::aot_kernel::linker::{family, is_zero};
    use relax_backend::asm;
    use std::collections::{BTreeMap, BTreeSet};

    /// The OS-specific `p_flags` bit of the segments the kernel loads before the entry runs. The
    /// others are paged in on demand (os/core/src/lz4_boot.rs `PF_MAKEPAD_HOT`).
    pub(crate) const PF_MAKEPAD_HOT: u32 = 0x0010_0000;
    const PF_X: u32 = 1;
    const PF_W: u32 = 2;
    const PF_R: u32 = 4;
    const PT_LOAD: u32 = 1;
    const PT_TLS: u32 = 7;
    const PT_GNU_STACK: u32 = 0x6474_e551;

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub(crate) enum Machine { X86_64, Aarch64 }

    impl Machine {
        fn elf(self) -> u16 {
            match self { Self::X86_64 => 62, Self::Aarch64 => 183 }
        }
        /// Every segment's alignment: the largest page size the target's kernels map with.
        pub(crate) fn segment_align(self) -> u64 {
            match self { Self::X86_64 => 0x1000, Self::Aarch64 => 0x1_0000 }
        }
        /// The segments in address order. On ARM64 the hot ones lead the file, which the kernel
        /// reads in order up to the last of them.
        fn segments(self) -> &'static [(Part, u32)] {
            const HOT: u32 = PF_MAKEPAD_HOT;
            match self {
                Self::X86_64 => &[(Part::Text, PF_R | PF_X), (Part::Rodata, PF_R), (Part::Data, PF_R | PF_W)],
                Self::Aarch64 => &[
                    (Part::Text, PF_R | PF_X | HOT), (Part::Rodata, PF_R | HOT), (Part::Data, PF_R | PF_W | HOT),
                    (Part::ColdText, PF_R | PF_X), (Part::ColdRodata, PF_R),
                ],
            }
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
    enum Part { Text, Rodata, Data, ColdText, ColdRodata }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub(crate) struct Segment {
        pub(crate) flags: u32,
        pub(crate) address: u64,
        pub(crate) offset: u64,
        pub(crate) filesz: u64,
        pub(crate) memsz: u64,
    }

    #[derive(Clone, PartialEq, Eq, Debug)]
    pub(crate) struct OutputSection {
        pub(crate) name: String,
        /// None: thread-locals that are all zero, in an image with nothing in that segment.
        segment: Option<usize>,
        pub(crate) address: u64,
        pub(crate) size: u64,
        pub(crate) align: u64,
        kind: u32,
        flags: u64,
    }

    /// The template of the image's thread-locals: `filesz` initialized bytes, then zeros.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub(crate) struct Tls {
        pub(crate) address: u64,
        pub(crate) filesz: u64,
        pub(crate) memsz: u64,
        pub(crate) align: u64,
    }

    impl Tls {
        /// The offset from the thread pointer of the thread-local at `address` of the template.
        /// x86-64 (variant II): the block ends at the thread pointer, rounded up. ARM64 (variant
        /// I): it starts past the two words the thread pointer names.
        pub(crate) fn offset(&self, machine: Machine, address: u64) -> Result<i64, String> {
            let end = self.address.checked_add(self.memsz).and_then(|e| e.checked_next_multiple_of(self.align)).ok_or("thread-locals overflow")?;
            let offset = match machine {
                Machine::X86_64 => address as i64 - end as i64,
                Machine::Aarch64 => (16u64.next_multiple_of(self.align) + (address - self.address)) as i64,
            };
            // the code adds a signed 32-bit offset
            i32::try_from(offset).map(i64::from).map_err(|_| "thread-locals exceed 2 GiB".into())
        }
    }

    pub(crate) struct Layout {
        /// Per object, of its sections.
        pub(crate) addresses: Vec<Vec<u64>>,
        pub(crate) segments: Vec<Segment>,
        pub(crate) sections: Vec<OutputSection>,
        pub(crate) tls: Option<Tls>,
        /// The end of the last section, and of its page.
        pub(crate) end: u64,
        pub(crate) mapped_end: u64,
    }

    impl Layout {
        pub(crate) fn section(&self, name: &str) -> Option<&OutputSection> {
            self.sections.iter().find(|s| s.name == name)
        }
    }

    /// What the caller knows of the objects' sections that they do not say.
    pub(crate) struct Traits<'a> {
        /// Objects used only by code that no boot runs.
        pub(crate) cold: &'a BTreeSet<usize>,
        /// Named sections with a mutable member.
        pub(crate) writable: &'a BTreeSet<String>,
        /// The section that describes the laid-out code. It comes after all of it, and its bytes
        /// are made then.
        pub(crate) table: &'a str,
        /// Objects that go right behind another one's section of the same output section.
        pub(crate) behind: &'a BTreeMap<usize, usize>,
    }

    const PROGBITS: u32 = 1;
    const STRTAB: u32 = 3;
    const NOBITS: u32 = 8;
    const INIT_ARRAY: u32 = 14;
    const FINI_ARRAY: u32 = 15;
    const SHF_TLS: u64 = 0x400;

    /// Where an input section goes: the segment, the output section's place in it and its name,
    /// and the input's place in that.
    type Place = (Part, u32, String, (u32, u32));

    fn place(machine: Machine, section: &asm::Section, cold: bool, traits: &Traits<'_>) -> Result<Place, String> {
        let name = section.name.as_str();
        let family = |stem: &str| family(name, stem);
        let split = cold && machine == Machine::Aarch64;
        let zero = is_zero(section);
        if zero && section.bytes.iter().any(|&b| b != 0) {
            return Err(format!("initialized bytes in zero-fill section {name}"));
        }
        let at = |part, rank, out: &str| Ok((part, rank, out.to_owned(), (0, 0)));
        if section.exec {
            return match name {
                ".text._start" => at(Part::Text, 0, ".text"),
                _ if family(".text") && split => at(Part::ColdText, 0, ".text.cold"),
                _ if family(".text") => Ok((Part::Text, 0, ".text".into(), (1, 0))),
                _ => at(Part::Text, 1, name),
            };
        }
        if family(".tbss") { return at(Part::Data, 1, ".tbss"); }
        if zero { return at(Part::Data, 9, ".bss"); }
        if family(".tdata") { return at(Part::Data, 0, ".tdata"); }
        match super::startup_of(super::SectionFormat::Elf, name) {
            // the start code runs one table, in ld's order: .preinit_array, priorities, the rest
            Some(super::Startup::Run(rank, key)) => {
                return Ok((Part::Data, 2, ".init_array".into(), (rank, key.parse().unwrap_or(0))));
            }
            Some(super::Startup::Refuse(why)) if !family(".fini_array") => return Err(format!("section {name}: {why}")),
            _ => {}
        }
        if family(".fini_array") { return at(Part::Data, 3, ".fini_array"); }
        if [".data", ".sdata", ".got"].iter().any(|s| family(s)) && !family(".data.rel.ro") { return at(Part::Data, 5, ".data"); }
        if [".rodata", ".srodata", ".data.rel.ro"].iter().any(|s| family(s)) {
            return if split { at(Part::ColdRodata, 0, ".rodata.cold") } else { at(Part::Rodata, 1, ".rodata") };
        }
        if name == traits.table {
            return at(if machine == Machine::Aarch64 { Part::ColdRodata } else { Part::Rodata }, 9, name);
        }
        if name.is_empty() || name.contains('\0') { return Err("a section without a name".into()); }
        if traits.writable.contains(name) { at(Part::Data, 4, name) } else { at(Part::Rodata, 2, name) }
    }

    fn align(address: u64, alignment: u64) -> Result<u64, String> {
        if !alignment.is_power_of_two() { return Err(format!("invalid section alignment {alignment}")); }
        address.checked_next_multiple_of(alignment).ok_or_else(|| "image address overflow".into())
    }

    /// Places every section of `objects` from `base` on. `table` makes the bytes of
    /// `Traits::table`, whose section is there and empty, from the addresses of all code.
    pub(crate) fn lay_out(
        machine: Machine, base: u64, objects: &mut [asm::Output], traits: &Traits<'_>,
        table: impl FnOnce(&[Vec<u64>]) -> Result<Vec<u8>, String>,
    ) -> Result<Layout, String> {
        let page = machine.segment_align();
        if base == 0 || base % page != 0 { return Err(format!("image base {base:#x} is not {page:#x}-aligned")); }
        let mut table = Some(table);
        let mut outputs: BTreeMap<(Part, u32, String), Vec<((u32, u32), usize, usize)>> = BTreeMap::new();
        for (oi, object) in objects.iter().enumerate() {
            for (si, section) in object.sections.iter().enumerate() {
                if section.bytes.is_empty() && object.defs.is_empty() && section.name != traits.table { continue; }
                let (part, rank, name, key) = place(machine, section, traits.cold.contains(&oi), traits)
                    .map_err(|e| format!("{e} ({})", object.defs.first().map_or("unnamed", |d| &d.name)))?;
                outputs.entry((part, rank, name)).or_default().push((key, oi, si));
            }
        }
        let mut layout = Layout {
            addresses: objects.iter().map(|o| vec![base; o.sections.len()]).collect(),
            segments: Vec::new(), sections: Vec::new(), tls: None, end: base, mapped_end: base,
        };
        // the ELF header has the file's first page to itself
        let mut offset = page;
        for &(part, flags) in machine.segments() {
            let start = align(layout.end, page)?;
            let (mut here, mut file_end) = (start, start);
            for ((_, rank, name), members) in outputs.iter_mut().filter(|(k, _)| k.0 == part) {
                members.sort_by_key(|&(key, oi, si)| {
                    let behind = traits.behind.get(&oi);
                    (key, behind.copied().unwrap_or(oi), behind.is_some(), oi, si)
                });
                if name == traits.table {
                    let [(_, oi, si)] = members[..] else { return Err(format!("section {name} is the linker's")); };
                    let make = table.take().ok_or("one table per image")?;
                    objects[oi].sections[si].bytes = make(&layout.addresses)?;
                }
                let tls = part == Part::Data && *rank < 2;
                let zero = part == Part::Data && matches!(rank, 1 | 9);
                let mut alignment = members.iter().map(|&(_, oi, si)| u64::from(objects[oi].sections[si].align)).max().unwrap_or(1);
                // the start code and the readers of a table load its words
                if !tls && !zero && rank != &0 { alignment = alignment.max(8); }
                if tls && layout.tls.is_none() {
                    // both parts of the template keep their alignment in a thread's copy
                    let all = objects.iter().flat_map(|o| &o.sections).filter(|s| family(&s.name, ".tdata") || family(&s.name, ".tbss"));
                    alignment = all.map(|s| u64::from(s.align)).fold(alignment, u64::max);
                }
                let address = align(here, alignment)?;
                let mut end = address;
                for &(_, oi, si) in members.iter() {
                    let s = &objects[oi].sections[si];
                    end = align(end, s.align.into())?;
                    layout.addresses[oi][si] = end;
                    end = end.checked_add(s.bytes.len() as u64).ok_or("image address overflow")?;
                }
                let size = end - address;
                if tls {
                    let t = layout.tls.get_or_insert(Tls { address, filesz: 0, memsz: 0, align: alignment });
                    t.memsz = end - t.address;
                    if !zero { t.filesz = t.memsz; }
                }
                layout.sections.push(OutputSection {
                    name: name.clone(), segment: Some(layout.segments.len()), address, size, align: alignment,
                    kind: match (zero, name.as_str()) {
                        (true, _) => NOBITS,
                        (_, ".init_array") => INIT_ARRAY,
                        (_, ".fini_array") => FINI_ARRAY,
                        _ => PROGBITS,
                    },
                    flags: 2 | u64::from(flags & PF_W != 0) | (u64::from(flags & PF_X) << 2) | if tls { SHF_TLS } else { 0 },
                });
                // zero-filled thread-locals take no memory in the image itself
                if tls && zero { continue; }
                here = end;
                if !zero { file_end = end; }
            }
            // nothing there but empty sections, and zero-filled thread-locals, which need no segment
            if here == start {
                let index = Some(layout.segments.len());
                layout.sections.retain(|s| s.segment != index || s.kind == NOBITS && s.flags & SHF_TLS != 0);
                for s in layout.sections.iter_mut().filter(|s| s.segment == index) { s.segment = None; }
                continue;
            }
            layout.segments.push(Segment { flags, address: start, offset, filesz: file_end - start, memsz: here - start });
            offset = align(offset + (file_end - start), page)?;
            layout.end = here;
        }
        layout.mapped_end = align(layout.end, page)?;
        Ok(layout)
    }

    fn put(out: &mut [u8], at: usize, bytes: &[u8]) { out[at..at + bytes.len()].copy_from_slice(bytes); }

    /// The image's file. `objects` are relocated.
    pub(crate) fn write(machine: Machine, layout: &Layout, objects: &[asm::Output], entry: u64) -> Result<Vec<u8>, String> {
        let page = machine.segment_align();
        let headers = layout.segments.len() + usize::from(layout.tls.is_some()) + 1;
        if 64 + headers * 56 > page as usize { return Err("too many program headers".into()); }
        let loaded = layout.segments.iter().map(|s| s.offset + s.filesz).max().ok_or("the image is empty")?;
        let mut out = vec![0; usize::try_from(loaded).map_err(|_| "image file too large")?];
        if machine == Machine::X86_64 {
            // instruction decoders read the padding between functions
            for s in layout.segments.iter().filter(|s| s.flags & PF_X != 0) {
                out[s.offset as usize..(s.offset + s.filesz) as usize].fill(0x90);
            }
        }
        for (object, addresses) in objects.iter().zip(&layout.addresses) {
            for (section, &address) in object.sections.iter().zip(addresses) {
                if is_zero(section) || section.bytes.is_empty() { continue; }
                let s = layout.segments.iter().find(|s| address >= s.address && address - s.address < s.filesz)
                    .ok_or_else(|| format!("section {} is in no segment", section.name))?;
                put(&mut out, (s.offset + address - s.address) as usize, &section.bytes);
            }
        }
        put(&mut out, 0, b"\x7fELF\x02\x01\x01");
        put(&mut out, 16, &2u16.to_le_bytes());
        put(&mut out, 18, &machine.elf().to_le_bytes());
        put(&mut out, 20, &1u32.to_le_bytes());
        put(&mut out, 24, &entry.to_le_bytes());
        put(&mut out, 32, &64u64.to_le_bytes());
        for (at, v) in [(52, 64u16), (54, 56), (56, headers as u16), (58, 64)] { put(&mut out, at, &v.to_le_bytes()); }

        let mut program = layout.segments.iter().map(|s| (PT_LOAD, s.flags, s.offset, s.address, s.filesz, s.memsz, page)).collect::<Vec<_>>();
        if let Some(t) = layout.tls {
            let offset = if t.filesz == 0 { 0 } else {
                let s = layout.segments.iter().find(|s| t.address >= s.address && t.address + t.filesz <= s.address + s.filesz).ok_or("thread-locals in no segment")?;
                s.offset + t.address - s.address
            };
            program.push((PT_TLS, PF_R, offset, t.address, t.filesz, t.memsz, t.align));
        }
        program.push((PT_GNU_STACK, PF_R | PF_W, 0, 0, 0, 0, 16));
        for (i, (kind, flags, offset, address, filesz, memsz, align)) in program.into_iter().enumerate() {
            let at = 64 + i * 56;
            put(&mut out, at, &kind.to_le_bytes());
            put(&mut out, at + 4, &flags.to_le_bytes());
            for (k, v) in [offset, address, address, filesz, memsz, align].into_iter().enumerate() {
                put(&mut out, at + 8 + k * 8, &v.to_le_bytes());
            }
        }

        let mut names = vec![0u8];
        let mut table = vec![0u8; 64];
        let mut header = |name: &str, kind: u32, words: [u64; 4], align: u64| {
            table.extend((names.len() as u32).to_le_bytes());
            table.extend(kind.to_le_bytes());
            for v in words { table.extend(v.to_le_bytes()); }
            table.extend([0; 8]);
            table.extend(align.to_le_bytes());
            table.extend([0; 8]);
            names.extend(name.as_bytes());
            names.push(0);
        };
        for s in &layout.sections {
            let offset = match s.segment {
                None => 0,
                Some(i) => {
                    let segment = layout.segments.get(i).ok_or_else(|| format!("section {} is in no segment", s.name))?;
                    let offset = segment.offset + s.address - segment.address;
                    if s.kind == NOBITS { offset.min(segment.offset + segment.filesz) } else { offset }
                }
            };
            header(&s.name, s.kind, [s.flags, s.address, offset, s.size], s.align);
        }
        let strings = layout.sections.iter().map(|s| s.name.len() + 1).sum::<usize>() + 1 + ".shstrtab".len() + 1;
        header(".shstrtab", STRTAB, [0, 0, out.len() as u64, strings as u64], 1);
        out.extend(names);
        out.resize(out.len().next_multiple_of(8), 0);
        let at = out.len() as u64;
        put(&mut out, 40, &at.to_le_bytes());
        // the null section, these, and the names, which come last
        let count = u16::try_from(layout.sections.len() + 2).map_err(|_| "too many sections")?;
        put(&mut out, 60, &count.to_le_bytes());
        put(&mut out, 62, &(count - 1).to_le_bytes());
        out.extend(table);
        Ok(out)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn object(name: &str, len: usize, align: u32, exec: bool, bss: bool) -> asm::Output {
            asm::Output {
                sections: vec![asm::Section { name: name.into(), bytes: vec![if bss { 0 } else { 0xcc }; len], align, exec, bss }],
                defs: Vec::new(), fixups: Vec::new(), seh: Vec::new(),
            }
        }

        const BASE: u64 = 0x4000_0000;
        const TABLE: &str = "unwind_table";

        fn lay(machine: Machine, objects: &mut [asm::Output], cold: &[usize], writable: &[&str]) -> Layout {
            let traits = Traits { cold: &cold.iter().copied().collect(), writable: &writable.iter().map(|s| s.to_string()).collect(), table: TABLE, behind: &BTreeMap::new() };
            lay_out(machine, BASE, objects, &traits, |_| Ok(vec![1; 24])).unwrap()
        }

        #[test]
        fn thread_locals_are_at_each_architectures_offsets() {
            let template = || [object(".tdata", 8, 8, false, false), object(".tbss.wide", 4, 64, false, true), object(".data", 8, 8, false, false)];
            for (machine, offsets) in [(Machine::X86_64, [-128, -64]), (Machine::Aarch64, [64, 128])] {
                let mut objects = template();
                let layout = lay(machine, &mut objects, &[], &[]);
                let tls = layout.tls.unwrap();
                assert_eq!((tls.address % 64, tls.filesz, tls.memsz, tls.align), (0, 8, 68, 64));
                assert_eq!([0, 1].map(|i| tls.offset(machine, layout.addresses[i][0]).unwrap()), offsets);
                assert_eq!(layout.addresses[2][0], tls.address + 8, "zero-filled thread-locals take no memory");
            }
            // a template of zeros alone, in an image without data
            let mut objects = [object(".tbss", 16, 16, false, true), object(".text", 4, 4, true, false)];
            let layout = lay(Machine::Aarch64, &mut objects, &[], &[]);
            assert_eq!(layout.tls.unwrap().offset(Machine::Aarch64, layout.addresses[0][0]), Ok(16));
            write(Machine::Aarch64, &layout, &objects, BASE).unwrap();
        }

        /// Offset, address, file size, memory size and alignment of the file's headers of `kind`.
        fn headers(file: &[u8], kind: u32) -> Vec<[u64; 5]> {
            let word = |at: usize| u64::from_le_bytes(file[at..at + 8].try_into().unwrap());
            (0..usize::from(file[56])).map(|i| 64 + i * 56).filter(|&p| word(p) as u32 == kind)
                .map(|p| [8, 16, 32, 40, 48].map(|at| word(p + at))).collect()
        }

        #[test]
        fn zero_filled_thread_locals_need_no_segment() {
            // ARM64: the cold code follows, at the address the data segment would have had
            let mut objects = [object(".text", 8, 4, true, false), object(".tbss.x", 40, 16, false, true), object(".text.b", 8, 4, true, false)];
            let layout = lay(Machine::Aarch64, &mut objects, &[2], &[]);
            assert_eq!(layout.segments.len(), 2, "no empty segment");
            assert!(layout.segments.iter().all(|s| s.memsz != 0));
            let file = write(Machine::Aarch64, &layout, &objects, BASE).unwrap();
            let [a, b] = headers(&file, PT_LOAD)[..] else { panic!("two loaded segments") };
            assert!(a[0] + a[2] <= b[0] && a[1] + a[3] <= b[1], "{a:x?} {b:x?}");
            assert_eq!(file[b[0] as usize..][..8], [0xcc; 8]);
            assert_eq!(headers(&file, PT_TLS), [[0, layout.addresses[1][0], 0, 40, 16]]);
            assert_eq!(layout.section(".tbss").unwrap().segment, None);

            // x86-64: the template's alignment puts its address past the data
            let mut objects = [object(".text", 8, 4, true, false), object(".tbss", 40, 8192, false, true), object(".data", 8, 8, false, false)];
            let layout = lay(Machine::X86_64, &mut objects, &[], &[]);
            let data = layout.segments[1];
            assert_eq!((layout.addresses[2][0], layout.addresses[1][0] % 8192), (data.address, 0));
            assert!(layout.addresses[1][0] >= data.address + data.filesz);
            let file = write(Machine::X86_64, &layout, &objects, BASE).unwrap();
            assert_eq!(headers(&file, PT_TLS), [[0, layout.addresses[1][0], 0, 40, 8192]]);
            assert_eq!(file[data.offset as usize..][..8], [0xcc; 8]);
        }

        #[test]
        fn a_section_is_zero_filled_by_its_name_too() {
            let mut objects = [object(".data", 8, 8, false, false), object(".sbss", 8, 8, false, false), object(".tbss.x", 8, 8, false, false)];
            for o in &mut objects[1..] { o.sections[0].bytes.fill(0); }
            let layout = lay(Machine::X86_64, &mut objects, &[], &[]);
            let file = write(Machine::X86_64, &layout, &objects, BASE).unwrap();
            let data = layout.segments[0];
            assert_eq!((data.filesz, data.memsz), (8, 16));
            assert_eq!(file[data.offset as usize..][..8], [0xcc; 8], "zero-filled sections write nothing");
            objects[1].sections[0].bytes[0] = 1;
            let traits = Traits { cold: &BTreeSet::new(), writable: &BTreeSet::new(), table: TABLE, behind: &BTreeMap::new() };
            assert!(lay_out(Machine::X86_64, BASE, &mut objects, &traits, |_| Ok(Vec::new())).err().unwrap().contains("zero-fill section .sbss"));
        }

        #[test]
        fn the_hot_segments_lead_an_arm64_image() {
            let make = || [
                object(".text.a", 4, 4, true, false), object(".text._start", 4, 4, true, false), object(".text.b", 4, 4, true, false),
                object(".rodata", 4, 4, false, false), object(".rodata.b", 4, 4, false, false), object("host_table", 4, 4, false, false),
                object("cells", 4, 4, false, false), object(".bss", 32, 16, false, true), object(TABLE, 0, 8, false, false),
            ];
            let names = |l: &Layout| l.sections.iter().map(|s| (s.name.clone(), s.segment.unwrap())).collect::<Vec<_>>();
            let of = |list: &[(&str, usize)]| list.iter().map(|&(n, s)| (n.to_string(), s)).collect::<Vec<_>>();
            let mut objects = make();
            let arm = lay(Machine::Aarch64, &mut objects, &[2, 4], &["cells"]);
            assert_eq!(names(&arm), of(&[(".text", 0), (".rodata", 1), ("host_table", 1), ("cells", 2), (".bss", 2), (".text.cold", 3), (".rodata.cold", 4), (TABLE, 4)]));
            assert_eq!(arm.segments.iter().map(|s| s.flags & PF_MAKEPAD_HOT != 0).collect::<Vec<_>>(), [true, true, true, false, false]);
            assert_eq!(arm.addresses[1][0], BASE, "the entry leads");
            assert!(arm.segments.iter().all(|s| s.address % 0x1_0000 == 0 && s.offset % 0x1_0000 == 0));
            let file = write(Machine::Aarch64, &arm, &objects, BASE).unwrap();
            let text = arm.section(".text.cold").unwrap();
            assert_eq!(&file[arm.segments[3].offset as usize..][..text.size as usize], [0xcc; 4]);

            let mut objects = make();
            let x64 = lay(Machine::X86_64, &mut objects, &[2, 4], &["cells"]);
            assert_eq!(names(&x64), of(&[(".text", 0), (".rodata", 1), ("host_table", 1), (TABLE, 1), ("cells", 2), (".bss", 2)]));
            assert!(x64.segments.iter().all(|s| s.flags & PF_MAKEPAD_HOT == 0));
            assert_eq!(objects[8].sections[0].bytes, [1; 24], "the table is made once the code has its place");
        }

        #[test]
        fn a_layout_refuses_what_it_cannot_place() {
            let refuse = |base, o: asm::Output| {
                let traits = Traits { cold: &BTreeSet::new(), writable: &BTreeSet::new(), table: TABLE, behind: &BTreeMap::new() };
                lay_out(Machine::X86_64, base, &mut [o], &traits, |_| Ok(Vec::new())).err().unwrap()
            };
            assert!(refuse(BASE + 8, object(".text", 4, 4, true, false)).contains("aligned"));
            assert!(refuse(BASE, object("", 4, 4, false, false)).contains("without a name"));
            assert!(refuse(BASE, object(".data", 4, 3, false, false)).contains("alignment 3"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::SectionFormat::{Coff, Elf, MachO};

    /// A program of this one source and Relax's std, as the AOT compilers load one. The caller
    /// forgets the unit: process exit owns the runtime's teardown.
    fn load(path: &str) -> (Box<Unit>, u32) {
        crate::borrowck::lazy::disable_gandalf();
        if std::env::var_os("RELAX_STD").is_none() {
            std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        }
        let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(crate::Session::default()), path, "sections", false).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        (Unit::new(prog, tcx, core), krate)
    }

    fn load_source(source: &str) -> (Box<Unit>, u32) {
        let dir = std::env::temp_dir().join(format!("relax-aot-sections-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("main.rs");
        std::fs::write(&path, source).unwrap();
        let loaded = load(path.to_str().unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
        loaded
    }

    fn names<'a>(u: &Unit, defs: impl IntoIterator<Item = &'a DefId>) -> String {
        defs.into_iter().map(|&d| u.prog.name(d)).collect::<Vec<_>>().join(" ")
    }

    /// A plan by its statics' names, which no host's definition numbers are in: a test's one
    /// expected text is what every host has to plan.
    fn show(u: &Unit, plan: &AotSectionPlan) -> String {
        let mut out = String::new();
        for s in &plan.sections {
            out += &format!("{} {:?} size {} align {} [{}..{}]\n", s.group, s.kind, s.size, s.align, names(u, &s.start_bounds), names(u, &s.end_bounds));
            for m in &s.members {
                out += &format!("  {} {}+{} align {}{}\n", m.offset, u.prog.name(m.def), m.size, m.align, if m.used { " used" } else { "" });
            }
        }
        out += &format!("ctors {}\n", names(u, plan.ctors.iter().map(|c| &c.def)));
        out + &format!("used {}\nkept {}", names(u, &plan.used_roots), names(u, &plan.retained_roots()))
    }

    impl AotSectionPlan {
        /// The section foreign static `d` bounds, and which end (`true`: the end). None: an import.
        fn bound_target(&self, d: DefId) -> Option<(&AotOutputSection, bool)> {
            self.sections.iter().find_map(|s| [&s.start_bounds, &s.end_bounds].iter().position(|b| b.contains(&d)).map(|end| (s, end == 1)))
        }

        /// The section static `d` is placed in.
        fn member_location(&self, d: DefId) -> Option<(&AotOutputSection, &AotSectionMember)> {
            self.sections.iter().find_map(|s| s.members.iter().find(|m| m.def == d).map(|m| (s, m)))
        }
    }

    fn find(u: &Unit, krate: u32, name: &str) -> DefId {
        (0..u.prog.defs.len()).map(|i| DefId(i as u32))
            .find(|&d| u.prog.def(d).krate == krate && matches!(u.prog.def(d).kind, DefKind::Static | DefKind::ForeignStatic) && u.prog.name(d) == name)
            .unwrap_or_else(|| panic!("no static {name}"))
    }

    #[test]
    fn a_link_section_names_its_output_section() {
        for (raw, macho, elf, coff) in [
            ("__DATA,__relax_api", "__DATA,__relax_api", "__DATA,__relax_api", "__DATA,__relax_api"),
            ("__DATA,__x,regular,no_dead_strip", "__DATA,__x", "__DATA,__x,regular,no_dead_strip", "__DATA,__x,regular,no_dead_strip"),
            (" __DATA , __x , regular", "__DATA,__x", " __DATA , __x , regular", " __DATA , __x , regular"),
            ("relax_api", "relax_api", "relax_api", "relax_api"),
            (".relaxapi$a", ".relaxapi$a", ".relaxapi$a", ".relaxapi"),
            (".CRT$XCU", ".CRT$XCU", ".CRT$XCU", ".CRT"),
        ] {
            assert_eq!([MachO, Elf, Coff].map(|f| group_of(f, raw).into_owned()), [macho, elf, coff], "{raw}");
        }
    }

    #[test]
    fn a_bound_is_the_exact_symbol_its_linker_defines() {
        let start = |s: &str| Some((s.to_string(), false));
        let end = |s: &str| Some((s.to_string(), true));
        for (link, macho, elf) in [
            ("\u{1}section$start$__DATA$__relax_api", start("__DATA,__relax_api"), None),
            ("\u{1}section$end$__DATA$__relax_api", end("__DATA,__relax_api"), None),
            // without the \x01 it is the C symbol `_section$start$..`
            ("section$start$__DATA$__relax_api", None, None),
            ("section$end$__DATA$__relax_api", None, None),
            ("\u{1}section$start$__DATA", None, None),
            ("\u{1}segment$start$__DATA", None, None),
            ("__start_relax_api", None, start("relax_api")),
            ("__stop_relax_api", None, end("relax_api")),
            ("\u{1}__start_relax_api", None, start("relax_api")),
            ("__start__9", None, start("_9")),
            ("__start_9x", None, None),
            ("__start_", None, None),
            ("__stop_.init_array", None, None),
            ("__start_caf\u{e9}", None, None),
            ("START", None, None),
        ] {
            assert_eq!([MachO, Elf, Coff].map(|f| bound_of(f, link)), [macho, elf, None], "{link:?}");
        }
    }

    #[test]
    fn start_code_runs_each_formats_constructor_tables() {
        let run = |rank, key: &str| Ok(Some((rank, key.to_string())));
        for (format, raw, want) in [
            (MachO, "__DATA,__mod_init_func", run(0, "")),
            (MachO, "__DATA_CONST, __mod_init_func,mod_init_funcs", run(0, "")),
            (MachO, "__DATA,__x,regular,no_dead_strip", Ok(None)),
            (MachO, "__TEXT,__info_plist", Ok(None)),
            (MachO, "__DATA,__sixteen_bytes_", Ok(None)),
            (Elf, ".preinit_array", run(0, "")),
            (Elf, ".init_array.101", run(1, "0000000101")),
            (Elf, ".init_array.00200", run(1, "0000000200")),
            (Elf, ".init_array", run(2, "")),
            (Elf, "__DATA,__mod_init_func", Ok(None)),
            (Elf, ".makepad.font-assets.v1", Ok(None)),
            (Coff, ".CRT$XCU", run(0, "XCU")),
            (Coff, ".relaxapi$m", Ok(None)),
            (Coff, ".init_array", Ok(None)),
        ] {
            assert_eq!(startup(format, raw), want, "{format:?} {raw}");
        }
        for (format, raw, why) in [
            (MachO, "__DATA,__mod_term_func", "terminator"),
            (MachO, "no_comma", "segment,section"),
            (MachO, "__DATA,", "section name `` is 0 bytes"),
            (MachO, ",__x", "segment name `` is 0 bytes"),
            (MachO, "__DATA,__seventeen_bytes", "`__seventeen_bytes` is 17 bytes"),
            (MachO, "__SEVENTEEN_BYTES,__x", "`__SEVENTEEN_BYTES` is 17 bytes"),
            (MachO, "__FAR,__mod_init_func", "dyld does not run"),
            (MachO, "__DATA,__mod_init_func,regular", "section type `regular`"),
            (MachO, "__DATA,__x,mod_init_funcs", "section type `mod_init_funcs`"),
            (Elf, ".fini_array", "terminator"),
            (Elf, ".fini_array.5", "terminator"),
            (Elf, ".ctors", "legacy"),
            (Elf, ".dtors.1", "legacy"),
            (Elf, ".init_array.early", "without a priority"),
            (Elf, ".preinit_array.1", "without a priority"),
            (Elf, "", "names no section"),
            (Elf, "a\0b", "names no section"),
            (Coff, ".CRT$XIA", "C initializer"),
            (Coff, ".CRT$XLB", "TLS callback"),
            (Coff, ".CRT$XPA", "terminator"),
            (Coff, ".CRT$XTU", "terminator"),
            (Coff, ".CRT$XDA", "C runtime"),
            (Coff, "$m", "names no section"),
        ] {
            let got = startup(format, raw).expect_err(raw);
            assert!(got.contains(why), "{format:?} {raw:?}: {got}");
        }
        // the JIT's rule is by section alone
        assert!(matches!(startup_of(MachO, "__FAR,__mod_init_func"), Some(Startup::Run(0, _))));
    }

    /// The host and api tables as `linked_host!`, relax_base and `#[relax_api]` declare them.
    #[test]
    fn macho_tables_bounds_and_used_statics() {
        isolated_test!(macho_tables_bounds_and_used_statics);
        let (u, krate) = load_source(r##"
#[repr(C)]
pub struct Entry { pub name: &'static str, pub apply: Option<fn()> }
mod section {
    use super::Entry;
    extern "C" {
        #[link_name = "\x01section$start$__DATA$__relax_host"]
        static START: u8;
        #[link_name = "\x01section$end$__DATA$__relax_host"]
        static STOP: u8;
        #[link_name = "section$start$__DATA$__relax_host"]
        static C_SYMBOL: u8;
    }
    #[used]
    #[link_section = "__DATA,__relax_host"]
    static ANCHOR: Entry = Entry { name: "", apply: None };
    pub fn bounds() -> [*const u8; 3] { unsafe { [&raw const START, &raw const STOP, &raw const C_SYMBOL] } }
}
const _: () = {
    fn apply() {}
    #[used]
    #[cfg_attr(all(), link_section = "__DATA, __relax_host, regular, no_dead_strip")]
    static ENTRY: Entry = Entry { name: "makepad", apply: Some(apply) };
};
#[repr(align(32))]
pub struct Wide(u8);
#[used(linker)] #[link_section = "__DATA,__relax_api"] static BYTE: u8 = 1;
#[link_section = "__DATA,__relax_api"] static WIDE: Wide = Wide(2);
#[link_section = "__DATA,__relax_api"] static HALVES: [u16; 3] = [3; 3];
#[used(compiler)] static PLAIN: u64 = 4;
#[link_section = "__DATA,__loose"] static LOOSE: u32 = 5;
const fn len(s: &str) -> usize { s.len() + 2 }
#[used] #[link_section = "__TEXT,__info_plist"] static PLIST: [u8; len("plist")] = [0; len("plist")];
extern "C" fn register() {}
#[used] #[unsafe(link_section = "__DATA,__mod_init_func")] static INIT: extern "C" fn() = register;
static UNNAMED: u32 = 6;
fn main() {
    extern "C" { #[link_name = "\x01section$end$__DATA$__relax_api"] static API_END: u8; }
    let _ = (section::bounds(), unsafe { &raw const API_END }, &UNNAMED);
}
"##);
        let plan = plan_aot_sections(&u, krate, MachO).unwrap();
        assert_eq!(show(&u, &plan), "\
__DATA,__loose Data size 4 align 4 [..]
  0 LOOSE+4 align 4
__DATA,__mod_init_func InitArray size 8 align 8 [..]
  0 INIT+8 align 8 used
__DATA,__relax_api Data size 70 align 32 [..API_END]
  0 BYTE+1 align 1 used
  32 WIDE+32 align 32
  64 HALVES+6 align 2
__DATA,__relax_host Data size 48 align 8 [START..STOP]
  0 ANCHOR+24 align 8 used
  24 ENTRY+24 align 8 used
__TEXT,__info_plist Data size 7 align 1 [..]
  0 PLIST+7 align 1 used
ctors INIT
used ANCHOR ENTRY BYTE PLAIN PLIST INIT
kept ANCHOR ENTRY BYTE WIDE HALVES PLAIN PLIST INIT");
        let at = |name| find(&u, krate, name);
        let host = &plan.sections[3];
        assert_eq!(plan.bound_target(at("START")), Some((host, false)));
        assert_eq!(plan.bound_target(at("STOP")), Some((host, true)));
        assert_eq!(plan.bound_target(at("C_SYMBOL")), None, "an import: only the \\x01 name is the linker's");
        assert_eq!(plan.bound_target(at("ENTRY")), None);
        assert_eq!(plan.member_location(at("ENTRY")), Some((host, &host.members[1])));
        assert_eq!(host.members[1].raw_section, "__DATA, __relax_host, regular, no_dead_strip");
        for name in ["START", "PLAIN", "UNNAMED"] {
            assert_eq!(plan.member_location(at(name)), None, "{name}");
        }
        assert_eq!(plan_aot_sections(&u, krate, MachO).unwrap(), plan);
        // core does not link the program
        assert_eq!(plan_aot_sections(&u, u.core_crate, MachO).unwrap().sections, []);
        std::mem::forget(u);
    }

    #[test]
    fn elf_constructors_run_by_priority_whatever_their_definition_order() {
        isolated_test!(elf_constructors_run_by_priority_whatever_their_definition_order);
        let (u, krate) = load_source(r#"
extern "C" fn run() {}
#[used] #[link_section = ".init_array"] static LAST: extern "C" fn() = run;
#[used] #[link_section = ".init_array.200"] static P200: [extern "C" fn(); 2] = [run, run];
#[used] #[link_section = ".init_array.101"] static P101: extern "C" fn() = run;
#[used] #[link_section = ".preinit_array"] static FIRST: extern "C" fn() = run;
#[used] #[link_section = ".init_array.00099"] static P99: extern "C" fn() = run;
#[used] #[link_section = ".init_array.101"] static P101_TOO: extern "C" fn() = run;
#[used] #[link_section = ".init_array"] static LAST_TOO: extern "C" fn() = run;
#[repr(C)]
pub struct Entry { run: bool, key: fn() -> &'static str, meta: &'static u32 }
#[used] #[link_section = "relax_api"]
static ENTRY: Entry = {
    #[used] #[link_section = "relax_api_meta"]
    static META: u32 = 7;
    fn key() -> &'static str { "key" }
    Entry { run: true, key, meta: &META }
};
extern "C" {
    #[link_name = "__start_relax_api"] static START: u8;
    #[link_name = "\x01__stop_relax_api"] static STOP: u8;
    static __start_relax_api: Entry;
    #[link_name = "__start_not.an.ident"] static IMPORT: u8;
}
fn main() { let _ = unsafe { (&raw const START, &raw const STOP, &raw const __start_relax_api, &raw const IMPORT) }; }
"#);
        let plan = plan_aot_sections(&u, krate, Elf).unwrap();
        assert_eq!(show(&u, &plan), "\
.init_array InitArray size 16 align 8 [..]
  0 LAST+8 align 8 used
  8 LAST_TOO+8 align 8 used
.init_array.00099 InitArray size 8 align 8 [..]
  0 P99+8 align 8 used
.init_array.101 InitArray size 16 align 8 [..]
  0 P101+8 align 8 used
  8 P101_TOO+8 align 8 used
.init_array.200 InitArray size 16 align 8 [..]
  0 P200+16 align 8 used
.preinit_array InitArray size 8 align 8 [..]
  0 FIRST+8 align 8 used
relax_api Data size 24 align 8 [START __start_relax_api..STOP]
  0 ENTRY+24 align 8 used
relax_api_meta Data size 4 align 4 [..]
  0 META+4 align 4 used
ctors FIRST P99 P101 P101_TOO P200 LAST LAST_TOO
used LAST P200 P101 FIRST P99 P101_TOO LAST_TOO ENTRY META
kept LAST P200 P101 FIRST P99 P101_TOO LAST_TOO ENTRY META");
        assert_eq!(plan.bound_target(find(&u, krate, "IMPORT")), None);
        std::mem::forget(u);
    }

    #[test]
    fn coff_parts_lie_in_name_order() {
        isolated_test!(coff_parts_lie_in_name_order);
        let (u, krate) = load_source(r#"
extern "C" fn run() {}
#[used] #[link_section = ".relaxapi$z"] static STOP: [u64; 0] = [];
#[used] #[link_section = ".relaxapi$m"] static M1: u32 = 1;
#[used] #[link_section = ".relaxapi$a"] static START: [u64; 0] = [];
#[used] #[link_section = ".relaxapi$m"] static M2: u64 = 2;
#[used] #[link_section = ".CRT$XCU"] static USER: extern "C" fn() = run;
#[used] #[link_section = ".CRT$XCB"] static EARLY: extern "C" fn() = run;
extern "C" { #[link_name = "__start_relaxapi"] static IMPORT: u8; }
fn main() { let _ = unsafe { &raw const IMPORT }; }
"#);
        let plan = plan_aot_sections(&u, krate, Coff).unwrap();
        assert_eq!(show(&u, &plan), "\
.CRT InitArray size 16 align 8 [..]
  0 EARLY+8 align 8 used
  8 USER+8 align 8 used
.relaxapi Data size 16 align 8 [..]
  0 START+0 align 8 used
  0 M1+4 align 4 used
  8 M2+8 align 8 used
  16 STOP+0 align 8 used
ctors EARLY USER
used STOP M1 START M2 USER EARLY
kept STOP M1 START M2 USER EARLY");
        assert_eq!(plan.bound_target(find(&u, krate, "IMPORT")), None, "COFF defines no bounds");
        std::mem::forget(u);
    }

    /// A bounded section without statics is there and empty, as ld64 makes it.
    #[test]
    fn a_section_only_its_bounds_name_is_empty() {
        isolated_test!(a_section_only_its_bounds_name_is_empty);
        let (u, krate) = load_source(r#"
extern "C" {
    #[link_name = "\x01section$start$__DATA$__none"] static MACHO_START: u64;
    #[link_name = "\x01section$end$__DATA$__none"] static MACHO_END: u64;
    #[link_name = "__start_none"] static ELF_START: u64;
    #[link_name = "__stop_none"] static ELF_END: u64;
}
fn main() { let _ = unsafe { (&raw const MACHO_START, &raw const MACHO_END, &raw const ELF_START, &raw const ELF_END) }; }
"#);
        for (format, want, start, end) in [
            (MachO, "__DATA,__none Data size 0 align 8 [MACHO_START..MACHO_END]\nctors \nused \nkept ", "MACHO_START", "MACHO_END"),
            (Elf, "none Data size 0 align 8 [ELF_START..ELF_END]\nctors \nused \nkept ", "ELF_START", "ELF_END"),
        ] {
            let plan = plan_aot_sections(&u, krate, format).unwrap();
            assert_eq!(show(&u, &plan), want);
            assert_eq!(plan.bound_target(find(&u, krate, start)), Some((&plan.sections[0], false)));
            assert_eq!(plan.bound_target(find(&u, krate, end)), Some((&plan.sections[0], true)));
        }
        assert_eq!(plan_aot_sections(&u, krate, Coff).unwrap().sections, []);
        std::mem::forget(u);
    }

    /// Each static a plan cannot hold is named with its reason, and all of them at once.
    #[test]
    fn what_an_image_cannot_hold_is_refused() {
        isolated_test!(what_an_image_cannot_hold_is_refused);
        let refused = |format, source: &str, want: &[(&str, &str)]| {
            let (u, krate) = load_source(source);
            let errors = plan_aot_sections(&u, krate, format).expect_err("a static the image cannot hold");
            assert_eq!(errors.len(), want.len(), "{errors:#?}");
            for (error, (name, why)) in errors.iter().zip(want) {
                assert!(error.contains("main.rs:") && error.contains(&format!("{name}` ")) && error.contains(why), "{name}, {why}: {error}");
            }
            std::mem::forget(u);
        };
        refused(MachO, r#"
extern "C" fn run() {}
extern "C" fn takes(_: i32) {}
#[link_section = "__DATA,__mod_term_func"] static TERM: extern "C" fn() = run;
#[link_section = "__DATA,__mod_init_func"] static TAKES: extern "C" fn(i32) = takes;
#[link_section = "__DATA,__mod_init_func"] static WORD: u64 = 0;
#[link_section = "__DATA,__mod_init_func"] static FINE: [extern "C" fn(); 1] = [run];
#[link_section = "no_comma"] static NO_COMMA: u8 = 0;
#[link_section = "__DATA,__seventeen_bytes"] static LONG: u8 = 0;
extern "C" { #[link_name = "\x01section$start$__DATA$__mod_term_func"] static TERM_START: u8; }
fn main() { let _ = unsafe { &raw const TERM_START }; }
"#, &[("TERM", "terminator"), ("TAKES", "taking nothing"), ("WORD", "taking nothing"), ("NO_COMMA", "segment,section"), ("LONG", "17 bytes"), ("TERM_START", "bounds link section `__DATA,__mod_term_func`: a terminator")]);
        refused(Elf, r#"
extern "C" fn run() {}
#[link_section = ".fini_array"] static FINI: extern "C" fn() = run;
#[link_section = ".init_array.7"] static WORDS: [u64; 2] = [0; 2];
#[link_section = ".init_array.early"] static EARLY: extern "C" fn() = run;
#[unsafe(link_section = concat!("relax", "_api"))] static CONCAT: u8 = 0;
const fn no_len() -> usize { panic!() }
#[link_section = "relax_api"] static NO_LEN: [[u8; no_len()]; 2] = [[]; 2];
#[link_section = "relax_api"] static HUGE: [u8; 5 << 30] = [0; 5 << 30];
fn main() {}
"#, &[("FINI", "terminator"), ("WORDS", "taking nothing"), ("EARLY", "without a priority"), ("CONCAT", "not one string literal"), ("NO_LEN", "no layout"), ("HUGE", "no layout")]);
        refused(Coff, r#"
extern "C" fn run() {}
#[link_section = ".CRT$XTU"] static TERM: extern "C" fn() = run;
#[link_section = ".CRT$XCU"] static FINE: extern "C" fn() = run;
fn main() {}
"#, &[("TERM", "terminator")]);
    }

    /// relax_base's own table, declared by the host's `cfg`s, and a table laid out by the JIT:
    /// the plan for the host's format agrees with both.
    #[test]
    fn the_hosts_plan_is_the_layout_the_jit_gives() {
        isolated_test!(the_hosts_plan_is_the_layout_the_jit_gives);
        let host = SectionFormat::host();
        let (u, krate) = load(concat!(env!("CARGO_MANIFEST_DIR"), "/../base/src/host.rs"));
        let plan = plan_aot_sections(&u, krate, host).unwrap();
        let [table] = &plan.sections[..] else { panic!("{}", show(&u, &plan)) };
        assert_eq!((table.group.as_str(), table.size, table.align), (match host { MachO => "__DATA,__relax_host", Elf => "relax_host", Coff => ".relaxhost" }, 24, 8));
        assert_eq!(names(&u, table.members.iter().map(|m| &m.def)), if host == Coff { "START ANCHOR STOP" } else { "ANCHOR" });
        let bounds = [&table.start_bounds, &table.end_bounds].map(|b| names(&u, b));
        assert_eq!(bounds, if host == Coff { ["", ""] } else { ["START", "STOP"] });
        std::mem::forget(u);

        let [first, last] = match host { MachO => ["__DATA,__zz"; 2], Elf => ["zz"; 2], Coff => ["zz$b", "zz$a"] };
        let (mut u, krate) = load_source(&format!("
#[link_section = \"{first}\"] static A: u8 = 1;
#[link_section = \"{last}\"] static B: u64 = 2;
#[link_section = \"{last}\"] static C: [u16; 3] = [3; 3];
#[link_section = \"{first}\"] static D: u32 = 4;
fn main() {{}}
"));
        let plan = plan_aot_sections(&u, krate, host).unwrap();
        let section = &plan.sections[0];
        let (start, end) = crate::owner::call(crate::owner::Class::Program, || super::super::lay_out(&mut u, &section.group));
        assert_eq!(end - start, section.size);
        assert_eq!(u.sections[&section.group].members, section.members.iter().map(|m| m.def).collect::<Vec<_>>());
        for m in &section.members {
            assert_eq!(u.statics[&m.def], start + m.offset, "{}", u.prog.name(m.def));
        }
        std::mem::forget(u);
    }
}
