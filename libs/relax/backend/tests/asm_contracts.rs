//! `asm!` blocks as the passes see them: a `pure, nomem` block is a value (CSE, GVN, DCE), the
//! black-box barrier stays where it is, and an audited leaf's operand-region contract lets LICM
//! hoist loads of memory the leaf does not write. `asm::policy::check_contract` holds a leaf's
//! bytes to the contract.
use relax_backend::asm::{policy, Arch, PReg};
use relax_backend::passes;
use relax_backend::rir::*;

const U64: IntTy = IntTy { bits: 64, signed: false };
const R0: PReg = PReg::int(0);
const R1: PReg = PReg::int(1);

fn push(f: &mut Func, b: u32, i: Inst) {
    f.blocks.at_mut(b as usize).push(i, 0);
}

fn asm(f: &mut Func, b: u32, block: &AsmBlock, args: Vec<VReg>, rets: Vec<VReg>) {
    let asm = f.ops.new_asm(block.clone());
    let call = f.ops.call(Callee::Asm(asm), args, rets);
    push(f, b, call);
}

/// A `pure, nomem` block: one input, one output, in the first register.
fn pure(code: &[u8]) -> AsmBlock {
    AsmBlock { code: code.to_vec(), ins: vec![R0], outs: vec![R0], regs: 1, writes: 1, opts: ASM_PURE | ASM_NOMEM | ASM_NOSTACK, ..AsmBlock::opaque(vec![]) }
}

/// The (block, code) of every asm call.
fn asm_calls(f: &Func) -> Vec<(usize, Vec<u8>)> {
    f.blocks.iter().enumerate().flat_map(|(bi, b)| b.insts.iter().filter_map(move |i| match i {
        _ if let Some(CallRef { callee: Callee::Asm(a), .. }) = f.ops.as_call(i) => Some((bi, f.ops.asm(a).code.clone())),
        _ => None,
    })).collect()
}

/// `fn(a, n) -> u64`: `y = pure(a); y2 = pure(a); pure(a) (unused); other(a);
/// i = 0; while i < n { black_box(a); black_box(a); i += 1 } z = pure(a); y + y2 + z + other`.
#[test]
fn pure_blocks_are_values_and_the_barrier_stays() {
    let mut f = Func::new("pure_asm".into(), 0);
    let (a, n) = (f.vreg(Cls::I), f.vreg(Cls::I));
    f.set_params([a, n]);
    f.set_rets([Cls::I]);
    f.used_features |= IrFeature::InlineAsm.bit();
    let b: Vec<u32> = (0..4).map(|_| f.block()).collect();
    let (y, y2, dead, other, z, i, c, one, s1, s2, s3) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I),
        f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    let (twice, thrice) = (pure(&[1]), pure(&[2]));
    asm(&mut f, b[0], &twice, vec![a], vec![y]);
    asm(&mut f, b[0], &twice, vec![a], vec![y2]);
    asm(&mut f, b[0], &twice, vec![a], vec![dead]);
    asm(&mut f, b[0], &thrice, vec![a], vec![other]);
    push(&mut f, b[0], Inst::Iconst(i, 0));
    f.blocks[b[0] as usize].term = Term::Jump(b[1]);
    push(&mut f, b[1], Inst::ICmp(Cond::Lt, false, c, i, n));
    f.blocks[b[1] as usize].term = Term::Branch(c, b[2], b[3]);
    let barrier = AsmBlock::opaque(vec![R0]);
    asm(&mut f, b[2], &barrier, vec![a], vec![]);
    asm(&mut f, b[2], &barrier, vec![a], vec![]);
    push(&mut f, b[2], Inst::Iconst(one, 1));
    push(&mut f, b[2], Inst::IBin(IOp::Add, U64, i, i, one));
    f.blocks[b[2] as usize].term = Term::Jump(b[1]);
    asm(&mut f, b[3], &twice, vec![a], vec![z]);
    push(&mut f, b[3], Inst::IBin(IOp::Add, U64, s1, y, y2));
    push(&mut f, b[3], Inst::IBin(IOp::Add, U64, s2, s1, z));
    push(&mut f, b[3], Inst::IBin(IOp::Add, U64, s3, s2, other));
    f.blocks[b[3] as usize].term = Term::Ret1(s3);
    f.verify().unwrap();
    let options = relax_session::Options::default();
    passes::local_cse(&options, &mut f);
    passes::gvn_pure(&mut f);
    passes::licm(&options, &mut f);
    passes::dce(&mut f);
    f.verify().unwrap();
    let calls = asm_calls(&f);
    let at = |code: &[u8]| calls.iter().filter(|(_, c)| c == code).map(|(bi, _)| *bi).collect::<Vec<_>>();
    assert_eq!(at(&[1]), [0], "one `twice`: the repeat and the dominated one are copies, the unused one is gone: {calls:?}");
    assert_eq!(at(&[2]), [0], "another block's code is another value");
    assert_eq!(at(&[]), [2, 2], "the barrier is never merged, removed or hoisted");
}

