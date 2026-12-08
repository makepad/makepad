// Run-ahead O3 (`--ahead`, RELAX_AHEAD_O3=1; jit.rs ahead_o3_item) builds at O3 what the program
// can reach but has not called. Run with it on and off: every result must be the same. The code
// here runs in phases with quiet between them, so the later phases' fns can be built before their
// first call: loops, closures, trait objects, fn pointers, a panic that unwinds, drops.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};

static DROPS: AtomicUsize = AtomicUsize::new(0);

struct Counted(u64);

impl Drop for Counted {
    fn drop(&mut self) {
        DROPS.fetch_add(1, Ordering::Relaxed);
    }
}

trait Step {
    fn step(&self, x: u64) -> u64;
}
struct Add(u64);
struct Mix(u64);
impl Step for Add {
    fn step(&self, x: u64) -> u64 { x.wrapping_add(self.0) }
}
impl Step for Mix {
    fn step(&self, x: u64) -> u64 { x.rotate_left(11) ^ self.0 }
}

#[inline(never)]
fn chain(steps: &[Box<dyn Step>], n: u64) -> u64 {
    let mut x = 1;
    for i in 0..n {
        x = steps[(i % steps.len() as u64) as usize].step(x);
    }
    x
}

#[inline(never)]
fn primes(n: u64) -> u64 {
    (2..n).filter(|&k| (2..k).take_while(|d| d * d <= k).all(|d| k % d != 0)).count() as u64
}

#[inline(never)]
fn words(n: u64) -> u64 {
    let text: String = (0..n).map(|i| if i % 7 == 6 { ' ' } else { (b'a' + (i % 26) as u8) as char }).collect();
    text.split_whitespace().fold(0, |h, w| h * 31 % 1_000_000_007 + w.len() as u64)
}

#[inline(never)]
fn stops(n: u64, at: u64) -> u64 {
    let mut kept = Vec::new();
    for i in 0..n {
        kept.push(Counted(i));
        if i == at {
            panic!("stop");
        }
    }
    kept.iter().map(|c| c.0).sum()
}

/// Reached only by the late phase.
#[inline(never)]
fn late(n: u64) -> u64 {
    let steps: Vec<Box<dyn Step>> = vec![Box::new(Add(3)), Box::new(Mix(5))];
    let fs: [fn(u64) -> u64; 2] = [primes, words];
    chain(&steps, n).wrapping_add(fs[(n % 2) as usize](n)).wrapping_add(stops(n % 50, u64::MAX))
}

fn late_model(n: u64) -> u64 {
    let mut x = 1u64;
    for i in 0..n {
        x = if i % 2 == 0 { x.wrapping_add(3) } else { x.rotate_left(11) ^ 5 };
    }
    let f = if n % 2 == 0 { primes(n) } else { words(n) };
    let m = n % 50;
    x.wrapping_add(f).wrapping_add(if m == 0 { 0 } else { m * (m - 1) / 2 })
}

#[inline(never)]
fn phase(k: u64) -> u64 {
    if k < 3 { k + 1 } else { late(200 + k) }
}

#[test]
fn run_ahead_code_computes_what_the_first_calls_did() {
    std::panic::set_hook(Box::new(|_| {}));
    for k in 0..3 {
        assert_eq!(phase(k), k + 1);
    }
    // quiet: spare cores may build what `phase` reaches
    std::thread::sleep(std::time::Duration::from_millis(1200));
    for k in 3..40 {
        assert_eq!(phase(k), late_model(200 + k), "phase {k}");
    }
    for at in [0, 3, 40] {
        let before = DROPS.load(Ordering::Relaxed);
        assert!(catch_unwind(AssertUnwindSafe(|| stops(50, at))).is_err());
        assert_eq!(DROPS.load(Ordering::Relaxed) - before, at as usize + 1, "dropped what it pushed");
    }
    let _ = std::panic::take_hook();
}

// The same with several threads making the first calls at once: each thread's results and its own
// count of drops must be what one thread's are. These fns are reached by no other test.

struct CountedIn<'a>(u64, &'a AtomicUsize);

