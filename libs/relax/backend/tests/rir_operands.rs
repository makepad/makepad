//! The boundaries of the compact RIR records: which form a call, a return and the small lists
//! take, and that no form changes what a pass, a renumbering, a comparison or a digest sees.
use relax_backend::{passes, rir::*};

const SYM: Sym = Sym { id: 3, off: 8 };

fn vs(from: u32, n: usize) -> Vec<VReg> {
    (from..from + n as u32).map(VReg).collect()
}

fn csig(args: usize) -> CSig {
    CSig { conv: CConv::Host, args: vec![CArg::Scalar(Mem::Int(8, false)); args], ret: None, n_fixed: u32::MAX, ret_narrow: None, unwinds: false, math: false }
}

/// Every callee kind, the pooled ones with entries in `ops`.
fn callees(ops: &mut OpPool, args: usize) -> Vec<Callee> {
    let sig = ops.new_csig(csig(args));
    let asm = ops.new_asm(AsmBlock::opaque(Vec::new()));
    vec![Callee::Fn(7), Callee::Indirect(VReg(1)), Callee::Host(SYM), Callee::CHost(SYM, sig), Callee::CIndirect(VReg(1), sig), Callee::CFn(7, sig), Callee::Asm(asm), Callee::Part(None), Callee::Part(Some(4))]
}

/// A body of one block over `n` integer vregs.
fn body(n: usize) -> Func {
    let mut f = Func::new("operands".into(), 0);
    for _ in 0..n { f.vreg(Cls::I); }
    f.block();
    f
}

fn push(f: &mut Func, i: Inst) {
    f.blocks.at_mut(0).push(i, 0);
}

/// Every split of 0 to 16 operands with every callee kind and flag: the form is the smallest that
/// holds the call, and reading, editing and renaming one give the same call back.
#[test]
fn calls_take_the_smallest_form_and_read_back_alike() {
    for (na, nr) in (0..=16usize).flat_map(|n| (0..=n).map(move |a| (a, n - a))) {
        let (args, rets) = (vs(10, na), vs(40, nr));
        let mut ops = OpPool::default();
        for callee in callees(&mut ops, na) {
            for flags in [0, CALL_SRET] {
                let made = ops.call_with(callee, flags, &args, &rets);
                let inline = na + nr <= CALL_INLINE && matches!(callee, Callee::Fn(_) | Callee::Indirect(_));
                assert_eq!(!matches!(made, Inst::CallExt(_)), inline, "{callee:?} {na}+{nr}");
                let same = |ops: &OpPool, i: &Inst, callee: Callee, args: &[VReg], rets: &[VReg]| {
                    let c = ops.as_call(i).unwrap();
                    assert!(ops.same_callee(c.callee, callee), "{callee:?} {na}+{nr}");
                    assert_eq!((c.flags, c.args, c.rets), (flags, args, rets), "{callee:?} {na}+{nr}");
                };
                same(&ops, &made, callee, &args, &rets);

                // a copy still names the old operands once the original is renamed
                let mut renamed = made;
                renamed.vregs_mut(&mut ops, |v| v.0 += 100);
                same(&ops, &made, callee, &args, &rets);
                let moved = match callee {
                    Callee::Indirect(_) => Callee::Indirect(VReg(101)),
                    Callee::CIndirect(_, g) => Callee::CIndirect(VReg(101), g),
                    c => c,
                };
                same(&ops, &renamed, moved, &vs(110, na), &vs(140, nr));
                // a renaming that changes nothing keeps the very entry
                let mut still = made;
                still.vregs_mut(&mut ops, |_| {});
                assert!(still == made);

                let mut slot = made;
                ops.set_fn_slot(&mut slot, 9);
                assert_eq!(ops.fn_slot(&slot), ops.fn_slot(&made).map(|_| 9));
                assert_eq!(ops.fn_slot(&made), matches!(callee, Callee::Fn(_) | Callee::CFn(..)).then_some(7));
                assert_eq!(ops.relax_slot(&made), matches!(callee, Callee::Fn(_)).then_some(7));

                // one operand more and one less cross the boundary both ways
                let mut edited = made;
                ops.edit_call(&mut edited, |_, a, _| a.push(VReg(99)));
                let mut more = args.clone();
                more.push(VReg(99));
                same(&ops, &edited, callee, &more, &rets);
                ops.edit_call(&mut edited, |_, a, _| { a.pop(); });
                same(&ops, &edited, callee, &args, &rets);
                assert!(ops.inst(&edited) == ops.inst(&made));

                for to in [Callee::Fn(5), Callee::Indirect(VReg(6)), Callee::Host(SYM)] {
                    let mut other = made;
                    ops.set_callee(&mut other, to);
                    same(&ops, &other, to, &args, &rets);
                }
                let mut plain = made;
                ops.set_call_flags(&mut plain, 0);
                assert!(!ops.as_call(&plain).unwrap().sret());
                same(&ops, &made, callee, &args, &rets);
            }
        }
    }
}

