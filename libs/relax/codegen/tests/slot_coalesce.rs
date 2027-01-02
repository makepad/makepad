//! coalesce_slot_copies: slots joined along whole copies when byte liveness shows they never hold
//! different live bytes -- around loops too -- and kept apart when a write of one meets live bytes
//! of the other. Results compiled before and after the pass must equal the Rust reference.
#![cfg(any(all(target_arch = "x86_64", unix), all(target_arch = "aarch64", unix)))]
use relax_backend::{exec::Code, rir::*};
use relax_codegen::opt;

const U64: IntTy = IntTy { bits: 64, signed: false };
fn push(f: &mut Func, b: u32, i: Inst) {
    f.blocks.at_mut(b as usize).push(i, 1);
}

#[cfg(target_arch = "x86_64")]
fn run(f: &Func, n: u64) -> u64 {
    try_run(f, n).unwrap()
}

#[cfg(target_arch = "x86_64")]
fn try_run(f: &Func, n: u64) -> Result<u64, String> {
    let env = relax_backend::x64::Env::standalone(true);
    let c = relax_backend::x64::compile(&relax_session::Options::default(), f, &env)?;
    let code = Code::new(&c.code[..c.text_len as usize]).unwrap();
    let g: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
    Ok(g(n))
}

#[cfg(target_arch = "aarch64")]
fn run(f: &Func, n: u64) -> u64 {
    try_run(f, n).unwrap()
}

#[cfg(target_arch = "aarch64")]
fn try_run(f: &Func, n: u64) -> Result<u64, String> {
    let env = relax_backend::arm64::Env::standalone(true);
    let c = relax_backend::arm64::compile(&relax_session::Options::default(), f, &env)?;
    let code = Code::new(&c.code[..c.text_len as usize]).unwrap();
    let g: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
    Ok(g(n))
}

fn copies(f: &Func) -> usize {
    f.blocks.iter().flat_map(|b| b.insts.iter()).filter(|i| matches!(i, Inst::Copy(..))).count()
}

/// f(n): acc = 0; i = 0; while i < n { if i % 3 != 0 { B = (i, 3i); C = B } else { C.0 = 7 }
/// D = C; acc = acc * 31 + (D.0 ^ D.1); [clobber] ; i += 1 } -- C's second field on the `else` path
/// is the previous iteration's (initially zero). `clobber`: after `C = B`, B.0 = 99 while C is still
/// read (B and C interfere: they must stay apart).
fn build(clobber: bool) -> Func {
    let mut f = Func::new("slot_coalesce".into(), 0);
    let n = f.vreg(Cls::I);
    f.params.push(n.into());
    f.push_ret(Cls::I);
    let (sb, sc_, sd) = (f.slot(16, 8), f.slot(16, 8), f.slot(16, 8));
    for _ in 0..7 {
        f.block();
    }
    let v = |f: &mut Func| f.vreg(Cls::I);
    let (pb, pc, pd, acc, i, z, c) = (v(&mut f), v(&mut f), v(&mut f), v(&mut f), v(&mut f), v(&mut f), v(&mut f));
    // b0: slots, zero C, acc = i = 0
    push(&mut f, 0, Inst::SlotAddr(pb, sb));
    push(&mut f, 0, Inst::SlotAddr(pc, sc_));
    push(&mut f, 0, Inst::SlotAddr(pd, sd));
    push(&mut f, 0, Inst::Iconst(z, 0));
    push(&mut f, 0, Inst::Store(Mem::Int(8, false), pc, 0, z));
    push(&mut f, 0, Inst::Store(Mem::Int(8, false), pc, 8, z));
    if clobber {
        // B is read in every iteration: zero it as Rust's reference does
        push(&mut f, 0, Inst::Store(Mem::Int(8, false), pb, 0, z));
        push(&mut f, 0, Inst::Store(Mem::Int(8, false), pb, 8, z));
    }
    push(&mut f, 0, Inst::Iconst(acc, 0));
    push(&mut f, 0, Inst::Iconst(i, 0));
    f.blocks[0].term = Term::Jump(1);
    // b1: header
    push(&mut f, 1, Inst::ICmp(Cond::Lt, false, c, i, n));
    f.blocks[1].term = Term::Branch(c, 2, 6);
    // b2: i % 3 != 0 ?
    let (r, t) = (v(&mut f), v(&mut f));
    let three = v(&mut f);
    push(&mut f, 2, Inst::Iconst(three, 3));
    push(&mut f, 2, Inst::IBin(IOp::Rem, U64, r, i, three));
    push(&mut f, 2, Inst::ICmpI(Cond::Ne, false, t, r, 0));
    f.blocks[2].term = Term::Branch(t, 3, 4);
    // b3: B = (i, 3i); C = B
    let i3 = v(&mut f);
    push(&mut f, 3, Inst::Store(Mem::Int(8, false), pb, 0, i));
    push(&mut f, 3, Inst::IBinI(IOp::Mul, U64, i3, i, 3));
    push(&mut f, 3, Inst::Store(Mem::Int(8, false), pb, 8, i3));
    push(&mut f, 3, Inst::Copy(pc, pb, 16));
    if clobber {
        let k = v(&mut f);
        push(&mut f, 3, Inst::Iconst(k, 99));
        push(&mut f, 3, Inst::Store(Mem::Int(8, false), pb, 0, k));
    }
    f.blocks[3].term = Term::Jump(5);
    // b4: C.0 = 7
    let seven = v(&mut f);
    push(&mut f, 4, Inst::Iconst(seven, 7));
    push(&mut f, 4, Inst::Store(Mem::Int(8, false), pc, 0, seven));
    f.blocks[4].term = Term::Jump(5);
    // b5: D = C; acc = acc * 31 + (D.0 ^ D.1) [+ B.0 when clobber]; i += 1
    let (a0, a1, x, m) = (v(&mut f), v(&mut f), v(&mut f), v(&mut f));
    push(&mut f, 5, Inst::Copy(pd, pc, 16));
    push(&mut f, 5, Inst::Load(Mem::Int(8, false), a0, pd, 0));
    push(&mut f, 5, Inst::Load(Mem::Int(8, false), a1, pd, 8));
    push(&mut f, 5, Inst::IBin(IOp::Xor, U64, x, a0, a1));
    push(&mut f, 5, Inst::IBinI(IOp::Mul, U64, m, acc, 31));
    push(&mut f, 5, Inst::IBin(IOp::Add, U64, acc, m, x));
    if clobber {
        let b0 = v(&mut f);
        push(&mut f, 5, Inst::Load(Mem::Int(8, false), b0, pb, 0));
        push(&mut f, 5, Inst::IBin(IOp::Add, U64, acc, acc, b0));
    }
    push(&mut f, 5, Inst::IBinI(IOp::Add, U64, i, i, 1));
    f.blocks[5].term = Term::Jump(1);
    f.blocks[6].term = Term::Ret1(acc);
    f.verify().unwrap();
    f
}

fn reference(n: u64, clobber: bool) -> u64 {
    let (mut b, mut c) = ([0u64; 2], [0u64; 2]);
    let mut acc = 0u64;
    for i in 0..n {
        if i % 3 != 0 {
            b = [i, i.wrapping_mul(3)];
            c = b;
            if clobber {
                b[0] = 99;
            }
        } else {
            c[0] = 7;
        }
        let d = c;
        acc = acc.wrapping_mul(31).wrapping_add(d[0] ^ d[1]);
        if clobber {
            acc = acc.wrapping_add(b[0]);
        }
    }
    acc
}

#[test]
fn loop_copy_chain_joins_into_one_slot() {
    let f0 = build(false);
    let mut f = f0.clone();
    assert_eq!(copies(&f), 2);
    assert!(opt::coalesce_slot_copies(&mut f, true));
    f.verify().unwrap();
    // both join: B's fields are written only where C's bytes are dead (C = B follows), and D is
    // written only by its copy
    assert_eq!(copies(&f), 0, "{}", f.dump());
    for n in [0u64, 1, 2, 3, 10, 1000] {
        assert_eq!(run(&f0, n), reference(n, false), "before, n {}", n);
        assert_eq!(run(&f, n), reference(n, false), "after, n {}", n);
    }
}

