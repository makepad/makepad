// diff_fast known-failing program: the location of code written in a macro's arguments. rustc gives
// what the caller wrote its own line and column, and only what the macro wrote the place of the
// call; the JIT gives all of it the place of the outermost call (ParsedFile::location maps one
// position, and an expression counts as the caller's only when all of its tokens are).
// The lines `call`, `index` and `divide` are the macro's own: a fix must keep them.
macro_rules! d { ($($a:tt)*) => { println!("D {}", format!($($a)*)) } }
fn rounds(f: fn()) {
    let ms: u64 = std::env::var("DIFF_SLEEP_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    for r in 0..4 { f(); if r < 3 && ms > 0 { std::thread::sleep(std::time::Duration::from_millis(ms)); } }
}
#[test]
fn run() { rounds(work); }

use std::cell::Cell;
use std::hint::black_box;
use std::panic::{catch_unwind, AssertUnwindSafe, Location};

macro_rules! pass { ($e:expr) => { $e }; }
macro_rules! twice { ($e:expr) => { pass!((at(), $e, at())) }; }
macro_rules! call { ($f:ident) => { $f() }; }
macro_rules! index { ($b:expr, $i:expr) => { $b[$i] }; }
macro_rules! divide { ($a:expr, $b:expr) => { $a / $b }; }

#[track_caller]
fn at() -> (u32, u32) { let l = Location::caller(); (l.line(), l.column()) }

thread_local! { static AT: Cell<(u32, u32)> = const { Cell::new((0, 0)) }; }
fn panics(name: &str, f: impl FnOnce()) {
    let r = catch_unwind(AssertUnwindSafe(f));
    let at = AT.take();
    d!("{} {} {:?}", name, r.is_err(), at);
}

fn work() {
    let one = pass!(at());
    let three = twice!(at());
    let call = call!(at);
    let lines = pass!([
        line!(), at().0,
        twice!(line!()).1,
    ]);
    d!("pass {:?} twice {:?} call {:?} lines {:?}", one, three, call, lines);
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|i| { let l = i.location().unwrap(); AT.set((l.line(), l.column())); }));
    let (v, none, big) = (black_box(vec![0u8]), black_box(None::<u8>), black_box(255u8));
    panics("panic", || pass!(panic!("argument")));
    panics("unwrap", || { black_box(pass!(none.unwrap())); });
    panics("indexed", || { black_box(pass!(v[usize::from(big)])); });
    panics("index", || { black_box(index!(v, usize::from(big))); });
    panics("divide", || { black_box(divide!(big, v[0])); });
    panics("assert_eq", || assert_eq!(none.unwrap(), 1));
    panics("format", || { black_box(format!("{}", none.unwrap())); });
    std::panic::set_hook(hook);
}
