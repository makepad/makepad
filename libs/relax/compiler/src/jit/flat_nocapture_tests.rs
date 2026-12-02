use super::*;
use relax_backend::rir::{Callee, Cls, Func, Inst, Mem, Sym, Term};

const U64: Mem = Mem::Int(8, false);

fn body(name: &str, params: usize, build: impl FnOnce(&mut Func, &[relax_backend::rir::VReg]) -> Vec<Inst>) -> std::sync::Arc<Func> {
    let mut f = Func::new(name.into(), 0);
    let p: Vec<_> = (0..params).map(|_| f.vreg(Cls::I)).collect();
    f.params = p.clone();
    let b = f.block() as usize;
    let insts = build(&mut f, &p);
    f.blocks[b].pos = vec![0; insts.len()];
    f.blocks[b].insts = insts;
    f.blocks[b].term = Term::Ret(vec![]);
    std::sync::Arc::new(f)
}

/// `grow(header)` takes a field's address through a helper that returns it in a result buffer
/// (as `Vec::raw_parts_mut`), then hands it on: the lowered bodies read as a capture, the
/// flattened one does not. One that stores the address away is still a capture.
#[test]
fn a_field_address_returned_through_a_helper_is_not_a_capture() {
    isolated_test!(a_field_address_returned_through_a_helper_is_not_a_capture);
    const GROW: u32 = 0xF400_0000;
    const PARTS: u32 = GROW + 1;
    const USE: u32 = GROW + 2;
    const KEEP: u32 = GROW + 3;
    const LEAKS: u32 = GROW + 4;
    // parts(out, header): *out = header + 8
    let parts = body("parts", 2, |f, p| {
        let a = f.vreg(Cls::I);
        vec![Inst::IBinI(relax_backend::rir::IOp::Add, relax_backend::rir::U64, a, p[1], 8), Inst::Store(U64, p[0], 0, a)]
    });
    // use(field): reads through it
    let reads = body("use", 1, |f, p| {
        let v = f.vreg(Cls::I);
        vec![Inst::Load(U64, v, p[0], 0), Inst::Store(U64, p[0], 0, v)]
    });
    // keep(field): stores the address in a global
    let keeps = body("keep", 1, |f, p| {
        let g = f.vreg(Cls::I);
        vec![Inst::Addr(g, Sym { id: 7, off: 0 }), Inst::Store(U64, g, 0, p[0])]
    });
    let through = |name: &str, then: u32| body(name, 1, |f, p| {
        let slot = f.slot(8, 8);
        let (out, field) = (f.vreg(Cls::I), f.vreg(Cls::I));
        vec![Inst::SlotAddr(out, slot), Inst::Call(Callee::Fn(PARTS), vec![out, p[0]], vec![]), Inst::Load(U64, field, out, 0), Inst::Call(Callee::Fn(then), vec![field], vec![])]
    });
    let bodies: FlatBodies = [(GROW, through("grow", USE)), (PARTS, parts), (USE, reads), (KEEP, keeps), (LEAKS, through("leaks", KEEP))].into_iter().collect();
    let lowered = |c: u32| relax_codegen::opt::param_escape(&bodies[&c], 0, &|c2, k2| match c2 {
        Callee::Fn(x) => relax_codegen::opt::param_escape(&bodies[x], k2, &|_, _| None),
        _ => None,
    });
    assert!(lowered(GROW).is_none(), "the lowered body reads as a capture: the helper stores the field's address");
    let options = crate::options::Options::default();
    let (facts, reads) = flat_nocapture(&options, None, [0; 4], &bodies, &[(GROW, 0), (LEAKS, 0)]);
    assert_eq!(facts, vec![(Callee::Fn(GROW), 0, false, None)], "grow keeps no copy and returns none; leaks stays unanswered");
    assert!([GROW, PARTS, USE, KEEP, LEAKS].iter().all(|c| reads.contains(c)), "every body read is a dependency: {reads:?}");
    // the same bodies again: an earlier answer, with the same dependencies
    let before = FLAT_STATS[2].load(Ordering::Relaxed);
    let (again, again_reads) = flat_nocapture(&options, None, [0; 4], &bodies, &[(GROW, 0), (LEAKS, 0)]);
    assert_eq!((&again, &again_reads), (&facts, &reads));
    assert_eq!(FLAT_STATS[2].load(Ordering::Relaxed) - before, 2, "both answers were kept");
    // a changed body under one of them: asked again, and the capture shows
    let mut changed = bodies.clone();
    changed.insert(USE, body("use", 1, |f, p| {
        let g = f.vreg(Cls::I);
        vec![Inst::Addr(g, Sym { id: 7, off: 0 }), Inst::Store(U64, g, 0, p[0])]
    }));
    let (facts, _) = flat_nocapture(&options, None, [0; 4], &changed, &[(GROW, 0)]);
    assert!(facts.is_empty(), "a kept answer is not used once a body it read changed: {facts:?}");
}

#[test]
fn the_questions_are_the_open_integer_parameters_up_to_the_cap() {
    let mut bodies = FlatBodies::new();
    for c in 0..8u32 {
        bodies.insert(c, body("c", 6, |f, p| {
            f.vregs[p[5].0 as usize] = Cls::F64;
            vec![]
        }));
    }
    let asks: Vec<(u32, u32)> = vec![(1, 0), (1, 2), (0, 0), (9, 0)];
    let answered = vec![(Callee::Fn(1), 0, false, None)];
    assert_eq!(o3_flat_asks(&asks, &answered, &bodies), vec![(1, 1), (1, 2), (1, 3), (1, 4), (0, 0), (0, 1), (0, 2), (0, 3), (0, 4)], "each callee's integer parameters once, the answered one and the float one left out, a callee with no body none");
    let many: Vec<(u32, u32)> = (0..8).map(|c| (c, 0)).collect();
    let open = o3_flat_asks(&many, &[], &bodies);
    assert_eq!((open.len(), open.last()), (FLAT_ASKS, Some(&(6, 1))), "at most FLAT_ASKS questions a build, in order");
    bodies.insert(0, body("large", 6, |f, p| {
        let v = f.vreg(Cls::I);
        vec![Inst::Load(U64, v, p[0], 0); FLAT_CALLEE_INSTS + 1]
    }));
    assert_eq!(o3_flat_asks(&many[..2], &[], &bodies).first(), Some(&(1, 0)), "a callee over FLAT_CALLEE_INSTS is not asked about");
}

#[test]
fn the_settle_growth_follows_the_machines_memory() {
    const G: u64 = 1 << 30;
    assert_eq!(compile_settle_growth(8 * G), 384 << 20, "the floor");
    assert_eq!(compile_settle_growth(16 * G), 512 << 20, "16 GB: 512 MB");
    assert_eq!(compile_settle_growth(32 * G), 1024 << 20, "32 GB: 1 GB");
    assert_eq!(compile_settle_growth(64 * G), 1024 << 20, "64 GB: capped at 1 GB");
    assert_eq!(compile_settle_growth(256 * G), 1024 << 20, "256 GB: no more than 1 GB");
    assert_eq!(compile_settle_growth(0), 384 << 20, "an unknown size: the floor");
}
