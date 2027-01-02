//! unroll_const_loops on the loop shape of a `for` over a small array with calls in its body
//! (an app's reconcile `for (shape, applied, wanted, solid) in [(..), (..)]`): the counter steps in
//! the block after the header test, a second test there leaves for the header's exit block (the
//! loaded Option's tag), the body has a `continue` (two latches) and an invoked call with an unwind
//! edge. The loop must be fully unrolled, and the RIR before and after must agree on an evaluator
//! that records every call (callee argument) in order. The body reads the array (a stack slot of
//! borrows: another slot's address is stored in it) at `slot + k * 8`: unrolled, those reads forward
//! and the borrowed slot stops escaping, the gain that lets the general rule unroll it. The same loop
//! over memory behind a pointer, or over a slot of plain values (box3d's scatter_bodies), stays rolled.
//! The cursor loops of a `[bool; 4]`'s `iter().filter(..).count()` and `iter().enumerate().fold(..)`
//! (a pointer from the slot's address to its end, tested for equality) unroll too. An inner loop
//! that an outer loop enters again takes its counters as constants only where every entry sets them.
use relax_backend::regalloc::reachable;
use relax_backend::rir::*;

const U64: IntTy = IntTy { bits: 64, signed: false };

fn push(f: &mut Func, b: u32, i: Inst) {
    f.blocks.at_mut(b as usize).push(i, 1);
}

/// Integer evaluator: a Host call appends its first argument to the trace. Returns (result, trace).
fn eval(f: &Func, args: &[u64]) -> (Vec<u64>, Vec<u64>) {
    let mut r = vec![0u64; f.vregs.len()];
    for (p, a) in f.params.iter().zip(args) {
        r[p.vreg.0 as usize] = *a;
    }
    let mut trace = Vec::new();
    let mut mem: std::collections::HashMap<u64, u64> = std::collections::HashMap::new();
    let mut b = 0usize;
    for _ in 0..100_000 {
        for i in f.blocks.insts(b) {
            match *i {
                Inst::Iconst(d, k) => r[d.0 as usize] = k as u64,
                Inst::SlotAddr(d, s) => r[d.0 as usize] = 0x1000 + 0x100 * s as u64,
                Inst::Store(_, base, off, src) => {
                    mem.insert(r[base.0 as usize].wrapping_add(off as i64 as u64), r[src.0 as usize]);
                }
                Inst::Load(_, d, base, off) => r[d.0 as usize] = mem.get(&r[base.0 as usize].wrapping_add(off as i64 as u64)).copied().unwrap_or(0),
                Inst::Mov(d, s) => r[d.0 as usize] = r[s.0 as usize],
                Inst::Sel(d, c, a, z) => r[d.0 as usize] = r[if r[c.0 as usize] != 0 { a } else { z }.0 as usize],
                Inst::IBin(IOp::Add, _, d, a, c) => r[d.0 as usize] = r[a.0 as usize].wrapping_add(r[c.0 as usize]),
                Inst::IBinI(IOp::Add, _, d, a, k) => r[d.0 as usize] = r[a.0 as usize].wrapping_add(k as u64),
                Inst::IBinI(IOp::And, _, d, a, k) => r[d.0 as usize] = r[a.0 as usize] & k as u64,
                Inst::IBinI(IOp::Mul, _, d, a, k) => r[d.0 as usize] = r[a.0 as usize].wrapping_mul(k as u64),
                Inst::IBinI(IOp::Shl, _, d, a, k) => r[d.0 as usize] = r[a.0 as usize] << (k & 63),
                Inst::IBinI(IOp::Shr, _, d, a, k) => r[d.0 as usize] = r[a.0 as usize] >> (k & 63),
                Inst::IBinI(IOp::Or, _, d, a, k) => r[d.0 as usize] = r[a.0 as usize] | k as u64,
                Inst::IBin(IOp::Shl, _, d, a, c) => r[d.0 as usize] = r[a.0 as usize] << (r[c.0 as usize] & 63),
                Inst::IBin(IOp::Or, _, d, a, c) => r[d.0 as usize] = r[a.0 as usize] | r[c.0 as usize],
                Inst::ICmp(Cond::Lt, false, d, a, c) => r[d.0 as usize] = (r[a.0 as usize] < r[c.0 as usize]) as u64,
                Inst::ICmp(Cond::Eq, _, d, a, c) => r[d.0 as usize] = (r[a.0 as usize] == r[c.0 as usize]) as u64,
                Inst::ICmpI(Cond::Eq, _, d, a, k) => r[d.0 as usize] = (r[a.0 as usize] == k as u64) as u64,
                Inst::ICmpI(Cond::Ne, _, d, a, k) => r[d.0 as usize] = (r[a.0 as usize] != k as u64) as u64,
                Inst::ICmpI(Cond::Lt, false, d, a, k) => r[d.0 as usize] = (r[a.0 as usize] < k as u64) as u64,
                _ if let Some(CallRef { callee: Callee::Host(_), args: a, .. }) = f.ops.as_call(i) => trace.push(r[a[0].0 as usize]),
                ref other => panic!("evaluator: {:?}", other),
            }
        }
        match f.blocks[b].term {
            Term::Jump(t) => b = t as usize,
            Term::Branch(c, t, e) => b = if r[c.0 as usize] != 0 { t as usize } else { e as usize },
            Term::Invoke(t, _) => b = t as usize,
            _ if let Some(v) = f.ops.as_ret(&f.blocks[b].term) => return (v.iter().map(|x| r[x.0 as usize]).collect(), trace),
            ref t => panic!("evaluator: {:?}", t),
        }
    }
    panic!("runaway")
}

