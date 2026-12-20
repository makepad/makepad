//! What a compiled body needs of its CPU (`Compiled::emitted_isa`, which a global-pool record
//! carries as its ABI flags): the instruction-set extensions its own instructions use, noted
//! where each is emitted, however many more the CPU it was built for has. Scalar code needs none
//! on a CPU with every extension; a population count, a 256-bit op, an AVX-512 encoding each name
//! theirs. On x86-64 the code's own bytes are read back: every instruction beyond the baseline is
//! one the body records.
//!
//! Masked vector accesses (`Inst::VMaskLoad` / `VMaskStore`): AVX-512 opmask moves and masked
//! moves on x86-64, per-lane accesses (`legal::lower_vmask`) elsewhere; neither touches memory
//! a lane the mask leaves out would.
//!
//! 512-bit vectors (`Cls::V512`): zmm code with AVX-512 (byte and word lanes AVX512BW), their
//! halves (`legal::split_v512`) elsewhere; 64-byte spills with unaligned moves.
use relax_backend::rir::*;
use relax_session::options::CpuFeatures;

/// Every x86-64 extension Relax's back end knows.
fn every_x64() -> CpuFeatures {
    CpuFeatures { avx: true, avx2: true, fma: true, avx512: true, avx512bw: true, avx512dq: true, bmi1: true, bmi2: true,
        popcnt: true, lzcnt: true, movbe: true, ..Default::default() }
}

/// `fn(p)`: reads the u64 (or f64) at p[0] and p[1], stores `body`'s result at p[2]; `body`
/// gives its instructions and result from the two loaded values (integer, or float with `float`).
fn func(name: &str, float: bool, body: impl FnOnce(&mut Func, VReg, VReg) -> (Vec<Inst>, VReg)) -> Func {
    let mut f = Func::new(name.into(), 0);
    let p = f.vreg(Cls::I);
    f.params = vec![p];
    f.block();
    let (cls, mem) = if float { (Cls::F64, Mem::F64) } else { (Cls::I, Mem::Int(8, false)) };
    let [a, b] = [f.vreg(cls), f.vreg(cls)];
    let (ops, r) = body(&mut f, a, b);
    let mut insts = vec![Inst::Load(mem, a, p, 0), Inst::Load(mem, b, p, 8)];
    insts.extend(ops);
    insts.push(Inst::Store(if f.vregs[r.0 as usize] == Cls::I { Mem::Int(8, false) } else { Mem::F64 }, p, 16, r));
    f.blocks[0].pos = vec![1; insts.len()];
    f.blocks[0].insts = insts;
    f.blocks[0].term = Term::Ret(vec![]);
    f.verify().unwrap();
    f
}

/// The functions, each with what it needs at least of `every_x64`'s extensions.
fn corpus() -> Vec<(Func, CpuFeatures)> {
    let none = CpuFeatures::default();
    let int = |name: &str, op: Box<dyn Fn(VReg, VReg, VReg) -> Vec<Inst>>| func(name, false, |f, a, b| {
        let d = f.vreg(Cls::I);
        (op(d, a, b), d)
    });
    let mut v = vec![
        (int("scalar", Box::new(|d, a, b| vec![Inst::IBin(IOp::Xor, U64, d, a, b)])), none),
        (int("shift", Box::new(|d, a, _| vec![Inst::IBinI(IOp::Shl, U64, d, a, 3)])), none),
        (int("popcnt", Box::new(|d, a, _| vec![Inst::IBit(BitOp::Popcnt, d, a)])), CpuFeatures { popcnt: true, ..none }),
        (int("clz", Box::new(|d, a, _| vec![Inst::IBit(BitOp::Clz, d, a)])), CpuFeatures { lzcnt: true, ..none }),
        (int("ctz", Box::new(|d, a, _| vec![Inst::IBit(BitOp::Ctz, d, a)])), CpuFeatures { bmi1: true, ..none }),
        (int("variable_shift", Box::new(|d, a, b| vec![Inst::IBin(IOp::Shr, U64, d, a, b)])), none),
        (int("bzhi", Box::new(|d, a, b| vec![Inst::IBin(IOp::Bzhi, U64, d, a, b)])), none),
    ];
    v.push((func("fma", true, |f, a, b| {
        let d = f.vreg(Cls::F64);
        (vec![Inst::FMulAdd(false, false, true, d, a, b, a)], d)
    }), CpuFeatures { fma: true, ..none }));
    v.push((func("u64_to_f64", false, |f, a, _| {
        let d = f.vreg(Cls::F64);
        (vec![Inst::Conv(Conv::IntToF(U64, true), d, a)], d)
    }), none));
    v.push((func("float", true, |f, a, b| {
        let [s, d] = [f.vreg(Cls::F64), f.vreg(Cls::F64)];
        (vec![Inst::FBin(FOp::Mul, true, s, a, b), Inst::FBin(FOp::Add, true, d, s, a)], d)
    }), none));
    // a 256-bit add (AVX2)
    v.push((added("v256", Cls::V256, VX::Add(VW::S)), CpuFeatures { avx: true, avx2: true, ..none }));
    // masked accesses: AVX-512F; byte lanes AVX512BW (32 of them a 32-bit opmask)
    v.push((masked("vmask_s", Cls::V256, VW::S), CpuFeatures { avx: true, avx2: true, avx512: true, ..none }));
    v.push((masked("vmask_d", Cls::V128, VW::D), CpuFeatures { avx512: true, ..none }));
    v.push((masked("vmask_b", Cls::V128, VW::B), CpuFeatures { avx512: true, avx512bw: true, ..none }));
    v.push((masked("vmask_b32", Cls::V256, VW::B), CpuFeatures { avx: true, avx2: true, avx512: true, avx512bw: true, ..none }));
    // 512-bit adds and masked accesses (zmm: AVX-512F; byte lanes AVX512BW, 64 of them a 64-bit
    // opmask; the upper state cleared with vzeroupper: AVX)
    v.push((added("v512", Cls::V512, VX::Add(VW::S)), CpuFeatures { avx: true, avx512: true, ..none }));
    v.push((added("v512_b", Cls::V512, VX::Add(VW::B)), CpuFeatures { avx: true, avx512: true, avx512bw: true, ..none }));
    v.push((masked("vmask_s512", Cls::V512, VW::S), CpuFeatures { avx: true, avx512: true, ..none }));
    v.push((masked("vmask_b512", Cls::V512, VW::B), CpuFeatures { avx: true, avx512: true, avx512bw: true, ..none }));
    v
}

