//! MakepadOS's resident image: a static ELF64 executable at a fixed address, with no C library,
//! linker or rustc in its build. Lowering, O3 and symbol resolution are the kernel's
//! (`aot_kernel`), under a hosted target: floating point and SIMD, thread-locals from a `PT_TLS`
//! template, and panics that unwind over the image's own `mkp_unwind` table (`aot_unwind`).

use crate::aot_kernel::{self, linker, KernelArch, KernelAuditReport, KernelBuildSpec, KernelDep, KernelFormat, SectionSummary};
use crate::aot_unwind::{encode, trampoline, Arch, Function};
use crate::jit::{FnKey, Unit};
use crate::options::CheckTarget;
use crate::program::DefId;
use crate::sections::{aot::image::{self, Machine}, bound_of, SectionFormat};
use crate::unitgraph;
use relax_backend::{arm64, asm, rir, standalone::AotObject, x64};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::cell::RefCell;
use std::sync::Arc;

/// Where every resident is linked (os/core's `VA_JIT_HOST_BASE`): inside x86-64's low 2 GiB.
pub const RESIDENT_BASE: u64 = 0x4000_0000;

/// The crates no boot runs before its first frame, whose code and tables an ARM64 image pages in
/// on demand (os/relax_host/linker/jit_aarch64.ld).
pub const COLD_CRATES: [&str; 8] = [
    "relax_front", "relax_types", "relax_codegen", "relax_asm", "relax_lex",
    "makepad_devhub", "makepad_os_vmm", "makepad_os_nv",
];

/// Where a checkout keeps the unwinder of its residents.
pub const UNWIND_RUNTIME: &str = "libs/relax/compiler/src/aot_unwind/runtime.rs";

#[derive(Clone, Debug)]
pub struct ResidentBuildSpec {
    pub arch: KernelArch,
    pub link_base: u64,
    pub entry_symbol: String,
    pub source: ResidentSource,
    /// Crate and module paths (`relax_front`, `relax_compiler::lower`) whose code is cold.
    pub cold: Vec<String>,
    /// The unwinder the image runs (`aot_unwind/runtime.rs`).
    pub unwind_runtime: PathBuf,
}

#[derive(Clone, Debug)]
pub enum ResidentSource {
    /// Source roots, each with its own features. `std_root` holds `core`, and `alloc` if `alloc`.
    Crates {
        root_crate_name: String,
        root_path: String,
        edition: u32,
        features: Vec<String>,
        deps: Vec<KernelDep>,
        std_root: PathBuf,
        alloc: bool,
    },
    Workspace(ResidentWorkspace),
}

/// A Cargo package, resolved by Relax's own resolver. The process must run in its workspace, as
/// for `makepad check`.
#[derive(Clone, Debug)]
pub struct ResidentWorkspace {
    pub package: String,
    /// Cargo's feature and target flags (`--no-default-features`, `--features`, `--bin`).
    pub flags: Vec<String>,
    /// What the package's own build script answers, which is not run: it is about the C linker.
    pub revision: String,
    /// The packages the image provides to JIT code: `RELAX_SRC_*` and `<package>.src.bin`.
    pub provided: Vec<String>,
}

impl ResidentBuildSpec {
    /// A resident for `arch` at `RESIDENT_BASE`, entered at `_start`.
    pub fn new(arch: KernelArch, source: ResidentSource) -> Self {
        Self {
            arch, link_base: RESIDENT_BASE, entry_symbol: "_start".into(), source,
            cold: COLD_CRATES.map(String::from).to_vec(),
            unwind_runtime: Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join(trampoline::RUNTIME_SOURCE),
        }
    }

    fn machine(&self) -> Machine {
        match self.arch { KernelArch::X86_64 => Machine::X86_64, KernelArch::Aarch64 => Machine::Aarch64 }
    }

    fn runtime_path(&self) -> Result<String, String> {
        self.unwind_runtime.to_str().map(str::to_owned).ok_or_else(|| "non-UTF-8 unwind runtime path".into())
    }

    /// The shared pipeline's description of the image. A workspace loads its own crates.
    fn pipeline(&self) -> Result<KernelBuildSpec, String> {
        let mut spec = KernelBuildSpec {
            arch: self.arch, format: KernelFormat::Elf64, link_base: self.link_base, entry_symbol: self.entry_symbol.clone(),
            root_crate_name: String::new(), root_path: String::new(), edition: 2021, features: Vec::new(), extra_cfgs: Vec::new(),
            deps: Vec::new(), core_root: None, alloc_root: None, linker_symbols: BTreeMap::new(),
        };
        if let ResidentSource::Crates { root_crate_name, root_path, edition, features, deps, std_root, alloc } = &self.source {
            let library = |name: &str| std_root.join(name).join("lib.rs").to_str().map(str::to_owned).ok_or("non-UTF-8 std path");
            spec.root_crate_name = root_crate_name.clone();
            spec.root_path = root_path.clone();
            spec.edition = *edition;
            spec.features = features.clone();
            spec.deps = deps.clone();
            spec.deps.push(KernelDep { name: trampoline::RUNTIME_CRATE.into(), root: self.runtime_path()?, edition: 2021, deps: Vec::new(), features: Vec::new() });
            spec.core_root = Some(library("core")?);
            spec.alloc_root = if *alloc { Some(library("alloc")?) } else { None };
        }
        Ok(spec)
    }
}

pub struct ResidentArtifact {
    pub bytes: Vec<u8>,
    pub entry_va: u64,
    pub link_base: u64,
    pub image_size: u64,
    pub functions_compiled_o3: usize,
    /// Those placed with an equal one (`fold`): each keeps its symbol, at the other's address.
    pub functions_folded: usize,
    pub asm_blocks_assembled: usize,
    /// Frames the unwind table describes.
    pub frames: usize,
    pub sections: Vec<SectionSummary>,
    pub symbols: BTreeMap<String, u64>,
    pub sha256: [u8; 32],
}

fn unwind_arch(arch: KernelArch) -> Arch {
    match arch { KernelArch::X86_64 => Arch::X64SysV, KernelArch::Aarch64 => Arch::Arm64SysV }
}

/// The unwinder's assembly entries for `arch`, and the frames of theirs a panic crosses.
pub(crate) fn trampolines(arch: KernelArch) -> Result<(asm::Output, Vec<(String, Function)>), String> {
    let (object, frames) = trampoline::object(unwind_arch(arch))?;
    Ok((object, frames.into_iter().map(|(name, f)| (name.to_owned(), f)).collect()))
}

/// Emits an optimized body for the hosted target: its code, and how to unwind its frames (offsets
/// from its start). A naked function has no frame the table could describe.
pub(crate) fn emit_function(options: &crate::options::Options, f: &mut rir::Func, arch: KernelArch, freqs: Option<&[f32]>) -> Result<(AotObject, Vec<Function>), String> {
    let conv = match arch { KernelArch::X86_64 => rir::CConv::SysV64, KernelArch::Aarch64 => rir::CConv::Aapcs64 };
    let native = |sig: &mut rir::CSig| {
        if sig.conv == rir::CConv::Host { sig.conv = conv; }
        if sig.conv == conv { Ok(()) } else { Err(format!("calling convention {:?} is unavailable for {arch:?}", sig.conv)) }
    };
    if let Some(sig) = f.aux_if().and_then(|a| a.cabi.as_mut()) { native(sig)?; }
    for bi in 0..f.blocks.len() {
        for inst in &mut *f.blocks.insts_mut(bi) {
            if matches!(inst, rir::Inst::TlsAddr(..) | rir::Inst::Coverage(_)) {
                return Err("requires the JIT's thread-local block or profiling".into());
            }
            f.ops.edit_csig(inst, native)?;
        }
    }
    f.set_baseline(false);
    f.set_full(true);
    f.verify().map_err(|why| format!("after O3: {why}"))?;
    let mut body = match arch {
        KernelArch::X86_64 => x64::compile_freq(options, f, &x64::Env { near: true, ..x64::Env::standalone(true) }, freqs)?,
        KernelArch::Aarch64 => arm64::compile_freq(options, f, &arm64::Env { near: true, ..arm64::Env::standalone(true) }, freqs)?,
    };
    if !body.part_calls.is_empty() { return Err("an unresolved outlined call".into()); }
    let frames = if f.naked() { Vec::new() } else {
        Function::from_compiled(unwind_arch(arch), 0, &body).map_err(|e| format!("unwind information: {e:?}"))?
    };
    let len = rir::split_unwind_info(&body.code).code_len;
    body.code.truncate(len);
    let frame_size = if f.naked() { 0 } else { body.frame_size };
    Ok((AotObject { code: body.code, text_len: body.text_len, frame_size, relocs: body.relocs }, frames))
}

/// `session` for the image: the target's baseline, independent of the build machine.
fn target_session(session: &crate::Session, arch: KernelArch) -> crate::Session {
    let mut options = session.options.clone();
    options.check_target = match arch { KernelArch::X86_64 => CheckTarget::LinuxX64, KernelArch::Aarch64 => CheckTarget::LinuxArm64 };
    options.target = options.check_target.triple().into();
    options.check_windows = false;
    options.cpu = Default::default();
    options.cpu.arm_lse = Some(false); // ARMv8.0
    options.cfgs = ["makepad_os", "relax_standalone", "relax_unwind"].map(String::from).to_vec();
    options.live = false;
    // no loader brings in later the modules a lazy selection leaves out
    options.source_eager = true;
    options.unwind = true;
    options.no_vectorize = false;
    options.const_fuel = false;
    options.ctfe = crate::options::Ctfe::On;
    options.tyck_ahead = false;
    options.opt = vec!["-licmconst".into()]; // host-dependent floating-point immediate costs
    crate::Session { options, runtime: session.runtime.clone() }
}

/// Whether the definition of `id`, or of what a closure or a plain body is part of, is under one
/// of `paths`.
fn defined_under<P: AsRef<str>>(unit: &Unit, id: u32, paths: &[P]) -> bool {
    let mut key = unit.fns[id as usize].key();
    loop {
        match key {
            FnKey::Inst(d, _) => {
                let path = unit.prog.def_path(*d);
                return paths.iter().any(|p| path.strip_prefix(p.as_ref()).is_some_and(|rest| rest.is_empty() || rest.starts_with("::")));
            }
            FnKey::Closure(_, _, parent) | FnKey::Plain(parent) => key = unit.fns[*parent as usize].key(),
            _ => return false,
        }
    }
}