/// b0: c = 0, acc = 0 -> b1
/// b1 (header): done = c == 3 -> b7 : b2
/// b2: k = c; c = c + 1; tag = (seed & 1) == 0 || k != 2 (the "loaded Some"); -> b3 : b7
/// b3: skip = (k + seed) & 1 -> b1 (continue: latch 1) : b4
/// b4: call host(k * 10 + seed + base + k * 8) -> invoke b5, unwind b8 (base: the array slot's
///     address, or the parameter `p` for `Base::Pointer`)
/// b5: acc = acc + k -> b1 (latch 2)
/// b7: ret acc
/// b8: (cleanup) ret acc
#[derive(Clone, Copy, PartialEq)]
enum Base {
    /// a slot holding another slot's address (an array of borrows)
    Borrows,
    /// a slot holding a plain value
    Values,
    /// a pointer parameter
    Pointer,
}

fn array_loop(kind: Base) -> Func {
    let mut f = Func::new("arr".into(), 0);
    let seed = f.vreg(Cls::I);
    f.params.push(seed.into());
    let p = f.vreg(Cls::I);
    f.params.push(p.into());
    let base = f.vreg(Cls::I);
    let (sc, ad) = (f.vreg(Cls::I), f.vreg(Cls::I));
    f.push_ret(Cls::I);
    for _ in 0..9 {
        f.block();
    }
    let v: Vec<VReg> = (0..12).map(|_| f.vreg(Cls::I)).collect();
    let (c, acc, done, k, t0, t1, tag, s1, skip, arg, t2, t3) = (v[0], v[1], v[2], v[3], v[4], v[5], v[6], v[7], v[8], v[9], v[10], v[11]);
    push(&mut f, 0, Inst::Iconst(c, 0));
    push(&mut f, 0, Inst::Iconst(acc, 0));
    if kind == Base::Pointer {
        push(&mut f, 0, Inst::Mov(base, p));
    } else {
        let s = f.slot(32, 8);
        push(&mut f, 0, Inst::SlotAddr(base, s));
        let x = f.vreg(Cls::I);
        if kind == Base::Borrows {
            let s2 = f.slot(8, 8);
            push(&mut f, 0, Inst::SlotAddr(x, s2));
        } else {
            push(&mut f, 0, Inst::Iconst(x, 5));
        }
        push(&mut f, 0, Inst::Store(Mem::Int(8, false), base, 0, x));
    }
    f.blocks[0].term = Term::Jump(1);
    push(&mut f, 1, Inst::ICmpI(Cond::Eq, false, done, c, 3));
    f.blocks[1].term = Term::Branch(done, 7, 2);
    push(&mut f, 2, Inst::Mov(k, c));
    push(&mut f, 2, Inst::IBinI(IOp::Add, U64, c, c, 1));
    push(&mut f, 2, Inst::IBinI(IOp::And, U64, t0, seed, 1));
    push(&mut f, 2, Inst::ICmpI(Cond::Eq, false, t1, t0, 0));
    push(&mut f, 2, Inst::ICmpI(Cond::Ne, false, t2, k, 2));
    push(&mut f, 2, Inst::IBin(IOp::Add, U64, t3, t1, t2));
    push(&mut f, 2, Inst::ICmpI(Cond::Ne, false, tag, t3, 0));
    f.blocks[2].term = Term::Branch(tag, 3, 7);
    push(&mut f, 3, Inst::IBin(IOp::Add, U64, s1, k, seed));
    push(&mut f, 3, Inst::IBinI(IOp::And, U64, skip, s1, 1));
    f.blocks[3].term = Term::Branch(skip, 1, 4);
    push(&mut f, 4, Inst::IBinI(IOp::Mul, U64, arg, k, 10));
    push(&mut f, 4, Inst::IBin(IOp::Add, U64, arg, arg, seed));
    push(&mut f, 4, Inst::IBinI(IOp::Mul, U64, sc, k, 8));
    push(&mut f, 4, Inst::IBin(IOp::Add, U64, ad, base, sc));
    push(&mut f, 4, Inst::IBin(IOp::Add, U64, arg, arg, ad));
    let call = f.ops.call(Callee::Host(Sym::new(7)), [arg], []);
    push(&mut f, 4, call);
    f.blocks[4].term = Term::Invoke(5, 8);
    push(&mut f, 5, Inst::IBin(IOp::Add, U64, acc, acc, k));
    f.blocks[5].term = Term::Jump(1);
    f.blocks[6].term = Term::Unreachable;
    f.blocks[7].term = Term::Ret1(acc);
    f.blocks[8].term = Term::Ret1(acc);
    for bi in 0..f.blocks.len() {
        let mut b = f.blocks.at_mut(bi);
        b.set_all_pos(vec![1; b.insts().len()]);
    }
    f
}

