// Element maps that O3 vectorises (codegen loops.rs vectorize_stream_maps): f32 and 32-bit
// integer loops over iterator zips and raw-pointer streams with a loop-invariant scalar, a loop
// whose branches only pick values (folded into selects: pick_lanes, and pick_sum filling a local
// array), every length 0..=40 at several start offsets (unaligned vector loads, remainders of
// every size), and destination streams that overlap the source streams at every distance from
// -9 to 9 elements, also within a local array (the runtime distance check must keep the scalar
// order; a local array whose address goes nowhere else needs none against other streams); each
// result is compared with a reference whose per-element step is a call (never widened); called
// often enough to tier up.
use std::hint::black_box;

#[inline(never)]
fn mul_add(y: &mut [f32], x: &[f32], k: f32) {
    for (o, v) in y.iter_mut().zip(x.iter()) {
        *o += *v * k;
    }
}
#[inline(never)]
fn mul_add_ref(y: &mut [f32], x: &[f32], k: f32) {
    for i in 0..y.len().min(x.len()) {
        let t = black_box(x[i] * k);
        y[i] = y[i] + t;
    }
}
#[inline(never)]
fn scale_neg(y: &mut [f32], x: &[f32], k: f32) {
    for (o, v) in y.iter_mut().zip(x.iter()) {
        *o = -(*v) * k - 1.5;
    }
}
#[inline(never)]
fn scale_neg_ref(y: &mut [f32], x: &[f32], k: f32) {
    for i in 0..y.len().min(x.len()) {
        y[i] = black_box(-x[i] * k) - 1.5;
    }
}
#[inline(never)]
fn mix_i32(a: &mut [i32], b: &[i32], k: i32) {
    for (o, v) in a.iter_mut().zip(b.iter()) {
        *o = o.wrapping_add(v.wrapping_mul(k)) ^ 0x55;
    }
}
#[inline(never)]
fn mix_i32_ref(a: &mut [i32], b: &[i32], k: i32) {
    for i in 0..a.len().min(b.len()) {
        a[i] = a[i].wrapping_add(black_box(b[i].wrapping_mul(k))) ^ 0x55;
    }
}
/// a raw-pointer stream: dst[i] = src[i] * 2 + 1 for n elements, the two streams may overlap
#[inline(never)]
unsafe fn stream(dst: *mut f32, src: *const f32, n: usize) {
    let mut d = dst;
    let mut s = src;
    let end = src.add(n);
    while s != end {
        *d = *s * 2.0 + 1.0;
        d = d.add(1);
        s = s.add(1);
    }
}
/// the same over a count of the elements left, tested after each one
#[inline(never)]
unsafe fn count_down(dst: *mut f32, src: *const f32, mut n: usize) {
    let mut d = dst;
    let mut s = src;
    while n != 0 {
        *d = *s * 2.0 + 1.0;
        d = d.add(1);
        s = s.add(1);
        n -= 1;
    }
}
#[inline(never)]
unsafe fn stream_ref(dst: *mut f32, src: *const f32, n: usize) {
    for i in 0..n {
        let v = black_box(*src.add(i) * 2.0);
        *dst.add(i) = v + 1.0;
    }
}

