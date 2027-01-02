//! Spill windows and dead stores of def-window values under register pressure. A loop's long-lived
//! values are read many times in one block of the loop and not at all in another, where short
//! temporaries (a definition and three reads each) outnumber the free registers: the temporaries
//! rank lower and spill. Some long values are redefined by the latch, one is a constant. Results
//! must equal the same computation in Rust with def-window stores on and off.
#![cfg(any(all(target_arch = "x86_64", unix), all(target_arch = "aarch64", unix)))]
use relax_backend::{exec::Code, rir::*};

fn options(off: &[&str]) -> relax_session::Options {
    let mut o = relax_session::Options::default();
    o.opt = off.iter().map(|s| s.to_string()).collect();
    o
}

#[cfg(target_arch = "x86_64")]
fn compile(o: &relax_session::Options, f: &Func) -> Vec<u8> {
    let env = relax_backend::x64::Env::standalone(true);
    let c = relax_backend::x64::compile_freq(o, f, &env, None).unwrap();
    c.code
}

#[cfg(target_arch = "aarch64")]
fn compile(o: &relax_session::Options, f: &Func) -> Vec<u8> {
    let env = relax_backend::arm64::Env::standalone(true);
    let c = relax_backend::arm64::compile_freq(o, f, &env, None).unwrap();
    c.code
}

const W: IntTy = IntTy { bits: 64, signed: false };
const CST: i64 = 0x5555_1234_9876;
const REPS: usize = 6;

fn push(f: &mut Func, b: u32, i: Inst) {
    f.blocks.at_mut(b as usize).push(i, 0);
}

/// long values l[k] (L of them), temporaries t[k] (T of them); the latch redefines every
/// `redef`-th long value (0: none).
/// `branchy`: the burst block ends in a branch on a long value (l[0] & 1), both ways to the long
/// values' block (one through an extra block): a long value read right after the burst.
fn build(l_n: usize, t_n: usize, redef: usize, branchy: bool) -> Func {
    let mut f = Func::new("spill_windows".into(), 0);
    let (n, seed) = (f.vreg(Cls::I), f.vreg(Cls::I));
    f.set_params([n, seed]);
    f.set_rets([Cls::I]);
    let (b0, b1, b2, b3, b4, b5) = (f.block(), f.block(), f.block(), f.block(), f.block(), f.block());
    let l: Vec<VReg> = (0..l_n).map(|_| f.vreg(Cls::I)).collect();
    let (acc, i, cst, c) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    for k in 0..l_n {
        push(&mut f, b0, Inst::IBinI(IOp::Add, W, l[k], seed, (k as i64 + 1) * 0x9e37));
    }
    push(&mut f, b0, Inst::Iconst(cst, CST));
    push(&mut f, b0, Inst::Mov(acc, seed));
    push(&mut f, b0, Inst::Iconst(i, 0));
    f.blocks[b0 as usize].term = Term::Jump(b1);
    push(&mut f, b1, Inst::ICmp(Cond::Lt, false, c, i, n));
    f.blocks[b1 as usize].term = Term::Branch(c, b2, b3);
    // the burst: t[k] = x * (2k + 3), then three passes r = rotl(r, 5) ^ t[k]
    let x = f.vreg(Cls::I);
    push(&mut f, b2, Inst::IBin(IOp::Xor, W, x, acc, i));
    let t: Vec<VReg> = (0..t_n).map(|_| f.vreg(Cls::I)).collect();
    for k in 0..t_n {
        push(&mut f, b2, Inst::IBinI(IOp::Mul, W, t[k], x, 2 * k as i64 + 3));
    }
    let r = f.vreg(Cls::I);
    push(&mut f, b2, Inst::Iconst(r, 0));
    for _ in 0..3 {
        for k in 0..t_n {
            let u = f.vreg(Cls::I);
            push(&mut f, b2, Inst::IBinI(IOp::Rotl, W, u, r, 5));
            push(&mut f, b2, Inst::IBin(IOp::Xor, W, r, u, t[k]));
        }
    }
    push(&mut f, b2, Inst::Mov(acc, r));
    if branchy {
        let b6 = f.block();
        let (bit, z) = (f.vreg(Cls::I), f.vreg(Cls::I));
        push(&mut f, b2, Inst::IBinI(IOp::And, W, bit, l[0], 1));
        push(&mut f, b2, Inst::ICmpI(Cond::Ne, false, z, bit, 0));
        f.blocks[b2 as usize].term = Term::Branch(z, b6, b4);
        push(&mut f, b6, Inst::IBinI(IOp::Add, W, acc, acc, 1));
        f.blocks[b6 as usize].term = Term::Jump(b4);
    } else {
        f.blocks[b2 as usize].term = Term::Jump(b4);
    }
    // the long values' block: acc += l[k] ^ l[k + 1], acc ^= cst per pass
    for _ in 0..REPS {
        for k in 0..l_n {
            let u = f.vreg(Cls::I);
            push(&mut f, b4, Inst::IBin(IOp::Xor, W, u, l[k], l[(k + 1) % l_n]));
            push(&mut f, b4, Inst::IBin(IOp::Add, W, acc, acc, u));
        }
        push(&mut f, b4, Inst::IBin(IOp::Xor, W, acc, acc, cst));
    }
    f.blocks[b4 as usize].term = Term::Jump(b5);
    if redef > 0 {
        for k in (0..l_n).step_by(redef) {
            push(&mut f, b5, Inst::IBin(IOp::Add, W, l[k], l[k], i));
        }
    }
    push(&mut f, b5, Inst::IBinI(IOp::Add, W, i, i, 1));
    f.blocks[b5 as usize].term = Term::Jump(b1);
    for k in 0..l_n {
        let u = f.vreg(Cls::I);
        push(&mut f, b3, Inst::IBinI(IOp::Rotl, W, u, acc, 7));
        push(&mut f, b3, Inst::IBin(IOp::Xor, W, acc, u, l[k]));
    }
    f.blocks[b3 as usize].term = Term::Ret1(acc);
    f.verify().unwrap();
    f
}

