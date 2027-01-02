//! `t = load [p + o]; branch on t cmp K` (t used once) compiles to `cmp <width> [p + o], K`: the
//! compare must decide as the extended 64-bit value would, for every width, extension,
//! condition and constant the fold accepts (and stay a register compare otherwise).
#![cfg(target_arch = "x86_64")]
use relax_backend::rir::*;
use relax_backend::x64;

fn push(f: &mut Func, b: u32, i: Inst) {
    f.blocks.at_mut(b as usize).push(i, 0);
}

/// f(p) = if load<sz, sx>(p + 8) cond k { 1 } else { 2 }
fn cmp_fn(sz: u8, sx: bool, cond: Cond, signed: bool, k: i64) -> Func {
    let mut f = Func::new("load_cmp".to_string(), 0);
    let p = f.vreg(Cls::I);
    f.set_params([p]);
    f.set_rets([Cls::I]);
    let (b0, b1, b2) = (f.block(), f.block(), f.block());
    let (t, c, one, two) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    push(&mut f, b0, Inst::Load(Mem::Int(sz, sx), t, p, 8));
    push(&mut f, b0, Inst::ICmpI(cond, signed, c, t, k));
    f.blocks[b0 as usize].term = Term::Branch(c, b1, b2);
    push(&mut f, b1, Inst::Iconst(one, 1));
    f.blocks[b1 as usize].term = Term::Ret1(one);
    push(&mut f, b2, Inst::Iconst(two, 2));
    f.blocks[b2 as usize].term = Term::Ret1(two);
    f.verify().unwrap();
    f
}

/// f(p) = select(load<sz, sx>(p + 8) cond k, 1, p): the compare is the select's, p's register may
/// be the result's
fn select_fn(sz: u8, sx: bool, cond: Cond, signed: bool, k: i64) -> Func {
    let mut f = Func::new("load_select".to_string(), 0);
    let [p, t, one, d] = std::array::from_fn(|_| f.vreg(Cls::I));
    f.set_params([p]);
    f.set_rets([Cls::I]);
    let b = f.block();
    let c = f.ops.new_cmp(Cmp::K(cond, signed, t, k));
    push(&mut f, b, Inst::Iconst(one, 1));
    push(&mut f, b, Inst::Load(Mem::Int(sz, sx), t, p, 8));
    push(&mut f, b, Inst::SelCmp(d, c, one, p));
    f.blocks[b as usize].term = Term::Ret1(d);
    f.verify().unwrap();
    f
}

fn extend(bytes: &[u8; 16], sz: u8, sx: bool) -> i64 {
    let mut v = 0u64;
    for i in 0..sz as usize {
        v |= (bytes[8 + i] as u64) << (8 * i);
    }
    let b = sz as u32 * 8;
    if b < 64 && sx && v >> (b - 1) & 1 == 1 {
        v |= !0u64 << b;
    }
    v as i64
}

fn holds(c: Cond, signed: bool, a: i64, b: i64) -> bool {
    let (ua, ub) = (a as u64, b as u64);
    match (c, signed) {
        (Cond::Eq, _) => a == b,
        (Cond::Ne, _) => a != b,
        (Cond::Lt, true) => a < b,
        (Cond::Le, true) => a <= b,
        (Cond::Gt, true) => a > b,
        (Cond::Ge, true) => a >= b,
        (Cond::Lt, false) => ua < ub,
        (Cond::Le, false) => ua <= ub,
        (Cond::Gt, false) => ua > ub,
        (Cond::Ge, false) => ua >= ub,
    }
}

