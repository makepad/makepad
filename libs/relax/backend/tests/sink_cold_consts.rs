//! sink_consts: a constant whose uses are all on cold paths, in several blocks (the panic
//! location two bounds checks of a loop share), gets a copy in each of those blocks under a vreg
//! of its own and leaves the hot block; one with a use on a hot path stays where it is.
use relax_backend::passes;
use relax_backend::rir::*;

fn push(f: &mut Func, b: u32, i: Inst) {
    f.blocks[b as usize].insts.push(i);
    f.blocks[b as usize].pos.push(0);
}

/// `fn(i: u64, n: u64) -> u64`: `loc = &SYM; if i >= n { panic(loc) } if i + 1 >= n { panic(loc) }
/// <hot use of loc>? ; i`.
fn build(hot_use: bool) -> Func {
    let mut f = Func::new("sink_cold_consts".into(), 0);
    let (i, n) = (f.vreg(Cls::I), f.vreg(Cls::I));
    f.params = vec![i, n];
    f.rets = vec![Cls::I];
    let b: Vec<u32> = (0..5).map(|_| f.block()).collect();
    let (loc, c1, j, c2, r) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    push(&mut f, b[0], Inst::Addr(loc, Sym::new(9)));
    push(&mut f, b[0], Inst::ICmp(Cond::Ge, false, c1, i, n));
    f.blocks[b[0] as usize].term = Term::Branch(c1, b[1], b[2]);
    push(&mut f, b[1], Inst::Call(Callee::Fn(1), vec![loc], vec![]));
    f.blocks[b[1] as usize].term = Term::Unreachable;
    push(&mut f, b[2], Inst::IBinI(IOp::Add, IntTy { bits: 64, signed: false }, j, i, 1));
    push(&mut f, b[2], Inst::ICmp(Cond::Ge, false, c2, j, n));
    f.blocks[b[2] as usize].term = Term::Branch(c2, b[3], b[4]);
    push(&mut f, b[3], Inst::Call(Callee::Fn(1), vec![loc], vec![]));
    f.blocks[b[3] as usize].term = Term::Unreachable;
    if hot_use {
        push(&mut f, b[4], Inst::Load(Mem::Int(8, false), r, loc, 0));
    } else {
        push(&mut f, b[4], Inst::Mov(r, i));
    }
    f.blocks[b[4] as usize].term = Term::Ret(vec![r]);
    f.verify().unwrap();
    f
}

/// (block, vreg) of each `Addr` of the symbol
fn addrs(f: &Func) -> Vec<(usize, VReg)> {
    let mut v = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        for i in &b.insts {
            if let Inst::Addr(d, s) = i {
                if s.id == 9 {
                    v.push((bi, *d));
                }
            }
        }
    }
    v
}

#[test]
fn constant_used_on_cold_paths_only_is_copied_into_each() {
    let mut f = build(false);
    passes::sink_consts(&mut f);
    f.verify().unwrap();
    let a = addrs(&f);
    assert_eq!(a.iter().map(|x| x.0).collect::<Vec<_>>(), vec![1, 3], "{}", f.dump());
    assert_ne!(a[0].1, a[1].1, "one vreg defined twice");
    for (bi, d) in a {
        assert!(matches!(&f.blocks[bi].insts[1], Inst::Call(_, args, _) if args == &vec![d]), "{}", f.dump());
    }
}

#[test]
fn constant_with_a_hot_use_stays() {
    let mut f = build(true);
    passes::sink_consts(&mut f);
    f.verify().unwrap();
    assert_eq!(addrs(&f).iter().map(|x| x.0).collect::<Vec<_>>(), vec![0], "{}", f.dump());
}

