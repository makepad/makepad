// diff_fast corpus program: what runs, in which order and with which values, when a panic unwinds:
// - through frames the optimiser inlines (guards in nested `#[inline(always)]` calls and loops; the
//   guards read locals changed just before the panic, so a stale register or slot shows);
// - out of a `Drop::drop` (the other fields, elements and locals still drop, the value an assignment
//   was storing is still stored);
// - into `catch_unwind`: nested, inside a drop that runs during another unwind, across trait objects,
//   generic wrappers, `extern "C-unwind"` calls and large return values; payloads of every kind.
// rustc --test -O and `makepad test` (all tiers) must print identical D lines.
macro_rules! d { ($($a:tt)*) => { println!("D {}", format!($($a)*)) } }
fn rounds(f: fn()) {
    let ms: u64 = std::env::var("DIFF_SLEEP_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    for r in 0..4 { f(); if r < 3 && ms > 0 { std::thread::sleep(std::time::Duration::from_millis(ms)); } }
}
#[test]
fn run() { rounds(work); }

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::hint::black_box;
use std::panic::{catch_unwind, panic_any, resume_unwind, AssertUnwindSafe, UnwindSafe};

thread_local! { static LOG: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) }; }
fn log(s: String) { LOG.with(|l| l.borrow_mut().push(s)); }
fn take() -> String { LOG.with(|l| std::mem::take(&mut *l.borrow_mut())).join(" ") }
fn msg(e: Box<dyn Any + Send>) -> String {
    match e.downcast::<String>() {
        Ok(s) => format!("S:{s}"),
        Err(e) => match e.downcast::<&'static str>() {
            Ok(s) => format!("s:{s}"),
            Err(e) => match e.downcast::<Payload>() { Ok(p) => format!("P:{}", p.0), Err(_) => "?".into() },
        },
    }
}
struct Payload(u64);
impl Drop for Payload { fn drop(&mut self) { log(format!("payload{}", self.0)); } }
fn caught<R>(f: impl FnOnce() -> R) -> Result<R, String> { catch_unwind(AssertUnwindSafe(f)).map_err(msg) }

// ---- inlined frames
struct Reads<'a>(&'static str, &'a Cell<u64>, &'a Cell<f64>);
impl Drop for Reads<'_> { fn drop(&mut self) { log(format!("{}={}/{}", self.0, self.1.get(), self.2.get())); } }
#[inline(always)]
fn leaf(i: u64, limit: u64, n: &Cell<u64>) -> u64 {
    let f = Cell::new(i as f64 * 0.5);
    let _g = Reads("leaf", n, &f);
    n.set(n.get() + i);
    f.set(f.get() + 0.25);
    if i == limit { panic!("leaf {} {}", i, n.get()); }
    n.get() ^ i
}
#[inline(always)]
fn middle(i: u64, limit: u64, n: &Cell<u64>, f: &Cell<f64>) -> u64 {
    let _g = Reads("middle", n, f);
    let mut sum = 0;
    for k in 0..3 {
        f.set(f.get() + k as f64);
        sum += leaf(i + k, limit, n);
    }
    sum
}
#[inline(never)]
fn outer(limit: u64) -> u64 {
    let (n, f) = (Cell::new(100), Cell::new(1.0));
    let _g = Reads("outer", &n, &f);
    let mut total = 0u64;
    let mut owned = Vec::new();
    for i in 0..2 {
        owned.push(Named(["own0", "own1"][i as usize]));
        total = total.wrapping_mul(31).wrapping_add(middle(i * 3, limit, &n, &f));
        n.set(n.get() * 2);
    }
    total
}
// the guard owns the running value: what the loop kept in registers must be in it when the panic comes
struct Tally { sum: u64, prod: f64, hits: [u16; 5] }
impl Drop for Tally { fn drop(&mut self) { log(format!("tally {} {} {:?}", self.sum, self.prod, self.hits)); } }
#[inline(never)]
fn tally(v: &[u32], den: &[u32]) -> u64 {
    let mut t = Tally { sum: 0, prod: 1.0, hits: [0; 5] };
    for (i, &x) in v.iter().enumerate() {
        t.sum += x as u64;
        t.prod *= 1.5;
        t.hits[x as usize % 5] += 1;
        t.sum += (x / den[i]) as u64;
    }
    t.sum
}
#[inline(always)]
fn checked_get(v: &[u32], i: usize) -> u32 { v[i] }
#[inline(never)]
fn index_past(v: &[u32], n: usize) -> u32 {
    let mut a = Named("index-a");
    let mut s = 0;
    for i in 0..n { s += checked_get(v, i); if s > 5 { a = Named("index-b"); } }
    drop(a);
    s
}

