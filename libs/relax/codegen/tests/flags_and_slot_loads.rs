//! Branches the constants set on the way decide (`fold_known_branches`: drop flags across calls),
//! and loads of a call's result buffer read after the calls behind it (`sink_loads_to_successor`'s
//! slot loads). Shapes for and against, then random bodies, against the RIR evaluator. The
//! evaluator always takes an Invoke's normal edge: `unwinding` makes the pads reachable.
use relax_backend::passes::dce;
use relax_backend::regalloc::reachable;
use relax_backend::rir::*;
use relax_backend::rir_eval::{eval_in, Arg, Env, EvalInput, EvalOutcome};
use relax_codegen::opt::{fold_known_branches, sink_loads_to_successor, split_word_pairs};

const U64: IntTy = IntTy { bits: 64, signed: false };
const I64: Mem = Mem::Int(8, false);

fn ints<const N: usize>(f: &mut Func) -> [VReg; N] {
    std::array::from_fn(|_| f.vreg(Cls::I))
}

fn fill(f: &mut Func, b: u32, insts: Vec<Inst>, term: Term) {
    let mut b = f.blocks.at_mut(b as usize);
    b.set_insts(insts, 0);
    b.term = term;
}

/// `Fn(1)(p, v)`: a result of three words made from v in the buffer p. `Fn(2)(v) -> v * 7 + 1`.
fn run(f: &Func, input: &EvalInput) -> EvalOutcome {
    let mut make = Func::new("make".into(), 0);
    let [p, v, a, b] = ints(&mut make);
    make.set_params([p, v]);
    make.block();
    fill(&mut make, 0, vec![Inst::IBinI(IOp::Add, U64, a, v, 5), Inst::IBinI(IOp::Mul, U64, b, v, 3), Inst::Store(I64, p, 0, v), Inst::Store(I64, p, 8, a), Inst::Store(I64, p, 16, b)], Term::Ret0);
    let mut mix = Func::new("mix".into(), 0);
    let [v, a, b] = ints(&mut mix);
    mix.set_params([v]);
    mix.set_rets([Cls::I]);
    mix.block();
    fill(&mut mix, 0, vec![Inst::IBinI(IOp::Mul, U64, a, v, 7), Inst::IBinI(IOp::Add, U64, b, a, 1)], Term::Ret1(b));
    eval_in(&Env { funcs: &[(1, &make), (2, &mix)], max_steps: 20_000 }, f, input)
}

/// `f` with every Invoke a branch on `unwind` (a register the body does not name) and every Resume
/// a return: the cleanup pads run.
fn unwinding(f: &Func, unwind: VReg) -> Func {
    let mut g = f.clone();
    let n = g.rets().len();
    let zero = g.vreg(Cls::I);
    for bi in 0..g.blocks.len() {
        let mut b = g.blocks.at_mut(bi);
        match b.term {
            Term::Invoke(ok, pad) => b.term = Term::Branch(unwind, pad, ok),
            Term::Resume => {
                b.push(Inst::Iconst(zero, 99), 0);
                b.term = g.ops.ret(vec![zero; n]);
            }
            _ => {}
        }
    }
    g
}

fn same(f: &Func, g: &Func, unwind: Option<VReg>, inputs: &[EvalInput], what: &str) {
    g.verify().unwrap_or_else(|e| panic!("{what}: {e:?}\n{}", g.dump()));
    let (f, g) = match unwind { Some(u) => (unwinding(f, u), unwinding(g, u)), None => (f.clone(), g.clone()) };
    for i in inputs {
        let want = run(&f, i);
        assert!(matches!(want, EvalOutcome::Return(..)), "{what}: {want:?}\n{}", f.dump());
        assert_eq!(want, run(&g, i), "{what} on {:?}\n{}\n{}", i.args, f.dump(), g.dump());
    }
}

