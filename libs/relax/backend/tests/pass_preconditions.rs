//! Passes that first ask whether a function holds anything they act on still act on the smallest
//! function that holds it, and leave one that does not as it was.
use relax_backend::passes;
use relax_backend::rir::*;

const U64: IntTy = IntTy { bits: 64, signed: false };

/// `blocks` empty blocks, one parameter.
fn func(blocks: usize) -> (Func, VReg) {
    let mut f = Func::new("pre".into(), 0);
    let x = f.vreg(Cls::I);
    f.params = vec![x];
    f.rets = vec![Cls::I];
    for _ in 0..blocks {
        f.block();
    }
    (f, x)
}

fn push(f: &mut Func, b: usize, i: Inst) {
    f.blocks[b].insts.push(i);
    f.blocks[b].pos.push(0);
}

#[test]
fn jumps_thread_with_an_empty_block_or_a_branch_to_one_target() {
    // no empty block: a branch whose targets are equal is still a jump
    let (mut f, x) = func(2);
    push(&mut f, 1, Inst::Iconst(x, 1));
    f.blocks[0].term = Term::Branch(x, 1, 1);
    f.blocks[1].term = Term::Ret(vec![x]);
    passes::thread_jumps(&mut f);
    assert_eq!(f.blocks[0].term, Term::Jump(1));
    // an empty block on the way
    let (mut f, x) = func(3);
    f.blocks[0].term = Term::Jump(1);
    f.blocks[1].term = Term::Jump(2);
    f.blocks[2].term = Term::Ret(vec![x]);
    passes::thread_jumps(&mut f);
    assert_eq!(f.blocks[0].term, Term::Jump(2));
}

#[test]
fn a_test_of_a_compare_before_its_branch_goes_in_both_forms() {
    for xor in [false, true] {
        let (mut f, x) = func(3);
        let [c, n] = [(); 2].map(|_| f.vreg(Cls::I));
        push(&mut f, 0, Inst::ICmpI(Cond::Lt, false, c, x, 5));
        push(&mut f, 0, if xor { Inst::IBinI(IOp::Xor, U64, n, c, 1) } else { Inst::ICmpI(Cond::Eq, false, n, c, 0) });
        f.blocks[0].term = Term::Branch(n, 1, 2);
        f.blocks[1].term = Term::Ret(vec![x]);
        f.blocks[2].term = Term::Ret(vec![x]);
        assert!(passes::branch_on_compare(&mut f), "xor {xor}");
        assert_eq!(f.blocks[0].term, Term::Branch(c, 2, 1), "xor {xor}");
    }
}

/// An instruction read only in a successor with one predecessor moves there; into the entry or a
/// block with two predecessors it does not.
#[test]
fn work_sinks_only_into_a_block_entered_from_one_place() {
    for joined in [false, true] {
        let (mut f, x) = func(3);
        let d = f.vreg(Cls::I);
        push(&mut f, 0, Inst::IBinI(IOp::Add, U64, d, x, 1));
        f.blocks[0].term = Term::Branch(x, 1, 2);
        f.blocks[1].term = Term::Ret(vec![d]);
        f.blocks[2].term = if joined { Term::Jump(1) } else { Term::Ret(vec![x]) };
        assert_eq!(passes::sink_to_successor(&mut f), !joined, "joined {joined}");
        assert_eq!(f.blocks[1].insts.len(), !joined as usize, "joined {joined}");
    }
}

/// One block: no cold path to move constants to, yet a constant read once still moves down to
/// its reader.
#[test]
fn a_single_use_constant_sinks_within_its_only_block() {
    let (mut f, x) = func(1);
    let [k, a, r] = [(); 3].map(|_| f.vreg(Cls::I));
    push(&mut f, 0, Inst::Iconst(k, 7));
    push(&mut f, 0, Inst::IBinI(IOp::Add, U64, a, x, 1));
    push(&mut f, 0, Inst::IBin(IOp::Add, U64, r, a, k));
    f.blocks[0].term = Term::Ret(vec![r]);
    passes::sink_consts(&mut f);
    assert_eq!(f.blocks[0].insts[1], Inst::Iconst(k, 7), "{}", f.dump());
}

#[test]
fn dead_work_and_what_only_it_read_go() {
    let (mut f, x) = func(1);
    let [a, b] = [(); 2].map(|_| f.vreg(Cls::I));
    push(&mut f, 0, Inst::IBinI(IOp::Add, U64, a, x, 1));
    push(&mut f, 0, Inst::IBinI(IOp::Add, U64, b, a, 1));
    f.blocks[0].term = Term::Ret(vec![x]);
    assert!(passes::dce(&mut f));
    assert!(f.blocks[0].insts.is_empty(), "{}", f.dump());
    assert!(!passes::dce(&mut f));
}

#[test]
fn a_slot_address_is_followed_through_copies_and_constant_adds() {
    let (mut f, x) = func(2);
    let s = f.slot(32, 8);
    let [a, b, c, d] = [(); 4].map(|_| f.vreg(Cls::I));
    // the copy of `b` comes first in block order: a second walk reaches it
    f.blocks[0].term = Term::Jump(1);
    push(&mut f, 1, Inst::SlotAddr(a, s));
    push(&mut f, 1, Inst::IBinI(IOp::Add, U64, b, a, 8));
    push(&mut f, 1, Inst::Mov(c, b));
    push(&mut f, 1, Inst::Load(Mem::Int(8, false), d, c, 8));
    f.blocks[1].term = Term::Ret(vec![x]);
    let sc = passes::slot_scan(&f);
    assert_eq!(sc.vs[c.0 as usize], (s, 8));
    assert_eq!((sc.rd_end[s as usize], sc.esc[s as usize]), (24, false));
}
