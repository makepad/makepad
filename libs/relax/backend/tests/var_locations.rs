//! The variable-location table (`dbgloc::build`): where each named local is while a call runs --
//! a callee-saved register, a save or spill slot, a constant, a value of its copy class, or a
//! recomputation from one -- or nowhere. Straight-line code, joins and loops (whose liveness
//! needs more than one sweep), redefinitions, and homes the block overwrote before the call.
//! The allocation is made by hand, so every home is chosen by the test.
use relax_backend::dbgloc::{self, Base, Calc, CalcOp, Home, VarKind};
use relax_backend::regalloc::{Alloc, Loc, Remat};
use relax_backend::rir::*;

const U64: IntTy = IntTy { bits: 64, signed: false };
const CALLEE: [u8; 3] = [19, 20, 21];
const ARGS: [u8; 2] = [0, 1];
const CAPTURED: [u8; 6] = [0, 1, 2, 3, 4, 5];
const WRITES: [u8; 1] = [9];

fn func(blocks: usize, values: usize) -> (Func, Vec<VReg>) {
    let mut f = Func::new("vars".into(), 0);
    let v: Vec<VReg> = (0..values).map(|_| f.vreg(Cls::I)).collect();
    for _ in 0..blocks {
        f.block();
    }
    (f, v)
}

fn push(f: &mut Func, b: usize, i: Inst) {
    f.blocks.at_mut(b).push(i, 0);
}

/// A call of nothing: its position is a site.
fn call(f: &mut Func) -> Inst {
    f.ops.call(Callee::Host(Sym::new(1)), [], [])
}

/// An allocation giving `f`'s values these homes; positions as the allocator numbers them.
fn alloc(f: &Func, loc: Vec<Loc>) -> Alloc {
    let (mut block_start, mut block_end, mut pos) = (Vec::new(), Vec::new(), 0u32);
    for b in &f.blocks {
        block_start.push(pos);
        pos += 2 * b.insts.len() as u32 + 2;
        block_end.push(pos);
    }
    let n = f.vregs.len();
    Alloc { loc, used_callee_int: CALLEE.to_vec(), used_callee_flt: Vec::new(), spill_bytes: 256, block_start, block_end, saves: Default::default(), start: vec![0; n], end: vec![0; n], uses: vec![0; n], remat: vec![Remat::No; n], windows: Vec::new(), chained: Vec::new(), save_skip: Default::default(), restore_skip: Default::default(), store_skip: Default::default(), exit_stores: Default::default(), entry_saves: Default::default(), copy_reg: Default::default() }
}

fn name(f: &mut Func, local: u32, v: VReg) {
    f.aux_mut().dbg.push(DbgVar { ctx: 0, local, loc: DbgLoc::Regs(vec![v]), k: Vec::new() });
}

/// The table for every call of `f`, and per call (in code order) the (local, home) it locates.
fn located(f: &Func, al: &Alloc) -> Vec<Vec<(u32, Home)>> {
    let mut calls = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        for (ii, i) in b.insts.iter().enumerate() {
            if matches!(i, any_call!()) {
                calls.push((al.inst_pos(bi, ii), 100 + calls.len() as u32));
            }
        }
    }
    let spill = |o: i32| -1000 - o;
    let slot = |s: u32| Some(-100 * (s as i32 + 1));
    let fr = dbgloc::Frame { callee_int: &CALLEE, callee_flt: &[], arg_regs: &ARGS, captured: &CAPTURED, call_writes: &WRITES, spill_fp: &spill, slot_fp: &slot };
    let b = dbgloc::build(f, al, &fr, &calls);
    let t = if b.is_empty() { Default::default() } else { dbgloc::decode(&b).expect("parses") };
    assert_eq!(if b.is_empty() { Vec::new() } else { dbgloc::encode(&t) }, b, "the table re-encodes as built");
    (0..calls.len()).map(|k| t.site(100 + k as u32).unwrap_or(&[]).iter().map(|&(var, _, h)| (t.vars[var as usize].local, h)).collect()).collect()
}