/// The functions whose definitions are under one of `cold`'s paths, by symbol.
fn cold_functions(unit: &Unit, slots: &BTreeMap<u32, String>, cold: &[String]) -> BTreeSet<String> {
    slots.iter().filter(|(&id, _)| defined_under(unit, id, cold)).map(|(_, name)| name.clone()).collect()
}

/// The functions worth the size of all the copies O3 would make: those the source marks
/// (`#[relax(hot)]`, under `cfg(relax_unwind)` here), and the library's that they call, on their
/// own or through others of it. The library's own marks do not count: it has a copy for every type
/// the program sorts or hashes, most of them for cold code. Inlining is bounded in the rest.
/// `callees`: what a function's body names.
pub(crate) fn hot_functions(unit: &Unit, ids: impl Iterator<Item = u32>, callees: impl Fn(u32) -> Vec<u32>) -> BTreeSet<u32> {
    let library = |id| defined_under(unit, id, &["core", "alloc", "std"]);
    let mut hot: BTreeSet<u32> = ids.filter(|&id| !library(id) && match *unit.fns[id as usize].key() {
        FnKey::Plain(of) => crate::jit::is_marked(unit, of),
        _ => crate::jit::is_marked(unit, id),
    }).collect();
    let mut pending: Vec<u32> = hot.iter().copied().collect();
    while let Some(id) = pending.pop() {
        for c in callees(id) {
            if !hot.contains(&c) && library(c) {
                hot.insert(c);
                pending.push(c);
            }
        }
    }
    hot
}

/// The objects only cold code uses: the functions `cold` names, and the read-only data that
/// neither another function nor a table or static reaches.
fn cold_objects(module: &linker::Module, cold: &BTreeSet<String>) -> BTreeSet<usize> {
    let mut owner = BTreeMap::new();
    for (i, o) in module.objects.iter().enumerate() {
        for d in o.defs.iter().filter(|d| d.global) { owner.insert(d.name.as_str(), i); }
    }
    let code = |i: usize| module.objects[i].sections.iter().any(|s| s.exec);
    let mut out: BTreeSet<usize> = cold.iter().filter_map(|n| owner.get(n.as_str()).copied()).collect();
    if out.is_empty() { return out; }
    let uses = module.uses();
    let reach = |from: Vec<usize>| {
        let mut seen = BTreeSet::new();
        let mut pending = from;
        while let Some(i) = pending.pop() {
            for data in uses[i].iter().filter_map(|n| owner.get(n.as_str()).copied()).filter(|&d| !code(d)) {
                if seen.insert(data) { pending.push(data); }
            }
        }
        seen
    };
    // only read-only data can be cold (`image::place`): everything else keeps what it names hot
    let constant = |i: usize| module.objects[i].sections.iter().all(|s| {
        [".rodata", ".srodata", ".data.rel.ro"].iter().any(|stem| linker::family(&s.name, stem))
    });
    let hot = reach((0..module.objects.len()).filter(|&i| !constant(i) && !out.contains(&i)).collect());
    let cold_data = reach(out.iter().copied().collect());
    out.extend(cold_data.difference(&hot));
    out
}

/// Text between two islands of veneers: any branch of it reaches the nearer one, whatever the
/// islands grow to.
const ISLAND_SPACING: u64 = 64 << 20;

/// Gives every ARM64 branch whose target is out of its reach a veneer in an island beside it, and
/// returns which object each island goes behind. A branch keeps its veneer when later ones move the
/// code, so the layout settles. `code`: the object, section and offset of each symbol.
fn add_veneers(
    module: &mut linker::Module, cold: &mut BTreeSet<usize>, code: &BTreeMap<String, (usize, usize, u32)>,
    mut lay_out: impl FnMut(&mut linker::Module, &BTreeSet<usize>, &BTreeMap<usize, usize>) -> Result<Vec<Vec<u64>>, String>,
) -> Result<BTreeMap<usize, usize>, String> {
    let (branches, names) = module.branches();
    let targets: Vec<_> = names.iter().map(|(name, addend)| code.get(name).map(|&(o, s, at)| (o, s, i64::from(at) + addend))).collect();
    let reaches = |from, to| rir::branch_reaches(rir::RelocKind::A64Branch26, from, to);
    let mut behind = BTreeMap::new();
    let mut islands: Vec<(usize, BTreeMap<usize, u32>)> = Vec::new();
    loop {
        let addresses = lay_out(module, cold, &behind)?;
        let far: Vec<_> = branches.iter().filter_map(|b| {
            let (o, s, at) = targets[b.target]?;
            let pc = addresses[b.object][b.section] + u64::from(b.at);
            let out = !module.veneers.contains_key(&(b.object, b.section, b.at)) && !reaches(pc, addresses[o][s].wrapping_add_signed(at));
            out.then_some((b, pc))
        }).collect();
        if far.is_empty() { return Ok(behind); }
        if islands.is_empty() {
            for is_cold in [false, true] {
                let mut text: Vec<_> = module.objects.iter().enumerate().filter(|(oi, _)| cold.contains(oi) == is_cold)
                    .flat_map(|(oi, o)| o.sections.iter().enumerate().map(move |(si, s)| (oi, si, s)))
                    .filter(|(_, _, s)| s.exec && s.name != ".text._start" && linker::family(&s.name, ".text"))
                    .map(|(oi, si, s)| (addresses[oi][si], s.bytes.len() as u64, oi)).collect();
                text.sort_unstable();
                let mut start = text.first().map_or(0, |t| t.0);
                for (i, &(address, len, oi)) in text.iter().enumerate() {
                    if address + len - start < ISLAND_SPACING && i + 1 < text.len() { continue; }
                    start = address + len;
                    let island = module.objects.len();
                    module.objects.push(asm::Output {
                        sections: vec![asm::Section { name: ".text".into(), bytes: Vec::new(), align: 8, exec: true, bss: false }],
                        defs: vec![asm::Def { name: "veneers".into(), section: 0, offset: 0, global: false }],
                        fixups: Vec::new(), seh: Vec::new(),
                    });
                    if is_cold { cold.insert(island); }
                    behind.insert(island, oi);
                    islands.push((island, BTreeMap::new()));
                }
            }
            if islands.is_empty() { return Err("no text section to place veneer islands behind".into()); }
            continue;
        }
        for (b, pc) in far {
            let near = islands.iter_mut().filter(|i| cold.contains(&i.0) == cold.contains(&b.object)).min_by_key(|i| addresses[i.0][0].abs_diff(pc));
            let (island, veneers) = near.ok_or_else(|| format!("no veneers in reach of a branch to {}", names[b.target].0))?;
            let object = &mut module.objects[*island];
            let offset = *veneers.entry(b.target).or_insert_with(|| {
                let bytes = &mut object.sections[0].bytes;
                let at = bytes.len() as u32;
                // ldr x16, [pc + 8]; br x16; .quad target
                bytes.extend([0x5800_0050u32, 0xd61f_0200, 0, 0].into_iter().flat_map(u32::to_le_bytes));
                let (name, addend) = names[b.target].clone();
                object.fixups.push(asm::Fixup { section: 0, at: at + 8, kind: asm::FixKind::Abs64, target: asm::Value::Sym(asm::SymRef::Name(name), addend) });
                at
            });
            module.veneers.insert((b.object, b.section, b.at), (*island, offset));
        }
    }
}

