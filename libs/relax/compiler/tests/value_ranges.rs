// Compares that value ranges decide (codegen ranges.rs, O3) and wide loads built from mixed
// narrow ones (opt.rs combine_loads): masked indices into fixed arrays, an index bounded by a
// dominating branch through `x - 1`, `(x + 8) - x`, a u64 made of a u16 and six bytes -- and the
// cases that must keep their checks: a mask wider than the array (must panic), u8 sums that wrap,
// negative signed values, a loop variable at its header. Called often enough for O3;
// output = rustc --test.
const N: usize = 0x8102;
const MAX_LEN: usize = 258;

struct Dict {
    b: [u8; N],
    next: [u16; 0x8000],
}

#[inline(always)]
fn read_u16_le(s: &[u8; N], pos: usize) -> u16 {
    s[pos] as u16 | ((s[pos + 1] as u16) << 8)
}

#[inline(always)]
fn read_u64_le(s: &[u8; N], pos: usize) -> u64 {
    let lo = read_u16_le(s, pos) as u64;
    lo | (s[pos + 2] as u64) << 16 | (s[pos + 3] as u64) << 24 | (s[pos + 4] as u64) << 32 | (s[pos + 5] as u64) << 40 | (s[pos + 6] as u64) << 48 | (s[pos + 7] as u64) << 56
}

#[inline(never)]
fn probe(d: &Dict, start: usize, match_len: u32, c01: u16) -> (u32, usize) {
    let mut probe_pos = start & 0x7fff;
    let mut hits = 0u32;
    for _ in 0..3 {
        let next = d.next[probe_pos] as usize;
        if next == 0 || match_len as usize - 1 >= MAX_LEN {
            return (hits, probe_pos);
        }
        probe_pos = next & 0x7fff;
        if read_u16_le(&d.b, probe_pos + match_len as usize - 1) == c01 {
            hits += 1;
        }
    }
    (hits, probe_pos)
}

#[inline(never)]
fn words(d: &Dict, p: usize, q: usize) -> u64 {
    let a = p & 0x7fff;
    let b = q & 0x7fff;
    let x = u64::from_le_bytes(d.b[a..a + 8].try_into().unwrap());
    let y = read_u64_le(&d.b, b);
    x ^ y.rotate_left(7)
}

// a mask wider than the array: the check stays and fires for big x
#[inline(never)]
fn wide_mask(d: &Dict, x: usize) -> u8 {
    d.b[x & 0xffff]
}

// u8 arithmetic wraps: (a + b) < 200 is not decided by the operands being small
#[inline(never)]
fn wrap8(a: u8, b: u8) -> u32 {
    let s = a.wrapping_add(b);
    if s < 200 { 1 } else { 2 }
}

// signed: x - 1 may be negative, x < 3 may hold for negative x
#[inline(never)]
fn signed_cmp(x: i32) -> i32 {
    let y = x - 1;
    if y < 3 { y * 2 } else { y + 100 }
}

// a loop variable: its bound at the header comes from the loop, not the entry
#[inline(never)]
fn loop_var(n: usize, d: &Dict) -> u64 {
    let mut i = 0usize;
    let mut s = 0u64;
    while i < n {
        s += d.b[i % N] as u64;
        i += 3;
    }
    s + i as u64
}

// signed division / remainder by powers of two (shift sequences, not idiv): negative values
#[inline(never)]
fn sdiv(x: i32, y: i64) -> i64 {
    (x / 8) as i64 + (x % 1024) as i64 + y / 16 + y % 4096 + (x as i8 % 4) as i64
}

