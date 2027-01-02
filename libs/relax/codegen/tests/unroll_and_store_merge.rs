//! Vector loop unrolling and constant store merging: each body runs through the RIR
//! evaluator before and after, on every short length, on overlapping buffers, for every vector
//! width. `FUZZ_N=<count>` runs more random bodies.
use relax_backend::rir::*;
use relax_backend::rir_eval::{eval, Arg, EvalInput, EvalOutcome};
use relax_codegen::loops;
use relax_session::Options;

const U64: IntTy = IntTy { bits: 64, signed: false };
const U8: IntTy = IntTy { bits: 8, signed: false };
const U32: IntTy = IntTy { bits: 32, signed: false };

fn fill(f: &mut Func, b: u32, insts: Vec<Inst>, term: Term) {
    let mut b = f.blocks.at_mut(b as usize);
    b.set_insts(insts, 1);
    b.term = term;
}

fn vregs<const N: usize>(f: &mut Func, cls: Cls) -> [VReg; N] {
    std::array::from_fn(|_| f.vreg(cls))
}

fn count(f: &Func, p: impl Fn(&Inst) -> bool) -> usize {
    f.blocks.iter().flat_map(|b| b.insts).filter(|i| p(i)).count()
}

fn cases() -> u64 {
    std::env::var("FUZZ_N").ok().and_then(|v| v.parse().ok()).unwrap_or(120)
}

fn rng(seed: u64) -> impl FnMut(u64) -> u64 {
    let mut s = seed.wrapping_mul(0x2545_f491_4f6c_dd1d) | 1;
    move |n| {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        (s >> 20) % n
    }
}

/// AArch64, and x86-64 with 128-, 256- and 512-bit vectors.
fn targets(off: &[&str]) -> Vec<Options> {
    ["aarch64-apple-darwin", "x86_64-unknown-linux-gnu", "x86_64-unknown-linux-gnu", "x86_64-unknown-linux-gnu"].iter().enumerate().map(|(k, t)| {
        let mut o = Options::default();
        o.target = (*t).into();
        o.cpu = Default::default();
        o.cpu.avx = k >= 2;
        o.cpu.avx2 = k >= 2;
        o.cpu.avx512 = k == 3;
        o.cpu.avx512bw = k == 3;
        o.opt.extend(off.iter().map(|t| t.to_string()));
        o
    }).collect()
}

fn bytes(n: usize, k: usize) -> Vec<u8> {
    (0..n).map(|x| (x * k + x / 7 + 3) as u8).collect()
}