/// Links the image. Err names every undefined symbol, not only the first.
fn link(spec: &ResidentBuildSpec, mut inputs: linker::Inputs, mut cold: BTreeSet<String>) -> Result<ResidentArtifact, String> {
    let machine = spec.machine();
    let count = inputs.functions.len();
    let folded = linker::fold(&mut inputs, &spec.entry_symbol);
    // code is cold where every function it stands for is
    let hot: BTreeSet<_> = folded.iter().filter(|(name, _)| !cold.contains(*name)).map(|(_, to)| to).collect();
    cold.retain(|name| !folded.contains_key(name) && !hot.contains(name));
    let linker::Inputs { mut objects, functions, slots, rir_symbols, asm_blocks, unwind, writable, .. } = inputs;
    let table_object = objects.len();
    objects.push(asm::Output {
        sections: vec![asm::Section { name: trampoline::SECTION.into(), bytes: Vec::new(), align: 8, exec: false, bss: false }],
        defs: Vec::new(), fixups: Vec::new(), seh: Vec::new(),
    });
    let mut module = linker::Module::new(objects, functions, slots, rir_symbols)?;
    module.alias(&folded);
    let mut cold = cold_objects(&module, &cold);
    let mut code = BTreeMap::new();
    for (i, o) in module.objects.iter().enumerate() {
        for d in o.defs.iter().filter(|d| d.global) {
            if code.insert(d.name.clone(), (i, d.section as usize, d.offset)).is_some() {
                return Err(format!("multiple definitions of symbol `{}`", d.name));
            }
        }
    }
    let frames = unwind.len();
    let base = spec.link_base;
    let behind = if spec.arch == KernelArch::Aarch64 {
        add_veneers(&mut module, &mut cold, &code, |module, cold, behind| {
            let traits = image::Traits { cold, writable: &writable, table: trampoline::SECTION, behind };
            Ok(image::lay_out(machine, base, &mut module.objects, &traits, |_| Ok(Vec::new()))?.addresses)
        })?
    } else {
        BTreeMap::new()
    };
    let traits = image::Traits { cold: &cold, writable: &writable, table: trampoline::SECTION, behind: &behind };
    let layout = image::lay_out(machine, base, &mut module.objects, &traits, |addresses| {
        let mut placed = unwind.into_iter().map(|(name, mut f)| {
            let &(object, section, offset) = code.get(&name).ok_or_else(|| format!("unwind information of undefined `{name}`"))?;
            let start = addresses[object][section] + u64::from(offset) - base + u64::from(f.fn_start_off);
            f.fn_start_off = u32::try_from(start).map_err(|_| "image text exceeds 4 GiB")?;
            Ok(f)
        }).collect::<Result<Vec<_>, String>>()?;
        placed.sort_unstable_by_key(|f| f.fn_start_off);
        encode(unwind_arch(spec.arch), placed).map_err(|e| format!("unwind table: {e:?}"))
    })?;
    debug_assert!(!module.objects[table_object].sections[0].bytes.is_empty());

    let mut symbols = module.define(&layout.addresses)?;
    let data = layout.segments.iter().find(|s| s.flags & 2 != 0).map_or(layout.end, |s| s.address);
    let bounds = |name: &str| layout.section(name).map_or((data, data), |s| (s.address, s.address + s.size));
    for (start, end, section) in [("__init_array_start", "__init_array_end", ".init_array"), ("__fini_array_start", "__fini_array_end", ".fini_array")] {
        let (lo, hi) = bounds(section);
        linker::insert(&mut symbols.globals, start, lo)?;
        linker::insert(&mut symbols.globals, end, hi)?;
    }
    for (name, value) in [("__jit_image_start", base), ("__jit_image_end", layout.mapped_end), ("__data_start", data), ("_end", layout.end)] {
        linker::insert(&mut symbols.globals, name, value)?;
    }
    if let Some(tls) = layout.tls {
        for (object, addresses) in module.objects.iter().zip(&layout.addresses) {
            for d in object.defs.iter().filter(|d| d.global) {
                let section = object.sections[d.section as usize].name.as_str();
                if ![".tdata", ".tbss"].iter().any(|stem| linker::family(section, stem)) { continue; }
                let offset = tls.offset(machine, addresses[d.section as usize] + u64::from(d.offset))?;
                // (the field is 32 bits wide and sign-extended by the code)
                linker::insert(&mut symbols.globals, &format!("{}{}", aot_kernel::TLS_OFFSET, d.name), offset as u32 as u64)?;
            }
        }
    }
    let mut undefined = module.undefined(&symbols);
    // ld defines the bounds of a section by its name, for one that has no members too
    undefined.retain(|name| {
        let Some((section, end)) = bound_of(SectionFormat::Elf, name) else { return true };
        let (lo, hi) = bounds(&section);
        symbols.globals.insert(name.clone(), if end { hi } else { lo });
        false
    });
    if !undefined.is_empty() {
        return Err(format!("undefined symbols: {}", undefined.into_iter().collect::<Vec<_>>().join(", ")));
    }
    let entry_va = linker::symbol(&symbols.globals, &spec.entry_symbol)?;
    if !module.in_code(&layout.addresses, entry_va) || spec.arch == KernelArch::Aarch64 && entry_va % 4 != 0 {
        return Err(format!("resident entry {} is outside aligned executable code", spec.entry_symbol));
    }
    let objects = module.relocate(&layout.addresses, &symbols)?;
    let bytes = image::write(machine, &layout, &objects, entry_va)?;
    let sha256 = relax_base::sha256::sha256(&bytes);
    let sections = layout.sections.iter().map(|s| SectionSummary { name: s.name.clone(), address: s.address, size: s.size, alignment: s.align }).collect();
    Ok(ResidentArtifact {
        bytes, entry_va, link_base: base, image_size: layout.mapped_end - base, functions_compiled_o3: count, functions_folded: folded.len(),
        asm_blocks_assembled: asm_blocks, frames, sections, symbols: symbols.globals, sha256,
    })
}

/// What a workspace's own build script would have given its crate.
struct ScriptOutput {
    package: String,
    env: Vec<(String, String)>,
    files: Vec<(String, Vec<u8>)>,
}

thread_local! {
    /// The answer of the load this thread is in (`ScriptOverride`).
    static SCRIPT_OUTPUT: RefCell<Option<ScriptOutput>> = const { RefCell::new(None) };
}

/// Answers one package's build script in the loads of this thread while it lives: no other
/// thread's, and none after it.
struct ScriptOverride;

impl ScriptOverride {
    fn new(output: ScriptOutput) -> Self {
        SCRIPT_OUTPUT.set(Some(output));
        Self
    }
}

impl Drop for ScriptOverride {
    fn drop(&mut self) { SCRIPT_OUTPUT.set(None); }
}

/// Gives `graph` this thread's answer (none: nothing to do) and takes the script it stands for
/// out, so that it does not run. `resolve_package` calls it before it runs the others.
pub(crate) fn answer_script(graph: &mut unitgraph::Graph, target_dir: &str) -> Result<(), String> {
    SCRIPT_OUTPUT.with_borrow(|output| {
        let Some(output) = output else { return Ok(()) };
        while let Some(at) = graph.build_scripts.iter().position(|b| !b.host && graph.pkg[b.krate].1 == output.package) {
            // named by its content: builds beside each other share it or do not meet
            let manifest = output.files.iter().flat_map(|(name, bytes)| [name.as_bytes(), bytes]).flat_map(|b| (b.len() as u64).to_le_bytes().into_iter().chain(b.iter().copied())).collect::<Vec<_>>();
            let out = Path::new(target_dir).join("build").join(format!("{}-resident-{}", output.package, crate::sha256::sha256_hex(&manifest))).join("out");
            std::fs::create_dir_all(&out).map_err(|e| format!("{}: {e}", out.display()))?;
            for (name, bytes) in &output.files {
                crate::pack::write_atomic(&out, name, bytes).map_err(|e| format!("{name}: {e}"))?;
            }
            let script = graph.build_scripts.remove(at);
            for b in &mut graph.build_scripts {
                b.links_deps.retain(|&d| d != at);
                for d in b.links_deps.iter_mut().filter(|d| **d > at) { *d -= 1; }
            }
            for k in script.krates() {
                graph.env[k].push(("OUT_DIR".into(), out.display().to_string()));
                graph.env[k].extend(output.env.iter().cloned());
            }
        }
        Ok(())
    })
}

/// Whether a build script of this role is run, as a process of its own.
fn needs_process(role: &unitgraph::ScriptRole) -> bool {
    use unitgraph::ScriptRole::*;
    match role {
        Artefact | ToRemove => true,
        Native(_) | Answered(_) | SelfStamp | RelaxCompiler | SolidcoreFixes => false,
    }
}

/// The answer to the package's build script, from the unit graph: the image's revision and the
/// source identity of each provided crate. The script's link lines describe a linker this build
/// has none of.
fn workspace_script(session: &Arc<crate::Session>, w: &ResidentWorkspace) -> Result<ScriptOutput, String> {
    let units = unitgraph::unit_graph(session, &crate::run::workspace_dir(), &w.package, &w.flags, true, &[])?;
    let graph = unitgraph::load_with_profile(&units, false, false, None)?;
    if cfg!(makepad_os) {
        let run: BTreeSet<_> = graph.build_scripts.iter().map(|b| (graph.pkg[b.krate].1.as_str(), b))
            .filter(|(name, b)| *name != w.package && needs_process(&unitgraph::script_role(name, b))).map(|(name, _)| name).collect();
        if !run.is_empty() {
            return Err(format!("this system starts no processes, and Relax answers no build script of {}", run.into_iter().collect::<Vec<_>>().join(", ")));
        }
    }
    let packages: Vec<_> = graph.crates.iter().zip(&graph.pkg).map(|(c, (dir, name, version))| crate::srchash::SrcPkg {
        name: name.clone(), version: version.clone(), dir: dir.clone(), features: c.features.clone(),
        deps: c.deps.iter().map(|d| d.0).collect(), proc_macro: c.proc_macro,
    }).collect();
    let mut output = ScriptOutput { package: w.package.clone(), env: vec![("MAKEPAD_OS_GIT_REV".into(), w.revision.clone())], files: Vec::new() };
    for name in &w.provided {
        let root = packages.iter().position(|p| p.name == *name).ok_or_else(|| format!("{name} is not a dependency of {}", w.package))?;
        let manifest = crate::srchash::closure_manifest(&packages, root);
        output.env.push((format!("RELAX_SRC_{}", name.replace('-', "_")), format!("{:016x}", crate::srchash::manifest_hash(&manifest))));
        output.files.push((format!("{name}.src.bin"), crate::srchash::encode_manifest(&manifest)));
    }
    Ok(output)
}

/// Adds a library on `core` alone to a loaded program.
fn add_library(unit: &mut Unit, name: &str, root: &str) -> Result<u32, String> {
    let (first, imports, errors) = (unit.prog.defs.len(), unit.prog.imports.len(), unit.prog.errors.len());
    let core = unit.core_crate;
    let cfg = crate::cfg::CfgSet::host(&unit.prog.session, &[]);
    let deps = vec![(unit.prog.syms.intern("core"), core)];
    let krate = unit.prog.load_crate_deferred(name, root, 2021, cfg, deps)?;
    unit.prog.resolve_imports_from(imports);
    let defs: Vec<_> = (first..unit.prog.defs.len()).map(|n| DefId(n as u32)).collect();
    let mut failed = unit.prog.errors[errors..].to_vec();
    failed.extend(unit.tcx.collect_added(&unit.prog, &defs, false));
    if failed.is_empty() { Ok(krate) } else { Err(failed.join("\n")) }
}

/// The program's panic handler, or the unwind runtime's: core's hook, then the unwind.
fn bind_panic_handler(unit: &mut Unit) -> Result<(), String> {
    if unit.aot_panic_handler.is_some() { return Ok(()); }
    let handler = (0..unit.prog.defs.len()).map(|n| DefId(n as u32))
        .find(|&d| unit.prog.def(d).kind == crate::program::DefKind::Fn && unit.prog.name(d) == trampoline::PANIC);
    unit.aot_panic_handler = Some(handler.ok_or("the unwind runtime has no panic handler")?);
    Ok(())
}

/// Lowers, optimizes and links the loaded program.
fn compile(unit: &mut Unit, blocks: &aot_kernel::AsmBlocks, spec: &ResidentBuildSpec, pipeline: &KernelBuildSpec) -> Result<ResidentArtifact, String> {
    bind_panic_handler(unit)?;
    let mut report = KernelAuditReport::default();
    let inputs = aot_kernel::compile_unit(unit, blocks, pipeline, false, &mut report)?;
    if !report.gaps.is_empty() { return Err(report.gaps.join("\n")); }
    let cold = cold_functions(unit, &inputs.slots, &spec.cold);
    link(spec, inputs, cold)
}