fn count(f: &Func, what: impl Fn(BlockRef<'_>) -> usize) -> usize {
    f.blocks.iter().zip(reachable(f)).filter(|x| x.1).map(|x| what(x.0)).sum()
}
fn branches(f: &Func) -> usize { count(f, |b| usize::from(matches!(b.term, Term::Branch(..)))) }

fn args(n: usize) -> Vec<EvalInput> {
    (0..1u64 << n).map(|m| EvalInput {
        args: std::iter::once(Arg::Buf { buf: 0, off: 0 }).chain((0..n).map(|k| Arg::I((m >> k & 1) * (k as u64 + 1)))).collect(), bufs: vec![vec![0; 128]], ro: vec![],
    }).collect()
}

/// `match t { Leaf => .., Node(..) => { moved = true; call; call } }; if !moved { drop(t) }; if
/// moved { .. }`. `again`: the moved arm clears the flag on one way.
fn drop_flag(again: bool) -> (Func, VReg) {
    let mut f = Func::new("drop_flag".into(), 0);
    let [out, x, y, unwind, flag, c, r, s, k, z] = ints(&mut f);
    f.set_params([out, x, y, unwind]);
    f.set_rets([Cls::I]);
    for _ in 0..11 { f.block(); }
    fill(&mut f, 0, vec![Inst::Iconst(flag, 0), Inst::Mov(s, y), Inst::ICmpI(Cond::Eq, false, c, x, 0)], Term::Branch(c, 7, 1));
    let call = f.ops.call(Callee::Fn(2), [x], [r]);
    fill(&mut f, 1, vec![Inst::Iconst(flag, 1), call], Term::Invoke(2, 10));
    fill(&mut f, 2, if again { vec![Inst::ICmpI(Cond::Eq, false, k, y, 0)] } else { vec![] }, if again { Term::Branch(k, 9, 3) } else { Term::Jump(3) });
    let call1 = f.ops.call(Callee::Fn(2), [r], [s]);
    fill(&mut f, 3, vec![Inst::Store(I64, out, 0, r), call1], Term::Invoke(4, 10));
    fill(&mut f, 4, vec![Inst::Store(I64, out, 8, s)], Term::Branch(flag, 6, 5));
    fill(&mut f, 5, vec![Inst::Store(I64, out, 16, x)], Term::Jump(6));
    fill(&mut f, 6, vec![], Term::Ret1(s));
    // the leaf: `x` is 0 here
    fill(&mut f, 7, vec![Inst::Store(I64, out, 24, y), Inst::ICmpI(Cond::Ne, false, c, x, 0)], Term::Branch(c, 8, 6));
    fill(&mut f, 8, vec![Inst::Store(I64, out, 32, y)], Term::Jump(6));
    fill(&mut f, 9, vec![Inst::Iconst(flag, 0)], Term::Jump(3));
    // the pad: reached with the flag set before either call
    fill(&mut f, 10, vec![Inst::Iconst(z, 7), Inst::Store(I64, out, 40, z), Inst::Store(I64, out, 48, flag)], Term::Resume);
    f.verify().unwrap();
    (f, unwind)
}

#[test]
fn a_drop_flag_set_before_the_calls_is_decided_after_them() {
    for again in [false, true] {
        let (f, unwind) = drop_flag(again);
        let mut g = f.clone();
        assert!(fold_known_branches(&mut g));
        same(&f, &g, Some(unwind), &args(3), "drop flag");
        // the leaf's own test always goes; the flag's stays where a way clears it
        assert_eq!(branches(&g), 1 + 2 * usize::from(again), "{}", g.dump());
        assert!(!fold_known_branches(&mut g));
    }
}

/// The late pass folds a flag's test too, and the value stored for the drop arm alone goes.
#[test]
fn a_test_decided_late_takes_its_stores_along() {
    let mut f = Func::new("late".into(), 0);
    let [p, flag, addr, got] = ints(&mut f);
    f.set_params([p]);
    f.set_rets([Cls::I]);
    let slot = f.slot(8, 8);
    for _ in 0..4 { f.block(); }
    fill(&mut f, 0, vec![Inst::Iconst(flag, 0), Inst::ICmpI(Cond::Ne, false, got, p, 0)], Term::Branch(got, 1, 3));
    let call = f.ops.call(Callee::Fn(2), [p], [got]);
    fill(&mut f, 1, vec![Inst::Iconst(flag, 1), Inst::SlotAddr(addr, slot), Inst::Store(I64, addr, 0, p), call], Term::Branch(flag, 3, 2));
    fill(&mut f, 2, vec![Inst::SlotAddr(addr, slot), Inst::Load(I64, got, addr, 0)], Term::Ret1(got));
    fill(&mut f, 3, vec![Inst::Mov(got, p)], Term::Ret1(got));
    f.verify().unwrap();
    let mut g = f.clone();
    assert!(sink_loads_to_successor(&mut g));
    assert_eq!((branches(&f), branches(&g)), (2, 1), "{}", g.dump());
    assert_eq!(count(&g, |b| b.insts.iter().filter(|i| matches!(i, Inst::Store(..))).count()), 0, "{}", g.dump());
    let inputs: Vec<_> = [0, 5].map(|x| EvalInput { args: vec![Arg::I(x)], bufs: vec![], ro: vec![] }).into();
    same(&f, &g, None, &inputs, "late");
}

#[test]
fn a_flag_a_loop_changes_keeps_its_test() {
    // flag = 0; loop { if flag { out[0] = i }; flag = 1; i += 1; while i < 3 }
    for changes in [false, true] {
        let mut f = Func::new("loop".into(), 0);
        let [out, n, flag, i, c] = ints(&mut f);
        f.set_params([out, n]);
    f.set_rets([Cls::I]);
        for _ in 0..5 { f.block(); }
        fill(&mut f, 0, vec![Inst::Iconst(flag, 0), Inst::Iconst(i, 0)], Term::Jump(1));
        fill(&mut f, 1, vec![], Term::Branch(flag, 2, 3));
        fill(&mut f, 2, vec![Inst::Store(I64, out, 0, i)], Term::Jump(3));
        fill(&mut f, 3, vec![Inst::Iconst(flag, changes as i64), Inst::IBinI(IOp::Add, U64, i, i, 1), Inst::ICmpI(Cond::Lt, false, c, i, 3)], Term::Branch(c, 1, 4));
        fill(&mut f, 4, vec![], Term::Ret1(i));
        f.verify().unwrap();
        let mut g = f.clone();
        assert_eq!(fold_known_branches(&mut g), !changes, "{}", g.dump());
        same(&f, &g, None, &args(1), "loop flag");
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kept { No, Written, Escaped, Loop, Twice, NoCall }

/// `t = make(x); p = mix(x); *out = t` with the result read before `mix`, whose pad reads it too.
fn boxed(kept: Kept) -> (Func, VReg) {
    let mut f = Func::new("boxed".into(), 0);
    let [out, x, unwind, buf, a, b, c, p, q, i, more, back] = ints(&mut f);
    f.set_params([out, x, unwind]);
    f.set_rets([Cls::I]);
    let slot = f.slot(24, 8);
    f.slots[slot as usize].set_ret(true);
    for _ in 0..5 { f.block(); }
    let mut start = vec![Inst::Iconst(i, 0), Inst::Iconst(back, 0), Inst::SlotAddr(buf, slot)];
    if kept == Kept::Escaped { start.push(Inst::Store(I64, out, 64, buf)); }
    start.push(f.ops.call_with(Callee::Fn(1), CALL_SRET, &[buf, x], &[]));
    fill(&mut f, 0, start, Term::Jump(1));
    let mut read = vec![Inst::Load(I64, a, buf, 0), Inst::Load(I64, b, buf, 8), Inst::Load(I64, c, buf, 16)];
    match kept {
        Kept::Written => read.push(Inst::Store(I64, buf, 8, x)),
        Kept::Escaped => read.extend([Inst::Load(I64, back, out, 64), Inst::Store(I64, back, 0, x), Inst::Store(I64, out, 64, x)]),
        _ => {}
    }
    if kept == Kept::NoCall { read.push(Inst::Mov(p, x)); } else { read.push(f.ops.call(Callee::Fn(2), [x], [p])); }
    fill(&mut f, 1, read, if kept == Kept::NoCall { Term::Jump(2) } else { Term::Invoke(2, 3) });
    let put = vec![Inst::Store(I64, out, 0, a), Inst::Store(I64, out, 8, b), Inst::Store(I64, out, 16, c), Inst::IBinI(IOp::Add, U64, i, i, 1), Inst::ICmpI(Cond::Lt, false, more, i, 3)];
    fill(&mut f, 2, put, match kept { Kept::Loop => Term::Branch(more, 2, 4), _ => Term::Jump(4) });
    fill(&mut f, 3, vec![Inst::Store(I64, out, 24, a), Inst::Store(I64, out, 32, c)], Term::Resume);
    let end = if kept == Kept::Twice { vec![Inst::IBin(IOp::Add, U64, q, p, a)] } else { vec![Inst::Mov(q, p)] };
    fill(&mut f, 4, end, Term::Ret1(q));
    f.verify().unwrap();
    (f, unwind)
}

#[test]
fn a_result_is_read_out_of_its_buffer_after_the_next_call() {
    let loads = |f: &Func, b: usize| f.blocks.insts(b).iter().filter(|i| matches!(i, Inst::Load(..))).count();
    for (kept, stay) in [(Kept::No, 0), (Kept::Written, 3), (Kept::Escaped, 4), (Kept::Loop, 3), (Kept::Twice, 1), (Kept::NoCall, 3)] {
        let (f, unwind) = boxed(kept);
        let mut g = f.clone();
        assert_eq!(sink_loads_to_successor(&mut g), stay < 3, "{kept:?}\n{}", g.dump());
        assert_eq!(loads(&g, 1), stay, "{kept:?}\n{}", g.dump());
        if kept == Kept::No {
            assert_eq!((loads(&g, 2), loads(&g, 3)), (3, 2), "{}", g.dump());
            // together, in front of the first store
            assert!(matches!(g.blocks.insts(2)[..3], [Inst::Load(..), Inst::Load(..), Inst::Load(..)]));
        }
        same(&f, &g, Some(unwind), &args(2), &format!("{kept:?}"));
    }
}

#[test]
fn a_load_passes_the_calls_of_its_own_block() {
    for write in [false, true] {
        let mut f = Func::new("own".into(), 0);
        let [out, x, buf, a, p] = ints(&mut f);
        f.set_params([out, x]);
    f.set_rets([Cls::I]);
        let slot = f.slot(8, 8);
        f.block();
        let mut body = vec![Inst::SlotAddr(buf, slot), Inst::Store(I64, buf, 0, x), Inst::Load(I64, a, buf, 0), f.ops.call(Callee::Fn(2), [x], [p])];
        if write { body.push(Inst::Store(I64, buf, 0, p)); }
        body.push(Inst::Store(I64, out, 0, a));
        fill(&mut f, 0, body, Term::Ret1(p));
        let mut g = f.clone();
        assert_eq!(sink_loads_to_successor(&mut g), !write);
        same(&f, &g, None, &args(1), "own block");
    }
}

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 33) % n
    }
    fn pick(&mut self, n: u64) -> usize { self.below(n) as usize }
}

