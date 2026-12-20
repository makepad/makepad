//! Arithmetic on flattened IR values. Matrices are stored column-major and
//! comparison results are full lane masks, so logical operations are bitwise.
use super::{ShaderBuilder, Value};
use crate::isa::{Add, Cond, Mul, Unpack};
use makepad_shader::shader_ir::{BinOp, Builtin, IrScalar, IrTy};
use core::f32::consts;

pub(super) fn lane(v: &[Value], i: usize) -> Value {
    v[if v.len() == 1 { 0 } else { i }]
}

impl ShaderBuilder {
    fn product(&mut self, a: Value, b: Value) -> Value {
        self.mul(Mul::Fmul, a, b)
    }

    fn scaled(&mut self, a: Value, factor: f32) -> Value {
        let scale = self.float(factor);
        self.product(a, scale)
    }

    fn div(&mut self, a: Value, b: Value) -> Value {
        let inv = self.unary(Add::Recip, b);
        self.product(a, inv)
    }

    fn int_product(&mut self, a: Value, b: Value) -> Value {
        // Only the bottom eight bits of the two cross products survive.
        let shift = self.bits(24);
        let ah = self.binary(Add::Shr, a, shift);
        let bh = self.binary(Add::Shr, b, shift);
        let lo = self.mul(Mul::Umul24, a, b);
        let ab = self.mul(Mul::Umul24, a, bh);
        let ba = self.mul(Mul::Umul24, b, ah);
        let sum = self.binary(Add::Add, ab, ba);
        let carry = self.binary(Add::Shl, sum, shift);
        self.binary(Add::Add, lo, carry)
    }

    fn apply_sign(&mut self, value: Value, mask: Value) -> Value {
        let bits = self.binary(Add::Xor, value, mask);
        self.binary(Add::Sub, bits, mask)
    }

    fn int_div(&mut self, x: Value, y: Value, signed: bool, remainder: bool) -> Value {
        // Restoring division keeps all 32 input bits, including integers
        // outside the exactly representable f32 range.
        let zero = self.bits(0);
        let high = self.bits(31);
        let (mut numerator, divisor, sign) = if signed {
            let a = self.binary(Add::Asr, x, high);
            let b = self.binary(Add::Asr, y, high);
            let sign = if remainder { a } else { self.binary(Add::Xor, a, b) };
            (self.apply_sign(x, a), self.apply_sign(y, b), sign)
        } else { (x, y, zero) };
        let mut r = zero;
        let mut q = zero;
        for _ in 0..u32::BITS {
            let bit = self.binary(Add::Shr, numerator, high);
            numerator = self.binary(Add::Add, numerator, numerator);
            let twice = self.binary(Add::Add, r, r);
            r = self.binary(Add::Or, twice, bit);
            let max = self.binary(Add::Umax, r, divisor);
            let take = self.compare(Add::Xor, Cond::PUSHZ, false, r, max);
            let sub = self.binary(Add::And, divisor, take);
            r = self.binary(Add::Sub, r, sub);
            if !remainder {
                let twice = self.binary(Add::Add, q, q);
                q = self.binary(Add::Sub, twice, take);
            }
        }
        let result = if remainder { r } else { q };
        if signed { self.apply_sign(result, sign) } else { result }
    }

    pub(super) fn scalar(&mut self, op: BinOp, sc: IrScalar, x: Value, y: Value) -> Result<Value, String> {
        use BinOp::{BitAnd, BitOr, BitXor, Div, Eq, Ge, Gt, Le, LogicAnd, LogicOr, Lt, Ne, Rem, Shl, Shr};
        let float = sc.is_float();
        Ok(match op {
            BinOp::Add => self.binary(if float { Add::Fadd } else { Add::Add }, x, y),
            BinOp::Sub => self.binary(if float { Add::Fsub } else { Add::Sub }, x, y),
            BinOp::Mul if float => self.product(x, y),
            BinOp::Mul => self.int_product(x, y),
            Div if float => self.div(x, y),
            Rem if float => {
                let ratio = self.div(x, y);
                let floor = self.unary(Add::Ffloor, ratio);
                let term = self.product(floor, y);
                self.binary(Add::Fsub, x, term)
            }
            Div | Rem => self.int_div(x, y, sc.is_signed(), op == Rem),
            Shl => self.binary(Add::Shl, x, y),
            Shr => self.binary(if sc.is_signed() { Add::Asr } else { Add::Shr }, x, y),
            BitAnd | LogicAnd => self.binary(Add::And, x, y),
            BitOr | LogicOr => self.binary(Add::Or, x, y),
            BitXor => self.binary(Add::Xor, x, y),
            Eq | Ne => self.compare(if float { Add::Fcmp } else { Add::Xor },
                Cond::PUSHZ, op == Ne, x, y),
            Lt | Le | Gt | Ge => {
                let (a, b) = if matches!(op, Gt | Le) { (y, x) } else { (x, y) };
                let invert = matches!(op, Le | Ge);
                if float {
                    self.compare(Add::Fcmp, Cond::PUSHN, invert, a, b)
                } else {
                    // Comparing by subtraction alone overflows near the sign bit.
                    let max = if sc.is_signed() { Add::Max } else { Add::Umax };
                    let upper = self.binary(max, a, b);
                    self.compare(Add::Xor, Cond::PUSHZ, !invert, upper, a)
                }
            }
        })
    }

