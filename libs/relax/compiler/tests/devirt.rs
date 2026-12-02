// Hot indirect calls: O3 puts the targets a call was seen to reach in front of it as direct
// calls (jit.rs devirt_rewrite) and inlines them. What the program computes must not change:
// for the targets it saw, for ones that arrive only afterwards, for more targets than a call
// remembers, and for a panic on either side of the guard. Every result is compared with one
// computed without an indirect call.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};

static DROPS: AtomicUsize = AtomicUsize::new(0);

struct Counted;

impl Drop for Counted {
    fn drop(&mut self) {
        DROPS.fetch_add(1, Ordering::Relaxed);
    }
}

trait Shape {
    fn area(&self) -> f64;
    fn grow(&mut self, k: f64);
}
// each kind: its area from (a, b), and what growing by k adds to them
macro_rules! shapes {
    ($($name:ident $area:expr, $da:expr, $db:expr;)*) => {
        $(
            struct $name(f64, f64);
            impl Shape for $name {
                fn area(&self) -> f64 {
                    let area: fn(f64, f64) -> f64 = $area;
                    if self.0 < 0.0 {
                        panic!("negative");
                    }
                    area(self.0, self.1)
                }
                fn grow(&mut self, k: f64) {
                    self.0 += k * $da;
                    self.1 += k * $db;
                }
            }
        )*
        const KINDS: usize = [$(stringify!($name)),*].len();
        fn make(kind: usize, a: f64, b: f64) -> Box<dyn Shape> {
            let all: [fn(f64, f64) -> Box<dyn Shape>; KINDS] = [$(|a, b| Box::new($name(a, b))),*];
            all[kind](a, b)
        }
        /// (area, growth of a, growth of b) of `kind`, without an indirect call
        fn model(kind: usize, a: f64, b: f64) -> (f64, f64, f64) {
            let mut k = 0;
            $(
                if kind == k {
                    return ($name(a, b).area(), $da, $db);
                }
                k += 1;
            )*
            unreachable!("kind {kind} of {k}")
        }
    };
}
shapes! {
    S0 |a, _| 3.0 * a * a, 1.0, 0.0;
    S1 |a, b| a * b, 1.0, 0.5;
    S2 |a, b| 0.5 * a * b, 0.0, 1.0;
    S3 |a, b| a + b, 2.0, 0.0;
    S4 |a, b| a - b * 0.25, 0.5, 0.5;
    S5 |a, _| a * 7.0, 1.0, 1.0;
    S6 |_, b| b * b, 0.0, 2.0;
    S7 |a, b| a * a + b, 0.25, 0.0;
    S8 |a, b| b * 5.0 - a, 0.0, 0.25;
    S9 |a, b| (a + b) * (a + b), 0.125, 0.125;
    S10 |a, _| a / 3.0, 3.0, 0.0;
    S11 |_, b| b / 7.0, 0.0, 3.0;
}

#[inline(never)]
fn total(v: &mut [Box<dyn Shape>], rounds: u32) -> f64 {
    let mut t = 0.0;
    for r in 0..rounds {
        for s in v.iter_mut() {
            let _one = Counted;
            t += s.area();
            s.grow(0.001 * (r & 3) as f64);
        }
    }
    t
}

fn total_model(shapes: &mut [(usize, f64, f64)], rounds: u32) -> f64 {
    let mut t = 0.0;
    for r in 0..rounds {
        for s in shapes.iter_mut() {
            let (area, da, db) = model(s.0, s.1, s.2);
            t += area;
            let k = 0.001 * (r & 3) as f64;
            s.1 += k * da;
            s.2 += k * db;
        }
    }
    t
}

/// 24 shapes cycling through the kinds `from..from + kinds`: both ways, compared bit for bit.
fn check(from: usize, kinds: usize, rounds: u32) {
    let spec: Vec<(usize, f64, f64)> = (0..24).map(|i| (from + i % kinds, 1.0 + i as f64 * 0.01, 2.0 + i as f64 * 0.02)).collect();
    let mut v: Vec<_> = spec.iter().map(|&(k, a, b)| make(k, a, b)).collect();
    let mut m = spec.clone();
    let before = DROPS.load(Ordering::Relaxed);
    let got = total(&mut v, rounds);
    assert_eq!(DROPS.load(Ordering::Relaxed) - before, 24 * rounds as usize);
    assert_eq!(got.to_bits(), total_model(&mut m, rounds).to_bits(), "kinds {from}+{kinds}");
}

/// Shape `at` of `kind` panics: everything before it ran once, and the loop's value was dropped.
fn check_panic(kind: usize, at: usize) {
    let mut v: Vec<_> = (0..24).map(|i| make(i % 3, 1.0, 2.0)).collect();
    v[at] = make(kind, -1.0, 2.0);
    let before = DROPS.load(Ordering::Relaxed);
    assert!(catch_unwind(AssertUnwindSafe(|| total(&mut v, 2))).is_err(), "kind {kind} at {at}");
    assert_eq!(DROPS.load(Ordering::Relaxed) - before, at + 1, "kind {kind} at {at}: dropped once each");
}

fn double(x: f64) -> f64 { x * 1.0000001 + 1.0 }
fn halve(x: f64) -> f64 { x * 0.5 + 2.0 }
fn wrap(x: f64) -> f64 { x % 1000.0 + 0.125 }
fn late(x: f64) -> f64 { x * 0.25 - 1.0 }

#[inline(never)]
fn apply(table: &[fn(f64) -> f64], n: usize) -> f64 {
    let mut x = 1.0;
    for i in 0..n {
        x = table[i % table.len()](x);
    }
    x
}

fn apply_model(late_too: bool, n: usize) -> f64 {
    let mut x = 1.0;
    for i in 0..n {
        x = match i % if late_too { 4 } else { 3 } {
            0 => double(x),
            1 => halve(x),
            2 => wrap(x),
            _ => late(x),
        };
    }
    x
}

#[test]
fn hot_indirect_calls_compute_what_they_did() {
    std::panic::set_hook(Box::new(|_| {}));
    let three: [fn(f64) -> f64; 3] = [double, halve, wrap];
    let four: [fn(f64) -> f64; 4] = [double, halve, wrap, late];
    // three kinds, long and often enough to reach O3 and run it
    let start = std::time::Instant::now();
    let mut n = 0u32;
    while n < 3000 || start.elapsed().as_millis() < 1500 {
        check(0, 3, 4);
        assert_eq!(apply(&three, 300).to_bits(), apply_model(false, 300).to_bits());
        if n % 64 == 0 {
            check_panic((n / 64) as usize % 3, (n / 64) as usize % 24);
        }
        n += 1;
    }
    // then what the hot code never saw: a fourth kind, a fourth fn, all twelve, one kind alone
    for round in 0..50 {
        check(0, 4, 3);
        check(3, 1, 3);
        check(0, KINDS, 3);
        assert_eq!(apply(&four, 300).to_bits(), apply_model(true, 300).to_bits());
        check_panic(round % 3, round % 24);
        check_panic(3 + round % 9, (round * 5) % 24);
    }
    let _ = std::panic::take_hook();
}
