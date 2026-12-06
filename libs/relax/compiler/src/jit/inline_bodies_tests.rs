use super::*;
use relax_backend::rir::{Callee, Cls, Func, Inst, Term};

fn fill(f: &mut Func, blocks: Vec<(Vec<Inst>, Term)>) {
    for (insts, term) in blocks {
        let b = f.block() as usize;
        f.blocks[b].pos = vec![0; insts.len()];
        f.blocks[b].insts = insts;
        f.blocks[b].term = term;
    }
}

/// `callee` called in a loop whose exit test no pass can fold: invoked, or a plain call.
fn looping(name: &str, test: u32, callee: u32, invoke: bool) -> Func {
    let mut f = Func::new(name.into(), 0);
    let c = f.vreg(Cls::I);
    fill(&mut f, vec![
        (vec![], Term::Jump(1)),
        (vec![Inst::Call(Callee::Fn(test), vec![], vec![c])], Term::Branch(c, 2, 3)),
        (vec![Inst::Call(Callee::Fn(callee), vec![], vec![])], if invoke { Term::Invoke(1, 4) } else { Term::Jump(1) }),
        (vec![], Term::Ret(vec![])),
        (vec![], Term::Resume),
    ]);
    f
}

/// The shape of recursive drop glue: `a` runs `h` in a loop, `h`'s cleanup calls `b`, `b` runs
/// `a` in a loop. Only `h`'s cold block closes the cycle, and inlining `h` at `a`'s invoke turns
/// that block into a site in `a`'s loop.
#[test]
fn a_cycle_only_a_cold_block_closes_ends() {
    const ROOT: u32 = 0xF100_0000;
    const A: u32 = ROOT + 1;
    const H: u32 = ROOT + 2;
    const B: u32 = ROOT + 3;
    const TEST: u32 = ROOT + 4;
    const LEAF: u32 = ROOT + 5;
    let always = relax_codegen::opt::ATTR_ALWAYS;
    let mut h = Func::new("h".into(), 0);
    fill(&mut h, vec![
        (vec![Inst::Call(Callee::Fn(LEAF), vec![], vec![])], Term::Invoke(1, 2)),
        (vec![], Term::Ret(vec![])),
        (vec![Inst::Call(Callee::Fn(B), vec![], vec![])], Term::Resume),
    ]);
    let snap = vec![
        (A, std::sync::Arc::new(looping("a", TEST, H, true)), always),
        (H, std::sync::Arc::new(h), always),
        (B, std::sync::Arc::new(looping("b", TEST, A, false)), always),
    ];
    let options = crate::options::Options::default();
    let cfg = relax_codegen::opt::OptCfg::from_options(&options);
    // a preparation reads each body a few times: far past that, they are asking for each other
    let reads_of_bodies = std::cell::Cell::new(0u32);
    let get = |c: u32| {
        reads_of_bodies.set(reads_of_bodies.get() + 1);
        assert!(reads_of_bodies.get() < 20_000, "the preparations ask for each other without end");
        snap.iter().find(|x| x.0 == c).map(|x| (&*x.1 as *const Func, x.2))
    };
    let reads = std::cell::RefCell::new(Vec::new());
    let bodies = InlineBodies::new(&options, ROOT, &snap, &get, &reads, &|_, _| false, None, &cfg, &|_| false);
    bodies.prepared(A);
    // `h` has calls only in its cold block and in no snapshot body outside it: nothing to prepare
    assert!(bodies.prepared(H).is_none());
}

