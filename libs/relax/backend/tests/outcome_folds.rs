//! simplify's folds of compare outcomes: a negated or re-tested outcome is the outcome or one
//! inverted compare (floats: only `==` and `!=` invert, so NaN stays unordered), a select on it
//! selects on the original compare, a boolean select of two compares of the same operands is one
//! compare, an inlined `Ordering` match whose zero arm repeats the value loses its branches and
//! becomes one compare, and a join's select on a flag its predecessors set to constants moves into
//! them. Every form computes what the unfolded code does (run on the host).
#![cfg(any(all(target_arch = "x86_64", unix), all(target_arch = "aarch64", unix)))]
use relax_backend::{exec::Code, passes, rir::*};

const U64: IntTy = IntTy { bits: 64, signed: false };
const I8: IntTy = IntTy { bits: 8, signed: true };
const CONDS: [Cond; 6] = [Cond::Eq, Cond::Ne, Cond::Lt, Cond::Le, Cond::Gt, Cond::Ge];

#[cfg(target_arch = "x86_64")]
fn compile(f: &Func) -> Code {
    let env = relax_backend::x64::Env::standalone(true);
    Code::new(&relax_backend::x64::compile(&relax_session::Options::default(), f, &env).unwrap().code).unwrap()
}

#[cfg(target_arch = "aarch64")]
fn compile(f: &Func) -> Code {
    let env = relax_backend::arm64::Env::standalone(true);
    Code::new(&relax_backend::arm64::compile(&relax_session::Options::default(), f, &env).unwrap().code).unwrap()
}

fn push(f: &mut Func, b: u32, i: Inst) {
    f.blocks[b as usize].insts.push(i);
    f.blocks[b as usize].pos.push(0);
}

fn func(name: &str, params: usize, blocks: usize) -> (Func, Vec<VReg>) {
    let mut f = Func::new(name.into(), 0);
    let p: Vec<VReg> = (0..params).map(|_| f.vreg(Cls::I)).collect();
    f.params = p.clone();
    f.rets = vec![Cls::I];
    for _ in 0..blocks {
        f.block();
    }
    (f, p)
}

fn simplified(mut f: Func) -> Func {
    f.verify().unwrap();
    let o = relax_session::Options::default();
    for _ in 0..2 {
        passes::simplify(&o, &mut f, None, true, true);
    }
    f.verify().unwrap();
    f
}

fn insts(f: &Func) -> impl Iterator<Item = &Inst> {
    let reach = relax_backend::regalloc::reachable(f);
    f.blocks.iter().enumerate().filter(move |(i, _)| reach[*i]).flat_map(|(_, b)| &b.insts)
}

fn holds(c: Cond, signed: bool, a: u64, b: u64) -> bool {
    let o = if signed { (a as i64).cmp(&(b as i64)) } else { a.cmp(&b) };
    match c {
        Cond::Eq => o.is_eq(),
        Cond::Ne => o.is_ne(),
        Cond::Lt => o.is_lt(),
        Cond::Le => o.is_le(),
        Cond::Gt => o.is_gt(),
        Cond::Ge => o.is_ge(),
    }
}

const VALS: [u64; 6] = [0, 1, 2, 7, 1 << 63, u64::MAX];

