use relax_backend::{passes, rir::*};

const U64: IntTy = IntTy { bits: 64, signed: false };

fn fill(f: &mut Func, b: u32, insts: Vec<Inst>, term: Term) {
    let mut b = f.blocks.at_mut(b as usize);
    b.set_insts(insts, 0);
    b.term = term;
}

fn run(f: &mut Func, flags: &[&str]) {
    let mut options = relax_session::Options::default();
    options.opt = flags.iter().map(|t| t.to_string()).collect();
    f.verify().unwrap();
    passes::local_cse(&options, f);
    f.verify().unwrap();
}

#[test]
fn loaded_store_preserves_only_an_uncaptured_slot() {
    let mut f = Func::new("slot_alias".into(), 0);
    let [p, v, w, base, field, ptr, result] = std::array::from_fn(|_| f.vreg(Cls::I));
    f.set_params([p, v, w]);
    f.set_rets([Cls::I]);
    let slot = f.slot(16, 8);
    let entry = f.block();
    let m = Mem::Int(8, false);
    let build = |expose: Vec<Inst>| {
        let mut f = f.clone();
        let mut insts = vec![Inst::SlotAddr(base, slot), Inst::IBinI(IOp::Add, U64, field, base, 8)];
        insts.extend(expose);
        // The call prevents forwarding the address stored to p into ptr.
        insts.extend([
            f.ops.call(Callee::Fn(8), [], []), Inst::Load(m, ptr, p, 0),
            Inst::Store(m, field, 0, v), Inst::Store(m, ptr, 0, w), Inst::Load(m, result, field, 0),
        ]);
        fill(&mut f, entry, insts, Term::Ret1(result));
        f
    };
    let check = |mut f: Func, flags: &[&str], forwarded| {
        run(&mut f, flags);
        let expected = if forwarded { Inst::Mov(result, v) } else { Inst::Load(m, result, field, 0) };
        assert_eq!(f.blocks.insts(0).last(), Some(&expected), "{}", f.dump());
    };
    check(build(vec![]), &[], true);
    check(build(vec![]), &["-cseslot"], false);
    let mut indexed = build(vec![]);
    let index = indexed.vreg(Cls::I);
    indexed.params.push(index.into());
    let mut b = indexed.blocks.at_mut(0);
    b.insert(b.insts().len() - 1, Inst::StoreX(m, field, index, 0, 0, w), 0);
    check(indexed, &[], false);
    check(build(vec![Inst::Store(m, p, 0, field)]), &[], false);
    check(build(vec![OpPool::default().call(Callee::Indirect(p), [field], [])]), &[], false);
    check(build(vec![OpPool::default().call(Callee::Indirect(field), [], [])]), &[], false);
    let mut returned = build(vec![]);
    returned.push_ret(Cls::I);
    returned.blocks[0].term = Term::Ret2([result, field]);
    check(returned, &[], false);
    let mut call = build(vec![OpPool::default().call(Callee::Fn(7), [field], [])]);
    check(call.clone(), &[], false);
    let mut summary = call.clone();
    summary.aux_mut().call_summaries.push((7, IpSummary { flags: IP_VALID, nocapture_mask: 1, ..IpSummary::UNKNOWN }));
    check(summary.clone(), &[], true);
    check(summary, &["-ipsummary"], false);
    call.aux_mut().nocapture.push((Callee::Fn(7), 0, true, None));
    check(call.clone(), &[], false);
    call.aux_mut().nocapture[0].2 = false;
    check(call, &[], true);
}

#[test]
fn relational_facts_follow_both_edges_and_operand_order() {
    use Cond::*;
    for (guard, test, swapped, signed, yes, no) in [
        (Lt, Le, false, false, Some(1), None),
        (Lt, Ge, false, false, Some(0), Some(1)),
        (Lt, Gt, true, false, Some(1), Some(0)),
        (Lt, Ge, false, true, None, None),
        (Lt, Ne, false, true, Some(1), None),
        (Eq, Le, true, true, Some(1), None),
        (Eq, Ne, false, false, Some(0), Some(1)),
    ] {
        let mut f = Func::new("rel_edges".into(), 0);
        let [x, y, c, d] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([x, y]);
        f.set_rets([Cls::I]);
        let [entry, left, right] = std::array::from_fn(|_| f.block());
        fill(&mut f, entry, vec![Inst::ICmp(guard, false, c, x, y)], Term::Branch(c, left, right));
        let (a, b) = if swapped { (y, x) } else { (x, y) };
        let cmp = Inst::ICmp(test, signed, d, a, b);
        for arm in [left, right] {
            fill(&mut f, arm, vec![cmp.clone()], Term::Ret1(d));
        }
        let mut disabled = f.clone();
        run(&mut disabled, &["-cserel"]);
        assert_eq!(disabled.dump(), f.dump());
        run(&mut f, &[]);
        for (arm, outcome) in [(left, yes), (right, no)] {
            let expected = outcome.map_or_else(|| cmp.clone(), |n| Inst::Iconst(d, n));
            assert_eq!(f.blocks.insts(arm as usize)[0], expected, "{}", f.dump());
        }
    }
}

