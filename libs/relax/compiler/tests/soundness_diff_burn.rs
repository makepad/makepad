// Differential soundness burn: corners of Rust's semantics whose results must equal rustc's
// (`rustc --edition 2021 -O --test`). Every expected value is what rustc 1.100 produces:
// 1. drop order, temporaries, early exits and unwinding;
// 2. patterns: slices, ranges, guards, `@`, binding modes, niches and discriminants;
// 3. closures: captures, `Fn*` kinds, fn pointers, trait objects;
// 4. trait dispatch: method probing, supertraits, defaults, associated items, vtables, Deref;
// 5. visibility, re-exports, glob shadowing, macro-made items;
// 6. integers, shifts, casts, floats, argument and return passing, tight loops;
// 7. const generics, const evaluation, zero-sized types;
// 8. interior mutability, atomics, threads, aliasing through split borrows;
// 9. evaluation order, 128-bit integers, formatting, strings, raw memory, collections.
use std::cell::{Cell, RefCell};
use std::hint::black_box as bb;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};

thread_local! { static LOG: RefCell<Vec<i32>> = const { RefCell::new(Vec::new()) }; }
fn log(v: i32) { LOG.with(|l| l.borrow_mut().push(v)); }
fn take() -> Vec<i32> { LOG.with(|l| std::mem::take(&mut *l.borrow_mut())) }
/// Logs its number when it drops.
struct D(i32);
impl Drop for D { fn drop(&mut self) { log(self.0); } }
/// Logs `-v` when it is made.
fn mk(v: i32) -> D { log(-v); D(v) }
fn boom() -> D { resume_unwind(Box::new(7i32)) }

// ---------------------------------------------------------------------------------------------
// 1. Drop order
// ---------------------------------------------------------------------------------------------

struct Abc { a: D, b: D, c: D }
struct Outer { inner: Abc, tail: D }
impl Drop for Outer { fn drop(&mut self) { log(100); } }
struct Pair { a: D, b: D }

#[test]
fn drop_fields_in_declaration_order() {
    take();
    // built in another order than declared: drops follow the declaration
    let abc = Abc { c: D(3), a: D(1), b: D(2) };
    assert_eq!((abc.a.0, abc.b.0, abc.c.0), (1, 2, 3));
    drop(abc);
    assert_eq!(take(), [1, 2, 3]);
    drop((D(1), D(2), D(3)));
    assert_eq!(take(), [1, 2, 3]);
    drop([D(4), D(5), D(6)]);
    assert_eq!(take(), [4, 5, 6]);
    // the type's own Drop runs first, then its fields
    let o = Outer { tail: D(9), inner: Abc { a: D(1), b: D(2), c: D(3) } };
    assert_eq!(o.inner.a.0 + o.tail.0, 10);
    drop(o);
    assert_eq!(take(), [100, 1, 2, 3, 9]);
    drop(vec![D(1), D(2)]);
    assert_eq!(take(), [1, 2]);
    drop(Box::new((D(7), Box::new(D(8)))));
    assert_eq!(take(), [7, 8]);
    enum E { V(D, D), W { y: D, x: D } }
    for e in [E::V(D(1), D(2)), E::W { x: D(3), y: D(4) }] {
        match &e { E::V(a, b) => log(a.0 * 10 + b.0), E::W { x, y } => log(x.0 * 10 + y.0) }
    }
    assert_eq!(take(), [12, 1, 2, 34, 4, 3]);
}

#[test]
fn drop_locals_reverse_and_shadowing() {
    take();
    {
        let _a = D(1);
        let _b = D(2);
        let _a = D(3); // shadowing does not drop the first `_a`
        log(0);
    }
    assert_eq!(take(), [0, 3, 2, 1]);
    {
        let _ = D(1); // dropped at once
        let _x = D(2);
        _ = D(3); // dropped at once
        let (_p, _) = (D(4), D(5)); // the unbound half drops with the statement
        log(0);
    }
    assert_eq!(take(), [1, 3, 5, 0, 4, 2]);
    {
        let mut x = D(1);
        log(x.0 - 1);
        x = D(2); // the old value drops once the new one is built
        log(x.0 * 10);
    }
    assert_eq!(take(), [0, 1, 20, 2]);
    {
        let x;
        let _y = D(1);
        x = D(2); // declared first, so dropped last
        log(x.0 * 10);
    }
    assert_eq!(take(), [20, 1, 2]);
}

#[test]
fn drop_temporaries_and_extension() {
    take();
    {
        let r = &D(1); // extended to the block
        let n = D(2).0; // dropped at the end of the statement
        let t = &(D(3), 5).1; // extended through the field projection
        let w = Some(&D(4)).is_some(); // a method call's argument is not extended
        log(0);
        assert_eq!((r.0, n, *t, w), (1, 2, 5, true));
    }
    assert_eq!(take(), [2, 4, 0, 3, 1]);
    {
        let s = mk(1).0 + mk(2).0; // both live to the end of the statement
        log(s);
    }
    assert_eq!(take(), [-1, -2, 2, 1, 3]);
    {
        let v = [&D(1), &D(2)]; // extended through the array
        let x = { let _g = D(3); &D(4) }.0; // a block's tail temporary outlives the block's locals
        log(v[0].0 + v[1].0 + x);
    }
    assert_eq!(take(), [3, 4, 7, 2, 1]);
}

fn tail_temporary() -> i32 { let _a = D(1); mk(2).0 }

#[test]
fn drop_tail_expression_temporaries() {
    take();
    // edition 2021: a tail expression's temporaries drop after the block's locals
    assert_eq!(tail_temporary(), 2);
    assert_eq!(take(), [-2, 1, 2]);
    let x = { let _a = D(3); mk(4).0 };
    assert_eq!((x, take()), (4, vec![-4, 3, 4]));
    let c = || { let _a = D(5); mk(6).0 * 2 };
    assert_eq!((c(), take()), (12, vec![-6, 5, 6]));
}

#[test]
fn drop_match_scrutinee_and_bindings() {
    take();
    match mk(1).0 { n => log(n * 10) }
    log(0);
    assert_eq!(take(), [-1, 10, 1, 0]);
    match (mk(2), mk(3)) { (a, _) => { log(a.0 * 10); } }
    assert_eq!(take(), [-2, -3, 20, 2, 3]);
    let o = Some(mk(4));
    match o {
        Some(ref d) if d.0 > 9 => log(99),
        Some(d) => { log(40); drop(d); log(41) }
        None => {}
    }
    assert_eq!(take(), [-4, 40, 4, 41]);
    match &Some(mk(5)) { Some(d) => log(d.0 * 10), None => {} }
    log(0);
    assert_eq!(take(), [-5, 50, 5, 0]);
}

#[test]
fn drop_partial_moves_and_flags() {
    take();
    {
        let mut p = Pair { a: D(1), b: D(2) };
        drop(p.a);
        log(0);
        p.a = D(3); // initialised again: the whole value is live
        log(p.b.0 * 10);
    }
    assert_eq!(take(), [1, 0, 20, 3, 2]);
    {
        let p = Pair { a: D(1), b: D(2) };
        let _moved = p.b;
        let _late = D(3);
    }
    assert_eq!(take(), [3, 2, 1]);
    for flag in [true, false] {
        let d = D(7);
        if bb(flag) { drop(d); }
        log(0);
    }
    assert_eq!(take(), [7, 0, 0, 7]);
    {
        let base = Pair { a: D(1), b: D(2) };
        let _n = Pair { a: D(3), ..base }; // moves `base.b` only
        log(0);
    }
    assert_eq!(take(), [0, 3, 2, 1]);
    {
        // moved out in one loop turn, live in the others
        let mut slot = Some(D(1));
        for i in 0..3 {
            if i == 1 { drop(slot.take()); log(0); }
            if slot.is_none() { slot = Some(D(10 + i)); }
        }
    }
    assert_eq!(take(), [1, 0, 11]);
}

fn opt(v: i32) -> Option<D> { Some(D(v)) }

#[test]
fn drop_if_let_while_let_for() {
    take();
    // edition 2021: the scrutinee's temporaries live to the end of the whole `if let ... else`
    if let Some(n) = opt(1).as_ref().map(|d| d.0) { log(n * 10) } else { log(-1) }
    assert_eq!(take(), [10, 1]);
    if let None = opt(2).as_ref() { log(-1) } else { log(20) }
    assert_eq!(take(), [20, 2]);
    let mut stack = vec![D(1), D(2), D(3)];
    while let Some(d) = stack.pop() {
        if d.0 == 2 { break; }
        log(d.0 * 10);
    }
    assert_eq!(take(), [30, 3, 2]);
    drop(stack);
    assert_eq!(take(), [1]);
    for d in vec![D(1), D(2), D(3)] {
        if d.0 == 2 { break; }
        log(0);
    }
    assert_eq!(take(), [0, 1, 2, 3]);
    for (i, d) in [D(5), D(6)].iter().enumerate() { log(d.0 + i as i32 * 100); }
    assert_eq!(take(), [5, 106, 5, 6]);
    let mut it = vec![D(1), D(2)].into_iter();
    let first = it.next();
    drop(it);
    log(0);
    drop(first);
    assert_eq!(take(), [2, 0, 1]);
}

fn check(n: i32) -> Result<i32, i32> { if n == 1 { Err(-5) } else { Ok(n) } }
fn early(n: i32) -> Result<i32, i32> {
    let _a = D(1);
    let v = check(n)?;
    let _b = D(2);
    if n == 2 { return Ok(-1); }
    let r = 'blk: {
        let _c = D(3);
        if n == 3 { break 'blk 30; }
        log(0);
        40
    };
    Ok(v + r)
}

#[test]
fn drop_on_early_exits() {
    take();
    assert_eq!((early(1), take()), (Err(-5), vec![1]));
    assert_eq!((early(2), take()), (Ok(-1), vec![2, 1]));
    assert_eq!((early(3), take()), (Ok(33), vec![3, 2, 1]));
    assert_eq!((early(4), take()), (Ok(44), vec![0, 3, 2, 1]));
    let mut i = 1;
    let found = loop {
        let d = D(i);
        i += 1;
        if d.0 < 3 { continue; }
        break d.0 * 2;
    };
    assert_eq!((found, take()), (6, vec![1, 2, 3]));
    let r = 'outer: loop {
        let _o = D(10);
        for j in 0.. {
            let _i = D(j);
            if j == 1 { break 'outer j + 5; }
        }
    };
    assert_eq!((r, take()), (6, vec![0, 1, 10]));
}

#[test]
fn drop_on_unwind() {
    take();
    let r = catch_unwind(|| {
        let _a = D(1);
        let _b = D(2);
        let _p = Pair { a: D(3), b: boom() };
    });
    assert_eq!(*r.unwrap_err().downcast::<i32>().unwrap(), 7);
    assert_eq!(take(), [3, 2, 1]);
    // a half-built array: its elements drop newest first
    let r = catch_unwind(|| { let _v = [D(1), D(2), boom()]; });
    assert!(r.is_err());
    assert_eq!(take(), [2, 1]);
    let mut v = vec![D(1), D(2), D(3)];
    let r = catch_unwind(AssertUnwindSafe(|| {
        let _x = v.remove(1);
        let _g = D(9);
        boom();
    }));
    assert!(r.is_err());
    assert_eq!(take(), [9, 2]);
    drop(v);
    assert_eq!(take(), [1, 3]);
    // a destructor that unwinds: the value's other fields still drop
    struct Bomb;
    impl Drop for Bomb { fn drop(&mut self) { log(50); resume_unwind(Box::new(1u8)) } }
    let r = catch_unwind(|| { let _t = (D(1), Bomb, D(2)); });
    assert_eq!(*r.unwrap_err().downcast::<u8>().unwrap(), 1);
    assert_eq!(take(), [1, 50, 2]);
    // arguments already evaluated drop when a later one unwinds
    fn two(_a: D, _b: D) {}
    assert!(catch_unwind(|| two(D(1), boom())).is_err());
    assert_eq!(take(), [1]);
}

fn params(_a: D, _b: D) { let _c = D(3); log(0); }

#[test]
fn drop_params_and_captures() {
    take();
    params(D(1), D(2));
    assert_eq!(take(), [0, 3, 2, 1]);
    {
        let (a, b) = (D(1), D(2));
        let c = move || b.0 + a.0;
        log(0);
        assert_eq!(c(), 3);
        log(9);
    }
    // edition 2021 captures the `i32` fields by copy, so `a` and `b` stay with the block
    assert_eq!(take(), [0, 9, 2, 1]);
    {
        let d = D(5);
        let f: Box<dyn FnOnce() -> i32> = Box::new(move || { let d = d; log(0); d.0 });
        log(1);
        assert_eq!(f(), 5);
        log(2);
    }
    assert_eq!(take(), [1, 0, 5, 2]);
    {
        let p = Pair { a: D(1), b: D(2) };
        let c = move || { let _r = &p.a; }; // moves `p.a` alone
        log(0);
        c();
        drop(c);
        log(9);
        assert_eq!(p.b.0, 2);
    }
    assert_eq!(take(), [0, 1, 9, 2]);
}

#[test]
fn drop_in_containers_and_wrappers() {
    take();
    use std::mem::ManuallyDrop;
    use std::rc::Rc;
    let mut v: Vec<D> = (1..=5).map(D).collect();
    v.truncate(4);
    assert_eq!(take(), [5]);
    v.retain(|d| d.0 % 2 == 0);
    assert_eq!(take(), [1, 3]);
    drop(v.drain(..1));
    assert_eq!(take(), [2]);
    v.clear();
    assert_eq!(take(), [4]);
    let mut o = Some(D(1));
    let old = o.replace(D(2));
    log(0);
    drop(old);
    assert_eq!(take(), [0, 1]);
    o.take();
    assert_eq!(take(), [2]);
    let rc = Rc::new(D(3));
    let rc2 = rc.clone();
    drop(rc);
    log(0);
    drop(rc2);
    assert_eq!(take(), [0, 3]);
    std::mem::forget(D(4));
    let m = ManuallyDrop::new(D(5));
    assert_eq!(take(), []);
    drop(ManuallyDrop::into_inner(m));
    assert_eq!(take(), [5]);
    let b: Box<dyn std::any::Any> = Box::new(D(6));
    drop(b);
    assert_eq!(take(), [6]);
    let mut slot = D(7);
    let old = std::mem::replace(&mut slot, D(8));
    log(0);
    drop(old);
    drop(slot);
    assert_eq!(take(), [0, 7, 8]);
}

const CONST_D: D = D(77);
fn return_temporaries() -> i32 { let _l = D(1); return mk(2).0 + mk(3).0; }
fn second_by_value(_a: &D, _b: D, c: i32) -> i32 { log(c); c }

#[test]
fn drop_condition_and_operand_temporaries() {
    take();
    if mk(1).0 == 1 { log(0); }
    assert_eq!(take(), [-1, 1, 0]); // a condition's temporaries drop before the block runs
    if mk(1).0 == 2 { log(0); } else { log(9); }
    assert_eq!(take(), [-1, 1, 9]);
    let mut n = 0;
    while mk(n).0 < 2 { log(100 + n); n += 1; }
    assert_eq!(take(), [0, 0, 100, -1, 1, 101, -2, 2]);
    match mk(1).0 { x if mk(2).0 == x => log(0), x if mk(3).0 == x + 2 => log(10), _ => log(20) }
    assert_eq!(take(), [-1, -2, 2, -3, 3, 10, 1]);
    let _ = mk(1).0 == 1 && mk(2).0 == 9 || mk(3).0 == 3;
    assert_eq!(take(), [-1, 1, -2, 2, -3, 3]);
    let r = second_by_value(&mk(1), mk(2), mk(3).0);
    assert_eq!((r, take()), (3, vec![-1, -2, -3, 3, 2, 3, 1]));
    let Some(x) = Some(mk(1).0 + 1) else { panic!() };
    log(x);
    assert_eq!(take(), [-1, 1, 2]);
    assert_eq!((return_temporaries(), take()), (5, vec![-2, -3, 3, 2, 1]));
    let v = [10, 20, 30];
    let e = v[mk(1).0 as usize] + v[mk(2).0 as usize];
    log(e);
    assert_eq!(take(), [-1, -2, 2, 1, 50]);
    let l = loop { let _g = D(5); break mk(6).0; };
    log(l);
    assert_eq!(take(), [-6, 6, 5, 6]);
    { let t = (mk(1), mk(2)).1; log(0); drop(t); }
    assert_eq!(take(), [-1, -2, 1, 0, 2]);
    { let _x = (mk(1), mk(2)).0 .0; log(0); }
    assert_eq!(take(), [-1, -2, 1, 2, 0]);
    { let s = Pair { a: mk(1), b: mk(2) }.b; log(0); drop(s); }
    assert_eq!(take(), [-1, -2, 1, 0, 2]);
    { let _a = CONST_D; let _ = CONST_D; log(0); let b = &CONST_D; log(b.0); } // each use of a const is a new value
    assert_eq!(take(), [77, 0, 77, 77, 77]);
    { let mut it = (1..=3).map(mk); let _a = it.next(); log(0); let _c = it.last(); }
    assert_eq!(take(), [-1, 0, -2, -3, 2, 3, 1]);
    { fn pass(d: D) -> D { log(0); d } let _a = pass(pass(D(1))); let _ = pass(D(2)); log(9); }
    assert_eq!(take(), [0, 0, 0, 2, 9, 1]);
}

#[test]
fn drop_destructuring_captures_and_nested_unwinds() {
    take();
    { let p = Pair { a: D(1), b: D(2) }; let Pair { a, .. } = p; log(0); drop(a); log(9); }
    assert_eq!(take(), [0, 1, 9, 2]);
    { let p = Pair { a: D(1), b: D(2) }; let Pair { a: _, b } = p; log(0); let _b2 = b; }
    assert_eq!(take(), [0, 2, 1]);
    { let p = Box::new(Pair { a: D(1), b: D(2) }); let a = p.a; log(0); drop(a); log(9); }
    assert_eq!(take(), [0, 1, 9, 2]);
    { let o = Some(Pair { a: D(1), b: D(2) }); if let Some(Pair { a, b: _ }) = o { log(a.0 * 10); } log(0); }
    assert_eq!(take(), [10, 1, 0, 2]);
    { let o = Some(Pair { a: D(1), b: D(2) }); match o { Some(Pair { a, .. }) if a.0 == 5 => log(50), Some(Pair { b, .. }) => log(b.0 * 10), None => {} } log(0); }
    assert_eq!(take(), [20, 2, 0, 1]);
    { let t = (D(1), D(2), D(3)); let (ref x, _, z) = t; log(x.0 * 10); drop(z); log(0); }
    assert_eq!(take(), [10, 3, 0, 1, 2]);
    { let mut e = Some(D(1)); log(e.is_some() as i32 * 7); e = None; log(e.is_some() as i32); e = Some(D(2)); log(e.is_some() as i32 * 9); e = Some(D(3)); log(e.as_ref().map_or(0, |d| d.0) * 10); }
    assert_eq!(take(), [7, 1, 0, 9, 2, 30, 3]);
    { let a = [mk(1), mk(2)]; let [x, y] = a; let _z = (y, x); }
    assert_eq!(take(), [-1, -2, 2, 1]);
    { let v = vec![mk(1), mk(2), mk(3)]; let mut it = v.into_iter().rev(); let _a = it.next(); let _b = it.next_back(); }
    assert_eq!(take(), [-1, -2, -3, 1, 3, 2]);
    // a closure's captures drop in the order the body first names them, not the declaration's
    { let f: Box<dyn FnOnce()> = { let d = D(1); Box::new(move || { let _d = d; log(5); }) }; log(0); drop(f); log(9); }
    assert_eq!(take(), [0, 1, 9]);
    { let (a, b, c) = (D(1), D(2), D(3)); let f = move || { let _ = (&c, &a, &b); }; log(0); drop(f); log(9); }
    assert_eq!(take(), [0, 3, 1, 2, 9]);
    { let (a, b, c) = (D(1), D(2), D(3)); let f = move || { let _x = &b; let _y = &a; }; log(0); drop(f); log(9); drop(c); }
    assert_eq!(take(), [0, 2, 1, 9, 3]);
    { let p = Pair { a: D(1), b: D(2) }; let q = Pair { a: D(3), b: D(4) }; let f = move || { let _x = &q.b; let _y = &p.a; let _z = &q.a; }; log(0); drop(f); log(9); assert_eq!(p.b.0, 2); }
    assert_eq!(take(), [0, 3, 4, 1, 9, 2]);
    let r = catch_unwind(|| { let _a = D(1); let f = || { let _b = D(2); (|| { let _c = D(3); resume_unwind(Box::new(())); })(); }; let _d = D(4); f(); });
    assert_eq!((r.is_err(), take()), (true, vec![3, 2, 4, 1]));
    let r = catch_unwind(|| { let _a = D(1); let r2 = catch_unwind(|| { let _b = D(2); resume_unwind(Box::new(5u8)); }); log(0); let _c = D(3); resume_unwind(r2.unwrap_err()); });
    assert_eq!((r.unwrap_err().downcast_ref::<u8>(), take()), (Some(&5), vec![2, 0, 3, 1]));
    let r = catch_unwind(|| { [1, 2, 3].iter().for_each(|&i| { let _d = D(i); if i == 2 { resume_unwind(Box::new(())); } log(i * 10); }); });
    assert_eq!((r.is_err(), take()), (true, vec![10, 1, 2]));
    let r = catch_unwind(|| { let x; let _a = D(1); x = D(2); let y; if bb(true) { y = D(3); if bb(true) { resume_unwind(Box::new(())); } } else { y = D(4); } let _ = (&x, &y); });
    assert_eq!((r.is_err(), take()), (true, vec![3, 1, 2]));
}

// ---------------------------------------------------------------------------------------------
// 2. Patterns
// ---------------------------------------------------------------------------------------------

fn shape(s: &[i32]) -> (i32, usize, i32) {
    match s {
        [] => (0, 0, 0),
        [x] => (*x, 0, *x),
        [first, mid @ .., last] => (*first, mid.len(), *last),
    }
}
fn nested(m: &[&[u8]]) -> u32 {
    match m {
        [[a, ..], .., [.., z]] => *a as u32 * 256 + *z as u32,
        [[only @ ..]] => only.len() as u32 + 1000,
        [[], ..] | [.., []] => 7777,
        [] => 9999,
    }
}
fn verb(s: &[u8]) -> u8 {
    match s {
        b"GET" => 1,
        [b'P', rest @ ..] if rest.len() == 3 => 2,
        [_, _, ..] => 3,
        _ => 4,
    }
}

#[test]
fn pattern_slices() {
    assert_eq!(shape(&[]), (0, 0, 0));
    assert_eq!(shape(&[7]), (7, 0, 7));
    assert_eq!(shape(&[1, 2]), (1, 0, 2));
    assert_eq!(shape(&[1, 2, 3, 4, 5]), (1, 3, 5));
    assert_eq!(nested(&[&[1, 2], &[3], &[4, 5]]), 256 + 5);
    assert_eq!(nested(&[&[9, 8, 7]]), 1003);
    assert_eq!(nested(&[&[]]), 1000);
    assert_eq!(nested(&[&[], &[1]]), 7777);
    assert_eq!(nested(&[&[1], &[]]), 7777);
    assert_eq!(nested(&[]), 9999);
    assert_eq!([verb(b"GET"), verb(b"POST"), verb(b"PUT"), verb(b"G"), verb(b"")], [1, 2, 3, 4, 4]);
    // by value: moves out of an array, the rest stays an array
    let arr = [String::from("a"), String::from("b"), String::from("c")];
    let [x, rest @ ..] = arr;
    let [.., ref last] = rest;
    assert_eq!((x.as_str(), rest.len(), last.as_str()), ("a", 2, "c"));
    let mut v = [1, 2, 3, 4, 5];
    if let [a, .., b] = &mut v[..] { std::mem::swap(a, b); }
    if let [_, mid @ ..] = &mut v[..] {
        mid[0] = 20;
        if let [.., pen, _] = mid { *pen += 100; }
    }
    assert_eq!(v, [5, 20, 3, 104, 1]);
    let [[a, _], [_, d]] = [[1u8, 2], [3, 4]];
    assert_eq!(a + d, 5);
}