/// index loops: `a[i] += b[i] * c[i]`, displaced reads, and the in-place shifted forms
#[inline(never)]
fn idx_mad(a: &mut [f32], b: &[f32], c: &[f32]) {
    let n = a.len().min(b.len()).min(c.len());
    let (a, b, c) = (&mut a[..n], &b[..n], &c[..n]);
    for i in 0..n {
        a[i] += b[i] * c[i];
    }
}
#[inline(never)]
fn idx_mad_ref(a: &mut [f32], b: &[f32], c: &[f32]) {
    let n = a.len().min(b.len()).min(c.len());
    for i in 0..n {
        let t = black_box(b[i] * c[i]);
        a[i] = a[i] + t;
    }
}
#[inline(never)]
fn idx_disp(a: &mut [f32], b: &[f32], c: &[f32], k: f32) {
    let n = a.len().min(b.len()).min(c.len());
    for i in 1..n.saturating_sub(1) {
        a[i] = b[i - 1] + c[i + 1] * k;
    }
}
#[inline(never)]
fn idx_disp_ref(a: &mut [f32], b: &[f32], c: &[f32], k: f32) {
    let n = a.len().min(b.len()).min(c.len());
    for i in 1..n.saturating_sub(1) {
        a[i] = b[i - 1] + black_box(c[i + 1] * k);
    }
}
/// `v[i] = v[i + 1] * 2` reads ahead of its writes (vector-safe); `v[i + 1] = v[i] * 2 + 1` feeds
/// each result into the next element (must stay in order)
#[inline(never)]
fn shift_down(v: &mut [i32]) {
    for i in 0..v.len().saturating_sub(1) {
        v[i] = v[i + 1].wrapping_mul(3);
    }
}
#[inline(never)]
fn shift_down_ref(v: &mut [i32]) {
    for i in 0..v.len().saturating_sub(1) {
        v[i] = black_box(v[i + 1].wrapping_mul(3));
    }
}
#[inline(never)]
fn carry_up(v: &mut [i32]) {
    for i in 0..v.len().saturating_sub(1) {
        v[i + 1] = v[i].wrapping_mul(3) ^ 1;
    }
}
#[inline(never)]
fn carry_up_ref(v: &mut [i32]) {
    for i in 0..v.len().saturating_sub(1) {
        v[i + 1] = black_box(v[i].wrapping_mul(3)) ^ 1;
    }
}

/// the PNG "up" defilter: three zipped byte streams
#[inline(never)]
fn up_defilter(prev_row: &[u8], raw: &[u8], current: &mut [u8]) {
    for ((filt, recon), up) in raw.iter().zip(current).zip(prev_row) {
        *recon = (*filt).wrapping_add(*up)
    }
}
#[inline(never)]
fn up_defilter_ref(prev_row: &[u8], raw: &[u8], current: &mut [u8]) {
    for i in 0..prev_row.len().min(raw.len()).min(current.len()) {
        current[i] = black_box(raw[i].wrapping_add(prev_row[i]));
    }
}

/// eight lane accumulators over chunks (the array version of a SIMD dot product)
#[inline(never)]
fn dot_lanes(a: &[f32], b: &[f32]) -> f32 {
    let mut acc = [0.0f32; 8];
    for (x, y) in a.chunks_exact(8).zip(b.chunks_exact(8)) {
        for l in 0..8 {
            acc[l] += x[l] * y[l];
        }
    }
    ((acc[0] + acc[4]) + (acc[1] + acc[5])) + ((acc[2] + acc[6]) + (acc[3] + acc[7]))
}
#[inline(never)]
fn dot_lanes_ref(a: &[f32], b: &[f32]) -> f32 {
    let mut acc = [0.0f32; 8];
    let n = a.len().min(b.len()) / 8 * 8;
    let mut i = 0;
    while i < n {
        for l in 0..8 {
            let t = black_box(a[i + l] * b[i + l]);
            acc[l] = acc[l] + t;
        }
        i += 8;
    }
    ((acc[0] + acc[4]) + (acc[1] + acc[5])) + ((acc[2] + acc[6]) + (acc[3] + acc[7]))
}
/// lane accumulators with an early exit and a subtract
#[inline(never)]
fn diff_lanes(a: &[f32], b: &[f32], limit: f32) -> (f32, f32) {
    let mut acc = [1.0f32; 4];
    let mut rounds = 0.0f32;
    for (x, y) in a.chunks_exact(4).zip(b.chunks_exact(4)) {
        for l in 0..4 {
            acc[l] -= x[l] * y[l];
        }
        rounds += 1.0;
        if acc[0] < limit {
            break;
        }
    }
    (acc[0] + acc[1] + acc[2] + acc[3], rounds)
}
#[inline(never)]
fn diff_lanes_ref(a: &[f32], b: &[f32], limit: f32) -> (f32, f32) {
    let mut acc = [1.0f32; 4];
    let mut rounds = 0.0f32;
    let n = a.len().min(b.len()) / 4 * 4;
    let mut i = 0;
    while i < n {
        for l in 0..4 {
            let t = black_box(a[i + l] * b[i + l]);
            acc[l] = acc[l] - t;
        }
        rounds += 1.0;
        i += 4;
        if acc[0] < limit {
            break;
        }
    }
    (acc[0] + acc[1] + acc[2] + acc[3], rounds)
}

