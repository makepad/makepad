use super::*;
use crate::rir_eval::{eval, Arg, EvalInput, EvalOutcome};

fn body(n: usize, args: usize) -> Func {
    let mut f = Func::new("choice".into(), 0);
    for _ in 0..n { f.block(); }
    for _ in 0..args {
        let v = f.vreg(Cls::I);
        f.params.push(v.into());
    }
    f.push_ret(Cls::I);
    f
}

fn block(f: &mut Func, b: usize, insts: Vec<Inst>, term: Term) {
    f.blocks.at_mut(b).set_insts(insts, b as u64);
    f.blocks[b].term = term;
}

fn lower_with(f: &Func, flags: &[&str]) -> Option<Func> {
    let mut o = relax_session::Options::default();
    o.opt = flags.iter().map(|s| s.to_string()).collect();
    f.verify().unwrap();
    let (g, map) = lower_switches(&o, f, MIN_TABLE_CLUSTERS)?;
    g.verify().unwrap();
    assert_eq!(map.len(), g.blocks.len());
    assert!(map.iter().all(|&b| (b as usize) < f.blocks.len()));
    assert!(g.blocks.iter().all(|b| b.pos().len() == b.insts.len()));
    Some(g)
}

fn check(f: &Func, g: &Func, args: &[u64]) {
    let input = EvalInput { args: args.iter().copied().map(Arg::I).collect(), ..Default::default() };
    let expected = eval(f, &input);
    assert!(matches!(expected, EvalOutcome::Return(..) | EvalOutcome::Trap(_)), "{args:?}: {expected:?}");
    assert_eq!(expected, eval(g, &input), "{args:?}");
}

fn random(seed: &mut u64) -> u64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed
}

fn inputs() -> impl Iterator<Item = u64> {
    let mut seed = 0x84b6_454f_91;
    (0..=255).chain([i64::MAX as u64, i64::MIN as u64, u64::MAX, 1 << 32])
        .chain((0..64).map(move |_| random(&mut seed)))
}

#[cfg(all(any(target_os = "linux", target_os = "macos"), any(target_arch = "aarch64", target_arch = "x86_64")))]
fn native_dispatch(f: &Func, flags: &[&str], values: impl Iterator<Item = u64>) {
    #[cfg(target_arch = "aarch64")]
    use crate::arm64 as native;
    #[cfg(target_arch = "x86_64")]
    use crate::x64 as native;
    let mut opts = relax_session::Options::default();
    opts.opt.extend(flags.iter().map(|s| s.to_string()));
    let compiled = native::compile(&opts, f, &native::Env::standalone(true)).unwrap();
    assert!(compiled.relocs.is_empty());
    let code = crate::exec::Code::new(&compiled.code).unwrap();
    // SAFETY: this standalone leaf takes and returns a word.
    let run: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
    for x in values {
        let input = EvalInput { args: vec![Arg::I(x)], ..Default::default() };
        let EvalOutcome::Return(vals, _) = eval(f, &input) else { unreachable!() };
        assert_eq!(vals, [crate::rir_eval::Val::I(run(x))], "{x} {flags:?}");
    }
}

#[test]
fn hot_arm_keeps_the_outer_range_before_a_split_else() {
    for (signed, limit, key) in [(false, 8, 1), (true, -8, -12)] {
        let mut f = body(5, 1);
        let x = f.params[0];
        let [first, second, result] = std::array::from_fn(|_| f.vreg(Cls::I));
        block(&mut f, 0, vec![Inst::ICmpI(Cond::Ge, signed, first, x.vreg, limit)], Term::Branch(first, 1, 2));
        block(&mut f, 2, vec![Inst::ICmpI(Cond::Eq, false, second, x.vreg, key)], Term::Branch(second, 3, 4));
        for i in [1, 3, 4] {
            block(&mut f, i, vec![Inst::IBinI(IOp::Xor, U64, result, x.vreg, i as i64)], Term::Ret1(result));
        }
        assert!(lower_with(&f, &[]).is_none());
        let old = lower_with(&f, &["-hotarm"]).unwrap();
        assert_eq!(old.blocks.iter().filter(|b| matches!(b.term, Term::Branch(..))).count(), 3);
        for x in inputs().chain((key - 1..=limit + 1).map(|v| v as u64)) {
            check(&f, &old, &[x]);
        }
        #[cfg(all(any(target_os = "linux", target_os = "macos"), any(target_arch = "aarch64", target_arch = "x86_64")))]
        for flags in [&[][..], &["-hotarm"]] {
            native_dispatch(&f, flags, inputs().chain((key - 1..=limit + 1).map(|v| v as u64)));
        }
    }
}

