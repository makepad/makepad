//! Verification, optimisation, emission and executable memory for code outside Relax's Rust JIT.

#[cfg(target_arch = "aarch64")]
use crate::arm64 as target;
#[cfg(not(target_arch = "aarch64"))]
use crate::x64 as target;
use crate::{passes, rir};

/// The passes to run before standalone code is emitted.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Passes {
    /// The tier-0 passes as Relax's baseline runs them: folding, copy propagation, CSE, DCE, SROA
    /// of the frame, LICM, block layout, address modes, loop rotation; after LICM, value numbering
    /// of pure values (passes::gvn_pure). No fusion, no float reassociation. `RELAX_OPT=none` (or `-fold`, `-cse`, `-sroa`, `-licm`, `-imm`,
    /// `-layout`, `-gvn`) turns passes off.
    Kernel,
    /// Many small blocks that must compile fast. No SROA, LICM, value numbering or loop rotation:
    /// compile time matters, and side exits and helper calls leave little to hoist across blocks.
    Blocks,
}

/// Runs the preset with the pass switches in `o` (`RELAX_OPT`).
pub fn optimise(o: &relax_session::Options, f: &mut rir::Func, passes: Passes) {
    let none = o.opt.len() == 1 && o.opt[0] == "none";
    let on = |tok: &str| !none && !crate::stats::opt_off(o, tok);
    let (fold, cse, sroa, licm, imm, layout, gvn) = (on("-fold"), on("-cse"), on("-sroa"), on("-licm"), on("-imm"), on("-layout"), on("-gvn"));
    match passes {
        Passes::Kernel => {
            if fold {
                passes::simplify(o, f, None, imm, cse);
                if sroa && passes::sroa(f) {
                    // the cells' entry zeros that a write always precedes are dead by liveness only
                    passes::live_dce(f);
                    passes::simplify(o, f, None, imm, cse);
                }
                // LICM gathers the loop's invariant lane extracts in its preheader; local CSE's bounded
                // table leaves most repeats there when there are thousands; value numbering merges them
                let hoisted = licm && passes::licm(o, f);
                let numbered = cse && gvn && passes::gvn_pure(f);
                if hoisted || numbered {
                    passes::simplify(o, f, None, imm, cse);
                }
                passes::sink_consts(f);
            }
            if layout {
                passes::relayout(f);
            }
            if fold {
                passes::addr_modes(f);
            }
            if layout {
                passes::rotate_loops(f);
            }
        }
        Passes::Blocks => {
            if fold {
                passes::simplify(o, f, None, imm, cse);
                passes::live_dce(f);
                passes::sink_consts(f);
            }
            if layout {
                passes::relayout(f);
            }
            if fold {
                passes::addr_modes(f);
            }
        }
    }
}

/// The register allocation to use when emitting standalone code.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Alloc {
    /// One quick allocation round.
    Quick,
    /// Thorough allocation with coalescing and live-range splitting.
    Thorough,
}

/// Machine architecture of a freestanding 64-bit object.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AotArch {
    Aarch64,
    X86_64,
}

/// One unlinked function. Pool data follows its instructions.
pub struct AotObject {
    pub code: Vec<u8>,
    pub text_len: u32,
    pub relocs: Vec<rir::RelocAt>,
}

