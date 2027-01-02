use crate::error::{MathsError, Result};
use crate::num::BigRat;
use std::f64::consts::{LN_2, PI};
use std::fmt;

/// A closed interval of doubles that contains the exact value.
///
/// Every operation returns an enclosure of the exact result over its operands. An IEEE operation rounds to nearest, so the
/// exact result lies within one step of it: each bound is moved one double outward, on every target alike. The elementary
/// functions use only those operations (argument reduction, a Taylor sum and its remainder), never the platform's libm.
#[derive(Clone, Copy, PartialEq)]
pub struct Interval {
    lo: f64,
    hi: f64,
}

fn down(x: f64) -> f64 {
    x.next_down()
}

fn up(x: f64) -> f64 {
    x.next_up()
}

/// `a * b` as a bound: 0 times an infinite bound is 0, the limit over the finite members.
fn bound_mul(a: f64, b: f64) -> f64 {
    if a == 0.0 || b == 0.0 { 0.0 } else { a * b }
}

impl Interval {
    /// The whole real line.
    pub const ALL: Interval = Interval { lo: f64::NEG_INFINITY, hi: f64::INFINITY };

    /// `[lo, hi]`; `None` when a bound is NaN or they are out of order.
    pub fn new(lo: f64, hi: f64) -> Option<Self> {
        (lo <= hi).then_some(Interval { lo, hi })
    }

    /// The interval of one double. NaN gives the whole line.
    pub fn point(x: f64) -> Self {
        if x.is_nan() { Self::ALL } else { Interval { lo: x, hi: x } }
    }

    /// `[lo, hi]` with each bound moved one double outward.
    fn outward(lo: f64, hi: f64) -> Self {
        if lo.is_nan() || hi.is_nan() { Self::ALL } else { Interval { lo: down(lo), hi: up(hi) } }
    }

    /// Encloses an exact fraction: a point when it is a double.
    pub fn from_rat(r: &BigRat) -> Self {
        let x = r.to_f64();
        match BigRat::from_f64(x) {
            Some(exact) if exact == *r => Self::point(x),
            _ => Self::outward(x, x),
        }
    }

    /// Encloses `mid ± |radius|`, the exact fractions.
    pub fn from_mid_radius(mid: &BigRat, radius: &BigRat) -> Self {
        let r = radius.abs();
        Self::from_rat(&(mid - &r)).hull(Self::from_rat(&(mid + &r)))
    }

    pub fn pi() -> Self {
        // The double below pi is nearest: pi lies between it and the next one.
        Interval { lo: PI, hi: up(PI) }
    }

    #[inline]
    pub fn lo(&self) -> f64 {
        self.lo
    }

    #[inline]
    pub fn hi(&self) -> f64 {
        self.hi
    }

    pub fn midpoint(&self) -> f64 {
        if *self == Self::ALL {
            return 0.0;
        }
        let m = self.lo * 0.5 + self.hi * 0.5;
        m.clamp(self.lo, self.hi)
    }

    /// The least double `r` such that `midpoint() ± r` covers the interval.
    pub fn radius(&self) -> f64 {
        if self.lo == self.hi {
            return 0.0;
        }
        let m = self.midpoint();
        up((m - self.lo).max(self.hi - m))
    }

    pub fn width(&self) -> f64 {
        if self.lo == self.hi { 0.0 } else { up(self.hi - self.lo) }
    }

    pub fn contains(&self, x: f64) -> bool {
        self.lo <= x && x <= self.hi
    }

    pub fn contains_interval(&self, o: &Interval) -> bool {
        self.lo <= o.lo && o.hi <= self.hi
    }

    pub fn is_disjoint(&self, o: &Interval) -> bool {
        self.hi < o.lo || o.hi < self.lo
    }

    pub fn hull(self, o: Interval) -> Interval {
        Interval { lo: self.lo.min(o.lo), hi: self.hi.max(o.hi) }
    }

    pub fn intersect(self, o: Interval) -> Option<Interval> {
        Interval::new(self.lo.max(o.lo), self.hi.min(o.hi))
    }

    pub fn is_finite(&self) -> bool {
        self.lo.is_finite() && self.hi.is_finite()
    }

    /// The quotient; an error when 0 is in the divisor, whose quotients have no bound.
    pub fn div(self, o: Interval) -> Result<Interval> {
        if o.contains(0.0) {
            return Err(MathsError::DivisionByZero);
        }
        Ok(self / o)
    }

    pub fn abs(self) -> Interval {
        if self.lo >= 0.0 {
            self
        } else if self.hi <= 0.0 {
            -self
        } else {
            Interval { lo: 0.0, hi: self.hi.max(-self.lo) }
        }
    }

