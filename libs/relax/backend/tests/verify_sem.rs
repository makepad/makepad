//! verify_sem: the optimiser's rewrites proven to keep what a function computes (bit-op
//! expansions, constant division, division / remainder pairs, re-extensions the back ends skip,
//! narrowed byte swaps, simplify, pair256 and SLP's vector forms), wrong rewrites refuted with
//! inputs the reference evaluator confirms, and what the lift does not model left Unknown
//! without a panic.
use std::time::Duration;

use relax_backend::bv::ProofBudget;
use relax_backend::rir::*;
use relax_backend::verify_sem::{self, SemVerdict};

const U8: IntTy = IntTy { bits: 8, signed: false };
const U16: IntTy = IntTy { bits: 16, signed: false };
const I16: IntTy = IntTy { bits: 16, signed: true };

fn budget() -> ProofBudget {
    // generous wall time: a loaded box must not turn a proof into a flake
    ProofBudget { deadline: Duration::from_secs(20), ..ProofBudget::default() }
}

fn push(f: &mut Func, b: u32, i: Inst) {
    f.blocks[b as usize].insts.push(i);
    f.blocks[b as usize].pos.push(0);
}

fn konst(f: &mut Func, b: u32, k: i64) -> VReg {
    let r = f.vreg(Cls::I);
    push(f, b, Inst::Iconst(r, k));
    r
}

/// fn(`n` integers) -> an integer: one block, `body` its instructions and result
fn int_fn(name: &str, n: usize, body: impl FnOnce(&mut Func, &[VReg]) -> VReg) -> Func {
    let mut f = Func::new(name.into(), 0);
    let p: Vec<VReg> = (0..n).map(|_| f.vreg(Cls::I)).collect();
    f.params = p.clone();
    f.rets = vec![Cls::I];
    f.block();
    let r = body(&mut f, &p);
    f.blocks[0].term = Term::Ret(vec![r]);
    f.verify().unwrap();
    f
}

#[track_caller]
fn proved(before: &Func, after: &Func) {
    let (v, why) = verify_sem::explain_rir_equiv(before, after, budget());
    assert_eq!(v, SemVerdict::Proved, "{}: {}\nbefore:\n{}after:\n{}", before.name, why, before.dump(), after.dump());
}

/// A counterexample the reference evaluator confirmed
#[track_caller]
fn refuted(before: &Func, after: &Func) -> String {
    match verify_sem::explain_rir_equiv(before, after, budget()) {
        (SemVerdict::Counterexample(c), _) => {
            assert!(c.contains("the reference evaluator: before returns"), "{}: not confirmed: {}", before.name, c);
            c
        }
        other => panic!("{}: expected a counterexample, got {:?}\nbefore:\n{}after:\n{}", before.name, other, before.dump(), after.dump()),
    }
}

#[track_caller]
fn unknown(before: &Func, after: &Func, b: ProofBudget) -> &'static str {
    match verify_sem::verify_rir_equiv(before, after, b) {
        SemVerdict::Unknown(why) => why,
        other => panic!("{}: expected Unknown, got {:?}", before.name, other),
    }
}

fn bit_op(op: BitOp) -> Func {
    int_fn("bit_op", 1, |f, p| {
        let d = f.vreg(Cls::I);
        push(f, 0, Inst::IBit(op, d, p[0]));
        d
    })
}

#[test]
fn bit_op_expansions_proven() {
    for op in [BitOp::Popcnt, BitOp::Clz, BitOp::Ctz, BitOp::Bswap, BitOp::Rev] {
        let f = bit_op(op);
        let mut g = f.clone();
        relax_backend::bitops::expand_bit_ops(&mut g, &|_| false);
        assert!(!g.blocks[0].insts.iter().any(|i| matches!(i, Inst::IBit(..))), "{op:?}: not expanded");
        proved(&f, &g);
    }
    // a bit reverse keeps the byte swap a target has
    let f = bit_op(BitOp::Rev);
    let mut g = f.clone();
    relax_backend::bitops::expand_bit_ops(&mut g, &|o| o == BitOp::Bswap);
    assert!(g.blocks[0].insts.iter().any(|i| matches!(i, Inst::IBit(BitOp::Bswap, ..))));
    proved(&f, &g);
}

#[test]
fn swar_mask_bug_refuted() {
    let f = bit_op(BitOp::Popcnt);
    let mut g = f.clone();
    relax_backend::bitops::expand_bit_ops(&mut g, &|_| false);
    // one bit of the pair-sum mask lost
    let mut hit = false;
    for i in &mut g.blocks[0].insts {
        match i {
            Inst::Iconst(_, k) | Inst::IBinI(IOp::And, _, _, _, k) if *k as u64 == 0x5555_5555_5555_5555 && !hit => {
                *k ^= 1 << 40;
                hit = true;
            }
            _ => {}
        }
    }
    assert!(hit, "no pair-sum mask in\n{}", g.dump());
    refuted(&f, &g);
}