/// Names source files (`file!()`, panic locations) from the root of `checkout` in the images this
/// process builds, so that an image does not depend on where its checkout lies. The process must
/// run in `checkout`, and have named no file from elsewhere before.
pub fn name_files_from(checkout: &Path) -> Result<(), String> {
    let manifest = checkout.join("Cargo.toml");
    match crate::builtins::file_macro_path(manifest.to_str().ok_or("non-UTF-8 checkout path")?).as_str() {
        "Cargo.toml" => Ok(()),
        _ => Err(format!("this process names source files from another root than {}", checkout.display())),
    }
}

/// A resident's workspace before it has a unit.
struct LoadedWorkspace {
    prog: crate::program::Program,
    tcx: crate::tcx::Tcx,
    core: u32,
    root: u32,
    blocks: aot_kernel::AsmBlocks,
}

/// The program of `w` under `session`'s target, its declarations, `core`, its crate and its module
/// assembly. It is loaded as a device boots an app: `makepad run`'s own load would link the run of
/// confined build scripts, which a resident has no system calls for, into every resident that
/// builds one.
fn load_workspace(session: &Arc<crate::Session>, w: &ResidentWorkspace) -> Result<LoadedWorkspace, String> {
    crate::pmhost::install();
    let workspace = crate::run::workspace_dir();
    let resolved = {
        let _answer = ScriptOverride::new(workspace_script(session, w)?);
        crate::run::resolve_package(session, &workspace, &w.package, &w.flags, "", &crate::dirs::relax_dir().display().to_string(), &crate::std_dir(), crate::run::ResolveFor::Prewarm, true, None)
            .map_err(|e| match e {
                crate::run::ResolveError::Failed(e) => e,
                crate::run::ResolveError::ProvidedChanged(change) => format!("provided crate mismatch: {change:?}"),
            })?
    };
    let g = &resolved.g;
    let overflow = resolved.cfgs[g.root].holds("overflow_checks");
    let std = crate::std_pre_crates(session, crate::std_simd_wanted(g.crates.iter().map(|c| c.src_path.as_str())), overflow);
    let std_count = std.len();
    let (pre, index) = crate::run::boot_crate_recipe(std, &g.crates, &resolved.cfgs, &resolved.order);
    let root = *index.get(g.root).filter(|&&k| k < pre.len()).ok_or("the package's crate did not load")?;
    let envs = g.crate_envs(&resolved.cfgs, &crate::crates::config_env())?;
    let envs: Vec<_> = resolved.order.iter().map(|&k| (index[k], envs[k].clone())).collect();
    let mut prog = crate::cache::parse_boot_front(session, &pre, &envs, std_count, None, false, |_, _| {})?;
    let core = prog.prelude_crate.ok_or("missing core crate")?;
    let mut tcx = crate::tcx::Tcx::new();
    // (impl headers can hold constants: coherence waits for the unit)
    tcx.collect_declarations(&prog);
    let blocks = std::mem::take(&mut prog.global_asms);
    Ok(LoadedWorkspace { prog, tcx, core, root: root as u32, blocks })
}

/// Checks the loaded workspace, and adds the libraries of the image that are not the workspace's.
fn complete_workspace(unit: &mut Unit, root: u32, blocks: &mut aot_kernel::AsmBlocks, spec: &ResidentBuildSpec) -> Result<(), String> {
    unit.hydrate.mark_ready();
    unit.tcx.check_coherence(&unit.prog);
    let mut errors = unit.tcx.errors.clone();
    errors.extend_from_slice(crate::domain::boot_unit_errors(unit));
    if !errors.is_empty() {
        errors.sort();
        errors.dedup();
        return Err(errors.join("\n"));
    }
    add_library(unit, trampoline::RUNTIME_CRATE, &spec.runtime_path()?)?;
    let builtins = unit.prog.crates.iter().position(|c| unit.prog.syms.str(c.name) == "compiler_builtins");
    let builtins = match builtins {
        Some(krate) => krate as u32,
        None => add_library(unit, "compiler_builtins", &format!("{}/compiler_builtins/src/lib.rs", crate::std_dir()))?,
    };
    blocks.append(&mut unit.prog.global_asms);
    aot_kernel::bind_aot_unit(unit, root, Some(builtins));
    Ok(())
}

fn compile_loaded(session: &Arc<crate::Session>, spec: &ResidentBuildSpec, pipeline: &KernelBuildSpec, w: &ResidentWorkspace) -> Result<ResidentArtifact, String> {
    let LoadedWorkspace { prog, tcx, core, root, mut blocks } = load_workspace(session, w)?;
    // (nothing between the two: `with_aot_unit` retires the unit however its work ends)
    aot_kernel::with_aot_unit(Unit::new_aux(prog, tcx, core), |unit| {
        complete_workspace(unit, root, &mut blocks, spec)?;
        compile(unit, &blocks, spec, pipeline)
    })
}

/// Compiles and links a resident image.
pub fn compile_resident_o3(session: &Arc<crate::Session>, spec: &ResidentBuildSpec) -> Result<ResidentArtifact, String> {
    if session.options.no_codegen { return Err("resident emission disabled by no_codegen".into()); }
    let session = Arc::new(target_session(session, spec.arch));
    let pipeline = spec.pipeline()?;
    if let ResidentSource::Workspace(w) = &spec.source { return compile_loaded(&session, spec, &pipeline, w); }
    let (unit, blocks) = aot_kernel::load_unit(&session, &pipeline, false, &mut KernelAuditReport::default())?;
    aot_kernel::with_aot_unit(unit, |unit| compile(unit, &blocks, spec, &pipeline))
}

#[cfg(test)]
mod tests {
    //! Compiles freestanding programs into resident images. Every host checks both architectures'
    //! files. A Linux host also runs its own.
    use super::*;
    use crate::aot_unwind::{Action, UnwindTable};
    use makepad_os_core::self_update::CompatTuple;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture(PathBuf);

