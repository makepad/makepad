//! The wasm backend (`relax_backend::wasm`): RIR functions compiled to a module and run by the
//! in-tree interpreter (tests/wasm_rt), against hand-computed results and, for random
//! integer programs with branches and loops, against a direct RIR evaluator.

mod wasm_rt;

use relax_backend::rir::*;
use relax_backend::wasm::{self, Builtin, HostBind, Link, Module, Options};
use wasm_rt::{Instance, Trap};

struct L;
impl Link for L {
    fn sym(&self, id: u32) -> u64 {
        0x10_0000 + id as u64 * 64
    }
    fn host(&self, id: u32) -> HostBind {
        match id {
            1 => HostBind::Import("env".into(), "add7".into()),
            2 => HostBind::Builtin(Builtin::Memcpy),
            3 => HostBind::Builtin(Builtin::CatchPanic),
            4 => HostBind::Builtin(Builtin::Memset),
            _ => HostBind::Trap,
        }
    }
}

fn opts() -> Options {
    Options { stack_size: 64 * 1024, heap_pages: 1, ..Options::default() }
}

/// Builds a module of `fs` (slot ids 0..), exports function k as "f{k}".
fn build(fs: &[Func], o: Options) -> (Vec<u8>, wasm::Stats) {
    let options = relax_session::Options::default();
    let mut m = Module::new(o);
    for (k, f) in fs.iter().enumerate() {
        f.verify().unwrap();
        m.add_func(k as u32, f);
    }
    for k in 0..fs.len() {
        m.export_func(k as u32, &format!("f{}", k));
    }
    let a = m.place(16, 16);
    m.data_at(a, b"hello, data\0\0\0\0\0".to_vec());
    let out = m.finish(&options, &L);
    assert!(out.stats.failed.is_empty(), "{:?}", out.stats.failed);
    (out.bytes, out.stats)
}

/// RELAX_WASM_DUMP=dir: every module a test builds is written there (validated outside by an
/// engine, e.g. `WebAssembly.validate`).
fn dump(bytes: &[u8]) {
    if let Some(d) = std::env::var_os("RELAX_WASM_DUMP") {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if n < 400 {
            std::fs::write(std::path::Path::new(&d).join(format!("m{}.wasm", n)), bytes).unwrap();
        }
    }
}

fn inst(bytes: &[u8]) -> Instance {
    dump(bytes);
    let mut i = Instance::new(bytes).unwrap();
    i.bind("env", "add7", Box::new(|_, a| Ok(vec![a[0].wrapping_add(7)])));
    i.bind("env", "u", Box::new(|_, a| Err(Trap::Trap(format!("untraced {}", a[0])))));
    i
}

fn run(fs: &[Func], k: usize, args: &[u64]) -> Result<Vec<u64>, Trap> {
    run_o(fs, k, args, opts())
}

fn run_o(fs: &[Func], k: usize, args: &[u64], o: Options) -> Result<Vec<u64>, Trap> {
    let (b, _) = build(fs, o);
    let mut i = inst(&b);
    i.call_export(&format!("f{}", k), args)
}

/// Runs on both memories (wasm32, wasm64): the results must agree.
fn run2(fs: &[Func], k: usize, args: &[u64]) -> Result<Vec<u64>, Trap> {
    let r32 = run_o(fs, k, args, opts());
    let r64 = run_o(fs, k, args, Options { memory64: true, ..opts() });
    assert_eq!(r32, r64, "wasm32 and wasm64 differ");
    r32
}

struct B {
    f: Func,
    cur: u32,
}

impl B {
    fn new(params: &[Cls], rets: &[Cls]) -> B {
        let mut f = Func::new("t".into(), 0);
        for c in params {
            let v = f.vreg(*c);
            f.params.push(v);
        }
        f.rets = rets.to_vec();
        let b0 = f.block();
        B { f, cur: b0 }
    }
    fn p(&self, k: usize) -> VReg {
        self.f.params[k]
    }
    fn v(&mut self, c: Cls) -> VReg {
        self.f.vreg(c)
    }
    fn i(&mut self, x: Inst) {
        let b = &mut self.f.blocks[self.cur as usize];
        b.insts.push(x);
        b.pos.push(0);
    }
    fn blk(&mut self) -> u32 {
        self.f.block()
    }
    fn at(&mut self, b: u32) {
        self.cur = b;
    }
    fn term(&mut self, t: Term) {
        self.f.blocks[self.cur as usize].term = t;
    }
    fn iconst(&mut self, k: i64) -> VReg {
        let v = self.v(Cls::I);
        self.i(Inst::Iconst(v, k));
        v
    }
    fn bin(&mut self, op: IOp, it: IntTy, a: VReg, b: VReg) -> VReg {
        let v = self.v(Cls::I);
        self.i(Inst::IBin(op, it, v, a, b));
        v
    }
    fn done(self) -> Func {
        self.f
    }
}

const U8: IntTy = IntTy { bits: 8, signed: false };
const I8: IntTy = IntTy { bits: 8, signed: true };
const I16: IntTy = IntTy { bits: 16, signed: true };

#[test]
fn static_tls_uses_linked_storage_and_symbol_offsets() {
    let mut f = B::new(&[], &[Cls::I, Cls::I]);
    let base = f.v(Cls::I);
    f.i(Inst::TlsStatic(base, Sym::new(0)));
    let field = f.v(Cls::I);
    f.i(Inst::TlsStatic(field, Sym { id: 0, off: 8 }));
    let initial = f.v(Cls::I);
    f.i(Inst::Load(Mem::Int(8, false), initial, field, 0));
    let value = f.iconst(123);
    f.i(Inst::Store(Mem::Int(8, false), base, 8, value));
    let read = f.v(Cls::I);
    f.i(Inst::Load(Mem::Int(8, false), read, field, 0));
    f.term(Term::Ret(vec![initial, read]));
    let fs = [f.done()];
    for memory64 in [false, true] {
        for remat in [false, true] {
            let o = Options { memory64, remat, heap_pages: 32, ..opts() };
            assert_eq!(run_o(&fs, 0, &[], o).unwrap(), vec![0, 123]);
        }
    }
}

#[test]
fn mismatched_call_signatures_remain_errors() {
    let mut callee = B::new(&[Cls::I], &[Cls::I]);
    callee.f.name = "integer_identity".into();
    callee.term(Term::Ret(vec![callee.p(0)]));
    let mut caller = B::new(&[], &[]);
    caller.i(Inst::Call(Callee::Fn(0), vec![], vec![]));
    caller.term(Term::Ret(vec![]));
    let functions = [callee.done(), caller.done()];
    for memory64 in [false, true] {
        let mut module = Module::new(Options { memory64, ..opts() });
        for (id, f) in functions.iter().enumerate() {
            module.add_func(id as u32, f);
            module.export_func(id as u32, &format!("f{id}"));
        }
        let out = module.finish(&relax_session::Options::default(), &L);
        assert_eq!(out.stats.failed.len(), 1);
        assert_eq!(out.stats.failed[0].0, 1);
        assert!(out.stats.failed[0].1.contains("integer_identity"));
        assert!(out.stats.failed[0].1.contains("params: []"));
        assert!(out.stats.failed[0].1.contains("params: [I64]"));
        let mut instance = inst(&out.bytes);
        assert_eq!(instance.call_export("f0", &[17]).unwrap(), vec![17]);
        assert!(instance.call_export("f1", &[]).is_err());
    }
}

#[test]
fn integer_ops_and_narrow_types() {
    let cases: Vec<(IOp, IntTy, u64, u64, u64)> = vec![
        (IOp::Add, I64, 5, 7, 12),
        (IOp::Sub, I64, 5, 7, (-2i64) as u64),
        (IOp::Mul, I64, 1 << 40, 1 << 30, 0),
        (IOp::Add, U8, 200, 100, 44),
        (IOp::Add, I8, 100, 100, (-56i64) as u64),
        (IOp::Mul, I16, 300, 300, (90000i64 as i16) as i64 as u64),
        (IOp::Add, U32, 0xFFFF_FFFF, 2, 1),
        (IOp::Add, I32, 0x7FFF_FFFF, 1, (i32::MIN as i64) as u64),
        (IOp::Shl, U32, 1, 33, 2),
        (IOp::Shr, U32, 0x8000_0000, 31, 1),
        (IOp::Shr, I64, (-16i64) as u64, 2, (-4i64) as u64),
        (IOp::Shr, U64, (-16i64) as u64, 60, 15),
        (IOp::Div, I64, (-7i64) as u64, 2, (-3i64) as u64),
        (IOp::Rem, I64, (-7i64) as u64, 2, (-1i64) as u64),
        (IOp::Div, U64, u64::MAX, 2, u64::MAX / 2),
        (IOp::Div, I32, (i32::MIN as i64) as u64, (-1i64) as u64, (i32::MIN as i64) as u64),
        (IOp::MulHi, U64, u64::MAX, u64::MAX, u64::MAX - 1),
        (IOp::MulHi, I64, (-3i64) as u64, 5, u64::MAX),
        (IOp::MulHi, I64, 1 << 62, 8, 2),
        (IOp::Rotl, U64, 0x8000_0000_0000_0001, 4, 0x18),
        (IOp::Rotl, U32, 0x8000_0001, 4, 0x18),
        (IOp::Xor, I64, 0xF0, 0xFF, 0x0F),
    ];
    for (op, it, a, b, want) in cases {
        let mut f = B::new(&[Cls::I, Cls::I], &[Cls::I]);
        let (x, y) = (f.p(0), f.p(1));
        let r = f.bin(op, it, x, y);
        f.term(Term::Ret(vec![r]));
        let got = run(&[f.done()], 0, &[a, b]).unwrap();
        assert_eq!(got, vec![want], "{:?} {:?} {} {}", op, it, a, b);
    }
    // bit ops and conversions
    for (op, a, want) in [(BitOp::Popcnt, 0xF0F0u64, 8u64), (BitOp::Clz, 1, 63), (BitOp::Ctz, 0, 64), (BitOp::Bswap, 0x0102030405060708, 0x0807060504030201), (BitOp::Rev, 1, 1 << 63), (BitOp::Rev, 0x0F, 0xF0 << 56)] {
        let mut f = B::new(&[Cls::I], &[Cls::I]);
        let x = f.p(0);
        let d = f.v(Cls::I);
        f.i(Inst::IBit(op, d, x));
        f.term(Term::Ret(vec![d]));
        assert_eq!(run(&[f.done()], 0, &[a]).unwrap(), vec![want], "{:?}", op);
    }
}

