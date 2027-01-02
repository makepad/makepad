//! Loop transforms on counters (loops.rs): each body runs through the RIR evaluator before and
//! after the pass on inputs around its edges (no iteration, one, a vector's worth and more), and
//! every outcome must be the original's.
use relax_backend::rir::*;
use relax_backend::rir_eval::{eval, Arg, EvalInput};
use relax_codegen::loops;
use relax_session::Options;

const U64: IntTy = IntTy { bits: 64, signed: false };
const U8: IntTy = IntTy { bits: 8, signed: false };
const BYTE: Mem = Mem::Int(1, false);

fn fill(f: &mut Func, b: u32, insts: Vec<Inst>, term: Term) {
    let mut b = f.blocks.at_mut(b as usize);
    b.set_insts(insts, 1);
    b.term = term;
}

fn vregs<const N: usize>(f: &mut Func) -> [VReg; N] {
    std::array::from_fn(|_| f.vreg(Cls::I))
}

/// What a lagging-counter loop does besides `dst[j] = a[j + 1] + b[j]`.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Lag {
    /// nothing: the shape loop rotation leaves of a zipped slice loop
    Plain,
    /// the step written in place, `i = i + 1`
    InPlace,
    /// the advanced counter read in the body too
    ReadsNext,
    /// j read after the loop
    LiveOut,
    /// j enters one below i
    Unequal,
    /// a break between the step and the latch, i returned
    BreakReadsCounter,
    /// the same break, j returned
    BreakReadsLag,
    /// the step runs on one side of a branch only
    HalfStep,
    /// `continue`: a second latch
    TwoLatches,
    /// a second latch that lacks the copy
    OneCopy,
}
use Lag::*;

/// `(dst, a, b, n)` over bytes, the loop rotated (its test at the latch).
fn lagging(kind: Lag) -> Func {
    let mut f = Func::new(format!("lag_{kind:?}"), 0);
    let p: [VReg; 4] = vregs(&mut f);
    f.set_params(p.to_vec());
    f.set_rets([Cls::I]);
    let [dst, a, b, n] = p;
    let [i, j, t, c, c2, pa, pb, pd, x, y, z, w] = vregs(&mut f);
    for _ in 0..5 { f.block(); }
    let enter = if kind == Unequal { Inst::IBinI(IOp::Sub, U64, j, i, 1) } else { Inst::Mov(j, i) };
    fill(&mut f, 0, vec![Inst::Iconst(i, 1), enter, Inst::ICmp(Cond::Lt, false, c, i, n)], Term::Branch(c, 1, 4));
    let step = if kind == InPlace { vec![Inst::IBinI(IOp::Add, U64, i, i, 1)] } else { vec![Inst::IBinI(IOp::Add, U64, t, i, 1), Inst::Mov(i, t)] };
    let work = |src: VReg| vec![
        Inst::IBin(IOp::Add, U64, pa, a, src),
        Inst::Load(BYTE, x, pa, if src == j { 1 } else { 0 }),
        Inst::IBin(IOp::Add, U64, pb, b, j),
        Inst::Load(BYTE, y, pb, 0),
        Inst::IBin(IOp::Add, U8, z, x, y),
        Inst::IBin(IOp::Add, U64, pd, dst, j),
        Inst::Store(BYTE, pd, 0, z),
    ];
    let latch = vec![Inst::Mov(j, i), Inst::ICmp(Cond::Lt, false, c, i, n)];
    match kind {
        BreakReadsCounter | BreakReadsLag => {
            let mut head = step;
            head.extend(work(j));
            head.push(Inst::ICmpI(Cond::Eq, false, w, z, 7));
            fill(&mut f, 1, head, Term::Branch(w, 3, 2));
            fill(&mut f, 2, latch, Term::Branch(c, 1, 4));
        }
        TwoLatches | OneCopy => {
            let mut head = step;
            head.extend(work(j));
            head.push(Inst::ICmpI(Cond::Eq, false, w, z, 7));
            fill(&mut f, 1, head, Term::Branch(w, 3, 2));
            fill(&mut f, 2, latch.clone(), Term::Branch(c, 1, 4));
            let mut other = latch;
            if kind == OneCopy { other[0] = Inst::IBinI(IOp::Sub, U64, j, i, 1); }
            fill(&mut f, 3, other, Term::Branch(c, 1, 4));
        }
        HalfStep => {
            let mut head = work(j);
            head.push(Inst::ICmpI(Cond::Eq, false, w, z, 7));
            fill(&mut f, 1, head, Term::Branch(w, 2, 3));
            fill(&mut f, 3, step, Term::Jump(2));
            fill(&mut f, 2, latch, Term::Branch(c, 1, 4));
        }
        _ => {
            let mut all = step;
            all.extend(work(if matches!(kind, ReadsNext) { i } else { j }));
            all.extend(latch);
            fill(&mut f, 1, all, Term::Branch(c, 1, 4));
        }
    }
    if !matches!(kind, HalfStep | TwoLatches | OneCopy) { fill(&mut f, 3, vec![], Term::Ret1(if kind == BreakReadsLag { j } else { i })); }
    let out = if matches!(kind, LiveOut) { j } else { i };
    fill(&mut f, 4, vec![Inst::ICmpI(Cond::Eq, false, c2, out, 0), Inst::IBin(IOp::Add, U64, c2, c2, out)], Term::Ret1(c2));
    f.verify().unwrap();
    f
}