    impl Fixture {
        fn new(source: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!("relax-aot-resident-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("main.rs"), source).unwrap();
            Self(dir)
        }

        fn spec(&self, arch: KernelArch) -> ResidentBuildSpec {
            let source = ResidentSource::Crates {
                root_crate_name: "resident".into(), root_path: self.0.join("main.rs").to_str().unwrap().into(), edition: 2021,
                features: Vec::new(), deps: Vec::new(), std_root: concat!(env!("CARGO_MANIFEST_DIR"), "/std").into(), alloc: false,
            };
            ResidentBuildSpec::new(arch, source)
        }

        fn compile(&self, arch: KernelArch, cold: &[&str]) -> Result<ResidentArtifact, String> {
            let mut spec = self.spec(arch);
            spec.cold = cold.iter().map(|c| c.to_string()).collect();
            compile_resident_o3(&Arc::new(crate::Session::default()), &spec)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    fn u16_at(b: &[u8], at: usize) -> usize { u16::from_le_bytes(b[at..at + 2].try_into().unwrap()).into() }
    fn u32_at(b: &[u8], at: usize) -> u32 { u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) }
    fn u64_at(b: &[u8], at: usize) -> u64 { u64::from_le_bytes(b[at..at + 8].try_into().unwrap()) }

    #[derive(Clone, Copy, Debug)]
    struct Header { kind: u32, flags: u32, offset: u64, address: u64, filesz: u64, memsz: u64, align: u64 }

    fn program_headers(b: &[u8]) -> Vec<Header> {
        let at = u64_at(b, 32) as usize;
        (0..u16_at(b, 56)).map(|i| at + i * 56).map(|p| Header {
            kind: u32_at(b, p), flags: u32_at(b, p + 4), offset: u64_at(b, p + 8), address: u64_at(b, p + 16),
            filesz: u64_at(b, p + 32), memsz: u64_at(b, p + 40), align: u64_at(b, p + 48),
        }).collect()
    }

    /// Name, address, file offset and size of each section, found through `.shstrtab`.
    fn section_headers(b: &[u8]) -> Vec<(String, u64, usize, usize)> {
        let (at, count, names) = (u64_at(b, 40) as usize, u16_at(b, 60), u16_at(b, 62));
        let names = u64_at(b, at + names * 64 + 24) as usize;
        (1..count).map(|i| at + i * 64).map(|s| {
            let name = &b[names + u32_at(b, s) as usize..];
            let name = &name[..name.iter().position(|&c| c == 0).unwrap()];
            (String::from_utf8(name.to_vec()).unwrap(), u64_at(b, s + 16), u64_at(b, s + 24) as usize, u64_at(b, s + 32) as usize)
        }).collect()
    }

    /// The tables of the resident JIT, thread-locals, and panics through frames with destructors
    /// and through a frame the image's table does not have, as the JIT's code has none.
    const PROGRAM: &str = r##"
#![no_std]
#![no_main]
#![feature(thread_local)]
use core::cell::Cell;
use core::sync::atomic::{AtomicU64, Ordering};

#[cfg(relax)]
compile_error!("no Relax runtime runs a resident");

#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(".section .text._start, \"ax\"", ".global _start", "_start:", "xor ebp, ebp", "call {main}", "ud2", main = sym main);
#[cfg(target_arch = "aarch64")]
core::arch::global_asm!(".section .text._start, \"ax\"", ".global _start", "_start:", "mov x29, xzr", "bl {main}", "brk #1", main = sym main);

#[repr(C)]
pub struct Entry { name: &'static str, run: fn(u64) -> u64, flags: u64 }
fn double(n: u64) -> u64 { n * 2 }
#[used]
#[link_section = "relax_api"]
static ENTRY: Entry = Entry { name: "double", run: double, flags: 7 };
#[used]
#[link_section = "relax_api_meta"]
static META: [&str; 2] = ["double", "fn(u64) -> u64"];
#[used]
#[link_section = "mkp_jit_id"]
static ID: [u8; 160] = *include_bytes!("id.bin");
#[used]
#[link_section = "mkp_jit_compat"]
static COMPAT: [u8; 24] = *include_bytes!("compat.bin");
#[used]
#[link_section = "mkp_jit_symbols"]
static SYMBOLS: [(&str, unsafe extern "C" fn(u64) -> !); 1] = [("exit", exit)];

extern "C" {
    static __start_relax_api: Entry;
    static __stop_relax_api: Entry;
}

#[repr(align(64))]
struct Aligned(Cell<u64>);
#[thread_local]
static FIRST: Cell<u64> = Cell::new(41);
#[thread_local]
static WIDE: Aligned = Aligned(Cell::new(0x55));
#[thread_local]
static ZERO: Cell<[u64; 5]> = Cell::new([0; 5]);

#[cfg(target_arch = "x86_64")]
unsafe fn syscall(n: [usize; 2], a: usize, b: usize, c: usize) -> isize {
    let result: isize;
    core::arch::asm!("syscall", inlateout("rax") n[0] as isize => result, in("rdi") a, in("rsi") b, in("rdx") c, in("r10") 0, lateout("rcx") _, lateout("r11") _);
    result
}
#[cfg(target_arch = "aarch64")]
unsafe fn syscall(n: [usize; 2], a: usize, b: usize, c: usize) -> isize {
    let result: isize;
    core::arch::asm!("svc #0", in("x8") n[1], inlateout("x0") a as isize => result, in("x1") b, in("x2") c, in("x3") 0);
    result
}

unsafe extern "C" fn exit(code: u64) -> ! {
    syscall([231, 94], code as usize, 0, 0);
    loop {}
}

#[no_mangle]
unsafe extern "C" fn __mkp_unwind_abort(why: *const u8, len: usize) -> ! {
    syscall([1, 64], 2, why as usize, len);
    exit(if core::slice::from_raw_parts(why, len) == b"panic in a destructor during cleanup" { 98 } else { 99 })
}

#[repr(C, align(64))]
struct Block([u8; 4096]);
static mut HEADERS: Block = Block([0; 4096]);
static mut TLS: Block = Block([0; 4096]);

/// Sets up this thread's block from the file's `PT_TLS`.
unsafe fn thread() {
    #[cfg(target_arch = "x86_64")]
    let file = syscall([2, 0], b"/proc/self/exe\0".as_ptr() as usize, 0, 0);
    #[cfg(target_arch = "aarch64")]
    let file = syscall([0, 56], -100isize as usize, b"/proc/self/exe\0".as_ptr() as usize, 0);
    let headers = &raw mut HEADERS as *mut u8;
    if syscall([0, 63], file as usize, headers as usize, 4096) != 4096 { exit(90); }
    let word = |at: usize| (headers.add(at) as *const u64).read_unaligned() as usize;
    let count = (headers.add(56) as *const u16).read_unaligned() as usize;
    let Some(h) = (0..count).map(|i| word(32) + i * 56).find(|&h| word(h) as u32 == 7) else { exit(91) };
    let (template, filesz, memsz, align) = (word(h + 16), word(h + 32), word(h + 40), word(h + 48));
    let area = &raw mut TLS as *mut u8;
    #[cfg(target_arch = "x86_64")]
    let (block, tp) = { let tp = area.add(2048); (tp.sub((template + memsz).next_multiple_of(align) - template), tp) };
    #[cfg(target_arch = "aarch64")]
    let (block, tp) = { let _ = memsz; (area.add(16usize.next_multiple_of(align)), area) };
    let mut i = 0;
    while i < filesz { block.add(i).write_volatile((template as *const u8).add(i).read()); i += 1; }
    #[cfg(target_arch = "x86_64")]
    { (tp as *mut usize).write(tp as usize); syscall([158, 0], 0x1002, tp as usize, 0); }
    #[cfg(target_arch = "aarch64")]
    core::arch::asm!("msr tpidr_el0, {}", in(reg) tp);
}

static LOG: AtomicU64 = AtomicU64::new(0);
fn log(n: u64) { LOG.store(LOG.load(Ordering::Relaxed) * 10 + n, Ordering::Relaxed); }

struct Loud(u64);
impl Drop for Loud { fn drop(&mut self) { log(self.0); } }
/// A destructor with a caught panic of its own.
struct Nested;
impl Drop for Nested {
    fn drop(&mut self) {
        if !catch(|| { let _d = Loud(4); fail(9); }) { log(0); }
        log(5);
    }
}

fn catch<F: FnOnce()>(f: F) -> bool {
    fn run<F: FnOnce()>(data: *mut u8) { if let Some(f) = unsafe { (*data.cast::<Option<F>>()).take() } { f() } }
    let mut f = Some(f);
    unsafe { core::intrinsics_rt::catch_panic(run::<F>, (&raw mut f).cast(), true) }
}

#[inline(never)]
fn fail(n: u64) -> u64 {
    if n > 3 { panic!("no {n}"); }
    n
}

#[inline(never)]
fn deep(n: u64, scale: f64) -> f64 {
    let _d = Loud(1);
    let kept = scale * 1.5;
    let r = if n == 0 { fail(LOG.load(Ordering::Relaxed) + 8) } else { deep(n - 1, scale) as u64 };
    kept + r as f64
}

#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(".global foreign", "foreign:", "push rbp", "mov rbp, rsp", "call rdi", ".global foreign_return", "foreign_return:", "xor eax, eax", "pop rbp", "ret",
    ".global foreign_caught", "foreign_caught:", "mov eax, 1", "pop rbp", "ret");
#[cfg(target_arch = "aarch64")]
core::arch::global_asm!(".global foreign", "foreign:", "stp x29, x30, [sp, #-16]!", "mov x29, sp", "blr x0", ".global foreign_return", "foreign_return:", "mov w0, #0", "ldp x29, x30, [sp], #16", "ret",
    ".global foreign_caught", "foreign_caught:", "mov w0, #1", "ldp x29, x30, [sp], #16", "ret");

mod image_unwind;
use image_unwind::*;
macro_rules! native_raise_sym { () => { "relax_native_raise_stub" } }
include!("stub.rs");
extern "C-unwind" fn native_raise() -> ! { panic!("of the JIT's code") }

// The frame record of a call from the image, where unwind.rs's walk enters the stub.
#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(".global jit_raise", "jit_raise:", "push rbp", "jmp {stub}", stub = sym relax_native_raise_stub);
#[cfg(target_arch = "aarch64")]
core::arch::global_asm!(".global jit_raise", "jit_raise:", "stp x29, x30, [sp, #-16]!", "b {stub}", stub = sym relax_native_raise_stub);

extern "C-unwind" {
    /// Calls `f`: 1 if `boundary` caught its panic here.
    fn foreign(f: extern "C-unwind" fn()) -> u64;
    static foreign_return: u8;
    static foreign_caught: u8;
    fn __mkp_land(regs: *const Registers) -> !;
    fn jit_raise();
}
extern "C" { fn relax_native_raise_stub(); }
/// The state `foreign`'s catch restores, None where it has no catch.
static mut CATCH: Option<UnwindState> = None;
/// The sp of the thread's recovery point, 0 for none.
static mut RECOVERY: u64 = u64::MAX;
/// Whether `foreign` is known as code the image compiled.
static mut COMPILED: bool = true;
static mut LANDING: Registers = Registers { pc: 0, fp: 0, sp: 0, lr: 0, gpr: [0; 10], fpr: [0; 8] };
/// `foreign`, by pointer: how the image calls code it compiled.
fn foreign_call(f: extern "C-unwind" fn()) -> u64 { unsafe { core::hint::black_box(foreign as unsafe extern "C-unwind" fn(_) -> _)(f) } }
/// Code the image compiled, whose panic no frame of its own catches.
fn jit_call() { unsafe { core::hint::black_box(jit_raise as unsafe extern "C-unwind" fn())() } }

unsafe extern "C-unwind" fn boundary(regs: *const Registers) -> ! {
    let mut regs = *regs;
    if let Some(caller) = regs.past_raise_stub(relax_native_raise_stub as unsafe extern "C" fn() as usize as u64) { __mkp_unwind_from(&caller) }
    if !regs.in_jit_call(RECOVERY, |pc| COMPILED && pc == &raw const foreign_return as u64) { abort("panic reached a frame that cannot unwind"); }
    if regs.block::<36>()[..2] != [regs.fp, regs.pc] { exit(18); }
    if let Some(state) = CATCH {
        __mkp_set_unwind_state(state);
        regs.pc = &raw const foreign_caught as u64;
        LANDING = regs;
        __mkp_land(&raw const LANDING)
    }
    let frame = regs.fp as *const u64;
    (regs.pc, regs.fp, regs.sp) = (*frame.add(1), *frame, regs.fp + 16);
    __mkp_unwind_from(&regs)
}

extern "C-unwind" fn fail_inside() { let _d = Loud(6); fail(8); }
/// A destructor whose panic a foreign frame catches.
struct Foreign;
impl Drop for Foreign {
    fn drop(&mut self) {
        unsafe {
            let before = __mkp_unwind_state();
            CATCH = Some(before);
            if before.panics != 1 || before.cleaning == 0 || foreign_call(fail_inside) != 1 || __mkp_unwind_state() != before { exit(10); }
            CATCH = None;
        }
        log(7);
    }
}

/// A destructor whose panics leave foreign frames, or start in the JIT's code, and end in its own catches.
struct Crossed;
impl Drop for Crossed {
    fn drop(&mut self) {
        let before = unsafe { __mkp_unwind_state() };
        for raise in [(|| { foreign_call(fail_inside); }) as fn(), jit_call] {
            if !catch(|| { let _d = Loud(4); raise(); }) || unsafe { __mkp_unwind_state() != before } { unsafe { exit(13) } }
        }
        log(8);
    }
}

/// A destructor whose panic leaves it past a frame that does not catch.
struct Escapes(fn());
impl Drop for Escapes { fn drop(&mut self) { let _d = Loud(1); (self.0)(); } }

/// What a child takes from `boundary` before it panics.
static mut LOSE: Option<fn()> = None;
/// Whether the panic hook does as code past a recovery point that cut it away, or panics.
static LEAVES: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// The same code twice, unwound through, and twice where pointers to it are compared.
#[no_mangle]
#[inline(never)]
fn twin_a(n: u64) -> u64 { let _d = Loud(2); fail(n) + 1 }
#[no_mangle]
#[inline(never)]
fn twin_b(n: u64) -> u64 { let _d = Loud(2); fail(n) + 1 }
#[no_mangle]
#[inline(never)]
fn apart_a(n: u64) -> u64 { n * 5 + 3 }
#[no_mangle]
#[inline(never)]
fn apart_b(n: u64) -> u64 { n * 5 + 3 }

/// A thread's first function: nothing is below it to unwind to.
extern "C" fn start() { fail(5); }

/// The exit code of a child process that runs `f`, 0 if that returns.
unsafe fn child(f: fn()) -> u32 {
    // (aarch64 has no fork: clone with SIGCHLD)
    let child = syscall([57, 220], 17, 0, 0);
    if child == 0 { f(); exit(0); }
    let mut status = 0u32;
    if syscall([61, 260], child as usize, &raw mut status as usize, 0) != child { exit(12); }
    status >> 8
}

unsafe extern "C" fn main() -> ! {
    thread();
    if FIRST.get() != 41 || WIDE.0.get() != 0x55 || &raw const WIDE as usize % 64 != 0 || ZERO.get() != [0; 5] { exit(1); }
    FIRST.set(FIRST.get() + 1);
    ZERO.set([1, 2, 3, 4, FIRST.get()]);
    if ZERO.get()[4] != 42 || WIDE.0.get() != 0x55 { exit(2); }
    let entry = &raw const __start_relax_api;
    if (&raw const __stop_relax_api).offset_from(entry) != 1 || ((*entry).run)((*entry).flags) != 14 { exit(3); }
    if catch(|| { fail(3); }) { exit(4); }
    let (scale, mut kept) = (f64::from(FIRST.get() as u32), 0.0);
    let caught = catch(|| {
        let _last = Loud(3);
        let _nested = Nested;
        kept = deep(1, scale);
    });
    if !caught || kept != 0.0 || scale != 42.0 { exit(5); }
    if LOG.load(Ordering::Relaxed) != 11453 { exit(6); }
    if !catch(|| { fail(7); }) { exit(7); }

    LOG.store(0, Ordering::Relaxed);
    if !catch(|| { twin_a(8); }) || !catch(|| { let _d = Loud(3); twin_b(9); }) || LOG.load(Ordering::Relaxed) != 223 { exit(24); }
    let apart = core::hint::black_box([apart_a as fn(u64) -> u64, apart_b]);
    if apart[0] as usize == apart[1] as usize || apart.map(|f| f(2)) != [13; 2] { exit(25); }

    let wide = core::hint::black_box([-5i128, 1 << 100, i128::MIN]);
    if wide.map(|n| n as f64) != [-5.0, 1267650600228229401496703205376.0, -170141183460469231731687303715884105728.0] { exit(8); }
    if wide.map(|n| n as u128 as f32) != [f32::INFINITY, 1267650600228229401496703205376.0, 170141183460469231731687303715884105728.0] { exit(9); }

    __mkp_set_unwind_boundary(boundary);
    LOG.store(0, Ordering::Relaxed);
    let caught = catch(|| {
        let _last = Loud(3);
        let _foreign = Foreign;
        foreign_call(fail_inside);
    });
    if !caught || LOG.load(Ordering::Relaxed) != 6673 || core::intrinsics_rt::panicking() { exit(11); }

    LOG.store(0, Ordering::Relaxed);
    let caught = catch(|| {
        let _last = Loud(3);
        let _crossed = Crossed;
        jit_call();
    });
    // the outer panic goes on past a boundary after the inner ones
    let after = catch(|| { let _d = Loud(2); foreign_call(fail_inside); });
    if !caught || !after || LOG.load(Ordering::Relaxed) != 6448362 || core::intrinsics_rt::panicking() { exit(14); }

    if child(|| { catch(|| { let _d = Escapes(|| { foreign_call(fail_inside); }); fail(8); }); }) != 98 { exit(15); }
    if child(|| { catch(|| { let _d = Escapes(jit_call); fail(8); }); }) != 98 { exit(16); }
    if child(|| start()) != 99 { exit(17); }
    // a frame that is no JIT code's, a thread without a recovery point, and one below the frame
    for lose in [(|| unsafe { COMPILED = false }) as fn(), || unsafe { RECOVERY = 0 }, || unsafe { RECOVERY = &raw const LOSE as u64 }] {
        LOSE = Some(lose);
        if child(|| { catch(|| { if let Some(lose) = unsafe { LOSE } { lose() } foreign_call(fail_inside); }); }) != 99 { exit(19); }
    }
    // a panic in the panic hook aborts, until a recovery point puts back the state from before it
    core::panicking::set_hook_fn(Some(|_| {
        let state = unsafe { __mkp_unwind_state() };
        if state.panics != 1 | 1 << 63 { unsafe { exit(20) } }
        if !LEAVES.load(Ordering::Relaxed) { fail(4); }
        core::panicking::set_hook_fn(None);
        unsafe { __mkp_set_unwind_state(UnwindState { panics: 1, ..state }) }
        if !catch(|| { fail(9); }) { unsafe { exit(23) } }
    }));
    if child(|| { catch(|| { fail(8); }); }) != 99 { exit(21); }
    LEAVES.store(true, Ordering::Relaxed);
    if !catch(|| { fail(8); }) || core::intrinsics_rt::panicking() { exit(22); }
    exit(42)
}
"##;

    const COMPAT: CompatTuple = CompatTuple { pal_version: 7, handoff_version: 0, video_version: 0, hv_version: 3 };

    fn program() -> Fixture {
        let fixture = Fixture::new(PROGRAM);
        std::fs::write(fixture.0.join("image_unwind.rs"), include_str!("jit/image_unwind.rs")).unwrap();
        // the native raise's stub, of both architectures
        let blocks: Vec<_> = include_str!("jit/unwind.rs").split("std::arch::global_asm!(").skip(1).take(2).map(|b| b.split_once("\n);").unwrap().0).collect();
        let stub: String = ["x86_64", "aarch64"].iter().zip(&blocks).map(|(arch, b)| format!("#[cfg(target_arch = \"{arch}\")]\ncore::arch::global_asm!({b}\n);\n")).collect();
        std::fs::write(fixture.0.join("stub.rs"), stub).unwrap();
        std::fs::write(fixture.0.join("id.bin"), [0xa5; 160]).unwrap();
        std::fs::write(fixture.0.join("compat.bin"), COMPAT.to_section()).unwrap();
        fixture
    }

    fn check_file(arch: KernelArch, a: &ResidentArtifact) {
        let b = &a.bytes;
        let arm = arch == KernelArch::Aarch64;
        assert_eq!(&b[..7], b"\x7fELF\x02\x01\x01");
        assert_eq!((u16_at(b, 16), u16_at(b, 18)), (2, if arm { 183 } else { 62 }), "ET_EXEC of the machine");
        assert_eq!((a.link_base, u64_at(b, 24)), (RESIDENT_BASE, a.entry_va));
        assert_eq!(a.sha256, relax_base::sha256::sha256(b));
        let headers = program_headers(b);
        let loads: Vec<_> = headers.iter().filter(|h| h.kind == 1).collect();
        let hot = if arm { image::PF_MAKEPAD_HOT } else { 0 };
        assert_eq!(loads[0].address, RESIDENT_BASE);
        assert_eq!(loads[..3].iter().map(|h| h.flags).collect::<Vec<_>>(), [5 | hot, 4 | hot, 6 | hot]);
        assert!(loads[3..].iter().all(|h| arm && h.flags & (hot | 2) == 0), "{loads:?}");
        for pair in loads.windows(2) {
            assert!((pair[0].address + pair[0].memsz).next_multiple_of(4096) <= pair[1].address, "{pair:?}");
            assert!(pair[0].offset + pair[0].filesz <= pair[1].offset, "{pair:?}");
        }
        for h in &loads {
            assert_eq!((h.offset % h.align, h.address % h.align), (0, 0), "{h:?}");
            assert!(h.filesz <= h.memsz && h.offset + h.filesz <= b.len() as u64, "{h:?}");
        }
        assert!(loads[0].address <= a.entry_va && a.entry_va < loads[0].address + loads[0].filesz);

        let tls = headers.iter().find(|h| h.kind == 7).unwrap();
        assert_eq!((tls.align, tls.address % 64), (64, 0));
        assert!(tls.filesz >= 72 && tls.memsz >= tls.filesz + 40, "{tls:?}");
        assert!(loads[2].address <= tls.address && tls.address + tls.filesz <= loads[2].address + loads[2].filesz);
        let template = &b[tls.offset as usize..][..tls.filesz as usize];
        assert!([41, 0x55].iter().all(|v| template.chunks(8).any(|w| w == u64::to_le_bytes(*v))), "initial values");

        let sections = section_headers(b);
        let find = |name: &str| sections.iter().find(|s| s.0 == name).unwrap_or_else(|| panic!("no {name} in {sections:?}"));
        find(".shstrtab");
        for (name, size) in [("mkp_jit_id", 160), ("mkp_jit_compat", CompatTuple::SECTION_SIZE), ("relax_api", 32), ("relax_api_meta", 32), ("mkp_jit_symbols", 24)] {
            let &(_, address, offset, len) = find(name);
            assert_eq!((len, address % 8), (size, 0), "{name}");
            let h = loads.iter().find(|h| h.address <= address && address < h.address + h.filesz).unwrap();
            assert_eq!(offset as u64, h.offset + address - h.address, "{name}");
            assert_eq!(h.flags & 3, 0, "{name} is read-only");
        }
        assert_eq!(&b[find("mkp_jit_id").2..][..160], &[0xa5; 160]);
        assert_eq!(CompatTuple::of_resident(b), Ok(Some(COMPAT)));
        let run = u64_at(b, find("relax_api").2 + 16);
        assert!(loads[0].address <= run && run < loads[0].address + loads[0].filesz, "a relocated function pointer");

        let &(_, address, offset, len) = find("mkp_unwind");
        assert_eq!((a.symbols["__start_mkp_unwind"], a.symbols["__stop_mkp_unwind"]), (address, address + len as u64));
        let table = UnwindTable::parse(&b[offset..offset + len]).unwrap();
        assert!(a.frames > 0);
        let caught = a.symbols["__mkp_try_caught"] - RESIDENT_BASE;
        let frame = table.lookup(u32::try_from(a.symbols["__mkp_try_return"] - 1 - RESIDENT_BASE).unwrap()).unwrap();
        let Some(Action::Catch(pad)) = frame.site.map(|s| s.action) else { panic!("{:?}", frame.site) };
        assert_eq!(u64::from(frame.fn_start_off + pad), caught);

        assert!(a.functions_folded > 0);
        assert_eq!(a.symbols["twin_a"], a.symbols["twin_b"], "equal code is placed once");
        assert_ne!(a.symbols["apart_a"], a.symbols["apart_b"], "pointers to these are compared");
        let twin = table.lookup(u32::try_from(a.symbols["twin_a"] - RESIDENT_BASE).unwrap()).unwrap();
        assert_eq!(u64::from(twin.fn_start_off), a.symbols["twin_a"] - RESIDENT_BASE, "one frame describes both");
    }

    #[test]
    fn an_x86_64_image_has_every_segment_section_and_frame() {
        let fixture = program();
        let [a, b] = [(); 2].map(|_| fixture.compile(KernelArch::X86_64, &[]).unwrap());
        check_file(KernelArch::X86_64, &a);
        assert_eq!(a.sha256, b.sha256, "a build is reproducible");
    }

    #[test]
    fn an_arm64_image_splits_its_cold_code_off() {
        let a = program().compile(KernelArch::Aarch64, &["resident::deep"]).unwrap();
        check_file(KernelArch::Aarch64, &a);
        let hot_end = program_headers(&a.bytes).iter().filter(|h| h.flags & image::PF_MAKEPAD_HOT != 0).map(|h| h.offset + h.filesz).max().unwrap();
        for cold in [".text.cold", "mkp_unwind"] {
            let s = section_headers(&a.bytes).into_iter().find(|s| s.0 == cold).unwrap();
            assert!(s.2 as u64 >= hot_end, "{cold} is past what a boot reads");
        }
    }

    /// ARM64 branches reach 128 MiB: farther ones go through a veneer their code reaches.
    #[test]
    fn far_arm64_branches_go_through_veneers() {
        let text = |name: &str, bytes: Vec<u8>, calls: &[&str]| asm::Output {
            sections: vec![asm::Section { name: ".text".into(), bytes, align: 16, exec: true, bss: false }],
            defs: vec![asm::Def { name: name.into(), section: 0, offset: 0, global: true }],
            fixups: calls.iter().enumerate().map(|(i, n)| asm::Fixup {
                section: 0, at: i as u32 * 4, kind: asm::FixKind::A64Branch26, target: asm::Value::Sym(asm::SymRef::Name(n.to_string()), 0),
            }).collect(),
            seh: Vec::new(),
        };
        let bl = |n: usize| 0x9400_0000u32.to_le_bytes().repeat(n);
        let mut objects = vec![text("first", bl(3), &["last", "near", "cold"]), text("near", bl(1), &["first"])];
        objects.extend((0..4).map(|i| text(&format!("filler{i}"), vec![0; 50 << 20], &[])));
        objects.extend([text("last", bl(2), &["first", "near"]), text("cold", bl(2), &["first", "last"])]);
        let code: BTreeMap<_, _> = objects.iter().enumerate().map(|(i, o)| (o.defs[0].name.clone(), (i, 0, 0))).collect();
        let mut module = linker::Module::new(objects, Vec::new(), BTreeMap::new(), BTreeMap::new()).unwrap();
        let mut cold = BTreeSet::from([code["cold"].0]);
        let writable = BTreeSet::new();
        let lay_out = |module: &mut linker::Module, cold: &BTreeSet<usize>, behind: &BTreeMap<usize, usize>| {
            let traits = image::Traits { cold, writable: &writable, table: trampoline::SECTION, behind };
            Ok(image::lay_out(Machine::Aarch64, RESIDENT_BASE, &mut module.objects, &traits, |_| Ok(Vec::new()))?.addresses)
        };
        let behind = add_veneers(&mut module, &mut cold, &code, lay_out).unwrap();
        let addresses = lay_out(&mut module, &cold, &behind).unwrap();
        let symbols = module.define(&addresses).unwrap();
        let objects = module.relocate(&addresses, &symbols).unwrap();
        // where the branch at instruction `i` of `from` ends up, and whether a veneer took it there
        let call = |from: &str, i: usize| {
            let object = code[from].0;
            let word = u32::from_le_bytes(objects[object].sections[0].bytes[i * 4..][..4].try_into().unwrap());
            assert_eq!(word >> 26, 0b100101, "bl");
            let to = addresses[object][0].wrapping_add(i as u64 * 4).wrapping_add_signed(i64::from((word << 6) as i32 >> 4));
            let veneer = behind.keys().find(|&&o| (addresses[o][0]..addresses[o][0] + objects[o].sections[0].bytes.len() as u64).contains(&to));
            let at = veneer.map_or(to, |&o| u64_at(&objects[o].sections[0].bytes, (to - addresses[o][0]) as usize + 8));
            (addresses.iter().zip(&objects).find(|(a, _)| a[0] == at).map(|(_, o)| o.defs[0].name.clone()).unwrap(), veneer.is_some())
        };
        let expect = [("first", 0, "last", true), ("first", 1, "near", false), ("first", 2, "cold", true), ("near", 0, "first", false),
            ("last", 0, "first", true), ("last", 1, "near", true), ("cold", 0, "first", true), ("cold", 1, "last", false)];
        for (from, i, to, far) in expect { assert_eq!(call(from, i), (to.to_string(), far), "{from} {i}"); }
    }

    /// The identity tables of the resident JIT, with names that only a function gives.
    const IDENTITY: &str = r##"
#![no_std]
#![no_main]
#[repr(C)]
pub struct Id { magic: [u8; 8], version: u32, pal: u32, arch: u32, formats: [u32; 3], relax: u8, vec: [u8; 3], entry: u16, meta: u16, digests: [u64; 7], std: &'static str, rustc: &'static str, crates: &'static [Crate], macros: &'static [Crate] }
#[repr(C)]
pub struct Crate { name: &'static str, source: u64, manifest: &'static [u8] }
#[repr(C)]
pub struct Entry { kind: u32, run: u32, module: &'static str, rest: [u64; 13] }
#[repr(C)]
pub struct Meta { entry: &'static Entry, format: u64, key: [&'static str; 2], sig: &'static str, types: [Option<fn() -> &'static str>; 2] }
#[repr(C)]
pub struct Symbol { name: &'static str, address: unsafe extern "C" fn() -> ! }

#[used]
#[link_section = "mkp_jit_id"]
static ID: Id = Id {
    magic: *b"MKPJID01", version: 1, pal: 7, arch: if cfg!(target_arch = "aarch64") { 1 } else { 2 }, formats: [0; 3], relax: 0, vec: [1, 0, 2], entry: 128, meta: 80,
    digests: [0; 7], std: "std", rustc: "relax", crates: &[Crate { name: "resident", source: 5, manifest: b"m" }], macros: &[],
};
#[used]
#[link_section = "relax_api"]
static ENTRY: Entry = Entry { kind: 4, run: 0, module: "resident", rest: [0; 13] };
#[used]
#[link_section = "relax_api_meta"]
static META: Meta = Meta { entry: &ENTRY, format: 0, key: ["", ""], sig: "", types: [Some(core::any::type_name::<Entry>), Some(core::any::type_name::<fn(u64) -> [Meta; 3]>)] };
#[used]
#[link_section = "mkp_jit_symbols"]
static SYMBOLS: [Symbol; 1] = [Symbol { name: "_start", address: _start }];

#[no_mangle]
unsafe extern "C" fn _start() -> ! { loop {} }
#[no_mangle]
extern "C" fn __mkp_unwind_abort(_why: *const u8, _len: usize) -> ! { loop {} }
"##;