/// The textbook unsigned multiplier for x / d at n bits (see bv's own tests)
fn umagic(n: u32, d: u128) -> (u128, u32) {
    (0..=n)
        .find_map(|s| {
            let l = n + s;
            let m = (1u128 << l).div_ceil(d);
            (m * d - (1u128 << l) <= 1u128 << s).then_some((m, s))
        })
        .unwrap()
}

/// The textbook signed multiplier: the shift `l` and multiplier `m`
fn smagic(n: u32, d: u128) -> (u128, u32) {
    let mut s = 128 - (d - 1).leading_zeros();
    loop {
        let l = n - 1 + s;
        let m = (1u128 << l).div_ceil(d);
        if m % (1 << s) != 0 {
            return (m, l);
        }
        s += 1;
    }
}

/// `x / div` (u64) as compilers emit it, the multiplier nudged by `dm`
fn emit_udiv(f: &mut Func, x: VReg, div: u64, dm: i128) -> VReg {
    let (m, s) = umagic(64, div as u128);
    let m = (m as i128 + dm) as u128;
    let t = f.vreg(Cls::I);
    let q = f.vreg(Cls::I);
    if m >> 64 == 0 {
        let mc = konst(f, 0, m as u64 as i64);
        push(f, 0, Inst::IBin(IOp::MulHi, U64, t, x, mc));
        push(f, 0, Inst::IBinI(IOp::Shr, U64, q, t, s as i64));
    } else {
        let mc = konst(f, 0, (m - (1 << 64)) as u64 as i64);
        let (u, v, w) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        push(f, 0, Inst::IBin(IOp::MulHi, U64, t, x, mc));
        push(f, 0, Inst::IBin(IOp::Sub, U64, u, x, t));
        push(f, 0, Inst::IBinI(IOp::Shr, U64, v, u, 1));
        push(f, 0, Inst::IBin(IOp::Add, U64, w, v, t));
        push(f, 0, Inst::IBinI(IOp::Shr, U64, q, w, s as i64 - 1));
    }
    q
}

/// `x / div` (i64) as compilers emit it
fn emit_sdiv(f: &mut Func, x: VReg, div: i64) -> VReg {
    let (m, l) = smagic(64, div.unsigned_abs() as u128);
    let mc = konst(f, 0, m as u64 as i64);
    let mut t = f.vreg(Cls::I);
    push(f, 0, Inst::IBin(IOp::MulHi, I64, t, x, mc));
    if m >> 63 != 0 {
        let t2 = f.vreg(Cls::I);
        push(f, 0, Inst::IBin(IOp::Add, I64, t2, t, x));
        t = t2;
    }
    let (t3, sign, q) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    push(f, 0, Inst::IBinI(IOp::Shr, I64, t3, t, l as i64 - 64));
    push(f, 0, Inst::IBinI(IOp::Shr, U64, sign, x, 63));
    push(f, 0, Inst::IBin(IOp::Add, I64, q, t3, sign));
    if div > 0 {
        return q;
    }
    let n = f.vreg(Cls::I);
    push(f, 0, Inst::INeg(I64, n, q));
    n
}

fn div_by(it: IntTy, div: i64) -> Func {
    int_fn("div_by", 1, |f, p| {
        let q = f.vreg(Cls::I);
        push(f, 0, Inst::IBinI(IOp::Div, it, q, p[0], div));
        q
    })
}

#[test]
fn magic_division_proven_and_off_by_one_refuted() {
    for div in [3u64, 7, 10, 1000, 641] {
        let f = div_by(U64, div as i64);
        proved(&f, &int_fn("div_by", 1, |f, p| emit_udiv(f, p[0], div, 0)));
        refuted(&f, &int_fn("div_by", 1, |f, p| emit_udiv(f, p[0], div, -1)));
    }
    for div in [3i64, 7, 10, 100, -7] {
        proved(&div_by(I64, div), &int_fn("div_by", 1, |f, p| emit_sdiv(f, p[0], div)));
    }
}

/// f(a, b) = (a / b) * 1000 + a % b + 7 * (the remainder or the quotient) in `it` (as
/// tests/div_rem_pairs.rs)
fn div_rem(it: IntTy, rem_first: bool) -> Func {
    int_fn("div_rem", 2, |f, p| {
        let v: Vec<VReg> = (0..6).map(|_| f.vreg(Cls::I)).collect();
        push(f, 0, Inst::Conv(Conv::IntToInt(it), v[0], p[0]));
        push(f, 0, Inst::Conv(Conv::IntToInt(it), v[1], p[1]));
        let (div, rem) = (Inst::IBin(IOp::Div, it, v[2], v[0], v[1]), Inst::IBin(IOp::Rem, it, v[3], v[0], v[1]));
        if rem_first {
            push(f, 0, rem);
            push(f, 0, Inst::IBinI(IOp::Mul, U64, v[4], v[3], 7));
            push(f, 0, div);
        } else {
            push(f, 0, div);
            push(f, 0, Inst::IBinI(IOp::Mul, U64, v[4], v[2], 7));
            push(f, 0, rem);
        }
        push(f, 0, Inst::IBinI(IOp::Mul, U64, v[5], v[2], 1000));
        push(f, 0, Inst::IBin(IOp::Add, U64, v[5], v[5], v[3]));
        push(f, 0, Inst::IBin(IOp::Add, U64, v[5], v[5], v[4]));
        v[5]
    })
}