fn inputs() -> Vec<EvalInput> {
    let bytes = |n: usize, k: usize| (0..n).map(|x| (x * k + 3) as u8).collect::<Vec<u8>>();
    let mut v = Vec::new();
    for n in [0u64, 1, 2, 3, 5, 6, 16, 17, 18, 33, 34, 50, 70] {
        // apart, and the destination overlapping a source in both directions
        for (d, s) in [((0, 0), (1, 0)), ((1, 5), (1, 0)), ((1, 0), (1, 5))] {
            let buf = |x: (usize, u32)| Arg::Buf { buf: x.0, off: x.1 };
            v.push(EvalInput { args: vec![buf(d), buf(s), Arg::Buf { buf: 2, off: 0 }, Arg::I(n)], bufs: vec![bytes(80, 5), bytes(80, 7), bytes(80, 11)], ro: Vec::new() });
        }
    }
    v
}

fn same(before: &Func, after: &Func) {
    after.verify().unwrap();
    for i in inputs() {
        assert_eq!(eval(before, &i), eval(after, &i), "{} on {:?}\n{}", before.name(), i.args, after.dump());
    }
}

/// The copies of a counter left in the loops of `f`.
fn copies(f: &Func) -> usize {
    f.blocks.iter().filter(|b| b.term.succs(&f.ops).any(|s| s == 1)).flat_map(|b| b.insts.iter().rev().take(4)).filter(|i| matches!(i, Inst::Mov(..))).count()
}

#[test]
fn lagging_counters_merge_and_keep_every_result() {
    // without the vectoriser and the unroller, so that the merge is what is looked at
    let mut scalar = Options::default();
    scalar.no_vectorize = true;
    for (kind, merges) in [(Plain, true), (InPlace, true), (ReadsNext, true), (LiveOut, true), (Unequal, false), (BreakReadsCounter, false), (BreakReadsLag, true), (HalfStep, false), (TwoLatches, true), (OneCopy, false)] {
        let f = lagging(kind);
        let mut g = f.clone();
        assert_eq!(loops::vectorize_reductions(&scalar, &mut g), merges, "{kind:?}\n{}", g.dump());
        if merges && !matches!(kind, LiveOut | BreakReadsLag | TwoLatches) { assert_eq!(copies(&g), copies(&f) - 1, "{kind:?}\n{}", g.dump()); }
        same(&f, &g);
        // then unrolled, and as the pipeline runs it
        loops::unroll_loops(&scalar, &mut g);
        same(&f, &g);
        let mut h = f.clone();
        loops::vectorize_reductions(&Options::default(), &mut h);
        same(&f, &h);
        loops::unroll_loops(&Options::default(), &mut h);
        same(&f, &h);
    }
}

