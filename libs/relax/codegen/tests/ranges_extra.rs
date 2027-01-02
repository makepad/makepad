//! Value ranges (ranges.rs): orders chained through several values, counting-down loops, orders
//! kept around a loop, selects, and masks and extensions a range makes needless. Every body runs
//! through the RIR evaluator before and after the pass; every outcome must be the original's.
use relax_backend::rir::*;
use relax_backend::rir_eval::{eval, Arg, EvalInput, EvalOutcome};
use relax_codegen::ranges::fold_ranges;
use relax_session::Options;

const WORD: Mem = Mem::Int(8, false);

fn block(f: &mut Func, insts: Vec<Inst>, term: Term) -> u32 {
    let b = f.block();
    fill(f, b, insts, term);
    b
}

fn fill(f: &mut Func, b: u32, insts: Vec<Inst>, term: Term) {
    let mut b = f.blocks.at_mut(b as usize);
    b.set_insts(insts, 0);
    b.term = term;
}

fn vregs<const N: usize>(f: &mut Func) -> [VReg; N] {
    std::array::from_fn(|_| f.vreg(Cls::I))
}

fn ints(args: &[u64]) -> EvalInput {
    EvalInput { args: args.iter().map(|&x| Arg::I(x)).collect(), ..EvalInput::default() }
}

/// The function after the pass, every input's outcome compared.
fn folded(f: &Func, inputs: &[EvalInput]) -> Func {
    f.verify().unwrap();
    let mut g = f.clone();
    fold_ranges(&Options::default(), &mut g);
    g.verify().unwrap();
    for i in inputs {
        assert_eq!(eval(f, i), eval(&g, i), "{} on {:?}\n{}\n{}", f.name(), i.args, f.dump(), g.dump());
    }
    g
}

/// Bounds checks left: compares deciding a branch to block `cold`.
fn checks(f: &Func, cold: u32) -> usize {
    f.blocks.iter().filter(|b| matches!(b.term, Term::Branch(c, t, e) if (t == cold || e == cold)
        && b.insts.iter().any(|i| matches!(i, Inst::ICmp(_, _, d, ..) | Inst::ICmpI(_, _, d, ..) if *d == c)))).count()
}

/// `for i in 0..len / 2 { swap(s[i], s[len - 1 - i]) }`, both indices checked. `half` is the
/// number of steps, `less` what is taken off the length for the mirrored index.
fn reverse(name: &str, steps: Inst, less: i64) -> Func {
    let mut f = Func::new(name.into(), 0);
    let [s, len, half, last, i, j, c, x, y] = vregs(&mut f);
    f.set_params([s, len]);
    f.set_rets([Cls::I]);
    block(&mut f, vec![Inst::ICmpI(Cond::Lt, false, c, len, 2)], Term::Branch(c, 6, 1));
    let steps = match steps {
        Inst::IBinI(op, it, _, _, k) => Inst::IBinI(op, it, half, len, k),
        _ => Inst::Mov(half, len),
    };
    block(&mut f, vec![steps, Inst::IBinI(IOp::Sub, U64, last, len, less), Inst::Iconst(i, 0)], Term::Jump(2));
    block(&mut f, vec![Inst::ICmp(Cond::Lt, false, c, i, half)], Term::Branch(c, 3, 6));
    block(&mut f, vec![Inst::IBin(IOp::Sub, U64, j, last, i), Inst::ICmp(Cond::Ge, false, c, i, len)], Term::Branch(c, 7, 4));
    block(&mut f, vec![Inst::ICmp(Cond::Ge, false, c, j, len)], Term::Branch(c, 7, 5));
    block(&mut f, vec![
        Inst::LoadX(WORD, x, s, i, 3, 0),
        Inst::LoadX(WORD, y, s, j, 3, 0),
        Inst::StoreX(WORD, s, i, 3, 0, y),
        Inst::StoreX(WORD, s, j, 3, 0, x),
        Inst::IBinI(IOp::Add, U64, i, i, 1),
    ], Term::Jump(2));
    block(&mut f, vec![Inst::Iconst(x, 0)], Term::Ret1(x));
    block(&mut f, vec![Inst::Iconst(x, 1)], Term::Ret1(x));
    f
}