/// `for i in 0..n { dst[i] = a[i] op b[i] op .. }` over bytes, u32, f32 or u64 lanes (rotated), with
/// constants, an invariant, shifts, and byte arithmetic in wider registers.
fn element_map(seed: u64) -> (Func, u32) {
    let mut below = rng(seed);
    let (mem, cls, size) = [(Mem::Int(1, false), Cls::I, 1u32), (Mem::Int(1, false), Cls::I, 1), (Mem::Int(4, false), Cls::I, 4), (Mem::F32, Cls::F32, 4), (Mem::Int(8, false), Cls::I, 8)][below(5) as usize];
    let mut f = Func::new(format!("map_{seed}"), 0);
    let [dst, a, b, n, key, i, enter, c] = vregs(&mut f, Cls::I);
    f.set_params([dst, a, b, n, key]);
    for _ in 0..3 { f.block(); }
    fill(&mut f, 0, vec![Inst::Iconst(i, 0), Inst::ICmp(Cond::Lt, false, enter, i, n)], Term::Branch(enter, 1, 2));
    let mut body = Vec::new();
    let at = |f: &mut Func, body: &mut Vec<Inst>, base: VReg| {
        let [o, p] = vregs(f, Cls::I);
        if size == 1 { body.push(Inst::IBin(IOp::Add, U64, p, base, i)); }
        else { body.extend([Inst::IBinI(IOp::Shl, U64, o, i, size.trailing_zeros().into()), Inst::IBin(IOp::Add, U64, p, base, o)]); }
        p
    };
    let mut vals = Vec::new();
    for (k, base) in [a, b, a].into_iter().enumerate().take(1 + below(3) as usize) {
        let p = at(&mut f, &mut body, base);
        let v = f.vreg(cls);
        body.push(Inst::Load(mem, v, p, if k == 2 { size as i32 } else { 0 }));
        vals.push(v);
    }
    for _ in 0..1 + below(9) {
        let (x, y) = (vals[below(vals.len() as u64) as usize], vals[below(vals.len() as u64) as usize]);
        let d = f.vreg(cls);
        let op = [IOp::Add, IOp::Sub, IOp::And, IOp::Or, IOp::Xor][below(5) as usize];
        // (a wider operation's result is a u8 again: what a shift or another one reads)
        let ty = match size { 1 => [U8, U8, U32, U64][below(4) as usize], 4 => U32, _ => U64 };
        let wide = size == 1 && ty.bits > 8;
        let t = if wide { f.vreg(cls) } else { d };
        let k = below(1 << 20) as i64;
        body.push(match below(5) {
            _ if cls == Cls::F32 => Inst::FBin([FOp::Add, FOp::Sub, FOp::Mul][below(3) as usize], false, d, x, y),
            0 => Inst::IBinI(op, ty, t, x, if size == 1 && ty.bits == 8 { k & 255 } else { k }),
            1 => Inst::IBinI([IOp::Shl, IOp::Shr][below(2) as usize], ty, t, x, 1 + below(7) as i64),
            2 if size == 1 => Inst::IBin(op, ty, t, x, key),
            _ => Inst::IBin(op, ty, t, x, y),
        });
        if wide { body.push(Inst::Conv(Conv::IntToInt(U8), d, t)); }
        else if size == 1 && below(6) == 0 {
            // through an i8, shifted in a wide register
            let [e, w, u] = vregs(&mut f, cls);
            body.extend([Inst::Conv(Conv::IntToInt(IntTy { bits: 8, signed: true }), e, d), Inst::IBinI(IOp::Shr, IntTy { bits: 32, signed: true }, w, e, 2), Inst::Conv(Conv::IntToInt(U8), u, w)]);
            vals.push(u);
        }
        vals.push(d);
    }
    let p = at(&mut f, &mut body, dst);
    body.extend([Inst::Store(mem, p, 0, *vals.last().unwrap()), Inst::IBinI(IOp::Add, U64, i, i, 1), Inst::ICmp(Cond::Lt, false, c, i, n)]);
    fill(&mut f, 1, body, Term::Branch(c, 1, 2));
    fill(&mut f, 2, vec![], Term::Ret0);
    f.verify().unwrap();
    (f, size)
}

/// The outcome with every NaN of an f32 map the same one: which operand's payload the result of two
/// NaNs carries is unspecified in Rust, and the evaluator's scalar and vector arithmetic (host
/// `x * y`, whose operands the compiler may swap) answer differently on x86-64.
fn one_nan(f: &Func, input: &EvalInput) -> EvalOutcome {
    let mut o = eval(f, input);
    let float = f.vregs.iter().any(|v| v.cls() == Cls::F32);
    if let EvalOutcome::Return(_, mem) = &mut o {
        for lane in mem.bufs.iter_mut().filter(|_| float).flat_map(|b| b.chunks_exact_mut(4)) {
            if f32::from_ne_bytes([lane[0], lane[1], lane[2], lane[3]]).is_nan() { lane.copy_from_slice(&f32::NAN.to_ne_bytes()); }
        }
    }
    o
}

