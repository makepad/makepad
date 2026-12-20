//! Execute compact Wasm on values that distinguish otherwise similar encodings.

mod wasm_rt;

use relax_backend::rir::*;
use relax_backend::wasm::{HostBind, Link, Module, Options, Output};
use wasm_rt::Instance;

struct NoImports;

impl Link for NoImports {
    fn sym(&self, id: u32) -> u64 {
        panic!("unexpected symbol {id}")
    }

    fn host(&self, id: u32) -> HostBind {
        panic!("unexpected host call {id}")
    }
}

fn block(f: &mut Func, insts: Vec<Inst>, term: Term) {
    let b = f.block() as usize;
    f.blocks[b].pos.resize(insts.len(), 0);
    f.blocks[b].insts = insts;
    f.blocks[b].term = term;
}

fn emit(f: &Func, options: Options) -> Output {
    f.verify().unwrap();
    let mut m = Module::new(Options { stack_size: 65536, heap_pages: 1, ..options });
    m.add_func(0, f);
    m.export_func(0, "run");
    let out = m.finish(&relax_session::Options::default(), &NoImports);
    assert!(out.stats.failed.is_empty(), "{:?}", out.stats.failed);
    out
}

fn instance(f: &Func, memory64: bool) -> Instance {
    Instance::new(&emit(f, Options { memory64, ..Options::default() }).bytes).unwrap()
}

// The false edge jumps to a merge. The emitter branches on the inverse predicate.
fn inverted_branch(mut f: Func, mut insts: Vec<Inst>, cond: VReg) -> Instance {
    let result = f.vreg(Cls::I);
    f.rets = vec![Cls::I];
    insts.insert(0, Inst::Iconst(result, 0));
    block(&mut f, insts, Term::Branch(cond, 1, 2));
    block(&mut f, vec![Inst::Iconst(result, 1)], Term::Jump(2));
    block(&mut f, vec![], Term::Ret(vec![result]));
    instance(&f, false)
}

#[test]
fn inverted_integer_branches() {
    for ty in [I32, U32] {
        for op in [Cond::Eq, Cond::Ne, Cond::Lt, Cond::Le, Cond::Gt, Cond::Ge] {
            let mut f = Func::new("compare".into(), 0);
            let (arg, x, c) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
            f.params = vec![arg];
            let mut i = inverted_branch(f, vec![
                Inst::Conv(Conv::IntToInt(ty), x, arg),
                Inst::ICmpI(op, ty.signed, c, x, 0),
            ], c);
            for bits in [0u64, 1, 7, 0x8000_0000, 0xffff_ffff, 1 << 32] {
                let n = if ty.signed { bits as i32 as i64 } else { bits as u32 as i64 };
                let expected = match op {
                    Cond::Eq => n == 0,
                    Cond::Ne => n != 0,
                    Cond::Lt => n < 0,
                    Cond::Le => n <= 0,
                    Cond::Gt => n > 0,
                    Cond::Ge => n >= 0,
                };
                assert_eq!(i.call_export("run", &[bits]).unwrap(), [expected as u64], "{ty:?} {op:?} {bits:x}");
            }
        }
    }
}

#[test]
fn zero_test_as_select_condition_and_as_integer() {
    let mut f = Func::new("zero_test".into(), 0);
    let (arg, x, zero) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    let (eq, ne, selected) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    f.params = vec![arg];
    f.rets = vec![Cls::I; 2];
    block(&mut f, vec![
        Inst::Conv(Conv::IntToInt(U32), x, arg),
        Inst::Iconst(zero, 0),
        Inst::ICmp(Cond::Ne, false, ne, x, zero),
        Inst::ICmp(Cond::Eq, false, eq, x, zero),
        Inst::Sel(selected, eq, zero, x),
    ], Term::Ret(vec![ne, selected]));
    let mut i = instance(&f, false);
    for bits in [0u64, 7, 0x8000_0000, 1 << 32] {
        let x = bits as u32;
        assert_eq!(i.call_export("run", &[bits]).unwrap(), [(x != 0) as u64, x as u64]);
    }
}

