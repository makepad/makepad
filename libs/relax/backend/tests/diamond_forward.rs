//! A join of a diamond or a triangle reads a private stack slot's values straight from the stores
//! both paths made (forward_diamond_slots), through a vreg that copies each path's value where
//! they differ -- past stores through other pointers, which cannot reach a slot whose address only
//! ever serves loads and stores. The load stays when the slot's address leaves (a call, memory, a
//! mix with another pointer), when a path writes bytes that overlap the load, writes through
//! another pointer into the slot or at a variable index, or stored another kind of value.
use relax_backend::{passes, rir::*};

const U64: IntTy = IntTy { bits: 64, signed: false };

#[derive(Clone, Copy, PartialEq, Debug)]
enum Case {
    /// the arm overwrites the second field
    Triangle,
    /// both arms write the second field
    Diamond,
    /// the slot's address is passed to a call in the head
    Escapes,
    /// the slot's address is stored through the pointer parameter
    Stored,
    /// the slot pointer's vreg is also assigned the pointer parameter on one path
    Mixed,
    /// the arm writes 8 bytes at +0, over both 4-byte fields
    Overlap,
    /// the arm writes the second field through another pointer into the slot
    OtherBase,
    /// the arm writes the slot at a variable index
    Indexed,
}

fn push(f: &mut Func, b: u32, i: Inst) {
    f.blocks.at_mut(b as usize).push(i, 0);
}

/// `fn(q: *mut u8, c, x, y, z, idx) -> u64` with a 16-byte slot `s`, `p = &s + (idx & 1) * 8`:
/// `p[0] = x; p[4] = y; *q = z; if c { p[4] = z; *q = x } [else { p[4] = x }]; p[0] | p[4] << 32`.
fn build(case: Case) -> Func {
    let mut f = Func::new("diamond".into(), 0);
    let params: Vec<VReg> = (0..6).map(|_| f.vreg(Cls::I)).collect();
    let [q, c, x, y, z, idx] = params[..] else { unreachable!() };
    f.set_params(params);
    f.set_rets([Cls::I]);
    let sl = f.slot(24, 8);
    for _ in 0..4 {
        f.block();
    }
    let (head, arm, other, join) = (0u32, 1, 2, 3);
    let [s, bit, scaled, p, p2, lo, hi, sh, r] = [(); 9].map(|_| f.vreg(Cls::I));
    let m = Mem::Int(4, false);
    push(&mut f, head, Inst::SlotAddr(s, sl));
    push(&mut f, head, Inst::IBinI(IOp::And, U64, bit, idx, 1));
    push(&mut f, head, Inst::IBinI(IOp::Shl, U64, scaled, bit, 3));
    push(&mut f, head, Inst::IBin(IOp::Add, U64, p, s, scaled));
    push(&mut f, head, Inst::IBinI(IOp::Add, U64, p2, p, 4));
    match case {
        Case::Escapes => {
            let call = f.ops.call(Callee::Fn(7), [p], []);
            push(&mut f, head, call);
        }
        Case::Stored => push(&mut f, head, Inst::Store(Mem::Int(8, false), q, 8, p)),
        _ => {}
    }
    push(&mut f, head, Inst::Store(m, p, 0, x));
    push(&mut f, head, Inst::Store(m, p, 4, y));
    push(&mut f, head, Inst::Store(m, q, 0, z));
    f.blocks[head as usize].term = Term::Branch(c, arm, if case == Case::Diamond { other } else { join });
    match case {
        Case::Overlap => push(&mut f, arm, Inst::Store(Mem::Int(8, false), p, 0, z)),
        Case::OtherBase => push(&mut f, arm, Inst::Store(m, p2, 0, z)),
        Case::Indexed => push(&mut f, arm, Inst::StoreX(m, s, bit, 2, 0, z)),
        Case::Mixed => push(&mut f, arm, Inst::Mov(p2, q)),
        _ => push(&mut f, arm, Inst::Store(m, p, 4, z)),
    }
    push(&mut f, arm, Inst::Store(m, q, 0, x));
    f.blocks[arm as usize].term = Term::Jump(join);
    push(&mut f, other, Inst::Store(m, p, 4, x));
    f.blocks[other as usize].term = Term::Jump(join);
    push(&mut f, join, Inst::Load(m, lo, p, 0));
    push(&mut f, join, Inst::Load(m, hi, p, 4));
    push(&mut f, join, Inst::IBinI(IOp::Shl, U64, sh, hi, 32));
    push(&mut f, join, Inst::IBin(IOp::Or, U64, r, lo, sh));
    f.blocks[join as usize].term = Term::Ret1(r);
    f.verify().unwrap();
    f
}

fn join_loads(f: &Func) -> usize {
    f.blocks.insts(3).iter().filter(|i| matches!(i, Inst::Load(..))).count()
}

#[cfg(any(all(target_arch = "x86_64", unix), all(target_arch = "aarch64", unix)))]
fn compile(f: &Func) -> relax_backend::exec::Code {
    #[cfg(target_arch = "x86_64")]
    let c = relax_backend::x64::compile(&relax_session::Options::default(), f, &relax_backend::x64::Env::standalone(true)).unwrap().code;
    #[cfg(target_arch = "aarch64")]
    let c = relax_backend::arm64::compile(&relax_session::Options::default(), f, &relax_backend::arm64::Env::standalone(true)).unwrap().code;
    relax_backend::exec::Code::new(&c).unwrap()
}

