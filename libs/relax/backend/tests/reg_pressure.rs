//! Register allocation at ABI boundaries and at instructions with implicit GPR operands.
use relax_backend::{regalloc::{self, Alloc, Loc, RegConfig}, rir::*};
use relax_session::Options;

#[cfg(any(not(target_arch = "aarch64"), feature = "cross-backends"))]
#[path = "../../../../os/core/src/kernel_verify.rs"]
pub mod kernel_verify;

const WORD: Mem = Mem::Int(8, false);
const U64: IntTy = IntTy { bits: 64, signed: false };

fn options(target: &str) -> Options {
    let mut o = Options::default();
    o.opt.push("+checkra".into());
    o.target = target.into();
    o
}

fn param(f: &mut Func) -> VReg {
    let v = f.vreg(Cls::I);
    f.params.push(v.into());
    v
}

fn push(f: &mut Func, b: u32, inst: Inst) {
    let mut b = f.blocks.at_mut(b as usize);
    b.push(inst, 0);
}

fn load_words(f: &mut Func, b: u32, ptr: VReg, n: usize) -> Vec<VReg> {
    (0..n).map(|k| {
        let v = f.vreg(Cls::I);
        push(f, b, Inst::Load(WORD, v, ptr, (8 * k) as i32));
        v
    }).collect()
}

fn bin(f: &mut Func, b: u32, op: IOp, x: VReg, y: VReg) -> VReg {
    let v = f.vreg(Cls::I);
    push(f, b, Inst::IBin(op, U64, v, x, y));
    v
}

fn sum(f: &mut Func, b: u32, words: &[VReg]) -> VReg {
    words[1..].iter().fold(words[0], |x, &y| bin(f, b, IOp::Add, x, y))
}

fn checked_alloc(o: &Options, f: &Func, cfg: &RegConfig, freq: Option<&[f32]>) -> Alloc {
    f.verify().unwrap();
    let al = regalloc::allocate_with(o, f, cfg, true, freq);
    regalloc::check_or_fail(o, f, cfg, &al, true).unwrap();
    al
}

fn aggregate(words: u32) -> CAgg {
    CAgg { size: 8 * words, align: 8, fields: (0..words).map(|i| (8 * i, WORD)).collect() }
}

fn signature(conv: CConv, args: Vec<CArg>, ret: Option<CAgg>) -> CSig {
    CSig { conv, args, ret, n_fixed: u32::MAX, ret_narrow: None, unwinds: false, math: false }
}

#[cfg(any(target_arch = "aarch64", feature = "cross-backends"))]
mod arm {
    use super::*;
    use relax_backend::arm64;

    extern "C" fn overwrite_callers() {
        #[cfg(target_arch = "aarch64")]
        unsafe {
            std::arch::asm!("mov x0, #1", "mov x1, #2", "mov x8, #3",
                out("x0") _, out("x1") _, out("x8") _, options(nomem, nostack));
        }
    }