fn u8_class(x: u8) -> u8 { match x { 0 => 0, 1..=9 => 1, 10..=0x7f => 2, 0x80..=u8::MAX => 3 } }
fn i8_class(x: i8) -> i8 { match x { i8::MIN..=-100 => -2, -99..=-1 => -1, 0 => 0, 1..=i8::MAX => 1 } }
fn i64_class(x: i64) -> i32 {
    match x {
        i64::MIN..=-0x1_0000_0000 => -2,
        -0xffff_ffff..=-1 => -1,
        0..0x1_0000_0000 => 1,
        0x1_0000_0000.. => 2,
    }
}
fn char_class(c: char) -> u8 {
    match c { 'a'..='z' => 1, 'A'..='Z' => 2, '0'..='9' => 3, '\u{80}'..='\u{10ffff}' => 4, _ => 0 }
}
fn u64_class(x: u64) -> u8 { match x { 0..=0x7fff_ffff_ffff_ffff => 0, 0x8000_0000_0000_0000..=0xffff_ffff_ffff_fffe => 1, u64::MAX => 2 } }
fn u128_literals(x: u128) -> u8 { match x { 0x1_0000_0000_0000_0000 => 1, 0x2_0000_0000_0000_0000 => 2, 0x1_0000_0000_0000_0001 => 3, 1 => 4, _ => 0 } }

#[test]
fn pattern_ranges() {
    for x in 0..=u8::MAX {
        let want = if x == 0 { 0 } else if x < 10 { 1 } else if x < 128 { 2 } else { 3 };
        assert_eq!(u8_class(bb(x)), want, "u8 {x}");
    }
    for x in i8::MIN..=i8::MAX {
        let want = if x <= -100 { -2 } else if x < 0 { -1 } else if x == 0 { 0 } else { 1 };
        assert_eq!(i8_class(bb(x)), want, "i8 {x}");
    }
    let edges = [i64::MIN, -0x1_0000_0001, -0x1_0000_0000, -0xffff_ffff, -1, 0, 0xffff_ffff, 0x1_0000_0000, i64::MAX];
    assert_eq!(edges.map(|x| i64_class(bb(x))), [-2, -2, -2, -1, -1, 1, 1, 2, 2]);
    assert_eq!(['q', 'Q', '7', 'é', '\u{10ffff}', ' ', '\u{7f}'].map(char_class), [1, 2, 3, 4, 4, 0, 0]);
    assert_eq!([0, i64::MAX as u64, 1 << 63, u64::MAX - 1, u64::MAX].map(|x| u64_class(bb(x))), [0, 0, 1, 1, 2]);
    assert_eq!([1, 1 << 64, 2 << 64, (1 << 64) + 1, 0, u128::MAX].map(|x| u128_literals(bb(x))), [4, 1, 2, 3, 0, 0]);
}

#[test]
fn pattern_guards() {
    let calls = Cell::new(0);
    let g = |r: bool| { calls.set(calls.get() + 1); r };
    let pick = |v: (i32, i32)| match v {
        (1, x) | (x, 1) if g(x > 5) => x,
        (a, b) if g(a == b) => -a,
        _ if g(false) => unreachable!(),
        _ => 0,
    };
    let mut seen = Vec::new();
    for v in [(1, 9), (7, 1), (1, 1), (2, 3), (4, 4)] {
        calls.set(0);
        seen.push((pick(bb(v)), calls.get()));
    }
    // (1, 1) matches both alternatives: the guard runs once for each
    assert_eq!(seen, [(9, 1), (7, 1), (-1, 3), (0, 2), (-4, 1)]);
    // a guard that changes state it reads, and a binding moved only when the guard holds
    let mut trail = Vec::new();
    let mut step = |s: Option<String>| match s {
        Some(s) if { trail.push(s.len()); s.len() > 2 } => s,
        Some(s) if s.is_empty() => "empty".to_string(),
        Some(_) => "short".to_string(),
        None => "none".to_string(),
    };
    let got: Vec<String> = [Some("long"), Some(""), Some("ab"), None].into_iter().map(|s| step(s.map(String::from))).collect();
    assert_eq!(got, ["long", "empty", "short", "none"]);
    assert_eq!(trail, [4, 0, 2]);
    // a guard that short-circuits never reaches its second half
    let n = Cell::new(0);
    let hit = |x: i32| match x { v if v > 0 && { n.set(n.get() + 1); v % 2 == 0 } => 1, _ => 0 };
    assert_eq!(([-2, 2, 3, 0].map(hit), n.get()), ([0, 1, 0, 0], 2));
}

enum Shape { Circle(u32), Rect { w: u32, h: u32 }, Tri(u32, u32, u32) }

#[test]
fn pattern_at_bindings() {
    let class = |n: i32| match n {
        small @ 1..=5 => small,
        big @ (6..=10 | 20..=30) => big * 2,
        other => -other,
    };
    assert_eq!([3, 6, 25, 15, -4].map(class), [3, 12, 50, -15, 4]);
    let whole = |o: Option<i32>| match o { w @ Some(inner) if inner > 0 => (w, inner), w => (w, -1) };
    assert_eq!([whole(Some(4)), whole(Some(-4)), whole(None)], [(Some(4), 4), (Some(-4), -1), (None, -1)]);
    let area = |s: &Shape| match s {
        round @ (Shape::Circle(_) | Shape::Tri(..)) => match round {
            Shape::Circle(r) => 3 * r * r,
            Shape::Tri(a, b, c) => a + b + c,
            Shape::Rect { .. } => unreachable!(),
        },
        Shape::Rect { w: w @ 1..=9, h } => w * h,
        Shape::Rect { w, h: tall @ 100.. } => w + tall,
        Shape::Rect { .. } => 0,
    };
    let shapes = [Shape::Circle(2), Shape::Tri(1, 2, 3), Shape::Rect { w: 3, h: 4 }, Shape::Rect { w: 10, h: 100 }, Shape::Rect { w: 10, h: 5 }];
    assert_eq!(shapes.iter().map(area).collect::<Vec<_>>(), [12, 6, 12, 110, 0]);
    let name = Some(String::from("relax"));
    if let ref all @ Some(ref inner) = name {
        assert_eq!((all.as_deref(), inner.len()), (Some("relax"), 5));
    }
    let head = |s: &[u8]| match s { [first @ 1..=3, rest @ ..] => *first as usize + rest.len(), [..] => 0 };
    assert_eq!([head(&[2, 9, 9]), head(&[4, 9]), head(&[])], [4, 0, 0]);
}

struct Node { val: i32, next: Option<Box<Node>> }

#[test]
fn pattern_binding_modes() {
    take();
    let mut o: Option<(i32, String)> = Some((1, "a".into()));
    if let Some((n, s)) = &mut o { *n += 1; s.push('b'); }
    match o { Some((ref mut n, ref s)) if s.len() == 2 => *n *= 10, _ => {} }
    assert_eq!(o, Some((20, "ab".to_string())));
    let r: &Result<String, Vec<u8>> = &Ok("xy".to_string());
    let e: &Result<String, Vec<u8>> = &Err(vec![1, 2, 3]);
    let len = |r: &Result<String, Vec<u8>>| match r { Ok(s) => s.len(), Err(v) => v.len() + 100 };
    assert_eq!((len(r), len(e)), (2, 103));
    let rr = &&Some(5u8);
    assert_eq!(match rr { Some(n) => *n + 1, None => 0 }, 6);
    let pair = &mut (1u8, (2u16, [3u32, 4]));
    let (a, (b, [c, d])) = pair;
    *a += 1; *b += 1; *c += 1; *d += 1;
    assert_eq!(*pair, (2, (3, [4, 5])));
    // a linked list walked, grown and reversed through `&mut Option<Box<_>>`
    let mut head: Option<Box<Node>> = None;
    for v in 1..=4 { head = Some(Box::new(Node { val: v, next: head.take() })); }
    let mut cur = &mut head;
    while let Some(node) = cur { node.val *= 10; cur = &mut node.next; }
    *cur = Some(Box::new(Node { val: 5, next: None }));
    let (mut rev, mut rest) = (None, head);
    while let Some(mut node) = rest { rest = node.next.take(); node.next = rev; rev = Some(node); }
    let mut vals = Vec::new();
    let mut at = &rev;
    while let Some(Node { val, next }) = at.as_deref() { vals.push(*val); at = next; }
    assert_eq!(vals, [5, 10, 20, 30, 40]);
    // moving one field out of a matched box, borrowing nothing else
    let boxed = Box::new((String::from("moved"), 3));
    let (s, n) = *boxed;
    assert_eq!((s, n), ("moved".to_string(), 3));
}

#[test]
fn pattern_niche_layouts() {
    use std::cmp::Ordering;
    use std::mem::{size_of, transmute};
    use std::num::{NonZeroU32, NonZeroU8};
    use std::rc::Rc;
    let word = size_of::<usize>();
    assert_eq!(size_of::<Option<&u8>>(), word);
    assert_eq!(size_of::<Option<Box<i32>>>(), word);
    assert_eq!(size_of::<Option<Rc<i32>>>(), word);
    assert_eq!(size_of::<Option<fn()>>(), word);
    assert_eq!(size_of::<Option<&[u8]>>(), 2 * word);
    assert_eq!(size_of::<Option<Vec<u8>>>(), 3 * word);
    assert_eq!(size_of::<Option<String>>(), 3 * word);
    assert_eq!(size_of::<Result<(), Box<i32>>>(), word);
    assert_eq!(size_of::<Option<NonZeroU32>>(), 4);
    assert_eq!(size_of::<Option<NonZeroU8>>(), 1);
    assert_eq!(size_of::<Option<Option<bool>>>(), 1);
    assert_eq!(size_of::<Option<Option<Option<bool>>>>(), 1);
    assert_eq!(size_of::<Option<char>>(), 4);
    assert_eq!(size_of::<Option<Ordering>>(), 1);
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum E3 { A(bool), B, C }
    assert_eq!(size_of::<E3>(), 1);
    assert_eq!(size_of::<Option<E3>>(), 1);
    let nz: [Option<NonZeroU32>; 3] = bb([None, NonZeroU32::new(1), NonZeroU32::new(u32::MAX)]);
    assert_eq!(unsafe { transmute::<[Option<NonZeroU32>; 3], [u32; 3]>(nz) }, [0, 1, u32::MAX]);
    assert_eq!(nz.map(|o| o.map_or(0, |v| v.get() as u64 + 1)), [0, 2, 1 << 32]);
    let oob: [Option<Option<bool>>; 4] = bb([Some(Some(false)), Some(Some(true)), Some(None), None]);
    assert_eq!(unsafe { transmute::<[Option<Option<bool>>; 4], [u8; 4]>(oob) }, [0, 1, 2, 255]);
    assert_eq!(oob.map(|o| match o { None => 0, Some(None) => 1, Some(Some(false)) => 2, Some(Some(true)) => 3 }), [2, 3, 1, 0]);
    assert_eq!(unsafe { transmute::<Option<char>, u32>(bb(None)) }, u32::MAX);
    assert_eq!(unsafe { transmute::<Option<Ordering>, i8>(bb(None)) }, -2);
    let es = bb([E3::A(false), E3::A(true), E3::B, E3::C]);
    assert_eq!(es.map(|e| match e { E3::A(b) => b as u8, E3::B => 10, E3::C => 20 }), [0, 1, 10, 20]);
    assert_eq!(bb(Some(E3::B)), Some(E3::B));
    assert_ne!(bb(Some(E3::C)), None);
    let res: [Result<(), Box<i32>>; 2] = bb([Ok(()), Err(Box::new(-3))]);
    assert_eq!(res.iter().map(|r| match r { Ok(()) => 0, Err(b) => **b }).collect::<Vec<_>>(), [0, -3]);
    let x = 9u8;
    let refs: [Option<&u8>; 2] = bb([None, Some(&x)]);
    assert_eq!(refs.map(|r| r.copied().unwrap_or(1)), [1, 9]);
}

#[repr(i8)]
#[derive(Clone, Copy, PartialEq, Debug)]
enum Signed { A = -128, B = -1, C = 0, D = 127 }
#[derive(Clone, Copy)]
enum Wide { Lo = 1, Hi = 0x1_0000_0000 }
#[derive(Clone, Copy)]
enum Auto { A, B = 10, C, D = 5, E }
#[repr(u8)]
enum Tagged { A(u32) = 3, B = 9, C { x: u8 } = 200 }
impl Tagged {
    // `repr(u8)` puts the tag in the first byte
    fn tag(&self) -> u8 { unsafe { *(self as *const Self as *const u8) } }
}

#[test]
fn pattern_enum_discriminants() {
    assert_eq!([Signed::A, Signed::B, Signed::C, Signed::D].map(|s| bb(s) as i8), [-128, -1, 0, 127]);
    assert_eq!(bb(Signed::B) as u32, u32::MAX);
    assert_eq!(bb(Signed::A) as i64, -128);
    assert_eq!(bb(Signed::A) as u8 as i32, 128);
    assert_eq!(bb(Signed::B) as u64, u64::MAX);
    assert_eq!(std::mem::size_of::<Wide>(), 8);
    assert_eq!((bb(Wide::Lo) as u64, bb(Wide::Hi) as u64, bb(Wide::Hi) as u32), (1, 1 << 32, 0));
    assert_eq!([Auto::A, Auto::B, Auto::C, Auto::D, Auto::E].map(|a| bb(a) as u8), [0, 10, 11, 5, 6]);
    let tagged = [Tagged::A(0xdead_beef), Tagged::B, Tagged::C { x: 7 }];
    assert_eq!(tagged.iter().map(Tagged::tag).collect::<Vec<_>>(), [3, 9, 200]);
    let sum: u64 = tagged.iter().map(|t| match t { Tagged::A(v) => *v as u64, Tagged::B => 1, Tagged::C { x } => *x as u64 }).sum();
    assert_eq!(sum, 0xdead_beef + 8);
    use std::mem::discriminant;
    assert_eq!(discriminant(&Tagged::A(1)), discriminant(&Tagged::A(2)));
    assert_ne!(discriminant(&Tagged::B), discriminant(&Tagged::C { x: 0 }));
    assert_eq!(discriminant(&Some(1)), discriminant(&Some(2)));
    let back = |v: i8| [Signed::A, Signed::B, Signed::C, Signed::D].into_iter().find(|s| *s as i8 == v);
    assert_eq!((back(-1), back(5)), (Some(Signed::B), None));
}

const LIMIT: u32 = 10;
const NAME: &str = "relax";

#[test]
fn pattern_constants_strings_floats() {
    let word = |s: &str| match s { NAME => 1, "" => 2, "a" | "b" => 3, _ => 0 };
    assert_eq!(["relax", "", "b", "relaxed"].map(|s| word(bb(s))), [1, 2, 3, 0]);
    let grid = |a: u32, b: u32| match (a, b) {
        (0, _) | (_, 0) => 0,
        (LIMIT, LIMIT) => 1,
        (x, y) if x == y => 2,
        (LIMIT, _) => 3,
        _ => 4,
    };
    assert_eq!([grid(0, 5), grid(5, 0), grid(10, 10), grid(3, 3), grid(10, 2), grid(2, 10)], [0, 0, 1, 2, 3, 4]);
    let bytes = |b: &[u8; 2]| match b { b"\x00\xff" => 1, b"ok" => 2, [_, b'!'] => 3, _ => 0 };
    assert_eq!([bytes(&[0, 255]), bytes(b"ok"), bytes(b"?!"), bytes(b"no")], [1, 2, 3, 0]);
    let float = |f: f64| match f {
        x if x.is_nan() => 0,
        0.0 => 1,
        f64::INFINITY => 2,
        1.0..=2.0 => 3,
        _ => 4,
    };
    assert_eq!([f64::NAN, -0.0, 0.0, f64::INFINITY, 1.5, 2.0, 2.5, f64::NEG_INFINITY].map(|f| float(bb(f))), [0, 1, 1, 2, 3, 3, 4, 4]);
    let tuple = |t: &(u8, &str, Option<bool>)| match *t {
        (1, "one", Some(true)) => 1,
        (n, _, Some(false)) if n > 1 => 2,
        (_, s, None) => s.len(),
        _ => 99,
    };
    assert_eq!([tuple(&(1, "one", Some(true))), tuple(&(2, "x", Some(false))), tuple(&(1, "four", None)), tuple(&(1, "x", Some(false)))], [1, 2, 4, 99]);
}

