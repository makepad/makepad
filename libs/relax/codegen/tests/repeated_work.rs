//! Work a function did already: loads of unchanged memory (`forward_loads`), the same decision on
//! the same value (`repeated_decisions`), and the rest of a function whose list is empty
//! (`early_exits`). Shapes each pass is for and shapes it must leave alone, then random bodies over
//! aliasing memory, all against the RIR evaluator.
use relax_backend::passes::forward_loads;
use relax_backend::rir::*;
use relax_backend::rir_eval::{eval_in, Arg, Env, EvalInput, EvalOutcome, Val};
use relax_codegen::opt::{early_exits, repeated_decisions};
use relax_session::Options;

const U64: IntTy = IntTy { bits: 64, signed: false };
const I8: Mem = Mem::Int(1, false);
const I64: Mem = Mem::Int(8, false);

fn ints(f: &mut Func, n: usize) -> Vec<VReg> {
    (0..n).map(|_| f.vreg(Cls::I)).collect()
}

fn fill(f: &mut Func, b: u32, insts: Vec<Inst>, term: Term) {
    let mut b = f.blocks.at_mut(b as usize);
    b.set_insts(insts, 0);
    b.term = term;
}

fn off(token: &str) -> Options {
    let mut o = Options::default();
    o.opt.push(token.into());
    o
}

/// The callees of the evaluated bodies: `Fn(1)(p, v)` stores v at p, `Fn(2)(p)` returns the word
/// at p.
fn callees() -> [Func; 2] {
    let mut put = Func::new("put".into(), 0);
    let v = ints(&mut put, 2);
    put.set_params(v.clone());
    put.block();
    fill(&mut put, 0, vec![Inst::Store(I64, v[0], 0, v[1])], Term::Ret0);
    let mut get = Func::new("get".into(), 0);
    let v = ints(&mut get, 2);
    get.set_params([v[0]]);
    get.set_rets([Cls::I]);
    get.block();
    fill(&mut get, 0, vec![Inst::Load(I64, v[1], v[0], 0)], Term::Ret1(v[1]));
    [put, get]
}

fn run(f: &Func, input: &EvalInput) -> EvalOutcome {
    let [put, get] = callees();
    eval_in(&Env { funcs: &[(1, &put), (2, &get)], max_steps: 20_000 }, f, input)
}

fn count(f: &Func, what: impl Fn(&Inst) -> bool) -> usize {
    let reach = relax_backend::regalloc::reachable(f);
    f.blocks.iter().zip(reach).filter(|x| x.1).flat_map(|x| x.0.insts).filter(|i| what(i)).count()
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    Nothing,
    /// the loop stores through the pointer parameter
    Elsewhere,
    /// the loop stores into the slot
    Slot,
    /// the slot's address is stored before the loop, and the loop stores through the parameter
    Escaped,
    /// the loop lends the slot to a call that may write it
    Lent,
}

/// `fn(q, n, key)`: `slot = key; loop n times { sum += slot; <step> }; *q = &slot; sum`: the key of
/// a search captured by reference, whose closure is dropped after the loop.
fn search(step: Step) -> Func {
    let mut f = Func::new("search".into(), 0);
    let v = ints(&mut f, 10);
    let [q, n, key, s, i, sum, x, c, back, late] = v[..] else { unreachable!() };
    f.set_params([q, n, key]);
    f.set_rets([Cls::I]);
    let slot = f.slot(8, 8);
    for _ in 0..4 { f.block(); }
    let mut entry = vec![Inst::SlotAddr(s, slot), Inst::Store(I64, s, 0, key), Inst::Iconst(i, 0), Inst::Iconst(sum, 0), Inst::Iconst(back, 0)];
    if step == Step::Escaped { entry.extend([Inst::Store(I64, q, 0, s), Inst::Load(I64, back, q, 0)]); }
    fill(&mut f, 0, entry, Term::Jump(1));
    fill(&mut f, 1, vec![Inst::ICmp(Cond::Lt, false, c, i, n)], Term::Branch(c, 2, 3));
    let mut body = vec![Inst::Load(I64, x, s, 0), Inst::IBin(IOp::Add, U64, sum, sum, x), Inst::IBinI(IOp::Add, U64, i, i, 1)];
    match step {
        Step::Nothing => {}
        Step::Elsewhere => body.push(Inst::Store(I64, q, 8, sum)),
        Step::Slot => body.push(Inst::Store(I64, s, 0, sum)),
        Step::Escaped => body.push(Inst::Store(I64, back, 0, sum)),
        Step::Lent => body.push(f.ops.call(Callee::Fn(1), [s, sum], [])),
    }
    fill(&mut f, 2, body, Term::Jump(1));
    fill(&mut f, 3, vec![Inst::SlotAddr(late, slot), Inst::Store(I64, q, 16, late), Inst::Store(I64, q, 16, sum), Inst::Iconst(late, 0), Inst::Store(I64, q, 0, late)], Term::Ret1(sum));
    f.verify().unwrap();
    f
}

