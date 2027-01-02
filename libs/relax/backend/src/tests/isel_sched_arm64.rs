use super::*;
use super::cross_tests::{block, emit, words};

#[cfg(target_arch = "aarch64")]
fn check_word(f: &Func, body: &Compiled) {
    use crate::rir_eval::{eval, Arg, EvalInput, EvalOutcome, Val};
    assert!(body.relocs.is_empty());
    let code = crate::exec::Code::new(&body.code).unwrap();
    // SAFETY: the tested leaves have one word argument and one word result.
    let run: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
    let mut seed = 0x74af_3d18_5a87_69e1u64;
    for x in (0..256).chain([4095, 4096, 8191, 8192, u64::MAX, 1 << 63, i64::MAX as u64]).chain((0..64).map(|_| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    })) {
        let input = EvalInput { args: vec![Arg::I(x)], ..Default::default() };
        let EvalOutcome::Return(vals, _) = eval(f, &input) else { unreachable!() };
        assert_eq!(vals, [Val::I(run(x))], "x={x}");
    }
}

#[test]
fn ccmp_character_pairs_require_a_private_pure_second_test() {
    for (a, b, pair) in [(32, 10, true), (31, 4095, true), (32, 33, false), (0, 9, false), (7, 4096, false)] {
        let mut f = Func::new("two_keys".into(), 0);
        let [x, d] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.params.push(x.into());
        f.push_ret(Cls::I);
        let cmp = f.ops.new_cmp(Cmp::K(Cond::Ne, true, x, a));
        block(&mut f, vec![], Term::BranchCmp(cmp, 2, 1));
        block(&mut f, vec![Inst::INot(U64, d, x)], Term::Ret1(d));
        let cmp = f.ops.new_cmp(Cmp::K(Cond::Eq, false, x, b));
        block(&mut f, vec![], Term::BranchCmp(cmp, 1, 3));
        block(&mut f, vec![], Term::Ret1(x));
        let fused = |c: &Compiled| words(c).iter().any(|w| w & 0xffe0_fc1f == 0xfa40_1804);
        for flags in [&[][..], &["-ccmp"]] {
            let body = emit(&f, flags);
            assert_eq!(fused(&body), pair && flags.is_empty(), "{a} {b} {flags:?}");
            #[cfg(target_arch = "aarch64")]
            check_word(&f, &body);
        }
        f.blocks.at_mut(2).push(Inst::IBinI(IOp::Add, U64, x, x, 1), 0);
        assert!(!fused(&emit(&f, &[])));
        f.blocks.at_mut(2).clear();
        f.blocks[1].term = Term::BranchCmp(f.ops.new_cmp(Cmp::K(Cond::Eq, false, d, 0)), 2, 3);
        assert!(!fused(&emit(&f, &[])));
    }
}

#[test]
fn compare_result_and_branch_share_the_encoded_condition() {
    for (cc, signed, k) in [(Cond::Lt, false, Some(32)), (Cond::Gt, true, Some(8191)),
        (Cond::Le, false, Some(-1)), (Cond::Ge, true, Some(-1)), (Cond::Lt, false, None)] {
        let mut f = Func::new("branch_bool".into(), 0);
        let [x, c, r] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.params.push(x.into());
        f.push_ret(Cls::I);
        if let Some(k) = k {
            let cmp = f.ops.new_cmp(Cmp::K(cc, signed, x, k));
            block(&mut f, vec![Inst::ICmpI(cc, signed, c, x, k)], Term::BranchCmp(cmp, 1, 2));
        } else {
            let y = f.vreg(Cls::I);
            let cmp = f.ops.new_cmp(Cmp::R(cc, signed, x, y));
            block(&mut f, vec![Inst::INot(U64, y, x), Inst::ICmp(cc, signed, c, x, y)], Term::BranchCmp(cmp, 1, 2));
        }
        block(&mut f, vec![Inst::IBinI(IOp::Add, U64, r, c, 5)], Term::Ret1(r));
        block(&mut f, vec![], Term::Ret1(c));
        for flags in [&[][..], &["-cmpreuse"]] {
            let body = emit(&f, flags);
            let cmps = words(&body).iter().filter(|w| matches!(**w & 0xbf00_001f, 0xb100_001f | 0xab00_001f)).count();
            assert_eq!(cmps, if flags.is_empty() { 1 } else { 2 }, "{cc:?} {k:?} {flags:?}");
            #[cfg(target_arch = "aarch64")]
            check_word(&f, &body);
        }
    }
}