#[test]
fn a_loop_with_calls_two_latches_and_a_split_exit_test_unrolls() {
    let f = array_loop(Base::Borrows);
    f.verify().unwrap();
    let o = relax_session::Options::default();
    let mut g = f.clone();
    assert!(relax_codegen::loops::unroll_const_loops(&o, &mut g), "not unrolled");
    g.verify().unwrap();
    for seed in 0..8u64 {
        assert_eq!(eval(&f, &[seed, 0x5000]), eval(&g, &[seed, 0x5000]), "seed {}", seed);
    }
    // folded, the original loop is unreachable: every call left is in a copy, one per trip
    relax_backend::passes::simplify(&o, &mut g, None, true, true);
    g.verify().unwrap();
    let reach = reachable(&g);
    let preds = relax_backend::regalloc::preds_of(&g, &reach);
    assert!(relax_backend::regalloc::natural_loops(&g, &reach, &preds, false).is_empty(), "a loop is left:\n{}", g.dump());
    let calls = g.blocks.iter().enumerate().filter(|(bi, b)| reach[*bi] && b.insts.iter().any(|i| matches!(i, any_call!()))).count();
    assert_eq!(calls, 3, "one call per trip:\n{}", g.dump());
    for seed in 0..8u64 {
        assert_eq!(eval(&f, &[seed, 0x5000]), eval(&g, &[seed, 0x5000]), "seed {} after simplify", seed);
    }
}

#[test]
fn the_same_loop_over_a_pointer_or_a_slot_of_values_stays_rolled() {
    for kind in [Base::Pointer, Base::Values] {
        let f = array_loop(kind);
        f.verify().unwrap();
        let mut g = f.clone();
        assert!(!relax_codegen::loops::unroll_const_loops(&relax_session::Options::default(), &mut g), "unrolled:\n{}", g.dump());
    }
}

/// A small counted loop in front of the array loop: unrolled first, its copies add vregs the
/// array loop's gain check then scans (once an out-of-range index that dropped the O3 build). The
/// result must agree (the array loop's own copies stay unentered: the pass keeps the entries of its
/// start).
#[test]
fn the_gain_check_after_an_earlier_unrolled_loop_in_the_same_pass() {
    let mut f = array_loop(Base::Borrows);
    let (j, t, s) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    let pre = f.block();
    push(&mut f, 0, Inst::Iconst(j, 0));
    push(&mut f, 0, Inst::Iconst(s, 0));
    f.blocks[0].term = Term::Jump(pre);
    push(&mut f, pre, Inst::IBin(IOp::Add, U64, s, s, j));
    push(&mut f, pre, Inst::IBinI(IOp::Add, U64, j, j, 1));
    push(&mut f, pre, Inst::ICmpI(Cond::Lt, false, t, j, 2));
    f.blocks[pre as usize].term = Term::Branch(t, pre, 1);
    f.verify().unwrap();
    let o = relax_session::Options::default();
    let mut g = f.clone();
    assert!(relax_codegen::loops::unroll_const_loops(&o, &mut g), "not unrolled");
    g.verify().unwrap();
    for seed in 0..8u64 {
        assert_eq!(eval(&f, &[seed, 0x5000]), eval(&g, &[seed, 0x5000]), "seed {}", seed);
    }
}