#[test]
fn interfering_slots_stay_apart() {
    let f0 = build(true);
    let mut f = f0.clone();
    opt::coalesce_slot_copies(&mut f, true);
    f.verify().unwrap();
    for n in [0u64, 1, 2, 3, 10, 1000] {
        assert_eq!(run(&f, n), reference(n, true), "after, n {}", n);
    }
    // B and C stay apart; D = C still joins
    assert_eq!(copies(&f), 1, "{}", f.dump());
}

/// The prefix case: B (16 bytes) is copied into the start of the 24-byte C, whose last field (a
/// tag) is written past B's end while B is still read; D (16 bytes) takes C's first 16 bytes.
/// f(n): acc = 0; for i < n { if i % 3 != 0 { B = (i, 3i); C[..16] = B; C.tag = i; acc += B.0
/// [clobber: B.0 = 99 after the copy, read with C still live] } else { C.0 = 7 }
/// D = C[..16]; acc = acc * 31 + (D.0 ^ D.1) + C.tag [+ B.0 when clobber] }
fn build_prefix(clobber: bool) -> Func {
    let mut f = Func::new("slot_coalesce_prefix".into(), 0);
    let n = f.vreg(Cls::I);
    f.params.push(n.into());
    f.push_ret(Cls::I);
    let (sb, sc_, sd) = (f.slot(16, 8), f.slot(24, 8), f.slot(16, 8));
    for _ in 0..7 {
        f.block();
    }
    let v = |f: &mut Func| f.vreg(Cls::I);
    let (pb, pc, pd, acc, i, z, c) = (v(&mut f), v(&mut f), v(&mut f), v(&mut f), v(&mut f), v(&mut f), v(&mut f));
    push(&mut f, 0, Inst::SlotAddr(pb, sb));
    push(&mut f, 0, Inst::SlotAddr(pc, sc_));
    push(&mut f, 0, Inst::SlotAddr(pd, sd));
    push(&mut f, 0, Inst::Iconst(z, 0));
    for o in [0, 8, 16] {
        push(&mut f, 0, Inst::Store(Mem::Int(8, false), pc, o, z));
    }
    if clobber {
        // B is read in every iteration: zero it as Rust's reference does
        push(&mut f, 0, Inst::Store(Mem::Int(8, false), pb, 0, z));
        push(&mut f, 0, Inst::Store(Mem::Int(8, false), pb, 8, z));
    }
    push(&mut f, 0, Inst::Iconst(acc, 0));
    push(&mut f, 0, Inst::Iconst(i, 0));
    f.blocks[0].term = Term::Jump(1);
    push(&mut f, 1, Inst::ICmp(Cond::Lt, false, c, i, n));
    f.blocks[1].term = Term::Branch(c, 2, 6);
    let (r, t, three) = (v(&mut f), v(&mut f), v(&mut f));
    push(&mut f, 2, Inst::Iconst(three, 3));
    push(&mut f, 2, Inst::IBin(IOp::Rem, U64, r, i, three));
    push(&mut f, 2, Inst::ICmpI(Cond::Ne, false, t, r, 0));
    f.blocks[2].term = Term::Branch(t, 3, 4);
    let (i3, b0) = (v(&mut f), v(&mut f));
    push(&mut f, 3, Inst::Store(Mem::Int(8, false), pb, 0, i));
    push(&mut f, 3, Inst::IBinI(IOp::Mul, U64, i3, i, 3));
    push(&mut f, 3, Inst::Store(Mem::Int(8, false), pb, 8, i3));
    push(&mut f, 3, Inst::Copy(pc, pb, 16));
    push(&mut f, 3, Inst::Store(Mem::Int(8, false), pc, 16, i));
    push(&mut f, 3, Inst::Load(Mem::Int(8, false), b0, pb, 0));
    push(&mut f, 3, Inst::IBin(IOp::Add, U64, acc, acc, b0));
    if clobber {
        let k = v(&mut f);
        push(&mut f, 3, Inst::Iconst(k, 99));
        push(&mut f, 3, Inst::Store(Mem::Int(8, false), pb, 0, k));
    }
    f.blocks[3].term = Term::Jump(5);
    let seven = v(&mut f);
    push(&mut f, 4, Inst::Iconst(seven, 7));
    push(&mut f, 4, Inst::Store(Mem::Int(8, false), pc, 0, seven));
    f.blocks[4].term = Term::Jump(5);
    let (a0, a1, x, m, tag) = (v(&mut f), v(&mut f), v(&mut f), v(&mut f), v(&mut f));
    push(&mut f, 5, Inst::Copy(pd, pc, 16));
    push(&mut f, 5, Inst::Load(Mem::Int(8, false), a0, pd, 0));
    push(&mut f, 5, Inst::Load(Mem::Int(8, false), a1, pd, 8));
    push(&mut f, 5, Inst::Load(Mem::Int(8, false), tag, pc, 16));
    push(&mut f, 5, Inst::IBin(IOp::Xor, U64, x, a0, a1));
    push(&mut f, 5, Inst::IBinI(IOp::Mul, U64, m, acc, 31));
    push(&mut f, 5, Inst::IBin(IOp::Add, U64, acc, m, x));
    push(&mut f, 5, Inst::IBin(IOp::Add, U64, acc, acc, tag));
    if clobber {
        let b1 = v(&mut f);
        push(&mut f, 5, Inst::Load(Mem::Int(8, false), b1, pb, 0));
        push(&mut f, 5, Inst::IBin(IOp::Add, U64, acc, acc, b1));
    }
    push(&mut f, 5, Inst::IBinI(IOp::Add, U64, i, i, 1));
    f.blocks[5].term = Term::Jump(1);
    f.blocks[6].term = Term::Ret1(acc);
    f.verify().unwrap();
    f
}

fn reference_prefix(n: u64, clobber: bool) -> u64 {
    let (mut b, mut c) = ([0u64; 2], [0u64; 3]);
    let mut acc = 0u64;
    for i in 0..n {
        if i % 3 != 0 {
            b = [i, i.wrapping_mul(3)];
            c[0] = b[0];
            c[1] = b[1];
            c[2] = i;
            acc = acc.wrapping_add(b[0]);
            if clobber {
                b[0] = 99;
            }
        } else {
            c[0] = 7;
        }
        let d = [c[0], c[1]];
        acc = acc.wrapping_mul(31).wrapping_add(d[0] ^ d[1]).wrapping_add(c[2]);
        if clobber {
            acc = acc.wrapping_add(b[0]);
        }
    }
    acc
}

#[test]
fn prefix_copies_join_into_the_larger_slot() {
    let f0 = build_prefix(false);
    let mut f = f0.clone();
    assert_eq!(copies(&f), 2);
    assert!(opt::coalesce_slot_copies(&mut f, true));
    f.verify().unwrap();
    // B becomes C's start (C's tag write lies past B's end), D too
    assert_eq!(copies(&f), 0, "{}", f.dump());
    for n in [0u64, 1, 2, 3, 10, 1000] {
        assert_eq!(run(&f0, n), reference_prefix(n, false), "before, n {}", n);
        assert_eq!(run(&f, n), reference_prefix(n, false), "after, n {}", n);
    }
    // off: equal sizes only, nothing joins here
    let mut g = f0.clone();
    assert!(!opt::coalesce_slot_copies(&mut g, false));
}

#[test]
fn interfering_prefix_slots_stay_apart() {
    let f0 = build_prefix(true);
    let mut f = f0.clone();
    opt::coalesce_slot_copies(&mut f, true);
    f.verify().unwrap();
    for n in [0u64, 1, 2, 3, 10, 1000] {
        assert_eq!(run(&f, n), reference_prefix(n, true), "after, n {}", n);
    }
    // B is written after the copy while C holds its bytes: apart; D = C[..16] still joins
    assert_eq!(copies(&f), 1, "{}", f.dump());
}

