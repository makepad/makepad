//! The frame layout (`frame::slot_layout`): which stack slots share storage -- only those whose
//! lifetimes cannot meet, through straight-line code, joins and loops -- alignment, unused slots,
//! and the address analysis under it (`slot_sets`), including values whose sets need a second
//! round and sets too big to follow.
use relax_backend::frame::{self, slot_layout, slot_sets};
use relax_backend::rir::*;

const M: Mem = Mem::Int(8, false);

fn push(f: &mut Func, b: usize, i: Inst) {
    f.blocks[b].insts.push(i);
    f.blocks[b].pos.push(0);
}

fn func(blocks: usize) -> (Func, VReg) {
    let mut f = Func::new("frame".into(), 0);
    let x = f.vreg(Cls::I);
    f.params = vec![x];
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
    f.blocks[0].term = Term::Ret(vec![]);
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
    f.blocks[0].term = Term::Ret(vec![]);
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
    g.blocks[0].term = Term::Ret(vec![]);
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
    f.blocks[3].term = Term::Ret(vec![]);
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
    f.blocks[3].term = Term::Ret(vec![]);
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
    push(&mut f, 1, Inst::Call(Callee::Fn(7), vec![], vec![]));
    f.blocks[1].term = Term::Invoke(2, 3);
    f.blocks[2].term = Term::Ret(vec![]);
    let pad = escape(&mut f, 3, 8192, x);
    f.blocks[3].term = Term::Resume;
    assert!(!share(&f, a, pad), "the larger slot can be reached by unwinding");

    let (mut f, x) = func(3);
    f.blocks[0].term = Term::Branch(x, 1, 2);
    f.blocks[1].term = Term::Ret(vec![]);
    f.blocks[2].term = Term::Ret(vec![]);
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
            f.baseline = baseline;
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
            f.blocks[4].term = Term::Ret(vec![]);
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
        f.baseline = true;
        f.blocks[0].term = Term::Jump(1);
        let (s0, a) = slot(&mut f, 1, 256);
        use_slot(&mut f, 1, a, x);
        let (s1, b) = slot(&mut f, 1, 256);
        use_slot(&mut f, 1, b, x);
        f.blocks[1].term = Term::Branch(x, 1, 2);
        f.blocks[2].term = Term::Ret(vec![]);
        for _ in 0..8 {
            let (_, p) = slot(&mut f, 2, 512);
            use_slot(&mut f, 2, p, x);
        }
        f.slots[s0 as usize].born = born;
        f.slots[s1 as usize].born = born;
        assert_eq!(share(&f, s0, s1), born, "born {born}");
    }
}

#[test]
fn slot_sets_follow_late_definitions_and_bail_out_if_still_changing() {
    let (mut f, x) = func(3);
    let (s, a) = slot(&mut f, 0, 8);
    let [late, early] = [(); 2].map(|_| f.vreg(Cls::I));
    f.blocks[0].term = Term::Jump(2);
    push(&mut f, 1, Inst::Mov(early, late));
    f.blocks[1].term = Term::Ret(vec![]);
    push(&mut f, 2, Inst::Mov(late, a));
    f.blocks[2].term = Term::Jump(1);
    let (der, esc, _) = slot_sets(&f).expect("settles");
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
    g.blocks[1].term = Term::Ret(vec![]);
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
    f.blocks[1].term = Term::Ret(vec![]);
    let (der, esc, _) = slot_sets(&f).expect("a full set settles");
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
    f.slots[last as usize].arg = true;
    let (other, q) = slot(&mut f, 2, 64);
    push(&mut f, 2, Inst::Call(Callee::Fn(7), vec![late, q], vec![]));
    let r = f.vreg(Cls::I);
    push(&mut f, 1, Inst::Load(M, r, p, 0));
    let (_, esc, arg_ok) = slot_sets(&f).unwrap();
    assert!(!arg_ok[last as usize]);
    assert!(esc[other as usize]);
}
