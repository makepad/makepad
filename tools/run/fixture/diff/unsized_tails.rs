// diff_fast corpus program: values whose size or alignment is known at run time only: slices, str and custom
// structs with a slice, str or `dyn` tail (the tail's offset depends on the vtable's alignment), behind &, &mut,
// Box, Rc, Arc, RefCell and Mutex; and over-aligned types (32, 64, 128) as locals, arguments, results, array and
// Vec elements, enum payloads, captures and deep in a recursion, their addresses checked everywhere.
// rustc --test -O and `makepad test` (all tiers) must print identical D lines.
macro_rules! d { ($($a:tt)*) => { println!("D {}", format!($($a)*)) } }
fn rounds(f: fn()) {
    let ms: u64 = std::env::var("DIFF_SLEEP_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    for r in 0..4 { f(); if r < 3 && ms > 0 { std::thread::sleep(std::time::Duration::from_millis(ms)); } }
}
#[test]
fn run() { rounds(work); }

use std::cell::{Cell, RefCell};
use std::fmt::{Debug, Write};
use std::hint::black_box;
use std::rc::{Rc, Weak};
use std::sync::{Arc, Mutex};

thread_local! { static DROPS: Cell<u64> = const { Cell::new(0) }; }
fn drops() -> u64 { DROPS.replace(0) }
#[derive(Debug, Clone, PartialEq)]
struct Dd(u8);
impl Drop for Dd { fn drop(&mut self) { DROPS.set(DROPS.get() * 10 + self.0 as u64); } }

// ---- custom tails
#[derive(Debug)]
struct Wrapper<T: ?Sized> { head: u16, tail: T }
#[derive(Debug)]
#[allow(dead_code)]
struct Outer<T: ?Sized> { first: Dd, mid: [u8; 3], inner: Wrapper<T> }
#[derive(Debug)]
#[repr(align(16))]
#[allow(dead_code)]
struct Lined<T: ?Sized>(u8, Wrapper<T>);
#[repr(C)]
struct Raw<T: ?Sized> { len: u32, tag: u8, body: T }
trait Tail: Debug { fn sum(&self) -> u64; fn bump(&mut self); fn at(&self) -> usize { self as *const Self as *const u8 as usize } }
#[derive(Debug, Clone, Copy, PartialEq)] #[repr(align(32))] struct A32(u8);
#[derive(Debug, Clone, Copy, PartialEq)] #[repr(align(64))] struct A64([u16; 3]);
#[derive(Debug, Clone, Copy, PartialEq)] #[repr(C, align(128))] struct A128 { a: f64, b: u8 }
#[derive(Debug)] struct Empty;
#[derive(Debug)] #[repr(align(16))] struct EmptyWide;
impl Tail for u8 { fn sum(&self) -> u64 { *self as u64 } fn bump(&mut self) { *self += 1 } }
impl Tail for A32 { fn sum(&self) -> u64 { self.0 as u64 } fn bump(&mut self) { self.0 += 2 } }
impl Tail for A64 { fn sum(&self) -> u64 { self.0.iter().map(|&x| x as u64).sum() } fn bump(&mut self) { self.0[2] += 3 } }
impl Tail for A128 { fn sum(&self) -> u64 { self.a as u64 + self.b as u64 } fn bump(&mut self) { self.b += 4 } }
impl Tail for Empty { fn sum(&self) -> u64 { 0 } fn bump(&mut self) {} }
impl Tail for EmptyWide { fn sum(&self) -> u64 { 16 } fn bump(&mut self) {} }
impl Tail for (Dd, u32) { fn sum(&self) -> u64 { self.1 as u64 } fn bump(&mut self) { self.1 *= 2 } }
#[inline(never)]
fn tail(w: &mut Outer<dyn Tail>) -> (u64, usize, usize, bool) {
    w.inner.tail.bump();
    w.inner.head += 1;
    w.mid[2] ^= 0xff;
    let t = &w.inner.tail;
    (t.sum(), size_of_val(w), align_of_val(w), t.at() % align_of_val(t) == 0)
}
fn dyn_tails() {
    macro_rules! all { ($($e:expr),*) => { $({
        let mut b: Box<Outer<dyn Tail>> = Box::new(Outer { first: Dd(1), mid: [1, 2, 3], inner: Wrapper { head: 500, tail: $e } });
        let r = tail(&mut b);
        let rc: Rc<RefCell<dyn Tail>> = Rc::new(RefCell::new($e));
        let weak: Weak<RefCell<dyn Tail>> = Rc::downgrade(&rc);
        rc.borrow_mut().bump();
        let ok = { let t = rc.borrow(); t.at() % align_of_val(&*t) == 0 };
        let arc: Arc<Mutex<Wrapper<Mutex<dyn Tail>>>>;
        arc = { let a: Arc<Mutex<Wrapper<Mutex<dyn Tail>>>> = Arc::new(Mutex::new(Wrapper { head: 7, tail: Mutex::new($e) })); a };
        let s = { let mut m = arc.lock().unwrap(); m.head += 1; m.tail.get_mut().unwrap().bump(); let t = m.tail.lock().unwrap(); (m.head, t.sum()) };
        d!("dyn {:?} {:?} {:?} {} {:?} {:?}", r, b, weak.upgrade().map(|r| r.borrow().sum()), ok, s, size_of_val(&*rc));
        drop(rc);
        let l: Box<Lined<dyn Tail>> = Box::new(Lined(3, Wrapper { head: 4, tail: $e }));
        d!("dyn aligned {} {} {:?} {}", size_of_val(&*l), align_of_val(&*l), l, l.1.tail.at() % align_of_val(&l.1.tail) == 0);
        drop(l);
        drops();
        d!("dyn dropped {} {}", weak.upgrade().is_none(), { drop(b); drop(arc); drops() });
    })* } }
    all!(5u8, A32(6), A64([1, 2, 3]), A128 { a: 9.0, b: 1 }, Empty, EmptyWide, (Dd(4), 8));
}
#[inline(never)]
fn slice_tail<T: Debug + Clone>(w: &mut Wrapper<[T]>) -> String {
    let n = w.tail.len();
    if n > 1 { w.tail.swap(0, n - 1); }
    if let [a, .., b] = &mut w.tail { *a = b.clone(); }
    format!("{:?} {} {}", w, size_of_val(w), size_of_val(&w.tail))
}
fn slice_tails() {
    d!("slice {}", slice_tail(&mut Wrapper { head: 1, tail: [1u8, 2, 3] } as &mut Wrapper<[u8]>));
    let mut b: Box<Wrapper<[Dd]>> = Box::new(Wrapper { head: 2, tail: [Dd(1), Dd(2), Dd(3)] });
    d!("slice {} {}", slice_tail(&mut b), { drop(b); drops() });
    let mut b: Box<Wrapper<[A64]>> = Box::new(Wrapper { head: 3, tail: [A64([1; 3]), A64([2; 3])] });
    d!("slice {} {}", slice_tail(&mut b), b.tail.as_ptr() as usize % 64);
    d!("slice {}", slice_tail::<u64>(&mut Wrapper { head: 4, tail: [] } as &mut Wrapper<[u64]>));
    let raw: &Raw<[u16]> = &Raw { len: 5, tag: 9, body: [7u16; 5] };
    let p = raw as *const Raw<[u16]>;
    let again = unsafe { &*(std::ptr::slice_from_raw_parts(p as *const u16, 2) as *const Raw<[u16]>) };
    d!("raw {} {} {:?} {:?} {}", raw.len, raw.tag, &raw.body, &again.body, size_of_val(again));
    let nested: Box<Outer<[String]>> = Box::new(Outer { first: Dd(8), mid: [0; 3], inner: Wrapper { head: 1, tail: ["a".to_string(), "bc".into()] } });
    d!("nested {:?} {}", nested, nested.inner.tail.iter().map(|s| s.len()).sum::<usize>());
    drop(nested);
    d!("nested {}", drops());
}

// ---- slices and str
#[inline(never)]
fn split(s: &str) -> (&str, char, &str) { let i = s.char_indices().nth(s.chars().count() / 2).unwrap().0; let (a, b) = s.split_at(i); let c = b.chars().next().unwrap(); (a, c, &b[c.len_utf8()..]) }
#[inline(never)]
fn pattern(v: &[i32]) -> String { match v { [] => "none".into(), [x] => format!("one {x}"), [a, mid @ .., z] if a == z => format!("same {mid:?}"), [a, b, rest @ ..] => format!("{a} {b} +{}", rest.len()) } }
fn slices() {
    d!("{:?} {:?}", split("smörgåsbord"), split("日本語🦀!"));
    for v in [&[][..], &[4], &[5, 6, 5], &[1, 2, 3, 4]] { d!("{}", pattern(v)); }
    let mut a: [[u8; 3]; 4] = std::array::from_fn(|i| [i as u8; 3]);
    { let flat = a.as_flattened_mut(); let (x, y) = flat.split_at_mut(5); x[4] = 99; y[0] = x[4] - 1; let (l, r) = y.split_last_mut().unwrap(); *l += r[1]; }
    d!("{:?} {:?}", a, a.concat());
    let units = [(); 7];
    d!("{} {} {}", units.iter().count(), units[2..].len(), size_of_val(&units[..]));
    let rc: Rc<[Dd]> = (1..4).map(Dd).collect();
    let r2: Rc<[Dd]> = vec![Dd(5), Dd(6)].into();
    let text: Arc<str> = "shared".into();
    let bytes: Arc<[u8]> = text.clone().into();
    let bx: Box<str> = text[2..].into();
    d!("{:?} {:?} {} {:?} {} {}", rc, r2, text, bytes, bx, Arc::strong_count(&text));
    let mut v = bx.into_string();
    v.make_ascii_uppercase();
    drop((rc, r2));
    d!("{} {}", v, drops());
    let any: [Box<dyn Debug>; 4] = [Box::new([1u8; 2]), Box::new("s"), Box::new(vec![A32(1)]), Box::new(Some(A128 { a: 0.5, b: 2 }))];
    let mut s = String::new();
    for x in &any { write!(s, "{:?}/{}/{} ", x, size_of_val(&**x), align_of_val(&**x)).unwrap(); }
    d!("{}", s);
}

// ---- over-aligned values
fn ok<T>(x: &T) -> bool { black_box(x as *const T as usize) % align_of::<T>() == 0 }
#[inline(never)]
fn args(k: u8, a: A32, b: A64, m: u32, c: A128, z: (u8, A64)) -> (A128, A32, u32) {
    assert!(ok(&a) && ok(&b) && ok(&c) && ok(&z) && ok(&z.1));
    (A128 { a: c.a + z.1.0[1] as f64, b: k + b.0[0] as u8 }, A32(a.0 * 2), m + z.0 as u32)
}
#[derive(Clone, Debug)]
#[allow(dead_code)]
enum E { Small(u8), Big(A64, u8), Text(String) }
#[inline(never)]
fn recurse(n: u32, x: A64) -> (u64, bool) {
    let pad = [n as u8; 5];
    let mut l = A128 { a: n as f64, b: pad[n as usize % 5] };
    black_box((&mut l, &pad));
    if n == 0 { return (x.sum(), ok(&l)); }
    let (s, good) = recurse(n - 1, A64([x.0[1], x.0[2], n as u16]));
    let here = [A32(1), A32(n as u8)];
    (s.wrapping_mul(3) + l.sum() + here[1].sum(), good && ok(&l) && ok(&here) && ok(&x))
}
fn aligned() {
    let r = args(3, A32(4), A64([5, 6, 7]), 8, A128 { a: 1.5, b: 9 }, (10, A64([11, 12, 13])));
    d!("args {:?} {}", r, ok(&r.0) && ok(&r.1));
    let mut v: Vec<A64> = (0..5).map(|i| A64([i; 3])).collect();
    v.push(A64([50; 3]));
    v.sort_by_key(|a| std::cmp::Reverse(a.0[0]));
    d!("vec {:?} {} {}", v, v.iter().all(ok), v.as_ptr() as usize % 64);
    let es = vec![E::Small(1), E::Big(A64([7; 3]), 2), E::Text("t".into())];
    d!("enum {:?} {} {}", es.clone(), size_of::<E>(), es.iter().all(|e| ok(e) && if let E::Big(a, _) = e { ok(a) } else { true }));
    let (a, b) = (black_box(A128 { a: 2.0, b: 3 }), black_box(A32(9)));
    let f = move |x: u64| { assert!(ok(&a) && ok(&b)); x + a.sum() + b.sum() };
    let bf: Box<dyn Fn(u64) -> u64> = Box::new(f);
    d!("closure {} {} {}", bf(1), size_of_val(&*bf), align_of_val(&*bf));
    d!("recurse {:?}", recurse(black_box(40), A64([1, 2, 3])));
    let t = std::thread::spawn(|| recurse(9, A64([4, 5, 6]))).join().unwrap();
    d!("thread {:?} {:?}", t, [Some(A32(1)), None].map(|o| (o, ok(&o))));
}

fn work() { drops(); dyn_tails(); slice_tails(); slices(); aligned(); }
