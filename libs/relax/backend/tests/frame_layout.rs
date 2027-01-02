//! The frame layout (`frame::slot_layout`): which stack slots share storage -- only those whose
//! lifetimes cannot meet, through straight-line code, joins and loops -- alignment, unused slots,
//! and the address analysis under it (`slot_sets`), including values whose sets need a second
//! round and sets too big to follow.
use relax_backend::frame::{self, slot_layout, slot_sets};
use relax_backend::rir::*;

const M: Mem = Mem::Int(8, false);

fn push(f: &mut Func, b: usize, i: Inst) {
    f.blocks.at_mut(b).push(i, 0);
}

fn func(blocks: usize) -> (Func, VReg) {
    let mut f = Func::new("frame".into(), 0);
    let x = f.vreg(Cls::I);
    f.set_params([x]);
    for _ in 0..blocks {
        f.block();
    }
    (f, x)
}

/// A new slot of `size` bytes and its address, taken in block `b`.
fn slot(f: &mut Func, b: usize, size: u32) -> (u32, VReg) {
    let s = f.slot(size, 8);
    let a = f.vreg(Cls::I);
    push(f, b, Inst::SlotAddr(a, s));
    (s, a)
}

/// store then load: one lifetime of the slot behind `a`.
fn use_slot(f: &mut Func, b: usize, a: VReg, x: VReg) {
    let r = f.vreg(Cls::I);
    push(f, b, Inst::Store(M, a, 0, x));
    push(f, b, Inst::Load(M, r, a, 0));
}

/// Whether slots a and b got the same storage.
fn share(f: &Func, a: u32, b: u32) -> bool {
    let (at, _, _) = slot_layout(f, 0, true, true);
    at[a as usize] == at[b as usize]
}

#[test]
fn no_slots_one_slot_and_unused_ones() {
    let (mut f, x) = func(1);
    f.blocks[0].term = Term::Ret0;
    assert_eq!(slot_layout(&f, 24, true, true), (vec![], 24, vec![]));
    let (_, a) = slot(&mut f, 0, 12);
    use_slot(&mut f, 0, a, x);
    // one used slot: below the start, aligned; nothing to share with
    assert_eq!(slot_layout(&f, 24, true, true), (vec![40], 40, vec![0]));
    // a slot nothing addresses takes no space
    f.slot(4096, 8);
    assert_eq!(slot_layout(&f, 24, true, true), (vec![40, 24], 40, vec![0, 0]));
    // aligned beyond the frame base: room to align at run time, and its alignment reported
    let s = f.slot(64, 64);
    let a = f.vreg(Cls::I);
    push(&mut f, 0, Inst::SlotAddr(a, s));
    use_slot(&mut f, 0, a, x);
    let (at, end, over) = slot_layout(&f, 0, true, true);
    assert_eq!((over[s as usize], at[s as usize] % 16), (64, 0));
    assert!(end >= 16 + 64 + 48, "{end}");
}

#[test]
fn sequential_lifetimes_share_and_overlapping_ones_do_not() {
    let (mut f, x) = func(1);
    f.blocks[0].term = Term::Ret0;
    let (s0, a) = slot(&mut f, 0, 256);
    use_slot(&mut f, 0, a, x);
    let (s1, b) = slot(&mut f, 0, 256);
    use_slot(&mut f, 0, b, x);
    assert!(share(&f, s0, s1), "dead before the next begins");
    let (_, end, _) = slot_layout(&f, 0, true, true);
    assert_eq!(end, 256);
    assert_eq!(slot_layout(&f, 0, false, true).1, 512, "no sharing asked");
    // the first read again after the second's store
    let r = f.vreg(Cls::I);
    push(&mut f, 0, Inst::Load(M, r, a, 0));
    assert!(!share(&f, s0, s1), "both live");
    // below the byte threshold nothing is analysed
    let (mut g, x) = func(1);
    g.blocks[0].term = Term::Ret0;
    let (s0, a) = slot(&mut g, 0, 64);
    use_slot(&mut g, 0, a, x);
    let (s1, b) = slot(&mut g, 0, 64);
    use_slot(&mut g, 0, b, x);
    assert!(!share(&g, s0, s1));
}