fn divs(f: &Func) -> usize {
    f.blocks.iter().flat_map(|b| b.insts.iter()).filter(|i| matches!(i, Inst::IBin(IOp::Div | IOp::Rem, ..))).count()
}

#[test]
fn div_rem_pairs_proven() {
    for it in [U64, I64, U32, I32, U8, I16] {
        for rem_first in [false, true] {
            let f = div_rem(it, rem_first);
            let mut g = f.clone();
            assert!(relax_backend::passes::div_rem_pairs(&mut g), "{it:?}: no pair");
            assert!(divs(&g) < divs(&f));
            proved(&f, &g);
        }
    }
}

#[test]
fn mul_const_and_narrowing_proven() {
    // multiplies by constants as shifts and adds (the emitters' strength reductions)
    let mul = |it: IntTy, k: i64| {
        int_fn("mul_const", 1, |f, p| {
            let d = f.vreg(Cls::I);
            push(f, 0, Inst::IBinI(IOp::Mul, it, d, p[0], k));
            d
        })
    };
    let shifted = |it: IntTy, sh: i64, sub: bool| {
        int_fn("mul_const", 1, |f, p| {
            let (s, d) = (f.vreg(Cls::I), f.vreg(Cls::I));
            push(f, 0, Inst::IBinI(IOp::Shl, it, s, p[0], sh));
            push(f, 0, Inst::IBin(if sub { IOp::Sub } else { IOp::Add }, it, d, s, p[0]));
            d
        })
    };
    proved(&mul(U64, 9), &shifted(U64, 3, false));
    proved(&mul(I32, 7), &shifted(I32, 3, true));
    proved(&mul(U8, 17), &shifted(U8, 4, false));
    proved(&mul(I16, 31), &shifted(I16, 5, true));
    // the byte swap of a u32, narrowed: bswap(x) >> 32 = bswap(x << 32)
    let swap_shr = int_fn("narrow_bswap", 1, |f, p| {
        let (t, b, r) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        push(f, 0, Inst::Conv(Conv::IntToInt(U32), t, p[0]));
        push(f, 0, Inst::IBit(BitOp::Bswap, b, t));
        push(f, 0, Inst::IBinI(IOp::Shr, U64, r, b, 32));
        r
    });
    let shl_swap = int_fn("narrow_bswap", 1, |f, p| {
        let (t, s, r) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        push(f, 0, Inst::Conv(Conv::IntToInt(U32), t, p[0]));
        push(f, 0, Inst::IBinI(IOp::Shl, U64, s, t, 32));
        push(f, 0, Inst::IBit(BitOp::Bswap, r, s));
        r
    });
    proved(&swap_shr, &shl_swap);
    // an add of u8 values done in 64 bits and cast back
    let narrow_add = |wide: bool| {
        int_fn("narrow_add", 2, |f, p| {
            let (a, b, s, r) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            push(f, 0, Inst::Conv(Conv::IntToInt(U8), a, p[0]));
            push(f, 0, Inst::Conv(Conv::IntToInt(U8), b, p[1]));
            push(f, 0, Inst::IBin(IOp::Add, if wide { U64 } else { U8 }, s, a, b));
            push(f, 0, Inst::Conv(Conv::IntToInt(U8), r, s));
            r
        })
    };
    proved(&narrow_add(false), &narrow_add(true));
}

#[test]
fn low_bits_only_skipped_extensions_proven() {
    // fn(p, a, n): byte p[0] = a - n (u8), p[8..16] = n << (a + 1) (a u8 shift count)
    let mut f = Func::new("low_bits".into(), 0);
    let (p, a, n) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    f.params = vec![p, a, n];
    f.block();
    let (d1, d2, d3) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    push(&mut f, 0, Inst::IBin(IOp::Sub, U8, d1, a, n));
    push(&mut f, 0, Inst::Store(Mem::Int(1, false), p, 0, d1));
    push(&mut f, 0, Inst::IBinI(IOp::Add, U8, d2, a, 1));
    push(&mut f, 0, Inst::IBin(IOp::Shl, U64, d3, n, d2));
    push(&mut f, 0, Inst::Store(Mem::Int(8, false), p, 8, d3));
    f.blocks[0].term = Term::Ret(vec![]);
    f.verify().unwrap();
    let low = relax_backend::passes::low_bits_only(&relax_session::Options::default(), &f);
    assert!(low[d1.0 as usize] && low[d2.0 as usize], "{:?}", low);
    // what the back ends then emit: the narrow operations without their re-extension
    let mut g = f.clone();
    for i in &mut g.blocks[0].insts {
        if let Inst::IBin(_, it, d, ..) | Inst::IBinI(_, it, d, ..) = i {
            if low[d.0 as usize] {
                *it = U64;
            }
        }
    }
    proved(&f, &g);
    // a result read whole needs its re-extension
    let add = |it: IntTy| {
        int_fn("low_bits_whole", 1, |f, p| {
            let d = f.vreg(Cls::I);
            push(f, 0, Inst::IBinI(IOp::Add, it, d, p[0], 1));
            d
        })
    };
    refuted(&add(U8), &add(U64));
}

