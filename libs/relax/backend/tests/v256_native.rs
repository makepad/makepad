//! Native 256-bit vectors (`Cls::V256`, the x64 vectoriser's with AVX2) compute bit for bit what
//! their 128-bit halves (`legal::split_v256`) compute: every lane-wise op the vectoriser widens
//! (`pair256::op256`, `op256_ints`) and the broadcasts. On x86-64: AVX2 code next to the halves'
//! code, ymm code that clears the upper state before it returns, and the halves for a CPU
//! without AVX2 (AVX's own 256-bit forms aside). On AArch64: the back end's halves next to the
//! evaluator's. A 256-bit value stored to a stack slot keeps all 32 bytes through sroa.
//! Native 512-bit vectors (`Cls::V512`, the vectoriser's with AVX-512) likewise compute what
//! their halves (`legal::split_v512`, then `split_v256`) evaluate to, every op `pair256::op512` names.
use relax_backend::rir::*;

/// `d[..32] = op(a[..32], b[..32])`: a unary op reads `a`, a broadcast the 8 bytes at `a`.
fn func(op: VX) -> Func {
    func_of(op, Cls::V256)
}

/// `func` on vectors of class `cls` (the bytes its vectors hold at `a`, `b` and `d`).
fn func_of(op: VX, cls: Cls) -> Func {
    let mut f = Func::new(format!("{op:?}"), 0);
    let [a, b, d] = std::array::from_fn(|_| f.vreg(Cls::I));
    let [x, y, z] = std::array::from_fn(|_| f.vreg(cls));
    f.params = vec![a, b, d];
    f.block();
    let mut insts = if let VX::Splat(_) = op {
        let s = f.vreg(Cls::I);
        vec![Inst::Load(Mem::Int(8, false), s, a, 0), Inst::VX(op, z, s, s)]
    } else {
        vec![Inst::VLoad(x, a, 0), Inst::VLoad(y, b, 0), Inst::VX(op, z, x, if op.arity() == 1 { x } else { y })]
    };
    insts.push(Inst::VStore(d, 0, z));
    f.blocks[0].pos = vec![1; insts.len()];
    f.blocks[0].insts = insts;
    f.blocks[0].term = Term::Ret(vec![]);
    f.verify().unwrap();
    f
}

const CONDS: [Cond; 6] = [Cond::Eq, Cond::Ne, Cond::Lt, Cond::Le, Cond::Gt, Cond::Ge];

/// The ops with a 256-bit form, at each width they have it, and the broadcasts.
fn ops() -> Vec<VX> {
    use VW::*;
    let mut v = Vec::new();
    for w in [B, H, S, D] {
        v.extend([VX::Add(w), VX::Sub(w), VX::CmpEq(w), VX::CmpGtS(w), VX::ZipLo(w), VX::ZipHi(w), VX::Neg(w), VX::Splat(w)]);
        v.extend(CONDS.map(|c| VX::ICmp(c, w)));
    }
    for w in [B, H, S] {
        v.extend([VX::MinS(w), VX::MaxS(w), VX::MinU(w), VX::MaxU(w), VX::Abs(w)]);
    }
    for w in [B, H] {
        v.extend([VX::AddSatU(w), VX::SubSatU(w), VX::AddSatS(w), VX::SubSatS(w), VX::AvgU(w)]);
    }
    v.extend([VX::MulLo(H), VX::MulLo(S), VX::ByteShuffle, VX::MaddH, VX::MaddUbs, VX::SadU8, VX::PackUsH, VX::PackSsH, VX::PackSsS, VX::PackUsS]);
    v.extend([VX::And, VX::Or, VX::Xor, VX::AndNot]);
    for (w, k) in [(H, 1), (H, 15), (S, 1), (S, 31), (D, 1), (D, 63)] {
        v.extend([VX::ShlI(w, k), VX::ShrUI(w, k)]);
        if w != D {
            v.push(VX::ShrSI(w, k));
        }
    }
    v.extend([VX::ShlV(S), VX::ShlV(D), VX::ShrUV(S), VX::ShrUV(D), VX::ShrSV(S), VX::IToF(S), VX::FToI(S)]);
    for w in [S, D] {
        v.extend([VX::FAdd(w, NanBits::Host), VX::FSub(w, NanBits::Host), VX::FMul(w, NanBits::Host), VX::FDiv(w, NanBits::Host)]);
        v.extend([VX::FMinLt(w), VX::FMaxGt(w), VX::FNeg(w), VX::FAbs(w), VX::FSqrt(w, NanBits::Host)]);
        v.extend([RoundTo::Even, RoundTo::Floor, RoundTo::Ceil, RoundTo::Trunc, RoundTo::Away].map(|r| VX::FRound(w, r)));
        v.extend(CONDS.map(|c| VX::FCmp(c, w)));
    }
    v
}