#[test]
fn scheduled_fold_checks_the_wider_private_range_first() {
    let mut f = body(7, 1);
    let x = f.params[0];
    let [a, folded, n, digit, l, letter, ascii, result] = std::array::from_fn(|_| f.vreg(Cls::I));
    block(&mut f, 0, vec![Inst::ICmpI(Cond::Eq, false, a, x.vreg, 95)], Term::Branch(a, 4, 1));
    block(&mut f, 1, vec![
        Inst::IBinI(IOp::Or, U64, folded, x.vreg, 32),
        Inst::IBinI(IOp::Sub, U64, n, x.vreg, 48),
        Inst::ICmpI(Cond::Le, false, digit, n, 9),
    ], Term::Branch(digit, 4, 2));
    block(&mut f, 2, vec![
        Inst::IBinI(IOp::Sub, U64, l, folded, 97),
        Inst::ICmpI(Cond::Le, false, letter, l, 25),
    ], Term::Branch(letter, 4, 3));
    block(&mut f, 3, vec![Inst::ICmpI(Cond::Gt, false, ascii, x.vreg, 127)], Term::Branch(ascii, 5, 6));
    for i in 4..7 {
        block(&mut f, i, vec![Inst::IBinI(IOp::Xor, U64, result, x.vreg, i as i64)], Term::Ret1(result));
    }
    let g = lower_with(&f, &["-lateif"]).unwrap();
    let Term::Branch(_, _, digit) = g.blocks[0].term else { unreachable!() };
    let wide = g.blocks.at(digit as usize);
    assert!(matches!(wide.insts.last(), Some(Inst::ICmpI(Cond::Le, false, _, _, 25))));
    let Term::Branch(_, _, tail) = wide.term else { unreachable!() };
    assert!(matches!(g.blocks.insts(tail as usize).last(), Some(Inst::ICmpI(Cond::Le, false, _, _, 9))));
    assert!(lower_with(&f, &["-lateif", "-swfold"]).is_none());
    for v in inputs() { check(&f, &g, &[v]); }
    #[cfg(all(any(target_os = "linux", target_os = "macos"), any(target_arch = "aarch64", target_arch = "x86_64")))]
    for flags in [&[][..], &["-swfold"]] { native_dispatch(&f, flags, inputs()); }
    f.blocks[6].term = Term::Ret1(folded);
    assert!(lower_with(&f, &["-lateif"]).is_none());
    f.blocks[6].term = Term::Jump(2);
    assert!(lower_with(&f, &["-lateif"]).is_none());
}

#[test]
fn hot_arm_respects_a_counted_first_case() {
    let mut f = cases(&[120, 10, 64], &[7, 8, 9, 10], false);
    f.blocks.set_count(0, 100.0);
    f.blocks.set_count(4, 90.0);
    assert!(lower_with(&f, &["-swlut"]).is_none());
    f.blocks.set_count(4, 10.0);
    let g = lower_with(&f, &["-swlut"]).unwrap();
    assert!(matches!(g.blocks.insts(0).last(), Some(Inst::ICmpI(Cond::Eq, _, _, _, 10))));
    for x in inputs() { check(&f, &g, &[x]); }
}

fn cases(keys: &[i64], values: &[i64], join: bool) -> Func {
    let n = keys.len();
    let mut f = body(2 * n + 1 + usize::from(join), 1);
    let x = f.params[0];
    let d = f.vreg(Cls::I);
    for (i, &key) in keys.iter().enumerate() {
        let c = f.vreg(Cls::I);
        let mut ins = Vec::new();
        if i32::try_from(key).is_ok() {
            ins.push(Inst::ICmpI(Cond::Eq, i % 2 == 0, c, x.vreg, key));
        } else {
            let k = f.vreg(Cls::I);
            ins.extend([Inst::Iconst(k, key), Inst::ICmp(Cond::Eq, false, c, k, x.vreg)]);
        }
        block(&mut f, i, ins, Term::Branch(c, (n + i + 1) as u32, i as u32 + 1));
    }
    for (i, &k) in values.iter().enumerate() {
        let v = if join { d } else { f.vreg(Cls::I) };
        let term = if join { Term::Jump((2 * n + 1) as u32) } else { Term::Ret1(v) };
        block(&mut f, n + i, vec![Inst::Iconst(v, k)], term);
    }
    if join { block(&mut f, 2 * n + 1, vec![], Term::Ret1(d)); }
    f
}