fn reference(n: u64, seed: u64, l_n: usize, t_n: usize, redef: usize, branchy: bool) -> u64 {
    let mut l: Vec<u64> = (0..l_n as u64).map(|k| seed.wrapping_add((k + 1) * 0x9e37)).collect();
    let mut acc = seed;
    let mut i = 0u64;
    while i < n {
        let x = acc ^ i;
        let t: Vec<u64> = (0..t_n as u64).map(|k| x.wrapping_mul(2 * k + 3)).collect();
        let mut r = 0u64;
        for _ in 0..3 {
            for k in 0..t_n {
                r = r.rotate_left(5) ^ t[k];
            }
        }
        acc = r;
        if branchy && l[0] & 1 != 0 {
            acc = acc.wrapping_add(1);
        }
        for _ in 0..REPS {
            for k in 0..l_n {
                acc = acc.wrapping_add(l[k] ^ l[(k + 1) % l_n]);
            }
            acc ^= CST as u64;
        }
        if redef > 0 {
            for k in (0..l_n).step_by(redef) {
                l[k] = l[k].wrapping_add(i);
            }
        }
        i += 1;
    }
    for k in 0..l_n {
        acc = acc.rotate_left(7) ^ l[k];
    }
    acc
}

#[test]
fn spilled_temporaries_keep_their_values() {
    let offs: [&[&str]; 2] = [&[], &["-defstore"]];
    let shapes: &[(usize, usize)] = if cfg!(target_arch = "x86_64") { &[(9, 14), (10, 20)] } else { &[(22, 30), (26, 40)] };
    for &(l_n, t_n) in shapes {
        for (redef, branchy) in [(0usize, false), (1, false), (3, false), (0, true), (3, true)] {
            let f = build(l_n, t_n, redef, branchy);
            for off in offs {
                let bytes = compile(&options(off), &f);
                let code = Code::new(&bytes).unwrap();
                let run: extern "C" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                for (n, seed) in [(0u64, 1u64), (1, 7), (5, 0x1234), (64, 0x9e3779b97f4a7c15), (301, 3)] {
                    assert_eq!(run(n, seed), reference(n, seed, l_n, t_n, redef, branchy), "L {} T {} redef {} branchy {} off {:?} n {}", l_n, t_n, redef, branchy, off, n);
                }
            }
        }
    }
}

extern "C" fn nothing() {}