/// `dst[j] = a[j] + b[j]` over u32 with the counter's last value in a second register, as a zipped
/// loop's rotation leaves it: one counter, and the map is vectors.
#[test]
fn a_zipped_map_vectorises_once_its_counters_merge() {
    let mut f = Func::new("zip_u32".into(), 0);
    let p: [VReg; 4] = vregs(&mut f);
    f.set_params(p.to_vec());
    let [dst, a, b, n] = p;
    let [i, j, t, c, o, pa, pb, pd, x, y, z] = vregs(&mut f);
    for _ in 0..3 { f.block(); }
    let word = Mem::Int(4, false);
    fill(&mut f, 0, vec![Inst::Iconst(i, 0), Inst::Mov(j, i), Inst::ICmp(Cond::Lt, false, c, i, n)], Term::Branch(c, 1, 2));
    fill(&mut f, 1, vec![
        Inst::IBinI(IOp::Add, U64, t, i, 1),
        Inst::Mov(i, t),
        Inst::IBinI(IOp::Shl, U64, o, j, 2),
        Inst::IBin(IOp::Add, U64, pa, a, o),
        Inst::Load(word, x, pa, 0),
        Inst::IBin(IOp::Add, U64, pb, b, o),
        Inst::Load(word, y, pb, 0),
        Inst::IBin(IOp::Add, IntTy { bits: 32, signed: false }, z, x, y),
        Inst::IBin(IOp::Add, U64, pd, dst, o),
        Inst::Store(word, pd, 0, z),
        Inst::Mov(j, i),
        Inst::ICmp(Cond::Lt, false, c, i, n),
    ], Term::Branch(c, 1, 2));
    fill(&mut f, 2, vec![], Term::Ret0);
    f.verify().unwrap();
    let vectors = |f: &Func| f.blocks.iter().flat_map(|b| b.insts).any(|i| matches!(i, Inst::VStore(..) | Inst::VStoreX(..)));
    let mut off = Options::default();
    off.opt.push("-lagiv".into());
    let (mut one, mut two) = (f.clone(), f.clone());
    loops::vectorize_reductions(&off, &mut two);
    assert!(!vectors(&two), "{}", two.dump());
    assert!(loops::vectorize_reductions(&Options::default(), &mut one) && vectors(&one), "{}", one.dump());
    one.verify().unwrap();
    let words = |k: u32| (0..40u32).flat_map(|x| (x.wrapping_mul(k) ^ k << 20).to_le_bytes()).collect::<Vec<u8>>();
    for n in [0u64, 1, 3, 4, 15, 16, 17, 32, 33, 39] {
        for at in [[(0, 0), (1, 0), (2, 0)], [(1, 4), (1, 0), (2, 0)], [(1, 0), (1, 4), (1, 0)]] {
            let args = at.iter().map(|&(buf, off)| Arg::Buf { buf, off }).chain([Arg::I(n)]).collect();
            let input = EvalInput { args, bufs: vec![words(3), words(77), words(1021)], ro: Vec::new() };
            assert_eq!(eval(&f, &input), eval(&one, &input), "{n} {at:?}");
        }
    }
}

/// A random loop `(mem, n, f0, f1)` around a counter `i` and its copy `j`: straight blocks,
/// diamonds, breaks and `continue`s on data or on the invariant flags, the step anywhere, and
/// reads of i, j and the advanced value t everywhere, behind the loop too.
fn random_loop(seed: u64) -> Func {
    let mut s = seed.wrapping_mul(0x2545_f491_4f6c_dd1d) | 1;
    let mut below = move |n: u64| {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        (s >> 20) % n
    };
    let mut f = Func::new(format!("random_{seed}"), 0);
    let p: [VReg; 4] = vregs(&mut f);
    f.set_params(p.to_vec());
    f.set_rets([Cls::I]);
    let [mem, n, f0, f1] = p;
    let [i, j, t, c, d, q, x, at, a0, a1, a2] = vregs(&mut f);
    let accs = [a0, a1, a2];
    // 0 entry, 1..=segments the body, then its arms, latches and exits
    let segments = 1 + below(4) as u32;
    for _ in 0..=segments { f.block(); }
    let ops = |below: &mut dyn FnMut(u64) -> u64, out: &mut Vec<Inst>| for _ in 0..below(4) {
        let from = [i, j, j, t, a0, a1, a2, n][below(8) as usize];
        let to = accs[below(3) as usize];
        match below(4) {
            0 => out.push(Inst::IBinI(IOp::Mul, U64, to, from, 3 + below(9) as i64)),
            1 => out.push(Inst::IBin(IOp::Xor, U64, to, to, from)),
            2 => out.push(Inst::IBin(IOp::Add, U64, to, to, from)),
            _ => {
                out.extend([Inst::IBinI(IOp::And, U64, x, from, 63), Inst::IBin(IOp::Add, U64, at, mem, x)]);
                out.push(if below(2) == 0 { Inst::Load(BYTE, to, at, 0) } else { Inst::Store(BYTE, at, 0, to) });
            }
        }
    };
    let by = 1 + below(3) as i64;
    let step = if below(3) == 0 { vec![Inst::IBinI(IOp::Add, U64, i, i, by)] } else { vec![Inst::IBinI(IOp::Add, U64, t, if below(4) == 0 { j } else { i }, by), Inst::Mov(i, t)] };
    let lags = below(8) != 0;
    let exit = |below: &mut dyn FnMut(u64) -> u64, f: &mut Func| {
        let b = f.block();
        let mut out = Vec::new();
        for v in [i, j, t] { if below(4) == 0 { out.push(Inst::IBin(IOp::Add, U64, a0, a0, v)); } }
        out.extend([Inst::IBinI(IOp::Mul, U64, a0, a0, 31), Inst::IBin(IOp::Xor, U64, a0, a0, a1), Inst::IBin(IOp::Add, U64, a0, a0, a2)]);
        fill(f, b, out, Term::Ret1(a0));
        b
    };
    let out = exit(&mut below, &mut f);
    let latch = |lags: bool, f: &mut Func| {
        let b = f.block();
        let copy = if lags { Inst::Mov(j, i) } else { Inst::IBinI(IOp::Sub, U64, j, i, 1) };
        fill(f, b, vec![copy, Inst::ICmp(Cond::Lt, false, c, i, n), Inst::ICmpI(Cond::Lt, false, d, q, 40), Inst::IBin(IOp::And, U64, c, c, d)], Term::Branch(c, 1, out));
        b
    };
    let last = latch(lags, &mut f);
    let enter = if below(8) == 0 { Inst::IBinI(IOp::Sub, U64, j, i, 1) } else { Inst::Mov(j, i) };
    let zero = |v| Inst::Iconst(v, 0);
    fill(&mut f, 0, vec![Inst::Iconst(i, 1), enter, zero(t), zero(q), zero(a0), zero(a1), zero(a2), Inst::ICmp(Cond::Lt, false, c, i, n)], Term::Branch(c, 1, out));
    let stepped = 1 + below(segments as u64) as u32;
    let in_arm = below(10) == 0;
    for b in 1..=segments {
        let next = if b == segments { last } else { b + 1 };
        let mut body = if b == 1 { vec![Inst::IBinI(IOp::Add, U64, q, q, 1)] } else { Vec::new() };
        ops(&mut below, &mut body);
        if b == stepped && !in_arm { body.extend(step.clone()); }
        ops(&mut below, &mut body);
        let on = match below(4) {
            0 => f0,
            1 => f1,
            _ => {
                body.push(Inst::IBinI(IOp::And, U64, d, accs[below(3) as usize], 1 + below(7) as i64));
                d
            }
        };
        let arm = b == stepped && in_arm;
        let to = match if arm { 0 } else { below(5) } {
            0 | 1 => {
                let arms = [f.block(), f.block()];
                for (k, &a) in arms.iter().enumerate() {
                    let mut side = Vec::new();
                    ops(&mut below, &mut side);
                    if arm && k == 0 { side.extend(step.clone()); }
                    fill(&mut f, a, side, Term::Jump(next));
                }
                Term::Branch(on, arms[0], arms[1])
            }
            2 => Term::Branch(on, exit(&mut below, &mut f), next),
            3 => Term::Branch(on, latch(lags, &mut f), next),
            _ => Term::Jump(next),
        };
        fill(&mut f, b, body, to);
    }
    f.verify().unwrap();
    f
}