#[test]
fn returns_of_every_length_read_back_alike() {
    for n in 0..=16usize {
        let mut f = body(32);
        let v = vs(1, n);
        let t = f.ops.ret(&v);
        assert_eq!(matches!(t, Term::RetSpan(_)), n > 3);
        assert!(t.is_ret() && matches!(t, any_ret!()));
        assert_eq!(f.ops.as_ret(&t), Some(&v[..]));
        assert_eq!(t.succs(&f.ops).count(), 0);
        let mut uses = Vec::new();
        t.for_uses(&f.ops, |v| uses.push(v));
        assert_eq!(uses, v);
        let mut renamed = t;
        renamed.vregs_mut(&mut f.ops, |v| v.0 += 1);
        assert_eq!(f.ops.as_ret(&renamed), Some(&vs(2, n)[..]));
        assert_eq!(f.ops.as_ret(&t), Some(&v[..]));

        let classes: Vec<Cls> = (0..n).map(|k| [Cls::I, Cls::F32, Cls::F64, Cls::V128, Cls::V256, Cls::V512][k % 6]).collect();
        f.set_rets(&classes);
        assert_eq!(f.rets(), classes);
        assert_eq!(f.aux_bytes() == 0, n <= 7, "a short list needs no side record");
        f.push_ret(Cls::F64);
        assert_eq!((f.rets().len(), f.rets()[n]), (n + 1, Cls::F64));
        f.set_rets([Cls::I]);
        assert_eq!(f.rets(), [Cls::I]);
    }
}

#[test]
fn dereferenceable_sizes_of_parameters_and_other_vregs() {
    let sizes = [0, 1, 65534, 65535, 65536, u32::MAX];
    let mut f = body(3);
    f.set_params([VReg(0), VReg(1)]);
    push(&mut f, Inst::Iconst(VReg(2), 0));
    f.blocks[0].term = Term::Ret0;
    assert_eq!(f.deref_of(VReg(0)), None);
    // each size after each other one, on a parameter and on another vreg
    for (a, b) in sizes.iter().flat_map(|&a| sizes.iter().map(move |&b| (a, b))) {
        f.set_deref(VReg(1), a);
        f.set_deref(VReg(2), b);
        assert_eq!((f.deref_of(VReg(1)), f.deref_of(VReg(2))), (Some(a), Some(b)));
        assert_eq!(f.derefs().collect::<Vec<_>>(), [(VReg(1), a), (VReg(2), b)]);
        f.verify().unwrap();
        f.clear_deref(VReg(1));
        assert_eq!((f.deref_of(VReg(1)), f.deref_of(VReg(2))), (None, Some(b)));
        f.verify().unwrap();
    }
    f.clear_derefs();
    assert_eq!(f.derefs().count(), 0);
    f.verify().unwrap();
}