    pub fn min(self, o: Interval) -> Interval {
        Interval { lo: self.lo.min(o.lo), hi: self.hi.min(o.hi) }
    }

    pub fn max(self, o: Interval) -> Interval {
        Interval { lo: self.lo.max(o.lo), hi: self.hi.max(o.hi) }
    }

    pub fn floor(self) -> Interval {
        Interval { lo: self.lo.floor(), hi: self.hi.floor() }
    }

    pub fn ceil(self) -> Interval {
        Interval { lo: self.lo.ceil(), hi: self.hi.ceil() }
    }

    /// `self^n`, tight for even powers across zero. A negative power of an interval holding 0 is the whole line.
    pub fn powi(self, n: i32) -> Interval {
        if n == 0 {
            return Self::point(1.0);
        }
        if n < 0 {
            return Self::point(1.0) / self.powi_pos(n.unsigned_abs());
        }
        self.powi_pos(n as u32)
    }

    fn powi_pos(self, n: u32) -> Interval {
        let base = if n % 2 == 0 { self.abs() } else { self };
        // A power of one bound, enclosed: every rounding of the repeated squares is inside.
        let at = |x: f64| {
            let (mut b, mut acc, mut k) = (Self::point(x), Self::point(1.0), n);
            loop {
                if k & 1 == 1 {
                    acc = acc * b;
                }
                k >>= 1;
                if k == 0 {
                    return acc;
                }
                b = b * b;
            }
        };
        Interval { lo: at(base.lo).lo, hi: at(base.hi).hi }.at_least(if n % 2 == 0 { 0.0 } else { f64::NEG_INFINITY })
    }

    fn at_least(self, floor: f64) -> Interval {
        Interval { lo: self.lo.max(floor), hi: self.hi.max(floor) }
    }

    /// `self^e` for a real exponent: a point integer exactly as [`Interval::powi`], otherwise over the positive members.
    pub fn pow(self, e: Interval) -> Result<Interval> {
        if e.lo == e.hi && e.lo.fract() == 0.0 && e.lo.abs() <= i32::MAX as f64 {
            return Ok(self.powi(e.lo as i32));
        }
        if self.lo == 0.0 && e.lo > 0.0 {
            // t^e grows with t, so the upper bound is at the top.
            let top = if self.hi == 0.0 { Self::point(0.0) } else { (e * Self::point(self.hi).ln()?).exp() };
            return Ok(Interval { lo: 0.0, hi: top.hi });
        }
        Ok((e * self.ln()?).exp())
    }

    /// The root over the non-negative members; an error when there is none.
    pub fn sqrt(self) -> Result<Interval> {
        if self.hi < 0.0 {
            return Err(MathsError::Domain(format!("the square root of {self} is not real")));
        }
        let root = |x: f64, outward: fn(f64) -> f64| if x == 0.0 { 0.0 } else { outward(x.sqrt()) };
        Ok(Interval { lo: root(self.lo.max(0.0), down).max(0.0), hi: root(self.hi, up) })
    }

    pub fn exp(self) -> Interval {
        Interval { lo: exp_point(self.lo).lo, hi: exp_point(self.hi).hi }
    }

    /// The natural logarithm over the positive members; an error when there is none.
    pub fn ln(self) -> Result<Interval> {
        if self.hi <= 0.0 {
            return Err(MathsError::Domain(format!("the logarithm of {self} is not real")));
        }
        let lo = if self.lo <= 0.0 { f64::NEG_INFINITY } else { ln_point(self.lo).lo };
        Ok(Interval { lo, hi: ln_point(self.hi).hi })
    }

    pub fn sin(self) -> Interval {
        // sin x = cos(x - pi/2) keeps the extremum search in one place.
        self.sin_cos(1)
    }

    pub fn cos(self) -> Interval {
        self.sin_cos(0)
    }

    /// cos (`shift` 0) or sin (`shift` 1): the hull of the ends, with 1 and -1 wherever a peak may lie between them.
    fn sin_cos(self, shift: i64) -> Interval {
        let unit = Interval { lo: -1.0, hi: 1.0 };
        if !self.is_finite() || self.hi - self.lo >= 6.0 || self.lo.abs().max(self.hi.abs()) > MAX_REDUCED {
            return unit;
        }
        let (Some(a), Some(b)) = (trig_point(self.lo, shift), trig_point(self.hi, shift)) else { return unit };
        let mut out = a.hull(b);
        // Peaks are at k*pi (cos) or k*pi + pi/2 (sin); the possible k, taken wide.
        let offset = shift as f64 * 0.5;
        let k0 = (self.lo / PI - offset - 1e-3).ceil() as i64;
        let k1 = (self.hi / PI - offset + 1e-3).floor() as i64;
        for k in k0..=k1 {
            let at = Interval::pi() * Interval::point(k as f64 + offset);
            if !at.is_disjoint(&self) {
                out = out.hull(Self::point(if k.rem_euclid(2) == 0 { 1.0 } else { -1.0 }));
            }
        }
        out.intersect(unit).unwrap_or(unit)
    }