#[test]
fn narrowing_and_shift_mask_bugs_refuted() {
    // a shift amount masked to 5 bits where RIR masks 6
    let shl = |mask: Option<i64>| {
        int_fn("shift_mask", 2, |f, p| {
            let n = match mask {
                Some(m) => {
                    let n = f.vreg(Cls::I);
                    push(f, 0, Inst::IBinI(IOp::And, U64, n, p[1], m));
                    n
                }
                None => p[1],
            };
            let d = f.vreg(Cls::I);
            push(f, 0, Inst::IBin(IOp::Shl, U64, d, p[0], n));
            d
        })
    };
    proved(&shl(None), &shl(Some(63)));
    let c = refuted(&shl(None), &shl(Some(31)));
    assert!(c.contains("v1 = "), "{}", c);
    // a u16 cast narrowed one bit too far
    let cast = int_fn("narrow", 1, |f, p| {
        let d = f.vreg(Cls::I);
        push(f, 0, Inst::Conv(Conv::IntToInt(U16), d, p[0]));
        d
    });
    let masked = |m: i64| {
        int_fn("narrow", 1, |f, p| {
            let d = f.vreg(Cls::I);
            push(f, 0, Inst::IBinI(IOp::And, U64, d, p[0], m));
            d
        })
    };
    proved(&cast, &masked(0xffff));
    refuted(&cast, &masked(0x7fff));
}

#[test]
fn out_of_bounds_read_refuted() {
    // a 4-byte load widened to 8 bytes and masked: the same value, but past a 4..7-byte buffer
    let load = |wide: bool| {
        int_fn("over_read", 1, |f, p| {
            let d = f.vreg(Cls::I);
            if wide {
                let w = f.vreg(Cls::I);
                push(f, 0, Inst::Load(Mem::Int(8, false), w, p[0], 0));
                push(f, 0, Inst::IBinI(IOp::And, U64, d, w, 0xffff_ffff));
            } else {
                push(f, 0, Inst::Load(Mem::Int(4, false), d, p[0], 0));
            }
            d
        })
    };
    let c = refuted(&load(false), &load(true));
    assert!(c.contains("undefined") && c.contains("OutOfBounds"), "{}", c);
    // with 8 bytes declared dereferenceable it is proven
    let (mut f, mut g) = (load(false), load(true));
    for h in [&mut f, &mut g] {
        h.deref = vec![(h.params[0], 8)];
    }
    proved(&f, &g);
}

/// fn(a, b) -> integer for simplify: a diamond, identities, a slot round trip and a division
/// with its remainder
fn simplify_inputs() -> Vec<Func> {
    let mut out = Vec::new();
    // if a < b { b - a } else { a - b }, plus zero
    let mut f = Func::new("diamond".into(), 0);
    let (a, b) = (f.vreg(Cls::I), f.vreg(Cls::I));
    f.params = vec![a, b];
    f.rets = vec![Cls::I];
    for _ in 0..4 {
        f.block();
    }
    let (c, r, z, s) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    push(&mut f, 0, Inst::ICmp(Cond::Lt, false, c, a, b));
    f.blocks[0].term = Term::Branch(c, 1, 2);
    push(&mut f, 1, Inst::IBin(IOp::Sub, U64, r, b, a));
    f.blocks[1].term = Term::Jump(3);
    push(&mut f, 2, Inst::IBin(IOp::Sub, U64, r, a, b));
    f.blocks[2].term = Term::Jump(3);
    push(&mut f, 3, Inst::Iconst(z, 0));
    push(&mut f, 3, Inst::IBin(IOp::Add, U64, s, r, z));
    f.blocks[3].term = Term::Ret(vec![s]);
    f.verify().unwrap();
    out.push(f);
    // ((a + 3) - 3) ^ (b ^ b), (a << 2) >> 2 (u64) and a select on a known compare
    out.push(int_fn("identities", 2, |f, p| {
        let v: Vec<VReg> = (0..8).map(|_| f.vreg(Cls::I)).collect();
        push(f, 0, Inst::IBinI(IOp::Add, U64, v[0], p[0], 3));
        push(f, 0, Inst::IBinI(IOp::Sub, U64, v[1], v[0], 3));
        push(f, 0, Inst::IBin(IOp::Xor, U64, v[2], p[1], p[1]));
        push(f, 0, Inst::IBin(IOp::Xor, U64, v[3], v[1], v[2]));
        push(f, 0, Inst::IBinI(IOp::Shl, U64, v[4], v[3], 2));
        push(f, 0, Inst::IBinI(IOp::Shr, U64, v[5], v[4], 2));
        push(f, 0, Inst::ICmp(Cond::Eq, false, v[6], p[0], p[0]));
        push(f, 0, Inst::Sel(v[7], v[6], v[5], p[1]));
        v[7]
    }));
    // a stack slot written and read back
    let mut f = Func::new("slot".into(), 0);
    let (a, b) = (f.vreg(Cls::I), f.vreg(Cls::I));
    f.params = vec![a, b];
    f.rets = vec![Cls::I];
    f.block();
    let s = f.slot(16, 8);
    let (sa, x, y, r) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    push(&mut f, 0, Inst::SlotAddr(sa, s));
    push(&mut f, 0, Inst::Store(Mem::Int(8, false), sa, 0, a));
    push(&mut f, 0, Inst::Store(Mem::Int(4, false), sa, 8, b));
    push(&mut f, 0, Inst::Load(Mem::Int(8, false), x, sa, 0));
    push(&mut f, 0, Inst::Load(Mem::Int(4, true), y, sa, 8));
    push(&mut f, 0, Inst::IBin(IOp::Add, U64, r, x, y));
    f.blocks[0].term = Term::Ret(vec![r]);
    f.verify().unwrap();
    out.push(f);
    out.push(div_rem(I32, false));
    out.push(div_rem(U64, true));
    out
}

