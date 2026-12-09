//! Operations which reuse the core format, exception and rounding rules.
//! For fixed-point conversions, `fbits` is the number of fractional bits in
//! the integer operand or result (0 for integers, up to 64 for fixed point).
//! Conversion to an integer takes an explicit rounding mode after `fbits`.
//! Conversion to a floating-point encoding takes its rounding mode from FPCR.
use super::softfloat::*;

impl Format {
    pub(super) fn sqrt(self, x: u64, fpcr: u32, fpsr: &mut u32) -> u64 {
        let x = self.input(x, fpcr, fpsr);
        if let Some(n) = self.nans(&[x], fpcr, fpsr) {
            return n;
        }
        if self.magnitude(x) == 0 || x == self.inf() {
            return x;
        }
        if x & self.sign() != 0 {
            return self.invalid(fpsr);
        }
        let (sig, power) = self.parts(x);
        // Keep four extra root bits. Make the residual power of two even.
        let shift = self.frac + 8 + ((power + self.frac as i32) & 1) as u32;
        let radicand = u128::from(sig) << shift;
        let root = radicand.isqrt();
        self.pack(false, root | u128::from(root * root != radicand), (power - shift as i32) / 2, fpcr, fpsr)
    }
}

/// Little-endian limbs. Bit 190 is the leading bit of the larger summand,
/// leaving one carry bit. At near cancellation both operands fit exactly
/// (the product has at most 106 bits). A more distant tail only needs sticky.
#[derive(Clone, Copy)]
struct Accumulator([u64; 3]);

impl Accumulator {
    fn aligned(sig: u128, shift: i32) -> Self {
        let mut words = [0; 3];
        if shift < 0 {
            let v = shr_jam(sig, (-shift) as u32);
            return Self([v as u64, (v >> 64) as u64, 0]);
        }
        let start = shift as usize / 64;
        let bits = shift as u32 % 64;
        for (i, dst) in words.iter_mut().enumerate().skip(start) {
            let offset = ((i - start) * 64) as u32;
            *dst =
                if offset < bits { (sig << bits) as u64 } else { sig.checked_shr(offset - bits).unwrap_or(0) as u64 };
        }
        Self(words)
    }

    fn cmp(self, other: Self) -> core::cmp::Ordering {
        self.0.iter().rev().cmp(other.0.iter().rev())
    }

    fn combine(mut self, other: Self, subtract: bool) -> Self {
        let mut carry = subtract;
        for (x, y) in self.0.iter_mut().zip(other.0) {
            let (v, c1) = x.overflowing_add(if subtract { !y } else { y });
            let (v, c2) = v.overflowing_add(u64::from(carry));
            *x = v;
            carry = c1 || c2;
        }
        self
    }

