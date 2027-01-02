//! The differential pass oracle: every fixture runs through `rir_eval` as built (O0), after each
//! O3 pass in pipeline order, and as native code before and after the passes; every outcome must
//! be O0's. After each pass the RIR must verify and the analyses cached before it must still
//! describe the function unless the pass reported a change. Families: integer arithmetic,
//! division and narrowing; floats, NaN and signed zeros; stack slots, aliasing and SROA; LICM;
//! bounds checks (their traps kept); loop transforms; and 64 seeds of small random CFGs.

use relax_backend::analysis::{FuncAnalysis, PassMut};
use relax_backend::rir::*;
use relax_backend::rir_eval::{self, Arg, EvalInput, EvalOutcome, MemDigest, Val};
use relax_session::Options;

/// Every fixture's name starts with this (the interpreter cross-check selects them by it).
pub(crate) const PREFIX: &str = "relax_oracle_";

const U8: IntTy = IntTy { bits: 8, signed: false };
const I8: IntTy = IntTy { bits: 8, signed: true };
const U16: IntTy = IntTy { bits: 16, signed: false };
const I16: IntTy = IntTy { bits: 16, signed: true };

/// A body and the inputs it runs on.
pub(crate) struct Fixture {
    pub(crate) func: Func,
    pub(crate) inputs: Vec<EvalInput>,
}

type StepFn = fn(&Options, &mut Func, &mut FuncAnalysis) -> bool;

/// The O3 passes in pipeline order (the slot forwarding and simplification of the O1 pipeline,
/// then tier1_optimize_body's loop passes): each runs once and reports whether it changed the
/// function, keeping the analyses current.
const PIPELINE: &[(&str, StepFn)] = &[
    ("forward_const_slots", step::forward_const_slots),
    ("forward_slot_copies", step::forward_slot_copies),
    ("forward_slot_loads", step::forward_slot_loads),
    ("sroa", step::sroa),
    ("live_dce", step::live_dce),
    ("simplify", step::simplify),
    ("licm", step::licm),
    ("simplify", step::simplify),
    ("fold_ranges", step::fold_ranges),
    ("unroll_const_loops", step::unroll_const_loops),
    ("clear_unreachable", step::clear_unreachable),
    ("simplify", step::simplify),
    ("prev_iv_copies", step::prev_iv_copies),
    ("fold_post_increments", step::fold_post_increments),
    ("min_max_non_nan", step::min_max_non_nan),
    ("version_bounds_loops", step::version_bounds_loops),
    ("unswitch_loops", step::unswitch_loops),
    ("simplify", step::simplify),
    ("dead_slot_stores", step::dead_slot_stores),
    ("promote_loop_memory", step::promote_loop_memory),
    ("simplify_tail_combine", step::simplify_tail_combine),
    ("split_branch_conditions", step::split_branch_conditions),
    ("rotate_loops", step::rotate_loops),
    ("vectorize_reductions", step::vectorize_reductions),
    ("unroll_loops", step::unroll_loops),
    ("addr_modes", step::addr_modes),
    ("sink_single_uses", step::sink_single_uses),
    ("sink_loads_to_successor", step::sink_loads_to_successor),
    ("live_dce", step::live_dce),
    ("sink_consts", step::sink_consts),
    ("relayout", step::relayout),
];

/// The pipeline's steps. A `*_with_analysis` pass reads the cached analyses and drops what its
/// change invalidates; the slot passes share the cached slot scan; a pass whose changes touch
/// instructions only drops those analyses; any other pass reporting a change drops every cached
/// analysis, and a pass that reports nothing drops them always.
mod step {
    use super::*;
    use relax_backend::passes;

    fn changed(a: &mut FuncAnalysis, c: bool) -> bool {
        a.apply_if(c, PassMut::Cfg)
    }

    fn ran(a: &mut FuncAnalysis) -> bool {
        a.invalidate_cfg();
        true
    }

    fn insts(a: &mut FuncAnalysis, c: bool) -> bool {
        a.apply_if(c, PassMut::InstsOnly)
    }

    pub(super) fn forward_const_slots(_: &Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
        changed(a, crate::opt::forward_const_slots(f, None))
    }
    pub(super) fn forward_slot_copies(_: &Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
        let scan = a.slot_scan(f);
        let c = crate::opt::forward_slot_copies_with_scan(f, Some(scan));
        insts(a, c)
    }
    pub(super) fn forward_slot_loads(_: &Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
        let scan = a.slot_scan(f);
        let c = crate::opt::forward_slot_loads_with_scan(f, Some(scan));
        insts(a, c)
    }
    pub(super) fn sroa(_: &Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
        changed(a, passes::sroa(f))
    }
    pub(super) fn live_dce(_: &Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
        insts(a, passes::live_dce(f))
    }
    pub(super) fn simplify(o: &Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
        passes::simplify_core(o, f, None, true, true, 2);
        ran(a)
    }
    pub(super) fn licm(o: &Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
        passes::licm_with_analysis(o, f, a)
    }
    pub(super) fn fold_ranges(o: &Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
        crate::ranges::fold_ranges_with_analysis(o, f, a)
    }
    pub(super) fn unroll_const_loops(o: &Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
        crate::loops::unroll_const_loops_with_analysis(o, f, crate::OptObjective::Speed, a)
    }
    pub(super) fn clear_unreachable(_: &Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
        changed(a, crate::loops::clear_unreachable(f))
    }
    pub(super) fn prev_iv_copies(o: &Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
        crate::version::prev_iv_copies_with_analysis(o, f, a)
    }
    pub(super) fn fold_post_increments(_: &Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
        insts(a, crate::opt::fold_post_increments(f))
    }
    pub(super) fn min_max_non_nan(o: &Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
        insts(a, crate::opt::min_max_non_nan(o, f))
    }
    pub(super) fn version_bounds_loops(o: &Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
        crate::version::version_bounds_loops_with_analysis(o, f, a)
    }
    pub(super) fn unswitch_loops(o: &Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
        crate::version::unswitch_loops_with_analysis(o, f, a)
    }
    pub(super) fn dead_slot_stores(_: &Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
        let scan = a.slot_scan(f);
        let c = crate::opt::dead_slot_stores_with_scan(f, Some(scan));
        insts(a, c)
    }
    pub(super) fn promote_loop_memory(_: &Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
        crate::opt::promote_loop_memory_with_analysis(f, a)
    }
    pub(super) fn simplify_tail_combine(o: &Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
        passes::simplify_tail_combine_with_analysis(o, f, a)
    }
    pub(super) fn split_branch_conditions(o: &Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
        changed(a, passes::split_branch_conditions(o, f))
    }
    pub(super) fn rotate_loops(_: &Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
        passes::rotate_loops_with_analysis(f, a)
    }
    pub(super) fn vectorize_reductions(o: &Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
        crate::loops::vectorize_reductions_with_analysis(o, f, a)
    }
    pub(super) fn unroll_loops(o: &Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
        changed(a, crate::loops::unroll_loops(o, f))
    }
    pub(super) fn addr_modes(_: &Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
        passes::addr_modes(f);
        ran(a)
    }
    pub(super) fn sink_single_uses(_: &Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
        changed(a, crate::opt::sink_single_uses(f))
    }
    pub(super) fn sink_loads_to_successor(_: &Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
        crate::opt::sink_loads_to_successor_with_analysis(f, a)
    }
    pub(super) fn sink_consts(_: &Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
        passes::sink_consts(f);
        ran(a)
    }
    pub(super) fn relayout(_: &Options, f: &mut Func, a: &mut FuncAnalysis) -> bool {
        passes::relayout(f);
        ran(a)
    }
}

/// Every analysis cached, so the check after the next pass covers all of them.
fn warm(a: &mut FuncAnalysis, f: &Func) {
    a.reachable(f);
    a.preds(f);
    a.dom(f);
    a.natural_loops(f);
    a.header_loops(f);
    a.loop_depths(f);
    a.cold_blocks(f);
    a.ndef(f);
    a.slot_scan(f);
}

/// The O0 outcomes. Every input of a fixture is defined there: it returns or traps.
pub(crate) fn baseline(fx: &Fixture) -> Vec<EvalOutcome> {
    let f = &fx.func;
    if let Err(e) = f.verify() {
        panic!("{}: the fixture does not verify: {}\n{}", f.name(), e, f.dump());
    }
    let out: Vec<EvalOutcome> = fx.inputs.iter().map(|i| rir_eval::eval(f, i)).collect();
    for (input, o) in fx.inputs.iter().zip(&out) {
        assert!(matches!(o, EvalOutcome::Return(..) | EvalOutcome::Trap(_)), "{}: input {:?} is not defined at O0: {:?}\n{}", f.name(), input, o, f.dump());
    }
    out
}

