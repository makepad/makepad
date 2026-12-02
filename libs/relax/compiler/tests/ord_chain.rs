// Multi-key comparisons (a derived `Ord`, tuples, `sort_by_key`) whose levels the back end folds
// into one block, loading the later keys early where they are shown readable; the same shapes
// where they are not (an absent record, a short slice's end) keep their branches. Output matches
// rustc.
use std::hint::black_box;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    layer: u64,
    kind: u64,
    z: u64,
    id: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Small {
    a: i8,
    b: u32,
    c: i64,
}

fn mix(n: u64) -> u64 {
    let x = (n + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    x ^ (x >> 29)
}

fn fold(h: &mut u64, v: u64) {
    *h = (*h ^ v).wrapping_mul(0x100_0000_01b3).rotate_left(23);
}

#[inline(never)]
fn below(a: Option<&Key>, b: Option<&Key>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a < b,
        (None, Some(_)) => true,
        _ => false,
    }
}

/// The second key is there only when the first is odd: `words` ends right after it otherwise.
#[inline(never)]
fn first_two(a: &[u64], b: &[u64]) -> bool {
    a[0] < b[0] || (a[0] == b[0] && a.len() > 1 && b.len() > 1 && a[1] < b[1])
}

#[inline(never)]
fn run_sorts(n: u64, h: &mut u64) {
    let key = |i: u64| Key { layer: mix(i) % 3, kind: mix(i * 3 + 1) % 4, z: mix(i * 5 + 2) % 5, id: i };
    let mut v: Vec<Key> = (0..n).map(key).collect();
    v.sort_unstable();
    for k in &v {
        fold(h, k.id);
    }
    v.sort_by_key(|k| (k.z, k.kind, u64::MAX - k.id));
    for k in &v {
        fold(h, k.id);
    }
    let mut t: Vec<(u64, u64, u64)> = (0..n).map(|i| (mix(i) % 4, mix(i + 7) % 4, mix(i + 11) % 6)).collect();
    t.sort_unstable();
    for q in 0..40 {
        let want = (q % 4, q / 4 % 4, q / 8 % 6);
        fold(h, match t.binary_search(&want) {
            Ok(i) => 2 * i as u64,
            Err(i) => 2 * i as u64 + 1,
        });
    }
    let mut s: Vec<Small> = (0..n).map(|i| Small { a: (mix(i) % 5) as i8 - 2, b: (mix(i + 1) % 3) as u32, c: (mix(i + 2) % 7) as i64 - 3 }).collect();
    s.sort_unstable();
    for x in &s {
        fold(h, ((x.a as u64) << 40) ^ ((x.b as u64) << 20) ^ x.c as u64);
    }
    let m = s.iter().max().map_or(0, |x| x.c as u64);
    fold(h, m);
}

fn run() {
    let mut h = 0u64;
    for r in 0..60 {
        run_sorts(black_box(1 + r * 7), &mut h);
    }
    println!("| ord sorts {h:016x}");
    let mut g = 0u64;
    let keys: Vec<Box<Key>> = (0..64).map(|i| Box::new(Key { layer: i % 2, kind: i / 2 % 2, z: i / 4 % 2, id: i / 8 % 2 })).collect();
    for r in 0..4000u64 {
        let a = (mix(r) % 80) as usize;
        let b = (mix(r + 1) % 80) as usize;
        fold(&mut g, below(black_box(keys.get(a).map(|k| &**k)), black_box(keys.get(b).map(|k| &**k))) as u64);
        let words: Vec<u64> = (0..1 + r % 2).map(|i| mix(r + i) % 2).collect();
        let other: Vec<u64> = (0..1 + r / 2 % 2).map(|i| mix(r + i + 5) % 2).collect();
        fold(&mut g, first_two(black_box(&words), black_box(&other)) as u64);
    }
    println!("| ord absent {g:016x}");
}

#[test]
fn multi_key_comparisons() {
    run();
}

fn main() {
    run();
}
