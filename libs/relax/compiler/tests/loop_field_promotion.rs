// Fields of a `&mut` parameter that a loop loads and stores each iteration (a cursor index, a bit
// buffer) are kept in registers for the loop and written back on every way out: the normal exit,
// each early exit, the panic that unwinds out of the loop, and before each call in the loop (the
// call may unwind). A relaxed atomic load in the loop (a live session's patch guard reads its
// flags so) leaves them in registers. Output matches rustc.
use std::hint::black_box;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU32, Ordering};

static STOP: AtomicU32 = AtomicU32::new(0);

struct Cursor<'a> {
    chars: &'a [u32],
    index: usize,
    seen: u64,
    wide: u8,
}

impl<'a> Cursor<'a> {
    fn peek(&self) -> u32 {
        self.chars.get(self.index).copied().unwrap_or(0)
    }
    fn skip_while(&mut self, limit: u32) -> usize {
        let start = self.index;
        while self.peek() != 0 && self.peek() < limit {
            self.seen = self.seen.wrapping_mul(31).wrapping_add(self.peek() as u64);
            self.index += 1;
        }
        self.index - start
    }
    // an early exit and a narrow field
    fn skip_until(&mut self, stop: u32) -> bool {
        loop {
            let c = self.peek();
            if c == 0 {
                return false;
            }
            self.wide = self.wide.wrapping_add(c as u8);
            if c == stop {
                return true;
            }
            self.index += 1;
        }
    }
    // a loop that panics in the middle: the index must be current when it unwinds
    fn count_to_nine(&mut self) {
        loop {
            let c = self.chars[self.index];
            assert!(c != 9, "nine at {}", self.index);
            self.index += 1;
        }
    }
    // a call in the loop that may unwind: the index is current when it does
    fn feed(&mut self, sink: fn(u32)) {
        loop {
            let c = self.peek();
            if c == 0 {
                return;
            }
            self.index += 1;
            sink(c);
        }
    }
    // a relaxed load of a flag each iteration, the index carried in a register past it
    fn until_stopped(&mut self, n: usize) {
        for _ in 0..n {
            if STOP.load(Ordering::Relaxed) != 0 {
                return;
            }
            self.index += 1;
        }
    }
    // an access through a pointer based on the parameter: no promotion, still right
    fn through_pointer(&mut self, n: usize) {
        let p: *mut usize = &mut self.index;
        for _ in 0..n {
            unsafe {
                *p += 2;
            }
            self.index += 1;
        }
    }
}

struct Pair {
    a: f32,
    n: u32,
}

fn accumulate(p: &mut Pair, xs: &[f32]) {
    for x in xs {
        p.a += *x * 0.5;
        p.n += 1;
    }
}

#[inline(never)]
fn sink_quiet(c: u32) {
    black_box(c);
}

#[inline(never)]
fn sink_nine(c: u32) {
    assert!(c != 9, "fed a nine");
}

fn run() {
    let text: Vec<u32> = (0..64).map(|i| if i == 63 { 0 } else { 1 + (i * 7) % 11 }).collect();
    let mut c = Cursor { chars: &text, index: 0, seen: 0, wide: 0 };
    let a = c.skip_while(9);
    println!("{} {} {}", a, c.index, c.seen);
    let b = c.skip_until(10);
    println!("{} {} {}", b, c.index, c.wide);
    let b = c.skip_until(77);
    println!("{} {} {}", b, c.index, c.wide);
    let mut c = Cursor { chars: &text, index: 0, seen: 0, wide: 0 };
    let r = catch_unwind(AssertUnwindSafe(|| c.count_to_nine()));
    println!("{} {}", r.is_err(), c.index);
    let mut c = Cursor { chars: &text, index: 3, seen: 0, wide: 0 };
    c.through_pointer(black_box(5));
    println!("{}", c.index);
    let mut p = Pair { a: 1.0, n: 0 };
    accumulate(&mut p, &[1.0, 2.0, 3.5, black_box(4.0)]);
    println!("{} {}", p.a, p.n);
    // enough calls to be compiled by the optimiser
    let mut total = 0u64;
    for round in 0..3000 {
        let mut c = Cursor { chars: &text, index: black_box(round % 5), seen: 0, wide: 0 };
        total += c.skip_while(black_box(10)) as u64;
        c.skip_until(black_box(4));
        total += c.index as u64 + c.wide as u64;
        let mut p = Pair { a: 0.0, n: 0 };
        accumulate(&mut p, &[1.0, 2.0]);
        total += p.n as u64;
    }
    for round in 0..3000 {
        let mut c = Cursor { chars: &text, index: black_box(round % 5), seen: 0, wide: 0 };
        c.feed(sink_quiet);
        c.until_stopped(black_box(7));
        total += c.index as u64;
    }
    println!("{}", total);
    // the same loops once more, now that they are optimised: the unwind and the flag
    let mut c = Cursor { chars: &text, index: 0, seen: 0, wide: 0 };
    let r = catch_unwind(AssertUnwindSafe(|| c.feed(sink_nine)));
    println!("{} {}", r.is_err(), c.index);
    c.until_stopped(black_box(4));
    STOP.store(1, Ordering::Relaxed);
    c.until_stopped(black_box(4));
    println!("{}", c.index);
}