#[test]
fn inverted_float_branch_includes_unordered_inputs() {
    for cls in [Cls::F32, Cls::F64] {
        let mut f = Func::new("less".into(), 0);
        let (a, b, c) = (f.vreg(cls), f.vreg(cls), f.vreg(Cls::I));
        f.params = vec![a, b];
        let wide = cls == Cls::F64;
        let mut i = inverted_branch(f, vec![Inst::FCmp(Cond::Lt, wide, c, a, b)], c);
        let bits = |x: f64| if wide { x.to_bits() } else { (x as f32).to_bits() as u64 };
        for (x, y) in [(f64::NAN, 1.0), (0.0, f64::NAN), (-1.0, 0.0), (0.0, -0.0), (1.0, 0.0)] {
            assert_eq!(i.call_export("run", &[bits(x), bits(y)]).unwrap(), [(x < y) as u64]);
        }
    }
}

#[test]
fn address_addition_wraps_before_memory_access() {
    let word = Mem::Int(4, false);
    for (ty, add, off) in [(U32, 32, 0), (I64, 32, 0), (I64, 0, 32)] {
        let mut f = Func::new("wrap".into(), 0);
        let (base, value, read) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.params = vec![base, value];
        f.rets = vec![Cls::I];
        // Separate single-use additions so both are candidates for folding.
        let mut insts = Vec::new();
        for store in [true, false] {
            let mut p = base;
            if add != 0 {
                p = f.vreg(Cls::I);
                insts.push(Inst::IBinI(IOp::Add, ty, p, base, add));
            }
            insts.push(if store { Inst::Store(word, p, off, value) } else { Inst::Load(word, read, p, off) });
        }
        block(&mut f, insts, Term::Ret(vec![read]));
        for memory64 in [false, true] {
            let mut i = instance(&f, memory64);
            let base = if memory64 { u64::MAX - 15 } else { u32::MAX as u64 - 15 };
            let x = 0x89ab_cdefu32;
            assert_eq!(i.call_export("run", &[base, x as u64]).unwrap(), [x as u64], "{ty:?} {add} {off}");
            assert_eq!(&i.mem[16..20], &x.to_le_bytes());
        }
    }
}

#[test]
fn mixed_locals_live_across_the_loop_and_leb_boundary() {
    let mut f = Func::new("checksum".into(), 0);
    let (seed, rounds, sum) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    f.params = vec![seed, rounds];
    f.rets = vec![Cls::I];
    let mut init = vec![Inst::Iconst(sum, 0)];
    let mut body = Vec::new();
    for k in 0..140 {
        let ty = if k % 2 == 0 { U32 } else { U64 };
        let (v, t, high) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        init.push(Inst::IBinI(IOp::Add, ty, v, seed, k));
        body.push(Inst::IBin(IOp::Add, U64, t, sum, v));
        body.push(Inst::IBinI(IOp::Shr, U64, high, t, 17));
        body.push(Inst::IBin(IOp::Xor, U64, sum, t, high));
    }
    body.push(Inst::IBinI(IOp::Sub, U32, rounds, rounds, 1));
    block(&mut f, init, Term::Jump(1));
    block(&mut f, vec![], Term::Branch(rounds, 2, 3));
    block(&mut f, body, Term::Jump(1));
    block(&mut f, vec![], Term::Ret(vec![sum]));
    let mut i = instance(&f, false);
    let seed = 0x1234_5678_ffff_fff0u64;
    let mut expected = 0u64;
    for n in 0..=3 {
        assert_eq!(i.call_export("run", &[seed, n]).unwrap(), [expected]);
        for k in 0..140 {
            let x = seed + k;
            let t = expected.wrapping_add(if k % 2 == 0 { x as u32 as u64 } else { x });
            expected = t ^ (t >> 17);
        }
    }
}

#[test]
fn switch_bounds_match_the_extension_domain() {
    for (ty, min) in [(I32, -2i64), (U32, 0), (U32, u32::MAX as i64 - 4), (U32, -1), (U64, 0)] {
        let mut f = Func::new("switch".into(), 0);
        let (arg, x, r) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
        f.params = vec![arg];
        f.rets = vec![Cls::I];
        let table = SwitchTable::new(min, vec![1, 2, 1, 3, 3], 3);
        block(&mut f, vec![Inst::Conv(Conv::IntToInt(ty), x, arg)], Term::Switch(x, std::sync::Arc::new(table)));
        for arm in 1..=3 {
            block(&mut f, vec![Inst::Iconst(r, arm)], Term::Ret(vec![r]));
        }
        let compact = emit(&f, Options::default());
        let full = emit(&f, Options { compact_switch: false, ..Options::default() });
        assert!(compact.stats.code < full.stats.code);
        for bytes in [&compact.bytes, &full.bytes] {
            let mut i = Instance::new(bytes).unwrap();
            for bits in [min as u64, min.wrapping_add(1) as u64, 0, 1, 2, 3, u32::MAX as u64, 1 << 32, u64::MAX] {
                let x = if ty == I32 { bits as i32 as i64 } else if ty == U32 { bits as u32 as i64 } else { bits as i64 };
                let expected = match x.wrapping_sub(min) { 0 | 2 => 1, 1 => 2, _ => 3 };
                assert_eq!(i.call_export("run", &[bits]).unwrap(), [expected], "{ty:?} {min} {bits:x}");
            }
        }
    }
}