struct Deep { id: u32, pos: (i16, i16), tags: [Option<&'static str>; 2], inner: Option<Box<Deep>> }
fn parse_size(s: &str) -> Option<(u32, u32)> {
    let (a, b) = s.split_once('x')?;
    let Ok(a) = a.parse::<u32>() else { return None };
    let Ok(b) = b.parse() else { return None };
    Some((a, b))
}

#[test]
fn pattern_let_else_and_nesting() {
    assert_eq!([parse_size("3x4"), parse_size("3x"), parse_size("ax4"), parse_size("34")], [Some((3, 4)), None, None, None]);
    let leaf = Deep { id: 2, pos: (-1, -2), tags: [None, None], inner: None };
    let root = Deep { id: 1, pos: (5, 6), tags: [Some("t"), None], inner: Some(Box::new(leaf)) };
    let Deep { id, pos: (x, _), tags: [Some(t0), None], inner: Some(inner) } = &root else { panic!("shape") };
    assert_eq!((*id, *x, *t0), (1, 5, "t"));
    let Deep { id: 2, pos: (.., y), tags: [None, ..], inner: None } = **inner else { panic!("leaf") };
    assert_eq!(y, -2);
    let depth = |mut d: &Deep| { let mut n = 1; while let Deep { inner: Some(next), .. } = d { n += 1; d = next; } n };
    assert_eq!(depth(&root), 2);
    let v = vec![(1, Some("a")), (2, None), (3, Some("c"))];
    let named: Vec<String> = v.iter().filter_map(|&(n, s)| { let Some(s) = s else { return None }; Some(format!("{n}{s}")) }).collect();
    assert_eq!(named, ["1a", "3c"]);
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Pt { x: i32, y: i32 }
const ORIGIN: Pt = Pt { x: 0, y: 0 };
const UNIT: Pt = Pt { x: 1, y: 1 };
const SOME5: Option<u8> = Some(5);
const PAIR: (u8, &str) = (1, "one");
const ARR: [u8; 2] = [1, 2];
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Op { Add, Sub, Mul(u8), Neg { deep: Option<bool> } }
const MUL2: Op = Op::Mul(2);
struct Lim;
impl Lim { const MAX: u8 = 9; const MIN: i8 = -9; }
fn dense(x: u8) -> u32 { match x { 0 => 10, 1 => 11, 2 => 12, 3 => 13, 4 => 14, 5 => 15, 6 => 16, 7 => 17, 9 => 19, 10 => 20, 250 => 1, 255 => 2, _ => 0 } }
fn sparse(x: i64) -> u32 {
    match x { -9_000_000_000 => 1, -1 => 2, 0 => 3, 1 => 4, 4_294_967_296 => 5, 4_294_967_297 => 6, i64::MAX => 7, i64::MIN => 8, 1000..=2000 => 9, -2000..=-1000 => 10, _ => 0 }
}
fn i128_literals(x: i128) -> u8 { match x { 0 => 0, -1 => 1, 0x1_0000_0000_0000_0000 => 2, -0x1_0000_0000_0000_0000 => 3, i128::MAX => 4, i128::MIN => 5, 1 | 2 | 3 => 6, _ => 7 } }
fn prefixes(s: &str) -> u8 { match s { "a" => 1, "ab" => 2, "abc" => 3, "abd" => 4, "b" => 5, "" => 6, "abcd" | "abce" => 7, x if x.starts_with("ab") => 8, _ => 0 } }
fn three_bools(t: (bool, bool, bool)) -> u8 {
    match t { (true, true, true) => 7, (true, true, false) => 6, (true, false, _) => 4, (false, x, y) if x == y => 1, (false, true, false) => 2, (false, false, true) => 3, (false, _, _) => 99 }
}
fn nested_ors(v: (Option<u8>, Result<u8, i8>)) -> i32 {
    match v {
        (Some(x), _) | (None, Ok(x)) if x > 100 => x as i32,
        (Some(1 | 2) | None, Err(e @ (-1 | -2))) => e as i32 * 10,
        (Some(_), Ok(b)) | (Some(b), Err(_)) | (None, Ok(b)) if b % 2 == 0 => -1000 - b as i32,
        (Some(n @ 3..=9), Err(_)) => n as i32 * 100,
        _ => 0,
    }
}
fn const_patterns(p: Pt, o: Option<u8>, t: (u8, &str), a: [u8; 2], op: Op, n: u8, m: i8) -> u32 {
    let a1 = match p { ORIGIN => 1, UNIT => 2, Pt { x: 0, .. } => 3, Pt { y: 0, .. } => 4, _ => 5 };
    let a2 = match o { SOME5 => 1, Some(_) => 2, None => 3 };
    let a3 = match t { PAIR => 1, (1, _) => 2, (_, "one") => 3, _ => 4 };
    let a4 = match a { ARR => 1, [1, _] => 2, [_, 2] => 3, _ => 4 };
    let a5 = match op { MUL2 => 1, Op::Mul(_) => 2, Op::Neg { deep: Some(true) } => 3, Op::Neg { deep: None } => 4, Op::Neg { .. } => 5, Op::Add | Op::Sub => 6 };
    let a6 = match n { Lim::MAX => 1, u8::MAX => 2, 0..Lim::MAX => 3, _ => 4 };
    let a7 = match m { Lim::MIN => 1, i8::MIN..Lim::MIN => 2, -8..=-1 => 3, _ => 4 };
    a1 + a2 * 10 + a3 * 100 + a4 * 1000 + a5 * 10000 + a6 * 100000 + a7 * 1000000
}
fn slice_shapes(v: &[Option<(u8, &str)>]) -> String {
    match v {
        [] => "empty".into(),
        [None] => "one none".into(),
        [Some((n, s))] => format!("one {n}{s}"),
        [Some((1, _)), .., Some((_, "z"))] => "1..z".into(),
        [None, rest @ .., None] => format!("none-{}-none", rest.len()),
        [first, Some((2 | 3, s)), ..] if first.is_some() => format!("second {s}"),
        [_, _] => "two".into(),
        [.., Some((n @ 10.., _)), _] => format!("pen {n}"),
        [a, b, c, ..] => format!("{}{}{}", a.is_some() as u8, b.is_some() as u8, c.is_some() as u8),
    }
}

#[test]
fn pattern_decision_trees() {
    assert_eq!((0..=255u8).map(|x| dense(bb(x))).sum::<u32>(), 150);
    let ints = [-9_000_000_000, -1, 0, 1, 4_294_967_296, 4_294_967_297, i64::MAX, i64::MIN, 1000, 2000, 2001, -1000, -2001, 4_294_967_295, 2, -9_000_000_001];
    assert_eq!(ints.map(|x| sparse(bb(x))), [1, 2, 3, 4, 5, 6, 7, 8, 9, 9, 0, 10, 0, 0, 0, 0]);
    let wide = [0, -1, 1 << 64, -(1 << 64), i128::MAX, i128::MIN, 1, 2, 3, 4, (1 << 64) + 1, 1 << 65, -(1 << 64) - 1, i128::MIN + 1];
    assert_eq!(wide.map(|x| i128_literals(bb(x))), [0, 1, 2, 3, 4, 5, 6, 6, 6, 7, 7, 7, 7, 7]);
    assert_eq!(["a", "ab", "abc", "abd", "b", "", "abcd", "abce", "abcf", "abx", "c", "aB"].map(|s| prefixes(bb(s))), [1, 2, 3, 4, 5, 6, 7, 7, 8, 8, 0, 0]);
    let all: Vec<u8> = (0..8).map(|i| three_bools(bb((i & 4 != 0, i & 2 != 0, i & 1 != 0)))).collect();
    assert_eq!(all, [1, 3, 2, 1, 4, 4, 6, 7]);
    let pairs = [(Some(200), Err(0)), (None, Ok(150)), (Some(1), Err(-1)), (None, Err(-2)), (Some(3), Err(-1)), (Some(3), Ok(4)), (Some(5), Err(7)), (None, Ok(8)), (None, Ok(7)), (Some(9), Ok(1)), (Some(101), Ok(2)), (Some(0), Err(-3))];
    assert_eq!(pairs.map(|v| nested_ors(bb(v))), [200, 150, -10, -20, 300, -1004, 500, -1008, 0, 0, 101, -1000]);
    let rows = [
        (ORIGIN, Some(5), (1, "one"), [1, 2], Op::Mul(2), 9, -9),
        (UNIT, Some(6), (1, "two"), [1, 3], Op::Mul(3), 255, -128),
        (Pt { x: 0, y: 5 }, None, (2, "one"), [0, 2], Op::Neg { deep: Some(true) }, 3, -5),
        (Pt { x: 5, y: 0 }, None, (2, "x"), [0, 0], Op::Neg { deep: None }, 10, 0),
        (Pt { x: 5, y: 5 }, None, (2, "x"), [0, 0], Op::Neg { deep: Some(false) }, 10, -10),
        (ORIGIN, None, PAIR, ARR, Op::Sub, 0, 127),
    ];
    assert_eq!(rows.map(|(p, o, t, a, op, n, m)| const_patterns(bb(p), bb(o), bb(t), bb(a), bb(op), bb(n), bb(m))), [1111111, 2222222, 3333333, 4444434, 2454435, 4361131]);
    assert_eq!(nested_ors((Some(4), Ok(6))), -1006);
    assert_eq!(const_patterns(UNIT, None, PAIR, ARR, Op::Add, 9, -9), 1161132);
    let z = Some((9, "z"));
    let cases: [&[Option<(u8, &str)>]; 11] = [&[], &[None], &[Some((4, "s"))], &[Some((1, "a")), None, z], &[None, z, z, None], &[z, Some((3, "t")), None], &[z, None], &[None, Some((2, "u"))], &[z, None, Some((12, "p")), None], &[None, z, None, z], &[z, z, None, None, z]];
    assert_eq!(cases.map(|v| slice_shapes(bb(v))), ["empty", "one none", "one 4s", "1..z", "none-2-none", "second t", "two", "two", "pen 12", "010", "110"]);
    let r: Result<u8, std::convert::Infallible> = bb(Ok(5));
    let Ok(v) = r;
    let nested: Result<Option<u8>, bool> = bb(Ok(None));
    assert_eq!((v, match nested { Ok(Some(0)) => 0, Ok(Some(_)) => 1, Ok(None) => 2, Err(true) => 3, Err(false) => 4 }), (5, 2));
}

// ---------------------------------------------------------------------------------------------
// 3. Closures
// ---------------------------------------------------------------------------------------------

struct Two { a: Vec<i32>, b: String, n: i32 }

#[test]
fn closure_disjoint_field_captures() {
    let mut t = Two { a: vec![1, 2, 3], b: "x".to_string(), n: 0 };
    let mut push = || t.a.push(4); // a unique borrow of `t.a` alone
    let b = &t.b;
    let n = &mut t.n;
    *n += 1;
    push();
    assert_eq!((b.as_str(), t.n, t.a.len()), ("x", 1, 4));
    let count = move || t.a.len(); // moves `t.a`, the other fields stay
    assert_eq!(count(), 4);
    t.b.push('y');
    t.n += 1;
    assert_eq!((t.b.as_str(), t.n), ("xy", 2));
    // nested fields and tuple fields
    let mut deep = ((1, String::from("s")), [10, 20]);
    let mut bump = || { deep.0 .0 += 1; deep.1[0] += 1; };
    let s = &deep.0 .1;
    bump();
    bump();
    assert_eq!((s.len(), deep.0 .0, deep.1), (1, 3, [12, 20]));
}

#[test]
fn closure_move_copy_and_kinds() {
    use std::mem::size_of_val;
    let mut x = 5;
    let mut inc = move || { x += 1; x }; // its own copy
    assert_eq!((inc(), inc(), x), (6, 7, 5));
    let mut y = 5;
    let mut inc2 = || { y += 1; y };
    assert_eq!((inc2(), inc2()), (6, 7));
    assert_eq!(y, 7);
    let s = String::from("hi");
    let len = move || s.len();
    assert_eq!(len() + len(), 4);
    let s2 = String::from("yo");
    let give = move || s2;
    assert_eq!(give(), "yo");
    let k = 3;
    let add = move |v: i32| v + k; // Copy: its captures are
    let add2 = add;
    assert_eq!(add(1) + add2(2), 9);
    let name = String::from("n");
    let c1 = move || name.clone() + "!";
    let c2 = c1.clone();
    drop(c1);
    assert_eq!(c2(), "n!");
    let big = [7u64; 4];
    let by_ref = || big[0];
    let by_move = move || big[0];
    assert_eq!((size_of_val(&|| 1), size_of_val(&add), size_of_val(&by_ref), size_of_val(&by_move)), (0, 4, 8, 32));
    assert_eq!(by_ref() + by_move(), 14);
    fn once<F: FnOnce() -> String>(f: F) -> String { f() }
    fn twice<F: FnMut() -> usize>(mut f: F) -> usize { f() + f() }
    fn shared<F: Fn(usize) -> usize>(f: &F) -> usize { f(1) + f(2) }
    let mut acc = Vec::new();
    assert_eq!(twice(|| { acc.push(1); acc.len() }), 3);
    assert_eq!(twice(&mut || { acc.push(1); acc.len() }), 7);
    let base = acc.len();
    assert_eq!(shared(&|n| n + base), 11);
    let owned = String::from("own");
    assert_eq!(once(move || owned), "own");
}

fn compose<A, B, C>(f: impl Fn(A) -> B, g: impl Fn(B) -> C) -> impl Fn(A) -> C { move |x| g(f(x)) }
fn fix<T, R>(f: &dyn Fn(&dyn Fn(T) -> R, T) -> R, x: T) -> R { f(&|y| fix(f, y), x) }
fn counter(start: u32) -> impl FnMut() -> u32 { let mut n = start; move || { n += 1; n } }
fn adders() -> Vec<Box<dyn Fn(i32) -> i32>> { (0..3).map(|i| Box::new(move |x| x * 10 + i) as Box<dyn Fn(i32) -> i32>).collect() }

#[test]
fn closure_recursive_and_higher_order() {
    let f = compose(|x: i32| x + 1, |y: i32| y.to_string());
    let g = compose(f, |s: String| s.len());
    assert_eq!([g(8), g(9), g(-100)], [1, 2, 3]);
    assert_eq!(fix(&|rec, n: u64| if n <= 1 { 1 } else { n * rec(n - 1) }, 10), 3_628_800);
    assert_eq!(fix(&|rec, (a, b): (u32, u32)| if b == 0 { a } else { rec((b, a % b)) }, (1071, 462)), 21);
    let (mut c1, mut c2) = (counter(0), counter(10));
    assert_eq!([c1(), c1(), c2(), c1(), c2()], [1, 2, 11, 3, 12]);
    assert_eq!(adders().iter().map(|f| f(2)).collect::<Vec<_>>(), [20, 21, 22]);
    let curry = |a: i32| move |b: i32| move |c: i32| a * 100 + b * 10 + c;
    assert_eq!(curry(1)(2)(3), 123);
    let apply_n = |f: &dyn Fn(u64) -> u64, n: usize, x: u64| (0..n).fold(x, |v, _| f(v));
    assert_eq!(apply_n(&|v| v * 3 + 1, 5, 1), 364);
    // a closure that owns a closure, each with its own state
    let mut outer = { let mut inner = counter(100); let mut calls = 0; move || { calls += 1; inner() * 1000 + calls } };
    assert_eq!([outer(), outer()], [101_001, 102_002]);
    fn fib(n: u32, memo: &mut dyn FnMut(u32) -> Option<u64>, store: &mut dyn FnMut(u32, u64)) -> u64 {
        if n < 2 { return n as u64; }
        if let Some(v) = memo(n) { return v; }
        let v = fib(n - 1, memo, store) + fib(n - 2, memo, store);
        store(n, v);
        v
    }
    let table = RefCell::new(std::collections::BTreeMap::new());
    assert_eq!(fib(80, &mut |n| table.borrow().get(&n).copied(), &mut |n, v| { table.borrow_mut().insert(n, v); }), 23_416_728_348_467_685);
    assert_eq!(table.borrow().len(), 79);
}

extern "C" fn c_add(a: i32, b: i32) -> i32 { a + b }
#[derive(Debug, PartialEq)]
struct Meters(u32);

#[test]
fn closure_to_fn_pointer() {
    let f: fn(i32) -> i32 = |x| x * 2;
    let table: [fn(i32, i32) -> i32; 4] = [|a, b| a + b, |a, b| a - b, i32::wrapping_mul, std::cmp::max];
    assert_eq!(bb(table).map(|op| op(f(3), 4)), [10, 2, 24, 6]);
    fn pick(neg: bool) -> fn(i64) -> i64 { if neg { |v| -v } else { |v| v } }
    assert_eq!((bb(pick(true))(5), bb(pick(false))(5)), (-5, 5));
    let cp: extern "C" fn(i32, i32) -> i32 = c_add;
    assert_eq!(bb(cp)(40, 2), 42);
    let ctor: fn(u32) -> Meters = Meters;
    let variant: fn(u32) -> Option<u32> = Some;
    assert_eq!((bb(ctor)(3), bb(variant)(4)), (Meters(3), Some(4)));
    assert_eq!((1..4).map(Meters).map(|m| m.0).sum::<u32>(), 6);
    let method: fn(&str) -> usize = str::len;
    let shape: fn(u32) -> Shape = Shape::Circle;
    assert_eq!(bb(method)("four"), 4);
    assert!(matches!(bb(shape)(9), Shape::Circle(9)));
    let unsafe_fp: unsafe fn(i32) -> i32 = f;
    assert_eq!(unsafe { unsafe_fp(21) }, 42);
    let maybe: Option<fn(u8) -> u8> = bb(Some(|v| v + 1));
    assert_eq!(maybe.map(|f| f(1)), Some(2));
    // fn items and fn pointers through generic and dyn callers
    fn call<F: Fn(i32) -> i32>(f: F, v: i32) -> i32 { f(v) }
    let d: &dyn Fn(i32) -> i32 = &f;
    assert_eq!((call(f, 1), call(i32::abs, -2), call(&f, 3), d(4)), (2, 2, 6, 8));
}

fn hr_mut<F: for<'a> Fn(&'a mut [i32]) -> &'a mut i32>(f: F) -> F { f }
fn hr_slice<F: for<'a> Fn(&'a [u8], usize) -> &'a [u8]>(f: F) -> F { f }

#[test]
fn closure_returning_borrows_and_aggregates() {
    let last = hr_mut(|s| s.last_mut().unwrap());
    let mut v = [1, 2, 3];
    *last(&mut v) += 10;
    *last(&mut v[..2]) += 20;
    assert_eq!(v, [1, 22, 13]);
    let tail = hr_slice(|s, n| &s[s.len() - n..]);
    assert_eq!(tail(b"abcdef", 2), b"ef");
    let data = vec![String::from("a"), String::from("bc")];
    let get = |i: usize| &data[i];
    let longest: &String = [get(0), get(1)].into_iter().max_by_key(|s| s.len()).unwrap();
    assert_eq!(longest, "bc");
    let wide = |a: i64| (a, a as f64 * 0.5, [a as u8; 5], a.to_string(), Some(a as u128 * 3));
    assert_eq!(bb(wide)(7), (7, 3.5, [7; 5], "7".to_string(), Some(21)));
    let mut grid = [[0u8; 3]; 2];
    let mut cell = |r: usize, c: usize, v: u8| { let row = &mut grid[r]; row[c] = v; row.len() };
    assert_eq!(cell(0, 1, 5) + cell(1, 2, 6), 6);
    assert_eq!(grid, [[0, 5, 0], [0, 0, 6]]);
}

fn call_dyn(f: &mut dyn FnMut(i32), v: i32) { f(v); f(v + 1); }

#[test]
fn closure_trait_objects() {
    use std::rc::Rc;
    let mut seen = Vec::new();
    let mut push = |x: i32| seen.push(x);
    let r: &mut dyn FnMut(i32) = &mut push;
    r(1);
    call_dyn(r, 2);
    call_dyn(&mut push, 10);
    assert_eq!(seen, [1, 2, 3, 10, 11]);
    let mut counters: Vec<Box<dyn FnMut() -> u32>> = (1..=3).map(|step| { let mut n = 0u32; Box::new(move || { n += step; n }) as Box<dyn FnMut() -> u32> }).collect();
    let mut rounds = Vec::new();
    for _ in 0..2 { for c in counters.iter_mut() { rounds.push(c()); } }
    assert_eq!(rounds, [1, 2, 3, 2, 4, 6]);
    let once: Vec<Box<dyn FnOnce(String) -> usize>> = vec![Box::new(|s| s.len()), Box::new(|s| s.into_bytes().capacity().min(1)), Box::new({ let own = vec![1, 2, 3]; move |s| own.len() + s.len() })];
    assert_eq!(once.into_iter().map(|f| f("abcd".to_string())).collect::<Vec<_>>(), [4, 1, 7]);
    let shared: Rc<dyn Fn(&str) -> String> = Rc::new(|s| s.repeat(2));
    let other = Rc::clone(&shared);
    assert_eq!((shared("ab"), other("c"), Rc::strong_count(&shared)), ("abab".to_string(), "cc".to_string(), 2));
    fn make(kind: u8) -> Box<dyn Fn(f64) -> f64 + Send + Sync> {
        match kind { 0 => Box::new(|v| v * 2.0), 1 => Box::new(f64::sqrt), _ => Box::new(move |v| v + kind as f64) }
    }
    assert_eq!([make(0)(4.0), make(1)(4.0), make(9)(4.0)], [8.0, 2.0, 13.0]);
    let fs: [&dyn Fn(u8) -> u8; 2] = [&|v| v + 1, &u8::reverse_bits];
    assert_eq!(fs.iter().fold(0x0f, |v, f| f(v)), 0x08);
}

// ---------------------------------------------------------------------------------------------
// 4. Traits
// ---------------------------------------------------------------------------------------------

struct Plain;
trait Named2 { fn name(&self) -> &'static str { "trait" } fn only_trait(&self) -> u8 { 1 } }
impl Plain { fn name(&self) -> &'static str { "inherent" } }
impl Named2 for Plain {}
trait IdA { fn id(&self) -> u8; }
trait IdB { fn id(&self) -> u8; }
impl IdA for Plain { fn id(&self) -> u8 { 1 } }
impl IdB for Plain { fn id(&self) -> u8 { 2 } }
#[derive(Clone, Copy)]
struct Val;
trait Who { fn who(self) -> &'static str; }
impl Who for Val { fn who(self) -> &'static str { "value" } }
impl Who for &Val { fn who(self) -> &'static str { "ref" } }
impl Who for &&Val { fn who(self) -> &'static str { "ref ref" } }
struct ByRef;
impl ByRef { fn m(&self) -> u8 { 1 } }
trait ByValue: Sized { fn m(self) -> u8 { 2 } }
impl ByValue for ByRef {}
fn generic_name<T: Named2>(t: &T) -> &'static str { t.name() }

#[test]
fn trait_method_probing() {
    let p = Plain;
    assert_eq!(p.name(), "inherent");
    assert_eq!((Named2::name(&p), <Plain as Named2>::name(&p), generic_name(&p), (&p as &dyn Named2).name()), ("trait", "trait", "trait", "trait"));
    assert_eq!(p.only_trait(), 1);
    assert_eq!((<Plain as IdA>::id(&p), IdB::id(&p)), (1, 2));
    let v = Val;
    assert_eq!((v.who(), (&v).who(), (&&v).who(), Who::who(&v)), ("value", "ref", "ref ref", "ref"));
    // the by-value step finds the trait's `m(self)` before the autoref step finds the inherent `m(&self)`
    let b = ByRef;
    assert_eq!(ByRef::m(&b), 1);
    assert_eq!((&b).m(), 1);
    assert_eq!(b.m(), 2);
}

trait Named { fn name(&self) -> String; }
trait Greeter: Named { fn greet(&self) -> String { format!("hi {}", self.name()) } }
trait Loud: Greeter + std::fmt::Debug { fn shout(&self) -> String { self.greet().to_uppercase() } }
#[derive(Debug)]
struct Ann;
#[derive(Debug)]
struct Bob(u8);
impl Named for Ann { fn name(&self) -> String { "ann".into() } }
impl Greeter for Ann {}
impl Loud for Ann {}
impl Named for Bob { fn name(&self) -> String { format!("bob{}", self.0) } }
impl Greeter for Bob { fn greet(&self) -> String { format!("yo {}", self.name()) } }
impl Loud for Bob { fn shout(&self) -> String { format!("{}!!", self.greet()) } }
fn all_three<T: Loud + ?Sized>(t: &T) -> String { format!("{}|{}|{}|{:?}", t.name(), t.greet(), t.shout(), t) }

#[test]
fn trait_supertraits_and_upcasting() {
    assert_eq!(all_three(&Ann), "ann|hi ann|HI ANN|Ann");
    assert_eq!(all_three(&Bob(7)), "bob7|yo bob7|yo bob7!!|Bob(7)");
    let louds: Vec<Box<dyn Loud>> = vec![Box::new(Ann), Box::new(Bob(1))];
    assert_eq!(louds.iter().map(|l| all_three(&**l)).collect::<Vec<_>>(), ["ann|hi ann|HI ANN|Ann", "bob1|yo bob1|yo bob1!!|Bob(1)"]);
    let greeters: Vec<&dyn Greeter> = louds.iter().map(|l| &**l as &dyn Greeter).collect();
    assert_eq!(greeters.iter().map(|g| g.greet()).collect::<Vec<_>>(), ["hi ann", "yo bob1"]);
    let named: Vec<Box<dyn Named>> = louds.into_iter().map(|l| l as Box<dyn Named>).collect();
    assert_eq!(named.iter().map(|n| n.name()).collect::<Vec<_>>(), ["ann", "bob1"]);
    let dbg: &dyn std::fmt::Debug = &Bob(2) as &dyn Loud;
    assert_eq!(format!("{dbg:?}"), "Bob(2)");
}

trait Scorer {
    fn base(&self) -> i32;
    fn bonus(&self) -> i32 { 1 }
    fn score(&self) -> i32 { self.base() * 10 + self.bonus() }
    fn label(&self) -> String { format!("{}:{}", Self::KIND, self.score()) }
    const KIND: &'static str = "plain";
}
struct S1;
struct S2;
struct S3(i32);
impl Scorer for S1 { fn base(&self) -> i32 { 1 } }
impl Scorer for S2 { fn base(&self) -> i32 { 2 } fn bonus(&self) -> i32 { 5 } const KIND: &'static str = "bonus"; }
impl Scorer for S3 { fn base(&self) -> i32 { self.0 } fn score(&self) -> i32 { -self.base() - self.bonus() } }

#[test]
fn trait_default_methods() {
    assert_eq!((S1.score(), S2.score(), S3(4).score()), (11, 25, -5));
    assert_eq!((S1.label(), S2.label(), S3(4).label()), ("plain:11".to_string(), "bonus:25".to_string(), "plain:-5".to_string()));
    fn total<T: Scorer>(items: &[T]) -> i32 { items.iter().map(Scorer::score).sum() }
    assert_eq!(total(&[S3(1), S3(2)]), -5);
}

trait Sides { const SIDES: u32; const NAME: &'static str = "shape"; const DOUBLE: u32 = Self::SIDES * 2; fn sides(&self) -> u32 { Self::SIDES } }
struct Tri;
struct Quad;
struct Poly<const N: u32>;
impl Sides for Tri { const SIDES: u32 = 3; const NAME: &'static str = "tri"; }
impl Sides for Quad { const SIDES: u32 = 4; const DOUBLE: u32 = 80; }
impl<const N: u32> Sides for Poly<N> { const SIDES: u32 = N; }
fn total_sides<A: Sides, B: Sides>() -> u32 { A::SIDES + B::DOUBLE }
trait Container {
    type Item;
    type Iter<'a>: Iterator<Item = &'a Self::Item> where Self: 'a;
    fn items(&self) -> Self::Iter<'_>;
    fn first(&self) -> Option<&Self::Item> { self.items().next() }
}
struct Stack<T>(Vec<T>);
impl<T> Container for Stack<T> {
    type Item = T;
    type Iter<'a> = std::iter::Rev<std::slice::Iter<'a, T>> where T: 'a;
    fn items(&self) -> Self::Iter<'_> { self.0.iter().rev() }
}
fn widest<C: Container>(c: &C) -> Option<&C::Item> where C::Item: Ord { c.items().max() }
trait Convert { type Out: std::fmt::Debug + PartialEq; fn convert(self) -> Self::Out; }
impl Convert for u8 { type Out = char; fn convert(self) -> char { self as char } }
impl Convert for &str { type Out = usize; fn convert(self) -> usize { self.len() } }
impl<T: Convert> Convert for Option<T> { type Out = Vec<T::Out>; fn convert(self) -> Vec<T::Out> { self.into_iter().map(T::convert).collect() } }

#[test]
fn trait_associated_consts_and_types() {
    assert_eq!((Tri::SIDES, Tri::NAME, Tri::DOUBLE), (3, "tri", 6));
    assert_eq!((Quad::SIDES, Quad::NAME, Quad::DOUBLE), (4, "shape", 80));
    assert_eq!((Poly::<7>::SIDES, <Poly<9> as Sides>::DOUBLE, Poly::<5>.sides()), (7, 18, 5));
    assert_eq!((total_sides::<Tri, Quad>(), total_sides::<Quad, Tri>(), total_sides::<Poly<1>, Poly<2>>()), (83, 10, 5));
    let buf = [0u8; <Tri as Sides>::SIDES as usize + <Quad as Sides>::SIDES as usize];
    assert_eq!(buf.len(), 7);
    let s = Stack(vec![3, 9, 4]);
    assert_eq!((s.first(), widest(&s), s.items().copied().collect::<Vec<_>>()), (Some(&4), Some(&9), vec![4, 9, 3]));
    assert_eq!((65u8.convert(), "four".convert(), Some(66u8).convert(), None::<&str>.convert()), ('A', 4, vec!['B'], vec![]));
}

trait Animal {
    fn name(&self) -> String;
    fn legs(&self) -> u32;
    fn speak(&mut self) -> String;
    fn twin(&self) -> Box<dyn Animal>;
    fn weight(&self) -> u128 { 1 }
}
struct Dog { barks: u32, tag: D }
struct Bird(D);
struct Rock;
#[repr(align(16))]
struct Whale { mass: u128, tag: D }
impl Animal for Dog {
    fn name(&self) -> String { format!("dog{}", self.tag.0) }
    fn legs(&self) -> u32 { 4 }
    fn speak(&mut self) -> String { self.barks += 1; "woof".repeat(self.barks as usize) }
    fn twin(&self) -> Box<dyn Animal> { Box::new(Dog { barks: self.barks, tag: D(self.tag.0 + 100) }) }
}
impl Animal for Bird {
    fn name(&self) -> String { format!("bird{}", self.0 .0) }
    fn legs(&self) -> u32 { 2 }
    fn speak(&mut self) -> String { "tweet".into() }
    fn twin(&self) -> Box<dyn Animal> { Box::new(Bird(D(self.0 .0 + 100))) }
}
impl Animal for Rock {
    fn name(&self) -> String { "rock".into() }
    fn legs(&self) -> u32 { 0 }
    fn speak(&mut self) -> String { String::new() }
    fn twin(&self) -> Box<dyn Animal> { Box::new(Rock) }
}
impl Animal for Whale {
    fn name(&self) -> String { format!("whale{}", self.tag.0) }
    fn legs(&self) -> u32 { 0 }
    fn speak(&mut self) -> String { self.mass += 1; "ooo".into() }
    fn twin(&self) -> Box<dyn Animal> { Box::new(Whale { mass: self.mass * 2, tag: D(self.tag.0 + 100) }) }
    fn weight(&self) -> u128 { self.mass }
}

#[test]
fn trait_objects_vtables_and_drop_glue() {
    take();
    use std::any::Any;
    use std::mem::{align_of_val, size_of, size_of_val};
    let mut zoo: Vec<Box<dyn Animal>> = vec![Box::new(Dog { barks: 0, tag: D(1) }), Box::new(Bird(D(2))), Box::new(Rock), Box::new(Whale { mass: 1 << 100, tag: D(3) })];
    assert_eq!(zoo.iter().map(|a| a.name()).collect::<Vec<_>>(), ["dog1", "bird2", "rock", "whale3"]);
    assert_eq!(zoo.iter().map(|a| a.legs()).sum::<u32>(), 6);
    assert_eq!(zoo.iter_mut().map(|a| a.speak() + &a.speak()).collect::<Vec<_>>(), ["woofwoofwoof", "tweettweet", "", "oooooo"]);
    assert_eq!(zoo.iter().map(|a| a.weight()).collect::<Vec<_>>(), [1, 1, 1, (1 << 100) + 2]);
    assert_eq!(zoo.iter().map(|a| (size_of_val(&**a), align_of_val(&**a))).collect::<Vec<_>>(), [(8, 4), (4, 4), (0, 1), (32, 16)]);
    assert_eq!((size_of::<&dyn Animal>(), size_of::<Box<dyn Animal>>(), size_of::<&Rock>()), (16, 16, 8));
    let twins: Vec<Box<dyn Animal>> = zoo.iter().map(|a| a.twin()).collect();
    assert_eq!(twins.iter().map(|a| a.name()).collect::<Vec<_>>(), ["dog101", "bird102", "rock", "whale103"]);
    assert_eq!(twins[3].weight(), (1 << 101) + 4);
    assert_eq!(take(), []);
    zoo.remove(1);
    assert_eq!(take(), [2]);
    drop(twins);
    assert_eq!(take(), [101, 102, 103]);
    drop(zoo);
    assert_eq!(take(), [1, 3]);
    let anys: Vec<Box<dyn Any>> = vec![Box::new(5u8), Box::new("str"), Box::new(String::from("string")), Box::new(Meters(3))];
    let kinds: Vec<u8> = anys.iter().map(|a| if a.is::<u8>() { 1 } else if a.downcast_ref::<&str>().is_some() { 2 } else if let Some(s) = a.downcast_ref::<String>() { s.len() as u8 } else { 0 }).collect();
    assert_eq!(kinds, [1, 2, 6, 0]);
    let last = anys.into_iter().last().unwrap();
    assert_eq!(*last.downcast::<Meters>().unwrap(), Meters(3));
}

struct W1(Vec<i32>);
struct W2(W1);
impl std::ops::Deref for W1 { type Target = Vec<i32>; fn deref(&self) -> &Vec<i32> { &self.0 } }
impl std::ops::DerefMut for W1 { fn deref_mut(&mut self) -> &mut Vec<i32> { &mut self.0 } }
impl std::ops::Deref for W2 { type Target = W1; fn deref(&self) -> &W1 { &self.0 } }
impl std::ops::DerefMut for W2 { fn deref_mut(&mut self) -> &mut W1 { &mut self.0 } }
impl W2 { fn len(&self) -> usize { 999 } }
impl W1 { fn first(&self) -> i32 { -1 } }
fn slice_sum(s: &[i32]) -> i32 { s.iter().sum() }

#[test]
fn trait_deref_chains() {
    use std::rc::Rc;
    let mut w = W2(W1(vec![1, 2, 3]));
    assert_eq!((w.len(), (*w).len(), (**w).len()), (999, 3, 3));
    assert_eq!((w.first(), w.last().copied(), (**w).first().copied()), (-1, Some(3), Some(1)));
    w.push(4); // two DerefMut steps
    w[0] = 10; // IndexMut through them
    w.iter_mut().for_each(|v| *v += 1);
    w.sort_by(|a, b| b.cmp(a));
    assert_eq!((slice_sum(&w), &w[..2], w.contains(&3)), (23, &[11, 5][..], true));
    let boxed = Box::new(w);
    assert_eq!((boxed.len(), boxed.iter().count()), (999, 4));
    let rc = Rc::new(RefCell::new(*boxed));
    rc.borrow_mut().retain(|v| v % 2 == 1);
    assert_eq!((rc.borrow().len(), rc.borrow().iter().sum::<i32>()), (999, 19));
    // `clone` on an Rc is the Rc's own; the pointee's needs the deref spelled out
    let text = Rc::new(String::from("s"));
    let same = text.clone();
    let copy: String = (*text).clone();
    assert_eq!((Rc::strong_count(&text), Rc::ptr_eq(&text, &same), copy.as_str()), (2, true, "s"));
    let cow: std::borrow::Cow<str> = std::borrow::Cow::Borrowed("cow");
    assert_eq!((cow.len(), cow.to_uppercase(), cow.starts_with('c')), (3, "COW".to_string(), true));
}

trait Describe { fn describe(&self) -> String; }
impl<T: std::fmt::Debug> Describe for T { fn describe(&self) -> String { format!("<{self:?}>") } }
trait Depth { fn depth(&self) -> u32; }
impl Depth for u8 { fn depth(&self) -> u32 { 0 } }
impl<T: Depth> Depth for Vec<T> { fn depth(&self) -> u32 { 1 + self.iter().map(Depth::depth).max().unwrap_or(0) } }
impl<T: Depth> Depth for Option<T> { fn depth(&self) -> u32 { self.as_ref().map_or(0, |t| 10 + t.depth()) } }
impl<A: Depth, B: Depth> Depth for (A, B) { fn depth(&self) -> u32 { 100 + self.0.depth() + self.1.depth() } }
impl<T: Depth, const N: usize> Depth for [T; N] { fn depth(&self) -> u32 { N as u32 * 1000 + self.iter().map(Depth::depth).sum::<u32>() } }
impl<T: Depth + ?Sized> Depth for &T { fn depth(&self) -> u32 { (**self).depth() } }
impl<T: Depth + ?Sized> Depth for Box<T> { fn depth(&self) -> u32 { 5 + (**self).depth() } }
trait EveryOther: Iterator + Sized { fn every_other(self) -> std::iter::StepBy<Self> { self.step_by(2) } }
impl<I: Iterator> EveryOther for I {}
#[derive(Clone, Copy, PartialEq, PartialOrd, Debug, Default)]
struct V2 { x: f32, y: f32 }
impl std::ops::Add for V2 { type Output = V2; fn add(self, o: V2) -> V2 { V2 { x: self.x + o.x, y: self.y + o.y } } }
impl std::ops::Sub for V2 { type Output = V2; fn sub(self, o: V2) -> V2 { V2 { x: self.x - o.x, y: self.y - o.y } } }
impl std::ops::Mul<f32> for V2 { type Output = V2; fn mul(self, k: f32) -> V2 { V2 { x: self.x * k, y: self.y * k } } }
impl std::ops::Mul<V2> for f32 { type Output = V2; fn mul(self, v: V2) -> V2 { v * self } }
impl std::ops::Neg for V2 { type Output = V2; fn neg(self) -> V2 { V2 { x: -self.x, y: -self.y } } }
impl std::ops::AddAssign for V2 { fn add_assign(&mut self, o: V2) { self.x += o.x; self.y += o.y; } }
impl std::ops::Index<usize> for V2 { type Output = f32; fn index(&self, i: usize) -> &f32 { if i == 0 { &self.x } else { &self.y } } }
impl std::ops::IndexMut<usize> for V2 { fn index_mut(&mut self, i: usize) -> &mut f32 { if i == 0 { &mut self.x } else { &mut self.y } } }

#[test]
fn trait_blanket_impls_and_operators() {
    assert_eq!((5u8.describe(), "s".describe(), Some(1.5).describe(), [(); 2].describe()), ("<5>".to_string(), "<\"s\">".to_string(), "<Some(1.5)>".to_string(), "<[(), ()]>".to_string()));
    assert_eq!((vec![vec![1u8], vec![]].depth(), Some(vec![2u8]).depth(), (1u8, Some(2u8)).depth()), (2, 11, 110));
    assert_eq!(([Some(1u8), None].depth(), (&&vec![Box::new(3u8)]).depth(), Box::new([vec![1u8]]).depth()), (2010, 6, 1006));
    assert_eq!((1..=7).every_other().collect::<Vec<_>>(), [1, 3, 5, 7]);
    assert_eq!("abcde".chars().every_other().collect::<String>(), "ace");
    let (a, b) = (V2 { x: 1.0, y: 2.0 }, V2 { x: 0.5, y: -4.0 });
    let mut c = -(a + b) * 2.0 - 0.5 * a;
    c += V2 { x: 1.0, y: 1.0 };
    c[1] *= 2.0;
    assert_eq!((c, c[0], a < b, a.partial_cmp(&V2 { x: 1.0, y: f32::NAN })), (V2 { x: -2.5, y: 8.0 }, -2.5, false, None));
    assert_eq!(V2::default(), V2 { x: 0.0, y: 0.0 });
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
enum Level { #[default] Low, Mid(u8), High { a: i8, b: String } }
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Default)]
struct Rec { level: Level, name: &'static str, tags: Vec<u16>, unit: (), opt: Option<Box<Rec>> }

#[test]
fn trait_derives() {
    use std::cmp::Ordering;
    let hi = |a, b: &str| Level::High { a, b: b.to_string() };
    let mut levels = vec![hi(1, "b"), Level::Mid(9), hi(1, "a"), Level::Low, Level::Mid(2), hi(-1, "z")];
    levels.sort();
    assert_eq!(levels, [Level::Low, Level::Mid(2), Level::Mid(9), hi(-1, "z"), hi(1, "a"), hi(1, "b")]);
    assert_eq!((Level::Mid(200).cmp(&hi(-128, "")), hi(0, "a").partial_cmp(&hi(0, "a")), Level::default()), (Ordering::Less, Some(Ordering::Equal), Level::Low));
    let leaf = Rec { level: Level::Mid(1), name: "leaf", tags: vec![1, 2], unit: (), opt: None };
    let root = Rec { opt: Some(Box::new(leaf.clone())), name: "root", ..Default::default() };
    assert_eq!(format!("{leaf:?}"), "Rec { level: Mid(1), name: \"leaf\", tags: [1, 2], unit: (), opt: None }");
    assert_eq!(format!("{:?}", hi(-3, "q\"")), "High { a: -3, b: \"q\\\"\" }");
    assert_eq!(format!("{:#?}", Rec { tags: vec![7], ..Default::default() }), "Rec {\n    level: Low,\n    name: \"\",\n    tags: [\n        7,\n    ],\n    unit: (),\n    opt: None,\n}");
    assert!(root < leaf && root.clone() == root && root.opt.as_deref() == Some(&leaf));
    use std::hash::{Hash, Hasher};
    #[derive(Default)]
    struct Sum(u64);
    impl Hasher for Sum { fn finish(&self) -> u64 { self.0 } fn write(&mut self, b: &[u8]) { for &x in b { self.0 = self.0.wrapping_mul(31).wrapping_add(x as u64); } } }
    let h = |l: &Level| { let mut s = Sum::default(); l.hash(&mut s); s.finish() };
    assert_eq!(h(&hi(1, "a")), h(&hi(1, "a")));
    assert_ne!(h(&Level::Mid(1)), h(&Level::Mid(2)));
    assert_ne!(h(&Level::Low), h(&Level::Mid(0)));
}

struct Countdown(u32);
impl Iterator for Countdown {
    type Item = u32;
    fn next(&mut self) -> Option<u32> { if self.0 == 0 { None } else { self.0 -= 1; Some(self.0 + 1) } }
    fn size_hint(&self) -> (usize, Option<usize>) { (self.0 as usize, Some(self.0 as usize)) }
}
impl DoubleEndedIterator for Countdown { fn next_back(&mut self) -> Option<u32> { None } }
impl ExactSizeIterator for Countdown {}

#[test]
fn trait_iterators() {
    assert_eq!(Countdown(5).collect::<Vec<_>>(), [5, 4, 3, 2, 1]);
    assert_eq!((Countdown(4).len(), Countdown(4).rev().next(), Countdown(4).sum::<u32>(), Countdown(0).max()), (4, None, 10, None));
    let v: Vec<u32> = Countdown(10).filter(|n| n % 2 == 0).map(|n| n * n).skip(1).step_by(2).collect();
    assert_eq!(v, [64, 16]);
    let zipped: Vec<(u32, char)> = Countdown(3).zip("ab".chars().cycle()).collect();
    assert_eq!(zipped, [(3, 'a'), (2, 'b'), (1, 'a')]);
    let mut peek = Countdown(5).peekable();
    let mut runs = Vec::new();
    while let Some(n) = peek.next() { if let Some(&next) = peek.peek() { runs.push(n * 10 + next); } }
    assert_eq!(runs, [54, 43, 32, 21]);
    let scanned: Vec<u32> = Countdown(6).scan(0, |acc, n| { *acc += n; if *acc > 16 { None } else { Some(*acc) } }).collect();
    assert_eq!(scanned, [6, 11, 15]);
    let flat: Vec<u32> = Countdown(3).flat_map(Countdown).collect();
    assert_eq!(flat, [3, 2, 1, 2, 1, 1]);
    let (even, odd): (Vec<u32>, Vec<u32>) = Countdown(7).partition(|n| n % 2 == 0);
    assert_eq!((even, odd), (vec![6, 4, 2], vec![7, 5, 3, 1]));
    let data = [3, 1, 4, 1, 5, 9, 2, 6];
    assert_eq!(data.windows(3).filter(|w| w[0] < w[1] && w[1] < w[2]).count(), 1);
    assert_eq!(data.chunks(3).map(|c| c.iter().sum::<i32>()).collect::<Vec<_>>(), [8, 15, 8]);
    assert_eq!(data.rchunks(3).map(<[i32]>::len).collect::<Vec<_>>(), [3, 3, 2]);
    // ties: `max_by_key` keeps the last, `min_by_key` the first
    assert_eq!(data.iter().enumerate().max_by_key(|(_, v)| **v == 1).unwrap().0, 3);
    assert_eq!(data.iter().enumerate().min_by_key(|(_, v)| **v == 1).unwrap().0, 0);
    assert_eq!((data.iter().rposition(|&v| v == 1), data.iter().rev().skip_while(|&&v| v != 5).count()), (Some(3), 5));
    assert_eq!(data.iter().try_fold(0i8, |a, &v| a.checked_add(v as i8 * 20)), None);
    let mut it = data.iter();
    assert_eq!((it.next_back(), it.nth(2), it.nth_back(1), it.len()), (Some(&6), Some(&4), Some(&9), 2));
}

#[derive(Debug, PartialEq)]
enum AppError { Parse(std::num::ParseIntError), Range(u64), Text(String) }
impl From<std::num::ParseIntError> for AppError { fn from(e: std::num::ParseIntError) -> Self { AppError::Parse(e) } }
impl From<&str> for AppError { fn from(s: &str) -> Self { AppError::Text(s.to_string()) } }
fn small(s: &str) -> Result<u8, AppError> {
    if s.is_empty() { Err("empty")?; }
    let n: u64 = s.trim().parse()?;
    u8::try_from(n).map_err(|_| AppError::Range(n))
}
trait Zero { fn zero() -> Self; fn is_zero(&self) -> bool; }
impl Zero for i32 { fn zero() -> Self { 0 } fn is_zero(&self) -> bool { *self == 0 } }
impl Zero for String { fn zero() -> Self { String::new() } fn is_zero(&self) -> bool { self.is_empty() } }
fn zeros<T: Zero + Clone, const N: usize>() -> [T; N] { std::array::from_fn(|_| T::zero()) }
fn boxed(n: u8) -> Box<dyn Depth> { if n == 0 { Box::new(0u8) } else { Box::new(vec![vec![n]]) } }
fn chain(n: u32) -> impl Iterator<Item = u32> + Clone { (0..n).map(|v| v * v).filter(|v| v % 3 != 0) }

#[test]
fn trait_generic_dispatch_and_conversions() {
    assert_eq!(small(" 200 "), Ok(200));
    assert_eq!(small("300"), Err(AppError::Range(300)));
    assert_eq!(small(""), Err(AppError::Text("empty".into())));
    assert!(matches!(small("x"), Err(AppError::Parse(_))));
    let z: [i32; 3] = zeros();
    assert_eq!((z, zeros::<String, 2>().iter().all(Zero::is_zero), <i32 as Zero>::zero().is_zero()), ([0; 3], true, true));
    assert_eq!((boxed(0).depth(), boxed(3).depth()), (5, 7));
    let it = chain(8);
    assert_eq!((it.clone().count(), it.sum::<u32>()), (5, 1 + 4 + 16 + 25 + 49));
    let total: i64 = ["1", "-2", "30"].iter().map(|s| s.parse::<i64>().unwrap()).sum();
    let wide: u64 = u64::from(7u8) + u64::from(true) + u64::from('a');
    let narrow: Result<i8, _> = i8::try_from(200u8);
    let text: String = ['a', 'b'].iter().collect();
    let parsed: Result<Vec<u8>, _> = "1 2 x".split(' ').map(str::parse::<u8>).collect();
    let all: Option<Vec<u8>> = [Some(1), Some(2)].into_iter().collect();
    assert_eq!((total, wide, narrow.is_err(), text.as_str(), parsed.is_err(), all), (29, 105, true, "ab", true, Some(vec![1, 2])));
    let s: Box<str> = "boxed".into();
    let v: Vec<u8> = s.into_boxed_bytes().into_vec();
    let a: std::sync::Arc<[u8]> = v.into();
    assert_eq!((a.len(), u32::from_str_radix("-0", 10).is_err(), "٣".parse::<u8>().is_err(), i16::from_str_radix("-8000", 16)), (5, true, true, Ok(i16::MIN)));
}

// ---------------------------------------------------------------------------------------------
// 5. Visibility, re-exports, shadowing, macro-made items
// ---------------------------------------------------------------------------------------------

mod outer {
    pub mod a {
        pub(super) fn sup() -> u32 { 1 }
        pub(in crate::outer) fn scoped() -> u32 { 2 }
        pub(crate) fn krate() -> u32 { 3 }
        fn private() -> u32 { 4 }
        pub fn via_private() -> u32 { private() * 10 }
        pub mod deep {
            pub(in crate::outer::a) fn only_a() -> u32 { 5 }
            pub fn up() -> u32 { super::private() + super::super::helper() }
            pub struct Hidden { pub(super) x: u32, pub y: u32 }
            impl Hidden { pub fn new() -> Self { Hidden { x: 6, y: 7 } } }
        }
        pub fn deep_sum() -> u32 { deep::only_a() + deep::Hidden::new().x }
    }
    fn helper() -> u32 { 100 }
    pub fn all() -> u32 { a::sup() + a::scoped() + a::krate() + a::via_private() + a::deep_sum() + a::deep::up() }
    pub use self::a::deep::Hidden as Shown;
    pub use a::via_private as renamed;
}
mod chain {
    mod c1 { pub fn f() -> &'static str { "c1" } pub const K: u8 = 1; pub struct Unit; impl Unit { pub fn v(&self) -> u8 { 9 } } }
    mod c2 { pub use super::c1::*; }
    pub mod c3 { pub use super::c2::{f as g, Unit, K}; }
}
mod globs {
    pub mod x { pub fn who() -> &'static str { "x" } pub fn only_x() -> u8 { 1 } pub const V: i32 = 1; }
    pub mod y { pub fn who() -> &'static str { "y" } pub const V: i32 = 2; }
    pub mod explicit_wins { use super::x::*; use super::y::who; pub fn t() -> (&'static str, u8) { (who(), only_x()) } }
    pub mod local_wins { use super::x::*; fn who() -> &'static str { "local" } pub fn t() -> (&'static str, i32) { (who(), V) } }
    pub mod block_scope { use super::x::*; pub fn t() -> i32 { let a = V; { use super::y::V; a * 10 + V } } }
    pub mod local_const { use super::y::*; const V: i32 = 3; pub fn t() -> (i32, &'static str) { (V, who()) } }
}
#[derive(Clone, Copy, PartialEq, Debug)]
enum Dir { North, East, South, West }

#[test]
fn visibility_and_reexports() {
    assert_eq!(outer::all(), 1 + 2 + 3 + 40 + 11 + 104);
    assert_eq!((outer::a::krate(), outer::renamed(), outer::Shown::new().y, outer::a::deep::Hidden::new().y), (3, 40, 7, 7));
    assert_eq!((chain::c3::g(), chain::c3::K, chain::c3::Unit.v()), ("c1", 1, 9));
    assert_eq!(globs::explicit_wins::t(), ("y", 1));
    assert_eq!(globs::local_wins::t(), ("local", 1));
    assert_eq!(globs::block_scope::t(), 12);
    assert_eq!(globs::local_const::t(), (3, "y"));
    assert_eq!((globs::x::who(), globs::y::V), ("x", 2));
    use Dir::*;
    let turn = |d: Dir| match d { North => East, East => South, South => West, West => North };
    assert_eq!([North, East, South, West].map(turn), [East, South, West, North]);
    // a local shadows an imported unit variant only as an expression: the pattern is the variant
    let pick = |d: Dir| { let north = 5; match d { North => north, other => other as i32 } };
    assert_eq!((pick(North), pick(West)), (5, 3));
    fn shadow() -> i32 { 1 }
    let a = shadow();
    let b = { fn shadow() -> i32 { 2 } shadow() }; // an item in a block is seen in the whole block
    let shadow = |x: i32| x + shadow();
    assert_eq!((a, b, shadow(10)), (1, 2, 11));
}

macro_rules! make_fns { ($($name:ident => $v:expr),* $(,)?) => { $(pub fn $name() -> i32 { $v })* } }
macro_rules! hygienic { ($e:expr) => {{ let x = 10; $e + x }} }
macro_rules! count { () => { 0usize }; ($h:tt $($t:tt)*) => { 1usize + count!($($t)*) } }
macro_rules! mul { ($a:expr, $b:expr) => { $a * $b } }
macro_rules! make_struct {
    ($n:ident { $($f:ident : $t:ty = $d:expr),* }) => {
        #[derive(Debug, PartialEq)]
        struct $n { $($f: $t),* }
        impl $n {
            const FIELDS: &'static [&'static str] = &[$(stringify!($f)),*];
            fn new() -> Self { $n { $($f: $d),* } }
        }
    };
}
macro_rules! table {
    ($($k:literal : [$($v:expr),*]);* $(;)?) => { [$(($k, vec![$($v),*].iter().sum::<i32>(), count!($($v)*))),*] };
}
macro_rules! small_pat { () => { Some(1..=3) } }
macro_rules! pair_ty { ($t:ty) => { ($t, $t) } }
macro_rules! from_crate { () => { $crate::outer::a::krate() } }
mod generated {
    make_fns!(one => 1, two => 1 + 1, who => 5);
    #[allow(unused_imports)]
    use super::globs::x::*; // the macro-made `who` wins over the glob's
    pub fn sum() -> i32 { one() + two() + who() + only_x() as i32 }
}
make_struct!(Config { width: u32 = 80, name: &'static str = "cfg", ratio: f32 = 1.5 });

#[test]
fn macro_made_items_and_hygiene() {
    assert_eq!((generated::sum(), generated::one(), generated::who()), (9, 1, 5));
    let x = 1;
    assert_eq!(hygienic!(x), 11); // the macro's `x` is another variable
    assert_eq!(hygienic!(hygienic!(x * 2)), 22);
    assert_eq!((count!(), count!(a b c), count!((a b) [c] {d e f} g)), (0, 3, 4));
    assert_eq!((mul!(1 + 2, 3 + 4), mul!(-2, mul!(2, 2 + 1))), (21, -12));
    assert_eq!(Config::new(), Config { width: 80, name: "cfg", ratio: 1.5 });
    assert_eq!(Config::FIELDS, ["width", "name", "ratio"]);
    assert_eq!(table!("a": [1, 2, 3]; "b": []; "c": [x + 1, -2]), [("a", 6, 3), ("b", 0, 0), ("c", 0, 2)]);
    let class = |o: Option<u8>| match o { small_pat!() => 1, Some(_) => 2, None => 0 };
    assert_eq!([class(Some(2)), class(Some(4)), class(None)], [1, 2, 0]);
    let p: pair_ty!(u8) = (1, 2);
    assert_eq!((p.0 + p.1, from_crate!()), (3, 3));
    assert_eq!((stringify!(a + b), concat!("x", 1, 2.5, true), line!() > 0, module_path!().is_empty()), ("a + b", "x12.5true", true, false));
}

// ---------------------------------------------------------------------------------------------
// 6. Integers, floats, calls, loops
// ---------------------------------------------------------------------------------------------

#[test]
fn int_wrapping_checked_saturating() {
    take();
    assert_eq!((bb(i8::MIN).wrapping_neg(), bb(i8::MIN).wrapping_abs(), bb(i8::MIN).checked_neg(), bb(i8::MIN).overflowing_neg()), (i8::MIN, i8::MIN, None, (i8::MIN, true)));
    assert_eq!((bb(i8::MIN).saturating_neg(), bb(i8::MIN).unsigned_abs(), bb(i8::MIN).checked_abs(), bb(i8::MIN).saturating_abs()), (127, 128, None, 127));
    assert_eq!((bb(200u8).wrapping_add(100), bb(200u8).checked_add(100), bb(200u8).saturating_add(100), bb(200u8).overflowing_add(100)), (44, None, 255, (44, true)));
    assert_eq!((bb(i32::MAX).wrapping_add(1), bb(i32::MIN).saturating_sub(1), bb(i32::MIN).checked_sub(1), bb(i32::MAX).overflowing_add(1)), (i32::MIN, i32::MIN, None, (i32::MIN, true)));
    assert_eq!((bb(i64::MIN).checked_div(-1), bb(i64::MIN).wrapping_div(-1), bb(i64::MIN).overflowing_div(-1)), (None, i64::MIN, (i64::MIN, true)));
    assert_eq!((bb(i64::MIN).wrapping_rem(-1), bb(i64::MIN).checked_rem(-1), bb(i64::MIN).overflowing_rem(-1), bb(5i64).checked_div(0)), (0, None, (0, true), None));
    assert_eq!((bb(u32::MAX).wrapping_mul(u32::MAX), bb(300i16).wrapping_mul(300), bb(u64::MAX).overflowing_mul(2), bb(i8::MIN).checked_mul(-1)), (1, 24464, (u64::MAX - 1, true), None));
    assert_eq!((bb(5u32).checked_sub(6), bb(5u32).wrapping_sub(6), bb(0u8).saturating_sub(1), bb(5u8).overflowing_sub(6)), (None, u32::MAX, 0, (255, true)));
    assert_eq!((bb(2i32).checked_pow(31), bb(2i32).wrapping_pow(31), bb(3u8).saturating_pow(6), bb(-2i32).pow(31), bb(-3i64).pow(3)), (None, i32::MIN, 255, i32::MIN, -27));
    assert_eq!((bb(-7i32).rem_euclid(3), bb(-7i32).div_euclid(3), bb(-7i32) / 3, bb(-7i32) % 3, bb(7i32).rem_euclid(-3), bb(7i32).div_euclid(-3)), (2, -3, -2, -1, 1, -2));
    assert_eq!((bb(-100i8).abs_diff(100), bb(5u8).abs_diff(250), bb(i64::MIN).abs_diff(i64::MAX), bb(i32::MIN).signum(), bb(0i8).signum()), (200, 245, u64::MAX, -1, 0));
    assert_eq!((bb(1u32).ilog2(), bb(u64::MAX).ilog2(), bb(1000u32).ilog10(), bb(0u8).checked_ilog2(), bb(999u16).ilog(10)), (0, 63, 3, None, 2));
    assert_eq!((bb(5u32).next_power_of_two(), bb(0u32).next_power_of_two(), bb(u32::MAX).checked_next_power_of_two(), bb(64u8).is_power_of_two(), bb(0u8).is_power_of_two()), (8, 1, None, true, false));
    assert_eq!((bb(i16::MAX).saturating_mul(2), bb(i16::MIN).saturating_mul(2), bb(-5i16).saturating_mul(-10000), bb(250u8).saturating_mul(2)), (i16::MAX, i16::MIN, i16::MAX, 255));
    assert_eq!((bb(7u8).checked_rem(0), bb(-128i8).checked_div(-1), bb(-128i8).wrapping_div(-1), bb(100i8).wrapping_add(100).wrapping_add(100)), (None, None, -128, 44));
    // a 128-bit add as a carry chain against the built-in one
    let mut s = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || { s ^= s << 13; s ^= s >> 7; s ^= s << 17; s };
    for _ in 0..200 {
        let (a, b) = ((next(), next() | 1 << 63), (next(), next()));
        let (lo, c1) = a.0.overflowing_add(b.0);
        let (hi, c2) = a.1.overflowing_add(b.1);
        let (hi, c3) = hi.overflowing_add(c1 as u64);
        let wide = ((a.1 as u128) << 64 | a.0 as u128).overflowing_add((b.1 as u128) << 64 | b.0 as u128);
        assert_eq!(((hi as u128) << 64 | lo as u128, c2 | c3), wide);
    }
    // the checks that stay in every profile
    assert!(catch_unwind(|| bb(1i32) / bb(0)).is_err());
    assert!(catch_unwind(|| bb(1u64) % bb(0)).is_err());
    assert!(catch_unwind(|| bb(i32::MIN) / bb(-1)).is_err());
    assert!(catch_unwind(|| bb(i64::MIN) % bb(-1)).is_err());
    assert!(catch_unwind(|| bb([1u8, 2, 3])[bb(3usize)]).is_err());
    assert!(catch_unwind(|| bb(&[1u8, 2, 3][..])[bb(2usize)..bb(1usize)].len()).is_err());
    assert!(catch_unwind(|| bb(None::<u8>).unwrap()).is_err());
}

#[test]
fn int_shifts_and_rotates() {
    assert_eq!((bb(1u32).wrapping_shl(32), bb(1u32).wrapping_shl(33), bb(1u32).checked_shl(32), bb(1u32).overflowing_shl(33)), (1, 2, None, (2, true)));
    assert_eq!((bb(0x80u8).wrapping_shr(8), bb(0x80u8).wrapping_shr(15), bb(1u64).wrapping_shl(64), bb(1u64).wrapping_shl(127)), (0x80, 1, 1, 1 << 63));
    assert_eq!((bb(-8i32) >> 1, bb(-1i64) >> 63, bb(-1i32) as u32 >> 31, bb(-128i8) >> 7, bb(1i8) << 7, bb(i16::MIN) >> 15), (-4, -1, 1, -1, -128, -1));
    assert_eq!((bb(1u64) << bb(40u8), bb(1u8) << bb(7i64), bb(0xf0u8) >> bb(4usize), bb(-1i16) << bb(15u128)), (1 << 40, 128, 15, i16::MIN));
    assert_eq!((bb(1u32).unbounded_shl(32), bb(u32::MAX).unbounded_shr(40), bb(-1i32).unbounded_shr(99), bb(1u8).unbounded_shl(7)), (0, 0, -1, 128));
    let one = bb(1u128);
    assert_eq!((one << 64, one << 127, (bb(u128::MAX) >> 64) as u64, (one << 100 | 5) >> 99, one << 63 << 1), (0x1_0000_0000_0000_0000, 1 << 127, u64::MAX, 2, 1 << 64));
    assert_eq!((bb(i128::MIN) >> 127, bb(i128::MIN) >> 64, bb(-1i128) >> 1, bb(i128::MIN) >> 63, bb(i128::MAX) >> 126), (-1, -(1 << 63), -1, -(1i128 << 64), 1));
    assert_eq!((one.wrapping_shl(128), one.wrapping_shl(129), bb(u128::MAX).wrapping_shr(255), one.checked_shl(128)), (1, 2, 1, None));
    for k in [0u32, 1, 31, 32, 33, 63, 64, 65, 95, 96, 127] {
        let v = bb(0x8000_0000_0000_0001_8000_0000_0000_0001u128);
        let (hi, lo) = ((v >> 64) as u64, v as u64);
        let left = if k == 0 { (hi, lo) } else if k < 64 { (hi << k | lo >> (64 - k), lo << k) } else { (lo << (k - 64), 0) };
        let right = if k == 0 { (hi, lo) } else if k < 64 { (hi >> k, lo >> k | hi << (64 - k)) } else { (0, hi >> (k - 64)) };
        assert_eq!((v << bb(k), v >> bb(k)), ((left.0 as u128) << 64 | left.1 as u128, (right.0 as u128) << 64 | right.1 as u128), "shift {k}");
        assert_eq!(v.rotate_left(bb(k)), if k == 0 { v } else { v << k | v >> (128 - k) }, "rotate {k}");
    }
    assert_eq!((bb(0b1000_0001u8).rotate_left(1), bb(0x1234_5678u32).rotate_right(8), bb(1u16).rotate_right(1), bb(0xabu8).rotate_left(8)), (3, 0x7812_3456, 0x8000, 0xab));
    assert_eq!((bb(-2i8).rotate_left(1), bb(i64::MIN).rotate_left(1), bb(1u64).rotate_left(64 + 3)), (-3, 1, 8));
    // bit fields packed by hand: 5 + 11 + 16 + 32 bits
    let pack = |a: u8, b: u16, c: u16, d: u32| (a as u64 & 0x1f) | (b as u64 & 0x7ff) << 5 | (c as u64) << 16 | (d as u64) << 32;
    let unpack = |w: u64| ((w & 0x1f) as u8, (w >> 5 & 0x7ff) as u16, (w >> 16) as u16, (w >> 32) as u32);
    let w = bb(pack)(0xff, 0xffff, 0xbeef, 0xdead_0001);
    assert_eq!((w, unpack(bb(w))), (0xdead_0001_beef_ffff, (0x1f, 0x7ff, 0xbeef, 0xdead_0001)));
    let signed_field = |w: u32, lo: u32, bits: u32| ((w << (32 - lo - bits)) as i32) >> (32 - bits);
    assert_eq!((signed_field(bb(0b1110_0000), 5, 3), signed_field(bb(0b0110_0000), 5, 3), signed_field(bb(u32::MAX), 0, 32)), (-1, 3, -1));
}

#[test]
fn int_and_float_casts() {
    assert_eq!((bb(-1i8) as u8, bb(-1i8) as u32, bb(-1i8) as u64, bb(255u8) as i8, bb(0x1ffu32) as u8, bb(0x8000u16) as i16 as i32), (255, u32::MAX, u64::MAX, -1, 0xff, -32768));
    assert_eq!((bb(u64::MAX) as i32, bb(i64::MIN) as i32, bb(3_000_000_000u32) as i32, bb(-1i32) as u128, bb(i128::MIN) as i64, bb(-1isize) as usize), (-1, 0, -1_294_967_296, u128::MAX, 0, usize::MAX));
    assert_eq!((bb(-2i16) as u16 as i64, bb(-2i16) as i64 as u64, bb(0xffu8) as i8 as i16 as u16, bb(-1i64) as u8 as char), (65534, u64::MAX - 1, 0xffff, 'ÿ'));
    assert_eq!((bb(300.7f32) as u8, bb(-5.9f64) as u8, bb(f64::NAN) as i32, bb(f64::INFINITY) as i64, bb(f64::NEG_INFINITY) as i64), (255, 0, 0, i64::MAX, i64::MIN));
    assert_eq!((bb(-1.9f32) as i32, bb(1e10f64) as i32, bb(2.5f32) as i8, bb(-128.9f64) as i8, bb(255.999f64) as u8, bb(-0.99f32) as u32), (-1, i32::MAX, 2, -128, 255, 0));
    assert_eq!((bb(4_294_967_295.0f64) as u32, bb(4_294_967_296.0f64) as u32, bb(1e20f32) as u64, bb(-1e20f32) as i64, bb(f32::NAN) as u128), (u32::MAX, u32::MAX, u64::MAX, i64::MIN, 0));
    assert_eq!((bb(16_777_217i32) as f32, bb(u64::MAX) as f64, bb(u64::MAX) as f64 as u64, bb(i64::MAX) as f32 as i64, bb(u128::MAX) as f32), (16_777_216.0, 18_446_744_073_709_551_616.0, u64::MAX, i64::MAX, f32::INFINITY));
    assert_eq!((bb(0.1f32) as f64, bb(1e40f64) as f32, bb(1e-50f64) as f32, bb(16_777_217.0f64) as f32, bb(-0.0f64) as f32), (0.100_000_001_490_116_12, f32::INFINITY, 0.0, 16_777_216.0, 0.0));
    assert!((bb(-0.0f64) as f32).is_sign_negative() && (bb(f64::NAN) as f32).is_nan() && bb(i64::MIN) as f64 == -9_223_372_036_854_775_808.0);
    assert_eq!((bb(9_007_199_254_740_993u64) as f64, bb(9_007_199_254_740_995i64) as f64, bb(-9_007_199_254_740_993i64) as f64), (9_007_199_254_740_992.0, 9_007_199_254_740_996.0, -9_007_199_254_740_992.0));
    assert_eq!((bb('a') as u8, bb(0xe9u8) as char, bb('é') as u32, bb('\u{1F600}') as u8, bb('\u{1F600}') as u16, bb('\u{10ffff}') as i32), (97, 'é', 0xe9, 0, 0xf600, 0x10_ffff));
    assert_eq!((char::from_u32(bb(0xd800)), char::from_u32(bb(0x11_0000)), char::from_digit(bb(11), 16), bb('z').to_digit(36), bb('7').to_digit(7)), (None, None, Some('b'), Some(35), None));
    assert_eq!((bb(true) as i32, bb(false) as u8, bb(true) as u128, bb(true) as usize * 3, u8::from(bb(true)) << 7), (1, 0, 1, 3, 128));
    let mut sum = 0i64;
    for v in bb([-3i16, i16::MIN, i16::MAX, -1]) { sum += v as i64 * 0x1_0000; sum ^= v as u8 as i64; }
    assert_eq!(sum, ((((-3i64 * 65536) ^ 0xfd) + -32768 * 65536 ^ 0) + 32767 * 65536 ^ 0xff) + -65536 ^ 0xff);
}

#[test]
fn float_nan_zero_and_rounding() {
    use std::cmp::Ordering;
    let nan = bb(f32::NAN);
    assert!(nan != nan && !(nan == nan) && !(nan < 1.0) && !(nan > 1.0) && !(nan <= nan) && !(nan >= nan));
    assert_eq!((nan.partial_cmp(&nan), nan.max(1.0), bb(1.0f32).min(nan), nan.min(nan).is_nan(), nan.clamp(0.0, 1.0).is_nan()), (None, 1.0, 1.0, true, true));
    let (nz, pz) = (bb(-0.0f64), bb(0.0f64));
    assert!(nz == pz && nz.to_bits() == 1 << 63 && pz.to_bits() == 0 && nz.is_sign_negative() && !(nz < pz));
    assert_eq!((1.0 / nz, 1.0 / pz, (pz / pz).is_nan(), (f64::INFINITY - bb(f64::INFINITY)).is_nan(), (nz + pz).to_bits(), (nz + nz).to_bits(), (nz * -1.0).to_bits()), (f64::NEG_INFINITY, f64::INFINITY, true, true, 0, 1 << 63, 0));
    assert_eq!((nz.total_cmp(&pz), bb(f64::NAN).total_cmp(&f64::INFINITY), (-bb(f64::NAN)).total_cmp(&f64::NEG_INFINITY), f64::NAN.to_bits(), f32::NAN.to_bits()), (Ordering::Less, Ordering::Greater, Ordering::Less, 0x7ff8_0000_0000_0000, 0x7fc0_0000));
    assert_eq!((bb(0.1f64) + bb(0.2f64), bb(0.1f32) + bb(0.2f32) == 0.3f32, bb(0.1f64) + bb(0.2f64) == 0.3f64, (bb(1e8f32) + 1.0) - 1e8, (bb(1e16f64) + 1.0) - 1e16), (0.300_000_000_000_000_04, true, false, 0.0, 0.0));
    assert_eq!((bb(f32::MAX) + bb(f32::MAX), bb(f32::MIN_POSITIVE) / 2.0 > 0.0, bb(1.0f64) + f64::EPSILON / 2.0, bb(1.0f64) + f64::EPSILON > 1.0, bb(f64::MAX) * 2.0), (f32::INFINITY, true, 1.0, true, f64::INFINITY));
    assert_eq!((bb(2.5f64).round(), bb(-2.5f64).round(), bb(2.5f64).round_ties_even(), bb(3.5f64).round_ties_even(), bb(-0.5f64).floor(), bb(-1.7f64).trunc(), bb(1.2f32).ceil()), (3.0, -3.0, 2.0, 4.0, -1.0, -1.0, 2.0));
    assert!(bb(-0.5f64).ceil().is_sign_negative() && bb(-0.4f64).round().is_sign_negative() && bb(0.49999999999999994f64).round() == 0.0);
    assert_eq!((bb(-0.0f64).signum(), bb(0.0f64).signum(), bb(f64::NAN).signum().is_nan(), bb(3.0f64).copysign(nz), bb(-0.0f32).abs().to_bits(), bb(-7.5f64).fract()), (-1.0, 1.0, true, -3.0, 0, -0.5));
    assert_eq!((bb(2.0f64).sqrt(), bb(-1.0f64).sqrt().is_nan(), bb(-0.0f64).sqrt().to_bits(), bb(2.0f64).mul_add(3.0, 4.0), bb(0.1f64).mul_add(10.0, -1.0)), (1.414_213_562_373_095_1, true, 1 << 63, 10.0, 5.551_115_123_125_783e-17));
    assert_eq!((bb(5.5f64) % 2.0, bb(-5.5f64) % 2.0, bb(-5.5f64).rem_euclid(2.0), bb(5.5f64) % f64::INFINITY, (bb(5.5f64) % 0.0).is_nan(), bb(7.0f32).div_euclid(-2.0)), (1.5, -1.5, 0.5, 5.5, true, -3.0));
    assert_eq!((f32::from_bits(bb(0x3f80_0000)), bb(1.5f32).to_bits(), bb(-2.0f64).to_bits(), bb(1.0f64).to_le_bytes(), f64::from_bits(bb(1)) > 0.0), (1.0, 0x3fc0_0000, 0xc000_0000_0000_0000, [0, 0, 0, 0, 0, 0, 0xf0, 0x3f], true));
    let tenth: f64 = (0..10).map(|_| bb(0.1f64)).sum();
    assert_eq!((tenth, (0..10).fold(0.0f32, |a, _| a + bb(0.1f32))), (0.999_999_999_999_999_9, 1.000_000_1));
    let mut all = bb([1.0, f64::NAN, -0.0, f64::NEG_INFINITY, 0.0, -1.0, f64::INFINITY, -f64::NAN]);
    all.sort_by(f64::total_cmp);
    assert_eq!(all.map(f64::to_bits), [-f64::NAN, f64::NEG_INFINITY, -1.0, -0.0, 0.0, 1.0, f64::INFINITY, f64::NAN].map(f64::to_bits));
    let parse = |s: &str| s.parse::<f64>();
    assert_eq!((parse("1e3"), parse("-0").map(f64::to_bits), parse(".5"), parse("5."), parse("inf"), parse("0x10").is_err(), parse("1_0").is_err(), parse("NaN").map(f64::is_nan)), (Ok(1000.0), Ok(1 << 63), Ok(0.5), Ok(5.0), Ok(f64::INFINITY), true, true, Ok(true)));
    assert_eq!((parse("0.1").map(f64::to_bits), parse("1.7976931348623159e308"), parse("4.9e-324").map(f64::to_bits), parse("2.4703282292062327e-324").map(f64::to_bits)), (Ok(0x3fb9_9999_9999_999a), Ok(f64::INFINITY), Ok(1), Ok(0)));
}

#[derive(Clone, Copy, PartialEq, Debug)]
#[repr(C)]
struct Big { a: u64, b: f64, c: u32, d: i16, e: [u8; 5], f: f32 }
#[derive(Clone, Copy, PartialEq, Debug)]
#[repr(C)]
struct P16 { a: u64, b: u64 }
#[derive(Clone, Copy, PartialEq, Debug)]
#[repr(C)]
struct Hfa { x: f32, y: f32, z: f32, w: f32 }
#[derive(Clone, Copy, PartialEq, Debug)]
#[repr(C)]
struct Mixed { f: f64, i: u64 }
#[derive(Clone, Copy, PartialEq, Debug)]
#[repr(C)]
struct Small3 { a: u8, b: u16, c: u8 }
#[derive(Clone, Copy, PartialEq, Debug)]
#[repr(C)]
struct F3 { a: f64, b: f64, c: f64 }

#[inline(never)]
fn many(i0: i64, i1: i64, i2: i64, i3: i64, i4: i64, i5: i64, i6: i64, i7: i64, i8: i64, i9: i64,
        f0: f64, f1: f64, f2: f64, f3: f64, f4: f64, f5: f64, f6: f64, f7: f64, f8: f64, f9: f64,
        p: P16, h: Hfa, m: Mixed, last: u8) -> Big {
    let is = i0 + 2 * i1 + 3 * i2 + 4 * i3 + 5 * i4 + 6 * i5 + 7 * i6 + 8 * i7 + 9 * i8 + 10 * i9;
    let fs = f0 + 2.0 * f1 + 3.0 * f2 + 4.0 * f3 + 5.0 * f4 + 6.0 * f5 + 7.0 * f6 + 8.0 * f7 + 9.0 * f8 + 10.0 * f9;
    Big { a: is as u64 + p.a * 3 + p.b, b: fs + m.f + h.x as f64 + h.w as f64, c: m.i as u32 + last as u32, d: (h.y + h.z) as i16, e: [last; 5], f: h.x * h.y }
}
extern "C" fn c_many(i0: i64, i1: i64, i2: i64, i3: i64, i4: i64, i5: i64, i6: i64, i7: i64, i8: i64, i9: i64,
                     f0: f64, f1: f64, f2: f64, f3: f64, f4: f64, f5: f64, f6: f64, f7: f64, f8: f64, f9: f64,
                     p: P16, h: Hfa, m: Mixed, last: u8) -> Big {
    many(i9, i8, i7, i6, i5, i4, i3, i2, i1, i0, f9, f8, f7, f6, f5, f4, f3, f2, f1, f0, p, h, m, last)
}
#[inline(never)]
fn interleaved(a: u8, x: f32, b: i16, y: f64, c: u32, z: f32, d: i64, w: f64, e: u128, s: &str, o: Option<u32>, t: (u8, u64), arr: [u16; 3], f: bool, g: char, h: i128) -> (u128, f64, String) {
    (e + a as u128 + c as u128 + t.1 as u128 + arr[2] as u128 + o.unwrap_or(0) as u128, x as f64 + y + z as f64 + w + b as f64 + d as f64 + h as f64, format!("{s}{f}{g}{}", t.0))
}
#[inline(never)]
fn odd(a1: u64, a2: u64, a3: u64, a4: u64, a5: u64, a6: u64, a7: u64, big: u128, tail: u64, neg: i128) -> u128 {
    big.wrapping_mul(2) + (a1 + a2 + a3 + a4 + a5 + a6 + a7) as u128 + tail as u128 * 1000 + (neg as u128 & 0xff)
}
extern "C" fn c_odd(a1: u64, a2: u64, a3: u64, a4: u64, a5: u64, a6: u64, a7: u64, big: u128, tail: u64, neg: i128) -> u128 {
    odd(a7, a6, a5, a4, a3, a2, a1, big, tail, neg)
}
extern "C" fn c_p16(p: P16) -> P16 { P16 { a: p.b, b: p.a + 1 } }
extern "C" fn c_hfa(h: Hfa, k: f32) -> Hfa { Hfa { x: h.w * k, y: h.z * k, z: h.y * k, w: h.x * k } }
extern "C" fn c_mixed(m: Mixed, n: u64, g: f64) -> Mixed { Mixed { f: m.i as f64 + g, i: m.f as u64 + n } }
extern "C" fn c_small(s: Small3, t: Small3) -> Small3 { Small3 { a: s.c + t.a, b: s.b + t.b, c: s.a + t.c } }
extern "C" fn c_f3(v: F3, w: F3) -> F3 { F3 { a: v.a + w.c, b: v.b * w.b, c: v.c - w.a } }
extern "C" fn c_big(b: Big, k: u8, c: Big) -> Big { Big { a: b.a + c.a, b: b.b - c.b, c: b.c ^ c.c, d: b.d + k as i16, e: [b.e[0], c.e[1], k, b.e[3], c.e[4]], f: b.f + c.f } }
extern "C" fn c_narrow(a: i8, b: u8, c: i16, d: u16, e: i32, f: u32, g: i8, h: u8, i: i8, j: i16, k: u8, l: bool) -> i64 {
    a as i64 + b as i64 * 2 + c as i64 * 3 + d as i64 * 4 + e as i64 * 5 + f as i64 * 6 + g as i64 * 7 + h as i64 * 8 + i as i64 * 9 + j as i64 * 10 + k as i64 * 11 + l as i64 * 12
}
#[inline(never)]
fn grow(n: u32, acc: Big) -> Big {
    if n == 0 { return acc; }
    let next = Big { a: acc.a * 3 + n as u64, b: acc.b / 2.0, c: acc.c.rotate_left(n), d: -acc.d, e: [acc.e[4], acc.e[0], acc.e[1], acc.e[2], acc.e[3]], f: acc.f + 0.5 };
    grow(n - 1, next)
}
#[inline(never)]
fn returns(v: u64) -> (u128, [u64; 4], Option<u64>, Result<u128, u8>, (u8, f32, u64, f64), [u8; 3], char, bool) {
    ((v as u128) << 70, [v, v + 1, v + 2, v + 3], v.checked_sub(1), if v > 5 { Ok(v as u128 * 3) } else { Err(v as u8) }, (v as u8, v as f32 / 2.0, !v, -(v as f64)), [v as u8; 3], char::from(v as u8), v % 2 == 1)
}

#[test]
fn call_many_arguments_and_big_returns() {
    let (p, h, m) = (P16 { a: 100, b: 7 }, Hfa { x: 1.5, y: 2.5, z: 3.5, w: 4.5 }, Mixed { f: 0.25, i: 1000 });
    let want = Big { a: 692, b: 198.75, c: 1009, d: 6, e: [9; 5], f: 3.75 };
    let f = bb(many as fn(i64, i64, i64, i64, i64, i64, i64, i64, i64, i64, f64, f64, f64, f64, f64, f64, f64, f64, f64, f64, P16, Hfa, Mixed, u8) -> Big);
    assert_eq!(f(1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 0.5, 1.0, 1.5, 2.0, 2.5, 3.0, 3.5, 4.0, 4.5, 5.0, p, h, m, 9), want);
    let c = bb(c_many as extern "C" fn(i64, i64, i64, i64, i64, i64, i64, i64, i64, i64, f64, f64, f64, f64, f64, f64, f64, f64, f64, f64, P16, Hfa, Mixed, u8) -> Big);
    assert_eq!(c(10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 5.0, 4.5, 4.0, 3.5, 3.0, 2.5, 2.0, 1.5, 1.0, 0.5, p, h, m, 9), want);
    let i = bb(interleaved as fn(u8, f32, i16, f64, u32, f32, i64, f64, u128, &str, Option<u32>, (u8, u64), [u16; 3], bool, char, i128) -> (u128, f64, String));
    assert_eq!(i(1, 0.5, -2, 0.25, 3, 1.5, -4, 2.0, 1 << 100, "s", Some(5), (6, 7), [8, 9, 10], true, 'g', -11), ((1 << 100) + 26, -12.75, "strueg6".to_string()));
    let o = bb(odd as fn(u64, u64, u64, u64, u64, u64, u64, u128, u64, i128) -> u128);
    assert_eq!(o(1, 2, 3, 4, 5, 6, 7, (1 << 64) + 5, 9, -1), (1 << 65) + 9293);
    let co = bb(c_odd as extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u128, u64, i128) -> u128);
    assert_eq!(co(1, 2, 3, 4, 5, 6, 7, (1 << 64) + 5, 9, -1), (1 << 65) + 9293);
    assert_eq!(bb(c_p16 as extern "C" fn(P16) -> P16)(p), P16 { a: 7, b: 101 });
    assert_eq!(bb(c_hfa as extern "C" fn(Hfa, f32) -> Hfa)(h, 2.0), Hfa { x: 9.0, y: 7.0, z: 5.0, w: 3.0 });
    assert_eq!(bb(c_mixed as extern "C" fn(Mixed, u64, f64) -> Mixed)(Mixed { f: 9.75, i: 3 }, 1, 0.5), Mixed { f: 3.5, i: 10 });
    assert_eq!(bb(c_small as extern "C" fn(Small3, Small3) -> Small3)(Small3 { a: 1, b: 0x1234, c: 3 }, Small3 { a: 10, b: 0x1000, c: 30 }), Small3 { a: 13, b: 0x2234, c: 31 });
    assert_eq!(bb(c_f3 as extern "C" fn(F3, F3) -> F3)(F3 { a: 1.0, b: 2.0, c: 3.0 }, F3 { a: 0.5, b: 4.0, c: 8.0 }), F3 { a: 9.0, b: 8.0, c: 2.5 });
    let b2 = Big { a: 1, b: 0.75, c: 0xff, d: -6, e: [1, 2, 3, 4, 5], f: 0.25 };
    assert_eq!(bb(c_big as extern "C" fn(Big, u8, Big) -> Big)(want, 4, b2), Big { a: 693, b: 198.0, c: 1009 ^ 0xff, d: 10, e: [9, 2, 4, 9, 5], f: 4.0 });
    let n = bb(c_narrow as extern "C" fn(i8, u8, i16, u16, i32, u32, i8, u8, i8, i16, u8, bool) -> i64);
    assert_eq!(n(-1, 255, -1, 65535, -1, u32::MAX, -128, 200, -2, -300, 250, true), -1 + 510 - 3 + 262_140 - 5 + 25_769_803_770 - 896 + 1600 - 18 - 3000 + 2750 + 12);
    assert_eq!(bb(grow as fn(u32, Big) -> Big)(5, b2), Big { a: 243 + 5 * 81 + 4 * 27 + 3 * 9 + 2 * 3 + 1, b: 0.75 / 32.0, c: 0xff_u32.rotate_left(15), d: 6, e: [1, 2, 3, 4, 5], f: 2.75 });
    assert_eq!(bb(returns as fn(u64) -> (u128, [u64; 4], Option<u64>, Result<u128, u8>, (u8, f32, u64, f64), [u8; 3], char, bool))(65), (65 << 70, [65, 66, 67, 68], Some(64), Ok(195), (65, 32.5, !65, -65.0), [65; 3], 'A', true));
    assert_eq!(returns(bb(0)), (0, [0, 1, 2, 3], None, Err(0), (0, 0.0, u64::MAX, -0.0), [0; 3], '\0', false));
}

const fn crc_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 { c = if c & 1 != 0 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 }; k += 1; }
        t[i] = c;
        i += 1;
    }
    t
}
static CRC: [u32; 256] = crc_table();
fn crc32(data: &[u8]) -> u32 { !data.iter().fold(!0u32, |c, &b| CRC[((c ^ b as u32) & 0xff) as usize] ^ (c >> 8)) }
fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &x in data { a = (a + x as u32) % 65521; b = (b + a) % 65521; }
    b << 16 | a
}
fn fnv1a(data: &[u8]) -> u64 { data.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3)) }

#[test]
fn tight_loops_known_answers() {
    assert_eq!((crc32(bb(b"123456789")), crc32(bb(b"")), CRC[1], CRC[255]), (0xcbf4_3926, 0, 0x7707_3096, 0x2d02_ef8d));
    assert_eq!((adler32(bb(b"Wikipedia")), fnv1a(bb(b"hello")), fnv1a(bb(b"a")), fnv1a(bb(b""))), (0x11e6_0398, 0xa430_d846_80aa_bd0b, 0xaf63_dc4c_8601_ec8c, 0xcbf2_9ce4_8422_2325));
    let mut s = bb(88_172_645_463_325_252u64);
    let mut next = || { s ^= s << 13; s ^= s >> 7; s ^= s << 17; s };
    assert_eq!([next(), next(), next()], [8_748_534_153_485_358_512, 3_040_900_993_826_735_515, 3_453_997_556_048_239_312]);
    // lane-wise byte and word loops, each against a second way of computing it
    let a: Vec<u8> = (0..1000).map(|_| (next() >> 56) as u8).collect();
    let b: Vec<u8> = (0..1000).map(|_| (next() >> 48) as u8).collect();
    let mut sat = vec![0u8; 1000];
    for ((o, x), y) in sat.iter_mut().zip(&a).zip(&b) { *o = x.saturating_add(*y); }
    let mut wrap = a.clone();
    for i in 0..wrap.len() { wrap[i] = wrap[i].wrapping_add(b[i]); }
    for i in 0..1000 {
        let wide = a[i] as u16 + b[i] as u16;
        assert_eq!((sat[i] as u16, wrap[i] as u16), (wide.min(255), wide & 0xff), "lane {i}");
    }
    let sad: u32 = a.iter().zip(&b).map(|(x, y)| x.abs_diff(*y) as u32).sum();
    let sad2: i64 = (0..1000).map(|i| (a[i] as i64 - b[i] as i64).abs()).sum();
    let (lo, hi) = a.iter().fold((u8::MAX, u8::MIN), |(lo, hi), &v| (lo.min(v), hi.max(v)));
    let mut sorted = a.clone();
    sorted.sort_unstable();
    assert_eq!((sad as i64, lo, hi), (sad2, sorted[0], sorted[999]));
    let dot: i32 = a.iter().zip(&b).map(|(&x, &y)| (x as i8 as i16 * y as i8 as i16) as i32).sum();
    let dot2: i64 = a.iter().zip(&b).map(|(&x, &y)| x as i8 as i64 * y as i8 as i64).sum();
    assert_eq!(dot as i64, dot2);
    let squares: u16 = (0..1000u16).fold(0, |acc, i| acc.wrapping_add(i.wrapping_mul(i)));
    assert_eq!(squares as u64, (999u64 * 1000 * 1999 / 6) % 65536);
    let mut prefix = a.clone();
    for i in 1..prefix.len() { prefix[i] = prefix[i].wrapping_add(prefix[i - 1]); }
    assert_eq!(prefix[999] as u32, a.iter().map(|&v| v as u32).sum::<u32>() & 0xff);
    let mut hist = [0u32; 256];
    for &v in &a { hist[v as usize] += 1; }
    assert_eq!((hist.iter().sum::<u32>(), hist[sorted[0] as usize], hist.iter().zip(0u32..).map(|(n, v)| n * v).sum::<u32>()), (1000, sorted.iter().take_while(|&&v| v == sorted[0]).count() as u32, a.iter().map(|&v| v as u32).sum()));
    let floats: Vec<f32> = a.iter().map(|&v| v as f32 * 0.25).collect();
    let (mut s1, mut s2) = (0.0f32, 0.0f64);
    for &f in &floats { s1 += f; s2 += f as f64; }
    assert_eq!((s1 as f64, s2), (a.iter().map(|&v| v as u64).sum::<u64>() as f64 * 0.25, a.iter().map(|&v| v as u64).sum::<u64>() as f64 * 0.25));
    assert_eq!(crc32(&a) ^ crc32(&b), bb(crc32)(&a) ^ b.chunks(7).fold(!0u32, |c, ch| ch.iter().fold(c, |c, &x| CRC[((c ^ x as u32) & 0xff) as usize] ^ (c >> 8))) ^ !0);
}

// ---------------------------------------------------------------------------------------------
// 7. Const generics, const evaluation, zero-sized types
// ---------------------------------------------------------------------------------------------

fn sum_array<const N: usize>(a: [i32; N]) -> i32 { a.iter().sum() }
fn concat<const A: usize, const B: usize>(a: [u8; A], b: [u8; B]) -> Vec<u8> { a.into_iter().chain(b).collect() }
fn first_or<T: Copy, const N: usize>(a: &[T; N], d: T) -> T { if N == 0 { d } else { a[0] } }
fn bytes_of<T, const N: usize>() -> usize { std::mem::size_of::<[T; N]>() }
fn tag<const C: char, const B: bool>() -> (char, bool) { (C, B) }
#[derive(Debug, PartialEq, Clone, Copy)]
struct Matrix<const R: usize, const C: usize>([[i64; C]; R]);
impl<const R: usize, const C: usize> Matrix<R, C> {
    const CELLS: usize = R * C;
    fn mul<const K: usize>(&self, o: &Matrix<C, K>) -> Matrix<R, K> {
        Matrix(std::array::from_fn(|r| std::array::from_fn(|k| (0..C).map(|c| self.0[r][c] * o.0[c][k]).sum())))
    }
    fn transpose(&self) -> Matrix<C, R> { Matrix(std::array::from_fn(|c| std::array::from_fn(|r| self.0[r][c]))) }
}
struct Ring<T, const N: usize = 4> { data: [Option<T>; N], head: usize, len: usize }
impl<T, const N: usize> Ring<T, N> {
    fn new() -> Self { Ring { data: std::array::from_fn(|_| None), head: 0, len: 0 } }
    fn push(&mut self, v: T) -> Option<T> {
        let at = (self.head + self.len) % N;
        let old = self.data[at].replace(v);
        if self.len == N { self.head = (self.head + 1) % N; } else { self.len += 1; }
        old
    }
    fn pop(&mut self) -> Option<T> {
        if self.len == 0 { return None; }
        let v = self.data[self.head].take();
        self.head = (self.head + 1) % N;
        self.len -= 1;
        v
    }
}
trait Len { const LEN: usize; fn doubled() -> usize { Self::LEN * 2 } }
impl<const N: usize> Len for [u8; N] { const LEN: usize = N; }
impl<T: Len, const N: usize> Len for [T; N] { const LEN: usize = N * T::LEN; }

#[test]
fn const_generic_arrays() {
    assert_eq!((sum_array([1, 2, 3]), sum_array([]), sum_array([7; 100])), (6, 0, 700));
    assert_eq!((concat([1, 2], [3]), concat([], [9; 2]), concat::<0, 0>([], [])), (vec![1, 2, 3], vec![9, 9], vec![]));
    assert_eq!((first_or(&[4u8, 5], 0), first_or::<u8, 0>(&[], 9), first_or(&[[1u16; 2]; 3], [0; 2])), (4, 9, [1, 1]));
    assert_eq!((bytes_of::<u16, 5>(), bytes_of::<u64, 0>(), bytes_of::<(), 1000>(), bytes_of::<[u8; 3], 3>()), (10, 0, 0, 9));
    assert_eq!((tag::<'x', true>(), tag::<'\u{1F600}', false>()), (('x', true), ('\u{1F600}', false)));
    let a = Matrix([[1, 2, 3], [4, 5, 6]]);
    let b = Matrix([[7, 8], [9, 10], [11, 12]]);
    assert_eq!((a.mul(&b), b.mul(&a).0[2], a.transpose(), Matrix::<2, 3>::CELLS, Matrix::<0, 9>::CELLS), (Matrix([[58, 64], [139, 154]]), [59, 82, 105], Matrix([[1, 4], [2, 5], [3, 6]]), 6, 0));
    let mut ring: Ring<String> = Ring::new();
    let pushed: Vec<Option<String>> = (0..6).map(|i| ring.push(i.to_string())).collect();
    assert_eq!(pushed, [None, None, None, None, Some("0".to_string()), Some("1".to_string())]);
    assert_eq!((ring.pop(), ring.pop(), ring.len), (Some("2".to_string()), Some("3".to_string()), 2));
    let mut tiny = Ring::<u8, 1>::new();
    assert_eq!((tiny.push(1), tiny.push(2), tiny.pop(), tiny.pop()), (None, Some(1), Some(2), None));
    assert_eq!((<[u8; 3]>::LEN, <[[u8; 3]; 4]>::LEN, <[[[u8; 2]; 0]; 5]>::doubled(), <[[[u8; 2]; 3]; 5]>::doubled()), (3, 12, 0, 60));
    let squares: [u32; 6] = std::array::from_fn(|i| (i * i) as u32);
    let words = squares.map(|v| v.to_string());
    let Ok(quad) = <[u8; 4]>::try_from(&[1u8, 2, 3, 4, 5][1..]) else { panic!("four bytes") };
    assert_eq!((words.concat(), u32::from_le_bytes(quad), <[u8; 4]>::try_from(&[1u8, 2][..]).is_err(), squares < [0, 1, 4, 9, 16, 26], [[0u8; 3]; 2] == [[0; 3], [0; 3]]), ("01491625".to_string(), 0x0504_0302, true, true, true));
}

const fn fib(n: u32) -> u64 { let (mut a, mut b, mut i) = (0u64, 1u64, 0); while i < n { (a, b) = (b, a + b); i += 1; } a }
const fn gcd(a: u64, b: u64) -> u64 { if b == 0 { a } else { gcd(b, a % b) } }
const fn vowels(s: &str) -> usize {
    let (b, mut i, mut n) = (s.as_bytes(), 0, 0);
    while i < b.len() { if matches!(b[i], b'a' | b'e' | b'i' | b'o' | b'u') { n += 1; } i += 1; }
    n
}
const FIBS: [u64; 12] = { let mut t = [0; 12]; let mut i = 0; while i < 12 { t[i] = fib(i as u32); i += 1; } t };
const WRAP: (u8, i32, i64, i32, u128, char) = (250u8.wrapping_add(10), i32::MIN.wrapping_abs(), -17 >> 2, -7 / 2, u128::MAX / 3, (b'a' + 3) as char);
const THIRD: f64 = 1.0 / 3.0;
const BYTES: &[u8] = &[1, 2, 3];
const NESTED: Option<(&str, [i8; 2])> = Some(("n", [-1, 1]));
static POWERS: [u64; 8] = { let mut t = [1u64; 8]; let mut i = 1; while i < 8 { t[i] = t[i - 1] * 10; i += 1; } t };
static NAMES: [&str; 3] = ["zero", "one", "two"];
static LONGEST: &&str = &NAMES[0];
static OPS: [fn(i32, i32) -> i32; 3] = [|a, b| a + b, |a, b| a * b, i32::pow_like];
trait PowLike { fn pow_like(self, e: Self) -> Self; }
impl PowLike for i32 { fn pow_like(self, e: i32) -> i32 { self.pow(e as u32) } }
struct Mask<const N: u32>;
impl<const N: u32> Mask<N> { const BITS: u64 = if N >= 64 { u64::MAX } else { (1 << N) - 1 }; const NEXT: u64 = Self::BITS.wrapping_add(1); }
fn literal() -> &'static [i32; 3] { &[1, 2, 3] }

#[test]
fn const_evaluation() {
    assert_eq!((FIBS, fib(bb(90)), fib(93)), ([0, 1, 1, 2, 3, 5, 8, 13, 21, 34, 55, 89], 2_880_067_194_370_816_120, 12_200_160_415_121_876_738));
    assert_eq!((gcd(1071, 462), gcd(bb(1 << 40), 6), vowels("education"), vowels(bb("rhythm"))), (21, 2, 5, 0));
    assert_eq!(WRAP, (4, i32::MIN, -5, -3, 113_427_455_640_312_821_154_458_202_477_256_070_485, 'd'));
    assert_eq!(WRAP, (bb(250u8).wrapping_add(10), bb(i32::MIN).wrapping_abs(), bb(-17i64) >> 2, bb(-7) / 2, bb(u128::MAX) / 3, (bb(b'a') + 3) as char));
    assert_eq!((THIRD.to_bits(), THIRD, BYTES.len(), NESTED), ((bb(1.0f64) / bb(3.0)).to_bits(), 0.333_333_333_333_333_3, 3, Some(("n", [-1, 1]))));
    assert_eq!((POWERS[7], POWERS.iter().sum::<u64>(), NAMES[2], *LONGEST, std::ptr::eq(LONGEST, &NAMES[0])), (10_000_000, 11_111_111, "two", "zero", true));
    assert_eq!(bb(OPS).map(|f| f(3, 4)), [7, 12, 81]);
    assert_eq!((Mask::<0>::BITS, Mask::<5>::BITS, Mask::<63>::BITS, Mask::<64>::BITS, Mask::<64>::NEXT, Mask::<8>::NEXT), (0, 31, u64::MAX >> 1, u64::MAX, 0, 256));
    assert!(std::ptr::eq(literal(), literal()) || literal() == literal());
    let table = const { let mut t = [0u8; 16]; let mut i = 0; while i < 16 { t[i] = (i as u8).reverse_bits() >> 4; i += 1; } t };
    assert_eq!(table, [0, 8, 4, 12, 2, 10, 6, 14, 1, 9, 5, 13, 3, 11, 7, 15]);
    const LIMITS: [i128; 4] = [i64::MIN as i128 - 1, u64::MAX as i128 + 1, i128::MAX, i128::MIN];
    assert_eq!(LIMITS.map(|v| v.to_string()), ["-9223372036854775809", "18446744073709551616", "170141183460469231731687303715884105727", "-170141183460469231731687303715884105728"]);
    static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(FIBS[10] as u32);
    assert_eq!(COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed), 55);
}

struct Unit;
struct ZeroSized((), std::marker::PhantomData<String>, [u64; 0]);
struct WithZsts { a: u8, z: (), p: std::marker::PhantomData<u64>, b: u8, e: [u32; 0] }
#[derive(Clone, Copy, PartialEq, Debug)]
enum UnitLike { A(()), B([u8; 0]), C }
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Id<T> { raw: u32, kind: std::marker::PhantomData<fn() -> T> }
struct ZDrop;
thread_local! { static ZDROPS: Cell<u32> = const { Cell::new(0) }; }
impl Drop for ZDrop { fn drop(&mut self) { ZDROPS.with(|c| c.set(c.get() + 1)); } }
fn zdrops() -> u32 { ZDROPS.with(|c| c.replace(0)) }

#[test]
fn zero_sized_types() {
    use std::mem::{align_of, size_of, size_of_val};
    assert_eq!((size_of::<()>(), size_of::<[u8; 0]>(), size_of::<Unit>(), size_of::<ZeroSized>(), align_of::<ZeroSized>(), size_of::<[ZeroSized; 9]>()), (0, 0, 0, 0, 8, 0));
    assert_eq!((size_of::<WithZsts>(), align_of::<WithZsts>(), size_of::<UnitLike>(), size_of::<Option<()>>(), size_of::<Option<Unit>>(), size_of::<Id<String>>(), size_of::<ZDrop>()), (4, 4, 1, 1, 1, 4, 0));
    let w = WithZsts { a: 1, z: (), p: std::marker::PhantomData, b: 2, e: [] };
    let z = ZeroSized((), std::marker::PhantomData, []);
    assert_eq!((w.a + w.b, w.z, w.p, w.e.len(), z.0, z.1, z.2.iter().count(), size_of_val(&Unit)), (3, (), std::marker::PhantomData, 0, (), std::marker::PhantomData, 0, 0));
    assert_eq!(bb([UnitLike::A(()), UnitLike::B([]), UnitLike::C]).map(|u| match u { UnitLike::A(()) => 1, UnitLike::B([]) => 2, UnitLike::C => 3 }), [1, 2, 3]);
    let (a, b) = (Id::<String> { raw: 7, kind: std::marker::PhantomData }, Id::<String> { raw: 7, kind: std::marker::PhantomData });
    assert_eq!((a.raw, a), (7, b));
    let mut v: Vec<()> = Vec::new();
    for _ in 0..1000 { v.push(()); }
    assert_eq!((v.len(), v.capacity(), v.pop(), v.iter().count(), v.drain(10..20).count(), v.len()), (1000, usize::MAX, Some(()), 999, 10, 989));
    v.extend(vec![(); 11]);
    v.truncate(500);
    assert_eq!((v.len(), v.chunks(7).count(), v.chunks(7).last().map(<[()]>::len), v.windows(2).count(), v.get(500), v.last(), v.split_at(100).1.len()), (500, 72, Some(3), 499, None, Some(&()), 400));
    assert!(catch_unwind(|| bb(&[(); 3][..])[bb(3)]).is_err());
    assert_eq!(((0..5).map(|_| Unit).collect::<Vec<_>>().len(), [(); 4].iter().zip([Unit, Unit, Unit].iter()).rev().count(), [(); 5].iter().enumerate().last().map(|(i, _)| i)), (5, 3, Some(4)));
    {
        let mut zs: Vec<ZDrop> = (0..5).map(|_| ZDrop).collect();
        zs.truncate(2);
        assert_eq!(zdrops(), 3);
        zs.push(ZDrop);
        drop(zs.remove(0));
        assert_eq!(zdrops(), 1);
    }
    assert_eq!(zdrops(), 2);
    drop((Box::new(ZDrop), [ZDrop, ZDrop, ZDrop], Some(ZDrop), std::rc::Rc::new(ZDrop)));
    std::mem::forget(ZDrop);
    assert_eq!(zdrops(), 6);
    let mut set = std::collections::BTreeSet::new();
    assert_eq!((set.insert(()), set.insert(()), set.len()), (true, false, 1));
    let map: std::collections::HashMap<u8, ()> = (0..300u16).map(|k| (k as u8, ())).collect();
    assert_eq!((map.len(), map.contains_key(&255), map.get(&7)), (256, true, Some(&())));
    let f = || ();
    fn item() {}
    assert_eq!((size_of_val(&f), size_of_val(&item), size_of_val(&[f, f]), size_of_val::<[()]>(&[(); 100]), size_of_val::<str>("")), (0, 0, 0, 0, 0));
}

// ---------------------------------------------------------------------------------------------
// 8. Interior mutability, atomics, threads, split borrows
// ---------------------------------------------------------------------------------------------

struct Counted<'a> { hits: &'a Cell<u32>, name: Cell<&'static str> }
impl Counted<'_> { fn touch(&self) -> u32 { self.hits.set(self.hits.get() + 1); self.hits.get() } }

#[test]
fn cell_semantics() {
    take();
    let c = Cell::new(5);
    c.set(c.get() + 1);
    assert_eq!((c.replace(10), c.take(), c.get()), (6, 10, 0));
    let (a, b) = (Cell::new(1), Cell::new(2));
    a.swap(&b);
    a.swap(&a);
    assert_eq!((a.get(), b.into_inner()), (2, 1));
    let slot = Cell::new(Some(Box::new(D(1))));
    slot.set(Some(Box::new(D(2)))); // the old box drops here
    log(0);
    let got = slot.take();
    assert_eq!((got.map(|d| d.0), slot.take().is_none(), take()), (Some(2), true, vec![1, 0, 2]));
    // overlapping windows over one slice of cells
    let mut arr = [1, 2, 3, 4];
    let cells = Cell::from_mut(&mut arr[..]).as_slice_of_cells();
    for w in cells.windows(2) { w[1].set(w[1].get() + w[0].get()); }
    cells[0].swap(&cells[3]);
    assert_eq!(arr, [10, 3, 6, 1]);
    let hits = Cell::new(0);
    let (x, y) = (Counted { hits: &hits, name: Cell::new("x") }, Counted { hits: &hits, name: Cell::new("y") });
    let bump = || x.touch() + y.touch();
    let rename = || x.name.set(y.name.replace("was y"));
    assert_eq!((bump(), bump()), (3, 7));
    rename();
    assert_eq!((hits.get(), x.name.get(), y.name.get()), (4, "y", "was y"));
    let big = Cell::new([0u64; 8]);
    let mut copy = big.get();
    copy[3] = 9;
    big.set(copy);
    assert_eq!((big.get()[3], Cell::new(1.5f32).update(|v| v * 2.0), std::mem::size_of::<Cell<u8>>()), (9, (), 1));
}

#[test]
fn refcell_borrows_and_rc_graphs() {
    take();
    use std::cell::{Ref, RefMut};
    use std::rc::{Rc, Weak};
    let cell = RefCell::new(vec![1, 2, 3]);
    {
        let (r1, r2) = (cell.borrow(), cell.borrow());
        assert_eq!((r1.len() + r2.len(), cell.try_borrow_mut().is_err(), cell.try_borrow().is_ok()), (6, true, true));
    }
    {
        let mut w = cell.borrow_mut();
        w.push(4);
        assert!(cell.try_borrow().is_err() && cell.try_borrow_mut().is_err());
        let mut last = RefMut::map(w, |v| v.last_mut().unwrap());
        *last += 10;
        assert!(cell.try_borrow().is_err());
    }
    let first = Ref::map(cell.borrow(), |v| &v[0]);
    assert_eq!((*first, cell.try_borrow_mut().is_err()), (1, true));
    drop(first);
    // a second mutable borrow panics; the unwind gives both borrows back
    let r = catch_unwind(AssertUnwindSafe(|| { let _a = cell.borrow_mut(); let _b = cell.borrow_mut(); }));
    assert!(r.is_err());
    cell.borrow_mut().push(5);
    assert_eq!((cell.replace(vec![9]), cell.take(), cell.into_inner()), (vec![1, 2, 3, 14, 5], vec![9], vec![]));
    struct Tree { name: u8, parent: RefCell<Weak<Tree>>, kids: RefCell<Vec<Rc<Tree>>> }
    let root = Rc::new(Tree { name: 1, parent: RefCell::new(Weak::new()), kids: RefCell::new(vec![]) });
    for name in 2..=3 {
        let kid = Rc::new(Tree { name, parent: RefCell::new(Rc::downgrade(&root)), kids: RefCell::new(vec![]) });
        root.kids.borrow_mut().push(kid);
    }
    let kid = root.kids.borrow()[1].clone();
    assert_eq!((Rc::strong_count(&root), Rc::weak_count(&root), Rc::strong_count(&kid), kid.parent.borrow().upgrade().map(|p| p.name)), (1, 2, 2, Some(1)));
    assert_eq!(root.kids.borrow().iter().map(|k| k.name + k.kids.borrow().len() as u8).sum::<u8>(), 5);
    drop(root);
    assert_eq!((kid.parent.borrow().upgrade().is_none(), Rc::strong_count(&kid)), (true, 1));
    assert_eq!(Rc::try_unwrap(kid).map(|t| t.name).ok(), Some(3));
    let mut shared = Rc::new(vec![1]);
    let other = shared.clone();
    Rc::make_mut(&mut shared).push(2); // copies: `other` keeps the old one
    Rc::make_mut(&mut shared).push(3); // unique now: in place
    assert_eq!((&*shared, &*other, Rc::ptr_eq(&shared, &other)), (&vec![1, 2, 3], &vec![1], false));
    assert_eq!(Rc::try_unwrap(other), Ok(vec![1]));
}

#[test]
fn once_cells_and_lazy_statics() {
    use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
    use std::sync::{LazyLock, Once, OnceLock};
    static INITS: AtomicU32 = AtomicU32::new(0);
    static SHARED: OnceLock<Vec<u32>> = OnceLock::new();
    static LAZY: LazyLock<String> = LazyLock::new(|| { INITS.fetch_add(100, SeqCst); "lazy".repeat(2) });
    static ONCE: Once = Once::new();
    let got: Vec<usize> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..8).map(|i| s.spawn(move || {
            ONCE.call_once(|| { INITS.fetch_add(10, SeqCst); });
            SHARED.get_or_init(|| { INITS.fetch_add(1, SeqCst); vec![i; 3] }).len() + LAZY.len()
        })).collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!((got, INITS.load(SeqCst), ONCE.is_completed(), LAZY.as_str()), (vec![11; 8], 111, true, "lazylazy"));
    assert_eq!((SHARED.set(vec![]).is_err(), SHARED.get().map(Vec::len)), (true, Some(3)));
    let local = OnceLock::new();
    assert_eq!((local.get(), local.set(1), local.set(2), local.get_or_init(|| 3)), (None, Ok(()), Err(2), &1));
    assert_eq!(local.into_inner(), Some(1));
    let cell = std::cell::OnceCell::new();
    let calls = Cell::new(0);
    let read = || *cell.get_or_init(|| { calls.set(calls.get() + 1); 42 });
    assert_eq!((read(), read(), calls.get()), (42, 42, 1));
    let lazy = std::cell::LazyCell::new(|| { calls.set(calls.get() + 10); "v" });
    assert_eq!((calls.get(), *lazy, *lazy, calls.get()), (1, "v", "v", 11));
}

fn shared_counter<T>() -> u32 {
    // one static for every instantiation
    static CALLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + std::mem::size_of::<T>() as u32 * 100
}

#[test]
fn atomics() {
    use std::sync::atomic::{AtomicBool, AtomicI8, AtomicPtr, AtomicU64, AtomicU8, AtomicUsize, Ordering::*};
    let a = AtomicU64::new(5);
    assert_eq!((a.compare_exchange(5, 6, SeqCst, SeqCst), a.compare_exchange(5, 7, AcqRel, Acquire), a.load(Relaxed)), (Ok(5), Err(6), 6));
    assert_eq!((a.fetch_add(u64::MAX, SeqCst), a.fetch_sub(6, SeqCst), a.load(SeqCst), a.swap(0xf0, SeqCst)), (6, 5, u64::MAX, u64::MAX));
    assert_eq!((a.fetch_and(0x3c, SeqCst), a.fetch_or(0x03, SeqCst), a.fetch_xor(0xff, SeqCst), a.fetch_nand(0x0f, SeqCst), a.load(SeqCst)), (0xf0, 0x30, 0x33, 0xcc, !0x0c));
    assert_eq!((a.fetch_max(3, SeqCst), a.fetch_min(3, SeqCst), a.fetch_min(9, SeqCst), a.try_update(SeqCst, SeqCst, |v| (v < 3).then_some(v * 2)), a.try_update(SeqCst, SeqCst, |v| Some(v + 1)), a.into_inner()), (!0x0c, !0x0c, 3, Err(3), Ok(3), 4));
    let (b, i) = (AtomicU8::new(250), AtomicI8::new(120));
    assert_eq!((b.fetch_add(10, SeqCst), b.load(SeqCst), i.fetch_add(10, SeqCst), i.load(SeqCst), i.fetch_max(-128, SeqCst), i.fetch_min(-128, SeqCst), i.load(SeqCst)), (250, 4, 120, -126, -126, -126, -128));
    let flag = AtomicBool::new(false);
    assert_eq!((flag.fetch_or(true, SeqCst), flag.fetch_nand(true, SeqCst), flag.fetch_xor(true, SeqCst), flag.compare_exchange(false, true, SeqCst, SeqCst), flag.fetch_not(SeqCst), flag.load(SeqCst)), (false, true, false, Err(true), true, false));
    let (mut x, mut y) = (1u32, 2u32);
    let p = AtomicPtr::new(&mut x as *mut u32);
    let old = p.swap(&mut y, SeqCst);
    unsafe { *old += 10; *p.load(SeqCst) += 20; }
    assert_eq!((x, y), (11, 22));
    // four threads: plain adds, a compare-exchange loop and a running maximum
    let (adds, cas, peak) = (AtomicU64::new(0), AtomicUsize::new(0), AtomicU64::new(0));
    std::thread::scope(|s| {
        for t in 0..4u64 {
            let (adds, cas, peak) = (&adds, &cas, &peak);
            s.spawn(move || for n in 0..5000u64 {
                adds.fetch_add(t + 1, Relaxed);
                let mut cur = cas.load(Relaxed);
                while let Err(seen) = cas.compare_exchange_weak(cur, cur + 2, AcqRel, Relaxed) { cur = seen; }
                peak.fetch_max(t * 10_000 + n, Relaxed);
            });
        }
    });
    assert_eq!((adds.load(SeqCst), cas.load(SeqCst), peak.load(SeqCst)), (50_000, 40_000, 34_999));
    assert_eq!([shared_counter::<u8>(), shared_counter::<u64>(), shared_counter::<()>(), shared_counter::<u8>()], [100, 801, 2, 103]);
}

#[test]
fn threads_locks_and_channels() {
    use std::sync::{mpsc, Arc, Barrier, Condvar, Mutex, RwLock};
    let total = Arc::new(Mutex::new(Vec::new()));
    let handles: Vec<_> = (0..4).map(|i| { let total = Arc::clone(&total); std::thread::spawn(move || { for k in 0..100 { total.lock().unwrap().push(i * 100 + k); } i * 2 }) }).collect();
    let returned: Vec<i32> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let mut all = Arc::try_unwrap(total).unwrap().into_inner().unwrap();
    all.sort_unstable();
    assert_eq!((returned, all.len(), all == (0..400).collect::<Vec<_>>()), (vec![0, 2, 4, 6], 400, true));
    // a panic under the lock poisons it; the payload comes back through `join`
    let poisoned = Arc::new(Mutex::new(1));
    let p2 = Arc::clone(&poisoned);
    let joined = std::thread::spawn(move || { let mut g = p2.lock().unwrap(); *g = 2; resume_unwind(Box::new("payload")); }).join();
    assert_eq!((joined.unwrap_err().downcast_ref::<&str>().copied(), poisoned.is_poisoned(), poisoned.lock().map(|g| *g).unwrap_or_else(|e| *e.into_inner() + 40)), (Some("payload"), true, 42));
    let (tx, rx) = mpsc::channel();
    let senders: Vec<_> = (0..3u32).map(|i| { let tx = tx.clone(); std::thread::spawn(move || for k in 0..50 { tx.send((i, k)).unwrap(); }) }).collect();
    drop(tx);
    let mut per = [Vec::new(), Vec::new(), Vec::new()];
    for (i, k) in rx { per[i as usize].push(k); } // ends when every sender is gone
    senders.into_iter().for_each(|h| h.join().unwrap());
    assert!(per.iter().all(|v| v.iter().copied().eq(0..50)));
    let (lock, mut local) = (RwLock::new(10), [1, 2, 3, 4]);
    let sum = std::thread::scope(|s| {
        let (left, right) = local.split_at_mut(2);
        let a = s.spawn(|| { left[0] += *lock.read().unwrap(); left.iter().sum::<i32>() });
        let b = s.spawn(|| { right[1] *= *lock.read().unwrap(); right.iter().sum::<i32>() });
        a.join().unwrap() + b.join().unwrap()
    });
    *lock.write().unwrap() += 1;
    assert_eq!((sum, local, lock.into_inner().unwrap()), (56, [11, 2, 3, 40], 11));
    let pair = Arc::new((Mutex::new(0u32), Condvar::new(), Barrier::new(3)));
    let waiters: Vec<_> = (0..2).map(|_| { let pair = Arc::clone(&pair); std::thread::spawn(move || {
        pair.2.wait();
        let mut g = pair.1.wait_while(pair.0.lock().unwrap(), |v| *v == 0).unwrap();
        *g += 1;
        *g
    }) }).collect();
    pair.2.wait();
    *pair.0.lock().unwrap() = 10;
    pair.1.notify_all();
    let mut seen: Vec<u32> = waiters.into_iter().map(|h| h.join().unwrap()).collect();
    seen.sort_unstable();
    assert_eq!(seen, [11, 12]);
    thread_local! { static SEEN: Cell<u32> = const { Cell::new(7) }; }
    SEEN.set(8);
    assert_eq!((std::thread::spawn(|| SEEN.replace(1)).join().unwrap(), SEEN.get()), (7, 8));
}

#[test]
fn mem_ops_on_split_borrows() {
    take();
    use std::mem::{replace, swap, take as mem_take};
    let mut a = [1, 2, 3, 4, 5, 6];
    let (l, r) = a.split_at_mut(3);
    swap(&mut l[2], &mut r[0]);
    assert_eq!(a, [1, 2, 4, 3, 5, 6]);
    let (l, r) = a.split_at_mut(3);
    l.swap_with_slice(r);
    a.swap(0, 5);
    assert_eq!(a, [4, 5, 6, 1, 2, 3]);
    a.rotate_left(2);
    a.copy_within(1..4, 2); // overlapping, forwards
    assert_eq!(a, [6, 1, 1, 2, 3, 5]);
    a.copy_within(3.., 0);
    a.reverse();
    assert_eq!(a, [5, 3, 2, 5, 3, 2]);
    assert_eq!((replace(&mut a[1], 9), mem_take(&mut a[0]), a), (3, 5, [0, 9, 2, 5, 3, 2]));
    for pair in a.chunks_mut(2) { pair.swap(0, 1); }
    let mut it = a.iter_mut();
    while let (Some(x), Some(y)) = (it.next(), it.next_back()) { swap(x, y); }
    assert_eq!(a, [3, 2, 2, 5, 0, 9]);
    if let [first, .., last] = &mut a[..] { *first += replace(last, 0); }
    let (head, tail) = a.split_first_mut().unwrap();
    let (mid, end) = tail.split_at_mut(2);
    end[0] += *head + mid[1];
    swap(head, &mut end[2]);
    assert_eq!(a, [0, 2, 2, 19, 0, 12]);
    let mut v = vec!["a".to_string(), "b".into(), "c".into()];
    let b = mem_take(&mut v[1]);
    v.swap(0, 2);
    let (h, t) = v.split_first_mut().unwrap();
    swap(h, &mut t[1]);
    t[0] = replace(h, b.repeat(2)) + &t[1];
    assert_eq!(v, ["bb", "ac", "c"]);
    let mut o = Some(3);
    let mut p = None;
    swap(&mut o, &mut p);
    assert_eq!((o.take(), p.replace(4), *p.insert(5), *o.get_or_insert_with(|| 6), o.as_mut().map(|v| { *v += 1; *v }), p.zip(o), o.xor(None::<i32>)), (None, Some(3), 5, 6, Some(7), Some((5, 7)), Some(7)));
    let mut big = vec![5, 1, 4, 1, 5, 9, 2, 6];
    let tail = big.split_off(5);
    big.extend_from_within(1..3);
    big.insert(1, 7);
    let gone = big.remove(3);
    big.dedup();
    let drained: Vec<i32> = big.drain(1..3).collect();
    big.splice(..1, tail.iter().rev().copied());
    assert_eq!((tail, gone, drained, &big[..]), (vec![9, 2, 6], 4, vec![7, 1], &[6, 2, 9, 5, 1, 4][..]));
    let (small, nth, large) = big.select_nth_unstable(2);
    assert_eq!((small.iter().max() <= Some(nth), *nth, large.iter().min() >= Some(nth)), (true, 4, true));
}

// ---------------------------------------------------------------------------------------------
// 9. Evaluation order, 128-bit integers, formatting, strings, raw memory, control flow
// ---------------------------------------------------------------------------------------------

struct Acc(i32);
impl std::ops::AddAssign<i32> for Acc { fn add_assign(&mut self, v: i32) { self.0 += v; } }
fn t(n: i32) -> i32 { log(n); n }
fn at(v: &mut [Acc], i: i32) -> &mut Acc { log(i); &mut v[i as usize] }
struct Fields { a: i32, b: i32, c: i32 }

#[test]
fn evaluation_order() {
    take();
    assert_eq!((t(1) + t(2) * t(3), take()), (7, vec![1, 2, 3]));
    let mut a = [0; 4];
    a[t(1) as usize] = t(2);
    assert_eq!((a, take()), ([0, 2, 0, 0], vec![2, 1]));
    a[t(3) as usize] += t(1);
    assert_eq!((a, take()), ([0, 2, 0, 1], vec![1, 3]));
    let mut v = vec![0; 4];
    v[t(1) as usize] = t(2);
    v[t(3) as usize] += t(1);
    assert_eq!((v, take()), (vec![0, 2, 0, 1], vec![2, 1, 1, 3]));
    let mut accs = [Acc(0), Acc(0)];
    *at(&mut accs, 1) += t(5); // an overloaded `+=` takes its left side first
    assert_eq!((accs[1].0, take()), (5, vec![1, 5]));
    let f = Fields { b: t(1), c: t(2), a: t(3) };
    assert_eq!((f.a, f.b, f.c, take()), (3, 1, 2, vec![1, 2, 3]));
    fn three(a: i32, b: i32, c: i32) -> i32 { a * 100 + b * 10 + c }
    assert_eq!((three(t(1), t(2), t(3)), [t(4), t(5)], (t(6), t(7)), t(8).max(t(9)), take()), (123, [4, 5], (6, 7), 9, vec![1, 2, 3, 4, 5, 6, 7, 8, 9]));
    assert_eq!((t(0) == 1 && t(5) == 5, t(1) == 1 || t(6) == 6, t(2) == 2 && t(7) == 0, take()), (false, true, false, vec![0, 1, 2, 7]));
    assert_eq!(((t(1)..t(2)).len(), take()), (1, vec![1, 2]));
    let mut grow = vec![1, 2];
    grow.push(grow.len()); // two-phase borrow: the argument reads before the push
    let n = grow.len();
    grow[n - 1] += grow[0] + grow.iter().sum::<usize>();
    assert_eq!(grow, [1, 2, 8]);
    let mut i = 0;
    let tuple = (i, { i += 1; i }, i);
    let arr = [i, { i += 10; i }, i];
    assert_eq!((tuple, arr), ((0, 1, 1), [1, 11, 11]));
    // a place read as an operand keeps the value it had when it was read
    let mut k = 1;
    let sum = k + { k = 5; 1 };
    assert_eq!((sum, k), (2, 5));
    k += { k = 10; 1 };
    assert_eq!(k, 11);
    let mut x = 3;
    x = { x += 1; x * 2 };
    let mut s = String::from("a");
    s = { s.push('b'); s.clone() + &s };
    assert_eq!((x, s.as_str()), (8, "abab"));
    let mut calls = Vec::new();
    let mut mark = |n: u8| { calls.push(n); n };
    let _ = match mark(1) { 1 if mark(2) == 0 => mark(9), 1 if mark(3) == 3 => mark(4), _ => mark(8) };
    assert_eq!(calls, [1, 2, 3, 4]);
}

#[test]
fn int128_arithmetic() {
    let m = bb(u64::MAX as u128);
    assert_eq!((m * m, bb(u128::MAX) / 10, bb(u128::MAX) % 10, m.checked_mul(m + 3), bb(u128::MAX).wrapping_mul(u128::MAX)), (0xffff_ffff_ffff_fffe_0000_0000_0000_0001, 34_028_236_692_093_846_346_337_460_743_176_821_145, 5, None, 1));
    assert_eq!((bb(i128::MIN).to_string(), bb(u128::MAX).to_string(), format!("{:#x}", bb(1u128) << 127), format!("{:b}", bb(5i128) << 64).len()), ("-170141183460469231731687303715884105728".to_string(), "340282366920938463463374607431768211455".to_string(), "0x80000000000000000000000000000000".to_string(), 67));
    assert_eq!(((bb(1u128) << 100).leading_zeros(), (bb(1u128) << 100).trailing_zeros(), bb(u128::MAX).count_ones(), (bb(1u128) << 100) as f64, bb(-1i128) as f64, bb(i128::MIN) as f32), (27, 100, 128, 1.267_650_600_228_229_4e30, -1.0, -1.701_411_8e38));
    assert_eq!(("340282366920938463463374607431768211456".parse::<u128>().is_err(), "-170141183460469231731687303715884105728".parse::<i128>(), u128::from_str_radix("ffffffffffffffffffffffffffffffff", 16)), (true, Ok(i128::MIN), Ok(u128::MAX)));
    assert_eq!((bb(i128::MIN).checked_div(-1), bb(i128::MIN).wrapping_div(-1), bb(i128::MIN).checked_abs(), bb(-7i128).rem_euclid(3), bb(-7i128) / 2, bb(-7i128) % 2, bb(-7i128) >> 1), (None, i128::MIN, None, 2, -3, -1, -4));
    // a 64x64 widening multiply from 32-bit limbs, and division identities
    let mut s = bb(0x2545_f491_4f6c_dd1du64);
    let mut next = || { s ^= s << 13; s ^= s >> 7; s ^= s << 17; s };
    for round in 0..300 {
        let (a, b) = (next(), next() >> (round % 64));
        let (a0, a1, b0, b1) = (a & 0xffff_ffff, a >> 32, b & 0xffff_ffff, b >> 32);
        let mid = a1 * b0 + (a0 * b0 >> 32);
        let mid2 = a0 * b1 + (mid & 0xffff_ffff);
        let (hi, lo) = (a1 * b1 + (mid >> 32) + (mid2 >> 32), mid2 << 32 | (a0 * b0 & 0xffff_ffff));
        assert_eq!(a as u128 * b as u128, (hi as u128) << 64 | lo as u128, "mul {a} {b}");
        let n = (a as u128) << 64 | b as u128;
        let d = (next() as u128) << (round % 60) | 1;
        let (q, r) = (n / bb(d), n % bb(d));
        assert!(r < d && q.checked_mul(d).and_then(|v| v.checked_add(r)) == Some(n), "div {n} {d}");
        let (sn, sd) = (n as i128, -(d as i128 >> 1) - 1);
        let (sq, sr) = (sn / bb(sd), sn % bb(sd));
        assert!(sq * sd + sr == sn && (sr == 0 || (sr < 0) == (sn < 0)) && sr.unsigned_abs() < sd.unsigned_abs(), "signed div {sn} {sd}");
    }
}

#[test]
fn formatting() {
    assert_eq!(format!("{:5}|{:<5}|{:^5}|{:>5}|{:05}|{:+}|{:<+5}|", 1, 2, 3, 4, -42, 5, 6), "    1|2    |  3  |    4|-0042|+5|+6   |");
    assert_eq!(format!("{:#x} {:#010b} {:X} {:o} {:x} {:#06x} {:e} {:E}", 255, 5, 0xbeefu16, 8, i8::MIN, -1i8, 1234.5, 0.00012f32), "0xff 0b00000101 BEEF 10 80 0x00ff 1.2345e3 1.2E-4");
    assert_eq!(format!("{:08.3}|{:.0}|{:.0}|{:.0}|{:.1}|{:.1}|{:10.2e}|{:+.2}|", 3.14159, 0.5, 1.5, 2.5, 0.25, 0.35, 1234.5, 0.0), "0003.142|0|2|2|0.2|0.3|    1.23e3|+0.00|");
    assert_eq!(format!("{} {:?} {} {:?} {} {:?} {} {}", 1.0f32, 1.0f32, 1e-7, 1e-7, 1e21, 1e21, f64::NAN, -f64::INFINITY), "1 1.0 0.0000001 1e-7 1000000000000000000000 1e21 NaN -inf");
    assert_eq!(format!("{} {:?} {} {:?} {}", -0.0f64, -0.0f64, 0.1f32 + 0.2f32, 0.1f64 + 0.2, f32::MAX), "-0 -0.0 0.3 0.30000000000000004 340282350000000000000000000000000000000");
    let tiny = f64::MIN_POSITIVE.to_string();
    assert_eq!((tiny.len(), &tiny[..4], &tiny[309..]), (326, "0.00", "22250738585072014"));
    let (w, p, name) = (7, 2, "n");
    assert_eq!(format!("{0:>w$.p$}|{0:<1$}|{name:*^9}|{2:.3}|{3:>4}|{4:<3}|{name}{0}", 2.0, 6, "abcdef", true, 'c'), "   2.00|2     |****n****|abc|true|c  |n2");
    assert_eq!(format!("{:?} {:?} {:?} {:?} {:?}", "a\"b\n\t\\", 'é', '\'', "\u{7f}\u{1F600}\0", b"a\n"), "\"a\\\"b\\n\\t\\\\\" 'é' '\\'' \"\\u{7f}\u{1F600}\\0\" [97, 10]");
    assert_eq!(format!("{:?} {:?} {:?} {:?} {:?}", Some(1), None::<u8>, Ok::<_, ()>("x"), (1, "a", [1.5]), vec![Some(()), None]), "Some(1) None Ok(\"x\") (1, \"a\", [1.5]) [Some(()), None]");
    assert_eq!(format!("{:#?}", (1, [Some("a")])), "(\n    1,\n    [\n        Some(\n            \"a\",\n        ),\n    ],\n)");
    assert_eq!(format!("{:5?}|{:<5?}|{:>8?}|{:02x?}|{:#04X?}|{:p}", (), None::<u8>, Some(1), [1u8, 255], 10u8, std::ptr::null::<u8>()), "()   |None|Some(       1)|[01, ff]|0x0A|0x0");
    assert_eq!((u64::MAX.to_string(), i64::MIN.to_string(), 255u8.to_string(), (-128i8).to_string(), 'x'.to_string(), true.to_string(), 0.1f32.to_string(), 1e100f64.to_string().len()), ("18446744073709551615".to_string(), "-9223372036854775808".to_string(), "255".to_string(), "-128".to_string(), "x".to_string(), "true".to_string(), "0.1".to_string(), 101));
    assert_eq!(("-0".parse::<i8>(), "+7".parse::<u8>(), "256".parse::<u8>().is_err(), "-129".parse::<i8>().is_err(), "".parse::<u8>().is_err(), " 1".parse::<u8>().is_err(), "0x1f".parse::<u8>().is_err(), i64::from_str_radix("-zz", 36), "true".parse::<bool>(), "é".parse::<char>()), (Ok(0), Ok(7), true, true, true, true, true, Ok(-1295), Ok(true), Ok('é')));
    use std::fmt::Write;
    let mut out = String::new();
    write!(out, "{}-{:>3}", "a", 1).unwrap();
    writeln!(out, "{:?}", ["b"]).unwrap();
    assert_eq!(out, "a-  1[\"b\"]\n");
}

#[test]
fn strings_and_utf8() {
    let s = bb("héllo wörld ✓");
    assert_eq!((s.len(), s.chars().count(), s.is_char_boundary(2), s.get(1..2), s.get(1..3), s.find('w'), s.rfind('l'), s.char_indices().nth(2)), (17, 13, false, None, Some("é"), Some(7), Some(11), Some((3, 'l'))));
    assert_eq!((s.chars().rev().collect::<String>(), s.to_uppercase(), "ß".to_uppercase(), "İ".to_lowercase().len(), s.bytes().filter(|b| *b >= 0x80).count()), ("✓ dlröw olléh".to_string(), "HÉLLO WÖRLD ✓".to_string(), "SS".to_string(), 3, 7));
    assert!(catch_unwind(|| bb("héllo")[..bb(2)].len()).is_err());
    assert_eq!((s.split(' ').map(str::len).collect::<Vec<_>>(), s.split_whitespace().last(), s.replace('l', "L"), s.trim_start_matches("hé"), s.strip_suffix('✓').map(str::trim_end)), (vec![6, 6, 3], Some("✓"), "héLLo wörLd ✓".to_string(), "llo wörld ✓", Some("héllo wörld")));
    let bad = [b'a', 0xff, b'b', 0xe2, 0x9c];
    let err = std::str::from_utf8(bb(&bad)).unwrap_err();
    assert_eq!((err.valid_up_to(), err.error_len(), String::from_utf8_lossy(&bad).into_owned(), std::str::from_utf8(&bad[2..]).unwrap_err().error_len()), (1, Some(1), "a\u{fffd}b\u{fffd}".to_string(), None));
    assert_eq!(('é'.len_utf8(), '✓'.len_utf8(), '😀'.len_utf8(), '😀'.len_utf16(), "a😀".encode_utf16().collect::<Vec<_>>(), String::from_utf16(&[0xd83d, 0xde00]).ok(), String::from_utf16(&[0xd83d]).is_err()), (2, 3, 4, 2, vec![0x61, 0xd83d, 0xde00], Some("😀".to_string()), true));
    assert_eq!(('é'.is_alphabetic(), '٣'.is_numeric(), '٣'.is_ascii_digit(), 'ǅ'.is_uppercase(), ' '.is_whitespace(), '\u{a0}'.is_whitespace(), 'A'.to_ascii_lowercase(), 'é'.to_ascii_uppercase(), 'ß'.to_uppercase().count()), (true, true, false, false, true, true, 'a', 'é', 2));
    let mut words = vec!["b", "B", "a", "ab", "", "é", "Z", "a\0"];
    words.sort();
    assert_eq!((words, "abc" < "abd", "abc" < "ab", "Z" < "a", "é" > "z", "a".cmp("a\0")), (vec!["", "B", "Z", "a", "a\0", "ab", "b", "é"], true, false, true, true, std::cmp::Ordering::Less));
    let mut owned = String::with_capacity(4);
    owned.push_str("añb");
    owned.insert(1, '✓');
    owned.insert_str(0, "<<");
    let popped = owned.pop();
    let removed = owned.remove(3);
    owned.retain(|c| c != '<');
    owned.truncate(3);
    owned.extend(['x', 'y'].iter());
    owned.replace_range(..1, "AA");
    assert_eq!((owned.as_str(), popped, removed), ("AAñxy", Some('b'), '✓'));
    assert_eq!((owned.drain(2..).collect::<String>(), owned.len()), ("ñxy".to_string(), 2));
    let line = "key = value = more ";
    let Some((k, v)) = line.split_once('=') else { panic!("pair") };
    assert_eq!((k.trim(), v.trim(), line.rsplit_once('=').map(|p| p.1), line.matches("e").count(), line.splitn(2, ' ').nth(1).map(str::len), line.char_indices().filter(|c| c.1 == '=').map(|c| c.0).collect::<Vec<_>>()), ("key", "value = more", Some(" more "), 3, Some(15), vec![4, 12]));
}

#[repr(C)]
struct ReprC { a: u8, b: u32, c: u16 }
#[repr(C, packed)]
struct Packed { a: u8, b: u32, c: u16 }
#[repr(align(32))]
struct Aligned(u8);
#[repr(C)]
union Bits { i: u32, f: f32, b: [u8; 4] }
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Debug)]
enum Byte { Zero, One, Two }
const ALL_BYTES: [Byte; 3] = [Byte::Zero, Byte::One, Byte::Two];

#[test]
fn raw_memory_and_layout() {
    take();
    use std::mem::{align_of, offset_of, size_of, transmute, MaybeUninit};
    use std::ptr;
    take();
    assert_eq!((size_of::<ReprC>(), align_of::<ReprC>(), offset_of!(ReprC, b), offset_of!(ReprC, c), size_of::<Packed>(), align_of::<Packed>(), offset_of!(Packed, c)), (12, 4, 4, 8, 7, 1, 5));
    assert_eq!((size_of::<Aligned>(), align_of::<Aligned>(), align_of::<u128>(), align_of::<u16>(), size_of::<(u8, u32, u8)>(), size_of::<[Aligned; 3]>()), (32, 32, 16, 2, 8, 96));
    let rc = ReprC { a: 1, b: 2, c: 3 };
    let pk = bb(Packed { a: 1, b: 0x0403_0201, c: 0x0605 });
    let (pb, pc) = (pk.b, pk.c);
    assert_eq!((rc.a as u32 + rc.b + rc.c as u32, pk.a, pb, pc, unsafe { transmute::<Packed, [u8; 7]>(pk) }), (6, 1, 0x0403_0201, 0x0605, [1, 1, 2, 3, 4, 5, 6]));
    // over-aligned values on the stack, in a box and in a vector
    let (x, y, z) = (Aligned(1), bb(2u8), Aligned(3));
    let heap = (Box::new(Aligned(4)), vec![Aligned(5), Aligned(6)]);
    let addrs = [&x as *const Aligned as usize, &z as *const Aligned as usize, &*heap.0 as *const Aligned as usize, heap.1.as_ptr() as usize, &heap.1[1] as *const Aligned as usize];
    assert_eq!((addrs.map(|a| a % 32), x.0 + y + z.0 + heap.0 .0 + heap.1[0].0 + heap.1[1].0), ([0; 5], 21));
    let u = Bits { f: bb(1.0) };
    assert_eq!(unsafe { (u.i, u.b, Bits { i: 0x4049_0fdb }.f, transmute::<[u16; 2], u32>([1, 0]).to_le(), transmute::<u8, Byte>(bb(2)), transmute::<[Byte; 3], [u8; 3]>(ALL_BYTES)) }, (0x3f80_0000, 0x3f80_0000u32.to_ne_bytes(), std::f32::consts::PI, 1, Byte::Two, [0, 1, 2]));
    let mut buf = [0u8; 16];
    unsafe {
        let p = buf.as_mut_ptr();
        p.add(1).cast::<u32>().write_unaligned(0xdead_beef_u32.to_le());
        ptr::copy(p.add(1), p.add(3), 4); // overlapping
        ptr::copy_nonoverlapping(p.add(3), p.add(8), 4);
        ptr::write_bytes(p.add(12), 0x7f, 3);
        ptr::swap(p, p.add(15));
        p.add(15).write(p.add(14).read() + p.add(15).read() + 1);
        assert_eq!((p.add(3).cast::<u32>().read_unaligned().to_le(), p.add(8).offset_from(p), std::slice::from_raw_parts(p.add(11), 4)), (0xdead_beef, 8, &[0xde, 0x7f, 0x7f, 0x7f][..]));
    }
    assert_eq!(buf, [0, 0xef, 0xbe, 0xef, 0xbe, 0xad, 0xde, 0, 0xef, 0xbe, 0xad, 0xde, 0x7f, 0x7f, 0x7f, 0x80]);
    let mut slots: [MaybeUninit<String>; 3] = [const { MaybeUninit::uninit() }; 3];
    for (i, s) in slots.iter_mut().enumerate() { s.write("s".repeat(i + 1)); }
    let strings = slots.map(|s| unsafe { s.assume_init() });
    assert_eq!(strings, ["s", "ss", "sss"]);
    let raw = Box::into_raw(Box::new(D(1)));
    let nn = ptr::NonNull::new(raw).unwrap();
    unsafe {
        (*raw).0 += 1;
        let old = ptr::replace(raw, D(5));
        log(old.0 * 10);
        drop(old);
        let fat: *mut dyn std::any::Any = raw;
        assert_eq!((nn.as_ref().0, (*fat).is::<D>(), ptr::addr_of!((*raw).0).read()), (5, true, 5));
        drop(Box::from_raw(fat));
    }
    assert_eq!(take(), [20, 2, 5]);
    let mut pair = (D(1), D(2));
    unsafe { ptr::drop_in_place(&mut pair.0); ptr::write(&mut pair.0, D(3)); }
    log(0);
    drop(pair);
    assert_eq!(take(), [1, 0, 3, 2]);
    let words = [0x0102u16, 0x0304];
    let (pre, mid, post) = unsafe { words.align_to::<u8>() };
    assert_eq!((pre.len() + mid.len() + post.len(), u16::from_ne_bytes([mid[0], mid[1]]), ptr::null::<u8>().is_null(), size_of::<*const [u8]>(), size_of::<*const u8>()), (4, 0x0102, true, 16, 8));
}

#[test]
fn control_flow_and_ranges() {
    assert_eq!(((250u8..=255).count(), (0..=u8::MAX).count(), (i8::MIN..=i8::MAX).rev().next(), (5..3).count(), (5..=5).count(), (5..=4).count()), (6, 256, Some(127), 0, 1, 0));
    let mut sum = 0u32;
    for i in bb(250u8)..=bb(255) { sum += i as u32; }
    for i in (bb(i8::MAX) - 2..=i8::MAX).rev() { sum += i as u32; }
    assert_eq!(sum, 1515 + 378);
    assert_eq!(((0..10).step_by(3).collect::<Vec<_>>(), (0..10).rev().step_by(4).collect::<Vec<_>>(), (0..=10u8).step_by(5).rev().collect::<Vec<_>>(), (u8::MAX - 3..=u8::MAX).step_by(2).collect::<Vec<_>>()), (vec![0, 3, 6, 9], vec![9, 5, 1], vec![10, 5, 0], vec![252, 254]));
    assert_eq!(((u64::MAX - 2..=u64::MAX).map(|x| x as u128).sum::<u128>(), (0..usize::MAX).len(), (1..=u32::MAX).nth(u32::MAX as usize - 1), ('a'..='e').rev().collect::<String>(), ('\u{d7ff}'..='\u{e000}').count()), (3 * (u64::MAX as u128) - 3, usize::MAX, Some(u32::MAX), "edcba".to_string(), 2));
    let mut r = 3..=5;
    assert_eq!((r.next_back(), r.next(), r.next(), r.is_empty(), r.next(), (-3..3).contains(&-3), (-3..3).contains(&3), (..=5).contains(&5), (1.0..2.0).contains(&f64::NAN)), (Some(5), Some(3), Some(4), true, None, true, false, true, false));
    let collatz = |mut n: u64| { let mut steps = 0; while n != 1 { n = if n % 2 == 0 { n / 2 } else { 3 * n + 1 }; steps += 1; } steps };
    assert_eq!((collatz(bb(27)), collatz(1), collatz(bb(837_799))), (111, 0, 524));
    let mut sieve = [true; 100];
    let mut primes = Vec::new();
    for n in 2..100 {
        if !sieve[n] { continue; }
        primes.push(n);
        let mut m = n * n;
        while m < 100 { sieve[m] = false; m += n; }
    }
    assert_eq!((primes.len(), primes[24], primes.iter().sum::<usize>()), (25, 97, 1060));
    // labelled exits out of nested loops and blocks, with values
    let mut trace = Vec::new();
    let found = 'rows: loop {
        for r in 0u32.. {
            'cols: for c in 0..5u32 {
                if c > r { continue 'cols; }
                if (r + c) % 4 == 3 { trace.push((r, c)); continue 'rows; }
                if r * c == 6 { break 'rows (r, c); }
            }
            if trace.len() > 3 { break 'rows (99, 99); }
        }
    };
    assert_eq!((found, trace), ((99, 99), vec![(2, 1), (2, 1), (2, 1), (2, 1)]));
    let grade = |n: i32| 'g: {
        if n < 0 { break 'g "neg"; }
        let even = 'inner: { if n % 2 == 1 { break 'inner false; } if n == 0 { break 'g "zero"; } true };
        if even { "even" } else { "odd" }
    };
    assert_eq!([-1, 0, 1, 2].map(grade), ["neg", "zero", "odd", "even"]);
    let mut total = 0;
    let mut it = (1..=10).peekable();
    while let Some(n) = it.next() {
        let v: i32 = match n { 3 => continue, 8 => break, n if n % 2 == 0 => { if it.peek() == Some(&5) { it.next(); } n * 10 } n => n };
        total += v;
    }
    assert_eq!(total, 1 + 20 + 40 + 60 + 7);
    fn never(flag: bool) -> u8 { let v: u8 = if flag { 1 } else { return 2 }; v + 10 }
    assert_eq!((never(true), never(false), loop { break; }, { let x; loop { x = 5; break; } x }), (11, 2, (), 5));
}

#[test]
fn collections_ordering() {
    use std::cmp::Reverse;
    use std::collections::{BTreeMap, BinaryHeap, HashMap, VecDeque};
    let mut pairs = vec![(2, 'a'), (1, 'b'), (2, 'c'), (1, 'd'), (0, 'e'), (2, 'f')];
    pairs.sort_by_key(|p| p.0); // stable
    assert_eq!(pairs.iter().map(|p| p.1).collect::<String>(), "ebdacf");
    pairs.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    pairs.dedup_by_key(|p| p.0);
    assert_eq!(pairs, [(2, 'a'), (1, 'b'), (0, 'e')]);
    let sorted = [1, 3, 3, 5, 9];
    assert_eq!((sorted.binary_search(&5), sorted.binary_search(&4), sorted.binary_search(&0), sorted.binary_search(&10), sorted.partition_point(|&v| v < 3), sorted.binary_search_by_key(&18, |v| v * 2)), (Ok(3), Err(3), Err(0), Err(5), 1, Ok(4)));
    let mut tree = BTreeMap::new();
    for (i, w) in "the quick brown fox jumps over the lazy dog the end".split(' ').enumerate() { tree.entry(w).or_insert_with(Vec::new).push(i); }
    assert_eq!((tree.len(), tree["the"].clone(), tree.first_key_value().map(|e| *e.0), tree.last_key_value().map(|e| *e.0), tree.range("f".."p").map(|e| *e.0).collect::<Vec<_>>(), tree.keys().rev().nth(1).copied()), (9, vec![0, 6, 9], Some("brown"), Some("the"), vec!["fox", "jumps", "lazy", "over"], Some("quick")));
    let tail = tree.split_off("lazy");
    tree.retain(|_, v| v[0] % 2 == 0);
    assert_eq!((tail.len(), tree.into_keys().collect::<Vec<_>>(), tail.values().flatten().sum::<usize>()), (4, vec!["brown", "dog", "end", "jumps"], 7 + 5 + 1 + 15));
    let mut dq: VecDeque<u32> = VecDeque::with_capacity(4);
    for i in 0..20 { dq.push_back(i); if i % 3 != 0 { dq.pop_front(); } }
    dq.push_front(100);
    dq.rotate_left(2);
    let (front, back) = dq.as_slices();
    assert_eq!((front.len() + back.len(), dq.iter().copied().collect::<Vec<_>>(), dq.make_contiguous().len(), dq.range(1..3).sum::<u32>(), dq.binary_search(&100).is_err()), (8, vec![14, 15, 16, 17, 18, 19, 100, 13], 8, 31, true));
    let mut heap: BinaryHeap<(u8, Reverse<&str>)> = [(2, "b"), (9, "z"), (2, "a"), (5, "m")].into_iter().map(|(n, s)| (n, Reverse(s))).collect();
    heap.push((9, Reverse("y")));
    assert_eq!((heap.peek().map(|e| e.1 .0), std::iter::from_fn(|| heap.pop()).map(|e| e.1 .0).collect::<String>()), (Some("y"), "yzmab".to_string()));
    let mut map: HashMap<String, u64> = HashMap::new();
    for i in 0..1000u64 { *map.entry((i % 37).to_string()).or_default() += i; }
    let mut keys: Vec<&String> = map.keys().collect();
    keys.sort();
    assert_eq!((map.len(), map.values().sum::<u64>(), map["36"], map.get("37"), keys[..3].iter().map(|k| k.as_str()).collect::<Vec<_>>()), (37, 499_500, (0..1000).filter(|i| i % 37 == 36).sum(), None, vec!["0", "1", "10"]));
    assert_eq!((map.remove("0"), map.len()), (Some((0..1000).filter(|i| i % 37 == 0).sum()), 36));
    let grid = vec![vec![3, 1], vec![], vec![2, 9, 4]];
    assert_eq!((grid.concat(), grid.iter().map(Vec::len).collect::<Vec<_>>(), grid.iter().flatten().max(), [[1, 2], [3, 4]].concat(), ["a", "b"].join("-"), grid.iter().rev().flatten().position(|&v| v == 3)), (vec![3, 1, 2, 9, 4], vec![2, 0, 3], Some(&9), vec![1, 2, 3, 4], "a-b".to_string(), Some(3)));
}

// BUG 1 (high): a range pattern over u128 / i128 compares the low 64 bits only.
fn u128_class(x: u128) -> u8 {
    match x { 0..=0xffff_ffff_ffff_ffff => 0, 0x1_0000_0000_0000_0000..=0xffff_ffff_ffff_ffff_ffff_ffff => 1, _ => 2 }
}
fn i128_class(x: i128) -> i8 {
    match x { i128::MIN..=-0x1_0000_0000_0000_0000 => -2, -0xffff_ffff_ffff_ffff..=-1 => -1, 0 => 0, 1..=0xffff_ffff_ffff_ffff => 1, _ => 2 }
}
#[test]
fn bug1_wide_range_patterns() {
    assert_eq!([0, u64::MAX as u128, 1 << 64, (1 << 96) - 1, 1 << 96, u128::MAX].map(|x| u128_class(bb(x))), [0, 0, 1, 1, 2, 2]);
    assert_eq!([i128::MIN, -(1 << 64), -(1 << 64) + 1, -1, 0, 1, u64::MAX as i128, 1 << 64].map(|x| i128_class(bb(x))), [-2, -2, -1, -1, 0, 1, 1, 2]);
    assert!(!matches!(bb(1u128 << 96), 0x1_0000_0000_0000_0000..=0xffff_ffff_ffff_ffff_ffff_ffff));
    assert_eq!(match bb(Some(1u128 << 64)) { Some(0..=0xffff_ffff_ffff_ffff) => 1, Some(_) => 2, None => 3 }, 2);
    assert_eq!(match bb(1u128 << 70) { n @ 5..=10 => n as u8, ..5 => 2, _ => 4 }, 4);

    const U: u128 = 1 << 64;
    const I: i128 = -(1 << 64);
    let at_boundary = [(true, true, true, false), (false, false, true, true), (false, false, false, true)];
    assert_eq!([U - 1, U, U + 1].map(|x| {
        let x = bb(x);
        (matches!(x, 1..U), matches!(x, ..U), match x { ..=U => true, _ => false }, matches!(x, U..))
    }), at_boundary);
    assert_eq!([I - 1, I, I + 1].map(|x| {
        let x = bb(x);
        (matches!(x, i128::MIN..I), matches!(x, ..I), match x { ..=I => true, _ => false }, matches!(x, I..))
    }), at_boundary);
}

// BUG 2 (medium): Vec::truncate (and clear, resize, resize_with, BinaryHeap::clear) drops the
// tail back to front; std drops it front to back, as one slice. A destructor that unwinds also
// leaves the elements before it in the Vec, where std has already taken the whole tail out.
fn v(n: i32) -> Vec<D> { (1..=n).map(D).collect() }
#[test]
fn bug2_vec_truncate_drops_front_to_back() {
    take();
    let mut a = v(6);
    a.truncate(3);
    assert_eq!(take(), [4, 5, 6]);
    a.clear();
    assert_eq!(take(), [1, 2, 3]);
    let mut a = v(5);
    a.resize_with(2, || D(0));
    assert_eq!(take(), [3, 4, 5]);
    drop(a);
    take();
    struct P(i32);
    impl Drop for P { fn drop(&mut self) { log(self.0); if self.0 == 3 { resume_unwind(Box::new(())); } } }
    let mut a: Vec<P> = (1..=5).map(P).collect();
    let r = catch_unwind(AssertUnwindSafe(|| a.truncate(1)));
    assert_eq!((r.is_err(), a.len(), take()), (true, 1, vec![2, 3, 4, 5]));
    std::mem::forget(a);
}

// BUG 3 (low): a plain range index of a slice or array that is out of range panics with the
// element-index message, and names the range's end where std names the start.
fn message(f: impl FnOnce() + std::panic::UnwindSafe) -> String {
    let e = catch_unwind(f).unwrap_err();
    e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default()
}
#[test]
fn bug3_slice_range_panic_messages() {
    assert_eq!(message(|| { let _ = &bb(&[1u8, 2, 3][..])[bb(2)..bb(1)]; }), "slice index starts at 2 but ends at 1");
    assert_eq!(message(|| { let _ = &bb(&[1u8, 2, 3][..])[bb(1)..bb(9)]; }), "range end index 9 out of range for slice of length 3");
    assert_eq!(message(|| { let _ = &bb(&[1u8, 2, 3][..])[bb(5)..]; }), "range start index 5 out of range for slice of length 3");
}