#[test]
fn simplify_proven() {
    let mut changed = 0;
    for f in simplify_inputs() {
        let mut g = f.clone();
        relax_backend::passes::simplify(&relax_session::Options::default(), &mut g, None, true, true);
        changed += (g.blocks.iter().map(|b| b.insts.len()).sum::<usize>() != f.blocks.iter().map(|b| b.insts.len()).sum::<usize>()) as usize;
        proved(&f, &g);
    }
    assert!(changed >= 3, "simplify changed only {} inputs", changed);
}

/// fn(a, b, d): d[0..32] = op(a[0..32], b[0..32]) as two 16-byte halves (tests/pair256.rs),
/// `d` not aliasing the inputs
fn pair_binop(op: VX) -> Func {
    let mut f = Func::new("pair_op".into(), 0);
    let (pa, pb, pd) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    f.params = vec![pa, pb, pd];
    f.noalias = vec![pd];
    f.block();
    let v: Vec<VReg> = (0..6).map(|_| f.vreg(Cls::V128)).collect();
    push(&mut f, 0, Inst::VLoad(v[0], pa, 0));
    push(&mut f, 0, Inst::VLoad(v[1], pa, 16));
    push(&mut f, 0, Inst::VLoad(v[2], pb, 0));
    push(&mut f, 0, Inst::VLoad(v[3], pb, 16));
    push(&mut f, 0, Inst::VX(op, v[4], v[0], v[2]));
    push(&mut f, 0, Inst::VX(op, v[5], v[1], v[3]));
    push(&mut f, 0, Inst::VStore(pd, 0, v[4]));
    push(&mut f, 0, Inst::VStore(pd, 16, v[5]));
    f.blocks[0].term = Term::Ret(vec![]);
    f.verify().unwrap();
    f
}

#[test]
fn pair256_proven() {
    let mut ops = vec![VX::And, VX::Or, VX::Xor, VX::AndNot];
    for w in [VW::S, VW::D] {
        for n in [NanBits::Host, NanBits::Intel] {
            ops.extend([VX::FAdd(w, n), VX::FSub(w, n), VX::FMul(w, n), VX::FDiv(w, n)]);
        }
        ops.extend([VX::FMinLt(w), VX::FMaxGt(w)]);
        for c in [Cond::Lt, Cond::Le, Cond::Gt, Cond::Ge, Cond::Eq, Cond::Ne] {
            ops.push(VX::FCmp(c, w));
        }
    }
    let caps = relax_backend::pair256::Caps { avx2: true, fma: true, ints: false };
    for op in ops {
        let f = pair_binop(op);
        let mut g = f.clone();
        assert!(relax_backend::pair256::pair256(&mut g, caps) && g.vregs.contains(&Cls::V256), "{op:?}: not fused");
        proved(&f, &g);
    }
    // halves crossed over: refuted
    let f = pair_binop(VX::FAdd(VW::S, NanBits::Host));
    let mut g = f.clone();
    let insts = &mut g.blocks[0].insts;
    let (Inst::VStore(_, o1, _), Inst::VStore(_, o2, _)) = (&insts[6], &insts[7]) else { panic!() };
    let (o1, o2) = (*o1, *o2);
    let Inst::VStore(_, o, _) = &mut insts[6] else { panic!() };
    *o = o2;
    let Inst::VStore(_, o, _) = &mut insts[7] else { panic!() };
    *o = o1;
    let c = verify_sem::verify_rir_equiv(&f, &g, budget());
    assert!(matches!(c, SemVerdict::Counterexample(_)), "{:?}", c);
}