#[test]
fn value_ranges() {
    let mut d = Box::new(Dict { b: [0; N], next: [0; 0x8000] });
    for i in 0..N {
        d.b[i] = (i * 131 + 7) as u8;
    }
    for i in 0..0x8000 {
        d.next[i] = ((i * 7919 + 1) % 0x10000) as u16;
    }
    let mut h = 0u64;
    let mut panics = 0u32;
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    for rep in 0..60000usize {
        let (hits, pos) = probe(&d, rep * 31, (rep % 300) as u32 + 1, (rep as u16).wrapping_mul(97));
        h = h.rotate_left(5) ^ hits as u64 ^ pos as u64;
        h = h.wrapping_add(words(&d, rep * 13, rep * 17 + 3));
        if rep % 1000 == 0 {
            let x = rep * 7;
            match std::panic::catch_unwind(|| wide_mask(&d, x)) {
                Ok(v) => h ^= v as u64,
                Err(_) => panics += 1,
            }
        }
        h = h.wrapping_add(wrap8(rep as u8, (rep >> 3) as u8) as u64);
        h = h.wrapping_add(signed_cmp((rep as i32 % 9) - 4) as u64);
        h = h.rotate_left(3) ^ sdiv(rep as i32 * 37 - 1_000_000, (rep as i64 - 30000) * 1_000_003) as u64;
        if rep % 100 == 0 {
            h ^= loop_var(rep % 97, &d);
        }
    }
    std::panic::set_hook(prev);
    println!("| {:016x} {}", h, panics);
}

// Negated compares, selects on them and inlined three-way compares (passes::simplify's outcome
// folds, fold_equal_arms, sink_phi_selects): against the same answers worked out through
// black_box, which the optimiser cannot see through.
#[inline(never)]
fn negations(a: u64, b: u64) -> [u64; 4] {
    let c = a < b;
    let n = !c;
    let nn = !n;
    [if n { a } else { b }, nn as u64, (a >= b) as u64 + 2 * (!(a <= b)) as u64, if !(a == b) { 7 } else { 9 }]
}
// `!(a < b)` of floats holds for a NaN, `a >= b` does not
#[inline(never)]
fn float_negations(a: f64, b: f64) -> [bool; 6] {
    [!(a < b), !(a <= b), !(a > b), !(a >= b), !(a == b), !(a != b)]
}
#[inline(never)]
fn search(v: &[(u32, u16)], k: u32) -> Result<usize, usize> {
    v.binary_search_by(|e| e.0.cmp(&k))
}
#[inline(never)]
fn search_range(v: &[(u16, u16, u16)], k: u16) -> Option<u16> {
    v.binary_search_by(|r| {
        if k < r.0 {
            std::cmp::Ordering::Greater
        } else if k <= r.1 {
            std::cmp::Ordering::Equal
        } else {
            std::cmp::Ordering::Less
        }
    })
    .ok()
    .map(|i| v[i].2)
}

#[test]
fn compare_folds() {
    use std::hint::black_box;
    let vals = [0u64, 1, 2, 7, 1 << 63, u64::MAX];
    let table: Vec<(u32, u16)> = (0..97).map(|i| (i * 3 + 1, i as u16)).collect();
    let ranges: Vec<(u16, u16, u16)> = (0..61).map(|i| (i * 10 + 2, i * 10 + 6, i + 100)).collect();
    let floats = [0.0f64, -0.0, 1.0, -1.0, f64::INFINITY, f64::NEG_INFINITY, f64::NAN];
    // often enough for O3
    for rep in 0..30_000u32 {
        let (a, b) = (vals[rep as usize % 6], vals[rep as usize / 6 % 6]);
        let c = black_box(a < b);
        let want = [
            if !c { a } else { b },
            c as u64,
            black_box(a >= b) as u64 + 2 * black_box(a > b) as u64,
            if black_box(a != b) { 7 } else { 9 },
        ];
        assert_eq!(negations(a, b), want, "{a} {b}");
        let (x, y) = (floats[rep as usize % 7], floats[rep as usize / 7 % 7]);
        let o = black_box(x.partial_cmp(&y));
        use std::cmp::Ordering::*;
        let want = [o != Some(Less), !matches!(o, Some(Less | Equal)), o != Some(Greater), !matches!(o, Some(Greater | Equal)), o != Some(Equal), o == Some(Equal)];
        assert_eq!(float_negations(x, y), want, "{x} {y}");
        let k = rep % 300;
        let mut at = 0;
        while at < table.len() && black_box(table[at].0) < k {
            at += 1;
        }
        let want = if at < table.len() && table[at].0 == k { Ok(at) } else { Err(at) };
        assert_eq!(search(&table, k), want, "key {k}");
        let k = (rep % 640) as u16;
        let want = ranges.iter().find(|r| black_box(r.0) <= k && k <= r.1).map(|r| r.2);
        assert_eq!(search_range(&ranges, k), want, "key {k}");
    }
}
