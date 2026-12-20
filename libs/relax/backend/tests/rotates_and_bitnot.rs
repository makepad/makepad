//! Slice 3: Loop-carried `combine_rotates` (`ndef > 1`), ARM64 `bic`/`orn`/`eon` selection,
//! and x86_64 BMI1 `andn` selection with strict no-VEX guard on `x86_64-unknown-none`.

use relax_backend::{passes, rir::*};

const U64: IntTy = IntTy { bits: 64, signed: false };
const U32: IntTy = IntTy { bits: 32, signed: false };

fn push(f: &mut Func, b: u32, i: Inst) {
    f.blocks[b as usize].insts.push(i);
    f.blocks[b as usize].pos.push(0);
}

#[cfg(any(all(target_arch = "x86_64", unix), all(target_arch = "aarch64", unix)))]
fn compile_native(f: &Func) -> Vec<u8> {
    #[cfg(target_arch = "x86_64")]
    {
        let mut o = relax_session::Options::default();
        o.cpu = relax_backend::x64::detect_cpu(&o);
        let env = relax_backend::x64::Env::standalone(true);
        let c = relax_backend::x64::compile(&o, f, &env).unwrap();
        c.code[..c.text_len as usize].to_vec()
    }
    #[cfg(target_arch = "aarch64")]
    {
        let env = relax_backend::arm64::Env::standalone(true);
        let c = relax_backend::arm64::compile(&relax_session::Options::default(), f, &env).unwrap();
        c.code[..c.text_len as usize].to_vec()
    }
}

