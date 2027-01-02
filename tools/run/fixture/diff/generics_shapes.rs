// diff_fast corpus program: one generic body for many types, where bodies may be shared by shape:
// - types of one size and alignment that must not be mixed up (u32 / i32 / f32 / char / NonZero, bool / u8,
//   two structs that differ only in their Drop, Ord or Hash);
// - HashMap, BTreeMap and Vec over keys and values of 0, 1, 8, 24 and 64 bytes, over-aligned ones, enums with
//   niches and types with drop glue: insert, overwrite, entry, remove, retain, clone, drain, with every value's
//   drop counted. Map iteration order is random, so what a map prints is a sum or sorted.
// rustc --test -O and `makepad test` (all tiers) must print identical D lines.
macro_rules! d { ($($a:tt)*) => { println!("D {}", format!($($a)*)) } }
fn rounds(f: fn()) {
    let ms: u64 = std::env::var("DIFF_SLEEP_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    for r in 0..4 { f(); if r < 3 && ms > 0 { std::thread::sleep(std::time::Duration::from_millis(ms)); } }
}
#[test]
fn run() { rounds(work); }

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Debug;
use std::hash::{Hash, Hasher};
use std::hint::black_box;
use std::num::{NonZeroU32, NonZeroU64};
use std::rc::Rc;

thread_local! { static LIVE: Cell<i64> = const { Cell::new(0) }; static DROPS: Cell<u64> = const { Cell::new(0) }; }
#[derive(Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Counted(u64);
impl Counted { fn new(n: u64) -> Counted { LIVE.set(LIVE.get() + 1); Counted(n) } }
impl Clone for Counted { fn clone(&self) -> Counted { Counted::new(self.0) } }
impl Drop for Counted { fn drop(&mut self) { LIVE.set(LIVE.get() - 1); DROPS.set(DROPS.get().wrapping_mul(3).wrapping_add(self.0)); } }

// ---- values made from a number, for every shape
trait Make: Clone + Debug + PartialEq { fn make(n: u64) -> Self; }
macro_rules! make { ($($t:ty: $n:ident => $e:expr;)*) => { $(impl Make for $t { fn make($n: u64) -> $t { $e } })* } }
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(align(32))]
struct Wide(u8);
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Inner { A(bool), B, C(char) }
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Nested { X(Option<Inner>), Y(Option<Box<u32>>), Z, W(String) }
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Unit;
make! {
    (): _n => ();
    Unit: _n => Unit;
    bool: n => n % 2 == 1;
    u8: n => n as u8;
    i8: n => n as i8;
    u16: n => (n * 259) as u16;
    u32: n => (n as u32).wrapping_mul(0x9e37_79b9);
    i32: n => (n as i32).wrapping_mul(-0x1e37_79b9);
    f32: n => n as f32 * -0.75;
    char: n => char::from_u32(0x3b1 + n as u32 % 500).unwrap();
    NonZeroU32: n => NonZeroU32::new(n as u32 + 1).unwrap();
    u64: n => n.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    f64: n => n as f64 / 8.0;
    u128: n => (n as u128) << 77 | n as u128;
    [u64; 3]: n => [n, !n, n << 9];
    [u8; 3]: n => [n as u8, 7, (n >> 1) as u8];
    [u64; 8]: n => std::array::from_fn(|i| n * i as u64);
    Wide: n => Wide(n as u8);
    String: n => "k".repeat(n as usize % 5) + &n.to_string();
    Rc<str>: n => format!("rc{n}").into();
    Counted: n => Counted::new(n);
    (u8, Counted): n => (n as u8 ^ 5, Counted::new(n));
    Box<[Counted]>: n => (0..n % 4).map(Counted::new).collect();
    Option<NonZeroU64>: n => NonZeroU64::new(n % 7);
    Option<Counted>: n => (n % 3 != 0).then(|| Counted::new(n));
    Nested: n => match n % 6 { 0 => Nested::X(None), 1 => Nested::X(Some(Inner::A(n % 4 == 1))), 2 => Nested::X(Some(Inner::B)), 3 => Nested::Y((n % 2 == 1).then(|| Box::new(n as u32))), 4 => Nested::W(n.to_string()), _ => if n % 4 == 1 { Nested::X(Some(Inner::C('x'))) } else { Nested::Z } };
}
// an order-free digest of what Debug prints
fn digest(x: &impl Debug) -> u64 { format!("{x:?}").bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3)) }
fn digests<K: Debug, V: Debug>(m: &HashMap<K, V>) -> u64 { m.iter().fold(0, |s, kv| s.wrapping_add(digest(&kv))) }

#[inline(never)]
fn map<K: Make + Eq + Hash, V: Make>(name: &str) {
    let before = LIVE.get();
    {
        let mut m: HashMap<K, V> = HashMap::new();
        let mut replaced = 0;
        for i in 0..90 { if let Some(old) = m.insert(K::make(i), V::make(i + 1)) { replaced += (old == V::make(i + 1)) as u32 + 100; } }
        let filled = (m.len(), digests(&m));
        let found = (0..120).filter(|&i| m.get(&K::make(i)).is_some_and(|v| *v == V::make(i + 1))).count();
        let removed = (0..90).step_by(3).filter(|&i| m.remove(&K::make(i)).is_some()).count();
        for i in 0..30 { *m.entry(K::make(i)).or_insert_with(|| V::make(7)) = V::make(i * 2); }
        let mut c = m.clone();
        c.retain(|k, _| digest(k) % 2 == 0);
        let kept = (c.len(), digests(&c));
        let taken = c.drain().fold(0u64, |s, (k, v)| s.wrapping_add(digest(&k) ^ digest(&v)));
        m.shrink_to_fit();
        d!("map {} {} {:?} {} {} {:?} {:x} {} {:x}", name, replaced, filled, found, removed, kept, taken, m.len(), digests(&m));
    }
    assert_eq!(LIVE.get(), before);
}
macro_rules! maps { ($($k:ty, $v:ty;)*) => { $(map::<$k, $v>(concat!(stringify!($k), " -> ", stringify!($v)));)* } }

