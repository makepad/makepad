//! Multiplication, division, exponentiation and radix conversion.
//!
//! Costs, for operands of `n` and `m` limbs: `mul` and `div_rem` are
//! O(n·m) (schoolbook; Knuth's algorithm D), radix conversion is O(n²).

use super::{cmp_mag, shl_mag, shr_mag, trim, BigIntError, JsBigInt, MAX_BIGINT_BITS};
use std::cmp::Ordering;

fn mul_mag(a: &[u32], b: &[u32]) -> Vec<u32> {
    if a.is_empty() || b.is_empty() {
        return Vec::new();
    }
    let mut out = vec![0u32; a.len() + b.len()];
    for (i, &x) in a.iter().enumerate() {
        let mut carry = 0u64;
        for (j, &y) in b.iter().enumerate() {
            let t = x as u64 * y as u64 + out[i + j] as u64 + carry;
            out[i + j] = t as u32;
            carry = t >> 32;
        }
        out[i + b.len()] = carry as u32;
    }
    trim(&mut out);
    out
}

/// Divides in place by one limb; returns the remainder.
fn div_small(mag: &mut Vec<u32>, d: u32) -> u32 {
    let mut rem = 0u64;
    for x in mag.iter_mut().rev() {
        let cur = (rem << 32) | *x as u64;
        *x = (cur / d as u64) as u32;
        rem = cur % d as u64;
    }
    trim(mag);
    rem as u32
}

/// `mag = mag * m + add`, in place.
fn mul_add_small(mag: &mut Vec<u32>, m: u32, add: u32) {
    let mut carry = add as u64;
    for x in mag.iter_mut() {
        let t = *x as u64 * m as u64 + carry;
        *x = t as u32;
        carry = t >> 32;
    }
    if carry != 0 {
        mag.push(carry as u32);
    }
}

/// Quotient and remainder of magnitudes; `b` is not zero.
fn div_rem_mag(a: &[u32], b: &[u32]) -> (Vec<u32>, Vec<u32>) {
    if cmp_mag(a, b) == Ordering::Less {
        return (Vec::new(), a.to_vec());
    }
    if b.len() == 1 {
        let mut q = a.to_vec();
        let r = div_small(&mut q, b[0]);
        return (q, if r == 0 { Vec::new() } else { vec![r] });
    }
    // Knuth, TAOCP 4.3.1, algorithm D. D1: normalise so the divisor's top
    // limb has its high bit set; the quotient digit estimate is then at most
    // two too large.
    let shift = b[b.len() - 1].leading_zeros() as u64;
    let v = shl_mag(b, shift);
    let mut u = shl_mag(a, shift);
    u.resize(a.len() + 1, 0);
    let n = v.len();
    let mut q = vec![0u32; a.len() - n + 1];
    for j in (0..=a.len() - n).rev() {
        // D3: estimate the digit from the top two limbs.
        let top = ((u[j + n] as u64) << 32) | u[j + n - 1] as u64;
        let mut qhat = top / v[n - 1] as u64;
        let mut rhat = top % v[n - 1] as u64;
        while qhat >> 32 != 0 || qhat * v[n - 2] as u64 > ((rhat << 32) | u[j + n - 2] as u64) {
            qhat -= 1;
            rhat += v[n - 1] as u64;
            if rhat >> 32 != 0 {
                break;
            }
        }
        // D4: multiply and subtract.
        let (mut borrow, mut carry) = (0i64, 0u64);
        for i in 0..n {
            let p = qhat * v[i] as u64 + carry;
            carry = p >> 32;
            let t = u[i + j] as i64 - borrow - (p & 0xFFFF_FFFF) as i64;
            u[i + j] = t as u32;
            borrow = i64::from(t < 0);
        }
        let t = u[j + n] as i64 - borrow - carry as i64;
        u[j + n] = t as u32;
        if t < 0 {
            // D6: the estimate was one too large; add the divisor back.
            qhat -= 1;
            let mut carry = 0u64;
            for i in 0..n {
                let s = u[i + j] as u64 + v[i] as u64 + carry;
                u[i + j] = s as u32;
                carry = s >> 32;
            }
            u[j + n] = (u[j + n] as u64 + carry) as u32;
        }
        q[j] = qhat as u32;
    }
    trim(&mut q);
    u.truncate(n);
    (q, shr_mag(&u, shift))
}

