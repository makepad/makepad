use relax_backend::{passes, rir::*};

const U64: IntTy = IntTy { bits: 64, signed: false };

fn fill(f: &mut Func, b: u32, insts: Vec<Inst>, term: Term) {
    let b = &mut f.blocks[b as usize];
    b.pos = vec![0; insts.len()];
    b.insts = insts;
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
    f.params = vec![p, v, w];
    f.rets = vec![Cls::I];
    let slot = f.slot(16, 8);
    let entry = f.block();
    let m = Mem::Int(8, false);
    let build = |expose: Vec<Inst>| {
        let mut f = f.clone();
        let mut insts = vec![Inst::SlotAddr(base, slot), Inst::IBinI(IOp::Add, U64, field, base, 8)];
        insts.extend(expose);
        // The call prevents forwarding the address stored to p into ptr.
        insts.extend([
            Inst::Call(Callee::Fn(8), vec![], vec![]), Inst::Load(m, ptr, p, 0),
            Inst::Store(m, field, 0, v), Inst::Store(m, ptr, 0, w), Inst::Load(m, result, field, 0),
        ]);
        fill(&mut f, entry, insts, Term::Ret(vec![result]));
        f
    };
    let check = |mut f: Func, flags: &[&str], forwarded| {
        run(&mut f, flags);
        let expected = if forwarded { Inst::Mov(result, v) } else { Inst::Load(m, result, field, 0) };
        assert_eq!(f.blocks[0].insts.last(), Some(&expected), "{}", f.dump());
    };
    check(build(vec![]), &[], true);
    check(build(vec![]), &["-cseslot"], false);
    let mut indexed = build(vec![]);
    let index = indexed.vreg(Cls::I);
    indexed.params.push(index);
    let b = &mut indexed.blocks[0];
    b.insts.insert(b.insts.len() - 1, Inst::StoreX(m, field, index, 0, 0, w));
    b.pos.push(0);
    check(indexed, &[], false);
    check(build(vec![Inst::Store(m, p, 0, field)]), &[], false);
    check(build(vec![Inst::Call(Callee::Indirect(p), vec![field], vec![])]), &[], false);
    check(build(vec![Inst::Call(Callee::Indirect(field), vec![], vec![])]), &[], false);
    let mut returned = build(vec![]);
    returned.rets.push(Cls::I);
    returned.blocks[0].term = Term::Ret(vec![result, field]);
    check(returned, &[], false);
    let mut call = build(vec![Inst::Call(Callee::Fn(7), vec![field], vec![])]);
    check(call.clone(), &[], false);
    let mut summary = call.clone();
    summary.call_summaries.push((7, IpSummary { flags: IP_VALID, nocapture_mask: 1, ..IpSummary::UNKNOWN }));
    check(summary.clone(), &[], true);
    check(summary, &["-ipsummary"], false);
    call.nocapture.push((Callee::Fn(7), 0, true, None));
    check(call.clone(), &[], false);
    call.nocapture[0].2 = false;
    check(call.clone(), &[], true);
    call.guard_calls.push((0, 7));
    check(call, &[], false);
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
        f.params = vec![x, y];
        f.rets = vec![Cls::I];
        let [entry, left, right] = std::array::from_fn(|_| f.block());
        fill(&mut f, entry, vec![Inst::ICmp(guard, false, c, x, y)], Term::Branch(c, left, right));
        let (a, b) = if swapped { (y, x) } else { (x, y) };
        let cmp = Inst::ICmp(test, signed, d, a, b);
        for arm in [left, right] {
            fill(&mut f, arm, vec![cmp.clone()], Term::Ret(vec![d]));
        }
        let mut disabled = f.clone();
        run(&mut disabled, &["-cserel"]);
        assert_eq!(disabled.dump(), f.dump());
        run(&mut f, &[]);
        for (arm, outcome) in [(left, yes), (right, no)] {
            let expected = outcome.map_or_else(|| cmp.clone(), |n| Inst::Iconst(d, n));
            assert_eq!(f.blocks[arm as usize].insts[0], expected, "{}", f.dump());
        }
    }
}

#[test]
fn relational_facts_expire_on_redefinition_and_loop_backedges() {
    let mut f = Func::new("rel_kill".into(), 0);
    let [x, y, c, pick, d] = std::array::from_fn(|_| f.vreg(Cls::I));
    f.params = vec![x, y, pick];
    f.rets = vec![Cls::I];
    let [entry, split, left, right, header, exit] = std::array::from_fn(|_| f.block());
    fill(&mut f, entry, vec![Inst::ICmp(Cond::Lt, true, c, x, y)], Term::Branch(c, split, exit));
    fill(&mut f, split, vec![], Term::Branch(pick, left, right));
    let cmp = Inst::ICmp(Cond::Ge, true, d, x, y);
    let inc = Inst::IBinI(IOp::Add, U64, x, x, 1);
    fill(&mut f, left, vec![inc.clone(), cmp.clone()], Term::Ret(vec![d]));
    fill(&mut f, right, vec![cmp.clone()], Term::Jump(header));
    fill(&mut f, header, vec![cmp.clone(), inc.clone()], Term::Branch(d, exit, header));
    fill(&mut f, exit, vec![], Term::Ret(vec![x]));
    let mut early = f.clone();
    early.blocks[0].insts.push(inc);
    early.blocks[0].pos.push(0);
    run(&mut early, &[]);
    assert_eq!(early.blocks[right as usize].insts[0], cmp, "operand changed before the branch");
    run(&mut f, &[]);
    assert_eq!(f.blocks[left as usize].insts[1], cmp);
    assert_eq!(f.blocks[right as usize].insts[0], Inst::Iconst(d, 0), "sibling keeps the old value");
    assert_eq!(f.blocks[header as usize].insts[0], cmp, "x changes on the backedge");
}