/// `c = a ? b; n = c == 0; nn = n == 0; m = c != 0; s = n ? a : b;`
/// `c | n << 1 | nn << 2 | m << 3 | s << 4`
#[test]
fn negations_and_selects_on_them_fold_to_the_compare() {
    for cc in CONDS {
        for signed in [false, true] {
            let (mut f, p) = func("negate", 2, 1);
            let (a, b) = (p[0], p[1]);
            let v: Vec<VReg> = (0..12).map(|_| f.vreg(Cls::I)).collect();
            let [c, n, nn, m, s, t1, t2, t3, t4, r1, r2, r] = v[..] else { unreachable!() };
            push(&mut f, 0, Inst::ICmp(cc, signed, c, a, b));
            push(&mut f, 0, Inst::ICmpI(Cond::Eq, false, n, c, 0));
            push(&mut f, 0, Inst::ICmpI(Cond::Eq, false, nn, n, 0));
            push(&mut f, 0, Inst::ICmpI(Cond::Ne, false, m, c, 0));
            push(&mut f, 0, Inst::Sel(s, n, a, b));
            push(&mut f, 0, Inst::IBinI(IOp::Shl, U64, t1, n, 1));
            push(&mut f, 0, Inst::IBinI(IOp::Shl, U64, t2, nn, 2));
            push(&mut f, 0, Inst::IBinI(IOp::Shl, U64, t3, m, 3));
            push(&mut f, 0, Inst::IBinI(IOp::Shl, U64, t4, s, 4));
            push(&mut f, 0, Inst::IBin(IOp::Or, U64, r1, c, t1));
            push(&mut f, 0, Inst::IBin(IOp::Or, U64, r2, t2, t3));
            push(&mut f, 0, Inst::IBin(IOp::Or, U64, r, r1, r2));
            let (r5, rr) = (r, f.vreg(Cls::I));
            push(&mut f, 0, Inst::IBin(IOp::Or, U64, rr, r5, t4));
            f.blocks[0].term = Term::Ret(vec![rr]);
            let f = simplified(f);
            // no compare tests an outcome against 0 any more, and the select reads the compare
            assert!(!insts(&f).any(|i| matches!(i, Inst::ICmpI(Cond::Eq, _, _, x, 0) if *x != a && *x != b)), "{cc:?}: negation left\n{}", f.dump());
            let compare_of = |v: VReg| insts(&f).any(|i| matches!(i, Inst::ICmp(k, _, d, x, y) if *d == v && *k == cc && *x == a && *y == b));
            assert!(insts(&f).any(|i| matches!(i, Inst::Sel(_, x, p, q) if compare_of(*x) && *p == b && *q == a)), "{cc:?}: select not inverted\n{}", f.dump());
            let code = compile(&f);
            let run: extern "C" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
            for a in VALS {
                for b in VALS {
                    let c = holds(cc, signed, a, b) as u64;
                    let n = 1 - c;
                    let s = if n != 0 { a } else { b };
                    let want = c | n << 1 | c << 2 | c << 3 | s << 4;
                    assert_eq!(run(a, b), want, "{cc:?} signed {signed} {a} {b}");
                }
            }
        }
    }
}

/// `!(x cc y)` on floats: `==` and `!=` become each other; an ordering compare keeps its negation
/// (`!(a < b)` is true for a NaN, `a >= b` is not).
#[test]
fn float_negations_keep_nan_unordered() {
    let vals = [0.0f64, -0.0, 1.0, -1.0, f64::INFINITY, f64::NAN];
    for cc in CONDS {
        let (mut f, p) = func("fnegate", 2, 1);
        let (x, y) = (f.vreg(Cls::F64), f.vreg(Cls::F64));
        let [c, n, s] = [(); 3].map(|_| f.vreg(Cls::I));
        push(&mut f, 0, Inst::Conv(Conv::BitsToF(true), x, p[0]));
        push(&mut f, 0, Inst::Conv(Conv::BitsToF(true), y, p[1]));
        push(&mut f, 0, Inst::FCmp(cc, true, c, x, y));
        push(&mut f, 0, Inst::ICmpI(Cond::Eq, false, n, c, 0));
        push(&mut f, 0, Inst::Sel(s, n, p[0], p[1]));
        let r = f.vreg(Cls::I);
        push(&mut f, 0, Inst::IBin(IOp::Add, U64, r, s, n));
        f.blocks[0].term = Term::Ret(vec![r]);
        let f = simplified(f);
        if !matches!(cc, Cond::Eq | Cond::Ne) {
            assert!(!insts(&f).any(|i| matches!(i, Inst::FCmp(k, ..) if *k != cc)), "{cc:?}: float compare inverted\n{}", f.dump());
        }
        let code = compile(&f);
        let run: extern "C" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
        for a in vals {
            for b in vals {
                let c = match cc {
                    Cond::Eq => a == b,
                    Cond::Ne => a != b,
                    Cond::Lt => a < b,
                    Cond::Le => a <= b,
                    Cond::Gt => a > b,
                    Cond::Ge => a >= b,
                };
                let s = if !c { a.to_bits() } else { b.to_bits() };
                assert_eq!(run(a.to_bits(), b.to_bits()), s.wrapping_add(!c as u64), "{cc:?} {a} {b}");
            }
        }
    }
}