#[test]
fn packed_defaults_holes_and_wrapping_keys() {
    let mut seed = 28376541;
    for base in [0i64, -12, i64::MAX - 5, i64::MIN, 127] {
        for (n, mask, offset) in [(12, 3, 0), (16, 15, 0), (14, 255, 0), (6, 65535, i64::MIN)] {
            let keys: Vec<_> = (0..n).filter(|&i| i != 3).map(|i| base.wrapping_add(i)).collect();
            let mut values = vec![offset];
            values.extend(keys.iter().map(|_| offset + (random(&mut seed) as i64 & mask).max(1)));
            let f = cases(&keys, &values, n % 3 == 0);
            let g = lower_with(&f, &[]).unwrap();
            assert!(g.blocks.iter().all(|b| matches!(b.term, any_ret!() | Term::Jump(_))));
            assert!(g.blocks.insts(0).iter().any(|i| matches!(i, Inst::IBin(IOp::Shr, ..))));
            for x in inputs().chain((-2..n + 2).map(|i| base.wrapping_add(i) as u64)) {
                check(&f, &g, &[x]);
            }
        }
    }
    let f = cases(&[9, 10, 12, 13, 32, 63, 64, 127], &[0, 1, 1, 1, 1, 1, 1, 1, 1], false);
    let g = lower_with(&f, &[]).unwrap();
    assert_eq!(g.blocks.len(), 1);
    for x in inputs() { check(&f, &g, &[x]); }
    let off = lower_with(&f, &["-swlut"]).unwrap();
    assert!(off.blocks.len() > 1);
}

#[test]
fn packed_select_tail_preserves_the_first_match() {
    let mut f = body(4, 1);
    let x = f.params[0];
    let [c, d, p, q, a, b, fallback, inner, outer] = std::array::from_fn(|_| f.vreg(Cls::I));
    block(&mut f, 0, vec![Inst::ICmpI(Cond::Eq, true, c, x.vreg, 0)], Term::Branch(c, 1, 2));
    block(&mut f, 1, vec![Inst::Iconst(d, 3)], Term::Jump(3));
    block(&mut f, 2, vec![
        Inst::ICmpI(Cond::Eq, true, p, x.vreg, 1), Inst::ICmpI(Cond::Ne, false, q, x.vreg, 2),
        Inst::Iconst(b, 7), Inst::Iconst(fallback, 11), Inst::Sel(inner, q, fallback, b),
        Inst::Iconst(a, 5), Inst::Sel(outer, p, a, inner), Inst::Mov(d, outer),
    ], Term::Jump(3));
    block(&mut f, 3, vec![], Term::Ret1(d));
    let g = lower_with(&f, &[]).unwrap();
    assert_eq!(g.blocks.len(), 2);
    for x in inputs() { check(&f, &g, &[x]); }
    // A second use of a temporary must keep its definition on that edge.
    f.blocks[3].term = Term::Ret1(inner);
    assert!(lower_with(&f, &[]).is_none());
}

/// Letters, an underscore and digits go to one block, everything else to the other.
/// `letters_first`: the folded letter range leads the chain, else the underscore does.
fn identifier(letters_first: bool) -> Func {
    let mut f = body(5, 1);
    let x = f.params[0];
    let [a, b, c, lower, delta, digit] = std::array::from_fn(|_| f.vreg(Cls::I));
    let letters = usize::from(!letters_first);
    block(&mut f, letters, vec![Inst::IBinI(IOp::Or, U64, lower, x.vreg, 32), Inst::IBinI(IOp::Sub, U64, delta, lower, 97),
        Inst::ICmpI(Cond::Le, false, a, delta, 25)], Term::Branch(a, 3, letters as u32 + 1));
    block(&mut f, 1 - letters, vec![Inst::ICmpI(Cond::Eq, true, b, x.vreg, 95)], Term::Branch(b, 3, 2 - letters as u32));
    block(&mut f, 2, vec![Inst::IBinI(IOp::Sub, U64, digit, x.vreg, 48), Inst::ICmpI(Cond::Lt, false, c, digit, 10)], Term::Branch(c, 3, 4));
    block(&mut f, 3, vec![], Term::Ret1(x.vreg));
    block(&mut f, 4, vec![], Term::Unreachable);
    f
}