#[test]
fn floats() {
    let bits = |x: f64| x.to_bits();
    let check = |op: FOp, a: f64, b: f64, want: f64| {
        let mut f = B::new(&[Cls::F64, Cls::F64], &[Cls::F64]);
        let (x, y) = (f.p(0), f.p(1));
        let d = f.v(Cls::F64);
        f.i(Inst::FBin(op, true, d, x, y));
        f.term(Term::Ret(vec![d]));
        let got = f64::from_bits(run(&[f.done()], 0, &[bits(a), bits(b)]).unwrap()[0]);
        assert!(got == want || (got.is_nan() && want.is_nan()), "{:?}({}, {}) = {} want {}", op, a, b, got, want);
    };
    check(FOp::Add, 1.5, 2.25, 3.75);
    check(FOp::Min, f64::NAN, 2.0, 2.0);
    check(FOp::Min, 3.0, f64::NAN, 3.0);
    check(FOp::Max, -1.0, 4.0, 4.0);
    check(FOp::MinLt, f64::NAN, 1.0, 1.0);
    check(FOp::MaxGt, 2.0, 1.0, 2.0);
    for (x, want) in [(2.5, 3.0), (-2.5, -3.0), (2.4999, 2.0), (-0.5, -1.0), (0.49999999999999994, 0.0), (1e300, 1e300)] {
        let mut f = B::new(&[Cls::F64], &[Cls::F64]);
        let a = f.p(0);
        let d = f.v(Cls::F64);
        f.i(Inst::FUnary(FUn::RoundAway, true, d, a));
        f.term(Term::Ret(vec![d]));
        assert_eq!(f64::from_bits(run(&[f.done()], 0, &[bits(x)]).unwrap()[0]), want, "round {}", x);
    }
    // saturating float -> int, int -> float, f32 consts
    for (x, to, want) in [(300.7, U8, 255u64), (-5.0, U8, 0), (f64::NAN, I32, 0), (1e20, I64, i64::MAX as u64), (-129.0, I8, (-128i64) as u64), (-3.9, I16, (-3i64) as u64)] {
        let mut f = B::new(&[Cls::F64], &[Cls::I]);
        let a = f.p(0);
        let d = f.v(Cls::I);
        f.i(Inst::Conv(Conv::FToInt(true, to), d, a));
        f.term(Term::Ret(vec![d]));
        assert_eq!(run(&[f.done()], 0, &[bits(x)]).unwrap(), vec![want], "{} as {:?}", x, to);
    }
    let mut f = B::new(&[Cls::I], &[Cls::F32]);
    let a = f.p(0);
    let d = f.v(Cls::F32);
    f.i(Inst::Conv(Conv::IntToF(U64, false), d, a));
    let k = f.v(Cls::F32);
    f.i(Inst::Fconst(k, 0.5f32.to_bits() as u64, false));
    let s = f.v(Cls::F32);
    f.i(Inst::FBin(FOp::Add, false, s, d, k));
    f.term(Term::Ret(vec![s]));
    assert_eq!(f32::from_bits(run(&[f.done()], 0, &[u64::MAX]).unwrap()[0] as u32), u64::MAX as f32 + 0.5);
    // fma (f64: one rounding)
    let mut f = B::new(&[Cls::F64, Cls::F64, Cls::F64], &[Cls::F64]);
    let (a, b2, c) = (f.p(0), f.p(1), f.p(2));
    let d = f.v(Cls::F64);
    f.i(Inst::FMulAdd(false, true, true, d, a, b2, c));
    f.term(Term::Ret(vec![d]));
    let fm = f.done();
    let (a, b2) = (1.0 + f64::EPSILON, 1.0 - f64::EPSILON);
    let c = a * b2;
    let got = f64::from_bits(run(&[fm], 0, &[bits(a), bits(b2), bits(c)]).unwrap()[0]);
    assert_eq!(got, a.mul_add(b2, -c));
}

/// A fused multiply-add with one NaN operand (either sign, quiet or signaling, a payload), every
/// negation form, f32 and f64: that NaN quieted, its sign flipped when the form negates that
/// operand (rir::fma_nan_f32 / f64; the native back ends give the same). Several NaNs: as the
/// engine's f64 ops pick (wasm leaves NaN bits nondeterministic), not pinned.
#[test]
fn fma_one_nan_operand() {
    for w in [false, true] {
        let cls = if w { Cls::F64 } else { Cls::F32 };
        let nans: Vec<u64> = if w {
            vec![0x7ff8_0000_0000_0000, 0xfff8_0000_0000_0000, 0x7ff8_0000_0000_1234, 0xfff0_0000_0000_0089]
        } else {
            vec![0x7fc0_0000, 0xffc0_0000, 0x7fc3_872e, 0xff80_0089]
        };
        let others: Vec<u64> = if w { [1.5f64, -2.0, 3.0].iter().map(|x| x.to_bits()).collect() } else { [1.5f32, -2.0, 3.0].iter().map(|x| x.to_bits() as u64).collect() };
        for (np, na) in [(false, false), (true, false), (false, true), (true, true)] {
            let mut f = B::new(&[cls, cls, cls], &[cls]);
            let (a, b2, c) = (f.p(0), f.p(1), f.p(2));
            let d = f.v(cls);
            f.i(Inst::FMulAdd(np, na, w, d, a, b2, c));
            f.term(Term::Ret(vec![d]));
            let fm = f.done();
            for &q in &nans {
                for pos in 0..3 {
                    let mut args = [others[0], others[1], others[2]];
                    args[pos] = q;
                    let got = run(&[fm.clone()], 0, &args).unwrap()[0];
                    let want = if w {
                        let x = |k: usize| f64::from_bits(args[k]);
                        let (a, c) = (if np { -x(0) } else { x(0) }, if na { -x(2) } else { x(2) });
                        fma_nan_f64(a, x(1), c).unwrap()
                    } else {
                        let x = |k: usize| f32::from_bits(args[k] as u32);
                        let (a, c) = (if np { -x(0) } else { x(0) }, if na { -x(2) } else { x(2) });
                        fma_nan_f32(a, x(1), c).unwrap() as u64
                    };
                    let got = if w { got } else { got & 0xffff_ffff };
                    assert_eq!(got, want, "w {} np {} na {} NaN {:x} at {}", w, np, na, q, pos);
                }
            }
        }
    }
}

#[test]
fn narrow_long_load_chains() {
    let mut f = B::new(&[Cls::I], &[Cls::I, Cls::I, Cls::I]);
    let p = f.iconst(128);
    f.i(Inst::Store(Mem::Int(8, false), p, 0, f.p(0)));
    let mut results = Vec::new();
    for m in [Mem::Int(8, false), Mem::Int(4, true)] {
        let mut v = f.v(Cls::I);
        f.i(Inst::Load(m, v, p, 0));
        for _ in 0..96 {
            let next = f.v(Cls::I);
            f.i(Inst::Mov(next, v));
            v = next;
        }
        results.push(v);
    }
    // A low-half use of the wide load must not change its full-width return.
    f.i(Inst::Store(Mem::Int(4, false), p, 8, results[0]));
    let low = f.v(Cls::I);
    f.i(Inst::Load(Mem::Int(4, false), low, p, 8));
    results.push(low);
    f.term(Term::Ret(results));
    let value = 0x1234_5678_89ab_cdef;
    assert_eq!(run2(&[f.done()], 0, &[value]).unwrap(), vec![value, 0xffff_ffff_89ab_cdef, 0x89ab_cdef]);
}

#[test]
fn narrow_mixed_width_loop_phi() {
    let mut f = B::new(&[Cls::I, Cls::I], &[Cls::I]);
    let (head, body, wide, signed, join, exit) = (f.blk(), f.blk(), f.blk(), f.blk(), f.blk(), f.blk());
    let p = f.iconst(128);
    f.i(Inst::Store(Mem::Int(8, false), p, 0, f.p(0)));
    let x = f.iconst(7);
    let n = f.p(1);
    f.term(Term::Jump(head));
    f.at(head);
    f.term(Term::Branch(n, body, exit));
    f.at(body);
    let last = f.v(Cls::I);
    f.i(Inst::ICmpI(Cond::Eq, false, last, n, 1));
    f.term(Term::Branch(last, signed, wide));
    // RIR represents a phi by writing the same vreg on both incoming edges.
    let merged = f.v(Cls::I);
    f.at(wide);
    f.i(Inst::Load(Mem::Int(8, false), merged, p, 0));
    f.term(Term::Jump(join));
    f.at(signed);
    f.i(Inst::Load(Mem::Int(4, true), merged, p, 0));
    f.term(Term::Jump(join));
    f.at(join);
    let mut v = f.v(Cls::I);
    f.i(Inst::IBin(IOp::Xor, I64, v, x, merged));
    for _ in 0..72 {
        let next = f.v(Cls::I);
        f.i(Inst::Mov(next, v));
        v = next;
    }
    f.i(Inst::Mov(x, v));
    f.i(Inst::IBinI(IOp::Sub, U32, n, n, 1));
    f.term(Term::Jump(head));
    f.at(exit);
    f.term(Term::Ret(vec![x]));
    let fs = [f.done()];
    let value = 0x1234_5678_8000_0000;
    let negative = i32::MIN as i64 as u64;
    for (count, expected) in [(0, 7), (1, 7 ^ negative), (2, 7 ^ value ^ negative)] {
        assert_eq!(run2(&fs, 0, &[value, count]).unwrap(), vec![expected]);
    }
}

