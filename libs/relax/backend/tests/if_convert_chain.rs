//! if_convert over a multi-key comparison (`(a0, a1, a2) < (b0, b1, b2)`, a derived `Ord`): the
//! levels collapse into one block when every key load it moves above a branch is shown readable
//! there -- a dereferenceable parameter, a read on every path since the last call (or both sides
//! of the byte within a page), or a read the join always makes -- and keeps its branches when it
//! is not (RELAX_OPT=-ifchain turns the whole of it off).
use relax_backend::{passes, regalloc::reachable, rir::*};

const U: IntTy = IntTy { bits: 64, signed: false };

/// What surrounds the chain.
#[derive(Clone)]
struct Shape {
    /// the keys' dereferenceable bytes: (of a, of b)
    deref: (u32, u32),
    /// the entry block, before the chain (given a, b, and a register that is only a copy of b)
    entry: fn(&mut Func, VReg, VReg, VReg) -> Vec<Inst>,
    /// the join, before it stores the result (given a, b, and 2 x 24 bytes of output to copy to)
    join: fn(&mut Func, VReg, VReg, VReg, VReg) -> Vec<Inst>,
    /// the chain reads b through the copy
    through_copy: bool,
    /// the shared exits build their boolean with a select of constants (not yet simplified)
    select_exits: bool,
}

fn nothing(_: &mut Func, _: VReg, _: VReg, _: VReg) -> Vec<Inst> {
    Vec::new()
}
fn no_join(_: &mut Func, _: VReg, _: VReg, _: VReg, _: VReg) -> Vec<Inst> {
    Vec::new()
}
fn shape() -> Shape {
    Shape { deref: (0, 0), entry: nothing, join: no_join, through_copy: false, select_exits: false }
}

fn load(f: &mut Func, base: VReg, off: i32) -> Inst {
    Inst::Load(Mem::Int(8, false), f.vreg(Cls::I), base, off)
}

/// f(a, b, out): out[0] = keys of a below keys of b, as rustc's code for a derived `Ord` reaches
/// the quicksort: two exits are shared by two levels each.
fn chain(s: &Shape) -> Func {
    let mut f = Func::new("chain".into(), 0);
    let [a, b0, out] = [(); 3].map(|_| f.vreg(Cls::I));
    f.params = vec![a, b0, out];
    if s.deref.0 > 0 {
        f.deref.push((a, s.deref.0));
    }
    if s.deref.1 > 0 {
        f.deref.push((b0, s.deref.1));
    }
    let copy = f.vreg(Cls::I);
    let b = if s.through_copy { copy } else { b0 };
    let [x0, y0, x1, y1, x2, y2, c1, e1, c2, e2, c3, t1, t2, r, d1, d2] = [(); 16].map(|_| f.vreg(Cls::I));
    for _ in 0..9 {
        f.block();
    }
    let set = |f: &mut Func, k: usize, insts: Vec<Inst>, term: Term| {
        f.blocks[k].pos = vec![0; insts.len()];
        f.blocks[k].insts = insts;
        f.blocks[k].term = term;
    };
    let key = |d, base, off| Inst::Load(Mem::Int(8, false), d, base, off);
    let [one, zero] = [(); 2].map(|_| f.vreg(Cls::I));
    let exit = |t, c| if s.select_exits { vec![Inst::Sel(t, c, one, zero), Inst::Mov(r, t)] } else { vec![Inst::Mov(t, c), Inst::Mov(r, t)] };
    let mut entry = vec![Inst::Mov(copy, b0), Inst::Iconst(one, 1), Inst::Iconst(zero, 0)];
    entry.extend((s.entry)(&mut f, a, b0, copy));
    set(&mut f, 0, entry, Term::Jump(1));
    set(&mut f, 1, vec![key(x0, a, 0), key(y0, b, 0), Inst::ICmp(Cond::Lt, false, c1, x0, y0)], Term::Branch(c1, 2, 3));
    set(&mut f, 2, exit(t1, c1), Term::Jump(8));
    set(&mut f, 3, vec![key(x2, a, 16), key(y2, b, 16), Inst::ICmp(Cond::Eq, false, e1, x0, y0)], Term::Branch(e1, 4, 2));
    set(&mut f, 4, vec![key(x1, a, 8), key(y1, b, 8), Inst::ICmp(Cond::Lt, false, c2, x1, y1)], Term::Branch(c2, 5, 6));
    set(&mut f, 5, exit(t2, c2), Term::Jump(8));
    set(&mut f, 6, vec![Inst::ICmp(Cond::Eq, false, e2, x1, y1)], Term::Branch(e2, 7, 5));
    set(&mut f, 7, vec![Inst::ICmp(Cond::Lt, false, c3, x2, y2), Inst::Mov(r, c3)], Term::Jump(8));
    let mut join = vec![Inst::IBinI(IOp::Add, U, d1, out, 8), Inst::IBinI(IOp::Add, U, d2, out, 32)];
    join.extend((s.join)(&mut f, a, b, d1, d2));
    join.push(Inst::Store(Mem::Int(8, false), out, 0, r));
    set(&mut f, 8, join, Term::Ret(vec![]));
    f.verify().unwrap();
    f
}