/// The ops with a 512-bit form for a CPU with every AVX-512 extension the emitter uses
/// (`pair256::op512`), and the broadcasts.
fn ops512() -> Vec<VX> {
    let every = relax_session::options::CpuFeatures { avx: true, avx2: true, fma: true, avx512: true, avx512bw: true, ..Default::default() };
    ops().into_iter().filter(|&op| relax_backend::pair256::op512(&every, op)).collect()
}

/// The float lanes `op` reads, if it reads floats.
#[cfg(unix)]
fn float_lanes(op: VX) -> Option<VW> {
    match op {
        VX::FAdd(w, _) | VX::FSub(w, _) | VX::FMul(w, _) | VX::FDiv(w, _) | VX::FSqrt(w, _) | VX::FMinLt(w) | VX::FMaxGt(w) | VX::FCmp(_, w) => Some(w),
        VX::FNeg(w) | VX::FAbs(w) | VX::FRound(w, _) | VX::FToI(w) => Some(w),
        _ => None,
    }
}

/// `n` bytes for an operand of `op`: float lanes of specials, small numbers and random bits;
/// integer bytes random or extreme.
#[cfg(unix)]
fn input(rng: &mut u64, op: VX, n: usize) -> Vec<u8> {
    let mut next = || {
        *rng ^= *rng << 13;
        *rng ^= *rng >> 7;
        *rng ^= *rng << 17;
        *rng
    };
    let mut out = vec![0u8; n];
    match float_lanes(op) {
        Some(w) => {
            let size = if w == VW::D { 8 } else { 4 };
            for lane in out.chunks_mut(size) {
                let r = next();
                let x = match (r % 4, size) {
                    (0, _) => next(),
                    (1, 8) => [0.0f64, -0.0, 0.5, -2.5, 1.0e300, f64::INFINITY, f64::NEG_INFINITY, f64::NAN, 1.0e-310][(r >> 8) as usize % 9].to_bits(),
                    (1, _) => u64::from([0.0f32, -0.0, 0.5, -2.5, 3.0e9, f32::INFINITY, f32::NEG_INFINITY, f32::NAN, 1.0e-40][(r >> 8) as usize % 9].to_bits()),
                    (_, 8) => ((((r >> 11) % 2001) as f64) / 100.0 - 10.0).to_bits(),
                    _ => u64::from(((((r >> 11) % 2001) as f32) / 100.0 - 10.0).to_bits()),
                };
                lane.copy_from_slice(&x.to_le_bytes()[..size]);
            }
        }
        None => {
            for byte in &mut out {
                let r = next();
                *byte = if r % 4 == 0 { [0x00, 0x7f, 0x80, 0xff][(r >> 8) as usize % 4] } else { (r >> 16) as u8 };
            }
        }
    }
    out
}

/// `op`'s two operands of `n` bytes (`input`); a variable shift's counts within their lanes
/// (`VX::ShlV`).
#[cfg(unix)]
fn inputs(rng: &mut u64, op: VX, n: usize) -> (Vec<u8>, Vec<u8>) {
    let (a, mut b) = (input(rng, op, n), input(rng, op, n));
    if let VX::ShlV(w) | VX::ShrSV(w) | VX::ShrUV(w) = op {
        for lane in b.chunks_mut(w.bits() as usize / 8) {
            lane[0] %= w.bits() as u8;
            lane[1..].fill(0);
        }
    }
    (a, b)
}

