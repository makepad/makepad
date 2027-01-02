// diff_fast corpus program: a future dropped at each of its suspension points, in turn: polled 0, 1, 2 .. times
// and then dropped, with every guard's drop logged in order (arguments, locals, temporaries, loop variables, the
// futures it awaits, the pending join of several), and what is borrowed across an await: locals, fields, slices
// and iterators of the frame itself, a pinned child, trait-object and recursive futures, async closures, async
// trait methods, a panic in a poll. The stack is overwritten between polls.
// rustc --test -O and `makepad test` (all tiers) must print identical D lines.
macro_rules! d { ($($a:tt)*) => { println!("D {}", format!($($a)*)) } }
fn rounds(f: fn()) {
    let ms: u64 = std::env::var("DIFF_SLEEP_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    for r in 0..4 { f(); if r < 3 && ms > 0 { std::thread::sleep(std::time::Duration::from_millis(ms)); } }
}
#[test]
fn run() { rounds(work); }

use std::cell::{Cell, RefCell};
use std::future::{poll_fn, Future};
use std::hint::black_box;
use std::pin::{pin, Pin};
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

thread_local! { static LOG: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) }; }
fn log(s: impl Into<String>) { LOG.with(|l| l.borrow_mut().push(s.into())); }
fn take() -> String { LOG.with(|l| std::mem::take(&mut *l.borrow_mut())).join(" ") }
// a guard with a body wide enough to show a slot that was reused while suspended
#[derive(Debug)]
struct G(&'static str, [u64; 4]);
fn g(n: &'static str) -> G { G(n, [n.len() as u64, 2, 3, n.as_bytes()[0] as u64]) }
impl Drop for G { fn drop(&mut self) { log(if self.1 == [self.0.len() as u64, 2, 3, self.0.as_bytes()[0] as u64] { self.0.to_string() } else { format!("{}:damaged", self.0) }); } }
struct Yield(bool, &'static str);
fn pause(n: &'static str) -> Yield { Yield(false, n) }
impl Future for Yield { type Output = usize; fn poll(mut self: Pin<&mut Self>, _: &mut Context) -> Poll<usize> { if self.0 { Poll::Ready(self.1.len()) } else { self.0 = true; Poll::Pending } } }
impl Drop for Yield { fn drop(&mut self) { log(format!("~{}{}", self.1, self.0 as u8)); } }
#[inline(never)]
fn scribble(n: u64) -> u64 { let mut a = [n; 200]; black_box(&mut a); a.iter().sum() }

/// Polls up to `n` times, then drops: Ok(its output) or Err(the polls it stayed pending).
fn drive<F: Future>(f: F, n: usize) -> Result<F::Output, usize> {
    let mut f = Box::pin(f);
    let mut cx = Context::from_waker(Waker::noop());
    for _ in 0..n {
        black_box(scribble(0xaaaa_aaaa_aaaa_aaaa));
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) { log("ready"); return Ok(v); }
    }
    log("|");
    Err(n)
}
macro_rules! every { ($name:expr, $max:expr, $f:expr) => { for n in 0..=$max { let r = drive($f, n); d!("{} {}: {:?} [{}]", $name, n, r, take()); } } }

async fn args(a: G, _: G, (b, _c): (G, G)) -> usize { let x = g("x"); pause("p").await; drop(a); let _y = g("y"); pause("q").await; let _ = (x, b); 1 }
async fn scopes(n: usize) -> usize {
    let mut t = 0;
    for i in 0..n {
        let _i = g(["i0", "i1", "i2"][i]);
        if i == 1 { let _in = g("in"); t += pause("one").await; continue; }
        t += { let _t = g("block"); pause("two").await } + g("tmp").1[1] as usize;
    }
    let _late;
    match pause("scrut").await { 5 => { _late = g("late"); pause("arm").await; } _ => return 0 }
    t
}
async fn early(kind: u8) -> Result<u8, G> {
    let _a = g("a");
    async fn get(k: u8) -> Result<u8, G> { let _in = g("get"); pause("w").await; if k > 1 { Err(g("err")) } else { Ok(k) } }
    let k = get(kind).await?;
    let _b = g("b");
    if k == 1 { return Ok(10); }
    let k = get(k + 2).await?;
    Ok(k)
}
async fn child(n: &'static str, polls: usize) -> usize { let _c = g(n); for _ in 0..polls { pause("c").await; } polls }
// polls both in turn; the ready one's output is kept while the other goes on
async fn join<A: Future, B: Future>(a: A, b: B) -> (A::Output, B::Output) {
    let (mut a, mut b) = (Box::pin(a), pin!(b));
    let (mut ra, mut rb) = (None, None);
    poll_fn(|cx| {
        if ra.is_none() { if let Poll::Ready(v) = a.as_mut().poll(cx) { ra = Some(v); } }
        if rb.is_none() { if let Poll::Ready(v) = b.as_mut().poll(cx) { rb = Some(v); } }
        if ra.is_some() && rb.is_some() { Poll::Ready((ra.take().unwrap(), rb.take().unwrap())) } else { Poll::Pending }
    }).await
}

// ---- borrows of the frame across an await
struct State { buf: [u32; 12], name: String, pos: usize }
async fn write_all(out: &mut [u32], from: &[u32]) -> usize { for (o, f) in out.iter_mut().zip(from) { *o = o.wrapping_mul(3) + *f; pause("s").await; } out.len() }
async fn borrows(seed: u32) -> (u64, String, usize) {
    let mut s = State { buf: std::array::from_fn(|i| seed + i as u32), name: "n".into(), pos: 0 };
    let copy = s.buf;
    let (lo, hi) = s.buf.split_at_mut(5);
    let name = &mut s.name;
    let n = write_all(&mut lo[1..4], &copy[2..]).await;
    name.push_str("ame");
    let m = write_all(hi, &[lo[1], lo[2]]).await;
    s.pos += n + m;
    let words = vec!["aa".to_string(), "b".into(), "cccc".into()];
    let mut it = words.iter().enumerate().rev();
    while let Some((i, w)) = it.next() { let at = &mut s.pos; pause("it").await; *at = *at * 2 + i + w.len(); s.name += w; }
    let mut x = 5u64;
    let r = &mut x;
    let rr = &r;
    pause("rr").await;
    let y = **rr;
    *r += y;
    (s.buf.iter().fold(x, |h, &b| h.wrapping_mul(31) + b as u64), s.name, s.pos)
}

fn depth(n: u32) -> Pin<Box<dyn Future<Output = u32>>> { Box::pin(async move { let _g = g("deep"); if n == 0 { return 1; } pause("d").await; depth(n - 1).await + n }) }
trait Source { async fn next(&mut self) -> Option<u32>; async fn sum(&mut self) -> u32 { let mut t = 0; while let Some(x) = self.next().await { t = t * 7 + x; } t } }
struct Count(u32, G);
impl Source for Count { async fn next(&mut self) -> Option<u32> { let _n = g("next"); if self.0 == 0 { return None; } self.0 -= 1; pause("n").await; Some(self.0) } }
async fn twice<F: AsyncFnMut(u32) -> u32>(mut f: F) -> u32 { let a = f(3).await; f(a).await }
async fn panics(at: u32) -> u32 { let _p = g("p"); for i in 0..3 { let _q = g("q"); pause("z").await; if i == at { std::panic::resume_unwind(Box::new(i)); } } at }

fn work() {
    take();
    every!("args", 3, args(g("a"), g("ignored"), (g("b"), g("c"))));
    every!("scopes", 6, scopes(3));
    for k in 0..3 { every!("early", 3, early(k)); }
    every!("join", 4, join(child("left", 1), join(child("mid", 3), child("right", 0))));
    every!("depth", 3, depth(2));
    every!("source", 3, async { let mut c = Count(2, g("count")); let s = c.sum().await; (s, c.1.1[1]) });
    every!("closure", 3, async { let total = Cell::new(0); let own = g("own"); let r = twice(async |n| { let _c = g("call"); pause("k").await; total.set(total.get() + n); n * 2 + own.1[1] as u32 }).await; (r, total.get()) });
    for n in [0, 3, 9, 40] { d!("borrows {} {:?} drops {}", n, drive(borrows(n as u32), n), take().split(' ').count()); }
    // moved before its first poll, from a stack slot to a heap one
    let f = borrows(77);
    let moved = [Some(f)].map(|f| f.unwrap());
    let [f] = moved;
    d!("moved {:?} {}", drive(f, 99), take().len());
    let list: Vec<Pin<Box<dyn Future<Output = usize>>>> = vec![Box::pin(child("d1", 1)), Box::pin(async { 3 }), Box::pin(poll_fn(|_| Poll::Ready(4)))];
    d!("dyn {:?} [{}]", list.into_iter().map(|f| drive(f, 2)).collect::<Vec<_>>(), take());
    for at in [0, 2, 5] {
        let r = std::panic::catch_unwind(|| drive(panics(at), 9));
        d!("panic {} {:?} [{}]", at, r.map_err(|e| *e.downcast::<u32>().unwrap()), take());
    }
    let shared = Rc::new(Cell::new(1));
    let s = shared.clone();
    let mut f = Box::pin(async move { let _s = s.clone(); pause("rc").await; s.set(s.get() + 1); pause("rc").await; });
    let mut cx = Context::from_waker(Waker::noop());
    let counts: Vec<_> = (0..3).map(|_| { let r = f.as_mut().poll(&mut cx).is_ready(); (r, Rc::strong_count(&shared), shared.get()) }).collect();
    d!("rc {:?}", counts);
    drop(f);
    d!("rc {} [{}]", Rc::strong_count(&shared), take());
}
