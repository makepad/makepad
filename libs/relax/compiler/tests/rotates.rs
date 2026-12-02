// Rotates the optimiser forms from `x << k | x >> (w - k)` (opt.rs combine_rotates -> IOp::Rotl; x64 rol, arm64 ror):
// rotate_left / rotate_right on u64, u32, i64, i32, u16, u8 (only unsigned 32/64-bit become one instruction), written
// shift-or pairs in both operand orders, a pair whose counts do not add up to the width (must stay two shifts), and
// FxHasher's word step; called often enough for O3. Output = rustc --test.
#[inline(never)]
fn rots(x: u64, y: u32, z: i64, w: i32, s: u16, b: u8) -> u64 {
    let a = x.rotate_left(5) ^ x.rotate_right(13) ^ x.rotate_left(63);
    let c = (y.rotate_left(7) ^ y.rotate_right(1) ^ y.rotate_left(31)) as u64;
    let e = (z.rotate_left(17) ^ z.rotate_right(9)) as u64;
    let f = (w.rotate_left(3) ^ w.rotate_right(30)) as u32 as u64;
    let g = (s.rotate_left(4) as u64) << 8 | b.rotate_right(3) as u64;
    a.wrapping_add(c).wrapping_add(e) ^ f ^ g
}

#[inline(never)]
fn pairs(x: u64, y: u32) -> u64 {
    let p = (x << 11) | (x >> 53);
    let q = (x >> 20) | (x << 44);
    let r = (y << 9) | (y >> 23);
    let s = (y >> 9) | (y << 23);
    // counts adding to 60: not a rotate
    let t = (x << 10) | (x >> 50);
    p ^ q.rotate_left(1) ^ r as u64 ^ (s as u64) << 7 ^ t
}

#[inline(never)]
fn fx(words: &[u64]) -> u64 {
    let mut h = 0u64;
    for w in words {
        h = (h.rotate_left(5) ^ w).wrapping_mul(0x517cc1b727220a95);
    }
    h
}

// Rotates into the logical operations that can take a rotated operand (arm64 `eor x, y, z, ror
// #k`; add cannot), in 64 and 32 bits: SipHash's round and sha-like mixes.
#[inline(never)]
fn mixed(a: u64, b: u64, c: u32, d: u32) -> u64 {
    let mut v0 = a.wrapping_add(b);
    let v1 = b.rotate_left(13) ^ v0;
    v0 = v0.rotate_left(32);
    let v2 = a ^ b.rotate_left(16);
    let v3 = v2 & v0.rotate_right(3);
    let v4 = v3 | v1.rotate_left(21);
    let e = c.wrapping_add(d.rotate_left(7)) ^ c.rotate_right(11);
    let f = (e & d.rotate_left(30)) | c.rotate_left(1);
    let g = (a.rotate_left(17) as u32) ^ f;
    v0 ^ v1 ^ v4 ^ v4.rotate_left(63) ^ (g as u64) ^ (e.rotate_left(16) ^ d) as u64
}

// Counts that are not constants, in every width, and constant counts of the narrow widths.
#[inline(never)]
fn counts(x: u64, k: u32) -> u64 {
    let a = x.rotate_left(k) ^ x.rotate_right(k);
    let b = (x as u32).rotate_left(k) ^ (x as u32).rotate_right(k);
    let c = (x as u16).rotate_left(k) ^ (x as u16).rotate_right(k);
    let d = (x as u8).rotate_left(k) ^ (x as u8).rotate_right(k);
    let e = (x as u16).rotate_left(5) ^ (x as u16).rotate_right(15);
    let f = (x as u8).rotate_left(3) ^ (x as u8).rotate_right(7) ^ (x as u8).rotate_left(8);
    a ^ (b as u64) << 1 ^ (c as u64) << 2 ^ (d as u64) << 3 ^ (e as u64) << 4 ^ (f as u64) << 5
}

#[test]
fn rotates() {
    let words: Vec<u64> = (0..64u64).map(|i| i.wrapping_mul(0x9E37_79B9_7F4A_7C15)).collect();
    let mut h = 0u64;
    let mut x = 0x0123_4567_89ab_cdefu64;
    for i in 0..200_000u64 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        h = h.wrapping_add(rots(x, x as u32, x as i64, (x >> 32) as i32, x as u16, (x >> 8) as u8));
        h ^= pairs(x, (x >> 3) as u32);
        h = h.rotate_left(1).wrapping_add(mixed(x, x >> 17, h as u32, (x >> 29) as u32));
        h ^= counts(x, (i % 131) as u32);
        if i % 64 == 0 {
            h = h.rotate_left(1) ^ fx(&words);
        }
    }
    println!("| {:016x}", h);
}