/// Sum of 0..n with a loop; nested loops; early exits.
#[test]
fn loops_and_branches() {
    // fn(n) { s = 0; i = 0; while i < n { if i % 3 == 0 { s += i } i += 1 } s }
    let mut f = B::new(&[Cls::I], &[Cls::I]);
    let n = f.p(0);
    let s = f.iconst(0);
    let i = f.iconst(0);
    let head = f.blk();
    let body = f.blk();
    let add = f.blk();
    let next = f.blk();
    let exit = f.blk();
    f.term(Term::Jump(head));
    f.at(head);
    let c = f.v(Cls::I);
    f.i(Inst::ICmp(Cond::Lt, true, c, i, n));
    f.term(Term::Branch(c, body, exit));
    f.at(body);
    let r = f.v(Cls::I);
    f.i(Inst::IBinI(IOp::Rem, I64, r, i, 3));
    let z = f.v(Cls::I);
    f.i(Inst::ICmpI(Cond::Eq, true, z, r, 0));
    f.term(Term::Branch(z, add, next));
    f.at(add);
    f.i(Inst::IBin(IOp::Add, I64, s, s, i));
    f.term(Term::Jump(next));
    f.at(next);
    f.i(Inst::IBinI(IOp::Add, I64, i, i, 1));
    f.term(Term::Jump(head));
    f.at(exit);
    f.term(Term::Ret(vec![s]));
    let fu = f.done();
    let want: u64 = (0..100u64).filter(|x| x % 3 == 0).sum();
    assert_eq!(run(&[fu], 0, &[100]).unwrap(), vec![want]);
}

/// An irreducible CFG (two entries into one cycle) runs through the dispatch loop.
#[test]
fn irreducible() {
    // b0: branch p ? b1 : b2 ; b1: x += 1; if x < 10 -> b2 else b3 ; b2: x += 2; -> b1 ; b3: ret x
    let mut f = B::new(&[Cls::I, Cls::I], &[Cls::I]);
    let (p, x) = (f.p(0), f.p(1));
    let b1 = f.blk();
    let b2 = f.blk();
    let b3 = f.blk();
    f.term(Term::Branch(p, b1, b2));
    f.at(b1);
    f.i(Inst::IBinI(IOp::Add, I64, x, x, 1));
    let c = f.v(Cls::I);
    f.i(Inst::ICmpI(Cond::Lt, true, c, x, 10));
    f.term(Term::Branch(c, b2, b3));
    f.at(b2);
    f.i(Inst::IBinI(IOp::Add, I64, x, x, 2));
    f.term(Term::Jump(b1));
    f.at(b3);
    f.term(Term::Ret(vec![x]));
    let fu = f.done();
    let reference = |p: u64, mut x: i64| -> i64 {
        let mut at = if p != 0 { 1 } else { 2 };
        loop {
            match at {
                1 => {
                    x += 1;
                    at = if x < 10 { 2 } else { 3 };
                }
                2 => {
                    x += 2;
                    at = 1;
                }
                _ => return x,
            }
        }
    };
    for (p, x) in [(1u64, 0i64), (0, 0), (0, 20), (1, 9)] {
        assert_eq!(run(&[fu.clone()], 0, &[p, x as u64]).unwrap(), vec![reference(p, x) as u64]);
    }
}

#[test]
fn switch_table() {
    let mut f = B::new(&[Cls::I], &[Cls::I]);
    let x = f.p(0);
    let arms: Vec<u32> = (0..5).map(|_| f.blk()).collect();
    let join = f.blk();
    let r = f.v(Cls::I);
    f.term(Term::Switch(x, std::sync::Arc::new(SwitchTable::new(10, vec![arms[0], arms[1], arms[2], arms[1]], arms[3]))));
    for (k, a) in arms.iter().enumerate() {
        f.at(*a);
        f.i(Inst::Iconst(r, 100 + k as i64));
        f.term(if k == 4 { Term::Ret(vec![r]) } else { Term::Jump(join) });
    }
    f.at(join);
    f.term(Term::Ret(vec![r]));
    let fu = f.done();
    for (x, want) in [(10u64, 100u64), (11, 101), (12, 102), (13, 101), (14, 103), (9, 103), (u64::MAX, 103), (1 << 40, 103)] {
        assert_eq!(run(&[fu.clone()], 0, &[x]).unwrap(), vec![want], "x = {}", x);
    }
}

/// Slots, loads/stores of every width, memcpy, data, and an address fold.
#[test]
fn memory_and_slots() {
    let mut f = B::new(&[Cls::I], &[Cls::I]);
    let x = f.p(0);
    let s = f.f.slot(32, 8);
    let p = f.v(Cls::I);
    f.i(Inst::SlotAddr(p, s));
    f.i(Inst::Store(Mem::Int(8, false), p, 0, x));
    f.i(Inst::Store(Mem::Int(1, false), p, 9, x));
    let q = f.v(Cls::I);
    f.i(Inst::IBinI(IOp::Add, I64, q, p, 16));
    f.i(Inst::Copy(q, p, 8));
    let a = f.v(Cls::I);
    f.i(Inst::Load(Mem::Int(1, true), a, q, 0));
    let b = f.v(Cls::I);
    f.i(Inst::Load(Mem::Int(2, false), b, p, 8));
    let k = f.iconst(3);
    let c = f.v(Cls::I);
    f.i(Inst::LoadX(Mem::Int(4, false), c, p, k, 2, 4));
    let d = f.bin(IOp::Add, I64, a, b);
    let e = f.bin(IOp::Add, I64, d, c);
    // data placed by the link step after the 64 KiB stack: "hello, data"
    let h = f.v(Cls::I);
    f.i(Inst::Iconst(h, 64 * 1024 + 7));
    let hv = f.v(Cls::I);
    f.i(Inst::Load(Mem::Int(1, false), hv, h, 0));
    let g = f.bin(IOp::Add, I64, e, hv);
    f.term(Term::Ret(vec![g]));
    let fu = f.done();
    // x = 0x1_0000_00F5: [p] = x, p[9] = 0xF5, q = copy of p, a = (i8)0xF5 = -11, b = p[8..10] = 0xF500, c = q[16..20]? (p + 3*4 + 4 = p + 16) = low 32 of x
    let xv: u64 = 0x1_0000_00F5;
    let want = (-11i64 as u64).wrapping_add(0xF500).wrapping_add(0xF5).wrapping_add(b'd' as u64);
    assert_eq!(run2(&[fu], 0, &[xv]).unwrap(), vec![want]);
}

/// An atomic read-modify-write reads its address twice: an address computed just before it
/// (one counted use) must stay in its local (the tee shortcut once dropped the set: the
/// add went to address 0, a game's store_lock drop counter stayed 0).
#[test]
fn atomic_rmw_address_just_set() {
    let mut f = B::new(&[Cls::I], &[Cls::I]);
    let x = f.p(0);
    let s = f.f.slot(16, 8);
    let p = f.v(Cls::I);
    f.i(Inst::SlotAddr(p, s));
    f.i(Inst::Store(Mem::Int(8, false), p, 8, x));
    let a = f.v(Cls::I);
    f.i(Inst::IBinI(IOp::Add, I64, a, p, 8));
    let one = f.iconst(1);
    let old = f.v(Cls::I);
    f.i(Inst::AtomicRmw(RmwOp::Add, Mem::Int(8, false), AtomOrd::SeqCst, old, a, one));
    let r = f.v(Cls::I);
    f.i(Inst::Load(Mem::Int(8, false), r, p, 8));
    let sum = f.bin(IOp::Add, I64, r, old);
    f.term(Term::Ret(vec![sum]));
    // [p+8] = 5, old = 5, new = 6: 11
    assert_eq!(run2(&[f.done()], 0, &[5]).unwrap(), vec![11]);
}

/// Direct, recursive, indirect, host and untraced calls; multiple results.
#[test]
fn calls() {
    // f0(n) = n < 2 ? n : f0(n-1) + f0(n-2)
    let mut f = B::new(&[Cls::I], &[Cls::I]);
    let n = f.p(0);
    let rec = f.blk();
    let base = f.blk();
    let c = f.v(Cls::I);
    f.i(Inst::ICmpI(Cond::Lt, true, c, n, 2));
    f.term(Term::Branch(c, base, rec));
    f.at(base);
    f.term(Term::Ret(vec![n]));
    f.at(rec);
    let a = f.v(Cls::I);
    f.i(Inst::IBinI(IOp::Sub, I64, a, n, 1));
    let r1 = f.v(Cls::I);
    f.i(Inst::Call(Callee::Fn(0), vec![a], vec![r1]));
    let b = f.v(Cls::I);
    f.i(Inst::IBinI(IOp::Sub, I64, b, n, 2));
    let r2 = f.v(Cls::I);
    f.i(Inst::Call(Callee::Fn(0), vec![b], vec![r2]));
    let s = f.bin(IOp::Add, I64, r1, r2);
    f.term(Term::Ret(vec![s]));
    let fib = f.done();
    // f1(x) -> (x + 1, x * 2)
    let mut f = B::new(&[Cls::I], &[Cls::I, Cls::I]);
    let x = f.p(0);
    let a = f.v(Cls::I);
    f.i(Inst::IBinI(IOp::Add, I64, a, x, 1));
    let b = f.v(Cls::I);
    f.i(Inst::IBinI(IOp::Mul, I64, b, x, 2));
    f.term(Term::Ret(vec![a, b]));
    let pair = f.done();
    // f2(x) = let (a, b) = f1(x); fnptr(f0)(a) + host add7(b)
    let mut f = B::new(&[Cls::I], &[Cls::I]);
    let x = f.p(0);
    let (a, b) = (f.v(Cls::I), f.v(Cls::I));
    f.i(Inst::Call(Callee::Fn(1), vec![x], vec![a, b]));
    let fp = f.v(Cls::I);
    f.i(Inst::FnAddr(fp, 0));
    let r = f.v(Cls::I);
    f.i(Inst::Call(Callee::Indirect(fp), vec![a], vec![r]));
    let h = f.v(Cls::I);
    f.i(Inst::Call(Callee::Host(Sym::new(1)), vec![b], vec![h]));
    let s = f.bin(IOp::Add, I64, r, h);
    f.term(Term::Ret(vec![s]));
    let main = f.done();
    // f3(): calls slot 99 (untraced)
    let mut f = B::new(&[], &[Cls::I]);
    let r = f.v(Cls::I);
    f.i(Inst::Call(Callee::Fn(99), vec![], vec![r]));
    f.term(Term::Ret(vec![r]));
    let un = f.done();
    let fs = [fib, pair, main, un];
    let fibr = |n: u64| -> u64 {
        let (mut a, mut b) = (0u64, 1u64);
        for _ in 0..n {
            let t = a + b;
            a = b;
            b = t;
        }
        a
    };
    assert_eq!(run2(&fs, 0, &[20]).unwrap(), vec![fibr(20)]);
    assert_eq!(run2(&fs, 2, &[9]).unwrap(), vec![fibr(10) + 18 + 7]);
    assert_eq!(run2(&fs, 3, &[]), Err(Trap::Trap("untraced 99".into())));
    // without the import the untraced call is a bare trap
    let (b, st) = build(&fs, Options { untraced_import: false, ..opts() });
    assert_eq!(st.untraced_sites, 1);
    let mut i = inst(&b);
    assert_eq!(i.call_export("f3", &[]), Err(Trap::Trap("unreachable".into())));
}