#[test]
fn slots_keep_their_size_alignment_and_marks() {
    for shift in 0..=29 {
        let mut s = Slot::new(u32::MAX, 1 << shift);
        assert_eq!((s.size, s.align()), (u32::MAX, 1 << shift));
        for bits in 0..8 {
            s.set_arg(bits & 1 != 0);
            s.set_born(bits & 2 != 0);
            s.set_ret(bits & 4 != 0);
            assert_eq!((s.arg(), s.born(), s.ret()), (bits & 1 != 0, bits & 2 != 0, bits & 4 != 0));
            assert_eq!((s.size, s.align()), (u32::MAX, 1 << shift));
        }
        s.set_align(1);
        assert!(s.align() == 1 && s.arg() && s.born() && s.ret());
    }
}

#[test]
fn vreg_marks_leave_the_class_and_each_other_alone() {
    const MARKS: [u8; 5] = [NONNULL, NOALIAS, OWNED, HAS_RANGE, HAS_DEREF];
    for cls in [Cls::I, Cls::F32, Cls::F64, Cls::V128, Cls::V256, Cls::V512] {
        for set in 0..32usize {
            let mut i = VRegInfo::from(cls);
            for (k, &m) in MARKS.iter().enumerate() { if set >> k & 1 != 0 { i.set(m); } }
            for (k, &m) in MARKS.iter().enumerate() { assert_eq!(i.has(m), set >> k & 1 != 0); }
            assert_eq!(i.cls(), cls);
            for &m in &MARKS { i.clear(m); }
            assert!(i.cls() == cls && i.bits() == VRegInfo::from(cls).bits());
        }
    }
}

#[test]
fn ranges_are_found_through_their_mark() {
    let mut f = body(3);
    f.blocks[0].term = Term::Ret0;
    f.add_range(VReg(1), 4, 1, 9);
    f.add_range(VReg(1), 1, 0, 1);
    f.add_range(VReg(2), 8, 5, 6);
    assert_eq!([0, 1, 2].map(|v| f.range_of(VReg(v))), [None, Some((4, 1, 9)), Some((8, 5, 6))]);
    f.verify().unwrap();
    f.retain_ranges(|r| r.1 != 4 && r.0 != VReg(2));
    assert_eq!([0, 1, 2].map(|v| f.range_of(VReg(v))), [None, Some((1, 0, 1)), None]);
    f.verify().unwrap();
}