/// A character class over more than 64 values picks its word first.
fn selects_word(f: &Func) -> bool {
    f.blocks.iter().flat_map(|b| b.insts).any(|i| matches!(i, Inst::Sel(..)))
}

#[test]
fn a_leading_range_with_most_cases_stays_ahead_of_masks_and_trees() {
    let mut f = identifier(true);
    let g = lower_with(&f, &[]).unwrap();
    // One folded test settles a letter: no word select, no pivot.
    assert!(matches!(g.blocks.insts(0), [Inst::IBinI(IOp::Or, _, _, _, 32),
        Inst::IBinI(IOp::Sub, _, _, _, 97), Inst::ICmpI(Cond::Le, false, _, _, 25)]));
    let Term::Branch(_, hit, _) = g.blocks[0].term else { unreachable!() };
    assert!(matches!(g.blocks[hit as usize].term, any_ret!()));
    assert!(!selects_word(&g));
    for x in inputs() { check(&f, &g, &[x]); }

    // Counts overrule the width of the range.
    f.blocks.set_count(0, 100.0);
    f.blocks.set_count(3, 20.0);
    let g = lower_with(&f, &[]).unwrap();
    assert!(selects_word(&g));
    for x in inputs() { check(&f, &g, &[x]); }

    // An unfolded range ahead of separate targets, over a span a tree would split.
    let mut f = body(8, 1);
    let x = f.params[0];
    let [delta, lead, result] = std::array::from_fn(|_| f.vreg(Cls::I));
    block(&mut f, 0, vec![Inst::IBinI(IOp::Sub, U64, delta, x.vreg, 97), Inst::ICmpI(Cond::Le, false, lead, delta, 25)], Term::Branch(lead, 4, 1));
    for (i, (k, to)) in [(34, 5), (95, 4), (200, 6)].into_iter().enumerate() {
        let c = f.vreg(Cls::I);
        block(&mut f, i + 1, vec![Inst::ICmpI(Cond::Eq, false, c, x.vreg, k)], Term::Branch(c, to, if i == 2 { 7 } else { i as u32 + 2 }));
    }
    for i in 4..8 { block(&mut f, i, vec![Inst::IBinI(IOp::Xor, U64, result, x.vreg, i as i64)], Term::Ret1(result)); }
    let g = lower_with(&f, &["-lateif"]).unwrap();
    assert!(matches!(g.blocks.insts(0), [Inst::IBinI(IOp::Sub, _, _, _, 97), Inst::ICmpI(Cond::Le, false, _, _, 25)]));
    for x in inputs() { check(&f, &g, &[x]); }
    #[cfg(all(any(target_os = "linux", target_os = "macos"), any(target_arch = "aarch64", target_arch = "x86_64")))]
    for flags in [&[][..], &["-swmask"]] { native_dispatch(&f, flags, inputs()); }
}

