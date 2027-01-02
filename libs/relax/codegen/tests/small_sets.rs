//! fold_small_sets: compares and selects decided by the few values their operands can hold
//! (tuple `lt` through `Ordering` as an i8, tested against ControlFlow's niche 254).
use relax_backend::rir::*;
use relax_codegen::opt::fold_small_sets;

fn push(f: &mut Func, i: Inst) {
    f.blocks.at_mut(0).push(i, 1);
}

/// f(a, b): o = a < b ? -1 : ((a == b) ^ 1); t = (o as i8) & 255; returns (t != k, t <= 1, o)
fn ordering(k: i64) -> (Func, [VReg; 3]) {
    let mut f = Func::new("ordering".into(), 0);
    let (a, b) = (f.vreg(Cls::I), f.vreg(Cls::I));
    f.set_params([a, b]);
    f.set_rets([Cls::I, Cls::I, Cls::I]);
    f.block();
    let v: Vec<VReg> = (0..9).map(|_| f.vreg(Cls::I)).collect();
    push(&mut f, Inst::ICmp(Cond::Lt, false, v[0], a, b));
    push(&mut f, Inst::ICmp(Cond::Eq, false, v[1], a, b));
    push(&mut f, Inst::IBinI(IOp::Xor, U64, v[2], v[1], 1));
    push(&mut f, Inst::Iconst(v[3], -1));
    push(&mut f, Inst::Sel(v[4], v[0], v[3], v[2]));
    push(&mut f, Inst::Conv(Conv::IntToInt(IntTy { bits: 8, signed: true }), v[5], v[4]));
    push(&mut f, Inst::IBinI(IOp::And, U64, v[6], v[5], 255));
    push(&mut f, Inst::ICmpI(Cond::Ne, false, v[7], v[6], k));
    push(&mut f, Inst::ICmpI(Cond::Le, false, v[8], v[6], 1));
    f.blocks[0].term = Term::Ret3([v[7], v[8], v[4]]);
    f.verify().unwrap();
    (f, [v[7], v[8], v[4]])
}

fn def(f: &Func, v: VReg) -> Inst {
    f.blocks.insts(0).iter().find(|i| {
        let mut d = false;
        relax_backend::regalloc::for_defs(&f.ops, i, |x| d |= x == v);
        d
    }).cloned().unwrap()
}

#[test]
fn a_niche_no_ordering_value_has_is_never_equal() {
    let (mut f, [ne, le, _]) = ordering(254);
    assert!(fold_small_sets(&mut f));
    f.verify().unwrap();
    assert!(matches!(def(&f, ne), Inst::Iconst(_, 1)), "{}", f.dump());
    // t is 255, 0 or 1: `t <= 1` is not decided
    assert!(matches!(def(&f, le), Inst::ICmpI(..)));
}

#[test]
fn a_value_in_the_set_is_left_alone() {
    // 255 is Less: the compare depends on the operands
    let (mut f, [ne, ..]) = ordering(255);
    fold_small_sets(&mut f);
    assert!(matches!(def(&f, ne), Inst::ICmpI(..)));
}

#[test]
fn a_select_on_a_decided_condition_is_a_copy() {
    let (mut f, [ne, _, o]) = ordering(254);
    // s = (t != 254) ? a : b
    let (a, b) = (f.params[0].vreg, f.params[1].vreg);
    let s = f.vreg(Cls::I);
    push(&mut f, Inst::Sel(s, ne, a, b));
    f.blocks[0].term = Term::Ret3([s, o, o]);
    assert!(fold_small_sets(&mut f));
    assert!(matches!(def(&f, s), Inst::Mov(_, x) if x == a), "{}", f.dump());
}

#[test]
fn a_constant_defined_on_two_paths_is_one_value() {
    // the -1 arm is a vreg assigned -1 twice (one constant per path after jump threading)
    let (mut f, [ne, ..]) = ordering(254);
    let k = f.blocks.insts(0).iter().position(|i| matches!(i, Inst::Iconst(_, -1))).unwrap();
    let Inst::Iconst(m1, _) = f.blocks.insts(0)[k] else { unreachable!() };
    f.blocks.at_mut(0).insert(k, Inst::Iconst(m1, -1), 1);
    assert!(fold_small_sets(&mut f));
    assert!(matches!(def(&f, ne), Inst::Iconst(_, 1)), "{}", f.dump());
}