    /// os/core reads the tables from the file, without running the functions.
    #[test]
    fn the_identity_of_a_resident_is_read_from_its_file() {
        let fixture = Fixture::new(IDENTITY);
        for arch in [KernelArch::X86_64, KernelArch::Aarch64] {
            let id = makepad_os_core::jit_identity::extract_jit_identity(&fixture.compile(arch, &[]).unwrap().bytes).unwrap();
            assert_eq!((id.entries[0].key.as_str(), id.entries[0].sig.as_str()), ("resident::Entry", "fn(u64) -> [resident::Meta; 3]"));
            assert_eq!((id.crates[0].name.as_str(), id.rustc_version.as_str()), ("resident", "relax"));
            assert!(id.defined_global_symbols.contains("_start"));
        }
    }

    #[test]
    fn no_relax_runtime_runs_a_resident() {
        let host = Arc::new(crate::Session::default());
        assert!(crate::program_cfg(&host, &[]).holds("relax"));
        for arch in [KernelArch::X86_64, KernelArch::Aarch64] {
            let cfg = crate::program_cfg(&Arc::new(target_session(&host, arch)), &[]);
            assert!(cfg.holds("makepad_os") && cfg.holds("relax_standalone") && !cfg.holds("relax"));
        }
    }

    /// A resident's std has no runtime to start its threads, keep their keys or report its panics.
    /// The JIT runs that std here, with nothing else of a resident.
    #[cfg(unix)]
    #[test]
    fn the_std_of_a_resident_needs_no_runtime() {
        isolated_test!(the_std_of_a_resident_needs_no_runtime);
        use crate::owner::{call, Class};
        const SOURCE: &str = r##"
use std::cell::{Cell, RefCell};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{atomic::{AtomicU32, Ordering::SeqCst}, Arc, Mutex};

static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());
struct Loud(&'static str);
impl Drop for Loud {
    fn drop(&mut self) {
        let gone = self.0 == "first" && FIRST.try_with(|_| ()).is_err();
        LOG.lock().unwrap().push(format!("{} {gone} {}", self.0, PLAIN.get()));
    }
}
static DEPTH: AtomicU32 = AtomicU32::new(0);
thread_local! {
    static FIRST: Loud = Loud("first");
    static SECOND: RefCell<Option<Loud>> = const { RefCell::new(None) };
    static PLAIN: Cell<u32> = const { Cell::new(7) };
    static LAZY: Cell<u32> = Cell::new(PLAIN.get() + 1);
    static NESTED: Loud = if DEPTH.fetch_add(1, SeqCst) == 0 { NESTED.with(|_| Loud("outer")) } else { Loud("inner") };
}
struct Panicking(Arc<AtomicU32>);
impl Drop for Panicking { fn drop(&mut self) { self.0.store(1 + std::thread::panicking() as u32, SeqCst); } }

pub fn run(done: *mut u64) {
    let seen = std::thread::Builder::new().name("worker".into()).spawn(|| {
        FIRST.with(|_| ());
        SECOND.set(Some(Loud("second")));
        PLAIN.set(9);
        (LAZY.get(), std::thread::current().name().map(str::to_owned))
    }).unwrap().join().unwrap();
    assert_eq!((seen, PLAIN.get()), ((10, Some("worker".into())), 7));
    std::thread::spawn(|| NESTED.with(|n| assert_eq!(n.0, "outer"))).join().unwrap();
    assert_eq!(*LOG.lock().unwrap(), ["second false 9", "first true 9", "inner false 7", "outer false 7"]);

    let state = Arc::new(AtomicU32::new(0));
    let guard = Panicking(state.clone());
    let lost = std::thread::spawn(move || { let _guard = guard; let n = DEPTH.load(SeqCst); if n == 2 { panic!("lost {n}"); } }).join().unwrap_err();
    assert_eq!((lost.downcast_ref::<String>().unwrap().as_str(), state.load(SeqCst)), ("lost 2", 2));
    let caught = catch_unwind(AssertUnwindSafe(|| panic!("static"))).unwrap_err();
    assert_eq!(caught.downcast_ref::<&str>(), Some(&"static"));
    assert!(!std::thread::panicking());
    assert_eq!(std::backtrace::Backtrace::force_capture().status(), std::backtrace::BacktraceStatus::Unsupported);
    unsafe { *done = 1; }
}
"##;
        crate::borrowck::lazy::disable_gandalf();
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        let fixture = Fixture::new(SOURCE);
        let mut session = crate::Session::default();
        session.options.cfgs = ["relax_standalone", "relax_unwind"].map(String::from).to_vec();
        session.options.live = false;
        session.options.tyck_ahead = false;
        let (prog, core, root) = crate::load_with_std(&Arc::new(session), fixture.0.join("main.rs").to_str().unwrap(), "fixture", false).unwrap();
        let run = (0..prog.defs.len()).map(|n| DefId(n as u32)).find(|&d| prog.def(d).krate == root && prog.name(d) == "run").unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        assert!(tcx.errors.is_empty(), "{:?}", tcx.errors);
        let unit = Box::leak(Unit::new(prog, tcx, core));
        let mut done = 0u64;
        // SAFETY: this process runs the one unit, which outlives its threads.
        unsafe {
            crate::jit::UNIT = unit;
            let entry = call(Class::Program, || { let id = unit.fn_id(FnKey::Inst(run, Vec::new())); unit.entry(id) });
            crate::jit::call_jit(unit, entry, &raw mut done as u64).unwrap_or_else(|p| panic!("{}", p.message));
        }
        assert_eq!(done, 1);
    }

