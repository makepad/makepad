use super::*;
use crate::rir_eval as eval;
#[cfg(target_arch = "aarch64")]
use crate::arm64 as native;
#[cfg(not(target_arch = "aarch64"))]
use crate::x64 as native;

fn block(f: &mut Func, insts: Vec<Inst>, term: Term) {
    let b = f.block() as usize;
    f.blocks.at_mut(b).set_insts(insts, 0);
    f.blocks[b].term = term;
}

#[test]
fn loop_with_calls_matches_evaluator() {
    let mut o = relax_session::Options::default();
    o.opt.push("+checkra".into());
    let mut callee = Func::new("mix".into(), 0);
    let [a, b, t] = std::array::from_fn(|_| callee.vreg(Cls::I));
    callee.set_params([a, b]);
    callee.push_ret(Cls::I);
    block(&mut callee, vec![Inst::IBin(IOp::Xor, U64, t, a, b)], Term::Ret1(t));
    callee.verify().unwrap();
    let target = native::Env::standalone(true);
    let mix = native::compile(&o, &callee, &target).unwrap();
    assert!(mix.relocs.is_empty());
    let env = eval::Env { funcs: &[(1, &callee)], max_steps: eval::DEFAULT_MAX_STEPS };
    let cases = std::env::var("RELAX_RA_CASES").ok().and_then(|n| n.parse().ok()).unwrap_or(24);
    let mut seed = 41u64;
    let mut next = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (seed >> 32) as usize
    };
    for case in 0..cases {
        let mut f = Func::new("pressure".into(), 0);
        let [x, n, acc, odd] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([x, n]);
        f.push_ret(Cls::I);
        let mut entry = vec![Inst::Mov(acc, x)];
        let mut values = Vec::new();
        for _ in 0..8 + next() % 28 {
            let v = f.vreg(Cls::I);
            entry.push(Inst::IBinI(IOp::Xor, U64, v, x, next() as i64));
            values.push(v);
        }
        let mut exit = Vec::new();
        for _ in 0..next() % 32 {
            let v = values[next() % values.len()];
            let r = f.vreg(Cls::I);
            if next() % 2 == 0 {
                let t = f.vreg(Cls::F64);
                entry.push(Inst::Conv(Conv::IntToF(I64, true), t, v));
                exit.push(Inst::Conv(Conv::FToBits(true), r, t));
            } else {
                let t = f.vreg(Cls::V128);
                entry.push(Inst::VSplat(t, v));
                exit.push(Inst::VExtract(r, t, (next() % 4) as u8));
            }
            exit.push(Inst::IBin(IOp::Add, U64, acc, acc, r));
        }
        block(&mut f, entry, Term::Jump(1));
        block(&mut f, vec![Inst::IBinI(IOp::And, U64, odd, n, 1)], Term::Branch(odd, 2, 3));
        for arm in 0..2 {
            let mut body = Vec::new();
            for _ in 0..1 + next() % 5 {
                let v = values[next() % values.len()];
                if arm == 0 && next() % 2 == 0 {
                    body.push(f.ops.call(Callee::Fn(1), [v, acc], [acc]));
                } else {
                    body.push(Inst::IBin(IOp::Add, U64, v, acc, v));
                }
            }
            let term = if arm == 0 && next() % 2 == 0 { Term::Branch(x, 3, 4) } else { Term::Jump(4) };
            block(&mut f, body, term);
        }
        block(&mut f, vec![Inst::IBinI(IOp::Sub, U64, n, n, 1)], Term::Branch(n, 1, 5));
        for v in values {
            exit.push(Inst::IBin(IOp::Xor, U64, acc, acc, v));
        }
        block(&mut f, exit, Term::Ret1(acc));
        f.verify().unwrap();
        let cfg = native::reg_config_for_func(&o, &f);
        let freq = [0.1, 1.0, 0.0, 1.0, 1.0, 0.1];
        let (g, al, _) = allocate_split(&o, &f, &cfg, true, Some(&freq));
        let g = g.as_ref().unwrap_or(&f);
        g.verify().unwrap();
        check_or_fail(&o, g, &cfg, &al, true).unwrap();
        // Put both functions in one mapping so every direct call is in range.
        let mut body = native::compile_freq(&o, &f, &target, Some(&freq)).unwrap();
        assert!(body.relocs.iter().all(|r| r.target == Reloc::Call(1)
            && matches!(r.kind, RelocKind::A64Branch26 | RelocKind::X64Branch32)));
        let offset = body.code.len().next_multiple_of(16);
        link(&mut body.code, 0, &body.relocs, &|_| offset as u64).unwrap();
        body.code.resize(offset, 0);
        body.code.extend_from_slice(&mix.code);
        let code = crate::exec::Code::new(&body.code).unwrap();
        let (x, n) = (next() as u64, 1 + (next() % 7) as u64);
        let input = eval::EvalInput { args: vec![eval::Arg::I(x), eval::Arg::I(n)], ..Default::default() };
        let expected = eval::eval_in(&env, &f, &input);
        assert_eq!(eval::eval_in(&env, g, &input), expected, "case {case}");
        // SAFETY: both bodies stay mapped. The entry and its only callee take two
        // word arguments and return a word using the standalone host ABI.
        let actual = unsafe {
            let run: crate::host_fn_ptr!(fn(u64, u64) -> u64) = std::mem::transmute(code.ptr());
            run(x, n)
        };
        assert_eq!(expected, eval::EvalOutcome::Return(vec![eval::Val::I(actual)], eval::MemDigest { bufs: vec![] }), "case {case}");
    }
}