#[test]
fn combine_rotates_handles_loop_carried_vreg_and_rejects_redef() {
    // 1. Positive: loop carrying `e` (`ndef[e] == 2`) with `e << 26 | e >> 6` XORed into `acc`.
    let mut f = Func::new("loop_rot_e".into(), 0);
    let (e0, n) = (f.vreg(Cls::I), f.vreg(Cls::I));
    f.params = vec![e0, n];
    f.rets = vec![Cls::I];
    let (b0, b1, b2, b3) = (f.block(), f.block(), f.block(), f.block());
    let (e, i, acc, cond) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    let (s1, s2, rot, nx) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));

    push(&mut f, b0, Inst::Conv(Conv::IntToInt(U32), e, e0));
    push(&mut f, b0, Inst::Iconst(i, 0));
    push(&mut f, b0, Inst::Iconst(acc, 0));
    f.blocks[b0 as usize].term = Term::Jump(b1);

    push(&mut f, b1, Inst::ICmp(Cond::Lt, false, cond, i, n));
    f.blocks[b1 as usize].term = Term::Branch(cond, b2, b3);

    push(&mut f, b2, Inst::IBinI(IOp::Shl, U32, s1, e, 26));
    push(&mut f, b2, Inst::IBinI(IOp::Shr, U32, s2, e, 6));
    push(&mut f, b2, Inst::IBin(IOp::Or, U32, rot, s1, s2));
    push(&mut f, b2, Inst::IBin(IOp::Xor, U32, acc, acc, rot));
    push(&mut f, b2, Inst::IBinI(IOp::Add, U32, nx, e, 0x12345));
    push(&mut f, b2, Inst::Mov(e, nx));
    push(&mut f, b2, Inst::IBinI(IOp::Add, U64, i, i, 1));
    f.blocks[b2 as usize].term = Term::Jump(b1);

    f.blocks[b3 as usize].term = Term::Ret(vec![acc]);
    f.verify().unwrap();

    let orig = f.clone();
    assert!(passes::combine_rotates(&mut f), "expected rotate for loop-carried e:\n{}", f.dump());
    passes::dce(&mut f);
    f.verify().unwrap();
    let has_rotl = f.blocks[2].insts.iter().any(|i| matches!(*i, Inst::IBinI(IOp::Rotl, U32, _, x, 26) if x == e));
    assert!(has_rotl, "missing IOp::Rotl(U32, _, e, 26):\n{}", f.dump());

    #[cfg(any(target_arch = "aarch64", feature = "cross-backends"))]
    {
        let env = relax_backend::arm64::Env::standalone(true);
        let c = relax_backend::arm64::compile(&relax_session::Options::default(), &f, &env).unwrap();
        let words: Vec<u32> = c.code[..c.text_len as usize]
            .chunks_exact(4)
            .map(|ch| u32::from_le_bytes(ch.try_into().unwrap()))
            .collect();
        // Either `eor wd, wn, wm, ror #6` (0x4AC0_0000 mask 0x7FE0_0000) or `extr`/`ror` (0x1380_0000 mask 0x7FE0_0000).
        let has_arm64_ror = words.iter().any(|&w| (w & 0x7FE0_0000) == 0x4AC0_0000 || (w & 0x7FE0_0000) == 0x1380_0000);
        assert!(has_arm64_ror, "ARM64 output should contain ror or eor.., ror #k");
    }

    #[cfg(any(not(target_arch = "aarch64"), feature = "cross-backends"))]
    {
        let env = relax_backend::x64::Env::standalone(true);
        let c = relax_backend::x64::compile(&relax_session::Options::default(), &f, &env).unwrap();
        let bytes = &c.code[..c.text_len as usize];
        // x86_64 `rol r/m32, 26`: `C1 /0 1A` (mod=11, reg=000 -> ModRM in 0xC0..=0xC7).
        let has_x64_rol = bytes.windows(3).any(|w| w[0] == 0xC1 && (w[1] & 0xF8) == 0xC0 && w[2] == 26);
        assert!(has_x64_rol, "x86_64 output should contain rol r32, 26");
    }

    #[cfg(any(all(target_arch = "x86_64", unix), all(target_arch = "aarch64", unix)))]
    {
        let c_orig = relax_backend::exec::Code::new(&compile_native(&orig)).unwrap();
        let c_opt = relax_backend::exec::Code::new(&compile_native(&f)).unwrap();
        let run_orig: extern "C" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(c_orig.ptr()) };
        let run_opt: extern "C" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(c_opt.ptr()) };
        for (seed, iters) in [(0xdead_beefu64, 0u64), (0xdead_beef, 1), (0x1234_5678, 64)] {
            let mut e_ref = seed as u32;
            let mut acc_ref = 0u32;
            for _ in 0..iters {
                acc_ref ^= e_ref.rotate_right(6);
                e_ref = e_ref.wrapping_add(0x12345);
            }
            assert_eq!(run_orig(seed, iters), acc_ref as u64);
            assert_eq!(run_opt(seed, iters), acc_ref as u64);
        }
    }

    // 2. Negative: `t1 = e << 26; e = e + 1; t2 = e >> 6; d = t1 | t2` must NOT transform.
    let mut neg = Func::new("reject_rot_redef".into(), 0);
    let e_in = neg.vreg(Cls::I);
    neg.params = vec![e_in];
    neg.rets = vec![Cls::I];
    let b0 = neg.block();
    let (e, t1, t2, d) = (neg.vreg(Cls::I), neg.vreg(Cls::I), neg.vreg(Cls::I), neg.vreg(Cls::I));
    push(&mut neg, b0, Inst::Conv(Conv::IntToInt(U32), e, e_in));
    push(&mut neg, b0, Inst::IBinI(IOp::Shl, U32, t1, e, 26));
    push(&mut neg, b0, Inst::IBinI(IOp::Add, U32, e, e, 1));
    push(&mut neg, b0, Inst::IBinI(IOp::Shr, U32, t2, e, 6));
    push(&mut neg, b0, Inst::IBin(IOp::Or, U32, d, t1, t2));
    neg.blocks[b0 as usize].term = Term::Ret(vec![d]);
    neg.verify().unwrap();

    assert!(!passes::combine_rotates(&mut neg), "must reject rotate across redef of e:\n{}", neg.dump());

    #[cfg(any(all(target_arch = "x86_64", unix), all(target_arch = "aarch64", unix)))]
    {
        let c = relax_backend::exec::Code::new(&compile_native(&neg)).unwrap();
        let run: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(c.ptr()) };
        for x in [0u32, 1, 0x3f, 0x40, 0xffff_ffff, 0xdead_beef] {
            let want = (x << 26) | (x.wrapping_add(1) >> 6);
            assert_eq!(run(x as u64), want as u64);
        }
    }
}

