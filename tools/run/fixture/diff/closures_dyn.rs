// diff_fast corpus program: closures and trait objects:
// - captures by move, by reference and of single fields (edition 2021), with the drop order of what was captured
//   when a closure is called, dropped uncalled, or panics; boxed FnOnce / FnMut / Fn;
// - upcasts from a trait object to each of its supertraits (a diamond too), through &, &mut, Box, Rc and Arc;
// - receivers of size zero, over-aligned ones, and `Box<Self>`, `Rc<Self>`, `Pin<&mut Self>` receivers.
// rustc --test -O and `makepad test` (all tiers) must print identical D lines.
macro_rules! d { ($($a:tt)*) => { println!("D {}", format!($($a)*)) } }
fn rounds(f: fn()) {
    let ms: u64 = std::env::var("DIFF_SLEEP_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    for r in 0..4 { f(); if r < 3 && ms > 0 { std::thread::sleep(std::time::Duration::from_millis(ms)); } }
}
#[test]
fn run() { rounds(work); }

use std::any::Any;
use std::cell::RefCell;
use std::fmt::{Debug, Display};
use std::hint::black_box;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;

thread_local! { static LOG: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) }; }
fn log(s: impl Into<String>) { LOG.with(|l| l.borrow_mut().push(s.into())); }
fn take() -> String { LOG.with(|l| std::mem::take(&mut *l.borrow_mut())).join(" ") }
struct N(&'static str);
impl Drop for N { fn drop(&mut self) { log(self.0); } }

// ---- captures
struct Three { a: N, b: N, c: (N, u32) }
fn three() -> Three { Three { a: N("a"), b: N("b"), c: (N("c"), 5) } }
#[inline(never)]
fn call_once<R>(f: impl FnOnce() -> R) -> R { log("call"); let r = f(); log("called"); r }
#[inline(never)]
fn never_called(f: Box<dyn FnOnce(u32) -> N>) { log("uncalled"); drop(f); log("end"); }
fn captures() {
    let t = three();
    let f = move || { let _b = &t.b; log("body"); t.c.1 };
    d!("whole fields, by move {} [{}]", call_once(f), take());
    let t = three();
    let f = || { drop(t.b); log("body"); };
    log("made");
    call_once(f);
    log("after");
    drop(t.a);
    drop(t.c);
    d!("one field moved [{}]", take());
    let (x, y, z) = (N("x"), N("y"), N("z"));
    let f = move |keep: bool| { let _z = z; if keep { std::mem::forget(x) } else { drop(x) } log("mid"); drop(y); };
    f(black_box(false));
    d!("moved in the body [{}]", take());
    let (x, y) = (N("x"), N("y"));
    never_called(Box::new(move |n| { log(n.to_string()); drop(y); x }));
    d!("uncalled [{}]", take());
    let (x, y) = (N("x"), N("y"));
    let f: Box<dyn FnOnce(u32) -> N> = Box::new(move |n| { log(n.to_string()); drop(y); x });
    let r = black_box(f)(3);
    log("returned");
    drop(r);
    d!("boxed once [{}]", take());
    let (x, y) = (N("x"), N("y"));
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || { let _in = N("in"); drop(y); if black_box(true) { std::panic::resume_unwind(Box::new(1)) } drop(x); }));
    d!("panicked {} [{}]", r.is_err(), take());

    let mut v = vec![1, 2, 3];
    let mut total = 0u64;
    let mut add = |n: u64| { v.push(n as i32); total += n; v.len() };
    d!("by mutable reference {} {}", add(5), add(6));
    d!("{:?} {}", v, total);
    let mut s = (String::from("s"), [1u8; 3], 0.5f64);
    { let (p, q) = (&mut s.0, &s.1); let mut g = || { p.push_str("++"); q.iter().sum::<u8>() }; g(); g(); }
    { let mut h = || { s.2 *= 3.0; s.1[1] = 9; }; h(); h(); }
    d!("disjoint {:?}", s);
    let k = black_box(7u8);
    let small = move || k;
    let big = move |i: usize| { let a = [k as u64; 6]; a[i] + v[i] as u64 };
    d!("sizes {} {} {}", size_of_val(&small), size_of_val(&big), big(2) + small() as u64);
}
fn compose<A, B, C>(f: impl Fn(A) -> B, g: impl Fn(B) -> C) -> impl Fn(A) -> C { move |x| g(f(x)) }
fn counter(step: u32) -> impl FnMut() -> u32 + Clone { let mut n = 0; move || { n += step; n } }
fn fix(f: &dyn Fn(&dyn Fn(u64) -> u64, u64) -> u64, n: u64) -> u64 { f(&|k| fix(f, k), n) }
#[inline(never)]
fn fold(fs: &mut [Box<dyn FnMut(f32) -> f32 + '_>], x: f32) -> f32 { fs.iter_mut().fold(x, |x, f| f(x)) }
fn values() {
    d!("compose {}", compose(compose(|x: u8| x as f32 * 1.5, |f| (f, f as i32)), |(f, i)| format!("{f}/{i}"))(5));
    let mut a = counter(3);
    a();
    let mut b = a.clone();
    d!("counter {} {} {} {}", a(), a(), b(), a());
    d!("fix {} {}", fix(&|me, n| if n < 2 { n } else { me(n - 1) + me(n - 2) }, 17), fix(&|me, n| if n == 0 { 1 } else { n.wrapping_mul(me(n - 1)) }, 20));
    let mut seen = Vec::new();
    let mut last = 0.0;
    d!("fold {}", fold(&mut [Box::new(|x| { seen.push(x); x + 1.0 }), Box::new(|x| x * 2.0), Box::new(|x| std::mem::replace(&mut last, x))], 3.0));
    d!("{:?} {}", seen, last);
    let table: [(&str, fn(i32, i32) -> i32); 4] = [("add", |a, b| a + b), ("sub", |a, b| a - b), ("max", i32::max), ("pow", |a, b| a.pow(b as u32))];
    d!("table {:?}", black_box(&table).iter().map(|(n, f)| (*n, f(7, 3))).collect::<Vec<_>>());
}

// ---- supertraits
trait Base { fn base(&self) -> String; fn set(&mut self, _: u32) {} }
trait Left: Base { fn left(&self) -> u32; fn both(&self) -> String { format!("{}+{}", self.base(), self.left()) } }
trait Right: Base + Display { fn right(&self) -> f64; }
trait Low: Left + Right + Any + Send + Sync { fn low(&self) -> u8; fn gen<T>(&self, t: T) -> T where Self: Sized { t } }
struct Real { n: u32, tail: [u64; 4], _drop: N }
#[derive(Clone, Copy)]
struct Zero;
#[repr(align(64))]
struct Aligned(u8);
macro_rules! low { ($t:ty, $n:ident => $v:expr, $x:ident => $set:expr) => {
    impl Base for $t { fn base(&self) -> String { let $n = self; format!("{}:{}", stringify!($t), $v) } fn set(&mut self, $x: u32) { let $n = self; $set } }
    impl Left for $t { fn left(&self) -> u32 { let $n = self; ($v) * 2 } }
    impl Display for $t { fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { let $n = self; write!(f, "<{:>4}>", $v) } }
    impl Right for $t { fn right(&self) -> f64 { let $n = self; ($v) as f64 / 4.0 } }
    impl Low for $t { fn low(&self) -> u8 { size_of_val(self) as u8 } }
} }
low!(Real, s => s.n + s.tail[3] as u32, x => { s.n = x; s.tail[3] += 1; });
low!(Zero, _s => 1u32, _x => {});
low!(Aligned, s => { assert_eq!(s as *const _ as usize % 64, 0); s.0 as u32 }, x => s.0 = x as u8);
#[inline(never)]
fn bases(b: &dyn Base, l: &dyn Left, r: &dyn Right) -> String { let up: &dyn Base = l; let up2: &dyn Base = r; let show: &dyn Display = r; format!("{} {} {} {} {} {} {}", b.base(), up.base(), up2.base(), l.both(), r.right(), show, size_of_val(b) + align_of_val(show)) }
fn upcasts() {
    let mut all: Vec<Box<dyn Low>> = vec![Box::new(Real { n: 9, tail: [1; 4], _drop: N("real") }), Box::new(Zero), Box::new(Aligned(40))];
    for (i, l) in all.iter_mut().enumerate() {
        let s = bases(&**l, &**l, &**l);
        { let b: &mut dyn Left = &mut **l; let b: &mut dyn Base = b; b.set(i as u32 + 70); }
        d!("{} | {} {} {}", s, l.both(), l.right(), l.low());
        let any: &dyn Any = &**l;
        d!("any {} {} {:?}", any.is::<Real>(), any.is::<Zero>(), any.downcast_ref::<Aligned>().map(|a| a.0));
    }
    let any: Box<dyn Any> = all.remove(1);
    d!("zero {} {}", any.downcast::<Zero>().map(|z| z.gen(7)).unwrap_or(0), all.len());
    let base: Box<dyn Base> = { let l: Box<dyn Left> = all.remove(0); l };
    log("base");
    drop(base);
    let rc: Rc<dyn Low> = Rc::new(Aligned(3));
    let r: Rc<dyn Right> = rc.clone();
    let b: Rc<dyn Base> = r.clone();
    let arc: Arc<dyn Base> = { let a: Arc<dyn Low> = Arc::new(Real { n: 1, tail: [2; 4], _drop: N("arc") }); a };
    d!("counted {} {} {} {} [{}]", Rc::strong_count(&rc), b.base(), r, arc.base(), take());
    drop(arc);
    d!("dropped [{}]", take());
}

// ---- receivers
trait Recv: Debug {
    fn by_ref(&self) -> usize;
    fn by_box(self: Box<Self>) -> String;
    fn by_rc(self: Rc<Self>) -> usize;
    fn by_pin(self: Pin<&mut Self>, n: u8) -> u8;
}
#[derive(Debug)] struct Nil;
#[derive(Debug)] struct NilDrop;
#[derive(Debug)] struct Some3([u8; 3]);
impl Drop for NilDrop { fn drop(&mut self) { log("nil"); } }
impl Recv for Nil { fn by_ref(&self) -> usize { 1 } fn by_box(self: Box<Self>) -> String { "nil".into() } fn by_rc(self: Rc<Self>) -> usize { Rc::strong_count(&self) } fn by_pin(self: Pin<&mut Self>, n: u8) -> u8 { n } }
impl Recv for NilDrop { fn by_ref(&self) -> usize { size_of_val(self) } fn by_box(self: Box<Self>) -> String { let s = *self; format!("{s:?}") } fn by_rc(self: Rc<Self>) -> usize { Rc::strong_count(&self) + 10 } fn by_pin(self: Pin<&mut Self>, n: u8) -> u8 { n + 1 } }
impl Recv for Some3 { fn by_ref(&self) -> usize { self.0[2] as usize } fn by_box(self: Box<Self>) -> String { format!("{:?}", self.0) } fn by_rc(self: Rc<Self>) -> usize { self.0[1] as usize } fn by_pin(mut self: Pin<&mut Self>, n: u8) -> u8 { self.0[0] += n; self.0[0] } }
fn receivers() {
    let boxes: Vec<Box<dyn Recv>> = vec![Box::new(Nil), Box::new(NilDrop), Box::new(Some3([1, 2, 3]))];
    let rcs: [Rc<dyn Recv>; 3] = [Rc::new(Nil), Rc::new(NilDrop), Rc::new(Some3([4, 5, 6]))];
    for (mut b, r) in boxes.into_iter().zip(rcs) {
        let p = Box::as_mut(&mut b);
        let n = unsafe { Pin::new_unchecked(p) }.by_pin(4);
        d!("{:?} {} {} {} {}", b, n, b.by_ref(), r.clone().by_rc(), r.by_ref());
        d!("{} [{}]", b.by_box(), take());
    }
    d!("[{}]", take());
    // closures without captures as trait objects: receivers of size zero
    let fs: Vec<Box<dyn Fn(i32) -> i32>> = vec![Box::new(|x| x + 1), Box::new(|x| x * x), Box::new(i32::abs)];
    d!("{:?}", fs.iter().map(|f| (size_of_val(&**f), f(-6))).collect::<Vec<_>>());
}

fn work() { take(); captures(); values(); upcasts(); receivers(); }