/// Emits O3 code into ordinary memory. The caller owns placement and symbol resolution.
#[cfg(feature = "cross-backends")]
pub fn compile_o3_for(o: &relax_session::Options, f: &mut rir::Func, arch: AotArch) -> Result<AotObject, String> {
    if o.no_codegen {
        return Err("code generation is disabled".into());
    }
    f.verify().map_err(|why| format!("{} before O3: {why}", f.name))?;
    let mut options = o.clone();
    options.opt.clear();
    options.cpu = Default::default();
    options.target = match arch {
        AotArch::Aarch64 => "aarch64-unknown-none",
        AotArch::X86_64 => "x86_64-unknown-none",
    }.into();
    let target_conv = match arch {
        AotArch::Aarch64 => rir::CConv::Aapcs64,
        AotArch::X86_64 => rir::CConv::SysV64,
    };
    let set_conv = |sig: &mut rir::CSig| -> Result<(), String> {
        if sig.conv == rir::CConv::Host {
            sig.conv = target_conv;
        }
        if (sig.conv == rir::CConv::Aapcs64) != (arch == AotArch::Aarch64) {
            return Err(format!("calling convention {:?} is unavailable for {arch:?}", sig.conv));
        }
        if arch == AotArch::X86_64 {
            let floats = |agg: &rir::CAgg| agg.fields.iter().any(|(_, m)| !matches!(m, rir::Mem::Int(..)));
            if sig.conv == rir::CConv::Win64 || sig.ret.as_ref().is_some_and(floats) || sig.args.iter().any(|arg| match arg {
                rir::CArg::Agg(a) => floats(a),
                rir::CArg::Scalar(m) => !matches!(m, rir::Mem::Int(..)),
            }) {
                return Err("unsupported C ABI on the integer-only x86_64 kernel target".into());
            }
        }
        Ok(())
    };
    if let Some(sig) = &mut f.cabi {
        set_conv(sig)?;
    }
    for inst in f.blocks.iter_mut().flat_map(|b| &mut b.insts) {
        if let rir::Inst::Call(rir::Callee::CHost(_, sig) | rir::Callee::CIndirect(_, sig) | rir::Callee::CFn(_, sig), _, _) = inst {
            set_conv(sig)?;
        }
    }
    f.baseline = false;
    f.full = true;
    optimise(&options, f, Passes::Kernel);
    f.verify().map_err(|why| format!("{} after O3: {why}", f.name))?;
    for inst in f.blocks.iter().flat_map(|b| &b.insts) {
        if matches!(inst, rir::Inst::TlsAddr(..) | rir::Inst::TlsStatic(..) | rir::Inst::Coverage { .. }) {
            return Err(format!("{} requires JIT thread-local storage or profiling", f.name));
        }
    }
    if arch == AotArch::X86_64 && (f.vregs.iter().chain(&f.rets).any(|c| *c != rir::Cls::I)
        || f.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, rir::Inst::FpEnv(..)))) {
        return Err(format!("{} requires soft-float lowering on the integer-only x86_64 kernel target", f.name));
    }
    let mut compiled = match arch {
        AotArch::Aarch64 => crate::arm64::compile(&options, f, &crate::arm64::Env::standalone(true))?,
        AotArch::X86_64 => crate::x64::compile(&options, f, &crate::x64::Env::standalone(true))?,
    };
    if !compiled.part_calls.is_empty() {
        return Err(format!("{} has an unresolved outlined call", f.name));
    }
    // The JIT appends stack-walking metadata after the constant pool.
    let len = rir::split_unwind_info(&compiled.code).code_len;
    compiled.code.truncate(len);
    Ok(AotObject { code: compiled.code, text_len: compiled.text_len, relocs: compiled.relocs })
}

#[cfg(all(test, feature = "cross-backends"))]
#[test]
fn freestanding_calls_use_target_abi_and_target_relocations() {
    use rir::{CArg, CConv, CSig, Callee, Cls, Func, Inst, Mem, Reloc, Term};
    // Nine integer arguments put a different number of arguments on each target's stack.
    let signature = CSig { conv: CConv::Host, args: vec![CArg::Scalar(Mem::Int(8, false)); 9],
        ret: None, n_fixed: u32::MAX, ret_narrow: None, unwinds: false, math: false };
    let mut caller = Func::new("forward".into(), 0);
    caller.block();
    for _ in 0..9 {
        let arg = caller.vreg(Cls::I);
        caller.params.push(arg);
    }
    let result = caller.vreg(Cls::I);
    caller.cabi = Some(Box::new(signature.clone()));
    caller.rets.push(Cls::I);
    caller.blocks[0].insts.push(Inst::Call(Callee::CFn(7, Box::new(signature)), caller.params.clone(), vec![result]));
    caller.blocks[0].pos.push(0);
    caller.blocks[0].term = Term::Ret(vec![result]);
    for (arch, conv, kind) in [(AotArch::X86_64, CConv::SysV64, rir::RelocKind::X64Branch32),
                               (AotArch::Aarch64, CConv::Aapcs64, rir::RelocKind::A64Branch26)] {
        let mut f = caller.clone();
        let obj = compile_o3_for(&Default::default(), &mut f, arch).unwrap();
        assert_eq!(f.cabi.unwrap().conv, conv);
        assert!(f.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i,
            Inst::Call(Callee::CFn(7, sig), ..) if sig.conv == conv)));
        assert!(obj.relocs.iter().any(|r| r.target == Reloc::Call(7) && r.kind == kind && r.at < obj.text_len));
    }
}

#[cfg(all(test, feature = "cross-backends"))]
#[test]
fn freestanding_atomics_and_copies_use_baseline_instructions() {
    use rir::{AtomOrd, Cls, Func, Inst, Mem, RmwOp, Term};
    let mut f = Func::new("copy".into(), 0);
    f.block();
    let dst = f.vreg(Cls::I);
    let src = f.vreg(Cls::I);
    f.params.extend([dst, src]);
    f.blocks[0].insts.push(Inst::Copy(dst, src, 160));
    f.blocks[0].pos.push(0);
    f.blocks[0].term = Term::Ret(Vec::new());
    let object = compile_o3_for(&Default::default(), &mut f, AotArch::X86_64).unwrap();
    assert!(object.code[..object.text_len as usize].windows(2).any(|w| w == [0xf3, 0xa4]),
        "integer-only kernel copies must use REP MOVSB for this size");

    let mut f = Func::new("fetch_add".into(), 0);
    f.block();
    let address = f.vreg(Cls::I);
    let increment = f.vreg(Cls::I);
    let old = f.vreg(Cls::I);
    f.params.extend([address, increment]);
    f.rets.push(Cls::I);
    f.blocks[0].insts.push(Inst::AtomicRmw(RmwOp::Add, Mem::Int(8, false), AtomOrd::AcqRel, old, address, increment));
    f.blocks[0].pos.push(0);
    f.blocks[0].term = Term::Ret(vec![old]);
    let object = compile_o3_for(&Default::default(), &mut f, AotArch::Aarch64).unwrap();
    assert!(object.code[..object.text_len as usize].chunks_exact(4).any(|word|
        u32::from_le_bytes(word.try_into().unwrap()) & 0xffff_fc00 == 0xc85f_fc00),
        "an ARMv8.0 fetch_add must use an exclusive load");
}

