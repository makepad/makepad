// Shared by the native emitters. fast() requires try_compile to take the body,
// regular() disables fastbase, and each result is also checked against Rust.
mod diff_fast {
    use super::*;
    use crate::dbgloc::{self, Home, VarKind};

    fn debug_table(body: &Compiled) -> Option<dbgloc::Table> {
        let bytes = dbgloc::from_pc_entries(body.pc_map.iter().copied());
        if !dbgloc::on() {
            assert!(bytes.is_empty());
            return None;
        }
        Some(dbgloc::decode(&bytes).unwrap())
    }

    fn call_site<'a>(body: &Compiled, table: &'a dbgloc::Table, slot: u32) -> &'a [(u32, u32, Home)] {
        let call = body.relocs.iter().find(|r| r.target == Reloc::Call(slot)).unwrap();
        assert!(matches!(call.kind, RelocKind::X64Branch32 | RelocKind::A64Branch26));
        table.site(call.at + 4).expect("return PC just after the call field")
    }

    #[test]
    fn source_positions_form_contiguous_pc_ranges() {
        let mut f = base("pc_ranges");
        let [x, a, b, c] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.params.push(x.into());
        f.push_ret(Cls::I);
        let block = fill(&mut f, vec![
            Inst::IBinI(IOp::Add, U64, a, x, 7),
            Inst::IBinI(IOp::Xor, U64, b, a, 17),
            Inst::IBinI(IOp::Add, U64, c, b, 7),
        ], Term::Ret1(c)) as usize;
        f.blocks.at_mut(block).set_all_pos(vec![19, 19, 31]);
        f.blocks.set_term_pos(block, 31);
        let env = Env::standalone(false);
        for (streaming, body) in [(true, fast(&f, &env)), (false, regular(&f, &env))] {
            let mut rows = body.pc_map;
            if streaming { assert_eq!(rows.len(), 2); }
            rows.dedup_by_key(|r| r.1);
            assert_eq!(rows.iter().map(|r| r.1).collect::<Vec<_>>(), [19, 31]);
            assert!(rows[0].0 < rows[1].0 && rows[1].0 < body.text_len);
        }
    }

    #[test]
    fn debug_homes_at_the_final_call_pc() {
        let mut f = base("debug_homes");
        let [x, p, unused, k, v, sum, r] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.params.push(x.into());
        f.push_ret(Cls::I);
        let slot = f.slot(16, 8);
        let elided = f.slot(8, 8);
        let word = Mem::Int(8, false);
        let value = 0x1_0000_0017;
        // A short branch changes the call's offset during x64 branch relaxation.
        fill(&mut f, vec![], Term::Branch(x, 1, 2));
        let call = f.ops.call(Callee::Fn(7), [], []);
        fill(&mut f, vec![
            Inst::SlotAddr(p, slot), Inst::SlotAddr(unused, elided), Inst::Iconst(k, value),
            Inst::Store(word, p, 0, x), Inst::Store(word, p, 8, k),
            call,
            Inst::Load(word, v, p, 0), Inst::IBin(IOp::Add, U64, sum, x, k), Inst::IBin(IOp::Add, U64, r, sum, v),
        ], Term::Ret1(r));
        fill(&mut f, vec![], Term::Ret1(x));
        // The named slot needs real storage. An unused address must not make it appear shared.
        for (i, loc) in [DbgLoc::Slot(slot, 0), DbgLoc::Slot(slot, 8), DbgLoc::Regs(vec![x, k])].into_iter().enumerate() {
            f.aux_mut().dbg.push(DbgVar { ctx: 0, local: 10 + i as u32, loc, k: vec![] });
        }
        let env = Env { near: true, ..Env::standalone(false) };
        for (streaming, body) in [(true, fast(&f, &env)), (false, regular(&f, &env))] {
            let Some(table) = debug_table(&body) else { continue };
            let frame = split_unwind_info(&body.code).host.unwrap();
            assert!(table.vars.iter().map(|v| v.local).eq([10, 11, 12]), "{table:?}");
            let VarKind::Frame(lo) = table.vars[0].kind else { panic!("{table:?}") };
            assert!((-(frame.sp_off as i32)..=-16).contains(&lo));
            assert_eq!(table.vars[1].kind, VarKind::Frame(lo + 8));
            assert_eq!(table.vars[2].kind, VarKind::Regs(2));
            let site = call_site(&body, &table, 7);
            let &[(2, 0, input), (2, 1, constant)] = site else { panic!("{table:?}") };
            let preserved = |h| match h {
                Home::Reg(reg) => frame.saved.contains(&u32::from(reg)),
                Home::Fp(off) => (-(frame.sp_off as i32)..0).contains(&off) && !(lo..lo + 16).contains(&off),
                _ => false,
            };
            assert!(preserved(input), "{table:?}");
            assert!(constant == Home::Const(value) || !streaming && preserved(constant), "{table:?}");
        }
    }

    #[test]
    fn debug_spills_and_last_call_argument() {
        let mut f = base("debug_spills");
        let ints: [VReg; 12] = std::array::from_fn(|_| f.vreg(Cls::I));
        let float = f.vreg(Cls::F64);
        f.set_params(ints);
        f.params.push(float.into());
        f.push_ret(Cls::I);
        let sig = f.ops.new_csig(CSig {
            conv: CConv::Host, args: vec![], ret: None, n_fixed: u32::MAX,
            ret_narrow: None, unwinds: false, math: false,
        });
        // More inputs cross the C call than either ABI can keep in preserved registers.
        let mut arg = f.vreg(Cls::I);
        let mut insts = vec![
            f.ops.call(Callee::CFn(7, sig), [], []),
            Inst::Conv(Conv::FToBits(true), arg, float),
        ];
        for x in ints {
            let next = f.vreg(Cls::I);
            insts.push(Inst::IBin(IOp::Xor, U64, next, arg, x));
            arg = next;
        }
        insts.push(f.ops.call(Callee::Fn(9), [arg], []));
        fill(&mut f, insts, Term::Ret1(ints[0]));
        for (i, v) in f.param_vregs().chain([arg]).collect::<Vec<_>>().into_iter().enumerate() {
            f.aux_mut().dbg.push(DbgVar { ctx: 0, local: i as u32, loc: DbgLoc::Regs(vec![v]), k: vec![] });
        }
        let env = Env { near: true, ..Env::standalone(false) };
        for (streaming, body) in [(true, fast(&f, &env)), (false, regular(&f, &env))] {
            let Some(table) = debug_table(&body) else { continue };
            let frame = split_unwind_info(&body.code).host.unwrap();
            let site = call_site(&body, &table, 7);
            assert_eq!(site.len(), f.params.len(), "{table:?}");
            assert!(site[..ints.len()].iter().any(|r| matches!(r.2, Home::Fp(_))));
            for (i, &(var, leaf, home)) in site.iter().enumerate() {
                assert_eq!((var, leaf), (i as u32, 0));
                assert!(!site[..i].iter().any(|r| r.2 == home), "{table:?}");
                let valid = match home {
                    Home::Reg(r) => i < ints.len() && frame.saved.contains(&u32::from(r)),
                    Home::Flt(r) => i == ints.len() && frame.saved.contains(&(0x100 | u32::from(r))),
                    // (an overflow argument may stay in the caller's word above the frame record)
                    Home::Fp(off) => off % 8 == 0 && ((-(frame.sp_off as i32)..-8 * frame.saved.len() as i32).contains(&off) || streaming && (16..16 + 8 * ints.len() as i32).contains(&off)),
                    _ => false,
                };
                assert!(valid, "{table:?}");
            }
            let site = call_site(&body, &table, 9);
            let &(_, _, home) = site.iter().find(|r| r.0 == f.params.len() as u32 && r.1 == 0).unwrap();
            #[cfg(target_arch = "x86_64")]
            let arg0 = INT_ARGS[0];
            #[cfg(target_arch = "aarch64")]
            let arg0 = 0;
            let saved = matches!(home, Home::Reg(r) if frame.saved.contains(&u32::from(r)));
            assert!(home == Home::CallReg(arg0) || !streaming && saved, "{table:?}");
        }
    }

    #[test]
    fn narrow_c_invoke_uses_the_return_pc_before_extension() {
        let env = Env { near: true, ..Env::standalone(true) };
        let mut f = base("narrow_c_invoke");
        let [x, r, sum] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.params.push(x.into());
        f.push_ret(Cls::I);
        f.aux_mut().dbg.push(DbgVar { ctx: 0, local: 1, loc: DbgLoc::Regs(vec![x]), k: vec![] });
        let sig = f.ops.new_csig(CSig {
            conv: CConv::Host, args: vec![CArg::Scalar(Mem::Int(8, false))],
            ret: None, n_fixed: u32::MAX, ret_narrow: Some(IntTy { bits: 16, signed: true }),
            unwinds: true, math: false,
        });
        let call = f.ops.call(Callee::CFn(7, sig), [x], [r]);
        fill(&mut f, vec![call], Term::Invoke(1, 2));
        fill(&mut f, vec![Inst::IBin(IOp::Add, U64, sum, x, r)], Term::Ret1(sum));
        fill(&mut f, vec![], Term::Resume);
        for body in [fast(&f, &env), regular(&f, &env)] {
            let frame = crate::rir::split_unwind_info(&body.code).host.unwrap();
            let call = body.relocs.iter().find(|r| r.target == Reloc::Call(7)).unwrap();
            assert_eq!(frame.pads.len(), 1);
            let (ret, pad) = frame.pads[0];
            assert_eq!(ret, call.at + 4);
            assert!(ret < pad && pad < body.text_len);
            if let Some(table) = debug_table(&body) {
                assert!(!call_site(&body, &table, 7).is_empty());
            }
        }
    }

    #[test]
    fn scalar_c_calls() {
        extern "C" fn mix(a: u64, x: f64, b: u64) -> i16 {
            (a.wrapping_mul(3) ^ (x * 16.0) as u64 ^ b) as i16
        }
        let word = mix as *const () as u64;
        let int = CArg::Scalar(Mem::Int(8, false));
        let env = Env { near: true, ..Env::standalone(true) };
        let mut f = base("scalar_c_calls");
        let sig = f.ops.new_csig(CSig {
            conv: CConv::Host, args: vec![int.clone(), CArg::Scalar(Mem::F64), int],
            ret: None, n_fixed: u32::MAX, ret_narrow: Some(IntTy { bits: 16, signed: true }),
            unwinds: false, math: false,
        });
        let [ptr, a, b, r, sum] = std::array::from_fn(|_| f.vreg(Cls::I));
        let x = f.vreg(Cls::F64);
        f.set_params([ptr, a, b, x]);
        f.push_ret(Cls::I);
        for (callee, target) in [
            (Callee::CFn(7, sig), Some(Reloc::Call(7))),
            (Callee::CHost(Sym::new(0), sig), Some(Reloc::Sym(Sym::new(0)))),
            (Callee::CIndirect(ptr, sig), None),
        ] {
            let mut f = f.clone();
            let call = f.ops.call(callee, [b, x, a], [r]);
            fill(&mut f, vec![
                call,
                Inst::IBin(IOp::Add, U64, sum, a, r),
            ], Term::Ret1(sum));
            for mut body in [fast(&f, &env), regular(&f, &env)] {
                assert!(body.relocs.iter().map(|r| r.target).eq(target), "expected {target:?}, got {:?}", body.relocs);
                // Keep the relative call in reach with a slot thunk next to the caller.
                let at = body.code.len().next_multiple_of(8);
                crate::rir::link(&mut body.code, 0, &body.relocs, &|_| at as u64).unwrap();
                body.code.resize(at, 0);
                body.code.extend_from_slice(&thunk(&word as *const u64 as u64));
                let code = crate::exec::Code::new(&body.code).unwrap();
                // SAFETY: the four scalar parameters and result match f. The mapping and
                // thunk's target word outlive the calls, and mix matches the C signature.
                let run: extern "C" fn(u64, u64, u64, f64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                for (a, b, x) in [(31u64, 7u64, 2.25), (0, 0x8001, 0.0), (u64::MAX, 17, 7.5)] {
                    assert_eq!(run(word, a, b, x), a.wrapping_add(mix(b, x, a) as u64), "{target:?}");
                }
            }
        }
    }

    #[test]
    fn indirect_c_call_permuted_registers_and_stack() {
        let env = Env::standalone(true);
        let mut f = base("indirect_c_call");
        let [ptr, a, b, c, k, r] = std::array::from_fn(|_| f.vreg(Cls::I));
        let [x, y, z] = std::array::from_fn(|_| f.vreg(Cls::F64));
        f.set_params([ptr, a, b, c, x, y]);
        f.push_ret(Cls::I);
        let mut args = vec![CArg::Scalar(Mem::Int(8, false)); 10];
        args.resize(20, CArg::Scalar(Mem::F64));
        let sig = f.ops.new_csig(CSig {
            conv: CConv::Host, args, ret: None, n_fixed: u32::MAX,
            ret_narrow: None, unwinds: false, math: false,
        });
        // Overwrite the target's incoming register, swap both banks and pass
        // repeated sources and rebuilt constants on the stack on both hosts.
        let values = vec![c, b, a, c, b, a, c, b, a, k, y, x, y, x, y, x, y, x, y, z];
        let word = 0x0123_4567_89ab_cdef;
        let call = f.ops.call(Callee::CIndirect(ptr, sig), values, [r]);
        fill(&mut f, vec![
            Inst::Iconst(k, word as i64), Inst::Fconst(z, 17.25f64.to_bits(), true),
            call,
        ], Term::Ret1(r));
        for body in [fast(&f, &env), regular(&f, &env)] {
            let code = install(&body, &env);
            // SAFETY: the mapping outlives run. Its six inputs match f and the
            // indirect target host_many takes ten words followed by ten doubles.
            let run: extern "C" fn(u64, u64, u64, u64, f64, f64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
            for (a, b, c, x, y) in [(1, 2, 3, 0.25, 4.5), (0x1_0000_0017, 77, 42, 3.75, 29.0)] {
                let expected = host_many(c, b, a, c, b, a, c, b, a, word, y, x, y, x, y, x, y, x, y, 17.25);
                assert_eq!(run(host_many as *const () as u64, a, b, c, x, y), expected);
            }
        }
    }

    #[test]
    fn immediate_div_rem_mul_hi() {
        const OPS: [(IOp, IntTy, i64); 10] = [
            (IOp::Div, I64, -7), (IOp::Rem, I64, -7),
            (IOp::Div, U64, 37), (IOp::Rem, U64, 37),
            (IOp::Div, I32, -19), (IOp::Rem, U32, 113),
            (IOp::Rem, IntTy { bits: 16, signed: true }, -11),
            (IOp::Div, IntTy { bits: 8, signed: false }, 3),
            (IOp::MulHi, I64, -65539), (IOp::MulHi, U64, 0x7654_3210),
        ];
        let build = |immediate| {
            let mut f = base("immediate_div_rem_mul_hi");
            let [x, out] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.set_params([x, out]);
            let (mut insts, mut stores) = (Vec::new(), Vec::new());
            for (i, (op, ty, k)) in OPS.into_iter().enumerate() {
                let [a, r] = std::array::from_fn(|_| f.vreg(Cls::I));
                insts.push(Inst::Conv(Conv::IntToInt(ty), a, x));
                if immediate {
                    insts.push(Inst::IBinI(op, ty, r, a, k));
                } else {
                    // The regular x64 emitter only takes register operands for these ops.
                    let b = f.vreg(Cls::I);
                    insts.extend([Inst::Iconst(b, k), Inst::IBin(op, ty, r, a, b)]);
                }
                stores.push(Inst::Store(Mem::Int(8, false), out, i as i32 * 8, r));
            }
            insts.extend(stores); // keep results live across later fixed-register ops
            fill(&mut f, insts, Term::Ret0);
            f
        };
        let env = Env::standalone(true);
        for body in [fast(&build(true), &env), regular(&build(false), &env)] {
            let code = install(&body, &env);
            // SAFETY: f takes two integer words and writes one u64 per op to out.
            let run: extern "C" fn(u64, *mut u64) = unsafe { std::mem::transmute(code.ptr()) };
            for x in [0u64, 1, 0x1234_5678_9abc_def0, 1 << 63, u64::MAX] {
                let mut out = [0; OPS.len()];
                run(x, out.as_mut_ptr());
                for (v, (op, ty, k)) in out.into_iter().zip(OPS) {
                    let shift = 64 - ty.bits;
                    let a = if ty.signed { ((x << shift) as i64 >> shift) as i128 } else { (x << shift >> shift) as i128 };
                    let b = i128::from(k);
                    let want = match op {
                        IOp::Div => a / b,
                        IOp::Rem => a % b,
                        IOp::MulHi => (a * b) >> 64,
                        _ => unreachable!(),
                    };
                    assert_eq!(v, want as u64, "{a} {op:?} {k} ({ty:?})");
                }
            }
        }
    }

    #[test]
    fn saturated_lifetimes_and_scratch_reuse() {
        let env = Env::standalone(true);
        let mut many = base("saturated_lifetimes");
        let [x, z] = std::array::from_fn(|_| many.vreg(Cls::I));
        many.params.push(x.into());
        many.push_ret(Cls::I);
        let mut once = many.clone();
        // Wrapping byte counters would make x dead (256 uses) and z a constant (257 definitions).
        let mut insts = vec![Inst::Iconst(z, 41)];
        insts.extend((0..256).map(|_| Inst::IBin(IOp::Add, U64, z, z, x)));
        fill(&mut many, insts, Term::Ret1(z));
        fill(&mut once, vec![Inst::IBinI(IOp::Add, U64, z, x, 3)], Term::Ret1(z));

        let first = fast(&many, &env);
        let small = fast(&once, &env);
        let again = fast(&many, &env);
        assert_eq!(first.code, again.code, "reusing the same vreg IDs changed code generation");
        for (f, body, scale, bias) in [(&many, first, 256, 41), (&once, small, 1, 3)] {
            for body in [body, regular(f, &env)] {
                let code = install(&body, &env);
                // SAFETY: both bodies take and return one integer word.
                let run: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                for a in [0u64, 3, u64::MAX] {
                    assert_eq!(run(a), a.wrapping_mul(scale).wrapping_add(bias), "scale={scale}, x={a}");
                }
            }
        }
    }

    #[test]
    fn narrow_cell_store_preserves_a_live_sum() {
        let env = Env::standalone(true);
        for live in [false, true] {
            let mut f = base("narrow_cell_store");
            let [x, y, p, sum, byte] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.set_params([x, y]);
            f.set_rets([Cls::I, Cls::I]);
            let slot = f.slot(1, 1);
            let signed = Mem::Int(1, true);
            fill(&mut f, vec![
                Inst::SlotAddr(p, slot),
                Inst::IBin(IOp::Add, U64, sum, x, y),
                Inst::Store(signed, p, 0, sum),
                Inst::Load(signed, byte, p, 0),
            ], Term::Ret2([byte, if live { sum } else { x }]));
            let body = fast(&f, &env);
            #[cfg(target_arch = "aarch64")]
            if !live {
                // The cell takes the sum's register: add, sxtb, the two results' moves, ret.
                assert!(body.text_len <= 5 * 4, "{} bytes", body.text_len);
            }
            for body in [body, regular(&f, &env)] {
                let code = install(&body, &env);
                // SAFETY: f takes two words and returns a pair of words in the native ABI.
                let run: extern "C" fn(u64, u64) -> Pair = unsafe { std::mem::transmute(code.ptr()) };
                for (a, b) in [(0x100u64, 0x80u64), (u64::MAX, 0x180)] {
                    let full = a.wrapping_add(b);
                    assert_eq!(run(a, b), Pair(full as i8 as u64, if live { full } else { a }), "live={live}");
                }
            }
        }
    }

    #[test]
    fn atomic_width_order_and_live_source() {
        use crate::asm::{dis, Arch};
        use AtomOrd::*;
        let env = Env::standalone(true);
        for n in [1u8, 2, 4, 8] {
            for (write, read, fence, single) in [
                (Release, Acquire, Acquire, false), (SeqCst, SeqCst, SeqCst, false),
                (Relaxed, Relaxed, AcqRel, true), (Volatile, Volatile, Release, false),
                (Relaxed, Relaxed, SeqCst, true),
            ] {
                let mut f = base("atomic_round_trip");
                let [p, x, r, sum] = std::array::from_fn(|_| f.vreg(Cls::I));
                f.set_params([p, x]);
                f.push_ret(Cls::I);
                let m = Mem::Int(n, true);
                fill(&mut f, vec![
                    Inst::AtomicStore(m, write, p, x),
                    Inst::Fence(fence, single),
                    Inst::AtomicLoad(m, read, r, p),
                    Inst::IBin(IOp::Add, U64, sum, r, x),
                ], Term::Ret1(sum));
                for body in [fast(&f, &env), regular(&f, &env)] {
                    // A single-threaded round trip cannot detect a missing barrier.
                    if n == 8 {
                        let insns = dis::decode(Arch::host(), &body.code[..body.text_len as usize], 0);
                        let ordered: Vec<_> = insns.iter().filter(|i| i.class == dis::Class::Atomic)
                            .map(|i| if i.mnem == "dmb" { i.text() } else { i.mnem.clone() }).collect();
                        #[cfg(target_arch = "x86_64")]
                        let expected: &[&str] = if write == SeqCst { &["xchg", "mfence"] } else { &[] };
                        #[cfg(target_arch = "aarch64")]
                        let expected: &[&str] = match write {
                            Release => &["stlr", "dmb ishld", "ldar"],
                            SeqCst => &["stlr", "dmb ish", "ldar"],
                            Volatile => &["dmb ish"],
                            _ => &[],
                        };
                        assert_eq!(ordered, expected, "{write:?} {fence:?} {read:?}");
                    }
                    let code = install(&body, &env);
                    // SAFETY: the aligned word is exclusively owned for the duration of
                    // this call. The signature matches the two inputs and integer return.
                    let run: extern "C" fn(*mut u64, u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                    for x in [0x2345u64, 0x9182_7364_f5e6_d7c8] {
                        let mut cell = 0xabab_abab_abab_abab;
                        let shift = 64 - n * 8;
                        let mask = u64::MAX >> shift;
                        let expected = cell & !mask | x & mask;
                        let loaded = ((x << shift) as i64 >> shift) as u64;
                        assert_eq!(run(&mut cell, x), x.wrapping_add(loaded), "{m:?} {read:?}");
                        assert_eq!(cell, expected, "{m:?} {write:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn scaled_load_store() {
        let env = Env::standalone(true);
        let src: [u8; 192] = std::array::from_fn(|i| (i as u8).wrapping_mul(31));
        for (mem, shift, off) in [
            (Mem::Int(1, true), 0, 0), (Mem::Int(2, false), 1, -2),
            (Mem::Int(4, true), 2, 4), (Mem::Int(8, false), 3, -8),
            (Mem::F32, 3, 0), (Mem::F64, 2, 8),
        ] {
            let mut f = base("scaled_load_store");
            let [p, q, i] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.set_params([p, q, i]);
            f.push_ret(Cls::I);
            let (cls, n) = crate::fast_emit::mem_cls_bytes(mem);
            let n = usize::from(n);
            let v = f.vreg(cls);
            let mut insts = vec![Inst::LoadX(mem, v, p, i, shift, off), Inst::StoreX(mem, q, i, shift, -off, v)];
            let bits = if cls == Cls::I { v } else {
                let bits = f.vreg(Cls::I);
                insts.push(Inst::Conv(Conv::FToBits(mem == Mem::F64), bits, v));
                bits
            };
            fill(&mut f, insts, Term::Ret1(bits));
            for body in [fast(&f, &env), regular(&f, &env)] {
                let code = install(&body, &env);
                // SAFETY: the arrays are disjoint and every scaled access lies within
                // them. The generated body takes three integer words and returns one.
                let run: extern "C" fn(*const u8, *mut u8, usize) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                for index in [2usize, 8, 12] {
                    let at = 32 + ((index as i32) << shift);
                    let (from, to) = ((at + off) as usize, (at - off) as usize);
                    let mut dst = [0x55; 192];
                    let mut want = dst;
                    want[to..to + n].copy_from_slice(&src[from..from + n]);
                    let negative = matches!(mem, Mem::Int(_, true)) && src[from + n - 1] >= 0x80;
                    let mut bytes = [if negative { 0xff } else { 0 }; 8];
                    bytes[..n].copy_from_slice(&src[from..from + n]);
                    let got = run(src[32..].as_ptr(), dst[32..].as_mut_ptr(), index);
                    assert_eq!(got, u64::from_le_bytes(bytes), "load {mem:?} at {from}");
                    assert_eq!(dst, want, "store {mem:?} at {to}");
                }
            }
        }
    }

    #[test]
    fn colored_frame_copies_across_pages() {
        let env = Env::standalone(true);
        let mut f = base("colored_frame_copies");
        let [x, y, a, b, sum] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([x, y]);
        f.push_ret(Cls::I);
        let word = Mem::Int(8, false);
        let mut code = Vec::new();
        let mut prev = None;
        const SIZE: u32 = 18 * 4096;
        for _ in 0..10 {
            let sl = f.slot(SIZE, 16);
            let p = f.vreg(Cls::I);
            code.push(Inst::SlotAddr(p, sl));
            if let Some(q) = prev {
                code.push(Inst::Copy(p, q, SIZE));
            } else {
                code.push(Inst::Store(word, p, 0, x));
                code.push(Inst::Store(word, p, SIZE as i32 - 8, y));
            }
            prev = Some(p);
        }
        let p = prev.unwrap();
        code.extend([Inst::Load(word, a, p, 0), Inst::Load(word, b, p, SIZE as i32 - 8), Inst::IBin(IOp::Sub, U64, sum, a, b)]);
        fill(&mut f, code, Term::Ret1(sum));
        for body in [fast(&f, &env), regular(&f, &env)] {
            assert!(split_unwind_info(&body.code).host.unwrap().sp_off >= SIZE);
            let code = install(&body, &env);
            // SAFETY: two word arguments and one result. All accesses are within live slots.
            let run: extern "C" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
            assert_eq!(run(239, 7), 232);
            assert_eq!(run(23, 24), u64::MAX);
        }
    }

    #[test]
    fn indexed_store_rebuilds_base_index_and_value() {
        let env = Env::standalone(true);
        let mut f = base("indexed_store");
        let slot = f.slot(16, 8);
        let [p, i, v, r] = std::array::from_fn(|_| f.vreg(Cls::I));
        let word = Mem::Int(8, false);
        let value = 0x1234_5678_9abc_def0;
        f.push_ret(Cls::I);
        let mut store = f.clone();
        fill(&mut store, vec![
            Inst::SlotAddr(p, slot), Inst::Iconst(i, 1), Inst::Iconst(v, value),
            Inst::Store(word, p, 8, i), Inst::StoreX(word, p, i, 3, 0, v), Inst::Load(word, r, p, 8),
        ], Term::Ret1(r));
        let index = (1_i64 << 28) + 1;
        assert_eq!((index << 3) + i64::from(i32::MIN), 8);
        fill(&mut f, vec![
            Inst::SlotAddr(p, slot), Inst::Iconst(i, index), Inst::Iconst(v, value),
            Inst::Store(word, p, 8, v), Inst::LoadX(word, r, p, i, 3, i32::MIN),
        ], Term::Ret1(r));
        let load = fast(&f, &env);
        // Regular x64 folds the negative frame displacement into i32::MIN, which overflows.
        #[cfg(target_arch = "x86_64")]
        {
            *f.blocks.insts_mut(0).last_mut().unwrap() = Inst::Load(word, r, p, 8);
        }
        for body in [fast(&store, &env), regular(&store, &env), load, regular(&f, &env)] {
            let code = install(&body, &env);
            // SAFETY: this leaf takes no parameters and returns the frame slot's high word.
            let run: extern "C" fn() -> i64 = unsafe { std::mem::transmute(code.ptr()) };
            assert_eq!(run(), value);
        }
    }

    #[test]
    fn indexed_switch_loop_keeps_values_live_across_the_join() {
        let env = Env::standalone(true);
        let mut f = base("indexed_switch_loop");
        let [p, n, seed, x, key, v, more] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([p, n, seed]);
        f.push_ret(Cls::I);
        // Keep more values live across all edges than either target can pin.
        // The switch precedes its arms in execution order but follows them in memory.
        let bias: [VReg; 12] = std::array::from_fn(|_| f.vreg(Cls::I));
        let init = bias.iter().enumerate().map(|(i, &r)| Inst::IBinI(IOp::Xor, U64, r, seed, i as i64)).collect();
        fill(&mut f, init, Term::Jump(5));
        for op in [IOp::Add, IOp::Sub, IOp::Xor] {
            fill(&mut f, vec![Inst::IBin(op, U64, v, x, seed)], Term::Jump(4));
        }
        let word = Mem::Int(8, false);
        let mut join: Vec<_> = bias.iter().map(|&r| Inst::IBin(IOp::Add, U64, v, v, r)).collect();
        join.extend([
            Inst::StoreX(word, p, n, 3, -8, v), Inst::IBinI(IOp::Sub, U64, n, n, 1),
            Inst::ICmpI(Cond::Ne, false, more, n, 0),
        ]);
        fill(&mut f, join, Term::Branch(more, 5, 6));
        let table = SwitchTable::new(1, vec![1, 2], 3);
        let table = f.ops.new_switch(table);
        fill(&mut f, vec![Inst::LoadX(word, x, p, n, 3, -8), Inst::IBinI(IOp::And, U64, key, x, 3)],
            Term::Switch(key, table));
        fill(&mut f, vec![], Term::Ret1(v));
        for body in [fast(&f, &env), regular(&f, &env)] {
            let code = install(&body, &env);
            // SAFETY: n is the nonzero slice length. The loop accesses indices n-1 through zero.
            let run: extern "C" fn(*mut u64, usize, u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
            for seed in [11, u64::MAX, 1 << 63] {
                let mut buf = [0, 1, 2, 3, 5, 6, 9, 10, u64::MAX];
                let add = (0..bias.len()).fold(0u64, |sum, i| sum.wrapping_add(seed ^ i as u64));
                let expected = buf.map(|x: u64| match x & 3 {
                    1 => x.wrapping_add(seed), 2 => x.wrapping_sub(seed), _ => x ^ seed,
                }.wrapping_add(add));
                assert_eq!(run(buf.as_mut_ptr(), buf.len(), seed), expected[0]);
                assert_eq!(buf, expected);
            }
        }
    }

    #[test]
    fn empty_switch_jumps_to_default() {
        let env = Env::standalone(true);
        let mut f = base("empty_switch");
        let [x, r] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.params.push(x.into());
        f.push_ret(Cls::I);
        fill(&mut f, vec![], Term::Branch(x, 1, 2));
        let table = SwitchTable::new(1, vec![], 3);
        let table = f.ops.new_switch(table);
        fill(&mut f, vec![], Term::Switch(x, table));
        fill(&mut f, vec![], Term::Ret1(x));
        fill(&mut f, vec![Inst::IBinI(IOp::Add, U64, r, x, 7)], Term::Ret1(r));
        let streaming = fast(&f, &env);
        // The regular emitters require a nonempty jump table.
        f.blocks[1].term = Term::Jump(3);
        for body in [streaming, regular(&f, &env)] {
            let code = install(&body, &env);
            // SAFETY: f takes a single integer word and both exits return one.
            let run: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
            assert_eq!(run(0), 0);
            for x in [1u64, 2, u64::MAX] {
                assert_eq!(run(x), x.wrapping_add(7));
            }
        }
    }

    #[test]
    fn switch_wrapping_index_and_default() {
        let env = Env::standalone(true);
        let arms = [1u32, 2, 1, 4, 3, 3, 2];
        for min in [0, -3, 29, i64::MAX - 2] {
            let mut f = base("switch");
            let x = f.vreg(Cls::I);
            f.params.push(x.into());
            f.push_ret(Cls::I);
            let table = SwitchTable::new(min, arms.to_vec(), 4);
            let table = f.ops.new_switch(table);
            fill(&mut f, vec![], Term::Switch(x, table));
            for arm in 1..=4 {
                let r = f.vreg(Cls::I);
                fill(&mut f, vec![Inst::IBinI(IOp::Xor, U64, r, x, arm)], Term::Ret1(r));
            }
            for body in [fast(&f, &env), regular(&f, &env)] {
                let code = install(&body, &env);
                // SAFETY: f takes a single integer word and every arm returns one.
                let run: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                for i in -1..=arms.len() as i64 {
                    let key = min.wrapping_add(i) as u64;
                    let arm = arms.get(i as usize).copied().unwrap_or(4);
                    assert_eq!(run(key), key ^ u64::from(arm), "min {min}, index {i}");
                }
            }
        }
    }

    extern "C" fn mix(a: u64, b: u64, c: u64) -> u64 {
        (a ^ b.rotate_left(17)).wrapping_mul(0x9e37_79b9_7f4a_7c15).wrapping_add(c)
    }

    /// `return mix(args)`: through a pointer, so that the call can be a sibling call.
    fn tail_call(f: &mut Func, v: &mut Vec<Inst>, rnd: &mut dyn FnMut(usize) -> usize, args: [VReg; 3]) -> Term {
        let [p, r, out] = std::array::from_fn(|_| f.vreg(Cls::I));
        v.extend([Inst::Addr(p, Sym::new(0)), f.ops.call(Callee::Indirect(p), args.to_vec(), [r]), Inst::Mov(out, r)]);
        Term::Ret1([r, out][rnd(2)])
    }

    #[test]
    fn a_call_in_tail_position_needs_no_frame() {
        let syms = [mix as extern "C" fn(u64, u64, u64) -> u64 as usize as u64];
        let env = Env { syms: syms.as_ptr() as u64, ..Env::standalone(true) };
        // (n, a, f) -> n == 0 ? mix(a, n, a) : f(a, n, n): the arguments trade registers
        let mut f = base("forward");
        let [n, a, g] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([n, a, g]);
        f.push_ret(Cls::I);
        let [c, p, x, y, join] = std::array::from_fn(|_| f.vreg(Cls::I));
        fill(&mut f, vec![Inst::ICmpI(Cond::Eq, false, c, n, 0)], Term::Branch(c, 1, 2));
        let call = f.ops.call(Callee::Indirect(p), [a, n, a], [x]);
        fill(&mut f, vec![Inst::Addr(p, Sym::new(0)), call, Inst::Mov(join, x)], Term::Jump(3));
        let call1 = f.ops.call(Callee::Indirect(g), [a, n, n], [y]);
        fill(&mut f, vec![call1, Inst::Mov(join, y)], Term::Jump(3));
        fill(&mut f, vec![], Term::Ret1(join));
        let body = fast(&f, &env);
        assert_eq!(body.frame_size, 0);
        assert!(body.text_len <= 56, "{} bytes", body.text_len);
        assert_ne!(body.used_features & IrFeature::TailCall.bit(), 0);
        let code = install(&body, &env);
        // SAFETY: f takes three words, the last a function of three, and returns one.
        let run: extern "C" fn(u64, u64, u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
        assert_eq!(run(0, 5, syms[0]), mix(5, 0, 5));
        assert_eq!(run(7, 5, syms[0]), mix(5, 7, 7));
        // a callee that could read this frame keeps it
        let mut f = base("borrow");
        let s = f.slot(24, 8);
        let [a, r] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.push_ret(Cls::I);
        let call2 = f.ops.call(Callee::Fn(3), [a], [r]);
        fill(&mut f, vec![Inst::SlotAddr(a, s), call2], Term::Ret1(r));
        let body = fast(&f, &env);
        assert!(body.frame_size >= 24);
        assert_eq!(body.used_features & IrFeature::TailCall.bit(), 0);
    }

    /// A thread's block is named (its key and its slow path) only by a body that reads a thread's
    /// static: a cached function's relocations name all of the block's parts or none.
    #[test]
    fn unread_domain_addresses_leave_no_tls_relocations() {
        let classes = [SymClass::Domain as u8];
        let values = [16u64];
        let env = Env { syms: values.as_ptr() as u64, sym_class: classes.as_ptr() as u64, ..Env::standalone(true) };
        for (used, reached) in [(false, true), (true, false), (true, true)] {
            let mut f = base("domain");
            let [p, a, r, one] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.params.push(p.into());
            f.push_ret(Cls::I);
            fill(&mut f, vec![Inst::Iconst(one, 1)], if reached { Term::Jump(1) } else { Term::Jump(2) });
            fill(&mut f, vec![Inst::Addr(a, Sym::new(0)), if used { Inst::Load(Mem::Int(8, false), r, a, 0) } else { Inst::Mov(r, p) }], Term::Ret1(r));
            fill(&mut f, vec![], Term::Ret1(one));
            let body = fast(&f, &env);
            let tls = body.relocs.iter().filter(|r| matches!(r.target, Reloc::TlsKey | Reloc::TlsSlow)).count();
            assert_eq!((tls != 0, body.relocs.iter().any(|r| r.target == Reloc::Sym(Sym::new(0)))), (used && reached, used && reached));
            assert_eq!(body.frame_size == 0, !(used && reached));
        }
    }

    /// A value keeps its register through blocks with one way in, and the frame's far words are
    /// reached at any size.
    #[test]
    fn registers_go_on_through_a_chain_of_blocks() {
        let word = Mem::Int(8, false);
        let body_of = |slot: u32, blocks: usize| {
            let mut f = base("chain");
            let [p, s0] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.params.push(p.into());
            f.push_ret(Cls::I);
            let far = f.slot(slot, 8);
            let end = blocks as u32;
            let mut x = s0;
            for bi in 0..blocks {
                let [a, y, z, c] = std::array::from_fn(|_| f.vreg(Cls::I));
                let mut v = if bi == 0 { vec![Inst::Load(word, s0, p, 0)] } else { vec![] };
                let at = slot as i32 - 8 * (1 + bi as i32);
                v.extend([Inst::SlotAddr(a, far), Inst::Store(word, a, at, x), Inst::Load(word, y, a, at), Inst::IBin(IOp::Add, U64, z, y, x), Inst::ICmpI(Cond::Eq, false, c, z, 0)]);
                fill(&mut f, v, Term::Branch(c, end, bi as u32 + 1));
                x = z;
            }
            // (block `end` is the last branch's target both ways)
            fill(&mut f, vec![], Term::Ret1(p));
            f
        };
        let env = Env::standalone(true);
        for slot in [64, 5000, 40_000] {
            let f = body_of(slot, 6);
            let bodies = [fast(&f, &env), regular(&f, &env)];
            assert!(bodies[0].text_len <= bodies[1].text_len * 3 / 2, "slot {slot}: {} bytes against {}", bodies[0].text_len, bodies[1].text_len);
            for body in &bodies {
                let code = install(body, &env);
                // SAFETY: f reads the word its argument points to and returns the argument.
                let run: extern "C" fn(&u64) -> usize = unsafe { std::mem::transmute(code.ptr()) };
                let x = 11u64;
                assert_eq!(run(&x), &x as *const u64 as usize);
            }
        }
    }

    /// A random body: variables written in many blocks, block-local temporaries, promoted and
    /// escaping slots, calls, chains of tests in front of branches, and loops on a fuel counter.
    fn random_body(seed: u64) -> Func {
        let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut rnd = move |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 16) as usize % n
        };
        let word = Mem::Int(8, false);
        let mut f = base("random");
        // (ten integer parameters: some arrive on the stack)
        let params: Vec<VReg> = (0..10).map(|_| f.vreg(Cls::I)).collect();
        f.set_params(&params);
        f.push_ret(Cls::I);
        let n_vars = 2 + rnd(14);
        let vars: Vec<VReg> = (0..n_vars).map(|k| if k < params.len() && rnd(2) == 0 { params[k] } else { f.vreg(Cls::I) }).collect();
        let flts: Vec<VReg> = (0..1 + rnd(3)).map(|_| f.vreg(Cls::F64)).collect();
        let fuel = f.vreg(Cls::I);
        let cells: Vec<(u32, Mem, i32)> = (0..rnd(4)).map(|_| match rnd(4) {
            0 => (f.slot(8, 8), word, 0),
            1 => (f.slot(1, 1), Mem::Int(1, rnd(2) == 0), 0),
            2 => (f.slot(4, 4), Mem::Int(4, rnd(2) == 0), 0),
            _ => (f.slot(16, 8), word, 8),
        }).collect();
        // copied whole: tuples and tagged values whose tag is only loaded
        let pairs: Vec<u32> = (0..rnd(5)).map(|_| f.slot(16, 8)).collect();
        let (tag, halves) = ([word, Mem::Int(1, false), Mem::Int(4, true)][rnd(3)], rnd(3) != 0);
        let escaped = f.slot([24, 5000][rnd(2)], 8);
        let calls = rnd(3) != 0;
        let n_blocks = 1 + rnd(9);
        let last = n_blocks as u32;
        for bi in 0..n_blocks {
            let mut v = Vec::new();
            if bi == 0 {
                for (k, &x) in vars.iter().enumerate() {
                    if !params.contains(&x) {
                        v.push(Inst::IBinI(IOp::Add, U64, x, params[k % params.len()], k as i64));
                    }
                }
                for (k, &x) in flts.iter().enumerate() {
                    v.push(Inst::Fconst(x, (k as f64 + 1.25).to_bits(), true));
                }
                v.push(Inst::Iconst(fuel, 12));
                for &(s, m, off) in &cells {
                    let a = f.vreg(Cls::I);
                    v.push(Inst::SlotAddr(a, s));
                    v.push(Inst::Store(m, a, 0, vars[0]));
                    if off != 0 {
                        v.push(Inst::Store(m, a, off, vars[1]));
                    }
                }
                let a = f.vreg(Cls::I);
                v.push(Inst::SlotAddr(a, escaped));
                for k in 0..3 {
                    v.push(Inst::Store(word, a, 8 * k, vars[1]));
                }
                for &s in &pairs {
                    let p = f.vreg(Cls::I);
                    v.push(Inst::SlotAddr(p, s));
                    if tag == word { v.extend([Inst::Store(word, p, 0, vars[1]), Inst::Store(word, p, 8, vars[0])]) } else { v.push(Inst::Copy(p, a, 16)) }
                }
            }
            let mut temps = Vec::new();
            for _ in 0..rnd(24) {
                let any = |rnd: &mut dyn FnMut(usize) -> usize, temps: &[VReg]| {
                    if !temps.is_empty() && rnd(3) != 0 { temps[rnd(temps.len())] } else { vars[rnd(vars.len())] }
                };
                let (a, b, d) = (any(&mut rnd, &temps), any(&mut rnd, &temps), f.vreg(Cls::I));
                let it = IntTy { bits: [8, 16, 32, 64, 64][rnd(5)], signed: rnd(2) == 0 };
                match rnd(18) {
                    0..=2 => {
                        let op = [IOp::Add, IOp::Sub, IOp::Mul, IOp::And, IOp::Or, IOp::Xor][rnd(6)];
                        let (x, y) = (f.vreg(Cls::I), f.vreg(Cls::I));
                        v.extend([Inst::Conv(Conv::IntToInt(it), x, a), Inst::Conv(Conv::IntToInt(it), y, b), Inst::IBin(op, it, d, x, y)]);
                    }
                    3 => v.push(Inst::IBin([IOp::Add, IOp::Sub, IOp::Xor, IOp::MulHi, IOp::Rotl][rnd(5)], U64, d, a, b)),
                    4 => v.push(Inst::IBinI([IOp::Div, IOp::Rem, IOp::Shl, IOp::Shr, IOp::Add][rnd(5)], U64, d, a, 1 + rnd(60) as i64)),
                    5 => v.push(Inst::ICmp([Cond::Eq, Cond::Lt, Cond::Ge][rnd(3)], rnd(2) == 0, d, a, b)),
                    6 => {
                        let c = f.vreg(Cls::I);
                        v.push(Inst::ICmpI([Cond::Ne, Cond::Le, Cond::Gt][rnd(3)], rnd(2) == 0, c, a, rnd(3) as i64 - 1));
                        v.push(Inst::Sel(d, c, b, vars[rnd(vars.len())]));
                    }
                    7 | 8 => {
                        // a variable written; often from a value nothing else reads
                        let to = vars[rnd(vars.len())];
                        if rnd(2) == 0 { v.extend([Inst::IBinI(IOp::Xor, U64, d, a, 5), Inst::Mov(vars[rnd(vars.len())], d)]); }
                        v.push(Inst::Mov(to, if rnd(2) == 0 { a } else { b }));
                        continue;
                    }
                    9 | 10 if !cells.is_empty() => {
                        let (s, m, off) = cells[rnd(cells.len())];
                        let (p, off) = (f.vreg(Cls::I), off * rnd(2) as i32);
                        v.extend([Inst::SlotAddr(p, s), Inst::Load(m, d, p, off)]);
                        if rnd(2) == 0 { v.push(Inst::Store(m, p, off, a)); }
                    }
                    11 => {
                        let p = f.vreg(Cls::I);
                        v.extend([Inst::SlotAddr(p, escaped), Inst::Store(word, p, 8 * rnd(3) as i32, a), Inst::Load(word, d, p, 8 * rnd(3) as i32)]);
                    }
                    15 | 16 if !pairs.is_empty() => {
                        // memory to a pair, a pair to memory, a pair to a pair; then a field
                        let [p, q, m] = std::array::from_fn(|_| f.vreg(Cls::I));
                        let (to, from) = (pairs[rnd(pairs.len())], pairs[rnd(pairs.len())]);
                        v.extend([Inst::SlotAddr(p, to), Inst::SlotAddr(q, from), Inst::SlotAddr(m, escaped)]);
                        let base = if rnd(2) == 0 {
                            m
                        } else {
                            // (an address in a register)
                            let [i, n] = std::array::from_fn(|_| f.vreg(Cls::I));
                            v.extend([Inst::IBinI(IOp::And, U64, i, a, 8), Inst::IBin(IOp::Add, U64, n, m, i)]);
                            n
                        };
                        v.push([Inst::Copy(p, base, 16), Inst::Copy(base, q, 16), Inst::Copy(p, q, 16)][rnd(3)].clone());
                        if halves && rnd(2) == 0 { v.push(Inst::Store(word, p, 8, b)); }
                        v.push(if rnd(2) == 0 { Inst::Load(tag, d, p, 0) } else { Inst::Load(word, d, q, 8) });
                    }
                    12 if calls => v.push(f.ops.call(Callee::Host(Sym::new(0)), [a, b, vars[0]], [d])),
                    13 => {
                        let (x, y, z) = (flts[rnd(flts.len())], f.vreg(Cls::F64), f.vreg(Cls::F64));
                        v.extend([Inst::Conv(Conv::IntToF(U32, true), y, a), Inst::FBin(FOp::Add, true, z, x, y), Inst::Mov(x, z), Inst::Conv(Conv::FToInt(true, U64), d, z)]);
                        // (a u32 conversion reads a u32)
                        let at = v.len() - 4;
                        let w = f.vreg(Cls::I);
                        v[at] = Inst::Conv(Conv::IntToF(U32, true), y, w);
                        v.insert(at, Inst::Conv(Conv::IntToInt(U32), w, a));
                    }
                    14 => {
                        let c = f.vreg(Cls::I);
                        let (x, y) = (flts[rnd(flts.len())], flts[rnd(flts.len())]);
                        v.push(Inst::FCmp([Cond::Eq, Cond::Ne, Cond::Lt][rnd(3)], true, c, x, y));
                        v.push(Inst::Sel(d, c, a, b));
                    }
                    _ => v.push(Inst::IBinI(IOp::And, U64, d, a, 0xff)),
                }
                temps.push(d);
            }
            // the condition, some of the time behind tests of its 0 / 1 value
            let mut c = f.vreg(Cls::I);
            let on = if temps.is_empty() { vars[0] } else { temps[temps.len() - 1] };
            v.push(Inst::ICmpI([Cond::Lt, Cond::Ge, Cond::Eq, Cond::Gt][rnd(4)], rnd(2) == 0, c, on, rnd(3) as i64));
            if rnd(3) == 0 {
                let [t, one, zero, e] = std::array::from_fn(|_| f.vreg(Cls::I));
                v.extend([Inst::Iconst(one, 1), Inst::Iconst(zero, 0), Inst::Sel(t, c, one, zero), Inst::ICmpI([Cond::Eq, Cond::Ne][rnd(2)], false, e, t, rnd(2) as i64)]);
                c = e;
            }
            let ahead = |rnd: &mut dyn FnMut(usize) -> usize| (bi + 1 + rnd(n_blocks - bi)) as u32;
            let term = if rnd(6) == 0 {
                tail_call(&mut f, &mut v, &mut rnd, [on, vars[0], vars[1]])
            } else if bi > 0 && rnd(3) == 0 {
                // around again while the fuel lasts
                let more = f.vreg(Cls::I);
                v.push(Inst::IBinI(IOp::Sub, U64, fuel, fuel, 1));
                v.push(Inst::ICmpI(Cond::Gt, true, more, fuel, 0));
                Term::Branch(more, 1 + rnd(bi) as u32, ahead(&mut rnd))
            } else if rnd(4) == 0 {
                Term::Jump(ahead(&mut rnd))
            } else {
                Term::Branch(c, ahead(&mut rnd), ahead(&mut rnd))
            };
            fill(&mut f, v, term);
        }
        // everything still alive, hashed
        let mut v = Vec::new();
        let mut h = vars[0];
        let mut add = |f: &mut Func, v: &mut Vec<Inst>, x: VReg| {
            let (r, n) = (f.vreg(Cls::I), f.vreg(Cls::I));
            v.extend([Inst::IBinI(IOp::Rotl, U64, r, h, 7), Inst::IBin(IOp::Xor, U64, n, r, x)]);
            h = n;
        };
        for &x in &vars[1..] {
            add(&mut f, &mut v, x);
        }
        for &x in &flts {
            let i = f.vreg(Cls::I);
            v.push(Inst::Conv(Conv::FToInt(true, U64), i, x));
            add(&mut f, &mut v, i);
        }
        for &s in &pairs {
            let [p, q, x] = std::array::from_fn(|_| f.vreg(Cls::I));
            v.extend([Inst::SlotAddr(p, escaped), Inst::SlotAddr(q, s), Inst::Copy(p, q, 16), Inst::Load(word, x, p, 0)]);
            add(&mut f, &mut v, x);
        }
        for (s, m, off) in cells.iter().copied().chain([(escaped, word, 16)]) {
            for at in [0, off] {
                let (p, x) = (f.vreg(Cls::I), f.vreg(Cls::I));
                v.extend([Inst::SlotAddr(p, s), Inst::Load(m, x, p, at)]);
                add(&mut f, &mut v, x);
            }
        }
        let end = if rnd(3) == 0 { tail_call(&mut f, &mut v, &mut rnd, [vars[1], h, vars[0]]) } else { Term::Ret1(h) };
        assert_eq!(fill(&mut f, v, end), last);
        f
    }

    #[test]
    fn random_bodies_match_the_regular_path() {
        let syms = [mix as extern "C" fn(u64, u64, u64) -> u64 as usize as u64];
        let env = Env { syms: syms.as_ptr() as u64, ..Env::standalone(true) };
        let (mut streamed, mut allocated) = (0, 0);
        for seed in (1..=250).chain([4412]) {
            let f = random_body(seed);
            let bodies = [fast(&f, &env), regular(&f, &env)];
            streamed += bodies[0].text_len;
            allocated += bodies[1].text_len;
            let [a, b] = bodies.map(|body| install(&body, &env));
            for x in [0u64, 3, 0xffff_ffff_8000_0001] {
                let run = |code: &crate::exec::Code| {
                    // SAFETY: f takes ten words and returns one in the native C ABI; its memory is its own frame.
                    let run: extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
                    run(x, x ^ 1, !x, x << 7, 4, x >> 3, 6, 7, x.wrapping_mul(5), 9)
                };
                assert_eq!(run(&a), run(&b), "seed {seed}, input {x:#x}\n{}", f.dump());
            }
        }
        // No allocator, but no spill-everything code either.
        assert!(streamed < allocated * 3 / 2, "{streamed} bytes against the allocator's {allocated}");
    }
}
