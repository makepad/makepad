// 128-bit adds, subtracts and multiplies with their carries and overflows (limb loops as a
// bignum's), signed 32-bit coordinates widened after arithmetic, and float vector lanes taken
// and rebuilt, NaN payloads and -0.0 included. Output matches rustc.
use std::hint::black_box;

const EDGES: [u128; 8] = [0, 1, u64::MAX as u128, 1 << 64, u128::MAX, u128::MAX - 1, 1 << 127, 0x0123_4567_89ab_cdef_fedc_ba98_7654_3210];

#[inline(never)]
fn wide(a: u128, b: u128) -> [u128; 8] {
    let (s, so) = a.overflowing_add(b);
    let (d, dc) = a.overflowing_sub(b);
    let (x, y) = (a as i128, b as i128);
    let (si, sio) = x.overflowing_add(y);
    let (di, dio) = x.overflowing_sub(y);
    let full = (a as u64 as u128) * (b as u64 as u128);
    let signed = (a as u64 as i64 as i128) * (b as u64 as i64 as i128);
    [s, d, si as u128 ^ di as u128, a.wrapping_mul(b), full, signed as u128, x.checked_mul(y).map_or(7, |v| v as u128), (so as u128) | (dc as u128) << 1 | (sio as u128) << 2 | (dio as u128) << 3 | (a.checked_add(b).is_some() as u128) << 4]
}

#[inline(never)]
fn limbs(a: &[u64], b: &[u64], out: &mut [u64]) {
    out.fill(0);
    for (i, &x) in a.iter().enumerate() {
        let mut carry = 0u128;
        for (j, &y) in b.iter().enumerate() {
            let p = u128::from(x) * u128::from(y) + u128::from(out[i + j]) + carry;
            out[i + j] = p as u64;
            carry = p >> 64;
        }
        out[i + b.len()] = carry as u64;
    }
}

#[derive(Clone, Copy)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

#[inline(never)]
fn layout(rects: &mut [Rect], pad: i32) -> i64 {
    let mut total = 0i64;
    for i in 1..rects.len() {
        let parent = rects[i / 2];
        let r = &mut rects[i];
        let extent = (parent.w - 2 * pad).max(i32::MIN / 4);
        r.x = parent.x.wrapping_add(pad).wrapping_add(r.x / 3);
        r.y = parent.y.wrapping_sub(pad * (i as i32 % 5)).wrapping_mul(1 + (i as i32 & 1));
        r.w = extent.wrapping_mul(r.w as i16 as i32) / (1 + (i as i32 % 7));
        r.h = (r.h as i8 as i32).wrapping_add(extent >> 2);
        total = total.wrapping_add(r.x as i64).wrapping_add((r.y as i64) << 1).wrapping_add(r.w as i64 * 3).wrapping_add(r.h as isize as i64);
    }
    total
}

#[cfg(target_arch = "aarch64")]
#[inline(never)]
fn lanes(a: [f64; 2], b: [f32; 4]) -> [u64; 8] {
    use std::arch::aarch64::*;
    unsafe {
        let v = vld1q_f64(a.as_ptr());
        let w = vld1q_f32(b.as_ptr());
        let (p, q) = (vgetq_lane_f64::<0>(v), vgetq_lane_f64::<1>(v));
        let swapped = vsetq_lane_f64::<1>(p, vdupq_n_f64(q));
        let twice = vcombine_f64(vdup_n_f64(q), vdup_n_f64(p));
        [p.to_bits(), q.to_bits(), vgetq_lane_f64::<0>(swapped).to_bits(), vgetq_lane_f64::<1>(swapped).to_bits(), vgetq_lane_f64::<0>(twice).to_bits(), vgetq_lane_f64::<1>(twice).to_bits(), (vgetq_lane_f32::<0>(w).to_bits() as u64) | (vgetq_lane_f32::<1>(w).to_bits() as u64) << 32, (vgetq_lane_f32::<2>(w).to_bits() as u64) | (vgetq_lane_f32::<3>(w).to_bits() as u64) << 32]
    }
}

#[cfg(target_arch = "x86_64")]
#[inline(never)]
fn lanes(a: [f64; 2], b: [f32; 4]) -> [u64; 8] {
    use std::arch::x86_64::*;
    unsafe {
        let v = _mm_loadu_pd(a.as_ptr());
        let w = _mm_loadu_ps(b.as_ptr());
        let (p, q) = (_mm_cvtsd_f64(v), _mm_cvtsd_f64(_mm_unpackhi_pd(v, v)));
        let get = |v: __m128d| [_mm_cvtsd_f64(v).to_bits(), _mm_cvtsd_f64(_mm_unpackhi_pd(v, v)).to_bits()];
        let (s, t) = (get(_mm_set_pd(p, q)), get(_mm_set_pd(p, q)));
        let f: [f32; 4] = std::mem::transmute(w);
        [p.to_bits(), q.to_bits(), s[0], s[1], t[0], t[1], (f[0].to_bits() as u64) | (f[1].to_bits() as u64) << 32, (f[2].to_bits() as u64) | (f[3].to_bits() as u64) << 32]
    }
}

fn run() {
    let mut h = 0u128;
    for r in 0..200_000usize {
        let a = EDGES[r % 8] ^ (r as u128 / 64);
        let b = EDGES[(r / 8) % 8].wrapping_add(r as u128 / 512);
        for v in wide(black_box(a), black_box(b)) {
            h = h.rotate_left(11) ^ v;
        }
    }
    println!("wide 128 {h:032x}");
    let a: Vec<u64> = (0..9u64).map(|i| u64::MAX - i * i).collect();
    let b: Vec<u64> = (0..7u64).map(|i| i.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1 << 63).collect();
    let mut out = vec![0u64; 16];
    let mut m = 0u64;
    for r in 0..100_000u64 {
        let mut a = a.clone();
        a[(r % 9) as usize] ^= r;
        limbs(&a, black_box(&b), &mut out);
        m = out.iter().fold(m, |m, &v| m.rotate_left(5) ^ v);
    }
    println!("wide limbs {m:016x}");
    let mut rects: Vec<Rect> = (0..4096i32).map(|i| Rect { x: i * 977 - 100_000, y: i32::MIN + i * 31, w: i.wrapping_mul(0x1234_567), h: -i }).collect();
    let mut t = 0i64;
    for r in 0..600 {
        t = t.rotate_left(1) ^ layout(&mut rects, black_box(r % 9 - 4));
    }
    println!("wide rects {t:016x}");
    let odd = [f64::from_bits(0x7ff8_0000_dead_beef), -0.0, f64::from_bits(0xfff0_0000_0000_0001), f64::INFINITY, 1.5, f64::MIN_POSITIVE / 8.0];
    let mut l = 0u64;
    for r in 0..100_000usize {
        let a = [odd[r % 6], odd[(r / 6) % 6]];
        let b = [f32::from_bits(0x7fc0_0000 | r as u32 & 0xffff), -0.0, r as f32, f32::from_bits(0xff80_0001)];
        for v in lanes(black_box(a), black_box(b)) {
            l = l.rotate_left(7) ^ v;
        }
    }
    println!("wide lanes {l:016x}");
}

#[test]
fn wide_integers_and_float_lanes() {
    run();
}

fn main() {
    run();
}