/// `fn(p)`: the `cls` vector at p[0], `op` of it and itself, stored right after it.
fn added(name: &str, cls: Cls, op: VX) -> Func {
    let mut f = Func::new(name.into(), 0);
    let p = f.vreg(Cls::I);
    f.params = vec![p];
    f.block();
    let [x, y] = [f.vreg(cls), f.vreg(cls)];
    let bytes = relax_backend::passes::vec_bytes(&f.vregs, x) as i32;
    f.blocks[0].insts = vec![Inst::VLoad(x, p, 0), Inst::VX(op, y, x, x), Inst::VStore(p, bytes, y)];
    f.blocks[0].pos = vec![1; 3];
    f.blocks[0].term = Term::Ret(vec![]);
    f.verify().unwrap();
    f
}

/// `fn(p)`: with `m` the u64 at p[0], the `w` lanes of a `cls` vector at p[32] that `m` selects,
/// each added to itself, stored where `m` selects at p[64] (p[96] for a 512-bit vector).
fn masked(name: &str, cls: Cls, w: VW) -> Func {
    let mut f = Func::new(name.into(), 0);
    let p = f.vreg(Cls::I);
    f.params = vec![p];
    f.block();
    let m = f.vreg(Cls::I);
    let [x, y] = [f.vreg(cls), f.vreg(cls)];
    let out = if cls == Cls::V512 { 96 } else { 64 };
    f.blocks[0].insts = vec![Inst::Load(Mem::Int(8, false), m, p, 0), Inst::VMaskLoad(x, p, 32, w, m), Inst::VX(VX::Add(w), y, x, x),
        Inst::VMaskStore(p, out, y, w, m)];
    f.blocks[0].pos = vec![1; 4];
    f.blocks[0].term = Term::Ret(vec![]);
    f.verify().unwrap();
    f
}

#[cfg(any(not(target_arch = "aarch64"), feature = "cross-backends"))]
fn x64_isa(options: &relax_session::Options, f: &Func) -> CpuFeatures {
    let c = relax_backend::x64::compile(options, f, &relax_backend::x64::Env::standalone(true)).unwrap();
    c.emitted_isa().unwrap()
}

/// Whether `isa` holds every extension `need` holds.
#[cfg(target_arch = "x86_64")]
fn covers(isa: &CpuFeatures, need: &CpuFeatures) -> bool {
    let x = |c: &CpuFeatures| [c.avx, c.avx2, c.fma, c.avx512, c.avx512bw, c.avx512dq, c.bmi1, c.bmi2, c.popcnt, c.lzcnt, c.movbe,
        c.arm_lse == Some(true), c.arm_dotprod == Some(true)];
    x(isa).iter().zip(x(need)).all(|(h, n)| *h || !n)
}

/// Why: a pool record links on a receiver whose CPU has the extensions it names, so scalar code
/// built on a machine with every extension must name none (it then runs on any x86-64), and code
/// that uses one must name it; nothing the CPU it was built for lacks is ever named.
#[cfg(target_arch = "x86_64")]
#[test]
fn x64_bodies_record_the_extensions_they_use() {
    let mut options = relax_session::Options::default();
    options.cpu = every_x64();
    for (f, need) in corpus() {
        let c = relax_backend::x64::compile(&options, &f, &relax_backend::x64::Env::standalone(true)).unwrap();
        let isa = c.emitted_isa().unwrap_or_else(|| panic!("{}: the x64 back end records its extensions", f.name));
        assert!(covers(&isa, &need), "{}: {isa:?} lacks {need:?}", f.name);
        assert!(relax_backend::x64::isa_excess(&options.cpu, &isa).is_empty(), "{}: {isa:?}", f.name);
        if need == CpuFeatures::default() && matches!(&*f.name, "scalar" | "shift") {
            assert_eq!(isa, CpuFeatures::default(), "{}", f.name);
        }
        for (at, need) in needs(&c.code[..c.text_len as usize]) {
            assert!(covers(&isa, &need), "{}: the instruction at {at:#x} needs {need:?}, the body records {isa:?}", f.name);
        }
    }
    // the same code for a CPU with none: nothing beyond the baseline (the 256-bit add as halves).
    // (A fused multiply-add is one instruction on any CPU: its producers check that it fuses.)
    options.cpu = CpuFeatures::default();
    for (f, _) in corpus().into_iter().filter(|(f, _)| &*f.name != "fma") {
        let c = relax_backend::x64::compile(&options, &f, &relax_backend::x64::Env::standalone(true)).unwrap();
        assert_eq!(c.emitted_isa(), Some(CpuFeatures::default()), "{}", f.name);
        assert!(needs(&c.code[..c.text_len as usize]).is_empty(), "{}", f.name);
    }
}