/// `fx` through `PIPELINE`, checking every step against `expected` (O0's outcomes). Returns the
/// O3 function and the passes that changed it.
pub(crate) fn optimise(o: &Options, fx: &Fixture, expected: &[EvalOutcome]) -> (Func, Vec<&'static str>) {
    let mut f = fx.func.clone();
    let mut a = FuncAnalysis::new();
    let mut fired = Vec::new();
    for &(pass, run) in PIPELINE {
        warm(&mut a, &f);
        let before = f.clone();
        if run(o, &mut f, &mut a) {
            fired.push(pass);
        }
        if let Err(e) = f.verify() {
            panic!("{}: {} broke the RIR: {}\nbefore:\n{}\nafter:\n{}", f.name(), pass, e, before.dump(), f.dump());
        }
        if let Err(e) = a.verify_against(&f, pass) {
            panic!("{}\nbefore:\n{}\nafter:\n{}", e, before.dump(), f.dump());
        }
        for (input, want) in fx.inputs.iter().zip(expected) {
            let got = rir_eval::eval(&f, input);
            if got != *want {
                panic!("{}: {} changed the outcome of {:?}\nO0: {:?}\nnow: {:?}\nbefore:\n{}\nafter:\n{}", f.name(), pass, input, want, got, before.dump(), f.dump());
            }
        }
    }
    (f, fired)
}

/// `f` compiled for the host and mapped executable.
pub(crate) fn native_code(o: &Options, f: &Func) -> relax_backend::standalone::Emitted {
    relax_backend::standalone::emit(o, f, relax_backend::standalone::Alloc::Thorough, &|_| None).unwrap_or_else(|| panic!("{}: no native code\n{}", f.name(), f.dump()))
}

/// Little-endian words holding `b` (caller memory 8-byte aligned, as the evaluator's regions are).
fn words(b: &[u8]) -> Vec<u64> {
    let mut w: Vec<u64> = b.chunks(8).map(|c| {
        let mut x = [0u8; 8];
        x[..c.len()].copy_from_slice(c);
        u64::from_le_bytes(x)
    }).collect();
    w.push(0);
    w
}

fn bytes(w: &[u64], n: usize) -> Vec<u8> {
    w.iter().flat_map(|x| x.to_le_bytes()).take(n).collect()
}

/// Calls the code at `entry` (the host ABI: up to four integer arguments, no result or one
/// integer or float result) as `f` on `input`, in fresh copies of its memory.
pub(crate) fn run_entry(entry: *const u8, f: &Func, input: &EvalInput) -> EvalOutcome {
    assert!(f.params.len() <= 4 && f.params.iter().all(|p| f.cls(p.vreg) == Cls::I), "{}: not a native fixture signature", f.name());
    let mut bufs: Vec<Vec<u64>> = input.bufs.iter().map(|b| words(b)).collect();
    let ro: Vec<Vec<u64>> = input.ro.iter().map(|b| words(b)).collect();
    let mut args = [0u64; 4];
    for (k, a) in input.args.iter().enumerate() {
        args[k] = match *a {
            Arg::I(x) => x,
            Arg::Buf { buf, off } => bufs[buf].as_mut_ptr() as u64 + off as u64,
            Arg::Ro { data, off } => ro[data].as_ptr() as u64 + off as u64,
        };
    }
    let [x0, x1, x2, x3] = args;
    // SAFETY: `entry` is mapped executable code taking four integer arguments by the host ABI (the
    // fixture reads only its own parameters); every pointer argument points into `bufs` / `ro`,
    // which outlive the call, and the fixtures access only bytes their inputs provide.
    let vals = unsafe {
        match f.rets()[..] {
            [] => {
                let run: relax_backend::host_fn_ptr!(fn(u64, u64, u64, u64)) = std::mem::transmute(entry);
                run(x0, x1, x2, x3);
                Vec::new()
            }
            [Cls::I] => {
                let run: relax_backend::host_fn_ptr!(fn(u64, u64, u64, u64) -> u64) = std::mem::transmute(entry);
                vec![Val::I(run(x0, x1, x2, x3))]
            }
            [Cls::F32] => {
                let run: relax_backend::host_fn_ptr!(fn(u64, u64, u64, u64) -> f32) = std::mem::transmute(entry);
                vec![Val::F32(run(x0, x1, x2, x3).to_bits())]
            }
            [Cls::F64] => {
                let run: relax_backend::host_fn_ptr!(fn(u64, u64, u64, u64) -> f64) = std::mem::transmute(entry);
                vec![Val::F64(run(x0, x1, x2, x3).to_bits())]
            }
            _ => panic!("{}: not a native fixture signature", f.name()),
        }
    };
    let bufs = bufs.iter().zip(&input.bufs).map(|(w, b)| bytes(w, b.len())).collect();
    EvalOutcome::Return(vals, MemDigest { bufs })
}

/// O0 outcomes, every pass, then native code at O0 and O3 on the inputs that return.
fn check(fx: &Fixture) {
    let o = Options::default();
    let expected = baseline(fx);
    let (f3, fired) = optimise(&o, fx, &expected);
    let code0 = native_code(&o, &fx.func);
    let code3 = native_code(&o, &f3);
    for (input, want) in fx.inputs.iter().zip(&expected) {
        if !matches!(want, EvalOutcome::Return(..)) {
            continue;
        }
        let got = run_entry(code0.code.ptr(), &fx.func, input);
        assert_eq!(got, *want, "{}: native O0 and rir_eval disagree on {:?}\n{}", fx.func.name(), input, fx.func.dump());
        let got = run_entry(code3.code.ptr(), &f3, input);
        assert_eq!(got, *want, "{}: native O3 differs from O0 on {:?} (passes that changed it: {:?})\n{}", fx.func.name(), input, fired, f3.dump());
    }
}

// ------------------------------------------------------------------ fixture building

fn func(name: &str, nparams: usize, rets: &[Cls]) -> (Func, Vec<VReg>) {
    let mut f = Func::new(format!("{}{}", PREFIX, name), 0);
    let ps: Vec<VReg> = (0..nparams).map(|_| f.vreg(Cls::I)).collect();
    f.set_params(ps.clone());
    f.set_rets(rets.to_vec());
    (f, ps)
}

fn fill(f: &mut Func, b: u32, insts: Vec<Inst>, term: Term) {
    let mut blk = f.blocks.at_mut(b as usize);
    blk.set_insts(insts, 1);
    blk.term = term;
}

fn ints(args: &[u64]) -> Vec<Arg> {
    args.iter().map(|&x| Arg::I(x)).collect()
}

/// `n` pseudo-random bytes (a fixed sequence per `seed`).
fn pattern(n: usize, seed: u64) -> Vec<u8> {
    let mut r = Rng::new(seed);
    (0..n).map(|_| r.next() as u8).collect()
}