fn escape(f: &mut Func, b: usize, size: u32, dst: VReg) -> u32 {
    let (s, a) = slot(f, b, size);
    push(f, b, Inst::Store(M, dst, 0, a));
    s
}

#[test]
fn disjoint_escaped_slots_share_until_a_path_connects_their_addresses() {
    let (mut f, x) = func(4);
    f.blocks[0].term = Term::Branch(x, 1, 2);
    f.blocks[1].term = Term::Jump(3);
    f.blocks[2].term = Term::Jump(3);
    f.blocks[3].term = Term::Ret0;
    // Two large by-value arguments on either path. Both on one path must fit at once.
    let size = 65536 + 64;
    let a = escape(&mut f, 1, size, x);
    let b = escape(&mut f, 2, size, x);
    let c = escape(&mut f, 1, size, x);
    let d = escape(&mut f, 2, size, x);
    assert!(slot_sets(&f).unwrap().1.into_iter().all(|e| e));
    assert_eq!(slot_layout(&f, 0, false, true).1, 4 * i64::from(size));
    assert_eq!(slot_layout(&f, 0, true, true).1, 2 * i64::from(size));
    assert!(!share(&f, a, c));
    assert!(!share(&f, b, d));
    let join = escape(&mut f, 3, 4096, x);
    assert!(share(&f, a, b));
    assert!(!share(&f, a, join));
    f.blocks[3].term = Term::Jump(0);
    assert_eq!(slot_layout(&f, 0, true, true).1, 4 * i64::from(size) + 4096, "another iteration can take the other branch");
    f.blocks[3].term = Term::Ret0;
    let again = f.vreg(Cls::I);
    push(&mut f, 3, Inst::SlotAddr(again, a));
    assert!(!share(&f, a, b), "every address of a slot matters");
}

#[test]
fn disjoint_slot_proof_includes_unwind_and_existing_colour_members() {
    let (mut f, x) = func(4);
    // Both addresses must get past the entry-block filter to exercise the unwind edge.
    f.blocks[0].term = Term::Jump(1);
    let a = escape(&mut f, 1, 4096, x);
    let call = f.ops.call(Callee::Fn(7), [], []);
    push(&mut f, 1, call);
    f.blocks[1].term = Term::Invoke(2, 3);
    f.blocks[2].term = Term::Ret0;
    let pad = escape(&mut f, 3, 8192, x);
    f.blocks[3].term = Term::Resume;
    assert!(!share(&f, a, pad), "the larger slot can be reached by unwinding");

    let (mut f, x) = func(3);
    f.blocks[0].term = Term::Branch(x, 1, 2);
    f.blocks[1].term = Term::Ret0;
    f.blocks[2].term = Term::Ret0;
    let (a, p) = slot(&mut f, 1, 8192);
    use_slot(&mut f, 1, p, x);
    let b = escape(&mut f, 2, 4096, x);
    assert!(share(&f, a, b));
    let (c, q) = slot(&mut f, 2, 64);
    use_slot(&mut f, 2, q, x);
    assert!(share(&f, a, c));
    assert!(!share(&f, b, c), "a small member of the first colour conflicts");
    let (entry, r) = slot(&mut f, 0, 64);
    use_slot(&mut f, 0, r, x);
    assert!(share(&f, a, entry), "pruning an entry colour preserves the original sharing");
    assert!(!share(&f, b, entry));
}

/// `b0 -> head -> (body -> head | exit)`, optionally numbered against the flow: a slot written before
/// the loop and read after it is live around it, so the loop's own slot keeps other storage; a
/// slot used after that read shares with it.
#[test]
fn a_slot_live_around_a_loop_keeps_its_storage() {
    for against in [false, true] {
        for baseline in [false, true] {
            let (mut f, x) = func(5);
            let (head, body, exit) = if against { (3usize, 2usize, 1usize) } else { (1, 2, 3) };
            f.set_baseline(baseline);
            let (outer, a) = slot(&mut f, 0, 256);
            let r = f.vreg(Cls::I);
            push(&mut f, 0, Inst::Store(M, a, 0, x));
            f.blocks[0].term = Term::Jump(head as u32);
            f.blocks[head].term = Term::Branch(x, body as u32, exit as u32);
            let (inner, b) = slot(&mut f, body, 256);
            use_slot(&mut f, body, b, x);
            f.blocks[body].term = Term::Jump(head as u32);
            push(&mut f, exit, Inst::Load(M, r, a, 0));
            let (after, c) = slot(&mut f, exit, 256);
            use_slot(&mut f, exit, c, x);
            f.blocks[exit].term = Term::Jump(4);
            f.blocks[4].term = Term::Ret0;
            // enough slots and bytes (>= 4 KiB) for a baseline body to be coloured at all
            for _ in 0..8 {
                let (_, p) = slot(&mut f, 4, 512);
                use_slot(&mut f, 4, p, x);
            }
            assert!(!share(&f, outer, inner), "against {against} baseline {baseline}: live through the loop");
            assert!(share(&f, outer, after), "against {against} baseline {baseline}: dead after its read");
        }
    }
}