/// Why: inline assembly is the program's own code, which the back end does not read; what a body
/// holding it needs is unknown (its record keeps its producer's flags).
#[test]
fn a_body_with_inline_assembly_needs_what_is_unknown() {
    let isa = isa_features(&CpuFeatures::default());
    assert_eq!(emitted_isa(isa), Some(CpuFeatures::default()));
    assert_eq!(emitted_isa(isa | IrFeature::InlineAsm.bit()), None);
    assert_eq!(emitted_isa(IrFeature::CoreAbi.bit() | IrFeature::IntArith.bit()), None, "a back end that records none");
    let all = CpuFeatures { arm_lse: Some(true), arm_dotprod: Some(true), ..every_x64() };
    assert_eq!(emitted_isa(isa_features(&all)), Some(all), "each extension its own bit");
}

/// Why: a pool record of a body with byte-lane masked accesses names AVX512BW, so a receiver with
/// AVX-512F alone, or AVX2, refuses it; 32-bit lanes need AVX-512F, which an AVX2 receiver lacks.
/// Built for a CPU without AVX512BW the byte lanes are per-lane accesses that name neither.
#[cfg(any(not(target_arch = "aarch64"), feature = "cross-backends"))]
#[test]
fn byte_lane_masks_need_avx512bw() {
    let mut options = relax_session::Options::default();
    options.cpu = every_x64();
    let avx512f = CpuFeatures { avx: true, avx2: true, fma: true, avx512: true, ..Default::default() };
    let avx2 = CpuFeatures { avx512: false, ..avx512f };
    let bytes = x64_isa(&options, &masked("vmask_b", Cls::V128, VW::B));
    assert!(bytes.avx512 && bytes.avx512bw, "{bytes:?}");
    assert_eq!(relax_backend::x64::isa_excess(&avx512f, &bytes), ["avx512bw"]);
    assert!(relax_backend::x64::isa_excess(&avx2, &bytes).contains(&"avx512bw"));
    let words = x64_isa(&options, &masked("vmask_s", Cls::V256, VW::S));
    assert!(words.avx512 && !words.avx512bw, "{words:?}");
    assert!(relax_backend::x64::isa_excess(&avx512f, &words).is_empty());
    assert_eq!(relax_backend::x64::isa_excess(&avx2, &words), ["avx512"]);
    options.cpu = avx512f;
    let lowered = x64_isa(&options, &masked("vmask_b", Cls::V128, VW::B));
    assert!(!lowered.avx512bw, "{lowered:?}");
    options.cpu = avx2;
    let lowered = x64_isa(&options, &masked("vmask_s", Cls::V256, VW::S));
    assert!(relax_backend::x64::isa_excess(&avx2, &lowered).is_empty(), "{lowered:?}");
}

/// Why: a pool record of a 512-bit body of byte lanes names AVX512BW next to AVX-512F, so a
/// receiver with AVX-512F alone, or AVX2, refuses it; 32-bit lanes need AVX-512F, which an AVX2
/// receiver lacks. Built for a CPU without AVX512BW the byte body is 256-bit halves naming
/// neither; for one with AVX2 alone, the body names nothing beyond it.
#[cfg(any(not(target_arch = "aarch64"), feature = "cross-backends"))]
#[test]
fn v512_byte_lanes_need_avx512bw() {
    let mut options = relax_session::Options::default();
    options.cpu = every_x64();
    let avx512f = CpuFeatures { avx: true, avx2: true, fma: true, avx512: true, ..Default::default() };
    let avx2 = CpuFeatures { avx512: false, ..avx512f };
    let bytes = x64_isa(&options, &added("v512_b", Cls::V512, VX::Add(VW::B)));
    assert!(bytes.avx512 && bytes.avx512bw, "{bytes:?}");
    assert_eq!(relax_backend::x64::isa_excess(&avx512f, &bytes), ["avx512bw"]);
    let excess = relax_backend::x64::isa_excess(&avx2, &bytes);
    assert!(excess.contains(&"avx512") && excess.contains(&"avx512bw"), "{excess:?}");
    let words = x64_isa(&options, &added("v512_s", Cls::V512, VX::Add(VW::S)));
    assert!(words.avx512 && !words.avx512bw, "{words:?}");
    assert!(relax_backend::x64::isa_excess(&avx512f, &words).is_empty());
    assert_eq!(relax_backend::x64::isa_excess(&avx2, &words), ["avx512"]);
    options.cpu = avx512f;
    let halves = x64_isa(&options, &added("v512_b", Cls::V512, VX::Add(VW::B)));
    assert!(!halves.avx512bw, "{halves:?}");
    options.cpu = avx2;
    for f in [added("v512_b", Cls::V512, VX::Add(VW::B)), added("v512_s", Cls::V512, VX::Add(VW::S))] {
        let halves = x64_isa(&options, &f);
        assert!(relax_backend::x64::isa_excess(&avx2, &halves).is_empty(), "{}: {halves:?}", f.name);
    }
}