    /// The crates whose read-only data the rustc-built image's linker script puts last.
    /// A mark is on what carries it and on the library's functions that calls, itself or through others.
    #[test]
    fn what_marked_code_calls_in_the_library_is_hot() {
        isolated_test!(what_marked_code_calls_in_the_library_is_hot);
        use crate::program::{DefId, Program};
        use crate::owner::{call, Class};
        let session = Arc::new(crate::Session::default());
        let mut prog = Program::new(&session);
        let fixture = Fixture::new("");
        for (name, source) in [("core", "#![no_std] pub fn near() {} pub fn far() {} #[relax(hot)] pub fn unused() {}"),
            ("app", "#![no_std] #[relax(hot)] pub fn marked() {} pub fn helper() {} pub fn plain() {}")] {
            let path = fixture.0.join(name);
            std::fs::write(&path, source).unwrap();
            prog.load_crate(name, path.to_str().unwrap(), 2021, crate::cfg::CfgSet::host(&session, &[]), vec![]).unwrap();
        }
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        let defs = ["near", "far", "unused", "marked", "helper", "plain"].map(|n| (0..prog.defs.len() as u32).map(DefId).find(|&d| prog.name(d) == n).unwrap());
        let unit = Unit::new(prog, tcx, 0);
        call(Class::Program, || {
            let [near, far, unused, marked, helper, plain] = defs.map(|d| unit.fn_id(FnKey::Inst(d, Vec::new())));
            let calls = BTreeMap::from([(marked, vec![near, helper]), (near, vec![far]), (far, vec![near]), (helper, vec![unused]), (plain, vec![unused])]);
            let hot = hot_functions(&unit, [near, far, unused, marked, helper, plain].into_iter(), |id| calls.get(&id).cloned().unwrap_or_default());
            assert_eq!(hot, BTreeSet::from([near, far, marked]));
        });
    }