/// A body with an instruction of every pooled kind, its vregs `at` and up, garbage in its pools
/// when `noisy`.
fn pooled(at: u32, noisy: bool) -> Func {
    let mut f = body(at as usize + 40);
    let v = |n: u32| VReg(at + n);
    let noise = |f: &mut Func| if noisy {
        f.ops.call(Callee::Host(SYM), vs(0, 5), []);
        f.ops.ret(vs(0, 6));
        f.ops.cpuid([VReg(0); 4], VReg(0), VReg(0));
        f.ops.new_cmp(Cmp::K(Cond::Ne, false, VReg(0), 1));
        f.ops.new_shuffle([9; 16]);
        f.ops.new_coverage(1, 1, SYM);
        f.ops.new_csig(csig(3));
        f.ops.new_asm(AsmBlock::opaque(Vec::new()));
        f.ops.new_switch(SwitchTable::new(3, vec![0], 0));
    };
    f.set_params((0..6).map(v).collect::<Vec<_>>());
    for k in [20, 21, 22] { f.vregs[v(k).0 as usize] = Cls::V128.into(); }
    f.mark(v(0), NONNULL | NOALIAS);
    f.set_deref(v(0), 70000);
    f.set_deref(v(1), 16);
    f.add_range(v(2), 8, 1, 5);
    noise(&mut f);
    let leaf = f.ops.cpuid([v(6), v(7), v(8), v(9)], v(2), v(3));
    push(&mut f, leaf);
    noise(&mut f);
    let c = f.ops.new_cmp(Cmp::R(Cond::Lt, true, v(2), v(3)));
    push(&mut f, Inst::SelCmp(v(10), c, v(4), v(5)));
    push(&mut f, Inst::VConst(v(20), 1));
    push(&mut f, Inst::VConst(v(21), 2));
    let ix = f.ops.new_shuffle(std::array::from_fn(|k| k as u8));
    push(&mut f, Inst::VShuffle(v(22), v(20), v(21), ix));
    let cov = f.ops.new_coverage(64, 2, SYM);
    push(&mut f, Inst::Coverage(cov));
    noise(&mut f);
    push(&mut f, Inst::FnAddr(v(11), 7));
    let sig = f.ops.new_csig(csig(2));
    let asm = f.ops.new_asm(AsmBlock::opaque(Vec::new()));
    let (two, six): (Vec<_>, Vec<_>) = ((2..4).map(v).collect(), (0..6).map(v).collect());
    for (k, (callee, args)) in [(Callee::Fn(7), &two), (Callee::Fn(8), &six), (Callee::Indirect(v(11)), &two), (Callee::Indirect(v(11)), &six), (Callee::Host(SYM), &two),
        (Callee::CHost(SYM, sig), &two), (Callee::CIndirect(v(11), sig), &two), (Callee::CFn(8, sig), &two), (Callee::Asm(asm), &vec![])].into_iter().enumerate() {
        noise(&mut f);
        let rets: &[VReg] = if k < 5 { &[v(12 + k as u32)] } else { &[] };
        let call = f.ops.call_with(callee, if k == 1 { CALL_SRET } else { 0 }, args, rets);
        push(&mut f, call);
    }
    let next = [f.block(), f.block(), f.block()];
    let c = f.ops.new_cmp(Cmp::K(Cond::Eq, false, v(10), 0));
    f.blocks[0].term = Term::BranchCmp(c, next[0], next[1]);
    let table = f.ops.new_switch(SwitchTable::new(-1, vec![next[1], next[2], next[1]], next[2]));
    f.blocks[next[0] as usize].term = Term::Switch(v(12), table);
    noise(&mut f);
    f.set_rets([Cls::I; 5]);
    for b in &next[1..] { f.blocks[*b as usize].term = f.ops.ret((12..17).map(v).collect::<Vec<_>>()); }
    f
}

fn same(a: &Func, b: &Func) -> bool {
    a.same_body_mapped(&mut |s| s, b, &mut |s| s)
}

fn body_hash(f: &Func) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    f.hash_body_mapped(&mut h, &mut |s| s);
    std::hash::Hasher::finish(&h)
}

/// Pool order and garbage are no part of a body: not of its comparison, hash, digest or dump.
#[test]
fn bodies_are_compared_by_what_their_operands_are() {
    let (clean, noisy) = (pooled(0, false), pooled(0, true));
    clean.verify().unwrap();
    noisy.verify().unwrap();
    assert!(noisy.ops.heap_bytes() > clean.ops.heap_bytes());
    let mut packed = noisy.clone();
    packed.compact_ops();
    packed.verify().unwrap();
    assert!(packed.ops.heap_bytes() < noisy.ops.heap_bytes());
    for f in [&noisy, &packed] {
        assert!(same(&clean, f) && same(f, &clean));
        assert_eq!(body_hash(&clean), body_hash(f));
        assert_eq!(clean.lowering_digest(), f.lowering_digest());
        assert_eq!(clean.dump(), f.dump());
    }

    // and every operand is: one changed anywhere tells the bodies apart
    let n = clean.blocks.insts(0).len();
    for k in 0..n {
        let mut f = clean.clone();
        let mut i = f.blocks.insts(0)[k];
        let mut first = true;
        i.vregs_mut(&mut f.ops, |v| if std::mem::take(&mut first) { v.0 += 20 });
        if first { continue; }
        f.blocks.at_mut(0).set(k, i);
        assert!(!same(&clean, &f), "{:?}", clean.ops.inst(&clean.blocks.insts(0)[k]));
        assert_ne!(clean.lowering_digest(), f.lowering_digest());
        assert_ne!(body_hash(&clean), body_hash(&f));
    }
    let mut f = clean.clone();
    let k = f.blocks.insts(0).iter().position(|i| clean.as_call(i).is_some_and(|c| c.sret())).unwrap();
    f.ops.set_call_flags(&mut *f.blocks.inst_mut(0, k), 0);
    assert!(!same(&clean, &f) && clean.lowering_digest() != f.lowering_digest());
}