#[test]
fn a_short_leading_range_yields_to_the_compact_form() {
    // Ten digits do not outweigh the 26 letters behind them.
    let mut f = body(5, 1);
    let x = f.params[0];
    let [a, b, c, digit, folded, delta, result] = std::array::from_fn(|_| f.vreg(Cls::I));
    block(&mut f, 0, vec![Inst::IBinI(IOp::Sub, U64, digit, x.vreg, 48), Inst::ICmpI(Cond::Le, false, a, digit, 9)], Term::Branch(a, 3, 1));
    block(&mut f, 1, vec![Inst::ICmpI(Cond::Eq, false, b, x.vreg, 95)], Term::Branch(b, 3, 2));
    block(&mut f, 2, vec![Inst::IBinI(IOp::Or, U64, folded, x.vreg, 32), Inst::IBinI(IOp::Sub, U64, delta, folded, 97),
        Inst::ICmpI(Cond::Le, false, c, delta, 25)], Term::Branch(c, 3, 4));
    for i in [3, 4] { block(&mut f, i, vec![Inst::IBinI(IOp::Xor, U64, result, x.vreg, i as i64)], Term::Ret1(result)); }
    let g = lower_with(&f, &["-lateif"]).unwrap();
    assert!(selects_word(&g));
    for x in inputs() { check(&f, &g, &[x]); }
    #[cfg(all(any(target_os = "linux", target_os = "macos"), any(target_arch = "aarch64", target_arch = "x86_64")))]
    for flags in [&[][..], &["-swmask"]] { native_dispatch(&f, flags, inputs()); }

    // Unless the digits are what the input holds.
    f.blocks.set_count(0, 100.0);
    f.blocks.set_count(3, 90.0);
    let g = lower_with(&f, &["-lateif"]).unwrap();
    assert!(matches!(g.blocks.insts(0), [Inst::IBinI(IOp::Sub, _, _, _, 48), Inst::ICmpI(Cond::Le, false, _, _, 9)]));
    for x in inputs() { check(&f, &g, &[x]); }
}

#[test]
fn ascii_masks_and_folded_ranges() {
    let mut f = identifier(false);
    let x = f.params[0];
    let [a, b] = std::array::from_fn(|_| f.vreg(Cls::I));
    let g = lower_with(&f, &[]).unwrap();
    assert_eq!(g.blocks.iter().filter(|b| matches!(b.term, Term::Branch(..))).count(), 2);
    assert!(g.blocks.iter().flat_map(|b| b.insts).any(|i| matches!(i, Inst::Sel(..))));
    for x in inputs() { check(&f, &g, &[x]); }
    assert!(lower_with(&f, &["-swmask"]).is_none());

    // Both singleton tests differ only in the case bit.
    block(&mut f, 0, vec![Inst::ICmpI(Cond::Ne, false, a, x.vreg, 88)], Term::Branch(a, 1, 3));
    block(&mut f, 1, vec![Inst::ICmpI(Cond::Eq, false, b, x.vreg, 120)], Term::Branch(b, 3, 4));
    let g = lower_with(&f, &[]).unwrap();
    assert!(matches!(g.blocks.insts(0)[0], Inst::IBinI(IOp::Or, _, _, _, 32)));
    for x in inputs() { check(&f, &g, &[x]); }
}

#[test]
fn conditional_updates_do_not_clobber_inputs_or_speculate_traps() {
    let mut f = body(4, 3);
    let (c, x, y) = (f.params[0].vreg, f.params[1].vreg, f.params[2].vreg);
    let tmp = f.vreg(Cls::I);
    block(&mut f, 0, vec![], Term::Branch(c, 1, 2));
    block(&mut f, 1, vec![Inst::IBinI(IOp::Add, U64, tmp, x, 1), Inst::Mov(x, tmp)], Term::Jump(3));
    block(&mut f, 2, vec![Inst::IBin(IOp::Sub, U64, x, y, x)], Term::Jump(3));
    block(&mut f, 3, vec![], Term::Ret1(x));
    for (t, e) in [(1, 2), (1, 3), (3, 2)] {
        f.blocks[0].term = Term::Branch(c, t, e);
        let g = lower_with(&f, &[]).unwrap();
        assert!(matches!(g.blocks.insts(0).last(), Some(Inst::Sel(..))));
        assert!(lower_with(&f, &["-lateif"]).is_none());
        for v in inputs() {
            for cond in [0, 1, u64::MAX] { check(&f, &g, &[cond, v, v.rotate_left(21)]); }
        }
    }
    f.blocks[0].term = Term::Branch(c, 1, 3);
    f.blocks.set_count(0, 100.0);
    f.blocks.set_count(1, 1.0);
    assert!(lower_with(&f, &[]).is_none());
    f.blocks.set_count(0, -1.0);
    for op in [Inst::IBin(IOp::Div, U64, x, x, y), Inst::IBin(IOp::Rem, U64, x, x, y),
        Inst::Load(Mem::Int(1, false), x, y, 0), Inst::Store(Mem::Int(1, false), y, 0, x)] {
        block(&mut f, 1, vec![op], Term::Jump(3));
        assert!(lower_with(&f, &[]).is_none());
    }
}

