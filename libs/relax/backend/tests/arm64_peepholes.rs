//! ARM64 copies merged into their definition (arm64.rs: merge_copies_cow), narrow immediates and
//! narrow right shifts: results must equal Rust's and the redundant instructions must be gone.
#![cfg(all(target_arch = "aarch64", unix))]
use relax_backend::{exec::Code, rir::*};

const I8: IntTy = IntTy { bits: 8, signed: true };
const U8: IntTy = IntTy { bits: 8, signed: false };
const I16: IntTy = IntTy { bits: 16, signed: true };
const U16: IntTy = IntTy { bits: 16, signed: false };
const I32: IntTy = IntTy { bits: 32, signed: true };

type Run = extern "C" fn(u64, u64, *mut u64) -> u64;

/// One block over (x, y, p) and `N` fresh values, returning `ret`.
fn body<const N: usize>(build: impl Fn([VReg; 3], [VReg; N], &mut OpPool) -> (Vec<Inst>, VReg)) -> Func {
    let mut f = Func::new("arm64_peepholes".into(), 0);
    let params = [f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I)];
    f.set_params(params);
    f.set_rets([Cls::I]);
    let b = f.block();
    let v = std::array::from_fn(|_| f.vreg(Cls::I));
    let (insts, ret) = build(params, v, &mut f.ops);
    for i in insts {
        f.blocks.at_mut(b as usize).push(i, 0);
    }
    f.blocks[b as usize].term = Term::Ret1(ret);
    f.verify().unwrap();
    f
}

fn compile(f: &Func, opt: &[&str]) -> Compiled {
    let mut options = relax_session::Options::default();
    options.opt = ["+checkra"].iter().chain(opt).map(|o| o.to_string()).collect();
    relax_backend::arm64::compile(&options, f, &relax_backend::arm64::Env::standalone(true)).unwrap()
}

fn words(f: &Func) -> Vec<u32> {
    let c = compile(f, &[]);
    c.code[..c.text_len as usize].chunks_exact(4).map(|w| u32::from_le_bytes(w.try_into().unwrap())).collect()
}

/// Runs f on edge and mixed values against `want` (result, word stored at p), and returns its code.
fn check(f: &Func, want: impl Fn(u64, u64) -> (u64, u64)) -> Vec<u32> {
    let w = words(f);
    let bytes: Vec<u8> = w.iter().flat_map(|w| w.to_le_bytes()).collect();
    let code = Code::new(&bytes).unwrap();
    let run: Run = unsafe { std::mem::transmute(code.ptr()) };
    let mut values = vec![0, 1, 2, 31, 32, 63, 0x7f, 0x80, 0xff, 0x7fff, 0x8000, 0x7fff_ffff, 0x8000_0000, 0xffff_ffff, 1 << 63, u64::MAX, 8191, 8192, 0x2_0000, 0x1_0000_0000, 1 << 62];
    let mut s = 0x9e37_79b9_7f4a_7c15u64;
    for _ in 0..48 {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        values.push(s);
    }
    for &x in &values {
        for &y in &values {
            let mut cell = 0;
            let got = run(x, y, &mut cell);
            assert_eq!((got, cell), want(x, y), "x {x:#x} y {y:#x}");
        }
    }
    w
}

/// Instructions equal to `op` under `mask`.
fn count(w: &[u32], mask: u32, op: u32) -> usize {
    w.iter().filter(|&&i| i & mask == op).count()
}
/// ubfm / sbfm: shifts by a constant, extensions and field extractions.
fn bitfields(w: &[u32]) -> usize {
    count(w, 0x1f80_0000, 0x1300_0000)
}