#[test]
fn argument_banks_and_single_use_literals() {
    let mut o = relax_session::Options::default();
    let mut f = Func::new("mixed_args".into(), 0);
    let [p, zero, arg] = std::array::from_fn(|_| f.vreg(Cls::I));
    let (a, b) = (f.vreg(Cls::F64), f.vreg(Cls::F32));
    f.set_params([a, p, b]);
    let call = f.ops.call(Callee::Fn(1), [a, arg, b], []);
    block(&mut f, vec![
        Inst::Iconst(zero, 0),
        Inst::Store(Mem::Int(8, false), p, 0, zero),
        Inst::Iconst(arg, 42),
        call,
    ], Term::Ret0);
    f.verify().unwrap();
    let cfg = native::reg_config_for_func(&o, &f);
    let mut prefs = vec![u8::MAX; f.vregs.len()];
    hint_abi_regs(&f, &mut prefs, &f.param_vregs().collect::<Vec<_>>(), cfg.abi_arg_int, true);
    assert_eq!((prefs[a.0 as usize], prefs[p.0 as usize], prefs[b.0 as usize]), (0, cfg.abi_arg_int[0], 1));
    let al = allocate_with(&o, &f, &cfg, true, None);
    assert_eq!(al.remat[zero.0 as usize], Remat::Const(0));
    assert_eq!(al.remat[arg.0 as usize], Remat::Const(42));
    check_or_fail(&o, &f, &cfg, &al, true).unwrap();
    o.opt.push("-directimm".into());
    let old = allocate_with(&o, &f, &cfg, true, None);
    assert!(matches!(old.loc[zero.0 as usize], Loc::Reg(_)));
    assert!(matches!(old.loc[arg.0 as usize], Loc::Reg(_)));
}

#[test]
fn repeated_copies_need_the_same_source_on_every_edge() {
    let o = relax_session::Options::default();
    for change in 0..3 {
        let mut f = Func::new("loop_copies".into(), 0);
        let [x, n, d, z] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([x, n]);
        f.push_ret(Cls::I);
        block(&mut f, vec![Inst::Mov(d, x)], Term::Jump(1));
        block(&mut f, vec![Inst::IBin(IOp::Xor, U64, z, d, x)], Term::Branch(n, 2, 3));
        let mut latch = vec![Inst::IBinI(IOp::Sub, U64, n, n, 1), Inst::Mov(d, if change == 1 { n } else { x })];
        if change == 2 { latch.push(Inst::IBinI(IOp::Add, U64, x, x, 1)); }
        block(&mut f, latch, Term::Jump(1));
        block(&mut f, vec![], Term::Ret1(z));
        f.verify().unwrap();
        let cfg = native::reg_config_for_func(&o, &f);
        let al = allocate_with(&o, &f, &cfg, true, None);
        check_or_fail(&o, &f, &cfg, &al, true).unwrap();
        assert_eq!(al.loc[d.0 as usize] == al.loc[x.0 as usize], change == 0);
    }
}