// ---- panic inside drop
struct Named(&'static str);
impl Drop for Named { fn drop(&mut self) { log(self.0.to_string()); } }
struct Bomb<'a>(&'static str, &'a Cell<u32>);
impl Drop for Bomb<'_> {
    fn drop(&mut self) {
        let _inside = Named("bomb-local");
        self.1.set(self.1.get() + 1);
        log(format!("{}{}", self.0, self.1.get()));
        if !std::thread::panicking() { panic!("drop {}", self.0); }
    }
}
struct Fields<'a> { _a: Named, _b: Bomb<'a>, _c: Named, _d: Box<Named> }
impl Drop for Fields<'_> { fn drop(&mut self) { log("fields".into()); } }
#[allow(dead_code)]
enum Tree<'a> { Leaf(Bomb<'a>), Node(Box<Tree<'a>>, Named, Box<Tree<'a>>) }
#[inline(never)]
fn tree<'a>(n: &'a Cell<u32>, depth: u32) -> Tree<'a> {
    if depth == 0 { Tree::Leaf(Bomb("leaf", n)) } else { Tree::Node(Box::new(tree(n, depth - 1)), Named("node"), Box::new(tree(n, depth - 1))) }
}
struct CatchInDrop(u32);
impl Drop for CatchInDrop {
    fn drop(&mut self) {
        let was = std::thread::panicking();
        let r = caught(|| { let _g = Named("in-drop"); if self.0 > 0 { panic!("nested {}", self.0) } self.0 });
        log(format!("catch-in-drop {was} {r:?} {}", std::thread::panicking()));
    }
}

fn drops() {
    let n = Cell::new(0);
    let r = caught(|| { let _first = Named("first"); let _f = Fields { _a: Named("a"), _b: Bomb("b", &n), _c: Named("c"), _d: Box::new(Named("d")) }; let _last = Named("last"); 7 });
    d!("drop of a field: {:?} n={} [{}]", r, n.get(), take());
    n.set(0);
    let r = caught(|| drop(vec![Bomb("v", &n), Bomb("w", &n), Bomb("x", &n)]));
    d!("vec elements: {:?} n={} [{}]", r, n.get(), take());
    n.set(0);
    let r = caught(|| { let _a = [Bomb("p", &n), Bomb("q", &n)]; black_box(&_a); });
    d!("array elements: {:?} n={} [{}]", r, n.get(), take());
    n.set(0);
    let r = caught(|| { let _t = (Named("t0"), Bomb("t1", &n), Named("t2")); });
    d!("tuple: {:?} [{}]", r, take());
    n.set(0);
    let r = caught(|| match tree(&n, 2) { Tree::Node(l, ..) => { log("bound".into()); drop(l); } Tree::Leaf(_) => {} });
    d!("tree: {:?} n={} [{}]", r, n.get(), take());
    n.set(0);
    // the old value's drop panics: the new one is in place when the slot is dropped
    let r = caught(|| { let mut x: Box<dyn Any> = Box::new(1u8); black_box(&mut x); let mut s = (Bomb("old", &n), 5); s.0 = Bomb("new", &n); s.1 });
    d!("assignment: {:?} n={} [{}]", r, n.get(), take());
    n.set(0);
    let mut slot = Some(Bomb("some", &n));
    let r = caught(|| slot = None);
    d!("option slot: {:?} {} [{}]", r, slot.is_none(), take());
    let r = caught(|| { let _c = CatchInDrop(3); let _d = CatchInDrop(0); if black_box(true) { panic!("outer") } });
    d!("catch in drop: {:?} [{}]", r, take());
    let r = caught(|| { let _c = CatchInDrop(1); 9 });
    d!("catch in drop, no panic: {:?} [{}]", r, take());
}