/// Why: more 512-bit values live across an add and a call than there are vector registers: they
/// spill whole to 64-byte slots with unaligned moves (the frame keeps 16-byte alignment only, so
/// an aligned 64-byte move could fault) and all come back; the upper state is cleared before the
/// call and the return. Natively on a CPU with AVX-512, every lane checked.
#[cfg(not(target_arch = "aarch64"))]
#[test]
fn v512_values_spill_whole_across_a_call() {
    const N: usize = 40;
    let mut f = Func::new("v512_spills".into(), 0);
    let [src, dst, fp, k, r] = std::array::from_fn(|_| f.vreg(Cls::I));
    f.params = vec![src, dst, fp];
    f.block();
    let xs: Vec<VReg> = (0..N).map(|_| f.vreg(Cls::V512)).collect();
    let ys: Vec<VReg> = (0..N).map(|_| f.vreg(Cls::V512)).collect();
    let mut insts: Vec<Inst> = xs.iter().enumerate().map(|(j, &x)| Inst::VLoad(x, src, 64 * j as i32)).collect();
    insts.extend((0..N).map(|j| Inst::VX(VX::FAdd(VW::S, NanBits::Host), ys[j], xs[j], xs[(j + 1) % N])));
    insts.push(Inst::Iconst(k, 7));
    insts.push(Inst::Call(Callee::Indirect(fp), vec![k], vec![r]));
    insts.extend(ys.iter().enumerate().map(|(j, &y)| Inst::VStore(dst, 64 * j as i32, y)));
    insts.push(Inst::Store(Mem::Int(8, false), dst, 64 * N as i32, r));
    f.blocks[0].pos = vec![1; insts.len()];
    f.blocks[0].insts = insts;
    f.blocks[0].term = Term::Ret(vec![]);
    f.verify().unwrap();
    let mut options = relax_session::Options::default();
    options.cpu = every_x64();
    let c = relax_backend::x64::compile(&options, &f, &relax_backend::x64::Env::standalone(true)).unwrap();
    let code = relax_backend::asm::dis_x64::decode(&c.code[..c.text_len as usize], 0);
    let text: Vec<String> = code.iter().map(|i| i.text()).collect();
    let zmm_memory = |i: &relax_backend::asm::dis::Insn| i.ops.contains("zmmword ptr [rbp");
    assert!(code.iter().any(|i| i.mnem == "vmovups" && zmm_memory(i)), "64-byte spills: {text:#?}");
    assert!(code.iter().filter(|i| zmm_memory(i)).all(|i| i.mnem == "vmovups"), "unaligned 64-byte spills only: {text:#?}");
    for at in code.iter().enumerate().filter(|(_, i)| matches!(&*i.mnem, "call" | "ret")).map(|(at, _)| at) {
        assert!(code[..at].iter().rev().take_while(|i| !i.ops.contains("zmm")).any(|i| i.mnem == "vzeroupper"), "{at}: {text:#?}");
    }
    #[cfg(all(target_arch = "x86_64", any(target_os = "linux", target_os = "macos")))]
    {
        if relax_backend::x64::detect_cpu(&relax_session::Options::default()).avx512 {
            // float work in the callee: the caller's vector registers do not survive it
            extern "C" fn clobber(k: u64) -> u64 {
                let mut acc = [0f64; 16];
                for (i, a) in acc.iter_mut().enumerate() {
                    *a = (k + i as u64) as f64 * 1.5;
                }
                std::hint::black_box(&mut acc);
                acc.iter().sum::<f64>() as u64
            }
            let lanes = |j: usize| -> Vec<f32> { (0..16).map(|l| (j * 16 + l) as f32 * 0.5 - 100.0).collect() };
            let src: Vec<u8> = (0..N).flat_map(|j| lanes(j).into_iter().flat_map(f32::to_le_bytes)).collect();
            let mut dst = vec![0u8; 64 * N + 8];
            let code = relax_backend::exec::Code::new(&c.code[..c.text_len as usize]).unwrap();
            // SAFETY: the body is fn(src, dst, fp) in the C ABI: it reads 64 * N bytes at src, writes
            // 64 * N + 8 at dst, and calls fp(7)
            unsafe {
                let entry: extern "C" fn(*const u8, *mut u8, extern "C" fn(u64) -> u64) = std::mem::transmute(code.ptr());
                entry(src.as_ptr(), dst.as_mut_ptr(), clobber);
            }
            for j in 0..N {
                let want: Vec<u8> = lanes(j).iter().zip(lanes((j + 1) % N)).flat_map(|(a, b)| (a + b).to_le_bytes()).collect();
                assert_eq!(dst[64 * j..64 * (j + 1)], want[..], "vector {j}");
            }
            assert_eq!(u64::from_le_bytes(dst[64 * N..].try_into().unwrap()), clobber(7));
        }
    }
}