/// A temporary born anew in each iteration of a baseline loop: its `SlotAddr` ends its earlier
/// contents, so a slot used in the same iteration before it is born shares with it.
#[test]
fn born_slots_of_a_baseline_loop_share_within_an_iteration() {
    for born in [false, true] {
        let (mut f, x) = func(3);
        f.set_baseline(true);
        f.blocks[0].term = Term::Jump(1);
        let (s0, a) = slot(&mut f, 1, 256);
        use_slot(&mut f, 1, a, x);
        let (s1, b) = slot(&mut f, 1, 256);
        use_slot(&mut f, 1, b, x);
        f.blocks[1].term = Term::Branch(x, 1, 2);
        f.blocks[2].term = Term::Ret0;
        for _ in 0..8 {
            let (_, p) = slot(&mut f, 2, 512);
            use_slot(&mut f, 2, p, x);
        }
        f.slots[s0 as usize].set_born(born);
        f.slots[s1 as usize].set_born(born);
        assert_eq!(share(&f, s0, s1), born, "born {born}");
    }
}

/// A baseline body shares storage once a large slot or 4 KiB of them could, whatever the number of
/// slots; only small frames keep them apart.
#[test]
fn baseline_frames_share_large_slots_however_few() {
    let end = |sizes: &[u32], unused: u32| {
        let (mut f, x) = func(1);
        f.set_baseline(true);
        f.blocks[0].term = Term::Ret0;
        if unused != 0 {
            f.slot(unused, 8);
        }
        for &size in sizes {
            let (_, a) = slot(&mut f, 0, size);
            use_slot(&mut f, 0, a, x);
        }
        slot_layout(&f, 0, true, true).1
    };
    for n in [2, 7, 8] {
        for size in [512, 4096, 16384] {
            assert_eq!(end(&vec![size; n], 0), i64::from(size), "{n} slots of {size}");
        }
        let small = 504 / n as u32 & !7;
        assert_eq!(end(&vec![small; n], 0), i64::from(small) * n as i64, "{n} slots of {small}");
        // one large slot among small ones
        let mut mixed = vec![16; n];
        mixed[n - 1] = 512;
        assert_eq!(end(&mixed, 0), 512, "{n} mixed slots");
    }
    // no slot of 512 bytes: the sum decides
    assert_eq!(end(&[504; 8], 0), 8 * 504);
    assert_eq!(end(&[504; 9], 0), 504);
    // storage nothing addresses is no reason to look
    assert_eq!(end(&[200, 200], 8192), 400);
}

#[test]
fn slot_sets_follow_late_definitions_and_bail_out_if_still_changing() {
    let (mut f, x) = func(3);
    let (s, a) = slot(&mut f, 0, 8);
    let [late, early] = [(); 2].map(|_| f.vreg(Cls::I));
    f.blocks[0].term = Term::Jump(2);
    push(&mut f, 1, Inst::Mov(early, late));
    f.blocks[1].term = Term::Ret0;
    push(&mut f, 2, Inst::Mov(late, a));
    f.blocks[2].term = Term::Jump(1);
    let (der, esc, ..) = slot_sets(&f).expect("settles");
    assert_eq!((der[early.0 as usize].clone(), esc[s as usize]), (vec![s], false));
    push(&mut f, 1, Inst::Store(M, x, 0, early));
    assert!(slot_sets(&f).unwrap().1[s as usize], "its address is stored");

    // Reverse block order propagates the address just one hop per round.
    let (mut g, _) = func(18);
    let (_, mut src) = slot(&mut g, 0, 8);
    g.blocks[0].term = Term::Jump(17);
    for b in (1..=17).rev() {
        let dst = g.vreg(Cls::I);
        push(&mut g, b, Inst::Mov(dst, src));
        g.blocks[b].term = Term::Jump((b - 1) as u32);
        src = dst;
    }
    g.blocks[1].term = Term::Ret0;
    assert!(slot_sets(&g).is_none());
}