#[test]
fn a_searchs_key_stays_in_its_register() {
    for step in [Step::Nothing, Step::Elsewhere, Step::Slot, Step::Escaped, Step::Lent] {
        let f = search(step);
        let mut g = f.clone();
        let changed = forward_loads(&Options::default(), &mut g);
        g.verify().unwrap();
        // the slot's own store hands its value on as well: only another pointer makes it a load
        let kept = matches!(step, Step::Escaped | Step::Lent);
        // (the address read straight back is a load less in any case)
        assert_eq!(changed, step != Step::Lent, "{step:?}\n{}", g.dump());
        let slot_loads = g.blocks.insts(2).iter().filter(|i| matches!(i, Inst::Load(..))).count();
        assert_eq!(slot_loads, usize::from(kept), "{step:?}\n{}", g.dump());
        for n in 0..4 {
            let input = EvalInput { args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::I(n), Arg::I(7)], bufs: vec![vec![0; 32]], ro: vec![] };
            let want = run(&f, &input);
            assert!(matches!(want, EvalOutcome::Return(..)), "{want:?}");
            assert_eq!(want, run(&g, &input), "{step:?} {n}\n{}", g.dump());
        }
        assert!(!forward_loads(&off("-loadforward"), &mut f.clone()));
    }
}

/// `fn(p: &List) -> u64`: `let end = p.ptr + p.len * 24; for x in ptr..end { a += x }; if a > 0 {
/// *p.out = a }; for x in ptr..end { call }; a`, rotated: the tests in front of both loops compare
/// the same two pointers. `store`: a store between them that an empty list must still make.
fn two_loops(store: bool) -> Func {
    let mut f = Func::new("two_loops".into(), 0);
    let v = ints(&mut f, 20);
    let [p, ptr, len, bytes, end, a, at, c, x, ptr2, len2, bytes2, end2, at2, c2, zero, big, d, e, r] = v[..] else { unreachable!() };
    f.set_params([p]);
    f.set_rets([Cls::I]);
    for _ in 0..8 { f.block(); }
    let list = |ptr, len, bytes, end| vec![Inst::Load(I64, ptr, p, 0), Inst::Load(I64, len, p, 8), Inst::IBinI(IOp::Mul, U64, bytes, len, 24), Inst::IBin(IOp::Add, U64, end, ptr, bytes)];
    let mut entry = vec![Inst::Iconst(a, 0)];
    entry.extend(list(ptr, len, bytes, end));
    entry.extend([Inst::Mov(at, ptr), Inst::ICmp(Cond::Ne, false, c, at, end)]);
    fill(&mut f, 0, entry, Term::Branch(c, 1, 2));
    fill(&mut f, 1, vec![Inst::Load(I64, x, at, 0), Inst::IBin(IOp::Add, U64, a, a, x), Inst::IBinI(IOp::Add, U64, at, at, 24), Inst::ICmp(Cond::Ne, false, d, at, end)], Term::Branch(d, 1, 2));
    fill(&mut f, 2, vec![Inst::Iconst(zero, 0), Inst::ICmp(Cond::Gt, false, big, a, zero)], Term::Branch(big, 3, 4));
    fill(&mut f, 3, vec![Inst::Store(I64, p, 16, a)], Term::Jump(4));
    let mut second = list(ptr2, len2, bytes2, end2);
    if store { second.insert(0, Inst::Store(I64, p, 24, zero)); }
    second.extend([Inst::Mov(at2, ptr2), Inst::ICmp(Cond::Ne, false, c2, at2, end2)]);
    fill(&mut f, 4, second, Term::Branch(c2, 5, 6));
    let call = f.ops.call(Callee::Fn(1), [at2, a], []);
    fill(&mut f, 5, vec![call, Inst::IBinI(IOp::Add, U64, at2, at2, 24), Inst::ICmp(Cond::Ne, false, e, at2, end2)], Term::Branch(e, 5, 6));
    fill(&mut f, 6, vec![], Term::Jump(7));
    fill(&mut f, 7, vec![Inst::Mov(r, a)], Term::Ret1(r));
    f.verify().unwrap();
    f
}