/// Blocks of flag writes, slot stores and loads, result calls and arithmetic; forward edges at
/// random, and back edges a counter bounds.
fn random_body(seed: u64) -> (Func, VReg) {
    let mut r = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let mut f = Func::new(format!("random_{seed}"), 0);
    let [out, x, y, unwind, left, sum] = ints(&mut f);
    let flags: [VReg; 3] = ints(&mut f);
    let bufs: [VReg; 2] = ints(&mut f);
    f.set_params([out, x, y, unwind]);
    f.set_rets([Cls::I]);
    let n = 5 + r.pick(8) as u32;
    for _ in 0..n + 2 { f.block(); }
    let mut start = vec![Inst::Iconst(left, 6), Inst::Mov(sum, x)];
    start.extend(flags.iter().map(|&v| Inst::Iconst(v, r.pick(2) as i64)));
    for b in bufs {
        let s = f.slot(24, 8);
        start.extend([Inst::SlotAddr(b, s), f.ops.call_with(Callee::Fn(1), CALL_SRET, &[b, y], &[])]);
    }
    // values loaded in blocks every later one passes
    let mut spine: Vec<VReg> = Vec::new();
    fill(&mut f, 0, start, Term::Jump(1));
    for b in 1..n {
        let mut insts = Vec::new();
        for _ in 0..r.pick(6) {
            let (v, buf, at) = (f.vreg(Cls::I), bufs[r.pick(2)], 8 * r.pick(3) as i32);
            match r.pick(9) {
                0 | 1 => insts.push(Inst::Iconst(flags[r.pick(3)], r.pick(3) as i64)),
                2 => insts.push(Inst::Mov(flags[r.pick(3)], flags[r.pick(3)])),
                3 if r.pick(3) == 0 => insts.push(Inst::Store(I64, buf, at, sum)),
                4 => insts.push(f.ops.call_with(Callee::Fn(1), CALL_SRET, &[buf, sum], &[])),
                5 => insts.extend([f.ops.call(Callee::Fn(2), [sum], [v]), Inst::Mov(sum, v)]),
                _ => {
                    insts.push(Inst::Load(I64, v, buf, at));
                    if b == 1 || r.pick(2) == 0 { insts.push(f.ops.call(Callee::Fn(2), [sum], [sum])); }
                    if b == 1 { spine.push(v); } else { insts.push(Inst::IBin(IOp::Xor, U64, sum, sum, v)); }
                }
            }
        }
        if b > 1 && !spine.is_empty() && r.pick(3) == 0 { insts.push(Inst::IBin(IOp::Add, U64, sum, sum, spine[r.pick(spine.len() as u64)])); }
        let on = |r: &mut Rng| b + 1 + r.pick((n - b) as u64) as u32;
        let term = match r.pick(8) {
            0 => Term::Jump(on(&mut r)),
            1 => {
                let c = f.vreg(Cls::I);
                insts.extend([Inst::IBinI(IOp::Sub, U64, left, left, 1), Inst::ICmpI(Cond::Ne, false, c, left, 0), Inst::ICmpI(Cond::Gt, true, c, left, 0)]);
                Term::Branch(c, 1 + r.pick(b as u64) as u32, on(&mut r))
            }
            2 => {
                insts.push(f.ops.call(Callee::Fn(2), [sum], [sum]));
                Term::Invoke(on(&mut r), n + 1)
            }
            3 => {
                let c = f.vreg(Cls::I);
                insts.push(Inst::ICmpI([Cond::Eq, Cond::Ne][r.pick(2)], false, c, [x, y, flags[0]][r.pick(3)], r.pick(2) as i64));
                Term::Branch(c, on(&mut r), on(&mut r))
            }
            _ => Term::Branch(flags[r.pick(3)], on(&mut r), on(&mut r)),
        };
        fill(&mut f, b, insts, term);
    }
    fill(&mut f, n, vec![Inst::Store(I64, out, 0, sum)], Term::Ret1(sum));
    let mut pad: Vec<Inst> = flags.iter().enumerate().map(|(k, &v)| Inst::Store(I64, out, 16 + 8 * k as i32, v)).collect();
    if let Some(&v) = spine.first() { pad.push(Inst::Store(I64, out, 8, v)); }
    fill(&mut f, n + 1, pad, Term::Resume);
    f.verify().unwrap();
    (f, unwind)
}