#[test]
fn unused_arithmetic_keeps_its_trapping_inputs() {
    let mut f = Func::new("dead".into(), 0);
    let (ptr, loaded, quotient, dead) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    f.params = vec![ptr];
    block(&mut f, vec![
        Inst::Load(Mem::Int(4, false), loaded, ptr, 0),
        Inst::IBin(IOp::Div, U32, quotient, loaded, ptr),
        Inst::Mov(dead, quotient),
    ], Term::Ret(vec![]));
    let mut i = instance(&f, false);
    assert!(i.call_export("run", &[4]).unwrap().is_empty());
    assert!(i.call_export("run", &[0]).is_err());
    assert!(i.call_export("run", &[1 << 20]).is_err());
}

#[test]
fn sparse_data_preserves_alignment_and_overlay_order() {
    let mut m = Module::new(Options::default());
    let a = m.place(128, 8192);
    assert_eq!(a % 8192, 0);
    let mut bytes = vec![0; 128];
    bytes[10..13].copy_from_slice(b"abc");
    bytes[100..103].copy_from_slice(b"xyz");
    m.data_at(a, bytes.clone());
    let out = m.finish(&relax_session::Options::default(), &NoImports);
    assert!(out.stats.data < 40);
    let i = Instance::new(&out.bytes).unwrap();
    assert_eq!(&i.mem[a as usize..a as usize + 128], &bytes);

    let mut m = Module::new(Options::default());
    m.data_at(a + 5, vec![8, 7, 6]);
    m.data_at(a + 4, vec![1, 0, 2]);
    m.data_at(a + 7, vec![0]);
    let out = m.finish(&relax_session::Options::default(), &NoImports);
    let i = Instance::new(&out.bytes).unwrap();
    assert_eq!(&i.mem[a as usize + 4..a as usize + 8], &[1, 0, 2, 0]);
}

#[test]
fn unresolved_table_slots_include_relocations_and_code() {
    let mut f = Func::new("address".into(), 0);
    let r = f.vreg(Cls::I);
    f.rets = vec![Cls::I];
    block(&mut f, vec![Inst::FnAddr(r, 2)], Term::Ret(vec![r]));
    let mut m = Module::new(Options::default());
    m.add_func(0, &f);
    assert_eq!(m.table_index(7), 1);
    assert_eq!(m.table_index(7), 1);
    let out = m.finish(&relax_session::Options::default(), &NoImports);
    assert!(out.stats.failed.is_empty());
    assert!(out.stats.untraced_calls.is_empty());
    assert_eq!(out.stats.unresolved_table, [2, 7]);
    let i = Instance::new(&out.bytes).unwrap();
    assert_eq!(i.table.len(), 2);
    assert!(i.table[0].is_none() && i.table[1].is_some());
}

#[test]
fn short_indices_prioritize_frequent_callees() {
    // All return constants differ. The high-numbered callee sorts after
    // the one-byte index range by body, but is the only one called.
    let mut funcs: Vec<_> = (0..160).map(|k| {
        let mut f = Func::new("constant".into(), 0);
        let x = f.vreg(Cls::I);
        f.rets = vec![Cls::I];
        block(&mut f, vec![Inst::Iconst(x, k)], Term::Ret(vec![x]));
        f
    }).collect();
    let mut caller = Func::new("caller".into(), 0);
    let r = caller.vreg(Cls::I);
    caller.rets = vec![Cls::I];
    block(&mut caller, vec![Inst::Call(Callee::Fn(127), vec![], vec![r]); 10], Term::Ret(vec![r]));
    funcs.push(caller);
    let build = |hot_calls| {
        let mut m = Module::new(Options { hot_calls, ..Options::default() });
        for (k, f) in funcs.iter().enumerate() { m.add_func(k as u32, f); }
        m.export_func(160, "run");
        let out = m.finish(&relax_session::Options::default(), &NoImports);
        assert!(out.stats.failed.is_empty());
        assert_eq!(Instance::new(&out.bytes).unwrap().call_export("run", &[]).unwrap(), [127]);
        out.stats.code
    };
    assert!(build(true) < build(false));
}