/// Why: an opmask is loaded once a block however many accesses it selects for (k1 survives the
/// vector work between them, not a new block), a masked load zeroes the lanes it skips, a masked
/// store writes only the selected ones (never zeroing), and more than 16 byte lanes take a 32-bit
/// kmovd; 256-bit registers are cleared for the caller.
#[cfg(not(target_arch = "aarch64"))]
#[test]
fn masked_accesses_move_their_mask_once_a_block() {
    let mut f = Func::new("vmask_blocks".into(), 0);
    let p = f.vreg(Cls::I);
    f.params = vec![p];
    let m = f.vreg(Cls::I);
    let [x, y, b, c] = [f.vreg(Cls::V256), f.vreg(Cls::V256), f.vreg(Cls::V256), f.vreg(Cls::V256)];
    let z = f.vreg(Cls::V128);
    for _ in 0..3 {
        f.block();
    }
    f.blocks[0].insts = vec![
        Inst::Load(Mem::Int(8, false), m, p, 0),
        Inst::VMaskLoad(x, p, 32, VW::S, m),
        Inst::VX(VX::Add(VW::S), y, x, x),
        Inst::VMaskStore(p, 64, y, VW::S, m),
        Inst::VMaskLoad(z, p, 96, VW::D, m),
        Inst::VMaskStore(p, 112, z, VW::D, m),
    ];
    f.blocks[0].term = Term::Branch(m, 1, 2);
    f.blocks[1].insts = vec![Inst::VMaskLoad(b, p, 128, VW::B, m), Inst::VX(VX::Add(VW::B), c, b, b), Inst::VMaskStore(p, 160, c, VW::B, m)];
    f.blocks[1].term = Term::Jump(2);
    f.blocks[2].term = Term::Ret(vec![]);
    for b in &mut f.blocks {
        b.pos = vec![1; b.insts.len()];
    }
    f.verify().unwrap();
    let mut options = relax_session::Options::default();
    options.cpu = every_x64();
    let c = relax_backend::x64::compile(&options, &f, &relax_backend::x64::Env::standalone(true)).unwrap();
    let code = relax_backend::asm::dis_x64::decode(&c.code[..c.text_len as usize], 0);
    let text: Vec<String> = code.iter().map(|i| i.text()).collect();
    let kmovs: Vec<&String> = text.iter().filter(|t| t.starts_with("kmov")).collect();
    assert_eq!(kmovs.len(), 2, "{text:#?}");
    assert!(kmovs[0].starts_with("kmovw k1, ") && kmovs[1].starts_with("kmovd k1, "), "{text:#?}");
    let has = |mnem: &str, ops: &dyn Fn(&str) -> bool| code.iter().any(|i| i.mnem == mnem && ops(&i.ops));
    // `ymm1 {k1}{z}, ymmword ptr [..]`, `ymmword ptr [..] {k1}, ymm1`
    let load = |reg: &'static str| move |o: &str| o.starts_with(reg) && o.contains(" {k1}{z}, ") && o.contains("word ptr [");
    let store = |reg: &'static str| move |o: &str| o.contains("word ptr [") && o.split(" {k1}, ").nth(1).is_some_and(|r| r.starts_with(reg));
    assert!(has("vmovdqu32", &load("ymm")) && has("vmovdqu32", &store("ymm")), "{text:#?}");
    assert!(has("vmovdqu64", &load("xmm")) && has("vmovdqu64", &store("xmm")), "{text:#?}");
    assert!(has("vmovdqu8", &load("ymm")) && has("vmovdqu8", &store("ymm")), "{text:#?}");
    let to_memory = |o: &str| o.split(", ").next().is_some_and(|d| d.contains("ptr ["));
    assert!(!code.iter().any(|i| i.mnem.starts_with("vmovdqu") && to_memory(&i.ops) && i.ops.contains("{z}")), "a masked store never zeroes: {text:#?}");
    assert!(code.iter().any(|i| i.mnem == "vzeroupper"), "{text:#?}");
}