    #[test]
    fn cold_crates_are_the_linker_scripts() {
        let script = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../../os/relax_host/linker/jit_aarch64.ld")).unwrap();
        let (_, data) = script.split_once(".rodata : {").unwrap();
        let (_, excluded) = data.split_once("EXCLUDE_FILE(").unwrap();
        let excluded: BTreeSet<_> = excluded.split_once(')').unwrap().0.split_whitespace()
            .map(|p| p.strip_prefix("*lib").and_then(|p| p.strip_suffix("-*")).unwrap()).collect();
        assert_eq!(excluded, BTreeSet::from(COLD_CRATES));
    }

    #[test]
    fn every_undefined_symbol_is_named() {
        let fixture = Fixture::new("#![no_std]\n#![no_main]\nextern \"C\" { fn one(); #[link_name = \"__start_.two\"] fn two(); }\n#[no_mangle] extern \"C\" fn _start() -> ! { unsafe { one(); two(); } loop {} }\n");
        let why = fixture.compile(KernelArch::X86_64, &[]).err().unwrap();
        assert!(why.starts_with("undefined symbols: ") && why.contains("one") && why.contains("__start_.two"), "{why}");
    }

    #[test]
    fn what_a_table_names_stays_hot() {
        let object = |name: &str, section: &str, uses: &[&str]| asm::Output {
            sections: vec![asm::Section { name: section.into(), bytes: vec![0; 8 * uses.len().max(1)], align: 8, exec: section == ".text", bss: false }],
            defs: vec![asm::Def { name: name.into(), section: 0, offset: 0, global: true }],
            fixups: uses.iter().enumerate().map(|(i, n)| asm::Fixup {
                section: 0, at: i as u32 * 8, kind: asm::FixKind::Abs64, target: asm::Value::Sym(asm::SymRef::Name(n.to_string()), 0),
            }).collect(),
            seh: Vec::new(),
        };
        let objects = vec![
            object("cold", ".text", &["shared", "own", "via"]), object("table", "relax_api", &["shared"]),
            object("shared", ".rodata", &[]), object("own", ".rodata", &[]), object("via", ".data.rel.ro", &["deep"]), object("deep", ".rodata", &[]),
        ];
        let module = linker::Module::new(objects, Vec::new(), BTreeMap::new(), BTreeMap::new()).unwrap();
        assert_eq!(cold_objects(&module, &BTreeSet::from(["cold".to_string()])), BTreeSet::from([0, 3, 4, 5]));
    }

    #[test]
    fn a_script_override_ends_with_its_load() {
        let fixture = Fixture::new("");
        let target = fixture.0.to_str().unwrap();
        let graph = || {
            let krate = |name: &str| crate::crates::CrateUnit {
                name: name.into(), src_path: String::new(), edition: 2021, features: vec![], deps: vec![], host: None, proc_macro: false, bin: false,
                harness: false, build_script: false, version: "0.1.0".into(), registry: false, host_only: false,
            };
            let script = |krate, links_deps| unitgraph::BuildScript {
                krate, also: vec![], src_path: String::new(), edition: 2021, features: vec![], build_deps: vec![], links_deps, kept: false,
                wants_units: false, profile: crate::resolve::ScriptProfile::RUN, host: false,
            };
            unitgraph::Graph {
                crates: ["image", "a", "b"].map(krate).into(), root: 0, build_scripts: vec![script(0, vec![]), script(1, vec![]), script(2, vec![0, 1])],
                build_units: None, script_inputs: Default::default(), pkg: ["image", "a", "b"].map(|n| (String::new(), n.into(), "0.1.0".into())).into(),
                cfgs: vec![vec![]; 3], env: vec![vec![]; 3], link_libs: vec![], link_search: vec![], workspace_root: String::new(), native: None, raw: vec![], bins: vec![],
            }
        };
        let guard = ScriptOverride::new(ScriptOutput { package: "image".into(), env: vec![("REV".into(), "7".into())], files: vec![("a.bin".into(), vec![1, 2])] });
        let mut g = graph();
        answer_script(&mut g, target).unwrap();
        assert_eq!(g.build_scripts.iter().map(|b| (b.krate, b.links_deps.clone())).collect::<Vec<_>>(), [(1, vec![]), (2, vec![0])]);
        let [(key, out), rev] = &g.env[0][..] else { panic!("{:?}", g.env) };
        assert_eq!((key.as_str(), std::fs::read(Path::new(out).join("a.bin")).unwrap(), rev.1.as_str()), ("OUT_DIR", vec![1, 2], "7"));
        std::thread::scope(|s| s.spawn(|| {
            let mut g = graph();
            answer_script(&mut g, target).unwrap();
            assert_eq!(g.build_scripts.len(), 3, "another thread's load");
        }).join().unwrap());
        drop(guard);
        let mut g = graph();
        answer_script(&mut g, target).unwrap();
        assert_eq!((g.build_scripts.len(), g.env[0].len()), (3, 0), "a later load");
    }

    /// A panic crosses frames that saved registers, runs their destructors in order (one with a caught
    /// panic of its own), and ends in its catch, on thread-locals from the `PT_TLS` template.
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
    #[test]
    fn a_resident_runs_and_unwinds() {
        use std::os::unix::fs::PermissionsExt;
        let arch = if cfg!(target_arch = "aarch64") { KernelArch::Aarch64 } else { KernelArch::X86_64 };
        let fixture = program();
        let path = fixture.0.join("resident");
        std::fs::write(&path, fixture.compile(arch, &["resident::deep"]).unwrap().bytes).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let out = std::process::Command::new(&path).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(42), "{:?}: {stderr}", out.status);
        let double = "panic in a destructor during cleanup";
        let lost = "panic reached a frame that cannot unwind".repeat(3);
        assert_eq!(stderr, format!("{double}{double}panic in a function that cannot unwind{lost}panic in the panic hook"), "the children's panics");
    }

    #[test]
    fn images_name_their_files_from_the_checkout() {
        isolated_test!(images_name_their_files_from_the_checkout);
        let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(3).unwrap();
        name_files_from(checkout).unwrap();
        assert!(checkout.join(UNWIND_RUNTIME).is_file());
        assert!(name_files_from(&checkout.join("os/relax_host")).is_err(), "the root is the process's, not the caller's");
    }
}