/// The largest power of `radix` that fits a limb, and its exponent.
fn radix_chunk(radix: u32) -> (u32, usize) {
    let (mut power, mut digits) = (radix, 1);
    while let Some(next) = power.checked_mul(radix) {
        power = next;
        digits += 1;
    }
    (power, digits)
}

/// The magnitude of valid digits in radix `2^bits`: each digit's bits go
/// into the limbs from the least significant digit. O(n).
fn pack_digits(digits: &[u8], bits: u32) -> Vec<u32> {
    let mut mag = Vec::with_capacity(digits.len() * bits as usize / 32 + 1);
    let (mut acc, mut filled) = (0u64, 0u32);
    for &b in digits.iter().rev() {
        acc |= ((b as char).to_digit(16).unwrap_or(0) as u64) << filled;
        filled += bits;
        if filled >= 32 {
            mag.push(acc as u32);
            acc >>= 32;
            filled -= 32;
        }
    }
    mag.push(acc as u32);
    trim(&mut mag);
    mag
}

/// The magnitude `digits` spell in `radix`; `None` on an empty or invalid
/// digit string.
fn parse_digits(digits: &str, radix: u32) -> Option<Vec<u32>> {
    if digits.is_empty() || !digits.bytes().all(|b| (b as char).to_digit(radix).is_some()) {
        return None;
    }
    if let 2 | 8 | 16 = radix {
        return Some(pack_digits(digits.as_bytes(), radix.trailing_zeros()));
    }
    let (_, per_chunk) = radix_chunk(radix);
    let mut mag = Vec::new();
    for chunk in digits.as_bytes().chunks(per_chunk) {
        let (mut value, mut scale) = (0u32, 1u32);
        for &b in chunk {
            value = value * radix + (b as char).to_digit(radix)?;
            scale *= radix;
        }
        mul_add_small(&mut mag, scale, value);
    }
    trim(&mut mag);
    Some(mag)
}

impl JsBigInt {
    /// A decimal literal with more digits converts at run time, under fuel.
    pub const EAGER_DECIMAL_DIGITS: usize = 1024;

    pub fn mul(&self, o: &Self) -> Result<Self, BigIntError> {
        if self.is_zero() || o.is_zero() {
            return Ok(Self::default());
        }
        if self.bit_len() + o.bit_len() > MAX_BIGINT_BITS + 1 {
            return Err(BigIntError::TooLarge);
        }
        Ok(Self::from_parts(self.neg != o.neg, mul_mag(&self.mag, &o.mag)))
    }

    /// The quotient truncates towards zero; the remainder takes the
    /// dividend's sign.
    pub fn div_rem(&self, o: &Self) -> Result<(Self, Self), BigIntError> {
        if o.is_zero() {
            return Err(BigIntError::DivisionByZero);
        }
        let (q, r) = div_rem_mag(&self.mag, &o.mag);
        Ok((Self::from_parts(self.neg != o.neg, q), Self::from_parts(self.neg, r)))
    }

    /// Square and multiply. The result's length is estimated first, so an
    /// impossible power fails before any work.
    pub fn pow(&self, e: &Self) -> Result<Self, BigIntError> {
        if e.is_negative() {
            return Err(BigIntError::NegativeExponent);
        }
        if e.is_zero() {
            return Ok(Self::from_u64(1));
        }
        if self.bit_len() <= 1 {
            // 0, 1 and -1 never grow.
            let odd = e.mag[0] & 1 == 1;
            return Ok(Self::from_parts(self.neg && odd, self.mag.clone()));
        }
        if e.bit_len() > 32 || self.bit_len() * e.low_u64() > MAX_BIGINT_BITS {
            return Err(BigIntError::TooLarge);
        }
        let mut exp = e.low_u64();
        let mut base = self.mag.clone();
        let mut acc = vec![1u32];
        loop {
            if exp & 1 == 1 {
                acc = mul_mag(&acc, &base);
            }
            exp >>= 1;
            if exp == 0 {
                break;
            }
            base = mul_mag(&base, &base);
        }
        Ok(Self::from_parts(self.neg && e.mag[0] & 1 == 1, acc))
    }