#[test]
fn load_compare_branches_as_the_extended_value() {
    let env = x64::Env::standalone(true);
    let vals: [u64; 9] = [0, 1, 2, 0x7f, 0x80, 0xff, 0x7fff_ffff, 0x8000_0000, u64::MAX];
    let ks: [i64; 13] = [0, 1, 2, -1, -2, 0x7f, 0x80, 0xff, -0x80, 0x7fff, 0xffff, 0x7fff_ffff, -0x8000_0000];
    let conds = [Cond::Eq, Cond::Ne, Cond::Lt, Cond::Le, Cond::Gt, Cond::Ge];
    let mut n = 0;
    for sz in [1u8, 2, 4, 8] {
        for sx in [false, true] {
            for cond in conds {
                for signed in [false, true] {
                    for &k in &ks {
                        let f = cmp_fn(sz, sx, cond, signed, k);
                        let c = x64::compile(&relax_session::Options::default(), &f, &env).unwrap();
                        let code = relax_backend::exec::Code::new(&c.code).unwrap();
                        let run: extern "sysv64" fn(*const u8) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                        let select = x64::compile(&relax_session::Options::default(), &select_fn(sz, sx, cond, signed, k), &env).unwrap();
                        if (sz, sx, k) == (1, false, 0xff) && cond == Cond::Eq {
                            let text = relax_backend::asm::dis_x64::decode(&select.code[..select.text_len as usize], 0);
                            assert!(text.iter().all(|i| i.mnem != "movzx"), "the select compares in memory");
                        }
                        let select = relax_backend::exec::Code::new(&select.code).unwrap();
                        let select: extern "sysv64" fn(*const u8) -> u64 = unsafe { std::mem::transmute(select.ptr()) };
                        for &v in &vals {
                            let mut buf = [0xa5u8; 16];
                            buf[8..16].copy_from_slice(&v.to_le_bytes());
                            let want = if holds(cond, signed, extend(&buf, sz, sx), k) { 1 } else { 2 };
                            assert_eq!(run(buf.as_ptr()), want, "sz {sz} sx {sx} {cond:?} signed {signed} k {k} v {v:#x}");
                            let want = if want == 1 { 1 } else { buf.as_ptr() as u64 };
                            assert_eq!(select(buf.as_ptr()), want, "select: sz {sz} sx {sx} {cond:?} signed {signed} k {k} v {v:#x}");
                            n += 1;
                        }
                    }
                }
            }
        }
    }
    assert!(n > 0);
}

/// f(p) = if load<sz>(p + 8) { 1 } else { 2 }: the branch on a loaded value itself
fn branch_fn(sz: u8, sx: bool) -> Func {
    let mut f = Func::new("load_branch".to_string(), 0);
    let p = f.vreg(Cls::I);
    f.set_params([p]);
    f.set_rets([Cls::I]);
    let (b0, b1, b2) = (f.block(), f.block(), f.block());
    let (t, one, two) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    push(&mut f, b0, Inst::Load(Mem::Int(sz, sx), t, p, 8));
    f.blocks[b0 as usize].term = Term::Branch(t, b1, b2);
    push(&mut f, b1, Inst::Iconst(one, 1));
    f.blocks[b1 as usize].term = Term::Ret1(one);
    push(&mut f, b2, Inst::Iconst(two, 2));
    f.blocks[b2 as usize].term = Term::Ret1(two);
    f.verify().unwrap();
    f
}

#[test]
fn branch_on_a_loaded_value_tests_its_bytes() {
    let env = x64::Env::standalone(true);
    for sz in [1u8, 2, 4, 8] {
        for sx in [false, true] {
            let c = x64::compile(&relax_session::Options::default(), &branch_fn(sz, sx), &env).unwrap();
            let code = relax_backend::exec::Code::new(&c.code).unwrap();
            let run: extern "sysv64" fn(*const u8) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
            for v in [0u64, 1, 0x80, 0x100, 0x1_0000, 0x1_0000_0000, u64::MAX] {
                let mut buf = [0u8; 16];
                buf[8..16].copy_from_slice(&v.to_le_bytes());
                let low = if sz == 8 { v } else { v & ((1u64 << (sz as u32 * 8)) - 1) };
                assert_eq!(run(buf.as_ptr()), if low != 0 { 1 } else { 2 }, "sz {sz} sx {sx} v {v:#x}");
            }
        }
    }
}

#[test]
fn shifts_keep_the_source_live_with_and_without_bmi2() {
    for bmi2 in [false, true] {
        let mut options = relax_session::Options::default();
        options.cpu.bmi2 = bmi2;
        for (op, ty, modern, legacy) in [(IOp::Shl, U64, "shlx", "shl"), (IOp::Shr, U64, "shrx", "shr"), (IOp::Shr, I64, "sarx", "sar")] {
            let mut f = Func::new("shift".into(), 0);
            let [x, n, t, d] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.set_params([x, n]);
            f.set_rets([Cls::I]);
            let b = f.block();
            push(&mut f, b, Inst::IBin(op, ty, t, x, n));
            push(&mut f, b, Inst::IBin(IOp::Xor, U64, d, x, t));
            f.blocks[b as usize].term = Term::Ret1(d);
            f.verify().unwrap();
            let c = x64::compile(&options, &f, &x64::Env::standalone(true)).unwrap();
            let text = relax_backend::asm::dis_x64::decode(&c.code[..c.text_len as usize], 0);
            assert_eq!(text.iter().any(|i| i.mnem == modern), bmi2, "{text:?}");
            assert_eq!(text.iter().any(|i| i.mnem == legacy && i.ops.ends_with("cl")), !bmi2, "{text:?}");
            if bmi2 && !std::is_x86_feature_detected!("bmi2") { continue; }
            let code = relax_backend::exec::Code::new(&c.code).unwrap();
            let run: extern "sysv64" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
            let x = 0x8123_4567_89ab_cdefu64;
            for n in [0u32, 1, 31, 32, 63, 64, 127] {
                let t = if op == IOp::Shl { x.wrapping_shl(n) } else if ty.signed { (x as i64).wrapping_shr(n) as u64 } else { x.wrapping_shr(n) };
                assert_eq!(run(x, n as u64), x ^ t);
            }
        }
    }
}