fn branches(f: &Func) -> usize {
    let reach = reachable(f);
    f.blocks.iter().enumerate().filter(|(k, b)| reach[*k] && matches!(b.term, Term::Branch(..))).count()
}

/// The offsets the chain's first block loads: more than 0 only when loads moved up into it.
fn first_loads(f: &Func) -> Vec<i32> {
    let mut at: Vec<i32> = f.blocks[1].insts.iter().filter_map(|i| if let Inst::Load(_, _, _, o) = i { Some(*o) } else { None }).collect();
    at.sort();
    at.dedup();
    at
}

fn convert(s: &Shape) -> Func {
    let mut f = chain(s);
    passes::if_convert(&mut f, true, true);
    f.verify().unwrap();
    f
}

/// Every proof's shape.
fn proven() -> Vec<(&'static str, Shape)> {
    vec![
        ("both keys dereferenceable", Shape { deref: (24, 24), ..shape() }),
        // a shared exit with a temporary of its own: copied under new names
        ("exits that select their boolean", Shape { deref: (24, 24), select_exits: true, ..shape() }),
        // the join always copies both keys, after storing elsewhere (a store unmaps nothing)
        ("the join reads both", Shape {
            join: |_, a, b, d1, d2| vec![Inst::Store(Mem::Int(8, false), d2, 16, a), Inst::Copy(d1, a, 24), Inst::Copy(d2, b, 24)],
            ..shape()
        }),
        // bytes 0 and 16 read before: byte 8 lies between them, on one of their pages
        ("read on both sides before", Shape { entry: |f, a, b, _| vec![load(f, a, 0), load(f, b, 0), load(f, a, 16), load(f, b, 16)], ..shape() }),
        // the quicksort's pivot: read through a register, compared through a copy of it
        ("read through the copy's source", Shape { deref: (24, 0), entry: |f, _, b, _| vec![load(f, b, 0), load(f, b, 16)], through_copy: true, ..shape() }),
        ("read through the copy", Shape { deref: (24, 0), entry: |f, _, _, c| vec![load(f, c, 0), load(f, c, 16)], through_copy: true, ..shape() }),
        // one key by its type, the other by the join: as the sort's pivot and cursor
        ("mixed proofs", Shape { entry: |f, _, b, _| vec![load(f, b, 16)], join: |_, a, _, d1, _| vec![Inst::Copy(d1, a, 24)], ..shape() }),
    ]
}

#[test]
fn a_chain_with_readable_keys_becomes_one_block() {
    for (what, s) in proven() {
        let f = convert(&s);
        assert_eq!(branches(&f), 0, "{what}: no branch is left");
        assert_eq!(first_loads(&f), [0, 8, 16], "{what}: the key loads run in the first block");
        let mut off = chain(&s);
        passes::if_convert(&mut off, true, false);
        assert!(branches(&off) >= 3, "{what}: without chains the levels stay");
        assert_eq!(first_loads(&off), [0], "{what}: without chains no load moves");
    }
}

#[test]
fn a_key_not_shown_readable_is_not_loaded_early() {
    let cases: Vec<(&str, Shape)> = vec![
        // `if !p.is_null() { *p }` and the like: nothing says the bytes exist
        ("no proof", shape()),
        ("only one key dereferenceable", Shape { deref: (24, 0), ..shape() }),
        ("dereferenceable too short", Shape { deref: (24, 16), ..shape() }),
        ("a call after the reads (it may free)", Shape {
            deref: (24, 0),
            entry: |f, _, b, _| vec![load(f, b, 0), load(f, b, 16), Inst::Call(Callee::Fn(0), vec![], vec![])],
            ..shape()
        }),
        ("a fence after the reads (another thread may free)", Shape {
            deref: (24, 0),
            entry: |f, _, b, _| vec![load(f, b, 0), load(f, b, 16), Inst::Fence(AtomOrd::SeqCst, false)],
            ..shape()
        }),
        ("the base changes after the reads", Shape {
            deref: (24, 0),
            entry: |f, _, b, _| vec![load(f, b, 0), load(f, b, 16), Inst::IBinI(IOp::Add, U, b, b, 4096)],
            ..shape()
        }),
        ("reads a page apart", Shape { deref: (24, 0), entry: |f, _, b, _| vec![load(f, b, 0), load(f, b, 4096)], ..shape() }),
        ("read only below", Shape { deref: (24, 0), entry: |f, _, b, _| vec![load(f, b, 0)], ..shape() }),
        ("the join calls before it reads", Shape {
            deref: (24, 0),
            join: |_, _, b, _, d2| vec![Inst::Call(Callee::Fn(0), vec![], vec![]), Inst::Copy(d2, b, 24)],
            ..shape()
        }),
        ("the join changes the base before it reads", Shape {
            deref: (24, 0),
            join: |_, _, b, _, d2| vec![Inst::IBinI(IOp::Add, U, b, b, 64), Inst::Copy(d2, b, 24)],
            ..shape()
        }),
        ("the join reads less than the keys", Shape { deref: (24, 0), join: |_, _, b, _, d2| vec![Inst::Copy(d2, b, 16)], ..shape() }),
    ];
    for (what, s) in cases {
        let f = convert(&s);
        assert!(branches(&f) > 0, "{what}: a branch stays");
        // nothing past the first key of b may be read before its branch
        let b_early = f.blocks[1].insts.iter().any(|i| matches!(i, Inst::Load(_, _, base, 16) if *base == f.params[1]));
        assert!(!b_early, "{what}: b's third key is not loaded before the first compare");
    }
}