#[test]
fn c_indirect_growable_compute_table() {
    let sig = CSig {
        conv: CConv::Host, args: vec![CArg::Scalar(Mem::Int(4, false)); 6],
        ret: None, n_fixed: u32::MAX, ret_narrow: None, unwinds: false, math: false,
    };
    // A non-exported C function whose address escapes into data.
    let mut entry = B::new(&[Cls::I; 6], &[]);
    entry.f.cabi = Some(Box::new(sig.clone()));
    entry.i(Inst::Call(Callee::CHost(Sym::new(1), Box::new(sig.clone())), entry.f.params.clone(), vec![]));
    entry.term(Term::Ret(vec![]));
    let mut caller = B::new(&[Cls::I; 7], &[]);
    caller.i(Inst::Call(Callee::CIndirect(caller.p(0), Box::new(sig)), caller.f.params[1..].to_vec(), vec![]));
    caller.term(Term::Ret(vec![]));
    let (entry, caller) = (entry.done(), caller.done());
    let mut m = Module::new(opts());
    m.add_func(0, &entry);
    m.add_func(1, &caller);
    let local = m.table_index(0);
    m.export_func(1, "run");
    let out = m.finish(&relax_session::Options::default(), &L);
    assert!(out.stats.failed.is_empty(), "{:?}", out.stats.failed);
    let mut i = inst(&out.bytes);
    assert_eq!(i.exports["__indirect_function_table"], (1, 0));
    assert_eq!(i.table[0], None);
    // Link a separately typed host function into a new slot as the page does
    // for a compute module. The interpreter checks the call_indirect type.
    let external = i.imports.iter().position(|(m, f, _)| m == "env" && f == "add7").unwrap();
    let ty = i.ftype(external as u32);
    assert_eq!(ty.params, [wasm::Val::I32 as u8; 6]);
    assert!(ty.results.is_empty());
    let linked = i.table.len();
    i.table.push(Some(external as u32));
    i.bind("env", "add7", Box::new(|mem, args| {
        assert_eq!(args, [1, 2, 3, 4, 0x8000_0000, 0xffff_ffff]);
        mem[0] += 1;
        Ok(vec![])
    }));
    for slot in [linked as u64, local as u64] {
        i.call_export("run", &[slot, 1, 2, 3, 4, 0x8000_0000, u64::MAX]).unwrap();
    }
    assert_eq!(i.mem[0], 2);
    assert_eq!(i.ftype(i.table[local as usize].unwrap()), ty);
}

#[test]
fn c_indirect_mixed_widths_and_signed_result() {
    let sig = CSig {
        conv: CConv::Host, args: vec![CArg::Scalar(Mem::Int(4, true)), CArg::Scalar(Mem::Int(8, false))],
        ret: None, n_fixed: u32::MAX, ret_narrow: Some(I32), unwinds: false, math: false,
    };
    let mut entry = B::new(&[Cls::I; 2], &[Cls::I]);
    entry.f.cabi = Some(Box::new(sig.clone()));
    let p = entry.iconst(128);
    entry.i(Inst::Store(Mem::Int(8, false), p, 0, entry.p(0)));
    entry.i(Inst::Store(Mem::Int(8, false), p, 8, entry.p(1)));
    entry.term(Term::Ret(vec![entry.p(0)]));
    let mut caller = B::new(&[Cls::I; 2], &[Cls::I; 3]);
    let fp = caller.v(Cls::I);
    caller.i(Inst::FnAddr(fp, 0));
    let r = caller.v(Cls::I);
    caller.i(Inst::Call(Callee::CIndirect(fp, Box::new(sig)), caller.f.params.clone(), vec![r]));
    let p = caller.iconst(128);
    let (a, b) = (caller.v(Cls::I), caller.v(Cls::I));
    caller.i(Inst::Load(Mem::Int(8, false), a, p, 0));
    caller.i(Inst::Load(Mem::Int(8, false), b, p, 8));
    caller.term(Term::Ret(vec![r, a, b]));
    let fs = [entry.done(), caller.done()];
    let wide = 0x1234_5678_89ab_cdef;
    for memory64 in [false, true] {
        let (bytes, _) = build(&fs, Options { memory64, ..opts() });
        let mut i = inst(&bytes);
        assert_eq!(i.table[1], Some(i.exports["f0"].1));
        let ty = i.ftype(i.table[1].unwrap());
        assert_eq!(ty.params, [wasm::Val::I32 as u8, wasm::Val::I64 as u8]);
        assert_eq!(ty.results, [wasm::Val::I32 as u8]);
        assert_eq!(i.call_export("f1", &[0xffff_ffff, wide]).unwrap(), vec![u64::MAX, u64::MAX, wide]);
    }
}

#[test]
fn rust_fn_pointer_and_escaping_vtable_keep_rir_widths() {
    let mut method = B::new(&[Cls::I], &[Cls::I]);
    method.f.nonnull.push(method.p(0));
    let field = method.v(Cls::I);
    method.i(Inst::Load(Mem::Int(8, false), field, method.p(0), 0));
    method.term(Term::Ret(vec![field]));
    let mut identity = B::new(&[Cls::I], &[Cls::I]);
    identity.term(Term::Ret(vec![identity.p(0)]));
    let mut caller = B::new(&[Cls::I, Cls::I], &[Cls::I]);
    let (slot, fp, value, result) = (caller.v(Cls::I), caller.v(Cls::I), caller.v(Cls::I), caller.v(Cls::I));
    caller.i(Inst::Load(Mem::Int(4, false), slot, caller.p(1), 12));
    caller.i(Inst::Call(Callee::Indirect(slot), vec![caller.p(0)], vec![value]));
    caller.i(Inst::FnAddr(fp, 1));
    caller.i(Inst::Call(Callee::Indirect(fp), vec![value], vec![result]));
    caller.term(Term::Ret(vec![result]));
    let fs = [method.done(), identity.done(), caller.done()];
    let mut m = Module::new(opts());
    for (id, f) in fs.iter().enumerate() {
        m.add_func(id as u32, f);
    }
    let data = m.place(8, 8);
    let vtable = m.place(16, 4);
    let wide = 0x1234_5678_89ab_cdefu64;
    m.data_at(data, wide.to_le_bytes().to_vec());
    let slot = m.table_index(0);
    m.data_at(vtable + 12, slot.to_le_bytes().to_vec());
    m.export_func(2, "run");
    let out = m.finish(&relax_session::Options::default(), &L);
    assert!(out.stats.failed.is_empty(), "{:?}", out.stats.failed);
    let mut i = inst(&out.bytes);
    assert_eq!(i.table.len(), 3);
    for entry in &i.table[1..] {
        let ty = i.ftype(entry.unwrap());
        assert_eq!(ty.params, [wasm::Val::I64 as u8]);
        assert_eq!(ty.results, [wasm::Val::I64 as u8]);
    }
    assert_eq!(i.call_export("run", &[data, vtable]).unwrap(), vec![wide]);
}

/// Panics: Resume throws, Invoke catches into the cleanup pad, CatchPanic stops it, the shadow
/// stack is restored.
#[test]
fn unwinding() {
    // f0(x): if x == 0 { Resume } else ret x
    let mut f = B::new(&[Cls::I], &[Cls::I]);
    let x = f.p(0);
    let bad = f.blk();
    let ok = f.blk();
    f.term(Term::Branch(x, ok, bad));
    f.at(bad);
    f.term(Term::Resume);
    f.at(ok);
    f.term(Term::Ret(vec![x]));
    let thrower = f.done();
    // f1(p, x): with a slot; invoke f0(x): normal -> ret r; unwind -> store 77 at [p], resume
    let mut f = B::new(&[Cls::I, Cls::I], &[Cls::I]);
    let (p, x) = (f.p(0), f.p(1));
    let s = f.f.slot(16, 8);
    let sa = f.v(Cls::I);
    f.i(Inst::SlotAddr(sa, s));
    f.i(Inst::Store(Mem::Int(8, false), sa, 0, x));
    let r = f.v(Cls::I);
    f.i(Inst::Call(Callee::Fn(0), vec![x], vec![r]));
    let normal = f.blk();
    let pad = f.blk();
    f.term(Term::Invoke(normal, pad));
    f.at(normal);
    f.term(Term::Ret(vec![r]));
    f.at(pad);
    let k = f.iconst(77);
    f.i(Inst::Store(Mem::Int(8, false), p, 0, k));
    f.term(Term::Resume);
    let middle = f.done();
    // f2(p) calls f1(p, 0), which unwinds.
    let mut f = B::new(&[Cls::I], &[]);
    let p = f.p(0);
    let z = f.iconst(0);
    let r = f.v(Cls::I);
    f.i(Inst::Call(Callee::Fn(1), vec![p, z], vec![r]));
    f.term(Term::Ret(vec![]));
    let inner = f.done();
    // f3(p) catches the panic from f2(p).
    let mut f = B::new(&[Cls::I], &[Cls::I]);
    let p = f.p(0);
    let fp = f.v(Cls::I);
    f.i(Inst::FnAddr(fp, 2));
    let caught = f.iconst(1);
    let r = f.v(Cls::I);
    f.i(Inst::Call(Callee::Host(Sym::new(3)), vec![fp, p, caught], vec![r]));
    f.term(Term::Ret(vec![r]));
    let catcher = f.done();
    let fs = [thrower, middle, inner, catcher];
    for m64 in [false, true] {
        let (b, _) = build(&fs, Options { memory64: m64, ..opts() });
        let mut i = inst(&b);
        let sp0 = i.globals[0];
        assert_eq!(i.call_export("f1", &[1000, 5]).unwrap(), vec![5]);
        assert_eq!(i.globals[0], sp0);
        assert_eq!(i.call_export("f3", &[2000]).unwrap(), vec![1]);
        assert_eq!(&i.mem[2000..2008], &77u64.to_le_bytes());
        assert_eq!(i.globals[0], sp0, "the catch restores the shadow stack");
        assert_eq!(i.call_export("f1", &[1000, 0]), Err(Trap::Exception));
    }
}