/// Every length 0..=65 and lengths around the unrolled rounds, apart; then the destination in
/// front of and behind a source by less than, exactly and more than a group of vectors.
#[test]
fn unrolled_vector_maps_keep_every_byte() {
    let mut vectors = 0;
    for seed in 1..=cases() {
        let (f, size) = element_map(seed);
        let mut below = rng(seed ^ 0x55);
        let buf = |buf, off: u32| Arg::Buf { buf, off: off * size };
        let mut inputs = Vec::new();
        // the short lengths in turn, a few to a body
        for n in [seed % 66, (seed * 7 + 31) % 66, 127, 128 + below(5), 255 + below(3), 300 + below(90)] {
            inputs.push(EvalInput { args: vec![buf(0, 0), buf(1, 0), buf(2, 0), Arg::I(n), Arg::I(0xa7)], bufs: vec![bytes(3400, 5), bytes(3400, 7), bytes(3400, 11)], ro: Vec::new() });
        }
        for d in [1, 4, 16, 17, 32, 64, 128, 200, below(140) as u32] {
            for (x, y) in [(d, 0), (0, d)] {
                inputs.push(EvalInput { args: vec![buf(0, x), buf(0, y), buf(1, 0), Arg::I(200), Arg::I(0xa7)], bufs: vec![bytes(3400, 13), bytes(3400, 7)], ro: Vec::new() });
            }
        }
        let want: Vec<_> = inputs.iter().map(|i| one_nan(&f, i)).collect();
        for o in targets(&[]) {
            let mut g = f.clone();
            loops::vectorize_reductions(&o, &mut g);
            loops::unroll_loops(&o, &mut g);
            g.verify().unwrap();
            vectors += usize::from(count(&g, |i| matches!(i, Inst::VStore(..))) > 0);
            for (i, w) in inputs.iter().zip(&want) { assert_eq!(*w, one_nan(&g, i), "seed {seed}, {:?}\n{}\n{}", i.args, f.dump(), g.dump()); }
        }
    }
    assert!(vectors as u64 > cases(), "{vectors}");
}

/// `d[i] = ((a[i] >> 3 & 0x5f) + 1) ^ key` in bytes, and with a wide mask; `a[i] ^ 5 >> 3` in u64.
#[test]
fn constants_and_invariants_widen() {
    for (size, mem, ty, mask) in [(1u32, Mem::Int(1, false), U8, U8), (1, Mem::Int(1, false), U8, U32), (8, Mem::Int(8, false), U64, U64)] {
        let mut f = Func::new("masked".into(), 0);
        let [dst, a, n, key, i, enter, c, o, p, q, x, s, m, t, r] = vregs(&mut f, Cls::I);
        f.set_params([dst, a, n, key]);
        for _ in 0..3 { f.block(); }
        fill(&mut f, 0, vec![Inst::Iconst(i, 0), Inst::ICmp(Cond::Lt, false, enter, i, n)], Term::Branch(enter, 1, 2));
        let at = |p, base| if size == 1 { Inst::IBin(IOp::Add, U64, p, base, i) } else { Inst::IBin(IOp::Add, U64, p, base, o) };
        let mut body = if size == 1 { vec![] } else { vec![Inst::IBinI(IOp::Shl, U64, o, i, 3)] };
        body.extend([at(p, a), Inst::Load(mem, x, p, 0), Inst::IBinI(IOp::Shr, ty, s, x, 3), Inst::IBinI(IOp::And, mask, m, s, 0x5f),
            Inst::IBinI(IOp::Add, ty, t, m, 1), Inst::IBin(IOp::Xor, ty, r, t, key), at(q, dst), Inst::Store(mem, q, 0, r),
            Inst::IBinI(IOp::Add, U64, i, i, 1), Inst::ICmp(Cond::Lt, false, c, i, n)]);
        fill(&mut f, 1, body, Term::Branch(c, 1, 2));
        fill(&mut f, 2, vec![], Term::Ret0);
        f.verify().unwrap();
        for o in targets(&["-vecconst"]) { assert!(!loops::vectorize_reductions(&o, &mut f.clone())); }
        for o in targets(&[]) {
            let mut g = f.clone();
            assert!(loops::vectorize_reductions(&o, &mut g), "{} {size}", o.target);
            g.verify().unwrap();
            for n in (0..=65).chain([127, 200]) {
                let input = EvalInput { args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::Buf { buf: 1, off: 0 }, Arg::I(n), Arg::I(0xc3)], bufs: vec![bytes(1640, 5), bytes(1640, 29)], ro: Vec::new() };
                assert_eq!(eval(&f, &input), eval(&g, &input), "{n}\n{}", g.dump());
            }
        }
    }
}