    pub(super) fn cast(&mut self, x: Value, from: IrScalar, to: IrScalar) -> Value {
        if to == IrScalar::Bool {
            let zero = self.bits(0);
            let op = if from.is_float() { Add::Fcmp } else { Add::Xor };
            self.compare(op, Cond::PUSHZ, true, x, zero)
        } else if from == IrScalar::Bool {
            let one = self.bits(if to.is_float() { 1f32.to_bits() } else { 1 });
            self.binary(Add::And, x, one)
        } else if from.is_float() == to.is_float() {
            x
        } else if from.is_float() {
            self.unary(if to.is_signed() { Add::Ftoiz } else { Add::Ftouz }, x)
        } else {
            self.unary(if from.is_signed() { Add::Itof } else { Add::Utof }, x)
        }
    }

    fn dot(&mut self, a: &[Value], b: &[Value]) -> Value {
        let mut sum = self.product(a[0], b[0]);
        for (&x, &y) in a.iter().zip(b).skip(1) {
            let xy = self.product(x, y);
            sum = self.binary(Add::Fadd, sum, xy);
        }
        sum
    }

    pub(super) fn arithmetic(&mut self, op: BinOp, sc: IrScalar, left: (&IrTy, &[Value]),
        right: (&IrTy, &[Value])) -> Result<Vec<Value>, String>
    {
        let ((ta, a), (tb, b)) = (left, right);
        if op == BinOp::Mul {
            let shape = match (ta, tb) {
                (IrTy::Mat(k, r), IrTy::Mat(c, n)) if k == n => Some((*r, *k, *c)),
                (IrTy::Mat(k, r), IrTy::Vec(n, _)) if k == n => Some((*r, *k, 1)),
                (IrTy::Vec(k, _), IrTy::Mat(c, n)) if k == n => Some((1, *k, *c)),
                _ => None,
            };
            if let Some((rows, inner, cols)) = shape {
                let mut out = Vec::new();
                for col in 0..cols as usize {
                    for row in 0..rows as usize {
                        let lhs: Vec<_> = (0..inner as usize).map(|i| a[i * rows as usize + row]).collect();
                        let start = col * inner as usize;
                        out.push(self.dot(&lhs, &b[start..start + inner as usize]));
                    }
                }
                return Ok(out);
            }
        }
        if a.len() != b.len() && a.len() != 1 && b.len() != 1 {
            return Err(format!("incompatible operands for {op:?}"));
        }
        (0..a.len().max(b.len())).map(|i| self.scalar(op, sc, lane(a, i), lane(b, i))).collect()
    }

    fn sqrt(&mut self, x: Value) -> Value {
        let inv = self.unary(Add::Rsqrt, x);
        let root = self.product(x, inv);
        let zero = self.bits(0);
        let is_zero = self.compare(Add::Fcmp, Cond::PUSHZ, false, x, zero);
        self.select(is_zero, zero, root)
    }