#[test]
fn narrow_right_shifts_stay_extended() {
    for it in [I8, U8, I16, I32] {
        for k in [1, 5, i64::from(it.bits) - 1] {
            let f = body(|[x, y, p], [a, s, b, n, t], _| {
                (
                    vec![
                        Inst::Conv(Conv::IntToInt(it), a, x),
                        Inst::IBinI(IOp::Shr, it, s, a, k),
                        Inst::Store(Mem::Int(8, false), p, 0, s),
                        Inst::Conv(Conv::IntToInt(it), b, y),
                        Inst::IBinI(IOp::And, U64, n, x, 7),
                        Inst::IBin(IOp::Shr, it, t, b, n),
                    ],
                    t,
                )
            });
            let cast = |v: u64| if it.signed { ((v << (64 - it.bits)) as i64 >> (64 - it.bits)) as u64 } else { v << (64 - it.bits) >> (64 - it.bits) };
            let shr = |v: u64, n: u64| if it.signed { (cast(v) as i64 >> n) as u64 } else { cast(v) >> n };
            let w = check(&f, |x, y| (shr(y, x & 7), shr(x, k as u64)));
            // the two casts and the constant shift
            assert!(bitfields(&w) <= 3, "{w:08x?}");
        }
    }
}

/// A shift of a value that is not its type's extension: 64 bits shifted, then extended.
#[test]
fn narrow_right_shifts_extend_other_operands() {
    for it in [I8, U8, I16, U16, I32] {
        let wide = 64 - i64::from(it.bits);
        let up = wide as u32;
        let ext = |v: u64| if it.signed { ((v << up) as i64 >> up) as u64 } else { v << up >> up };
        let shr = |v: u64, n: u64| ext(if it.signed { (v as i64 >> n) as u64 } else { v >> n });
        for k in [1, i64::from(it.bits) - 1, wide - 1, wide, 63] {
            let by_const = body(|[x, y, p], [s], _| (vec![Inst::IBinI(IOp::Shr, it, s, x, k), Inst::Store(Mem::Int(8, false), p, 0, y)], s));
            let w = check(&by_const, |x, y| (shr(x, k as u64), y));
            assert_eq!(bitfields(&w), 1 + usize::from(k < wide), "{it:?} >> {k}: {w:08x?}");
        }
        let by_value = body(|[x, y, p], [n, s], _| {
            (vec![Inst::IBinI(IOp::And, U64, n, y, 63), Inst::IBin(IOp::Shr, it, s, x, n), Inst::Store(Mem::Int(8, false), p, 0, y)], s)
        });
        check(&by_value, |x, y| (shr(x, y & 63), y));
    }
}

#[test]
fn narrow_bitwise_immediates() {
    for (op, k) in [(IOp::Xor, 1), (IOp::Or, 0x70), (IOp::And, -2), (IOp::Xor, -128), (IOp::Or, 5)] {
        let f = body(|[x, y, p], [a, r], _| {
            (vec![Inst::Conv(Conv::IntToInt(I8), a, x), Inst::IBinI(op, I8, r, a, k), Inst::Store(Mem::Int(8, false), p, 0, y)], r)
        });
        let w = check(&f, |x, y| {
            let a = x as i8 as i64;
            ((match op { IOp::Xor => a ^ k, IOp::Or => a | k, _ => a & k }) as u64, y)
        });
        // movz / movn: only 5 has no immediate form
        assert_eq!(count(&w, 0x1f80_0000, 0x1280_0000), usize::from(k == 5), "{w:08x?}");
    }
}

#[test]
fn copies_merge_into_their_definition() {
    let read = |p, b| Inst::Store(Mem::Int(8, false), p, 0, b);
    let copied = body(|[x, y, p], [a, b], _| (vec![Inst::Mov(b, y), Inst::IBin(IOp::Add, U64, a, b, x), Inst::Mov(b, a), read(p, b)], b));
    let merged = body(|[x, y, p], [_, b], _| (vec![Inst::Mov(b, y), Inst::IBin(IOp::Add, U64, b, b, x), read(p, b)], b));
    let sum = |x: u64, y: u64| (x.wrapping_add(y), x.wrapping_add(y));
    assert_eq!(check(&copied, sum), check(&merged, sum));
    // read between the operation and the copy, b keeps its old value there
    let early = body(|[x, y, p], [a, b], _| (vec![Inst::Mov(b, y), Inst::IBin(IOp::Add, U64, a, b, x), read(p, b), Inst::Mov(b, a)], b));
    check(&early, |x, y| (x.wrapping_add(y), y));
}