#[cfg(any(target_arch = "aarch64", feature = "cross-backends"))]
#[test]
fn arm64_bit_not_op_emits_bic_orn_eon_and_rejects_i32() {
    const I32: IntTy = IntTy { bits: 32, signed: true };
    const U8: IntTy = IntTy { bits: 8, signed: false };
    let build_pair = |ty: IntTy, op: IOp, swap: bool| -> Func {
        let mut f = Func::new("bit_not_op".into(), 0);
        let (a, b) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.params = vec![a, b];
        f.rets = vec![Cls::I];
        let b0 = f.block();
        let (t, d) = (f.vreg(Cls::I), f.vreg(Cls::I));
        push(&mut f, b0, Inst::INot(ty, t, a));
        let (x, y) = if swap { (b, t) } else { (t, b) };
        push(&mut f, b0, Inst::IBin(op, ty, d, x, y));
        f.blocks[b0 as usize].term = Term::Ret(vec![d]);
        f.verify().unwrap();
        f
    };

    let words_of = |f: &Func| -> Vec<u32> {
        let env = relax_backend::arm64::Env::standalone(true);
        let c = relax_backend::arm64::compile(&relax_session::Options::default(), f, &env).unwrap();
        c.code[..c.text_len as usize]
            .chunks_exact(4)
            .map(|ch| u32::from_le_bytes(ch.try_into().unwrap()))
            .collect()
    };

    // Check U64 and U32 for all three ops in both operand orders.
    let cases = [
        (U64, IOp::And, 0x8A20_0000u32),
        (U64, IOp::Or, 0xAA20_0000u32),
        (U64, IOp::Xor, 0xCA20_0000u32),
        (U32, IOp::And, 0x0A20_0000u32),
        (U32, IOp::Or, 0x2A20_0000u32),
        (U32, IOp::Xor, 0x4A20_0000u32),
    ];
    for (ty, op, expected_base) in cases {
        for swap in [false, true] {
            let f = build_pair(ty, op, swap);
            let words = words_of(&f);
            // Exclude Rn=31 (which is `mvn`, an alias of `orn xd, xzr, xm`).
            let matched = words.iter().any(|&w| (w & 0xFFE0_FC00) == expected_base && ((w >> 5) & 31) != 31);
            assert!(matched, "missing ARM64 bit_not_op {expected_base:#010x} for ty={ty:?} op={op:?} swap={swap}; words={words:#x?}");

            #[cfg(all(target_arch = "aarch64", unix))]
            {
                let env = relax_backend::arm64::Env::standalone(true);
                let c = relax_backend::arm64::compile(&relax_session::Options::default(), &f, &env).unwrap();
                let code = relax_backend::exec::Code::new(&c.code[..c.text_len as usize]).unwrap();
                let run: extern "C" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                let vals = [0u64, 1, 0x0000_0000_ffff_ffff, 0xffff_ffff_0000_0000, 0x0123_4567_89ab_cdef, u64::MAX];
                for &a in &vals {
                    for &b in &vals {
                        let got = run(a, b);
                        let want = if ty.bits == 64 {
                            match op {
                                IOp::And => (!a) & b,
                                IOp::Or => (!a) | b,
                                IOp::Xor => (!a) ^ b,
                                _ => unreachable!(),
                            }
                        } else {
                            let (a32, b32) = (a as u32, b as u32);
                            (match op {
                                IOp::And => (!a32) & b32,
                                IOp::Or => (!a32) | b32,
                                IOp::Xor => (!a32) ^ b32,
                                _ => unreachable!(),
                            }) as u64
                        };
                        assert_eq!(got, want, "ty={ty:?} op={op:?} swap={swap} a={a:#x} b={b:#x}");
                    }
                }
            }
        }
    }

    // Reject I32 and U8: must NOT emit W-form or X-form `bic`.
    for ty in [I32, U8] {
        let f = build_pair(ty, IOp::And, false);
        let words = words_of(&f);
        let has_bic = words.iter().any(|&w| (w & 0x7FE0_FC00) == 0x0A20_0000);
        assert!(!has_bic, "must reject bic for {ty:?}; words={words:#x?}");

        #[cfg(all(target_arch = "aarch64", unix))]
        {
            let env = relax_backend::arm64::Env::standalone(true);
            let c = relax_backend::arm64::compile(&relax_session::Options::default(), &f, &env).unwrap();
            let code = relax_backend::exec::Code::new(&c.code[..c.text_len as usize]).unwrap();
            let run: extern "C" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
            for (a, b) in [(0u64, 0xffff_ffffu64), (0x1234_5678, 0x8000_0001), (0x55, 0xff)] {
                let (in_a, in_b, want) = if ty == I32 {
                    let (sa, sb) = (a as i32, b as i32);
                    (sa as i64 as u64, sb as i64 as u64, ((!sa) & sb) as i64 as u64)
                } else {
                    let (ua, ub) = (a as u8, b as u8);
                    (ua as u64, ub as u64, ((!ua) & ub) as u64)
                };
                assert_eq!(run(in_a, in_b), want, "ty={ty:?} a={a:#x} b={b:#x}");
            }
        }
    }
}

