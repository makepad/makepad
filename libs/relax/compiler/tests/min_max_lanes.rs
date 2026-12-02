// `f64::min` / `max` and the f32 ones over many live accumulators, NaNs (quiet and signalling)
// and both zeros included: the back end's vector forms keep every other value in its register.
// Output matches rustc.
use std::hint::black_box;

#[inline(never)]
fn fold64(v: &[[f64; 2]], rounds: u32) -> [f64; 12] {
    let mut a = [1.0f64, -1.0, 0.5, 2.0, -3.0, 4.0, 0.0, -0.0, 8.0, -9.0, 10.0, 11.0];
    for _ in 0..rounds {
        for p in v {
            for k in 0..6 {
                let (x, y) = (a[2 * k], a[2 * k + 1]);
                a[2 * k] = x.min(p[0] + k as f64).max(y.min(p[1]));
                a[2 * k + 1] = y.max(p[1] - k as f64).min(x.max(p[0]));
            }
        }
    }
    a
}

#[inline(never)]
fn fold32(v: &[[f32; 4]], rounds: u32) -> [f32; 16] {
    let mut a: [f32; 16] = std::array::from_fn(|i| i as f32 - 7.5);
    for _ in 0..rounds {
        for p in v {
            for k in 0..4 {
                for l in 0..4 {
                    let x = a[4 * k + l];
                    a[4 * k + l] = x.min(p[l] * (k as f32 + 1.0)).max(p[(l + k) % 4] - 4.0);
                }
            }
        }
    }
    a
}

fn run() {
    let odd = [1.5f64, -0.0, 0.0, f64::INFINITY, -7.25, f64::from_bits(0x7ff8_0000_0000_0001), f64::from_bits(0x7ff0_0000_0000_0001), f64::NEG_INFINITY, 3.0];
    let v: Vec<[f64; 2]> = (0..61).map(|i| [odd[i % 9], odd[(i * 5 + 3) % 9]]).collect();
    let w: Vec<[f32; 4]> = (0..61).map(|i| std::array::from_fn(|l| odd[(i * 7 + l * 2) % 9] as f32)).collect();
    let (mut h, mut g) = (0u64, 0u64);
    for r in 0..3000 {
        for x in fold64(black_box(&v), 1 + r % 3) {
            h = (h ^ if x.is_nan() { 1 } else { x.to_bits() }).wrapping_mul(0x100_0000_01b3).rotate_left(23);
        }
        for x in fold32(black_box(&w), 1 + r % 3) {
            g = (g ^ if x.is_nan() { 1 } else { x.to_bits() as u64 }).wrapping_mul(0x100_0000_01b3).rotate_left(23);
        }
    }
    println!("minmax {h:016x}");
    println!("minmax {g:016x}");
}

#[test]
fn min_max_with_the_registers_full() {
    run();
}

fn main() {
    run();
}