/// the index bounded by `min` of two lengths: no slicing first
#[inline(never)]
fn idx_sq(out: &mut [f32], a: &[f32]) {
    for i in 0..out.len().min(a.len()) {
        out[i] = a[i] * a[i];
    }
}
#[inline(never)]
fn idx_sq_ref(out: &mut [f32], a: &[f32]) {
    for i in 0..out.len().min(a.len()) {
        out[i] = black_box(a[i] * a[i]);
    }
}

/// branches that only pick values, over eight lanes of three corner arrays (a winding number's
/// atan2 with every path computed: compares, a float's sign bit, selects): the stream-map
/// vectoriser folds them into selects and widens the loop
fn atan2_select(y: f32, x: f32) -> f32 {
    let yn = (y < 0.0) | ((y == 0.0) & y.is_sign_negative());
    let xn = (x < 0.0) | ((x == 0.0) & x.is_sign_negative());
    let ax = if xn { 0.0 - x } else { x };
    let ay = if yn { 0.0 - y } else { y };
    let swap = ay > ax;
    let q = if swap { ax } else { ay } / if swap { ay } else { ax };
    let r = if ax == ay { 1.0 } else { q };
    let big = r > 0.41421357;
    let r = if big { (r - 1.0) / (r + 1.0) } else { r };
    let base = if big { 0.7853982 } else { 0.0 };
    let z = r * r;
    let a = base + (r + (r * z) * (-0.33333334 + z * (0.2 + z * -0.14285715)));
    let a = if swap { 1.5707964 - a } else { a };
    let a = if xn { 3.1415927 - a } else { a };
    let a = if yn { a * -1.0 } else { a };
    let on_x = if xn { if yn { -3.1415927 } else { 3.1415927 } } else { y };
    let on_y = if yn { -1.5707964 } else { 1.5707964 };
    if y == 0.0 { on_x } else if x == 0.0 { on_y } else { a }
}
#[inline(always)]
fn pick_lanes_body(t: &[[f32; 8]; 3], p: [f32; 2]) -> [f32; 8] {
    let mut out = [0.0f32; 8];
    for l in 0..8 {
        let (y, x) = (t[0][l] - p[0], t[1][l] * t[2][l] - p[1]);
        out[l] = atan2_select(y, x) * 0.5;
    }
    out
}
#[inline(never)]
fn pick_lanes(t: &[[f32; 8]; 3], p: [f32; 2]) -> [f32; 8] {
    pick_lanes_body(t, p)
}
/// the loop inlined where its result is a local array (the slot's address made in the loop
/// body), summed over a run of it after
#[inline(never)]
fn pick_sum(t: &[[f32; 8]; 3], p: [f32; 2], n: usize) -> f32 {
    let out = pick_lanes_body(t, p);
    let mut w = 0.0f32;
    for &s in &out[..n] {
        w += s;
    }
    w
}
#[inline(never)]
fn pick_lanes_ref(t: &[[f32; 8]; 3], p: [f32; 2]) -> [f32; 8] {
    let mut out = [0.0f32; 8];
    for l in 0..8 {
        let (y, x) = (t[0][l] - p[0], t[1][l] * t[2][l] - p[1]);
        out[l] = black_box(atan2_select(black_box(y), x)) * 0.5;
    }
    out
}

