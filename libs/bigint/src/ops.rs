//! The operators. Each binary one takes its operands owned or borrowed.

use super::{add_mag, cmp_mag, shl_mag, shr_mag, sub_mag, BigInt};
use std::cmp::Ordering;
use std::ops::{Add, BitAnd, BitOr, BitXor, Div, Mul, Neg, Not, Rem, Shl, Shr, Sub};

impl BigInt {
    fn add_signed(&self, o: &Self, o_neg: bool) -> Self {
        if self.neg == o_neg {
            return Self::from_parts(self.neg, add_mag(&self.mag, &o.mag));
        }
        match cmp_mag(&self.mag, &o.mag) {
            Ordering::Less => Self::from_parts(o_neg, sub_mag(&o.mag, &self.mag)),
            _ => Self::from_parts(self.neg, sub_mag(&self.mag, &o.mag)),
        }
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

    /// Arithmetic shift right: rounds towards negative infinity.
    fn shr_floor(&self, n: usize) -> Self {
        if !self.neg {
            return Self::from_parts(false, shr_mag(&self.mag, n));
        }
        // floor(-m / 2^n) is -(((m - 1) >> n) + 1).
        let less_one = sub_mag(&self.mag, &[1]);
        Self::from_parts(true, add_mag(&shr_mag(&less_one, n), &[1]))
    }
}

impl Ord for BigInt {
    fn cmp(&self, o: &Self) -> Ordering {
        match (self.neg, o.neg) {
            (false, true) => Ordering::Greater,
            (true, false) => Ordering::Less,
            (false, false) => cmp_mag(&self.mag, &o.mag),
            (true, true) => cmp_mag(&o.mag, &self.mag),
        }
    }
}

impl PartialOrd for BigInt {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}

macro_rules! binary {
    ($($(#[$doc:meta])* $Trait:ident $method:ident |$a:ident, $b:ident| $body:expr;)*) => {$(
        $(#[$doc])*
        impl $Trait<&BigInt> for &BigInt {
            type Output = BigInt;
            fn $method(self, rhs: &BigInt) -> BigInt {
                let ($a, $b) = (self, rhs);
                $body
            }
        }
        impl $Trait<BigInt> for &BigInt {
            type Output = BigInt;
            fn $method(self, rhs: BigInt) -> BigInt {
                self.$method(&rhs)
            }
        }
        impl $Trait<&BigInt> for BigInt {
            type Output = BigInt;
            fn $method(self, rhs: &BigInt) -> BigInt {
                (&self).$method(rhs)
            }
        }
        impl $Trait<BigInt> for BigInt {
            type Output = BigInt;
            fn $method(self, rhs: BigInt) -> BigInt {
                (&self).$method(&rhs)
            }
        }
    )*};
}

binary! {
    Add add |a, b| a.add_signed(b, b.neg);
    Sub sub |a, b| a.add_signed(b, !b.neg);
    Mul mul |a, b| a.product(b);
    /// Truncates towards zero.
    Div div |a, b| a.div_rem(b).0;
    /// Takes the dividend's sign.
    Rem rem |a, b| a.div_rem(b).1;
    /// Of the two's complement forms, extended without end.
    BitAnd bitand |a, b| a.bitwise(b, |x, y| x & y);
    /// Of the two's complement forms, extended without end.
    BitOr bitor |a, b| a.bitwise(b, |x, y| x | y);
    /// Of the two's complement forms, extended without end.
    BitXor bitxor |a, b| a.bitwise(b, |x, y| x ^ y);
}

macro_rules! shift {
    ($($(#[$doc:meta])* $Trait:ident $method:ident |$a:ident, $n:ident| $body:expr;)*) => {$(
        $(#[$doc])*
        impl $Trait<usize> for &BigInt {
            type Output = BigInt;
            fn $method(self, $n: usize) -> BigInt {
                let $a = self;
                $body
            }
        }
        impl $Trait<usize> for BigInt {
            type Output = BigInt;
            fn $method(self, n: usize) -> BigInt {
                (&self).$method(n)
            }
        }
    )*};
}

shift! {
    Shl shl |a, n| if a.is_zero() { BigInt::zero() } else { BigInt::from_parts(a.neg, shl_mag(&a.mag, n)) };
    /// Arithmetic: rounds towards negative infinity.
    Shr shr |a, n| a.shr_floor(n);
}

impl Neg for BigInt {
    type Output = BigInt;
    fn neg(mut self) -> BigInt {
        self.neg = !self.neg && !self.is_zero();
        self
    }
}

impl Neg for &BigInt {
    type Output = BigInt;
    fn neg(self) -> BigInt {
        -self.clone()
    }
}

/// `!x` is `-x - 1`.
impl Not for &BigInt {
    type Output = BigInt;
    fn not(self) -> BigInt {
        -(self + BigInt::one())
    }
}

impl Not for BigInt {
    type Output = BigInt;
    fn not(self) -> BigInt {
        !&self
    }
}
