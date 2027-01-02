mod isel_sched {
    use super::*;

    #[test]
    fn switch_tables_after_branch_relaxation() {
        let mut f = Func::new("two_switches".into(), 0);
        let [key, out] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.params.push(key.into());
        f.push_ret(Cls::I);
        for _ in 0..5 { f.block(); }
        for (i, min, targets, default) in [(0, -2, vec![2, 3, 4], 1), (1, 5, vec![4, 2, 3, 2], 3)] {
            f.blocks[i].term = Term::Switch(key, f.ops.new_switch(SwitchTable::new(min, targets, default)));
        }
        for i in 2..5 {
            f.blocks.at_mut(i).push(Inst::Iconst(out, i as i64), 0);
            f.blocks[i].term = Term::Ret1(out);
        }
        f.verify().unwrap();
        for inline in [false, true] {
            let mut options = relax_session::Options::default();
            if inline { options.opt.push("-jtpool".into()); }
            for mode in [BranchMode::Plain, BranchMode::TwoPass, BranchMode::Compact] {
                let body = compile_freq_with(&options, &f, &Env::standalone(true), None, Dispatch::Legacy, None,
                    |g, _| g.emit_passes(&options, mode)).unwrap();
                let code = &body.code[..body.text_len as usize];
                let mut start = code.len() - 7 * 4;
                let mut tables = code.windows(3).enumerate().filter(|(_, w)| *w == [0x4c, 0x8d, 0x1d]);
                for n in [3, 4] {
                    let end = tables.next().unwrap().0 + 7;
                    let disp = i32::from_le_bytes(code[end - 4..end].try_into().unwrap());
                    assert_eq!(end + disp as usize, if inline { end + 10 } else { start });
                    if !inline { assert_eq!(start % 4, 0); }
                    start += n * 4;
                }
                #[cfg(all(target_arch = "x86_64", unix))]
                {
                    let mem = crate::exec::Code::new(&body.code).unwrap();
                    // SAFETY: this leaf takes and returns a word.
                    let run: extern "sysv64" fn(i64) -> i64 = unsafe { std::mem::transmute(mem.ptr()) };
                    for k in -4..11 {
                        assert_eq!(run(k), match k { -2 | 6 | 8 => 2, 0 | 5 => 4, _ => 3 });
                    }
                }
            }
        }
    }

    #[test]
    fn loop_alignment_for_call_headers() {
        for call in [true, false] {
            let mut f = Func::new("countdown".into(), 0);
            let [n, fp] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.set_params([n, fp]);
            f.push_ret(Cls::I);
            for _ in 0..3 { f.block(); }
            f.blocks[0].term = Term::Jump(1);
            let mut b = f.blocks.at_mut(1);
            if call { b.push(f.ops.call(Callee::Indirect(fp), [n], [n]), 0); }
            b.push(Inst::IBinI(IOp::Sub, U64, n, n, 1), 0);
            b.term = Term::Branch(n, 1, 2);
            f.blocks[2].term = Term::Ret1(n);
            f.verify().unwrap();
            for off in [false, true] {
                let mut options = relax_session::Options::default();
                if off { options.opt.push("-callpad".into()); }
                compile_freq_with(&options, &f, &Env::standalone(true), Some(&[1., 16., 1.]), Dispatch::Legacy, None, |g, _| {
                    let (reach, align) = g.prepare(&options);
                    assert_eq!(align[1], off || !call);
                    g.emit_body(&options, &reach, &align);
                }).unwrap();
            }
        }
    }

    #[test]
    fn field_extract_keeps_shared_shifts_and_sign_fill() {
        let inputs = [(0, 0, 0), (u64::MAX, 0, 0), (0x1234_5678_89ab_cdef, 0, 0), (1 << 63, 0, 0)];
        let bmi = detect_cpu(&Default::default()).bmi1;
        for (shift, mask, shared) in [(6, 1, false), (8, 255, false), (32, 511, false), (60, 255, false), (9, 5, false), (8, 255, true)] {
            for flags in [&[][..], &["-bextr"]] {
                let (m, got) = idiom(flags, |f, [a, _, _]| {
                    let [s, d, r] = std::array::from_fn(|_| f.vreg(Cls::I));
                    let field = if mask == 255 {
                        Inst::Conv(Conv::IntToInt(IntTy { bits: 8, signed: false }), d, s)
                    } else {
                        Inst::IBinI(IOp::And, U64, d, s, mask)
                    };
                    let mut ops = vec![Inst::IBinI(IOp::Shr, I64, s, a, shift), field];
                    ops.push(Inst::IBin(IOp::Xor, U64, r, d, if shared { s } else { a }));
                    (ops, r)
                }, &inputs);
                let folded = bmi && flags.is_empty() && !shared && shift != 60 && mask != 5;
                assert_eq!(count(&m, "bextr"), usize::from(folded), "{shift} {mask} {shared} {m:?}");
                for (&(a, _, _), v) in inputs.iter().zip(got) {
                    let s = ((a as i64) >> shift) as u64;
                    assert_eq!(v, (s & mask as u64) ^ if shared { s } else { a });
                }
            }
        }
    }

    #[cfg(all(target_arch = "x86_64", unix))]
    #[test]
    fn repeated_wide_literals_preserve_operand_order() {
        use crate::rir_eval::{eval, Arg, EvalInput, EvalOutcome, Val};
        for op in [IOp::Add, IOp::Sub, IOp::And, IOp::Or, IOp::Xor, IOp::Mul] {
            let mut f = Func::new("wide_literal".into(), 0);
            let [x, c, r, left, right] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.params.push(x.into());
            f.push_ret(Cls::I);
            f.block();
            let k = 0x8123_4567_0000_0001u64;
            let mut insts = vec![Inst::Iconst(c, k as i64)];
            let live: Vec<_> = (1..=20).map(|i| {
                let t = f.vreg(Cls::I);
                insts.push(Inst::IBinI(IOp::Add, U64, t, x, i));
                t
            }).collect();
            insts.extend([Inst::IBin(op, U64, r, x, c), Inst::ICmp(Cond::Lt, false, left, c, x),
                Inst::ICmp(Cond::Lt, true, right, x, c), Inst::IBin(IOp::Add, U64, r, r, left),
                Inst::IBin(IOp::Sub, U64, r, r, right)]);
            for op in [IOp::Xor, IOp::Add, IOp::Xor] {
                for &t in &live { insts.push(Inst::IBin(op, U64, r, r, t)); }
            }
            f.blocks.at_mut(0).set_insts(insts, 0);
            f.blocks[0].term = Term::Ret1(r);
            f.verify().unwrap();
            for off in [false, true] {
                let mut options = relax_session::Options { no_windows: true, ..Default::default() };
                options.opt.push("+checkra".into());
                if off { options.opt.push("-ipool".into()); }
                let body = compile(&options, &f, &Env::standalone(true)).unwrap();
                let text = &body.code[..body.text_len as usize];
                let ops = crate::asm::dis_x64::decode(text, 0);
                let refs: Vec<_> = ops.iter().filter_map(|i| i.pc_ref).collect();
                assert_eq!(refs, vec![text.len() as u64 - 8; if off { 0 } else { 3 }], "{op:?} {off}");
                let code = crate::exec::Code::new(text).unwrap();
                // SAFETY: this leaf takes and returns a word and reads only its own literals.
                let run: extern "sysv64" fn(u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                for x in [0, k - 1, k, k + 1, u64::MAX] {
                    let input = EvalInput { args: vec![Arg::I(x)], ..Default::default() };
                    let EvalOutcome::Return(vals, _) = eval(&f, &input) else { unreachable!() };
                    assert_eq!(vals, [Val::I(run(x))], "{op:?} {off} {x}");
                }
            }
        }
    }

    #[cfg(all(target_arch = "x86_64", unix))]
    #[test]
    fn memory_shifts_match_eval_and_keep_bit_test_operands() {
        use crate::rir_eval::{eval, Arg, EvalInput, EvalOutcome, Val};
        let cpu = detect_cpu(&relax_session::Options::default());
        let mut seed = 0xfe32_7884_861d_921bu64;
        for (ty, op) in [(U64, IOp::Shl), (U64, IOp::Shr), (I64, IOp::Shr), (U32, IOp::Shl), (U32, IOp::Shr)] {
            for (indexed, shared, bit) in [(true, false, false), (false, false, false), (true, true, false), (true, false, true)] {
                if bit && (ty != U64 || op != IOp::Shr) { continue; }
                let mut f = Func::new("memory_shift".into(), 0);
                let [p, i, count, x, r, d] = std::array::from_fn(|_| f.vreg(Cls::I));
                f.set_params([p, i, count]);
                f.push_ret(Cls::I);
                f.block();
                let mem = Mem::Int(ty.bits / 8, ty.signed);
                let load = if indexed { Inst::LoadX(mem, x, p, i, 3, 0) } else { Inst::Load(mem, x, p, 8) };
                let mut ops = vec![load, Inst::IBin(op, ty, r, x, count)];
                f.blocks[0].term = if bit {
                    ops.push(Inst::IBinI(IOp::And, U64, d, r, 1));
                    f.block();
                    f.block();
                    f.blocks[1].term = Term::Ret1(i);
                    f.blocks[2].term = Term::Ret1(count);
                    Term::Branch(d, 1, 2)
                } else if shared {
                    ops.push(Inst::IBin(IOp::Xor, ty, d, r, x));
                    Term::Ret1(d)
                } else { Term::Ret1(r) };
                f.blocks.at_mut(0).set_insts(ops, 0);
                f.verify().unwrap();
                for off in [false, true] {
                    let mut options = relax_session::Options::default();
                    options.cpu = cpu;
                    options.opt.push("+checkra".into());
                    if bit { options.opt.push("-lateif".into()); }
                    if off { options.opt.push("-memshift".into()); }
                    let body = compile(&options, &f, &Env::standalone(true)).unwrap();
                    let ops = crate::asm::dis_x64::decode(&body.code[..body.text_len as usize], 0);
                    let folded = ops.iter().any(|i| matches!(i.mnem.as_str(), "shlx" | "sarx" | "shrx") && i.ops.contains('['));
                    assert_eq!(folded, !off && host_bmi2(&options) && !shared && !bit, "{ty:?} {op:?} {indexed}");
                    if bit { assert!(ops.iter().any(|i| i.mnem == "bt")); }
                    let code = crate::exec::Code::new(&body.code).unwrap();
                    // SAFETY: the three word arguments address a live two-word buffer at byte eight.
                    let run: extern "sysv64" fn(*const u64, u64, u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                    for n in 0..=127 {
                        seed ^= seed << 13;
                        seed ^= seed >> 7;
                        seed ^= seed << 17;
                        let data = [0, seed];
                        let n = if ty == U32 { n & 31 } else { n };
                        let input = EvalInput {
                            args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::I(1), Arg::I(n)],
                            bufs: vec![[0u64.to_le_bytes(), seed.to_le_bytes()].concat()], ..Default::default()
                        };
                        let EvalOutcome::Return(vals, _) = eval(&f, &input) else { unreachable!() };
                        assert_eq!(vals, [Val::I(run(data.as_ptr(), 1, n))], "{ty:?} {op:?} {n}");
                    }
                }
            }
        }
    }

    #[cfg(all(target_arch = "x86_64", unix))]
    #[test]
    fn high_word_comparisons_require_zero_extension_and_unsigned_order() {
        use crate::rir_eval::{eval, Arg, EvalInput, EvalOutcome, Val};
        let mut seed = 0x9345_791e_984a_471bu64;
        for (cc, signed, narrow) in [(Cond::Eq, true, true), (Cond::Ne, false, true), (Cond::Lt, false, true),
            (Cond::Gt, true, true), (Cond::Eq, false, false)] {
            for k in [0x8000_0000, 0xffff_ff7f, 0xffff_ff80, 0xffff_ffff] {
                let mut f = Func::new("word_cmp".into(), 0);
                let [x, a, b, c, r] = std::array::from_fn(|_| f.vreg(Cls::I));
                f.params.push(x.into());
                f.push_ret(Cls::I);
                for _ in 0..3 { f.block(); }
                let def = if narrow { Inst::IBinI(IOp::And, U64, a, x, 0xffff_ffff) } else { Inst::Mov(a, x) };
                // Keep more than a register file live across the comparison.
                // The allocator can then rematerialize the long-lived constant.
                f.blocks.at_mut(0).push(Inst::Iconst(b, k), 0);
                let live: Vec<_> = (1..=16).map(|i| {
                    let t = f.vreg(Cls::I);
                    f.blocks.at_mut(0).push(Inst::IBinI(IOp::Add, U64, t, x, i), 0);
                    t
                }).collect();
                f.blocks.at_mut(0).extend([def, Inst::ICmp(cc, signed, c, a, b)], 0);
                f.blocks[0].term = Term::BranchCmp(f.ops.new_cmp(Cmp::R(cc, signed, a, b)), 1, 2);
                f.blocks.at_mut(1).push(Inst::IBinI(IOp::Add, U64, r, c, 5), 0);
                for t in live {
                    f.blocks.at_mut(1).push(Inst::IBin(IOp::Xor, U64, r, r, t), 0);
                }
                f.blocks[1].term = Term::Ret1(r);
                f.blocks[2].term = Term::Ret1(c);
                f.verify().unwrap();
                for flags in [&[][..], &["-u32cmp"], &["-zeroabove"]] {
                    let mut options = relax_session::Options::default();
                    options.opt.push("+checkra".into());
                    options.opt.extend(flags.iter().map(|s| s.to_string()));
                    let body = compile(&options, &f, &Env::standalone(true)).unwrap();
                    let ops = crate::asm::dis_x64::decode(&body.code[..body.text_len as usize], 0);
                    let imm = ops.iter().any(|i| i.mnem == "cmp" && i.ops.rsplit_once(',')
                        .is_some_and(|(_, rhs)| rhs.trim_start().trim_start_matches('-').starts_with("0x")));
                    assert_eq!(imm, flags.is_empty() && narrow && (!signed || cc == Cond::Eq), "{cc:?} {k} {flags:?}");
                    let code = crate::exec::Code::new(&body.code).unwrap();
                    // SAFETY: the standalone leaf takes and returns a single word.
                    let run: extern "sysv64" fn(u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                    let edges = [0, 1, k - 1, k, k + 1, k + (1 << 32), i64::MIN, -1];
                    for x in edges.into_iter().chain((0..32).map(|_| {
                        seed ^= seed << 13;
                        seed ^= seed >> 7;
                        seed ^= seed << 17;
                        seed as i64
                    })) {
                        let input = EvalInput { args: vec![Arg::I(x as u64)], ..Default::default() };
                        let EvalOutcome::Return(vals, _) = eval(&f, &input) else { unreachable!() };
                        assert_eq!(vals, [Val::I(run(x as u64))], "{cc:?} {k} {x} {flags:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn scaled_sums_and_displacements() {
        let inputs = [(0, 0, 0), (u64::MAX, 1, 0), (0xffff_ffff, 0x8000_0000, 0), (1 << 63, 2, 0)];
        for it in [W64, U32] {
            let mask = u64::MAX >> (64 - it.bits);
            for opt in [&[][..], &["-lea"]] {
                for shift in 1..=4 {
                    let (m, got) = idiom(opt, |f, [a, b, _]| {
                        let [x, r] = std::array::from_fn(|_| f.vreg(Cls::I));
                        (vec![Inst::IBinI(IOp::Shl, it, x, a, shift), Inst::IBin(IOp::Add, it, r, b, x)], r)
                    }, &inputs);
                    if opt.is_empty() && shift <= 3 {
                        assert_eq!((count(&m, "lea"), count(&m, "shl")), (1, 0), "{m:?}");
                    }
                    for (&(a, b, _), v) in inputs.iter().zip(got) {
                        assert_eq!(v, (a << shift).wrapping_add(b) & mask);
                    }
                }
                for k in [-129, 127, 128, i32::MIN as i64, 1 << 34] {
                    let (m, got) = idiom(opt, |f, [a, b, _]| {
                        let [x, r] = std::array::from_fn(|_| f.vreg(Cls::I));
                        (vec![Inst::IBin(IOp::Add, it, x, a, b), Inst::IBinI(IOp::Sub, it, r, x, k)], r)
                    }, &inputs);
                    if opt.is_empty() && k == 127 {
                        assert_eq!((count(&m, "lea"), count(&m, "sub")), (1, 0), "{m:?}");
                    }
                    for (&(a, b, _), v) in inputs.iter().zip(got) {
                        assert_eq!(v, a.wrapping_add(b).wrapping_sub(k as u64) & mask);
                    }
                }
            }
        }
    }

    #[test]
    fn compact_multiply_sign_extends_only_a_fitting_byte() {
        for k in [-129, -128, -1, 56, 127, 128, 255] {
            let mut a = Asm::default();
            a.imul_imm(true, R11, R10, k, true);
            assert_eq!(a.b.len(), if (-128..128).contains(&k) { 4 } else { 7 });
            for it in [U32, W64, IntTy { bits: 32, signed: true }] {
                let (_, got) = idiom(&[], |f, [x, _, _]| {
                    let y = f.vreg(Cls::I);
                    (vec![Inst::IBinI(IOp::Mul, it, y, x, k as i64)], y)
                }, &[(0x7fff_fffd, 0, 0)]);
                let p = 0x7fff_fffdi64 * k as i64;
                for v in got {
                    assert_eq!(v, if it == U32 { p as u32 as u64 } else if it.signed { p as i32 as u64 } else { p as u64 });
                }
            }
        }
    }

    #[test]
    fn register_memory_alu_and_shared_load() {
        let data = [11u64, 0x8000_0001_ffff_fffd];
        let inputs = [(0xffff_ffff_ffff_ffff, data.as_ptr() as u64, 1), (2, data.as_ptr() as u64, 1)];
        let mut folded = 0;
        for it in [U32, W64] {
            for op in [IOp::Add, IOp::Sub, IOp::And, IOp::Or, IOp::Xor, IOp::Mul] {
                for indexed in [true, false] {
                    let make = |f: &mut Func, [a, p, idx]: [VReg; 3]| {
                        let x = f.vreg(Cls::I);
                        let mem = Mem::Int(it.bits / 8, true);
                        let load = if indexed { Inst::LoadX(mem, x, p, idx, 3, 0) } else { Inst::Load(mem, x, p, 8) };
                        (vec![load, Inst::IBin(op, it, a, a, x)], a)
                    };
                    let (m, got) = idiom(&[], make, &inputs);
                    let (old, reference) = idiom(&["-memalu"], make, &inputs);
                    folded += usize::from(m.len() < old.len());
                    assert_eq!(got, reference, "{op:?} {it:?} {m:?}");
                    for (&(a, _, _), v) in inputs.iter().zip(got) {
                        let x = data[1];
                        let result = match op {
                            IOp::Add => a.wrapping_add(x),
                            IOp::Sub => a.wrapping_sub(x),
                            IOp::And => a & x,
                            IOp::Or => a | x,
                            IOp::Xor => a ^ x,
                            _ => a.wrapping_mul(x),
                        };
                        assert_eq!(v, result & (u64::MAX >> (64 - it.bits)));
                    }
                }
            }
        }
        assert!(folded > 0);
        for flags in [&[][..], &["-zeroflags"]] {
            let (m, got) = idiom(flags, |f, [a, p, _]| {
                let [x, z] = std::array::from_fn(|_| f.vreg(Cls::I));
                (vec![
                    Inst::Load(Mem::Int(8, false), x, p, 8),
                    Inst::IBin(IOp::Xor, W64, a, a, x),
                    Inst::ICmpI(Cond::Eq, false, z, a, 0),
                ], z)
            }, &[(data[1], data.as_ptr() as u64, 0), inputs[1]]);
            assert_eq!(count(&m, "test"), usize::from(!flags.is_empty()), "{m:?}");
            for (v, want) in got.into_iter().zip([1, 0]) { assert_eq!(v, want); }
        }
        let (_, got) = idiom(&[], |f, [a, p, _]| {
            let [x, y, z] = std::array::from_fn(|_| f.vreg(Cls::I));
            (vec![Inst::Load(Mem::Int(8, false), x, p, 8), Inst::IBin(IOp::Sub, W64, y, x, a), Inst::IBin(IOp::Xor, W64, z, y, x)], z)
        }, &inputs);
        for (&(a, _, _), v) in inputs.iter().zip(got) {
            assert_eq!(v, data[1].wrapping_sub(a) ^ data[1]);
        }
    }

    #[cfg(all(target_arch = "x86_64", unix))]
    #[test]
    fn float_stores_preserve_bits_and_neighbours() {
        for (mem, bits) in [(Mem::F32, 0x8000_0000), (Mem::F32, 0x7fc1_2345), (Mem::F64, 0), (Mem::F64, u64::MAX), (Mem::F64, 1 << 63)] {
            let wide = mem == Mem::F64;
            let mut data = [0x33u64, u64::MAX, 0x55];
            for opt in [&[][..], &["-fstore"]] {
                data[1] = 0xaaaa_aaaa_5555_5555;
                let (m, _) = idiom(opt, |f, [p, i, _]| {
                    let x = f.vreg(if wide { Cls::F64 } else { Cls::F32 });
                    let store = if wide { Inst::Store(mem, p, 8, x) } else { Inst::StoreX(mem, p, i, 3, 0, x) };
                    (vec![Inst::Fconst(x, bits, wide), store], p)
                }, &[(data.as_mut_ptr() as u64, 1, 0)]);
                assert_eq!(data, [0x33, if wide { bits } else { 0xaaaa_aaaa_0000_0000 | bits }, 0x55], "{m:?}");
                if opt.is_empty() && !wide {
                    assert!(!m.iter().any(|op| op.ends_with("movss")), "{m:?}");
                }
            }
        }
    }

    #[test]
    fn mask_branch_and_threaded_join() {
        for mask in [1, 0x80, 255, 256, -1] {
            for join in [true, false] {
                let mut f = Func::new("mask".into(), 0);
                let [a, b, t] = std::array::from_fn(|_| f.vreg(Cls::I));
                f.set_params([a, b]);
                f.push_ret(Cls::I);
                for _ in 0..3 { f.block(); }
                f.blocks.at_mut(0).push(Inst::IBinI(IOp::And, W64, t, a, mask), 0);
                f.blocks[0].term = Term::BranchCmp(f.ops.new_cmp(Cmp::K(Cond::Ne, false, t, 0)), 1, 2);
                f.blocks[1].term = if join { Term::Jump(2) } else { Term::Ret1(a) };
                f.blocks[2].term = Term::Ret1(b);
                f.verify().unwrap();
                for opt in [&[][..], &["-joinbr", "-xcompact"]] {
                    let mut options = relax_session::Options::default();
                    options.opt.extend(opt.iter().map(|s| s.to_string()));
                    let body = compile(&options, &f, &Env::standalone(true)).unwrap();
                    let ins = crate::asm::dis_x64::decode(&body.code[..body.text_len as usize], 0);
                    let test = ins.iter().find(|i| i.mnem == "test");
                    if join && opt.is_empty() {
                        assert!(test.is_none());
                    } else if !join {
                        assert_eq!(test.unwrap().len <= 4, opt.is_empty() && (0..256).contains(&mask));
                    }
                    #[cfg(all(target_arch = "x86_64", unix))]
                    {
                        let code = crate::exec::Code::new(&body.code).unwrap();
                        // SAFETY: two integer parameters, one integer result, no external references.
                        let run: extern "sysv64" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                        for x in [0, 1, 0x80, 0x100, 1 << 63] {
                            assert_eq!(run(x, 9), if !join && x & mask as u64 != 0 { x } else { 9 });
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn load_use_gap_keeps_dependencies_and_source_positions() {
        let [p, i, a, r, d] = [VReg(0), VReg(1), VReg(2), VReg(3), VReg(4)];
        let order = |prev| {
            let mut f = Func::new("order".into(), 0);
            f.block();
            f.blocks.at_mut(0).replace(&vec![prev, Inst::LoadX(Mem::Int(1, false), d, p, i, 0, 0), Inst::IBinI(IOp::Shr, W64, r, d, 3)], &vec![1, 2, 3]);
            let mut cur = std::borrow::Cow::Borrowed(&f);
            schedule_loads_cow(&mut cur);
            cur.blocks.pos(0).to_vec()
        };
        assert_eq!(order(Inst::IBinI(IOp::Add, W64, a, a, 1)), [2, 1, 3]);
        for out in [p, i, d] {
            assert_eq!(order(Inst::IBinI(IOp::Add, W64, out, a, 1)), [1, 2, 3]);
        }
        assert_eq!(order(Inst::IBin(IOp::Xor, W64, a, a, d)), [1, 2, 3]);
        assert_eq!(order(Inst::Store(Mem::Int(1, false), p, 0, a)), [1, 2, 3]);
    }

    #[test]
    fn shifted_add_preserves_the_carry_out() {
        let inputs = [(1, u64::MAX, 8), (0, u64::MAX, 9), (u64::MAX, 4, u64::MAX), (1 << 62, 1, 0)];
        for flags in [&[][..], &["-lea", "-adc"]] {
            let (m, got) = idiom(flags, |f, [a, b, hi]| {
                let [t, lo, carry, r] = std::array::from_fn(|_| f.vreg(Cls::I));
                (vec![
                    Inst::IBinI(IOp::Shl, W64, t, a, 2),
                    Inst::IBin(IOp::Add, W64, lo, t, b),
                    Inst::ICmp(Cond::Lt, false, carry, lo, b),
                    Inst::IBin(IOp::Add, W64, r, hi, carry),
                ], r)
            }, &inputs);
            if flags.is_empty() {
                assert_eq!((count(&m, "add"), count(&m, "adc")), (1, 1), "{m:?}");
            }
            for (&(a, b, hi), result) in inputs.iter().zip(got) {
                let (_, carry) = (a << 2).overflowing_add(b);
                assert_eq!(result, hi.wrapping_add(u64::from(carry)));
            }
        }
    }

    #[cfg(all(target_arch = "x86_64", unix))]
    #[test]
    fn checked_shifted_sum_takes_the_signed_overflow_edge() {
        let mut f = Func::new("checked".into(), 0);
        let [a, b, t, r] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([a, b]);
        f.push_ret(Cls::I);
        for _ in 0..3 { f.block(); }
        f.blocks.at_mut(0).replace(&vec![Inst::IBinI(IOp::Shl, I64, t, a, 1), Inst::IBin(IOp::Add, I64, r, b, t)], &vec![0, 0]);
        f.blocks[0].term = Term::BranchCmp(f.ops.new_cmp(Cmp::O(IOp::Add, I64, b, t)), 1, 2);
        f.blocks[1].term = Term::Ret1(b);
        f.blocks[2].term = Term::Ret1(r);
        let body = compile(&Default::default(), &f, &Env::standalone(true)).unwrap();
        let code = crate::exec::Code::new(&body.code).unwrap();
        // SAFETY: two signed integer arguments, one integer result and no external references.
        let run: extern "sysv64" fn(i64, i64) -> i64 = unsafe { std::mem::transmute(code.ptr()) };
        for (x, y) in [(1, i64::MAX), (-1, i64::MIN), (3, -2), (i64::MAX, 0)] {
            assert_eq!(run(x, y), y.checked_add(x << 1).unwrap_or(y));
        }
    }
}
