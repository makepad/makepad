//! Arbitrary-precision signed integers. Sign and magnitude, with the
//! magnitude in base 2^32, least significant limb first.
//!
//! A value is as long as memory allows: no operation has a size limit of its
//! own, so a caller that evaluates untrusted input bounds the operands of
//! `<<` and `pow` itself.
//!
//! Division by zero panics, as it does for the primitive integers; the
//! functions whose domain is narrower than the integers return `Option`.
#![forbid(unsafe_code)]

mod muldiv;
mod number_theory;
mod ops;

pub use muldiv::ParseBigIntError;

use std::cmp::Ordering;

#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct BigInt {
    neg: bool,
    /// Invariant: no leading zero limb (`mag.last() != Some(&0)`); zero is
    /// `{ neg: false, mag: [] }`.
    mag: Vec<u32>,
}

fn trim(mag: &mut Vec<u32>) {
    while mag.last() == Some(&0) {
        mag.pop();
    }
}

fn cmp_mag(a: &[u32], b: &[u32]) -> Ordering {
    a.len().cmp(&b.len()).then_with(|| a.iter().rev().cmp(b.iter().rev()))
}

fn add_mag(a: &[u32], b: &[u32]) -> Vec<u32> {
    let (long, short) = if a.len() >= b.len() { (a, b) } else { (b, a) };
    let mut out = Vec::with_capacity(long.len() + 1);
    let mut carry = 0u64;
    for (i, &x) in long.iter().enumerate() {
        let sum = x as u64 + short.get(i).copied().unwrap_or(0) as u64 + carry;
        out.push(sum as u32);
        carry = sum >> 32;
    }
    if carry != 0 {
        out.push(carry as u32);
    }
    out
}

/// `a - b` for `a >= b`.
fn sub_mag(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(a.len());
    let mut borrow = 0i64;
    for (i, &x) in a.iter().enumerate() {
        let diff = x as i64 - b.get(i).copied().unwrap_or(0) as i64 - borrow;
        out.push(diff as u32);
        borrow = i64::from(diff < 0);
    }
    trim(&mut out);
    out
}

fn shl_mag(mag: &[u32], n: usize) -> Vec<u32> {
    let (limbs, bits) = (n / 32, (n % 32) as u32);
    let mut out = Vec::with_capacity(limbs + mag.len() + 1);
    out.resize(limbs, 0u32);
    let mut carry = 0u32;
    for &x in mag {
        out.push(if bits == 0 { x } else { (x << bits) | carry });
        carry = if bits == 0 { 0 } else { x >> (32 - bits) };
    }
    if carry != 0 {
        out.push(carry);
    }
    out
}

fn shr_mag(mag: &[u32], n: usize) -> Vec<u32> {
    let (limbs, bits) = (n / 32, (n % 32) as u32);
    let Some(rest) = mag.get(limbs..) else { return Vec::new() };
    let mut out: Vec<u32> = (0..rest.len())
        .map(|i| {
            let high = rest.get(i + 1).copied().unwrap_or(0);
            if bits == 0 { rest[i] } else { (rest[i] >> bits) | (high << (32 - bits)) }
        })
        .collect();
    trim(&mut out);
    out
}

impl BigInt {
    /// The integer with these limbs, least significant first. Leading zero
    /// limbs are dropped, and zero has no sign.
    pub fn from_parts(neg: bool, mut mag: Vec<u32>) -> Self {
        trim(&mut mag);
        BigInt { neg: neg && !mag.is_empty(), mag }
    }

    /// The magnitude's limbs, least significant first, with no leading zero
    /// limb (`from_parts` inverts it).
    #[inline]
    pub fn magnitude(&self) -> &[u32] {
        &self.mag
    }

    pub fn zero() -> Self {
        Self::default()
    }

    pub fn one() -> Self {
        Self::from_u64(1)
    }

    pub fn from_i64(v: i64) -> Self {
        let m = v.unsigned_abs();
        Self::from_parts(v < 0, vec![m as u32, (m >> 32) as u32])
    }

    pub fn from_u64(v: u64) -> Self {
        Self::from_parts(false, vec![v as u32, (v >> 32) as u32])
    }

    pub fn from_i128(v: i128) -> Self {
        let mut n = Self::from_u128(v.unsigned_abs());
        n.neg = v < 0;
        n
    }

    pub fn from_u128(v: u128) -> Self {
        Self::from_parts(false, vec![v as u32, (v >> 32) as u32, (v >> 64) as u32, (v >> 96) as u32])
    }

    pub fn to_i64(&self) -> Option<i64> {
        self.to_i128()?.try_into().ok()
    }

