// A hot push loop over a local Vec: O3 holds its pointer, length and capacity in registers
// across the cold growth call (jit.rs flat nocapture answers; codegen promote_borrowed_loop_slot).
// What the program sees must not change: contents through every growth, and exactly the live
// elements dropped when the loop unwinds -- from a panic of its own, or from inside the growth.

use std::sync::atomic::{AtomicUsize, Ordering};

static DROPS: AtomicUsize = AtomicUsize::new(0);

struct Counted(u64);

impl Drop for Counted {
    fn drop(&mut self) {
        DROPS.fetch_add(1, Ordering::Relaxed);
    }
}

#[inline(never)]
fn pushes(n: u64) -> u64 {
    let mut v = Vec::new();
    for i in 0..n {
        v.push(std::hint::black_box(i * 3 + 1));
    }
    v.iter().fold(v.len() as u64, |h, x| h.wrapping_mul(31).wrapping_add(*x))
}

#[inline(never)]
fn collects(n: u32) -> u64 {
    let a: Vec<u32> = (0..n).collect();
    let b: Vec<u32> = a.iter().filter(|x| **x % 3 != 0).map(|x| x * 2).collect();
    b.iter().fold(b.len() as u64, |h, x| h.wrapping_mul(31).wrapping_add(*x as u64))
}

// panics after pushing element `stop` (a panic of the loop's own)
#[inline(never)]
fn stops(n: u64, stop: u64) -> u64 {
    let mut v = Vec::new();
    for i in 0..n {
        v.push(Counted(i));
        if std::hint::black_box(i) == stop {
            panic!("stop");
        }
    }
    v.iter().map(|c| c.0).sum()
}

// after pushing element `over`, asks for more than a Vec can hold: the panic comes out of the
// growth call, which has the header's address
#[inline(never)]
fn overflows(n: u64, over: u64) -> u64 {
    let mut v = Vec::new();
    for i in 0..n {
        v.push(Counted(i));
        if std::hint::black_box(i) == over {
            v.reserve(usize::MAX - 1);
        }
    }
    v.iter().map(|c| c.0).sum()
}

fn expected_pushes(n: u64) -> u64 {
    let mut h = n;
    let mut i = 0;
    while i < n {
        h = h.wrapping_mul(31).wrapping_add(i * 3 + 1);
        i += 1;
    }
    h
}

fn expected_collects(n: u32) -> u64 {
    let mut len = 0u64;
    let mut i = 0;
    while i < n {
        len += (i % 3 != 0) as u64;
        i += 1;
    }
    let mut h = len;
    let mut i = 0;
    while i < n {
        if i % 3 != 0 {
            h = h.wrapping_mul(31).wrapping_add(i as u64 * 2);
        }
        i += 1;
    }
    h
}

#[test]
fn vec_growth_keeps_contents_and_drops_when_hot() {
    std::panic::set_hook(Box::new(|_| {}));
    // long enough, often enough, for the loops to reach O3 and run it
    let start = std::time::Instant::now();
    let mut rounds = 0u64;
    while rounds < 4000 || start.elapsed().as_millis() < 1500 {
        let n = 1 + rounds % 977;
        assert_eq!(pushes(n), expected_pushes(n), "pushes({n})");
        assert_eq!(collects(n as u32), expected_collects(n as u32), "collects({n})");
        // lengths on both sides of every doubling: the panic with the header just grown or not
        let at = rounds % 70;
        for (name, f) in [("stops", stops as fn(u64, u64) -> u64), ("overflows", overflows)] {
            assert_eq!(f(100, u64::MAX), 4950, "{name} to the end");
            let before = DROPS.load(Ordering::Relaxed);
            assert!(std::panic::catch_unwind(|| f(100, at)).is_err(), "{name} at {at} panics");
            assert_eq!(DROPS.load(Ordering::Relaxed) - before, at as usize + 1, "{name} at {at} drops exactly what it pushed");
        }
        rounds += 1;
    }
    let _ = std::panic::take_hook();
}