/// b0: x < y ? b1 : b2; b1: tag = -1; b2: tag = x == y ? 0 : 1, by a branch; b5: the test of the
/// tag as an i8 against `k`, returned.
fn three_way(signed: bool, c: Cond, k: i64) -> Func {
    let mut f = Func::new("three_way".into(), 0);
    let [x, y, lt, eq, tag, wide, r] = std::array::from_fn(|_| f.vreg(Cls::I));
    f.set_params([x, y]);
    f.push_ret(Cls::I);
    for _ in 0..6 { f.block(); }
    let mut set = |b: usize, insts: Vec<Inst>, term: Term| { f.blocks.at_mut(b).set_insts(insts, 1); f.blocks[b].term = term; };
    set(0, vec![Inst::ICmp(Cond::Lt, signed, lt, x, y)], Term::Branch(lt, 1, 2));
    set(1, vec![Inst::Iconst(tag, -1)], Term::Jump(5));
    set(2, vec![Inst::ICmp(Cond::Eq, false, eq, y, x)], Term::Branch(eq, 3, 4));
    set(3, vec![Inst::Iconst(tag, 0)], Term::Jump(5));
    set(4, vec![Inst::Iconst(tag, 1)], Term::Jump(5));
    set(5, vec![Inst::Conv(Conv::IntToInt(IntTy { bits: 8, signed: true }), wide, tag), Inst::ICmpI(c, true, r, wide, k)], Term::Ret1(r));
    f.verify().unwrap();
    f
}

fn same_results(before: &Func, after: &Func) {
    use relax_backend::rir_eval::{eval, Arg, EvalInput, EvalOutcome};
    after.verify().unwrap();
    for x in [0, 1, 7, u64::MAX, i64::MAX as u64] {
        for y in [0, 1, 7, u64::MAX, i64::MIN as u64] {
            let input = EvalInput { args: vec![Arg::I(x), Arg::I(y)], bufs: vec![], ro: vec![] };
            let expected = eval(before, &input);
            assert!(matches!(expected, EvalOutcome::Return(..)), "{expected:?}");
            assert_eq!(eval(after, &input), expected, "{x} {y} {}", after.dump());
        }
    }
}

#[test]
fn a_test_of_an_ordering_reads_the_compare() {
    for signed in [false, true] {
        for c in [Cond::Eq, Cond::Ne, Cond::Lt, Cond::Le, Cond::Gt, Cond::Ge] {
            for k in -2..=2 {
                let f = three_way(signed, c, k);
                let mut g = f.clone();
                assert!(fold_small_sets(&mut g));
                same_results(&f, &g);
                // the tag is gone, and with it the ways that made it
                assert!(matches!(g.blocks[0].term, Term::Jump(5)), "{}", g.dump());
                assert_eq!(g.blocks.insts(5).len(), 1);
            }
        }
    }
    let mut f = three_way(false, Cond::Eq, 1);
    fold_small_sets(&mut f);
    assert!(matches!(f.blocks.insts(5)[0], Inst::ICmp(Cond::Gt, false, ..)));
}