#[test]
fn oversized_slot_sets_escape_without_preventing_unrelated_sharing() {
    let (mut f, x) = func(3);
    let (_, first) = slot(&mut f, 0, 64);
    let p = f.vreg(Cls::I);
    push(&mut f, 0, Inst::Mov(p, first));
    for _ in 1..5 {
        let (_, a) = slot(&mut f, 0, 64);
        push(&mut f, 0, Inst::Sel(p, x, a, p));
    }
    // The fifth member overflows the set. The sixth arrives one round later.
    f.blocks[0].term = Term::Jump(2);
    let (last, late) = slot(&mut f, 2, 64);
    f.blocks[2].term = Term::Jump(1);
    push(&mut f, 1, Inst::Sel(p, x, late, p));
    f.blocks[1].term = Term::Ret0;
    let (der, esc, ..) = slot_sets(&f).expect("a full set settles");
    assert_eq!(der[p.0 as usize].len(), 4);
    assert!(esc.into_iter().all(|e| e));
    assert!(frame::slot_colors_used(&f, 8, &[true; 6]).is_none());

    let (s0, a) = slot(&mut f, 1, 64);
    use_slot(&mut f, 1, a, x);
    let (s1, b) = slot(&mut f, 1, 64);
    use_slot(&mut f, 1, b, x);
    let (at, _, _) = slot_layout(&f, 0, true, true);
    for (i, off) in at[..6].iter().enumerate() {
        assert!(!at[i + 1..].contains(off), "escaped slot {i} shares storage");
    }
    assert_eq!(at[s0 as usize], at[s1 as usize]);

    // The callee can store another argument's address in the omitted member.
    f.slots[last as usize].set_arg(true);
    let (other, q) = slot(&mut f, 2, 64);
    let call = f.ops.call(Callee::Fn(7), [late, q], []);
    push(&mut f, 2, call);
    let r = f.vreg(Cls::I);
    push(&mut f, 1, Inst::Load(M, r, p, 0));
    let (_, _, arg_ok, kept) = slot_sets(&f).unwrap();
    assert!(!arg_ok[last as usize]);
    assert!(kept[other as usize]);
}

/// The host memset keeps no copy of the address it fills; a fill byte made from an address is
/// written to memory.
#[test]
fn a_slot_cleared_by_memset_shares_afterwards() {
    for (sym, fill, known) in [(901, false, true), (901, true, false), (902, false, false)] {
        relax_backend::passes::set_memset(Sym::new(901));
        let (mut f, x) = func(1);
        f.blocks[0].term = Term::Ret0;
        let (filled, a) = slot(&mut f, 0, 512);
        let args = if fill { [x, a, x] } else { [a, x, x] };
        let call = f.ops.call(Callee::Host(Sym::new(sym)), args, []);
        push(&mut f, 0, call);
        let (after, b) = slot(&mut f, 0, 512);
        use_slot(&mut f, 0, b, x);
        assert_eq!(share(&f, filled, after), known);
    }
}