fn u32s(xs: &[u32]) -> Vec<u8> {
    xs.iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// Every hand-written fixture (families 1 to 6).
pub(crate) fn all_fixtures() -> Vec<Fixture> {
    vec![arith(), float(), slots(), licm(), bce(), bce_offset(), bce_base(), sum_u32(), sum_i64(), const_trip(), unswitch(), stream_map(), byte_zip()]
}

/// Family 1: division and remainder by constants and registers, narrowing and extension,
/// rotates, bzhi, mulhi, bit counts, u64 -> f64 bounded and unbounded.
fn arith() -> Fixture {
    let (mut f, p) = func("arith", 2, &[Cls::I]);
    let (x, y) = (p[0], p[1]);
    let v: [VReg; 42] = std::array::from_fn(|_| f.vreg(Cls::I));
    let (fu, fm, fs) = (f.vreg(Cls::F64), f.vreg(Cls::F64), f.vreg(Cls::F32));
    let h = f.vreg(Cls::I);
    let mut insts = vec![
        Inst::IBinI(IOp::Div, U64, v[0], x, 7),
        Inst::IBinI(IOp::Rem, U64, v[1], x, 7),
        Inst::IBinI(IOp::Div, I64, v[2], x, -3),
        Inst::IBinI(IOp::Rem, I64, v[3], x, 10),
        Inst::Conv(Conv::IntToInt(I32), v[4], x),
        Inst::IBinI(IOp::Div, I32, v[5], v[4], 10),
        Inst::IBinI(IOp::Rem, I32, v[6], v[4], -6),
        Inst::Conv(Conv::IntToInt(U16), v[7], y),
        Inst::Conv(Conv::IntToInt(I8), v[8], y),
        Inst::IBinI(IOp::Add, I8, v[9], v[8], 100),
        Inst::IBinI(IOp::Rotl, U64, v[10], x, 13),
        Inst::Conv(Conv::IntToInt(U32), v[11], x),
        Inst::IBinI(IOp::And, U64, v[12], y, 31),
        Inst::IBin(IOp::Rotl, U32, v[13], v[11], v[12]),
        Inst::IBin(IOp::Bzhi, U64, v[14], x, y),
        Inst::IBin(IOp::MulHi, U64, v[15], x, y),
        Inst::IBin(IOp::MulHi, I64, v[16], x, y),
        Inst::IBinI(IOp::Or, U64, v[17], y, 1),
        Inst::IBin(IOp::Div, U64, v[18], x, v[17]),
        Inst::IBinI(IOp::And, U64, v[19], y, 255),
        Inst::IBinI(IOp::Or, U64, v[20], v[19], 1),
        Inst::IBin(IOp::Rem, I64, v[21], x, v[20]),
        Inst::IBin(IOp::Shr, I64, v[22], x, v[12]),
        Inst::IBin(IOp::Shl, U32, v[23], v[11], v[12]),
        Inst::Conv(Conv::IntToF(U64, true), fu, x),
        Inst::Conv(Conv::FToBits(true), v[24], fu),
        Inst::IBinI(IOp::Rem, U64, v[25], x, 100),
        Inst::Conv(Conv::IntToF(U64, true), fm, v[25]),
        Inst::Conv(Conv::FToBits(true), v[26], fm),
        Inst::Conv(Conv::IntToF(I64, false), fs, x),
        Inst::Conv(Conv::FToBits(false), v[27], fs),
        Inst::IBit(BitOp::Popcnt, v[28], x),
        Inst::IBit(BitOp::Clz, v[29], y),
        Inst::IBit(BitOp::Ctz, v[30], y),
        Inst::IBit(BitOp::Bswap, v[31], x),
        Inst::INeg(I32, v[32], v[4]),
        Inst::INot(U16, v[33], v[7]),
        Inst::ICmp(Cond::Lt, true, v[34], x, y),
        Inst::ICmpI(Cond::Gt, false, v[35], x, 1000),
        Inst::IBinI(IOp::Shr, U32, v[36], v[11], 7),
        Inst::Conv(Conv::IntToInt(I16), v[37], y),
        Inst::IBinI(IOp::Mul, I16, v[37], v[37], 300),
        Inst::IBinI(IOp::Div, U32, v[38], v[11], 3),
        Inst::IBinI(IOp::Shr, I32, v[39], v[4], 5),
        Inst::IBinI(IOp::MulHi, U64, v[40], x, 0x8000_0000_0000_0003u64 as i64),
        Inst::IBinI(IOp::MulHi, I64, v[41], y, -5),
        Inst::Iconst(h, 17),
    ];
    for k in v {
        insts.push(Inst::IBinI(IOp::Mul, U64, h, h, 31));
        insts.push(Inst::IBin(IOp::Add, U64, h, h, k));
    }
    let b = f.block();
    fill(&mut f, b, insts, Term::Ret1(h));
    let pairs: [(u64, u64); 10] = [(0, 0), (1, 1), (7, 3), (u64::MAX, 1), (1 << 63, 63), (0x8000_0000, 5), (12_345_678_901_234_567, 0xdead_beef), ((-5i64) as u64, 200), (i64::MAX as u64, u64::MAX), (100, 64)];
    let inputs = pairs.iter().map(|&(x, y)| EvalInput { args: ints(&[x, y]), ..EvalInput::default() }).collect();
    Fixture { func: f, inputs }
}

/// Fused multiply-add runs natively (AArch64 always; x86-64 with FMA3).
fn fma_available() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::is_x86_feature_detected!("fma")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        true
    }
}

/// Stores `r`'s bits at `out + off`, any NaN as the one quiet NaN (which NaN an operation makes
/// is the CPU's choice).
fn store_canonical(f: &mut Func, insts: &mut Vec<Inst>, out: VReg, off: i32, r: VReg, wide: bool) {
    let [nan, bits, qnan, word] = std::array::from_fn(|_| f.vreg(Cls::I));
    insts.extend([
        Inst::FCmp(Cond::Ne, wide, nan, r, r),
        Inst::Conv(Conv::FToBits(wide), bits, r),
        Inst::Iconst(qnan, if wide { 0x7ff8_0000_0000_0000 } else { 0x7fc0_0000 }),
        Inst::Sel(word, nan, qnan, bits),
        Inst::Store(Mem::Int(8, false), out, off, word),
    ]);
}

/// Family 2: min / max with NaN in either operand and signed zeros (min_max_non_nan's operand
/// that is never NaN included), division by a power of two, rounding, saturating conversions,
/// f32 narrowing, fused multiply-add with each negation.
fn float() -> Fixture {
    let (mut f, p) = func("float", 3, &[]);
    let (pa, pb, out) = (p[0], p[1], p[2]);
    let [a, b, zero, nzero, four, two] = std::array::from_fn(|_| f.vreg(Cls::F64));
    let mut insts = vec![
        Inst::Conv(Conv::BitsToF(true), a, pa),
        Inst::Conv(Conv::BitsToF(true), b, pb),
        Inst::Fconst(zero, 0.0f64.to_bits(), true),
        Inst::Fconst(nzero, (-0.0f64).to_bits(), true),
        Inst::Fconst(four, 4.0f64.to_bits(), true),
        Inst::Fconst(two, 2.0f64.to_bits(), true),
    ];
    let mut wide = Vec::new();
    for (op, x, y) in [(FOp::Min, a, b), (FOp::Max, a, b), (FOp::MinLt, a, b), (FOp::MaxGt, a, b), (FOp::Div, a, four), (FOp::Min, a, two), (FOp::Min, a, zero), (FOp::Max, a, nzero), (FOp::Add, a, b), (FOp::Mul, a, b), (FOp::Sub, b, a)] {
        let d = f.vreg(Cls::F64);
        insts.push(Inst::FBin(op, true, d, x, y));
        wide.push(d);
    }
    for op in [FUn::Sqrt, FUn::Floor, FUn::Ceil, FUn::Trunc, FUn::RoundEven, FUn::RoundAway, FUn::Neg, FUn::Abs] {
        let d = f.vreg(Cls::F64);
        insts.push(Inst::FUnary(op, true, d, b));
        wide.push(d);
    }
    if fma_available() {
        for (np, na) in [(false, false), (true, false), (false, true), (true, true)] {
            let d = f.vreg(Cls::F64);
            insts.push(Inst::FMulAdd(np, na, true, d, a, b, a));
            wide.push(d);
        }
    }
    let [a32, b32, m32, q32] = std::array::from_fn(|_| f.vreg(Cls::F32));
    let back = f.vreg(Cls::F64);
    insts.extend([
        Inst::Conv(Conv::F64ToF32, a32, a),
        Inst::Conv(Conv::F64ToF32, b32, b),
        Inst::FBin(FOp::Min, false, m32, a32, b32),
        Inst::FBin(FOp::Div, false, q32, a32, b32),
        Inst::Conv(Conv::F32ToF64, back, m32),
    ]);
    wide.push(back);
    let mut whole = Vec::new();
    for (w, it, x) in [(true, I32, a), (true, U8, b), (true, U64, a), (true, I64, b)] {
        let d = f.vreg(Cls::I);
        insts.push(Inst::Conv(Conv::FToInt(w, it), d, x));
        whole.push(d);
    }
    let i32s = f.vreg(Cls::I);
    insts.push(Inst::Conv(Conv::FToInt(false, I16), i32s, q32));
    whole.push(i32s);
    for c in [Cond::Lt, Cond::Ne, Cond::Ge] {
        let d = f.vreg(Cls::I);
        insts.push(Inst::FCmp(c, true, d, a, b));
        whole.push(d);
    }
    let mut off = 0;
    for r in wide {
        store_canonical(&mut f, &mut insts, out, off, r, true);
        off += 8;
    }
    for r in [m32, q32] {
        store_canonical(&mut f, &mut insts, out, off, r, false);
        off += 8;
    }
    for r in whole {
        insts.push(Inst::Store(Mem::Int(8, false), out, off, r));
        off += 8;
    }
    let blk = f.block();
    fill(&mut f, blk, insts, Term::Ret0);
    let vals = [0.0, -0.0, 1.5, -2.25, f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1e300, 3e-310, 255.7, 300.2, -1.0, 4e9];
    let pairs = [(0, 1), (1, 0), (2, 3), (4, 11), (11, 4), (5, 6), (7, 7), (8, 1), (9, 10), (11, 12), (3, 5), (4, 4)];
    let inputs = pairs.iter().map(|&(i, j)| EvalInput {
        args: vec![Arg::I(f64::to_bits(vals[i])), Arg::I(f64::to_bits(vals[j])), Arg::Buf { buf: 0, off: 0 }],
        bufs: vec![vec![0; off as usize]],
        ro: Vec::new(),
    }).collect();
    Fixture { func: f, inputs }
}

