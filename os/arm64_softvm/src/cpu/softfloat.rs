//! Integer-only ARM floating point. A finite magnitude is an unsigned significand
//! times a power of two. Arithmetic keeps guard bits and jams any discarded
//! nonzero tail into bit zero before the common final rounding step.
//! Public operands and results are raw IEEE encodings. Each operation ORs
//! newly raised exception bits into the caller's FPSR.
pub const FPCR_AHP: u32 = 1 << 26;
pub const FPCR_DN: u32 = 1 << 25;
pub const FPCR_FZ: u32 = 1 << 24;
pub const FPCR_RMODE_SHIFT: u32 = 22;
pub const FPSR_IOC: u32 = 1;
pub const FPSR_DZC: u32 = 1 << 1;
pub const FPSR_OFC: u32 = 1 << 2;
pub const FPSR_UFC: u32 = 1 << 3;
pub const FPSR_IXC: u32 = 1 << 4;
pub const FPSR_IDC: u32 = 1 << 7;
pub const FPSR_QC: u32 = 1 << 27;
pub const F16_DEFAULT_NAN: u16 = 0x7e00;
pub const F32_DEFAULT_NAN: u32 = 0x7fc0_0000;
pub const F64_DEFAULT_NAN: u64 = 0x7ff8_0000_0000_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoundMode {
    Rn = 0,
    Rp = 1,
    Rm = 2,
    Rz = 3,
    Ra = 4,
}