#[test]
fn an_empty_list_returns_at_once() {
    for store in [false, true] {
        let f = two_loops(store);
        let mut g = f.clone();
        assert_eq!(early_exits(&Options::default(), &mut g), !store, "{}", g.dump());
        g.verify().unwrap();
        if !store {
            let Term::Branch(_, _, exit) = g.blocks[0].term else { panic!("{}", g.dump()) };
            let exit = g.blocks.at(exit as usize);
            assert!(matches!(exit.term, any_ret!()) && exit.insts.len() <= 1, "{}", g.dump());
        }
        assert!(!early_exits(&off("-earlyexit"), &mut f.clone()));
        for n in 0..3u8 {
            // the list's words are in the buffer behind its header; the first is its address
            let mut mk = Func::new("mk".into(), 0);
            let v = ints(&mut mk, 5);
            mk.set_params([v[0], v[1]]);
    mk.set_rets([Cls::I]);
            mk.block();
            let call1 = mk.ops.call(Callee::Fn(9), [v[0]], [v[2]]);
            fill(&mut mk, 0, vec![Inst::Store(I64, v[0], 0, v[1]), call1, Inst::Iconst(v[3], 0), Inst::Store(I64, v[0], 0, v[3])], Term::Ret1(v[2]));
            let mut bytes: Vec<u8> = (0..120).map(|k| if k % 8 == 0 { k } else { 0 }).collect();
            bytes[8] = n;
            let input = EvalInput { args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::Buf { buf: 0, off: 32 }], bufs: vec![bytes], ro: vec![] };
            let [put, get] = callees();
            let of = |f: &Func| eval_in(&Env { funcs: &[(1, &put), (2, &get), (9, f)], max_steps: 1000 }, &mk, &input);
            let want = of(&f);
            assert!(matches!(want, EvalOutcome::Return(..)), "{want:?}");
            assert_eq!(want, of(&g), "{n}\n{}", g.dump());
        }
    }
}

/// How `words` differs between its two reads of the enum.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Value {
    Kept,
    /// the enum is handed to a call between them
    Lent,
    /// its tag is stored through its own reference
    Stored,
}

/// `fn(p: &Words, n) -> u64`: `len(p) + sum over n of (len(p) + ptr(p) - p)`, `Words` being
/// `Inline { len: u8 at 1, words at 8 } | Heap { ptr at 16, len at 24 }` with its tag at 0: each
/// read of it is a decision of its own, the one in the loop with the pointer too.
fn words(value: Value) -> Func {
    let mut f = Func::new("words".into(), 0);
    let v = ints(&mut f, 24);
    let [p, n, t1, c1, d1, s1, l1, len1, t2, c2, d2, s2, l2, len2, ptr2, i, sum, more, w, w2, q, over, over2, one] = v[..] else { unreachable!() };
    f.set_params([p, n]);
    f.set_rets([Cls::I]);
    f.mark(p, NOALIAS);
    f.set_deref(p, 32);
    for _ in 0..14 { f.block(); }
    let trap = 13;
    let tag = |t, c| vec![Inst::Load(I8, t, p, 0), Inst::ICmpI(Cond::Eq, false, c, t, 0)];
    fill(&mut f, 0, tag(t1, c1), Term::Branch(c1, 1, 2));
    // an inline length is checked against the words there is room for
    fill(&mut f, 1, vec![Inst::Load(I8, s1, p, 1), Inst::ICmpI(Cond::Le, false, over, s1, 6)], Term::Branch(over, 3, trap));
    fill(&mut f, 2, vec![Inst::ICmpI(Cond::Eq, false, d1, t1, 1)], Term::Branch(d1, 4, trap));
    fill(&mut f, 3, vec![Inst::Mov(len1, s1)], Term::Jump(5));
    fill(&mut f, 4, vec![Inst::Load(I64, l1, p, 24), Inst::Mov(len1, l1)], Term::Jump(5));
    let mut join = vec![Inst::Mov(sum, len1), Inst::Iconst(i, 0), Inst::Iconst(one, 1)];
    match value {
        Value::Kept => {}
        Value::Lent => join.push(f.ops.call(Callee::Fn(1), [p, one], [])),
        Value::Stored => join.push(Inst::Store(I8, p, 0, one)),
    }
    fill(&mut f, 5, join, Term::Jump(6));
    fill(&mut f, 6, vec![Inst::ICmp(Cond::Lt, false, more, i, n)], Term::Branch(more, 7, 12));
    fill(&mut f, 7, tag(t2, c2), Term::Branch(c2, 8, 9));
    fill(&mut f, 8, vec![Inst::Load(I8, s2, p, 1), Inst::ICmpI(Cond::Le, false, over2, s2, 6), Inst::IBinI(IOp::Add, U64, ptr2, p, 8), Inst::Mov(len2, s2)], Term::Branch(over2, 11, trap));
    fill(&mut f, 9, vec![Inst::ICmpI(Cond::Eq, false, d2, t2, 1)], Term::Branch(d2, 10, trap));
    fill(&mut f, 10, vec![Inst::Load(I64, l2, p, 24), Inst::Load(I64, q, p, 16), Inst::Mov(ptr2, q), Inst::Mov(len2, l2)], Term::Jump(11));
    fill(&mut f, 11, vec![Inst::IBin(IOp::Sub, U64, w, ptr2, p), Inst::IBin(IOp::Add, U64, w2, w, len2), Inst::IBin(IOp::Add, U64, sum, sum, w2), Inst::IBinI(IOp::Add, U64, i, i, 1)], Term::Jump(6));
    fill(&mut f, 12, vec![], Term::Ret1(sum));
    f.verify().unwrap();
    f
}