#[test]
fn nothing_named_and_slot_variables_only() {
    let (mut f, v) = func(1, 2);
    push(&mut f, 0, Inst::Iconst(v[0], 1));
    let site = call(&mut f);
    push(&mut f, 0, site);
    f.blocks[0].term = Term::Ret0;
    let al = alloc(&f, vec![Loc::Reg(19), Loc::None]);
    assert_eq!(located(&f, &al), vec![vec![]], "no named local: no table");
    // two slot variables: their frame homes, no leaf at any site
    let (a, b) = (f.slot(8, 8), f.slot(8, 8));
    let [pa, pb] = [(); 2].map(|_| f.vreg(Cls::I));
    push(&mut f, 0, Inst::SlotAddr(pa, a));
    push(&mut f, 0, Inst::SlotAddr(pb, b));
    f.aux_mut().dbg = vec![DbgVar { ctx: 0, local: 3, loc: DbgLoc::Slot(a, 4), k: Vec::new() }, DbgVar { ctx: 0, local: 4, loc: DbgLoc::Slot(b, 0), k: Vec::new() }];
    let al = alloc(&f, vec![Loc::Reg(19), Loc::None, Loc::None, Loc::None]);
    let spill = |o: i32| o;
    for (shared, kinds) in [(false, [VarKind::Frame(-96), VarKind::Frame(-200)]), (true, [VarKind::Shared, VarKind::Shared])] {
        let slot = |s: u32| Some(if shared { -100 } else { -100 * (s as i32 + 1) });
        let fr = dbgloc::Frame { callee_int: &CALLEE, callee_flt: &[], arg_regs: &ARGS, captured: &CAPTURED, call_writes: &WRITES, spill_fp: &spill, slot_fp: &slot };
        let t = dbgloc::decode(&dbgloc::build(&f, &al, &fr, &[(al.inst_pos(0, 1), 100)])).unwrap();
        assert_eq!(t.vars.iter().map(|v| v.kind.clone()).collect::<Vec<_>>(), kinds, "shared {shared}");
        assert!(t.sites.is_empty());
    }
}

/// One block, one call: a value live across it in a callee-saved register, in a save slot, in a
/// spill slot, as a constant; one dead before the call; one redefined after it.
#[test]
fn a_value_is_located_where_it_lives_across_the_call() {
    let (mut f, v) = func(1, 6);
    for (k, x) in v.iter().enumerate() {
        push(&mut f, 0, Inst::Iconst(*x, k as i64));
    }
    // v[4]'s only read is before the call
    let sink = f.vreg(Cls::I);
    push(&mut f, 0, Inst::Mov(sink, v[4]));
    let site = call(&mut f);
    push(&mut f, 0, site);
    // v[5] is written again before it is read: its value at the call is dead
    push(&mut f, 0, Inst::Iconst(v[5], 9));
    f.blocks[0].term = f.ops.ret([v[0], v[1], v[2], v[3], v[5]]);
    for (local, x) in v.iter().enumerate() {
        name(&mut f, local as u32, *x);
    }
    let mut al = alloc(&f, vec![Loc::Reg(19), Loc::Reg(3), Loc::Stack(40), Loc::None, Loc::Reg(2), Loc::Reg(20), Loc::Reg(4)]);
    al.remat[3] = Remat::Const(3);
    let at = al.inst_pos(0, 7);
    al.saves.insert(at, vec![(v[1], 8)]);
    assert_eq!(located(&f, &al), vec![vec![(0, Home::Reg(19)), (1, Home::Fp(-1008)), (2, Home::Fp(-1040)), (3, Home::Const(3))]]);
    // a spill slot whose store the allocator skips holds nothing
    al.store_skip.insert((al.inst_pos(0, 2), v[2].0));
    assert_eq!(located(&f, &al)[0], vec![(0, Home::Reg(19)), (1, Home::Fp(-1008)), (3, Home::Const(3))]);
}