    fn sin(&mut self, x: Value, cosine: bool) -> Value {
        // Provisional SFU convention: sin(pi * x) on [-0.5, 0.5].
        let mut turns = self.scaled(x, 1.0 / consts::TAU);
        if cosine {
            let quarter = self.float(0.25);
            turns = self.binary(Add::Fadd, turns, quarter);
        }
        let whole = self.unary(Add::Fround, turns);
        let t = self.binary(Add::Fsub, turns, whole);
        let phase = self.binary(Add::Fadd, t, t);
        let abs = self.unpack(phase, Unpack::Abs);
        let one = self.float(1.);
        let reflected = self.binary(Add::Fsub, one, abs);
        let arg = self.binary(Add::Fmin, abs, reflected);
        let sine = self.unary(Add::Sin, arg);
        let sign = self.bits(1 << 31);
        let negative = self.binary(Add::And, phase, sign);
        self.binary(Add::Xor, sine, negative)
    }

    fn atan2(&mut self, y: Value, x: Value) -> Value {
        let ax = self.unpack(x, Unpack::Abs);
        let ay = self.unpack(y, Unpack::Abs);
        let hi = self.binary(Add::Fmax, ax, ay);
        let lo = self.binary(Add::Fmin, ax, ay);
        let z = self.div(lo, hi);
        // Reduce to |t| <= tan(pi/8) before the odd Taylor polynomial.
        let threshold = self.float(consts::SQRT_2 - 1.0);
        let small = self.compare(Add::Fcmp, Cond::PUSHN, false, z, threshold);
        let one = self.float(1.);
        let num = self.binary(Add::Fsub, z, one);
        let den = self.binary(Add::Fadd, z, one);
        let reduced = self.div(num, den);
        let t = self.select(small, z, reduced);
        let t2 = self.product(t, t);
        let mut p = self.float(1.0 / 13.0);
        for k in [-11., 9., -7., 5., -3., 1.] {
            let c = self.float(1. / k);
            let term = self.product(p, t2);
            p = self.binary(Add::Fadd, c, term);
        }
        let angle = self.product(t, p);
        let quarter = self.float(consts::FRAC_PI_4);
        let shifted = self.binary(Add::Fadd, angle, quarter);
        let angle = self.select(small, angle, shifted);
        let half = self.float(consts::FRAC_PI_2);
        let flipped = self.binary(Add::Fsub, half, angle);
        let steep = self.compare(Add::Fcmp, Cond::PUSHN, false, ax, ay);
        let angle = self.select(steep, flipped, angle);
        let pi = self.float(consts::PI);
        let flipped = self.binary(Add::Fsub, pi, angle);
        let zero = self.bits(0);
        let left = self.compare(Add::Fcmp, Cond::PUSHN, false, x, zero);
        let angle = self.select(left, flipped, angle);
        let sign = self.bits(1 << 31);
        let negative = self.binary(Add::And, y, sign);
        self.binary(Add::Xor, angle, negative)
    }