/// Runs code taking `(a, b, d)` (the host's C ABI) on the bytes at `a` and `b` (as many each); as
/// many at `d`.
#[cfg(unix)]
fn run(code: &relax_backend::exec::Code, a: &[u8], b: &[u8]) -> Vec<u8> {
    assert_eq!(a.len(), b.len());
    let mut d = vec![0u8; a.len()];
    // SAFETY: the code is a `func_of` body for this CPU and vectors of a.len() bytes: it reads
    // that many at `a` and at `b` and writes that many at `d`, which all hold them
    unsafe {
        let entry: relax_backend::host_fn_ptr!(fn(*const u8, *const u8, *mut u8)) = std::mem::transmute(code.ptr());
        entry(a.as_ptr(), b.as_ptr(), d.as_mut_ptr());
    }
    d
}

#[test]
fn halves_verify() {
    for op in ops() {
        assert!(relax_backend::pair256::op256(op) || relax_backend::pair256::op256_ints(op) || matches!(op, VX::Splat(_)), "{op:?}");
        let mut halves = func(op);
        assert!(relax_backend::legal::split_v256(&mut halves), "{op:?}");
        assert!(!halves.vregs.contains(&Cls::V256), "{op:?}");
        halves.verify().unwrap();
    }
}

/// A 32-byte stack slot `s` written by one 256-bit store over an older 64-bit store to its third
/// word, read back as 256, 64 and 128 bits (`d[..32]`, `d[32..40]`, `d[40..56]`); an 8-byte slot `t`
/// beside it (`d[56..64]`). Returns (f, s, t).
fn through_slots() -> (Func, u32, u32) {
    let mut f = Func::new("through_slots".into(), 0);
    let [a, d, p, pt, k, q, z] = std::array::from_fn(|_| f.vreg(Cls::I));
    let [x, y] = std::array::from_fn(|_| f.vreg(Cls::V256));
    let l = f.vreg(Cls::V128);
    f.params = vec![a, d];
    let (s, t) = (f.slot(32, 16), f.slot(8, 8));
    f.block();
    let u64 = Mem::Int(8, false);
    let insts = vec![
        Inst::SlotAddr(p, s),
        Inst::SlotAddr(pt, t),
        Inst::Iconst(k, 0x5a5a_5a5a_5a5a_5a5a),
        Inst::Store(u64, p, 16, k),
        Inst::VLoad(x, a, 0),
        Inst::VStore(p, 0, x),
        Inst::VLoad(y, p, 0),
        Inst::VStore(d, 0, y),
        Inst::Load(u64, q, p, 16),
        Inst::Store(u64, d, 32, q),
        Inst::VLoad(l, p, 0),
        Inst::VStore(d, 40, l),
        Inst::Store(u64, pt, 0, q),
        Inst::Load(u64, z, pt, 0),
        Inst::Store(u64, d, 56, z),
    ];
    f.blocks[0].pos = vec![1; insts.len()];
    f.blocks[0].insts = insts;
    f.blocks[0].term = Term::Ret(vec![]);
    f.verify().unwrap();
    (f, s, t)
}

/// The 64 bytes `f` writes at `d` from the 32 at `a`, under the evaluator (256-bit values as their
/// halves).
fn slot_outcome(f: &Func, a: &[u8; 32]) -> Vec<u8> {
    use relax_backend::rir_eval::{eval, Arg, EvalInput, EvalOutcome};
    let mut halves = f.clone();
    relax_backend::legal::split_v256(&mut halves);
    halves.verify().unwrap();
    let args = (0..2).map(|buf| Arg::Buf { buf, off: 0 }).collect();
    match eval(&halves, &EvalInput { args, bufs: vec![a.to_vec(), vec![0; 64]], ro: Vec::new() }) {
        EvalOutcome::Return(_, mem) => mem.bufs[1].clone(),
        o => panic!("{o:?}\n{}", halves.dump()),
    }
}