#[test]
fn compacting_vregs_renames_pooled_operands_and_side_facts() {
    let (want, mut f) = (pooled(0, true), pooled(23, true));
    let before = f.clone();
    let mut want = want;
    passes::compact_vregs(&mut want);
    passes::compact_vregs(&mut f);
    f.verify().unwrap();
    assert!(f.vregs.len() < before.vregs.len());
    assert!(same(&want, &f), "{}\n{}", want.dump(), f.dump());
    assert_eq!((f.deref_of(VReg(0)), f.deref_of(VReg(1)), f.range_of(VReg(2))), (Some(70000), Some(16), Some((8, 1, 5))));
    assert!(f.has(VReg(0), NONNULL) && f.has(VReg(0), NOALIAS));
    before.verify().unwrap();
}

#[test]
fn function_slots_are_renamed_in_every_form() {
    let mut f = pooled(0, false);
    let before = f.clone();
    let mut seen = Vec::new();
    f.fn_slots_mut(&mut |s| {
        seen.push(*s);
        *s += 100;
    });
    assert_eq!(seen, [7, 7, 8, 8]);
    f.verify().unwrap();
    let slots = |f: &Func| f.blocks.insts(0).iter().filter_map(|i| f.ops.fn_slot(i)).collect::<Vec<_>>();
    assert_eq!((slots(&before), slots(&f)), (vec![7, 7, 8, 8], vec![107, 107, 108, 108]));
    assert!(!same(&before, &f));
    assert!(before.same_body_mapped(&mut |s| s + 100, &f, &mut |s| s));
    assert_eq!(before.lowering_digest().raw, f.lowering_digest().raw, "the digest numbers slots by first use");
    // a callee whose flagged calls are gone is still told apart, and renamed with the rest
    let known = |ids: &[u32]| {
        let mut f = before.clone();
        f.aux_mut().sret_callees = ids.to_vec();
        f
    };
    let (a, mut b) = (known(&[7, 9]), known(&[7, 9]));
    b.fn_slots_mut(&mut |s| *s += 100);
    assert_eq!(b.aux().sret_callees, [107, 109]);
    assert!(a.same_body_mapped(&mut |s| s + 100, &b, &mut |s| s) && !same(&a, &before) && !same(&a, &known(&[7, 8])));
    assert_ne!(body_hash(&a), body_hash(&before));
}

#[test]
fn successors_of_every_terminator() {
    let mut f = pooled(0, true);
    let list = |f: &Func, b: usize| f.blocks[b].term.succs(&f.ops).collect::<Vec<_>>();
    assert_eq!((list(&f, 0), list(&f, 1), list(&f, 2)), (vec![1, 2], vec![2, 3], vec![]));
    let old = f.blocks[1].term;
    let mut t = old;
    t.map_succs(&mut f.ops, |b| b + 10);
    assert_eq!((t.succs(&f.ops).collect::<Vec<_>>(), old.succs(&f.ops).collect::<Vec<_>>()), (vec![12, 13], vec![2, 3]));
    let table = |f: &Func, t: Term| match t { Term::Switch(_, t) => f.ops.switch(t).clone(), _ => unreachable!() };
    assert_eq!(table(&f, t), SwitchTable::new(-1, vec![12, 13, 12], 13));
    let table = Term::Switch(VReg(0), f.ops.new_switch(SwitchTable::new(0, vec![3, 4, 5], 6)));
    for t in [table, Term::Branch(VReg(0), 1, 2), Term::Branch(VReg(0), 1, 1), Term::Jump(1), Term::Ret0] {
        let all: Vec<u32> = t.succs(&f.ops).collect();
        assert!(t.succs(&f.ops).rev().eq(all.iter().rev().copied()), "{t:?}");
        let mut both = t.succs(&f.ops);
        let ends = [both.next(), both.next_back()];
        assert_eq!(ends.into_iter().flatten().chain(both).count(), all.len(), "each successor once from both ends: {t:?}");
    }
}

