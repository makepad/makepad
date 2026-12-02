// Arms that never run while a function warms up, taken afterwards: a match inside a hot loop whose
// rare arms scale the state, grow a Vec, panic (caught, with values to drop live across it) and
// return early; and big-endian reads of every width from a byte table (x64 `movbe`). Output
// matches rustc.
use std::hint::black_box;
use std::panic::{catch_unwind, AssertUnwindSafe};

struct Noted<'a>(&'a mut Vec<u64>, u64);

impl Drop for Noted<'_> {
    fn drop(&mut self) {
        self.0.push(self.1);
    }
}

#[inline(never)]
fn step(mode: u32, i: u64, s: u64, spill: &mut Vec<u64>) -> u64 {
    let (a, b, c, d) = (s ^ i, s.rotate_left(11), s.wrapping_mul(0x9e37_79b9), i << 3);
    let (e, f, g, h) = (a.wrapping_add(b), c ^ d, b.wrapping_sub(i), a | 1);
    let t = match mode {
        0 => e.wrapping_add(f),
        1 => g.wrapping_mul(h) ^ 1,
        2 => {
            spill.push(e);
            spill.iter().rev().take(4).fold(f, |x, v| x.rotate_left(7) ^ v)
        }
        3 => e.wrapping_mul(3) ^ g,
        4 => f.wrapping_mul(5) ^ h,
        5 => {
            spill.truncate(spill.len() / 2);
            g ^ spill.len() as u64
        }
        6 => panic!("arm six at {i}"),
        7 => return a ^ b ^ c ^ d,
        _ => h,
    };
    t ^ a.wrapping_add(c) ^ g
}

#[inline(never)]
fn drive(rare: u32, at: u64, n: u64, log: &mut Vec<u64>) -> u64 {
    let mut spill = Vec::new();
    let mut s = 0x1234_5678_9abc_def0u64;
    for i in 0..n {
        let mode = if i == black_box(at) { rare } else { 0 };
        let r = catch_unwind(AssertUnwindSafe(|| {
            let guard = Noted(log, i.wrapping_mul(mode as u64));
            let v = step(mode, i, s, &mut spill);
            if mode != 0 {
                std::mem::forget(Noted(guard.0, 0));
            }
            v
        }));
        s = match r {
            Ok(v) => v,
            Err(e) => {
                log.push(e.downcast_ref::<String>().map_or(0, |m| m.len() as u64));
                s.rotate_left(1)
            }
        };
        if log.len() > 64 {
            s ^= log.drain(..).fold(0, |x, v| x ^ v);
        }
    }
    s ^ spill.iter().fold(0, |x, v| x ^ v)
}

#[inline(never)]
fn big_endian(data: &[u8], at: usize) -> u64 {
    let w = u16::from_be_bytes([data[at], data[at + 1]]);
    let x = i16::from_be_bytes([data[at + 1], data[at + 2]]);
    let y = u32::from_be_bytes(data[at + 2..at + 6].try_into().unwrap());
    let z = i32::from_be_bytes(data[at + 3..at + 7].try_into().unwrap());
    let q = u64::from_be_bytes(data[at + 4..at + 12].try_into().unwrap());
    // SAFETY: at + 20 <= data.len() (checked by the slices above and the caller's range)
    let (r, v) = unsafe { (u32::from_be(data.as_ptr().add(at + 12).cast::<u32>().read_unaligned()), data.as_ptr().add(at + 16).cast::<u16>().read_unaligned().swap_bytes()) };
    (w as u64) ^ ((x as u64) << 1) ^ ((y as u64) << 2) ^ ((z as u64) << 3) ^ q ^ ((r as u64) << 5) ^ ((v as u64) << 7) ^ (w.swap_bytes() as u64) << 40
}

fn run() {
    let mut log = Vec::new();
    // warm: only arm 0 runs
    let mut h = 0u64;
    for _ in 0..300 {
        h = h.rotate_left(1) ^ drive(0, u64::MAX, 2000, &mut log);
    }
    println!("cold warm {h:016x}");
    // then each rare arm, once in a run, early and late
    for rare in 1..9u32 {
        for at in [0, 999, 1999] {
            h = h.rotate_left(3) ^ drive(rare, at, 2000, &mut log);
        }
        println!("cold arm {rare} {h:016x} {}", log.len());
    }
    let data: Vec<u8> = (0..4096u32).map(|i| (i.wrapping_mul(0x9e37) >> 7) as u8).collect();
    let mut m = 0u64;
    for _ in 0..200 {
        for at in 0..data.len() - 20 {
            m = m.rotate_left(1) ^ big_endian(black_box(&data), at);
        }
    }
    println!("cold bigendian {m:016x}");
}

#[test]
fn rare_arms_and_big_endian_reads() {
    run();
}

fn main() {
    run();
}