/// Why: `legal::lower_vmask`'s per-lane accesses (the back ends without AVX-512, the
/// interpreter) are the evaluator's masked accesses: the same selected lanes loaded, the others
/// zero, only the selected lanes stored, nothing read or written past a buffer a prefix mask
/// stops at; 256-bit accesses as two 128-bit ones (`legal::split_v256`) alike.
#[test]
fn lowered_masks_match_the_evaluator() {
    use relax_backend::rir_eval::{eval, Arg, EvalInput, EvalOutcome};
    let none = |_: VW| false;
    // the low `k` bits set
    let prefix = |k: usize| if k == 64 { u64::MAX } else { (1u64 << k) - 1 };
    for cls in [Cls::V128, Cls::V256, Cls::V512] {
        for w in [VW::B, VW::H, VW::S, VW::D] {
            let bytes = cls.spill_bytes() as usize;
            let size = (w.bits() / 8) as usize;
            let lanes = bytes / size;
            // fn(dst, src, out, m): the selected lanes of src to dst, the loaded vector to out
            let mut f = Func::new("vmask".into(), 0);
            let [dst, src, out, m] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.params = vec![dst, src, out, m];
            f.block();
            let x = f.vreg(cls);
            f.blocks[0].insts = vec![Inst::VMaskLoad(x, src, 0, w, m), Inst::VMaskStore(dst, 0, x, w, m), Inst::VStore(out, 0, x)];
            f.blocks[0].pos = vec![1; 3];
            f.blocks[0].term = Term::Ret(vec![]);
            f.verify().unwrap();
            let mut g = f.clone();
            // (a 512-bit access as its 256-bit halves first: the high half's mask the next lanes')
            assert_eq!(relax_backend::legal::split_v512(&mut g), cls == Cls::V512);
            assert!(relax_backend::legal::lowers_vmask(&g, &none));
            relax_backend::legal::lower_vmask(&mut g, &none).unwrap();
            g.verify().unwrap();
            assert!(!g.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, Inst::VMaskLoad(..) | Inst::VMaskStore(..))), "{}", g.dump());
            let input = |mask: u64, len: usize| EvalInput {
                args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::Buf { buf: 1, off: 0 }, Arg::Buf { buf: 2, off: 0 }, Arg::I(mask)],
                bufs: vec![vec![0xa5; len], (0..len).map(|k| (k * 29 + 7) as u8).collect(), vec![0x5a; bytes]],
                ro: Vec::new(),
            };
            let all = prefix(lanes);
            for mask in [0, 1, all, all >> 1, 1 << (lanes - 1), 0x5555_5555 & all, 0x8000_0001 & all, 0xdead_beef_f00d_cafe] {
                let want = eval(&f, &input(mask, bytes));
                assert!(matches!(want, EvalOutcome::Return(..)), "{cls:?} {w:?} {mask:#x}: {want:?}");
                assert_eq!(eval(&g, &input(mask, bytes)), want, "{cls:?} {w:?} {mask:#x}\n{}", g.dump());
            }
            for k in 0..=lanes {
                let len = k * size;
                let want = eval(&f, &input(prefix(k), len));
                let EvalOutcome::Return(_, ref mem) = want else { panic!("{cls:?} {w:?} {k}: {want:?}") };
                let src: Vec<u8> = (0..len).map(|k| (k * 29 + 7) as u8).collect();
                assert_eq!(mem.bufs[0], src);
                assert_eq!(mem.bufs[2], [&src[..], &vec![0u8; bytes - len][..]].concat());
                assert_eq!(eval(&g, &input(prefix(k), len)), want, "{cls:?} {w:?} {k}");
            }
        }
    }
}

/// `fn(dst, src, n)`: `dst[k] = src[k] + src[k]` for k < n, a `cls` vector of `w` lanes at a time
/// and the elements left (fewer than a vector's, maybe none) under a mask: a tail-free loop.
#[cfg(all(any(target_os = "linux", target_os = "macos"), any(target_arch = "x86_64", target_arch = "aarch64")))]
fn doubled(cls: Cls, w: VW, float: bool) -> Func {
    let bytes = i64::from(cls.spill_bytes());
    let lanes = bytes / i64::from(w.bits() / 8);
    let mut f = Func::new("doubled".into(), 0);
    let [dst, src, n] = std::array::from_fn(|_| f.vreg(Cls::I));
    f.params = vec![dst, src, n];
    let [more, all, m] = std::array::from_fn(|_| f.vreg(Cls::I));
    let [x, y, u, v] = std::array::from_fn(|_| f.vreg(cls));
    for _ in 0..4 {
        f.block();
    }
    let add = if float { VX::FAdd(w, NanBits::Host) } else { VX::Add(w) };
    f.blocks[0].term = Term::Jump(1);
    f.blocks[1].insts = vec![Inst::ICmpI(Cond::Ge, false, more, n, lanes)];
    f.blocks[1].term = Term::Branch(more, 2, 3);
    f.blocks[2].insts = vec![Inst::VLoad(x, src, 0), Inst::VX(add, y, x, x), Inst::VStore(dst, 0, y), Inst::IBinI(IOp::Add, U64, src, src, bytes),
        Inst::IBinI(IOp::Add, U64, dst, dst, bytes), Inst::IBinI(IOp::Sub, U64, n, n, lanes)];
    f.blocks[2].term = Term::Jump(1);
    f.blocks[3].insts = vec![Inst::Iconst(all, -1), Inst::IBin(IOp::Bzhi, U64, m, all, n), Inst::VMaskLoad(u, src, 0, w, m), Inst::VX(add, v, u, u),
        Inst::VMaskStore(dst, 0, v, w, m)];
    f.blocks[3].term = Term::Ret(vec![]);
    for b in &mut f.blocks {
        b.pos = vec![1; b.insts.len()];
    }
    f.verify().unwrap();
    f
}

#[cfg(all(any(target_os = "linux", target_os = "macos"), any(target_arch = "x86_64", target_arch = "aarch64")))]
mod fenced {
    use super::*;
    use relax_backend::exec::Code;
    use std::ffi::c_void;

    extern "C" {
        fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut c_void;
        fn mprotect(addr: *mut c_void, len: usize, prot: i32) -> i32;
        fn munmap(addr: *mut c_void, len: usize) -> i32;
    }

    /// 64 KiB: whole pages on every host
    const SPAN: usize = 1 << 16;
    #[cfg(target_os = "linux")]
    const PRIVATE_ANON: i32 = 0x22;
    #[cfg(target_os = "macos")]
    const PRIVATE_ANON: i32 = 0x1002;

    /// Two read-write spans, each followed by an inaccessible one.
    struct Fenced(*mut u8);