/// Family 3: stack slots: a narrow store over a wide value, a whole copy, a diamond's two
/// stores into one slot, and two slots whose addresses escape, one kept in another slot and one
/// in caller memory, each written through the reloaded pointer (their first stores must not be
/// forwarded; the caller's copy of the address is overwritten before the return).
fn slots() -> Fixture {
    let (mut f, p) = func("slots", 3, &[Cls::I]);
    let (out, x, y) = (p[0], p[1], p[2]);
    let (s0, s1, s2, s3, s4, s5) = (f.slot(16, 8), f.slot(8, 8), f.slot(16, 8), f.slot(8, 8), f.slot(8, 8), f.slot(8, 8));
    let [a0, l0, l1, a2, l2, a3, one, a4, ptr, l3, c, a1t, five, a1e, a1j, l4, h, a5, two, q, l5] = std::array::from_fn(|_| f.vreg(Cls::I));
    let [b0, bt, be, join] = std::array::from_fn(|_| f.block());
    fill(&mut f, b0, vec![
        Inst::SlotAddr(a0, s0),
        Inst::Store(Mem::Int(8, false), a0, 0, x),
        Inst::Store(Mem::Int(8, false), a0, 8, y),
        Inst::Store(Mem::Int(1, false), a0, 0, y),
        Inst::Load(Mem::Int(8, false), l0, a0, 0),
        Inst::Load(Mem::Int(4, true), l1, a0, 8),
        Inst::SlotAddr(a2, s2),
        Inst::Copy(a2, a0, 16),
        Inst::Load(Mem::Int(8, false), l2, a2, 8),
        Inst::SlotAddr(a3, s3),
        Inst::Iconst(one, 1),
        Inst::Store(Mem::Int(8, false), a3, 0, one),
        Inst::SlotAddr(a4, s4),
        Inst::Store(Mem::Int(8, false), a4, 0, a3),
        Inst::Load(Mem::Int(8, false), ptr, a4, 0),
        Inst::Store(Mem::Int(8, false), ptr, 0, x),
        Inst::Load(Mem::Int(8, false), l3, a3, 0),
        Inst::SlotAddr(a5, s5),
        Inst::Iconst(two, 2),
        Inst::Store(Mem::Int(8, false), a5, 0, two),
        Inst::Store(Mem::Int(8, false), out, 8, a5),
        Inst::Load(Mem::Int(8, false), q, out, 8),
        Inst::Store(Mem::Int(4, false), q, 0, y),
        Inst::Load(Mem::Int(8, false), l5, a5, 0),
        Inst::IBinI(IOp::And, U64, c, x, 1),
    ], Term::Branch(c, bt, be));
    fill(&mut f, bt, vec![Inst::SlotAddr(a1t, s1), Inst::Iconst(five, 5), Inst::Store(Mem::Int(8, false), a1t, 0, five)], Term::Jump(join));
    fill(&mut f, be, vec![Inst::SlotAddr(a1e, s1), Inst::Store(Mem::Int(8, false), a1e, 0, y)], Term::Jump(join));
    let mut tail = vec![Inst::SlotAddr(a1j, s1), Inst::Load(Mem::Int(8, false), l4, a1j, 0), Inst::Mov(h, l0)];
    for (k, v) in [(3, l1), (5, l2), (7, l3), (11, l4), (13, l5)] {
        tail.push(Inst::IBinI(IOp::Mul, U64, h, h, k));
        tail.push(Inst::IBin(IOp::Add, U64, h, h, v));
    }
    tail.extend([Inst::Store(Mem::Int(8, false), out, 0, h), Inst::Store(Mem::Int(8, false), out, 8, l3)]);
    fill(&mut f, join, tail, Term::Ret1(h));
    let pairs: [(u64, u64); 5] = [(0x0102_0304_0506_0708, 0xa1a2_a3a4_b5b6_b7b8), (1, 2), (0, u64::MAX), (u64::MAX, 0x80), (0x1234_5678_9abc_def1, 0xffff_ffff_8000_0000)];
    let inputs = pairs.iter().map(|&(x, y)| EvalInput { args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::I(x), Arg::I(y)], bufs: vec![vec![0xee; 16]], ro: Vec::new() }).collect();
    Fixture { func: f, inputs }
}

/// Family 4: LICM. An invariant product, a load of a noalias dereferenceable parameter (may
/// hoist), a load of caller memory a store in the loop may alias (stays), and the load of a slot
/// whose address was kept: on odd `k` the loop's store through the kept pointer writes that slot
/// on every iteration, so its load is not invariant.
fn licm() -> Fixture {
    let (mut f, p) = func("licm", 4, &[Cls::I]);
    let (buf, src, n, k) = (p[0], p[1], p[2], p[3]);
    f.mark(src, NOALIAS);
    f.set_deref(src, 16);
    let (st, sptr) = (f.slot(8, 8), f.slot(8, 8));
    let [nn, i, acc, t, zero, sp, kb, bp, ptr, c, m3, inv, sv, tv, b0v, x, x1, ia, ioff, addr] = std::array::from_fn(|_| f.vreg(Cls::I));
    let [b0, b1, b2, b3, head, body, exit] = std::array::from_fn(|_| f.block());
    fill(&mut f, b0, vec![
        Inst::IBinI(IOp::And, U64, nn, n, 15),
        Inst::Iconst(i, 0),
        Inst::Iconst(acc, 0),
        Inst::SlotAddr(t, st),
        Inst::Iconst(zero, 0),
        Inst::Store(Mem::Int(8, false), t, 0, zero),
        Inst::SlotAddr(sp, sptr),
        Inst::IBinI(IOp::And, U64, kb, k, 1),
    ], Term::Branch(kb, b1, b2));
    fill(&mut f, b1, vec![Inst::Store(Mem::Int(8, false), sp, 0, t)], Term::Jump(b3));
    fill(&mut f, b2, vec![Inst::IBinI(IOp::Add, U64, bp, buf, 32), Inst::Store(Mem::Int(8, false), sp, 0, bp)], Term::Jump(b3));
    fill(&mut f, b3, vec![Inst::Load(Mem::Int(8, false), ptr, sp, 0)], Term::Jump(head));
    fill(&mut f, head, vec![Inst::ICmp(Cond::Lt, false, c, i, nn)], Term::Branch(c, body, exit));
    fill(&mut f, body, vec![
        Inst::IBinI(IOp::Mul, U64, m3, k, 3),
        Inst::IBinI(IOp::Add, U64, inv, m3, 1),
        Inst::Load(Mem::Int(8, false), sv, src, 0),
        Inst::Load(Mem::Int(8, false), tv, t, 0),
        Inst::Load(Mem::Int(8, false), b0v, buf, 0),
        Inst::IBin(IOp::Add, U64, x, sv, inv),
        Inst::IBin(IOp::Add, U64, x, x, i),
        Inst::IBin(IOp::Add, U64, x, x, tv),
        Inst::IBin(IOp::Add, U64, x, x, b0v),
        Inst::IBinI(IOp::Add, U64, x1, x, 1),
        Inst::Store(Mem::Int(8, false), ptr, 0, x1),
        Inst::IBinI(IOp::And, U64, ia, i, 1),
        Inst::IBinI(IOp::Shl, U64, ioff, ia, 3),
        Inst::IBin(IOp::Add, U64, addr, buf, ioff),
        Inst::Store(Mem::Int(8, false), addr, 8, x),
        Inst::IBin(IOp::Add, U64, acc, acc, x),
        Inst::IBinI(IOp::Add, U64, i, i, 1),
    ], Term::Jump(head));
    fill(&mut f, exit, vec![Inst::Store(Mem::Int(8, false), buf, 48, acc)], Term::Ret1(acc));
    let nks: [(u64, u64); 8] = [(0, 0), (0, 1), (1, 0), (1, 1), (5, 2), (5, 3), (15, 7), (16, 9)];
    let inputs = nks.iter().map(|&(n, k)| EvalInput {
        args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::Buf { buf: 1, off: 0 }, Arg::I(n), Arg::I(k)],
        bufs: vec![pattern(64, 1), pattern(16, 2)],
        ro: Vec::new(),
    }).collect();
    Fixture { func: f, inputs }
}