/// camera_path_limit's slab test: `for a in 0..3` over a local array of plain values (`let d =
/// [dir.x, dir.y, dir.z]`), read at `slot + a * 8` and nowhere else but fixed-offset stores, whose two
/// latches also leave the loop (`continue 'entities` from the test that ends each iteration):
/// b0: s = slot; s[0], s[8], s[16] = seed, seed + 1, seed * 3; c = 0; acc = 0 -> b1
/// b1 (header): c < 3 -> b2 : b5
/// b2: k = c; c = c + 1; x = s[k * 8]; odd = x & 1 -> b6 : b3
/// b3: acc = acc + x; stop = acc == 7 -> b4 (leaves: latch 1) : b1
/// b6: acc = acc + 1; stop2 = acc == 5 -> b4 (latch 2) : b1
/// b4: ret acc + 1000;  b5: ret acc
/// Unrolled (the counter indexes the array: the copies read it at constant offsets), and the result
/// agrees; with RELAX_OPT=-unrollearly it stays rolled.
fn slab_loop() -> Func {
    let mut f = Func::new("slab".into(), 0);
    let seed = f.vreg(Cls::I);
    f.params.push(seed.into());
    f.push_ret(Cls::I);
    for _ in 0..7 {
        f.block();
    }
    let v: Vec<VReg> = (0..16).map(|_| f.vreg(Cls::I)).collect();
    let (s, x1, x3, c, acc, lt, k, sh, ad, x, odd, stop, stop2, r4) = (v[0], v[1], v[2], v[3], v[4], v[5], v[6], v[7], v[8], v[9], v[10], v[11], v[12], v[13]);
    let sl = f.slot(24, 8);
    push(&mut f, 0, Inst::SlotAddr(s, sl));
    push(&mut f, 0, Inst::Store(Mem::Int(8, false), s, 0, seed));
    push(&mut f, 0, Inst::IBinI(IOp::Add, U64, x1, seed, 1));
    push(&mut f, 0, Inst::Store(Mem::Int(8, false), s, 8, x1));
    push(&mut f, 0, Inst::IBinI(IOp::Mul, U64, x3, seed, 3));
    push(&mut f, 0, Inst::Store(Mem::Int(8, false), s, 16, x3));
    push(&mut f, 0, Inst::Iconst(c, 0));
    push(&mut f, 0, Inst::Iconst(acc, 0));
    f.blocks[0].term = Term::Jump(1);
    push(&mut f, 1, Inst::ICmpI(Cond::Lt, false, lt, c, 3));
    f.blocks[1].term = Term::Branch(lt, 2, 5);
    push(&mut f, 2, Inst::Mov(k, c));
    push(&mut f, 2, Inst::IBinI(IOp::Add, U64, c, c, 1));
    push(&mut f, 2, Inst::IBinI(IOp::Mul, U64, sh, k, 8));
    push(&mut f, 2, Inst::IBin(IOp::Add, U64, ad, s, sh));
    push(&mut f, 2, Inst::Load(Mem::Int(8, false), x, ad, 0));
    push(&mut f, 2, Inst::IBinI(IOp::And, U64, odd, x, 1));
    f.blocks[2].term = Term::Branch(odd, 6, 3);
    push(&mut f, 3, Inst::IBin(IOp::Add, U64, acc, acc, x));
    push(&mut f, 3, Inst::ICmpI(Cond::Eq, false, stop, acc, 7));
    f.blocks[3].term = Term::Branch(stop, 4, 1);
    push(&mut f, 6, Inst::IBinI(IOp::Add, U64, acc, acc, 1));
    push(&mut f, 6, Inst::ICmpI(Cond::Eq, false, stop2, acc, 5));
    f.blocks[6].term = Term::Branch(stop2, 4, 1);
    push(&mut f, 4, Inst::IBinI(IOp::Add, U64, r4, acc, 1000));
    f.blocks[4].term = Term::Ret1(r4);
    f.blocks[5].term = Term::Ret1(acc);
    for bi in 0..f.blocks.len() {
        let mut b = f.blocks.at_mut(bi);
        b.set_all_pos(vec![1; b.insts().len()]);
    }
    f
}

#[test]
fn a_short_loop_over_a_local_array_of_values_whose_latches_leave_unrolls() {
    let f = slab_loop();
    f.verify().unwrap();
    let o = relax_session::Options::default();
    let mut g = f.clone();
    assert!(relax_codegen::loops::unroll_const_loops(&o, &mut g), "not unrolled:\n{}", f.dump());
    g.verify().unwrap();
    for seed in 0..16u64 {
        assert_eq!(eval(&f, &[seed]), eval(&g, &[seed]), "seed {}", seed);
    }
    relax_backend::passes::simplify(&o, &mut g, None, true, true);
    g.verify().unwrap();
    let reach = reachable(&g);
    let preds = relax_backend::regalloc::preds_of(&g, &reach);
    assert!(relax_backend::regalloc::natural_loops(&g, &reach, &preds, false).is_empty(), "a loop is left:\n{}", g.dump());
    for seed in 0..16u64 {
        assert_eq!(eval(&f, &[seed]), eval(&g, &[seed]), "seed {} after simplify", seed);
    }
    let mut off = relax_session::Options::default();
    off.opt = vec!["-unrollearly".to_string()];
    let mut h = f.clone();
    assert!(!relax_codegen::loops::unroll_const_loops(&off, &mut h), "unrolled with -unrollearly");
}