    impl Fenced {
        fn new() -> Fenced {
            const READ_WRITE: i32 = 3;
            const NONE: i32 = 0;
            // SAFETY: a fresh private mapping the OS places; both fences are whole pages inside it.
            unsafe {
                let p = mmap(std::ptr::null_mut(), 4 * SPAN, READ_WRITE, PRIVATE_ANON, -1, 0);
                assert_ne!(p as isize, -1);
                let p: *mut u8 = p.cast();
                assert_eq!(mprotect(p.add(SPAN).cast(), SPAN, NONE), 0);
                assert_eq!(mprotect(p.add(3 * SPAN).cast(), SPAN, NONE), 0);
                Fenced(p)
            }
        }

        /// The last `len` bytes of read-write span `k`, right before its fence.
        fn before_fence(&self, k: usize, len: usize) -> *mut u8 {
            assert!(k < 2 && len <= SPAN);
            // SAFETY: inside read-write span k
            unsafe { self.0.add(2 * k * SPAN + SPAN - len) }
        }
    }

    impl Drop for Fenced {
        fn drop(&mut self) {
            // SAFETY: the single owner of the whole mapping.
            unsafe { munmap(self.0.cast(), 4 * SPAN); }
        }
    }

    /// The host code of `f`, and whether its masked accesses are AVX-512 masked moves.
    #[cfg(target_arch = "x86_64")]
    fn host(f: &Func, w: VW) -> (Code, bool) {
        let mut o = relax_session::Options::default();
        o.cpu = relax_backend::x64::detect_cpu(&o);
        let c = relax_backend::x64::compile(&o, f, &relax_backend::x64::Env::standalone(true)).unwrap();
        let text = &c.code[..c.text_len as usize];
        let kmov = relax_backend::asm::dis_x64::decode(text, 0).iter().any(|i| i.mnem.starts_with("kmov"));
        assert_eq!(kmov, relax_backend::legal::vmask_native(&o, w), "{:?}", o.cpu);
        (Code::new(text).unwrap(), kmov)
    }

    #[cfg(target_arch = "aarch64")]
    fn host(f: &Func, _: VW) -> (Code, bool) {
        let c = relax_backend::arm64::compile(&relax_session::Options::default(), f, &relax_backend::arm64::Env::standalone(true)).unwrap();
        (Code::new(&c.code[..c.text_len as usize]).unwrap(), false)
    }

    /// Why: lanes a mask leaves out are never read or written, so a tail that ends at an
    /// inaccessible page runs, natively with AVX-512 and as `legal::lower_vmask`'s per-lane
    /// accesses elsewhere: f32 runs of 1..=15 elements in 256-bit vectors (a whole vector and then
    /// an empty mask at the fence among them), byte runs of 1..=31, f64 runs of 1..=7; in 512-bit
    /// vectors f32 runs of 1..=31, byte runs of 1..=127 (64-bit opmasks), f64 runs of 1..=15.
    #[test]
    fn masked_tails_never_touch_the_page_past_the_end() {
        type Entry = extern "C" fn(*mut u8, *const u8, u64);
        let mem = Fenced::new();
        for (cls, w, float, most) in [(Cls::V256, VW::S, true, 15usize), (Cls::V256, VW::B, false, 31), (Cls::V128, VW::D, true, 7),
            (Cls::V512, VW::S, true, 31), (Cls::V512, VW::B, false, 127), (Cls::V512, VW::D, true, 15)] {
            let (code, native) = host(&doubled(cls, w, float), w);
            // SAFETY: the body is fn(dst, src, n) with no result, in the C calling convention.
            let run: Entry = unsafe { std::mem::transmute(code.ptr()) };
            let size = (w.bits() / 8) as usize;
            let twice = |x: &[u8]| -> Vec<u8> {
                match (float, size) {
                    (true, 4) => x.chunks(4).flat_map(|c| { let v = f32::from_le_bytes(c.try_into().unwrap()); (v + v).to_le_bytes() }).collect(),
                    (true, _) => x.chunks(8).flat_map(|c| { let v = f64::from_le_bytes(c.try_into().unwrap()); (v + v).to_le_bytes() }).collect(),
                    _ => x.iter().map(|b| b.wrapping_add(*b)).collect(),
                }
            };
            for len in 1..=most {
                let n = len * size;
                let src: Vec<u8> = match (float, size) {
                    (true, 4) => (0..len).flat_map(|k| (k as f32 * 0.75 - 5.0).to_le_bytes()).collect(),
                    (true, _) => (0..len).flat_map(|k| (k as f64 * -1.25 + 3.0).to_le_bytes()).collect(),
                    _ => (0..n).map(|k| (k * 37 + 11) as u8).collect(),
                };
                let (from, to) = (mem.before_fence(0, n), mem.before_fence(1, n + 64));
                // SAFETY: both ranges lie inside their read-write spans; nothing else refers to them.
                let got = unsafe {
                    std::ptr::copy_nonoverlapping(src.as_ptr(), from, n);
                    std::ptr::write_bytes(to, 0xa5, n + 64);
                    run(to.add(64), from, len as u64);
                    std::slice::from_raw_parts(to, n + 64).to_vec()
                };
                assert_eq!(got[..64], [0xa5; 64], "{cls:?} {w:?} {len} (native {native})");
                assert_eq!(got[64..], twice(&src), "{cls:?} {w:?} {len} (native {native})");
            }
        }
    }
}