/// B = (n, 1); g(&B); C = B; [g(&B)]; return C.0 + C.1 -- `g` keeps no copy of its argument
/// (f.nocapture) or may (no fact). `again`: B is handed to g once more while C is live (g may
/// write B: they interfere).
fn nocapture_build(fact: bool, again: bool) -> Func {
    let mut f = Func::new("slot_coalesce_nocapture".into(), 0);
    let n = f.vreg(Cls::I);
    f.params.push(n.into());
    f.push_ret(Cls::I);
    let (sb, sc_) = (f.slot(16, 8), f.slot(16, 8));
    f.block();
    let v = |f: &mut Func| f.vreg(Cls::I);
    let (pb, pc, one, a, b, s) = (v(&mut f), v(&mut f), v(&mut f), v(&mut f), v(&mut f), v(&mut f));
    let g = Callee::Fn(5);
    push(&mut f, 0, Inst::SlotAddr(pb, sb));
    push(&mut f, 0, Inst::SlotAddr(pc, sc_));
    push(&mut f, 0, Inst::Iconst(one, 1));
    push(&mut f, 0, Inst::Store(Mem::Int(8, false), pb, 0, n));
    push(&mut f, 0, Inst::Store(Mem::Int(8, false), pb, 8, one));
    let call = f.ops.call(g.clone(), [pb], []);
    push(&mut f, 0, call);
    push(&mut f, 0, Inst::Copy(pc, pb, 16));
    if again {
        let call1 = f.ops.call(g.clone(), [pb], []);
        push(&mut f, 0, call1);
    }
    push(&mut f, 0, Inst::Load(Mem::Int(8, false), a, pc, 0));
    push(&mut f, 0, Inst::Load(Mem::Int(8, false), b, pc, 8));
    push(&mut f, 0, Inst::IBin(IOp::Add, U64, s, a, b));
    f.blocks[0].term = Term::Ret1(s);
    if fact {
        f.aux_mut().nocapture.push((g, 0, false, None));
    }
    f
}

#[test]
fn slots_passed_to_nocapture_calls_join() {
    let mut f = nocapture_build(true, false);
    assert!(opt::coalesce_slot_copies(&mut f, true));
    assert_eq!(copies(&f), 0, "the copy of a slot only handed to a nocapture call goes");
}

#[test]
fn slots_passed_to_capturing_calls_stay_apart() {
    let mut f = nocapture_build(false, false);
    assert!(!opt::coalesce_slot_copies(&mut f, true));
    assert_eq!(copies(&f), 1);
}

#[test]
fn nocapture_call_writing_a_slot_while_its_partner_lives_keeps_them_apart() {
    let mut f = nocapture_build(true, true);
    assert!(!opt::coalesce_slot_copies(&mut f, true));
    assert_eq!(copies(&f), 1);
}

/// B = (n, 1); g(&B.0); C = B; g(&B.1); return C.0 + C.1 (`tail`: C.0 only) -- `g` keeps no copy
/// of its argument and touches `ext` of it. Writing [0, 8), the second call writes only B.1,
/// whose bytes in C are dead after it when only C.0 is read: B and C join. Only reading, it writes
/// nothing: they join with C.1 read too (Arc::drop_slow reads the `&mut Arc` of reconcile's entry
/// tuple). Not knowing its access, the call may write B.0 while C.0 is live: apart.
fn nocapture_ext_build(ext: Extent, tail: bool) -> Func {
    let mut f = Func::new("slot_coalesce_nocapture_ext".into(), 0);
    let n = f.vreg(Cls::I);
    f.params.push(n.into());
    f.push_ret(Cls::I);
    let (sb, sc_) = (f.slot(16, 8), f.slot(16, 8));
    f.block();
    let v = |f: &mut Func| f.vreg(Cls::I);
    let (pb, pb8, pc, one, a, b, s) = (v(&mut f), v(&mut f), v(&mut f), v(&mut f), v(&mut f), v(&mut f), v(&mut f));
    let g = Callee::Fn(5);
    push(&mut f, 0, Inst::SlotAddr(pb, sb));
    push(&mut f, 0, Inst::IBinI(IOp::Add, U64, pb8, pb, 8));
    push(&mut f, 0, Inst::SlotAddr(pc, sc_));
    push(&mut f, 0, Inst::Iconst(one, 1));
    push(&mut f, 0, Inst::Store(Mem::Int(8, false), pb, 0, n));
    push(&mut f, 0, Inst::Store(Mem::Int(8, false), pb, 8, one));
    let call = f.ops.call(g.clone(), [pb], []);
    push(&mut f, 0, call);
    push(&mut f, 0, Inst::Copy(pc, pb, 16));
    let call1 = f.ops.call(g.clone(), [pb8], []);
    push(&mut f, 0, call1);
    push(&mut f, 0, Inst::Load(Mem::Int(8, false), a, pc, 0));
    if tail {
        f.blocks[0].term = Term::Ret1(a);
    } else {
        push(&mut f, 0, Inst::Load(Mem::Int(8, false), b, pc, 8));
        push(&mut f, 0, Inst::IBin(IOp::Add, U64, s, a, b));
        f.blocks[0].term = Term::Ret1(s);
    }
    f.aux_mut().nocapture.push((g, 0, false, ext));
    f
}

const RW8: Access = Access { read: (0, 8), write: (0, 8) };
const R8: Access = Access { read: (0, 8), write: (0, 0) };

#[test]
fn nocapture_call_writing_only_dead_bytes_joins() {
    let mut f = nocapture_ext_build(Some(RW8), true);
    assert!(opt::coalesce_slot_copies(&mut f, true), "{}", f.dump());
    assert_eq!(copies(&f), 0);
}

#[test]
fn nocapture_call_writing_live_bytes_keeps_them_apart() {
    let mut f = nocapture_ext_build(Some(RW8), false);
    assert!(!opt::coalesce_slot_copies(&mut f, true));
    assert_eq!(copies(&f), 1);
}

#[test]
fn nocapture_call_only_reading_joins() {
    let mut f = nocapture_ext_build(Some(R8), false);
    assert!(opt::coalesce_slot_copies(&mut f, true), "{}", f.dump());
    assert_eq!(copies(&f), 0);
}

#[test]
fn nocapture_call_of_unknown_access_keeps_them_apart() {
    let mut f = nocapture_ext_build(None, true);
    assert!(!opt::coalesce_slot_copies(&mut f, true));
    assert_eq!(copies(&f), 1);
}

/// param_escape's extent: loads, stores and copies at known offsets from the parameter and the
/// extents of the calls it is passed to, shifted by where it is passed; an access at an offset
/// not known (an add of a variable) makes it unknown.
fn extent_callee(variable: bool) -> Func {
    let mut f = Func::new("extent_callee".into(), 0);
    let (p, x) = (f.vreg(Cls::I), f.vreg(Cls::I));
    f.params.push(p.into());
    f.params.push(x.into());
    f.block();
    let v = |f: &mut Func| f.vreg(Cls::I);
    let (a, q, r, w) = (v(&mut f), v(&mut f), v(&mut f), v(&mut f));
    push(&mut f, 0, Inst::Load(Mem::Int(8, false), a, p, 0));
    push(&mut f, 0, Inst::IBinI(IOp::Add, U64, q, p, 8));
    push(&mut f, 0, Inst::Store(Mem::Int(4, false), q, 4, a));
    push(&mut f, 0, Inst::IBinI(IOp::Add, U64, r, p, 16));
    let call = f.ops.call(Callee::Fn(9), [r], []);
    push(&mut f, 0, call);
    if variable {
        push(&mut f, 0, Inst::IBin(IOp::Add, U64, w, p, x));
        push(&mut f, 0, Inst::Store(Mem::Int(1, false), w, 0, a));
    }
    f.blocks[0].term = Term::Ret0;
    f
}

#[test]
fn param_extent_from_accesses_and_calls() {
    let sub = |c: Callee, _k: usize| matches!(c, Callee::Fn(9)).then_some((false, Some(Access { read: (-2, 6), write: (0, 0) })));
    // reads: [0, 8) and the call's [14, 22); writes: [12, 16)
    assert_eq!(opt::param_escape(&extent_callee(false), 0, &sub), Some((false, Some(Access { read: (0, 22), write: (12, 16) }))));
    assert_eq!(opt::param_escape(&extent_callee(true), 0, &sub), Some((false, None)));
    let unknown = |c: Callee, _k: usize| matches!(c, Callee::Fn(9)).then_some((false, None));
    assert_eq!(opt::param_escape(&extent_callee(false), 0, &unknown), Some((false, None)));
    // the second parameter is not used here: nothing is touched through it
    assert_eq!(opt::param_escape(&extent_callee(false), 1, &sub), Some((false, Some(Access { read: (0, 0), write: (0, 0) }))));
}