    /// `self / other` written over a common divisor: the tangent, away from its poles.
    pub fn tan(self) -> Result<Interval> {
        self.sin().div(self.cos())
    }

    pub fn atan(self) -> Interval {
        Interval { lo: atan_point(self.lo).lo, hi: atan_point(self.hi).hi }
    }
}

/// Arguments past this are not reduced: the reduction would lose the enclosure's width anyway.
const MAX_REDUCED: f64 = 1e9;

/// Encloses e^x: `x = k ln 2 + r` with `|r| <= 0.35`, a Taylor sum in `r`, then exact doublings.
fn exp_point(x: f64) -> Interval {
    if x == 0.0 {
        return Interval::point(1.0);
    }
    if x > 710.0 {
        return Interval { lo: f64::MAX, hi: f64::INFINITY };
    }
    if x < -746.0 {
        return Interval { lo: 0.0, hi: f64::from_bits(1) };
    }
    let k = (x / LN_2).round();
    let r = Interval::point(x) - ln2() * Interval::point(k);
    let mut term = Interval::point(1.0);
    let mut sum = term;
    for n in 1..=18 {
        term = term * r / Interval::point(n as f64);
        sum = sum + term;
    }
    // The tail is below twice its first term for |r| < 1/2.
    let tail = term.abs().hi;
    let sum = sum + Interval { lo: -tail, hi: tail };
    // Two factors: 2^k alone may be subnormal or infinite where the product is not.
    let half = (k / 2.0).trunc() as i32;
    let out = sum * Interval::point(2f64.powi(half)) * Interval::point(2f64.powi(k as i32 - half));
    out.at_least(0.0)
}

fn ln2() -> Interval {
    // LN_2 is the double below ln 2 = 0.693147180559945309417232...
    Interval { lo: LN_2, hi: up(LN_2) }
}

/// Encloses ln x for x > 0 from any guess y: `ln x = y + ln(x e^-y)`, and `d / (1 + d) <= ln(1 + d) <= d`.
fn ln_point(x: f64) -> Interval {
    if x == 1.0 {
        return Interval::point(0.0);
    }
    if x == f64::INFINITY {
        return Interval { lo: 709.0, hi: f64::INFINITY };
    }
    let y = x.ln();
    let d = Interval::point(x) * exp_point(-y) - Interval::point(1.0);
    let low = Interval::point(d.lo) / (Interval::point(d.lo) + Interval::point(1.0));
    Interval::point(y) + Interval { lo: low.lo.min(d.lo), hi: d.hi }
}

/// Encloses cos x (`shift` 0) or sin x (`shift` 1) for |x| <= [`MAX_REDUCED`]; `None` when the reduction is too wide.
fn trig_point(x: f64, shift: i64) -> Option<Interval> {
    if x == 0.0 {
        return Some(Interval::point(1.0 - shift as f64));
    }
    // x = k pi/2 + r. The first part of pi/2 has 25 bits, so k times it is (nearly) exact; the second is a double within one
    // step of the rest.
    const HEAD: f64 = 1.5707963109016418;
    const REST: f64 = 1.5893254773528196e-08;
    let k = (x / (PI / 2.0)).round();
    let turns = Interval::point(k);
    let r = (Interval::point(x) - turns * Interval::point(HEAD)) - turns * Interval::outward(REST, REST);
    if r.abs().hi > 1.0 {
        return None;
    }
    // cos(k pi/2 + r), and sin is cos a quarter turn back.
    Some(match (k as i64 - shift).rem_euclid(4) {
        0 => cos_series(r),
        1 => -sin_series(r),
        2 => -cos_series(r),
        _ => sin_series(r),
    })
}

/// Encloses sin over a small interval: the alternating sum, whose tail is below its next term.
fn sin_series(r: Interval) -> Interval {
    alternating(r, r, 1)
}

fn cos_series(r: Interval) -> Interval {
    alternating(r, Interval::point(1.0), 0)
}