#[test]
fn an_unchanged_enum_is_matched_once() {
    for value in [Value::Kept, Value::Lent, Value::Stored] {
        let f = words(value);
        let mut g = f.clone();
        let changed = repeated_decisions(&Options::default(), &mut g);
        g.verify().unwrap();
        assert_eq!(changed, value == Value::Kept, "{value:?}\n{}", g.dump());
        if changed {
            assert_eq!(count(&g, |i| matches!(i, Inst::Load(I8, _, _, 0))), 1, "{}", g.dump());
        }
        let mut aliased = f.clone();
        aliased.unmark_all(NOALIAS);
        assert!(!repeated_decisions(&Options::default(), &mut aliased), "memory another pointer may write");
        assert!(!repeated_decisions(&off("-redecide"), &mut f.clone()));
        for (tag, short) in [(0, 0), (0, 5), (0, 7), (1, 9), (2, 1)] {
            for n in 0..3 {
                let mut bytes = vec![0u8; 32];
                (bytes[0], bytes[1], bytes[16], bytes[24]) = (tag, short, 99, 3);
                let input = EvalInput { args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::I(n)], bufs: vec![bytes], ro: vec![] };
                assert_eq!(run(&f, &input), run(&g, &input), "{value:?} {tag} {short} {n}\n{}", g.dump());
            }
        }
    }
}

/// A vector written to a local array is read back past a branch, but not kept in a register over a
/// call.
#[test]
fn vectors_are_handed_on_but_not_over_calls() {
    for call in [false, true] {
        let mut f = Func::new("lanes".into(), 0);
        let v = ints(&mut f, 5);
        let (a, b) = (f.vreg(Cls::V128), f.vreg(Cls::V128));
        let [p, c, s, x, y] = v[..] else { unreachable!() };
        f.set_params([p, c]);
    f.set_rets([Cls::I]);
        let slot = f.slot(32, 16);
        for _ in 0..4 { f.block(); }
        fill(&mut f, 0, vec![Inst::SlotAddr(s, slot), Inst::VLoad(a, p, 0), Inst::VStore(s, 16, a)], Term::Branch(c, 1, 2));
        fill(&mut f, 1, vec![Inst::VStore(p, 16, a), Inst::Store(I64, s, 0, c)], Term::Jump(3));
        let middle = if call { vec![f.ops.call(Callee::Fn(1), [p, c], [])] } else { vec![] };
        fill(&mut f, 2, middle, Term::Jump(3));
        fill(&mut f, 3, vec![Inst::VLoad(b, s, 16), Inst::VExtract(x, b, 1), Inst::Load(I64, y, p, 0), Inst::IBin(IOp::Add, U64, x, x, y)], Term::Ret1(x));
        f.verify().unwrap();
        let mut g = f.clone();
        assert_eq!(forward_loads(&Options::default(), &mut g), !call, "{}", g.dump());
        for c in 0..2 {
            let input = EvalInput { args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::I(c)], bufs: vec![(0..32).collect()], ro: vec![] };
            assert_eq!(run(&f, &input), run(&g, &input), "{}", g.dump());
        }
    }
}