#[test]
fn vectors() {
    // f(p): v = load p; w = v + splat(3) (i32 lanes); store p+16; extract lane 2
    let mut f = B::new(&[Cls::I], &[Cls::I]);
    let p = f.p(0);
    let v = f.v(Cls::V128);
    f.i(Inst::VLoad(v, p, 0));
    let k = f.v(Cls::V128);
    f.i(Inst::VConst(k, 3));
    let w = f.v(Cls::V128);
    f.i(Inst::VX(VX::Add(VW::S), w, v, k));
    f.i(Inst::VStore(p, 16, w));
    let e = f.v(Cls::I);
    f.i(Inst::VExtract(e, w, 2));
    f.term(Term::Ret(vec![e]));
    let fu = f.done();
    let (b, _) = build(&[fu], opts());
    let mut i = inst(&b);
    for (k, x) in [1u32, 2, 0xFFFF_FFFE, 4].iter().enumerate() {
        i.mem[3000 + 4 * k..3004 + 4 * k].copy_from_slice(&x.to_le_bytes());
    }
    assert_eq!(i.call_export("f0", &[3000]).unwrap(), vec![1]);
    assert_eq!(&i.mem[3016..3020], &4u32.to_le_bytes());
}

// ---- random integer programs against a direct RIR evaluator

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn eval(f: &Func, args: &[u64], fuel: &mut u32) -> Option<u64> {
    let mut r = vec![0u64; f.vregs.len()];
    for (p, a) in f.params.iter().zip(args) {
        r[p.0 as usize] = *a;
    }
    let mut b = 0u32;
    loop {
        *fuel = fuel.checked_sub(1)?;
        for i in &f.blocks[b as usize].insts {
            match i {
                Inst::Iconst(d, k) => r[d.0 as usize] = *k as u64,
                Inst::Mov(d, a) => r[d.0 as usize] = r[a.0 as usize],
                Inst::IBin(op, it, d, a, x) => r[d.0 as usize] = ib(*op, *it, r[a.0 as usize], r[x.0 as usize]),
                Inst::IBinI(op, it, d, a, k) => r[d.0 as usize] = ib(*op, *it, r[a.0 as usize], *k as u64),
                Inst::ICmp(c, s, d, a, x) => r[d.0 as usize] = cmp(*c, *s, r[a.0 as usize], r[x.0 as usize]) as u64,
                Inst::Sel(d, c, a, x) => r[d.0 as usize] = if r[c.0 as usize] != 0 { r[a.0 as usize] } else { r[x.0 as usize] },
                _ => unreachable!(),
            }
        }
        match &f.blocks[b as usize].term {
            Term::Jump(t) => b = *t,
            Term::Branch(c, t, e) => b = if r[c.0 as usize] != 0 { *t } else { *e },
            Term::Ret(v) => return Some(r[v[0].0 as usize]),
            _ => unreachable!(),
        }
    }
}

fn ext(v: u64, it: IntTy) -> u64 {
    extend_const(v as i64, it) as u64
}

fn ib(op: IOp, it: IntTy, a: u64, b: u64) -> u64 {
    let r = match op {
        IOp::Add => a.wrapping_add(b),
        IOp::Sub => a.wrapping_sub(b),
        IOp::Mul => a.wrapping_mul(b),
        IOp::And => return a & b,
        IOp::Or => return a | b,
        IOp::Xor => return a ^ b,
        IOp::Shl if it.bits == 32 && !it.signed => ((a as u32) << (b & 31)) as u64,
        IOp::Shr if it.bits == 32 && !it.signed => ((a as u32) >> (b & 31)) as u64,
        IOp::Shl => a << (b & 63),
        IOp::Shr => {
            if it.signed {
                ((a as i64) >> (b & 63)) as u64
            } else {
                a >> (b & 63)
            }
        }
        _ => unreachable!(),
    };
    ext(r, it)
}

fn cmp(c: Cond, s: bool, a: u64, b: u64) -> bool {
    if s {
        let (a, b) = (a as i64, b as i64);
        match c {
            Cond::Eq => a == b,
            Cond::Ne => a != b,
            Cond::Lt => a < b,
            Cond::Le => a <= b,
            Cond::Gt => a > b,
            Cond::Ge => a >= b,
        }
    } else {
        match c {
            Cond::Eq => a == b,
            Cond::Ne => a != b,
            Cond::Lt => a < b,
            Cond::Le => a <= b,
            Cond::Gt => a > b,
            Cond::Ge => a >= b,
        }
    }
}

fn random_func(rng: &mut Rng) -> Func {
    let np = 1 + rng.below(3) as usize;
    let mut f = B::new(&vec![Cls::I; np], &[Cls::I]);
    let nv = 4 + rng.below(6) as usize;
    let mut vs: Vec<VReg> = f.f.params.clone();
    while vs.len() < nv {
        let v = f.iconst(rng.below(100) as i64 - 20);
        vs.push(v);
    }
    let nb = 2 + rng.below(7) as u32;
    let blocks: Vec<u32> = (0..nb).map(|k| if k == 0 { 0 } else { f.blk() }).collect();
    let tys = [I64, U64, I32, U32, U8, I8, I16];
    let ops = [IOp::Add, IOp::Sub, IOp::Mul, IOp::And, IOp::Or, IOp::Xor, IOp::Shl, IOp::Shr];
    let conds = [Cond::Eq, Cond::Ne, Cond::Lt, Cond::Le, Cond::Gt, Cond::Ge];
    for (k, &b) in blocks.iter().enumerate() {
        f.at(b);
        let n = rng.below(6);
        for _ in 0..n {
            fn pick(vs: &[VReg], rng: &mut Rng) -> VReg {
                vs[rng.below(vs.len() as u64) as usize]
            }
            // fresh single-use temporaries feed folding; reuse of old vregs feeds colouring
            let fresh = rng.below(3) != 0;
            let d = if fresh { f.v(Cls::I) } else { pick(&vs, rng) };
            let pick = |rng: &mut Rng| pick(&vs, rng);
            match rng.below(5) {
                0 => {
                    let (a, x) = (pick(rng), pick(rng));
                    f.i(Inst::IBin(ops[rng.below(8) as usize], tys[rng.below(7) as usize], d, a, x));
                }
                1 => {
                    let a = pick(rng);
                    f.i(Inst::IBinI(ops[rng.below(8) as usize], tys[rng.below(7) as usize], d, a, rng.below(40) as i64 - 8));
                }
                2 => {
                    let (a, x) = (pick(rng), pick(rng));
                    f.i(Inst::ICmp(conds[rng.below(6) as usize], rng.below(2) == 0, d, a, x));
                }
                3 => {
                    let (c, a, x) = (pick(rng), pick(rng), pick(rng));
                    f.i(Inst::Sel(d, c, a, x));
                }
                _ => {
                    let a = pick(rng);
                    f.i(Inst::Mov(d, a));
                }
            }
            if fresh {
                vs.push(d);
            }
        }
        let pick = |rng: &mut Rng| vs[rng.below(vs.len() as u64) as usize];
        let last = k as u32 + 1 == nb;
        let t = match rng.below(if last { 1 } else { 4 }) {
            0 => Term::Ret(vec![pick(rng)]),
            1 => Term::Jump(blocks[rng.below(nb as u64) as usize]),
            _ => {
                let c = pick(rng);
                Term::Branch(c, blocks[rng.below(nb as u64) as usize], blocks[rng.below(nb as u64) as usize])
            }
        };
        f.term(t);
    }
    f.done()
}

#[test]
fn random_programs_match_rir() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut checked = 0;
    let options = relax_session::Options::default();
    for _ in 0..3000 {
        let fu = random_func(&mut rng);
        fu.verify().unwrap();
        let args: Vec<u64> = (0..fu.params.len()).map(|_| rng.below(64).wrapping_sub(16)).collect();
        let mut fuel = 200;
        let want = eval(&fu, &args, &mut fuel);
        // every other program on memory64 (the wasm64 target)
        let mut m = Module::new(Options { memory64: checked % 2 == 1, ..opts() });
        m.add_func(0, &fu);
        m.export_func(0, "f");
        let out = m.finish(&options, &L);
        assert!(out.stats.failed.is_empty(), "{:?}\n{}", out.stats.failed, fu.dump());
        let mut i = inst(&out.bytes);
        assert_eq!(i.mem64, checked % 2 == 1);
        i.max_steps = 200_000;
        let got = i.call_export("f", &args);
        match want {
            Some(w) => {
                assert_eq!(got, Ok(vec![w]), "args {:?}\n{}", args, fu.dump());
                checked += 1;
            }
            None => assert!(matches!(got, Err(Trap::Trap(ref m)) if m == "step limit") || got.is_ok(), "{:?}", got),
        }
    }
    assert!(checked > 1500, "only {} programs terminated", checked);
}