/// f(n): A = (n, 2n); C = A (a move); flag = `moved`; C.0 = n + 5; then `if flag == 0 { A.0 }
/// else { C.0 + C.1 }` -- A's read sits behind the drop flag, as a moved-from value's drop in an
/// unwind cleanup does. `moved`: the flag is 1 at C's write, so A is dead there and A and C join;
/// else A's read runs and they stay apart.
fn build_flagged(moved: bool) -> Func {
    let mut f = Func::new("slot_coalesce_flag".into(), 0);
    let n = f.vreg(Cls::I);
    f.params.push(n.into());
    f.push_ret(Cls::I);
    let (sa, sc_) = (f.slot(16, 8), f.slot(16, 8));
    for _ in 0..4 {
        f.block();
    }
    let v = |f: &mut Func| f.vreg(Cls::I);
    let (pa, pc, flag, n2, n5, x, y, z, s) = (v(&mut f), v(&mut f), v(&mut f), v(&mut f), v(&mut f), v(&mut f), v(&mut f), v(&mut f), v(&mut f));
    push(&mut f, 0, Inst::SlotAddr(pa, sa));
    push(&mut f, 0, Inst::SlotAddr(pc, sc_));
    push(&mut f, 0, Inst::Iconst(flag, 0));
    push(&mut f, 0, Inst::Store(Mem::Int(8, false), pa, 0, n));
    push(&mut f, 0, Inst::IBinI(IOp::Mul, U64, n2, n, 2));
    push(&mut f, 0, Inst::Store(Mem::Int(8, false), pa, 8, n2));
    push(&mut f, 0, Inst::Copy(pc, pa, 16));
    push(&mut f, 0, Inst::Iconst(flag, if moved { 1 } else { 0 }));
    push(&mut f, 0, Inst::IBinI(IOp::Add, U64, n5, n, 5));
    push(&mut f, 0, Inst::Store(Mem::Int(8, false), pc, 0, n5));
    f.blocks[0].term = Term::Jump(1);
    f.blocks[1].term = Term::Branch(flag, 3, 2);
    push(&mut f, 2, Inst::Load(Mem::Int(8, false), x, pa, 0));
    f.blocks[2].term = Term::Ret1(x);
    push(&mut f, 3, Inst::Load(Mem::Int(8, false), y, pc, 0));
    push(&mut f, 3, Inst::Load(Mem::Int(8, false), z, pc, 8));
    push(&mut f, 3, Inst::IBin(IOp::Add, U64, s, y, z));
    f.blocks[3].term = Term::Ret1(s);
    f
}

#[test]
fn a_read_behind_a_set_drop_flag_does_not_keep_the_moved_from_slot_live() {
    let f = build_flagged(true);
    f.verify().unwrap();
    let want = run(&f, 10);
    assert_eq!(want, 15 + 20);
    let mut g = f.clone();
    assert!(opt::coalesce_slot_copies(&mut g, true));
    g.verify().unwrap();
    assert_eq!(copies(&g), 0);
    assert_eq!(run(&g, 10), want);
}

#[test]
fn a_read_behind_a_clear_drop_flag_keeps_the_slots_apart() {
    let f = build_flagged(false);
    f.verify().unwrap();
    let want = run(&f, 10);
    assert_eq!(want, 10);
    let mut g = f.clone();
    opt::coalesce_slot_copies(&mut g, true);
    assert_eq!(copies(&g), 1);
    assert_eq!(run(&g, 10), want);
}

/// f(n): acc = 0; for i in 0..n { if i odd { H = Some(i) (tag 1, payload at 8) } else { H.tag = `none` }
/// T = H; if T.tag != 2 { T.payload += 100; acc += T.payload } } -- an Option built in place and
/// matched through a copy. `none` = 2: the None path's tag is known at the match, so the payload
/// bytes the copy takes on that path are never read and H and T join (the payload write meets no
/// live byte of H). `none` = 3: the "None" path reaches the payload too (it reads the previous
/// iteration's payload of H), so they stay apart. `retest`: the match tests `T.tag == 2` and its
/// None arm goes on to a second test `T.tag != 2` before the payload read (a `match` and the drop
/// of the scrutinee after it): one condition, both edges the other way round.
fn build_tagged(none: i64, retest: bool) -> Func {
    let mut f = Func::new("slot_coalesce_tag".into(), 0);
    let n = f.vreg(Cls::I);
    f.params.push(n.into());
    f.push_ret(Cls::I);
    let (sh, st) = (f.slot(16, 8), f.slot(16, 8));
    for _ in 0..10 {
        f.block();
    }
    let v = |f: &mut Func| f.vreg(Cls::I);
    let (x2, c3) = (v(&mut f), v(&mut f));
    let (ph, pt, acc, i, c, r, one, k_none, x, c2, p, p2, i2, z) =
        (v(&mut f), v(&mut f), v(&mut f), v(&mut f), v(&mut f), v(&mut f), v(&mut f), v(&mut f), v(&mut f), v(&mut f), v(&mut f), v(&mut f), v(&mut f), v(&mut f));
    push(&mut f, 0, Inst::SlotAddr(ph, sh));
    push(&mut f, 0, Inst::SlotAddr(pt, st));
    push(&mut f, 0, Inst::Iconst(acc, 0));
    push(&mut f, 0, Inst::Iconst(i, 0));
    push(&mut f, 0, Inst::Iconst(one, 1));
    push(&mut f, 0, Inst::Iconst(k_none, none));
    // H starts as None with a zero payload (the payload of a never-Some H is read when none = 3)
    push(&mut f, 0, Inst::Iconst(z, 0));
    push(&mut f, 0, Inst::Store(Mem::Int(8, false), ph, 8, z));
    f.blocks[0].term = Term::Jump(1);
    push(&mut f, 1, Inst::ICmp(Cond::Lt, false, c, i, n));
    f.blocks[1].term = Term::Branch(c, 2, 8);
    push(&mut f, 2, Inst::IBinI(IOp::And, U64, r, i, 1));
    f.blocks[2].term = Term::Branch(r, 3, 4);
    // Some(i)
    push(&mut f, 3, Inst::Store(Mem::Int(4, false), ph, 0, one));
    push(&mut f, 3, Inst::Store(Mem::Int(8, false), ph, 8, i));
    f.blocks[3].term = Term::Jump(5);
    // "None": the tag only
    push(&mut f, 4, Inst::Store(Mem::Int(4, false), ph, 0, k_none));
    f.blocks[4].term = Term::Jump(5);
    // T = H; match T.tag
    push(&mut f, 5, Inst::Copy(pt, ph, 16));
    push(&mut f, 5, Inst::Load(Mem::Int(4, false), x, pt, 0));
    if retest {
        push(&mut f, 5, Inst::ICmpI(Cond::Eq, false, c3, x, 2));
        f.blocks[5].term = Term::Branch(c3, 9, 6);
        push(&mut f, 9, Inst::Load(Mem::Int(4, false), x2, pt, 0));
        push(&mut f, 9, Inst::ICmpI(Cond::Ne, false, c2, x2, 2));
        f.blocks[9].term = Term::Branch(c2, 6, 7);
    } else {
        push(&mut f, 5, Inst::ICmpI(Cond::Ne, false, c2, x, 2));
        f.blocks[5].term = Term::Branch(c2, 6, 7);
        f.blocks[9].term = Term::Jump(7);
    }
    push(&mut f, 6, Inst::Load(Mem::Int(8, false), p, pt, 8));
    push(&mut f, 6, Inst::IBinI(IOp::Add, U64, p2, p, 100));
    push(&mut f, 6, Inst::Store(Mem::Int(8, false), pt, 8, p2));
    push(&mut f, 6, Inst::IBin(IOp::Add, U64, acc, acc, p2));
    f.blocks[6].term = Term::Jump(7);
    push(&mut f, 7, Inst::IBinI(IOp::Add, U64, i2, i, 1));
    push(&mut f, 7, Inst::Mov(i, i2));
    f.blocks[7].term = Term::Jump(1);
    f.blocks[8].term = Term::Ret1(acc);
    f
}