/// `fn(p, key)`: a step of a search over big-endian records: `if key < be(p[i].start) { 1 }
/// else if key < be(p[i].end) { 2 } else { 3 }`: the end is loaded past the first test.
#[test]
fn a_records_end_loads_where_it_is_read() {
    let mut f = Func::new("record".into(), 0);
    let v = ints(&mut f, 13);
    let [p, key, a, a2, start, b, b2, end, c, d, one, two, three] = v[..] else { unreachable!() };
    f.set_params([p, key]);
    f.set_rets([Cls::I]);
    for _ in 0..5 { f.block(); }
    let be = |v: VReg, s: VReg, x: VReg, at: i32| [Inst::Load(Mem::Int(2, false), v, p, at), Inst::IBit(BitOp::Bswap, s, v), Inst::IBinI(IOp::Shr, U64, x, s, 48)];
    let mut head = be(a, a2, start, 0).to_vec();
    head.extend(be(b, b2, end, 2));
    head.push(Inst::ICmp(Cond::Lt, false, c, key, start));
    fill(&mut f, 0, head, Term::Branch(c, 1, 2));
    fill(&mut f, 1, vec![Inst::Iconst(one, 1)], Term::Ret1(one));
    fill(&mut f, 2, vec![Inst::ICmp(Cond::Lt, false, d, key, end)], Term::Branch(d, 3, 4));
    fill(&mut f, 3, vec![Inst::Iconst(two, 2)], Term::Ret1(two));
    fill(&mut f, 4, vec![Inst::Iconst(three, 3)], Term::Ret1(three));
    f.verify().unwrap();
    let mut g = f.clone();
    assert!(relax_codegen::opt::sink_loads_to_successor(&mut g));
    g.verify().unwrap();
    assert_eq!((g.blocks.insts(0).len(), g.blocks.insts(2).len()), (4, 4), "{}", g.dump());
    for key in [0, 9, 10, 19, 20, 700] {
        let input = EvalInput { args: vec![Arg::Buf { buf: 0, off: 0 }, Arg::I(key)], bufs: vec![vec![0, 10, 0, 20]], ro: vec![] };
        assert_eq!(run(&f, &input), run(&g, &input), "{key}\n{}", g.dump());
    }
    // the end is stored over in between, or read before the branch too: it stays
    for i in [Inst::Store(Mem::Int(2, false), p, 2, key), Inst::ICmp(Cond::Lt, false, d, end, start)] {
        let mut h = f.clone();
        h.blocks.at_mut(0).push(i, 0);
        let mut k = h.clone();
        assert!(!relax_codegen::opt::sink_loads_to_successor(&mut k), "{}", k.dump());
    }
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 20) % n
    }
    fn pick<T: Copy>(&mut self, x: &[T]) -> T {
        x[self.below(x.len() as u64) as usize]
    }
}

/// Random structured bodies over memory: `a` is a `noalias` parameter; `b` and `c` overlap; two
/// slots, one of which may have its address stored where the other pointers find it.
struct Gen {
    f: Func,
    rng: Rng,
    vars: Vec<VReg>,
    vecs: Vec<VReg>,
    ptrs: [VReg; 3],
    slots: [u32; 2],
    trap: u32,
    out: u32,
    room: u32,
}