/// Size features: one deduplicated type per signature, no name section by default.
#[test]
fn size_basics() {
    let mk = || {
        let mut f = B::new(&[Cls::I, Cls::I], &[Cls::I]);
        let (x, y) = (f.p(0), f.p(1));
        let r = f.bin(IOp::Add, I64, x, y);
        f.term(Term::Ret(vec![r]));
        f.done()
    };
    let fs: Vec<Func> = (0..10).map(|_| mk()).collect();
    let (b, st) = build(&fs, opts());
    assert_eq!(st.n_types, 1);
    assert_eq!(st.names, 0);
    // a two-operand add whose operands are params: local.get 0, local.get 1, i64.add, end
    let mut i = inst(&b);
    assert_eq!(i.call_export("f3", &[40, 2]).unwrap(), vec![42]);
    let (_, st2) = build(&fs, Options { names: true, ..opts() });
    assert!(st2.names > 0);
}

/// Run `script` in Node with `bytes` on stdin. The wasm runner tests run on the Linux
/// pool, where Node is required; on other hosts (the Macs, where Node is not run) they
/// are reported as skipped. Returns None when skipped.
fn node_run(script: &str, bytes: &[u8]) -> Option<bool> {
    use std::io::Write;
    let mut cmd = std::process::Command::new("node");
    cmd.args(["-e", script]).stdin(std::process::Stdio::piped());
    if !cfg!(target_os = "linux") {
        eprintln!("skipped: wasm runner tests need Node, which runs on the Linux pool only");
        return None;
    }
    let mut child = cmd.spawn().expect("Node is required for the wasm runner tests on Linux");
    child.stdin.take().unwrap().write_all(bytes).unwrap();
    Some(child.wait().unwrap().success())
}

/// Exercise the architecture bindings in a real wasm validator/runtime, including
/// memory64 and shared memory (which the small in-tree interpreter does not model).
fn web_builtin(builtin: Builtin, arity: usize, assertion: &str) {
    struct Binding(Builtin);
    impl Link for Binding {
        fn sym(&self, _: u32) -> u64 { 0 }
        fn host(&self, _: u32) -> HostBind { HostBind::Builtin(self.0) }
    }
    for memory64 in [false, true] {
        for shared in [false, true] {
            let mut f = B::new(&vec![Cls::I; arity], &[Cls::I]);
            let result = f.v(Cls::I);
            f.i(Inst::Call(Callee::Host(Sym::new(0)), f.f.params.clone(), vec![result]));
            f.term(Term::Ret(vec![result]));
            let mut m = Module::new(Options { memory64, shared_max_pages: shared.then_some(16), ..opts() });
            let f = f.done();
            m.add_func(0, &f);
            m.export_func(0, "run");
            let out = m.finish(&relax_session::Options::default(), &Binding(builtin));
            assert!(out.stats.failed.is_empty(), "{:?}", out.stats.failed);
            dump(&out.bytes);
            let script = format!("const assert=require('node:assert/strict'); const b=require('node:fs').readFileSync(0); assert(WebAssembly.validate(b)); const x=new WebAssembly.Instance(new WebAssembly.Module(b), {{}}).exports; const shared={shared}; const memory64={memory64}; {assertion}");
            let Some(ok) = node_run(&script, &out.bytes) else { return };
            assert!(ok, "{builtin:?}, memory64={memory64}, shared={shared}");
        }
    }
}

#[test]
fn web_memory_size_builtin() {
    web_builtin(Builtin::MemorySize, 1, "assert.equal(x.run(0n), BigInt(x.memory.buffer.byteLength / 65536));");
}