#[test]
fn typed_reference_and_frame_offsets_fold() {
    let mut f = Func::new("offset".into(), 0);
    let (ptr, value, addr, frame, r) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    let slot = f.slot(32, 8);
    f.params = vec![ptr, value];
    f.deref = vec![(ptr, 32)];
    f.rets = vec![Cls::I];
    let word = Mem::Int(4, false);
    block(&mut f, vec![
        Inst::IBinI(IOp::Add, U32, addr, ptr, 8),
        Inst::Store(word, addr, 4, value),
        Inst::Load(word, r, ptr, 12),
        Inst::SlotAddr(frame, slot),
        Inst::Store(word, frame, 8, r),
        Inst::Load(word, r, frame, 8),
    ], Term::Ret(vec![r]));
    let folded = emit(&f, Options::default());
    let explicit = emit(&f, Options { fold_offsets: false, ..Options::default() });
    assert!(folded.stats.code < explicit.stats.code);
    for out in [folded, explicit] {
        let mut i = Instance::new(&out.bytes).unwrap();
        assert_eq!(i.call_export("run", &[64, 1234]).unwrap(), [1234]);
        assert_eq!(&i.mem[76..80], &1234u32.to_le_bytes());
    }
}

#[test]
fn returning_arm_needs_no_else() {
    let mut f = Func::new("returns".into(), 0);
    let (cond, x, y) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    f.params = vec![cond, x, y];
    f.rets = vec![Cls::I];
    block(&mut f, vec![], Term::Branch(cond, 1, 2));
    block(&mut f, vec![], Term::Ret(vec![x]));
    block(&mut f, vec![], Term::Ret(vec![y]));
    let compact = emit(&f, Options::default());
    let normal = emit(&f, Options { compact_branches: false, ..Options::default() });
    assert!(compact.stats.code < normal.stats.code);
    for out in [compact, normal] {
        let mut i = Instance::new(&out.bytes).unwrap();
        for (cond, expected) in [(0, 33), (1, u64::MAX), (1 << 32, u64::MAX)] {
            assert_eq!(i.call_export("run", &[cond, u64::MAX, 33]).unwrap(), [expected]);
        }
    }
}

#[test]
fn nested_frames_keep_the_callers_slot_and_restore_the_stack() {
    let mut leaf = Func::new("leaf".into(), 0);
    let (p, x) = (leaf.vreg(Cls::I), leaf.vreg(Cls::I));
    let slot = leaf.slot(8, 8);
    let word = Mem::Int(8, false);
    block(&mut leaf, vec![
        Inst::SlotAddr(p, slot),
        Inst::Iconst(x, 11),
        Inst::Store(word, p, 0, x),
    ], Term::Ret(vec![]));
    let mut f = Func::new("outer".into(), 0);
    let (p, x, r) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    let slot = f.slot(8, 8);
    f.params = vec![x];
    f.rets = vec![Cls::I];
    block(&mut f, vec![
        Inst::SlotAddr(p, slot),
        Inst::Store(word, p, 0, x),
        Inst::Call(Callee::Fn(1), vec![], vec![]),
        Inst::Load(word, r, p, 0),
    ], Term::Ret(vec![r]));
    for memory64 in [false, true] {
        let build = |compact_frames| {
            let mut m = Module::new(Options { memory64, compact_frames, ..Options::default() });
            m.add_func(0, &f);
            m.add_func(1, &leaf);
            m.export_func(0, "run");
            let out = m.finish(&relax_session::Options::default(), &NoImports);
            assert!(out.stats.failed.is_empty());
            let mut i = Instance::new(&out.bytes).unwrap();
            let sp = i.globals[0];
            assert_eq!(i.call_export("run", &[123]).unwrap(), [123]);
            assert_eq!(i.globals[0], sp);
            out.stats.code
        };
        assert!(build(true) < build(false));
    }
}
