// Unsigned division / remainder by constants (opt::div_by_const): multiply-high sequences
// against the hardware divide. rustc prints the same hash: 10618254766196272890.
#[inline(never)]
fn f64s(x: u64) -> u64 {
    x / 3 ^ x % 3 ^ x / 6 ^ x % 7 ^ x / 10 ^ x % 10 ^ x / 1000 ^ x / 641 ^ x % 65521 ^ x / 7_000_000_007 ^ x % 0x8000_0000_0001 ^ x / 0xFFFF_FFFF_FFFF_FFFF ^ x / 64 ^ x % 4096
}
#[inline(never)]
fn f32s(x: u32) -> u32 {
    x / 3 ^ x % 5 ^ x / 7 ^ x % 13 ^ x / 1000 ^ x % 65521 ^ x / 0xFFFF_FFFF ^ x / 16
}
#[inline(never)]
fn f16s(x: u16) -> u16 { x / 6 ^ x % 9 ^ x / 255 }
#[inline(never)]
fn f8s(x: u8) -> u8 { x / 3 ^ x % 7 ^ x / 10 }
#[test]
fn t() {
    let mut h = 0u64;
    let mut s = 0x9e3779b97f4a7c15u64;
    let edges = [0u64, 1, 2, 3, 5, 6, 7, 9, 10, 641, 999, 1000, 65520, 65521, u32::MAX as u64, u32::MAX as u64 + 1, u64::MAX, u64::MAX - 1, 1 << 63, (1 << 63) - 1];
    for i in 0..200_000u64 {
        s ^= s << 13; s ^= s >> 7; s ^= s << 17;
        let x = if (i as usize) < edges.len() { edges[i as usize] } else if i % 3 == 0 { s >> (s % 64) } else { s };
        h = h.wrapping_mul(31) ^ f64s(x) ^ (f32s(x as u32) as u64) << 1 ^ (f16s(x as u16) as u64) << 2 ^ (f8s(x as u8) as u64) << 3;
    }
    println!("hash {}", h);
    assert_eq!(h, 10618254766196272890);
}

// Dividends known to be narrow (shifted or zero-extended) use a shorter multiply-high sequence:
// each result against the hardware divide, whose divisor the optimiser cannot see.
#[inline(never)]
fn narrow(r: u64) -> [(u64, u64, u64); 8] {
    let (a, b, c) = (r >> 1, r >> 8, r >> 32);
    let (w, h, y) = (r as u32 as u64, r as u16 as u64, r as u8 as u64);
    [
        (a, a / 7, a % 7),
        (b, b / 400, b % 400),
        (c, c / 3, c % 3),
        (w, w / 641, w % 641),
        (h, h / 7, h % 7),
        (y, y / 3, y % 3),
        (r >> 63, (r >> 63) / 3, (r >> 63) % 3),
        (r, r / 7, r % 7),
    ]
}
#[inline(never)]
fn hardware(x: u64, d: u64) -> (u64, u64) {
    let d = std::hint::black_box(d);
    (x / d, x % d)
}
#[test]
fn narrow_dividends() {
    const D: [u64; 8] = [7, 400, 3, 641, 7, 3, 3, 7];
    let mut s = 0x2545f4914f6cdd1du64;
    for i in 0..100_000u64 {
        s ^= s << 13; s ^= s >> 7; s ^= s << 17;
        // every shift's largest and smallest values, multiples of the divisors around them
        let r = match i % 5 {
            0 => u64::MAX - i / 5,
            1 => i / 5,
            2 => (u64::MAX >> (i / 5 % 64)).wrapping_add(i % 3).wrapping_sub(1),
            3 => (400u64 << 8).wrapping_mul(s >> 24).wrapping_sub(i & 1),
            _ => s,
        };
        for (k, (x, q, m)) in narrow(r).into_iter().enumerate() {
            assert_eq!((q, m), hardware(x, D[k]), "row {k} dividend {x}");
        }
    }
}
