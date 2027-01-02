//! Greatest common divisors, modular powers and integer square roots.
//!
//! Costs, for operands of `n` limbs: `gcd` and `extended_gcd` are O(n²), and
//! so is `isqrt`; `mod_pow` is O(n²) for each bit of the exponent.

use super::{cmp_mag, muldiv::div_rem_mag, trim, BigInt};
use std::cmp::Ordering;

/// A cofactor of a Lehmer step stays below this, so a cofactor times a limb,
/// summed over both operands and a carry, fits an `i64`.
const COFACTOR_LIMIT: i64 = 1 << 30;

/// Bits `shift..shift + 62` of the magnitude.
fn window(mag: &[u32], shift: usize) -> i64 {
    let (limb, bits) = (shift / 32, shift % 32);
    let at = |i: usize| mag.get(limb + i).copied().unwrap_or(0) as u128;
    (((at(0) | (at(1) << 32) | (at(2) << 64)) >> bits) as u64 & ((1 << 62) - 1)) as i64
}

/// `x * a + y * b`, which is known not to be negative or longer than `a`.
fn combine(a: &[u32], b: &[u32], x: i64, y: i64) -> Vec<u32> {
    let mut carry = 0i64;
    let mut out: Vec<u32> = (0..a.len())
        .map(|i| {
            let sum = x * a[i] as i64 + y * b.get(i).copied().unwrap_or(0) as i64 + carry;
            carry = sum >> 32;
            sum as u32
        })
        .collect();
    debug_assert_eq!(carry, 0);
    trim(&mut out);
    out
}

/// Knuth, TAOCP 4.5.2, algorithm L: Euclid's quotients come from the leading
/// bits alone for as long as those decide them, and the full-length operands
/// then take all those steps in one pass.
fn gcd_mag(mut a: Vec<u32>, mut b: Vec<u32>) -> Vec<u32> {
    if cmp_mag(&a, &b) == Ordering::Less {
        std::mem::swap(&mut a, &mut b);
    }
    while b.len() > 2 {
        let top = a[a.len() - 1].leading_zeros() as usize;
        let shift = a.len() * 32 - top - 62;
        let (mut x, mut y) = (window(&a, shift), window(&b, shift));
        let (mut xa, mut xb, mut ya, mut yb) = (1i64, 0i64, 0i64, 1i64);
        while y + ya != 0 && y + yb != 0 {
            let q = (x + xa) / (y + ya);
            if q != (x + xb) / (y + yb) || q >= COFACTOR_LIMIT {
                break;
            }
            let (next_a, next_b) = (xa - q * ya, xb - q * yb);
            if next_a.abs() >= COFACTOR_LIMIT || next_b.abs() >= COFACTOR_LIMIT {
                break;
            }
            (xa, xb, ya, yb) = (ya, yb, next_a, next_b);
            (x, y) = (y, x - q * y);
        }
        (a, b) = if xb == 0 {
            // Not even one quotient was certain: one exact step.
            let r = div_rem_mag(&a, &b).1;
            (b, r)
        } else {
            (combine(&a, &b, xa, xb), combine(&a, &b, ya, yb))
        };
    }
    if b.is_empty() {
        return a;
    }
    let low = |mag: &[u32]| mag.iter().rev().fold(0u64, |m, &limb| (m << 32) | limb as u64);
    let g = gcd_u64(low(&div_rem_mag(&a, &b).1), low(&b));
    vec![g as u32, (g >> 32) as u32]
}

/// Stein's binary algorithm.
fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    if a == 0 || b == 0 {
        return a | b;
    }
    let twos = (a | b).trailing_zeros();
    a >>= a.trailing_zeros();
    while b != 0 {
        b >>= b.trailing_zeros();
        (a, b) = (a.min(b), a.abs_diff(b));
    }
    a << twos
}

impl BigInt {
    /// The greatest common divisor, never negative; `gcd(0, 0)` is 0.
    pub fn gcd(&self, other: &Self) -> Self {
        Self::from_parts(false, gcd_mag(self.mag.clone(), other.mag.clone()))
    }

    /// The least common multiple, never negative; 0 if either is 0.
    pub fn lcm(&self, other: &Self) -> Self {
        if self.is_zero() || other.is_zero() {
            return Self::zero();
        }
        (self / self.gcd(other) * other).abs()
    }

    /// `(g, x, y)` with `self * x + other * y == g`, where `g` is
    /// `self.gcd(other)`.
    pub fn extended_gcd(&self, other: &Self) -> (Self, Self, Self) {
        if other.is_zero() {
            return (self.abs(), Self::from_i64(self.signum() as i64), Self::zero());
        }
        // Euclid on the magnitudes, with r = |self| * x (mod |other|) for
        // both rows; the other cofactor follows from the identity.
        let (mut r0, mut r1) = (self.abs(), other.abs());
        let (mut x0, mut x1) = (Self::one(), Self::zero());
        while !r1.is_zero() {
            let (q, r) = r0.div_rem(&r1);
            let x = x0 - q * &x1;
            (r0, r1) = (r1, r);
            (x0, x1) = (x1, x);
        }
        let x = if self.neg { -x0 } else { x0 };
        let y = (&r0 - self * &x) / other;
        (r0, x, y)
    }

    /// `self^exp` modulo `modulus`, in `0..modulus`; `None` unless
    /// `exp >= 0` and `modulus > 0`.
    pub fn mod_pow(&self, exp: &Self, modulus: &Self) -> Option<Self> {
        if exp.is_negative() || !modulus.is_positive() {
            return None;
        }
        let base = self.rem_euclid(modulus);
        let mut acc = Self::one() % modulus;
        for i in (0..exp.bit_len()).rev() {
            acc = &acc * &acc % modulus;
            if exp.mag[i / 32] >> (i % 32) & 1 == 1 {
                acc = acc * &base % modulus;
            }
        }
        Some(acc)
    }

    /// The square root rounded down; `None` for a negative number.
    pub fn isqrt(&self) -> Option<Self> {
        if self.is_negative() {
            return None;
        }
        let bits = self.bit_len();
        if bits <= 64 {
            return Some(Self::from_u64(self.low_u64().isqrt()));
        }
        // Newton's iteration falls to the root from any start above it. The
        // root of the leading bits, rounded up, is one good to 31 bits.
        let half = (bits - 63) / 2;
        let mut root = Self::from_u64((self >> (2 * half)).low_u64().isqrt() + 1) << half;
        loop {
            let next = (&root + self / &root) >> 1;
            if next >= root {
                return Some(root);
            }
            root = next;
        }
    }
}
