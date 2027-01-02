//! Experimental standalone Linux programs: position-independent ELF64 executables
//! written without an assembler or a linker. Follow the actual relocations left after
//! optimization, including pointers in vtables and initializers.
#![forbid(unsafe_code)]

pub mod image;
mod runtime;
// The body pipeline before layout is target-independent, and the same for both formats.
#[path = "aot_macho/icf.rs"]
mod icf;
#[path = "aot_macho/size.rs"]
mod size;
pub mod validate;

use crate::aot_kernel::{self, KernelAuditReport};
use crate::jit::{FnKey, Unit};
use crate::options::CheckTarget;
use crate::program::Program;
use crate::syms::SymKind;
use image::{Contents, ElfArch, Import, Layout};
use relax_backend::{arm64, asm, rir::{self, Reloc, RelocAt, RelocKind}, x64};
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::sync::Arc;

pub struct Artifact {
    pub bytes: Vec<u8>,
    pub functions: usize,
    pub code_bytes: usize,
    pub constants: usize,
    /// Initialized and zero-filled.
    pub data: usize,
    pub relatives: usize,
    pub imports: Vec<String>,
}

/// Compile one edition-2021 source root. Dependencies are local library
/// roots in dependency order. Programs that read file metadata need glibc 2.33, the
/// first to export stat.
pub fn compile(arch: ElfArch, path: &str, dependencies: &[(&str, &str)]) -> Result<Artifact, String> {
    let mut session = crate::Session::default();
    let options = &mut session.options;
    options.check_target = match arch { ElfArch::X86_64 => CheckTarget::LinuxX64, ElfArch::Aarch64 => CheckTarget::LinuxArm64 };
    options.target = options.check_target.triple().into();
    options.cpu.arm_lse = Some(false); // the ARMv8.0 baseline, independent of the build CPU
    options.opt.push("-licmconst".into()); // host-dependent floating-point immediate costs
    options.opt.extend(["-alignloops".into(), "-loopfit".into()]); // functions are packed
    options.cfgs = vec!["relax_standalone".into()];
    options.unwind = false;
    options.live = false;
    options.ctfe = crate::options::Ctfe::On;
    options.tyck_ahead = false;
    let session = Arc::new(session);
    let mut prog = Program::new(&session);
    let (core, mut deps) = crate::load_std_crates(&session, &mut prog)?;
    let cfg = crate::cfg::CfgSet::host(&session, &[]);
    let builtins = prog.load_crate_deferred("compiler_builtins",
        &format!("{}/compiler_builtins/src/lib.rs", crate::std_dir()), 2021, cfg.clone(), deps[..1].to_vec())?;
    for &(name, source) in dependencies {
        let id = prog.load_crate_deferred(name, source, 2021, cfg.clone(), deps.clone())?;
        deps.push((prog.syms.intern(name), id));
    }
    let root = prog.load_crate_deferred("program", path, 2021, cfg, deps)?;
    prog.prelude_crate = Some(core);
    prog.resolve_imports();
    if !prog.errors.is_empty() { return Err(prog.errors.join("\n")); }
    if !prog.global_asms.is_empty() { return Err("global assembly needs section linking".into()); }
    // Module discovery needs the original paths. Lowering embeds file names
    // in caller locations, so name each source relative to its crate root.
    for (file, &krate) in prog.file_paths.iter_mut().zip(&prog.file_crate) {
        let info = &prog.crates[krate as usize];
        let Some(dir) = std::path::Path::new(info.root_path()).parent() else { continue };
        if let Ok(relative) = std::path::Path::new(file).strip_prefix(dir) {
            *file = format!("{}/{}", prog.syms.str(info.name), relative.display());
        }
    }
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    if !tcx.errors.is_empty() { return Err(tcx.errors.join("\n")); }
    let main = crate::run::find_main(&prog, root).ok_or("no main function")?;
    let sig = tcx.fn_sig(&prog, main).ok_or("main has no signature")?;
    if sig.ret != tcx.tys.unit || !sig.params(&tcx.tys).is_empty() {
        return Err("expected fn main() returning ()".into());
    }
    let mut u = Unit::new(prog, tcx, core);
    u.aux = true;
    u.aot_target = true;
    u.aot_root_crate = Some(root);
    u.aot_builtins_crate = Some(builtins);
    u.tier1 = None;
    let artifact = aot_kernel::with_aot_unit(u, |u| {
        let main = u.fn_id(FnKey::Inst(main, Vec::new()));
        Linker::new(arch, main).link(u)
    })?;
    validate::validate(&artifact.bytes).map_err(|why| format!("linked an invalid ELF image: {why}"))?;
    Ok(artifact)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
enum Target {
    Function(u32),
    Data(u32),
    Runtime(&'static str),
    Import(usize),
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Location {
    /// The number of a body in `Linker::code`, until equal bodies are folded and laid out.
    Code(usize),
    Text(usize),
    Rodata(usize),
    Relro(usize),
    Data(usize),
    Bss(usize),
    Import(usize),
}

struct Fixup {
    at: usize,
    kind: RelocKind,
    target: Target,
    addend: i64,
}

struct Linker {
    arch: ElfArch,
    main: u32,
    contents: Contents,
    code: Vec<icf::Code>,
    imports: Vec<Import>,
    locations: BTreeMap<Target, Location>,
    pending: VecDeque<Target>,
    fixes: Vec<Fixup>,
    relatives: Vec<(Location, Target, i64)>,
    functions: usize,
    statics: BTreeMap<u32, u32>,
}

impl Linker {
    fn new(arch: ElfArch, main: u32) -> Self {
        Linker {
            arch, main, contents: Default::default(), code: Vec::new(), imports: Vec::new(), locations: BTreeMap::new(),
            pending: VecDeque::new(), fixes: Vec::new(), relatives: Vec::new(), functions: 0, statics: BTreeMap::new(),
        }
    }

    fn symbol(&mut self, u: &Unit, id: u32) -> Result<Target, String> {
        match u.syms.kind(id).ok_or("missing symbol")? {
            // Inline asm and regular code can refer to the same static under different IDs.
            SymKind::Static(d) | SymKind::StaticAddr(d) => Ok(Target::Data(*self.statics.entry(d.0).or_insert(id))),
            SymKind::Data(_) | SymKind::Rw(_) => Ok(Target::Data(id)),
            SymKind::Thunk(slot) => Ok(Target::Function(slot)),
            SymKind::Foreign(name) => self.external(&name),
            SymKind::Rt(name) => self.external(name),
            other => Err(format!("unsupported runtime symbol {other:?}")),
        }
    }

    // In this runtime a panic aborts without formatting its arguments. Classify
    // the functions themselves too, as a data initializer can take their address.
    fn abort_only(u: &Unit, id: u32) -> bool {
        let FnKey::Inst(d, _) = u.fns[id as usize].key() else { return false };
        if u.prog.def(*d).krate != u.core_crate { return false; }
        matches!(u.prog.def_path(*d).as_str(),
            "core::panicking::panic_at" | "core::panicking::panic_fmt" |
            "core::panicking::panic_str" | "core::panicking::panic_bounds" |
            "core::heap::handle_alloc_error" | "core::result::unwrap_failed" |
            "core::option::unwrap_failed" | "core::option::expect_failed")
    }

    fn lower(u: &mut Unit, id: u32) -> Result<(rir::Func, bool), String> {
        let (arch, conv) = match u.prog.session.options.check_target {
            CheckTarget::LinuxX64 => (asm::TargetArch::X64, rir::CConv::SysV64),
            CheckTarget::LinuxArm64 => (asm::TargetArch::Arm64, rir::CConv::Aapcs64),
            other => return Err(format!("{other:?} is not a Linux target")),
        };
        let lowered = aot_kernel::lower_instance(u, (arch, asm::Format::Elf), id, false, None, &mut KernelAuditReport::default())?;
        let mut f = Arc::unwrap_or_clone(lowered.func);
        let native = |sig: &mut rir::CSig| -> Result<(), String> {
            if sig.conv != rir::CConv::Host && sig.conv != conv {
                return Err(format!("incompatible calling convention {:?}", sig.conv));
            }
            sig.conv = conv;
            Ok(())
        };
        if f.aux().cabi.is_some() { native(f.aux_mut().cabi.as_mut().unwrap())?; }
        for bi in 0..f.blocks.len() {
            for inst in &mut *f.blocks.insts_mut(bi) {
                f.ops.edit_csig(inst, native)?;
                if matches!(f.ops.as_call(inst), Some(rir::CallRef { callee: rir::Callee::Fn(id), args: [_, ..], .. }) if Self::abort_only(u, id)) {
                    // Argument evaluation stays in RIR. DCE may discard pure computations.
                    f.ops.edit_call(inst, |_, args, _| args.clear());
                }
            }
        }
        f.set_baseline(false);
        f.set_full(true);
        let options = &u.prog.session.options;
        f.verify()?;
        relax_backend::passes::simplify(options, &mut f, None, true, true);
        relax_backend::passes::dce(&mut f);
        Ok((f, lowered.inlinable))
    }

    /// The code of `f` with its literal pools, its relocations and its alignment.
    fn emit(arch: ElfArch, options: &crate::options::Options, f: &rir::Func) -> Result<(Vec<u8>, Vec<RelocAt>, usize), String> {
        let (mut body, len, align) = match arch {
            ElfArch::Aarch64 => {
                let body = arm64::compile_pic(options, f, None)?;
                let len = rir::split_unwind_info(&body.code).code_len;
                (body, len, 16)
            }
            ElfArch::X86_64 => {
                // The encoder's hosted mode reads each address from an absolute word it places
                // in the text. Its freestanding mode computes addresses with `lea [rip + disp32]`
                // and emits instructions only, but it is for integer code.
                let integer = f.vregs.iter().map(|v| v.cls()).chain(f.rets().iter().copied()).all(|c| c == rir::Cls::I);
                let mut options = options.clone();
                if integer { options.target = "x86_64-unknown-none".into(); }
                let env = x64::Env { near: true, ..x64::Env::standalone(true) };
                let body = x64::compile_freq(&options, f, &env, None)?;
                if body.relocs.iter().any(|r| r.kind == RelocKind::Pool64) {
                    return Err("x64 floating-point code that takes an address has no position-independent form yet".into());
                }
                let len = if integer { body.text_len as usize } else { rir::split_unwind_info(&body.code).code_len };
                (body, len, if integer { 1 } else { 16 })
            }
        };
        if !body.part_calls.is_empty() { return Err("unlinked outlined call".into()); }
        body.code.truncate(len);
        // Discover the graph in instruction order, independent of symbol IDs
        // and of the order the backend resolves its labels.
        body.relocs.retain(|r| r.kind != RelocKind::Note);
        body.relocs.sort_by_key(|r| r.at);
        Ok((body.code, body.relocs, align))
    }

    fn function(&mut self, u: &Unit, inputs: &mut size::Inputs, id: u32) -> Result<Location, String> {
        if inputs.abort.contains(&id) {
            let Target::Import(i) = self.external("abort")? else { unreachable!() };
            return Ok(Location::Import(i));
        }
        let f = inputs.funcs.remove(&id).ok_or_else(|| format!("missing function {id}"))?;
        if f.blocks.iter().flat_map(|b| b.insts).any(|i| matches!(i,
            rir::Inst::TlsAddr(..) | rir::Inst::TlsStatic(..) | rir::Inst::Coverage { .. })) {
            return Err("JIT TLS or profiling required".into());
        }
        let (code, relocs, align) = Self::emit(self.arch, &u.prog.session.options, &f)?;
        let mut fixes = Vec::with_capacity(relocs.len());
        for r in relocs {
            let (target, addend) = match r.target {
                Reloc::Call(slot) | Reloc::Thunk(slot) => (Target::Function(slot), 0),
                Reloc::Sym(s) => (self.symbol(u, s.id)?, s.off),
                other => return Err(format!("unsupported JIT relocation {other:?}")),
            };
            let fix = Fixup { at: r.at as usize, kind: r.kind, target, addend };
            if let (Target::Function(id), None) = (target, fix.callee()) { inputs.keep.insert(id); }
            fixes.push(fix);
        }
        Ok(self.body(Target::Function(id), code, align, fixes))
    }

    fn body(&mut self, target: Target, bytes: Vec<u8>, align: usize, fixes: Vec<Fixup>) -> Location {
        self.pending.extend(fixes.iter().map(|f| f.target));
        self.code.push(icf::Code { target, bytes, align, fixes });
        Location::Code(self.code.len() - 1)
    }

    /// Lay out the text in discovery order, with equal bodies placed once.
    fn place_code(&mut self, keep: &HashSet<u32>) {
        let stand_in = icf::representatives(&self.code, keep);
        let mut starts = vec![0; self.code.len()];
        for (i, body) in std::mem::take(&mut self.code).into_iter().enumerate() {
            if stand_in[i] != i { continue; }
            starts[i] = self.contents.text.push(&body.bytes, body.align);
            self.functions += usize::from(matches!(body.target, Target::Function(_)));
            self.fixes.extend(body.fixes.into_iter().map(|f| Fixup { at: starts[i] + f.at, ..f }));
        }
        for loc in self.locations.values_mut() {
            if let Location::Code(i) = *loc { *loc = Location::Text(starts[stand_in[i]]); }
        }
    }

    fn object(&mut self, u: &Unit, inputs: &mut size::Inputs, id: u32) -> Result<Location, String> {
        // A static is here under every ID in use, and `symbol` settles on one of them.
        let (obj, refs) = inputs.objects.remove(&id).ok_or_else(|| format!("missing data {id}"))?;
        let align = obj.align as usize;
        // The image checks the upper limit.
        if !align.is_power_of_two() { return Err(format!("unsupported alignment {align}")); }
        // materialize_data includes interior mutability in this decision.
        let (section, location): (_, fn(usize) -> Location) = match (obj.writable, refs.is_empty()) {
            (true, true) if obj.bytes.iter().all(|&b| b == 0) => return Ok(self.zeroed(obj.bytes.len(), align)),
            (true, _) => (&mut self.contents.data, Location::Data),
            (false, true) => (&mut self.contents.rodata, Location::Rodata),
            (false, false) => (&mut self.contents.relro, Location::Relro),
        };
        let at = section.push(&obj.bytes, align);
        for (reloc, child) in obj.relocs.iter().zip(refs) {
            let target = self.symbol(u, child)?;
            self.pending.push_back(target);
            self.relatives.push((location(at + reloc.offset as usize), target, reloc.addend));
        }
        Ok(location(at))
    }

    fn zeroed(&mut self, len: usize, align: usize) -> Location {
        let at = self.contents.bss_len.next_multiple_of(align);
        self.contents.bss_len = at + len;
        self.contents.bss_align = self.contents.bss_align.max(align);
        Location::Bss(at)
    }

    /// Places everything pending and what that refers to.
    fn place(&mut self, u: &Unit, inputs: &mut size::Inputs) -> Result<(), String> {
        let mut errors = BTreeMap::new();
        let mut failed = BTreeSet::new();
        while let Some(t) = self.pending.pop_front() {
            if self.locations.contains_key(&t) || failed.contains(&t) { continue; }
            let result = if let Some(why) = inputs.errors.remove(&t) {
                Err(why)
            } else {
                match t {
                    Target::Function(id) => self.function(u, inputs, id),
                    Target::Data(id) => self.object(u, inputs, id),
                    Target::Runtime(name) => self.runtime(name),
                    Target::Import(i) => Ok(Location::Import(i)),
                }
            };
            match result {
                Ok(loc) => { self.locations.insert(t, loc); }
                Err(why) => {
                    failed.insert(t);
                    errors.entry(why).or_insert_with(|| match t {
                        Target::Function(id) => u.fns[id as usize].name().to_string(),
                        _ => format!("{t:?}"),
                    });
                }
            }
        }
        if errors.is_empty() { return Ok(()); }
        Err(errors.into_iter().map(|(why, item)| format!("{item}: {why}")).collect::<Vec<_>>().join("\n"))
    }

    fn link(mut self, u: &mut Unit) -> Result<Artifact, String> {
        // The similar-function merge is for arm64 only.
        let mut inputs = size::Inputs::prepare(u, self.main, false);
        self.pending.push_back(Target::Function(self.main));
        self.place(u, &mut inputs)?;
        // The entry point comes last: it keeps the initial stack only if the program reads it.
        self.pending.push_back(Target::Runtime("start"));
        self.place(u, &mut inputs)?;
        self.place_code(&inputs.keep);

        let layout = Layout::new(self.arch, &self.contents, &self.imports, self.relatives.len())?;
        let locations = &self.locations;
        let imports = &self.imports;
        let offset = |loc| match loc {
            Location::Code(_) => unreachable!("code is laid out"),
            Location::Text(n) => Ok(layout.text() + n),
            Location::Rodata(n) => Ok(layout.rodata() + n),
            Location::Relro(n) => Ok(layout.relro() + n),
            Location::Data(n) => Ok(layout.data() + n),
            Location::Bss(n) => Ok(layout.bss() + n),
            Location::Import(i) => layout.stub(i).ok_or_else(|| format!("address of foreign static {}", imports[i].name)),
        };
        let address = |t, addend| -> Result<u64, String> {
            let loc = locations[&t];
            if addend != 0 && matches!(loc, Location::Import(_)) { return Err("offset from an imported symbol".into()); }
            (offset(loc)? as u64).checked_add_signed(addend).ok_or_else(|| "target address overflow".into())
        };
        let text = &mut self.contents.text.bytes;
        for &Fixup { at, mut kind, target, addend } in &self.fixes {
            let value = match locations[&target] {
                Location::Import(i) if imports[i].object => {
                    if addend != 0 { return Err(format!("offset from foreign static {}", imports[i].name)); }
                    kind = load_address(text, at, kind)?;
                    layout.got(i) as u64
                }
                _ => address(target, addend)?,
            };
            let pc = (layout.text() + at) as u64;
            match kind {
                RelocKind::X64Branch32 if rir::branch_reaches(kind, pc + 4, value) => {}
                RelocKind::A64Branch26 if rir::branch_reaches(kind, pc, value) => {}
                RelocKind::X64Rel32 | RelocKind::A64Adrp | RelocKind::A64AddLo12 | RelocKind::A64LdrLo12X => {}
                _ => return Err(format!("unsupported or out-of-range relocation {kind:?}")),
            }
            rir::patch_resolved(text, layout.text() as u64, &[(at as u32, kind, value)])?;
        }
        let mut relatives = Vec::new();
        for &(at, target, addend) in &self.relatives {
            relatives.push((offset(at)?, address(target, addend)? as usize));
        }
        let entry = offset(locations[&Target::Runtime("start")])?;
        let bytes = layout.emit(&self.contents, entry, &relatives)?;
        let Contents { rodata, text, relro, data, bss_len, .. } = &self.contents;
        Ok(Artifact {
            bytes, functions: self.functions, code_bytes: text.bytes.len(), constants: rodata.bytes.len() + relro.bytes.len(),
            data: data.bytes.len() + bss_len, relatives: relatives.len(),
            imports: self.imports.iter().map(|i| i.name.clone()).collect(),
        })
    }
}

/// The address of a foreign static is known only to the loader, which stores it in the
/// GOT. Turns the instruction that computes an address at `at` into one that loads it.
fn load_address(text: &mut [u8], at: usize, kind: RelocKind) -> Result<RelocKind, String> {
    match kind {
        RelocKind::X64Rel32 => {
            // lea r64, [rip + disp32] -> mov r64, [rip + disp32]
            if let Some([rex, opcode, modrm]) = at.checked_sub(3).and_then(|start| text.get_mut(start..at)) {
                if *rex & 0xfb == 0x48 && *opcode == 0x8d && *modrm & 0xc7 == 5 {
                    *opcode = 0x8b;
                    return Ok(kind);
                }
            }
        }
        RelocKind::A64Adrp => return Ok(kind),
        RelocKind::A64AddLo12 => {
            // add xd, xn, #lo12 -> ldr xd, [xn, #lo12]
            if let Some(insn) = text.get_mut(at..at + 4) {
                let word = u32::from_le_bytes([insn[0], insn[1], insn[2], insn[3]]);
                if word >> 22 == 0x244 {
                    insn.copy_from_slice(&(word & 0x003f_ffff | 0xf940_0000).to_le_bytes());
                    return Ok(RelocKind::A64LdrLo12X);
                }
            }
        }
        _ => {}
    }
    Err(format!("foreign static in an instruction that cannot load its address ({kind:?})"))
}

#[cfg(all(test, unix))]
mod tests;