fn slices() -> Vec<EvalInput> {
    (0..10u64).map(|n| EvalInput {
        args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::I(n)],
        bufs: vec![(0..n + 1).flat_map(|k| (k * 3 + 1).to_le_bytes()).collect()],
        ro: Vec::new(),
    }).collect()
}

#[test]
fn a_mirrored_index_needs_no_check() {
    let any = VReg(0);
    // half the length by shift or division: neither check is needed
    for op in [Inst::IBinI(IOp::Shr, U64, any, any, 1), Inst::IBinI(IOp::Div, U64, any, any, 2)] {
        assert_eq!(checks(&folded(&reverse("half", op, 1), &slices()), 7), 0);
    }
    // the whole length: i <= last still holds
    assert_eq!(checks(&folded(&reverse("whole", Inst::Mov(any, any), 1), &slices()), 7), 0);
    // `len - i` is the length itself at i = 0, `len - 2 - i` wraps at the last i: both checks stay
    for less in [0, 2] {
        assert_eq!(checks(&folded(&reverse("off by one", Inst::Mov(any, any), less), &slices()), 7), 1);
    }
}

/// `i = n; while i > 0 { i -= 1; use(s[i]) }` with the check against `len`.
fn down(name: &str, step: i64, checked_entry: bool, tested_after: bool) -> Func {
    let mut f = Func::new(name.into(), 0);
    let [s, n, len, i, t, c, x, sum] = vregs(&mut f);
    f.set_params([s, n, len]);
    f.set_rets([Cls::I]);
    let entry = vec![Inst::Iconst(sum, 0), Inst::Mov(i, n), Inst::ICmp(Cond::Le, false, c, n, len)];
    block(&mut f, entry, if checked_entry { Term::Branch(c, 1, 5) } else { Term::Jump(1) });
    block(&mut f, vec![Inst::ICmpI(Cond::Ne, false, c, i, 0)], Term::Branch(c, 2, 4));
    block(&mut f, vec![Inst::IBinI(IOp::Sub, U64, t, i, step), Inst::Mov(i, t), Inst::ICmp(Cond::Lt, false, c, i, len)], Term::Branch(c, 3, 5));
    let mut body = vec![Inst::LoadX(WORD, x, s, i, 3, 0), Inst::IBinI(IOp::Mul, U64, sum, sum, 3), Inst::IBin(IOp::Add, U64, sum, sum, x)];
    let latch = if tested_after {
        body.push(Inst::ICmpI(Cond::Ne, false, c, i, 0));
        Term::Branch(c, 2, 4)
    } else {
        Term::Jump(1)
    };
    block(&mut f, body, latch);
    block(&mut f, vec![], Term::Ret1(sum));
    block(&mut f, vec![Inst::Iconst(x, -1)], Term::Ret1(x));
    f
}

#[test]
fn a_counting_down_index_stays_below_the_length() {
    let inputs: Vec<EvalInput> = (0..8u64).flat_map(|n| (0..8u64).map(move |len| (n, len))).map(|(n, len)| EvalInput {
        args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::I(n), Arg::I(len)],
        bufs: vec![(0..64u8).map(|k| k.wrapping_mul(29)).collect()],
        ro: Vec::new(),
    }).collect();
    for after in [false, true] {
        // (the entry's own compare is one of the two left when it is there)
        assert_eq!(checks(&folded(&down("down", 1, true, after), &inputs), 5), 1);
        assert_eq!(checks(&folded(&down("unchecked", 1, false, after), &inputs), 5), 1);
        // a step of 2 passes zero from an odd start and wraps
        assert_eq!(checks(&folded(&down("by two", 2, true, after), &inputs), 5), 2);
    }
}