    fn compress(self, power: i32) -> (u128, i32) {
        let [lo, mid, hi] = self.0;
        if hi != 0 {
            ((u128::from(hi) << 64) | u128::from(mid) | u128::from(lo != 0), power + 64)
        } else {
            ((u128::from(mid) << 64) | u128::from(lo), power)
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Fused {
    Madd,
    RecipStep,
    RSqrtStep,
}

impl Format {
    pub(super) fn fused(self, kind: Fused, a: u64, b: u64, c: u64, fpcr: u32, fpsr: &mut u32) -> u64 {
        let step = !matches!(kind, Fused::Madd);
        let halve = matches!(kind, Fused::RSqrtStep);
        let a = self.input(if step { a ^ self.sign() } else { a }, fpcr, fpsr);
        let b = self.input(b, fpcr, fpsr);
        let two = ((self.bias + 1) as u64) << self.frac;
        let c = self.input(if step { two | (u64::from(halve) << (self.frac - 1)) } else { c }, fpcr, fpsr);
        let ma = self.magnitude(a);
        let mb = self.magnitude(b);
        let mc = self.magnitude(c);
        let invalid_product = (ma == self.inf() && mb == 0) || (mb == self.inf() && ma == 0);
        if invalid_product && !step && !self.snan(c) {
            return self.invalid(fpsr);
        }
        if let Some(nan) = self.nans(&[c, a, b], fpcr, fpsr) {
            return nan;
        }
        if invalid_product {
            return c - u64::from(halve) * self.unit();
        }
        let ps = ((a ^ b) & self.sign()) != 0;
        let cs = c != mc;
        if ma == self.inf() || mb == self.inf() {
            if mc == self.inf() && ps != cs {
                return self.invalid(fpsr);
            }
            return self.signed(ps, self.inf());
        }
        if mc == self.inf() {
            return c;
        }
        let (x, xp) = self.parts(a);
        let (y, yp) = self.parts(b);
        let (z, zp) = self.parts(c);
        let prod = u128::from(x) * u128::from(y);
        let pp = xp + yp;
        let half_shift = i32::from(halve);
        if prod == 0 && z == 0 {
            return self.signed(if ps == cs { ps } else { RoundMode::from_fpcr(fpcr) == RoundMode::Rm }, 0);
        }
        if prod == 0 {
            return self.pack(cs, z.into(), zp - half_shift, fpcr, fpsr);
        }
        if z == 0 {
            return self.pack(ps, prod, pp - half_shift, fpcr, fpsr);
        }
        let power = (pp + prod.ilog2() as i32).max(zp + z.ilog2() as i32) - 190;
        let product = Accumulator::aligned(prod, pp - power);
        let addend = Accumulator::aligned(z.into(), zp - power);
        let (sign, total) = if ps == cs {
            (ps, product.combine(addend, false))
        } else {
            use core::cmp::Ordering::*;
            match product.cmp(addend) {
                Equal => return self.signed(RoundMode::from_fpcr(fpcr) == RoundMode::Rm, 0),
                Greater => (ps, product.combine(addend, true)),
                Less => (cs, addend.combine(product, true)),
            }
        };
        let (sig, power) = total.compress(power);
        self.pack(sign, sig, power - half_shift, fpcr, fpsr)
    }

    fn estimate(self, x: u64, rsqrt: bool, fpcr: u32, fpsr: &mut u32) -> u64 {
        let x = self.input(x, fpcr, fpsr);
        if let Some(nan) = self.nans(&[x], fpcr, fpsr) {
            return nan;
        }
        let mag = self.magnitude(x);
        let neg = mag != x;
        if mag == 0 {
            *fpsr |= FPSR_DZC;
            return self.signed(neg, self.inf());
        }
        if rsqrt && neg {
            return self.invalid(fpsr);
        }
        if mag == self.inf() {
            return self.signed(neg, 0);
        }
        let (sig, power) = self.parts(x);
        let exp = power + self.frac as i32;
        let index = (sig >> (self.frac - 8)) as u32;
        let (estimate, result_exp) = if rsqrt {
            // Midpoint of the ARM table bin in units of 1/1024. The table
            // chooses the largest b with midpoint * b^2 strictly below 2^28.
            let midpoint = if exp & 1 == 0 { (index >> 1) * 2 + 1 } else { ((index & !1) + 1) * 2 };
            let b = (((1u32 << 28) - 1) / midpoint).isqrt();
            ((b + 1) / 2, (-exp - 1).div_euclid(2))
        } else {
            if exp < -self.bias - 1 {
                return self.overflow(neg, fpcr, fpsr);
            }
            let reciprocal = (1 << 19) / (2 * index + 1);
            ((reciprocal + 1) / 2, -exp - 1)
        };
        self.pack(neg, estimate.into(), result_exp - 8, fpcr, fpsr)
    }

    fn recip_exp(self, x: u64, fpcr: u32, fpsr: &mut u32) -> u64 {
        let x = self.input(x, fpcr, fpsr);
        if let Some(nan) = self.nans(&[x], fpcr, fpsr) {
            return nan;
        }
        let exp = self.magnitude(x) >> self.frac;
        self.signed(x & self.sign() != 0, self.inf() - (exp.max(1) << self.frac))
    }

    pub(super) fn round_int(self, x: u64, mode: RoundMode, signal: bool, fpcr: u32, fpsr: &mut u32) -> u64 {
        let x = self.input(x, fpcr, fpsr);
        if let Some(nan) = self.nans(&[x], fpcr, fpsr) {
            return nan;
        }
        let (sig, power) = self.parts(x);
        if self.magnitude(x) == self.inf() || power >= 0 {
            return x;
        }
        let neg = x & self.sign() != 0;
        let (whole, lost) = round_shift(sig.into(), -power, neg, mode);
        if lost && signal {
            *fpsr |= FPSR_IXC;
        }
        self.pack(neg, whole, 0, fpcr, fpsr)
    }

    pub(super) fn convert(self, dst: Format, x: u64, odd: bool, fpcr: u32, fpsr: &mut u32) -> u64 {
        let x = self.input(x, fpcr, fpsr);
        let mag = self.magnitude(x);
        let neg = x != mag;
        if !self.ahp(fpcr) && mag >= self.inf() {
            if dst.ahp(fpcr) {
                *fpsr |= FPSR_IOC;
                return dst.signed(neg, if mag == self.inf() { dst.sign() - 1 } else { 0 });
            }
            if mag == self.inf() {
                return dst.signed(neg, dst.inf());
            }
            if self.snan(x) {
                *fpsr |= FPSR_IOC;
            }
            if fpcr & FPCR_DN != 0 {
                return dst.nan();
            }
            let payload = ((u128::from(mag & (self.unit() - 1)) << dst.frac) >> self.frac) as u64;
            return dst.signed(neg, dst.nan() | payload);
        }
        let (sig, power) = self.parts(x);
        if odd {
            // Truncate, then jam inexact into the result even if the caller
            // already had IXC set before the conversion.
            let mut flags = 0;
            let v = dst.pack(neg, sig.into(), power, fpcr | (3 << FPCR_RMODE_SHIFT), &mut flags);
            *fpsr |= flags;
            v | u64::from(flags & FPSR_IXC != 0)
        } else {
            dst.pack(neg, sig.into(), power, fpcr, fpsr)
        }
    }

    pub(super) fn to_int(
        self,
        x: u64,
        bits: u32,
        signed: bool,
        fbits: u32,
        mode: RoundMode,
        fpcr: u32,
        fpsr: &mut u32,
    ) -> u64 {
        let x = self.input(x, fpcr, fpsr);
        if self.is_nan(x) {
            *fpsr |= FPSR_IOC;
            return 0;
        }
        let neg = x & self.sign() != 0;
        let limit = if signed {
            (1u128 << (bits - 1)) - u128::from(!neg)
        } else if neg {
            0
        } else {
            (1u128 << bits) - 1
        };
        let (sig, power) = self.parts(x);
        let power = power + fbits.min(64) as i32;
        let (whole, lost) = if self.magnitude(x) == self.inf() || (sig != 0 && power + sig.ilog2() as i32 >= 64) {
            (limit + 1, false)
        } else {
            round_shift(sig.into(), -power, neg, mode)
        };
        if whole > limit {
            *fpsr |= FPSR_IOC;
        } else if lost {
            *fpsr |= FPSR_IXC;
        }
        let magnitude = whole.min(limit) as u64;
        if neg {
            magnitude.wrapping_neg()
        } else {
            magnitude
        }
    }

    pub(super) fn from_int(self, x: u64, signed: bool, fbits: u32, fpcr: u32, fpsr: &mut u32) -> u64 {
        // Signed word operands are sign-extended by the caller.
        let neg = signed && x >> 63 != 0;
        let mag = if neg { x.wrapping_neg() } else { x };
        self.pack(neg, mag.into(), -(fbits.min(64) as i32), fpcr, fpsr)
    }
}

macro_rules! float_ops {
    ($ty:ty, $fmt:ident, $sqrt:ident, $fma:ident, $recs:ident, $sqs:ident, $rece:ident, $sqe:ident, $recx:ident, $rnd:ident) => {
        pub fn $sqrt(x: $ty, fpcr: u32, fpsr: &mut u32) -> $ty {
            $fmt.sqrt(x.into(), fpcr, fpsr) as $ty
        }
        pub fn $fma(a: $ty, b: $ty, c: $ty, fpcr: u32, fpsr: &mut u32) -> $ty {
            $fmt.fused(Fused::Madd, a.into(), b.into(), c.into(), fpcr, fpsr) as $ty
        }
        pub fn $recs(a: $ty, b: $ty, fpcr: u32, fpsr: &mut u32) -> $ty {
            $fmt.fused(Fused::RecipStep, a.into(), b.into(), 0, fpcr, fpsr) as $ty
        }
        pub fn $sqs(a: $ty, b: $ty, fpcr: u32, fpsr: &mut u32) -> $ty {
            $fmt.fused(Fused::RSqrtStep, a.into(), b.into(), 0, fpcr, fpsr) as $ty
        }
        pub fn $rece(x: $ty, fpcr: u32, fpsr: &mut u32) -> $ty {
            $fmt.estimate(x.into(), false, fpcr, fpsr) as $ty
        }
        pub fn $sqe(x: $ty, fpcr: u32, fpsr: &mut u32) -> $ty {
            $fmt.estimate(x.into(), true, fpcr, fpsr) as $ty
        }
        pub fn $recx(x: $ty, fpcr: u32, fpsr: &mut u32) -> $ty {
            $fmt.recip_exp(x.into(), fpcr, fpsr) as $ty
        }
        pub fn $rnd(x: $ty, mode: RoundMode, signal_inexact: bool, fpcr: u32, fpsr: &mut u32) -> $ty {
            $fmt.round_int(x.into(), mode, signal_inexact, fpcr, fpsr) as $ty
        }
    };
}
float_ops!(u32, SINGLE, sqrt_f32, fma_f32, frecps_f32, frsqrts_f32, frecpe_f32, frsqrte_f32, frecpx_f32, round_int_f32);
float_ops!(u64, DOUBLE, sqrt_f64, fma_f64, frecps_f64, frsqrts_f64, frecpe_f64, frsqrte_f64, frecpx_f64, round_int_f64);

macro_rules! convert {
    ($name:ident, $src:ident, $s:ty, $dst:ident, $d:ty, $odd:expr) => {
        pub fn $name(x: $s, fpcr: u32, fpsr: &mut u32) -> $d {
            $src.convert($dst, x.into(), $odd, fpcr, fpsr) as $d
        }
    };
}
convert!(f32_to_f64, SINGLE, u32, DOUBLE, u64, false);
convert!(f64_to_f32, DOUBLE, u64, SINGLE, u32, false);
convert!(f64_to_f32_round_odd, DOUBLE, u64, SINGLE, u32, true);
convert!(f16_to_f32, HALF, u16, SINGLE, u32, false);
convert!(f16_to_f64, HALF, u16, DOUBLE, u64, false);
convert!(f32_to_f16, SINGLE, u32, HALF, u16, false);
convert!(f64_to_f16, DOUBLE, u64, HALF, u16, false);

macro_rules! fixed {
    ($fmt:ident, $f:ty, $i:ty, $signed:expr, $to:ident, $from:ident) => {
        pub fn $to(x: $f, fbits: u32, mode: RoundMode, fpcr: u32, fpsr: &mut u32) -> $i {
            $fmt.to_int(x.into(), <$i>::BITS, $signed, fbits, mode, fpcr, fpsr) as $i
        }
        pub fn $from(x: $i, fbits: u32, fpcr: u32, fpsr: &mut u32) -> $f {
            $fmt.from_int(x as u64, $signed, fbits, fpcr, fpsr) as $f
        }
    };
}
fixed!(SINGLE, u32, i32, true, f32_to_i32, i32_to_f32);
fixed!(SINGLE, u32, u32, false, f32_to_u32, u32_to_f32);
fixed!(SINGLE, u32, i64, true, f32_to_i64, i64_to_f32);
fixed!(SINGLE, u32, u64, false, f32_to_u64, u64_to_f32);
fixed!(DOUBLE, u64, i32, true, f64_to_i32, i32_to_f64);
fixed!(DOUBLE, u64, u32, false, f64_to_u32, u32_to_f64);
fixed!(DOUBLE, u64, i64, true, f64_to_i64, i64_to_f64);
fixed!(DOUBLE, u64, u64, false, f64_to_u64, u64_to_f64);

pub fn decode_fp_imm8_f32(imm8: u8) -> u32 {
    expand_imm(SINGLE, imm8) as u32
}
pub fn decode_fp_imm8_f64(imm8: u8) -> u64 {
    expand_imm(DOUBLE, imm8)
}

pub(super) fn expand_imm(fmt: Format, imm: u8) -> u64 {
    let exponent = i32::from((imm >> 4) & 3) + if imm & 64 == 0 { 1 } else { -3 };
    fmt.signed(imm >> 7 != 0, (((exponent + fmt.bias) as u64) << fmt.frac) | (u64::from(imm & 15) << (fmt.frac - 4)))
}