/// fn(a, b, d): `lanes` lanes of `m` each, d[i] = op(a[i], b[i]) as scalar code (`vector`: one
/// vector op), `d` not aliasing the inputs
fn lanes_fn(m: Mem, cls: Cls, lanes: i32, scalar: impl Fn(VReg, VReg, VReg) -> Inst, vector: Option<VX>) -> Func {
    let mut f = Func::new("slp".into(), 0);
    let (pa, pb, pd) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    f.params = vec![pa, pb, pd];
    f.noalias = vec![pd];
    f.block();
    if let Some(op) = vector {
        let (x, y, z) = (f.vreg(Cls::V128), f.vreg(Cls::V128), f.vreg(Cls::V128));
        push(&mut f, 0, Inst::VLoad(x, pa, 0));
        push(&mut f, 0, Inst::VLoad(y, pb, 0));
        push(&mut f, 0, Inst::VX(op, z, x, y));
        push(&mut f, 0, Inst::VStore(pd, 0, z));
    } else {
        let size = 16 / lanes;
        for i in 0..lanes {
            let (x, y, z) = (f.vreg(cls), f.vreg(cls), f.vreg(cls));
            push(&mut f, 0, Inst::Load(m, x, pa, size * i));
            push(&mut f, 0, Inst::Load(m, y, pb, size * i));
            push(&mut f, 0, scalar(z, x, y));
            push(&mut f, 0, Inst::Store(m, pd, size * i, z));
        }
    }
    f.blocks[0].term = Term::Ret(vec![]);
    f.verify().unwrap();
    f
}

#[test]
fn slp_vector_forms_proven() {
    let fadd = |w: bool| move |z, x, y| Inst::FBin(FOp::Add, w, z, x, y);
    let fmul = |z, x, y| Inst::FBin(FOp::Mul, false, z, x, y);
    let iadd = |z, x, y| Inst::IBin(IOp::Add, I32, z, x, y);
    let cases: Vec<(Func, Func)> = vec![
        (lanes_fn(Mem::F32, Cls::F32, 4, fadd(false), None), lanes_fn(Mem::F32, Cls::F32, 4, fadd(false), Some(VX::FAdd(VW::S, NanBits::Host)))),
        (lanes_fn(Mem::F32, Cls::F32, 4, fmul, None), lanes_fn(Mem::F32, Cls::F32, 4, fmul, Some(VX::FMul(VW::S, NanBits::Host)))),
        (lanes_fn(Mem::F64, Cls::F64, 2, fadd(true), None), lanes_fn(Mem::F64, Cls::F64, 2, fadd(true), Some(VX::FAdd(VW::D, NanBits::Host)))),
        (lanes_fn(Mem::Int(4, true), Cls::I, 4, iadd, None), lanes_fn(Mem::Int(4, true), Cls::I, 4, iadd, Some(VX::Add(VW::S)))),
    ];
    for (f, g) in &cases {
        proved(f, g);
    }
    // the wrong lane op: refuted
    let f = lanes_fn(Mem::Int(4, true), Cls::I, 4, iadd, None);
    refuted(&f, &lanes_fn(Mem::Int(4, true), Cls::I, 4, iadd, Some(VX::Sub(VW::S))));
}

/// fn(n) -> 0 + 1 + .. + n-1: a loop whose step adds 1, or 2 then subtracts `back`
fn sum_loop(back: Option<i64>) -> Func {
    let mut f = Func::new("sum_loop".into(), 0);
    let n = f.vreg(Cls::I);
    f.params = vec![n];
    f.rets = vec![Cls::I];
    for _ in 0..4 {
        f.block();
    }
    let (i, s, c, t) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    push(&mut f, 0, Inst::Iconst(i, 0));
    push(&mut f, 0, Inst::Iconst(s, 0));
    f.blocks[0].term = Term::Jump(1);
    push(&mut f, 1, Inst::ICmp(Cond::Lt, false, c, i, n));
    f.blocks[1].term = Term::Branch(c, 2, 3);
    push(&mut f, 2, Inst::IBin(IOp::Add, U64, s, s, i));
    match back {
        None => push(&mut f, 2, Inst::IBinI(IOp::Add, U64, i, i, 1)),
        Some(k) => {
            push(&mut f, 2, Inst::IBinI(IOp::Add, U64, t, i, 2));
            push(&mut f, 2, Inst::IBinI(IOp::Sub, U64, i, t, k));
        }
    }
    f.blocks[2].term = Term::Jump(1);
    f.blocks[3].term = Term::Ret(vec![s]);
    f.verify().unwrap();
    f
}

#[test]
fn loops_checked_by_blocks() {
    proved(&sum_loop(None), &sum_loop(Some(1)));
    // a wrong step: a block counterexample may start where no run goes, so Unknown, not a panic
    let why = unknown(&sum_loop(None), &sum_loop(Some(0)), budget());
    assert!(why.contains("block"), "{}", why);
}

/// `f` with an unused constant more: not the same code, the same computation
fn touched(f: &Func) -> Func {
    let mut g = f.clone();
    let k = g.vreg(Cls::I);
    g.blocks[0].insts.insert(0, Inst::Iconst(k, 0));
    g.blocks[0].pos.insert(0, 0);
    g
}

fn calls() -> Func {
    int_fn("calls", 1, |f, p| {
        let r = f.vreg(Cls::I);
        push(f, 0, Inst::Call(Callee::Fn(3), vec![p[0]], vec![r]));
        r
    })
}