/// `code` built from four tests as marching squares does, an i32: no step needs a sign extension.
#[test]
fn small_i32_sums_across_diamonds_need_no_sign_extension() {
    let mut f = Func::new("diamonds".into(), 0);
    let [p, code, c] = vregs(&mut f);
    f.set_params([p]);
    f.set_rets([Cls::I]);
    block(&mut f, vec![Inst::Iconst(code, 0)], Term::Jump(1));
    for k in 0..4 {
        let b = 1 + 2 * k as u32;
        block(&mut f, vec![Inst::IBinI(IOp::And, U64, c, p, 1 << k)], Term::Branch(c, b + 1, b + 2));
        block(&mut f, vec![Inst::IBinI(IOp::Add, I32, code, code, 1 << k)], Term::Jump(b + 2));
    }
    block(&mut f, vec![], Term::Ret1(code));
    let g = folded(&f, &(0..16).map(|x| ints(&[x])).collect::<Vec<_>>());
    assert!(!g.blocks.iter().flat_map(|b| b.insts).any(|i| matches!(i, Inst::IBinI(_, I32, ..))), "{}", g.dump());
}

/// `x.max(0).min(255) as u8`, `a.saturating_sub(b) <= a`, `min(a, b) <= a <= max(a, b)`.
#[test]
fn selects_bound_their_results() {
    let edge = [0, 1, 254, 255, 256, i64::MAX as u64, i64::MIN as u64, u64::MAX];
    let mut f = Func::new("clamp".into(), 0);
    let [x, zero, top, c, a, d, r] = vregs(&mut f);
    f.set_params([x]);
    f.set_rets([Cls::I]);
    let last = Inst::Conv(Conv::IntToInt(IntTy { bits: 8, signed: false }), r, d);
    block(&mut f, vec![
        Inst::Iconst(zero, 0), Inst::Iconst(top, 255),
        Inst::ICmpI(Cond::Lt, true, c, x, 0), Inst::Sel(a, c, zero, x),
        Inst::ICmpI(Cond::Gt, true, c, a, 255), Inst::Sel(d, c, top, a), last,
    ], Term::Jump(1));
    block(&mut f, vec![], Term::Ret1(r));
    let g = folded(&f, &edge.map(|x| ints(&[x])));
    assert_eq!(g.blocks.insts(0)[6], Inst::Mov(r, d));

    for cond in [Cond::Lt, Cond::Le, Cond::Gt, Cond::Ge] {
        for arms in 0..4 {
            let mut f = Func::new(format!("{cond:?} {arms}"), 0);
            let [a, b, zero, diff, c, d, le, ge, r] = vregs(&mut f);
            f.set_params([a, b]);
            f.set_rets([Cls::I]);
            let (y, z) = [(a, b), (b, a), (zero, diff), (diff, zero)][arms];
            block(&mut f, vec![
                Inst::Iconst(zero, 0), Inst::IBin(IOp::Sub, U64, diff, a, b),
                Inst::ICmp(cond, false, c, a, b), Inst::Sel(d, c, y, z),
                Inst::ICmp(Cond::Le, false, le, d, a), Inst::ICmp(Cond::Ge, false, ge, d, a),
                Inst::IBinI(IOp::Shl, U64, ge, ge, 1), Inst::IBin(IOp::Or, U64, r, le, ge),
            ], Term::Jump(1));
            block(&mut f, vec![], Term::Ret1(r));
            let inputs: Vec<_> = edge.iter().flat_map(|&a| edge.map(|b| ints(&[a, b]))).collect();
            let g = folded(&f, &inputs);
            let below = matches!(cond, Cond::Lt | Cond::Le);
            // a maximum is at least a, a minimum and a saturating difference at most a
            let (le, ge) = (matches!(g.blocks.insts(0)[4], Inst::Iconst(_, 1)), matches!(g.blocks.insts(0)[5], Inst::Iconst(_, 1)));
            let want = match (arms, below) {
                (0, true) | (1, false) | (2, true) | (3, false) => (true, false),
                (0, false) | (1, true) => (false, true),
                // a wrapped difference: nothing is known
                _ => (false, false),
            };
            assert_eq!((le, ge), want, "{}", g.dump());
        }
    }
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 20) % n
    }
    fn pick<T: Copy>(&mut self, x: &[T]) -> T {
        x[self.below(x.len() as u64) as usize]
    }
}