#[test]
fn masked_shift_excludes_sign_fill_and_shared_values() {
    for (ty, shift, mask, shared, fold) in [
        (U32, 3, 7, false, true), (U32, 28, 31, false, false), (U64, 13, 31, false, true),
        (I64, 50, 127, false, true), (I64, 62, 7, false, false), (U64, 9, 7, true, false), (U64, 9, 5, false, false),
    ] {
        let mut f = Func::new("masked_shift".into(), 0);
        let [a, t, d] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([a]);
        f.push_ret(Cls::I);
        let mut ops = vec![Inst::IBinI(IOp::Shr, ty, t, a, shift), Inst::IBinI(IOp::And, ty, d, t, mask)];
        if shared { ops.push(Inst::IBin(IOp::Xor, U64, d, d, t)); }
        block(&mut f, ops, Term::Ret1(d));
        for opt in [&[][..], &["-armfold"]] {
            let body = emit(&f, opt);
            let field = 0xd340_0000 | (shift as u32) << 16 | (shift as u32 + mask.count_ones() - 1) << 10;
            assert_eq!(words(&body).iter().any(|w| w & 0xffff_fc00 == field), fold && opt.is_empty(), "{ty:?} {shift} {mask}");
            #[cfg(target_arch = "aarch64")]
            {
                let code = crate::exec::Code::new(&body.code).unwrap();
                // SAFETY: this standalone leaf takes and returns a word.
                let run: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                for v in [0, 0x8180_9234_8a70_8012, u64::MAX] {
                    let x = if ty == U32 { v as u32 as u64 } else { v };
                    let r = if ty.signed { ((x as i64) >> shift) as u64 } else { x >> shift };
                    assert_eq!(run(x), (r & mask as u64) ^ if shared { r } else { 0 });
                }
            }
        }
    }
}

#[test]
fn sign_bit_branch_or_threaded_join() {
    for (cond, k) in [(Cond::Ge, 0), (Cond::Lt, 0), (Cond::Gt, -1), (Cond::Le, -1), (Cond::Gt, 0)] {
        for join in [true, false] {
            let mut f = Func::new("sign".into(), 0);
            let [a, b] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.set_params([a, b]);
            f.push_ret(Cls::I);
            let cmp = f.ops.new_cmp(Cmp::K(cond, true, a, k));
            block(&mut f, vec![], Term::BranchCmp(cmp, 1, 2));
            block(&mut f, vec![], if join { Term::Jump(2) } else { Term::Ret1(a) });
            block(&mut f, vec![], Term::Ret1(b));
            for opt in [&[][..], &["-armfold", "-joinbr"]] {
                let body = emit(&f, opt);
                let sign = words(&body).iter().any(|w| w & 0xfef8_0000 == 0xb6f8_0000);
                assert_eq!(sign, !join && opt.is_empty() && (cond, k) != (Cond::Gt, 0));
                if join && opt.is_empty() {
                    assert!(!words(&body).iter().any(|w| w & 0xff00_0010 == 0x5400_0000));
                }
                #[cfg(target_arch = "aarch64")]
                {
                    let code = crate::exec::Code::new(&body.code).unwrap();
                    // SAFETY: two signed arguments, one signed result, no external references.
                    let run: extern "C" fn(i64, i64) -> i64 = unsafe { std::mem::transmute(code.ptr()) };
                    for x in [i64::MIN, -1, 0, 1, i64::MAX] {
                        let yes = match cond { Cond::Lt => x < k, Cond::Ge => x >= k, Cond::Gt => x > k, _ => x <= k };
                        assert_eq!(run(x, 9), if yes && !join { x } else { 9 });
                    }
                }
            }
        }
    }
}