/// A `[bool; 4]` built from the seed's low bits, then `inside.iter().filter(|x| **x).count()` and
/// `inside.iter().enumerate().fold(0, |s, (k, &x)| s | (x as u64) << k)` as the JIT's std lowers
/// them: a cursor from the array's address to its end (`end = base + 4`, tested for equality in
/// the header). The count loop steps the cursor in the latch that tests the loaded flag, and its
/// kept arm counts and jumps back too (two latches); the fold steps the cursor and the index.
/// b0: base = slot (or the pointer parameter); base[k] = seed >> k & 1; end = base + 4; cur = base;
///     n = 0 -> b1
/// b1 (header): x = cur; cur == end -> b4 : b2
/// b2: cur = cur + 1; flag = x[0] -> b3 : b1 (latch 1)
/// b3: n = n + 1 -> b1 (latch 2)
/// b4: acc = 0; q = base; i = acc -> b5
/// b5 (header): q == end -> b7 : b6
/// b6: y = q; q = q + 1; ix = i; i = i + 1; acc = acc | y[0] << (ix & 63) -> b5
/// b7: ret n, acc
fn cursor_loops(over_slot: bool) -> Func {
    let mut f = Func::new("cursor".into(), 0);
    let seed = f.vreg(Cls::I);
    f.params.push(seed.into());
    let p = f.vreg(Cls::I);
    f.params.push(p.into());
    f.push_ret(Cls::I);
    f.push_ret(Cls::I);
    for _ in 0..8 {
        f.block();
    }
    let v: Vec<VReg> = (0..32).map(|_| f.vreg(Cls::I)).collect();
    let (base, end, cur, n, x, done, cur2, flag, n2) = (v[0], v[1], v[2], v[3], v[4], v[5], v[6], v[7], v[8]);
    let (acc, base2, q, i, done2, y, q2, ix, i2, w, sh, z, acc2) = (v[9], v[10], v[11], v[12], v[13], v[14], v[15], v[16], v[17], v[18], v[19], v[20], v[21]);
    let sl = f.slot(4, 1);
    if over_slot {
        push(&mut f, 0, Inst::SlotAddr(base, sl));
    } else {
        push(&mut f, 0, Inst::Mov(base, p));
    }
    for k in 0..4i64 {
        let (t, bk) = (f.vreg(Cls::I), f.vreg(Cls::I));
        push(&mut f, 0, Inst::IBinI(IOp::And, U64, t, seed, 1 << k));
        push(&mut f, 0, Inst::ICmpI(Cond::Ne, false, bk, t, 0));
        push(&mut f, 0, Inst::Store(Mem::Int(1, false), base, k as i32, bk));
    }
    push(&mut f, 0, Inst::IBinI(IOp::Add, U64, end, base, 4));
    push(&mut f, 0, Inst::Mov(cur, base));
    push(&mut f, 0, Inst::Iconst(n, 0));
    f.blocks[0].term = Term::Jump(1);
    push(&mut f, 1, Inst::Mov(x, cur));
    push(&mut f, 1, Inst::ICmp(Cond::Eq, false, done, cur, end));
    f.blocks[1].term = Term::Branch(done, 4, 2);
    push(&mut f, 2, Inst::IBinI(IOp::Add, U64, cur2, cur, 1));
    push(&mut f, 2, Inst::Mov(cur, cur2));
    push(&mut f, 2, Inst::Load(Mem::Int(1, false), flag, x, 0));
    f.blocks[2].term = Term::Branch(flag, 3, 1);
    push(&mut f, 3, Inst::IBinI(IOp::Add, U64, n2, n, 1));
    push(&mut f, 3, Inst::Mov(n, n2));
    f.blocks[3].term = Term::Jump(1);
    push(&mut f, 4, Inst::Iconst(acc, 0));
    if over_slot {
        push(&mut f, 4, Inst::SlotAddr(base2, sl));
    } else {
        push(&mut f, 4, Inst::Mov(base2, base));
    }
    push(&mut f, 4, Inst::Mov(q, base2));
    push(&mut f, 4, Inst::Mov(i, acc));
    f.blocks[4].term = Term::Jump(5);
    push(&mut f, 5, Inst::ICmp(Cond::Eq, false, done2, q, end));
    f.blocks[5].term = Term::Branch(done2, 7, 6);
    push(&mut f, 6, Inst::Mov(y, q));
    push(&mut f, 6, Inst::IBinI(IOp::Add, U64, q2, q, 1));
    push(&mut f, 6, Inst::Mov(q, q2));
    push(&mut f, 6, Inst::Mov(ix, i));
    push(&mut f, 6, Inst::IBinI(IOp::Add, U64, i2, i, 1));
    push(&mut f, 6, Inst::Mov(i, i2));
    push(&mut f, 6, Inst::Load(Mem::Int(1, false), w, y, 0));
    push(&mut f, 6, Inst::IBinI(IOp::And, U64, sh, ix, 63));
    push(&mut f, 6, Inst::IBin(IOp::Shl, U64, z, w, sh));
    push(&mut f, 6, Inst::IBin(IOp::Or, U64, acc2, acc, z));
    push(&mut f, 6, Inst::Mov(acc, acc2));
    f.blocks[6].term = Term::Jump(5);
    f.blocks[7].term = Term::Ret2([n, acc]);
    for bi in 0..f.blocks.len() {
        let mut b = f.blocks.at_mut(bi);
        b.set_all_pos(vec![1; b.insts().len()]);
    }
    f
}

fn loops_left(g: &Func) -> usize {
    let reach = reachable(g);
    let preds = relax_backend::regalloc::preds_of(g, &reach);
    relax_backend::regalloc::natural_loops(g, &reach, &preds, false).len()
}