#[test]
fn short_circuit_to_direct_returns() {
    let mut f = body(4, 2);
    let (x, y) = (f.params[0], f.params[1]);
    let [a, b, d, e] = std::array::from_fn(|_| f.vreg(Cls::I));
    block(&mut f, 0, vec![Inst::ICmpI(Cond::Gt, false, a, x.vreg, 57)], Term::Branch(a, 1, 3));
    block(&mut f, 1, vec![Inst::ICmpI(Cond::Gt, true, b, y.vreg, 10)], Term::Branch(b, 2, 3));
    block(&mut f, 2, vec![Inst::IBinI(IOp::Sub, U64, d, x.vreg, 55)], Term::Ret1(d));
    block(&mut f, 3, vec![Inst::IBinI(IOp::Sub, U64, e, x.vreg, 48)], Term::Ret1(e));
    let g = lower_with(&f, &[]).unwrap();
    assert_eq!(g.blocks.len(), 1);
    for v in inputs() {
        for radix in [0, 10, 11, u64::MAX] { check(&f, &g, &[v, radix]); }
    }
}

#[test]
fn ascii_guard_has_a_distinct_non_ascii_exit() {
    // Whitespace, ordinary ASCII and non-ASCII follow three different paths.
    let mut f = body(9, 1);
    let x = f.params[0];
    for (i, k) in [32, 9, 10, 13, 12, 128].into_iter().enumerate() {
        let c = f.vreg(Cls::I);
        let (cond, yes, no) = if i == 5 { (Cond::Lt, 7, 8) } else { (Cond::Eq, 6, i as u32 + 1) };
        block(&mut f, i, vec![Inst::ICmpI(cond, false, c, x.vreg, k)], Term::Branch(c, yes, no));
    }
    block(&mut f, 6, vec![], Term::Ret1(x.vreg));
    block(&mut f, 7, vec![], Term::Unreachable);
    let r = f.vreg(Cls::I);
    block(&mut f, 8, vec![Inst::INot(U64, r, x.vreg)], Term::Ret1(r));
    let g = lower_with(&f, &[]).unwrap();
    assert_eq!(g.blocks.iter().filter(|b| matches!(b.term, Term::Branch(..))).count(), 2);
    for v in inputs() { check(&f, &g, &[v]); }
}

#[cfg(all(any(target_os = "linux", target_os = "macos"), any(target_arch = "aarch64", target_arch = "x86_64")))]
#[test]
fn native_packed_matches_evaluator_at_word_boundaries() {
    #[cfg(target_arch = "aarch64")]
    use crate::arm64 as native;
    #[cfg(target_arch = "x86_64")]
    use crate::x64 as native;
    let mut seed = 0x7394_3b62;
    for (n, mask) in [(16, 255), (32, 15), (64, 3), (128, 1)] {
        let keys: Vec<_> = (0..n).filter(|i| i % 7 != 3).map(|i| i - 16).collect();
        let mut values = vec![0];
        values.extend(keys.iter().map(|_| (random(&mut seed) & mask) as i64));
        let f = cases(&keys, &values, false);
        let g = lower_with(&f, &[]).unwrap();
        assert_eq!(g.blocks.len(), 1);
        let mut opts = relax_session::Options::default();
        opts.no_jump_tables = true;
        let compiled = native::compile(&opts, &g, &native::Env::standalone(true)).unwrap();
        assert!(compiled.relocs.is_empty());
        let code = crate::exec::Code::new(&compiled.code).unwrap();
        // SAFETY: the standalone leaf takes and returns a word and the
        // executable mapping is live for every call.
        let run: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
        for x in inputs().chain((1..=17).map(|i| 0u64.wrapping_sub(i))) {
            let input = EvalInput { args: vec![Arg::I(x)], ..Default::default() };
            let expected = eval(&f, &input);
            assert_eq!(eval(&g, &input), expected);
            let EvalOutcome::Return(vals, _) = expected else { unreachable!() };
            assert_eq!(vals, [crate::rir_eval::Val::I(run(x))], "x={x} n={n}");
        }
    }
}