// A local array's fields written before and inside a branch and read after it, while other
// stores go through a pointer parameter (passes::forward_diamond_slots): against the same steps
// with every read hidden behind black_box.
#[inline(never)]
fn bounce(p: &mut [(f32, f32); 16], v: &mut [(f32, f32); 16], dt: f32) -> f32 {
    let mut q = *v;
    let mut e = 0.0f32;
    for i in 0..16 {
        q[i].0 += dt;
        q[i].1 += dt * -9.81;
        p[i].0 += q[i].0 * dt;
        p[i].1 += q[i].1 * dt;
        if p[i].1 < 0.0 {
            p[i].1 = -p[i].1;
            q[i].1 = -q[i].1 * 0.9;
        }
        e += q[i].0 * q[i].0 + q[i].1 * q[i].1;
    }
    *v = q;
    e
}
#[inline(never)]
fn bounce_hidden(p: &mut [(f32, f32); 16], v: &mut [(f32, f32); 16], dt: f32) -> f32 {
    let mut e = 0.0f32;
    for i in 0..16 {
        v[i] = (black_box(v[i].0) + dt, black_box(v[i].1) + dt * -9.81);
        p[i].0 += black_box(v[i].0) * dt;
        p[i].1 += black_box(v[i].1) * dt;
        if black_box(p[i].1) < 0.0 {
            p[i].1 = -black_box(p[i].1);
            v[i].1 = -black_box(v[i].1) * 0.9;
        }
        let (x, y) = black_box(v[i]);
        e += x * x + y * y;
    }
    e
}
// both arms write, one only part of what was stored before the branch
#[inline(never)]
fn arms(c: bool, i: usize, x: u32, y: u32, out: &mut u64) -> u64 {
    let mut a = [[0u32; 2]; 4];
    a[i & 3] = [x, y];
    *out = x as u64;
    if c {
        a[i & 3][1] = x ^ y;
        *out += 1;
    } else {
        a[i & 3][0] = y.wrapping_add(1);
    }
    a[i & 3][0] as u64 | (a[i & 3][1] as u64) << 32
}

#[test]
fn branch_joins_read_what_both_paths_stored() {
    let start: [(f32, f32); 16] = std::array::from_fn(|i| (i as f32, 0.25 + (i % 3) as f32 * 0.5));
    let (mut p, mut v) = (start, [(1.0f32, 0.0f32); 16]);
    let (mut p2, mut v2) = (p, v);
    for step in 0..4000 {
        let a = bounce(black_box(&mut p), &mut v, 0.01);
        let b = bounce_hidden(&mut p2, &mut v2, 0.01);
        assert_eq!(a.to_bits(), b.to_bits(), "step {step}");
    }
    assert_eq!(format!("{p:?}{v:?}"), format!("{p2:?}{v2:?}"));
    let mut out = 0;
    for n in 0..20_000u32 {
        let (c, x, y) = (n & 1 != 0, n.wrapping_mul(0x9e37_79b9), n.rotate_left(7));
        let want = if c { [x, x ^ y] } else { [y.wrapping_add(1), y] };
        assert_eq!(arms(c, black_box(n as usize), x, y, &mut out), want[0] as u64 | (want[1] as u64) << 32, "{n}");
        assert_eq!(out, x as u64 + c as u64);
    }
}

#[test]
fn loop_fields_stay_correct() {
    run();
}

fn main() {
    run();
}

#[inline(never)]
fn update_voices(stop: usize, seed: usize) -> [[u64; 2]; 4] {
    let mut voices = [[3u64, 7u64]; 4];
    for v in 0..4 {
        for i in 0..7 {
            let [a, b] = voices[v];
            voices[v][0] = a.rotate_left(9) ^ b;
            if i == stop { break; }
            voices[v][1] = b.wrapping_add(a ^ seed as u64);
        }
    }
    voices
}

#[inline(never)]
fn indexed_aliases(mode: usize, index: usize) -> u64 {
    let mut a = [0u64; 4];
    let v = index & 3;
    for i in 0..5 {
        a[v] = a[v].rotate_left(11) ^ 0x1234;
        match mode {
            0 => a[(v + i) & 3] ^= 0x55,
            1 => black_box(&mut a)[v] ^= 0x55,
            _ => {
                // The aligned 32-bit write covers half of the 64-bit field.
                let half = (&mut a[v] as *mut u64).cast::<u32>();
                unsafe { *half ^= 0x55; }
            }
        }
    }
    a[v]
}

#[test]
fn indexed_fields_on_break() {
    let mut hash = 0u64;
    for stop in 0..9 {
        let expected = {
            let (mut a, mut b) = (3u64, 7u64);
            for i in 0..7 {
                let old = a;
                a = a.rotate_left(9) ^ b;
                if i == stop { break; }
                b = b.wrapping_add(old ^ 11);
            }
            [a, b]
        };
        let got = update_voices(black_box(stop), 11);
        assert_eq!(got, [expected; 4]);
        hash = hash.rotate_left(5) ^ got[3][0] ^ got[3][1];
    }
    for mode in 0..3 {
        let mut expected = 0u64;
        for i in 0..5 {
            expected = expected.rotate_left(11) ^ 0x1234;
            if mode != 0 || i % 4 == 0 { expected ^= if mode == 2 && cfg!(target_endian = "big") { 0x55 << 32 } else { 0x55 }; }
        }
        let got = indexed_aliases(black_box(mode), black_box(2));
        assert_eq!(got, expected);
        hash = hash.rotate_left(7) ^ got;
    }
    println!("voices {hash:016x}");
}