#[test]
fn unmodelled_code_is_unknown() {
    let call = calls();
    unknown(&call, &touched(&call), budget());
    let cpuid = int_fn("cpuid", 2, |f, p| {
        let r: [VReg; 4] = std::array::from_fn(|_| f.vreg(Cls::I));
        push(f, 0, Inst::Cpuid(r, p[0], p[1]));
        r[0]
    });
    unknown(&cpuid, &touched(&cpuid), budget());
    let atomic = int_fn("atomic", 2, |f, p| {
        let r = f.vreg(Cls::I);
        push(f, 0, Inst::AtomicRmw(RmwOp::Add, Mem::Int(8, false), AtomOrd::SeqCst, r, p[0], p[1]));
        r
    });
    unknown(&atomic, &touched(&atomic), budget());
    let sha = pair_binop(VX::X86Sha1Msg1);
    unknown(&sha, &touched(&sha), budget());
    // a proof past its budget
    let f = bit_op(BitOp::Clz);
    let mut g = f.clone();
    relax_backend::bitops::expand_bit_ops(&mut g, &|_| false);
    let tight = ProofBudget { max_aig_nodes: 64, ..budget() };
    unknown(&f, &g, tight);
}

#[test]
fn verify_sem_pass_counts_and_panics() {
    verify_sem::force_verify_sem();
    assert!(verify_sem::verify_sem_on());
    let call = calls();
    // (names the pipeline does not use share a row, which only this test counts in)
    let n = || verify_sem::pass_counts("touch");
    let start = n();
    verify_sem::verify_sem_pass("touch", &call, &call);
    assert_eq!(n(), start, "an unchanged function is no check");
    verify_sem::verify_sem_pass("touch", &call, &touched(&call));
    assert_eq!((n().proved, n().unknown), (start.proved, vec![("lift-refused", 1)]));
    verify_sem::verify_sem_pass("magic_div", &div_by(U64, 10), &int_fn("div_by", 1, |f, p| emit_udiv(f, p[0], 10, 0)));
    assert_eq!((n().proved, n().unknowns()), (start.proved + 1, 1));
    let cast = int_fn("narrow", 1, |f, p| {
        let d = f.vreg(Cls::I);
        push(f, 0, Inst::Conv(Conv::IntToInt(U16), d, p[0]));
        d
    });
    let mut bad = cast.clone();
    bad.blocks[0].insts[0] = Inst::Conv(Conv::IntToInt(U8), VReg(1), VReg(0));
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| verify_sem::verify_sem_pass("narrow_casts", &cast, &bad)));
    let msg = *r.expect_err("a wrong pass panics").downcast::<String>().unwrap();
    assert!(msg.contains("pass `narrow_casts`") && msg.contains("v0 = ") && msg.contains("before:\n") && msg.contains("after:\n"), "{}", msg);
    assert_eq!(n().counterexample, 1);
    assert!(verify_sem::summary().contains("verify_sem: pass=other proved=1 unknown=1 counterexample=1 lift-refused=1\n"), "{}", verify_sem::summary());
}

