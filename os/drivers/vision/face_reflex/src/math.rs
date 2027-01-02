//! What `core` has no functions for.

/// e to the power of `x`, to about the last bit. Infinite above 88.7, 0 below -87.
pub fn exp_f32(x: f32) -> f32 {
    if x.is_nan() {
        return x;
    }
    if x > 88.72 {
        return f32::INFINITY;
    }
    if x < -87. {
        return 0.;
    }
    // x = n ln 2 + r with r within half a ln 2, and e^r by its series, in f64 so that only the end rounds.
    let x = f64::from(x);
    let turns = x * core::f64::consts::LOG2_E;
    let n = (turns + if turns < 0. { -0.5 } else { 0.5 }) as i32;
    let r = x - f64::from(n) * core::f64::consts::LN_2;
    let series = (1..=8).rev().fold(1., |sum, k| 1. + sum * r / f64::from(k));
    (series * f64::from_bits(((1023 + n) as u64) << 52)) as f32
}

/// The square root, and 0 for what has none.
pub fn sqrt_f32(value: f32) -> f32 {
    if !(value > 0.) || value == f32::INFINITY {
        return if value == f32::INFINITY { value } else { 0. };
    }
    // Halving the exponent gives a guess within 7 %, and each Newton step squares the error.
    let value = f64::from(value);
    let mut root = f64::from_bits((value.to_bits() >> 1) + (1023 << 51));
    for _ in 0..4 {
        root = 0.5 * (root + value / root);
    }
    root as f32
}

/// The angle of a slope, within 0.005 rad for slopes up to 1.
pub fn angle_of(slope: f32) -> f32 {
    slope / (1. + 0.28 * slope * slope)
}
