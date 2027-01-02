use crate::error::{MathsError, Result};
use makepad_bigint::BigInt;
use std::cmp::Ordering;
use std::fmt;

/// An exact fraction in lowest terms.
///
/// Invariants: `den > 0` and `gcd(|num|, den) == 1`, so equal values are equal field by field.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct BigRat {
    num: BigInt,
    den: BigInt,
}

/// The decimal exponents a literal may have: beyond this a double is 0 or infinite many times over, and the exact power
/// of ten would be the user's memory.
const MAX_DECIMAL_EXPONENT: i64 = 20_000;

impl Default for BigRat {
    fn default() -> Self {
        BigRat::zero()
    }
}

impl BigRat {
    pub fn new(num: BigInt, den: BigInt) -> Result<Self> {
        if den.is_zero() {
            return Err(MathsError::DivisionByZero);
        }
        Ok(Self::reduced(num, den))
    }

    /// `num / den` for a non-zero `den`.
    fn reduced(num: BigInt, den: BigInt) -> Self {
        let g = num.gcd(&den);
        let (num, den) = if g == BigInt::one() { (num, den) } else { (num / &g, den / &g) };
        if den.is_negative() {
            BigRat { num: -num, den: -den }
        } else {
            BigRat { num, den }
        }
    }

    pub fn zero() -> Self {
        Self::from_int(BigInt::zero())
    }

    pub fn one() -> Self {
        Self::from_int(BigInt::one())
    }

    pub fn from_int(n: BigInt) -> Self {
        BigRat { num: n, den: BigInt::one() }
    }

    pub fn from_i64(n: i64) -> Self {
        Self::from_int(BigInt::from_i64(n))
    }

    /// `n / d`; `None` when `d` is 0.
    pub fn from_ratio(n: i64, d: i64) -> Option<Self> {
        Self::new(BigInt::from_i64(n), BigInt::from_i64(d)).ok()
    }

    /// The fraction a finite double is, exactly.
    pub fn from_f64(x: f64) -> Option<Self> {
        if !x.is_finite() {
            return None;
        }
        if x.fract() == 0.0 {
            return BigInt::from_f64(x).map(Self::from_int);
        }
        // Halving the exponent field reaches an integer mantissa: x = m / 2^k.
        let bits = x.abs().to_bits();
        let field = (bits >> 52) as i64;
        let mantissa = (bits & ((1 << 52) - 1)) | if field == 0 { 0 } else { 1 << 52 };
        let k = 1075 - field.max(1);
        let m = BigInt::from_u64(mantissa);
        Some(Self::reduced(if x < 0.0 { -m } else { m }, BigInt::one() << k as usize))
    }