/// The null test of an in-bounds offset from a pointer that is not null (`slice.as_ptr().add(n)`
/// kept in an Option) folds only by both marks: without either, or with a second definition of
/// the offset, the fold is refuted
#[test]
fn non_null_offsets_are_assumed_as_marked() {
    let f = |base: bool, offset: bool, twice: bool, fold: bool| {
        let mut f = int_fn("offset", 2, |f, p| {
            let (x, q, r) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            push(f, 0, Inst::Load(Mem::Int(8, false), x, p[0], 0));
            if twice {
                push(f, 0, Inst::Iconst(q, 1));
            }
            push(f, 0, Inst::IBin(IOp::Add, U64, q, x, p[1]));
            push(f, 0, if fold { Inst::Iconst(r, 1) } else { Inst::ICmpI(Cond::Ne, false, r, q, 0) });
            f.nonnull = [(base, x), (offset, q)].iter().filter(|m| m.0).map(|m| m.1).collect();
            r
        });
        f.deref = vec![(f.params[0], 8)];
        f
    };
    proved(&f(true, true, false, false), &f(true, true, false, true));
    for (base, offset, twice) in [(true, false, false), (false, true, false), (true, true, true)] {
        refuted(&f(base, offset, twice, false), &f(base, offset, twice, true));
    }
    // the pass folds exactly the one the prover accepts
    for (base, offset, twice) in [(true, true, false), (true, false, false), (false, true, false), (true, true, true)] {
        assert_eq!(relax_backend::passes::fold_nonnull(&mut f(base, offset, twice, false)), base && offset && !twice);
    }
    // a parameter: by its own mark, or as a reference to however many bytes
    let test = int_fn("param", 1, |f, p| {
        let r = f.vreg(Cls::I);
        push(f, 0, Inst::ICmpI(Cond::Eq, false, r, p[0], 0));
        r
    });
    let never = int_fn("param", 1, |f, _| konst(f, 0, 0));
    refuted(&test, &never);
    let (mut marked, mut reference) = (test.clone(), test);
    marked.nonnull = vec![VReg(0)];
    reference.deref = vec![(VReg(0), 0)];
    proved(&marked, &never);
    proved(&reference, &never);
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn pick(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// `n` random integer instructions over `vals` into block `b`, each result appended
fn random_insts(f: &mut Func, b: u32, vals: &mut Vec<VReg>, rng: &mut Rng, n: usize) {
    let tys = [U64, I64, U32, I32, U8, I16];
    let bin = [IOp::Add, IOp::Sub, IOp::Mul, IOp::And, IOp::Or, IOp::Xor, IOp::Shl, IOp::Shr];
    let conds = [Cond::Eq, Cond::Ne, Cond::Lt, Cond::Le, Cond::Gt, Cond::Ge];
    for _ in 0..n {
        let (x, y, z) = (vals[rng.pick(vals.len())], vals[rng.pick(vals.len())], vals[rng.pick(vals.len())]);
        let it = tys[rng.pick(tys.len())];
        let d = f.vreg(Cls::I);
        let k = [0, 1, 2, 3, 7, 31, 63, 255, -1, -8, 1000][rng.pick(11)];
        let i = match rng.pick(12) {
            0 | 1 => Inst::IBin(bin[rng.pick(bin.len())], it, d, x, y),
            2 => Inst::IBinI(bin[rng.pick(bin.len())], it, d, x, k),
            3 => Inst::IBinI([IOp::Div, IOp::Rem][rng.pick(2)], it, d, x, [3, 7, 10, -3, 1000][rng.pick(5)]),
            4 => Inst::IBin([IOp::Div, IOp::Rem][rng.pick(2)], it, d, x, y),
            5 => Inst::IBit([BitOp::Popcnt, BitOp::Clz, BitOp::Ctz, BitOp::Bswap, BitOp::Rev][rng.pick(5)], d, x),
            6 => Inst::ICmp(conds[rng.pick(6)], rng.pick(2) == 1, d, x, y),
            7 => Inst::ICmpI(conds[rng.pick(6)], rng.pick(2) == 1, d, x, k),
            8 => Inst::Sel(d, x, y, z),
            9 => Inst::INeg(it, d, x),
            10 => Inst::Conv(Conv::IntToInt(it), d, x),
            _ => Inst::IBin(IOp::MulHi, if rng.pick(2) == 1 { I64 } else { U64 }, d, x, y),
        };
        push(f, b, i);
        vals.push(d);
    }
}

/// A random function of three integers: straight-line arithmetic, half of them around a diamond
fn random_fn(rng: &mut Rng, k: usize) -> Func {
    let mut f = Func::new(format!("random{}", k), 0);
    let p: Vec<VReg> = (0..3).map(|_| f.vreg(Cls::I)).collect();
    f.params = p.clone();
    f.rets = vec![Cls::I];
    f.block();
    let mut vals = p;
    random_insts(&mut f, 0, &mut vals, rng, 6);
    if rng.pick(2) == 0 {
        let r = *vals.last().unwrap();
        f.blocks[0].term = Term::Ret(vec![r]);
    } else {
        for _ in 0..3 {
            f.block();
        }
        let (c, r) = (*vals.last().unwrap(), f.vreg(Cls::I));
        f.blocks[0].term = Term::Branch(c, 1, 2);
        for b in [1, 2] {
            let mut arm = vals.clone();
            random_insts(&mut f, b, &mut arm, rng, 3);
            push(&mut f, b, Inst::Mov(r, *arm.last().unwrap()));
            f.blocks[b as usize].term = Term::Jump(3);
        }
        let mut tail = vals.clone();
        tail.push(r);
        random_insts(&mut f, 3, &mut tail, rng, 2);
        f.blocks[3].term = Term::Ret(vec![*tail.last().unwrap()]);
    }
    f.verify().unwrap();
    f
}

#[test]
fn correct_passes_never_refuted() {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let (mut proved, mut total) = (0, 0);
    for k in 0..8 {
        let f = random_fn(&mut rng, k);
        for pass in 0..3 {
            let mut g = f.clone();
            match pass {
                0 => relax_backend::passes::simplify(&relax_session::Options::default(), &mut g, None, true, true),
                1 => {
                    relax_backend::passes::div_rem_pairs(&mut g);
                }
                _ => relax_backend::bitops::expand_bit_ops(&mut g, &|_| false),
            }
            let (v, why) = verify_sem::explain_rir_equiv(&f, &g, budget());
            match v {
                SemVerdict::Counterexample(c) => panic!("pass {} refuted: {}\nbefore:\n{}after:\n{}", pass, c, f.dump(), g.dump()),
                // the lift and the reference evaluator disagree: a lift bug
                SemVerdict::Unknown(verify_sem::NOT_CONFIRMED) => panic!("pass {}: {}\nbefore:\n{}after:\n{}", pass, why, f.dump(), g.dump()),
                SemVerdict::Proved => proved += 1,
                SemVerdict::Unknown(_) => {}
            }
            total += 1;
        }
    }
    assert!(proved * 10 >= total * 9, "only {} of {} proven", proved, total);
}