/// Each O3 build makes its own copies of the bodies it snapshots: a callee's preparation is
/// shared by what they contain, and any change to what it read (a body, its counts, its
/// attributes) makes it again. A preparation made again equal to the one before keeps its
/// callers' preparations good.
#[test]
fn a_preparation_is_shared_by_content_not_address() {
    isolated_test!(a_preparation_is_shared_by_content_not_address);
    const ROOT: u32 = 0xF200_0000;
    const OUTER: u32 = ROOT + 1;
    const MID: u32 = ROOT + 2;
    const LEAF: u32 = ROOT + 3;
    const TEST: u32 = ROOT + 4;
    let always = relax_codegen::opt::ATTR_ALWAYS;
    // outer calls mid in a loop, mid calls leaf: fresh allocations at every call
    let snapshot = |leaf_value: i64, leaf_count: f32, leaf_attrs: u8| {
        let mut leaf = Func::new("leaf".into(), 0);
        let v = leaf.vreg(Cls::I);
        fill(&mut leaf, vec![(vec![Inst::Iconst(v, leaf_value)], Term::Ret(vec![v]))]);
        leaf.rets = vec![Cls::I];
        leaf.blocks[0].count = leaf_count;
        let mut mid = Func::new("mid".into(), 0);
        let r = mid.vreg(Cls::I);
        fill(&mut mid, vec![(vec![Inst::Call(Callee::Fn(LEAF), vec![], vec![r])], Term::Ret(vec![r]))]);
        mid.rets = vec![Cls::I];
        let mut outer = looping("outer", TEST, MID, false);
        let r = outer.vreg(Cls::I);
        outer.blocks[2].insts = vec![Inst::Call(Callee::Fn(MID), vec![], vec![r])];
        vec![(OUTER, std::sync::Arc::new(outer), relax_codegen::opt::ATTR_XCRATE), (MID, std::sync::Arc::new(mid), always), (LEAF, std::sync::Arc::new(leaf), leaf_attrs)]
    };
    let options = crate::options::Options::default();
    let cfg = relax_codegen::opt::OptCfg::from_options(&options);
    // (the preparations of outer and of mid a build of this snapshot takes, kept alive)
    let prepare = |snap: Vec<(u32, std::sync::Arc<Func>, u8)>, caller_has_pgo| {
        let reads: std::cell::RefCell<Vec<PrepReads>> = std::cell::RefCell::new(Vec::new());
        // (as tier1_optimize's: a preparation's reads of the snapshot are recorded)
        let get = |c: u32| {
            if let Some(r) = reads.borrow_mut().last_mut() { r.bodies.push(c); }
            snap.iter().find(|x| x.0 == c).map(|x| (&*x.1 as *const Func, x.2))
        };
        let bodies = InlineBodies::new(&options, ROOT, &snap, &get, &reads, &|_, _| false, None, &cfg, &|_| false).with_caller_pgo(caller_has_pgo);
        let mid = bodies.get_prepared(MID).expect("mid inlines leaf");
        let outer = bodies.get_prepared(OUTER).expect("outer inlines mid");
        (outer, mid)
    };
    let first = prepare(snapshot(1, -1.0, always), false);
    let same = prepare(snapshot(1, -1.0, always), false);
    assert!(std::sync::Arc::ptr_eq(&first.1, &same.1), "equal bodies at other addresses share the callee's preparation");
    assert!(std::sync::Arc::ptr_eq(&first.0, &same.0), "and its caller's");
    let counted = prepare(snapshot(1, -1.0, always), true);
    assert!(std::sync::Arc::ptr_eq(&first.1, &counted.1), "the counted root reuses the same-crate mid");
    assert!(!std::sync::Arc::ptr_eq(&first.0, &counted.0), "the counted root prepares the cross-crate outer at its own cap");
    assert_eq!(PREP_SHARED.slot_len(MID), 1, "both builds share one mid entry");
    assert_eq!(PREP_SHARED.slot_len(OUTER), 2, "each cap has its own outer entry");
    for (what, snap) in [("body", snapshot(2, -1.0, always)), ("block count", snapshot(1, 7.0, always)), ("attributes", snapshot(1, -1.0, always | relax_codegen::opt::ATTR_HINT))] {
        let changed = prepare(snap, false);
        assert!(!std::sync::Arc::ptr_eq(&first.1, &changed.1), "a callee's changed {what} makes the preparation again");
        assert!(!std::sync::Arc::ptr_eq(&first.0, &changed.0) || first.1.stamp == changed.1.stamp, "a caller keeps its preparation only over an equal one ({what})");
    }
    // the entries made for the changed ones leave the first's in place
    let again = prepare(snapshot(1, -1.0, always), false);
    assert!(std::sync::Arc::ptr_eq(&first.1, &again.1), "the first snapshot's preparation is still shared");
    assert_eq!((&first.0.deps, &first.1.deps), (&vec![MID, LEAF], &vec![LEAF]), "each names the bodies it took, through its callees' preparations too");
    let (entries, bodies, bytes, keys) = prep_shared_mem();
    assert!(entries >= 4 && bodies >= 2 && bytes >= 2 * std::mem::size_of::<Func>() as u64 && keys > 0, "the memory report counts them: {entries} {bodies} {bytes} {keys}");
}

/// The counted copy a build puts a callee's counts on is the one made last for the same body
/// and counts.
#[test]
fn a_counted_copy_is_made_once_per_body_and_counts() {
    isolated_test!(a_counted_copy_is_made_once_per_body_and_counts);
    const SLOT: u32 = 0xF300_0000;
    let mut f = Func::new("f".into(), 0);
    fill(&mut f, vec![(vec![], Term::Jump(1)), (vec![], Term::Ret(vec![]))]);
    let base = std::sync::Arc::new(f.clone());
    let one = counted_body(SLOT, &base, &[3.0, 9.0]);
    assert_eq!((one.blocks[0].count, one.blocks[1].count), (3.0, 9.0), "the counts are on the copy");
    assert!(std::sync::Arc::ptr_eq(&one, &counted_body(SLOT, &base, &[3.0, 9.0])), "same body, same counts: the same copy");
    let two = counted_body(SLOT, &base, &[3.0, 10.0]);
    assert!(!std::sync::Arc::ptr_eq(&one, &two) && two.blocks[1].count == 10.0, "other counts: another copy");
    let other = std::sync::Arc::new(f);
    assert!(!std::sync::Arc::ptr_eq(&two, &counted_body(SLOT, &other, &[3.0, 10.0])), "another body: another copy");
    assert_ne!(stamp_of(SLOT, &one), stamp_of(SLOT, &two), "their stamps tell them apart");
    assert_eq!(stamp_of(SLOT, &base), stamp_of(SLOT, &other), "equal bodies, one stamp");
}