#[test]
fn relational_facts_expire_on_redefinition_and_loop_backedges() {
    let mut f = Func::new("rel_kill".into(), 0);
    let [x, y, c, pick, d] = std::array::from_fn(|_| f.vreg(Cls::I));
    f.set_params([x, y, pick]);
    f.set_rets([Cls::I]);
    let [entry, split, left, right, header, exit] = std::array::from_fn(|_| f.block());
    fill(&mut f, entry, vec![Inst::ICmp(Cond::Lt, true, c, x, y)], Term::Branch(c, split, exit));
    fill(&mut f, split, vec![], Term::Branch(pick, left, right));
    let cmp = Inst::ICmp(Cond::Ge, true, d, x, y);
    let inc = Inst::IBinI(IOp::Add, U64, x, x, 1);
    fill(&mut f, left, vec![inc.clone(), cmp.clone()], Term::Ret1(d));
    fill(&mut f, right, vec![cmp.clone()], Term::Jump(header));
    fill(&mut f, header, vec![cmp.clone(), inc.clone()], Term::Branch(d, exit, header));
    fill(&mut f, exit, vec![], Term::Ret1(x));
    let mut early = f.clone();
    early.blocks.at_mut(0).push(inc, 0);
    run(&mut early, &[]);
    assert_eq!(early.blocks.insts(right as usize)[0], cmp, "operand changed before the branch");
    run(&mut f, &[]);
    assert_eq!(f.blocks.insts(left as usize)[1], cmp);
    assert_eq!(f.blocks.insts(right as usize)[0], Inst::Iconst(d, 0), "sibling keeps the old value");
    assert_eq!(f.blocks.insts(header as usize)[0], cmp, "x changes on the backedge");
}

#[test]
fn a_shared_load_keeps_only_the_marks_both_had() {
    // one twin's type is a nonzero range, the other's any integer; beside it, a narrower twin
    for (twin, kept) in [(None, false), (Some((8, 0, 9)), false), (Some((8, 2, 5)), true)] {
        let mut f = Func::new("marks".into(), 0);
        let [p, x, y, r] = std::array::from_fn(|_| f.vreg(Cls::I));
        f.set_params([p]);
        f.set_rets([Cls::I]);
        let entry = f.block();
        let load = |d| Inst::Load(Mem::Int(8, false), d, p, 0);
        f.mark(x, NONNULL);
        f.add_range(x, 8, 1, 9);
        if let Some((n, lo, hi)) = twin { f.add_range(y, n, lo, hi); }
        fill(&mut f, entry, vec![load(x), load(y), Inst::IBin(IOp::Xor, U64, r, x, y)], Term::Ret1(r));
        run(&mut f, &[]);
        assert_eq!(f.blocks.insts(entry as usize)[1], Inst::Mov(y, x));
        assert!(!f.has(x, NONNULL), "the unmarked twin's value may be null");
        assert_eq!(f.range_of(x), kept.then_some((8, 1, 9)), "twin {twin:?}");
    }
}

#[test]
fn a_shared_load_intersects_the_ranges_of_every_width() {
    type Marks = &'static [(u8, u64, u64)];
    let cases: [(Marks, Marks, Marks); 5] = [
        // (the kept load's, its twin's, what stays)
        (&[(4, 1, 9), (1, 0, 1)], &[(4, 1, 9)], &[(4, 1, 9)]),
        (&[(4, 1, 9), (1, 0, 1)], &[(1, 0, 1)], &[(1, 0, 1)]),
        (&[(4, 1, 9), (1, 0, 1)], &[(1, 0, 1), (4, 2, 5)], &[(4, 1, 9), (1, 0, 1)]),
        (&[(4, 1, 9), (1, 0, 1)], &[(4, 0, 9), (1, 0, 2)], &[]),
        // the last of a width counts
        (&[(4, 1, 9)], &[(4, 1, 9), (4, 0, 20)], &[]),
    ];
    // twins in one block (local_cse), and the twin in a later one (forward_loads)
    for across in [false, true] {
        for (kept, twin, stays) in cases {
            let mut f = Func::new("widths".into(), 0);
            let [p, x, y, r] = std::array::from_fn(|_| f.vreg(Cls::I));
            f.set_params([p]);
            f.set_rets([Cls::I]);
            let load = |d| Inst::Load(Mem::Int(4, false), d, p, 0);
            for &(n, lo, hi) in kept { f.add_range(x, n, lo, hi); }
            for &(n, lo, hi) in twin { f.add_range(y, n, lo, hi); }
            let xor = Inst::IBin(IOp::Xor, U64, r, x, y);
            let entry = f.block();
            if across {
                let [next, exit] = [(); 2].map(|_| f.block());
                fill(&mut f, entry, vec![load(x)], Term::Branch(x, next, exit));
                fill(&mut f, next, vec![load(y), xor], Term::Ret1(r));
                fill(&mut f, exit, vec![], Term::Ret1(x));
                f.verify().unwrap();
                assert!(passes::forward_loads(&relax_session::Options::default(), &mut f));
                f.verify().unwrap();
                assert_eq!(f.blocks.insts(next as usize)[0], Inst::Mov(y, x));
            } else {
                fill(&mut f, entry, vec![load(x), load(y), xor], Term::Ret1(r));
                run(&mut f, &[]);
                assert_eq!(f.blocks.insts(entry as usize)[1], Inst::Mov(y, x));
            }
            let left: Vec<_> = f.aux().ranged.iter().filter(|m| m.0 == x).map(|m| (m.1, m.2, m.3)).collect();
            assert_eq!(left, stays, "across {across}: {kept:?} with {twin:?}");
        }
    }
}