#[test]
fn narrow_again_only_when_the_high_bits_can_differ() {
    let mut f = Func::new("extend".into(), 0);
    let [p, x, t, d] = std::array::from_fn(|_| f.vreg(Cls::I));
    f.set_params([p, x]);
    f.set_rets([Cls::I]);
    let b = f.block() as usize;
    f.blocks[b].term = Term::Ret1(d);
    let cast = Inst::Conv(Conv::IntToInt(I32), d, t);
    let mask = Inst::IBinI(IOp::And, U64, d, t, 0xffff);
    let load = Inst::Load(Mem::Int(4, true), t, p, 0);
    for (first, second, sx, zx) in [
        (load, cast, 1, 0),
        (load, Inst::IBinI(IOp::Shr, I32, d, t, 3), 1, 0),
        (Inst::IBinI(IOp::Shr, I64, t, x, 32), cast, 0, 0),
        (Inst::IBinI(IOp::Shr, I64, t, x, 31), cast, 1, 0),
        (Inst::IBinI(IOp::Shr, I64, t, x, 64), cast, 1, 0),
        (Inst::Load(Mem::Int(2, false), t, p, 0), mask, 0, 1),
        (Inst::IBinI(IOp::And, U64, t, x, 0xffff), mask, 0, 1),
    ] {
        f.blocks.at_mut(b).set_insts(vec![first, second], 0);
        f.verify().unwrap();
        let c = x64::compile(&relax_session::Options::from_env(), &f, &x64::Env::standalone(true)).unwrap();
        let text = relax_backend::asm::dis_x64::decode(&c.code[..c.text_len as usize], 0);
        let count = |m: &str| text.iter().filter(|i| i.mnem == m).count();
        assert_eq!((count("movsxd"), count("movzx")), (sx, zx), "{first:?} {second:?}: {text:?}");
        let code = relax_backend::exec::Code::new(&c.code).unwrap();
        let run: extern "sysv64" fn(*const i64, i64) -> i64 = unsafe { std::mem::transmute(code.ptr()) };
        for x in [i64::MIN, i64::MAX, 0x8000_ffff, -1, 1] {
            let want = match first {
                Inst::IBinI(IOp::Shr, _, _, _, k) => x.wrapping_shr(k as u32) as i32 as i64,
                _ if zx != 0 => x & 0xffff,
                _ if second == cast => x as i32 as i64,
                _ => (x as i32 >> 3) as i64,
            };
            assert_eq!(run(&x, x), want);
        }
    }
}

#[test]
fn bmi2_shifts_spilled_values_in_place() {
    let mut f = Func::new("shift_spills".into(), 0);
    let [p, n, acc] = std::array::from_fn(|_| f.vreg(Cls::I));
    f.set_params([p, n]);
    f.set_rets([Cls::I]);
    let b = f.block();
    let inputs: [VReg; 32] = std::array::from_fn(|_| f.vreg(Cls::I));
    for (i, &v) in inputs.iter().enumerate() {
        push(&mut f, b, Inst::Load(Mem::Int(8, false), v, p, 8 * i as i32));
    }
    push(&mut f, b, Inst::Iconst(acc, 0));
    for v in inputs {
        let t = f.vreg(Cls::I);
        push(&mut f, b, Inst::IBin(IOp::Shr, I64, t, v, n));
        push(&mut f, b, Inst::IBin(IOp::Add, U64, acc, acc, t));
    }
    f.blocks[b as usize].term = Term::Ret1(acc);
    f.verify().unwrap();
    let mut o = relax_session::Options::default();
    o.cpu.bmi2 = true;
    let c = x64::compile(&o, &f, &x64::Env::standalone(true)).unwrap();
    let text = relax_backend::asm::dis_x64::decode(&c.code[..c.text_len as usize], 0);
    assert!(text.iter().any(|i| i.mnem == "sarx" && i.ops.contains("[rbp")));
    if std::is_x86_feature_detected!("bmi2") {
        let code = relax_backend::exec::Code::new(&c.code).unwrap();
        let run: extern "sysv64" fn(*const i64, u64) -> i64 = unsafe { std::mem::transmute(code.ptr()) };
        let xs = inputs.map(|v| (v.0 as i64 - 17) << 45);
        assert_eq!(run(xs.as_ptr(), 13), xs.iter().map(|x| x >> 13).sum::<i64>());
    }
}