impl RoundMode {
    pub fn from_fpcr(fpcr: u32) -> Self {
        match (fpcr >> FPCR_RMODE_SHIFT) & 3 {
            0 => Self::Rn,
            1 => Self::Rp,
            2 => Self::Rm,
            _ => Self::Rz,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Format {
    pub frac: u32,
    pub bias: i32,
}
pub(super) const HALF: Format = Format { frac: 10, bias: 15 };
pub(super) const SINGLE: Format = Format { frac: 23, bias: 127 };
pub(super) const DOUBLE: Format = Format { frac: 52, bias: 1023 };

/// Round an unsigned magnitude divided by 2^shift. A signed zero keeps its
/// sign at the caller. Left shifts here are exact and fit by construction.
pub(super) fn round_shift(x: u128, shift: i32, neg: bool, mode: RoundMode) -> (u128, bool) {
    if shift <= 0 {
        return (x << -shift, false);
    }
    let whole = x.checked_shr(shift as u32).unwrap_or(0);
    let tail = x & 1u128.checked_shl(shift as u32).unwrap_or(0).wrapping_sub(1);
    let half = 1u128.checked_shl((shift - 1) as u32);
    let increment = match mode {
        RoundMode::Rn => half.is_some_and(|h| tail > h || (tail == h && whole & 1 != 0)),
        RoundMode::Ra => half.is_some_and(|h| tail >= h),
        RoundMode::Rp => !neg && tail != 0,
        RoundMode::Rm => neg && tail != 0,
        RoundMode::Rz => false,
    };
    (whole + u128::from(increment), tail != 0)
}

pub(super) fn shr_jam(x: u128, shift: u32) -> u128 {
    if shift == 0 {
        return x;
    }
    let lost = x.trailing_zeros() < shift && x != 0;
    x.checked_shr(shift).unwrap_or(0) | u128::from(lost)
}

impl Format {
    pub fn unit(self) -> u64 {
        1 << self.frac
    }
    pub fn inf(self) -> u64 {
        ((2 * self.bias + 1) as u64) << self.frac
    }
    pub fn sign(self) -> u64 {
        self.inf() + self.unit()
    }
    pub fn nan(self) -> u64 {
        self.inf() | (self.unit() >> 1)
    }
    pub fn magnitude(self, x: u64) -> u64 {
        x & (self.sign() - 1)
    }
    pub fn signed(self, neg: bool, magnitude: u64) -> u64 {
        (u64::from(neg) * self.sign()) | magnitude
    }
    pub fn ahp(self, fpcr: u32) -> bool {
        self.frac == 10 && fpcr & FPCR_AHP != 0
    }
    pub fn is_nan(self, x: u64) -> bool {
        self.magnitude(x) > self.inf()
    }
    pub fn snan(self, x: u64) -> bool {
        self.is_nan(x) && x & (self.unit() >> 1) == 0
    }

    pub fn input(self, x: u64, fpcr: u32, fpsr: &mut u32) -> u64 {
        let mag = self.magnitude(x);
        if self.frac != 10 && fpcr & FPCR_FZ != 0 && mag != 0 && mag < self.unit() {
            *fpsr |= FPSR_IDC;
            x & self.sign()
        } else {
            x
        }
    }

    /// The caller orders operands in architectural priority order.
    pub fn nans(self, operands: &[u64], fpcr: u32, fpsr: &mut u32) -> Option<u64> {
        let mut first_quiet = None;
        for &x in operands {
            if self.snan(x) {
                *fpsr |= FPSR_IOC;
                return Some(if fpcr & FPCR_DN != 0 { self.nan() } else { x | (self.unit() >> 1) });
            }
            if self.is_nan(x) && first_quiet.is_none() {
                first_quiet = Some(if fpcr & FPCR_DN != 0 { self.nan() } else { x });
            }
        }
        first_quiet
    }

    pub fn invalid(self, fpsr: &mut u32) -> u64 {
        *fpsr |= FPSR_IOC;
        self.nan()
    }

    /// Nonzero significands have their leading one at bit frac, including
    /// normalized subnormals. The second component is the power of their LSB.
    pub fn parts(self, x: u64) -> (u64, i32) {
        let mag = self.magnitude(x);
        let exp = (mag >> self.frac) as i32;
        let base = 1 - self.bias - self.frac as i32;
        if exp == 0 {
            if mag == 0 {
                return (0, base);
            }
            let shift = self.frac - mag.ilog2();
            (mag << shift, base - shift as i32)
        } else {
            ((mag & (self.unit() - 1)) | self.unit(), exp + base - 1)
        }
    }

    pub fn overflow(self, neg: bool, fpcr: u32, fpsr: &mut u32) -> u64 {
        if self.ahp(fpcr) {
            *fpsr |= FPSR_IOC;
            return self.signed(neg, self.sign() - 1);
        }
        *fpsr |= FPSR_OFC | FPSR_IXC;
        let inf = match RoundMode::from_fpcr(fpcr) {
            RoundMode::Rp => !neg,
            RoundMode::Rm => neg,
            RoundMode::Rz => false,
            _ => true,
        };
        self.signed(neg, self.inf() - u64::from(!inf))
    }

    pub fn pack(self, neg: bool, sig: u128, power: i32, fpcr: u32, fpsr: &mut u32) -> u64 {
        if sig == 0 {
            return self.signed(neg, 0);
        }
        let top = sig.ilog2() as i32 + power;
        let emin = 1 - self.bias;
        let emax = self.bias + i32::from(self.ahp(fpcr));
        let tiny = top < emin;
        if tiny && self.frac != 10 && fpcr & FPCR_FZ != 0 {
            *fpsr |= FPSR_UFC;
            return self.signed(neg, 0);
        }
        let mut exp = top.max(emin);
        let shift = exp - self.frac as i32 - power;
        let (mut mant, inexact) = round_shift(sig, shift, neg, RoundMode::from_fpcr(fpcr));
        if mant == u128::from(self.unit()) * 2 {
            mant >>= 1;
            exp += 1;
        }
        if exp > emax {
            return self.overflow(neg, fpcr, fpsr);
        }
        if inexact {
            *fpsr |= FPSR_IXC | if tiny { FPSR_UFC } else { 0 };
        }
        // The implicit bit contributes the low exponent bit by addition.
        self.signed(neg, (((exp - emin) as u64) << self.frac) + mant as u64)
    }

    pub fn cmp(self, a: u64, b: u64, signal: bool, fpcr: u32, fpsr: &mut u32) -> u32 {
        let a = self.input(a, fpcr, fpsr);
        let b = self.input(b, fpcr, fpsr);
        if self.is_nan(a) || self.is_nan(b) {
            if signal || self.snan(a) || self.snan(b) {
                *fpsr |= FPSR_IOC;
            }
            return 0x3000_0000;
        }
        if a == b || self.magnitude(a | b) == 0 {
            return 0x6000_0000;
        }
        let key = |x: u64| if x & self.sign() != 0 { self.sign() - 1 - self.magnitude(x) } else { self.sign() | x };
        if key(a) < key(b) {
            0x8000_0000
        } else {
            0x2000_0000
        }
    }

    pub fn binary(self, op: Binary, a: u64, b: u64, fpcr: u32, fpsr: &mut u32) -> u64 {
        use Binary::*;
        let a = self.input(a, fpcr, fpsr);
        let b = self.input(b, fpcr, fpsr);
        if matches!(op, MaxNum | MinNum) && !self.snan(a) && !self.snan(b) {
            if self.is_nan(a) && !self.is_nan(b) {
                return b;
            }
            if self.is_nan(b) && !self.is_nan(a) {
                return a;
            }
        }
        if let Some(nan) = self.nans(&[a, b], fpcr, fpsr) {
            return if matches!(op, Abd) { self.magnitude(nan) } else { nan };
        }
        let ma = self.magnitude(a);
        let mb = self.magnitude(b);
        let sa = a != ma;
        let sb = b != mb;
        let neg = sa ^ sb;
        let ai = ma == self.inf();
        let bi = mb == self.inf();
        match op {
            Max | Min | MaxNum | MinNum => {
                let max = matches!(op, Max | MaxNum);
                if ma | mb == 0 {
                    return if max { a & b } else { a | b };
                }
                let less = self.cmp(a, b, false, fpcr, fpsr) == 0x8000_0000;
                if less == max {
                    b
                } else {
                    a
                }
            }
            Add | Sub | Abd => {
                let bsign = sb ^ !matches!(op, Add);
                let result = if ai && bi && sa != bsign {
                    self.invalid(fpsr)
                } else if ai {
                    a
                } else if bi {
                    self.signed(bsign, mb)
                } else {
                    let (x, xp) = self.parts(a);
                    let (y, yp) = self.parts(b);
                    // Ignore the exponent of an exact zero when aligning.
                    let power = if x == 0 {
                        yp
                    } else if y == 0 {
                        xp
                    } else {
                        xp.max(yp)
                    };
                    let guard = 120 - self.frac;
                    let align = |v, p: i32| shr_jam(u128::from(v) << guard, (power - p).max(0) as u32);
                    let x = align(x, xp);
                    let y = align(y, yp);
                    let (sign, sum) = if sa == bsign {
                        (sa, x + y)
                    } else if x == y {
                        (RoundMode::from_fpcr(fpcr) == RoundMode::Rm, 0)
                    } else if x > y {
                        (sa, x - y)
                    } else {
                        (bsign, y - x)
                    };
                    self.pack(sign, sum, power - guard as i32, fpcr, fpsr)
                };
                if matches!(op, Abd) {
                    self.magnitude(result)
                } else {
                    result
                }
            }
            Mul | MulX => {
                if (ai && mb == 0) || (bi && ma == 0) {
                    return if matches!(op, MulX) {
                        self.signed(neg, ((self.bias + 1) as u64) << self.frac)
                    } else {
                        self.invalid(fpsr)
                    };
                }
                if ai || bi {
                    return self.signed(neg, self.inf());
                }
                let (x, xp) = self.parts(a);
                let (y, yp) = self.parts(b);
                self.pack(neg, u128::from(x) * u128::from(y), xp + yp, fpcr, fpsr)
            }
            Div => {
                if (ai && bi) || (ma == 0 && mb == 0) {
                    return self.invalid(fpsr);
                }
                if ai {
                    return self.signed(neg, self.inf());
                }
                if mb == 0 {
                    *fpsr |= FPSR_DZC;
                    return self.signed(neg, self.inf());
                }
                if bi || ma == 0 {
                    return self.signed(neg, 0);
                }
                let (x, xp) = self.parts(a);
                let (y, yp) = self.parts(b);
                let shift = self.frac + 4;
                let numerator = u128::from(x) << shift;
                let divisor = u128::from(y);
                let sig = numerator / divisor | u128::from(numerator % divisor != 0);
                self.pack(neg, sig, xp - yp - shift as i32, fpcr, fpsr)
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Binary {
    Add,
    Sub,
    Mul,
    Div,
    MulX,
    Abd,
    Max,
    Min,
    MaxNum,
    MinNum,
}

macro_rules! binaries {
    ($($s:ident, $d:ident => $op:ident);* $(;)?) => {$(
        pub fn $s(a: u32, b: u32, fpcr: u32, fpsr: &mut u32) -> u32 {
            SINGLE.binary(Binary::$op, a.into(), b.into(), fpcr, fpsr) as u32
        }
        pub fn $d(a: u64, b: u64, fpcr: u32, fpsr: &mut u32) -> u64 {
            DOUBLE.binary(Binary::$op, a, b, fpcr, fpsr)
        }
    )*};
}
binaries! {
    add_f32, add_f64 => Add; sub_f32, sub_f64 => Sub;
    mul_f32, mul_f64 => Mul; div_f32, div_f64 => Div;
    mulx_f32, mulx_f64 => MulX; abd_f32, abd_f64 => Abd;
    max_f32, max_f64 => Max; min_f32, min_f64 => Min;
    maxnm_f32, maxnm_f64 => MaxNum; minnm_f32, minnm_f64 => MinNum;
}
pub fn abs_f32(x: u32) -> u32 {
    x & 0x7fff_ffff
}
pub fn neg_f32(x: u32) -> u32 {
    x ^ 0x8000_0000
}
pub fn abs_f64(x: u64) -> u64 {
    DOUBLE.magnitude(x)
}
pub fn neg_f64(x: u64) -> u64 {
    x ^ DOUBLE.sign()
}
pub fn cmp_f32(a: u32, b: u32, signal_qnan: bool, fpcr: u32, fpsr: &mut u32) -> u32 {
    SINGLE.cmp(a.into(), b.into(), signal_qnan, fpcr, fpsr)
}
pub fn cmp_f64(a: u64, b: u64, signal_qnan: bool, fpcr: u32, fpsr: &mut u32) -> u32 {
    DOUBLE.cmp(a, b, signal_qnan, fpcr, fpsr)
}
