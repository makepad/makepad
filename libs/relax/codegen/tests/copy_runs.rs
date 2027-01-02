//! merge_copy_runs: a struct copied field by field (loads from one base, each value stored at the
//! same distance from another) becomes one Copy; an intervening write that may touch either range,
//! a read of the destination in between, or a call keeps the fields. Results compiled before and
//! after the pass must agree.
#![cfg(any(all(target_arch = "x86_64", unix), all(target_arch = "aarch64", unix)))]
use relax_backend::{exec::Code, rir::*};
use relax_codegen::opt;

const U64: IntTy = IntTy { bits: 64, signed: false };
fn push(f: &mut Func, b: u32, i: Inst) {
    f.blocks.at_mut(b as usize).push(i, 1);
}

#[cfg(target_arch = "x86_64")]
fn run(f: &Func, p: u64) -> u64 {
    let env = relax_backend::x64::Env::standalone(true);
    let c = relax_backend::x64::compile(&relax_session::Options::default(), f, &env).unwrap();
    let code = Code::new(&c.code[..c.text_len as usize]).unwrap();
    let g: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
    g(p)
}

#[cfg(target_arch = "aarch64")]
fn run(f: &Func, p: u64) -> u64 {
    let env = relax_backend::arm64::Env::standalone(true);
    let c = relax_backend::arm64::compile(&relax_session::Options::default(), f, &env).unwrap();
    let code = Code::new(&c.code[..c.text_len as usize]).unwrap();
    let g: extern "C" fn(u64) -> u64 = unsafe { std::mem::transmute(code.ptr()) };
    g(p)
}

/// f(p): S = { p[0..8], p[8..12] as f32, p[12..16] as i32, p[16..24] } field by field (a derived
/// Clone of Copy fields), `between`: an instruction after the first field's store; returns a
/// checksum of S's four words read back.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Between { Nothing, StoreSrc, LoadDst, Call }
fn build(between: Between) -> Func {
    let mut f = Func::new("copy_runs".into(), 0);
    let p = f.vreg(Cls::I);
    f.params.push(p.into());
    f.push_ret(Cls::I);
    let s = f.slot(24, 8);
    f.block();
    let v = |f: &mut Func, c: Cls| f.vreg(c);
    let ps = v(&mut f, Cls::I);
    let (a, b, c, d) = (v(&mut f, Cls::I), v(&mut f, Cls::F32), v(&mut f, Cls::I), v(&mut f, Cls::I));
    push(&mut f, 0, Inst::SlotAddr(ps, s));
    push(&mut f, 0, Inst::Load(Mem::Int(8, false), a, p, 0));
    push(&mut f, 0, Inst::Load(Mem::F32, b, p, 8));
    push(&mut f, 0, Inst::Store(Mem::Int(8, false), ps, 0, a));
    match between {
        Between::Nothing => {}
        Between::StoreSrc => { let k = v(&mut f, Cls::I); push(&mut f, 0, Inst::Iconst(k, 5)); push(&mut f, 0, Inst::Store(Mem::Int(4, false), p, 12, k)); }
        Between::LoadDst => { let k = v(&mut f, Cls::I); push(&mut f, 0, Inst::Load(Mem::Int(8, false), k, ps, 0)); push(&mut f, 0, Inst::Store(Mem::Int(8, false), p, 32, k)); }
        Between::Call => {
            let call = f.ops.call(Callee::Fn(9), [], []);
            push(&mut f, 0, call)
        }
    }
    push(&mut f, 0, Inst::Store(Mem::F32, ps, 8, b));
    push(&mut f, 0, Inst::Load(Mem::Int(4, true), c, p, 12));
    push(&mut f, 0, Inst::Store(Mem::Int(4, true), ps, 12, c));
    push(&mut f, 0, Inst::Load(Mem::Int(8, false), d, p, 16));
    push(&mut f, 0, Inst::Store(Mem::Int(8, false), ps, 16, d));
    let (w0, w1, w2, x, y) = (v(&mut f, Cls::I), v(&mut f, Cls::I), v(&mut f, Cls::I), v(&mut f, Cls::I), v(&mut f, Cls::I));
    push(&mut f, 0, Inst::Load(Mem::Int(8, false), w0, ps, 0));
    push(&mut f, 0, Inst::Load(Mem::Int(8, false), w1, ps, 8));
    push(&mut f, 0, Inst::Load(Mem::Int(8, false), w2, ps, 16));
    push(&mut f, 0, Inst::IBinI(IOp::Mul, U64, x, w0, 3));
    push(&mut f, 0, Inst::IBin(IOp::Add, U64, x, x, w1));
    push(&mut f, 0, Inst::IBinI(IOp::Mul, U64, y, x, 5));
    push(&mut f, 0, Inst::IBin(IOp::Add, U64, y, y, w2));
    f.blocks[0].term = Term::Ret1(y);
    f
}

