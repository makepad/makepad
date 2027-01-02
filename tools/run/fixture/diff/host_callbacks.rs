// diff_fast corpus program: calls that leave compiled code and come back into it:
// - the C library calling back (qsort, bsearch), the callback re-entering qsort, allocating, and catching its own
//   panic; what the caller holds in registers across it stays;
// - threads that start in a callback with no frame of ours below it: std::thread, scoped threads and a bare
//   pthread_create, their first act being allocation, formatting, a thread-local with a destructor or a panic;
// - closures called from inside std: sorts whose comparator panics, sorts or prints, BTreeMap and HashMap with an
//   Ord / Hash that runs a closure, OnceLock and thread-local initialisers, Display inside Display, a panic hook
//   that formats, catches and re-enters.
// rustc --test -O and `makepad test` (all tiers) must print identical D lines.
macro_rules! d { ($($a:tt)*) => { println!("D {}", format!($($a)*)) } }
fn rounds(f: fn()) {
    let ms: u64 = std::env::var("DIFF_SLEEP_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    for r in 0..4 { f(); if r < 3 && ms > 0 { std::thread::sleep(std::time::Duration::from_millis(ms)); } }
}
#[test]
fn run() { rounds(work); }

use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::ffi::{c_int, c_void};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{mpsc, Mutex, OnceLock};

type Compare = extern "C" fn(*const c_void, *const c_void) -> c_int;
extern "C" {
    fn qsort(base: *mut c_void, n: usize, size: usize, cmp: Compare);
    fn bsearch(key: *const c_void, base: *const c_void, n: usize, size: usize, cmp: Compare) -> *mut c_void;
    // pthread_t is a pointer or an unsigned long: one word either way
    fn pthread_create(thread: *mut usize, attr: *const c_void, start: extern "C" fn(*mut c_void) -> *mut c_void, arg: *mut c_void) -> c_int;
    fn pthread_join(thread: usize, value: *mut *mut c_void) -> c_int;
}
fn sort<T>(v: &mut [T], cmp: Compare) { unsafe { qsort(v.as_mut_ptr().cast(), v.len(), size_of::<T>(), cmp) } }

// ---- the C library
thread_local! { static CAUGHT: Cell<u32> = const { Cell::new(0) }; static SMALL: RefCell<Vec<Vec<u32>>> = const { RefCell::new(Vec::new()) }; }
extern "C" fn by_value(a: *const c_void, b: *const c_void) -> c_int { let (a, b) = unsafe { (&*(a as *const u32), &*(b as *const u32)) }; a.cmp(b) as c_int }
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
struct Row { key: f64, id: u16, pad: [u8; 21] }
extern "C" fn by_key(a: *const c_void, b: *const c_void) -> c_int {
    let (a, b) = unsafe { (&*(a as *const Row), &*(b as *const Row)) };
    // allocate, sort in the callback, and catch a panic: all inside qsort's frames
    let mut small = vec![b.id as u32 % 7, a.id as u32 % 5, 3, 1];
    sort(&mut small, by_value);
    assert!(small.is_sorted());
    let r = catch_unwind(AssertUnwindSafe(|| { let _s = small.clone(); if a.id % 2 == 1 { panic!("odd {}", a.id) } a.id }));
    if r.is_err() { CAUGHT.set(1); }
    SMALL.with(|s| { let mut s = s.borrow_mut(); if s.len() < 4 { s.push(small); } });
    b.key.total_cmp(&a.key).then(a.id.cmp(&b.id)) as c_int
}
#[inline(never)]
fn held(rows: &mut [Row], x: f64, y: f32, n: u64) -> (f64, f32, u64, usize) {
    let (p, q, r) = (x * 1.5, y + 0.25, n.rotate_left(9));
    let len = rows.iter().filter(|r| r.key > p).count();
    sort(rows, by_key);
    (p + x, q * y, r ^ n, len + rows.len())
}
fn library() {
    let mut v: Vec<u32> = (0..200u32).map(|x| x.wrapping_mul(0x9e37_79b9) >> 20).collect();
    sort(&mut v, by_value);
    let at = |k: u32| { let p = unsafe { bsearch((&raw const k).cast(), v.as_ptr().cast(), v.len(), 4, by_value) }; (!p.is_null()).then(|| unsafe { *(p as *const u32) }) };
    d!("qsort {} {:?} {:?}", v.is_sorted(), at(v[77]) == Some(v[77]), at(5000));
    let mut rows: Vec<Row> = (0..40u16).map(|i| Row { key: ((i * 37) % 11) as f64 / 4.0, id: i, pad: [i as u8; 21] }).collect();
    let h = held(&mut rows, 0.5, 1.5, 77);
    d!("rows {:?} {:?} caught {} {}", h, rows.iter().map(|r| r.id).collect::<Vec<_>>(), CAUGHT.replace(0), rows.iter().all(|r| r.pad == [r.id as u8; 21]));
    SMALL.with(|s| s.borrow_mut().clear());
}

// ---- fresh threads
static ENDED: Mutex<Vec<String>> = Mutex::new(Vec::new());
struct AtExit(RefCell<String>);
impl Drop for AtExit { fn drop(&mut self) { ENDED.lock().unwrap().push(format!("exit {}", self.0.borrow())); } }
thread_local! { static EXIT: AtExit = AtExit(RefCell::new("fresh".to_string())); static LAZY: Vec<u32> = (0..5).map(|x| x * x).collect(); }
struct Job<'a> { kind: u32, out: &'a Mutex<Vec<(u32, String)>> }
extern "C" fn start(p: *mut c_void) -> *mut c_void {
    let job = unsafe { Box::from_raw(p as *mut Job) };
    let s = match job.kind {
        0 => vec![1u8; 3000].iter().map(|&x| x as u32).sum::<u32>().to_string(),
        1 => format!("{:?} {:8.3} {:#x}", Some("x"), 2.5, 255),
        2 => EXIT.with(|e| { e.0.borrow_mut().push_str(" thread"); e.0.borrow().len().to_string() }) + &LAZY.with(|l| format!("{l:?}")),
        3 => catch_unwind(|| { let v: Vec<u32> = Vec::new(); v[job.kind as usize] }).map_err(|e| *e.downcast::<String>().unwrap()).unwrap_err(),
        _ => { let mut v: Vec<u32> = (0..50).rev().collect(); sort(&mut v, by_value); v.sort_by(|a, b| b.cmp(a)); format!("{} {}", v[0], v[49]) }
    };
    job.out.lock().unwrap().push((job.kind, s));
    Box::into_raw(Box::new(job.kind * 11)).cast()
}
fn threads() {
    let out = Mutex::new(Vec::new());
    let ids: Vec<usize> = (0..5).map(|kind| {
        let mut id = 0;
        let arg = Box::into_raw(Box::new(Job { kind, out: &out }));
        assert_eq!(unsafe { pthread_create(&mut id, std::ptr::null(), start, arg.cast()) }, 0);
        id
    }).collect();
    let mut sum = 0;
    for id in ids { let mut p = std::ptr::null_mut(); assert_eq!(unsafe { pthread_join(id, &mut p) }, 0); sum += *unsafe { Box::from_raw(p as *mut u32) }; }
    let mut out = out.into_inner().unwrap();
    out.sort();
    d!("pthread {} {:?} {:?}", sum, out, std::mem::take(&mut *ENDED.lock().unwrap()));
    let (tx, rx) = mpsc::channel::<Box<dyn FnOnce(u32) -> u32 + Send>>();
    let t = std::thread::spawn(move || rx.iter().enumerate().fold(1, |a, (i, f)| f(a) + i as u32));
    for k in 2..6 { tx.send(Box::new(move |a| a * k)).unwrap(); }
    drop(tx);
    d!("spawn {:?}", t.join().unwrap());
    let mut parts = [0u64; 6];
    std::thread::scope(|s| for (i, p) in parts.iter_mut().enumerate() { s.spawn(move || { *p = (0..=i as u64 * 100).sum(); if i == 5 { *p += std::thread::spawn(|| 7).join().unwrap(); } }); });
    d!("scope {:?}", parts);
    let r = std::thread::Builder::new().name("named".into()).spawn(|| -> u8 { panic!("{}", std::thread::current().name().unwrap()) }).unwrap().join();
    d!("panicked {:?}", r.map_err(|e| *e.downcast::<String>().unwrap()));
}