/// a local array mapped onto itself `k` elements on (stored at a + k, loaded at a): both streams
/// are the array's, so the distance check stays and each element is made from one already
/// rewritten, in order; summed after
#[inline(never)]
fn slot_ahead(src: &[f32], k: usize, n: usize) -> f32 {
    let mut a = [0.0f32; 64];
    for (o, v) in a.iter_mut().zip(src) {
        *o = *v;
    }
    unsafe {
        let p = a.as_mut_ptr();
        let q = p.add(k);
        for i in 0..n {
            *q.add(i) = *p.add(i) * 2.0 + 1.0;
        }
    }
    let mut w = 0.0f32;
    for &s in &a {
        w += s;
    }
    w
}
#[inline(never)]
fn slot_ahead_ref(src: &[f32], k: usize, n: usize) -> f32 {
    let mut a = [0.0f32; 64];
    for (o, v) in a.iter_mut().zip(src) {
        *o = *v;
    }
    for i in 0..n {
        a[i + k] = black_box(a[i] * 2.0) + 1.0;
    }
    let mut w = 0.0f32;
    for &s in &a {
        w += s;
    }
    w
}

fn bits(v: &[f32]) -> Vec<u32> {
    v.iter().map(|x| x.to_bits()).collect()
}

#[test]
fn vectorized_maps() {
    let src: Vec<f32> = (0..64).map(|i| (i as f32) * 0.37 - 5.0).collect();
    let isrc: Vec<i32> = (0..64).map(|i| (i as i32).wrapping_mul(0x9E37_79B1u32 as i32)).collect();
    let mut fails = 0;
    for rep in 0..4000u32 {
        let k = 0.25 + (rep % 7) as f32;
        let ki = 3 + (rep % 5) as i32;
        for n in 0..41usize {
            for lo in 0..3usize {
                let hi = (lo + n).min(64);
                let mut y1 = src.clone();
                let mut y2 = src.clone();
                mul_add(&mut y1[lo..hi], &src[lo..hi], black_box(k));
                mul_add_ref(&mut y2[lo..hi], &src[lo..hi], k);
                fails += (bits(&y1) != bits(&y2)) as u32;
                let mut y1 = vec![0.0f32; 64];
                let mut y2 = vec![0.0f32; 64];
                scale_neg(&mut y1[lo..hi], &src[lo..hi], black_box(k));
                scale_neg_ref(&mut y2[lo..hi], &src[lo..hi], k);
                fails += (bits(&y1) != bits(&y2)) as u32;
                let mut a1 = isrc.clone();
                let mut a2 = isrc.clone();
                mix_i32(&mut a1[lo..hi], &isrc[lo..hi], black_box(ki));
                mix_i32_ref(&mut a2[lo..hi], &isrc[lo..hi], ki);
                fails += (a1 != a2) as u32;
            }
            for lo in 0..3usize {
                let mut y1 = vec![3.0f32; 64];
                let mut y2 = vec![3.0f32; 64];
                idx_sq(&mut y1[lo..], &src[..n]);
                idx_sq_ref(&mut y2[lo..], &src[..n]);
                fails += (bits(&y1) != bits(&y2)) as u32;
                let mut y1 = vec![3.0f32; 64];
                let mut y2 = vec![3.0f32; 64];
                idx_sq(&mut y1[..n], &src[lo..]);
                idx_sq_ref(&mut y2[..n], &src[lo..]);
                fails += (bits(&y1) != bits(&y2)) as u32;
            }
            for lo in 0..3usize {
                let hi = (lo + n).min(64);
                let mut y1 = src.clone();
                let mut y2 = src.clone();
                idx_mad(&mut y1[lo..hi], &src[lo..hi], &src[3..]);
                idx_mad_ref(&mut y2[lo..hi], &src[lo..hi], &src[3..]);
                fails += (bits(&y1) != bits(&y2)) as u32;
                let mut y1 = vec![1.0f32; 64];
                let mut y2 = vec![1.0f32; 64];
                idx_disp(&mut y1[lo..hi], &src[lo..hi], &src[1 + lo..], black_box(k));
                idx_disp_ref(&mut y2[lo..hi], &src[lo..hi], &src[1 + lo..], k);
                fails += (bits(&y1) != bits(&y2)) as u32;
                let mut a1 = isrc.clone();
                let mut a2 = isrc.clone();
                shift_down(&mut a1[lo..hi]);
                shift_down_ref(&mut a2[lo..hi]);
                fails += (a1 != a2) as u32;
                let mut a1 = isrc.clone();
                let mut a2 = isrc.clone();
                carry_up(&mut a1[lo..hi]);
                carry_up_ref(&mut a2[lo..hi]);
                fails += (a1 != a2) as u32;
            }
            {
                let mut fa: Vec<f32> = (0..64).map(|i| ((i * 37 + rep as usize) % 101) as f32 * 0.31 - 12.0).collect();
                let fb: Vec<f32> = (0..64).map(|i| ((i * 11 + 5) % 89) as f32 * 0.17 - 7.0).collect();
                if rep % 7 == 0 {
                    fa[(rep as usize) % 64] = f32::NAN;
                }
                if rep % 11 == 0 {
                    fa[(rep as usize * 3) % 64] = f32::INFINITY;
                }
                fails += (dot_lanes(&fa[..n], &fb).to_bits() != dot_lanes_ref(&fa[..n], &fb).to_bits()) as u32;
                let lim = -((rep % 50) as f32) * 3.0;
                let (s1, r1) = diff_lanes(&fa[..n], &fb, lim);
                let (s2, r2) = diff_lanes_ref(&fa[..n], &fb, lim);
                fails += (s1.to_bits() != s2.to_bits() || r1 != r2) as u32;
            }
            {
                let a: Vec<u8> = (0..64u32).map(|i| (i * 37 + rep) as u8).collect();
                let b: Vec<u8> = (0..64u32).map(|i| (i * 11 + 5) as u8).collect();
                let mut o1 = vec![7u8; 64];
                let mut o2 = vec![7u8; 64];
                up_defilter(&a[..n], &b[1..n.max(1)], &mut o1[2..]);
                up_defilter_ref(&a[..n], &b[1..n.max(1)], &mut o2[2..]);
                fails += (o1 != o2) as u32;
            }
            // overlapping streams inside one buffer
            for shift in -9i32..=9 {
                let base = 12usize;
                let mut b1 = src.clone();
                let mut b2 = src.clone();
                unsafe {
                    let s1 = b1.as_ptr().add(base);
                    let d1 = b1.as_mut_ptr().add((base as i32 + shift) as usize);
                    stream(d1, s1, n);
                    let s2 = b2.as_ptr().add(base);
                    let d2 = b2.as_mut_ptr().add((base as i32 + shift) as usize);
                    // the reference is the same loop in element order
                    for i in 0..n {
                        let v = black_box(*s2.add(i) * 2.0);
                        *d2.add(i) = v + 1.0;
                    }
                }
                fails += (bits(&b1) != bits(&b2)) as u32;
            }
            {
                // zeros of both signs, equal magnitudes, infinities and NaN among the lanes
                let special = [0.0f32, -0.0, 1.0, -1.0, f32::INFINITY, f32::NEG_INFINITY, f32::NAN, 0.5];
                let mut t = [[0.0f32; 8]; 3];
                for (k, row) in t.iter_mut().enumerate() {
                    for (l, v) in row.iter_mut().enumerate() {
                        let w = (rep as usize).wrapping_mul(31) + n * 7 + k * 13 + l * 5;
                        *v = if w % 5 == 0 { special[(w / 5) % 8] } else { src[w % 64] };
                    }
                }
                let p = [special[n % 8] * (rep % 3) as f32, src[(rep as usize + n) % 64]];
                let r = pick_lanes_ref(&t, p);
                fails += (bits(&pick_lanes(&t, p)) != bits(&r)) as u32;
                let mut w = 0.0f32;
                for &s in &r[..n % 9] {
                    w += s;
                }
                fails += (pick_sum(&t, p, n % 9).to_bits() != w.to_bits()) as u32;
            }
            for k in 0..10 {
                fails += (slot_ahead(&src, k, n).to_bits() != slot_ahead_ref(&src, k, n).to_bits()) as u32;
            }
            let mut d = vec![0.0f32; 64];
            let mut c = vec![0.0f32; 64];
            let mut e = vec![0.0f32; 64];
            unsafe {
                stream(d.as_mut_ptr(), src.as_ptr(), n);
                count_down(c.as_mut_ptr(), src.as_ptr(), n);
                stream_ref(e.as_mut_ptr(), src.as_ptr(), n);
            }
            fails += (bits(&d) != bits(&e)) as u32 + (bits(&c) != bits(&e)) as u32;
        }
    }
    println!("| fails {}", fails);
    assert_eq!(fails, 0);
}