fn copies(f: &Func) -> usize {
    f.blocks.iter().flat_map(|b| b.insts.iter()).filter(|i| matches!(i, Inst::Copy(..))).count()
}

#[test]
fn fields_copied_one_by_one_become_one_copy() {
    let f = build(Between::Nothing);
    let mut g = f.clone();
    assert!(opt::merge_copy_runs(&mut g));
    assert_eq!(copies(&g), 1, "{}", g.dump());
    g.verify().unwrap();
    let mut mem = [0x1122_3344_5566_7788u64, 0x4048_f5c3_0000_0007, 0x0102_0304_0506_0708, 0, 0];
    let p = mem.as_mut_ptr() as u64;
    assert_eq!(run(&f, p), run(&g, p));
}

#[test]
fn a_write_of_the_source_or_a_read_of_the_destination_in_between_keeps_the_fields() {
    for b in [Between::StoreSrc, Between::LoadDst, Between::Call] {
        let mut g = build(b);
        // the fields after the intervening instruction may still form a run of their own (< 16 bytes here)
        opt::merge_copy_runs(&mut g);
        assert_eq!(copies(&g), 0, "{:?}:\n{}", b, g.dump());
    }
}

#[test]
fn vector_snapshots_read_every_byte_before_writing() {
    let options = relax_session::Options::default();
    for (bytes, width) in [(16, 1), (32, 2), (48, 4), (64, 8)] {
        let mut f = Func::new("snapshot".into(), 0);
        let (p, idx, base, dst) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.set_params([p, idx, dst]);
        f.block();
        push(&mut f, 0, Inst::IBin(IOp::Add, U64, base, p, idx));
        let mut words = Vec::new();
        let m = Mem::Int(width, false);
        for off in (0..bytes).step_by(width as usize) {
            let v = f.vreg(Cls::I);
            words.push((off, v));
            push(&mut f, 0, if off == 0 { Inst::LoadX(m, v, p, idx, 0, off) } else { Inst::Load(m, v, base, off) });
        }
        for (off, v) in words {
            push(&mut f, 0, Inst::Store(m, dst, off, v));
        }
        let mut barrier = f.clone();
        let middle = 1 + (bytes / i32::from(width)) as usize;
        barrier.blocks.at_mut(0).insert(middle, Inst::Fence(AtomOrd::SeqCst, true), 1);
        assert!(!opt::fold_offset_bases(&options, &mut barrier));
        assert!(opt::fold_offset_bases(&options, &mut f));
        let chunks = bytes as usize / 16;
        let accesses = &f.blocks.insts(0)[1..];
        assert_eq!(accesses.len(), 2 * chunks);
        for k in 0..chunks {
            let Inst::VLoad(v, b, o) = accesses[k] else {
                panic!("load {k}");
            };
            assert_eq!((b, o), (base, 16 * k as i32));
            assert!(matches!(accesses[chunks+k],Inst::VStore(d,off,r) if (d,off,r) == (dst,o,v)));
        }
        assert_eq!(f.blocks.pos(0).len(), f.blocks.insts(0).len());
    }
}