// ---- catch_unwind boundaries
trait Step { fn step(&self, n: u32) -> u32; }
struct Fail(u32);
struct Wrap<S: ?Sized>(Named, S);
impl Step for Fail { fn step(&self, n: u32) -> u32 { let _g = Named("fail"); if n == self.0 { panic_any(Payload(n as u64)) } n * 10 } }
impl<S: Step + ?Sized> Step for Wrap<S> { fn step(&self, n: u32) -> u32 { let _g = Named("wrap"); log((self.0).0.to_uppercase()); self.1.step(n) + 1 } }
#[inline(never)]
fn guarded<S: Step + ?Sized>(s: &S, n: u32) -> Result<u32, String> { caught(|| s.step(n)) }
struct Retry<F>(F, u32);
impl<F: Fn(u32) -> R + UnwindSafe + std::panic::RefUnwindSafe, R> Retry<F> {
    fn go(&self) -> (u32, Option<R>) {
        for i in 0..self.1 { if let Ok(r) = catch_unwind(|| (self.0)(i)) { return (i, Some(r)); } }
        (self.1, None)
    }
}
#[derive(Debug, Clone, Copy, PartialEq)]
struct Large { a: [u64; 20], f: f32, t: u8 }
#[inline(never)]
fn large(n: u64) -> Large { let mut a = [n; 20]; for i in 0..20 { a[i] = n.wrapping_mul(i as u64 + 3); } if n == 13 { panic!("large") } Large { a, f: n as f32 / 4.0, t: n as u8 } }
extern "C-unwind" fn c_frame(n: u32, f: extern "C-unwind" fn(u32) -> u32) -> u32 { let _g = Named("c-frame"); f(n) + 1 }
extern "C-unwind" fn c_leaf(n: u32) -> u32 { if n > 4 { panic!("c {n}") } n }
fn nested(depth: u32) -> Result<u32, String> {
    let _g = Named("nest");
    if depth == 0 { panic!("deepest") }
    let r = caught(|| nested(depth - 1).unwrap_or_else(|e| panic!("{e}<{depth}")));
    if depth % 2 == 0 { r.or(Ok(depth)) } else { r }
}
#[track_caller]
fn located() -> u32 { std::panic::Location::caller().line() }

fn boundaries() {
    let w: Box<dyn Step> = Box::new(Wrap(Named("w1"), Wrap(Named("w2"), Fail(3))));
    let u: &Wrap<dyn Step> = &Wrap(Named("u"), Fail(4));
    for n in [2, 3, 4] { d!("dyn {} {:?} {:?} [{}]", n, guarded(&*w, n), guarded(u, n), take()); }
    drop(w);
    d!("dropped [{}]", take());
    // (panics written in a macro's arguments: known/macro_arg_locations.rs)
    let (third, never) = (Retry(|i| if i < 3 { panic!("again") } else { [i as u64; 9] }, 5).go(), Retry(|i| -> String { panic!("never {i}") }, 2).go());
    d!("retry {:?} {:?}", third, never);
    for n in [12, 13] { let r = caught(|| large(black_box(n))); d!("large {:?}", r.map(|l| (l.a.iter().fold(0u64, |h, x| h.rotate_left(5) ^ x), l.f, l.t))); }
    for n in [4, 5] { d!("c {:?} [{}]", caught(|| c_frame(n, c_leaf)), take()); }
    d!("nested {:?} {:?} [{}]", caught(|| nested(3)), caught(|| nested(4)), take());
    let r = caught(|| { let e = catch_unwind(|| panic_any(Payload(1))).unwrap_err(); log("between".into()); resume_unwind(e) });
    let r: Result<(), String> = r;
    d!("resumed {:?} [{}]", r, take());
    let line = line!();
    d!("caller {} {}", located() - line, { let f: fn() -> u32 = || located(); f() - line });
}

fn work() {
    take();
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|i| { let l = i.location().unwrap(); log(format!("<{}:{}>", l.line(), l.column())); }));
    for limit in [1, 4, 99] { let r = caught(|| outer(black_box(limit))); d!("outer {} {:?} [{}]", limit, r, take()); }
    let v = [3, 9, 14, 7, 21, 5];
    for den in [[1, 2, 3, 4, 5, 6], [1, 2, 3, 0, 5, 6], [0, 1, 1, 1, 1, 1]] { let r = caught(|| tally(&v, &den)); d!("tally {:?} [{}]", r, take()); }
    for n in [1, 2, 6, 7] { let r = caught(|| index_past(&v, n)); d!("index {} {:?} [{}]", n, r, take()); }
    drops();
    boundaries();
    std::panic::set_hook(hook);
}