/// `FUZZ_N=<count>` and `FUZZ_SEED=<first>` run more of them.
#[test]
fn random_flags_and_buffers_keep_every_result() {
    let env = |k: &str, or: u64| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(or);
    let (n, first) = (env("FUZZ_N", 1500), env("FUZZ_SEED", 1));
    let (mut folded, mut sunk) = (0, 0);
    for seed in first..first + n {
        let (f, unwind) = random_body(seed);
        let inputs = args(3);
        let (mut g, mut h) = (f.clone(), f.clone());
        if fold_known_branches(&mut g) {
            folded += 1;
            same(&f, &g, Some(unwind), &inputs, &format!("seed {seed} flags"));
        }
        for (g, what) in [(&mut h, "loads"), (&mut g, "both")] {
            if sink_loads_to_successor(g) {
                sunk += 1;
                same(&f, g, Some(unwind), &inputs, &format!("seed {seed} {what}"));
            }
        }
    }
    assert!(n < 1500 || folded > n / 10 && sunk > n / 10, "{folded} folded, {sunk} sunk of {n}");
}

/// Words put together from halves of random kinds and taken apart again, some of them also stored
/// whole: every bit, NaN payloads and all.
#[test]
fn halves_of_a_word_keep_every_bit() {
    const U32: IntTy = IntTy { bits: 32, signed: false };
    let (mut split, mut packed) = (0, 0);
    for seed in 1..=2000u64 {
        let mut r = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let mut f = Func::new(format!("pairs_{seed}"), 0);
        let [out, a, b, flag] = ints(&mut f);
        f.set_params([out, a, b, flag]);
        for _ in 0..4 { f.block(); }
        let mut head = Vec::new();
        let mut halves = Vec::new();
        for (k, src) in [a, b, a, b].into_iter().enumerate() {
            let [x, y, z] = ints(&mut f);
            let w = f.vreg(Cls::F32);
            head.push(Inst::IBinI(IOp::Add, U64, x, src, k as i64));
            match r.pick(4) {
                0 => { head.extend([Inst::Conv(Conv::BitsToF(false), w, x), Inst::Conv(Conv::FToBits(false), y, w), Inst::Conv(Conv::IntToInt(U32), z, y)]); }
                1 => head.push(Inst::Conv(Conv::IntToInt(U32), z, x)),
                2 => head.push(Inst::Load(Mem::Int(4, false), z, out, 4 * k as i32)),
                // (the whole register: its high half is not known)
                _ => head.push(Inst::Mov(z, x)),
            }
            halves.push(z);
        }
        let mut words = Vec::new();
        for _ in 0..1 + r.pick(3) {
            let [s, w, m] = ints(&mut f);
            let (lo, hi) = (halves[r.pick(4)], halves[r.pick(4)]);
            head.push(Inst::IBinI(IOp::Shl, U64, s, hi, 32));
            head.push(if r.pick(2) == 0 { Inst::IBin(IOp::Or, U64, w, lo, s) } else { Inst::IBin(IOp::Or, U64, w, s, lo) });
            words.push(w);
            if r.pick(4) == 0 { head.push(Inst::Mov(m, w)); words.push(m); }
        }
        fill(&mut f, 0, head, Term::Branch(flag, 1, 2));
        let mut at = 32;
        for block in [1, 2, 3] {
            let mut insts = Vec::new();
            for _ in 0..1 + r.pick(4) {
                let w = words[r.pick(words.len() as u64)];
                let [x, t] = ints(&mut f);
                let v = f.vreg(Cls::F32);
                match r.pick(7) {
                    0 | 1 => insts.extend([Inst::Conv(Conv::BitsToF(false), v, w), Inst::Store(Mem::F32, out, at, v)]),
                    2 | 3 => insts.extend([Inst::IBinI(IOp::Shr, U64, x, w, 32), Inst::Conv(Conv::BitsToF(false), v, x), Inst::Store(Mem::F32, out, at, v)]),
                    4 => insts.extend([Inst::Conv(Conv::IntToInt(U32), x, w), Inst::Conv(Conv::BitsToF(false), v, x), Inst::Store(Mem::F32, out, at, v), Inst::Store(I64, out, at + 8, x)]),
                    5 => insts.extend([Inst::IBinI(IOp::Shr, U64, x, w, 32), Inst::IBinI(IOp::Add, U64, t, x, 1), Inst::Store(I64, out, at, t)]),
                    _ if r.pick(3) == 0 => insts.push(Inst::Store(I64, out, at, w)),
                    _ => {}
                }
                at += 16;
            }
            fill(&mut f, block, insts, if block == 3 { Term::Ret0 } else { Term::Jump(3) });
        }
        // (a dead reader would keep a word whole)
        dce(&mut f);
        f.verify().unwrap();
        let ors = |f: &Func| count(f, |b| b.insts.iter().filter(|i| matches!(i, Inst::IBin(IOp::Or, ..))).count());
        let mut g = f.clone();
        packed += ors(&f);
        if !split_word_pairs(&mut g) { assert_eq!(f.dump(), g.dump()); continue; }
        split += ors(&f) - ors(&g);
        let inputs: Vec<_> = [0x7fa0_1234_ffc0_4321u64, 0x3f80_0000_8000_0000, u64::MAX - 1, 0x1_7f80_0001].iter().flat_map(|&x| [0, 1].map(|flag| EvalInput {
            args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::I(x), Arg::I(x.rotate_left(19)), Arg::I(flag)], bufs: vec![(0..400u32).map(|k| (k * 37 + 200) as u8).collect()], ro: vec![],
        })).collect();
        same(&f, &g, None, &inputs, &format!("seed {seed} pairs"));
        assert!(!split_word_pairs(&mut g), "{}", g.dump());
    }
    assert!(split > packed / 10, "{split} of {packed}");
}