/// sroa keeps a slot that a 256-bit access reaches in memory (a cell holds at most 16 bytes): all
/// 32 stored bytes come back, the upper half too, and not the older word under it. The slot beside
/// it still goes to registers. slot_scan counts the 256-bit read's 32 bytes.
#[test]
fn slot_keeps_all_32_bytes_of_a_v256_store_through_sroa() {
    use relax_backend::passes::{slot_scan, sroa};
    let (mut f, s, t) = through_slots();
    let (s, t) = (s as usize, t as usize);
    assert_eq!(slot_scan(&f).rd_end[s], 32);
    let a: [u8; 32] = std::array::from_fn(|i| (i as u8).wrapping_mul(37).wrapping_add(1));
    let want = [&a[..], &a[16..24], &a[..16], &a[16..24]].concat();
    assert_eq!(slot_outcome(&f, &a), want);
    assert!(sroa(&mut f), "{}", f.dump());
    f.verify().unwrap();
    assert_eq!(slot_outcome(&f, &a), want, "{}", f.dump());
    let sc = slot_scan(&f);
    assert_eq!((sc.writes[s], sc.reads[s], sc.rd_end[s]), (2, 3, 32), "{}", f.dump());
    assert_eq!((sc.writes[t], sc.reads[t]), (0, 0), "{}", f.dump());
}

#[cfg(not(target_arch = "aarch64"))]
mod x64 {
    use super::*;
    use relax_backend::asm::{dis::Insn, dis_x64};

    fn options(avx2: bool) -> relax_session::Options {
        let mut o = relax_session::Options::default();
        o.cpu.avx = true;
        o.cpu.avx2 = avx2;
        o
    }

    /// x64 code for `f` with `o`: its bytes and its instructions.
    fn x64(o: &relax_session::Options, f: &Func) -> (Vec<u8>, Vec<Insn>) {
        let c = relax_backend::x64::compile(o, f, &relax_backend::x64::Env::standalone(true)).unwrap_or_else(|e| panic!("{}: {e}", f.name));
        assert!(c.relocs.is_empty(), "{}", f.name);
        let insns = dis_x64::decode(&c.code[..c.text_len as usize], 0);
        (c.code, insns)
    }

    fn text(code: &[Insn]) -> String {
        code.iter().map(|i| i.text()).collect::<Vec<_>>().join("; ")
    }

    #[test]
    fn only_avx2_code_is_ymm() {
        for op in ops() {
            let f = func(op);
            let (_, wide) = x64(&options(true), &f);
            assert!(wide.iter().any(|i| i.ops.contains("ymm")), "{op:?}: {}", text(&wide));
            let ret = wide.iter().position(|i| i.mnem == "ret").unwrap();
            assert!(wide[..ret].iter().rev().take_while(|i| !i.ops.contains("ymm")).any(|i| i.mnem == "vzeroupper"), "{op:?}: {}", text(&wide));
            // AVX alone: the halves, which pair256 fuses again where AVX has the 256-bit form
            // (RELAX_VERIFY_PASSES: no AVX2 encoding)
            let (_, narrow) = x64(&options(false), &f);
            assert!(relax_backend::pair256::op256(op) || !narrow.iter().any(|i| i.ops.contains("ymm")), "{op:?}: {}", text(&narrow));
        }
    }

    #[cfg(all(target_arch = "x86_64", unix))]
    #[test]
    fn ymm_code_computes_what_its_halves_do() {
        let mut o = relax_session::Options::default();
        o.cpu = relax_backend::x64::detect_cpu(&o);
        if !o.cpu.avx2 {
            return;
        }
        let mut rng = 0x9e37_79b9_7f4a_7c15u64;
        for op in ops() {
            let f = func(op);
            let mut halves = f.clone();
            relax_backend::legal::split_v256(&mut halves);
            let [wide, narrow] = [&f, &halves].map(|f| relax_backend::exec::Code::new(&x64(&o, f).0).unwrap());
            for _ in 0..64 {
                let (a, b) = inputs(&mut rng, op, 32);
                assert_eq!(run(&wide, &a, &b), run(&narrow, &a, &b), "{op:?} {a:02x?} {b:02x?}");
            }
        }
    }

    /// Every extension the EVEX.512 emitter uses (`Gen::z`).
    fn avx512() -> relax_session::Options {
        let mut o = options(true);
        o.cpu.fma = true;
        o.cpu.avx512 = true;
        o.cpu.avx512bw = true;
        o
    }