impl Gen {
    fn var(&mut self) -> VReg {
        let v = self.vars.clone();
        self.rng.pick(&v)
    }
    fn vec(&mut self) -> VReg {
        let v = self.vecs.clone();
        self.rng.pick(&v)
    }
    /// An address with at least 32 bytes behind it.
    fn base(&mut self, out: &mut Vec<Inst>) -> VReg {
        let r = self.f.vreg(Cls::I);
        match self.rng.below(9) {
            0 | 1 => self.ptrs[0],
            2 => self.ptrs[1],
            3 => self.ptrs[2],
            4 => {
                // one of them, not known which
                out.push(Inst::Sel(r, self.var(), self.ptrs[self.rng.below(2) as usize], self.ptrs[2]));
                r
            }
            // the pointer `b` keeps: `b` itself, or a slot let out
            5 => {
                out.push(Inst::Load(I64, r, self.ptrs[1], 40));
                r
            }
            _ => {
                out.push(Inst::SlotAddr(r, self.slots[self.rng.below(2) as usize]));
                r
            }
        }
    }
    fn place(&mut self) -> (Mem, i32) {
        let n = self.rng.pick(&[1u8, 2, 4, 8, 8, 8]);
        (Mem::Int(n, self.rng.below(3) == 0), self.rng.below(4) as i32 * 8 + if n < 8 { self.rng.below(2) as i32 * n as i32 } else { 0 })
    }
    fn stmt(&mut self, out: &mut Vec<Inst>) {
        let (d, x, y) = (self.var(), self.var(), self.var());
        match self.rng.below(22) {
            0..=8 => {
                let b = self.base(out);
                let (m, at) = self.place();
                out.push(Inst::Load(m, d, b, at));
            }
            9..=11 => {
                let b = self.base(out);
                let (m, at) = self.place();
                out.push(Inst::Store(m, b, at, x));
            }
            12 => {
                let (b, i) = (self.base(out), self.f.vreg(Cls::I));
                out.extend([Inst::IBinI(IOp::And, U64, i, x, 3), Inst::StoreX(I64, b, i, 3, 0, y)]);
            }
            13 => {
                let (b, v) = (self.base(out), self.vec());
                out.push(Inst::VLoad(v, b, self.rng.pick(&[0, 8, 16])));
            }
            14 => {
                let (b, v) = (self.base(out), self.vec());
                out.push(Inst::VStore(b, self.rng.pick(&[0, 8, 16]), v));
            }
            15 => out.push(Inst::VExtract(d, self.vec(), self.rng.below(4) as u8)),
            16 => {
                let (a, b) = (self.base(out), self.base(out));
                let (a2, b2) = (self.f.vreg(Cls::I), self.f.vreg(Cls::I));
                out.extend([Inst::IBinI(IOp::Add, U64, a2, a, 16), Inst::Mov(b2, b), Inst::Copy(a2, b2, self.rng.pick(&[0, 8, 16]))]);
            }
            17 => {
                let b = self.base(out);
                out.push(self.f.ops.call(Callee::Fn(1), [b, x], []));
            }
            18 => {
                let b = self.base(out);
                out.push(self.f.ops.call(Callee::Fn(2), [b], [d]));
            }
            19 if self.rng.below(3) == 0 => {
                let s = self.f.vreg(Cls::I);
                out.extend([Inst::SlotAddr(s, self.slots[0]), Inst::Store(I64, self.ptrs[1], 40, s)]);
            }
            _ => out.push(Inst::IBin(self.rng.pick(&[IOp::Add, IOp::Xor, IOp::Sub, IOp::And]), U64, d, x, y)),
        }
    }
    fn straight(&mut self, next: Term) -> u32 {
        let mut out = Vec::new();
        for _ in 0..1 + self.rng.below(4) { self.stmt(&mut out); }
        let b = self.f.block();
        fill(&mut self.f, b, out, next);
        b
    }
    /// `match a { Inline { len } | Heap { len } }` for the length alone or with the words' address.
    fn decide(&mut self, next: u32) -> u32 {
        let a = self.ptrs[0];
        let (t, c, d, s, r) = (self.f.vreg(Cls::I), self.f.vreg(Cls::I), self.f.vreg(Cls::I), self.f.vreg(Cls::I), self.f.vreg(Cls::I));
        let (len, with, sum) = (self.f.vreg(Cls::I), self.rng.below(2) == 0, self.var());
        let b: Vec<u32> = (0..5).map(|_| self.f.block()).collect();
        let mut head = Vec::new();
        if self.rng.below(3) == 0 { self.stmt(&mut head); }
        head.extend([Inst::Load(I8, t, a, 0), Inst::ICmpI(Cond::Eq, false, c, t, 0)]);
        fill(&mut self.f, b[0], head, Term::Branch(c, b[1], b[2]));
        let mut inline = vec![Inst::Load(I8, s, a, 1), Inst::Mov(len, s)];
        if with { inline.push(Inst::IBinI(IOp::Add, U64, r, a, 8)); }
        fill(&mut self.f, b[1], inline, Term::Jump(b[4]));
        fill(&mut self.f, b[2], vec![Inst::ICmpI(Cond::Eq, false, d, t, 1)], Term::Branch(d, b[3], self.trap));
        let mut heap = vec![Inst::Load(I64, len, a, 24)];
        if with { heap.push(Inst::Load(I64, r, a, 16)); }
        fill(&mut self.f, b[3], heap, Term::Jump(b[4]));
        let mut join = vec![Inst::IBin(IOp::Add, U64, sum, sum, len)];
        if with { join.extend([Inst::IBin(IOp::Sub, U64, r, r, a), Inst::IBin(IOp::Xor, U64, sum, sum, r)]); }
        fill(&mut self.f, b[4], join, Term::Jump(next));
        b[0]
    }
    fn list(&mut self, to: u32) -> u32 {
        let v = ints(&mut self.f, 5);
        let [len, end, at, c, d] = v[..] else { unreachable!() };
        let (head, latch) = (self.f.block(), self.f.block());
        let inner = self.body(latch, 1);
        let a = self.ptrs[0];
        fill(&mut self.f, head, vec![Inst::Load(I8, len, a, 2), Inst::IBinI(IOp::Shl, U64, len, len, 3), Inst::IBin(IOp::Add, U64, end, a, len), Inst::Mov(at, a), Inst::ICmp(Cond::Ne, false, c, at, end)], Term::Branch(c, inner, to));
        fill(&mut self.f, latch, vec![Inst::IBinI(IOp::Add, U64, at, at, 8), Inst::ICmp(Cond::Ne, false, d, at, end)], Term::Branch(d, inner, to));
        head
    }
    /// A block that runs `n` statements' worth of body and goes on to `next`.
    fn body(&mut self, next: u32, n: u64) -> u32 {
        let mut to = next;
        for _ in 0..1 + self.rng.below(n) {
            if self.room == 0 { break; }
            self.room -= 1;
            to = match self.rng.below(12) {
                0..=2 => self.straight(Term::Jump(to)),
                3..=5 => self.decide(to),
                6 | 7 => {
                    let (t, e, c, x) = (self.body(to, 2), self.body(to, 2), self.f.vreg(Cls::I), self.var());
                    let (k, b) = (self.rng.below(4) as i64, self.f.block());
                    fill(&mut self.f, b, vec![Inst::ICmpI(self.rng.pick(&[Cond::Eq, Cond::Ne, Cond::Gt]), false, c, x, k)], Term::Branch(c, t, e));
                    b
                }
                // a few rounds
                8 | 9 => {
                    let (i, c) = (self.f.vreg(Cls::I), self.f.vreg(Cls::I));
                    let (head, latch, pre) = (self.f.block(), self.f.block(), self.f.block());
                    let inner = self.body(latch, 3);
                    fill(&mut self.f, head, vec![Inst::ICmpI(Cond::Lt, false, c, i, 1 + self.rng.below(3) as i64)], Term::Branch(c, inner, to));
                    fill(&mut self.f, latch, vec![Inst::IBinI(IOp::Add, U64, i, i, 1)], Term::Jump(head));
                    fill(&mut self.f, pre, vec![Inst::Iconst(i, 0)], Term::Jump(head));
                    pre
                }
                // over a list of `len` words from the start of `a`, tested before the loop and at its end
                10 => {
                    let second = if self.rng.below(2) == 0 { self.list(to) } else { to };
                    self.list(second)
                }
                _ => {
                    let (c, x, b) = (self.f.vreg(Cls::I), self.var(), self.f.block());
                    fill(&mut self.f, b, vec![Inst::ICmpI(Cond::Eq, false, c, x, 0)], Term::Branch(c, self.out, to));
                    b
                }
            };
        }
        to
    }
}

