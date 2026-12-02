// Aggregates copied between frame slots, vectors and calls' out pointers: moves of every tail
// length, fields read and written through slot offsets on both sides of calls that fill the same
// slots, through Option swaps and across a caught panic that unwinds past live ones. Output
// matches rustc.
use std::hint::black_box;
use std::panic::{catch_unwind, AssertUnwindSafe};

macro_rules! shape {
    ($name:ident, $make:ident, $n:expr) => {
        #[derive(Clone, Copy)]
        struct $name {
            head: u64,
            bytes: [u8; $n],
            tail: u32,
        }
        #[inline(never)]
        fn $make(seed: u64) -> Option<$name> {
            if seed % 11 == 7 {
                return None;
            }
            let mut bytes = [(seed & 255) as u8; $n];
            for (k, b) in bytes.iter_mut().enumerate().step_by(7) {
                *b ^= k as u8;
            }
            Some($name { head: seed.wrapping_mul(0x9e37_79b9_7f4a_7c15), bytes, tail: (seed >> 3) as u32 })
        }
    };
}
shape!(S1, make1, 1);
shape!(S9, make9, 9);
shape!(S23, make23, 23);
shape!(S47, make47, 47);
shape!(S130, make130, 130);
shape!(S300, make300, 300);
shape!(S700, make700, 700);

macro_rules! drive {
    ($drive:ident, $name:ident, $make:ident) => {
        #[inline(never)]
        fn $drive(rounds: u64, fail: u64) -> u64 {
            let mut kept: Vec<$name> = Vec::new();
            let mut slot: Option<$name> = None;
            let mut h = 0u64;
            for r in 0..rounds {
                let Some(mut v) = $make(r) else { continue };
                let a = v;
                v.tail ^= 1;
                if let Some(mut p) = slot.replace(v) {
                    p.head ^= a.head.rotate_left(7);
                    kept.push(p);
                }
                let b = black_box(a);
                let r2 = catch_unwind(AssertUnwindSafe(|| {
                    let c = b;
                    if r == fail {
                        panic!("at {}", c.tail);
                    }
                    c.head ^ c.bytes[c.bytes.len() - 1] as u64
                }));
                h = h.rotate_left(5) ^ r2.unwrap_or(a.head) ^ b.tail as u64 ^ v.bytes[v.bytes.len() / 2] as u64;
                if kept.len() > 8 {
                    for k in kept.drain(..) {
                        h = h.rotate_left(3) ^ k.head ^ k.tail as u64 ^ k.bytes.iter().fold(0u64, |s, &x| s.wrapping_mul(31) + x as u64);
                    }
                }
            }
            h
        }
    };
}
drive!(drive1, S1, make1);
drive!(drive9, S9, make9);
drive!(drive23, S23, make23);
drive!(drive47, S47, make47);
drive!(drive130, S130, make130);
drive!(drive300, S300, make300);
drive!(drive700, S700, make700);

fn run() {
    let sizes: [(u32, fn(u64, u64) -> u64); 7] = [(1, drive1), (9, drive9), (23, drive23), (47, drive47), (130, drive130), (300, drive300), (700, drive700)];
    for (n, f) in sizes {
        let mut h = 0u64;
        for k in 0..40u64 {
            h = h.rotate_left(1) ^ f(black_box(3000), if k == 39 { 1234 } else { u64::MAX });
        }
        println!("frame {n} {h:016x}");
    }
}

#[test]
fn aggregates_copied_through_frame_slots() {
    run();
}

fn main() {
    run();
}