#[test]
fn an_ordering_of_other_values_keeps_its_test() {
    // the second compare reads the other sign: its outcome does not follow from the first
    let mut f = three_way(true, Cond::Eq, 1);
    let Inst::ICmp(_, _, eq, y, x) = f.blocks.insts(2)[0] else { unreachable!() };
    f.blocks.at_mut(2).set(0, Inst::ICmp(Cond::Gt, false, eq, y, x));
    let mut g = f.clone();
    fold_small_sets(&mut g);
    same_results(&f, &g);
    assert!(matches!(g.blocks[0].term, Term::Branch(..)));
    // an operand changed on the way
    let mut f = three_way(false, Cond::Eq, 1);
    f.blocks.at_mut(4).push(Inst::Iconst(x, 3), 1);
    let mut g = f.clone();
    fold_small_sets(&mut g);
    same_results(&f, &g);
    assert!(matches!(g.blocks[0].term, Term::Branch(..)));
    // a way in from elsewhere brings its own tag
    let mut f = three_way(false, Cond::Eq, 1);
    let (tag, other) = (f.blocks.insts(1)[0], f.vreg(Cls::I));
    let Inst::Iconst(tag, _) = tag else { unreachable!() };
    let (entry, side) = (f.block() as usize, f.block() as usize);
    f.blocks[entry].term = Term::Jump(5);
    f.blocks[side].term = Term::Jump(5);
    let x = f.params[0].vreg;
    let (insts, term) = (f.blocks.insts(0).to_vec(), Term::Branch(match f.blocks.insts(0)[0] { Inst::ICmp(_, _, lt, ..) => lt, _ => unreachable!() }, 1, 2));
    f.blocks.at_mut(entry).set_insts(insts, 1);
    f.blocks[entry].term = term;
    f.blocks.at_mut(side).set_insts(vec![Inst::Iconst(tag, 1)], 1);
    f.blocks.at_mut(0).set_insts(vec![Inst::ICmpI(Cond::Eq, false, other, x, 7)], 1);
    f.blocks[0].term = Term::Branch(other, side as u32, entry as u32);
    let mut g = f.clone();
    fold_small_sets(&mut g);
    same_results(&f, &g);
    assert!(matches!(g.blocks[entry].term, Term::Branch(..)));
}

/// The function starts in the block the ways meet in, or in one of the ways: the first pass over
/// the test has not seen the compare.
#[test]
fn an_ordering_the_entry_brings_keeps_its_test() {
    use relax_backend::rir_eval::{eval, Arg, EvalInput, EvalOutcome};
    for entry_is_way in [false, true] {
        let mut f = Func::new("entry".into(), 0);
        let [x, y, n, tag, lt, eq, r, done] = std::array::from_fn(|_| f.vreg(Cls::I));
        if entry_is_way { f.set_params([x, y, n]) } else { f.set_params([x, y, n, tag]) }
        f.push_ret(Cls::I);
        for _ in 0..7 { f.block(); }
        // the join is b0, or b5 behind b0, which sets the tag to 1
        let (join, greater) = if entry_is_way { (5, 0) } else { (0, 5) };
        let mut set = |b: u32, insts: Vec<Inst>, term: Term| { f.blocks.at_mut(b as usize).set_insts(insts, 1); f.blocks[b as usize].term = term; };
        set(join, vec![Inst::ICmpI(Cond::Eq, true, r, tag, 1), Inst::IBinI(IOp::Sub, IntTy { bits: 64, signed: false }, n, n, 1), Inst::ICmpI(Cond::Eq, false, done, n, 0)], Term::Branch(done, 6, 1));
        set(1, vec![Inst::ICmp(Cond::Lt, false, lt, x, y)], Term::Branch(lt, 2, 3));
        set(2, vec![Inst::Iconst(tag, -1)], Term::Jump(join));
        set(3, vec![Inst::ICmp(Cond::Eq, false, eq, x, y)], Term::Branch(eq, 4, greater));
        set(4, vec![Inst::Iconst(tag, 0)], Term::Jump(join));
        set(greater, vec![Inst::Iconst(tag, 1)], Term::Jump(join));
        set(6, vec![], Term::Ret1(r));
        f.verify().unwrap();
        let mut g = f.clone();
        fold_small_sets(&mut g);
        g.verify().unwrap();
        for (x, y) in [(1, 2), (2, 2), (3, 2)] {
            for n in 1..=3 {
                let mut args = vec![Arg::I(x), Arg::I(y), Arg::I(n)];
                if !entry_is_way { args.push(Arg::I(1)); }
                let input = EvalInput { args, bufs: vec![], ro: vec![] };
                let expected = eval(&f, &input);
                assert!(matches!(expected, EvalOutcome::Return(..)), "{expected:?}");
                assert_eq!(eval(&g, &input), expected, "{x} {y} {n} {}", g.dump());
            }
        }
    }
}
