//! Experimental standalone arm64 macOS programs. Follow the actual relocations
//! left after optimization, including pointers in vtables and initializers.
#![forbid(unsafe_code)]

mod icf;
pub mod image;
mod rodata;
mod runtime;
mod size;

use crate::aot_kernel::{self, KernelAuditReport};
use crate::jit::{FnKey, Unit};
use crate::program::{DefKind, Program};
use crate::syms::SymKind;
use relax_backend::{arm64, asm, rir::{self, Reloc, RelocKind}};
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::sync::Arc;

pub struct Artifact {
    pub bytes: Vec<u8>,
    pub functions: usize,
    pub code_bytes: usize,
    pub constants: usize,
    pub data: usize,
    pub rebases: usize,
    pub imports: Vec<String>,
}

/// Compile one edition-2021 source root. Dependencies are local library
/// roots in dependency order. The target uses Apple arm64 C calling conventions.
///
/// For size ablations, restrict the enabled passes with RELAX_MACHO_PASSES
/// (comma-separated merge,icf,rodata,order, or an empty list for the baseline).
pub fn compile(path: &str, dependencies: &[(&str, &str)]) -> Result<Artifact, String> {
    let mut session = crate::Session::default();
    let options = &mut session.options;
    options.target = "aarch64-apple-darwin".into();
    options.check_target = crate::options::CheckTarget::MacosArm64;
    options.cpu.arm_lse = Some(true); // Apple Silicon, independent of the build CPU
    options.cpu.arm_dotprod = Some(true); // every Apple arm64 CPU has FEAT_DotProd
    options.opt.push("-licmconst".into()); // host-dependent floating-point immediate costs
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
    aot_kernel::with_aot_unit(u, |u| {
        let entry = u.fn_id(FnKey::Inst(main, Vec::new()));
        Linker::default().link(u, entry)
    })
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
enum Target {
    Function(u32),
    Data(u32),
    Runtime(&'static str),
    Import(usize),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Location {
    Text(usize),
    Constant(usize),
    DataConst(usize),
    Data(usize),
    Stub(usize),
}

#[derive(PartialEq, Eq, Hash)]
struct Fixup {
    at: usize,
    kind: RelocKind,
    target: Target,
    addend: i64,
}

#[derive(Default)]
struct Linker {
    text: Vec<u8>,
    data_const: Vec<u8>,
    data: Vec<u8>,
    imports: Vec<String>,
    locations: BTreeMap<Target, Location>,
    fixes: Vec<Fixup>,
    rebases: Vec<(Location, Target, i64)>,
    functions: usize,
    constants: Vec<u8>,
    statics: BTreeMap<u32, u32>,
}

impl Linker {
    fn import(&mut self, name: &str) -> usize {
        let name = format!("_{name}");
        self.imports.iter().position(|n| n == &name).unwrap_or_else(|| {
            self.imports.push(name);
            self.imports.len() - 1
        })
    }

    fn symbol(&mut self, u: &Unit, id: u32) -> Result<Target, String> {
        match u.syms.kind(id).ok_or("missing symbol")? {
            // Inline asm and regular code can refer to the same static under different IDs.
            SymKind::Static(d) | SymKind::StaticAddr(d) => Ok(Target::Data(*self.statics.entry(d.0).or_insert(id))),
            SymKind::Data(_) | SymKind::Rw(_) => Ok(Target::Data(id)),
            SymKind::Thunk(slot) => Ok(Target::Function(slot)),
            SymKind::Foreign(name) => {
                if u.syms.foreign_def(id).is_some_and(|d| u.prog.def(d).kind == DefKind::ForeignStatic) {
                    return Err(format!("foreign static requires a non-lazy pointer: {name}"));
                }
                self.external(&name)
            }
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
        let target = (asm::TargetArch::Arm64, asm::Format::MachO);
        let lowered = aot_kernel::lower_instance(u, target, id, false, None, &mut KernelAuditReport::default())?;
        let mut f = Arc::unwrap_or_clone(lowered.func);
        let darwin = |sig: &mut rir::CSig| -> Result<(), String> {
            if sig.conv != rir::CConv::Host && sig.conv != rir::CConv::Darwin64 {
                return Err(format!("incompatible calling convention {:?}", sig.conv));
            }
            sig.conv = rir::CConv::Darwin64;
            Ok(())
        };
        if f.aux().cabi.is_some() { darwin(f.aux_mut().cabi.as_mut().unwrap())?; }
        for bi in 0..f.blocks.len() {
            for inst in &mut *f.blocks.insts_mut(bi) {
                f.ops.edit_csig(inst, darwin)?;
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

    fn function(&mut self, u: &Unit, id: u32, f: rir::Func) -> Result<icf::Code, String> {
        if f.blocks.iter().flat_map(|b| b.insts).any(|i| matches!(i,
            rir::Inst::TlsAddr(..) | rir::Inst::TlsStatic(..) | rir::Inst::Coverage { .. })) {
            return Err("JIT TLS or profiling required".into());
        }
        f.verify()?;
        let mut body = arm64::compile_pic(&u.prog.session.options, &f, None)?;
        if !body.part_calls.is_empty() { return Err("unlinked outlined call".into()); }
        let len = rir::split_unwind_info(&body.code).code_len;
        body.code.truncate(len);
        // Discover the graph in instruction order, independent of symbol IDs
        // and of the order the backend resolves its labels.
        let mut fixes = Vec::new();
        body.relocs.sort_by_key(|r| r.at);
        for r in body.relocs {
            if r.kind == RelocKind::Note { continue; }
            let (target, addend) = match r.target {
                Reloc::Call(slot) | Reloc::Thunk(slot) => (Target::Function(slot), 0),
                Reloc::Sym(s) => (self.symbol(u, s.id)?, s.off),
                other => return Err(format!("unsupported JIT relocation {other:?}")),
            };
            fixes.push(Fixup { at: r.at as usize, kind: r.kind, target, addend });
        }
        Ok(icf::Code { target: Target::Function(id), bytes: body.code, align: 4, fixes })
    }

    fn link(mut self, u: &mut Unit, entry: u32) -> Result<Artifact, String> {
        let passes = std::env::var("RELAX_MACHO_PASSES").unwrap_or_else(|_| "merge,icf,rodata,order".into());
        let enabled = |pass| passes.split(',').any(|p| p == pass);
        for pass in passes.split(',') {
            if !matches!(pass, "" | "merge" | "icf" | "rodata" | "order") {
                return Err(format!("unknown Mach-O pass {pass}"));
            }
        }
        let mut inputs = size::Inputs::prepare(u, entry, enabled("merge"));
        // LC_MAIN receives argc and argv and returns an int to dyld.
        // stp fp, lr, [sp, #-16]!; mov fp, sp; bl main; mov w0, #0; ldp fp, lr, [sp], #16; ret
        self.text = [0xa9bf7bfdu32, 0x910003fd, 0x94000000, 0x52800000, 0xa8c17bfd, 0xd65f03c0]
            .into_iter().flat_map(u32::to_le_bytes).collect();
        let main = Target::Function(entry);
        self.fixes.push(Fixup { at: 8, kind: RelocKind::A64Branch26, target: main, addend: 0 });
        let mut pending = VecDeque::from([main]);
        let mut seen = BTreeSet::new();
        let mut code = Vec::new();
        let mut objects = Vec::new();
        let mut errors = BTreeMap::new();
        while let Some(t) = pending.pop_front() {
            if !seen.insert(t) { continue; }
            let result = if let Some(why) = inputs.errors.remove(&t) {
                Err(why)
            } else {
                match t {
                    Target::Function(id) if inputs.abort.contains(&id) => {
                        let stub = self.import("abort");
                        if !inputs.keep.contains(&id) {
                            self.locations.insert(t, Location::Stub(stub));
                            continue;
                        }
                        // Preserve distinct function pointers even for abort-only helpers.
                        Ok(icf::Code { target: t, bytes: 0x14000000u32.to_le_bytes().to_vec(), align: 4,
                            fixes: vec![Fixup { at: 0, kind: RelocKind::A64Branch26, target: Target::Import(stub), addend: 0 }] })
                    }
                    Target::Function(id) => {
                        let f = inputs.funcs.remove(&id).ok_or_else(|| format!("missing function {id}"))?;
                        self.function(u, id, f)
                    }
                    Target::Data(id) => {
                        let (obj, refs) = inputs.objects.remove(&id).ok_or_else(|| format!("missing data {id}"))?;
                        let obj = self.object(u, id, obj, refs)?;
                        pending.extend(obj.targets());
                        objects.push(obj);
                        continue;
                    }
                    Target::Runtime(name) => self.runtime(name),
                    Target::Import(i) => {
                        self.locations.insert(t, Location::Stub(i));
                        continue;
                    }
                }
            };
            match result {
                Ok(body) => {
                    for fix in &body.fixes {
                        pending.push_back(fix.target);
                        if let Target::Function(id) = fix.target {
                            if fix.callee().is_none() { inputs.keep.insert(id); }
                        }
                    }
                    code.push(body);
                }
                Err(why) => {
                    errors.entry(why).or_insert_with(|| match t {
                        Target::Function(id) if (id as usize) < u.fns.len() => u.fns[id as usize].name().to_string(),
                        _ => format!("{t:?}"),
                    });
                }
            }
        }
        if !errors.is_empty() {
            return Err(errors.into_iter().map(|(why, item)| format!("{item}: {why}")).collect::<Vec<_>>().join("\n"));
        }
        if enabled("rodata") { rodata::dedup(&mut objects, &mut code)?; }
        self.place_code(code, &inputs.keep, enabled("icf"), enabled("order"));
        self.place_data(objects);
        self.emit()
    }

    /// Lay out the code, with equal bodies placed once.
    fn place_code(&mut self, mut code: Vec<icf::Code>, keep: &HashSet<u32>, icf: bool, order: bool) {
        let mut folded = Vec::new();
        if icf {
            let stand_in = icf::representatives(&code, keep);
            folded = stand_in.iter().enumerate().filter(|&(i, &r)| i != r).map(|(i, &r)| (code[i].target, code[r].target)).collect();
            let mut own = stand_in.iter().enumerate().map(|(i, &r)| i == r);
            code.retain(|_| own.next().unwrap());
        }
        if order {
            // Compare arm64 instructions opcode first. Stable ties retain
            // discovery order, including for bodies with different fixups.
            code.sort_by(|a, b| {
                let words = |chunk: &[u8]| u32::from_le_bytes(chunk.try_into().unwrap());
                a.bytes.chunks_exact(4).map(words).cmp(b.bytes.chunks_exact(4).map(words))
            });
        }
        for body in code {
            let start = self.text.len().next_multiple_of(body.align);
            self.text.resize(start, 0);
            self.text.extend_from_slice(&body.bytes);
            self.locations.insert(body.target, Location::Text(start));
            if matches!(body.target, Target::Function(_)) { self.functions += 1; }
            for mut fix in body.fixes {
                fix.at += start;
                self.fixes.push(fix);
            }
        }
        for (target, stand_in) in folded {
            self.locations.insert(target, self.locations[&stand_in]);
        }
    }

    fn emit(mut self) -> Result<Artifact, String> {
        let mut imports = self.imports.clone();
        imports.sort_unstable();
        let code_bytes = self.text.len();
        let data_bytes = self.data_const.len();
        // Keep plain constants out of the instruction stream. Use spare room
        // in the read-only segment if that saves a page of text.
        let text_at = if self.constants.is_empty() { code_bytes } else { code_bytes.next_multiple_of(16) };
        let const_at = data_bytes.next_multiple_of(16);
        let in_text = image::Layout::new(text_at + self.constants.len(), data_bytes, self.data.len(), &imports)?;
        let in_const = image::Layout::new(code_bytes, const_at + self.constants.len(), self.data.len(), &imports)?;
        let (layout, constants) = if in_const.data < in_text.data {
            self.data_const.resize(const_at, 0);
            self.data_const.extend_from_slice(&self.constants);
            let start = in_const.data_const + const_at;
            (in_const, start)
        } else {
            self.text.resize(text_at, 0);
            self.text.extend_from_slice(&self.constants);
            let start = in_text.text + text_at;
            (in_text, start)
        };
        let offset = |loc| match loc {
            Location::Text(n) => layout.text + n,
            Location::Constant(n) => constants + n,
            Location::DataConst(n) => layout.data_const + n,
            Location::Data(n) => layout.data + n,
            Location::Stub(i) => layout.stub(imports.binary_search(&self.imports[i]).unwrap()),
        };
        let address = |t, addend| {
            let start = offset(self.locations[&t]);
            (start as u64).checked_add_signed(addend).ok_or("target address overflow")
        };
        for Fixup { at, kind, target, addend } in self.fixes {
            let value = address(target, addend)?;
            match kind {
                RelocKind::A64Branch26 if rir::branch_reaches(kind, (layout.text + at) as u64, value) => {}
                RelocKind::A64Adrp | RelocKind::A64AddLo12 | RelocKind::A64LdrLo12X => {}
                _ => return Err(format!("unsupported or out-of-range relocation {kind:?}")),
            }
            rir::patch_resolved(&mut self.text, layout.text as u64, &[(at as u32, kind, value)])?;
        }
        let mut rebases = Vec::new();
        for (at, target, addend) in self.rebases {
            rebases.push((offset(at), address(target, addend)? as usize));
        }

        let bytes = layout.emit(&self.text, &self.data_const, &self.data, 0, &rebases)?;
        Ok(Artifact {
            bytes, functions: self.functions, code_bytes,
            constants: self.constants.len() + data_bytes, data: self.data.len(), rebases: rebases.len(), imports,
        })
    }
}

#[cfg(all(test, unix))]
mod tests;