#[test]
fn a_known_tag_on_the_none_path_lets_the_option_and_its_match_copy_join() {
    for retest in [false, true] {
        let f = build_tagged(2, retest);
        f.verify().unwrap();
        let want = run(&f, 10);
        assert_eq!(want, (1 + 3 + 5 + 7 + 9) + 5 * 100);
        let mut g = f.clone();
        assert!(opt::coalesce_slot_copies(&mut g, true), "retest {}", retest);
        g.verify().unwrap();
        assert_eq!(copies(&g), 0);
        assert_eq!(run(&g, 10), want);
    }
}

#[test]
fn a_tag_that_reaches_the_payload_keeps_the_option_and_its_copy_apart() {
    for retest in [false, true] {
        let f = build_tagged(3, retest);
        f.verify().unwrap();
        let want = run(&f, 10);
        let mut g = f.clone();
        opt::coalesce_slot_copies(&mut g, true);
        assert_eq!(copies(&g), 1, "retest {}", retest);
        assert_eq!(run(&g, 10), want);
    }
}

/// DFREE (an app: glibc "double free or corruption (out)"): HashMap::entry inlined. The key K (40
/// bytes: String, bool, live-edit ext word) moves into the Entry result R (64 bytes) at offset 0 on
/// the Vacant path and at offset 8 on the Occupied path (behind the -1 niche word). Joining K into R
/// along the Vacant copy made the Occupied move a copy of one slot onto itself shifted by a word,
/// copied forward in 16-byte pieces: the moved key's words came out [w0, w1, w1, w3, w3].
/// f(n): K = [n, 3n, n + 5, n ^ 0xff, 7n]; odd n: R = Occupied(K) (R.0 = -1, K at R+8); even n:
/// R = Vacant(K, 11, 12) (K at R+0); returns a hash of what R holds.
fn build_entry_move() -> Func {
    let mut f = Func::new("entry_move".into(), 0);
    let n = f.vreg(Cls::I);
    f.params.push(n.into());
    f.push_ret(Cls::I);
    let (sk, sr) = (f.slot(40, 8), f.slot(64, 8));
    for _ in 0..6 {
        f.block();
    }
    let v = |f: &mut Func| f.vreg(Cls::I);
    let (pk, pr) = (v(&mut f), v(&mut f));
    push(&mut f, 0, Inst::SlotAddr(pk, sk));
    push(&mut f, 0, Inst::SlotAddr(pr, sr));
    let (w1, w2, w3, w4) = (v(&mut f), v(&mut f), v(&mut f), v(&mut f));
    push(&mut f, 0, Inst::Store(Mem::Int(8, false), pk, 0, n));
    push(&mut f, 0, Inst::IBinI(IOp::Mul, U64, w1, n, 3));
    push(&mut f, 0, Inst::Store(Mem::Int(8, false), pk, 8, w1));
    push(&mut f, 0, Inst::IBinI(IOp::Add, U64, w2, n, 5));
    push(&mut f, 0, Inst::Store(Mem::Int(8, false), pk, 16, w2));
    push(&mut f, 0, Inst::IBinI(IOp::Xor, U64, w3, n, 0xff));
    push(&mut f, 0, Inst::Store(Mem::Int(8, false), pk, 24, w3));
    push(&mut f, 0, Inst::IBinI(IOp::Mul, U64, w4, n, 7));
    push(&mut f, 0, Inst::Store(Mem::Int(8, false), pk, 32, w4));
    let (odd, t) = (v(&mut f), v(&mut f));
    push(&mut f, 0, Inst::IBinI(IOp::And, U64, odd, n, 1));
    push(&mut f, 0, Inst::ICmpI(Cond::Ne, false, t, odd, 0));
    f.blocks[0].term = Term::Branch(t, 1, 2);
    // b1: Occupied: the key at R+8, the niche word -1 at R+0
    let (p8, m1) = (v(&mut f), v(&mut f));
    push(&mut f, 1, Inst::IBinI(IOp::Add, U64, p8, pr, 8));
    push(&mut f, 1, Inst::Copy(p8, pk, 40));
    push(&mut f, 1, Inst::Iconst(m1, -1));
    push(&mut f, 1, Inst::Store(Mem::Int(8, false), pr, 0, m1));
    f.blocks[1].term = Term::Jump(3);
    // b2: Vacant: the key at R+0, then two more fields
    let (a, b) = (v(&mut f), v(&mut f));
    push(&mut f, 2, Inst::Copy(pr, pk, 40));
    push(&mut f, 2, Inst::Iconst(a, 11));
    push(&mut f, 2, Inst::Store(Mem::Int(8, false), pr, 40, a));
    push(&mut f, 2, Inst::Iconst(b, 12));
    push(&mut f, 2, Inst::Store(Mem::Int(8, false), pr, 48, b));
    f.blocks[2].term = Term::Jump(3);
    // b3: occupied (R.0 == -1)? hash R+8..R+48 : hash R+0..R+56
    let (tag, occ) = (v(&mut f), v(&mut f));
    push(&mut f, 3, Inst::Load(Mem::Int(8, false), tag, pr, 0));
    push(&mut f, 3, Inst::ICmpI(Cond::Eq, false, occ, tag, -1));
    f.blocks[3].term = Term::Branch(occ, 4, 5);
    for (blk, from, words) in [(4u32, 8i32, 5), (5, 0, 7)] {
        let acc = v(&mut f);
        push(&mut f, blk, Inst::Iconst(acc, 0));
        for k in 0..words {
            let (x, m) = (v(&mut f), v(&mut f));
            push(&mut f, blk, Inst::Load(Mem::Int(8, false), x, pr, from + 8 * k));
            push(&mut f, blk, Inst::IBinI(IOp::Mul, U64, m, acc, 1_000_003));
            push(&mut f, blk, Inst::IBin(IOp::Add, U64, acc, m, x));
        }
        f.blocks[blk as usize].term = Term::Ret1(acc);
    }
    f.verify().unwrap();
    f
}

fn entry_move_reference(n: u64) -> u64 {
    let k = [n, n.wrapping_mul(3), n.wrapping_add(5), n ^ 0xff, n.wrapping_mul(7)];
    let ws: Vec<u64> = if n & 1 != 0 { k.to_vec() } else { k.iter().copied().chain([11, 12]).collect() };
    ws.iter().fold(0u64, |acc, &x| acc.wrapping_mul(1_000_003).wrapping_add(x))
}

#[test]
fn a_move_to_another_offset_keeps_the_slots_apart() {
    let f0 = build_entry_move();
    for n in [6u64, 7, 1000, 1001] {
        assert_eq!(run(&f0, n), entry_move_reference(n), "before the pass, n = {n}");
    }
    let mut f = f0.clone();
    opt::coalesce_slot_copies(&mut f, true);
    assert!(f.overlapping_copy().is_none(), "the pass left a copy between overlapping bytes of one slot:\n{}", f.dump());
    f.verify().unwrap();
    for n in [6u64, 7, 1000, 1001] {
        assert_eq!(run(&f, n), entry_move_reference(n), "after the pass, n = {n}\n{}", f.dump());
    }
}

/// `Copy` is a memcpy: the RIR verifier refuses one between overlapping bytes of one slot (the
/// joined form of the DFREE miscompile: one 64-byte slot, the 40 bytes at 0 copied to 8).
#[test]
fn the_verifier_names_an_overlapping_copy() {
    let mut f = Func::new("overlap_copy".into(), 0);
    let s = f.slot(64, 8);
    f.block();
    let (p, q) = (f.vreg(Cls::I), f.vreg(Cls::I));
    push(&mut f, 0, Inst::SlotAddr(p, s));
    push(&mut f, 0, Inst::IBinI(IOp::Add, U64, q, p, 8));
    push(&mut f, 0, Inst::Copy(q, p, 40));
    f.blocks[0].term = Term::Ret0;
    assert!(f.overlapping_copy().is_some(), "the verifier names the overlapping copy");
    let e = f.verify().expect_err("an overlapping Copy is no valid RIR");
    assert!(e.contains("copy between overlapping bytes of one slot"), "{e}");
}

