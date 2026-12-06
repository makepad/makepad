//! `ToNumeric`, `ToBigInt` and the BigInt halves of the operators
//! (ECMA-262 §7.1.3, §7.1.13, §6.1.6.2).
//!
//! A BigInt is a heap leaf. Allocation never collects, so a fresh one is
//! safe until the next call that can run script; a value held across such a
//! call is rooted first.

use super::ops::float_binop;
use super::*;
use crate::bigint::{BigIntError, JsBigInt, MAX_BIGINT_BITS};
use crate::gc::BIGINT_BYTES;
use crate::value::Hint;
use std::cmp::Ordering;

pub(crate) enum Numeric {
    Num(f64),
    Big(JsValue),
}

const MIX_MESSAGE: &str = "Cannot mix BigInt and other types, use explicit conversions";

/// Fuel for an O(n·m) limb operation.
fn limb_units(n: usize, m: usize) -> u64 {
    (n as u64).saturating_mul(m as u64) / 64 + 1
}

impl Vm {
    pub fn new_bigint(&mut self, b: JsBigInt) -> JsResult<JsValue> {
        self.check_alloc(BIGINT_BYTES + b.byte_size())?;
        Ok(JsValue::from_bigint(self.heap.alloc_bigint(b)))
    }

    pub fn bigint_of(&self, v: JsValue) -> Option<&JsBigInt> {
        v.as_bigint().map(|id| self.heap.bigint(id))
    }

    pub(crate) fn bigint_error(&mut self, e: BigIntError) -> JsException {
        self.range_error(match e {
            BigIntError::DivisionByZero => "Division by zero",
            BigIntError::NegativeExponent => "Exponent must be non-negative",
            BigIntError::TooLarge => "Maximum BigInt size exceeded",
        })
    }

    /// `StringToBigInt`, charged for its O(n²) radix conversion.
    pub(crate) fn parse_bigint(&mut self, text: &str) -> JsResult<Option<JsBigInt>> {
        self.charge_fuel(limb_units(text.len() / 8, text.len() / 8))?;
        Ok(JsBigInt::parse_string(text))
    }

    /// `BigInt::toString(radix)`, charged for its O(n²) radix conversion.
    pub(crate) fn bigint_to_string(&mut self, v: JsValue, radix: u32) -> JsResult<String> {
        let limbs = self.bigint_of(v).map_or(0, JsBigInt::limbs);
        self.charge_fuel(limb_units(limbs, limbs))?;
        self.check_string_len(limbs.saturating_mul(32))?;
        Ok(self.bigint_of(v).map_or_else(String::new, |b| b.to_string_radix(radix)))
    }
}

impl JsContext<'_> {
    /// `ToNumeric`: `ToPrimitive(number)`, then a BigInt as it is or
    /// `ToNumber`.
    pub(crate) fn to_numeric(&mut self, v: JsValue) -> JsResult<Numeric> {
        let p = self.to_primitive(v, Hint::Number)?;
        if p.is_bigint() {
            Ok(Numeric::Big(p))
        } else {
            Ok(Numeric::Num(self.to_number(p)?))
        }
    }

    /// `ToBigInt`
    pub fn to_bigint(&mut self, v: JsValue) -> JsResult<JsValue> {
        let p = self.to_primitive(v, Hint::Number)?;
        if p.is_bigint() {
            return Ok(p);
        }
        if let Some(b) = p.as_bool() {
            return self.vm.new_bigint(JsBigInt::from_u64(b as u64));
        }
        if let Some(s) = p.as_str_id() {
            let text = self.vm.heap.str(s).clone();
            return match self.vm.parse_bigint(&text)? {
                Some(b) => self.vm.new_bigint(b),
                None => {
                    let shown: String = text.chars().take(64).collect();
                    Err(self.vm.throw_error(ErrorKind::SyntaxError, &format!("Cannot convert {shown} to a BigInt")))
                }
            };
        }
        let what = if p.is_symbol() { "a Symbol value".into() } else { self.to_string(p)? };
        Err(self.vm.type_error(&format!("Cannot convert {what} to a BigInt")))
    }

    /// A binary operator whose operands are not both numbers: both go
    /// through `ToNumeric`, left first.
    pub(crate) fn binary_slow(&mut self, op: Op, a: JsValue, b: JsValue) -> JsResult<JsValue> {
        let x = self.to_numeric(a)?;
        // The left result is not on the stack: root it while the right
        // operand's `valueOf` runs.
        let mark = self.root_mark();
        if let Numeric::Big(v) = x {
            self.root(v);
        }
        let y = self.to_numeric(b);
        self.root_reset(mark);
        match (x, y?) {
            (Numeric::Num(x), Numeric::Num(y)) => Ok(float_binop(op, x, y)),
            (Numeric::Big(x), Numeric::Big(y)) => self.vm.bigint_binop(op, x, y),
            _ => Err(self.vm.type_error(MIX_MESSAGE)),
        }
    }

    /// `-x`, `++x`, `--x`, `~x`, `+x` and the postfix `ToNumeric` on an
    /// operand that is not a number.
    pub(super) fn unary_numeric(&mut self, op: Op) -> JsResult<()> {
        let v = *self.vm.stack.last().expect("operand");
        let r = match self.to_numeric(v)? {
            Numeric::Num(n) => match op {
                Op::Neg => JsValue::number(-n),
                Op::Inc => JsValue::number(n + 1.0),
                Op::Dec => JsValue::number(n - 1.0),
                Op::BitNot => JsValue::from_i32(!f64_to_int32(n)),
                _ => JsValue::number(n),
            },
            Numeric::Big(big) => {
                let x = self.vm.bigint_of(big).expect("bigint");
                let one = JsBigInt::from_u64(1);
                let r = match op {
                    Op::Neg => x.neg(),
                    Op::Inc => x.add(&one),
                    Op::Dec => x.sub(&one),
                    Op::BitNot => x.bit_not(),
                    Op::Pos => return Err(self.vm.type_error("Cannot convert a BigInt value to a number")),
                    _ => return self.replace_top(big),
                };
                self.vm.new_bigint(r)?
            }
        };
        self.replace_top(r)
    }

    fn replace_top(&mut self, v: JsValue) -> JsResult<()> {
        *self.vm.stack.last_mut().expect("operand") = v;
        Ok(())
    }

    /// How BigInt `big` orders against the primitive `other`; `None` when
    /// they do not compare (a NaN, or a string that is no integer).
    fn bigint_cmp(&mut self, big: JsValue, other: JsValue) -> JsResult<Option<Ordering>> {
        if let Some(s) = other.as_str_id() {
            let text = self.vm.heap.str(s).clone();
            let parsed = self.vm.parse_bigint(&text)?;
            return Ok(parsed.map(|p| self.vm.bigint_of(big).expect("bigint").cmp(&p)));
        }
        if let Some(o) = self.vm.bigint_of(other) {
            return Ok(Some(self.vm.bigint_of(big).expect("bigint").cmp(o)));
        }
        let n = self.to_number(other)?;
        Ok(self.vm.bigint_of(big).expect("bigint").cmp_f64(n))
    }

    /// `a < b` for primitives of which at least one is a BigInt.
    pub(crate) fn bigint_less_than(&mut self, a: JsValue, b: JsValue) -> JsResult<Option<bool>> {
        if a.is_bigint() {
            Ok(self.bigint_cmp(a, b)?.map(Ordering::is_lt))
        } else {
            Ok(self.bigint_cmp(b, a)?.map(Ordering::is_gt))
        }
    }

    /// `a == b` for primitives of which at least one is a BigInt and
    /// neither is `null` or `undefined`.
    pub(crate) fn bigint_loose_equals(&mut self, a: JsValue, b: JsValue) -> JsResult<bool> {
        let (big, other) = if a.is_bigint() { (a, b) } else { (b, a) };
        if other.is_symbol() {
            return Ok(false);
        }
        Ok(self.bigint_cmp(big, other)? == Some(Ordering::Equal))
    }
}