/// A counted loop `for i in 0..n { y[j] += 1 }` over u32 elements with j = `index(i)`, each
/// access behind its bounds check `j < len` (a failed check traps), the shape fold_ranges and
/// version_bounds_loops take. `extra` parameters follow (y, len, n).
fn bounds_loop(name: &str, extra: usize, index: impl Fn(&mut Func, VReg, &[VReg]) -> (VReg, Vec<Inst>)) -> Func {
    let (mut f, p) = func(name, 3 + extra, &[]);
    let (y, len, n) = (p[0], p[1], p[2]);
    let [i, c, t, i2, cy, off, a, v, v2] = std::array::from_fn(|_| f.vreg(Cls::I));
    let [b0, head, body, ok, cold, exit] = std::array::from_fn(|_| f.block());
    let (j, mut idx) = index(&mut f, t, &p[3..]);
    fill(&mut f, b0, vec![Inst::Iconst(i, 0)], Term::Jump(head));
    fill(&mut f, head, vec![Inst::ICmp(Cond::Lt, false, c, i, n)], Term::Branch(c, body, exit));
    let mut guard = vec![Inst::Mov(t, i), Inst::IBinI(IOp::Add, U64, i2, i, 1), Inst::Mov(i, i2)];
    guard.append(&mut idx);
    guard.push(Inst::ICmp(Cond::Lt, false, cy, j, len));
    fill(&mut f, body, guard, Term::Branch(cy, ok, cold));
    fill(&mut f, ok, vec![
        Inst::IBinI(IOp::Shl, U64, off, j, 2),
        Inst::IBin(IOp::Add, U64, a, y, off),
        Inst::Load(Mem::Int(4, false), v, a, 0),
        Inst::IBinI(IOp::Add, U32, v2, v, 1),
        Inst::Store(Mem::Int(4, false), a, 0, v2),
    ], Term::Jump(head));
    fill(&mut f, cold, vec![], Term::Unreachable);
    fill(&mut f, exit, vec![], Term::Ret0);
    f
}

/// `(len, n)` cases over five u32 elements.
fn bce_inputs(cases: &[(u64, u64)], extra: &[u64]) -> Vec<EvalInput> {
    cases.iter().map(|&(l, n)| {
        let mut args = vec![Arg::Buf { buf: 0, off: 0 }, Arg::I(l), Arg::I(n)];
        args.extend(ints(extra));
        EvalInput { args, bufs: vec![u32s(&[10, 20, 30, 40, 50])], ro: Vec::new() }
    }).collect()
}

/// Family 5: `y[i]` checked by `i < len`: n = 0, 1, len, and len + 1 (which must still trap).
fn bce() -> Fixture {
    let func = bounds_loop("bce", 0, |_, t, _| (t, Vec::new()));
    let inputs = bce_inputs(&[(5, 0), (5, 1), (5, 5), (5, 6), (4, 4), (4, 5), (0, 0), (0, 1)], &[]);
    Fixture { func, inputs }
}

/// Family 5: `y[i + 1]` checked by `i + 1 < len`.
fn bce_offset() -> Fixture {
    let func = bounds_loop("bce_offset", 0, |f, t, _| {
        let j = f.vreg(Cls::I);
        (j, vec![Inst::IBinI(IOp::Add, U64, j, t, 1)])
    });
    let inputs = bce_inputs(&[(5, 0), (5, 1), (5, 4), (5, 5), (3, 2), (3, 3)], &[]);
    Fixture { func, inputs }
}

/// Family 5: `y[base + i]` checked by `base + i < len`, base = usize::MAX wrapping included.
fn bce_base() -> Fixture {
    let func = bounds_loop("bce_base", 1, |f, t, extra| {
        let j = f.vreg(Cls::I);
        (j, vec![Inst::IBin(IOp::Add, U64, j, extra[0], t)])
    });
    let mut inputs = Vec::new();
    for (l, n, base) in [(5u64, 3u64, 1u64), (5, 4, 1), (5, 5, 1), (5, 0, u64::MAX), (5, 2, u64::MAX), (5, 2, u64::MAX - 1), (5, 1, 4)] {
        inputs.extend(bce_inputs(&[(l, n)], &[base]));
    }
    Fixture { func, inputs }
}

/// `s += y[i]` (in `it`) over `n` elements of `elem` bytes.
fn sum_loop(name: &str, elem: u8, it: IntTy) -> Func {
    let (mut f, p) = func(name, 2, &[Cls::I]);
    let (y, n) = (p[0], p[1]);
    let [i, s, c, off, a, v] = std::array::from_fn(|_| f.vreg(Cls::I));
    let [b0, head, body, exit] = std::array::from_fn(|_| f.block());
    fill(&mut f, b0, vec![Inst::Iconst(i, 0), Inst::Iconst(s, 0)], Term::Jump(head));
    fill(&mut f, head, vec![Inst::ICmp(Cond::Lt, false, c, i, n)], Term::Branch(c, body, exit));
    fill(&mut f, body, vec![
        Inst::IBinI(IOp::Shl, U64, off, i, elem.trailing_zeros() as i64),
        Inst::IBin(IOp::Add, U64, a, y, off),
        Inst::Load(Mem::Int(elem, it.signed), v, a, 0),
        Inst::IBin(IOp::Add, it, s, s, v),
        Inst::IBinI(IOp::Add, U64, i, i, 1),
    ], Term::Jump(head));
    fill(&mut f, exit, vec![], Term::Ret1(s));
    f
}

/// Family 6: an integer sum reduction (vectorize_reductions, unroll_loops), u32 elements.
fn sum_u32() -> Fixture {
    let func = sum_loop("sum_u32", 4, U32);
    let inputs = [0u64, 1, 3, 4, 7, 8, 16, 33, 37].iter().map(|&n| EvalInput { args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::I(n)], bufs: vec![pattern(4 * 37, 3)], ro: Vec::new() }).collect();
    Fixture { func, inputs }
}

/// Family 6: an integer sum reduction over i64 elements.
fn sum_i64() -> Fixture {
    let func = sum_loop("sum_i64", 8, I64);
    let inputs = [0u64, 1, 2, 5, 9, 20].iter().map(|&n| EvalInput { args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::I(n)], bufs: vec![pattern(8 * 20, 4)], ro: Vec::new() }).collect();
    Fixture { func, inputs }
}

/// Family 6: a loop of constant trip count 4 (unroll_const_loops).
fn const_trip() -> Fixture {
    let (mut f, p) = func("const_trip", 1, &[Cls::I]);
    let [i, acc, c] = std::array::from_fn(|_| f.vreg(Cls::I));
    let [b0, head, body, exit] = std::array::from_fn(|_| f.block());
    fill(&mut f, b0, vec![Inst::Iconst(i, 0), Inst::Mov(acc, p[0])], Term::Jump(head));
    fill(&mut f, head, vec![Inst::ICmpI(Cond::Lt, false, c, i, 4)], Term::Branch(c, body, exit));
    fill(&mut f, body, vec![Inst::IBinI(IOp::Mul, U64, acc, acc, 3), Inst::IBin(IOp::Add, U64, acc, acc, i), Inst::IBinI(IOp::Add, U64, i, i, 1)], Term::Jump(head));
    fill(&mut f, exit, vec![], Term::Ret1(acc));
    let inputs = [0u64, 1, u64::MAX, 12345].iter().map(|&x| EvalInput { args: ints(&[x]), ..EvalInput::default() }).collect();
    Fixture { func: f, inputs }
}