#[test]
fn scarce_registers_keep_literals_out_of_spill_slots() {
    let mut o = relax_session::Options::default();
    let mut f = Func::new("hoisted_symbol".into(), 0);
    let [p, sym, zero] = std::array::from_fn(|_| f.vreg(Cls::I));
    f.params.push(p.into());
    block(&mut f, vec![Inst::Addr(sym, Sym::new(1))], Term::Jump(1));
    block(&mut f, vec![
        Inst::Iconst(zero, 0),
        Inst::Store(Mem::Int(8, false), p, 0, zero),
        Inst::Store(Mem::Int(8, false), p, 8, sym),
    ], Term::Branch(p, 1, 2));
    block(&mut f, vec![], Term::Ret0);
    f.verify().unwrap();
    let mut cfg = native::reg_config_for_func(&o, &f);
    cfg.int_caller.clear();
    cfg.int_callee.clear();
    let al = allocate_with(&o, &f, &cfg, true, None);
    assert_eq!(al.remat[sym.0 as usize], Remat::Addr(Sym::new(1)));
    assert_eq!(al.remat[zero.0 as usize], Remat::Const(0));
    check_or_fail(&o, &f, &cfg, &al, true).unwrap();
    o.opt.push("-poolspill".into());
    let old = allocate_with(&o, &f, &cfg, true, None);
    assert!(matches!(old.loc[sym.0 as usize], Loc::Stack(_)));
    assert!(old.spill_bytes > al.spill_bytes);
}

#[test]
fn expired_slots_still_reused_in_wide_frames() {
    const WIDTH: usize = 300;
    let mut f = Func::new("wide_spills".into(), 0);
    let mut loc = Vec::new();
    let mut starts = Vec::new();
    let mut ranges = Ranges::default();
    for wave in 0..3 {
        for _ in 0..WIDTH {
            let v = f.vreg(Cls::I);
            loc.push(Loc::Stack((v.0 as i32 + 1) * 8));
            starts.push(wave * 2);
            ranges.off.push(v.0);
            ranges.r.push((wave * 2, wave * 2 + 1));
        }
    }
    ranges.off.push(loc.len() as u32);
    let bytes = pack_spill_slots(&f, &mut loc, &ranges, &starts, (3 * WIDTH * 8) as u32, true);
    assert_eq!(bytes, (WIDTH * 8) as u32);
    for wave in loc.chunks(WIDTH) {
        let mut offsets = wave.iter().map(|l| match l { Loc::Stack(o) => *o, _ => unreachable!() }).collect::<Vec<_>>();
        offsets.sort_unstable();
        assert!(offsets.iter().copied().eq((1..=WIDTH as i32).map(|i| i * 8)));
    }
}

/// `x` lives across `arms` alternative calls that meet in the last block, which reads it.
fn call_arms(arms: u32) -> (Func, VReg) {
    let mut f = Func::new("call_fanout".into(), 0);
    let [x, arm] = std::array::from_fn(|_| f.vreg(Cls::I));
    f.set_params([x, arm]);
    f.push_ret(Cls::I);
    let last = 2 * arms - 1;
    for k in 0..arms - 1 {
        let other = if k + 2 == arms { last - 1 } else { k + 1 };
        let cmp = f.ops.new_cmp(Cmp::K(Cond::Eq, false, arm, k as i64));
        block(&mut f, vec![], Term::BranchCmp(cmp, arms - 1 + k, other));
    }
    for _ in 0..arms {
        let call = f.ops.call(Callee::Fn(1), [], []);
        block(&mut f, vec![call], Term::Jump(last));
    }
    block(&mut f, vec![], Term::Ret1(x));
    f.verify().unwrap();
    (f, x)
}

/// The allocation without callee-saved registers, checked.
fn place_across_calls(o: &relax_session::Options, f: &Func, freq: Option<&[f32]>) -> Alloc {
    let mut cfg = native::reg_config_for_func(o, f);
    cfg.int_callee.clear();
    let al = allocate_with(o, f, &cfg, true, freq);
    check_or_fail(o, f, &cfg, &al, true).unwrap();
    al
}

#[test]
fn distant_call_sites_share_a_stack_home() {
    let mut o = relax_session::Options::default();
    let (f, x) = call_arms(3);
    let al = place_across_calls(&o, &f, None);
    assert!(matches!(al.loc[x.0 as usize], Loc::Stack(_)));
    assert!(al.saves.is_empty());
    // the read runs less often than the calls
    let al = place_across_calls(&o, &f, Some(&[1.0, 0.5, 0.5, 0.25, 0.25, 0.5]));
    assert!(matches!(al.loc[x.0 as usize], Loc::Stack(_)));
    // or never
    let al = place_across_calls(&o, &f, Some(&[0.0; 6]));
    assert!(matches!(al.loc[x.0 as usize], Loc::Stack(_)));
    o.opt.push("-callspill".into());
    let old = place_across_calls(&o, &f, None);
    assert_eq!(old.saves.len(), 3);
}

