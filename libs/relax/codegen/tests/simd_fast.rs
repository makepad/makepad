//! The simd(fast) contract is local to a function. In particular AVX2 does
//! not imply FMA3, and a clobbered factor cannot be read again at the add.
use relax_backend::rir::*;
use relax_base::hints::RelaxHints;
use relax_codegen::loops::vectorize_reductions;
use relax_session::Options;

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[test]
fn min_max_preserves_nan_fallback_and_zero_ties_at_operand_width() {
    use relax_backend::standalone::{emit, Alloc};
    use relax_codegen::opt::min_max_non_nan;

    let options = Options::default();
    for wide in [false, true] {
        let cls = if wide { Cls::F64 } else { Cls::F32 };
        let mem = if wide { Mem::F64 } else { Mem::F32 };
        let bytes = if wide { 8 } else { 4 };
        let bits = |v: f64| if wide { v.to_bits() } else { u64::from((v as f32).to_bits()) };
        let largest = if wide { f64::MAX.to_bits() } else { u64::from(f32::MAX.to_bits()) };
        for op in [FOp::Min, FOp::Max] {
            let mut f = Func::new("min_max_edges".into(), 0);
            let [lhs, rhs, max, two, zero, neg, sum, product, diff, root, signed_zero] =
                std::array::from_fn(|_| f.vreg(cls));
            let output = f.vreg(Cls::I);
            f.params.extend([output, lhs, rhs]);
            f.block();
            f.blocks[0].insts.extend([
                Inst::Fconst(max, largest, wide),
                Inst::Fconst(two, bits(2.0), wide),
                Inst::Fconst(zero, bits(0.0), wide),
                Inst::Fconst(neg, bits(-1.0), wide),
                Inst::FBin(FOp::Add, wide, sum, max, max),
                Inst::FBin(FOp::Mul, wide, product, max, two),
                Inst::FBin(FOp::Sub, wide, diff, sum, product),
                Inst::FUnary(FUn::Sqrt, wide, root, neg),
                Inst::FBin(FOp::Mul, wide, signed_zero, rhs, zero),
            ]);
            for (index, operand) in [diff, root, rhs, signed_zero].into_iter().enumerate() {
                let result = f.vreg(cls);
                f.blocks[0].insts.extend([
                    Inst::FBin(op, wide, result, lhs, operand),
                    Inst::Store(mem, output, index as i32 * bytes, result),
                ]);
            }
            let block = &mut f.blocks[0];
            block.term = Term::Ret(vec![]);
            block.pos.resize(block.insts.len(), 0);
            min_max_non_nan(&options, &mut f);
            f.verify().unwrap();
            let code = emit(&options, &f, Alloc::Thorough, &|_| None).unwrap();
            macro_rules! check {
                ($float:ty) => {{
                    let run: relax_backend::host_fn_ptr!(fn(*mut $float, $float, $float)) =
                        unsafe { std::mem::transmute(code.code.ptr()) };
                    let mut out = [0.0; 4];
                    unsafe { run(out.as_mut_ptr(), 1.5, <$float>::NAN) };
                    assert_eq!(out, [1.5; 4], "{op:?} must select its numeric operand");
                    unsafe { run(out.as_mut_ptr(), <$float>::NAN, -2.0) };
                    assert!(out[0].is_nan() && out[1].is_nan(), "overflow difference and negative sqrt");
                    assert_eq!(out[2], -2.0);
                    assert_eq!(out[3].to_bits(), (-0.0 as $float).to_bits());
                    for (left, right) in [(0.0, -0.0), (-0.0, 0.0)] {
                        unsafe { run(out.as_mut_ptr(), left, right) };
                        let tie: $float = if cfg!(target_arch = "x86_64") {
                            right
                        } else if op == FOp::Min {
                            -0.0
                        } else {
                            0.0
                        };
                        assert_eq!(out.map(<$float>::to_bits), [left, left, tie, tie].map(<$float>::to_bits));
                    }
                }};
            }
            if wide { check!(f64); } else { check!(f32); }
        }
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[test]
fn packed_trees_read_the_current_scalar_across_stores_and_backedges() {
    use relax_backend::standalone::{emit, Alloc};

    let options = Options::default();
    let mut f = Func::new("packed_loop".into(), 0);
    let [out, remaining] = std::array::from_fn(|_| f.vreg(Cls::I));
    let [x, y, scale, next] = std::array::from_fn(|_| f.vreg(Cls::F64));
    f.params.extend([out, x, y, scale, next]);
    for _ in 0..3 { f.block(); }
    f.blocks[0].insts.push(Inst::Iconst(remaining, 2));
    f.blocks[0].term = Term::Jump(1);
    for offset in [0, 8] {
        let mut roots = [x, y];
        for root in &mut roots {
            // Eleven operations amortize the packer's two lane extracts and input broadcasts.
            for _ in 0..11 {
                let dst = f.vreg(Cls::F64);
                f.blocks[1].insts.push(Inst::FBin(FOp::Mul, true, dst, *root, scale));
                *root = dst;
            }
        }
        let result = f.vreg(Cls::F64);
        f.blocks[1].insts.extend([
            Inst::FBin(FOp::Sub, true, result, roots[0], roots[1]),
            Inst::Store(Mem::F64, out, offset, result),
        ]);
        if offset == 0 { f.blocks[1].insts.push(Inst::Mov(scale, next)); }
    }
    f.blocks[1].insts.extend([
        Inst::IBinI(IOp::Add, U64, out, out, 16),
        Inst::IBinI(IOp::Sub, U64, remaining, remaining, 1),
    ]);
    f.blocks[1].term = Term::Branch(remaining, 1, 2);
    f.blocks[2].term = Term::Ret(vec![]);
    for block in &mut f.blocks { block.pos.resize(block.insts.len(), 0); }
    vectorize_reductions(&options, &mut f);
    f.verify().unwrap();
    assert!(f.blocks[1].insts.iter().any(|i| matches!(i, Inst::VX(VX::FMul(VW::D, _), ..))));
    let code = emit(&options, &f, Alloc::Thorough, &|_| None).unwrap();
    let run: relax_backend::host_fn_ptr!(fn(*mut f64, f64, f64, f64, f64)) =
        unsafe { std::mem::transmute(code.code.ptr()) };
    let mut out = [0.0; 4];
    unsafe { run(out.as_mut_ptr(), 3.0, 2.0, 2.0, 1.0) };
    assert_eq!(out, [2048.0, 1.0, 1.0, 1.0], "the second tree and the next iteration use the replacement scale");
}

#[test]
fn contract_only_with_permission_hardware_and_live_factors() {
    for (target, fast, fma, avx, clobber, expect) in [
        ("x86_64-unknown-linux-gnu", false, true, true, false, false),
        ("x86_64-unknown-linux-gnu", true, false, true, false, false),
        ("x86_64-unknown-linux-gnu", true, true, false, false, false),
        ("x86_64-unknown-linux-gnu", true, true, true, true, false),
        ("x86_64-unknown-linux-gnu", true, true, true, false, true),
        ("aarch64-apple-darwin", true, false, false, false, true),
    ] {
        let mut opts = Options::default();
        opts.target = target.into();
        opts.cpu.avx2 = true;
        opts.cpu.avx = avx;
        opts.cpu.fma = fma;
        for (vector, cls) in [(false, Cls::F64), (true, Cls::V128)] {
            for (op, reverse, signs) in
                [(FOp::Add, false, (false, false)), (FOp::Sub, false, (false, true)), (FOp::Sub, true, (true, false))]
            {
                let mut f = Func::new("product".into(), 0);
                if fast {
                    f.hints = RelaxHints::SIMD_FAST;
                }
                let [a, b, c, t, d] = std::array::from_fn(|_| f.vreg(cls));
                f.params = vec![a, b, c];
                f.rets = vec![cls];
                f.block();
                let block = &mut f.blocks[0];
                let bin = |op, d, x, y| {
                    if vector {
                        let v = match op {
                            FOp::Mul => VX::FMul(VW::D, NanBits::Host),
                            FOp::Add => VX::FAdd(VW::D, NanBits::Host),
                            _ => VX::FSub(VW::D, NanBits::Host),
                        };
                        Inst::VX(v, d, x, y)
                    } else {
                        Inst::FBin(op, true, d, x, y)
                    }
                };
                block.insts.push(bin(FOp::Mul, t, a, b));
                if clobber {
                    block.insts.push(Inst::Mov(a, c));
                }
                let (x, y) = if reverse { (c, t) } else { (t, c) };
                block.insts.push(bin(op, d, x, y));
                block.pos.resize(block.insts.len(), 0);
                block.term = Term::Ret(vec![d]);
                vectorize_reductions(&opts, &mut f);
                f.verify().unwrap();
                let got = f.blocks[0].insts.iter().find_map(|i| match i {
                    Inst::VFma(np, na, false, true, _, _, _, _) if vector => Some((*np, *na)),
                    Inst::FMulAdd(np, na, true, _, _, _, _) if !vector => Some((*np, *na)),
                    _ => None,
                });
                if expect {
                    assert!(
                        !f.blocks[0]
                            .insts
                            .iter()
                            .any(|i| matches!(i, Inst::FBin(FOp::Mul, ..) | Inst::VX(VX::FMul(..), ..))),
                        "redundant multiply"
                    );
                }
                assert_eq!(got, expect.then_some(signs), "{target} {fast} {fma} {avx} {clobber} {vector}");
            }
        }
    }
}

#[test]
fn folds_require_hint_and_reciprocals_normal_at_operand_width() {
    for double in [false, true] {
        let cls = if double { Cls::F64 } else { Cls::F32 };
        let bits = |n: f64| if double { n.to_bits() } else { (n as f32).to_bits() as u64 };
        let largest = if double { f64::MAX } else { f32::MAX as f64 };
        for fast in [false, true] {
            let mut f = Func::new("folds".into(), 0);
            if fast {
                f.hints = RelaxHints::SIMD_FAST;
            }
            let x = f.vreg(cls);
            f.params.push(x);
            f.block();
            let mut ret = Vec::new();
            for c in [-3.0, 0.0, f64::INFINITY, f64::NAN, largest] {
                let k = f.vreg(cls);
                let d = f.vreg(cls);
                f.blocks[0].insts.extend([Inst::Fconst(k, bits(c), double), Inst::FBin(FOp::Div, double, d, x, k)]);
                ret.push(d);
            }
            let zero = f.vreg(cls);
            let one = f.vreg(cls);
            f.blocks[0].insts.extend([Inst::Fconst(zero, 0, double), Inst::Fconst(one, bits(1.0), double)]);
            for (op, l, r) in
                [(FOp::Add, zero, x), (FOp::Sub, x, zero), (FOp::Sub, x, x), (FOp::Mul, x, zero), (FOp::Mul, one, x)]
            {
                let d = f.vreg(cls);
                f.blocks[0].insts.push(Inst::FBin(op, double, d, l, r));
                ret.push(d);
            }
            f.rets = vec![cls; ret.len()];
            let b = &mut f.blocks[0];
            b.pos.resize(b.insts.len(), 0);
            b.term = Term::Ret(ret.clone());
            vectorize_reductions(&Options::default(), &mut f);
            f.verify().unwrap();
            let mut ops = f.blocks[0].insts.iter().filter_map(|i| if let Inst::FBin(op, ..) = i { Some(*op) } else { None });
            assert_eq!(ops.next(), Some(if fast { FOp::Mul } else { FOp::Div }));
            assert_eq!(ops.filter(|op| *op == FOp::Div).count(), 4);
            for (j, &d) in ret[5..].iter().enumerate() {
                assert!(f.blocks[0].insts.iter().any(|i| match i {
                    Inst::FBin(_, _, to, ..) => !fast && d == *to,
                    Inst::Mov(to, from) => fast && d == *to && x == *from && matches!(j, 0 | 1 | 4),
                    Inst::Fconst(to, 0, _) => fast && d == *to && matches!(j, 2 | 3),
                    _ => false,
                }));
            }
        }
    }
}

/// Two independent reductions over the same input, or a prefix sum feeding
/// the second reduction. Only the first shape may run lanes in parallel.
#[test]
fn reduction_requires_independence_and_keeps_the_unfused_simd_fallback() {
    for double in [false, true] {
        let float = if double { Cls::F64 } else { Cls::F32 };
        for (fast, dependent, fma) in [(true, false, true), (true, false, false), (true, true, true), (false, false, true)] {
            let mut opts = Options::default();
            opts.target = "x86_64-unknown-linux-gnu".into();
            opts.cpu.avx = true;
            opts.cpu.avx2 = true;
            opts.cpu.fma = fma;
            let mut f = Func::new("sums".into(), 0);
            if fast {
                f.hints = RelaxHints::SIMD_FAST;
            }
            let [base, n, i, off, addr, enter, more] = std::array::from_fn(|_| f.vreg(Cls::I));
            let [sum, energy, x, square] = std::array::from_fn(|_| f.vreg(float));
            f.params = vec![base, n, sum, energy];
            f.rets = vec![float, float];
            for _ in 0..3 {
                f.block();
            }
            f.blocks[0].insts = vec![Inst::Iconst(i, 0), Inst::ICmp(Cond::Lt, false, enter, i, n)];
            f.blocks[0].term = Term::Branch(enter, 1, 2);
            let factor = if dependent { sum } else { x };
            f.blocks[1].insts = vec![
                Inst::IBinI(IOp::Shl, U64, off, i, if double { 3 } else { 2 }),
                Inst::IBin(IOp::Add, U64, addr, base, off),
                Inst::Load(if double { Mem::F64 } else { Mem::F32 }, x, addr, 0),
                Inst::FBin(FOp::Add, double, sum, sum, x),
                Inst::FBin(FOp::Mul, double, square, factor, x),
                Inst::FBin(FOp::Add, double, energy, energy, square),
                Inst::IBinI(IOp::Add, U64, i, i, 1),
                Inst::ICmp(Cond::Lt, false, more, i, n),
            ];
            f.blocks[1].term = Term::Branch(more, 1, 2);
            f.blocks[2].term = Term::Ret(vec![sum, energy]);
            for b in &mut f.blocks {
                b.pos.resize(b.insts.len(), 0);
            }
            if fast && !dependent {
                let mut single = f.clone();
                single.blocks[1].insts.remove(3); // keep only the sum of squares
                single.blocks[1].pos.pop();
                vectorize_reductions(&opts, &mut single);
                single.verify().unwrap();
                let updates = |b: &Block| {
                    b.insts.iter().filter_map(|i| match i {
                        Inst::VFma(_, _, _, _, acc, _, _, old) if acc == old => Some(*acc),
                        Inst::VX(VX::FAdd(_, _), acc, old, _) if acc == old => Some(*acc),
                        _ => None,
                    }).collect::<std::collections::HashSet<_>>().len()
                };
                assert!(single.blocks.iter().enumerate().any(|(j, b)| {
                    b.term.succs().any(|t| t == j as u32) && updates(b) == 4
                }), "single reduction needs four independent accumulators");
            }
            vectorize_reductions(&opts, &mut f);
            f.verify().unwrap();
            let any = |test: fn(&Inst) -> bool| f.blocks.iter().flat_map(|b| &b.insts).any(test);
            let wide = fast && !dependent;
            assert_eq!(any(|i| matches!(i, Inst::VFma(..))), wide && fma);
            assert_eq!(any(|i| matches!(i, Inst::VX(VX::FMul(..), ..))), wide && !fma);
            assert_eq!(any(|i| matches!(i, Inst::VLoad(..))), wide);
        }
    }
}

#[test]
fn minmax_select_uses_the_values_compared_at_the_branch() {
    for fast in [false, true] {
        for reverse in [false, true] {
            for clobber in [false, true] {
                let mut f = Func::new("select".into(), 0);
                if fast {
                    f.hints = RelaxHints::SIMD_FAST;
                }
                let [a, b, replacement, d] = std::array::from_fn(|_| f.vreg(Cls::F64));
                let cond = f.vreg(Cls::I);
                f.params = vec![a, b, replacement];
                f.rets = vec![Cls::F64];
                f.block();
                let block = &mut f.blocks[0];
                block.insts.push(Inst::FCmp(Cond::Lt, true, cond, a, b));
                if clobber {
                    block.insts.push(Inst::Mov(a, replacement));
                }
                let (t, e) = if reverse { (b, a) } else { (a, b) };
                block.insts.push(Inst::Sel(d, cond, t, e));
                block.pos.resize(block.insts.len(), 0);
                block.term = Term::Ret(vec![d]);
                vectorize_reductions(&Options::default(), &mut f);
                f.verify().unwrap();
                let op = if reverse { FOp::MaxGt } else { FOp::MinLt };
                assert_eq!(f.blocks[0].insts.contains(&Inst::FBin(op, true, d, t, e)), fast && !clobber);
            }
        }
    }
}

/// `fn(out: *mut f64, input: *const f64, fresh: f64)`: a 24-byte stack point `p` filled from
/// `input`, and two results stored to a second slot `n` (then to `out`), each the difference of
/// two 16-step chains over `p`'s fields: the lanes start from `p[0]` and `p[2]` and take
/// `* p[1]`, `+ p[2]`, `* p[1]`, `+ 0.0` in turn, so a packed tree broadcasts `p[1]`, `p[2]`
/// and zero. With `rewrite`, `p[1] = fresh` between the two results.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
fn two_trees_over_a_point(rewrite: bool) -> Func {
    let mut f = Func::new("two_trees".into(), 0);
    let [out, input, pa, na] = std::array::from_fn(|_| f.vreg(Cls::I));
    let [fresh, zero] = std::array::from_fn(|_| f.vreg(Cls::F64));
    f.params.extend([out, input, fresh]);
    let (p, n) = (f.slot(24, 8), f.slot(24, 8));
    f.block();
    f.blocks[0].insts.extend([Inst::SlotAddr(pa, p), Inst::SlotAddr(na, n), Inst::Fconst(zero, 0, true)]);
    for k in 0..3 {
        let t = f.vreg(Cls::F64);
        f.blocks[0].insts.extend([Inst::Load(Mem::F64, t, input, 8 * k), Inst::Store(Mem::F64, pa, 8 * k, t)]);
    }
    for j in 0..2 {
        let field: [VReg; 3] = std::array::from_fn(|_| f.vreg(Cls::F64));
        for (k, &d) in field.iter().enumerate() {
            f.blocks[0].insts.push(Inst::Load(Mem::F64, d, pa, 8 * k as i32));
        }
        let mut lanes = [field[0], field[2]];
        for lane in &mut lanes {
            for step in 0..16 {
                let d = f.vreg(Cls::F64);
                let (op, with) = [(FOp::Mul, field[1]), (FOp::Add, field[2]), (FOp::Mul, field[1]), (FOp::Add, zero)][step % 4];
                f.blocks[0].insts.push(Inst::FBin(op, true, d, *lane, with));
                *lane = d;
            }
        }
        let result = f.vreg(Cls::F64);
        f.blocks[0].insts.extend([Inst::FBin(FOp::Sub, true, result, lanes[0], lanes[1]), Inst::Store(Mem::F64, na, 8 * j, result)]);
        if rewrite && j == 0 {
            f.blocks[0].insts.push(Inst::Store(Mem::F64, pa, 8, fresh));
        }
    }
    for j in 0..2 {
        let t = f.vreg(Cls::F64);
        f.blocks[0].insts.extend([Inst::Load(Mem::F64, t, na, 8 * j), Inst::Store(Mem::F64, out, 8 * j, t)]);
    }
    f.blocks[0].term = Term::Ret(vec![]);
    let len = f.blocks[0].insts.len();
    f.blocks[0].pos.resize(len, 0);
    f
}

/// What `two_trees_over_a_point` computes for one result, in the same order of operations.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
fn chain_difference(p: [f64; 3]) -> f64 {
    let mut lanes = [p[0], p[2]];
    for lane in &mut lanes {
        for step in 0..16 {
            *lane = match step % 4 { 0 | 2 => *lane * p[1], 1 => *lane + p[2], _ => *lane + 0.0 };
        }
    }
    lanes[0] - lanes[1]
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
fn count(f: &Func, test: fn(&Inst) -> bool) -> usize {
    f.blocks.iter().flat_map(|b| &b.insts).filter(|i| test(i)).count()
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
fn run_two_trees(options: &Options, f: &Func, input: [f64; 3], fresh: f64) -> [Option<u64>; 2] {
    let code = relax_backend::standalone::emit(options, f, relax_backend::standalone::Alloc::Thorough, &|_| None).unwrap();
    let run: relax_backend::host_fn_ptr!(fn(*mut f64, *const f64, f64)) = unsafe { std::mem::transmute(code.code.ptr()) };
    let mut out = [0.0; 2];
    unsafe { run(out.as_mut_ptr(), input.as_ptr(), fresh) };
    out.map(exact)
}

/// A result's bits; any NaN is one value (which NaN an operation makes is the CPU's choice).
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
fn exact(v: f64) -> Option<u64> {
    (!v.is_nan()).then(|| v.to_bits())
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[test]
fn pack_double_trees_shares_vconst_and_scalar_splats_across_disjoint_slot_stores() {
    let options = Options::default();
    let mut f = two_trees_over_a_point(false);
    assert!(vectorize_reductions(&options, &mut f));
    f.verify().unwrap();
    assert_eq!(count(&f, |i| matches!(i, Inst::VX(VX::FMul(VW::D, _), ..))), 16, "both results are packed:\n{}", f.dump());
    // the store of the first result goes to `n`: `p`'s fields and their broadcasts stay current
    assert_eq!(count(&f, |i| matches!(i, Inst::VConst(_, 0))), 1, "{}", f.dump());
    assert_eq!(count(&f, |i| matches!(i, Inst::VX(VX::Splat(VW::D), ..))), 2, "p[1] and p[2] are broadcast once:\n{}", f.dump());
    // RELAX_OPT=-vecsplat: each tree makes its own
    let mut off = Options::default();
    off.opt = vec!["-vecsplat".into()];
    let mut plain = two_trees_over_a_point(false);
    assert!(vectorize_reductions(&off, &mut plain));
    assert_eq!((count(&plain, |i| matches!(i, Inst::VConst(_, 0))), count(&plain, |i| matches!(i, Inst::VX(VX::Splat(VW::D), ..)))), (2, 4));
    for input in [[1.5, 0.75, -2.25], [-0.0, 1.0000001, 3.0e-7], [f64::MAX, 2.0, f64::NAN], [5.0, -0.0, f64::INFINITY]] {
        let want = exact(chain_difference(input));
        assert_eq!(run_two_trees(&options, &f, input, 9.0), [want; 2], "{input:?}");
        assert_eq!(run_two_trees(&off, &plain, input, 9.0), [want; 2], "{input:?} without sharing");
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[test]
fn pack_double_trees_invalidates_slot_cache_on_same_slot_store() {
    let options = Options::default();
    let mut f = two_trees_over_a_point(true);
    assert!(vectorize_reductions(&options, &mut f));
    f.verify().unwrap();
    assert_eq!(count(&f, |i| matches!(i, Inst::VX(VX::FMul(VW::D, _), ..))), 16, "both results are packed:\n{}", f.dump());
    // the store between the results writes `p`: the second one reads its fields again
    assert_eq!(count(&f, |i| matches!(i, Inst::VX(VX::Splat(VW::D), ..))), 4, "{}", f.dump());
    for (input, fresh) in [([1.5, 0.75, -2.25], 0.5), ([3.0, 1.0, 2.0], f64::NAN), ([-4.0, 2.0, 0.125], -0.0)] {
        let want = [chain_difference(input), chain_difference([input[0], fresh, input[2]])].map(exact);
        assert_eq!(run_two_trees(&options, &f, input, fresh), want, "{input:?} {fresh}: the second result uses the new p[1]");
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[test]
fn packed_trees_rematerialize_constants_and_scalar_splats_after_a_call() {
    let options = Options::default();
    for bits in [0, 1.5f64.to_bits()] {
        let mut f = two_trees_over_a_point(true);
        let scalar = f.params[2];
        for i in &mut f.blocks[0].insts {
            match i {
                Inst::Fconst(_, n, _) => *n = bits,
                Inst::FBin(FOp::Mul, true, _, _, rhs) => *rhs = scalar,
                Inst::Store(_, _, _, v) if *v == scalar => *i = Inst::Call(Callee::Fn(7), vec![], vec![]),
                _ => {}
            }
        }
        assert!(vectorize_reductions(&options, &mut f));
        f.verify().unwrap();
        let insts = &f.blocks[0].insts;
        let call = insts.iter().position(|i| matches!(i, Inst::Call(..))).unwrap();
        for region in [&insts[..call], &insts[call + 1..]] {
            assert!(region.iter().any(|i| matches!(i, Inst::VX(VX::FMul(VW::D, _), ..))), "each tree was packed");
            assert!(region.iter().any(|i| matches!(i, Inst::Conv(Conv::FToBits(true), _, s) if *s == scalar)), "each tree broadcasts the scalar");
            assert!(region.iter().any(|i| match *i {
                Inst::VConst(_, 0) => bits == 0,
                Inst::Iconst(_, n) => n as u64 == bits && bits != 0,
                _ => false,
            }), "each tree makes the constant {bits:#x}");
        }
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[test]
fn pack_double_trees_hoists_const_splat_only_with_headroom_and_respects_toggle() {
    // b0: a packed tree (the pass has work in this function), then into the loop b1:
    // `[ptr] = [ptr] * 1.5 + 0.0` on two doubles per step, the constants made inside the loop;
    // `busy` more vectors are loaded and stored back in it
    let build = |busy: usize| {
        let mut f = two_trees_over_a_point(false);
        let [ptr, left, bits] = std::array::from_fn(|_| f.vreg(Cls::I));
        let [zero, scale, a, m] = std::array::from_fn(|_| f.vreg(Cls::V128));
        f.params.extend([ptr, left]);
        f.block();
        f.block();
        f.blocks[0].term = Term::Jump(1);
        f.blocks[1].insts.extend([
            Inst::VConst(zero, 0),
            Inst::Iconst(bits, 1.5f64.to_bits() as i64),
            Inst::VX(VX::Splat(VW::D), scale, bits, bits),
            Inst::VLoad(a, ptr, 0),
            Inst::VX(VX::FMul(VW::D, NanBits::Host), m, a, scale),
            Inst::VX(VX::FAdd(VW::D, NanBits::Host), a, m, zero),
            Inst::VStore(ptr, 0, a),
        ]);
        for k in 0..busy {
            let v = f.vreg(Cls::V128);
            f.blocks[1].insts.extend([Inst::VLoad(v, ptr, 16 + 16 * k as i32), Inst::VStore(ptr, 16 + 16 * k as i32, v)]);
        }
        f.blocks[1].insts.extend([Inst::IBinI(IOp::Add, U64, ptr, ptr, 16), Inst::IBinI(IOp::Sub, U64, left, left, 1)]);
        f.blocks[1].term = Term::Branch(left, 1, 2);
        f.blocks[2].term = Term::Ret(vec![]);
        for b in &mut f.blocks { b.pos.resize(b.insts.len(), 0); }
        f
    };
    // the constants of block `b`: (zero vectors, broadcasts of 1.5)
    let made = |f: &Func, b: usize| {
        let insts = &f.blocks[b].insts;
        let literal = |r: VReg| insts.iter().any(|i| matches!(i, Inst::Iconst(d, n) if *d == r && *n as u64 == 1.5f64.to_bits()));
        (insts.iter().filter(|i| matches!(i, Inst::VConst(_, 0))).count(),
         insts.iter().filter(|i| matches!(i, Inst::VX(VX::Splat(VW::D), _, r, _) if literal(*r))).count())
    };
    let mut off = Options::default();
    off.opt = vec!["-vecsplat".into()];
    let mut kept = build(0);
    assert!(vectorize_reductions(&off, &mut kept));
    let before = made(&kept, 0);
    assert_eq!(made(&kept, 1), (1, 1), "RELAX_OPT=-vecsplat: the constants stay in the loop");
    // four float registers in the loop: both constants move in front of it
    let mut roomy = build(0);
    assert!(vectorize_reductions(&Options::default(), &mut roomy));
    roomy.verify().unwrap();
    assert_eq!(made(&roomy, 1), (0, 0), "{}", roomy.dump());
    assert_eq!(made(&roomy, 0).1, before.1 + 1, "the broadcast is in the block in front:\n{}", roomy.dump());
    assert!(matches!(roomy.blocks[0].insts.last(), Some(Inst::VConst(_, 0) | Inst::VX(VX::Splat(VW::D), ..))));
    let mut empty_pre = build(0);
    let pre = empty_pre.block();
    empty_pre.blocks[0].term = Term::Jump(pre);
    empty_pre.blocks[pre as usize].term = Term::Jump(1);
    empty_pre.blocks[1].pos[..3].copy_from_slice(&[11, 12, 13]);
    assert!(vectorize_reductions(&Options::default(), &mut empty_pre));
    let mut positions = empty_pre.blocks[pre as usize].pos.clone();
    positions.sort_unstable();
    assert_eq!(positions, [11, 12, 13], "an empty preheader preserves each hoisted instruction's position");
    let mut calls = build(0);
    let latch = calls.block();
    calls.blocks[latch as usize].insts.push(Inst::Call(Callee::Fn(7), vec![], vec![]));
    calls.blocks[latch as usize].pos.push(0);
    calls.blocks[latch as usize].term = Term::Jump(1);
    calls.blocks[1].term.map_succs(|s| if s == 1 { latch } else { s });
    assert!(vectorize_reductions(&Options::default(), &mut calls));
    assert_eq!(made(&calls, 1), (1, 1), "a call in another loop block keeps both constants local");
    // twenty more live in it: a constant held across the loop would cost a spill, none moves
    let mut full = build(20);
    assert!(vectorize_reductions(&Options::default(), &mut full));
    full.verify().unwrap();
    assert_eq!(made(&full, 1), (1, 1), "{}", full.dump());
}

#[test]
fn min_max_non_nan_finite_bounds_ieee754_matrix() {
    use relax_codegen::opt::min_max_non_nan;
    const I32: IntTy = IntTy { bits: 32, signed: true };
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Case { Scaled, Length, Overflow, DivZero, DivSubnormal, DivNan, DivParam, SqrtSigned, CubeNarrow, Recurrence, UnknownSecond, Converted }
    // `lhs.max(operand)` with `lhs` an unknown parameter: is it one compare-and-select
    // (`MaxGt`), and with which operands? `wide`: f64 (else f32) arithmetic.
    let rewritten = |case: Case, wide: bool, target: &str, opt: &[&str]| -> (FOp, bool) {
        let cls = if wide { Cls::F64 } else { Cls::F32 };
        let mut f = Func::new("bounds".into(), 0);
        let [n, m, again] = std::array::from_fn(|_| f.vreg(Cls::I));
        let [lhs, unknown, d] = std::array::from_fn(|_| f.vreg(cls));
        f.params.extend([n, m, again, lhs, unknown]);
        for _ in 0..3 { f.block(); }
        let k = |f: &mut Func, v: f64| {
            let r = f.vreg(cls);
            f.blocks[0].insts.push(Inst::Fconst(r, if wide { v.to_bits() } else { u64::from((v as f32).to_bits()) }, wide));
            r
        };
        let bin = |f: &mut Func, b: usize, op, x, y| {
            let r = f.vreg(cls);
            f.blocks[b].insts.push(Inst::FBin(op, wide, r, x, y));
            r
        };
        let int = |f: &mut Func, ty, v| {
            let r = f.vreg(cls);
            f.blocks[0].insts.push(Inst::Conv(Conv::IntToF(ty, wide), r, v));
            r
        };
        let largest = if wide { f64::MAX } else { f64::from(f32::MAX) };
        let (mut first, mut block) = (lhs, 0);
        let operand = match case {
            Case::Scaled => {
                // a grid coordinate: `n as f64 / 12.0 - 1.0`
                let (x, twelve, one) = (int(&mut f, U64, n), k(&mut f, 12.0), k(&mut f, 1.0));
                let q = bin(&mut f, 0, FOp::Div, x, twelve);
                bin(&mut f, 0, FOp::Sub, q, one)
            }
            Case::Length => {
                // `(x * x + y * y).sqrt()` of two signed integers: squares are not negative
                let (x, y) = (int(&mut f, I32, n), int(&mut f, I32, m));
                let (xx, yy) = (bin(&mut f, 0, FOp::Mul, x, x), bin(&mut f, 0, FOp::Mul, y, y));
                let sum = bin(&mut f, 0, FOp::Add, xx, yy);
                let r = f.vreg(cls);
                f.blocks[0].insts.push(Inst::FUnary(FUn::Sqrt, wide, r, sum));
                r
            }
            Case::Overflow => {
                // `MAX + MAX` and `MAX * 2.0` are both infinite: their difference is NaN
                let (max, two) = (k(&mut f, largest), k(&mut f, 2.0));
                let (sum, product) = (bin(&mut f, 0, FOp::Add, max, max), bin(&mut f, 0, FOp::Mul, max, two));
                bin(&mut f, 0, FOp::Sub, sum, product)
            }
            Case::DivZero | Case::DivSubnormal | Case::DivNan | Case::DivParam => {
                let x = int(&mut f, U64, n);
                let by = match case {
                    Case::DivZero => k(&mut f, 0.0),
                    // read as zero when the CPU treats denormals as zero
                    Case::DivSubnormal => k(&mut f, if wide { f64::from_bits(1) } else { f64::from(f32::from_bits(1)) }),
                    Case::DivNan => k(&mut f, f64::NAN),
                    _ => unknown,
                };
                bin(&mut f, 0, FOp::Div, x, by)
            }
            Case::SqrtSigned => {
                let x = int(&mut f, I32, n);
                let r = f.vreg(cls);
                f.blocks[0].insts.push(Inst::FUnary(FUn::Sqrt, wide, r, x));
                r
            }
            Case::CubeNarrow => {
                // (2^64)^3 is finite as f64 and infinite as f32
                let x = int(&mut f, U64, n);
                let xx = bin(&mut f, 0, FOp::Mul, x, x);
                let cube = bin(&mut f, 0, FOp::Mul, xx, x);
                let zero = k(&mut f, 0.0);
                bin(&mut f, 0, FOp::Mul, cube, zero)
            }
            Case::Recurrence => {
                // `x = 0.0; loop { x = x + 1.0 }`: no bound holds for every iteration
                let (x, one) = (k(&mut f, 0.0), k(&mut f, 1.0));
                f.blocks[1].insts.push(Inst::FBin(FOp::Add, wide, x, x, one));
                block = 1;
                x
            }
            Case::UnknownSecond => {
                // a bounded value that is no constant, first: equal zeros give the second operand
                first = int(&mut f, U64, n);
                unknown
            }
            // one of the kinds known before bounds were: an integer conversion itself
            Case::Converted => int(&mut f, U64, n),
        };
        f.blocks[block].insts.push(Inst::FBin(FOp::Max, wide, d, first, operand));
        f.blocks[0].term = Term::Jump(1);
        f.blocks[1].term = Term::Branch(again, 1, 2);
        f.blocks[2].term = Term::Ret(vec![]);
        for b in &mut f.blocks { b.pos.resize(b.insts.len(), 0); }
        let mut options = Options::default();
        options.target = target.into();
        options.opt = opt.iter().map(|t| t.to_string()).collect();
        let changed = min_max_non_nan(&options, &mut f);
        f.verify().unwrap();
        let Some(&Inst::FBin(op, _, _, a, b)) = f.blocks[block].insts.last() else { panic!() };
        assert_eq!(changed, op != FOp::Max, "{case:?}");
        assert_eq!((a, b), (first, operand), "{case:?}: the operands keep their order");
        (op, changed)
    };
    let x64 = "x86_64-unknown-linux-gnu";
    for wide in [false, true] {
        for (case, expect) in [
            (Case::Scaled, FOp::MaxGt),
            (Case::Length, FOp::MaxGt),
            (Case::Overflow, FOp::Max),
            (Case::DivZero, FOp::Max),
            (Case::DivSubnormal, FOp::Max),
            (Case::DivNan, FOp::Max),
            (Case::DivParam, FOp::Max),
            (Case::SqrtSigned, FOp::Max),
            (Case::CubeNarrow, if wide { FOp::MaxGt } else { FOp::Max }),
            (Case::Recurrence, FOp::Max),
            (Case::UnknownSecond, FOp::Max),
            (Case::Converted, FOp::MaxGt),
        ] {
            assert_eq!(rewritten(case, wide, x64, &[]).0, expect, "{case:?} wide {wide}");
            // AArch64's min/max order the zeros: nothing is rewritten there
            assert_eq!(rewritten(case, wide, "aarch64-apple-darwin", &[]).0, FOp::Max, "{case:?} wide {wide}");
        }
        // RELAX_OPT=-finiteminmax: only what needs no bound
        for (case, expect) in [(Case::Scaled, FOp::Max), (Case::Length, FOp::Max), (Case::CubeNarrow, FOp::Max), (Case::Converted, FOp::MaxGt)] {
            assert_eq!(rewritten(case, wide, x64, &["-finiteminmax"]).0, expect, "{case:?} wide {wide} without bounds");
        }
    }
}
