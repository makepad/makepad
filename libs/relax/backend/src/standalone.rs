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

/// Normalizes target C ABI and verifies freestanding bare-metal kernel invariants.
///
/// Relax AOT kernel emission is strictly scoped to bare-metal MakepadOS kernels
/// (`aarch64-unknown-none` and `x86_64-unknown-none`) and refuses host desktop targets.
#[cfg(feature = "cross-backends")]
fn prepare_aot_kernel_func(
    o: &relax_session::Options,
    f: &mut rir::Func,
    arch: AotArch,
) -> Result<relax_session::Options, String> {
    if o.no_codegen {
        return Err("code generation is disabled".into());
    }
    let expected_target = match arch {
        AotArch::Aarch64 => "aarch64-unknown-none",
        AotArch::X86_64 => "x86_64-unknown-none",
    };
    if o.target != expected_target {
        return Err(format!(
            "Relax AOT kernel emission only supports bare-metal target `{expected_target}`, refusing `{}`",
            o.target
        ));
    }
    f.verify().map_err(|why| format!("{} before O3: {why}", f.name))?;
    let mut options = o.clone();
    options.opt.clear();
    options.cpu = Default::default();
    options.live = false;
    options.unwind = false;
    options.no_vectorize = arch == AotArch::X86_64;
    options.target = expected_target.into();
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
    Ok(options)
}

/// Emits machine code for an already-O3-optimized freestanding bare-metal kernel function
/// (`aarch64-unknown-none` or `x86_64-unknown-none`). Does NOT re-run `Passes::Kernel`.
/// When `near == true`, emits direct PC-relative `bl` (`A64Branch26`) / `call rel32` (`X64Branch32`)
/// for intra-kernel `Callee::Host`/`CHost` calls (e.g., `memcpy`, `memset`, `extern "C"` asm).
#[cfg(feature = "cross-backends")]
pub fn emit_optimized_kernel_for(
    o: &relax_session::Options,
    f: &mut rir::Func,
    arch: AotArch,
    freqs: Option<&[f32]>,
    near: bool,
) -> Result<AotObject, String> {
    let options = prepare_aot_kernel_func(o, f, arch)?;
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
        AotArch::Aarch64 => crate::arm64::compile_freq(&options, f, &crate::arm64::Env { near, ..crate::arm64::Env::standalone(true) }, freqs)?,
        AotArch::X86_64 => crate::x64::compile_freq(&options, f, &crate::x64::Env { near, ..crate::x64::Env::standalone(true) }, freqs)?,
    };
    if !compiled.part_calls.is_empty() {
        return Err(format!("{} has an unresolved outlined call", f.name));
    }
    // The JIT appends stack-walking metadata after the constant pool.
    let len = rir::split_unwind_info(&compiled.code).code_len;
    compiled.code.truncate(len);
    Ok(AotObject { code: compiled.code, text_len: compiled.text_len, relocs: compiled.relocs })
}