#[test]
fn cursor_loops_over_a_local_array_unroll() {
    let f = cursor_loops(true);
    f.verify().unwrap();
    let o = relax_session::Options::default();
    let mut g = f.clone();
    assert!(relax_codegen::loops::unroll_const_loops(&o, &mut g), "not unrolled:\n{}", f.dump());
    g.verify().unwrap();
    for seed in 0..16u64 {
        let want = (vec![seed.count_ones() as u64, seed], vec![]);
        assert_eq!(eval(&f, &[seed, 0x5000]), want, "seed {}", seed);
        assert_eq!(eval(&g, &[seed, 0x5000]), want, "seed {} unrolled", seed);
    }
    // folded, both loops are gone: the cursor is the slot's address plus a constant in each copy
    relax_backend::passes::simplify(&o, &mut g, None, true, true);
    g.verify().unwrap();
    assert_eq!(loops_left(&g), 0, "a loop is left:\n{}", g.dump());
    for seed in 0..16u64 {
        assert_eq!(eval(&f, &[seed, 0x5000]), eval(&g, &[seed, 0x5000]), "seed {} after simplify", seed);
    }
    // the count loop (two latches) unrolls for the slot only; the fold (one latch) unrolls anyway
    let mut off = relax_session::Options::default();
    off.opt = vec!["-unrollcursor".to_string()];
    let mut h = f.clone();
    assert!(relax_codegen::loops::unroll_const_loops(&off, &mut h));
    relax_backend::passes::simplify(&o, &mut h, None, true, true);
    assert_eq!(loops_left(&h), 1, "with -unrollcursor:\n{}", h.dump());
}

/// The same loops over a pointer parameter: the fold's copies read `p + k` (agreeing with the
/// loop); the count loop, with two latches and no slot to free, stays rolled.
#[test]
fn cursor_loops_over_a_pointer_agree() {
    let f = cursor_loops(false);
    f.verify().unwrap();
    let o = relax_session::Options::default();
    let mut g = f.clone();
    assert!(relax_codegen::loops::unroll_const_loops(&o, &mut g), "not unrolled:\n{}", f.dump());
    g.verify().unwrap();
    relax_backend::passes::simplify(&o, &mut g, None, true, true);
    g.verify().unwrap();
    assert_eq!(loops_left(&g), 1, "{}", g.dump());
    for seed in 0..16u64 {
        let want = (vec![seed.count_ones() as u64, seed], vec![]);
        assert_eq!(eval(&f, &[seed, 0x5000]), want, "seed {}", seed);
        assert_eq!(eval(&g, &[seed, 0x5000]), want, "seed {} unrolled", seed);
    }
}

#[test]
fn two_iteration_conditional_keeps_arm_and_tail() {
    for early_exit in [false, true] {
        let mut f = Func::new("conditional".into(), 0);
        let [iv, mask, acc, bit, cond, tmp] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([iv, mask, acc]);
        f.set_rets([Cls::I, Cls::I]);
        for _ in 0..5 { f.block(); }
        f.blocks[0].term = Term::Jump(1);
        push(&mut f, 1, Inst::IBin(IOp::Add, U64, bit, iv, mask));
        push(&mut f, 1, Inst::IBinI(IOp::And, U64, bit, bit, 1));
        f.blocks[1].term = Term::Branch(bit, if early_exit { 4 } else { 2 }, 3);
        push(&mut f, 2, Inst::IBinI(IOp::Mul, U64, acc, acc, 7));
        f.blocks[2].term = Term::Jump(3);
        push(&mut f, 3, Inst::IBin(IOp::Add, U64, acc, acc, iv));
        push(&mut f, 3, Inst::IBinI(IOp::Add, U64, tmp, iv, 1));
        push(&mut f, 3, Inst::Mov(iv, tmp));
        push(&mut f, 3, Inst::ICmpI(Cond::Lt, false, cond, iv, 11));
        f.blocks[3].term = Term::Branch(cond, 1, 4);
        f.blocks[4].term = Term::Ret2([iv, acc]);
        let original = f.clone();
        assert!(relax_codegen::loops::unroll_loops(&Default::default(), &mut f));
        f.verify().unwrap();
        for start in [0, 1, 7, 10, 11, 12, u64::MAX] {
            for mask in [0, 1] {
                let args = [start, mask, 3];
                assert_eq!(eval(&f, &args), eval(&original, &args), "start {start}, mask {mask}, break {early_exit}");
            }
        }
    }
}