/// Family 6: a branch on a loop-invariant condition (unswitch_loops).
fn unswitch() -> Fixture {
    let (mut f, p) = func("unswitch", 2, &[Cls::I]);
    let (n, k) = (p[0], p[1]);
    let [i, acc, kk, nn, c, t] = std::array::from_fn(|_| f.vreg(Cls::I));
    let [b0, head, body, ta, tb, latch, exit] = std::array::from_fn(|_| f.block());
    fill(&mut f, b0, vec![Inst::Iconst(i, 0), Inst::Iconst(acc, 0), Inst::IBinI(IOp::And, U64, kk, k, 1), Inst::IBinI(IOp::And, U64, nn, n, 31)], Term::Jump(head));
    fill(&mut f, head, vec![Inst::ICmp(Cond::Lt, false, c, i, nn)], Term::Branch(c, body, exit));
    fill(&mut f, body, vec![], Term::Branch(kk, ta, tb));
    fill(&mut f, ta, vec![Inst::IBinI(IOp::Shl, U64, t, i, 1), Inst::IBin(IOp::Add, U64, acc, acc, t)], Term::Jump(latch));
    fill(&mut f, tb, vec![Inst::IBin(IOp::Xor, U64, acc, acc, i)], Term::Jump(latch));
    fill(&mut f, latch, vec![Inst::IBinI(IOp::Add, U64, i, i, 1)], Term::Jump(head));
    fill(&mut f, exit, vec![], Term::Ret1(acc));
    let inputs = [(0u64, 0u64), (0, 1), (5, 0), (5, 1), (31, 1), (32, 0), (17, 2)].iter().map(|&(n, k)| EvalInput { args: ints(&[n, k]), ..EvalInput::default() }).collect();
    Fixture { func: f, inputs }
}

/// Family 6: `dst[i] = src[i] * 2 + 1` over u32 elements, on disjoint, overlapping (both
/// directions) and identical slices.
fn stream_map() -> Fixture {
    let (mut f, p) = func("stream_map", 3, &[]);
    let (dst, src, n) = (p[0], p[1], p[2]);
    let [i, c, off, sa, v, v2, v3, da] = std::array::from_fn(|_| f.vreg(Cls::I));
    let [b0, head, body, exit] = std::array::from_fn(|_| f.block());
    fill(&mut f, b0, vec![Inst::Iconst(i, 0)], Term::Jump(head));
    fill(&mut f, head, vec![Inst::ICmp(Cond::Lt, false, c, i, n)], Term::Branch(c, body, exit));
    fill(&mut f, body, vec![
        Inst::IBinI(IOp::Shl, U64, off, i, 2),
        Inst::IBin(IOp::Add, U64, sa, src, off),
        Inst::Load(Mem::Int(4, false), v, sa, 0),
        Inst::IBinI(IOp::Shl, U32, v2, v, 1),
        Inst::IBinI(IOp::Add, U32, v3, v2, 1),
        Inst::IBin(IOp::Add, U64, da, dst, off),
        Inst::Store(Mem::Int(4, false), da, 0, v3),
        Inst::IBinI(IOp::Add, U64, i, i, 1),
    ], Term::Jump(head));
    fill(&mut f, exit, vec![], Term::Ret0);
    let mut inputs = Vec::new();
    for n in [0u64, 1, 5, 16] {
        inputs.push(EvalInput { args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::Buf { buf: 1, off: 0 }, Arg::I(n)], bufs: vec![vec![0; 64], pattern(64, 5)], ro: Vec::new() });
    }
    for (d, s, n) in [(4u32, 0u32, 1u64), (4, 0, 5), (4, 0, 15), (0, 4, 15), (0, 0, 16)] {
        inputs.push(EvalInput { args: vec![Arg::Buf { buf: 0, off: d }, Arg::Buf { buf: 0, off: s }, Arg::I(n)], bufs: vec![pattern(64, 6)], ro: Vec::new() });
    }
    Fixture { func: f, inputs }
}

/// Family 6: `dst[i] = a[i + 1] + b[i]` over bytes, `i` a copy of the counter made before the
/// counter moves on (an inlined `Zip::next`), on disjoint, overlapping and identical slices.
pub(crate) fn byte_zip() -> Fixture {
    let (mut f, p) = func("byte_zip", 4, &[]);
    let (dst, a, b, n) = (p[0], p[1], p[2], p[3]);
    let [k, i, c, pa, pb, pd, x, y, z] = std::array::from_fn(|_| f.vreg(Cls::I));
    let [b0, head, body, exit] = std::array::from_fn(|_| f.block());
    fill(&mut f, b0, vec![Inst::Iconst(k, 0)], Term::Jump(head));
    fill(&mut f, head, vec![Inst::Mov(i, k), Inst::ICmp(Cond::Lt, false, c, k, n)], Term::Branch(c, body, exit));
    fill(&mut f, body, vec![
        Inst::IBinI(IOp::Add, U64, k, k, 1),
        Inst::IBin(IOp::Add, U64, pa, a, i),
        Inst::IBin(IOp::Add, U64, pb, i, b),
        Inst::Load(Mem::Int(1, false), x, pa, 1),
        Inst::Load(Mem::Int(1, false), y, pb, 0),
        Inst::IBin(IOp::Add, U8, z, x, y),
        Inst::IBin(IOp::Add, U64, pd, dst, i),
        Inst::Store(Mem::Int(1, false), pd, 0, z),
    ], Term::Jump(head));
    fill(&mut f, exit, vec![], Term::Ret0);
    let mut inputs = Vec::new();
    for n in [0u64, 1, 15, 16, 33, 200] {
        inputs.push(EvalInput { args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::Buf { buf: 1, off: 0 }, Arg::Buf { buf: 2, off: 3 }, Arg::I(n)], bufs: vec![vec![0; 208], pattern(208, 7), pattern(208, 8)], ro: Vec::new() });
    }
    for (d, a, b) in [(1u32, 0u32, 0u32), (0, 0, 0), (5, 0, 40), (0, 7, 1), (40, 0, 39)] {
        inputs.push(EvalInput { args: vec![Arg::Buf { buf: 0, off: d }, Arg::Buf { buf: 0, off: a }, Arg::Buf { buf: 0, off: b }, Arg::I(150)], bufs: vec![pattern(208, 9)], ro: Vec::new() });
    }
    Fixture { func: f, inputs }
}

// ------------------------------------------------------------------ family 7: random CFGs

/// xorshift64*: a fixed sequence per seed on every host.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn pick<T: Copy>(&mut self, xs: &[T]) -> T {
        xs[self.below(xs.len() as u64) as usize]
    }
    /// an immediate (fits i32), small values and edges more often
    fn imm(&mut self) -> i64 {
        match self.below(4) {
            0 => self.below(8) as i64,
            1 => self.pick(&[-1, i32::MIN as i64, i32::MAX as i64, 255, 1 << 16]),
            _ => self.next() as i32 as i64,
        }
    }
}

/// `a` as a value of `it` (an operand of a narrow operation holds a value of its type).
fn narrowed(f: &mut Func, code: &mut Vec<Inst>, a: VReg, it: IntTy) -> VReg {
    if it.bits == 64 {
        return a;
    }
    let t = f.vreg(Cls::I);
    code.push(Inst::Conv(Conv::IntToInt(it), t, a));
    t
}

/// `k` as an immediate of `it`: in its range, fitting i32.
fn narrow_imm(k: i64, it: IntTy) -> i64 {
    match (it.bits, it.signed) {
        (64, _) => k,
        (32, true) => k as i32 as i64,
        (32, false) => k & 0x7fff_ffff,
        (bits, true) => k << (64 - bits) >> (64 - bits),
        (bits, false) => k & ((1i64 << bits) - 1),
    }
}