/// The operand a vector op reads after it starts building its result, in a window that ends at the
/// op: f(input, output) makes the operands (constants, so remade in a window), calls (nothing
/// vector survives in a register), stores each operand twice, then does the op and stores its
/// result and the vector `v` it built on. Input: v, then HELD f64.
#[test]
fn a_window_that_ends_at_a_vector_build_keeps_its_operand() {
    const HELD: usize = 10;
    let (a, b, wide) = (5.0f32.to_bits(), 3.0f32.to_bits(), 5.0f64.to_bits());
    let numbers = [10.0f32, 20.0, 30.0, 40.0].map(f32::to_bits);
    let mask = [u32::MAX, 0, 0, u32::MAX];
    let mut wrong = Vec::new();
    for (op, v_in, want) in [
        ("insert", numbers, [numbers[0], a, numbers[2], numbers[3]]),
        ("insert f64", numbers, [numbers[0], numbers[1], wide as u32, (wide >> 32) as u32]),
        ("select", mask, [a, b, b, a]),
        ("fma", numbers, [25.0f32, 35.0, 45.0, 55.0].map(f32::to_bits)),
    ] {
        let mut f = Func::new("window_into_build".into(), 0);
        let (src, out, fp) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([src, out]);
        let bl = f.block();
        let (v, d, low) = (f.vreg(Cls::V128), f.vreg(Cls::V128), f.vreg(Cls::I));
        let held: Vec<VReg> = (0..HELD).map(|_| f.vreg(Cls::F64)).collect();
        let (cls, mem) = match op {
            "insert" => (Cls::F32, Some(Mem::F32)),
            "insert f64" => (Cls::F64, Some(Mem::F64)),
            _ => (Cls::V128, None),
        };
        let (x, y) = (f.vreg(cls), f.vreg(cls));
        match op {
            "insert" => push(&mut f, bl, Inst::Fconst(x, a as u64, false)),
            "insert f64" => push(&mut f, bl, Inst::Fconst(x, wide, true)),
            _ => {
                push(&mut f, bl, Inst::VConst(x, a));
                push(&mut f, bl, Inst::VConst(y, b));
            }
        }
        for (k, &h) in held.iter().enumerate() {
            push(&mut f, bl, Inst::Load(Mem::F64, h, src, 16 + 8 * k as i32));
        }
        push(&mut f, bl, Inst::Iconst(fp, nothing as *const () as usize as i64));
        let call = f.ops.call(Callee::Indirect(fp), [], []);
        push(&mut f, bl, call);
        for at in [0, 32] {
            if let Some(mem) = mem {
                push(&mut f, bl, Inst::Store(mem, out, at, x));
            } else {
                push(&mut f, bl, Inst::VStore(out, at, x));
                push(&mut f, bl, Inst::VStore(out, at + 16, y));
            }
        }
        push(&mut f, bl, Inst::VLoad(v, src, 0));
        match op {
            "insert" => push(&mut f, bl, Inst::VInsert(d, v, 1, x)),
            "insert f64" => {
                push(&mut f, bl, Inst::Conv(Conv::FToBits(true), low, x));
                push(&mut f, bl, Inst::VX(VX::Insert(VW::D, 1), d, v, low));
            }
            "select" => push(&mut f, bl, Inst::VSel(d, v, x, y)),
            _ => push(&mut f, bl, Inst::VFma(false, false, false, false, d, x, y, v)),
        }
        push(&mut f, bl, Inst::VStore(out, 64, d));
        push(&mut f, bl, Inst::VStore(out, 80, v));
        // read more often than the operand: they take the registers a call keeps
        for pass in 0..5 {
            for (k, &h) in held.iter().enumerate() {
                push(&mut f, bl, Inst::Store(Mem::F64, out, 96 + 8 * ((k + pass) % HELD) as i32, h));
            }
        }
        f.blocks[bl as usize].term = Term::Ret0;
        f.verify().unwrap();
        for no_windows in [false, true] {
            let mut o = options(&["+checkra"]);
            o.no_windows = no_windows;
            #[cfg(target_arch = "x86_64")]
            {
                o.cpu = relax_backend::x64::detect_cpu(&o);
                if op == "fma" && !o.cpu.fma {
                    continue;
                }
                if matches!(op, "insert" | "insert f64")
                    && !o.cpu.avx
                    && !std::is_x86_feature_detected!("sse4.1")
                {
                    continue;
                }
            }
            let code = Code::new(&compile(&o, &f)).unwrap();
            // SAFETY: the body reads `input` and writes the first 176 bytes of `got`.
            let run: extern "C" fn(*const u32, *mut u32) = unsafe { std::mem::transmute(code.ptr()) };
            let mut input = [0u32; 4 + 2 * HELD];
            input[..4].copy_from_slice(&v_in);
            let mut got = [0u32; 24 + 2 * HELD];
            run(input.as_ptr(), got.as_mut_ptr());
            if (&got[16..20], &got[20..24]) != (&want[..], &v_in[..]) {
                wrong.push((op, no_windows, got[16..24].to_vec()));
            }
        }
    }
    assert!(wrong.is_empty(), "(op, no windows, result and the vector it built on): {wrong:?}");
}