/// `c1 ? k : c2` and `c1 ? c2 : k` for k in {0, 1} over every pair of conditions, both on the same
/// operands: the value is the boolean expression's, folded or not.
#[test]
fn boolean_selects_of_two_compares_compute_the_same() {
    let mut folded = 0;
    for c1 in CONDS {
        for c2 in CONDS {
            for k in [0i64, 1] {
                for const_first in [false, true] {
                    for signed in [false, true] {
                        let (mut f, p) = func("boolsel", 2, 1);
                        let [x, y, kv, d] = [(); 4].map(|_| f.vreg(Cls::I));
                        push(&mut f, 0, Inst::ICmp(c1, signed, x, p[0], p[1]));
                        push(&mut f, 0, Inst::ICmp(c2, signed, y, p[0], p[1]));
                        push(&mut f, 0, Inst::Iconst(kv, k));
                        let (a, b) = if const_first { (kv, y) } else { (y, kv) };
                        push(&mut f, 0, Inst::Sel(d, x, a, b));
                        f.blocks[0].term = Term::Ret(vec![d]);
                        let f = simplified(f);
                        folded += !insts(&f).any(|i| matches!(i, Inst::Sel(..))) as usize;
                        let code = compile(&f);
                        let run: extern "C" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                        for a in VALS {
                            for b in VALS {
                                let (x, y) = (holds(c1, signed, a, b), holds(c2, signed, a, b) as u64);
                                let (t, e) = if const_first { (k as u64, y) } else { (y, k as u64) };
                                assert_eq!(run(a, b), if x { t } else { e }, "{c1:?} {c2:?} k {k} const_first {const_first} signed {signed} {a} {b}");
                            }
                        }
                    }
                }
            }
        }
    }
    // 24 of the 36 condition pairs have a one-compare result (the other 12 are constant true or
    // false, which no condition spells), in all 8 variants
    assert_eq!(folded, 192, "selects that became one compare");
}

/// `o = if x < k { -1 } else { match (x != k) as i8 { 0 => 0, o => o } }; if o == 1 { a } else { b }`
/// as an inlined `Ord::cmp` leaves it (the shape of `binary_search_by`'s step). `zero` is the zero
/// arm's constant.
fn ordering_step(zero: i64) -> Func {
    let (mut f, p) = func("ordering_step", 4, 7);
    let (x, k, a, b) = (p[0], p[1], p[2], p[3]);
    let [lt, ne, o, t, z, o2, w, g, r] = [(); 9].map(|_| f.vreg(Cls::I));
    let (less, other, zarm, copy, join) = (1u32, 2, 3, 4, 5);
    push(&mut f, 0, Inst::ICmp(Cond::Lt, false, lt, x, k));
    f.blocks[0].term = Term::Branch(lt, less, other);
    push(&mut f, less, Inst::Iconst(o, -1));
    f.blocks[less as usize].term = Term::Jump(copy);
    push(&mut f, other, Inst::ICmp(Cond::Ne, false, ne, x, k));
    push(&mut f, other, Inst::Mov(o, ne));
    push(&mut f, other, Inst::Conv(Conv::IntToInt(I8), t, o));
    push(&mut f, other, Inst::ICmpI(Cond::Eq, true, z, t, 0));
    f.blocks[other as usize].term = Term::Branch(z, zarm, copy);
    push(&mut f, zarm, Inst::Iconst(o2, zero));
    f.blocks[zarm as usize].term = Term::Jump(join);
    push(&mut f, copy, Inst::Mov(o2, o));
    f.blocks[copy as usize].term = Term::Jump(join);
    push(&mut f, join, Inst::Conv(Conv::IntToInt(I8), w, o2));
    push(&mut f, join, Inst::ICmpI(Cond::Eq, true, g, w, 1));
    push(&mut f, join, Inst::Sel(r, g, a, b));
    f.blocks[join as usize].term = Term::Ret(vec![r]);
    f.blocks[6].term = Term::Unreachable;
    f
}

