//! Slice 4: Call-crossing rematerialization heuristic in `regalloc::place_vregs`.
//! A 2-instruction ARM64 constant (`0x0000_0004_0000_0001`, `arm64_remat_cost == 2`) live across
//! a hot loop `Call` and used once in a depth-0 exit block must get `Loc::None` (remat at the
//! rare exit, zero callee-saved register pressure, zero stack reloads around the loop call).

use relax_backend::rir::*;

const U64: IntTy = IntTy { bits: 64, signed: false };
const ERR4: i64 = 0x0000_0004_0000_0001u64 as i64;
const LIVE_REGS: usize = 12;

fn push(f: &mut Func, b: u32, i: Inst) {
    f.blocks[b as usize].insts.push(i);
    f.blocks[b as usize].pos.push(0);
}

/// `f(n, seed, fp)`: initializes `ERR4` and `LIVE_REGS` loop-carried accumulators in b0;
/// loops `n` times calling `fp(acc[0] ^ i)` and updating all accumulators; exits to depth-0
/// block `b3` returning `ERR4 ^ xor(acc)` (or `acc_sum` when `n == 0`).
fn build() -> (Func, VReg) {
    let mut f = Func::new("remat_cross_call".into(), 0);
    let (n, seed, fp) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    f.params = vec![n, seed, fp];
    f.rets = vec![Cls::I];
    let (b0, b1, b2, b3) = (f.block(), f.block(), f.block(), f.block());

    let err4 = f.vreg(Cls::I);
    push(&mut f, b0, Inst::Iconst(err4, ERR4));
    let acc: Vec<VReg> = (0..LIVE_REGS).map(|_| f.vreg(Cls::I)).collect();
    for l in 0..LIVE_REGS {
        push(&mut f, b0, Inst::IBinI(IOp::Add, U64, acc[l], seed, (l as i64 + 1) * 0x101));
    }
    let (i, cond) = (f.vreg(Cls::I), f.vreg(Cls::I));
    push(&mut f, b0, Inst::Iconst(i, 0));
    f.blocks[b0 as usize].term = Term::Jump(b1);

    push(&mut f, b1, Inst::ICmp(Cond::Lt, false, cond, i, n));
    f.blocks[b1 as usize].term = Term::Branch(cond, b2, b3);

    let (arg, res) = (f.vreg(Cls::I), f.vreg(Cls::I));
    push(&mut f, b2, Inst::IBin(IOp::Xor, U64, arg, acc[0], i));
    push(&mut f, b2, Inst::Call(Callee::Indirect(fp), vec![arg], vec![res]));
    for l in 0..LIVE_REGS {
        push(&mut f, b2, Inst::IBin(IOp::Add, U64, acc[l], acc[l], res));
        push(&mut f, b2, Inst::IBinI(IOp::Xor, U64, acc[l], acc[l], (l as i64) * 17 + 3));
    }
    push(&mut f, b2, Inst::IBinI(IOp::Add, U64, i, i, 1));
    f.blocks[b2 as usize].term = Term::Jump(b1);

    let mut out = err4;
    for l in 0..LIVE_REGS {
        let next = f.vreg(Cls::I);
        push(&mut f, b3, Inst::IBin(IOp::Xor, U64, next, out, acc[l]));
        out = next;
    }
    f.blocks[b3 as usize].term = Term::Ret(vec![out]);
    f.verify().unwrap();
    (f, err4)
}

extern "C" fn step_cb(x: u64) -> u64 {
    x.wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(13) ^ 0x55aa
}

fn reference(n: u64, seed: u64) -> u64 {
    let mut acc: Vec<u64> = (0..LIVE_REGS as u64).map(|l| seed.wrapping_add((l + 1) * 0x101)).collect();
    for i in 0..n {
        let res = step_cb(acc[0] ^ i);
        for l in 0..LIVE_REGS {
            acc[l] = acc[l].wrapping_add(res) ^ ((l as u64) * 17 + 3);
        }
    }
    let mut out = ERR4 as u64;
    for l in 0..LIVE_REGS {
        out ^= acc[l];
    }
    out
}

#[test]
fn regalloc_arm64_remats_2insn_const_across_loop_call_instead_of_reload() {
    let built = build();
    let f = built.0;

    #[cfg(any(target_arch = "aarch64", feature = "cross-backends"))]
    {
        use relax_backend::regalloc;
        let err4 = built.1;
        let opts = relax_session::Options::default();
        let cfg = relax_backend::arm64::reg_config();
        assert_eq!((cfg.remat_cost)(&regalloc::Remat::Const(ERR4)), 2, "ERR4 should be a 2-insn ARM64 constant");

        let al = regalloc::allocate_with(&opts, &f, &cfg, true, None);
        assert!(
            matches!(al.loc[err4.0 as usize], regalloc::Loc::None),
            "expected Loc::None for cold 2-insn constant crossing loop call, got {:?}",
            al.loc[err4.0 as usize]
        );
        assert!(
            !al.saves.values().any(|s| s.iter().any(|&(v, _)| v == err4)),
            "rematerialized constant must have zero call saves/reloads"
        );

        // Compile to verify ARM64 emitter handles Loc::None remat cleanly with zero reloads of err4.
        let env = relax_backend::arm64::Env::standalone(true);
        let c = relax_backend::arm64::compile_freq(&opts, &f, &env, None).unwrap();
        assert!(c.text_len > 0);
    }

    #[cfg(any(all(target_arch = "x86_64", unix), all(target_arch = "aarch64", unix)))]
    {
        let opts = relax_session::Options::default();
        #[cfg(target_arch = "aarch64")]
        let bytes = {
            let env = relax_backend::arm64::Env::standalone(true);
            let c = relax_backend::arm64::compile_freq(&opts, &f, &env, None).unwrap();
            c.code[..c.text_len as usize].to_vec()
        };
        #[cfg(target_arch = "x86_64")]
        let bytes = {
            let env = relax_backend::x64::Env::standalone(true);
            let c = relax_backend::x64::compile_freq(&opts, &f, &env, None).unwrap();
            c.code[..c.text_len as usize].to_vec()
        };
        let code = relax_backend::exec::Code::new(&bytes).unwrap();
        let run: extern "C" fn(u64, u64, extern "C" fn(u64) -> u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
        for (n, seed) in [(0u64, 0u64), (1, 42), (5, 0x1234_5678), (20, 0xdead_beef)] {
            assert_eq!(run(n, seed, step_cb), reference(n, seed), "n={n} seed={seed:#x}");
        }
    }
}