    /// Why: with AVX-512 a 512-bit body is zmm code (every op `pair256::op512` names), which clears
    /// the upper state before it returns; without AVX-512, or a byte or word op without AVX512BW,
    /// it is its halves, and no zmm register is named.
    #[test]
    fn only_avx512_code_is_zmm() {
        for op in ops512() {
            let f = func_of(op, Cls::V512);
            let (_, wide) = x64(&avx512(), &f);
            assert!(wide.iter().any(|i| i.ops.contains("zmm")), "{op:?}: {}", text(&wide));
            let ret = wide.iter().position(|i| i.mnem == "ret").unwrap();
            assert!(wide[..ret].iter().rev().take_while(|i| !i.ops.contains("zmm")).any(|i| i.mnem == "vzeroupper"), "{op:?}: {}", text(&wide));
            let mut no_bw = avx512();
            no_bw.cpu.avx512bw = false;
            let byte_word = !relax_backend::pair256::op512(&no_bw.cpu, op);
            let (_, narrow) = x64(&no_bw, &f);
            assert_eq!(narrow.iter().any(|i| i.ops.contains("zmm")), !byte_word, "{op:?}: {}", text(&narrow));
            let (_, avx2) = x64(&options(true), &f);
            assert!(!avx2.iter().any(|i| i.ops.contains("zmm")) && avx2.iter().any(|i| i.ops.contains("ymm")), "{op:?}: {}", text(&avx2));
        }
    }

    /// Whether `got` and `want` (the bytes `op` wrote) agree: bit for bit, but in a float result's
    /// lanes any NaN for a NaN (the evaluator's NaN is its own arithmetic's).
    #[cfg(all(target_arch = "x86_64", unix))]
    fn same_result(op: VX, got: &[u8], want: &[u8]) -> bool {
        let float_result = !matches!(op, VX::FCmp(..)) && float_lanes(op).is_some();
        match float_lanes(op) {
            Some(w) if float_result => {
                let size = if w == VW::D { 8 } else { 4 };
                let nan = |x: &[u8]| if size == 8 { f64::from_le_bytes(x.try_into().unwrap()).is_nan() } else { f32::from_le_bytes(x.try_into().unwrap()).is_nan() };
                got.chunks(size).zip(want.chunks(size)).all(|(g, w)| g == w || (nan(g) && nan(w)))
            }
            _ => got == want,
        }
    }

    /// Why: zmm code computes what the halves evaluate to (`legal::split_v512` + `split_v256` +
    /// `rir_eval`), and bit for bit what the halves' own code computes; on a CPU without AVX-512
    /// the back end's halves do.
    #[cfg(all(target_arch = "x86_64", unix))]
    #[test]
    fn zmm_code_computes_what_its_halves_evaluate() {
        let mut o = relax_session::Options::default();
        o.cpu = relax_backend::x64::detect_cpu(&o);
        if !o.cpu.avx2 {
            return;
        }
        let mut no_avx512 = o.clone();
        no_avx512.cpu.avx512 = false;
        let mut rng = 0x2545_f491_4f6c_dd1du64;
        for op in ops512() {
            let f = func_of(op, Cls::V512);
            let native = relax_backend::pair256::op512(&o.cpu, op);
            let [wide, narrow] = [&o, &no_avx512].map(|o| relax_backend::exec::Code::new(&x64(o, &f).0).unwrap());
            for _ in 0..32 {
                let (a, b) = inputs(&mut rng, op, 64);
                let halves = run(&narrow, &a, &b);
                assert!(same_result(op, &halves, &halves_evaluate(&f, &a, &b)), "{op:?} {a:02x?} {b:02x?}");
                if native {
                    assert_eq!(run(&wide, &a, &b), halves, "{op:?} {a:02x?} {b:02x?}");
                }
            }
        }
    }