fn alternating(r: Interval, first: Interval, start: i32) -> Interval {
    let r2 = r.powi(2);
    let (mut term, mut sum, mut n) = (first, first, start);
    for _ in 0..11 {
        term = -(term * r2) / Interval::point(((n + 1) * (n + 2)) as f64);
        sum = sum + term;
        n += 2;
    }
    let tail = term.abs().hi;
    sum + Interval { lo: -tail, hi: tail }
}

/// Encloses atan x from any guess y: atan x = y + atan((x - tan y) / (1 + x tan y)), and |atan d| <= |d|.
fn atan_point(x: f64) -> Interval {
    if x == 0.0 {
        return Interval::point(0.0);
    }
    if x.abs() > 1.0 {
        let half = Interval::pi() * Interval::point(0.5);
        let inner = if x.is_infinite() { Interval::point(0.0) } else { atan_core(Interval::point(1.0) / Interval::point(x)) };
        return if x > 0.0 { half - inner } else { -half - inner };
    }
    atan_core(Interval::point(x))
}

fn atan_core(x: Interval) -> Interval {
    let y = x.midpoint().atan();
    let (Some(s), Some(c)) = (trig_point(y, 1), trig_point(y, 0)) else { return Interval { lo: -1.58, hi: 1.58 } };
    let d = ((x * c - s) / (c + x * s)).abs().hi;
    Interval::point(y) + Interval { lo: -d, hi: d }
}

impl std::ops::Add for Interval {
    type Output = Interval;
    fn add(self, o: Interval) -> Interval {
        // Adding zero is exact.
        if self == Interval::point(0.0) {
            return o;
        }
        if o == Interval::point(0.0) {
            return self;
        }
        Interval::outward(self.lo + o.lo, self.hi + o.hi)
    }
}

impl std::ops::Sub for Interval {
    type Output = Interval;
    fn sub(self, o: Interval) -> Interval {
        self + -o
    }
}

impl std::ops::Neg for Interval {
    type Output = Interval;
    fn neg(self) -> Interval {
        Interval { lo: -self.hi, hi: -self.lo }
    }
}

impl std::ops::Mul for Interval {
    type Output = Interval;
    fn mul(self, o: Interval) -> Interval {
        let zero = Interval::point(0.0);
        let one = Interval::point(1.0);
        if self == zero || o == zero {
            return zero;
        }
        if self == one {
            return o;
        }
        if o == one {
            return self;
        }
        let p = [bound_mul(self.lo, o.lo), bound_mul(self.lo, o.hi), bound_mul(self.hi, o.lo), bound_mul(self.hi, o.hi)];
        Interval::outward(p.iter().copied().fold(f64::INFINITY, f64::min), p.iter().copied().fold(f64::NEG_INFINITY, f64::max))
    }
}

impl std::ops::Div for Interval {
    type Output = Interval;
    /// The quotients by the non-zero members of `o`: the whole line, or a half line, when `o` reaches 0.
    fn div(self, o: Interval) -> Interval {
        if o.contains(0.0) {
            return match (o.lo == 0.0 && o.hi > 0.0, self.lo >= 0.0) {
                (true, true) => Interval { lo: down(self.lo / o.hi).max(0.0), hi: f64::INFINITY },
                _ => Interval::ALL,
            };
        }
        if o == Interval::point(1.0) || self == Interval::point(0.0) {
            return self;
        }
        let q = [self.lo / o.lo, self.lo / o.hi, self.hi / o.lo, self.hi / o.hi];
        if q.iter().any(|x| x.is_nan()) {
            return Interval::ALL;
        }
        Interval::outward(q.iter().copied().fold(f64::INFINITY, f64::min), q.iter().copied().fold(f64::NEG_INFINITY, f64::max))
    }
}

impl fmt::Display for Interval {
    /// `mid ± rad`: the radius to two digits, rounded up, and the middle to the same place.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.lo == self.hi {
            return write!(f, "{}", self.lo);
        }
        if !self.is_finite() {
            return write!(f, "[{}, {}]", self.lo, self.hi);
        }
        let (mid, rad) = (self.midpoint(), self.radius());
        let place = rad.log10().floor() as i32 - 1;
        if !(-300..=300).contains(&place) {
            return write!(f, "{mid:e} ± {rad:e}");
        }
        // The shown middle is off by up to half its last place, which the shown radius then covers.
        let digits = (-place).max(0) as usize;
        let step = 10f64.powi(place);
        let shown = ((rad / step + 0.5 - 1e-9).ceil() * step).max(rad);
        if mid != 0.0 && !(1e-4..1e15).contains(&mid.abs()) {
            let precision = (mid.abs().log10().floor() as i32 - place).max(0) as usize;
            return write!(f, "{mid:.precision$e} ± {shown:.1e}");
        }
        write!(f, "{mid:.digits$} ± {shown:.digits$}")
    }
}