#[test]
fn both_fields_come_from_the_stores_and_compute_the_same() {
    for case in [Case::Triangle, Case::Diamond] {
        let mut f = build(case);
        assert!(passes::forward_diamond_slots(&mut f), "{case:?}");
        assert_eq!(join_loads(&f), 0, "{case:?}\n{}", f.dump());
        f.verify().unwrap();
        // through the whole simplifier too, as the JIT runs it
        let mut s = build(case);
        passes::simplify(&relax_session::Options::default(), &mut s, None, true, true);
        s.verify().unwrap();
        assert!(!s.blocks.iter().flat_map(|b| b.insts).any(|i| matches!(i, Inst::Load(..))), "{case:?}\n{}", s.dump());
        #[cfg(any(all(target_arch = "x86_64", unix), all(target_arch = "aarch64", unix)))]
        for f in [f, s] {
            let code = compile(&f);
            let run: extern "C" fn(*mut u64, u64, u64, u64, u64, u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
            for c in [0u64, 1] {
                for idx in [0u64, 1] {
                    let mut cell = [0u64; 2];
                    let (x, y, z) = (0x1_1111_1111u64, 0x2222_2222u64, 0x3333_3333u64);
                    let got = run(cell.as_mut_ptr(), c, x, y, z, idx);
                    let second = if c != 0 { z } else if case == Case::Diamond { x } else { y };
                    assert_eq!(got, x as u32 as u64 | (second as u32 as u64) << 32, "{case:?} c {c} idx {idx}");
                }
            }
        }
    }
}

#[test]
fn an_escaped_or_overlapped_field_is_loaded() {
    // (the load of the first field forwards where nothing can have touched its bytes)
    for (case, left) in [(Case::Escapes, 2), (Case::Stored, 2), (Case::Mixed, 2), (Case::Overlap, 2), (Case::OtherBase, 2), (Case::Indexed, 2)] {
        let mut f = build(case);
        passes::forward_diamond_slots(&mut f);
        assert_eq!(join_loads(&f), left, "{case:?}\n{}", f.dump());
    }
}

/// A join with more loads to look up than the search allows is not given up: its loads forward.
#[test]
fn a_join_of_many_loads_still_forwards() {
    let mut f = build(Case::Triangle);
    let q = f.params[0].vreg;
    let m = Mem::Int(4, false);
    for k in 0..200 {
        let d = f.vreg(Cls::I);
        f.blocks.at_mut(3).insert(0, Inst::Load(m, d, q, 1000 + 4 * k), 0);
        f.blocks.at_mut(0).insert(0, Inst::Store(m, q, 4 * k, q), 0);
    }
    f.verify().unwrap();
    assert!(passes::forward_diamond_slots(&mut f));
    assert_eq!(join_loads(&f), 200);
    f.verify().unwrap();
}

/// A load of another kind than the store (f32 bits read of a u32, or a wider read) stays; a narrow
/// signed load of a stored byte is the byte sign-extended, whatever else the register held; the
/// load's destination keeps its non-null mark and no other vreg gains one.
#[test]
fn kinds_extensions_and_marks() {
    for (store, load, forwards) in [(Mem::Int(4, false), Mem::F32, false), (Mem::Int(4, false), Mem::Int(8, false), false), (Mem::F32, Mem::Int(4, false), false), (Mem::Int(1, false), Mem::Int(1, true), true), (Mem::Int(8, false), Mem::Int(8, false), true)] {
        let mut f = Func::new("kinds".into(), 0);
        let (c, x) = (f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([c, x]);
        f.set_rets([Cls::I]);
        let sl = f.slot(8, 8);
        for _ in 0..3 {
            f.block();
        }
        let s = f.vreg(Cls::I);
        let sv = if store == Mem::F32 { f.vreg(Cls::F32) } else { x };
        let d = f.vreg(if load == Mem::F32 { Cls::F32 } else { Cls::I });
        let r = f.vreg(Cls::I);
        push(&mut f, 0, Inst::SlotAddr(s, sl));
        if store == Mem::F32 {
            push(&mut f, 0, Inst::Conv(Conv::BitsToF(false), sv, x));
        }
        push(&mut f, 0, Inst::Store(store, s, 0, sv));
        f.blocks[0].term = Term::Branch(c, 1, 2);
        f.blocks[1].term = Term::Jump(2);
        push(&mut f, 2, Inst::Load(load, d, s, 0));
        if load == Mem::F32 {
            push(&mut f, 2, Inst::Conv(Conv::FToBits(false), r, d));
        } else {
            push(&mut f, 2, Inst::Mov(r, d));
        }
        f.blocks[2].term = Term::Ret1(r);
        f.mark(d, NONNULL);
        f.verify().unwrap();
        assert_eq!(passes::forward_diamond_slots(&mut f), forwards, "{store:?} -> {load:?}\n{}", f.dump());
        assert_eq!(f.marked(NONNULL).collect::<Vec<_>>(), [d], "{store:?} -> {load:?}");
        f.verify().unwrap();
        #[cfg(any(all(target_arch = "x86_64", unix), all(target_arch = "aarch64", unix)))]
        if load == Mem::Int(1, true) {
            let code = compile(&f);
            let run: extern "C" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
            for c in [0u64, 1] {
                assert_eq!(run(c, 0x1ff), u64::MAX, "c {c}");
                assert_eq!(run(c, 0x37f), 0x7f, "c {c}");
            }
        }
    }
}