/// A callee can keep the one address it is given (in a thread-local, say) and a later call read
/// through it: no slot used after the call takes that storage, unless the callee is known to keep
/// no copy. What was dead before the slot's first use still shares with it.
#[test]
fn a_slot_handed_to_a_call_keeps_its_storage_afterwards() {
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Fact { None, Kept, Returned, Summary }
    for baseline in [false, true] {
        for blocks in [1, 3] {
            for fact in [Fact::None, Fact::Kept, Fact::Returned, Fact::Summary] {
                for indirect in [false, true] {
                    let (mut f, x) = func(blocks);
                    f.set_baseline(baseline);
                    let last = blocks - 1;
                    // with three blocks, the later slot is one of a branch's
                    f.blocks[0].term = if last == 0 { Term::Ret0 } else { Term::Branch(x, 1, 2) };
                    if last != 0 {
                        f.blocks[1].term = Term::Jump(2);
                        f.blocks[last].term = Term::Ret0;
                    }
                    let (before, p) = slot(&mut f, 0, 512);
                    use_slot(&mut f, 0, p, x);
                    let (held, a) = slot(&mut f, 0, 512);
                    push(&mut f, 0, Inst::Store(M, a, 0, x));
                    let to = if indirect { Callee::Indirect(x) } else { Callee::Fn(7) };
                    let call = f.ops.call(to, [a], []);
                    push(&mut f, 0, call);
                    let at = last.min(1);
                    let (after, b) = slot(&mut f, at, 512);
                    use_slot(&mut f, at, b, x);
                    for s in [before, held, after] {
                        f.slots[s as usize].set_born(true);
                    }
                    let read = f.ops.call(Callee::Fn(8), [], []);
                    push(&mut f, last, read);
                    match fact {
                        Fact::None => {}
                        Fact::Kept => f.aux_mut().nocapture.push((to, 1, false, None)), // of another argument
                        Fact::Returned => f.aux_mut().nocapture.push((to, 0, true, None)),
                        Fact::Summary => f.aux_mut().call_summaries.push((7, IpSummary { nocapture_mask: 1, ..IpSummary::UNKNOWN })),
                    }
                    let known = fact == Fact::Returned || fact == Fact::Summary && !indirect;
                    let what = format!("baseline {baseline} blocks {blocks} {fact:?} indirect {indirect}");
                    assert_eq!(slot_sets(&f).unwrap().3[held as usize], !known, "{what}");
                    assert_eq!(share(&f, held, after), known, "{what}");
                    assert!(share(&f, before, held), "{what}");
                }
            }
        }
    }
}

/// In a loop, a slot used before the call is used after it as well.
#[test]
fn a_kept_slot_of_a_loop_shares_with_nothing_in_it() {
    for baseline in [false, true] {
        let (mut f, x) = func(3);
        f.set_baseline(baseline);
        f.blocks[0].term = Term::Jump(1);
        f.blocks[1].term = Term::Branch(x, 1, 2);
        f.blocks[2].term = Term::Ret0;
        let (first, p) = slot(&mut f, 1, 512);
        use_slot(&mut f, 1, p, x);
        let (held, a) = slot(&mut f, 1, 512);
        push(&mut f, 1, Inst::Store(M, a, 0, x));
        for s in [first, held] {
            f.slots[s as usize].set_born(true);
        }
        assert!(baseline == share(&f, first, held), "baseline {baseline}");
        let call = f.ops.call(Callee::Fn(7), [a], []);
        push(&mut f, 1, call);
        assert!(!share(&f, first, held), "baseline {baseline}");
    }
}

