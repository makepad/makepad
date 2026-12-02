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