// ---- closures inside std
struct Key<'a>(u32, &'a dyn Fn(u32, u32) -> Ordering);
impl PartialEq for Key<'_> { fn eq(&self, o: &Self) -> bool { self.cmp(o) == Ordering::Equal } }
impl Eq for Key<'_> {}
impl PartialOrd for Key<'_> { fn partial_cmp(&self, o: &Self) -> Option<Ordering> { Some(self.cmp(o)) } }
impl Ord for Key<'_> { fn cmp(&self, o: &Self) -> Ordering { (self.1)(self.0, o.0) } }
impl Hash for Key<'_> { fn hash<H: Hasher>(&self, h: &mut H) { ((self.1)(self.0, 10) as i8).hash(h) } }
struct Tree(u32, Vec<Tree>);
impl fmt::Display for Tree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:>1$}", self.0, f.width().unwrap_or(0))?;
        for t in &self.1 { write!(f, "({})", format_args!("{:.3}|{:4}", t.to_string(), t))?; }
        Ok(())
    }
}
fn inside_std() {
    let mut v: Vec<String> = (0..60u32).map(|x| (x * 7919 % 101).to_string()).collect();
    let r = catch_unwind(AssertUnwindSafe(|| v.sort_by(|a, b| { if a == "50" || b == "50" { panic!("fifty") } a.cmp(b) })));
    let mut left = v.clone();
    left.sort_unstable();
    left.dedup();
    d!("sort panicked {} kept {} {}", r.is_err(), v.len(), left.len());
    v.sort_by(|a, b| { let mut p = [a.len(), b.len(), 2]; p.sort_by(|x, y| y.cmp(x)); assert!(p[0] >= p[2]); a.len().cmp(&b.len()).then_with(|| b.cmp(a)) });
    d!("sort in sort {}", v.join(","));
    v.sort_by_cached_key(|s| s.bytes().rev().collect::<Vec<u8>>());
    d!("cached {}", v[..12].join(","));
    let calls = Cell::new(0);
    let cmp = |a: u32, b: u32| { calls.set(1); let r = [a % 10, b % 10]; r[0].cmp(&r[1]) };
    let mut m = BTreeMap::new();
    let mut h: HashMap<Key, u32> = HashMap::new();
    for i in 0..40 { *m.entry(Key(i * 3, &cmp)).or_insert(0) += i; *h.entry(Key(i * 3, &cmp)).or_default() += i; }
    let mut hs: Vec<_> = h.values().copied().collect();
    hs.sort();
    d!("ord {:?} hash {:?} {}", m.values().collect::<Vec<_>>(), hs, calls.get());
    static CELL: OnceLock<String> = OnceLock::new();
    let first = catch_unwind(|| CELL.get_or_init(|| { let s = "abc".repeat(3); if CELL.get().is_none() { panic!("init {}", s) } s }).len());
    d!("once {:?} {}", first.map_err(|e| *e.downcast::<String>().unwrap()).unwrap_or_else(|e| e.len()), CELL.get_or_init(|| { let v: Vec<String> = (0..3).map(|i| i.to_string()).collect(); v.concat() }));
    d!("display {:6}", Tree(1, vec![Tree(22, vec![Tree(4, vec![])]), Tree(33333, vec![])]));
    let mut state = 1u32;
    let it = std::iter::from_fn(|| { state = state * 3 % 1001; (state != 1).then_some(state) });
    d!("from_fn {:?}", it.map(|x| { let mut a = [x, 5, 9]; a.sort_unstable_by_key(|&k| std::cmp::Reverse(k)); a[0] }).take(12).collect::<Vec<_>>());
}
fn hooks() {
    static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|i| {
        let mut v = vec![3, 1, 2];
        v.sort_by(|a: &u32, b| b.cmp(a));
        let s = i.payload().downcast_ref::<&str>().map(|s| s.to_string()).or(i.payload().downcast_ref::<String>().cloned());
        SEEN.lock().unwrap().push(format!("{:?} {:?} {}", s, v, std::thread::Builder::new().spawn(|| 6 * 7).unwrap().join().unwrap()));
    }));
    let n = std::hint::black_box(4);
    let r = catch_unwind(|| if n > 3 { panic!("hooked {}", n) });
    let t = std::thread::spawn(|| { let x: Result<u8, String> = Err("no".into()); x.unwrap() }).join();
    std::panic::set_hook(hook);
    d!("hook {} {} {:?}", r.is_err(), t.is_err(), std::mem::take(&mut *SEEN.lock().unwrap()));
}

fn work() {
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    library();
    threads();
    inside_std();
    hooks();
    std::panic::set_hook(hook);
}