    pub fn to_u64(&self) -> Option<u64> {
        self.to_u128()?.try_into().ok()
    }

    pub fn to_i128(&self) -> Option<i128> {
        let m = self.magnitude_u128()?;
        if self.neg { 0i128.checked_sub_unsigned(m) } else { m.try_into().ok() }
    }

    pub fn to_u128(&self) -> Option<u128> {
        if self.neg { None } else { self.magnitude_u128() }
    }

    fn magnitude_u128(&self) -> Option<u128> {
        if self.mag.len() > 4 {
            return None;
        }
        Some(self.mag.iter().rev().fold(0, |m, &limb| (m << 32) | limb as u128))
    }

    /// The integer a finite integral double holds, exactly; `None` otherwise.
    pub fn from_f64(n: f64) -> Option<Self> {
        if !n.is_finite() || n.fract() != 0.0 {
            return None;
        }
        if n == 0.0 {
            return Some(Self::default());
        }
        let bits = n.abs().to_bits();
        let mantissa = (bits & ((1 << 52) - 1)) | (1 << 52);
        let shift = (bits >> 52) as i64 - 1075;
        let mag = Self::from_u64(mantissa).mag;
        let by = shift.unsigned_abs() as usize;
        let mag = if shift >= 0 { shl_mag(&mag, by) } else { shr_mag(&mag, by) };
        Some(Self::from_parts(n < 0.0, mag))
    }

    /// The nearest double (ties to even); infinite where that is past the
    /// largest finite double. Never NaN.
    pub fn to_f64(&self) -> f64 {
        let bits = self.bit_len();
        let magnitude = if bits <= 64 {
            self.low_u64() as f64
        } else if bits > 1024 {
            f64::INFINITY
        } else {
            // The top 64 bits, with every lower bit folded into a sticky
            // bit, round the same way the whole number does.
            let shift = bits - 64;
            let top = shr_mag(&self.mag, shift);
            let mut top = top[0] as u64 | ((top[1] as u64) << 32);
            let whole = shift / 32;
            let partial = self.mag[whole] & ((1u32 << (shift % 32)) - 1);
            if partial != 0 || self.mag[..whole].iter().any(|&x| x != 0) {
                top |= 1;
            }
            top as f64 * 2f64.powi(shift as i32)
        };
        if self.neg { -magnitude } else { magnitude }
    }

    pub(crate) fn low_u64(&self) -> u64 {
        self.mag.first().copied().unwrap_or(0) as u64 | ((self.mag.get(1).copied().unwrap_or(0) as u64) << 32)
    }

    #[inline]
    pub fn is_zero(&self) -> bool {
        self.mag.is_empty()
    }

    #[inline]
    pub fn is_negative(&self) -> bool {
        self.neg
    }

    #[inline]
    pub fn is_positive(&self) -> bool {
        !self.neg && !self.is_zero()
    }

    pub fn is_even(&self) -> bool {
        self.mag.first().is_none_or(|low| low & 1 == 0)
    }

    /// -1, 0 or 1.
    pub fn signum(&self) -> i32 {
        match (self.neg, self.is_zero()) {
            (true, _) => -1,
            (_, true) => 0,
            _ => 1,
        }
    }

    pub fn abs(&self) -> Self {
        BigInt { neg: false, mag: self.mag.clone() }
    }

    /// Bits in the magnitude; 0 for zero.
    pub fn bit_len(&self) -> usize {
        match self.mag.last() {
            // Only a magnitude of 512 MiB on a 32-bit target overflows.
            Some(top) => self.mag.len().checked_mul(32).expect("bit length exceeds usize") - top.leading_zeros() as usize,
            None => 0,
        }
    }

    /// Zero bits below the lowest set bit; 0 for zero.
    pub fn trailing_zeros(&self) -> usize {
        match self.mag.iter().position(|&limb| limb != 0) {
            Some(i) => i * 32 + self.mag[i].trailing_zeros() as usize,
            None => 0,
        }
    }

    /// Exact comparison with a double; `None` for NaN.
    pub fn cmp_f64(&self, n: f64) -> Option<Ordering> {
        if n.is_nan() {
            return None;
        }
        if n.is_infinite() {
            return Some(if n > 0.0 { Ordering::Less } else { Ordering::Greater });
        }
        // Against the integer part first; a tie is broken by the fraction.
        let whole = Self::from_f64(n.trunc())?;
        Some(self.cmp(&whole).then_with(|| 0.0f64.partial_cmp(&n.fract()).unwrap_or(Ordering::Equal)))
    }
}

#[cfg(test)]
mod tests;