    /// Why: a 64-bit float's bits broadcast into a 512-bit vector (the lane pair of
    /// `Conv(FToBits)` and `VX::Splat(D)`) fill all eight lanes: `vbroadcastsd zmm, xmm`, never the
    /// 128-bit `vmovddup`, and the upper state is cleared before the return.
    #[test]
    fn f64_splat_into_v512_uses_vbroadcastsd_zmm_and_fills_all_eight_lanes() {
        let mut f = Func::new("splat_f64_v512".into(), 0);
        let [src, dst] = [f.vreg(Cls::I), f.vreg(Cls::I)];
        f.params = vec![src, dst];
        let x = f.vreg(Cls::F64);
        let bits = f.vreg(Cls::I);
        let v = f.vreg(Cls::V512);
        f.block();
        f.blocks[0].insts = vec![
            Inst::Load(Mem::F64, x, src, 0),
            Inst::Conv(Conv::FToBits(true), bits, x),
            Inst::VX(VX::Splat(VW::D), v, bits, bits),
            Inst::VStore(dst, 0, v),
        ];
        f.blocks[0].pos = vec![1; f.blocks[0].insts.len()];
        f.blocks[0].term = Term::Ret(Vec::new());
        f.verify().unwrap();
        let (bytes, insns) = x64(&avx512(), &f);
        assert!(insns.iter().any(|i| i.mnem == "vbroadcastsd" && i.ops.starts_with("zmm")), "{}", text(&insns));
        assert!(!insns.iter().any(|i| i.mnem == "vmovddup"), "{}", text(&insns));
        assert!(insns.iter().any(|i| i.mnem == "vzeroupper"), "{}", text(&insns));
        #[cfg(all(target_arch = "x86_64", unix))]
        {
            if relax_backend::x64::detect_cpu(&relax_session::Options::default()).avx512 {
                let code = relax_backend::exec::Code::new(&bytes).unwrap();
                // SAFETY: the body is fn(src, dst) in the C ABI: it reads 8 bytes at src, writes 64 at dst
                let run_fn: extern "C" fn(*const f64, *mut [f64; 8]) = unsafe { std::mem::transmute(code.ptr()) };
                for val in [1.0f64, -32.16648738005589, 13150.5, -0.0, f64::from_bits(0x7ff8_0000_0000_1234)] {
                    let mut out = [0.0f64; 8];
                    run_fn(&val, &mut out);
                    assert!(out.iter().all(|x| x.to_bits() == val.to_bits()), "{val}: {out:?}");
                }
            }
        }
        let _ = bytes;
    }

    #[test]
    fn f64_splat_into_v256_uses_vbroadcastsd_and_fills_all_four_lanes() {
        // Exercises the x64_lane_pair fusion Conv(FToBits(true)) + VX::Splat(VW::D) into Cls::V256:
        // must broadcast into all 4 f64 lanes via vbroadcastsd ymm, xmm (never 128-bit vmovddup).
        let mut f = Func::new("splat_f64_v256".into(), 0);
        let [src, dst] = [f.vreg(Cls::I), f.vreg(Cls::I)];
        f.params = vec![src, dst];
        let x = f.vreg(Cls::F64);
        let bits = f.vreg(Cls::I);
        let v = f.vreg(Cls::V256);
        f.block();
        f.blocks[0].insts = vec![
            Inst::Load(Mem::F64, x, src, 0),
            Inst::Conv(Conv::FToBits(true), bits, x),
            Inst::VX(VX::Splat(VW::D), v, bits, bits),
            Inst::VStore(dst, 0, v),
        ];
        f.blocks[0].pos = vec![1; f.blocks[0].insts.len()];
        f.blocks[0].term = Term::Ret(Vec::new());
        f.verify().unwrap();

        for avx512 in [false, true] {
            let mut o = options(true);
            o.cpu.avx512 = avx512;
            let (bytes, insns) = x64(&o, &f);
            assert!(insns.iter().any(|i| i.mnem == "vbroadcastsd" && i.ops.contains("ymm")), "avx512={avx512}: {}", text(&insns));
            assert!(!insns.iter().any(|i| i.mnem == "vmovddup"), "avx512={avx512}: {}", text(&insns));
            assert!(insns.iter().any(|i| i.mnem == "vzeroupper"), "avx512={avx512}: {}", text(&insns));
            #[cfg(all(target_arch = "x86_64", unix))]
            {
                let host = relax_backend::x64::detect_cpu(&relax_session::Options::default());
                if host.avx2 && (!avx512 || host.avx512) {
                    let code = relax_backend::exec::Code::new(&bytes).unwrap();
                    let run_fn: extern "C" fn(*const f64, *mut [f64; 4]) = unsafe { std::mem::transmute(code.ptr()) };
                    for val in [1.0f64, -32.16648738005589, 13150.5, -0.0] {
                        let mut out = [0.0f64; 4];
                        run_fn(&val, &mut out);
                        for lane in 0..4 {
                            assert_eq!(out[lane].to_bits(), val.to_bits(), "avx512={avx512} lane {lane}: {out:?}");
                        }
                    }
                }
            }
            let _ = bytes;
        }
    }
}

