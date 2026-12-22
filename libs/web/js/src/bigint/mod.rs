//! Arbitrary-precision integers: the arithmetic behind the BigInt type
//! (ECMA-262 §6.1.6.2). Sign and magnitude, with the magnitude in base 2^32,
//! least significant limb first. Nothing here knows the VM.

mod muldiv;

use std::cmp::Ordering;

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct JsBigInt {
    neg: bool,
    /// Invariant: no leading zero limb (`mag.last() != Some(&0)`); zero is
    /// `{ neg: false, mag: [] }`.
    mag: Vec<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BigIntError {
    DivisionByZero,
    NegativeExponent,
    TooLarge,
}

/// The longest BigInt an operation may produce.
pub const MAX_BIGINT_BITS: u64 = 1 << 30;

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

fn shl_mag(mag: &[u32], n: u64) -> Vec<u32> {
    let (limbs, bits) = ((n / 32) as usize, (n % 32) as u32);
    let mut out = vec![0u32; limbs];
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

fn shr_mag(mag: &[u32], n: u64) -> Vec<u32> {
    let (limbs, bits) = ((n / 32) as usize, (n % 32) as u32);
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

impl JsBigInt {
    pub(crate) fn from_parts(neg: bool, mut mag: Vec<u32>) -> Self {
        trim(&mut mag);
        JsBigInt { neg: neg && !mag.is_empty(), mag }
    }

    /// Unsigned little-endian magnitude for structured serialization.
    pub fn magnitude_le(&self) -> Vec<u8> {
        let mut bytes: Vec<_> = self.mag.iter().flat_map(|limb| limb.to_le_bytes()).collect();
        bytes.truncate((self.bit_len() as usize).div_ceil(8));
        bytes
    }

    pub fn from_magnitude_le(neg: bool, bytes: &[u8]) -> Self {
        let limbs = bytes.chunks(4).map(|chunk| {
            let mut limb = [0; 4];
            limb[..chunk.len()].copy_from_slice(chunk);
            u32::from_le_bytes(limb)
        }).collect();
        Self::from_parts(neg, limbs)
    }

    pub fn from_i64(v: i64) -> Self {
        let m = v.unsigned_abs();
        Self::from_parts(v < 0, vec![m as u32, (m >> 32) as u32])
    }

    pub fn from_u64(v: u64) -> Self {
        Self::from_parts(false, vec![v as u32, (v >> 32) as u32])
    }

    pub fn from_i128(v: i128) -> Self {
        let m = v.unsigned_abs();
        Self::from_parts(
            v < 0,
            vec![m as u32, (m >> 32) as u32, (m >> 64) as u32, (m >> 96) as u32],
        )
    }

    pub fn to_i128(&self) -> Option<i128> {
        if self.mag.len() > 4 {
            return None;
        }
        let mut m = 0u128;
        for (i, &limb) in self.mag.iter().enumerate() {
            m |= (limb as u128) << (i * 32);
        }
        if self.neg {
            if m == (i128::MAX as u128) + 1 {
                Some(i128::MIN)
            } else if m <= i128::MAX as u128 {
                Some(-(m as i128))
            } else {
                None
            }
        } else if m <= i128::MAX as u128 {
            Some(m as i128)
        } else {
            None
        }
    }

    /// The BigInt of a finite integral double, exactly; `None` otherwise.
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
        let mag = if shift >= 0 { shl_mag(&mag, shift as u64) } else { shr_mag(&mag, (-shift) as u64) };
        Some(Self::from_parts(n < 0.0, mag))
    }

    /// The nearest double (ties to even); `±Infinity` from 2^1024 on.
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
            let whole = (shift / 32) as usize;
            let partial = self.mag[whole] & ((1u32 << (shift % 32)) - 1);
            if partial != 0 || self.mag[..whole].iter().any(|&x| x != 0) {
                top |= 1;
            }
            top as f64 * 2f64.powi(shift as i32)
        };
        if self.neg { -magnitude } else { magnitude }
    }

    fn low_u64(&self) -> u64 {
        self.mag.first().copied().unwrap_or(0) as u64 | ((self.mag.get(1).copied().unwrap_or(0) as u64) << 32)
    }

    /// The value modulo 2^64, as a signed integer.
    pub fn to_i64_wrapping(&self) -> i64 {
        self.to_u64_wrapping() as i64
    }

    /// The value modulo 2^64.
    pub fn to_u64_wrapping(&self) -> u64 {
        if self.neg { self.low_u64().wrapping_neg() } else { self.low_u64() }
    }

    pub fn is_zero(&self) -> bool {
        self.mag.is_empty()
    }

    pub fn is_negative(&self) -> bool {
        self.neg
    }

    /// Bits in the magnitude; 0 for zero.
    pub fn bit_len(&self) -> u64 {
        match self.mag.last() {
            Some(top) => self.mag.len() as u64 * 32 - top.leading_zeros() as u64,
            None => 0,
        }
    }

    /// Heap bytes the limbs take (for allocation accounting).
    pub fn byte_size(&self) -> usize {
        self.mag.len() * 4
    }

    /// Limbs in the magnitude: the `n` of the cost formulas.
    pub fn limbs(&self) -> usize {
        self.mag.len()
    }

    /// The magnitude, least significant limb first (`from_parts` inverts it).
    pub(crate) fn magnitude(&self) -> &[u32] {
        &self.mag
    }

    pub fn neg(&self) -> Self {
        Self::from_parts(!self.neg, self.mag.clone())
    }

    fn add_signed(&self, o: &Self, o_neg: bool) -> Self {
        if self.neg == o_neg {
            return Self::from_parts(self.neg, add_mag(&self.mag, &o.mag));
        }
        match cmp_mag(&self.mag, &o.mag) {
            Ordering::Less => Self::from_parts(o_neg, sub_mag(&o.mag, &self.mag)),
            _ => Self::from_parts(self.neg, sub_mag(&self.mag, &o.mag)),
        }
    }

    pub fn add(&self, o: &Self) -> Self {
        self.add_signed(o, o.neg)
    }

    pub fn sub(&self, o: &Self) -> Self {
        self.add_signed(o, !o.neg)
    }

    pub fn cmp(&self, o: &Self) -> Ordering {
        match (self.neg, o.neg) {
            (false, true) => Ordering::Greater,
            (true, false) => Ordering::Less,
            (false, false) => cmp_mag(&self.mag, &o.mag),
            (true, true) => cmp_mag(&o.mag, &self.mag),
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

    /// Two's complement in `limbs` limbs (enough to hold the sign bit).
    fn to_twos(&self, limbs: usize) -> Vec<u32> {
        let mut out = self.mag.clone();
        out.resize(limbs, 0);
        if self.neg {
            let mut carry = true;
            for x in &mut out {
                let (v, c) = (!*x).overflowing_add(u32::from(carry));
                *x = v;
                carry = c;
            }
        }
        out
    }

    fn from_twos(mut limbs: Vec<u32>) -> Self {
        let neg = limbs.last().is_some_and(|&top| top >> 31 != 0);
        if neg {
            let mut carry = true;
            for x in &mut limbs {
                let (v, c) = (!*x).overflowing_add(u32::from(carry));
                *x = v;
                carry = c;
            }
        }
        Self::from_parts(neg, limbs)
    }

    fn bitwise(&self, o: &Self, f: fn(u32, u32) -> u32) -> Self {
        let limbs = self.mag.len().max(o.mag.len()) + 1;
        let (a, b) = (self.to_twos(limbs), o.to_twos(limbs));
        Self::from_twos(a.iter().zip(&b).map(|(&x, &y)| f(x, y)).collect())
    }

    pub fn bit_and(&self, o: &Self) -> Self {
        self.bitwise(o, |x, y| x & y)
    }

    pub fn bit_or(&self, o: &Self) -> Self {
        self.bitwise(o, |x, y| x | y)
    }

    pub fn bit_xor(&self, o: &Self) -> Self {
        self.bitwise(o, |x, y| x ^ y)
    }

    /// `~x`, which is `-x - 1`.
    pub fn bit_not(&self) -> Self {
        self.add(&Self::from_u64(1)).neg()
    }

    pub fn shl(&self, n: u64) -> Result<Self, BigIntError> {
        if self.is_zero() {
            return Ok(Self::default());
        }
        if self.bit_len().saturating_add(n) > MAX_BIGINT_BITS {
            return Err(BigIntError::TooLarge);
        }
        Ok(Self::from_parts(self.neg, shl_mag(&self.mag, n)))
    }

    /// Arithmetic shift right: rounds towards negative infinity.
    pub fn shr(&self, n: u64) -> Self {
        if !self.neg {
            return Self::from_parts(false, shr_mag(&self.mag, n));
        }
        // floor(-m / 2^n) is -(((m - 1) >> n) + 1).
        let less_one = sub_mag(&self.mag, &[1]);
        Self::from_parts(true, add_mag(&shr_mag(&less_one, n), &[1]))
    }

    fn low_bits(&self, bits: u64) -> Vec<u32> {
        let whole = (bits / 32) as usize;
        let mut out: Vec<u32> = self.mag.iter().take(whole + 1).copied().collect();
        if let Some(top) = out.get_mut(whole) {
            *top &= (1u32 << (bits % 32)) - 1;
        }
        trim(&mut out);
        out
    }

    /// The value modulo 2^bits (`BigInt.asUintN`).
    pub fn as_uint_n(&self, bits: u64) -> Result<Self, BigIntError> {
        if !self.neg && bits >= self.bit_len() {
            return Ok(self.clone());
        }
        let low = self.low_bits(bits);
        if !self.neg || low.is_empty() {
            return Ok(Self::from_parts(false, low));
        }
        if bits > MAX_BIGINT_BITS {
            return Err(BigIntError::TooLarge);
        }
        Ok(Self::from_parts(false, sub_mag(&shl_mag(&[1], bits), &low)))
    }

    /// The value wrapped into `-2^(bits-1) .. 2^(bits-1)` (`BigInt.asIntN`).
    pub fn as_int_n(&self, bits: u64) -> Result<Self, BigIntError> {
        if bits == 0 {
            return Ok(Self::default());
        }
        if bits > self.bit_len() {
            return Ok(self.clone());
        }
        let wrapped = self.as_uint_n(bits)?;
        if wrapped.bit_len() == bits {
            return Ok(Self::from_parts(true, sub_mag(&shl_mag(&[1], bits), &wrapped.mag)));
        }
        Ok(wrapped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn big(s: &str) -> JsBigInt {
        JsBigInt::parse_string(s).unwrap_or_else(|| panic!("bad BigInt text {s}"))
    }

    /// A deterministic stream of limbs that favours the boundary patterns.
    fn limbs(seed: &mut u64, count: usize) -> JsBigInt {
        let mag = (0..count)
            .map(|_| {
                *seed ^= *seed << 13;
                *seed ^= *seed >> 7;
                *seed ^= *seed << 17;
                match *seed % 5 {
                    0 => 0,
                    1 => u32::MAX,
                    2 => 0x8000_0000,
                    _ => (*seed >> 16) as u32,
                }
            })
            .collect();
        JsBigInt::from_parts(*seed & 1 == 0, mag)
    }

    #[test]
    fn add_sub_carry_borrow() {
        let two64 = big("18446744073709551616");
        assert_eq!(JsBigInt::from_u64(u64::MAX).add(&JsBigInt::from_u64(1)), two64, "carry out of two limbs");
        assert_eq!(two64.sub(&JsBigInt::from_u64(1)), JsBigInt::from_u64(u64::MAX), "borrow across two limbs");
        assert_eq!(JsBigInt::from_i64(5).sub(&JsBigInt::from_i64(7)), JsBigInt::from_i64(-2), "sign flips");
        assert_eq!(JsBigInt::from_i64(-5).add(&JsBigInt::from_i64(5)), JsBigInt::default(), "zero is canonical");
        assert!(!JsBigInt::from_i64(0).neg().is_negative(), "there is no negative zero");
        assert_eq!(big("-3").cmp(&big("2")), Ordering::Less);
        assert_eq!(big("-3").cmp(&big("-20")), Ordering::Greater);
        assert_eq!(two64.cmp(&JsBigInt::from_u64(u64::MAX)), Ordering::Greater);
        assert_eq!(two64.bit_len(), 65);
        assert_eq!(two64.to_u64_wrapping(), 0);
        assert_eq!(big("-1").to_u64_wrapping(), u64::MAX);
        assert_eq!(big("9223372036854775808").to_i64_wrapping(), i64::MIN);
    }

    #[test]
    fn mul_div_roundtrip() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        for round in 0..200 {
            let a = limbs(&mut seed, 1 + round % 7);
            let b = limbs(&mut seed, 1 + round % 4);
            if b.is_zero() {
                continue;
            }
            let (q, r) = a.div_rem(&b).unwrap();
            assert_eq!(q.mul(&b).unwrap().add(&r), a, "q*b + r == a for {a:?} / {b:?}");
            assert!(cmp_mag(&r.mag, &b.mag) == Ordering::Less, "|r| < |b|");
            assert!(r.is_zero() || r.is_negative() == a.is_negative(), "the remainder takes the dividend's sign");
            let p = a.mul(&b).unwrap();
            assert_eq!(p.div_rem(&b).unwrap(), (a.clone(), JsBigInt::default()), "(a*b)/b == a");
        }
        assert_eq!(big("-7").div_rem(&big("2")).unwrap(), (big("-3"), big("-1")), "division truncates");
        assert_eq!(big("7").div_rem(&big("-2")).unwrap(), (big("-3"), big("1")));
        assert_eq!(big("1").div_rem(&big("0")), Err(BigIntError::DivisionByZero));
        assert_eq!(big("2").pow(&big("64")).unwrap(), big("18446744073709551616"));
        assert_eq!(big("-2").pow(&big("3")).unwrap(), big("-8"));
        assert_eq!(big("0").pow(&big("0")).unwrap(), big("1"));
        assert_eq!(big("2").pow(&big("-1")), Err(BigIntError::NegativeExponent));
        assert_eq!(big("2").pow(&big("4294967296")), Err(BigIntError::TooLarge));
        assert_eq!(big("-1").pow(&big("4294967297")).unwrap(), big("-1"), "a unit base never grows");
    }

    #[test]
    fn div_rem_knuth_add_back() {
        // The classic operands whose quotient digit estimate is one too
        // large, so step D6 adds the divisor back.
        let a = JsBigInt::from_parts(false, vec![0, 0xFFFF_FFFE, 0x8000_0000]);
        let b = JsBigInt::from_parts(false, vec![0xFFFF_FFFF, 0x8000_0000]);
        let (q, r) = a.div_rem(&b).unwrap();
        assert_eq!(q, JsBigInt::from_parts(false, vec![0xFFFF_FFFF]));
        assert_eq!(r, JsBigInt::from_parts(false, vec![0xFFFF_FFFF, 0x7FFF_FFFF]));
        assert_eq!(q.mul(&b).unwrap().add(&r), a);
        let a = JsBigInt::from_parts(false, vec![3, 0, 0x8000_0000]);
        let b = JsBigInt::from_parts(false, vec![1, 0, 0x2000_0000]);
        assert_eq!(a.div_rem(&b).unwrap(), (big("3"), JsBigInt::from_parts(false, vec![0, 0, 0x2000_0000])));
        let n = big("2").pow(&big("200")).unwrap().sub(&big("1"));
        let d = big("2").pow(&big("100")).unwrap().add(&big("1"));
        assert_eq!(n.div_rem(&d).unwrap(), (big("2").pow(&big("100")).unwrap().sub(&big("1")), JsBigInt::default()));
    }

    #[test]
    fn bitwise_twos_complement() {
        assert_eq!(big("-5").bit_and(&big("3")), big("3"));
        assert_eq!(big("-5").bit_or(&big("3")), big("-5"));
        assert_eq!(big("-5").bit_xor(&big("3")), big("-8"));
        assert_eq!(big("5").bit_not(), big("-6"));
        assert_eq!(big("-1").bit_not(), big("0"));
        let wide = big("-18446744073709551616"); // -(2^64): the sign needs a limb of its own
        assert_eq!(wide.bit_and(&big("-1")), wide);
        assert_eq!(wide.bit_or(&big("1")), big("-18446744073709551615"));
        assert_eq!(wide.bit_xor(&wide), big("0"));
        assert_eq!(big("255").as_int_n(8).unwrap(), big("-1"));
        assert_eq!(big("128").as_int_n(8).unwrap(), big("-128"));
        assert_eq!(big("25").as_int_n(3).unwrap(), big("1"));
        assert_eq!(big("-25").as_int_n(3).unwrap(), big("-1"));
        assert_eq!(big("-1").as_uint_n(64).unwrap(), JsBigInt::from_u64(u64::MAX));
        assert_eq!(big("9223372036854775808").as_int_n(64).unwrap(), JsBigInt::from_i64(i64::MIN));
        assert_eq!(big("5").as_uint_n(u64::MAX).unwrap(), big("5"), "a wide enough width allocates nothing");
        assert_eq!(big("-1").as_uint_n(u64::MAX), Err(BigIntError::TooLarge));
        assert_eq!(big("7").as_uint_n(0).unwrap(), big("0"));
    }

    #[test]
    fn shift_floor_semantics() {
        assert_eq!(big("1").shl(70).unwrap(), big("1180591620717411303424"));
        assert_eq!(big("-5").shr(1), big("-3"), "a negative value rounds down");
        assert_eq!(big("-1").shr(70), big("-1"));
        assert_eq!(big("-4").shr(2), big("-1"));
        assert_eq!(big("5").shr(1), big("2"));
        assert_eq!(big("5").shr(64), big("0"));
        assert_eq!(big("-3").shl(33).unwrap(), big("-25769803776"));
        assert_eq!(big("0").shl(u64::MAX).unwrap(), big("0"));
        assert_eq!(big("1").shl(MAX_BIGINT_BITS), Err(BigIntError::TooLarge));
        assert_eq!(big("1").shl(64).unwrap().shr(64), big("1"), "whole-limb shifts");
    }

    #[test]
    fn radix_roundtrip() {
        let mut seed = 0xD1B5_4A32_D192_ED03u64;
        for round in 0..60 {
            let a = limbs(&mut seed, 1 + round % 6);
            for radix in [2, 3, 8, 10, 16, 36] {
                let text = a.to_string_radix(radix);
                let digits = text.strip_prefix('-').unwrap_or(&text);
                let mut back = JsBigInt::default();
                for d in digits.chars() {
                    let step = back.mul(&JsBigInt::from_u64(radix as u64)).unwrap();
                    back = step.add(&JsBigInt::from_u64(d.to_digit(radix).expect("digit") as u64));
                }
                assert_eq!(JsBigInt::from_parts(text.starts_with('-'), back.mag), a, "radix {radix}: {text}");
            }
            assert_eq!(big(&a.to_string_radix(10)), a, "decimal parses back");
        }
        assert_eq!(big("255").to_string_radix(16), "ff");
        assert_eq!(big("-255").to_string_radix(2), "-11111111");
        assert_eq!(big("35").to_string_radix(36), "z");
        assert_eq!(big("0").to_string_radix(10), "0");
        assert_eq!(big("1267650600228229401496703205376").to_string_radix(10), "1267650600228229401496703205376");
        assert_eq!(JsBigInt::parse_literal("0x1f"), Some(big("31")));
        assert_eq!(JsBigInt::parse_literal("0o17"), Some(big("15")));
        assert_eq!(JsBigInt::parse_literal("0B101"), Some(big("5")));
        assert_eq!(JsBigInt::parse_literal("0x"), None);
        assert_eq!(JsBigInt::parse_string("  -12\n"), Some(big("-12")));
        assert_eq!(JsBigInt::parse_string(""), Some(big("0")));
        assert_eq!(JsBigInt::parse_string("0X10"), Some(big("16")));
        for bad in ["-0x1", "1n", "1.0", "1e3", "1_0", "+", "0x", "1 2", "--1"] {
            assert_eq!(JsBigInt::parse_string(bad), None, "{bad}");
        }
    }

    #[test]
    fn f64_exact_and_rounding() {
        assert_eq!(JsBigInt::from_f64(1e21).unwrap(), big("1000000000000000000000"));
        assert_eq!(JsBigInt::from_f64(-9007199254740992.0).unwrap(), big("-9007199254740992"));
        assert_eq!(JsBigInt::from_f64(-0.0).unwrap(), big("0"));
        for bad in [1.5, f64::NAN, f64::INFINITY] {
            assert_eq!(JsBigInt::from_f64(bad), None);
        }
        assert_eq!(big("9007199254740993").to_f64(), 9007199254740992.0, "a tie rounds to even");
        assert_eq!(big("9007199254740995").to_f64(), 9007199254740996.0);
        assert_eq!(big("18446744073709551617").to_f64(), 18446744073709551616.0, "65 bits: the sticky bit");
        assert_eq!(big("-36893488147419103233").to_f64(), -36893488147419103232.0);
        let two1024 = big("2").pow(&big("1024")).unwrap();
        assert_eq!(two1024.to_f64(), f64::INFINITY);
        assert_eq!(two1024.sub(&big("1")).to_f64(), f64::INFINITY, "rounds up past the largest double");
        assert_eq!(big("2").pow(&big("1023")).unwrap().to_f64(), 2f64.powi(1023));
        assert_eq!(big("1").cmp_f64(1.5), Some(Ordering::Less));
        assert_eq!(big("2").cmp_f64(1.5), Some(Ordering::Greater));
        assert_eq!(big("-1").cmp_f64(-1.5), Some(Ordering::Greater));
        assert_eq!(big("-2").cmp_f64(-1.5), Some(Ordering::Less));
        assert_eq!(big("18446744073709551616").cmp_f64(18446744073709551616.0), Some(Ordering::Equal));
        assert_eq!(big("18446744073709551617").cmp_f64(18446744073709551616.0), Some(Ordering::Greater));
        assert_eq!(big("9007199254740993").cmp_f64(9007199254740992.0), Some(Ordering::Greater));
        assert_eq!(big("0").cmp_f64(f64::NAN), None);
        assert_eq!(two1024.cmp_f64(f64::INFINITY), Some(Ordering::Less));
        assert_eq!(big("0").cmp_f64(-0.0), Some(Ordering::Equal));
    }
}