/// A random structured body: assignments, diamonds, checks that return, and loops counting either
/// way, over a few registers that every statement may redefine.
struct Gen {
    f: Func,
    rng: Rng,
    vars: Vec<VReg>,
    fail: u32,
    room: u32,
}

const CONDS: [Cond; 6] = [Cond::Lt, Cond::Le, Cond::Gt, Cond::Ge, Cond::Eq, Cond::Ne];
const TYPES: [IntTy; 7] = [U64, U64, U64, I32, I32, U32, I64];

impl Gen {
    fn var(&mut self) -> VReg {
        let v = self.vars.clone();
        self.rng.pick(&v)
    }

    fn constant(&mut self) -> i64 {
        self.rng.pick(&[0, 1, 1, 2, 3, 4, 7, 8, 15, 16, 255, 256, 65535, i32::MAX as i64, -1, -2, i32::MIN as i64])
    }

    fn compare(&mut self, out: &mut Vec<Inst>) -> VReg {
        let c = self.f.vreg(Cls::I);
        let (cond, signed, x) = (self.rng.pick(&CONDS), self.rng.below(4) == 0, self.var());
        let i = if self.rng.below(3) == 0 { Inst::ICmpI(cond, signed, c, x, self.constant()) } else { Inst::ICmp(cond, signed, c, x, self.var()) };
        out.push(i);
        c
    }

    fn assign(&mut self, out: &mut Vec<Inst>) {
        let (it, d, x, y) = (self.rng.pick(&TYPES), self.var(), self.var(), self.var());
        let op = self.rng.pick(&[IOp::Add, IOp::Add, IOp::Sub, IOp::Sub, IOp::Mul, IOp::And, IOp::Or, IOp::Xor]);
        let small = self.rng.pick(&[1, 1, 1, 2, 3, 8]);
        let i = match self.rng.below(12) {
            0 | 1 => Inst::IBin(op, it, d, x, y),
            2 => Inst::IBinI(op, it, d, x, self.constant()),
            3 | 4 => Inst::IBinI(self.rng.pick(&[IOp::Add, IOp::Sub]), U64, d, x, small),
            5 => Inst::IBinI(self.rng.pick(&[IOp::Shr, IOp::Div, IOp::Rem]), it, d, x, small),
            6 => Inst::IBinI(IOp::And, U64, d, x, self.rng.pick(&[1, 7, 15, 31, 255, 0xffff])),
            7 => Inst::Mov(d, x),
            8 => Inst::Iconst(d, self.rng.pick(&[0, 1, 2, 5, 10])),
            9 => Inst::Conv(Conv::IntToInt(self.rng.pick(&[U32, I32, IntTy { bits: 8, signed: false }, IntTy { bits: 16, signed: true }])), d, x),
            10 => Inst::IBinI(IOp::Shl, it, d, x, small),
            _ => {
                let c = self.compare(out);
                // often a minimum, a maximum or a clamp
                match (self.rng.below(4), out.last()) {
                    (1 | 2, Some(&Inst::ICmp(_, _, _, a, b))) => Inst::Sel(d, c, a, b),
                    (3, Some(&Inst::ICmp(_, _, _, a, b))) => Inst::Sel(d, c, b, a),
                    _ => Inst::Sel(d, c, x, y),
                }
            }
        };
        // A narrow operation's operands are values of its type (RIR's contract: `u32 >> k` of a
        // register holding more is not a u32's shift); additions and products read low bits only.
        let i = match i {
            Inst::IBin(op, it, d, x, y) if it.bits < 64 && !matches!(op, IOp::Add | IOp::Sub | IOp::Mul) => {
                let [a, b] = vregs(&mut self.f);
                out.extend([Inst::Conv(Conv::IntToInt(it), a, x), Inst::Conv(Conv::IntToInt(it), b, y)]);
                Inst::IBin(op, it, d, a, b)
            }
            Inst::IBinI(op, it, d, x, k) if it.bits < 64 && !matches!(op, IOp::Add | IOp::Sub | IOp::Mul | IOp::Shl) => {
                let a = self.f.vreg(Cls::I);
                out.push(Inst::Conv(Conv::IntToInt(it), a, x));
                Inst::IBinI(op, it, d, a, k)
            }
            i => i,
        };
        out.push(i);
    }