fn random_body(seed: u64) -> Func {
    let mut f = Func::new(format!("random_{seed}"), 0);
    let ptrs: [VReg; 3] = std::array::from_fn(|_| f.vreg(Cls::I));
    let vars = ints(&mut f, 4);
    let vecs = vec![f.vreg(Cls::V128), f.vreg(Cls::V128)];
    f.set_params(ptrs.iter().chain(&vars).copied().collect::<Vec<_>>());
    f.set_rets([Cls::I]);
    f.mark(ptrs[0], NOALIAS);
    f.set_deref(ptrs[0], 48);
    let slots = [f.slot(32, 16), f.slot(32, 16)];
    let (entry, done, trap, out) = (f.block(), f.block(), f.block(), f.block());
    let h = f.vreg(Cls::I);
    let mut mix = vec![Inst::Iconst(h, 1)];
    for &v in &vars { mix.extend([Inst::IBinI(IOp::Mul, U64, h, h, 1_000_003), Inst::IBin(IOp::Xor, U64, h, h, v)]); }
    if seed % 2 == 0 { mix = vec![Inst::Mov(h, vars[0])]; }
    fill(&mut f, done, mix, Term::Ret1(h));
    fill(&mut f, out, vec![], Term::Ret1(vars[1]));
    let mut g = Gen { f, rng: Rng(seed.wrapping_mul(0x2545_f491_4f6c_dd1d) | 1), vars, vecs, ptrs, slots, trap, out, room: 12 };
    let first = g.body(done, 7);
    let mut start = vec![Inst::Store(I64, ptrs[1], 40, ptrs[1])];
    for (k, &s) in slots.iter().enumerate() {
        let r = g.f.vreg(Cls::I);
        start.extend([Inst::SlotAddr(r, s), Inst::Copy(r, ptrs[k], 32)]);
    }
    start.extend([Inst::VLoad(g.vecs[0], ptrs[1], 0), Inst::VLoad(g.vecs[1], ptrs[2], 0)]);
    fill(&mut g.f, entry, start, Term::Jump(first));
    g.f.verify().unwrap();
    g.f
}

