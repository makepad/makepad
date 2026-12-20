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
        f.params.push(x);
        f.rets.push(Cls::I);
        let block = fill(&mut f, vec![
            Inst::IBinI(IOp::Add, U64, a, x, 7),
            Inst::IBinI(IOp::Xor, U64, b, a, 17),
            Inst::IBinI(IOp::Add, U64, c, b, 7),
        ], Term::Ret(vec![c])) as usize;
        f.blocks[block].pos = vec![19, 19, 31];
        f.blocks[block].term_pos = 31;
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
        f.params.push(x);
        f.rets.push(Cls::I);
        let slot = f.slot(16, 8);
        let elided = f.slot(8, 8);
        let word = Mem::Int(8, false);
        let value = 0x1_0000_0017;
        // A short branch changes the call's offset during x64 branch relaxation.
        fill(&mut f, vec![], Term::Branch(x, 1, 2));
        fill(&mut f, vec![
            Inst::SlotAddr(p, slot), Inst::SlotAddr(unused, elided), Inst::Iconst(k, value),
            Inst::Store(word, p, 0, x), Inst::Store(word, p, 8, k),
            Inst::Call(Callee::Fn(7), vec![], vec![]),
            Inst::Load(word, v, p, 0), Inst::IBin(IOp::Add, U64, sum, x, k), Inst::IBin(IOp::Add, U64, r, sum, v),
        ], Term::Ret(vec![r]));
        fill(&mut f, vec![], Term::Ret(vec![x]));
        // The named slot needs real storage. An unused address must not make it appear shared.
        for (i, loc) in [DbgLoc::Slot(slot, 0), DbgLoc::Slot(slot, 8), DbgLoc::Regs(vec![x, k])].into_iter().enumerate() {
            f.dbg.push(DbgVar { ctx: 0, local: 10 + i as u32, loc, k: vec![] });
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
        f.params.extend(ints);
        f.params.push(float);
        f.rets.push(Cls::I);
        let sig = Box::new(CSig {
            conv: CConv::Host, args: vec![], ret: None, n_fixed: u32::MAX,
            ret_narrow: None, unwinds: false, math: false,
        });
        // More inputs cross the C call than either ABI can keep in preserved registers.
        let mut arg = f.vreg(Cls::I);
        let mut insts = vec![
            Inst::Call(Callee::CFn(7, sig), vec![], vec![]),
            Inst::Conv(Conv::FToBits(true), arg, float),
        ];
        for x in ints {
            let next = f.vreg(Cls::I);
            insts.push(Inst::IBin(IOp::Xor, U64, next, arg, x));
            arg = next;
        }
        insts.push(Inst::Call(Callee::Fn(9), vec![arg], vec![]));
        fill(&mut f, insts, Term::Ret(vec![ints[0]]));
        for (i, v) in f.params.iter().copied().chain([arg]).enumerate() {
            f.dbg.push(DbgVar { ctx: 0, local: i as u32, loc: DbgLoc::Regs(vec![v]), k: vec![] });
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
                    Home::Fp(off) => off % 8 == 0 && (-(frame.sp_off as i32)..-8 * frame.saved.len() as i32).contains(&off),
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
        f.params.push(x);
        f.rets.push(Cls::I);
        f.dbg.push(DbgVar { ctx: 0, local: 1, loc: DbgLoc::Regs(vec![x]), k: vec![] });
        let sig = Box::new(CSig {
            conv: CConv::Host, args: vec![CArg::Scalar(Mem::Int(8, false))],
            ret: None, n_fixed: u32::MAX, ret_narrow: Some(IntTy { bits: 16, signed: true }),
            unwinds: true, math: false,
        });
        fill(&mut f, vec![Inst::Call(Callee::CFn(7, sig), vec![x], vec![r])], Term::Invoke(1, 2));
        fill(&mut f, vec![Inst::IBin(IOp::Add, U64, sum, x, r)], Term::Ret(vec![sum]));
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
        let sig = Box::new(CSig {
            conv: CConv::Host, args: vec![int.clone(), CArg::Scalar(Mem::F64), int],
            ret: None, n_fixed: u32::MAX, ret_narrow: Some(IntTy { bits: 16, signed: true }),
            unwinds: false, math: false,
        });
        let env = Env { near: true, ..Env::standalone(true) };
        let mut f = base("scalar_c_calls");
        let [ptr, a, b, r, sum] = std::array::from_fn(|_| f.vreg(Cls::I));
        let x = f.vreg(Cls::F64);
        f.params.extend([ptr, a, b, x]);
        f.rets.push(Cls::I);
        for (callee, target) in [
            (Callee::CFn(7, sig.clone()), Some(Reloc::Call(7))),
            (Callee::CHost(Sym::new(0), sig.clone()), Some(Reloc::Sym(Sym::new(0)))),
            (Callee::CIndirect(ptr, sig), None),
        ] {
            let mut f = f.clone();
            fill(&mut f, vec![
                Inst::Call(callee, vec![b, x, a], vec![r]),
                Inst::IBin(IOp::Add, U64, sum, a, r),
            ], Term::Ret(vec![sum]));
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
        f.params.extend([ptr, a, b, c, x, y]);
        f.rets.push(Cls::I);
        let mut args = vec![CArg::Scalar(Mem::Int(8, false)); 10];
        args.resize(20, CArg::Scalar(Mem::F64));
        let sig = Box::new(CSig {
            conv: CConv::Host, args, ret: None, n_fixed: u32::MAX,
            ret_narrow: None, unwinds: false, math: false,
        });
        // Overwrite the target's incoming register, swap both banks and pass
        // repeated sources and rebuilt constants on the stack on both hosts.
        let values = vec![c, b, a, c, b, a, c, b, a, k, y, x, y, x, y, x, y, x, y, z];
        let word = 0x0123_4567_89ab_cdef;
        fill(&mut f, vec![
            Inst::Iconst(k, word as i64), Inst::Fconst(z, 17.25f64.to_bits(), true),
            Inst::Call(Callee::CIndirect(ptr, sig), values, vec![r]),
        ], Term::Ret(vec![r]));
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
            f.params.extend([x, out]);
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
            fill(&mut f, insts, Term::Ret(vec![]));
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
        many.params.push(x);
        many.rets.push(Cls::I);
        let mut once = many.clone();
        // Wrapping byte counters would make x dead (256 uses) and z a constant (257 definitions).
        let mut insts = vec![Inst::Iconst(z, 41)];
        insts.extend((0..256).map(|_| Inst::IBin(IOp::Add, U64, z, z, x)));
        fill(&mut many, insts, Term::Ret(vec![z]));
        fill(&mut once, vec![Inst::IBinI(IOp::Add, U64, z, x, 3)], Term::Ret(vec![z]));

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
            f.params.extend([x, y]);
            f.rets.extend([Cls::I, Cls::I]);
            let slot = f.slot(1, 1);
            let signed = Mem::Int(1, true);
            fill(&mut f, vec![
                Inst::SlotAddr(p, slot),
                Inst::IBin(IOp::Add, U64, sum, x, y),
                Inst::Store(signed, p, 0, sum),
                Inst::Load(signed, byte, p, 0),
            ], Term::Ret(vec![byte, if live { sum } else { x }]));
            let body = fast(&f, &env);
            #[cfg(target_arch = "aarch64")]
            if !live {
                // The only register ADD writes the pinned cell directly.
                assert!(body.code[..body.text_len as usize].chunks_exact(4).any(|bytes| {
                    let w = u32::from_le_bytes(bytes.try_into().unwrap());
                    w & 0xffe0_fc00 == 0x8b00_0000 && ARM64_FAST.pinned_int.contains(&((w & 31) as u8))
                }));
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
                f.params.extend([p, x]);
                f.rets.push(Cls::I);
                let m = Mem::Int(n, true);
                fill(&mut f, vec![
                    Inst::AtomicStore(m, write, p, x),
                    Inst::Fence(fence, single),
                    Inst::AtomicLoad(m, read, r, p),
                    Inst::IBin(IOp::Add, U64, sum, r, x),
                ], Term::Ret(vec![sum]));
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
            f.params.extend([p, q, i]);
            f.rets.push(Cls::I);
            let (cls, n) = crate::fast_emit::mem_cls_bytes(mem);
            let n = usize::from(n);
            let v = f.vreg(cls);
            let mut insts = vec![Inst::LoadX(mem, v, p, i, shift, off), Inst::StoreX(mem, q, i, shift, -off, v)];
            let bits = if cls == Cls::I { v } else {
                let bits = f.vreg(Cls::I);
                insts.push(Inst::Conv(Conv::FToBits(mem == Mem::F64), bits, v));
                bits
            };
            fill(&mut f, insts, Term::Ret(vec![bits]));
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
        f.params.extend([x, y]);
        f.rets.push(Cls::I);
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
        fill(&mut f, code, Term::Ret(vec![sum]));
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
        f.rets.push(Cls::I);
        let mut store = f.clone();
        fill(&mut store, vec![
            Inst::SlotAddr(p, slot), Inst::Iconst(i, 1), Inst::Iconst(v, value),
            Inst::Store(word, p, 8, i), Inst::StoreX(word, p, i, 3, 0, v), Inst::Load(word, r, p, 8),
        ], Term::Ret(vec![r]));
        let index = (1_i64 << 28) + 1;
        assert_eq!((index << 3) + i64::from(i32::MIN), 8);
        fill(&mut f, vec![
            Inst::SlotAddr(p, slot), Inst::Iconst(i, index), Inst::Iconst(v, value),
            Inst::Store(word, p, 8, v), Inst::LoadX(word, r, p, i, 3, i32::MIN),
        ], Term::Ret(vec![r]));
        let load = fast(&f, &env);
        // Regular x64 folds the negative frame displacement into i32::MIN, which overflows.
        #[cfg(target_arch = "x86_64")]
        {
            *f.blocks[0].insts.last_mut().unwrap() = Inst::Load(word, r, p, 8);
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
        f.params.extend([p, n, seed]);
        f.rets.push(Cls::I);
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
        fill(&mut f, vec![Inst::LoadX(word, x, p, n, 3, -8), Inst::IBinI(IOp::And, U64, key, x, 3)],
            Term::Switch(key, std::sync::Arc::new(table)));
        fill(&mut f, vec![], Term::Ret(vec![v]));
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
        f.params.push(x);
        f.rets.push(Cls::I);
        fill(&mut f, vec![], Term::Branch(x, 1, 2));
        let table = SwitchTable::new(1, vec![], 3);
        fill(&mut f, vec![], Term::Switch(x, std::sync::Arc::new(table)));
        fill(&mut f, vec![], Term::Ret(vec![x]));
        fill(&mut f, vec![Inst::IBinI(IOp::Add, U64, r, x, 7)], Term::Ret(vec![r]));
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
            f.params.push(x);
            f.rets.push(Cls::I);
            let table = SwitchTable::new(min, arms.to_vec(), 4);
            fill(&mut f, vec![], Term::Switch(x, std::sync::Arc::new(table)));
            for arm in 1..=4 {
                let r = f.vreg(Cls::I);
                fill(&mut f, vec![Inst::IBinI(IOp::Xor, U64, r, x, arm)], Term::Ret(vec![r]));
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
}