#[test]
fn alternative_calls_share_one_path_frequency() {
    let o = relax_session::Options::default();
    let (f, x) = call_arms(5);
    // One arm runs per entry, so one reload serves the one read.
    let freq = [1.0, 0.5, 0.25, 0.125, 0.5, 0.25, 0.125, 0.0625, 0.0625, 1.0];
    let al = place_across_calls(&o, &f, Some(&freq));
    assert!(matches!(al.loc[x.0 as usize], Loc::Reg(_)));
    assert_eq!(al.saves.len(), 5);
}

#[test]
fn one_reload_for_one_read_follows_frequency() {
    let o = relax_session::Options::default();
    let mut f = Func::new("call_then_read".into(), 0);
    let [x, c] = std::array::from_fn(|_| f.vreg(Cls::I));
    f.set_params([x, c]);
    f.push_ret(Cls::I);
    let call = f.ops.call(Callee::Fn(1), [], [c]);
    block(&mut f, vec![call], Term::Branch(c, 1, 2));
    block(&mut f, vec![], Term::Ret1(x));
    block(&mut f, vec![], Term::Ret1(c));
    f.verify().unwrap();
    for (freq, spilled) in [([1.0, 1.0, 0.0], false), ([1.0, 0.1, 0.9], true), ([0.0; 3], false)] {
        let al = place_across_calls(&o, &f, Some(&freq));
        assert_eq!(matches!(al.loc[x.0 as usize], Loc::Stack(_)), spilled, "{freq:?}");
    }
}

#[test]
fn a_run_of_calls_reloads_once() {
    let o = relax_session::Options::default();
    let mut f = Func::new("call_run".into(), 0);
    let x = f.vreg(Cls::I);
    f.params.push(x.into());
    f.push_ret(Cls::I);
    let calls = (0..6).map(|_| f.ops.call(Callee::Fn(1), [], [])).collect();
    block(&mut f, calls, Term::Ret1(x));
    f.verify().unwrap();
    let al = place_across_calls(&o, &f, None);
    assert!(matches!(al.loc[x.0 as usize], Loc::Reg(_)));
    let count = |skip: &PosVregSet| al.saves.keys().filter(|&&p| !skip.contains(&(p, x.0))).count();
    assert_eq!((al.saves.len(), count(&al.save_skip), count(&al.restore_skip)), (6, 1, 1));
}

#[test]
fn hot_path_without_calls_keeps_its_register() {
    let o = relax_session::Options::default();
    let mut f = Func::new("rare_calls".into(), 0);
    let [x, n, acc, kind] = std::array::from_fn(|_| f.vreg(Cls::I));
    f.set_params([x, n]);
    f.push_ret(Cls::I);
    block(&mut f, vec![Inst::Iconst(acc, 0)], Term::Jump(1));
    // the loop reads x on every pass and calls on few of them
    let cmp = f.ops.new_cmp(Cmp::K(Cond::Gt, false, kind, 3));
    block(&mut f, vec![Inst::IBin(IOp::Add, U64, acc, acc, x), Inst::IBinI(IOp::And, U64, kind, acc, 63)], Term::BranchCmp(cmp, 6, 2));
    let cmp = f.ops.new_cmp(Cmp::K(Cond::Eq, false, kind, 0));
    block(&mut f, vec![], Term::BranchCmp(cmp, 3, 4));
    for _ in 0..2 {
        let call = f.ops.call(Callee::Fn(1), [], []);
        block(&mut f, vec![call], Term::Jump(6));
    }
    let call1 = f.ops.call(Callee::Fn(1), [], []);
    block(&mut f, vec![call1], Term::Jump(6));
    block(&mut f, vec![Inst::IBinI(IOp::Sub, U64, n, n, 1)], Term::Branch(n, 1, 7));
    block(&mut f, vec![], Term::Ret1(acc));
    f.blocks[4].term = Term::BranchCmp(f.ops.new_cmp(Cmp::K(Cond::Eq, false, kind, 1)), 5, 6);
    f.verify().unwrap();
    // Three reloads against one read: the static weights rank every arm like the loop itself.
    let al = place_across_calls(&o, &f, Some(&[0.1, 1.0, 0.06, 0.02, 0.04, 0.02, 1.0, 0.1]));
    assert!(matches!(al.loc[x.0 as usize], Loc::Reg(_)));
    assert!(matches!(place_across_calls(&o, &f, None).loc[x.0 as usize], Loc::Stack(_)));
}
