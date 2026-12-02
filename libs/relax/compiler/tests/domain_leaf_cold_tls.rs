// Leaf functions over domain statics have no frame: the domain base sits in a register and a
// thread without a thread-local block yet takes the call out of line. Each leaf here is the first
// code to reach a static on a new thread -- one std starts and one the OS starts behind std's back
// -- with its arguments live across that call; then the hot loop of bench_rt's statics_calls, and
// a panic unwinding through a caller of such a leaf. Output matches rustc.
use std::hint::black_box;
use std::sync::atomic::{AtomicU64, Ordering};

static CALLS: AtomicU64 = AtomicU64::new(0);
static SEEN: AtomicU64 = AtomicU64::new(0);
static mut COUNTER: u64 = 0;
static mut TABLE: [u32; 256] = [0; 256];
static mut LAST: [u64; 2] = [0; 2];

#[inline(never)]
fn two(a: u64, b: u64) -> u64 {
    unsafe {
        COUNTER = COUNTER.wrapping_add(a);
        LAST[1] = b;
        COUNTER.wrapping_mul(31) ^ b
    }
}

#[inline(never)]
fn six(a: u64, b: u64, c: u64, d: u64, e: u64, f: u64) -> u64 {
    let calls = CALLS.fetch_add(1, Ordering::SeqCst);
    let sum = a ^ b.wrapping_mul(3) ^ c.wrapping_mul(5) ^ d.wrapping_mul(7) ^ e.wrapping_mul(11) ^ f.wrapping_mul(13);
    SEEN.store(sum, Ordering::SeqCst);
    unsafe {
        LAST[0] = sum.wrapping_add(calls);
        sum.wrapping_add(LAST[0]).wrapping_add(COUNTER)
    }
}

#[inline(never)]
fn st_tick(x: u32) -> u32 {
    unsafe {
        COUNTER = COUNTER.wrapping_add(x as u64);
        let k = (x & 255) as usize;
        TABLE[k] ^= x;
        TABLE[k]
    }
}

/// `first` on a thread std starts: the leaf is the first thing it runs.
fn on_std_thread(first: fn(u64) -> u64, seed: u64) -> u64 {
    std::thread::spawn(move || first(black_box(seed))).join().unwrap()
}

#[cfg(unix)]
mod native {
    extern "C" {
        fn pthread_create(thread: *mut usize, attr: *const u8, start: extern "C" fn(*mut u8) -> *mut u8, arg: *mut u8) -> i32;
        fn pthread_join(thread: usize, value: *mut *mut u8) -> i32;
    }

    struct Job {
        first: fn(u64) -> u64,
        seed: u64,
        out: u64,
    }

    extern "C" fn start(arg: *mut u8) -> *mut u8 {
        let job = unsafe { &mut *(arg as *mut Job) };
        job.out = (job.first)(job.seed);
        std::ptr::null_mut()
    }

    /// `first` on a thread std knows nothing of: nothing has run on it.
    pub fn on_thread(first: fn(u64) -> u64, seed: u64) -> u64 {
        let mut job = Job { first, seed, out: 0 };
        let mut thread = 0;
        unsafe {
            assert_eq!(pthread_create(&mut thread, std::ptr::null(), start, &mut job as *mut Job as *mut u8), 0);
            assert_eq!(pthread_join(thread, std::ptr::null_mut()), 0);
        }
        job.out
    }
}

#[cfg(not(unix))]
mod native {
    pub fn on_thread(first: fn(u64) -> u64, seed: u64) -> u64 {
        super::on_std_thread(first, seed)
    }
}

fn first_two(s: u64) -> u64 {
    two(s, s.wrapping_mul(0x9e37_79b9))
}

fn first_six(s: u64) -> u64 {
    six(s, s + 1, s << 7, s << 13, !s, s.rotate_left(29))
}

fn first_tick(s: u64) -> u64 {
    st_tick(s as u32) as u64
}

struct OnDrop<'a>(&'a mut u32);
impl Drop for OnDrop<'_> {
    fn drop(&mut self) {
        *self.0 = st_tick(*self.0);
    }
}

#[inline(never)]
fn tick_then_panic(n: u32, dropped: &mut u32) {
    let _guard = OnDrop(dropped);
    let v = st_tick(black_box(n));
    if v >= n {
        panic!("unwinding past a leaf's caller");
    }
}

fn run() {
    let mut out = 0u64;
    for seed in 1..40u64 {
        for first in [first_two as fn(u64) -> u64, first_six, first_tick] {
            out = out.rotate_left(5) ^ on_std_thread(first, seed);
            out = out.rotate_left(5) ^ native::on_thread(first, seed * 1001);
        }
    }
    println!("cold {out:x} calls {} seen {:x}", CALLS.load(Ordering::SeqCst), SEEN.load(Ordering::SeqCst));

    unsafe {
        COUNTER = 0;
        for i in 0..256 {
            TABLE[i] = 0;
        }
    }
    let mut acc = 0u64;
    for i in 0..400_000u32 {
        acc = acc.wrapping_add(st_tick(black_box(i)) as u64);
        acc = acc.wrapping_add(two(black_box(i as u64), acc));
    }
    let (counter, last) = unsafe { (COUNTER, LAST[1]) };
    println!("hot {:x} counter {counter} last {last:x}", acc ^ counter);

    let mut dropped = 5u32;
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| tick_then_panic(0, &mut dropped)));
    println!("unwound {} dropped {dropped} counter {}", caught.is_err(), unsafe { COUNTER });
}

#[test]
fn domain_leaves_on_new_threads_and_under_unwinding() {
    run();
}

fn main() {
    run();
}