    #[test]
    fn arm64_nonleaf_uses_x0_x1_x8_across_calls_and_checkra() {
        let mut f = Func::new("cold_call_pressure".into(), 0);
        let (src, take_call) = (param(&mut f), param(&mut f));
        let (entry, cold, join) = (f.block(), f.block(), f.block());
        let words = load_words(&mut f, entry, src, 24);
        f.blocks[entry as usize].term = Term::Branch(take_call, cold, join);
        let fp = f.vreg(Cls::I);
        push(&mut f, cold, Inst::Iconst(fp, overwrite_callers as *const () as usize as i64));
        let call = f.ops.call(Callee::Indirect(fp), [], []);
        push(&mut f, cold, call);
        f.blocks[cold as usize].term = Term::Jump(join);
        let out = sum(&mut f, join, &words);
        f.push_ret(Cls::I);
        f.blocks[join as usize].term = Term::Ret1(out);

        let freq = Some(&[1., 0.01, 1.][..]);
        let mut spills = Vec::new();
        for unlock in [false, true] {
            let mut o = options("aarch64-unknown-none");
            if !unlock { o.opt.push("-a64x018".into()); }
            let cfg = arm64::reg_config_for_func(&o, &f);
            let al = checked_alloc(&o, &f, &cfg, freq);
            spills.push(al.loc.iter().filter(|l| matches!(l, Loc::Stack(_))).count());
            for reg in [0, 1, 8] {
                assert_eq!(al.loc.contains(&Loc::Reg(reg)), unlock, "allocation of x{reg}");
            }
            let code = arm64::compile_freq(&o, &f, &arm64::Env::standalone(true), freq).unwrap();
            assert!(code.relocs.is_empty());
            #[cfg(target_arch = "aarch64")]
            {
                let code = relax_backend::exec::Code::new(&code.code).unwrap();
                let run: extern "C" fn(*const u64, u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                let input: [u64; 24] = std::array::from_fn(|i| (i as u64 + 17).pow(3));
                for branch in [0, 1] {
                    assert_eq!(run(input.as_ptr(), branch), input.iter().sum::<u64>(), "cold edge {branch}, unlock {unlock}");
                }
            }
        }
        assert!(spills[1] < spills[0], "stack homes with the old and new pools: {spills:?}");
    }

    fn atomic_copy_pressure() -> Func {
        let mut f = Func::new("atomic_copy_pressure".into(), 0);
        let (dst, src, n, fp) = (param(&mut f), param(&mut f), param(&mut f), param(&mut f));
        let (before, old, found) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        let b = f.block();
        let call = f.ops.call(Callee::Indirect(fp), [], []);
        push(&mut f, b, call);
        push(&mut f, b, Inst::AtomicLoad(WORD, AtomOrd::Acquire, before, dst));
        push(&mut f, b, Inst::AtomicStore(WORD, AtomOrd::Release, dst, n));
        push(&mut f, b, Inst::AtomicRmw(RmwOp::Add, WORD, AtomOrd::AcqRel, old, dst, n));
        push(&mut f, b, Inst::AtomicCas(WORD, AtomOrd::SeqCst, AtomOrd::Acquire, found, dst, old, n));
        push(&mut f, b, Inst::Copy(dst, src, 512));
        let out = sum(&mut f, b, &[before, old, found]);
        f.push_ret(Cls::I);
        f.blocks[0].term = Term::Ret1(out);

        f
    }

    #[test]
    fn arm64_target_lse_controls_emission_and_x8_clobbers_together() {
        let f = atomic_copy_pressure();
        let linux = "aarch64-unknown-linux-gnu";
        let bare = "aarch64-unknown-none";
        for (target, requested, lse) in [
            (linux, None, arm64::lse_atomics()), (linux, Some(false), false), (linux, Some(true), true),
            (bare, None, false), (bare, Some(false), false), (bare, Some(true), false),
        ] {
            let mut o = options(target);
            o.cpu.arm_lse = requested;
            assert_eq!(arm64::target_lse_atomics(&o), lse);
            let clobbers = arm64::reg_config_for_func(&o, &f).clobbers.unwrap();
            for inst in f.blocks.insts(0) {
                if matches!(inst, Inst::AtomicRmw(..) | Inst::AtomicCas(..)) {
                    assert_eq!(clobbers(&o, &f, inst) & (1 << 8) != 0, !lse, "{inst:?}");
                }
                if let Inst::AtomicRmw(_, m, order, d, a, v) = *inst {
                    let nand = Inst::AtomicRmw(RmwOp::Nand, m, order, d, a, v);
                    assert_ne!(clobbers(&o, &f, &nand) & (1 << 8), 0);
                }
            }
            let body = arm64::compile(&o, &f, &arm64::Env::standalone(true)).unwrap();
            let count = |mask: u32, op: u32| body.code[..body.text_len as usize].chunks_exact(4)
                .map(|w| u32::from_le_bytes(w.try_into().unwrap())).filter(|w| w & mask == op).count();
            // The fixture has one 64-bit fetch-add and one compare-exchange.
            assert_eq!(count(0xffe0_fc00, 0xf8e0_0000), usize::from(lse), "ldaddal");
            assert_eq!(count(0xffe0_fc00, 0xc8e0_fc00), usize::from(lse), "casal");
            assert_eq!(count(0xffff_fc00, 0xc85f_fc00), 2 * usize::from(!lse), "ldaxr");
            assert_eq!(count(0xffe0_fc00, 0xc800_fc00), 2 * usize::from(!lse), "stlxr");
        }
    }

    #[test]
    fn arm64_x8_clobbered_by_llsc_atomic_and_large_copy() {
        let f = atomic_copy_pressure();
        let o = options("aarch64-unknown-none");
        let mut cfg = arm64::reg_config_for_func(&o, &f);
        // Force competition for x8 so missing clobbers cannot hide behind an idle GPR.
        cfg.int_caller.retain(|&r| r == 8);
        cfg.int_callee.clear();
        let al = checked_alloc(&o, &f, &cfg, None);
        let clobbers = cfg.clobbers.unwrap();
        for (k, inst) in f.blocks.insts(0).iter().enumerate().skip(1).take(5) {
            let scratch = matches!(inst, Inst::AtomicRmw(..) | Inst::AtomicCas(..) | Inst::Copy(..));
            assert_eq!(clobbers(&o, &f, inst) & (1 << 8) != 0, scratch, "{inst:?}");
            if scratch {
                let p = al.block_start[0] + 2 * k as u32 + 1;
                for (v, &loc) in al.loc.iter().enumerate() {
                    if al.start[v] <= p + 1 && al.end[v] >= p {
                        assert_ne!(loc, Loc::Reg(8), "v{v} at {inst:?}");
                    }
                }
                assert!(al.windows.iter().all(|&(_, a, z, r)| r != 8 || z < p || a > p + 1), "x8 window at {inst:?}");
            }
        }
        arm64::compile(&o, &f, &arm64::Env::standalone(true)).unwrap();
    }

    #[test]
    fn arm64_c_abi_indirect_sret_x8_and_parts_ret() {
        let o = options("aarch64-unknown-none");
        for words in [2, 3] {
            let mut f = Func::new("forward_aggregate".into(), 0);
            let (out, fp, seed) = (param(&mut f), param(&mut f), param(&mut f));
            let ret = Some(aggregate(words));
            f.aux_mut().cabi = Some(Box::new(signature(CConv::Aapcs64, vec![CArg::Scalar(WORD); 2], ret.clone())));
            let callee = signature(CConv::Aapcs64, vec![CArg::Scalar(WORD)], ret);
            let b = f.block();
            let sig = f.ops.new_csig(callee);
            let call = f.ops.call(Callee::CIndirect(fp, sig), [out, seed], []);
            push(&mut f, b, call);
            f.blocks[0].term = Term::Ret0;
            let cfg = arm64::reg_config_for_func(&o, &f);
            assert!(cfg.int_caller.contains(&8));
            for r in [0, 1] { assert_eq!(cfg.int_caller.contains(&r), words == 3); }
            checked_alloc(&o, &f, &cfg, None);
            let code = arm64::compile(&o, &f, &arm64::Env::standalone(true)).unwrap();
            assert!(code.relocs.is_empty());
            #[cfg(target_arch = "aarch64")]
            {
                #[repr(C)]
                #[derive(Debug, PartialEq)]
                struct Pair(u64, u64);
                #[repr(C)]
                #[derive(Debug, PartialEq)]
                struct Triple(u64, u64, u64);
                extern "C" fn pair(x: u64) -> Pair { Pair(x.rotate_left(17), !x) }
                extern "C" fn triple(x: u64) -> Triple { Triple(!x, x.rotate_left(37), x) }
                let code = relax_backend::exec::Code::new(&code.code).unwrap();
                let x = 0x1234_5678_fedc_ba09;
                if words == 2 {
                    let run: extern "C" fn(extern "C" fn(u64) -> Pair, u64) -> Pair = unsafe { std::mem::transmute(code.ptr()) };
                    assert_eq!(run(pair, x), pair(x));
                } else {
                    let run: extern "C" fn(extern "C" fn(u64) -> Triple, u64) -> Triple = unsafe { std::mem::transmute(code.ptr()) };
                    assert_eq!(run(triple, x), triple(x));
                }
            }
        }
    }
}

#[cfg(any(not(target_arch = "aarch64"), feature = "cross-backends"))]
mod x86 {
    use super::*;
    use relax_backend::x64;