macro_rules! dot_chunks {
    ($name:ident, $ty:ty) => {
        #[inline(never)]
        fn $name<const N: usize>(a: &[$ty], b: &[$ty]) -> [$ty; N] {
            let mut acc = [-0.0; N];
            for (a, b) in a.chunks_exact(N).zip(b.chunks_exact(N)) {
                for i in 0..N {
                    acc[i] += a[i] * b[i];
                }
            }
            acc
        }
    };
}
dot_chunks!(dot_f32, f32);
dot_chunks!(dot_f64, f64);

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[inline(never)]
fn dot_stride8(a: &[f32], b: &[f32]) -> [f32; 8] {
    #[cfg(target_arch = "aarch64")]
    use core::arch::aarch64::{vaddq_f32 as add, vdupq_n_f32 as splat, vld1q_f32 as load, vmulq_f32 as mul, vst1q_f32 as store};
    #[cfg(target_arch = "x86_64")]
    use core::arch::x86_64::{_mm_add_ps as add, _mm_set1_ps as splat, _mm_loadu_ps as load, _mm_mul_ps as mul, _mm_storeu_ps as store};
    let len = a.len().min(b.len());
    unsafe {
        let (mut lo, mut hi) = (splat(-0.0), splat(-0.0));
        let mut i = 0;
        while i + 8 <= len {
            lo = add(lo, mul(load(a.as_ptr().add(i)), load(b.as_ptr().add(i))));
            hi = add(hi, mul(load(a.as_ptr().add(i + 4)), load(b.as_ptr().add(i + 4))));
            i += 8;
        }
        let mut acc = [0.0; 8];
        store(acc.as_mut_ptr(), lo);
        store(acc.as_mut_ptr().add(4), hi);
        acc
    }
}