const MOVE_WORDS: usize = 13;

/// f(x): the slot's 13 words x + 0x0102030405060708 * (k + 1) (every byte its own), then
/// `ptr::copy(at + from, at + to, len)` as Rust lowers it (a memmove call, `memmove`), then a hash
/// of the words.
fn build_copy_within(memmove: Sym, len: u32, from: i64, to: i64) -> Func {
    let mut f = Func::new("copy_within".into(), 0);
    let x = f.vreg(Cls::I);
    f.params.push(x.into());
    f.push_ret(Cls::I);
    let s = f.slot(8 * MOVE_WORDS as u32, 8);
    f.block();
    let v = |f: &mut Func| f.vreg(Cls::I);
    let (p, src, dst, n) = (v(&mut f), v(&mut f), v(&mut f), v(&mut f));
    push(&mut f, 0, Inst::SlotAddr(p, s));
    for k in 0..MOVE_WORDS {
        let w = v(&mut f);
        push(&mut f, 0, Inst::IBinI(IOp::Add, U64, w, x, 0x0102030405060708i64.wrapping_mul(k as i64 + 1)));
        push(&mut f, 0, Inst::Store(Mem::Int(8, false), p, 8 * k as i32, w));
    }
    push(&mut f, 0, Inst::IBinI(IOp::Add, U64, src, p, from));
    push(&mut f, 0, Inst::IBinI(IOp::Add, U64, dst, p, to));
    push(&mut f, 0, Inst::Iconst(n, len as i64));
    let call = f.ops.call(Callee::Host(memmove), [dst, src, n], []);
    push(&mut f, 0, call);
    let acc = v(&mut f);
    push(&mut f, 0, Inst::Iconst(acc, 0));
    for k in 0..MOVE_WORDS {
        let (w, m) = (v(&mut f), v(&mut f));
        push(&mut f, 0, Inst::Load(Mem::Int(8, false), w, p, 8 * k as i32));
        push(&mut f, 0, Inst::IBinI(IOp::Mul, U64, m, acc, 1_000_003));
        push(&mut f, 0, Inst::IBin(IOp::Add, U64, acc, m, w));
    }
    f.blocks[0].term = Term::Ret1(acc);
    f
}

fn copy_within_reference(x: u64, len: u32, from: i64, to: i64) -> u64 {
    let mut b: Vec<u8> = (0..MOVE_WORDS as u64).flat_map(|k| x.wrapping_add(0x0102030405060708u64.wrapping_mul(k + 1)).to_le_bytes()).collect();
    b.copy_within(from as usize..from as usize + len as usize, to as usize);
    b.chunks_exact(8).fold(0u64, |a, w| a.wrapping_mul(1_000_003).wrapping_add(u64::from_le_bytes(w.try_into().unwrap())))
}

/// What Rust emits for a copy inside one slot (`ptr::copy`, `slice::copy_within`): a memmove,
/// which simplify folds into loads, then stores (never a `Copy`). Every size the fold takes
/// (passes::INLINE_COPY_MAX) at byte, word, 16- and 24-byte distances, each way, from an aligned
/// and an odd start, through simplify, coalesce_slot_copies and the backend's rewrites (legalize,
/// pair256, switch, hoist, sink) with the verifier on: the bytes move as memmove moves them.
#[test]
fn a_copy_within_one_slot_is_a_memmove_at_every_size_and_offset() {
    relax_backend::rir::force_verify_passes();
    opt::set_mem_fns(Sym::new(u32::MAX - 2), Sym::new(u32::MAX - 1));
    let (_, memmove) = relax_backend::passes::mem_fns().expect("the memcpy / memmove pair");
    let o = relax_session::Options::default();
    let calls = |f: &Func| f.blocks.iter().flat_map(|b| b.insts.iter()).filter(|i| matches!(i, any_call!())).count();
    for len in 1..=relax_backend::passes::INLINE_COPY_MAX as u32 {
        for delta in [1i64, 8, 16, 24] {
            for base in [0i64, 3] {
                for up in [true, false] {
                    let (from, to) = if up { (base, base + delta) } else { (base + delta, base) };
                    let what = format!("len {len}, from {from} to {to}");
                    let mut f = build_copy_within(memmove, len, from, to);
                    f.verify().unwrap_or_else(|e| panic!("{what}: the memmove form is valid RIR: {e}"));
                    relax_backend::passes::simplify(&o, &mut f, None, true, true);
                    assert_eq!(calls(&f), 0, "{what}: simplify folds the memmove inline:\n{}", f.dump());
                    assert_eq!(copies(&f), 0, "{what}: a memmove never becomes a Copy (a memcpy):\n{}", f.dump());
                    opt::coalesce_slot_copies(&mut f, true);
                    f.verify().unwrap_or_else(|e| panic!("{what}: {e}\n{}", f.dump()));
                    let x = 0x55 + len as u64;
                    let got = try_run(&f, x).unwrap_or_else(|e| panic!("{what}: {e}"));
                    assert_eq!(got, copy_within_reference(x, len, from, to), "{what}\n{}", f.dump());
                }
            }
        }
    }
}

/// coalesce_slot_copies joins two 24-byte slots along the whole copy C = B; a second copy between
/// them, C[8..24) = B[0..16), would be a copy between overlapping bytes of the joined slot. The
/// pass keeps such slots apart (or the joined copy would need the backends' memmove emit): after it
/// no copy meets bytes of its own slot, the verifier is on, and the words are the reference's.
#[test]
fn a_second_copy_at_another_offset_keeps_joined_slots_apart() {
    relax_backend::rir::force_verify_passes();
    // without the second copy the pass joins them: the whole copy goes
    let mut alone = join_offset(false);
    assert!(opt::coalesce_slot_copies(&mut alone, true), "the slots join along their whole copy:\n{}", alone.dump());
    assert_eq!(copies(&alone), 0, "the joining copy goes:\n{}", alone.dump());
    let mut f = join_offset(true);
    let reference = |x: u64| {
        let b: Vec<u64> = (0..3u64).map(|k| x.wrapping_add(0x0102030405060708u64.wrapping_mul(k + 1))).collect();
        [b[0], b[0], b[1]].iter().fold(0u64, |a, &w| a.wrapping_mul(1_000_003).wrapping_add(w))
    };
    for x in [0u64, 9, 1 << 40] {
        assert_eq!(run(&f, x), reference(x), "before the pass, x = {x}");
    }
    opt::coalesce_slot_copies(&mut f, true);
    assert!(f.overlapping_copy().is_none(), "the pass joined the slots under a copy between their overlapping bytes:\n{}", f.dump());
    f.verify().unwrap_or_else(|e| panic!("{e}\n{}", f.dump()));
    for x in [0u64, 9, 1 << 40] {
        assert_eq!(try_run(&f, x).unwrap_or_else(|e| panic!("{e}\n{}", f.dump())), reference(x), "after the pass, x = {x}\n{}", f.dump());
    }
}

/// f(x): B = three words of x; C = B (whole); with `second`, C[8..24) = B[0..16); a hash of C.
fn join_offset(second: bool) -> Func {
    let mut f = Func::new("join_offset".into(), 0);
    let x = f.vreg(Cls::I);
    f.params.push(x.into());
    f.push_ret(Cls::I);
    let (sb, sc) = (f.slot(24, 8), f.slot(24, 8));
    f.block();
    let v = |f: &mut Func| f.vreg(Cls::I);
    let (pb, pc, pc8) = (v(&mut f), v(&mut f), v(&mut f));
    push(&mut f, 0, Inst::SlotAddr(pb, sb));
    push(&mut f, 0, Inst::SlotAddr(pc, sc));
    for k in 0..3 {
        let w = v(&mut f);
        push(&mut f, 0, Inst::IBinI(IOp::Add, U64, w, x, 0x0102030405060708i64.wrapping_mul(k + 1)));
        push(&mut f, 0, Inst::Store(Mem::Int(8, false), pb, 8 * k as i32, w));
    }
    push(&mut f, 0, Inst::Copy(pc, pb, 24));
    if second {
        push(&mut f, 0, Inst::IBinI(IOp::Add, U64, pc8, pc, 8));
        push(&mut f, 0, Inst::Copy(pc8, pb, 16));
    }
    let acc = v(&mut f);
    push(&mut f, 0, Inst::Iconst(acc, 0));
    for k in 0..3 {
        let (w, m) = (v(&mut f), v(&mut f));
        push(&mut f, 0, Inst::Load(Mem::Int(8, false), w, pc, 8 * k));
        push(&mut f, 0, Inst::IBinI(IOp::Mul, U64, m, acc, 1_000_003));
        push(&mut f, 0, Inst::IBin(IOp::Add, U64, acc, m, w));
    }
    f.blocks[0].term = Term::Ret1(acc);
    f.verify().unwrap();
    f
}