    const RAX: u8 = 0;
    const RCX: u8 = 1;
    const RDX: u8 = 2;

    #[test]
    fn x64_c_abi_allocates_rax_and_zero_vex() {
        let mut o = options("x86_64-unknown-none");
        o.cpu.bmi2 = true;
        let mut f = Func::new("kernel_gpr_pressure".into(), 0);
        let (src, count, fp) = (param(&mut f), param(&mut f), param(&mut f));
        f.aux_mut().cabi = Some(Box::new(signature(CConv::SysV64, vec![CArg::Scalar(WORD); 3], None)));
        let b = f.block();
        let words = load_words(&mut f, b, src, 12);
        let call = f.ops.call(Callee::Indirect(fp), [], []);
        push(&mut f, b, call);
        let left = bin(&mut f, b, IOp::Shl, words[0], count);
        let right = bin(&mut f, b, IOp::Shr, words[1], count);
        let rot = bin(&mut f, b, IOp::Rotl, words[2], count);
        let rest = sum(&mut f, b, &words[3..]);
        let div = bin(&mut f, b, IOp::Div, left, count);
        let rem = bin(&mut f, b, IOp::Rem, right, count);
        let out = sum(&mut f, b, &[rest, div, rem, rot]);
        f.push_ret(Cls::I);
        f.blocks[0].term = Term::Ret1(out);
        let cfg = x64::reg_config_for_func(&o, &f);
        let al = checked_alloc(&o, &f, &cfg, None);
        assert!(al.loc.contains(&Loc::Reg(RAX)), "C body left rax idle");
        let cl = cfg.clobbers.unwrap();
        let mut off = o.clone();
        off.opt.extend(["-rax".into(), "-x64clobber".into()]);
        assert!(!x64::reg_config_for_func(&off, &f).int_caller.contains(&RAX));
        for i in f.blocks.insts(0) {
            let gprs = cl(&o, &f, i) & u64::from(u32::MAX);
            match i {
                Inst::IBin(IOp::Shl | IOp::Shr | IOp::Rotl, ..) => {
                    assert_eq!(gprs, 1 << RCX);
                    assert_eq!(cl(&off, &f, i) & 7, (1 << RAX) | (1 << RCX) | (1 << RDX));
                }
                Inst::IBin(IOp::Div | IOp::Rem, ..) => assert_eq!(gprs, (1 << RAX) | (1 << RDX)),
                _ => {}
            }
        }
        let env = x64::Env::standalone(true);
        let c = x64::compile(&o, &f, &env).unwrap();
        super::kernel_verify::scan_x86_64_text_no_simd(&c.code[..c.text_len as usize], 0).unwrap();
        #[cfg(target_arch = "x86_64")]
        {
            extern "sysv64" fn callback() {}
            let code = relax_backend::exec::Code::new(&c.code).unwrap();
            let run: extern "sysv64" fn(*const u64, u64, extern "sysv64" fn()) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
            let input: [u64; 12] = std::array::from_fn(|i| (i as u64 + 13).pow(4));
            for n in [1u32, 7, 33, 63] {
                let expected = input[3..].iter().sum::<u64>()
                    .wrapping_add(input[0].wrapping_shl(n) / u64::from(n))
                    .wrapping_add((input[1] >> n) % u64::from(n))
                    .wrapping_add(input[2].rotate_left(n));
                assert_eq!(run(input.as_ptr(), u64::from(n), callback), expected);
            }
        }

        // Tiny leaves contain no immediates or displacements resembling VEX prefixes.
        // Exercise the public compile entry with host BMI2 explicitly set on the kernel target.
        for op in [IOp::Shl, IOp::Shr, IOp::Bzhi] {
            let mut leaf = Func::new("kernel_variable_bits".into(), 0);
            let (x, count) = (param(&mut leaf), param(&mut leaf));
            let b = leaf.block();
            let y = bin(&mut leaf, b, op, x, count);
            leaf.push_ret(Cls::I);
            leaf.blocks[0].term = Term::Ret1(y);
            let c = x64::compile(&o, &leaf, &env).unwrap();
            let text = &c.code[..c.text_len as usize];
            super::kernel_verify::scan_x86_64_text_no_simd(text, 0).unwrap();
            assert!(!text.iter().any(|b| matches!(b, 0xc4 | 0xc5)), "{op:?}: {text:02x?}");
        }

        // A cheap constant live across a call is rematerialized into r11 at its use.
        // The legacy bzhi sequence must preserve that count while staging the data.
        let mut f = Func::new("bzhi_remat_count".into(), 0);
        let (x, fp) = (param(&mut f), param(&mut f));
        let count = f.vreg(Cls::I);
        let b = f.block();
        push(&mut f, b, Inst::Iconst(count, 11));
        let call = f.ops.call(Callee::Indirect(fp), [], []);
        push(&mut f, b, call);
        let out = bin(&mut f, b, IOp::Bzhi, x, count);
        f.push_ret(Cls::I);
        f.blocks[0].term = Term::Ret1(out);
        let al = checked_alloc(&o, &f, &x64::reg_config_for_func(&o, &f), None);
        assert_eq!(al.loc[count.0 as usize], Loc::None);
        let c = x64::compile(&o, &f, &env).unwrap();
        super::kernel_verify::scan_x86_64_text_no_simd(&c.code[..c.text_len as usize], 0).unwrap();
        #[cfg(target_arch = "x86_64")]
        {
            extern "sysv64" fn callback() {}
            let code = relax_backend::exec::Code::new(&c.code).unwrap();
            let run: extern "sysv64" fn(u64, extern "sysv64" fn()) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
            let x = 0xff01_2345_0000_07fd;
            assert_eq!(run(x, callback), x & 0x7ff);
        }
    }