#[test]
fn unroll_lockstep_zip_array_8_eliminates_slot_via_sroa() {
    let mut f = Func::new("zip_state".into(), 0);
    let [state, seed, words, end, cursor, index, done, other_done, old, scale, addr, word,
         sum, value, next_index] = std::array::from_fn(|_| f.vreg(Cls::I));
    let [wrapped, byte, next_wrapped] = std::array::from_fn(|_| f.vreg(Cls::I));
    f.set_params([state, seed]);
    f.push_ret(Cls::I);
    let slot = f.slot(88, 8);
    for _ in 0..6 { f.block(); }
    push(&mut f, 0, Inst::SlotAddr(words, slot));
    for n in 0..8 {
        push(&mut f, 0, Inst::IBinI(IOp::Add, U64, value, seed, n));
        push(&mut f, 0, Inst::Store(Mem::Int(4, false), words, 16 + 4*n as i32, value));
    }
    push(&mut f, 0, Inst::Mov(cursor, state));
    push(&mut f, 0, Inst::IBinI(IOp::Add, U64, end, state, 32));
    push(&mut f, 0, Inst::Iconst(index, 0));
    push(&mut f, 0, Inst::Iconst(sum, 0));
    push(&mut f, 0, Inst::Iconst(wrapped, 255));
    f.blocks[0].term = Term::Jump(1);
    push(&mut f, 1, Inst::ICmp(Cond::Eq, false, done, cursor, end));
    f.blocks[1].term = Term::Branch(done, 4, 2);
    push(&mut f, 2, Inst::Mov(old, cursor));
    push(&mut f, 2, Inst::IBinI(IOp::Add, U64, cursor, cursor, 4));
    push(&mut f, 2, Inst::ICmpI(Cond::Eq, false, other_done, index, 8));
    f.blocks[2].term = Term::Branch(other_done, 5, 3);
    push(&mut f, 3, Inst::IBinI(IOp::Shl, U64, scale, index, 2));
    push(&mut f, 3, Inst::IBin(IOp::Add, U64, addr, words, scale));
    push(&mut f, 3, Inst::Load(Mem::Int(4, false), word, addr, 16));
    push(&mut f, 3, Inst::IBinI(IOp::Add, U64, next_index, index, 1));
    push(&mut f, 3, Inst::Mov(index, next_index));
    push(&mut f, 3, Inst::Store(Mem::Int(4, false), old, 0, word));
    push(&mut f, 3, Inst::IBinI(IOp::Mul, U64, sum, sum, 31));
    push(&mut f, 3, Inst::IBin(IOp::Add, U64, sum, sum, word));
    // This looks like a second +1 recurrence, but the add reads only the low byte.
    push(&mut f, 3, Inst::Conv(Conv::IntToInt(IntTy { bits: 8, signed: false }), byte, wrapped));
    push(&mut f, 3, Inst::IBinI(IOp::Add, U64, next_wrapped, byte, 1));
    push(&mut f, 3, Inst::Mov(wrapped, next_wrapped));
    push(&mut f, 3, Inst::IBin(IOp::Add, U64, sum, sum, wrapped));
    f.blocks[3].term = Term::Jump(1);
    f.blocks[4].term = Term::Ret1(sum);
    f.blocks[5].term = Term::Ret1(seed);
    f.verify().unwrap();
    let o = relax_session::Options::default();
    let mut g = f.clone();
    assert!(relax_codegen::loops::unroll_const_loops(&o, &mut g), "zip unrolls");
    relax_backend::passes::simplify(&o, &mut g, None, true, true);
    assert_eq!(loops_left(&g), 0);
    relax_codegen::loops::clear_unreachable(&mut g);
    relax_backend::passes::sroa(&mut g);
    relax_backend::passes::simplify(&o, &mut g, None, true, true);
    g.verify().unwrap();
    assert!(g.blocks.iter().zip(reachable(&g)).filter(|(_, r)| *r).flat_map(|(b, _)| b.insts)
        .all(|i| !matches!(i, Inst::SlotAddr(..) | Inst::LoadX(..) | Inst::Load(..))), "{}", g.dump());
    relax_codegen::opt::compact_slots(&mut g);
    assert!(g.slots.is_empty(), "the 88-byte iterator slot occupies no frame space");
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    for body in [&f, &g] {
        use relax_backend::standalone::{emit, Alloc};
        let code = emit(&o, body, Alloc::Thorough, &|_| None).unwrap();
        let run: relax_backend::host_fn_ptr!(fn(*mut u32, u64) -> u64) =
            unsafe { std::mem::transmute(code.code.ptr()) };
        for seed in [0u64, 0x1234, u64::MAX] {
            let words: [u32; 8] = std::array::from_fn(|i| seed.wrapping_add(i as u64) as u32);
            let want = words.iter().zip([256u64, 1, 2, 3, 4, 5, 6, 7]).fold(0u64,
                |a, (&w, n)| a.wrapping_mul(31).wrapping_add(u64::from(w)).wrapping_add(n));
            let mut state = [42; 8];
            assert_eq!(unsafe { run(state.as_mut_ptr(), seed) }, want);
            assert_eq!(state, words, "every output word, seed {seed}");
        }
    }
    let mut off = o;
    off.opt.push("-unrolllockstep".into());
    assert!(!relax_codegen::loops::unroll_const_loops(&off, &mut f));
}