#[test]
fn a_rename_that_changes_nothing_makes_no_entry() {
    let mut f = body(8);
    let i = f.ops.cpuid([VReg(0), VReg(1), VReg(2), VReg(3)], VReg(4), VReg(5));
    assert_eq!(passes::rename(&mut f.ops, &i, &|v| if v.0 < 4 { VReg(7) } else { v }), i, "results are not reads");
    let to = passes::rename(&mut f.ops, &i, &|v| if v == VReg(5) { VReg(6) } else { v });
    assert_eq!(f.ops.inst(&to), InstView::Cpuid(&[0, 1, 2, 3, 4, 6].map(VReg)));
}

/// `append` and `import_*` give another body's instructions with their operands, renamed.
#[test]
fn instructions_move_between_bodies_with_their_operands() {
    let from = pooled(0, true);
    let want = pooled(5, false);
    let mut into = pooled(0, true).ops;
    let base = into.append(&from.ops, |v| VReg(v.0 + 5));
    for (a, b) in from.blocks.iter().zip(&want.blocks) {
        for (i, w) in a.insts.iter().zip(b.insts) {
            let moved = base.inst(i, |v| VReg(v.0 + 5));
            assert!(into.inst(&moved) == want.ops.inst(w));
            let mut one = into.import_inst(&from.ops, i);
            one.vregs_mut(&mut into, |v| v.0 += 5);
            assert!(into.inst(&one) == want.ops.inst(w));
        }
        let moved = base.term(&a.term, |v| VReg(v.0 + 5));
        assert!(into.term(&moved) == want.ops.term(&b.term));
        let mut one = into.import_term(&from.ops, &a.term);
        one.vregs_mut(&mut into, |v| v.0 += 5);
        assert!(into.term(&one) == want.ops.term(&b.term));
    }
}

#[test]
fn verify_refuses_broken_operands() {
    let good = pooled(0, false);
    good.verify().unwrap();
    let broken = |edit: &dyn Fn(&mut Func)| {
        let mut f = good.clone();
        edit(&mut f);
        assert!(f.verify().is_err());
    };
    let v = VReg(0);
    let far = VRegSpan { start: 1 << 20, len: 6 };
    for i in [Inst::CallExt(CallId(999)), Inst::SelCmp(v, CmpId(999), v, v), Inst::VShuffle(VReg(22), VReg(20), VReg(21), ShufId(999)), Inst::Coverage(CovId(999)), Inst::Cpuid(far),
        Inst::Cpuid(VRegSpan { start: 0, len: 5 }), Inst::CallFn(0, 3 | 2 << 4, 1, [v; 4]), Inst::CallInd(0, 5, v, [v; 4])] {
        broken(&|f| f.blocks.at_mut(0).set(0, i));
    }
    for callee in [Callee::CHost(SYM, CSigId(999)), Callee::Asm(AsmId(999))] {
        broken(&|f| f.blocks.at_mut(0).set(0, f.ops.call(callee, [], [])));
    }
    for t in [Term::RetSpan(far), Term::RetSpan(VRegSpan { start: 0, len: 3 }), Term::BranchCmp(CmpId(999), 1, 1), Term::Switch(v, SwitchId(999))] {
        broken(&|f| f.blocks[2].term = t);
    }
    // a mark without its fact, a fact without its mark
    broken(&|f| f.vregs[3].set(HAS_RANGE));
    broken(&|f| f.vregs[9].set(HAS_DEREF));
    broken(&|f| f.vregs[2].clear(HAS_RANGE));
    broken(&|f| f.vregs[0].clear(HAS_DEREF));
    broken(&|f| f.vregs[1].clear(HAS_DEREF));
}