impl Drop for CountedIn<'_> {
    fn drop(&mut self) {
        self.1.fetch_add(1, Ordering::Relaxed);
    }
}

#[inline(never)]
fn mixed(seed: u64, n: u64) -> u64 {
    (0..n).fold(seed, |x, i| (x ^ i).rotate_left(9).wrapping_mul(0x9e37_79b9))
}

#[inline(never)]
fn boxed(seed: u64, n: u64) -> u64 {
    let steps: Vec<Box<dyn Step>> = vec![Box::new(Mix(seed)), Box::new(Add(n))];
    let mut x = n;
    for i in 0..n {
        x = steps[(i % 2) as usize].step(x);
    }
    x
}

#[inline(never)]
fn stops_in(n: u64, at: u64, drops: &AtomicUsize) -> u64 {
    let mut kept = Vec::new();
    for i in 0..n {
        kept.push(CountedIn(i, drops));
        if i == at {
            panic!("stop");
        }
    }
    kept.iter().map(|c| c.0).sum()
}

/// Reached only after the quiet.
#[inline(never)]
fn late_shared(seed: u64, n: u64, drops: &AtomicUsize) -> u64 {
    mixed(seed, n).wrapping_add(boxed(seed, n)).wrapping_add(stops_in(n % 20, u64::MAX, drops))
}

fn late_shared_model(seed: u64, n: u64) -> u64 {
    let mut m = seed;
    let mut b = n;
    for i in 0..n {
        m = (m ^ i).rotate_left(9).wrapping_mul(0x9e37_79b9);
        b = if i % 2 == 0 { b.rotate_left(11) ^ seed } else { b.wrapping_add(n) };
    }
    let s = n % 20;
    m.wrapping_add(b).wrapping_add(if s == 0 { 0 } else { s * (s - 1) / 2 })
}

#[inline(never)]
fn phase_shared(k: u64, seed: u64, drops: &AtomicUsize) -> u64 {
    if k < 3 { k + 1 } else { late_shared(seed, 100 + k, drops) }
}

#[test]
fn run_ahead_code_is_right_when_threads_make_the_first_calls_together() {
    std::panic::set_hook(Box::new(|_| {}));
    let early = AtomicUsize::new(0);
    for k in 0..3 {
        assert_eq!(phase_shared(k, 0, &early), k + 1);
    }
    // quiet: spare cores may build what `phase_shared` reaches
    std::thread::sleep(std::time::Duration::from_millis(1200));
    const THREADS: u64 = 4;
    const STOPS: [u64; 3] = [0, 2, 7];
    let start = std::sync::Barrier::new(THREADS as usize);
    let done: Vec<(Vec<u64>, usize, usize)> = std::thread::scope(|s| {
        let threads: Vec<_> = (0..THREADS)
            .map(|seed| {
                let start = &start;
                s.spawn(move || {
                    let drops = AtomicUsize::new(0);
                    start.wait();
                    let out: Vec<u64> = (3..20).map(|k| phase_shared(k, seed, &drops)).collect();
                    let unwound = STOPS.iter().filter(|&&at| catch_unwind(AssertUnwindSafe(|| stops_in(10, at, &drops))).is_err()).count();
                    (out, unwound, drops.load(Ordering::Relaxed))
                })
            })
            .collect();
        threads.into_iter().map(|t| t.join().unwrap()).collect()
    });
    let dropped = (3..20).map(|k| (100 + k) % 20).sum::<u64>() + STOPS.iter().map(|at| at + 1).sum::<u64>();
    for (seed, (out, unwound, drops)) in done.into_iter().enumerate() {
        let want: Vec<u64> = (3..20).map(|k| late_shared_model(seed as u64, 100 + k)).collect();
        assert_eq!(out, want, "thread {seed}");
        assert_eq!(unwound, STOPS.len(), "thread {seed}: every stop unwound");
        assert_eq!(drops as u64, dropped, "thread {seed} dropped what it pushed");
    }
    assert_eq!(early.load(Ordering::Relaxed), 0);
    let _ = std::panic::take_hook();
}