/// Straight-line code over the pool: every operand is a pool vreg (defined in the entry) or a
/// temporary defined just before; division only by nonzero constants other than -1 (in a
/// register, as lowering leaves them), shifts by
/// amounts below 64, narrow operations on values of their type with immediates in its range.
fn random_ops(f: &mut Func, r: &mut Rng, pool: &[VReg], slot: VReg, code: &mut Vec<Inst>, n: u64) {
    let conds = [Cond::Eq, Cond::Ne, Cond::Lt, Cond::Le, Cond::Gt, Cond::Ge];
    let wrapping = [IOp::Add, IOp::Sub, IOp::Mul, IOp::And, IOp::Or, IOp::Xor];
    for _ in 0..n {
        let (d, a, b) = (r.pick(pool), r.pick(pool), r.pick(pool));
        match r.below(14) {
            0 => code.push(Inst::IBin(r.pick(&wrapping), U64, d, a, b)),
            1 => {
                let it = r.pick(&[U64, I64, U32, I32, U8, I16]);
                let k = narrow_imm(r.imm(), it);
                let src = narrowed(f, code, a, it);
                code.push(Inst::IBinI(r.pick(&wrapping), it, d, src, k));
            }
            2 => {
                let t = f.vreg(Cls::I);
                code.push(Inst::IBinI(IOp::And, U64, t, b, 63));
                code.push(Inst::IBin(r.pick(&[IOp::Shl, IOp::Shr]), r.pick(&[U64, I64]), d, a, t));
            }
            3 => code.push(Inst::IBinI(r.pick(&[IOp::Shl, IOp::Shr]), r.pick(&[U64, I64]), d, a, r.below(64) as i64)),
            4 => {
                let k = 2 + r.below(99) as i64;
                let (op, it) = (r.pick(&[IOp::Div, IOp::Rem]), r.pick(&[U64, I64]));
                let c = f.vreg(Cls::I);
                code.push(Inst::Iconst(c, if r.below(2) == 0 { k } else { -k }));
                code.push(Inst::IBin(op, it, d, a, c));
            }
            5 => code.push(Inst::ICmp(r.pick(&conds), r.below(2) == 0, d, a, b)),
            6 => code.push(Inst::ICmpI(r.pick(&conds), r.below(2) == 0, d, a, r.imm())),
            7 => {
                let c = r.pick(pool);
                code.push(Inst::Sel(d, c, a, b));
            }
            8 => code.push(Inst::Conv(Conv::IntToInt(r.pick(&[U8, I8, U16, I16, U32, I32])), d, a)),
            9 => code.push(Inst::IBit(r.pick(&[BitOp::Popcnt, BitOp::Clz, BitOp::Ctz, BitOp::Bswap, BitOp::Rev]), d, a)),
            10 => {
                let it = r.pick(&[U64, I32, U16]);
                let src = narrowed(f, code, a, it);
                code.push(if r.below(2) == 0 { Inst::INeg(it, d, src) } else { Inst::INot(it, d, src) });
            }
            11 => {
                let size = r.pick(&[1u8, 2, 4, 8]);
                let off = r.below(17 - size as u64) as i32;
                code.push(Inst::Store(Mem::Int(size, false), slot, off, a));
            }
            12 => {
                let size = r.pick(&[1u8, 2, 4, 8]);
                let off = r.below(17 - size as u64) as i32;
                code.push(Inst::Load(Mem::Int(size, r.below(2) == 0), d, slot, off));
            }
            _ => code.push(Inst::IBin(IOp::MulHi, r.pick(&[U64, I64]), d, a, b)),
        }
    }
}

/// A test of pool values for a branch: a fresh vreg defined by a compare.
fn random_test(f: &mut Func, r: &mut Rng, pool: &[VReg], code: &mut Vec<Inst>) -> VReg {
    let c = f.vreg(Cls::I);
    let (a, b) = (r.pick(pool), r.pick(pool));
    let cond = r.pick(&[Cond::Eq, Cond::Ne, Cond::Lt, Cond::Le, Cond::Gt, Cond::Ge]);
    code.push(if r.below(2) == 0 { Inst::ICmp(cond, r.below(2) == 0, c, a, b) } else { Inst::ICmpI(cond, r.below(2) == 0, c, a, r.imm()) });
    c
}

fn seal(f: &mut Func, b: u32, code: &mut Vec<Inst>, term: Term) {
    fill(f, b, std::mem::take(code), term);
}

/// Family 7: a small random function of two integers and a 16-byte result buffer: straight
/// code, diamonds, counted loops (at most 7 trips) and early returns over a pool of values
/// defined in the entry, and one 16-byte stack slot written there first.
pub(crate) fn random_fixture(seed: u64) -> Fixture {
    let mut r = Rng::new(seed);
    let (mut f, p) = func(&format!("random_{}", seed), 3, &[Cls::I]);
    let (x0, x1, out) = (p[0], p[1], p[2]);
    let slot = f.slot(16, 8);
    let sa = f.vreg(Cls::I);
    let pool: Vec<VReg> = (0..6).map(|_| f.vreg(Cls::I)).collect();
    let mut cur = f.block();
    let mut code = vec![Inst::SlotAddr(sa, slot), Inst::Mov(pool[0], x0), Inst::Mov(pool[1], x1)];
    for &v in &pool[2..] {
        let k = r.imm();
        code.push(Inst::Iconst(v, k));
    }
    code.push(Inst::Store(Mem::Int(8, false), sa, 0, pool[2]));
    code.push(Inst::Store(Mem::Int(8, false), sa, 8, pool[3]));
    for _ in 0..1 + r.below(4) {
        match r.below(5) {
            0 | 1 => {
                let n = 1 + r.below(4);
                random_ops(&mut f, &mut r, &pool, sa, &mut code, n);
            }
            2 => {
                let c = random_test(&mut f, &mut r, &pool, &mut code);
                let [bt, be, join] = std::array::from_fn(|_| f.block());
                seal(&mut f, cur, &mut code, Term::Branch(c, bt, be));
                let n = 1 + r.below(3);
                random_ops(&mut f, &mut r, &pool, sa, &mut code, n);
                seal(&mut f, bt, &mut code, Term::Jump(join));
                let n = r.below(3);
                random_ops(&mut f, &mut r, &pool, sa, &mut code, n);
                seal(&mut f, be, &mut code, Term::Jump(join));
                cur = join;
            }
            3 => {
                let [i, bound, c] = std::array::from_fn(|_| f.vreg(Cls::I));
                code.push(Inst::Iconst(i, 0));
                if r.below(2) == 0 {
                    code.push(Inst::Iconst(bound, r.below(6) as i64));
                } else {
                    let v = r.pick(&pool);
                    code.push(Inst::IBinI(IOp::And, U64, bound, v, 7));
                }
                let [head, body, exit] = std::array::from_fn(|_| f.block());
                seal(&mut f, cur, &mut code, Term::Jump(head));
                code.push(Inst::ICmp(Cond::Lt, false, c, i, bound));
                seal(&mut f, head, &mut code, Term::Branch(c, body, exit));
                let n = 1 + r.below(4);
                random_ops(&mut f, &mut r, &pool, sa, &mut code, n);
                code.push(Inst::IBinI(IOp::Add, U64, i, i, 1));
                seal(&mut f, body, &mut code, Term::Jump(head));
                cur = exit;
            }
            _ => {
                let c = random_test(&mut f, &mut r, &pool, &mut code);
                let [rb, cont] = std::array::from_fn(|_| f.block());
                seal(&mut f, cur, &mut code, Term::Branch(c, rb, cont));
                let rv = f.vreg(Cls::I);
                let (a, b) = (r.pick(&pool), r.pick(&pool));
                code.extend([Inst::IBin(IOp::Xor, U64, rv, a, b), Inst::Store(Mem::Int(8, false), out, 0, rv)]);
                seal(&mut f, rb, &mut code, Term::Ret1(rv));
                cur = cont;
            }
        }
    }
    let [h, l] = std::array::from_fn(|_| f.vreg(Cls::I));
    code.push(Inst::Load(Mem::Int(8, false), l, sa, 0));
    code.push(Inst::Mov(h, l));
    for &v in &pool {
        code.push(Inst::IBinI(IOp::Mul, U64, h, h, 1_000_003));
        code.push(Inst::IBin(IOp::Xor, U64, h, h, v));
    }
    code.extend([Inst::Store(Mem::Int(8, false), out, 0, h), Inst::Store(Mem::Int(4, false), out, 8, pool[1])]);
    seal(&mut f, cur, &mut code, Term::Ret1(h));
    let edges = [0u64, 1, u64::MAX, 1 << 63, 0x7fff_ffff, 0x8000_0000, 7];
    let inputs = (0..5).map(|k| {
        let (x, y) = if k < 2 { (r.pick(&edges), r.pick(&edges)) } else { (r.next(), r.next()) };
        EvalInput { args: vec![Arg::I(x), Arg::I(y), Arg::Buf { buf: 0, off: 0 }], bufs: vec![vec![0; 16]], ro: Vec::new() }
    }).collect();
    Fixture { func: f, inputs }
}

// ------------------------------------------------------------------ tests

