//! Edge cases of passes that answer several questions in one walk, or follow a result through a
//! worklist: dominators, low-bit and zero-above facts, dead code, address folding, moved
//! constants, slot scans, the debug table and the late zeros of promoted slots.
use relax_backend::passes;
use relax_backend::rir::*;
use relax_backend::rir_eval::{eval, Arg, EvalInput, EvalOutcome, Val};

const U8: IntTy = IntTy { bits: 8, signed: false };
const U64: IntTy = IntTy { bits: 64, signed: false };

/// `blocks` empty blocks, one parameter.
fn func(blocks: usize) -> (Func, VReg) {
    let mut f = Func::new("edge".into(), 0);
    let x = f.vreg(Cls::I);
    f.set_params([x]);
    f.set_rets([Cls::I]);
    for _ in 0..blocks {
        f.block();
    }
    (f, x)
}

fn push(f: &mut Func, b: usize, i: Inst) {
    f.blocks.at_mut(b).push(i, 0);
}

#[test]
fn dominators_of_a_two_entry_loop_with_an_unreachable_predecessor() {
    let (mut f, x) = func(6);
    f.blocks[0].term = Term::Branch(x, 1, 2);
    f.blocks[1].term = Term::Jump(3);
    f.blocks[2].term = Term::Branch(x, 3, 3);
    f.blocks[3].term = Term::Branch(x, 1, 4);
    f.blocks[4].term = Term::Ret1(x);
    f.blocks[5].term = Term::Jump(3);
    assert_eq!(relax_backend::dom::idoms(&f), [0, 0, 0, 0, 3, u32::MAX]);
}

/// An and / or / xor keeps its operands' upper bits only while its own result is read narrowly:
/// a whole-register read of the last result reaches the first, whatever the block order.
#[test]
fn a_wide_read_clears_a_bitwise_chain_back_to_its_start() {
    for wide in [false, true] {
        let (mut f, x) = func(3);
        let [a, b, c] = [(); 3].map(|_| f.vreg(Cls::I));
        f.blocks[0].term = Term::Jump(2);
        push(&mut f, 2, Inst::IBin(IOp::Add, U8, a, x, x));
        push(&mut f, 2, Inst::IBin(IOp::And, U8, b, a, a));
        push(&mut f, 2, Inst::IBin(IOp::Or, U8, c, b, b));
        f.blocks[2].term = Term::Jump(1);
        if !wide {
            push(&mut f, 1, Inst::Store(Mem::Int(1, false), x, 0, c));
        }
        f.blocks[1].term = Term::Ret1(if wide { c } else { x });
        let low = passes::low_bits_only(&relax_session::Options::default(), &f);
        assert_eq!([a, b, c].map(|v| low[v.0 as usize]), [!wide; 3], "wide {wide}");
    }
}

#[test]
fn zero_above_follows_copies_to_a_fixed_point() {
    let (mut f, x) = func(3);
    let [byte, half, m, n, p] = [(); 5].map(|_| f.vreg(Cls::I));
    f.blocks[0].term = Term::Jump(2);
    // read in block 1, defined in block 2: the copies come before their sources
    push(&mut f, 1, Inst::Mov(n, m));
    push(&mut f, 1, Inst::Mov(m, n));
    push(&mut f, 1, Inst::Mov(p, x));
    f.blocks[1].term = Term::Ret2([n, p]);
    push(&mut f, 2, Inst::Load(Mem::Int(1, false), byte, x, 0));
    push(&mut f, 2, Inst::Load(Mem::Int(2, false), half, x, 0));
    push(&mut f, 2, Inst::Mov(m, byte));
    push(&mut f, 2, Inst::Mov(m, half));
    f.blocks[2].term = Term::Jump(1);
    let low = vec![false; f.vregs.len()];
    let z = passes::zero_above(&relax_session::Options::default(), &f, &low);
    assert_eq!([byte, half, m, n, p].map(|v| z[v.0 as usize]), [8, 16, 16, 16, 0]);
}

#[test]
fn a_self_copy_is_dead_even_when_every_value_is_read() {
    let (mut f, x) = func(1);
    push(&mut f, 0, Inst::Mov(x, x));
    f.blocks[0].term = Term::Ret1(x);
    assert!(passes::dce(&mut f));
    assert!(f.blocks.insts(0).is_empty(), "{}", f.dump());
}