/// Emits O3 code into ordinary memory. The caller owns placement and symbol resolution.
#[cfg(feature = "cross-backends")]
pub fn compile_o3_for(o: &relax_session::Options, f: &mut rir::Func, arch: AotArch) -> Result<AotObject, String> {
    let mut kernel_opts = o.clone();
    kernel_opts.target = match arch {
        AotArch::Aarch64 => "aarch64-unknown-none",
        AotArch::X86_64 => "x86_64-unknown-none",
    }.into();
    let options = prepare_aot_kernel_func(&kernel_opts, f, arch)?;
    optimise(&options, f, Passes::Kernel);
    emit_optimized_kernel_for(&options, f, arch, None, false)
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

#[cfg(all(test, feature = "cross-backends"))]
#[test]
fn x64_none_clz_no_lzcnt_and_inline_stack_probe() {
    use rir::{BitOp, Cls, Func, Inst, Mem, Term};

    // 1. Clz on x86_64-unknown-none MUST emit baseline bsr + cmovz 127 + xor 63 (NEVER F3 0F BD lzcnt!).
    let mut f = Func::new("clz_u64".into(), 0);
    f.block();
    let x = f.vreg(Cls::I);
    let r = f.vreg(Cls::I);
    f.params.push(x);
    f.rets.push(Cls::I);
    f.blocks[0].insts.push(Inst::IBit(BitOp::Clz, r, x));
    f.blocks[0].pos.push(0);
    f.blocks[0].term = Term::Ret(vec![r]);
    let obj = compile_o3_for(&Default::default(), &mut f, AotArch::X86_64).unwrap();
    let text = &obj.code[..obj.text_len as usize];
    assert!(!text.windows(4).any(|w| w[0] == 0xf3 && (w[1] & 0xf0) == 0x40 && w[2] == 0x0f && w[3] == 0xbd),
        "x86_64-unknown-none Clz must not emit LZCNT (F3 REX 0F BD): {text:02x?}");
    assert!(text.windows(3).any(|w| (w[0] & 0xf8) == 0x48 && w[1] == 0x0f && w[2] == 0xbd),
        "x86_64-unknown-none Clz must emit baseline BSR (REX.W 0F BD): {text:02x?}");
    assert!(text.windows(3).any(|w| (w[0] & 0xf8) == 0x48 && w[1] == 0x0f && w[2] == 0x44),
        "x86_64-unknown-none Clz must emit zero-input CMOVE/CMOVZ (REX.W 0F 44): {text:02x?}");
    assert!(text.windows(4).any(|w| (w[0] & 0xf8) == 0x48 && w[1] == 0x83 && (w[2] & 0xf8) == 0xf0 && w[3] == 63),
        "x86_64-unknown-none Clz must emit XOR r64, 63: {text:02x?}");

    // Also verify Ctz emits baseline bsf + cmovz 64 (NEVER F3 0F BC tzcnt!).
    let mut fc = Func::new("ctz_u64".into(), 0);
    fc.block();
    let x = fc.vreg(Cls::I);
    let r = fc.vreg(Cls::I);
    fc.params.push(x);
    fc.rets.push(Cls::I);
    fc.blocks[0].insts.push(Inst::IBit(BitOp::Ctz, r, x));
    fc.blocks[0].pos.push(0);
    fc.blocks[0].term = Term::Ret(vec![r]);
    let objc = compile_o3_for(&Default::default(), &mut fc, AotArch::X86_64).unwrap();
    let textc = &objc.code[..objc.text_len as usize];
    assert!(!textc.windows(4).any(|w| w[0] == 0xf3 && (w[1] & 0xf0) == 0x40 && w[2] == 0x0f && w[3] == 0xbc),
        "x86_64-unknown-none Ctz must not emit TZCNT (F3 REX 0F BC): {textc:02x?}");
    assert!(textc.windows(3).any(|w| (w[0] & 0xf8) == 0x48 && w[1] == 0x0f && w[2] == 0xbc),
        "x86_64-unknown-none Ctz must emit baseline BSF (REX.W 0F BC): {textc:02x?}");

    // 2. Large (>4 KiB) stack frame MUST emit inline page probes with ZERO external relocations (__rust_probestack).
    let mut fp = Func::new("big_frame".into(), 0);
    fp.block();
    let slot = fp.slot(12 * 1024, 16);
    let addr = fp.vreg(Cls::I);
    let idx = fp.vreg(Cls::I);
    let ptr = fp.vreg(Cls::I);
    let val = fp.vreg(Cls::I);
    let out = fp.vreg(Cls::I);
    fp.params.extend([idx, val]);
    fp.rets.push(Cls::I);
    fp.blocks[0].insts.push(Inst::SlotAddr(addr, slot));
    fp.blocks[0].pos.push(0);
    fp.blocks[0].insts.push(Inst::IBin(rir::IOp::Add, rir::I64, ptr, addr, idx));
    fp.blocks[0].pos.push(0);
    fp.blocks[0].insts.push(Inst::Store(Mem::Int(8, false), ptr, 0, val));
    fp.blocks[0].pos.push(0);
    fp.blocks[0].insts.push(Inst::Load(Mem::Int(8, false), out, addr, 0));
    fp.blocks[0].pos.push(0);
    fp.blocks[0].term = Term::Ret(vec![out]);
    let objp = compile_o3_for(&Default::default(), &mut fp, AotArch::X86_64).unwrap();
    let textp = &objp.code[..objp.text_len as usize];
    assert!(objp.relocs.iter().all(|r| r.kind == rir::RelocKind::Note),
        "inline stack probe must not emit external __rust_probestack call relocations: {:?}", objp.relocs);
    // stack_probe emits `sub r11, 4096` (49 81 eb 00 10 00 00) + `or byte [r11], 0` (41 80 0b 00).
    let probe_seq = [0x49, 0x81, 0xeb, 0x00, 0x10, 0x00, 0x00, 0x41, 0x80, 0x0b, 0x00];
    let probe_hits = textp.windows(probe_seq.len()).filter(|w| *w == probe_seq).count();
    assert!(probe_hits >= 3, "expected at least 3 inline 4 KiB page probes for 12 KiB frame, got {probe_hits}");
}

#[cfg(all(test, feature = "cross-backends"))]
#[test]
fn emit_optimized_kernel_near_emits_direct_branch_relocs() {
    use rir::{CArg, CConv, CSig, Callee, Cls, Func, Inst, Mem, Reloc, RelocKind, Sym, Term};

    let sym_host = Sym::new(42);
    let sym_chost = Sym::new(43);
    let make_fn = || {
        let sig = CSig {
            conv: CConv::Host,
            args: vec![CArg::Scalar(Mem::Int(8, false))],
            ret: None,
            n_fixed: u32::MAX,
            ret_narrow: None,
            unwinds: false,
            math: false,
        };
        let mut f = Func::new("near_calls".into(), 0);
        f.block();
        let p = f.vreg(Cls::I);
        let r1 = f.vreg(Cls::I);
        let r2 = f.vreg(Cls::I);
        f.params.push(p);
        f.rets.push(Cls::I);
        f.blocks[0].insts.push(Inst::Call(Callee::Host(sym_host), vec![p], vec![r1]));
        f.blocks[0].pos.push(0);
        f.blocks[0].insts.push(Inst::Call(Callee::CHost(sym_chost, Box::new(sig)), vec![r1], vec![r2]));
        f.blocks[0].pos.push(0);
        f.blocks[0].term = Term::Ret(vec![r2]);
        f
    };

    for (arch, target, expected_kind) in [
        (AotArch::Aarch64, "aarch64-unknown-none", RelocKind::A64Branch26),
        (AotArch::X86_64, "x86_64-unknown-none", RelocKind::X64Branch32),
    ] {
        let mut opts = relax_session::Options::default();
        opts.target = target.into();

        let mut f_near = make_fn();
        let obj = emit_optimized_kernel_for(&opts, &mut f_near, arch, None, true).unwrap();
        for sym in [sym_host, sym_chost] {
            let rel = obj.relocs.iter().find(|r| r.target == Reloc::Sym(sym) && r.kind == expected_kind)
                .unwrap_or_else(|| panic!("{arch:?}: expected {expected_kind:?} for {sym:?}, got {:?}", obj.relocs));
            assert!(rel.at < obj.text_len, "{arch:?}: branch reloc must lie in text");
            match arch {
                AotArch::Aarch64 => {
                    let word = u32::from_le_bytes(obj.code[rel.at as usize..rel.at as usize + 4].try_into().unwrap());
                    assert_eq!(word >> 26, 0b100101, "ARM64 near call must emit direct `bl`");
                }
                AotArch::X86_64 => {
                    assert_eq!(obj.code[rel.at as usize - 1], 0xe8, "x86_64 near call must emit direct `call rel32` (0xe8)");
                }
            }
            assert!(!obj.relocs.iter().any(|r| r.target == Reloc::Sym(sym) && r.kind == RelocKind::Pool64),
                "{arch:?}: near call for {sym:?} must not emit Pool64");
        }

        // Contrast: near == false must NOT emit direct branch relocs for Host/CHost.
        let mut f_far = make_fn();
        let obj_far = emit_optimized_kernel_for(&opts, &mut f_far, arch, None, false).unwrap();
        for sym in [sym_host, sym_chost] {
            assert!(!obj_far.relocs.iter().any(|r| r.target == Reloc::Sym(sym) && r.kind == expected_kind),
                "{arch:?}: near=false should not emit {expected_kind:?} for {sym:?}");
        }
    }
}

#[cfg(all(test, feature = "cross-backends"))]
#[test]
fn emit_optimized_kernel_rejects_x64_vector_and_tls() {
    use rir::{Cls, Func, Inst, Sym, Term};

    let mut x64_opts = relax_session::Options::default();
    x64_opts.target = "x86_64-unknown-none".into();
    let mut a64_opts = relax_session::Options::default();
    a64_opts.target = "aarch64-unknown-none".into();

    // 1. Reject V128 on x86_64-unknown-none.
    let mut f_vec = Func::new("vec_fn".into(), 0);
    f_vec.block();
    let v = f_vec.vreg(Cls::V128);
    f_vec.blocks[0].insts.push(Inst::VConst(v, 0));
    f_vec.blocks[0].pos.push(0);
    f_vec.blocks[0].term = Term::Ret(vec![]);
    let err = emit_optimized_kernel_for(&x64_opts, &mut f_vec, AotArch::X86_64, None, true).err()
        .expect("x86_64 kernel must reject Cls::V128");
    assert!(err.contains("integer-only"), "{err}");

    // 2. Reject F64 on x86_64-unknown-none.
    let mut f_flt = Func::new("flt_fn".into(), 0);
    f_flt.block();
    let d = f_flt.vreg(Cls::F64);
    f_flt.rets.push(Cls::F64);
    f_flt.blocks[0].insts.push(Inst::Fconst(d, 0, true));
    f_flt.blocks[0].pos.push(0);
    f_flt.blocks[0].term = Term::Ret(vec![d]);
    let err = emit_optimized_kernel_for(&x64_opts, &mut f_flt, AotArch::X86_64, None, true).err()
        .expect("x86_64 kernel must reject Cls::F64");
    assert!(err.contains("integer-only"), "{err}");

    // 3. Reject FpEnv on x86_64-unknown-none.
    let mut f_fpenv = Func::new("fpenv_fn".into(), 0);
    f_fpenv.block();
    let r = f_fpenv.vreg(Cls::I);
    f_fpenv.rets.push(Cls::I);
    f_fpenv.blocks[0].insts.push(Inst::FpEnv(false, r));
    f_fpenv.blocks[0].pos.push(0);
    f_fpenv.blocks[0].term = Term::Ret(vec![r]);
    let err = emit_optimized_kernel_for(&x64_opts, &mut f_fpenv, AotArch::X86_64, None, true).err()
        .expect("x86_64 kernel must reject Inst::FpEnv");
    assert!(err.contains("integer-only"), "{err}");

    // 4. Reject TlsAddr, TlsStatic, and Coverage on both bare-metal targets.
    for (arch, opts) in [(AotArch::X86_64, &x64_opts), (AotArch::Aarch64, &a64_opts)] {
        for inst_kind in 0..3 {
            let mut f_tls = Func::new("tls_fn".into(), 0);
            f_tls.block();
            let r = f_tls.vreg(Cls::I);
            f_tls.rets.push(Cls::I);
            let inst = match inst_kind {
                0 => Inst::TlsAddr(r, Sym::new(1)),
                1 => Inst::TlsStatic(r, Sym::new(1)),
                _ => {
                    f_tls.blocks[0].insts.push(Inst::Coverage { word: 0, mask: 1, disabled: Sym::new(1) });
                    f_tls.blocks[0].pos.push(0);
                    Inst::Iconst(r, 0)
                }
            };
            f_tls.blocks[0].insts.push(inst);
            f_tls.blocks[0].pos.push(0);
            f_tls.blocks[0].term = Term::Ret(vec![r]);
            let err = emit_optimized_kernel_for(opts, &mut f_tls, arch, None, true).err()
                .expect("kernel emitter must reject TLS / coverage");
            assert!(err.contains("thread-local storage") || err.contains("profiling"), "{err}");
        }
    }

    // 5. Scope guard: strictly refuse host desktop target triples and mismatched bare-metal triples.
    for (arch, bad_target) in [
        (AotArch::X86_64, "x86_64-unknown-linux-gnu"),
        (AotArch::X86_64, "x86_64-apple-darwin"),
        (AotArch::X86_64, "x86_64-pc-windows-msvc"),
        (AotArch::X86_64, "aarch64-unknown-none"),
        (AotArch::Aarch64, "aarch64-apple-darwin"),
        (AotArch::Aarch64, "aarch64-unknown-linux-gnu"),
        (AotArch::Aarch64, "x86_64-unknown-none"),
        (AotArch::Aarch64, ""),
    ] {
        let mut bad_opts = relax_session::Options::default();
        bad_opts.target = bad_target.into();
        let mut f_ok = Func::new("ret_zero".into(), 0);
        f_ok.block();
        let r = f_ok.vreg(Cls::I);
        f_ok.rets.push(Cls::I);
        f_ok.blocks[0].insts.push(Inst::Iconst(r, 0));
        f_ok.blocks[0].pos.push(0);
        f_ok.blocks[0].term = Term::Ret(vec![r]);
        let err = emit_optimized_kernel_for(&bad_opts, &mut f_ok, arch, None, true).err()
            .unwrap_or_else(|| panic!("must refuse non-bare-metal/mismatched target `{bad_target}` for {arch:?}"));
        assert!(err.contains("bare-metal target"), "{err}");
    }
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