#[inline(never)]
fn shifted_pair(x: u64) -> (u64, u64) {
    (x << 2, x.wrapping_add(4) << 2)
}

#[inline(never)]
fn stepped_tail(mut i: u64, end: u64) -> u64 {
    let mut count = 0;
    loop {
        count += 1;
        i = i.wrapping_add(8);
        if i > end { return count; }
    }
}

#[inline(never)]
fn escaped_lanes(input: &[f32]) -> [f32; 8] {
    let mut acc = [0.0; 8];
    for chunk in input.chunks_exact(8) {
        for i in 0..8 { acc[i] += chunk[i]; }
        black_box(&mut acc)[0] += 3.0;
    }
    acc
}

#[test]
fn fixed_lane_dot_bits() {
    let x = black_box(u64::MAX - 2);
    assert_eq!(shifted_pair(x), (u64::MAX - 11, 4));
    assert_eq!(stepped_tail(black_box(u64::MAX - 3), 16), 3);
    assert_eq!(stepped_tail(black_box(0), 32), 5);
    assert_eq!(escaped_lanes(black_box(&[2.0; 16])), [10.0, 4.0, 4.0, 4.0, 4.0, 4.0, 4.0, 4.0]);
    let mut a = [0.0f32; 66];
    let mut b = [0.0f32; 66];
    let mut ad = [0.0f64; 66];
    let mut bd = [0.0f64; 66];
    for i in 0..66 {
        let t = (i as f64 - 33.0) / 7.0;
        let scale = if i % 3 == 0 { -2.0 } else { 1.0 };
        a[i] = [t as f32, -0.0, f32::from_bits(1), f32::MAX, f32::NAN, t as f32, -1.0, 0.5][i % 8];
        ad[i] = [t, -0.0, f64::from_bits(1), f64::MAX, f64::NAN, t, -1.0, 0.5][i % 8];
        // Keep the sign of an overflowing lane stable across chunks.
        b[i] = if i % 8 == 4 { 2.0 } else { scale as f32 };
        bd[i] = b[i] as f64;
    }
    for n in [0, 1, 7, 8, 9, 15, 16, 65] {
        let first = &a[..n];
        let second = &b[1..];
        let mut four = [-0.0f32; 4];
        let mut eight = [-0.0f32; 8];
        let mut double = [-0.0f64; 4];
        for i in 0..n / 4 * 4 {
            four[i % 4] += black_box(first[i] * second[i]);
            double[i % 4] += black_box(ad[i] * bd[i + 1]);
            if i < n / 8 * 8 { eight[i % 8] += black_box(first[i] * second[i]); }
        }
        let p = dot_f32::<4>(first, second).map(f32::to_bits);
        let q = dot_f32::<8>(first, second).map(f32::to_bits);
        let r = dot_f64::<4>(&ad[..n], &bd[1..]).map(f64::to_bits);
        assert_eq!(p, four.map(f32::to_bits), "f32x4, length {n}");
        assert_eq!(q, eight.map(f32::to_bits), "f32x8, length {n}");
        assert_eq!(r, double.map(f64::to_bits), "f64x4, length {n}");
        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        assert_eq!(dot_stride8(first, second).map(f32::to_bits), q, "intrinsic, length {n}");
        println!("| dot {n} {p:x?} {q:x?} {r:x?}");
    }
}