/// A value moved into a by-value argument copy (`Slot::arg`) for one call: `E = (n, 1); A = E;
/// call g(&A)`, E read again after the call only when `reread` (then E and A must stay apart:
/// the callee owns A and may write it). GAPB: `out.push(entry)` into an outlined push.
fn arg_copy_build(reread: bool) -> Func {
    let mut f = Func::new("slot_coalesce_arg_copy".into(), 0);
    let n = f.vreg(Cls::I);
    f.params.push(n.into());
    f.push_ret(Cls::I);
    let (se, sa) = (f.slot(16, 8), f.slot(16, 8));
    f.slots[sa as usize].set_arg(true);
    f.block();
    let v = |f: &mut Func| f.vreg(Cls::I);
    let (pe, pa, one, a, b, s) = (v(&mut f), v(&mut f), v(&mut f), v(&mut f), v(&mut f), v(&mut f));
    push(&mut f, 0, Inst::SlotAddr(pe, se));
    push(&mut f, 0, Inst::SlotAddr(pa, sa));
    push(&mut f, 0, Inst::Iconst(one, 1));
    push(&mut f, 0, Inst::Store(Mem::Int(8, false), pe, 0, n));
    push(&mut f, 0, Inst::Store(Mem::Int(8, false), pe, 8, one));
    push(&mut f, 0, Inst::Copy(pa, pe, 16));
    let call = f.ops.call(Callee::Fn(5), [pa], []);
    push(&mut f, 0, call);
    if reread {
        push(&mut f, 0, Inst::Load(Mem::Int(8, false), a, pe, 0));
        push(&mut f, 0, Inst::Load(Mem::Int(8, false), b, pe, 8));
        push(&mut f, 0, Inst::IBin(IOp::Add, U64, s, a, b));
    } else {
        push(&mut f, 0, Inst::Mov(s, n));
    }
    f.blocks[0].term = Term::Ret1(s);
    f
}

#[test]
fn a_value_moved_into_an_argument_copy_joins_it() {
    let mut f = arg_copy_build(false);
    assert!(opt::coalesce_slot_copies(&mut f, true));
    assert_eq!(copies(&f), 0, "the moved value is built in the argument copy");
}

#[test]
fn a_value_read_after_the_call_owning_its_copy_stays_apart() {
    let mut f = arg_copy_build(true);
    assert!(!opt::coalesce_slot_copies(&mut f, true));
    assert_eq!(copies(&f), 1, "the callee may write its copy: the value read after it is another one");
}

/// B = rd(); A = B; g(A) -- `rd` returns in memory (B: its result buffer, `Slot::ret`) and A is
/// `g`'s by-value argument copy (the `?` operator's `Try::branch(rd(..))`). `prefix`: C = h()
/// first (a 16-byte result buffer), then the 8-byte B moves into C's start and C is read whole.
fn ret_build(prefix: bool) -> Func {
    let mut f = Func::new("slot_coalesce_ret".into(), 0);
    let n = f.vreg(Cls::I);
    f.params.push(n.into());
    f.push_ret(Cls::I);
    f.block();
    let v = |f: &mut Func| f.vreg(Cls::I);
    let (pb, pd, a, b, s) = (v(&mut f), v(&mut f), v(&mut f), v(&mut f), v(&mut f));
    if prefix {
        let (sd, sb) = (f.slot(16, 8), f.slot(8, 8));
        f.slots[sd as usize].set_ret(true);
        f.slots[sb as usize].set_ret(true);
        push(&mut f, 0, Inst::SlotAddr(pd, sd));
        let call = f.ops.call_with(Callee::Fn(8), CALL_SRET, &[pd], &[]);
        push(&mut f, 0, call);
        push(&mut f, 0, Inst::SlotAddr(pb, sb));
        let call1 = f.ops.call_with(Callee::Fn(7), CALL_SRET, &[pb], &[]);
        push(&mut f, 0, call1);
        push(&mut f, 0, Inst::Copy(pd, pb, 8));
        push(&mut f, 0, Inst::Load(Mem::Int(8, false), a, pd, 0));
        push(&mut f, 0, Inst::Load(Mem::Int(8, false), b, pd, 8));
        push(&mut f, 0, Inst::IBin(IOp::Add, U64, s, a, b));
    } else {
        let (sb, sd) = (f.slot(16, 8), f.slot(16, 8));
        f.slots[sb as usize].set_ret(true);
        f.slots[sd as usize].set_arg(true);
        push(&mut f, 0, Inst::SlotAddr(pb, sb));
        let call2 = f.ops.call_with(Callee::Fn(7), CALL_SRET, &[pb], &[]);
        push(&mut f, 0, call2);
        push(&mut f, 0, Inst::SlotAddr(pd, sd));
        push(&mut f, 0, Inst::Copy(pd, pb, 16));
        let call3 = f.ops.call(Callee::Fn(5), [pd], []);
        push(&mut f, 0, call3);
        push(&mut f, 0, Inst::Mov(s, n));
    }
    f.blocks[0].term = Term::Ret1(s);
    f
}

/// The slot `rd` (Fn(7)) is handed as its result buffer.
fn rd_slot(f: &Func) -> u32 {
    let insts: Vec<&Inst> = f.blocks.iter().flat_map(|b| b.insts.iter()).collect();
    let arg = insts.iter().find_map(|i| match i { _ if let Some(CallRef { callee: Callee::Fn(7), args, .. }) = f.ops.as_call(i) => Some(args[0]), _ => None }).expect("the call");
    insts.iter().find_map(|i| match i { Inst::SlotAddr(d, s) if *d == arg => Some(*s), _ => None }).expect("its slot")
}

/// The joined slot is a call's whole result buffer (`Slot::ret`) only when every call handing it
/// as one writes all of it: sroa then spares a guarded copy's slow call the flush of that buffer
/// (find_span's ten `rd(..)?` results kept 80 cells live from the entry, zero-filled each call).
#[test]
fn a_result_buffer_joined_whole_stays_one_and_as_a_prefix_does_not() {
    let mut f = ret_build(false);
    assert!(opt::coalesce_slot_copies(&mut f, true));
    assert_eq!(copies(&f), 0, "the call's result is built in the argument copy:\n{}", f.dump());
    assert!(f.slots[rd_slot(&f) as usize].ret(), "moved on whole, the result buffer is still the call's whole result:\n{}", f.dump());
    let mut f = ret_build(true);
    assert!(opt::coalesce_slot_copies(&mut f, true));
    assert_eq!(copies(&f), 0, "the smaller result is built in the larger one's start:\n{}", f.dump());
    assert!(!f.slots[rd_slot(&f) as usize].ret(), "a call writing only the start of a slot does not write all of it:\n{}", f.dump());
}

fn slot_addr(f: &mut Func, size: u32, align: u32) -> (u32, VReg) {
    let sl = f.slot(size, align);
    let addr = f.vreg(Cls::I);
    push(f, 0, Inst::SlotAddr(addr, sl));
    (sl, addr)
}

fn offset_addr(f: &mut Func, base: VReg, off: i64) -> VReg {
    let addr = f.vreg(Cls::I);
    push(f, 0, Inst::IBinI(IOp::Add, U64, addr, base, off));
    addr
}