    pub(super) fn builtin(&mut self, op: Builtin, sc: IrScalar, args: &[Vec<Value>])
        -> Result<Vec<Value>, String>
    {
        use Builtin::*;
        let a = args.first().ok_or_else(|| format!("unsupported builtin {op:?}"))?;
        match op {
            Dot => return Ok(vec![self.dot(a, &args[1])]),
            Normalize | Length | Distance => {
                let delta;
                let v = if op == Distance {
                    delta = a.iter().zip(&args[1]).map(|(&x, &y)| self.binary(Add::Fsub, x, y)).collect::<Vec<_>>();
                    &delta
                } else { a };
                let length2 = self.dot(v, v);
                if op != Normalize { return Ok(vec![self.sqrt(length2)]); }
                let inv = self.unary(Add::Rsqrt, length2);
                return Ok(v.iter().map(|&x| self.product(x, inv)).collect());
            }
            Cross => {
                let b = &args[1];
                return Ok([(1, 2), (2, 0), (0, 1)].into_iter().map(|(i, j)| {
                    let p = self.product(a[i], b[j]);
                    let q = self.product(a[j], b[i]);
                    self.binary(Add::Fsub, p, q)
                }).collect());
            }
            Unpack2f16 | Unpack2x16Float => {
                return Ok(vec![self.unpack(a[0], Unpack::Low), self.unpack(a[0], Unpack::High)]);
            }
            Unpack2x16Unorm | Unpack2x16Snorm => {
                let pair = if op == Unpack2x16Unorm { [Mul::Funpackunormlo, Mul::Funpackunormhi] }
                    else { [Mul::Funpacksnormlo, Mul::Funpacksnormhi] };
                return Ok(pair.into_iter().map(|op| self.convert(op, a[0])).collect());
            }
            Unpack4u8 | Unpack4x8Unorm => {
                let mask = self.bits(255);
                return Ok((0..4).map(|i| {
                    let shift = self.bits(i * 8);
                    let x = self.binary(Add::Shr, a[0], shift);
                    let x = self.binary(Add::And, x, mask);
                    let x = self.unary(Add::Utof, x);
                    self.scaled(x, 1. / 255.)
                }).collect());
            }
            _ => {}
        }
        let (min, max) = if sc.is_float() { (Add::Fmin, Add::Fmax) }
            else if sc.is_signed() { (Add::Min, Add::Max) } else { (Add::Umin, Add::Umax) };
        let n = args.iter().map(Vec::len).max().unwrap_or(0);
        let mut result = Vec::with_capacity(n);
        for i in 0..n {
            let x = lane(a, i);
            let y = || lane(&args[1], i);
            let z = || lane(&args[2], i);
            let v = match op {
                Abs if sc.is_float() => self.unpack(x, Unpack::Abs),
                Abs => {
                    let neg = self.unary(Add::Neg, x);
                    self.binary(Add::Max, x, neg)
                }
                Floor => self.unary(Add::Ffloor, x),
                Ceil => self.unary(Add::Fceil, x),
                Trunc => self.unary(Add::Ftrunc, x),
                Round => self.unary(Add::Fround, x),
                Fract => {
                    let floor = self.unary(Add::Ffloor, x);
                    self.binary(Add::Fsub, x, floor)
                }
                Dpdx => self.unary(Add::Fdx, x),
                Dpdy => self.unary(Add::Fdy, x),
                Min => self.binary(min, x, y()),
                Max => self.binary(max, x, y()),
                Clamp => {
                    let v = self.binary(max, x, y());
                    self.binary(min, v, z())
                }
                Mix | Fma => {
                    let (a, b, c) = if op == Mix { (self.binary(Add::Fsub, y(), x), z(), x) }
                        else { (x, y(), z()) };
                    let ab = self.product(a, b);
                    self.binary(Add::Fadd, ab, c)
                }
                Sign | Step => {
                    let zero = self.bits(0);
                    let one = self.float(1.);
                    if op == Step {
                        let less = self.compare(Add::Fcmp, Cond::PUSHN, false, y(), x);
                        self.select(less, zero, one)
                    } else {
                        let minus = self.float(-1.);
                        let less = self.compare(Add::Fcmp, Cond::PUSHN, false, x, zero);
                        let eq = self.compare(Add::Fcmp, Cond::PUSHZ, false, x, zero);
                        let sign = self.select(less, minus, one);
                        self.select(eq, zero, sign)
                    }
                }
                Smoothstep => {
                    let at = self.binary(Add::Fsub, z(), x);
                    let range = self.binary(Add::Fsub, y(), x);
                    let ratio = self.div(at, range);
                    let t = self.unpack(ratio, Unpack::Sat);
                    let t2 = self.product(t, t);
                    let three = self.float(3.);
                    let twice = self.binary(Add::Fadd, t, t);
                    let factor = self.binary(Add::Fsub, three, twice);
                    self.product(t2, factor)
                }
                InverseSqrt => self.unary(Add::Rsqrt, x),
                Sqrt => self.sqrt(x),
                Exp2 => self.unary(Add::Exp, x),
                Log2 => self.unary(Add::Log, x),
                Exp => {
                    let exponent = self.scaled(x, consts::LOG2_E);
                    self.unary(Add::Exp, exponent)
                }
                Log => {
                    let log2 = self.unary(Add::Log, x);
                    self.scaled(log2, consts::LN_2)
                }
                Pow => {
                    let log2 = self.unary(Add::Log, x);
                    let exponent = self.product(log2, y());
                    self.unary(Add::Exp, exponent)
                }
                Sin | Cos => self.sin(x, op == Cos),
                Tan => {
                    let sine = self.sin(x, false);
                    let cosine = self.sin(x, true);
                    self.div(sine, cosine)
                }
                Radians => self.scaled(x, consts::PI / 180.),
                Degrees => self.scaled(x, 180. / consts::PI),
                Atan => {
                    let one = self.float(1.);
                    self.atan2(x, one)
                }
                Atan2 => self.atan2(x, y()),
                _ => return Err(format!("unsupported draw builtin {op:?}")),
            };
            result.push(v);
        }
        Ok(result)
    }
}