    /// Digits in `radix` (2..=36), lower case, with a leading `-`.
    pub fn to_string_radix(&self, radix: u32) -> String {
        if self.is_zero() {
            return "0".into();
        }
        let (chunk, per_chunk) = radix_chunk(radix);
        let mut mag = self.mag.clone();
        // Least significant digit first; reversed at the end.
        let mut out = Vec::new();
        while !mag.is_empty() {
            let mut rem = div_small(&mut mag, chunk);
            for _ in 0..per_chunk {
                out.push(char::from_digit(rem % radix, radix).unwrap_or('0') as u8);
                rem /= radix;
                if rem == 0 && mag.is_empty() {
                    break;
                }
            }
        }
        if self.neg {
            out.push(b'-');
        }
        out.reverse();
        String::from_utf8(out).unwrap_or_default()
    }

    /// A numeric literal's text without its `n` suffix and separators:
    /// decimal, or `0x`/`0o`/`0b` digits.
    pub fn parse_literal(src: &str) -> Option<Self> {
        let radix = match src.as_bytes().get(..2) {
            Some(b"0x" | b"0X") => 16,
            Some(b"0o" | b"0O") => 8,
            Some(b"0b" | b"0B") => 2,
            _ => 10,
        };
        let digits = if radix == 10 { src } else { &src[2..] };
        Some(Self::from_parts(false, parse_digits(digits, radix)?))
    }

    /// `StringToBigInt` (ECMA-262 §7.1.14): white space is trimmed, the
    /// empty string is zero, and only a decimal may carry a sign.
    pub fn parse_string(s: &str) -> Option<Self> {
        let t = s.trim_matches(crate::value::is_js_whitespace);
        if t.is_empty() {
            return Some(Self::default());
        }
        if matches!(t.as_bytes().get(..2), Some(b"0x" | b"0X" | b"0o" | b"0O" | b"0b" | b"0B")) {
            return Self::parse_literal(t);
        }
        let (neg, digits) = match t.as_bytes()[0] {
            b'-' => (true, &t[1..]),
            b'+' => (false, &t[1..]),
            _ => (false, t),
        };
        Some(Self::from_parts(neg, parse_digits(digits, 10)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_power_of_two_radix_is_exact() {
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        for radix in [2u32, 8, 16] {
            for len in (1..80).chain([127, 128, 129, 511, 1000]) {
                let text: String = (0..len)
                    .map(|i| {
                        seed ^= seed << 13;
                        seed ^= seed >> 7;
                        seed ^= seed << 17;
                        // A run of leading zeros must not leave an empty top limb.
                        let digit = if i < len / 3 && len % 4 == 0 { 0 } else { (seed >> 32) as u32 % radix };
                        char::from_digit(digit, radix).unwrap().to_ascii_uppercase()
                    })
                    .collect();
                // The reference: one digit at a time, most significant first.
                let mut expected = Vec::new();
                for c in text.chars() {
                    mul_add_small(&mut expected, radix, c.to_digit(radix).unwrap());
                }
                trim(&mut expected);
                assert_eq!(parse_digits(&text, radix), Some(expected), "radix {radix}, {text}");
            }
        }
        assert_eq!(parse_digits("0000", 16), Some(Vec::new()), "zero has no limbs");
        assert_eq!(parse_digits("ffffffff0", 16), Some(vec![0xFFFF_FFF0, 0xF]));
        assert_eq!(parse_digits("12", 2), None, "a digit outside the radix");
        assert_eq!(JsBigInt::parse_literal("0x1F").map(|b| b.to_string_radix(10)).as_deref(), Some("31"));
    }
}