/// `x = x <= 8191` compares with 8192: a select on it after its value was made takes that condition.
#[test]
fn a_merged_compare_and_its_select_agree() {
    let f = body(|[x, y, p], [a, z, r], _| {
        (vec![Inst::Iconst(z, 77), Inst::ICmpI(Cond::Le, false, a, x, 8191), Inst::Mov(x, a), Inst::Sel(r, x, y, z), Inst::Store(Mem::Int(8, false), p, 0, x)], r)
    });
    check(&f, |x, y| if x <= 8191 { (y, 1) } else { (77, 0) });
}

/// `b = b + x`, then a branch on the overflow of `b + x` with the new b: another addition.
#[test]
fn a_merged_add_is_not_its_branches_overflow() {
    let mut f = body(|[x, y, p], [a], _| (vec![Inst::Store(Mem::Int(8, false), p, 0, x), Inst::IBin(IOp::Add, U64, a, y, x), Inst::Mov(y, a)], y));
    let [x, y] = [f.params[0].vreg, f.params[1].vreg];
    let overflow = f.ops.new_cmp(Cmp::O(IOp::Add, U64, y, x));
    for k in [1, 0] {
        let (b, r) = (f.block(), f.vreg(Cls::I));
        f.blocks.at_mut(b as usize).push(Inst::Iconst(r, k), 0);
        f.blocks[b as usize].term = Term::Ret1(r);
    }
    f.blocks[0].term = Term::BranchCmp(overflow, 1, 2);
    f.verify().unwrap();
    check(&f, |x, y| ((x.wrapping_add(y) as i64).checked_add(x as i64).is_none() as u64, x));
}

/// At a call between an operation and the copy of its result, a named local keeps the value the
/// source gives it there.
#[test]
fn copies_of_named_locals_stay_across_calls() {
    // (a and b, after the three parameters)
    for named in [VReg(3), VReg(4)] {
        let mut f = body(|[x, y, p], [a, b], ops| {
            let call = ops.call(Callee::Host(Sym::new(1)), [], []);
            (vec![Inst::Mov(b, y), Inst::Store(Mem::Int(8, false), p, 0, b), Inst::IBin(IOp::Add, U64, a, x, y), call, Inst::Mov(b, a)], b)
        });
        f.aux_mut().dbg.push(DbgVar { ctx: 0, local: 0, loc: DbgLoc::Regs(vec![named]), k: Vec::new() });
        assert_eq!(compile(&f, &[]).pc_map, compile(&f, &["-a64copy"]).pc_map, "{named:?}");
    }
}

/// `a = op; b = a; call(); return b`: the copy is what tells the debugger where a named a is at the
/// call.
#[test]
fn a_named_source_keeps_its_location_after_the_copy() {
    let mut f = body(|[x, y, _], [a, b], ops| {
        let call = ops.call(Callee::Host(Sym::new(1)), [], []);
        (vec![Inst::IBin(IOp::Add, U64, a, x, y), Inst::Mov(b, a), call], b)
    });
    let unnamed = compile(&f, &["-a64copy"]).pc_map;
    f.aux_mut().dbg.push(DbgVar { ctx: 0, local: 0, loc: DbgLoc::Regs(vec![VReg(3)]), k: Vec::new() });
    let (merged, kept) = (compile(&f, &[]), compile(&f, &["-a64copy"]));
    assert_ne!(kept.pc_map, unnamed, "a has a location at the call");
    assert_eq!((merged.code, merged.pc_map), (kept.code, kept.pc_map));
}