// Build every word, move the payload, flip its flags, and consume every word and the tag.
fn check_payload_loop(wrap: bool) {
    let mut f = Func::new("option_payload".into(), 0);
    for _ in 0..4 { f.block(); }
    let n = f.vreg(Cls::I);
    f.params.push(n.into());
    f.push_ret(Cls::I);
    let (large, outer) = slot_addr(&mut f, 152, 8);
    let (small, inner) = slot_addr(&mut f, 144, 8);
    let payload = offset_addr(&mut f, outer, 8);
    let (src, dst) = if wrap { (inner, payload) } else { (payload, inner) };
    let (i, acc, cond, word) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    for off in [100, i32::MAX] {
        f.aux_mut().dbg.push(DbgVar { ctx: 0, local: 0, loc: DbgLoc::Slot(small, off), k: vec![] });
    }
    let m = Mem::Int(8, false);
    let flags = Mem::Int(4, false);
    push(&mut f, 0, Inst::Iconst(i, 0));
    push(&mut f, 0, Inst::Iconst(acc, 0));
    f.blocks[0].term = Term::Jump(1);
    push(&mut f, 1, Inst::ICmp(Cond::Lt, false, cond, i, n));
    f.blocks[1].term = Term::Branch(cond, 2, 3);
    push(&mut f, 2, Inst::Store(m, outer, 0, i));
    for k in 0..18 {
        push(&mut f, 2, Inst::IBinI(IOp::Add, U64, word, i, k));
        push(&mut f, 2, Inst::Store(m, src, (8 * k) as i32, word));
    }
    // A write to the tag while all of the smaller source's bytes are live.
    push(&mut f, 2, Inst::Store(m, outer, 0, n));
    push(&mut f, 2, Inst::Copy(dst, src, 144));
    push(&mut f, 2, Inst::Load(flags, word, dst, 100));
    push(&mut f, 2, Inst::IBinI(IOp::Xor, U64, word, word, 1));
    push(&mut f, 2, Inst::Store(flags, dst, 100, word));
    push(&mut f, 2, Inst::Load(m, word, outer, 0));
    push(&mut f, 2, Inst::IBin(IOp::Add, U64, acc, acc, word));
    for k in 0..18 {
        push(&mut f, 2, Inst::Load(m, word, dst, k * 8));
        push(&mut f, 2, Inst::IBinI(IOp::Mul, U64, acc, acc, 31));
        push(&mut f, 2, Inst::IBin(IOp::Add, U64, acc, acc, word));
    }
    push(&mut f, 2, Inst::IBinI(IOp::Add, U64, i, i, 1));
    f.blocks[2].term = Term::Jump(1);
    f.blocks[3].term = Term::Ret1(acc);
    assert!(opt::coalesce_slot_copies(&mut f, true));
    assert_eq!(copies(&f), 0);
    assert!(matches!(f.aux().dbg[0].loc, DbgLoc::Slot(s, 108) if s == large));
    assert!(matches!(f.aux().dbg[1].loc, DbgLoc::Slot(u32::MAX, _)));
    assert!(f.blocks.iter().all(|b| b.pos().len() == b.insts.len()));
    f.verify().unwrap();
    for n in 0..=20 {
        let expected = (0..n).fold(0u64, |sum, i| (0..18).fold(sum.wrapping_add(n), |a, k| {
            let w = (i + k) ^ if k == 12 { 1 << 32 } else { 0 };
            a.wrapping_mul(31).wrapping_add(w)
        }));
        assert_eq!(run(&f, n), expected, "wrap={wrap}, n={n}");
    }
}

#[test]
fn option_payload_unwrap_and_mutate_coalesces_at_nonzero_offset() {
    check_payload_loop(false);
}

#[test]
fn option_payload_wrap_coalesces_smaller_into_larger_at_nonzero_offset() {
    check_payload_loop(true);
}

#[test]
fn nonzero_offset_chain_from_sret_eliminates_all_intermediate_copies() {
    let mut f = Func::new("payload_chain".into(), 0);
    for _ in 0..3 { f.block(); }
    let again = f.vreg(Cls::I);
    f.params.push(again.into());
    f.push_ret(Cls::I);
    let (s2, result) = slot_addr(&mut f, 152, 8);
    let payload = offset_addr(&mut f, result, 8);
    let (_, a) = slot_addr(&mut f, 144, 8);
    let (_, b) = slot_addr(&mut f, 144, 8);
    let (_, prefix) = slot_addr(&mut f, 104, 8);
    let (_, whole) = slot_addr(&mut f, 144, 8);
    f.slots[s2 as usize].set_ret(true);
    f.aux_mut().nocapture.push((Callee::Fn(7), 0, false, Some(Access { read: (0, 0), write: (0, 152) })));
    let (x, y) = (f.vreg(Cls::I), f.vreg(Cls::I));
    f.blocks[0].term = Term::Jump(1);
    for inst in [f.ops.call_with(Callee::Fn(7), CALL_SRET, &[result], &[]), Inst::Copy(a, payload, 144), Inst::Copy(b, a, 144),
        Inst::Copy(prefix, b, 104), Inst::Copy(whole, b, 144), Inst::Load(Mem::Int(8, false), x, prefix, 96),
        Inst::Load(Mem::Int(8, false), y, whole, 136), Inst::IBin(IOp::Add, U64, x, x, y)] {
        push(&mut f, 1, inst);
    }
    f.blocks[1].term = Term::Branch(again, 1, 2);
    f.blocks[2].term = Term::Ret1(x);
    assert!(opt::coalesce_slot_copies(&mut f, true));
    assert_eq!(copies(&f), 0, "{}", f.dump());
    assert!(f.slots[s2 as usize].ret());
    f.verify().unwrap();
}

#[test]
fn nonzero_offset_misaligned_smaller_slot_stays_apart() {
    let mut f = Func::new("payload_alignment".into(), 0);
    f.block();
    let (_, large) = slot_addr(&mut f, 32, 8);
    let (_, small) = slot_addr(&mut f, 16, 16);
    let payload = offset_addr(&mut f, large, 8);
    push(&mut f, 0, Inst::Copy(small, payload, 16));
    f.blocks[0].term = Term::Ret0;
    assert!(!opt::coalesce_slot_copies(&mut f, true));
    assert_eq!(copies(&f), 1);
}

#[test]
fn nonzero_offset_second_copy_at_different_offset_keeps_slots_apart() {
    let mut f = Func::new("payload_overlap".into(), 0);
    for _ in 0..3 { f.block(); }
    let cond = f.vreg(Cls::I);
    f.params.push(cond.into());
    let (_, large) = slot_addr(&mut f, 64, 8);
    let (_, small) = slot_addr(&mut f, 40, 8);
    let payload = offset_addr(&mut f, large, 8);
    f.blocks[0].term = Term::Branch(cond, 1, 2);
    push(&mut f, 1, Inst::Copy(small, payload, 40));
    push(&mut f, 2, Inst::Copy(large, small, 40));
    for b in 1..=2 { f.blocks[b].term = Term::Ret0; }
    assert!(!opt::coalesce_slot_copies(&mut f, true));
    assert_eq!(copies(&f), 2);
}

#[test]
fn smaller_sret_joined_into_larger_clears_ret_and_preserves_chained_joins() {
    for second_call in [true, false] {
        let mut f = Func::new("partial_sret".into(), 0);
        f.block();
        let v = f.vreg(Cls::I);
        f.params.push(v.into());
        f.push_ret(Cls::I);
        let (large, a) = slot_addr(&mut f, 16, 8);
        let (small, b) = slot_addr(&mut f, 8, 8);
        let (_, d) = slot_addr(&mut f, 16, 8);
        f.slots[small as usize].set_ret(true);
            let m = Mem::Int(8, false);
        push(&mut f, 0, Inst::Store(m, a, 8, v));
        let call = f.ops.call_with(Callee::Fn(7), CALL_SRET, &[b], &[]);
        push(&mut f, 0, call);
        push(&mut f, 0, Inst::Copy(a, b, 8));
        push(&mut f, 0, Inst::Copy(d, a, 16));
        if second_call { let call = f.ops.call_with(Callee::Fn(7), CALL_SRET, &[a], &[]); push(&mut f, 0, call); }
        push(&mut f, 0, Inst::Load(m, v, d, 8));
        f.blocks[0].term = Term::Ret1(v);
        assert!(opt::coalesce_slot_copies(&mut f, true));
        assert!(!f.slots[large as usize].ret());
        assert_eq!(copies(&f), usize::from(second_call), "second sret call={second_call}\n{}", f.dump());
        f.verify().unwrap();
    }
}