/// Very many kept slots live through very many blocks: those of one path all keep their own storage,
/// two paths share theirs until they join, and a slot has no interval in a block it is only live
/// through.
#[test]
fn many_kept_slots_across_many_blocks_stay_apart_and_cheap() {
    const SLOTS: usize = 510; // per path (with the others, just within the 1024 that get coloured)
    const LONG: usize = 2048; // blocks per path
    let (mut f, x) = func(2 * LONG + 2);
    let (heads, join) = ([1, 1 + LONG], 2 * LONG + 1);
    let (before, p) = slot(&mut f, 0, 64);
    use_slot(&mut f, 0, p, x);
    f.blocks[0].term = Term::Branch(x, heads[0] as u32, heads[1] as u32);
    f.blocks[join].term = Term::Ret0;
    let mut held = [Vec::new(), Vec::new()];
    let mut after = [0; 2];
    for (path, &head) in heads.iter().enumerate() {
        let last = head + LONG - 1;
        for b in head..last {
            f.blocks[b].term = Term::Jump(b as u32 + 1);
        }
        f.blocks[last].term = Term::Ret0;
        for _ in 0..SLOTS {
            let (s, a) = slot(&mut f, head, 64);
            let call = f.ops.call(Callee::Fn(7), [a], []);
            push(&mut f, head, call);
            held[path].push(s);
        }
        let (s, a) = slot(&mut f, last, 64);
        use_slot(&mut f, last, a, x);
        after[path] = s;
    }
    let apart = |f: &Func, slots: &[u32]| {
        let (at, _, _) = slot_layout(f, 0, true, true);
        let mut at: Vec<_> = slots.iter().map(|&s| at[s as usize]).collect();
        at.sort_unstable();
        at.windows(2).all(|w| w[0] != w[1])
    };
    for path in 0..2 {
        let mut all = held[path].clone();
        all.push(after[path]);
        assert!(apart(&f, &all), "path {path}");
    }
    let paths = |n: usize| (n * (SLOTS + 1) * 64) as i64;
    assert_eq!(slot_layout(&f, 0, true, true).1, paths(1), "the paths share, and `before` with them");
    assert!(share(&f, before, held[0][0]));

    // each kept slot: one interval, in the block that hands it out, and a bit for each later one
    let cand: Vec<usize> = held.iter().flatten().map(|&s| s as usize).collect();
    let (der, _, _, kept) = slot_sets(&f).unwrap();
    assert!(cand.iter().all(|&s| kept[s]));
    let acc: Vec<_> = (0..cand.len()).map(|k| {
        let p = 4 * (k % SLOTS) as u32 + 2;
        vec![(heads[k / SLOTS] as u32, p, p + 1)]
    }).collect();
    let (live, through) = frame::slot_live_intervals(&f, &cand, &der, &acc, &vec![vec![Some(true)]; cand.len()], &vec![vec![false]; cand.len()], &kept);
    let words = f.blocks.len().div_ceil(64);
    for (k, live) in live.iter().enumerate() {
        let head = heads[k / SLOTS] as u32;
        assert_eq!(live[..], [(head, acc[k][0].1, 4 * SLOTS as u32 + 1)]);
        let bits = &through[k * words..(k + 1) * words];
        assert_eq!(bits.iter().map(|x| x.count_ones() as usize).sum::<usize>(), LONG - 1);
        assert!(bits[head as usize / 64] >> (head % 64) & 1 == 0);
    }

    // both paths reach the join: any two kept slots are live there at once
    for head in heads {
        f.blocks[head + LONG - 1].term = Term::Jump(join as u32);
    }
    let all: Vec<u32> = held.concat();
    assert!(apart(&f, &all));
    assert!(share(&f, before, held[0][0]));
}

/// A result handed back in memory can hold an address the callee is only known to return.
#[test]
fn a_result_buffer_may_hold_the_other_arguments_address() {
    let (mut f, x) = func(1);
    f.blocks[0].term = Term::Ret0;
    let (out, r) = slot(&mut f, 0, 64);
    let (held, a) = slot(&mut f, 0, 256);
    push(&mut f, 0, Inst::Store(M, a, 0, x));
    let call = f.ops.call_with(Callee::Fn(7), CALL_SRET, &[r, a], &[]);
    push(&mut f, 0, call);
    let (after, b) = slot(&mut f, 0, 256);
    use_slot(&mut f, 0, b, x);
    for (returned, shared) in [(true, false), (false, true)] {
        f.aux_mut().nocapture = vec![(Callee::Fn(7), 1, returned, None)];
        assert_eq!(share(&f, held, after), shared);
        assert!(!slot_sets(&f).unwrap().3[out as usize], "the callee only writes its result buffer");
    }
}

/// An address stored as a vector's lane escapes as a stored integer does.
#[test]
fn an_address_in_a_stored_vector_escapes() {
    for indexed in [false, true] {
        for stored in [false, true] {
            let (mut f, x) = func(1);
            f.blocks[0].term = Term::Ret0;
            let (held, a) = slot(&mut f, 0, 256);
            push(&mut f, 0, Inst::Store(M, a, 0, x));
            let v = f.vreg(Cls::V128);
            push(&mut f, 0, Inst::VX(VX::FromLo64, v, a, a));
            if stored {
                push(&mut f, 0, if indexed { Inst::VStoreX(x, x, 0, 0, v) } else { Inst::VStore(x, 0, v) });
            }
            let (after, b) = slot(&mut f, 0, 256);
            use_slot(&mut f, 0, b, x);
            assert_eq!(slot_sets(&f).unwrap().1[held as usize], stored, "indexed {indexed}");
            assert_eq!(share(&f, held, after), !stored, "indexed {indexed}");
        }
    }
}
