use super::*;
use relax_backend::rir::{BlockBuf, Callee, Cls, Func, Inst, Term};

#[test]
fn a_site_keeps_four_targets_and_the_frequent_ones_are_chosen() {
    let ic = IndirectSiteIc::new();
    for (target, n) in [(0x10u64, 3), (0x20, 60), (0x30, 30), (0x40, 4), (0x50, 2), (0x60, 1)] {
        for _ in 0..n {
            relax_ic_record(&ic, target);
        }
    }
    let seen = ic.snapshot();
    assert_eq!(seen, ([(0x10, 3), (0x20, 60), (0x30, 30), (0x40, 4)], 3), "the first four addresses, the rest together");
    assert_eq!(devirt_choose(seen, 32), Some((vec![(0x20, 60), (0x30, 30)], 100)), "most frequent first, as few as cover 85%");
    assert_eq!(devirt_choose(seen, 101), None, "too few calls");
    let spread = ([(1, 10), (2, 10), (3, 10), (4, 10)], 80);
    assert_eq!(devirt_choose(spread, 32), None, "twelve even targets: the four remembered cover a third");
    assert_eq!(devirt_choose(([(1, 40), (0, 0), (0, 0), (0, 0)], 0), 32), Some((vec![(1, 40)], 40)), "one target");
    assert_eq!(devirt_choose(([(1, 9), (2, 8), (3, 8), (4, 8)], 0), 32).map(|x| x.0.len()), Some(4), "four even targets");
}

#[test]
fn a_full_site_is_no_longer_recorded_into() {
    let sites: &'static [IndirectSiteIc] = Box::leak(vec![IndirectSiteIc::new(), IndirectSiteIc::new()].into_boxed_slice());
    for k in 0..IC_SAMPLES {
        assert_eq!(sites[0].full.load(Ordering::Relaxed), 0, "after {k} calls");
        sites[0].record(0x10);
    }
    assert_eq!(sites[0].full.load(Ordering::Relaxed), 1, "full at IC_SAMPLES");
    let mut f = caller();
    let keys: Vec<IcKey> = indirect_sites(&f).iter().map(|x| x.2).collect();
    ic_instrument(&mut f, &keys, sites, relax_backend::rir::Sym::new(1));
    f.verify().unwrap();
    let calls = f.blocks.iter().filter(|b| matches!(b.insts.last().and_then(|i| f.ops.as_call(i)), Some(relax_backend::rir::CallRef { callee: Callee::Indirect(_), .. }))).count();
    assert_eq!((calls, indirect_sites(&f).len()), (1, 2), "the invoked call still ends its block: {}", f.dump());
    assert!(f.blocks.iter().any(|b| matches!(b.insts.last().and_then(|i| f.ops.as_call(i)), Some(relax_backend::rir::CallRef { callee: Callee::Indirect(_), .. })) && matches!(b.term, Term::Invoke(1, 2))), "with its edges: {}", f.dump());
    assert_eq!(f.blocks.iter().filter(|b| matches!(b.insts.last().and_then(|i| f.ops.as_call(i)), Some(relax_backend::rir::CallRef { callee: Callee::Host(_), .. }))).map(|b| b.count()).collect::<Vec<_>>(), vec![0.0, 0.0], "the record blocks are cold");
}

/// `f(p, x)`: block 0 calls `p(x)` twice (the second as an invoke), block 1 returns the second
/// result, block 2 resumes.
fn caller() -> Func {
    let mut f = Func::new("caller".into(), 0);
    let (p, x, a, b) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    f.params = vec![p.into(), x.into()];
    f.set_rets([Cls::I]);
    let insts = vec![f.ops.call(Callee::Indirect(p), [x], [a]), Inst::Mov(x, a), f.ops.call(Callee::Indirect(p), [x], [b])];
    f.blocks.push(BlockBuf { pos: vec![7; 3], insts, term: Term::Invoke(1, 2), term_pos: 7, count: 100.0 });
    f.blocks.push(BlockBuf { pos: vec![], insts: vec![], term: Term::Ret1(b), term_pos: 8, count: 100.0 });
    f.blocks.push(BlockBuf { pos: vec![], insts: vec![], term: Term::Resume, term_pos: 9, count: 0.0 });
    f
}