/// What stands in for one field of the 104-byte clone below.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Mixed { Whole, Escaped, Partial, Narrow }

/// f(p): `src` (104 bytes) is filled from p, then cloned into `dst` as a derived `Clone` does
/// it: `id: u64`, `kind: u32`, `flags: u32` by load and store, `pos: [f64; 4]`,
/// `extent: [f32; 8]` and `tag: [u8; 24]` as block copies, the destination's address taken
/// only after the first field is read; returns a checksum of `dst` read back.
/// `Escaped`: dst's address is also stored through p. `Partial`: `extent` is copied by half
/// and `tag` not at all (64 of the 104 bytes). `Narrow`: one source address is a 32-bit add.
fn build_mixed(kind: Mixed) -> Func {
    let mut f = Func::new("mixed_copy".into(), 0);
    let p = f.vreg(Cls::I);
    f.params.push(p.into());
    f.push_ret(Cls::I);
    let (src, dst) = (f.slot(104, 8), f.slot(104, 8));
    f.block();
    let [sa, da, a, b, c] = std::array::from_fn(|_| f.vreg(Cls::I));
    let (w8, w4) = (Mem::Int(8, false), Mem::Int(4, false));
    push(&mut f, 0, Inst::SlotAddr(sa, src));
    push(&mut f, 0, Inst::Copy(sa, p, 104));
    push(&mut f, 0, Inst::Load(w8, a, sa, 0));
    push(&mut f, 0, Inst::SlotAddr(da, dst));
    push(&mut f, 0, Inst::Store(w8, da, 0, a));
    push(&mut f, 0, Inst::Load(w4, b, sa, 8));
    push(&mut f, 0, Inst::Store(w4, da, 8, b));
    push(&mut f, 0, Inst::Load(w4, c, sa, 12));
    push(&mut f, 0, Inst::Store(w4, da, 12, c));
    let fields: &[(i64, u32)] = if kind == Mixed::Partial { &[(16, 32), (48, 16)] } else { &[(16, 32), (48, 32), (80, 24)] };
    for &(off, len) in fields {
        let (s, d) = (f.vreg(Cls::I), f.vreg(Cls::I));
        let ty = if kind == Mixed::Narrow && off == 48 { IntTy { bits: 32, signed: false } } else { U64 };
        push(&mut f, 0, Inst::IBinI(IOp::Add, ty, s, sa, off));
        push(&mut f, 0, Inst::IBinI(IOp::Add, U64, d, da, off));
        push(&mut f, 0, Inst::Copy(d, s, len));
    }
    if kind == Mixed::Escaped {
        push(&mut f, 0, Inst::Store(w8, p, 104, da));
    }
    let mut sum = f.vreg(Cls::I);
    push(&mut f, 0, Inst::Iconst(sum, 0));
    for off in (0..if kind == Mixed::Partial { 64 } else { 104 }).step_by(8) {
        let (w, x, y) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        push(&mut f, 0, Inst::Load(w8, w, da, off));
        push(&mut f, 0, Inst::IBinI(IOp::Mul, U64, x, sum, 31));
        push(&mut f, 0, Inst::IBin(IOp::Add, U64, y, x, w));
        sum = y;
    }
    f.blocks[0].term = Term::Ret1(sum);
    f
}

fn copy_lengths(f: &Func) -> Vec<u32> {
    let mut lens: Vec<u32> = f.blocks.iter().flat_map(|b| b.insts).filter_map(|i| if let Inst::Copy(_, _, n) = i { Some(*n) } else { None }).collect();
    lens.sort_unstable();
    lens
}