/// A name read through a copy is held by the copy; a value computed from a held one is
/// recomputed from it.
#[test]
fn copies_and_recomputations_stand_in() {
    let (mut f, v) = func(1, 3);
    let [x, copy, twice] = v[..] else { unreachable!() };
    push(&mut f, 0, Inst::Iconst(x, 5));
    push(&mut f, 0, Inst::Mov(copy, x));
    push(&mut f, 0, Inst::IBinI(IOp::Mul, U64, twice, copy, 2));
    let site = call(&mut f);
    push(&mut f, 0, site);
    f.blocks[0].term = Term::Ret1(copy);
    name(&mut f, 0, x);
    name(&mut f, 1, twice);
    let al = alloc(&f, vec![Loc::None, Loc::Reg(19), Loc::None]);
    let calc = Home::Calc(Calc { op: CalcOp::Mul, bits: 64, signed: false, imm: 2, base: Base::Reg(19) });
    // `twice` is read nowhere after the call, so only a block that holds it on entry could
    // list it; it is no candidate here
    assert_eq!(located(&f, &al), vec![vec![(0, Home::Reg(19))]]);
    let (mut g, w) = func(1, 3);
    let [x, copy, twice] = w[..] else { unreachable!() };
    push(&mut g, 0, Inst::Iconst(x, 5));
    push(&mut g, 0, Inst::Mov(copy, x));
    push(&mut g, 0, Inst::IBinI(IOp::Mul, U64, twice, copy, 2));
    let site = call(&mut g);
    push(&mut g, 0, site);
    g.blocks[0].term = Term::Ret2([copy, twice]);
    name(&mut g, 0, x);
    name(&mut g, 1, twice);
    // (`twice` lives across the call but has no home: recomputed from the copy's)
    let al = alloc(&g, vec![Loc::None, Loc::Reg(19), Loc::None]);
    assert_eq!(located(&g, &al), vec![vec![(0, Home::Reg(19)), (1, calc)]]);
}

/// `b0 -> b2 -> b1 -> b2 | b3`: the loop's blocks are numbered against the flow, and `x`, read
/// only in b3, is live around the loop; the calls in b1 and b2 locate it. `y`, read before the
/// loop's call in b1 and written again in b2, is not live at b2's call.
#[test]
fn liveness_goes_around_a_loop_numbered_against_the_flow() {
    let (mut f, v) = func(4, 3);
    let [x, y, c] = v[..] else { unreachable!() };
    push(&mut f, 0, Inst::Iconst(x, 1));
    push(&mut f, 0, Inst::Iconst(y, 2));
    push(&mut f, 0, Inst::Iconst(c, 1));
    f.blocks[0].term = Term::Jump(2);
    let site = call(&mut f);
    push(&mut f, 2, site);
    push(&mut f, 2, Inst::Iconst(y, 3));
    f.blocks[2].term = Term::Branch(c, 1, 3);
    let site = call(&mut f);
    push(&mut f, 1, site);
    let t = f.vreg(Cls::I);
    push(&mut f, 1, Inst::Mov(t, y));
    f.blocks[1].term = Term::Jump(2);
    f.blocks[3].term = Term::Ret1(x);
    name(&mut f, 0, x);
    name(&mut f, 1, y);
    let al = alloc(&f, vec![Loc::Reg(19), Loc::Reg(20), Loc::Reg(21), Loc::None]);
    // calls in code order: b1's, then b2's
    assert_eq!(located(&f, &al), vec![vec![(0, Home::Reg(19)), (1, Home::Reg(20))], vec![(0, Home::Reg(19))]]);
}

/// A value dead in a block but live at the end of every predecessor is still in its home --
/// unless the block wrote there before the call: the same spill bytes, or bytes overlapping
/// them (a home is read 32 bytes wide), or its register.
#[test]
fn a_value_held_on_entry_is_lost_when_the_block_overwrites_its_home() {
    for (writer, lost) in [(Loc::Stack(200), false), (Loc::Stack(40), true), (Loc::Stack(71), true), (Loc::Stack(72), false), (Loc::Stack(9), true), (Loc::Stack(8), false), (Loc::Reg(20), false)] {
        let (mut f, v) = func(2, 3);
        let [x, other, w] = v[..] else { unreachable!() };
        push(&mut f, 0, Inst::Iconst(x, 1));
        push(&mut f, 0, Inst::Iconst(other, 2));
        let t = f.vreg(Cls::I);
        push(&mut f, 1, Inst::Iconst(w, 7));
        push(&mut f, 1, Inst::Iconst(t, 8));
        let site = call(&mut f);
        push(&mut f, 1, site);
        f.blocks[1].term = Term::Ret0;
        // x is live at b0's end (read on the path b1 is not on), dead throughout b1
        let tail = f.block() as usize;
        f.blocks[0].term = Term::Branch(other, 1, tail as u32);
        f.blocks[tail].term = Term::Ret1(x);
        name(&mut f, 0, x);
        let al = alloc(&f, vec![Loc::Stack(40), Loc::Reg(19), writer, Loc::None]);
        let want = if lost { vec![] } else { vec![(0, Home::Fp(-1040))] };
        assert_eq!(located(&f, &al)[0], want, "writer {writer:?}");
    }
}