/// An inner counted loop that an outer loop over `n` enters again, with its deciding counter `c`
/// and a second counter `j` stepped beside it, each set in front of the outer loop (b0) or on every
/// outer iteration (b1); `via` puts a block between b1 and the inner loop:
/// b0: [c = 0]; [j = 0]; acc = 0; o = 0 -> b1
/// b1 (outer header): [c = 0]; [j = 0] -> b2 (via: -> b6 -> b2)
/// b2 (inner header): x = j * 100; acc = acc + x; acc = acc + c -> b3
/// b3 (inner latch): j = j + 1; c = c + 1; again = c < 4 -> b2 : b4
/// b4 (outer latch): o = o + 1; more = o < n -> b1 : b5
/// b5: ret acc
/// A counter set in front of the outer loop resumes where the last entry left it.
fn nested_loops(c_before_outer: bool, j_before_outer: bool, via: bool) -> Func {
    let mut f = Func::new("nested".into(), 0);
    let n = f.vreg(Cls::I);
    f.params.push(n.into());
    f.push_ret(Cls::I);
    for _ in 0..6 + via as usize {
        f.block();
    }
    let [c, j, acc, o, x, again, more] = std::array::from_fn(|_| f.vreg(Cls::I));
    push(&mut f, if c_before_outer { 0 } else { 1 }, Inst::Iconst(c, 0));
    push(&mut f, if j_before_outer { 0 } else { 1 }, Inst::Iconst(j, 0));
    push(&mut f, 0, Inst::Iconst(acc, 0));
    push(&mut f, 0, Inst::Iconst(o, 0));
    f.blocks[0].term = Term::Jump(1);
    f.blocks[1].term = Term::Jump(if via { 6 } else { 2 });
    if via {
        f.blocks[6].term = Term::Jump(2);
    }
    push(&mut f, 2, Inst::IBinI(IOp::Mul, U64, x, j, 100));
    push(&mut f, 2, Inst::IBin(IOp::Add, U64, acc, acc, x));
    push(&mut f, 2, Inst::IBin(IOp::Add, U64, acc, acc, c));
    f.blocks[2].term = Term::Jump(3);
    push(&mut f, 3, Inst::IBinI(IOp::Add, U64, j, j, 1));
    push(&mut f, 3, Inst::IBinI(IOp::Add, U64, c, c, 1));
    push(&mut f, 3, Inst::ICmpI(Cond::Lt, false, again, c, 4));
    f.blocks[3].term = Term::Branch(again, 2, 4);
    push(&mut f, 4, Inst::IBinI(IOp::Add, U64, o, o, 1));
    push(&mut f, 4, Inst::ICmp(Cond::Lt, false, more, o, n));
    f.blocks[4].term = Term::Branch(more, 1, 5);
    f.blocks[5].term = Term::Ret1(acc);
    f
}

#[test]
fn an_inner_loop_whose_counter_an_outer_loop_carries_stays_rolled() {
    let f = nested_loops(true, false, false);
    f.verify().unwrap();
    let mut g = f.clone();
    assert!(!relax_codegen::loops::unroll_const_loops(&relax_session::Options::default(), &mut g), "unrolled:\n{}", g.dump());
    for n in 0..6u64 {
        assert_eq!(eval(&f, &[n]), eval(&g, &[n]), "n {}", n);
    }
    // the second entry runs the body once, with c = 4
    assert_eq!(eval(&f, &[2]).0, vec![610]);
}

#[test]
fn a_lockstep_counter_an_outer_loop_carries_steps_in_every_copy() {
    let f = nested_loops(false, true, false);
    f.verify().unwrap();
    let o = relax_session::Options::default();
    let mut g = f.clone();
    assert!(relax_codegen::loops::unroll_const_loops(&o, &mut g), "not unrolled:\n{}", f.dump());
    g.verify().unwrap();
    for n in 0..6u64 {
        assert_eq!(eval(&f, &[n]), eval(&g, &[n]), "n {}", n);
    }
    relax_backend::passes::simplify(&o, &mut g, None, true, true);
    g.verify().unwrap();
    for n in 0..6u64 {
        assert_eq!(eval(&f, &[n]), eval(&g, &[n]), "n {} after simplify", n);
    }
    // j runs on across the outer iterations: 0..4, then 4..8
    assert_eq!(eval(&f, &[2]).0, vec![2812]);
}

#[test]
fn an_inner_loop_set_up_on_every_outer_iteration_unrolls() {
    for via in [false, true] {
        let f = nested_loops(false, false, via);
        f.verify().unwrap();
        let o = relax_session::Options::default();
        let mut g = f.clone();
        assert!(relax_codegen::loops::unroll_const_loops(&o, &mut g), "not unrolled (via {}):\n{}", via, f.dump());
        g.verify().unwrap();
        for n in 0..6u64 {
            assert_eq!(eval(&f, &[n]), eval(&g, &[n]), "n {} via {}", n, via);
        }
        // folded, the inner loop is gone and the outer one is left
        relax_backend::passes::simplify(&o, &mut g, None, true, true);
        g.verify().unwrap();
        assert_eq!(loops_left(&g), 1, "via {}:\n{}", via, g.dump());
        for n in 0..6u64 {
            assert_eq!(eval(&f, &[n]), eval(&g, &[n]), "n {} via {} after simplify", n, via);
        }
    }
}