    /// Statements that start in a new block and go on to `next`; the block entered.
    fn body(&mut self, next: u32, depth: u32) -> u32 {
        let at = self.f.block();
        let mut out = Vec::new();
        for _ in 0..1 + self.rng.below(5) { self.assign(&mut out); }
        if self.room == 0 || depth == 0 {
            fill(&mut self.f, at, out, Term::Jump(next));
            return at;
        }
        self.room -= 1;
        let term = match self.rng.below(6) {
            0 | 1 => {
                let c = self.compare(&mut out);
                let rest = self.body(next, depth - 1);
                if self.rng.below(2) == 0 { Term::Branch(c, rest, self.fail) } else { Term::Branch(c, self.fail, rest) }
            }
            2 => {
                let c = self.compare(&mut out);
                let rest = self.body(next, depth - 1);
                let (t, e) = (self.body(rest, depth - 1), if self.rng.below(2) == 0 { rest } else { self.body(rest, depth - 1) });
                Term::Branch(c, t, e)
            }
            3 | 4 => Term::Jump(self.counted(next, depth, &mut out)),
            _ => Term::Jump(self.body(next, depth - 1)),
        };
        fill(&mut self.f, at, out, term);
        at
    }

    /// A loop over one of the registers, up or down to another or a constant, ten steps at most.
    fn counted(&mut self, next: u32, depth: u32, before: &mut Vec<Inst>) -> u32 {
        let [fuel, c, d, t] = vregs(&mut self.f);
        before.push(Inst::Iconst(fuel, 10));
        let (i, n) = (self.var(), self.var());
        if self.rng.below(2) == 0 { before.push(Inst::Iconst(i, self.rng.pick(&[0, 1, 9]))); }
        let rest = self.body(next, depth - 1);
        let (head, latch) = (self.f.block(), self.f.block());
        let up = self.rng.below(2) == 0;
        let (it, by) = (self.rng.pick(&[U64, U64, U32, I32]), self.rng.pick(&[1, 1, 1, 2]));
        let mut step = vec![Inst::IBinI(if up { IOp::Add } else { IOp::Sub }, it, t, i, by), Inst::Mov(i, t)];
        if self.rng.below(3) == 0 { step = vec![Inst::IBinI(if up { IOp::Add } else { IOp::Sub }, it, i, i, by)]; }
        let test = if up { Inst::ICmp(self.rng.pick(&[Cond::Lt, Cond::Lt, Cond::Le, Cond::Ne]), false, c, i, n) } else { Inst::ICmpI(self.rng.pick(&[Cond::Ne, Cond::Gt]), false, c, i, 0) };
        let burn = vec![Inst::IBinI(IOp::Sub, I64, fuel, fuel, 1), Inst::ICmpI(Cond::Gt, true, d, fuel, 0)];
        let (early, bottom) = (self.rng.below(2) == 0, self.rng.below(3) == 0);
        let inside = self.body(latch, depth - 1);
        // the step before the body or after it, the test at the top or at the bottom
        let mut first = if bottom { Vec::new() } else { vec![test.clone()] };
        let mut last = Vec::new();
        let go = self.f.block();
        fill(&mut self.f, go, if early { step.clone() } else { Vec::new() }, Term::Jump(inside));
        if !early { last.extend(step); }
        last.extend(burn);
        if bottom {
            last.extend([test, Inst::IBin(IOp::And, U64, d, d, c)]);
        }
        let enter = if bottom { Term::Jump(go) } else { Term::Branch(c, go, rest) };
        fill(&mut self.f, head, std::mem::take(&mut first), enter);
        fill(&mut self.f, latch, last, Term::Branch(d, head, rest));
        head
    }
}