/// Why: the arm64 back end names LSE atomics and dot products only where it emits them.
#[cfg(target_arch = "aarch64")]
#[test]
fn arm64_scalar_bodies_record_no_extension() {
    let mut options = relax_session::Options::default();
    options.cpu.arm_lse = Some(true);
    options.cpu.arm_dotprod = Some(true);
    for (f, _) in corpus().into_iter().filter(|(f, _)| matches!(&*f.name, "scalar" | "shift" | "float")) {
        let c = relax_backend::arm64::compile(&options, &f, &relax_backend::arm64::Env::standalone(true)).unwrap();
        assert_eq!(c.emitted_isa(), Some(CpuFeatures::default()), "{}", f.name);
    }
}

/// Whether the EVEX instruction of opcode map `map` (1 = 0F, 2 = 0F38, 3 = 0F3A), prefix `pp`
/// (1 = 66, 3 = F2) and opcode `op` is one of AVX512BW's byte and word lane forms.
#[cfg(target_arch = "x86_64")]
fn evex_bw(map: u8, pp: u8, op: u8) -> bool {
    match (map, pp) {
        // vmovdqu8 / vmovdqu16
        (1, 3) => matches!(op, 0x6f | 0x7f),
        // add, sub, mullo, min / max, saturating add / sub, average, compares, shifts: bytes, words
        (1, 1) => matches!(op, 0xfc | 0xfd | 0xf8 | 0xf9 | 0xd5 | 0xda | 0xde | 0xea | 0xee | 0xd8 | 0xd9 | 0xdc | 0xdd | 0xe8 | 0xe9 | 0xec | 0xed
            | 0xe0 | 0xe3 | 0x74 | 0x75 | 0x64 | 0x65 | 0x71 | 0xd1 | 0xe1 | 0xf1),
        // pminsb, pmaxsb, pminuw, pmaxuw, pabsb / w, pbroadcastb / w
        (2, 1) => matches!(op, 0x38 | 0x3c | 0x3a | 0x3e | 0x1c | 0x1d | 0x78 | 0x79 | 0x7a | 0x7b),
        // vpcmp(u)b / w
        (3, 1) => matches!(op, 0x3e | 0x3f),
        _ => false,
    }
}

/// The extensions each x86-64 instruction of `code` needs beyond the baseline Relax assumes
/// (SSE4.2), read from its encoding: (offset, extensions) of each that needs one. VEX: AVX (the
/// general-register forms BMI1 / BMI2, the fused multiply-adds FMA3 too, opmask moves AVX-512);
/// EVEX: AVX-512 (byte and word lane forms AVX512BW: `evex_bw`); popcnt, lzcnt, tzcnt (BMI1), movbe.
#[cfg(target_arch = "x86_64")]
fn needs(code: &[u8]) -> Vec<(u32, CpuFeatures)> {
    use relax_backend::asm::{dis, Arch};
    let mut out = Vec::new();
    for i in dis::decode(Arch::X64, code, 0) {
        let b = &code[i.off as usize..i.off as usize + i.len as usize];
        let mut k = 0;
        let mut f3 = false;
        let mut f2 = false;
        while k < b.len() && matches!(b[k], 0x66 | 0x67 | 0xf0 | 0xf2 | 0xf3 | 0x2e | 0x36 | 0x3e | 0x26 | 0x64 | 0x65) {
            f3 |= b[k] == 0xf3;
            f2 |= b[k] == 0xf2;
            k += 1;
        }
        if k < b.len() && (0x40..=0x4f).contains(&b[k]) {
            k += 1;
        }
        let x = |n: usize| b.get(k + n).copied().unwrap_or(0);
        let mut need = CpuFeatures::default();
        match x(0) {
            // opmask moves (VEX 0F 90-93): kmovw AVX-512F, kmovd / kmovq (F2, or W1) AVX512BW
            0xc5 if matches!(x(2), 0x90..=0x93) => (need.avx512, need.avx512bw) = (true, x(1) & 3 == 3),
            0xc5 => need.avx = true,
            0xc4 => {
                let (map, pp, op) = (x(1) & 31, x(2) & 3, x(3));
                match (map, op, pp) {
                    (2, 0xf2 | 0xf3, 0) | (2, 0xf7, 0) => need.bmi1 = true,
                    (2, 0xf5 | 0xf6 | 0xf7, _) | (3, 0xf0, 3) => need.bmi2 = true,
                    (2, 0x96..=0xbf, 1) => (need.avx, need.fma) = (true, true),
                    (1, 0x90..=0x93, _) => (need.avx512, need.avx512bw) = (true, pp == 3 || x(2) & 0x80 != 0),
                    _ => need.avx = true,
                }
            }
            // EVEX: AVX-512F; its byte and word lane forms AVX512BW
            0x62 => (need.avx512, need.avx512bw) = (true, evex_bw(x(1) & 3, x(2) & 3, x(4))),
            0x0f => match (x(1), x(2)) {
                (0xb8, _) if f3 => need.popcnt = true,
                (0xbc, _) if f3 => need.bmi1 = true,
                (0xbd, _) if f3 => need.lzcnt = true,
                (0x38, 0xf0 | 0xf1) if !f2 => need.movbe = true,
                _ => {}
            },
            _ => {}
        }
        if need != CpuFeatures::default() {
            out.push((i.off, need));
        }
    }
    out
}
