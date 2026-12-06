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

/// A value copied from one defined later in block order takes a second round; a value that may
/// point into more than four slots makes them escape; an address stored escapes.
#[test]
fn slot_sets_follow_late_definitions_and_give_up_on_big_sets() {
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
    // five slots into one value: past the bound the analysis never settles
    let (mut g, x) = func(1);
    let p = g.vreg(Cls::I);
    for _ in 0..5 {
        let (_, a) = slot(&mut g, 0, 64);
        push(&mut g, 0, Inst::Sel(p, x, a, p));
    }
    g.blocks[0].term = Term::Ret(vec![]);
    assert!(slot_sets(&g).is_none());
    assert!(frame::slot_colors_used(&g, 8, &[true; 5]).is_none());
}