/// An access folds the address arithmetic of its own block only.
#[test]
fn an_address_folds_within_its_block_and_not_from_another() {
    for apart in [false, true] {
        let (mut f, x) = func(2);
        let [i, a, d] = [(); 3].map(|_| f.vreg(Cls::I));
        let at = apart as usize;
        push(&mut f, 0, Inst::IBinI(IOp::Shl, U64, i, x, 3));
        push(&mut f, 0, Inst::IBin(IOp::Add, U64, a, x, i));
        // an access in the first block too, so that block is looked at either way
        f.blocks[0].term = Term::Jump(1);
        push(&mut f, at, Inst::Load(Mem::Int(8, false), d, a, 0));
        f.blocks[1].term = Term::Ret1(d);
        passes::addr_modes(&mut f);
        let folded = f.blocks.insts(at).iter().any(|i| matches!(i, Inst::LoadX(..)));
        assert_eq!(folded, !apart, "apart {apart}\n{}", f.dump());
    }
}

/// A constant read only on a panic path moves there, and then down to its reader.
#[test]
fn a_constant_moved_to_a_cold_block_sinks_to_its_use() {
    let (mut f, x) = func(3);
    let [k, a, r] = [(); 3].map(|_| f.vreg(Cls::I));
    push(&mut f, 0, Inst::Iconst(k, 7));
    f.blocks[0].term = Term::Branch(x, 1, 2);
    f.blocks[1].term = Term::Ret1(x);
    push(&mut f, 2, Inst::IBinI(IOp::Add, U64, a, x, 1));
    push(&mut f, 2, Inst::IBin(IOp::Add, U64, r, a, k));
    f.blocks[2].term = Term::Unreachable;
    passes::sink_consts(&mut f);
    assert!(f.blocks.insts(0).is_empty(), "{}", f.dump());
    assert_eq!(f.blocks.insts(2)[1], Inst::Iconst(k, 7), "{}", f.dump());
}

#[test]
fn a_slot_scan_counts_every_read_and_none_without_an_address() {
    let (mut f, x) = func(1);
    let s = f.slot(16, 8);
    let [a, d] = [(); 2].map(|_| f.vreg(Cls::I));
    f.blocks[0].term = Term::Ret1(x);
    let none = passes::slot_scan(&f);
    assert_eq!((none.vs.len(), none.reads[s as usize], none.writes[s as usize], none.esc[s as usize]), (f.vregs.len(), 0, 0, false));
    push(&mut f, 0, Inst::SlotAddr(a, s));
    push(&mut f, 0, Inst::Load(Mem::Int(8, false), d, a, 0));
    push(&mut f, 0, Inst::Copy(x, a, 16));
    let sc = passes::slot_scan(&f);
    assert_eq!((sc.reads[s as usize], sc.rd_end[s as usize]), (2, 16));
}

/// The debug table follows a copy that `simplify` renames away and keeps a folded constant.
#[test]
fn a_named_copy_and_constant_survive_simplify() {
    let (mut f, x) = func(1);
    let [k, m, r] = [(); 3].map(|_| f.vreg(Cls::I));
    push(&mut f, 0, Inst::Iconst(k, 5));
    push(&mut f, 0, Inst::Mov(m, x));
    push(&mut f, 0, Inst::IBin(IOp::Add, U64, r, m, k));
    f.blocks[0].term = Term::Ret1(r);
    f.aux_mut().dbg = vec![DbgVar { ctx: 0, local: 0, loc: DbgLoc::Regs(vec![m, k]), k: Vec::new() }];
    passes::simplify(&relax_session::Options::default(), &mut f, None, true, true);
    assert_eq!(f.aux().dbg[0].loc, DbgLoc::Regs(vec![x, DBG_NONE]), "{}", f.dump());
    assert_eq!(f.aux().dbg[0].k, [(1, 5)]);
}

/// A compare of a value that is a constant on each way in (an `Ordering`) becomes a result per
/// way in.
#[test]
fn a_compare_of_a_phi_of_constants_is_decided_on_each_path() {
    let (mut f, x) = func(4);
    let [r, c, d] = [(); 3].map(|_| f.vreg(Cls::I));
    f.blocks[0].term = Term::Branch(x, 1, 2);
    for (b, k) in [(1, 0), (2, 1)] {
        push(&mut f, b, Inst::Iconst(r, k));
        f.blocks[b].term = Term::Jump(3);
    }
    push(&mut f, 3, Inst::ICmpI(Cond::Eq, false, c, r, 1));
    push(&mut f, 3, Inst::IBin(IOp::Add, U64, d, c, x));
    f.blocks[3].term = Term::Ret1(d);
    passes::simplify(&relax_session::Options::default(), &mut f, None, true, true);
    assert!(!f.blocks.iter().flat_map(|b| b.insts).any(|i| matches!(i, Inst::ICmpI(..))), "{}", f.dump());
}