// ---- one body, many element types
#[inline(never)]
fn churn<T: Make>(name: &str) {
    let mut v: Vec<T> = (0..9).map(T::make).collect();
    v.swap(1, 7);
    v.rotate_left(2);
    let mid = v.remove(3);
    v.insert(0, mid);
    v.dedup_by(|a, b| a == b);
    let last = std::mem::replace(v.last_mut().unwrap(), T::make(20));
    let (a, b) = v.split_at(v.len() / 2);
    let joined: Vec<T> = b.iter().chain(a).cloned().collect();
    let opt: Option<T> = black_box(joined.into_iter().nth(1));
    let d = v.drain(1..).rev().map(|x| digest(&x)).fold(0u64, |s, x| s.rotate_left(3) ^ x);
    d!("vec {} {:?} {:?} {:x} {} {}", name, last, opt, d, size_of::<T>(), size_of::<Option<T>>());
}
macro_rules! vecs { ($($t:ty),*) => { $(churn::<$t>(stringify!($t));)* } }

// ---- same layout, other impls
macro_rules! twin { ($n:ident, $cmp:expr, $mul:expr) => {
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct $n(u64, Rc<Cell<u64>>);
    impl Drop for $n { fn drop(&mut self) { self.1.set(self.1.get() * $mul + self.0); } }
    impl PartialOrd for $n { fn partial_cmp(&self, o: &$n) -> Option<std::cmp::Ordering> { Some(self.cmp(o)) } }
    impl Ord for $n { fn cmp(&self, o: &$n) -> std::cmp::Ordering { let f: fn(u64, u64) -> std::cmp::Ordering = $cmp; f(self.0, o.0) } }
    impl Hash for $n { fn hash<H: Hasher>(&self, h: &mut H) { (self.0 % $mul).hash(h) } }
    impl From<(u64, Rc<Cell<u64>>)> for $n { fn from(p: (u64, Rc<Cell<u64>>)) -> $n { $n(p.0, p.1) } }
} }
twin!(Up, |a, b| a.cmp(&b), 3);
twin!(Down, |a, b| b.cmp(&a), 5);
twin!(Odd, |a, b| (a % 2, a).cmp(&(b % 2, b)), 7);
#[inline(never)]
fn sorted<T: Ord + Hash + Clone + From<(u64, Rc<Cell<u64>>)>>(key: fn(&T) -> u64) -> (Vec<u64>, Vec<u64>, usize, u64) {
    let c = Rc::new(Cell::new(1));
    let made: Vec<T> = [5, 2, 9, 4, 7, 2].into_iter().map(|n| T::from((n, c.clone()))).collect();
    let mut v = made.clone();
    v.sort();
    let tree: BTreeMap<T, u64> = made.iter().cloned().zip(0..).collect();
    let set: HashSet<T> = made.into_iter().collect();
    let r = (v.iter().map(key).collect(), tree.iter().map(|(k, i)| key(k) * 10 + i).collect(), set.len());
    // the set drops in its own random order: every other drop is counted
    std::mem::forget(set);
    drop((v, tree));
    (r.0, r.1, r.2, c.get())
}
#[inline(never)]
fn largest<T: PartialOrd + Copy>(v: &[T]) -> T { let mut m = v[0]; for &x in v { if x > m { m = x; } } m }
#[inline(never)]
fn wrap<T, const N: usize>(x: T) -> [Option<T>; N] { let mut a = [const { None }; N]; a[N / 2] = Some(x); a }

fn work() {
    DROPS.set(0);
    maps! {
        (), u64;
        Unit, Counted;
        bool, String;
        u8, ();
        u8, u8;
        u8, [u64; 8];
        i8, Counted;
        char, u8;
        NonZeroU32, char;
        u64, u8;
        u64, Counted;
        u64, Wide;
        u128, bool;
        [u64; 3], [u64; 3];
        [u64; 8], u8;
        [u64; 8], [u64; 8];
        [u8; 3], u16;
        Wide, u64;
        String, String;
        String, Nested;
        Rc<str>, Option<Counted>;
        Nested, u32;
        Nested, Nested;
        Option<NonZeroU64>, Box<[Counted]>;
        (u8, Counted), (u8, Counted);
    }
    vecs!((), bool, u8, i8, u16, u32, i32, f32, char, NonZeroU32, u64, f64, u128, [u8; 3], [u64; 3], [u64; 8], Wide, String, Rc<str>, Counted, (u8, Counted), Box<[Counted]>, Option<Counted>, Nested);
    d!("sorted up {:?}", sorted::<Up>(|x| x.0));
    d!("sorted down {:?}", sorted::<Down>(|x| x.0));
    d!("sorted odd {:?}", sorted::<Odd>(|x| x.0));
    let bits = black_box([1u32, 0x8000_0000, 0x3f80_0000, 0xbf80_0000]);
    d!("largest {} {} {}", largest(&bits), largest(&bits.map(|b| b as i32)), largest(&bits.map(f32::from_bits)));
    d!("largest {} {} {}", largest(&[200u8, 100]), largest(&[200u8 as i8, 100]), largest(&[false, true]));
    d!("wrap {:?} {:?} {:?}", wrap::<_, 3>('a'), wrap::<_, 2>(()), wrap::<_, 4>(Some(String::from("s"))));
    d!("live {}", LIVE.get());
}