#[test]
fn merge_copy_runs_combines_whole_slot_mixed_scalar_and_copy_fields() {
    let f = build_mixed(Mixed::Whole);
    let mut g = f.clone();
    assert!(opt::merge_copy_runs(&mut g));
    g.verify().unwrap();
    // the fill and the clone, each one copy of the whole struct; the fields' stores are gone
    assert_eq!(copy_lengths(&g), [104, 104], "{}", g.dump());
    assert!(g.blocks.insts(0).iter().any(|i| matches!(i, Inst::Copy(d, s, 104) if d != s && g.blocks.insts(0).contains(&Inst::SlotAddr(*d, 1)) && g.blocks.insts(0).contains(&Inst::SlotAddr(*s, 0)))), "slot to slot:\n{}", g.dump());
    assert!(!g.blocks.insts(0).iter().any(|i| matches!(i, Inst::Store(..))), "{}", g.dump());
    let mut mem: [u64; 14] = std::array::from_fn(|k| 0x9e37_79b9_7f4a_7c15u64.wrapping_mul(k as u64 + 1));
    let p = mem.as_mut_ptr() as u64;
    assert_eq!(run(&f, p), run(&g, p));
    // a second call finds nothing left to join
    assert!(!opt::merge_copy_runs(&mut g));
}

#[test]
fn merge_copy_runs_skips_partial_or_escaped_mixed_copy() {
    for kind in [Mixed::Escaped, Mixed::Partial] {
        let f = build_mixed(kind);
        let mut g = f.clone();
        // (nor are the scalar fields a run of their own: the destination's address is taken among them)
        assert!(!opt::merge_copy_runs(&mut g));
        g.verify().unwrap();
        let want: &[u32] = if kind == Mixed::Partial { &[16, 32, 104] } else { &[24, 32, 32, 104] };
        assert_eq!(copy_lengths(&g), want, "{kind:?}: the block copies stay as they are\n{}", g.dump());
        let mut mem: [u64; 14] = std::array::from_fn(|k| 0x9e37_79b9_7f4a_7c15u64.wrapping_mul(k as u64 + 3));
        let p = mem.as_mut_ptr() as u64;
        assert_eq!(run(&f, p), run(&g, p), "{kind:?}");
    }
}

#[test]
fn merge_copy_runs_rejects_32bit_truncated_slot_add() {
    // the truncated sum is no address inside `src`: nothing may be concluded from the slots
    let mut g = build_mixed(Mixed::Narrow);
    assert!(!opt::merge_copy_runs(&mut g));
    g.verify().unwrap();
    assert_eq!(copy_lengths(&g), [24, 32, 32, 104], "{}", g.dump());
}

#[test]
fn mixed_copy_rejects_overflowing_field_offsets_and_deltas() {
    // Break the final piece of the whole-slot copy. At MAX the destination end
    // overflows; at MIN its distance from the source offset (80) underflows.
    for (source, delta) in [(false, i64::MAX), (false, i64::MIN), (true, i64::MAX)] {
        let mut f = build_mixed(Mixed::Whole);
        let mut insts = f.blocks.insts_mut(0);
        let mut adds = insts.iter_mut().filter(|i| matches!(i, Inst::IBinI(IOp::Add, _, _, _, 80)));
        let Inst::IBinI(_, _, _, _, k) = adds.nth(usize::from(!source)).unwrap() else { unreachable!() };
        *k = delta;
        drop(insts);
        let before = f.dump();
        assert!(!opt::merge_copy_runs(&mut f));
        assert_eq!(f.dump(), before);
    }
    let mut f = build_mixed(Mixed::Whole);
    let x = f.vreg(Cls::I);
    let p = f.params[0];
    push(&mut f, 0, Inst::IBinI(IOp::Add, U64, x, p.vreg, i64::MAX));
    assert!(opt::merge_copy_runs(&mut f), "an unrelated extreme offset preserves the slot copy");
    assert_eq!(copy_lengths(&f), [104, 104]);
}