/// AArch64 runs a 256-bit body as its halves: its code computes what the evaluator computes for
/// them (integer lanes; a float lane's NaN is the CPU's own).
#[cfg(all(target_arch = "aarch64", unix))]
#[test]
fn arm64_code_computes_what_the_halves_evaluate() {
    use relax_backend::rir_eval::{eval, Arg, EvalInput, EvalOutcome};
    let o = relax_session::Options::default();
    let mut rng = 0x9e37_79b9_7f4a_7c15u64;
    for op in ops().into_iter().filter(|&op| float_lanes(op).is_none()) {
        let f = func(op);
        let mut halves = f.clone();
        relax_backend::legal::split_v256(&mut halves);
        let c = relax_backend::arm64::compile(&o, &f, &relax_backend::arm64::Env::standalone(true)).unwrap_or_else(|e| panic!("{op:?}: {e}"));
        let code = relax_backend::exec::Code::new(&c.code).unwrap();
        for _ in 0..16 {
            let (a, b) = inputs(&mut rng, op, 32);
            let args = (0..3).map(|buf| Arg::Buf { buf, off: 0 }).collect();
            let EvalOutcome::Return(_, mem) = eval(&halves, &EvalInput { args, bufs: vec![a.to_vec(), b.to_vec(), vec![0; 32]], ro: Vec::new() }) else {
                panic!("{op:?}: the evaluator did not return");
            };
            assert_eq!(run(&code, &a, &b).to_vec(), mem.bufs[2], "{op:?} {a:02x?} {b:02x?}");
        }
    }
    // 512-bit bodies: the back end splits them twice
    for op in ops512().into_iter().filter(|&op| float_lanes(op).is_none()) {
        let f = func_of(op, Cls::V512);
        let c = relax_backend::arm64::compile(&o, &f, &relax_backend::arm64::Env::standalone(true)).unwrap_or_else(|e| panic!("{op:?}: {e}"));
        let code = relax_backend::exec::Code::new(&c.code).unwrap();
        for _ in 0..8 {
            let (a, b) = inputs(&mut rng, op, 64);
            assert_eq!(run(&code, &a, &b), halves_evaluate(&f, &a, &b), "{op:?} {a:02x?} {b:02x?}");
        }
    }
}

/// The bytes a `func_of` body of 512-bit vectors writes at `d` for `a` and `b`, as its halves
/// (`legal::split_v512`, then `split_v256`) evaluate.
#[cfg(unix)]
fn halves_evaluate(f: &Func, a: &[u8], b: &[u8]) -> Vec<u8> {
    use relax_backend::rir_eval::{eval, Arg, EvalInput, EvalOutcome};
    let mut halves = f.clone();
    assert!(relax_backend::legal::split_v512(&mut halves) && relax_backend::legal::split_v256(&mut halves), "{}", f.name);
    let args = (0..3).map(|buf| Arg::Buf { buf, off: 0 }).collect();
    let EvalOutcome::Return(_, mem) = eval(&halves, &EvalInput { args, bufs: vec![a.to_vec(), b.to_vec(), vec![0; a.len()]], ro: Vec::new() }) else {
        panic!("{}: the evaluator did not return", f.name);
    };
    mem.bufs[2].clone()
}

/// Why: a 512-bit body is its 256-bit halves for a back end without zmm (`legal::split_v512`),
/// and those are 128-bit halves in turn: no wider value is left, and the body still verifies.
#[test]
fn v512_halves_verify() {
    for op in ops512() {
        let mut halves = func_of(op, Cls::V512);
        assert!(relax_backend::legal::split_v512(&mut halves), "{op:?}");
        assert!(!halves.vregs.contains(&Cls::V512) && halves.vregs.contains(&Cls::V256), "{op:?}");
        halves.verify().unwrap();
        assert!(relax_backend::legal::split_v256(&mut halves), "{op:?}");
        assert!(!halves.vregs.contains(&Cls::V256), "{op:?}");
        halves.verify().unwrap();
    }
}