    /// The exact value of a decimal literal: `0.1` is 1/10 and `1.5e-3` is 3/2000.
    pub fn parse_decimal(text: &str) -> Result<Self> {
        let bad = || MathsError::parse(0..text.len(), format!("`{text}` is not a decimal number"));
        let (mantissa, exponent) = match text.find(['e', 'E']) {
            Some(at) => (&text[..at], text[at + 1..].parse::<i64>().map_err(|_| bad())?),
            None => (text, 0),
        };
        let (negative, mantissa) = match mantissa.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, mantissa.strip_prefix('+').unwrap_or(mantissa)),
        };
        let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        if whole.is_empty() && fraction.is_empty() || !whole.bytes().chain(fraction.bytes()).all(|b| b.is_ascii_digit()) {
            return Err(bad());
        }
        let digits = BigInt::from_str_radix(&format!("0{whole}{fraction}"), 10).map_err(|_| bad())?;
        let digits = if negative { -digits } else { digits };
        let power = exponent.saturating_sub(fraction.len() as i64);
        if digits.is_zero() {
            return Ok(Self::zero());
        }
        if power.abs() > MAX_DECIMAL_EXPONENT.max(fraction.len() as i64) {
            return Err(MathsError::parse(0..text.len(), format!("the exponent of `{text}` is out of range")));
        }
        let scale = BigInt::from_u64(10).pow(power.unsigned_abs() as u32);
        Ok(if power >= 0 { Self::from_int(digits * scale) } else { Self::reduced(digits, scale) })
    }

    #[inline]
    pub fn num(&self) -> &BigInt {
        &self.num
    }

    #[inline]
    pub fn den(&self) -> &BigInt {
        &self.den
    }

    pub fn is_zero(&self) -> bool {
        self.num.is_zero()
    }

    pub fn is_one(&self) -> bool {
        self.num == self.den
    }

    pub fn is_integer(&self) -> bool {
        self.den == BigInt::one()
    }

    pub fn is_negative(&self) -> bool {
        self.num.is_negative()
    }

    /// -1, 0 or 1.
    pub fn signum(&self) -> i32 {
        self.num.signum()
    }

    pub fn abs(&self) -> Self {
        BigRat { num: self.num.abs(), den: self.den.clone() }
    }

    pub fn recip(&self) -> Result<Self> {
        Self::new(self.den.clone(), self.num.clone())
    }

    pub fn div(&self, rhs: &Self) -> Result<Self> {
        Self::new(&self.num * &rhs.den, &self.den * &rhs.num)
    }

    pub fn floor(&self) -> BigInt {
        self.num.div_euclid(&self.den)
    }

    /// Bits in the numerator and denominator together: what an operation on it costs.
    pub fn bit_len(&self) -> usize {
        self.num.bit_len() + self.den.bit_len()
    }

    /// `self^n`; only a zero base with a negative exponent fails.
    pub fn pow(&self, n: i32) -> Result<Self> {
        let k = n.unsigned_abs();
        // Powers of coprime integers stay coprime.
        let p = BigRat { num: self.num.pow(k), den: self.den.pow(k) };
        if n < 0 { p.recip() } else { Ok(p) }
    }

    /// The exact `n`-th root when there is one; for an even `n`, the non-negative one.
    pub fn root(&self, n: u32) -> Option<Self> {
        Some(BigRat { num: int_root(&self.num, n)?, den: int_root(&self.den, n)? })
    }

    /// The nearest double (ties to even).
    pub fn to_f64(&self) -> f64 {
        if self.is_integer() {
            return self.num.to_f64();
        }
        let magnitude = self.num.abs();
        // A quotient of at least 66 bits whose last bit is sticky rounds as the exact fraction does.
        let shift = 66 + self.den.bit_len() as i64 - magnitude.bit_len() as i64;
        // Below the normal range the quotient is cut to the bits a subnormal keeps, so it rounds once.
        let shift = shift.min(1076);
        let (n, d) = if shift >= 0 { (magnitude << shift as usize, self.den.clone()) } else { (magnitude, &self.den << (-shift) as usize) };
        let (q, r) = n.div_rem(&d);
        let q = if r.is_zero() { q } else { q | BigInt::one() };
        let x = scale_by_two(q.to_f64(), -shift);
        if self.is_negative() { -x } else { x }
    }
}

/// `x * 2^k`, exact wherever the result is a double.
fn scale_by_two(mut x: f64, mut k: i64) -> f64 {
    while k < -1000 {
        x *= 2f64.powi(-1000);
        k += 1000;
    }
    while k > 1000 {
        x *= 2f64.powi(1000);
        k -= 1000;
    }
    x * 2f64.powi(k as i32)
}

/// The integer whose `n`-th power is `x`, if any.
pub fn int_root(x: &BigInt, n: u32) -> Option<BigInt> {
    if n == 0 || (x.is_negative() && n % 2 == 0) {
        return None;
    }
    if x.is_zero() || n == 1 {
        return Some(x.clone());
    }
    let magnitude = x.abs();
    let bits = magnitude.bit_len();
    // The root lies in (lo, hi]: bisect.
    let (mut lo, mut hi) = (BigInt::zero(), BigInt::one() << (bits / n as usize + 1));
    while &hi - &lo > BigInt::one() {
        let mid = (&lo + &hi) >> 1;
        if mid.pow(n) >= magnitude { hi = mid } else { lo = mid }
    }
    (hi.pow(n) == magnitude).then(|| if x.is_negative() { -hi } else { hi })
}