impl Vm {
    /// A binary operator on two BigInts. The quadratic ones are charged
    /// before they run, and a result that could not fit the heap fails
    /// before it is built.
    fn bigint_binop(&mut self, op: Op, a: JsValue, b: JsValue) -> JsResult<JsValue> {
        let (x, y) = (self.bigint_of(a).expect("bigint"), self.bigint_of(b).expect("bigint"));
        let (n, m) = (x.limbs(), y.limbs());
        // The shift count's magnitude; past 64 bits every count acts alike.
        let amount = if y.bit_len() > 64 {
            u64::MAX
        } else if y.is_negative() {
            y.to_u64_wrapping().wrapping_neg()
        } else {
            y.to_u64_wrapping()
        };
        // Fuel for an operator that walks its operands once.
        let linear = limb_units(n.max(m), 1);
        let (units, result_bits) = match op {
            Op::Mul => (limb_units(n, m), x.bit_len() + y.bit_len()),
            Op::Div | Op::Rem => (limb_units(n, m), 0),
            Op::Pow => {
                let bits = if y.is_negative() || y.bit_len() > 32 { u64::MAX } else { x.bit_len().saturating_mul(amount) };
                // Square and multiply is dominated by its last squarings.
                let limbs = if bits > MAX_BIGINT_BITS || x.bit_len() <= 1 { 0 } else { (bits / 32) as usize };
                (limb_units(limbs, limbs).saturating_mul(2), if limbs == 0 { 0 } else { bits })
            }
            Op::Shl if !y.is_negative() && !x.is_zero() => (linear, x.bit_len().saturating_add(amount)),
            Op::Shr if y.is_negative() && !x.is_zero() => (linear, x.bit_len().saturating_add(amount)),
            Op::UShr => return Err(self.type_error("BigInts have no unsigned right shift, use >> instead")),
            _ => (linear, 0),
        };
        self.charge_fuel(units)?;
        if result_bits <= MAX_BIGINT_BITS {
            self.check_alloc((result_bits / 8) as usize)?;
        }
        let (x, y) = (self.bigint_of(a).expect("bigint"), self.bigint_of(b).expect("bigint"));
        let shift = |left: bool| if left { x.shl(amount) } else { Ok(x.shr(amount)) };
        let r = match op {
            Op::Add => Ok(x.add(y)),
            Op::Sub => Ok(x.sub(y)),
            Op::Mul => x.mul(y),
            Op::Div => x.div_rem(y).map(|(q, _)| q),
            Op::Rem => x.div_rem(y).map(|(_, r)| r),
            Op::Pow => x.pow(y),
            Op::BitAnd => Ok(x.bit_and(y)),
            Op::BitOr => Ok(x.bit_or(y)),
            Op::BitXor => Ok(x.bit_xor(y)),
            Op::Shl => shift(!y.is_negative()),
            _ => shift(y.is_negative()),
        };
        match r {
            Ok(r) => self.new_bigint(r),
            Err(e) => Err(self.bigint_error(e)),
        }
    }
}
