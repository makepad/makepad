// diff_fast corpus program: atomics of every width with every ordering: what each operation returns and leaves;
// compare_exchange (strong, weak, fetch_update) hits and misses; and what the memory model forbids, counted over
// many tries on two to four threads, so every count printed is zero or a total:
// - torn values at each width, and a neighbour in the same word overwritten;
// - message passing (Release / Acquire, fences, a pointer to plain data, through a read-modify-write);
// - store buffering and independent reads under SeqCst, load buffering; reads of one place going backwards;
// - a spin lock and lost updates.
// An arm64 machine reorders all of these unless the code says otherwise.
// rustc --test -O and `makepad test` (all tiers) must print identical D lines.
#![allow(deprecated)]
macro_rules! d { ($($a:tt)*) => { println!("D {}", format!($($a)*)) } }
fn rounds(f: fn()) {
    let ms: u64 = std::env::var("DIFF_SLEEP_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    for r in 0..4 { f(); if r < 3 && ms > 0 { std::thread::sleep(std::time::Duration::from_millis(ms)); } }
}
#[test]
fn run() { rounds(work); }

use std::cell::UnsafeCell;
use std::hint::{black_box, spin_loop};
use std::ptr::null_mut;
use std::sync::atomic::{Ordering::*, *};
use std::sync::Barrier;
use std::thread;

// ---- one thread: values
macro_rules! ints { ($($a:ident $t:ident;)*) => { $({
    #[inline(never)]
    fn all(x: &$a, k: $t) -> Vec<$t> {
        let mut r = vec![x.load(Relaxed), x.load(Acquire), x.load(SeqCst)];
        x.store(k, Relaxed); r.push(x.load(Relaxed));
        x.store(k ^ 3, Release); r.push(x.load(Acquire));
        x.store($t::MAX - 1, SeqCst); r.push(x.load(SeqCst));
        r.extend([x.swap(k, Relaxed), x.swap(9, Acquire), x.swap(k, Release), x.swap(7, AcqRel), x.swap($t::MAX, SeqCst)]);
        r.extend([x.fetch_add(k, Relaxed), x.fetch_add(1, Acquire), x.fetch_add($t::MAX, Release), x.fetch_add(2, AcqRel), x.fetch_add(3, SeqCst)]);
        r.extend([x.fetch_sub(k, Relaxed), x.fetch_sub(5, Acquire), x.fetch_sub($t::MIN, Release), x.fetch_sub(200u8 as $t, AcqRel), x.fetch_sub(1, SeqCst)]);
        r.extend([x.fetch_and(!4, Relaxed), x.fetch_and(!16, SeqCst), x.fetch_or(0x15, Acquire), x.fetch_or(k, AcqRel), x.fetch_xor(k, Release), x.fetch_xor(0x7f, SeqCst), x.fetch_nand(0x3c, AcqRel), x.fetch_nand(k, Relaxed)]);
        r.extend([x.fetch_max(k, Relaxed), x.fetch_max($t::MAX - 5, SeqCst), x.fetch_min(k, Acquire), x.fetch_min($t::MIN + 1, AcqRel)]);
        r.push(x.load(SeqCst));
        r
    }
    #[inline(never)]
    fn exchange(x: &$a, k: $t) -> Vec<Result<$t, $t>> {
        x.store(k, SeqCst);
        let mut r = vec![x.compare_exchange(k, 1, Relaxed, Relaxed), x.compare_exchange(k ^ 1, 2, Acquire, Relaxed), x.compare_exchange(1, 3, Acquire, Acquire), x.compare_exchange(3, 4, Release, Relaxed), x.compare_exchange(3, 5, AcqRel, Acquire), x.compare_exchange(4, k, SeqCst, SeqCst), x.compare_exchange(4, 6, SeqCst, Relaxed)];
        r.push(x.fetch_update(AcqRel, Acquire, |v| v.checked_sub(v / 2)));
        r.push(x.fetch_update(SeqCst, Relaxed, |v| (v == 99).then_some(0)));
        for _ in 0..3 { let mut old = x.load(Relaxed); while let Err(e) = x.compare_exchange_weak(old, old.wrapping_mul(3), AcqRel, Relaxed) { old = e; } }
        r.push(Ok(x.load(Acquire)));
        r
    }
    let (x, k) = ($a::new($t::MAX), black_box($t::MAX / 3));
    d!("{} {:?}", stringify!($a), all(&x, k));
    d!("{} {:?} {}", stringify!($a), exchange(&x, k), x.into_inner());
})* } }
fn values() {
    ints! { AtomicU8 u8; AtomicI8 i8; AtomicU16 u16; AtomicI16 i16; AtomicU32 u32; AtomicI32 i32; AtomicU64 u64; AtomicI64 i64; AtomicUsize usize; AtomicIsize isize; }
    let b = AtomicBool::new(black_box(true));
    d!("bool {:?} {:?} {}", [b.fetch_and(true, SeqCst), b.fetch_nand(true, AcqRel), b.fetch_or(true, Relaxed), b.fetch_xor(true, Release), b.swap(true, Acquire), b.fetch_not(SeqCst)],
        [b.compare_exchange(false, true, AcqRel, Acquire), b.compare_exchange(false, true, SeqCst, SeqCst)], b.load(Relaxed));
    let mut cells = [1u32, 2, 3];
    let base = cells.as_mut_ptr();
    let p = AtomicPtr::new(base);
    let at = |q: *mut u32| if q.is_null() { -1 } else { unsafe { q.offset_from(base) } };
    d!("ptr {:?} {:?} {}", [p.swap(unsafe { base.add(2) }, AcqRel), p.load(Acquire), p.swap(null_mut(), SeqCst), p.load(Relaxed)].map(at),
        [p.compare_exchange(null_mut(), base, SeqCst, Relaxed), p.compare_exchange(null_mut(), base, AcqRel, Acquire)].map(|r| r.map(at).map_err(at)), unsafe { *p.load(SeqCst) });
}

// ---- threads: every test starts its threads together and runs a fixed number of tries
const N: usize = 3000;
fn together(fs: &[&(dyn Fn() + Sync)]) { let b = Barrier::new(fs.len()); thread::scope(|s| for f in fs { let b = &b; s.spawn(move || { b.wait(); f() }); }); }
/// One cell a cache line, so two cells are two lines.
#[repr(align(128))]
struct Line<T>(T);
fn lines<T>(f: impl Fn() -> T) -> Vec<Line<T>> { (0..N).map(|_| Line(f())).collect() }
/// Keeps threads at the same try, so their accesses meet: each waits for the others, but for a bounded time (one of
/// them may not be running), and with relaxed accesses, which order nothing.
struct Pace([Line<AtomicUsize>; 4]);
impl Pace {
    fn new(threads: usize) -> Pace { Pace(std::array::from_fn(|k| Line(AtomicUsize::new(if k < threads { 0 } else { usize::MAX })))) }
    fn at(&self, me: usize, i: usize) { self.0[me].0.store(i + 1, Relaxed); for _ in 0..300 { if self.0.iter().all(|p| p.0.load(Relaxed) > i) { break; } spin_loop(); } }
}

macro_rules! torn { ($($a:ident $t:ident;)*) => { $({
    let (x, bad) = (Line($a::new(0)), AtomicUsize::new(0));
    let all = [0, $t::MAX, $t::MAX / 3, $t::MAX / 255];
    let write = |k: usize| { for i in 0..N * 2 { let v = all[(i + k) % 4]; if i % 5 == 0 { x.0.swap(v, AcqRel); } else { x.0.store(v, Relaxed); } } };
    let read = || { for _ in 0..N * 2 { if !all.contains(&x.0.load(Relaxed)) { bad.fetch_add(1, Relaxed); } } };
    together(&[&|| write(0), &|| write(1), &read, &read]);
    d!("torn {} {}", stringify!($a), bad.into_inner());
})* } }
fn neighbours() {
    // bytes, halves and words of one 16-byte line, each written by one thread
    #[repr(C, align(16))]
    #[derive(Default)]
    struct Mixed { a: AtomicU8, b: AtomicU8, c: AtomicU16, d: AtomicU32, e: [AtomicU16; 2], f: [AtomicU8; 4] }
    let m = Mixed::default();
    let bad = AtomicUsize::new(0);
    macro_rules! own { ($x:expr, $t:ident) => { &|| for i in 0..N { let v = i as $t; $x.store(v, Relaxed); if $x.load(Relaxed) != v { bad.fetch_add(1, Relaxed); } if $x.fetch_add(1, Relaxed) != v { bad.fetch_add(1, Relaxed); } } } }
    together(&[own!(m.a, u8), own!(m.b, u8), own!(m.c, u16), own!(m.d, u32)]);
    together(&[own!(m.e[1], u16), own!(m.f[0], u8), own!(m.f[3], u8), own!(m.e[0], u16)]);
    d!("neighbours {} {:?}", bad.into_inner(), (m.a.into_inner(), m.b.into_inner(), m.c.into_inner(), m.d.into_inner(), m.e.map(|x| x.into_inner()), m.f.map(|x| x.into_inner())));
}

struct Plain<T>(UnsafeCell<T>);
unsafe impl<T: Send> Sync for Plain<T> {}
impl<T> Plain<T> { fn get(&self) -> *mut T { self.0.get() } }
/// Thread 1 writes plain data then sets the flag; thread 2 reads the data only where it sees the flag.
#[inline(never)]
fn passing(name: &str, set: impl Fn(&AtomicU32) + Sync, seen: impl Fn(&AtomicU32) -> bool + Sync) {
    let (data, flag, bad) = (lines(|| Plain(UnsafeCell::new([0u64; 3]))), lines(|| AtomicU32::new(0)), AtomicUsize::new(0));
    let writer = || for i in 0..N { unsafe { *data[i].0.get() = [i as u64 + 1, !(i as u64), 7]; } set(&flag[i].0); };
    let reader = || for i in 0..N { for _ in 0..20 { if seen(&flag[i].0) { if unsafe { *data[i].0.get() } != [i as u64 + 1, !(i as u64), 7] { bad.fetch_add(1, Relaxed); } break; } spin_loop(); } };
    together(&[&writer, &reader, &reader]);
    d!("message passing, {} {}", name, bad.into_inner());
}
fn published() {
    // the pointer itself is the flag: what it points to was written plainly before
    let (slot, bad, sum) = (lines(|| AtomicPtr::<(u64, String)>::new(null_mut())), AtomicUsize::new(0), AtomicU64::new(0));
    let pace = Pace::new(2);
    let writer = || for i in 0..N { pace.at(0, i); slot[i].0.store(Box::into_raw(Box::new((i as u64, i.to_string()))), Release); };
    let reader = || for i in 0..N { pace.at(1, i); let p = slot[i].0.load(Acquire); if !p.is_null() { let v = unsafe { &*p }; if v.0 != i as u64 || v.1.parse() != Ok(v.0) { bad.fetch_add(1, Relaxed); } } };
    together(&[&writer, &reader, &reader]);
    let taker = || for s in &slot { let p = s.0.swap(null_mut(), AcqRel); if !p.is_null() { sum.fetch_add(unsafe { Box::from_raw(p) }.0, Relaxed); } };
    together(&[&taker, &taker, &taker]);
    d!("published {} taken once {}", bad.into_inner(), sum.into_inner());
}
/// Two threads each write their own place, then read the other's: under SeqCst one of them sees a write.
#[inline(never)]
fn buffering(name: &str, write: impl Fn(&AtomicU32) + Sync, read: impl Fn(&AtomicU32) -> u32 + Sync) {
    let (x, y) = (lines(|| AtomicU32::new(0)), lines(|| AtomicU32::new(0)));
    let (a, b) = (lines(|| AtomicU32::new(9)), lines(|| AtomicU32::new(9)));
    let pace = Pace::new(2);
    together(&[
        &|| for i in 0..N { pace.at(0, i); write(&x[i].0); a[i].0.store(read(&y[i].0), Relaxed); },
        &|| for i in 0..N { pace.at(1, i); write(&y[i].0); b[i].0.store(read(&x[i].0), Relaxed); },
    ]);
    d!("store buffering, {} {}", name, (0..N).filter(|&i| a[i].0.load(Relaxed) == 0 && b[i].0.load(Relaxed) == 0).count());
}
fn shapes() {
    let (x, y, r) = (lines(|| AtomicU32::new(0)), lines(|| AtomicU32::new(0)), lines(|| [const { AtomicU32::new(0) }; 4]));
    let pace = Pace::new(4);
    // independent reads of independent writes: two readers never see the writes in opposite orders
    together(&[
        &|| for i in 0..N { pace.at(0, i); x[i].0.store(1, SeqCst); },
        &|| for i in 0..N { pace.at(1, i); y[i].0.store(1, SeqCst); },
        &|| for i in 0..N { pace.at(2, i); r[i].0[0].store(x[i].0.load(SeqCst), Relaxed); r[i].0[1].store(y[i].0.load(SeqCst), Relaxed); },
        &|| for i in 0..N { pace.at(3, i); r[i].0[2].store(y[i].0.load(SeqCst), Relaxed); r[i].0[3].store(x[i].0.load(SeqCst), Relaxed); },
    ]);
    d!("independent reads {}", r.iter().filter(|r| r.0.each_ref().map(|a| a.load(Relaxed)) == [1, 0, 1, 0]).count());
    // load buffering: neither read sees the write that follows the other read
    let (x, y, r) = (lines(|| AtomicU32::new(0)), lines(|| AtomicU32::new(0)), lines(|| [const { AtomicU32::new(0) }; 2]));
    let pace = Pace::new(2);
    together(&[
        &|| for i in 0..N { pace.at(0, i); r[i].0[0].store(x[i].0.load(Acquire), Relaxed); y[i].0.store(1, Release); },
        &|| for i in 0..N { pace.at(1, i); r[i].0[1].store(y[i].0.load(Acquire), Relaxed); x[i].0.store(1, Release); },
    ]);
    d!("load buffering {}", r.iter().filter(|r| r.0.each_ref().map(|a| a.load(Relaxed)) == [1, 1]).count());
    // one place: a later read never sees an older value
    let (x, bad) = (AtomicU64::new(0), AtomicUsize::new(0));
    let reader = || { let mut last = 0; for _ in 0..N * 4 { let a = x.load(Relaxed); let b = x.load(Relaxed); if a < last || b < a { bad.fetch_add(1, Relaxed); } last = b; } };
    together(&[&|| for i in 1..N as u64 * 4 { x.store(i, Relaxed); }, &reader, &reader]);
    d!("backwards {}", bad.into_inner());
}
fn totals() {
    let (lock, count) = (AtomicBool::new(false), Plain(UnsafeCell::new((0u64, 0.0f64))));
    let locked = || for i in 0..N / 3 {
        while lock.compare_exchange_weak(false, true, Acquire, Relaxed).is_err() { while lock.load(Relaxed) { thread::yield_now(); } }
        let c = unsafe { &mut *count.get() };
        c.0 += i as u64;
        c.1 += 0.5;
        lock.store(false, Release);
    };
    together(&[&locked, &locked, &locked]);
    let (add, sub, max, cas, bits, small) = (AtomicU64::new(0), AtomicI32::new(0), AtomicU16::new(0), AtomicUsize::new(1), AtomicU32::new(0), AtomicU8::new(0));
    let ops = |k: usize| for i in 0..N {
        add.fetch_add(i as u64, Relaxed);
        sub.fetch_sub(1, AcqRel);
        max.fetch_max((i * k) as u16, Relaxed);
        cas.fetch_update(SeqCst, Relaxed, |v| Some(v * 3 % 1_000_003)).unwrap();
        bits.fetch_xor(1 << (i * k % 32), Release);
        small.fetch_add(k as u8, SeqCst);
    };
    together(&[&|| ops(1), &|| ops(2), &|| ops(3)]);
    d!("totals {:?} {} {} {} {} {:x} {}", unsafe { *count.get() }, add.into_inner(), sub.into_inner(), max.into_inner(), cas.into_inner(), bits.into_inner(), small.into_inner());
}

fn work() {
    values();
    torn! { AtomicU16 u16; AtomicU32 u32; AtomicU64 u64; AtomicUsize usize; }
    neighbours();
    passing("release / acquire", |f| f.store(1, Release), |f| f.load(Acquire) == 1);
    passing("fences", |f| { fence(Release); f.store(1, Relaxed) }, |f| { let s = f.load(Relaxed) == 1; fence(Acquire); s });
    passing("read-modify-write", |f| { f.fetch_or(1, Release); }, |f| f.compare_exchange(1, 1, Acquire, Relaxed).is_ok());
    passing("seqcst", |f| { f.swap(1, SeqCst); }, |f| f.load(SeqCst) == 1);
    published();
    buffering("seqcst", |x| x.store(1, SeqCst), |y| y.load(SeqCst));
    buffering("fences", |x| { x.store(1, Relaxed); fence(SeqCst) }, |y| y.load(Relaxed));
    buffering("swap", |x| { x.swap(1, SeqCst); }, |y| y.load(SeqCst));
    shapes();
    totals();
}