#[inline(never)]
fn zip_copy<T: Copy>(dst: &mut [T], src: &[T]) {
    for (d, s) in dst.iter_mut().zip(src) { *d = *s; }
}

#[test]
fn paired_stream_tails() {
    let src: Vec<f32> = (0..69).map(|i| (i as f32 - 22.0) * 0.125).collect();
    let words: Vec<_> = src.iter().map(|x| x.to_bits()).collect();
    let wide: Vec<_> = words.iter().map(|&w| (u64::from(w) << 32) + u64::from(!w)).collect();
    let doubles: Vec<_> = src.iter().map(|&x| f64::from(x)).collect();
    for n in 0..=65 {
        let mut actual = [7.0; 69];
        let mut expected = actual;
        mul_add(&mut actual[1..1+n], &src[2..2+n], 1.25);
        mul_add_ref(&mut expected[1..1+n], &src[2..2+n], 1.25);
        assert_eq!(actual, expected);
        let mut copied = [0xdeadbeef; 69];
        let mut reference = copied;
        zip_copy(&mut copied[2..], &words[1..1+n]);
        reference[2..2+n].copy_from_slice(&words[1..1+n]);
        assert_eq!(copied, reference);
        let mut wide_copy = [u64::MAX; 69];
        zip_copy(&mut wide_copy[1..], &wide[2..2+n]);
        assert_eq!(&wide_copy[1..1+n], &wide[2..2+n]);
        assert_eq!(wide_copy[n+1], u64::MAX);
        let mut sums = [7.0f64; 69];
        for (a, b) in sums[1..1+n].iter_mut().zip(&doubles[2..]) { *a += *b; }
        for i in 0..n { assert_eq!(sums[i+1].to_bits(), (7.0 + doubles[i+2]).to_bits()); }
    }
}