fn callee(params: &[Cls], ret: Cls) -> Func {
    let mut f = Func::new("callee".into(), 0);
    f.params = params.iter().map(|&c| f.vreg(c).into()).collect();
    f.set_rets([ret]);
    let r = f.vreg(ret);
    f.blocks.push(BlockBuf { pos: vec![], insts: vec![], term: Term::Ret1(r), term_pos: 0, count: -1.0 });
    f
}

#[test]
fn a_guarded_site_keeps_the_original_call_and_its_edges() {
    let mut f = caller();
    let keys: Vec<IcKey> = indirect_sites(&f).iter().map(|x| x.2).collect();
    assert_eq!(keys, vec![(7, 0), (7, 1)], "two calls at one position");
    let (good, other_class, large) = (callee(&[Cls::I], Cls::I), callee(&[Cls::F64], Cls::I), {
        let mut g = callee(&[Cls::I], Cls::I);
        let v = g.vreg(Cls::I);
        g.blocks.at_mut(0).set_insts(vec![Inst::Iconst(v, 0); DEVIRT_MAX_INSTS], 0);
        g
    });
    let body = |c: u32| match c { 1 | 2 => Some(&good), 3 => Some(&other_class), 4 => Some(&large), _ => None };
    let plan: Vec<DevirtSite> = keys.iter().map(|&key| DevirtSite { key, arms: vec![(1, 60), (3, 10), (4, 10), (5, 10), (2, 5)], total: 100, spread: false, unnamed: 0 }).collect();
    let guarded = devirt_rewrite(&mut f, &plan, &body);
    f.verify().unwrap();
    assert_eq!(guarded, vec![1, 2, 1, 2], "another class, too large, and no body: no arm");
    let calls: Vec<(Option<u32>, bool, f32)> = f.blocks.iter().filter_map(|b| match b.insts.last() {
        _ if let Some(relax_backend::rir::CallRef { callee: c, args, .. }) = b.insts.last().and_then(|i| f.ops.as_call(i)) => {
            assert_eq!(args.len(), 1);
            Some((match c { Callee::Fn(s) => Some(s), _ => None }, matches!(b.term, Term::Invoke(1, 2)), b.count()))
        }
        _ => None,
    }).collect();
    assert_eq!(calls.len(), 6, "per site two direct calls and the original: {}", f.dump());
    assert_eq!(calls.iter().filter(|c| c.1).count(), 3, "the invoke's three calls keep its edges: {}", f.dump());
    let counts = |slot: Option<u32>| calls.iter().filter(|c| c.0 == slot).map(|c| c.2.round()).collect::<Vec<_>>();
    assert_eq!(counts(None), vec![35.0, 35.0], "the original gets what the guarded targets did not");
    assert_eq!(counts(Some(1)), vec![60.0, 60.0], "{calls:?}");
    // the same under the hint: the large body is admitted
    let mut f = caller();
    f.aux_mut().hints = relax_base::hints::RelaxHints::DEVIRT;
    assert_eq!(devirt_rewrite(&mut f, &plan[..1], &body), vec![1, 4, 2]);
    f.verify().unwrap();
    // a target another call passes a result buffer to gets one from its arm too, no other does
    let mut f = caller();
    let known = f.ops.call_with(Callee::Fn(2), relax_backend::rir::CALL_SRET, &[f.params[1].vreg], &[]);
    f.blocks.at_mut(1).push(known, 8);
    devirt_rewrite(&mut f, &plan, &body);
    let mut flags: Vec<_> = f.blocks.iter().flat_map(|b| b.insts).filter_map(|i| f.ops.as_call(i)).map(|c| (c.slot(), c.sret())).collect();
    flags.sort_unstable();
    flags.dedup();
    assert_eq!(flags, [(None, false), (Some(1), false), (Some(2), true)]);
    let mut untouched = caller();
    assert!(devirt_rewrite(&mut untouched, &plan, &|_| None).is_empty());
    assert_eq!(untouched.blocks.len(), 3, "no target with a body: no change");
}