#[test]
fn sink_consts_moves_depth0_return_constants_out_of_entry() {
    let mut f = Func::new("sink_depth0_ret_consts".into(), 0);
    let (n, x) = (f.vreg(Cls::I), f.vreg(Cls::I));
    f.params = vec![n, x];
    f.rets = vec![Cls::I];
    // b0: entry defines Ok(0), 3 packed Err(4..6), and loop_mask used inside loop
    // b1: loop header (calls helper, branches to err4/err5/err6/loop/ok)
    // b2: loop body (uses loop_mask + Call)
    // b3: ok return (uses ok_const)
    // b4: err4 return (uses err4_const)
    // b5: err5 return (uses err5_const)
    // b6: err6 return (uses err6_const, AND also err4_const -> tests Rule 2 cloning too!)
    let b: Vec<u32> = (0..7).map(|_| f.block()).collect();
    let u64t = IntTy { bits: 64, signed: false };
    let (ok0, err4, err5, err6, lmask) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    let (i, acc, c0, c1, c2, c3, t, out6) = (
        f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I),
        f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I),
    );
    const ERR4: i64 = 0x0000_0004_0000_0001u64 as i64;
    const ERR5: i64 = 0x0000_0005_0000_0001u64 as i64;
    const ERR6: i64 = 0x0000_0006_0000_0001u64 as i64;
    const LMASK: i64 = 0x0000_0000_0000_00ffu64 as i64;

    push(&mut f, b[0], Inst::Iconst(ok0, 0));
    push(&mut f, b[0], Inst::Iconst(err4, ERR4));
    push(&mut f, b[0], Inst::Iconst(err5, ERR5));
    push(&mut f, b[0], Inst::Iconst(err6, ERR6));
    push(&mut f, b[0], Inst::Iconst(lmask, LMASK));
    push(&mut f, b[0], Inst::Iconst(i, 0));
    push(&mut f, b[0], Inst::Iconst(acc, 0));
    f.blocks[b[0] as usize].term = Term::Jump(b[1]);

    // b1: loop header
    push(&mut f, b[1], Inst::ICmp(Cond::Lt, false, c0, i, n));
    f.blocks[b[1] as usize].term = Term::Branch(c0, b[2], b[3]);

    // b2: loop body with Call + use of lmask + branches to err4 / err5 / err6 / loop
    push(&mut f, b[2], Inst::Call(Callee::Fn(1), vec![i], vec![t]));
    push(&mut f, b[2], Inst::IBin(IOp::And, u64t, t, t, lmask));
    push(&mut f, b[2], Inst::IBin(IOp::Add, u64t, acc, acc, t));
    push(&mut f, b[2], Inst::IBinI(IOp::Add, u64t, i, i, 1));
    push(&mut f, b[2], Inst::ICmpI(Cond::Eq, false, c1, acc, 4));
    let b2b = f.block();
    let b2c = f.block();
    f.blocks[b[2] as usize].term = Term::Branch(c1, b[4], b2b);

    push(&mut f, b2b, Inst::ICmpI(Cond::Eq, false, c2, acc, 5));
    f.blocks[b2b as usize].term = Term::Branch(c2, b[5], b2c);

    push(&mut f, b2c, Inst::ICmpI(Cond::Eq, false, c3, acc, 6));
    f.blocks[b2c as usize].term = Term::Branch(c3, b[6], b[1]);

    // Depth-0 return blocks
    f.blocks[b[3] as usize].term = Term::Ret(vec![ok0]);
    f.blocks[b[4] as usize].term = Term::Ret(vec![err4]);
    f.blocks[b[5] as usize].term = Term::Ret(vec![err5]);
    push(&mut f, b[6], Inst::IBin(IOp::Xor, u64t, out6, err6, err4));
    f.blocks[b[6] as usize].term = Term::Ret(vec![out6]);
    f.verify().unwrap();

    passes::sink_consts(&mut f);
    f.verify().unwrap();

    let in_b0 = |val: i64| f.blocks[0].insts.iter().any(|i| matches!(*i, Inst::Iconst(_, v) if v == val));
    assert!(!in_b0(0) || f.blocks[0].insts.iter().filter(|i| matches!(*i, Inst::Iconst(_, 0))).count() == 2,
        "ok0 should move out of b0 (leaving only i=0 and acc=0):\n{}", f.dump());
    assert!(!in_b0(ERR4), "ERR4 (shared across 2 depth-0 Ret blocks) should leave b0:\n{}", f.dump());
    assert!(!in_b0(ERR5), "ERR5 should move out of b0:\n{}", f.dump());
    assert!(!in_b0(ERR6), "ERR6 should move out of b0:\n{}", f.dump());
    assert!(in_b0(LMASK), "loop-used constant LMASK MUST stay in b0:\n{}", f.dump());

    assert!(f.blocks[b[3] as usize].insts.iter().any(|i| matches!(*i, Inst::Iconst(_, 0))), "ok0 in b3:\n{}", f.dump());
    assert!(f.blocks[b[4] as usize].insts.iter().any(|i| matches!(*i, Inst::Iconst(_, ERR4))), "ERR4 cloned in b4:\n{}", f.dump());
    assert!(f.blocks[b[5] as usize].insts.iter().any(|i| matches!(*i, Inst::Iconst(_, ERR5))), "ERR5 in b5:\n{}", f.dump());
    assert!(f.blocks[b[6] as usize].insts.iter().any(|i| matches!(*i, Inst::Iconst(_, ERR4))), "ERR4 cloned in b6:\n{}", f.dump());
    assert!(f.blocks[b[6] as usize].insts.iter().any(|i| matches!(*i, Inst::Iconst(_, ERR6))), "ERR6 in b6:\n{}", f.dump());
}

#[test]
fn sink_consts_never_sinks_into_loop() {
    let mut f = Func::new("never_sink_into_loop".into(), 0);
    let n = f.vreg(Cls::I);
    f.params = vec![n];
    f.rets = vec![Cls::I];
    let (b0, b1, b2, b3) = (f.block(), f.block(), f.block(), f.block());
    let u64t = IntTy { bits: 64, signed: false };
    let (k, i, acc, c) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    const K: i64 = 0x1234_5678_9abc_def0u64 as i64;

    push(&mut f, b0, Inst::Iconst(k, K));
    push(&mut f, b0, Inst::Iconst(i, 0));
    push(&mut f, b0, Inst::Iconst(acc, 0));
    f.blocks[b0 as usize].term = Term::Jump(b1);

    push(&mut f, b1, Inst::ICmp(Cond::Lt, false, c, i, n));
    f.blocks[b1 as usize].term = Term::Branch(c, b2, b3);

    // K is used ONLY in b2 (which is at loop depth 1!).
    push(&mut f, b2, Inst::IBin(IOp::Xor, u64t, acc, acc, k));
    push(&mut f, b2, Inst::IBinI(IOp::Add, u64t, i, i, 1));
    f.blocks[b2 as usize].term = Term::Jump(b1);

    f.blocks[b3 as usize].term = Term::Ret(vec![acc]);
    f.verify().unwrap();

    passes::sink_consts(&mut f);
    f.verify().unwrap();

    assert!(f.blocks[0].insts.iter().any(|i| matches!(*i, Inst::Iconst(_, K))), "K must stay in b0:\n{}", f.dump());
    assert!(!f.blocks[2].insts.iter().any(|i| matches!(*i, Inst::Iconst(_, K))), "K must NOT sink into loop b2:\n{}", f.dump());
}