/// Results count, and the bytes of the caller's buffers but the kept pointer's.
fn seen(o: EvalOutcome) -> Option<(Vec<Val>, Vec<Vec<u8>>)> {
    match o {
        EvalOutcome::Return(v, mut m) => {
            m.bufs[1][40..48].fill(0);
            Some((v, m.bufs))
        }
        _ => None,
    }
}

/// `FUZZ_N=<count>` and `FUZZ_SEED=<first>` run more of them.
#[test]
fn random_bodies_keep_every_result() {
    let env = |k: &str, or: u64| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(or);
    let (count, first) = (env("FUZZ_N", 600), env("FUZZ_SEED", 1));
    let o = Options::default();
    type Pass = fn(&Options, &mut Func) -> bool;
    let passes: [(&str, Pass); 3] = [("forward_loads", forward_loads), ("repeated_decisions", repeated_decisions), ("early_exits", early_exits)];
    let (mut did, mut ran) = ([0u64; 3], 0);
    for seed in first..first + count {
        let f = random_body(seed);
        let mut rng = Rng(seed ^ 0x9e37_79b9_7f4a_7c15);
        let inputs: Vec<EvalInput> = (0..8).map(|_| {
            let mut bufs: Vec<Vec<u8>> = [48, 80].iter().map(|&n| (0..n).map(|k| if k % 8 == 0 { rng.below(4) as u8 } else { 0 }).collect()).collect();
            (bufs[0][0], bufs[0][1], bufs[0][2]) = (rng.below(2) as u8, rng.below(5) as u8, rng.below(4) as u8);
            let mut args = vec![Arg::Buf { buf: 0, off: 0 }, Arg::Buf { buf: 1, off: 0 }, Arg::Buf { buf: 1, off: rng.pick(&[0, 8, 48]) }];
            args.extend((0..4).map(|_| Arg::I(rng.below(4))));
            EvalInput { args, bufs, ro: vec![] }
        }).collect();
        let want: Vec<_> = inputs.iter().map(|i| run(&f, i)).collect();
        ran += want.iter().filter(|w| matches!(w, EvalOutcome::Return(..))).count() as u64;
        let check = |g: &Func, what: &str| {
            g.verify().unwrap_or_else(|e| panic!("seed {seed} {what}: {e:?}\n{}\n{}", f.dump(), g.dump()));
            for (i, w) in inputs.iter().zip(&want) {
                // (undefined behaviour and running out of steps promise nothing)
                let same = match w {
                    EvalOutcome::Return(..) => seen(w.clone()) == seen(run(g, i)),
                    EvalOutcome::Trap(_) => *w == run(g, i),
                    _ => true,
                };
                assert!(same, "seed {seed} {what} on {:?}\n{:?}\n{:?}\n{}\n{}", i, w, run(g, i), f.dump(), g.dump());
            }
        };
        let mut all = f.clone();
        for (k, (name, pass)) in passes.iter().enumerate() {
            let mut g = f.clone();
            if pass(&o, &mut g) {
                did[k] += 1;
                check(&g, name);
            }
            if pass(&o, &mut all) { check(&all, "all"); }
        }
        if relax_codegen::opt::sink_loads_to_successor(&mut all) { check(&all, "sink_loads_to_successor"); }
    }
    // each pass does something in these bodies, and most of them run to their end
    assert!(count < 600 || did.iter().all(|&n| n >= 10) && ran > 2 * count, "of {count}: {did:?}, {ran} runs returned");
}