/// Random loops through unswitching, the counter merge, the vectorisers and the unroller: every
/// result and byte of memory the original's. `FUZZ_N=<count>` runs more of them.
#[test]
fn random_loops_keep_every_result() {
    let count: u64 = std::env::var("FUZZ_N").ok().and_then(|v| v.parse().ok()).unwrap_or(150);
    let mut scalar = Options::default();
    scalar.no_vectorize = true;
    let (mut merged, mut unswitched) = (0, 0);
    for seed in 1..=count {
        let f = random_loop(seed);
        let inputs: Vec<EvalInput> = [(0, 0, 0), (2, 1, 0), (3, 0, 1), (9, 1, 1), (24, 0, 0)].map(|(n, f0, f1)| EvalInput {
            args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::I(n), Arg::I(f0), Arg::I(f1)],
            bufs: vec![(0..72u8).map(|x| x.wrapping_mul(37) ^ seed as u8).collect()],
            ro: Vec::new(),
        }).into();
        let want: Vec<_> = inputs.iter().map(|i| eval(&f, i)).collect();
        let check = |g: &Func, what: &str| {
            g.verify().unwrap();
            for (i, w) in inputs.iter().zip(&want) { assert_eq!(*w, eval(g, i), "seed {seed}, {what}, {:?}\n{}\n{}", i.args, f.dump(), g.dump()); }
        };
        let mut g = f.clone();
        merged += loops::vectorize_reductions(&scalar, &mut g) as u64;
        check(&g, "merged");
        let mut g = f.clone();
        unswitched += relax_codegen::version::unswitch_loops(&scalar, &mut g) as u64;
        check(&g, "unswitched");
        for o in [&scalar, &Options::default()] {
            loops::vectorize_reductions(o, &mut g);
            check(&g, "unswitched, merged");
            loops::unroll_loops(o, &mut g);
            check(&g, "unrolled");
        }
    }
    assert!(merged > count / 8 && unswitched > count / 8, "of {count}: {merged} merged, {unswitched} unswitched");
}