fn random_body(seed: u64) -> Func {
    let mut f = Func::new(format!("random_{seed}"), 0);
    let p: [VReg; 4] = vregs(&mut f);
    let more: [VReg; 3] = vregs(&mut f);
    f.set_params(p.to_vec());
    f.set_rets([Cls::I]);
    let entry = f.block();
    let vars: Vec<VReg> = p.iter().chain(&more).copied().collect();
    let mix = |f: &mut Func, start: i64| {
        let h = f.vreg(Cls::I);
        let mut out = vec![Inst::Iconst(h, start)];
        for &v in &vars { out.extend([Inst::IBinI(IOp::Mul, U64, h, h, 1_000_003), Inst::IBin(IOp::Xor, U64, h, h, v)]); }
        block(f, out, Term::Ret1(h))
    };
    let (done, fail) = (mix(&mut f, 1), mix(&mut f, 2));
    let mut g = Gen { f, rng: Rng(seed.wrapping_mul(0x2545_f491_4f6c_dd1d) | 1), vars: vars.clone(), fail, room: 14 };
    let first = g.body(done, 6);
    let mut start = Vec::new();
    for v in more { start.push(if g.rng.below(2) == 0 { Inst::Mov(v, p[0]) } else { Inst::IBinI(IOp::And, U64, v, p[1], 63) }); }
    fill(&mut g.f, entry, start, Term::Jump(first));
    g.f.verify().unwrap();
    g.f
}

/// Random bodies on small values and on the edges of the 32- and 64-bit ranges. `FUZZ_N=<count>`
/// runs more of them.
#[test]
fn random_bodies_keep_every_result() {
    let count: u64 = std::env::var("FUZZ_N").ok().and_then(|v| v.parse().ok()).unwrap_or(400);
    let first: u64 = std::env::var("FUZZ_SEED").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
    let edge = [0, 1, 2, 3, 7, 8, 9, 64, 255, 256, i32::MAX as u64, i32::MAX as u64 + 1, u32::MAX as u64, u32::MAX as u64 + 1, i32::MIN as i64 as u64, i64::MAX as u64, i64::MIN as u64, u64::MAX - 1, u64::MAX];
    let without: Vec<Options> = ["-rangeorder", "-rangedown", "-rangenarrow"].iter().map(|t| {
        let mut o = Options::default();
        o.opt.push(t.to_string());
        o
    }).collect();
    let mut none = Options::default();
    none.opt = without.iter().flat_map(|o| o.opt.clone()).collect();
    let mut more = [0; 3];
    for seed in first..first + count {
        let f = random_body(seed);
        let mut rng = Rng(seed ^ 0x9e37_79b9_7f4a_7c15);
        let inputs: Vec<EvalInput> = (0..12).map(|k| {
            let small = k % 3 != 0;
            ints(&std::array::from_fn::<u64, 4, _>(|_| if small { rng.below(12) } else { rng.pick(&edge) }))
        }).collect();
        let want: Vec<EvalOutcome> = inputs.iter().map(|i| eval(&f, i)).collect();
        let run = |o: &Options| {
            let mut g = f.clone();
            fold_ranges(o, &mut g);
            g.verify().unwrap();
            let wrong = inputs.iter().zip(&want).find(|(i, w)| **w != eval(&g, i)).map(|x| x.0);
            (g, wrong)
        };
        // a failure names the option sets it shows under: all but the last leave out one part of
        // the pass, the last leaves out all three
        if let (g, Some(i)) = run(&Options::default()) {
            let under: Vec<_> = without.iter().chain([&none]).filter(|o| run(o).1.is_some()).map(|o| &o.opt).collect();
            panic!("seed {seed} on {:?}, also under {under:?}\n{}\n{}", i.args, f.dump(), g.dump());
        }
        for o in &without { assert!(run(o).1.is_none(), "seed {seed} under {:?}", o.opt); }
        let all = run(&Options::default()).0;
        for (n, o) in more.iter_mut().zip(&without) { *n += u64::from(run(o).0.dump() != all.dump()); }
    }
    // each part of the pass does something in these bodies
    assert!(count < 400 || more.iter().all(|&n| n > 0), "of {count}: {more:?}");
}