/// AArch64 moves two vectors of bytes a round.
#[test]
fn byte_maps_pair_their_vectors() {
    let (f, _) = (1..).map(element_map).find(|(f, size)| *size == 1 && count(f, |i| matches!(i, Inst::Load(..))) == 2 && f.blocks.insts(1).len() < 12).unwrap();
    for (off, vectors) in [(&[][..], 2), (&["-vecunroll"][..], 1)] {
        for o in targets(off).iter().filter(|o| o.target.starts_with("aarch64-")) {
            let mut g = f.clone();
            assert!(loops::vectorize_reductions(o, &mut g));
            assert_eq!(g.blocks.iter().map(|b| b.insts.iter().filter(|i| matches!(i, Inst::VStore(..))).count()).max(), Some(vectors));
        }
    }
}

/// `(p, x)`: stores of constants and of x at `(offset, access, bits or x)`.
fn fields(stores: &[(i32, Mem, Option<u64>)]) -> Func {
    let mut f = Func::new("fields".into(), 0);
    let [p, x] = vregs(&mut f, Cls::I);
    f.set_params([p, x]);
    f.block();
    let mut insts = Vec::new();
    for &(off, m, k) in stores {
        let v = match (m, k) {
            (_, None) => x,
            (Mem::F32 | Mem::F64, Some(k)) => {
                let v = f.vreg(if m == Mem::F64 { Cls::F64 } else { Cls::F32 });
                insts.push(Inst::Fconst(v, k, m == Mem::F64));
                v
            }
            (_, Some(k)) => {
                let v = f.vreg(Cls::I);
                insts.push(Inst::Iconst(v, k as i64));
                v
            }
        };
        insts.push(Inst::Store(m, p, off, v));
    }
    fill(&mut f, 0, insts, Term::Ret0);
    f.verify().unwrap();
    f
}

fn stores(f: &Func) -> (usize, usize) {
    (count(f, |i| matches!(i, Inst::VStore(..))), count(f, |i| matches!(i, Inst::Store(..))))
}

#[test]
fn constant_fields_merge_where_it_saves_stores() {
    let (w, d) = (Mem::Int(4, false), Mem::Int(8, false));
    let one = Some(1f32.to_bits() as u64);
    let zeros: Vec<_> = (0..16).map(|k| (8 * k, d, Some(0))).collect();
    // (stores, on AArch64, on x86-64), each as (vector stores, scalar stores)
    for (what, list, arm, x64) in [
        ("zeroed limbs", zeros.clone(), (8, 0), (8, 0)),
        ("24 bytes of zero", zeros[..3].to_vec(), (0, 3), (1, 1)),
        ("uv of a vertex", vec![(0, w, None), (8, Mem::F32, one), (12, Mem::F32, Some(0)), (16, w, None)], (0, 4), (0, 3)),
        ("white", (0..4).map(|k| (4 * k, Mem::F32, one)).collect(), (0, 4), (1, 0)),
        ("a computed field between", vec![(0, d, Some(0)), (16, d, None), (8, d, Some(0))], (0, 3), (1, 1)),
        ("not adjacent", vec![(0, Mem::F32, one), (8, Mem::F32, one)], (0, 2), (0, 2)),
        ("written twice", vec![(0, d, Some(0)), (0, d, None), (8, d, Some(0))], (0, 3), (0, 3)),
        ("a vector behind a word", vec![(0, w, Some(0)), (4, d, Some(0)), (12, d, Some(0))], (0, 3), (1, 1)),
        ("no whole stores in 16 bytes", vec![(0, d, Some(0)), (8, w, Some(0)), (12, d, Some(0))], (0, 3), (0, 3)),
    ] {
        let f = fields(&list);
        for (k, o) in targets(&[]).iter().enumerate() {
            let mut g = f.clone();
            loops::merge_constant_fields(o, &mut g);
            g.verify().unwrap();
            assert_eq!(stores(&g), if k == 0 { arm } else { x64 }, "{what}\n{}", g.dump());
            let input = EvalInput { args: vec![Arg::Buf { buf: 0, off: 4 }, Arg::I(0x0123_4567_89ab_cdef)], bufs: vec![bytes(160, 3)], ro: Vec::new() };
            assert_eq!(eval(&f, &input), eval(&g, &input), "{what}");
        }
        for o in targets(&["-fstoremerge"]) { assert!(!loops::merge_constant_fields(&o, &mut f.clone())); }
    }
    // no vector registers in a kernel
    for t in ["aarch64-unknown-none", "x86_64-unknown-none"] {
        let o = Options { target: t.into(), ..Options::default() };
        assert!(!loops::merge_constant_fields(&o, &mut fields(&zeros)));
    }
}