/// Standalone code and the layout information kept after linking.
pub struct Emitted {
    /// the linked code, mapped executable
    pub code: crate::exec::Code,
    /// bytes of instructions (a constant pool follows)
    pub text_len: u32,
    /// the relocated fields, as linked
    pub relocs: Vec<rir::RelocAt>,
}

/// Emits optimised RIR, links its relocations through `resolve` and maps the code executable.
/// None means no code generation, an emitter or linker error, a refused relocation, or no
/// executable memory (wasm, a locked-down host); the caller runs another tier then, and this
/// is not an error.
pub fn emit(o: &relax_session::Options, f: &rir::Func, alloc: Alloc, resolve: &dyn Fn(rir::Reloc) -> Option<u64>) -> Option<Emitted> {
    if o.no_codegen {
        return None;
    }
    let mut c = target::compile(o, f, &target::Env::standalone(alloc == Alloc::Thorough)).ok()?;
    if c.relocs.iter().any(|r| resolve(r.target).is_none()) {
        return None;
    }
    // Far symbols use pool words, so linking before mapping needs no base address.
    rir::link(&mut c.code, 0, &c.relocs, &|r| resolve(r).unwrap_or(0)).ok()?;
    let code = crate::exec::Code::new(&c.code)?;
    Some(Emitted { code, text_len: c.text_len, relocs: c.relocs })
}

/// Verifies RIR before and after optimisation, then emits, links and maps it. None lets the
/// caller run another tier, including when verification fails.
pub fn compile(o: &relax_session::Options, f: &mut rir::Func, passes: Passes, alloc: Alloc, resolve: &dyn Fn(rir::Reloc) -> Option<u64>) -> Option<Emitted> {
    f.verify().ok()?;
    optimise(o, f, passes);
    f.verify().ok()?;
    emit(o, f, alloc, resolve)
}

/// A function pointer with the emitter's ABI for standalone entries and host calls: System V
/// on x86-64 on every OS, the platform C ABI on AArch64. Windows' x86-64 C ABI passes arguments
/// in rcx/rdx/r8/r9, so using it would make the emitted code read the wrong arguments.
#[cfg(target_arch = "x86_64")]
#[macro_export]
macro_rules! host_fn_ptr {
    (fn($($arg:ty),* $(,)?) $(-> $ret:ty)?) => {
        unsafe extern "sysv64" fn($($arg),*) $(-> $ret)?
    };
}

/// A function pointer with the emitter's ABI for standalone entries and host calls: System V
/// on x86-64 on every OS, the platform C ABI on AArch64. Windows' x86-64 C ABI passes arguments
/// in rcx/rdx/r8/r9, so using it would make the emitted code read the wrong arguments.
#[cfg(not(target_arch = "x86_64"))]
#[macro_export]
macro_rules! host_fn_ptr {
    (fn($($arg:ty),* $(,)?) $(-> $ret:ty)?) => {
        unsafe extern "C" fn($($arg),*) $(-> $ret)?
    };
}

/// A function with the emitter's ABI for standalone entries and host calls: System V on
/// x86-64 on every OS, the platform C ABI on AArch64. Windows' x86-64 C ABI passes arguments
/// in rcx/rdx/r8/r9, so using it would make the emitted code read the wrong arguments.
#[cfg(target_arch = "x86_64")]
#[macro_export]
macro_rules! host_fn {
    ($(#[$m:meta])* $vis:vis unsafe fn $name:ident($($args:tt)*) $(-> $ret:ty)? $body:block) => {
        $(#[$m])* $vis unsafe extern "sysv64" fn $name($($args)*) $(-> $ret)? $body
    };
}

/// A function with the emitter's ABI for standalone entries and host calls: System V on
/// x86-64 on every OS, the platform C ABI on AArch64. Windows' x86-64 C ABI passes arguments
/// in rcx/rdx/r8/r9, so using it would make the emitted code read the wrong arguments.
#[cfg(not(target_arch = "x86_64"))]
#[macro_export]
macro_rules! host_fn {
    ($(#[$m:meta])* $vis:vis unsafe fn $name:ident($($args:tt)*) $(-> $ret:ty)? $body:block) => {
        $(#[$m])* $vis unsafe extern "C" fn $name($($args)*) $(-> $ret)? $body
    };
}