/// A branch on a compare with a constant or of a value not loaded is no key comparison, and
/// neither is a chain of equalities alone (`a.0 == b.0 && a.1 == b.1`, a hash key's).
#[test]
fn only_a_lexicographic_comparison_of_loaded_keys_is_a_chain() {
    let readable = Shape { deref: (24, 24), ..shape() };
    for what in ["the first compare with a constant", "the first compare with a parameter", "equalities alone"] {
        let mut f = chain(&readable);
        let a = f.params[0];
        let Inst::ICmp(c, s, d, x, _) = f.blocks[1].insts[2] else { panic!("the first compare") };
        match what {
            "the first compare with a constant" => f.blocks[1].insts[2] = Inst::ICmpI(c, s, d, x, 7),
            "the first compare with a parameter" => f.blocks[1].insts[2] = Inst::ICmp(c, s, d, x, a),
            _ => {
                for b in &mut f.blocks {
                    for i in &mut b.insts {
                        if let Inst::ICmp(cc, ..) = i {
                            *cc = Cond::Eq;
                        }
                    }
                }
            }
        }
        f.verify().unwrap();
        passes::if_convert(&mut f, true, true);
        f.verify().unwrap();
        assert!(matches!(f.blocks[1].term, Term::Branch(..)), "{what}: the first level keeps its branch");
        assert_eq!(first_loads(&f), [0], "{what}: no key moves above it");
    }
}

/// Read on one way into the chain only: not read on every path.
#[test]
fn a_read_on_one_path_only_proves_nothing() {
    let mut f = chain(&Shape { deref: (24, 0), ..shape() });
    let b = f.params[1];
    let (with, without) = (f.block(), f.block());
    for (k, insts) in [(with, vec![load(&mut f, b, 0), load(&mut f, b, 16)]), (without, vec![])] {
        f.blocks[k as usize].pos = vec![0; insts.len()];
        f.blocks[k as usize].insts = insts;
        f.blocks[k as usize].term = Term::Jump(1);
    }
    f.blocks[0].term = Term::Branch(f.params[2], with, without);
    f.verify().unwrap();
    passes::if_convert(&mut f, true, true);
    f.verify().unwrap();
    assert!(!f.blocks[1].insts.iter().any(|i| matches!(i, Inst::Load(_, _, base, 16) if *base == b)), "b's third key stays behind its branch");
}

/// The collapsed code computes the comparison: every order of three small keys, each proof's
/// shape, with chains and without.
#[cfg(any(all(target_arch = "x86_64", unix), all(target_arch = "aarch64", unix)))]
#[test]
fn a_collapsed_chain_compares_as_the_tuples_do() {
    use relax_backend::exec::Code;
    let mut o = relax_session::Options::default();
    o.opt.push("+checkra".into());
    #[cfg(target_arch = "x86_64")]
    {
        o.cpu = relax_backend::x64::detect_cpu(&o);
    }
    for (what, s) in proven() {
        for on in [true, false] {
            let mut f = chain(&s);
            passes::if_convert(&mut f, true, on);
            #[cfg(target_arch = "x86_64")]
            let c = relax_backend::x64::compile(&o, &f, &relax_backend::x64::Env::standalone(true)).unwrap();
            #[cfg(target_arch = "aarch64")]
            let c = relax_backend::arm64::compile(&o, &f, &relax_backend::arm64::Env::standalone(true)).unwrap();
            let code = Code::new(&c.code[..c.text_len as usize]).unwrap();
            // SAFETY: the body reads 24 bytes at each of the first two pointers and writes within
            // the 7 words at the third.
            let run: extern "C" fn(*const u64, *const u64, *mut u64) = unsafe { std::mem::transmute(code.ptr()) };
            let keys = |n: u64| [n % 3, n / 3 % 3, n / 9 % 3].map(|k| [0, 1, u64::MAX][k as usize]);
            for n in 0..729 {
                let (a, b) = (keys(n % 27), keys(n / 27));
                let mut out = [7u64; 7];
                run(a.as_ptr(), b.as_ptr(), out.as_mut_ptr());
                assert_eq!(out[0], (a < b) as u64, "{what}, chains {on}: {a:?} < {b:?}");
            }
        }
    }
}