impl fmt::Debug for Interval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{:?}, {:?}]", self.lo, self.hi)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn iv(lo: f64, hi: f64) -> Interval {
        Interval::new(lo, hi).unwrap()
    }

    /// The exact fractions are inside, and the enclosure is no wider than a few doubles.
    #[test]
    fn arithmetic_encloses_the_exact_fractions() {
        let (mut seed, step) = (7u64, 0x9E37_79B9_7F4A_7C15u64);
        for _ in 0..500 {
            seed = seed.wrapping_mul(step).wrapping_add(11);
            let a = f64::from_bits((seed >> 12) | 0x3FF0_0000_0000_0000) - 1.5;
            seed = seed.wrapping_mul(step).wrapping_add(11);
            let b = f64::from_bits((seed >> 12) | 0x3FF0_0000_0000_0000);
            let (x, y) = (BigRat::from_f64(a).unwrap(), BigRat::from_f64(b).unwrap());
            let (p, q) = (Interval::point(a), Interval::point(b));
            for (exact, got) in [(&x + &y, p + q), (&x - &y, p - q), (&x * &y, p * q), (x.div(&y).unwrap(), p / q)] {
                assert!(BigRat::from_f64(got.lo).unwrap() <= exact && exact <= BigRat::from_f64(got.hi).unwrap());
                assert!(got.width() <= exact.to_f64().abs() * 1e-15 + 1e-300);
            }
        }
    }

    #[test]
    fn elementary_functions_enclose_known_digits() {
        let holds = |i: Interval, digits: &str| {
            let exact = BigRat::parse_decimal(digits).unwrap();
            assert!(BigRat::from_f64(i.lo).unwrap() <= exact && exact <= BigRat::from_f64(i.hi).unwrap(), "{i:?} misses {digits}");
            assert!(i.width() < exact.to_f64().abs() * 1e-13 + 1e-14, "{i:?} is wide");
        };
        holds(Interval::pi(), "3.14159265358979323846264338327950288");
        holds(ln2(), "0.693147180559945309417232121458176568");
        holds(iv(1.0, 1.0).exp(), "2.71828182845904523536028747135266250");
        holds(iv(-3.0, -3.0).exp(), "0.0497870683678639429793424156500617766");
        holds(iv(2.0, 2.0).ln().unwrap(), "0.693147180559945309417232121458176568");
        holds(iv(10.0, 10.0).ln().unwrap(), "2.30258509299404568401799145468436421");
        holds(iv(1.0, 1.0).sin(), "0.841470984807896506652502321630298999");
        holds(iv(1.0, 1.0).cos(), "0.540302305868139717400936607442976603");
        holds(iv(100.0, 100.0).sin(), "-0.506365641109758793656557610459785432");
        holds(iv(1.0, 1.0).atan(), "0.785398163397448309615660845819875721");
        holds(iv(5.0, 5.0).atan(), "1.37340076694501586086127192644496114");
        holds(iv(2.0, 2.0).sqrt().unwrap(), "1.41421356237309504880168872420969808");
    }

    #[test]
    fn ranges_catch_their_extrema() {
        assert_eq!(iv(0.0, 4.0).sin().hi, 1.0);
        assert!(iv(0.1, 1.0).sin().hi < 0.85);
        assert_eq!(iv(3.0, 3.5).cos().lo, -1.0);
        assert_eq!(iv(0.0, 100.0).cos(), iv(-1.0, 1.0));
        assert_eq!(iv(-2.0, 3.0).powi(2).lo, 0.0);
        assert!(iv(-2.0, 3.0).powi(3).contains(-8.0));
        assert!(iv(1.0, 2.0).div(iv(-1.0, 1.0)).is_err());
        assert_eq!(iv(1.0, 2.0) / iv(-1.0, 1.0), Interval::ALL);
        assert!(iv(-2.0, -1.0).sqrt().is_err() && iv(-2.0, 0.0).ln().is_err());
        assert!(iv(f64::MIN, f64::MAX).exp().contains(1.0));
        assert!(iv(0.0, 4.0).pow(iv(0.5, 0.5)).unwrap().contains(2.0));
        assert!(iv(1.0, 2.0).is_disjoint(&iv(2.5, 3.0)));
    }

    #[test]
    fn shown_as_middle_and_radius() {
        let r = |t: &str| BigRat::parse_decimal(t).unwrap();
        let shown = Interval::from_mid_radius(&r("10"), &r("0.1")).to_string();
        assert!(shown.starts_with("10.00 ± 0.1"), "{shown}");
        assert_eq!(Interval::point(3.0).to_string(), "3");
    }
}