#[test]
fn scheduled_pairs_preserve_width_and_extension() {
    for (width, lo, hi, pair) in [(4, true, true, 0x6940_0000), (4, true, false, 0), (8, false, true, 0xa940_0000), (8, false, false, 0xa940_0000)] {
        let mut f = Func::new("pair".into(), 0);
        let [p, a, b, t, d] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([p]);
        f.push_ret(Cls::I);
        block(&mut f, vec![
            Inst::Load(Mem::Int(width, lo), a, p, 0),
            Inst::IBinI(IOp::Xor, U64, t, a, 17),
            Inst::Load(Mem::Int(width, hi), b, p, width as i32),
            Inst::IBin(IOp::Add, U64, d, b, t),
        ], Term::Ret1(d));
        for opt in [&[][..], &["-sched"], &["-armfold"]] {
            let body = emit(&f, opt);
            let ops = words(&body);
            let found = ops.iter().any(|w| matches!(w & 0xffc0_0000, 0x2940_0000 | 0x6940_0000 | 0xa940_0000));
            let expect = pair != 0 && (opt.is_empty() || opt == ["-armfold"] && width == 8 && lo == hi);
            assert_eq!(found, expect, "{width} {lo} {hi} {opt:?}: {ops:x?}");
            if expect { assert!(ops.iter().any(|w| w & 0xffc0_0000 == pair)); }
            #[cfg(target_arch = "aarch64")]
            {
                let data = [0x8000_0001_ffff_fffeu64, 55];
                let code = crate::exec::Code::new(&body.code).unwrap();
                // SAFETY: the two consecutive reads fit in data and are naturally aligned.
                let run: extern "C" fn(*const u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                let (x, y) = if width == 8 { (data[0], data[1]) } else { (-2i64 as u64, if hi { 0x8000_0001u32 as i32 as u64 } else { 0x8000_0001 }) };
                assert_eq!(run(data.as_ptr()), (x ^ 17).wrapping_add(y));
            }
        }
    }
}

#[test]
fn schedule_respects_aliases_registers_and_positions() {
    let [p, x, y, t] = [VReg(0), VReg(1), VReg(2), VReg(3)];
    let m = Mem::Int(8, false);
    let order = |store, gap| {
        let mut f = Func::new("order".into(), 0);
        let insts = if store {
            vec![Inst::Store(m, p, 0, x), gap, Inst::Store(m, p, 8, y)]
        } else {
            vec![Inst::Load(m, x, p, 0), gap, Inst::Load(m, y, p, 8)]
        };
        block(&mut f, insts, Term::Ret0);
        f.blocks.at_mut(0).set_all_pos(vec![1, 2, 3]);
        let mut cur = std::borrow::Cow::Borrowed(&f);
        schedule_pairs_cow(&mut cur, false, true, true);
        cur.blocks.pos(0).to_vec()
    };
    assert_eq!(order(false, Inst::Mov(t, x)), [1, 3, 2]);
    assert_eq!(order(true, Inst::Mov(t, x)), [2, 1, 3]);
    assert_eq!(order(false, Inst::Mov(y, t)), [1, 2, 3]);
    assert_eq!(order(false, Inst::Mov(t, y)), [1, 2, 3]);
    assert_eq!(order(true, Inst::Mov(x, t)), [1, 2, 3]);
    assert_eq!(order(true, Inst::Load(m, t, p, 0)), [1, 2, 3]);
    for store in [true, false] {
        for gap in [Inst::Mov(p, t), Inst::Store(m, p, 8, x), Inst::Fence(AtomOrd::SeqCst, false),
            Inst::AtomicLoad(m, AtomOrd::Volatile, t, p), Inst::AtomicLoad(m, AtomOrd::Acquire, t, p), OpPool::default().call(Callee::Fn(1), [], [])] {
            assert_eq!(order(store, gap), [1, 2, 3]);
        }
    }
}

#[test]
fn mixed_word_stores_pair_only_across_values() {
    let mut f = Func::new("word_stores".into(), 0);
    let [p, a, b] = std::array::from_fn(|_| f.vreg(Cls::I));
    f.set_params([p, a]);
    block(&mut f, vec![
        Inst::Store(Mem::Int(4, false), p, 4, a),
        Inst::IBinI(IOp::Add, U64, b, a, 1),
        Inst::Store(Mem::Int(4, true), p, 0, b),
    ], Term::Ret0);
    for opt in [&[][..], &["-sched"], &["-armfold"]] {
        let body = emit(&f, opt);
        assert_eq!(words(&body).iter().any(|w| w & 0xffc0_0000 == 0x2900_0000), opt.is_empty());
        #[cfg(target_arch = "aarch64")]
        {
            let mut data = [0u32, 0, 5];
            let code = crate::exec::Code::new(&body.code).unwrap();
            // SAFETY: the two word stores are aligned and in bounds of data.
            let run: extern "C" fn(*mut u32, u64) = unsafe { std::mem::transmute(code.ptr()) };
            run(data.as_mut_ptr(), 0x1234_8000_fffe);
            assert_eq!(data, [0x8000_ffff, 0x8000_fffe, 5]);
        }
    }
}
