// Compares whose flags serve more than one reader (a select past an address step, a carry added
// into a count), multiplies by small constants and byte splats: a branchless partition and merge,
// 24-byte records indexed by a multiply, and a hash map's group probes. Output matches rustc.
use std::collections::HashMap;
use std::hint::black_box;

/// Lomuto's partition without branches: every element goes both ways, the compare moves one cursor.
#[inline(never)]
fn partition(v: &[u64], out: &mut [u64], pivot: u64) -> usize {
    let (mut low, mut high) = (0usize, v.len());
    for &x in v {
        let less = x < pivot;
        high -= 1;
        let at = if less { low } else { high };
        out[at] = x;
        low += less as usize;
        high += less as usize;
    }
    low
}

#[inline(never)]
fn carries(a: u64, b: u64, n: u64, m: u32) -> u64 {
    let mut s = n.wrapping_add((a < b) as u64);
    s = s.wrapping_add((a > b) as u64).rotate_left(1);
    s = s.wrapping_add((a < 5) as u64).rotate_left(1);
    s = s.wrapping_add((a < 0x8000_0000) as u64).rotate_left(1);
    let t = m.wrapping_add((b < a) as u32);
    let smaller = if a < b { a } else { b };
    let count = n.wrapping_add((a < b) as u64);
    s ^ t as u64 ^ smaller.rotate_left(17) ^ count.rotate_left(33)
}

#[derive(Clone, Copy)]
struct Record {
    key: u64,
    left: u64,
    right: u64,
}

#[inline(never)]
fn records(v: &[Record], keys: &[u64]) -> u64 {
    let mut s = 0u64;
    for &k in keys {
        let r = &v[(k % v.len() as u64) as usize];
        s = s.wrapping_add(r.key ^ r.left.wrapping_mul(3) ^ r.right.wrapping_mul(40));
        s ^= (k as u32).wrapping_mul(5) as u64 ^ (k as i32).wrapping_mul(9) as u64 ^ k.wrapping_mul(12) ^ k.wrapping_mul(72);
    }
    s
}

fn run() {
    let mut x = 0x2545_f491_4f6c_dd1du64;
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let v: Vec<u64> = (0..2000).map(|i| match i % 7 { 0 => 0, 1 => u64::MAX, 2 => 1 << 63, _ => next() }).collect();
    let mut out = vec![0u64; v.len()];
    let mut h = 0u64;
    for r in 0..600usize {
        let pivot = match r % 5 { 0 => 0, 1 => u64::MAX, _ => v[(r * 37) % v.len()] };
        let len = r % 33 + (r % 3) * 500;
        let low = partition(&v[..len], &mut out[..len], black_box(pivot));
        h = h.rotate_left(9) ^ low as u64 ^ out[..len].iter().fold(0u64, |s, &x| s.rotate_left(1) ^ x);
    }
    println!("partition {h:016x}");
    let edges = [0u64, 1, 4, 5, 6, 0x7fff_ffff, 0x8000_0000, u32::MAX as u64, 1 << 63, u64::MAX - 1, u64::MAX];
    let mut c = 0u64;
    for _ in 0..200 {
        for &a in &edges {
            for &b in &edges {
                c = c.rotate_left(5) ^ carries(black_box(a), black_box(b), c, c as u32);
            }
        }
    }
    println!("carries {c:016x}");
    let recs: Vec<Record> = (0..97).map(|_| Record { key: next(), left: next(), right: next() }).collect();
    let keys: Vec<u64> = (0..5000).map(|_| next()).collect();
    let mut m = 0u64;
    for _ in 0..40 {
        m = m.rotate_left(1) ^ records(&recs, &keys);
    }
    println!("records {m:016x}");
    let mut map = HashMap::new();
    for i in 0..20_000u64 {
        *map.entry(next() % 4096).or_insert(0u64) += i;
    }
    let found = (0..8192u64).fold(0u64, |s, k| s.rotate_left(1) ^ map.get(&k).copied().unwrap_or(k));
    println!("map {} {found:016x}", map.len());
}

#[test]
fn compare_flags_carries_multiplies_and_splats() {
    run();
}

fn main() {
    run();
}