impl PartialOrd for BigRat {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for BigRat {
    fn cmp(&self, other: &Self) -> Ordering {
        (&self.num * &other.den).cmp(&(&other.num * &self.den))
    }
}

macro_rules! rat_op {
    ($trait:ident, $method:ident, |$a:ident, $b:ident| $body:expr) => {
        impl std::ops::$trait<&BigRat> for &BigRat {
            type Output = BigRat;
            fn $method(self, rhs: &BigRat) -> BigRat {
                let ($a, $b) = (self, rhs);
                $body
            }
        }
        impl std::ops::$trait for BigRat {
            type Output = BigRat;
            fn $method(self, rhs: BigRat) -> BigRat {
                std::ops::$trait::$method(&self, &rhs)
            }
        }
    };
}

rat_op!(Add, add, |a, b| BigRat::reduced(&a.num * &b.den + &b.num * &a.den, &a.den * &b.den));
rat_op!(Sub, sub, |a, b| BigRat::reduced(&a.num * &b.den - &b.num * &a.den, &a.den * &b.den));
rat_op!(Mul, mul, |a, b| BigRat::reduced(&a.num * &b.num, &a.den * &b.den));

impl std::ops::Neg for BigRat {
    type Output = BigRat;
    fn neg(self) -> BigRat {
        BigRat { num: -self.num, den: self.den }
    }
}

impl fmt::Display for BigRat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_integer() { write!(f, "{}", self.num) } else { write!(f, "{}/{}", self.num, self.den) }
    }
}

impl fmt::Debug for BigRat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rat(text: &str) -> BigRat {
        BigRat::parse_decimal(text).unwrap()
    }

    #[test]
    fn decimals_are_exact() {
        assert_eq!(rat("0.1").to_string(), "1/10");
        assert_eq!(rat("1.5e-3").to_string(), "3/2000");
        assert_eq!(rat("-2.50E2").to_string(), "-250");
        assert_eq!(&rat("0.1") + &rat("0.2"), rat("0.3"));
        for bad in ["", ".", "1.2.3", "1e", "e5", "1e999999999999", "0x1", "1e99999999"] {
            assert!(BigRat::parse_decimal(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn to_f64_rounds_as_the_compiler_does() {
        for text in ["0.1", "0.3", "1e-5", "3.141592653589793238462643", "1e300", "5e-324", "2.2250738585072011e-308", "1e-400", "123456789.987654321", "-7.1e-310"] {
            assert_eq!(rat(text).to_f64().to_bits(), text.parse::<f64>().unwrap().to_bits(), "{text}");
        }
        for x in [0.1, -1.0 / 3.0, 5e-324, 1e300, 0.75] {
            assert_eq!(BigRat::from_f64(x).unwrap().to_f64(), x);
        }
    }

    #[test]
    fn powers_roots_and_zero_division() {
        assert_eq!(rat("1.5").pow(-2).unwrap().to_string(), "4/9");
        assert_eq!(BigRat::zero().pow(-1), Err(MathsError::DivisionByZero));
        assert!(BigRat::new(BigInt::one(), BigInt::zero()).is_err());
        assert_eq!(BigRat::from_ratio(8, 27).unwrap().root(3).unwrap().to_string(), "2/3");
        assert_eq!(BigRat::from_i64(-8).root(3).unwrap().to_string(), "-2");
        assert!(BigRat::from_i64(2).root(2).is_none() && BigRat::from_i64(-4).root(2).is_none());
        assert_eq!(BigRat::from_ratio(-7, 2).unwrap().floor(), BigInt::from_i64(-4));
    }
}