#[test]
fn pass_oracle_fixture_names_select_only_fixtures() {
    let names: Vec<String> = all_fixtures().into_iter().map(|fx| fx.func.name().to_string()).collect();
    assert!(names.iter().all(|n| n.starts_with(PREFIX)));
    let mut sorted = names.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), names.len(), "fixture names repeat: {:?}", names);
}

#[test]
fn pass_oracle_arith_div_rem_narrowing() {
    check(&arith());
}

#[test]
fn pass_oracle_float_nan_and_signed_zero() {
    check(&float());
}

#[test]
fn pass_oracle_slots_aliasing_and_sroa() {
    check(&slots());
}

#[test]
fn pass_oracle_licm_invariants_and_captures() {
    check(&licm());
}

#[test]
fn pass_oracle_bounds_checks_keep_their_traps() {
    for fx in [bce(), bce_offset(), bce_base()] {
        let traps = baseline(&fx).iter().filter(|o| matches!(o, EvalOutcome::Trap(_))).count();
        assert!(traps > 0 && traps < fx.inputs.len(), "{}: the inputs must both trap and return", fx.func.name());
        check(&fx);
    }
}

#[test]
fn pass_oracle_loop_transforms() {
    for fx in [sum_u32(), sum_i64(), const_trip(), unswitch(), stream_map()] {
        check(&fx);
    }
}

#[test]
fn forwarding_indexed_reads_rebases_each_address_at_its_own_position() {
    let (mut f, p) = func("rebase_indexed", 2, &[Cls::I]);
    let (sa, sb) = (f.slot(24, 8), f.slot(16, 8));
    let [a, src, b, alias, ptr, value] = std::array::from_fn(|_| f.vreg(Cls::I));
    let entry = f.block();
    let m = Mem::Int(8, false);
    fill(&mut f, entry, vec![
        Inst::SlotAddr(a, sa), Inst::Store(m, a, 8, p[0]), Inst::Store(m, a, 16, p[1]),
        Inst::IBinI(IOp::Add, U64, src, a, 8), Inst::SlotAddr(b, sb), Inst::Copy(b, src, 16),
        Inst::SlotAddr(alias, sb), Inst::IBin(IOp::Add, U64, ptr, alias, p[0]), Inst::Load(m, value, ptr, 0),
    ], Term::Ret1(value));
    f.blocks.at_mut(0).set_all_pos(1..=9);
    let inputs = [0, 8].map(|i| EvalInput { args: ints(&[i, 42]), ..EvalInput::default() }).into();
    let mut fx = Fixture { func: f, inputs };
    let expected = baseline(&fx);
    assert!(crate::opt::forward_slot_copies(&mut fx.func));
    assert_eq!(fx.func.blocks.pos(0), [1, 2, 3, 4, 5, 5, 7, 7, 8, 9]);
    assert_eq!(baseline(&fx), expected);
}

#[test]
fn unrolling_sees_counter_initializers_copied_by_an_earlier_loop() {
    let (mut f, _) = func("copied_init", 0, &[Cls::I]);
    let [i, j, acc, c, d] = std::array::from_fn(|_| f.vreg(Cls::I));
    let [entry, first, head, body, done] = std::array::from_fn(|_| f.block());
    fill(&mut f, entry, vec![Inst::Iconst(i, 0), Inst::Iconst(acc, 0)], Term::Jump(first));
    fill(&mut f, first, vec![Inst::Iconst(j, 0), Inst::IBinI(IOp::Add, U64, i, i, 1),
        Inst::ICmpI(Cond::Lt, false, c, i, 2)], Term::Branch(c, first, head));
    fill(&mut f, head, vec![Inst::ICmpI(Cond::Lt, false, d, j, 2)], Term::Branch(d, body, done));
    fill(&mut f, body, vec![Inst::IBin(IOp::Add, U64, acc, acc, j),
        Inst::IBinI(IOp::Add, U64, j, j, 1)], Term::Jump(head));
    fill(&mut f, done, vec![], Term::Ret1(acc));
    let mut fx = Fixture { func: f, inputs: vec![EvalInput::default()] };
    let expected = baseline(&fx);
    let blocks = fx.func.blocks.len();
    assert!(crate::loops::unroll_const_loops(&Options::default(), &mut fx.func));
    // The second loop no longer has a single outside definition of j.
    assert_eq!(fx.func.blocks.len(), blocks + 2);
    assert_eq!(baseline(&fx), expected);
}

#[test]
fn size_unroll_preserves_a_comparison_returned_after_one_trip() {
    let (mut f, p) = func("returned_comparison", 1, &[Cls::I]);
    let [i, c] = std::array::from_fn(|_| f.vreg(Cls::I));
    let [entry, head, body, exit] = std::array::from_fn(|_| f.block());
    fill(&mut f, entry, vec![Inst::Iconst(i, 0)], Term::Jump(head));
    fill(&mut f, head, vec![Inst::ICmpI(Cond::Lt, false, c, i, 1)], Term::Branch(c, body, exit));
    fill(&mut f, body, vec![Inst::IBinI(IOp::Add, U64, i, i, 1)], Term::Jump(head));
    for live in [true, false] {
        fill(&mut f, exit, vec![], Term::Ret1(if live { c } else { p[0] }));
        let input = EvalInput { args: ints(&[7]), ..EvalInput::default() };
        let mut fx = Fixture { func: f.clone(), inputs: vec![input] };
        let expected = baseline(&fx);
        let changed = crate::loops::unroll_const_loops_with_objective(&Options::default(), &mut fx.func, crate::OptObjective::SizeRaw);
        assert_eq!(changed, !live);
        assert_eq!(baseline(&fx), expected);
    }
}

#[test]
fn known_branches_revisit_join_without_changing_sibling_edges() {
    let (mut f, p) = func("flag_join", 1, &[Cls::I]);
    let flag = f.vreg(Cls::I);
    let [entry, clear, join, yes, no, done, trap] = std::array::from_fn(|_| f.block());
    fill(&mut f, entry, vec![Inst::Iconst(flag, 1)], Term::Branch(p[0], join, clear));
    fill(&mut f, clear, vec![Inst::Iconst(flag, 0)], Term::Jump(join));
    // The short path reaches the join first. Its constant must be lost
    // when the longer path arrives, then refined separately on each edge.
    fill(&mut f, join, vec![], Term::Branch(flag, yes, no));
    fill(&mut f, yes, vec![], Term::Branch(flag, done, trap));
    fill(&mut f, no, vec![], Term::Branch(flag, trap, done));
    fill(&mut f, done, vec![], Term::Ret1(flag));
    fill(&mut f, trap, vec![], Term::Unreachable);
    let inputs = [0, 1].map(|x| EvalInput { args: ints(&[x]), ..EvalInput::default() });
    let mut fx = Fixture { func: f, inputs: inputs.into() };
    let expected = baseline(&fx);
    assert!(crate::opt::fold_known_branches(&mut fx.func));
    assert_eq!(fx.func.blocks[join as usize].term, Term::Branch(flag, yes, no));
    for b in [yes, no] { assert_eq!(fx.func.blocks[b as usize].term, Term::Jump(done)); }
    assert_eq!(baseline(&fx), expected);
}

#[test]
fn known_branches_apply_definitions_in_order_across_groups() {
    let (mut f, p) = func("flag_groups", 1, &[Cls::I]);
    let mut b = f.block();
    let trap = f.block();
    let mut tests = Vec::new();
    // More than one register group. A def chain lists the final write
    // first, and the condition is discovered before its operand.
    for _ in 0..70 {
        let [v, c] = std::array::from_fn(|_| f.vreg(Cls::I));
        let next = f.block();
        fill(&mut f, b, vec![Inst::Iconst(v, 0), Inst::Iconst(v, 1),
            Inst::ICmpI(Cond::Eq, false, c, v, 1)], Term::Branch(c, next, trap));
        tests.push((b, next));
        b = next;
    }
    fill(&mut f, b, vec![], Term::Ret1(p[0]));
    fill(&mut f, trap, vec![], Term::Unreachable);
    assert!(crate::opt::fold_known_branches(&mut f));
    f.verify().unwrap();
    for (b, next) in tests { assert_eq!(f.blocks[b as usize].term, Term::Jump(next)); }
}

#[test]
fn pass_oracle_random_cfgs_64_seeds() {
    for seed in 0..64 {
        check(&random_fixture(seed));
    }
}