/// Random stores and loads around two bases into one buffer, which may overlap.
#[test]
fn random_field_stores_keep_every_byte() {
    let mut merged = 0;
    for seed in 1..=20 * cases() {
        let mut below = rng(seed);
        let mut f = Func::new(format!("stores_{seed}"), 0);
        let [p, q, x, acc] = vregs(&mut f, Cls::I);
        f.set_params([p, q, x]);
        f.set_rets([Cls::I]);
        f.block();
        let mut insts = vec![Inst::Iconst(acc, 0)];
        let mut off = 0;
        for _ in 0..4 + below(24) {
            let m = [Mem::Int(1, false), Mem::Int(2, false), Mem::Int(4, false), Mem::Int(8, false), Mem::Int(8, false), Mem::F32, Mem::F32, Mem::F64][below(8) as usize];
            let size = relax_backend::passes::mem_size(m);
            if below(6) == 0 { off = below(9) as i32 * 8; }
            let base = if below(9) == 0 { q } else { p };
            match below(12) {
                0 => {
                    let y = f.vreg(Cls::I);
                    insts.extend([Inst::Load(Mem::Int(4, false), y, base, off), Inst::IBinI(IOp::Mul, U64, acc, acc, 31), Inst::IBin(IOp::Add, U64, acc, acc, y)]);
                }
                1 if below(3) == 0 => insts.push(Inst::IBinI(IOp::Add, U64, p, p, 8)),
                r => {
                    let k = if below(4) == 0 { below(1 << 40) } else { 0 };
                    let v = match m {
                        Mem::F32 => { let v = f.vreg(Cls::F32); insts.push(Inst::Fconst(v, k & 0x7f7f_ffff, false)); v }
                        Mem::F64 => { let v = f.vreg(Cls::F64); insts.push(Inst::Fconst(v, k, true)); v }
                        _ if r < 3 => x,
                        _ => { let v = f.vreg(Cls::I); insts.push(Inst::Iconst(v, k as i64)); v }
                    };
                    insts.push(Inst::Store(m, base, off, v));
                    off += size;
                }
            }
        }
        fill(&mut f, 0, insts, Term::Ret1(acc));
        f.verify().unwrap();
        let inputs: Vec<_> = [0u32, 8, 20, 200].map(|d| EvalInput {
            args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::Buf { buf: 0, off: d }, Arg::I(0x0123_4567_89ab_cdef)], bufs: vec![bytes(700, 3)], ro: Vec::new(),
        }).into();
        for o in targets(&[]) {
            let mut g = f.clone();
            merged += u64::from(loops::merge_constant_fields(&o, &mut g));
            loops::merge_stores(&o, &mut g);
            g.verify().unwrap();
            for i in &inputs { assert_eq!(eval(&f, i), eval(&g, i), "seed {seed}\n{}\n{}", f.dump(), g.dump()); }
        }
    }
    assert!(merged > 10 * cases(), "{merged}");
}