/// A promoted slot read after a join one path of which never wrote it: the zero goes on that
/// path alone.
#[test]
fn a_promoted_cell_is_zeroed_only_where_no_write_reaches() {
    let (mut f, x) = func(4);
    let s = f.slot(8, 8);
    let [a, b, d] = [(); 3].map(|_| f.vreg(Cls::I));
    f.blocks[0].term = Term::Branch(x, 1, 2);
    push(&mut f, 1, Inst::SlotAddr(a, s));
    push(&mut f, 1, Inst::Store(Mem::Int(8, false), a, 0, x));
    f.blocks[1].term = Term::Jump(3);
    f.blocks[2].term = Term::Jump(3);
    push(&mut f, 3, Inst::SlotAddr(b, s));
    push(&mut f, 3, Inst::Load(Mem::Int(8, false), d, b, 0));
    f.blocks[3].term = Term::Ret1(d);
    assert!(passes::sroa(&mut f));
    let zeros = |b: usize| f.blocks.insts(b).iter().filter(|i| matches!(i, Inst::Iconst(_, 0))).count();
    assert_eq!([0, 1, 2, 3].map(zeros), [0, 0, 1, 0], "{}", f.dump());
    assert!(!f.blocks.iter().flat_map(|b| b.insts).any(|i| matches!(i, Inst::Load(..) | Inst::Store(..))), "{}", f.dump());
}

/// A first round whose only change is a dead instruction going still needs the second: with that
/// reader gone, a value has one reading block left and moves there.
#[test]
fn a_second_round_follows_a_first_that_only_removed_dead_work() {
    let (mut f, x) = func(3);
    let [d, dead] = [(); 2].map(|_| f.vreg(Cls::I));
    push(&mut f, 0, Inst::IBinI(IOp::Add, U64, d, x, 1));
    push(&mut f, 0, Inst::IBinI(IOp::Add, U64, dead, d, 1));
    f.blocks[0].term = Term::Branch(x, 1, 2);
    f.blocks[1].term = Term::Ret1(d);
    f.blocks[2].term = Term::Ret1(x);
    passes::simplify(&relax_session::Options::default(), &mut f, None, true, true);
    assert_eq!([0, 1, 2].map(|b| f.blocks.insts(b).len()), [0, 1, 0], "{}", f.dump());
}

/// The entry block is entered from outside too: what its one back edge brings is not known there.
#[test]
fn facts_of_a_back_edge_into_the_entry_do_not_reach_the_first_pass() {
    const WORD: Mem = Mem::Int(8, false);
    // threading: b2's `c = 0` says nothing of the parameter c
    let (mut f, c) = func(4);
    let p = f.vreg(Cls::I);
    f.set_params([c, p]);
    push(&mut f, 0, Inst::Store(WORD, p, 0, c));
    f.blocks[0].term = Term::Jump(1);
    f.blocks[1].term = Term::Branch(c, 2, 3);
    push(&mut f, 2, Inst::Iconst(c, 0));
    f.blocks[2].term = Term::Jump(0);
    f.blocks[3].term = Term::Ret1(c);
    let mut g = f.clone();
    passes::thread_known(&mut g);
    for first in [1, 0] {
        let input = EvalInput { args: vec![Arg::I(first), Arg::Buf { buf: 0, off: 0 }], bufs: vec![vec![7; 16]], ro: vec![] };
        let outcome = eval(&g, &input);
        assert_eq!(outcome, eval(&f, &input), "c = {first}\n{}", g.dump());
        assert!(matches!(&outcome, EvalOutcome::Return(v, _) if v[..] == [Val::I(0)]), "{outcome:?}");
    }

    // a copy at the entry of what the latch loaded reads memory on the first pass
    let (mut f, n) = func(3);
    let [d, s, v] = [(); 3].map(|_| f.vreg(Cls::I));
    f.set_params([n, d, s, v]);
    push(&mut f, 0, Inst::Copy(d, s, 8));
    f.blocks[0].term = Term::Branch(n, 1, 2);
    push(&mut f, 1, Inst::Load(WORD, v, s, 0));
    push(&mut f, 1, Inst::Iconst(n, 0));
    f.blocks[1].term = Term::Jump(0);
    f.blocks[2].term = Term::Ret1(v);
    let mut g = f.clone();
    passes::expand_small_copies(&mut g);
    for n in [0, 1] {
        let input = EvalInput { args: vec![Arg::I(n), Arg::Buf { buf: 0, off: 0 }, Arg::Buf { buf: 1, off: 0 }, Arg::I(9)], bufs: vec![vec![0; 8], vec![5; 8]], ro: vec![] };
        assert_eq!(eval(&g, &input), eval(&f, &input), "n = {n}\n{}", g.dump());
    }
}