/// `fn(p: &S (16 bytes), q: &mut u64, n) -> u64`:
/// `acc = 0; i = 0; while i < n { x = p.f8; w = *q; leaf(p, q); [unknown();] acc += x + w; i += 1 } acc`.
/// The unknown callee may write through any pointer kept before it. Returns the function, `x`
/// and `w`.
fn leaf_loop(leaf: &AsmBlock, unknown: bool) -> (Func, VReg, VReg) {
    let mut f = Func::new("asm_leaf_loop".into(), 0);
    let (p, q, n) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    f.set_params([p, q, n]);
    f.set_rets([Cls::I]);
    for v in [p, q] { f.mark(v, NOALIAS); }
    f.set_deref(p, 16); f.set_deref(q, 8);
    f.used_features |= IrFeature::InlineAsm.bit();
    let b: Vec<u32> = (0..4).map(|_| f.block()).collect();
    let (i, acc, c, x, w, t, one) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    push(&mut f, b[0], Inst::Iconst(i, 0));
    push(&mut f, b[0], Inst::Iconst(acc, 0));
    f.blocks[b[0] as usize].term = Term::Jump(b[1]);
    push(&mut f, b[1], Inst::ICmp(Cond::Lt, false, c, i, n));
    f.blocks[b[1] as usize].term = Term::Branch(c, b[2], b[3]);
    push(&mut f, b[2], Inst::Load(Mem::Int(8, false), x, p, 8));
    push(&mut f, b[2], Inst::Load(Mem::Int(8, false), w, q, 0));
    asm(&mut f, b[2], leaf, vec![p, q], vec![]);
    if unknown {
        let call = f.ops.call(Callee::Fn(0), [], []);
        push(&mut f, b[2], call);
    }
    push(&mut f, b[2], Inst::IBin(IOp::Add, U64, t, x, w));
    push(&mut f, b[2], Inst::IBin(IOp::Add, U64, acc, acc, t));
    push(&mut f, b[2], Inst::Iconst(one, 1));
    push(&mut f, b[2], Inst::IBin(IOp::Add, U64, i, i, one));
    f.blocks[b[2] as usize].term = Term::Jump(b[1]);
    f.blocks[b[3] as usize].term = Term::Ret1(acc);
    f.verify().unwrap();
    (f, x, w)
}

/// The block of the load that defines `d`.
fn load_block(f: &Func, d: VReg) -> usize {
    f.blocks.iter().position(|b| b.insts.iter().any(|i| matches!(i, Inst::Load(_, e, ..) if *e == d))).expect("load vanished")
}

#[test]
fn an_audited_leaf_keeps_loads_of_what_it_does_not_write_hoistable() {
    let contract = AsmMemContract { present: true, reads_mask: 0b01, writes_mask: 0b10, nocapture_mask: 0b11, bounded: true };
    let leaf = AsmBlock { code: vec![0x90], ins: vec![R0, R1], regs: 0b11, mem: contract, ..AsmBlock::opaque(vec![]) };
    let options = relax_session::Options::default();
    let hoisted = |leaf: &AsmBlock, unknown: bool| {
        let (mut f, x, w) = leaf_loop(leaf, unknown);
        passes::licm(&options, &mut f);
        f.verify().unwrap();
        (load_block(&f, x), load_block(&f, w))
    };
    for unknown in [false, true] {
        assert_eq!(hoisted(&leaf, unknown), (0, 2), "`p.f8` leaves the loop, `*q` (written) stays");
    }
    // no contract, or a contract that writes `p` too: nothing leaves
    for mem in [AsmMemContract::default(), AsmMemContract { writes_mask: 0b11, ..contract }] {
        assert_eq!(hoisted(&AsmBlock { mem, ..leaf.clone() }, false), (2, 2), "{mem:?}");
    }
    // a leaf that may keep `p` matters only to a write through a pointer it may have kept
    let keeps_p = AsmBlock { mem: AsmMemContract { nocapture_mask: 0b10, ..contract }, ..leaf.clone() };
    assert_eq!(hoisted(&keeps_p, false), (0, 2));
    assert_eq!(hoisted(&keeps_p, true), (2, 2));
    assert_eq!(hoisted(&AsmBlock::opaque(vec![R0, R1]), false), (2, 2), "the barrier");
}

#[test]
fn a_contract_without_writes_refuses_a_store() {
    #[cfg(not(target_arch = "aarch64"))]
    let store = [0x48, 0x89, 0x07]; // mov qword ptr [rdi], rax
    #[cfg(target_arch = "aarch64")]
    let store = 0xf900_0020u32.to_le_bytes(); // str x0, [x1]
    let reads = AsmMemContract { present: true, reads_mask: 0b10, bounded: true, ..Default::default() };
    let e = policy::check_contract(Arch::host(), &store, &[], &reads).unwrap_err();
    assert!(e.contains("writes memory"), "{e}");
    let facts = policy::check_contract(Arch::host(), &store, &[], &AsmMemContract { writes_mask: 0b10, ..reads }).unwrap();
    assert!(facts.writes && !facts.loops);
}