#[cfg(any(not(target_arch = "aarch64"), feature = "cross-backends"))]
#[test]
fn x64_bmi1_andn_and_kernel_no_vex() {
    let build_andn = |ty: IntTy, swap: bool| -> Func {
        let mut f = Func::new("bmi1_andn".into(), 0);
        let (a, b) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.params = vec![a, b];
        f.rets = vec![Cls::I];
        let b0 = f.block();
        let (t, d) = (f.vreg(Cls::I), f.vreg(Cls::I));
        push(&mut f, b0, Inst::INot(ty, t, a));
        let (x, y) = if swap { (b, t) } else { (t, b) };
        push(&mut f, b0, Inst::IBin(IOp::And, ty, d, x, y));
        f.blocks[b0 as usize].term = Term::Ret(vec![d]);
        f.verify().unwrap();
        f
    };

    for (ty, expect_w) in [(U64, true), (U32, false)] {
        for swap in [false, true] {
            let f = build_andn(ty, swap);
            let env = relax_backend::x64::Env::standalone(true);

            // 1. Host target with cpu.bmi1 = true: emits VEX.LZ.0F38.W{0|1} F2 /r (`andn`).
            let mut host_opts = relax_session::Options::default();
            host_opts.cpu.bmi1 = true;
            let c_host = relax_backend::x64::compile(&host_opts, &f, &env).unwrap();
            let text_host = &c_host.code[..c_host.text_len as usize];
            let has_andn = text_host.windows(5).any(|w| {
                w[0] == 0xC4
                    && (w[1] & 0x1F) == 2 // map 0F38
                    && ((w[2] >> 7) != 0) == expect_w
                    && (w[2] & 0x07) == 0 // L=0, pp=0
                    && w[3] == 0xF2
            });
            assert!(has_andn, "expected BMI1 andn for ty={ty:?} swap={swap}; bytes={text_host:02x?}");

            // 2. Kernel target `x86_64-unknown-none`: MUST emit zero 0xC4/0xC5 VEX bytes even if cpu.bmi1 = true!
            let mut kern_opts = relax_session::Options::default();
            kern_opts.cpu.bmi1 = true;
            kern_opts.target = "x86_64-unknown-none".into();
            let c_kern = relax_backend::x64::compile(&kern_opts, &f, &env).unwrap();
            let text_kern = &c_kern.code[..c_kern.text_len as usize];
            assert!(!text_kern.iter().any(|&b| b == 0xC4 || b == 0xC5),
                "x86_64-unknown-none MUST NOT emit VEX bytes: {text_kern:02x?}");

            // 3. `-bmi1` switch disables `andn` too.
            let mut off_opts = host_opts.clone();
            off_opts.opt.push("-bmi1".into());
            let c_off = relax_backend::x64::compile(&off_opts, &f, &env).unwrap();
            let text_off = &c_off.code[..c_off.text_len as usize];
            assert!(!text_off.iter().any(|&b| b == 0xC4 || b == 0xC5),
                "-bmi1 must disable VEX andn: {text_off:02x?}");

            #[cfg(all(target_arch = "x86_64", unix))]
            if std::is_x86_feature_detected!("bmi1") {
                let code = relax_backend::exec::Code::new(text_host).unwrap();
                let run: extern "C" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                for (a, b) in [(0u64, u64::MAX), (0x0123_4567_89ab_cdef, 0xfedc_ba98_7654_3210), (0xffff_0000_1234_5678, 0x0000_ffff_ffff_0000)] {
                    let want = if ty.bits == 64 { (!a) & b } else { ((!(a as u32)) & (b as u32)) as u64 };
                    assert_eq!(run(a, b), want);
                }
            }
        }
    }
}
