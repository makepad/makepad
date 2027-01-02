//! Number formats and rotations, without `std`.

/// The square root, correct to the last bit or one off. NaN below zero.
pub fn sqrt_f32(value: f32) -> f32 {
    if value == 0.0 || value == f32::INFINITY {
        return value;
    }
    if !(value > 0.0) {
        return f32::NAN;
    }
    // Every positive f32 is a normal f64. Halving its exponent gives a guess within 7 %, and each
    // Newton step squares the error, so four steps pass f32 precision by far.
    let value = f64::from(value);
    let mut root = f64::from_bits((value.to_bits() >> 1) + (1023 << 51));
    for _ in 0..4 {
        root = 0.5 * (root + value / root);
    }
    root as f32
}

/// Decodes an IEEE 754 binary16 number. Every one of them is exact in `f32`.
pub fn half_to_f32(half: u16) -> f32 {
    let sign = u32::from(half & 0x8000) << 16;
    let exponent = u32::from(half >> 10 & 0x1f);
    let fraction = u32::from(half & 0x3ff);
    let magnitude = match exponent {
        // Zero and subnormals count in steps of 2^-24.
        0 => (fraction as f32 / 16_777_216.0).to_bits(),
        31 => 0x7f80_0000 | fraction << 13,
        _ => (exponent + 127 - 15) << 23 | fraction << 13,
    };
    f32::from_bits(sign | magnitude)
}

/// A unit quaternion: the rotation from the sensor's frame to the world's, z up.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Quaternion {
    pub w: f32,
    pub x: f32,
    pub y: f32,
    pub z: f32,
}

/// How far the squared norm may exceed 1. Rounding to binary16 stays well inside.
const NORM_TOLERANCE: f32 = 0.01;

impl Quaternion {
    /// Restores the real part, which the chip leaves out as it is never negative. `None` if the
    /// parts are not finite or too long for a rotation.
    pub fn from_imaginary(x: f32, y: f32, z: f32) -> Option<Self> {
        let squares = x * x + y * y + z * z;
        // Also false for NaN.
        if !(squares <= 1.0 + NORM_TOLERANCE) {
            return None;
        }
        let w = sqrt_f32((1.0 - squares).max(0.0));
        let scale = 1.0 / sqrt_f32(squares + w * w);
        Some(Self { w: w * scale, x: x * scale, y: y * scale, z: z * scale })
    }
}

/// The world's down, (0, 0, -1), seen from the sensor: rotated by the inverse of `q`.
pub fn projected_gravity(q: Quaternion) -> [f32; 3] {
    let Quaternion { w, x, y, z } = q;
    [2.0 * (w * y - x * z), -2.0 * (y * z + w * x), 2.0 * (x * x + y * y) - 1.0]
}