/// A real module boundary uses JS Numbers for <=32-bit integers and wasm32
/// pointers, BigInts for u64 and memory64 pointers, including C table calls.
#[test]
fn web_c_boundary_numbers_and_bigints() {
    for memory64 in [false, true] {
        let pointer_bytes = if memory64 { 8 } else { 4 };
        let signature = CSig {
            conv: CConv::Host,
            args: vec![CArg::Scalar(Mem::Int(4, false)), CArg::Scalar(Mem::Int(pointer_bytes, false)),
                CArg::Scalar(Mem::Int(pointer_bytes, false)), CArg::Scalar(Mem::Int(8, false)), CArg::Scalar(Mem::F64)],
            ret: None, n_fixed: u32::MAX, ret_narrow: Some(U32), unwinds: false, math: false,
        };
        let mut f = B::new(&[Cls::I, Cls::I, Cls::I, Cls::I, Cls::F64], &[Cls::I]);
        f.f.cabi = Some(Box::new(signature.clone()));
        let result = f.v(Cls::I);
        f.i(Inst::Call(Callee::CHost(Sym::new(1), Box::new(signature.clone())), f.f.params.clone(), vec![result]));
        f.term(Term::Ret(vec![result]));
        let mut indirect = B::new(&[Cls::I, Cls::I, Cls::I, Cls::I, Cls::F64], &[Cls::I]);
        indirect.f.cabi = Some(Box::new(signature.clone()));
        let pointer = indirect.v(Cls::I);
        indirect.i(Inst::FnAddr(pointer, 0));
        let result = indirect.v(Cls::I);
        indirect.i(Inst::Call(Callee::CIndirect(pointer, Box::new(signature)), indirect.f.params.clone(), vec![result]));
        indirect.term(Term::Ret(vec![result]));
        let fs = [f.done(), indirect.done()];
        let (bytes, _) = build(&fs, Options { memory64, ..opts() });
        let script = format!(r#"
            const assert = require('node:assert/strict');
            const bytes = require('node:fs').readFileSync(0);
            assert(WebAssembly.validate(bytes));
            const pointer = {memory64} ? 4294967297n : 4294967295;
            let calls = 0;
            const x = new WebAssembly.Instance(new WebAssembly.Module(bytes), {{env: {{add7(a,b,c,d,e) {{
                assert.equal(a >>> 0, 0xfedcba98);
                assert.equal(b, {memory64} ? pointer : -1);
                assert.equal(c, {memory64} ? pointer : -1);
                assert.equal(d, 0x123456789abcdefn);
                assert.equal(e, 1.25);
                calls++;
                return 0xf1234567;
            }}}}}}).exports;
            for (const f of [x.f0, x.f1]) assert.equal(f(0xfedcba98, pointer, pointer, 0x123456789abcdefn, 1.25) >>> 0, 0xf1234567);
            assert.equal(calls, 2);
        "#);
        let Some(ok) = node_run(&script, &bytes) else { return };
        assert!(ok, "memory64={memory64}");
    }
}
#[test]
fn web_memory_grow_builtin() {
    web_builtin(Builtin::MemoryGrow, 2, "const old=BigInt(x.memory.buffer.byteLength/65536); assert.equal(x.run(0n,1n),old); assert.equal(BigInt(x.memory.buffer.byteLength/65536),old+1n); assert.equal(x.run(0n,0n),old+1n); assert.equal(x.run(0n,-1n),memory64?-1n:4294967295n);");
}

#[test]
fn web_c_boundary_aggregate_indirect() {
    for memory64 in [false, true] {
        let aggregate = CAgg { size: 16, align: 8, fields: vec![(0, Mem::Int(8, false)), (8, Mem::Int(8, false))] };
        let signature = CSig { conv: CConv::Host, args: vec![CArg::Agg(aggregate.clone())], ret: Some(aggregate),
            n_fixed: u32::MAX, ret_narrow: None, unwinds: false, math: false };
        let mut f = B::new(&[Cls::I, Cls::I], &[]);
        f.f.cabi = Some(Box::new(signature.clone()));
        f.i(Inst::Call(Callee::CHost(Sym::new(1), Box::new(signature)), f.f.params.clone(), vec![]));
        f.term(Term::Ret(vec![]));
        let (bytes, _) = build(&[f.done()], Options { memory64, ..opts() });
        let script = format!(r#"
            const assert=require('node:assert/strict');
            const bytes=require('node:fs').readFileSync(0);
            assert(WebAssembly.validate(bytes));
            let x;
            x=new WebAssembly.Instance(new WebAssembly.Module(bytes),{{env:{{add7(out,arg){{
                assert.equal(out,{memory64}?512n:512);
                assert.equal(arg,{memory64}?256n:256);
                const view=new DataView(x.memory.buffer);
                view.setBigUint64(Number(out),view.getBigUint64(Number(arg),true)+7n,true);
                view.setBigUint64(Number(out)+8,view.getBigUint64(Number(arg)+8,true),true);
            }}}}}}).exports;
            const view=new DataView(x.memory.buffer);
            view.setBigUint64(256,123n,true);view.setBigUint64(264,456n,true);
            assert.equal(x.f0({memory64}?512n:512,{memory64}?256n:256),undefined);
            assert.equal(view.getBigUint64(512,true),130n);assert.equal(view.getBigUint64(520,true),456n);
        "#);
        let Some(ok) = node_run(&script, &bytes) else { return };
        assert!(ok, "memory64={memory64}");
    }
}
#[test]
fn web_atomic_notify_builtin() {
    web_builtin(Builtin::AtomicNotify, 2, "assert.equal(x.run(0n,1n),0n);");
}
#[test]
fn web_atomic_wait32_builtin() {
    web_builtin(Builtin::AtomicWait32, 3, "assert.equal(x.run(0n,1n,0n),1n); if(shared) assert.equal(x.run(0n,0n,0n),2n); else assert.throws(()=>x.run(0n,0n,0n),WebAssembly.RuntimeError);");
}
#[test]
fn web_atomic_wait64_builtin() {
    web_builtin(Builtin::AtomicWait64, 3, "assert.equal(x.run(0n,1n,0n),1n); if(shared) assert.equal(x.run(0n,0n,0n),2n); else assert.throws(()=>x.run(0n,0n,0n),WebAssembly.RuntimeError);");
}

// ---------------------------------------------------------------- shared memory (threads)

/// A shared module as the web runtime loads it: the imported shared `env.memory`.
fn threaded(memory64: bool) -> Options {
    Options { memory64, shared_max_pages: Some(65536), import_memory: true, ..opts() }
}

/// The module's sections: (id, body).
fn sections(b: &[u8]) -> Vec<(u8, &[u8])> {
    let mut out = Vec::new();
    let mut p = 8;
    while p < b.len() {
        let id = b[p];
        let (n, w) = leb(&b[p + 1..]);
        p += 1 + w;
        out.push((id, &b[p..p + n as usize]));
        p += n as usize;
    }
    out
}

fn leb(b: &[u8]) -> (u64, usize) {
    let (mut v, mut i) = (0u64, 0);
    loop {
        v |= ((b[i] & 0x7f) as u64) << (7 * i);
        i += 1;
        if b[i - 1] & 0x80 == 0 {
            return (v, i);
        }
    }
}

fn has(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// `fs` exported as "f{k}", no data.
fn build_bare(fs: &[Func], o: Options, link: &dyn Link, tls: Option<(u64, u64)>) -> Vec<u8> {
    let mut m = Module::new(o);
    for (k, f) in fs.iter().enumerate() {
        f.verify().unwrap();
        m.add_func(k as u32, f);
        m.export_func(k as u32, &format!("f{}", k));
    }
    if let Some((size, align)) = tls {
        let base = m.place(size, align);
        m.set_tls_layout(base, size, align);
    }
    let out = m.finish(&relax_session::Options::default(), link);
    assert!(out.stats.failed.is_empty(), "{:?}", out.stats.failed);
    dump(&out.bytes);
    out.bytes
}

/// The data of a shared module is passive: the first instance's start function copies it in,
/// a further instance on the same memory (another thread) keeps what the program changed.
#[test]
fn threaded_module_copies_its_data_once() {
    for memory64 in [false, true] {
        let mut f = B::new(&[], &[Cls::I]);
        let k = f.iconst(5);
        f.term(Term::Ret(vec![k]));
        let f = f.done();
        let mut m = Module::new(threaded(memory64));
        m.add_func(0, &f);
        m.export_func(0, "f0");
        let a = m.place(16, 16) as usize;
        m.data_at(a as u64, b"hello, threads!\0".to_vec());
        let out = m.finish(&relax_session::Options::default(), &L);
        assert!(out.stats.failed.is_empty(), "{:?}", out.stats.failed);
        let b = out.bytes;
        dump(&b);
        let secs = sections(&b);
        let ids: Vec<u8> = secs.iter().map(|s| s.0).collect();
        assert!(!ids.contains(&5), "{ids:?}: the memory is imported");
        assert!(ids.contains(&8) && ids.contains(&12), "{ids:?}: a start function and a data count");
        // env.memory: kind 2, shared, with the 4 GiB maximum (65536 pages)
        let imports = secs.iter().find(|s| s.0 == 2).unwrap().1;
        let at = imports.windows(7).position(|w| w == b"\x06memory").unwrap() + 7;
        assert_eq!(imports[at], 2);
        assert_eq!(imports[at + 1], if memory64 { 0x07 } else { 0x03 });
        let (_, w) = leb(&imports[at + 2..]);
        assert_eq!(leb(&imports[at + 2 + w..]).0, 65536);
        // every data segment passive
        let data = secs.iter().find(|s| s.0 == 11).unwrap().1;
        let (n, mut p) = leb(data);
        for _ in 0..n {
            assert_eq!(data[p], 1, "a passive segment");
            let (len, w) = leb(&data[p + 1..]);
            p += 1 + w + len as usize;
        }
        let mut first = Instance::new(&b).unwrap();
        assert!(first.mem_import && first.shared);
        assert_eq!(&first.mem[a..a + 16], b"hello, threads!\0");
        assert!(first.datas.iter().all(|d| d.is_none()), "segments dropped");
        assert_eq!(first.globals.len(), 5);
        for (name, kind) in [("__tls_base", 3), ("__tls_size", 3), ("__tls_align", 3), ("__wasm_init_tls", 0), ("memory", 2), ("h", 3)] {
            assert_eq!(first.exports.get(name).map(|e| e.0), Some(kind), "{name}");
        }
        assert_eq!(first.call_export("f0", &[]).unwrap(), vec![5]);
        first.mem[a] = b'H';
        let mut second = Instance::with_memory(&b, Some(std::mem::take(&mut first.mem))).unwrap();
        assert_eq!(&second.mem[a..a + 16], b"Hello, threads!\0");
        assert!(second.datas.iter().all(|d| d.is_none()));
        assert_eq!(second.call_export("f0", &[]).unwrap(), vec![5]);
        // the same in a real engine: two instances on one shared memory
        if !memory64 {
            let script = format!(r#"
                const assert=require('node:assert/strict');
                const bytes=require('node:fs').readFileSync(0);
                assert(WebAssembly.validate(bytes));
                const module=new WebAssembly.Module(bytes);
                const memory=new WebAssembly.Memory({{initial:64,maximum:65536,shared:true}});
                const one=new WebAssembly.Instance(module,{{env:{{memory}}}}).exports;
                const view=new Uint8Array(memory.buffer);
                assert.equal(new TextDecoder().decode(view.slice({a},{a}+15)),'hello, threads!');
                view[{a}]=72;
                const two=new WebAssembly.Instance(module,{{env:{{memory}}}}).exports;
                assert.equal(new TextDecoder().decode(new Uint8Array(memory.buffer).slice({a},{a}+15)),'Hello, threads!');
                assert.equal(two.f0(),5n);
                assert.equal(one.__tls_size.value,0);
            "#);
            let Some(ok) = node_run(&script, &b) else { continue };
            assert!(ok);
        }
    }
}

/// Thread-local symbols of a shared module are offsets in the thread's block (`__tls_base`);
/// `__wasm_init_tls` moves a thread to its own block and zeroes it.
#[test]
fn threaded_tls_is_relative_to_the_thread_block() {
    struct TlsL;
    impl Link for TlsL {
        fn sym(&self, id: u32) -> u64 { id as u64 * 8 }
        fn host(&self, _: u32) -> HostBind { HostBind::Trap }
    }
    // f0(v): [tls + 8] += v, the new value; f1: tls + 8; f2: the u8 at tls + 3 (TlsStatic)
    let mut f = B::new(&[Cls::I], &[Cls::I]);
    let p = f.v(Cls::I);
    f.i(Inst::TlsAddr(p, Sym::new(1)));
    let old = f.v(Cls::I);
    f.i(Inst::Load(Mem::Int(8, false), old, p, 0));
    let x = f.p(0);
    let new = f.bin(IOp::Add, I64, old, x);
    f.i(Inst::Store(Mem::Int(8, false), p, 0, new));
    f.term(Term::Ret(vec![new]));
    let mut g = B::new(&[], &[Cls::I]);
    let q = g.v(Cls::I);
    g.i(Inst::TlsAddr(q, Sym::new(1)));
    g.term(Term::Ret(vec![q]));
    let mut h = B::new(&[], &[Cls::I]);
    let r = h.v(Cls::I);
    h.i(Inst::TlsStatic(r, Sym { id: 0, off: 3 }));
    let byte = h.v(Cls::I);
    h.i(Inst::Load(Mem::Int(1, false), byte, r, 0));
    h.term(Term::Ret(vec![byte]));
    let fs = [f.done(), g.done(), h.done()];
    for memory64 in [false, true] {
        for fold_offsets in [false, true] {
            let b = build_bare(&fs, Options { fold_offsets, ..threaded(memory64) }, &TlsL, Some((64, 16)));
            let mut i = Instance::new(&b).unwrap();
            let base = i.globals[2];
            assert_eq!((i.globals[3], i.globals[4]), (64, 16), "__tls_size, __tls_align");
            assert_eq!(i.call_export("f1", &[]).unwrap(), vec![base + 8]);
            assert_eq!(i.call_export("f0", &[5]).unwrap(), vec![5]);
            assert_eq!(i.call_export("f0", &[5]).unwrap(), vec![10]);
            // a worker's block, reused dirty
            let other = i.globals[1] as usize;
            i.mem[other..other + 64].fill(0xAB);
            i.call_export("__wasm_init_tls", &[other as u64]).unwrap();
            assert!(i.mem[other..other + 64].iter().all(|b| *b == 0), "the block zeroed");
            assert_eq!(i.globals[2], other as u64);
            assert_eq!(i.call_export("f1", &[]).unwrap(), vec![other as u64 + 8]);
            assert_eq!(i.call_export("f0", &[7]).unwrap(), vec![7]);
            i.mem[other + 3] = 9;
            assert_eq!(i.call_export("f2", &[]).unwrap(), vec![9]);
            // the main thread's block kept its value
            assert_eq!(u64::from_le_bytes(i.mem[base as usize + 8..base as usize + 16].try_into().unwrap()), 10);
        }
    }
}

/// `v` as an `n`-byte integer extended by `sg`.
fn ext_n(v: u64, n: u8, sg: bool) -> u64 {
    if n == 8 {
        return v;
    }
    let sh = 64 - 8 * n as u32;
    if sg { (((v << sh) as i64) >> sh) as u64 } else { (v << sh) >> sh }
}

fn rmw_model(op: RmwOp, a: u64, b: u64, n: u8) -> u64 {
    let (sa, sb) = (ext_n(a, n, true) as i64, ext_n(b, n, true) as i64);
    let (ua, ub) = (ext_n(a, n, false), ext_n(b, n, false));
    match op {
        RmwOp::Xchg => b,
        RmwOp::Add => a.wrapping_add(b),
        RmwOp::Sub => a.wrapping_sub(b),
        RmwOp::And => a & b,
        RmwOp::Nand => !(a & b),
        RmwOp::Or => a | b,
        RmwOp::Xor => a ^ b,
        RmwOp::Max => if sa > sb { a } else { b },
        RmwOp::Min => if sa < sb { a } else { b },
        RmwOp::UMax => if ua > ub { a } else { b },
        RmwOp::UMin => if ua < ub { a } else { b },
    }
}

const RMW_OPS: [RmwOp; 11] = [RmwOp::Xchg, RmwOp::Add, RmwOp::Sub, RmwOp::And, RmwOp::Nand, RmwOp::Or, RmwOp::Xor, RmwOp::Max, RmwOp::Min, RmwOp::UMax, RmwOp::UMin];
const ATOMIC_VALS: [u64; 6] = [0, 5, (-3i64) as u64, 0x7F, 0x80, 0x8000_0000_7FFF_FF80];

/// f{k}(init, src) -> (old, new) for RMW_OPS[k]: an atomic store of `init` to a frame slot (a
/// narrow source: its i32 form), the op, an atomic load back; f11(init, exp, new) -> (old,
/// after) for a compare-exchange.
fn atomic_fns(n: u8, sg: bool) -> Vec<Func> {
    let m = Mem::Int(n, sg);
    let mut fs: Vec<Func> = RMW_OPS.iter().map(|op| {
        let mut f = B::new(&[Cls::I, Cls::I], &[Cls::I, Cls::I]);
        let s = f.f.slot(8, 8);
        let p = f.v(Cls::I);
        f.i(Inst::SlotAddr(p, s));
        let init = if n < 8 {
            let v = f.v(Cls::I);
            f.i(Inst::Conv(Conv::IntToInt(IntTy { bits: 8 * n, signed: sg }), v, f.f.params[0]));
            v
        } else {
            f.p(0)
        };
        f.i(Inst::AtomicStore(m, AtomOrd::SeqCst, p, init));
        let old = f.v(Cls::I);
        let src = f.p(1);
        f.i(Inst::AtomicRmw(*op, m, AtomOrd::SeqCst, old, p, src));
        let new = f.v(Cls::I);
        f.i(Inst::AtomicLoad(m, AtomOrd::Acquire, new, p));
        f.term(Term::Ret(vec![old, new]));
        f.done()
    }).collect();
    let mut f = B::new(&[Cls::I, Cls::I, Cls::I], &[Cls::I, Cls::I]);
    let s = f.f.slot(8, 8);
    let p = f.v(Cls::I);
    f.i(Inst::SlotAddr(p, s));
    let init = f.p(0);
    f.i(Inst::AtomicStore(m, AtomOrd::Release, p, init));
    let old = f.v(Cls::I);
    let (exp, new) = (f.p(1), f.p(2));
    f.i(Inst::AtomicCas(m, AtomOrd::SeqCst, AtomOrd::Relaxed, old, p, exp, new));
    let after = f.v(Cls::I);
    f.i(Inst::AtomicLoad(m, AtomOrd::SeqCst, after, p));
    f.term(Term::Ret(vec![old, after]));
    fs.push(f.done());
    fs
}

/// The cases of `atomic_fns`: (function, args, expected results), the operands in their
/// canonical (extended) form.
fn atomic_cases(n: u8, sg: bool) -> Vec<(usize, Vec<u64>, Vec<u64>)> {
    let mut out = Vec::new();
    for (k, op) in RMW_OPS.iter().enumerate() {
        // a signed max / min of an unsigned access is no Rust operation
        if matches!(op, RmwOp::Max | RmwOp::Min) && !sg && n < 8 {
            continue;
        }
        for a in ATOMIC_VALS {
            for b in ATOMIC_VALS {
                let (x, s) = (ext_n(a, n, sg), ext_n(b, n, sg));
                out.push((k, vec![x, s], vec![x, ext_n(rmw_model(*op, x, s, n), n, sg)]));
            }
        }
    }
    for a in ATOMIC_VALS {
        let x = ext_n(a, n, sg);
        for (e, new) in [(x, ext_n(0x5A5A, n, sg)), (ext_n(x.wrapping_add(1), n, sg), ext_n(7, n, sg)), (x, ext_n((-2i64) as u64, n, sg))] {
            out.push((RMW_OPS.len(), vec![x, e, new], vec![x, if e == x { new } else { x }]));
        }
    }
    out
}

/// The threads proposal's atomic ops, every width and signedness (narrow results extended,
/// the ops with no single instruction as compare-exchange loops), against a model and the
/// single-thread lowering.
#[test]
fn threaded_atomics_match_the_model() {
    for n in [1u8, 2, 4, 8] {
        for sg in [false, true] {
            let fs = atomic_fns(n, sg);
            let cases = atomic_cases(n, sg);
            for memory64 in [false, true] {
                for shared in [false, true] {
                    let o = if shared { threaded(memory64) } else { Options { memory64, ..opts() } };
                    let b = build_bare(&fs, o, &L, None);
                    let code = sections(&b).into_iter().find(|s| s.0 == 10).unwrap().1;
                    // the i64 compare-exchange of this width (CAS loops and f11) only where shared
                    let cmpxchg = [0xFE, 0x48 + [0, 4, 5, 0, 6, 0, 0, 0, 1][n as usize]];
                    assert_eq!(has(code, &cmpxchg), shared, "n={n} sg={sg} memory64={memory64}");
                    let mut i = inst(&b);
                    for (k, args, want) in &cases {
                        let got = i.call_export(&format!("f{k}"), args).unwrap();
                        assert_eq!(&got, want, "f{k} ({:?}) n={n} sg={sg} shared={shared} memory64={memory64} args={args:#x?}", RMW_OPS.get(*k));
                    }
                }
            }
            // the same in a real engine (wasm32, shared)
            let b = build_bare(&fs, threaded(false), &L, None);
            let calls: String = cases.iter().map(|(k, a, w)| format!("[{k},[{}],[{}]],", a.iter().map(|v| format!("{v}n")).collect::<Vec<_>>().join(","), w.iter().map(|v| format!("{v}n")).collect::<Vec<_>>().join(","))).collect();
            let script = format!(r#"
                const assert=require('node:assert/strict');
                const bytes=require('node:fs').readFileSync(0);
                assert(WebAssembly.validate(bytes));
                const memory=new WebAssembly.Memory({{initial:64,maximum:65536,shared:true}});
                const x=new WebAssembly.Instance(new WebAssembly.Module(bytes),{{env:{{memory}}}}).exports;
                for (const [k,args,want] of [{calls}]) {{
                    const got=x['f'+k](...args).map(v=>BigInt.asUintN(64,v));
                    assert.deepEqual(got,want,'f'+k+' '+args);
                }}
            "#);
            let Some(ok) = node_run(&script, &b) else { continue };
            assert!(ok, "n={n} sg={sg}");
        }
    }
}

/// A volatile access stays a plain one (it may be unaligned or a float); a fence is
/// `atomic.fence` unless compiler-only.
#[test]
fn threaded_volatile_and_fences() {
    // f0(x): an unaligned volatile u32 store and load, an f64 volatile round trip
    let mut f = B::new(&[Cls::I, Cls::F64], &[Cls::I, Cls::F64]);
    let s = f.f.slot(16, 8);
    let p = f.v(Cls::I);
    f.i(Inst::SlotAddr(p, s));
    let q = f.v(Cls::I);
    f.i(Inst::IBinI(IOp::Add, I64, q, p, 1));
    let x = f.p(0);
    f.i(Inst::AtomicStore(Mem::Int(4, false), AtomOrd::Volatile, q, x));
    let y = f.v(Cls::I);
    f.i(Inst::AtomicLoad(Mem::Int(4, false), AtomOrd::Volatile, y, q));
    let d = f.p(1);
    f.i(Inst::AtomicStore(Mem::F64, AtomOrd::Volatile, p, d));
    let e = f.v(Cls::F64);
    f.i(Inst::AtomicLoad(Mem::F64, AtomOrd::Volatile, e, p));
    f.term(Term::Ret(vec![y, e]));
    let fs = [f.done()];
    for memory64 in [false, true] {
        let b = build_bare(&fs, threaded(memory64), &L, None);
        let code = sections(&b).into_iter().find(|s| s.0 == 10).unwrap().1;
        assert!(!has(code, &[0xFE, 0x10]) && !has(code, &[0xFE, 0x17]), "plain accesses");
        let mut i = inst(&b);
        let r = i.call_export("f0", &[0x1234_5678, 2.5f64.to_bits()]).unwrap();
        assert_eq!(r, vec![0x1234_5678, 2.5f64.to_bits()]);
    }
    for (single, fence) in [(false, true), (true, false)] {
        let mut f = B::new(&[], &[]);
        f.i(Inst::Fence(AtomOrd::SeqCst, single));
        f.term(Term::Ret(vec![]));
        let fs = [f.done()];
        for shared in [false, true] {
            let o = if shared { threaded(false) } else { opts() };
            let b = build_bare(&fs, o, &L, None);
            let code = sections(&b).into_iter().find(|s| s.0 == 10).unwrap().1;
            assert_eq!(has(code, &[0xFE, 0x03, 0x00]), fence && shared, "single={single} shared={shared}");
            inst(&b).call_export("f0", &[]).unwrap();
        }
    }
}

/// `memory.atomic.wait64` of a shared module: a different value returns 1, the expected one
/// times out (2).
#[test]
fn threaded_wait64_builtin() {
    struct W;
    impl Link for W {
        fn sym(&self, _: u32) -> u64 { 0 }
        fn host(&self, _: u32) -> HostBind { HostBind::Builtin(Builtin::AtomicWait64) }
    }
    let mut f = B::new(&[Cls::I, Cls::I, Cls::I], &[Cls::I]);
    let r = f.v(Cls::I);
    f.i(Inst::Call(Callee::Host(Sym::new(0)), f.f.params.clone(), vec![r]));
    f.term(Term::Ret(vec![r]));
    let fs = [f.done()];
    for memory64 in [false, true] {
        let b = build_bare(&fs, threaded(memory64), &W, None);
        let mut i = Instance::new(&b).unwrap();
        i.mem[8..16].copy_from_slice(&0x1_0000_0002u64.to_le_bytes());
        assert_eq!(i.call_export("f0", &[8, 2, 0]).unwrap(), vec![1]);
        assert_eq!(i.call_export("f0", &[8, 0x1_0000_0002, 0]).unwrap(), vec![2]);
    }
}