#[inline(never)]
fn grid_f64(out: &mut [f64], n: usize, bias: f64) {
    for i in 0..n {
        let x = i as f64 + bias;
        out[i] = x.abs().sqrt().max(x).min(bias);
    }
}

#[inline(never)]
fn grid_f32(out: &mut [f32], n: usize, bias: f32) {
    for i in 0..n {
        let x = i as f32 + bias;
        out[i] = x.abs().sqrt().max(x).min(bias);
    }
}

#[inline(never)]
fn grid_indices_f64(mut dst: &mut [f64], mut i: u64, end: u64) {
    while i < end {
        let Some((first, rest)) = dst.split_first_mut() else { break };
        *first = i.wrapping_add(3) as f64;
        dst = rest;
        i += 1;
    }
}

#[inline(never)]
fn grid_indices_f32<const SIGNED: bool>(mut dst: &mut [f32], mut i: u64, end: u64) {
    while i < end {
        let Some((first, rest)) = dst.split_first_mut() else { break };
        *first = if SIGNED { (i as i64) as f32 } else { i.wrapping_add(3) as f32 };
        dst = rest;
        i += 1;
    }
}

#[test]
fn load_free_grid_tails() {
    let mut hash = 0u64;
    for n in [0, 1, 2, 3, 25] {
        for b in [0.0f64, -0.0, 1.5, f64::from_bits(1), f64::INFINITY, f64::NEG_INFINITY, f64::NAN] {
            let a = if b.to_bits() == 1 { f32::from_bits(1) } else { b as f32 };
            let mut doubles = [13.0; 26];
            let mut singles = [13.0; 26];
            grid_f64(&mut doubles, n, black_box(b));
            grid_f32(&mut singles, n, black_box(a));
            for i in 0..26 {
                let x = black_box(i as f64) + b;
                let y = black_box(i as f32) + a;
                let d = if i < n { x.abs().sqrt().max(x).min(b) } else { 13.0 };
                let s = if i < n { y.abs().sqrt().max(y).min(a) } else { 13.0 };
                assert_eq!(doubles[i].to_bits(), d.to_bits());
                assert_eq!(singles[i].to_bits(), s.to_bits());
                hash = hash.rotate_left(9) ^ doubles[i].to_bits() ^ singles[i].to_bits() as u64;
            }
        }
    }
    for start in [0, (1 << 24) - 8, (1 << 24) + 1, (1 << 52) - 8,
        (1 << 53) - 8, (1 << 53) + 1, i64::MAX as u64 - 8, u64::MAX - 25] {
        let mut d = [0.0; 25];
        let mut s = [0.0; 25];
        grid_indices_f64(&mut d, black_box(start), start + 25);
        let mut signed = [0.0; 25];
        grid_indices_f32::<false>(&mut s, black_box(start), start + 25);
        grid_indices_f32::<true>(&mut signed, black_box(start), start + 25);
        for j in 0..25 {
            let i = black_box(start + j as u64);
            assert_eq!(d[j].to_bits(), (i.wrapping_add(3) as f64).to_bits());
            assert_eq!(s[j].to_bits(), (i.wrapping_add(3) as f32).to_bits());
            assert_eq!(signed[j].to_bits(), ((i as i64) as f32).to_bits());
            hash = hash.rotate_left(9) ^ d[j].to_bits() ^ u64::from(s[j].to_bits());
        }
    }
    println!("grid {hash:016x}");
}