#[test]
fn an_ordering_match_becomes_one_compare_only_when_its_zero_arm_repeats_the_value() {
    for zero in [0i64, 1] {
        let f = simplified(ordering_step(zero));
        let branches = f.blocks.iter().enumerate().filter(|(i, b)| relax_backend::regalloc::reachable(&f)[*i] && matches!(b.term, Term::Branch(..))).count();
        if zero == 0 {
            assert_eq!(branches, 0, "{}", f.dump());
            assert_eq!(insts(&f).filter(|i| matches!(i, Inst::Sel(..))).count(), 1, "one select\n{}", f.dump());
            assert!(insts(&f).any(|i| matches!(i, Inst::ICmp(Cond::Gt, false, ..))), "x > k\n{}", f.dump());
        } else {
            assert!(branches > 0, "a zero arm that changes the value keeps its branch\n{}", f.dump());
        }
        let code = compile(&f);
        let run: extern "C" fn(u64, u64, u64, u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
        for x in VALS {
            for k in VALS {
                let want = if x > k || (x == k && zero == 1) { 11 } else { 22 };
                assert_eq!(run(x, k, 11, 22), want, "zero {zero}: {x} {k}");
            }
        }
    }
}

/// How the second predecessor sets the flag.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Second {
    /// a copy of a constant
    Constant,
    /// a copy of a vreg with two definitions, both the same constant
    SameTwice,
    /// a copy of a vreg with two definitions, different constants
    TwoValues,
    /// a copy of a parameter
    Parameter,
}

/// Two predecessors set a flag, the join starts by selecting on it.
fn flag_join(second: Second) -> Func {
    let (mut f, p) = func("flag_join", 4, 4);
    let (c, a, b, v) = (p[0], p[1], p[2], p[3]);
    let [flag, one, zero, r] = [(); 4].map(|_| f.vreg(Cls::I));
    push(&mut f, 0, Inst::Iconst(zero, 0));
    push(&mut f, 0, Inst::Iconst(one, 1));
    f.blocks[0].term = Term::Branch(c, 1, 2);
    push(&mut f, 1, Inst::Mov(flag, one));
    f.blocks[1].term = Term::Jump(3);
    match second {
        Second::SameTwice => push(&mut f, 2, Inst::Iconst(zero, 0)),
        Second::TwoValues => push(&mut f, 2, Inst::Iconst(zero, 1)),
        _ => {}
    }
    push(&mut f, 2, Inst::Mov(flag, if second == Second::Parameter { v } else { zero }));
    f.blocks[2].term = Term::Jump(3);
    push(&mut f, 3, Inst::Sel(r, flag, a, b));
    f.blocks[3].term = Term::Ret(vec![r]);
    f
}

#[test]
fn a_select_on_a_constant_flag_moves_into_the_predecessors() {
    for second in [Second::Constant, Second::SameTwice, Second::TwoValues, Second::Parameter] {
        let sinks = matches!(second, Second::Constant | Second::SameTwice);
        let mut f = flag_join(second);
        assert_eq!(passes::sink_phi_selects(&mut f), sinks, "{second:?}");
        assert_eq!(insts(&f).any(|i| matches!(i, Inst::Sel(..))), !sinks, "{second:?}\n{}", f.dump());
        f.verify().unwrap();
        let code = compile(&f);
        let run: extern "C" fn(u64, u64, u64, u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
        for c in [0u64, 1] {
            for v in [0u64, 1] {
                let flag = match second {
                    _ if c != 0 => 1,
                    Second::Parameter => v,
                    Second::TwoValues => 1,
                    _ => 0,
                };
                assert_eq!(run(c, 11, 22, v), if flag != 0 { 11 } else { 22 }, "{second:?} c {c} v {v}");
            }
        }
    }
}