    #[test]
    fn x64_call_result_coalesced_into_rax_and_c_call_parts_safety() {
        let mut o = options("x86_64-unknown-none");
        o.opt.push("-tailcall".into());
        let mut f = Func::new("call_result".into(), 0);
        let b = f.block();
        let r = f.vreg(Cls::I);
        let call1 = f.ops.call(Callee::Fn(7), [], [r]);
        push(&mut f, b, call1);
        f.push_ret(Cls::I);
        f.blocks[0].term = Term::Ret1(r);
        let cfg = x64::reg_config_for_func(&o, &f);
        assert_eq!(checked_alloc(&o, &f, &cfg, None).loc[r.0 as usize], Loc::Reg(RAX));
        let c = x64::compile(&o, &f, &x64::Env::standalone(true)).unwrap();
        let field = c.relocs.iter().find(|r| matches!(r.target, Reloc::Call(7))).unwrap();
        let after = field.at as usize + 4;
        assert!(c.code[after..].starts_with(&[0x5d, 0xc3]), "expected pop rbp; ret immediately after call: {:02x?}", &c.code[after..c.text_len as usize]);

        // Isolate each reason why aggregate staging can overwrite rax, even in a scalar caller.
        let pair = aggregate(2);
        let arg = CArg::Agg(pair.clone());
        let cl = cfg.clobbers.unwrap();
        for (args, ret, uses_rax) in [
            (vec![CArg::Scalar(WORD)], None, false),
            (vec![arg.clone()], None, true),
            (vec![CArg::Agg(aggregate(3))], None, true),
            (vec![], Some(pair.clone()), true),
        ] {
            let sig = signature(CConv::SysV64, args, ret);
            let sig = f.ops.new_csig(sig);
            let call = f.ops.call(Callee::CFn(7, sig), [], []);
            assert_eq!(cl(&o, &f, &call) & (1 << RAX) != 0, uses_rax);
        }
        let mut f = Func::new("forward_parts".into(), 0);
        let (out, fp, input) = (param(&mut f), param(&mut f), param(&mut f));
        f.aux_mut().cabi = Some(Box::new(signature(CConv::SysV64, vec![CArg::Scalar(WORD), arg.clone()], Some(pair.clone()))));
        let sig = signature(CConv::SysV64, vec![arg], Some(pair));
        let b = f.block();
        let sig = f.ops.new_csig(sig);
        let call1 = f.ops.call(Callee::CIndirect(fp, sig), [out, input], []);
        push(&mut f, b, call1);
        f.blocks[0].term = Term::Ret0;
        let cfg = x64::reg_config_for_func(&o, &f);
        assert!(!cfg.int_caller.contains(&RAX), "integer parts return needs rax");
        checked_alloc(&o, &f, &cfg, None);
        let c = x64::compile(&o, &f, &x64::Env::standalone(true)).unwrap();
        assert!(c.relocs.is_empty());
        #[cfg(target_arch = "x86_64")]
        {
            #[repr(C)]
            #[derive(Clone, Copy, PartialEq, Debug)]
            struct Pair(u64, u64);
            extern "sysv64" fn swap(p: Pair) -> Pair { Pair(!p.1, p.0.rotate_left(11)) }
            let code = relax_backend::exec::Code::new(&c.code).unwrap();
            let run: extern "sysv64" fn(extern "sysv64" fn(Pair) -> Pair, Pair) -> Pair = unsafe { std::mem::transmute(code.ptr()) };
            let p = Pair(0x0123_4567_89ab_cdef, 0xcafe_babe_3344_5566);
            assert_eq!(run(swap, p), swap(p));
        }
    }
}

#[test]
fn abi_hint_never_demotes_call_crossing_vreg() {
    // The address passed second is needed after a hot call. The other parameter dies
    // before it, and the result load can directly target the ABI return register.
    let mut f = Func::new("abi_call_crossing".into(), 0);
    let (ptr, crossing) = (param(&mut f), param(&mut f));
    let out = f.vreg(Cls::I);
    let b = f.block();
    push(&mut f, b, Inst::Store(WORD, ptr, 0, crossing));
    let call = f.ops.call(Callee::Fn(7), [], []);
    push(&mut f, b, call);
    push(&mut f, b, Inst::Load(WORD, out, crossing, 0));
    f.push_ret(Cls::I);
    f.blocks[0].term = Term::Ret1(out);

    let check = |o: &Options, cfg: RegConfig| {
        let al = checked_alloc(o, &f, &cfg, None);
        assert_eq!(al.loc[ptr.0 as usize], Loc::Reg(cfg.abi_arg_int[0]), "entry move");
        assert_eq!(al.loc[out.0 as usize], Loc::Reg(cfg.abi_ret_int[0]), "return move");
        assert!(matches!(al.loc[crossing.0 as usize], Loc::Reg(r) if cfg.int_callee.contains(&r)));
        assert!(al.saves.values_flat().iter().all(|&(v, _)| v != crossing));
        let mut off = o.clone();
        off.opt.push("-abihint".into());
        let base = checked_alloc(&off, &f, &cfg, None);
        assert!(base.loc[ptr.0 as usize] != al.loc[ptr.0 as usize] || base.loc[out.0 as usize] != al.loc[out.0 as usize]);
    };
    #[cfg(any(target_arch = "aarch64", feature = "cross-backends"))]
    {
        let o = options("aarch64-unknown-none");
        check(&o, relax_backend::arm64::reg_config_for_func(&o, &f));
        relax_backend::arm64::compile(&o, &f, &relax_backend::arm64::Env::standalone(true)).unwrap();
    }
    #[cfg(any(not(target_arch = "aarch64"), feature = "cross-backends"))]
    {
        let o = options("x86_64-unknown-none");
        check(&o, relax_backend::x64::reg_config_for_func(&o, &f));
        relax_backend::x64::compile(&o, &f, &relax_backend::x64::Env::standalone(true)).unwrap();
    }
}
