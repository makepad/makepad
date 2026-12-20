//! Arbitrary-precision decimal math (`ToIntlMathematicalValue`) and all 9 ECMA-402
//! rounding modes + 15 rounding increments for `Intl.NumberFormat` and `Intl.PluralRules`.

use crate::error::JsResult;
use crate::value::{Hint, JsValue};
use crate::vm::JsContext;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MathVal {
    NaN,
    Infinity { negative: bool },
    Finite(Decimal),
}

/// Non-negative decimal `0.d[0]d[1]... × 10^exp` (no leading or trailing zeros;
/// zero has `digits.is_empty()` and `exp == 0`), plus `negative` sign bit (preserves `-0`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Decimal {
    pub digits: Vec<u8>,
    pub exp: i64,
    pub negative: bool,
}

impl Decimal {
    pub(crate) fn zero(negative: bool) -> Self {
        Decimal { digits: Vec::new(), exp: 0, negative }
    }

    pub(crate) fn is_zero(&self) -> bool {
        self.digits.is_empty()
    }

    pub(crate) fn normalize(&mut self) {
        let leading = self.digits.iter().take_while(|&&d| d == 0).count();
        if leading > 0 {
            self.digits.drain(..leading);
            self.exp -= leading as i64;
        }
        while self.digits.last() == Some(&0) {
            self.digits.pop();
        }
        if self.digits.is_empty() {
            self.exp = 0;
        }
    }

    /// Parses plain decimal digits with optional `.` and exponent (already stripped of sign).
    pub(crate) fn parse_unsigned(text: &str, negative: bool) -> Option<Self> {
        let (mantissa, exp_part) = match text.find(['e', 'E']) {
            Some(i) => (&text[..i], Some(&text[i + 1..])),
            None => (text, None),
        };
        let exp_shift: i64 = match exp_part {
            Some(e) => {
                if e.is_empty() {
                    return None;
                }
                let (esign, edig) = if let Some(r) = e.strip_prefix('+') {
                    (1i64, r)
                } else if let Some(r) = e.strip_prefix('-') {
                    (-1i64, r)
                } else {
                    (1i64, e)
                };
                if edig.is_empty() || !edig.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                let mag: i64 = edig.parse().unwrap_or(1_000_000_000);
                esign.saturating_mul(mag.clamp(0, 1_000_000_000))
            }
            None => 0,
        };
        let (int_p, frac_p) = match mantissa.split_once('.') {
            Some((a, b)) => {
                if b.contains('.') {
                    return None;
                }
                (a, b)
            }
            None => (mantissa, ""),
        };
        if int_p.is_empty() && frac_p.is_empty() {
            return None;
        }
        if !int_p.bytes().all(|b| b.is_ascii_digit()) || !frac_p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let mut digits = Vec::with_capacity(int_p.len() + frac_p.len());
        digits.extend(int_p.bytes().map(|b| b - b'0'));
        digits.extend(frac_p.bytes().map(|b| b - b'0'));
        let mut d = Decimal { digits, exp: (int_p.len() as i64).saturating_add(exp_shift), negative };
        d.normalize();
        Some(d)
    }

    /// Rounds `self` to multiples of `increment * 10^(-frac_scale)` using `mode`.
    /// `frac_scale` is the number of decimal places (can be negative for integer rounding).
    /// When `increment == 1`, rounds to `keep = self.exp + frac_scale` digits.
    pub(crate) fn round_to_increment(&mut self, frac_scale: i64, increment: u32, mode: &str) {
        if self.is_zero() {
            return;
        }
        let inc = increment.max(1) as u64;
        if inc == 1 {
            self.round_digits(self.exp + frac_scale, mode);
            return;
        }
        // Divide exact decimal by `inc * 10^(-frac_scale)`:
        // Shift decimal so unit is `10^(-frac_scale)`: scaled value `V = self * 10^frac_scale`.
        // We compute integer quotient `q = floor(V / inc)` and exact remainder `rem = V - q * inc`
        // (tracking whether remainder is 0, < inc/2, == inc/2, > inc/2).
        let int_len = self.exp + frac_scale;
        // Build scaled integer digits (at positions >= 0) and fractional tail (at positions < 0).
        let (q_digits, rem_cmp, q_odd) = div_decimal_by_u64(&self.digits, int_len, inc);
        let round_up = should_round_up(rem_cmp, q_odd, self.negative, mode);
        let mut q = q_digits;
        if round_up {
            add_one_be(&mut q);
        }
        // Multiply `q` back by `inc`.
        let prod = mul_be_u64(&q, inc);
        self.digits = prod;
        self.exp = self.digits.len() as i64 - frac_scale;
        self.normalize();
    }

    /// Rounds `self` to keep `keep` leading significant digits using ECMA-402 `mode`.
    /// Returns the number of rounded significant positions (may shift `self.exp` on carry).
    pub(crate) fn round_digits(&mut self, keep: i64, mode: &str) {
        if self.is_zero() || keep >= self.digits.len() as i64 {
            return;
        }
        let (rem_cmp, last_odd) = if keep < 0 {
            // Entire number is strictly less than half of 10^(exp - keep), since self > 0 and keep <= -1
            // means the rounding place is at least 1 position above self's leading digit.
            (RemCmp::LessHalf, false)
        } else {
            let k = keep as usize;
            let first_dropped = self.digits[k];
            let has_more = self.digits[k + 1..].iter().any(|&d| d != 0);
            let cmp = if first_dropped == 0 && !has_more {
                RemCmp::Zero
            } else if first_dropped < 5 {
                RemCmp::LessHalf
            } else if first_dropped > 5 || has_more {
                RemCmp::GreaterHalf
            } else {
                RemCmp::ExactHalf
            };
            let odd = k > 0 && (self.digits[k - 1] & 1) == 1;
            (cmp, odd)
        };
        let up = should_round_up(rem_cmp, last_odd, self.negative, mode);
        if keep <= 0 {
            if up {
                self.digits.clear();
                self.digits.push(1);
                self.exp = self.exp - keep + 1;
            } else {
                self.digits.clear();
                self.exp = 0;
            }
            return;
        }
        self.digits.truncate(keep as usize);
        if up {
            let mut at = self.digits.len();
            while at > 0 {
                at -= 1;
                if self.digits[at] < 9 {
                    self.digits[at] += 1;
                    self.normalize();
                    return;
                }
                self.digits[at] = 0;
            }
            self.digits.insert(0, 1);
            self.exp += 1;
        }
        self.normalize();
    }

    /// Renders `(int_digits, frac_digits)` with at least `min_int` integer digits and
    /// at least `min_frac` fractional digits (or stripping all fraction digits if `strip_if_int`
    /// and the fractional part is all zeros).
    pub(crate) fn render(&self, min_int: usize, min_frac: i64, strip_if_int: bool) -> (String, String) {
        let digit = |at: i64| match usize::try_from(at).ok().and_then(|i| self.digits.get(i)) {
            Some(&d) => (b'0' + d) as char,
            None => '0',
        };
        let int_raw: String = (0..self.exp).map(digit).collect();
        let actual_frac = (self.digits.len() as i64 - self.exp).max(0);
        let frac_len = if strip_if_int && actual_frac == 0 {
            0
        } else {
            actual_frac.max(min_frac)
        };
        let frac: String = (0..frac_len).map(|at| digit(self.exp + at)).collect();
        let int = if int_raw.len() < min_int {
            let mut s = String::with_capacity(min_int);
            for _ in 0..(min_int - int_raw.len()) {
                s.push('0');
            }
            s.push_str(&int_raw);
            s
        } else if int_raw.is_empty() {
            "0".to_string()
        } else {
            int_raw
        };
        (int, frac)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RemCmp {
    Zero,
    LessHalf,
    ExactHalf,
    GreaterHalf,
}

fn should_round_up(rem: RemCmp, last_odd: bool, negative: bool, mode: &str) -> bool {
    if rem == RemCmp::Zero {
        return false;
    }
    match mode {
        "ceil" => !negative,
        "floor" => negative,
        "expand" => true,
        "trunc" => false,
        "halfCeil" => match rem {
            RemCmp::GreaterHalf => true,
            RemCmp::LessHalf => false,
            RemCmp::ExactHalf => !negative,
            RemCmp::Zero => false,
        },
        "halfFloor" => match rem {
            RemCmp::GreaterHalf => true,
            RemCmp::LessHalf => false,
            RemCmp::ExactHalf => negative,
            RemCmp::Zero => false,
        },
        "halfExpand" => matches!(rem, RemCmp::ExactHalf | RemCmp::GreaterHalf),
        "halfTrunc" => rem == RemCmp::GreaterHalf,
        "halfEven" => match rem {
            RemCmp::GreaterHalf => true,
            RemCmp::LessHalf => false,
            RemCmp::ExactHalf => last_odd,
            RemCmp::Zero => false,
        },
        _ => matches!(rem, RemCmp::ExactHalf | RemCmp::GreaterHalf),
    }
}

/// Divides decimal (`digits` with decimal point at index `int_len`) by `inc`.
/// Returns `(quotient_digits_be, rem_vs_half_inc, quotient_is_odd)`.
fn div_decimal_by_u64(digits: &[u8], int_len: i64, inc: u64) -> (Vec<u8>, RemCmp, bool) {
    let mut q = Vec::new();
    let mut rem: u64 = 0;
    if int_len > 0 {
        let len = int_len as usize;
        for i in 0..len {
            let d = if i < digits.len() { digits[i] as u64 } else { 0 };
            rem = rem * 10 + d;
            let qd = (rem / inc) as u8;
            rem %= inc;
            if !q.is_empty() || qd != 0 {
                q.push(qd);
            }
        }
    }
    // Check fractional part after `int_len`: `rem + frac` vs `inc / 2`.
    // Compare `2 * (rem + frac)` against `inc`:
    // `2 * rem` vs `inc`: if `2 * rem < inc - 1` -> LessHalf; if `2 * rem > inc` -> GreaterHalf;
    // if `2 * rem == inc` -> ExactHalf if frac == 0 else GreaterHalf;
    // if `2 * rem == inc - 1` (inc odd) -> compare frac against 0.5!
    let frac_start = int_len;
    let get_frac = |pos: i64| -> u8 {
        if pos < 0 || (pos as usize) >= digits.len() { 0 } else { digits[pos as usize] }
    };
    let has_any_frac = if frac_start <= 0 {
        !digits.is_empty()
    } else {
        (frac_start as usize) < digits.len() && digits[frac_start as usize..].iter().any(|&d| d != 0)
    };
    let rem_cmp = if rem == 0 && !has_any_frac {
        RemCmp::Zero
    } else {
        let twice = rem * 2;
        if twice > inc {
            RemCmp::GreaterHalf
        } else if twice == inc {
            if has_any_frac { RemCmp::GreaterHalf } else { RemCmp::ExactHalf }
        } else if twice + 1 == inc {
            // Need to compare fractional part against 0.5
            let d0 = get_frac(frac_start);
            let has_tail = if frac_start + 1 <= 0 {
                !digits.is_empty() && (frac_start + 1 < 0 || digits.len() > 0)
            } else {
                ((frac_start + 1) as usize) < digits.len()
                    && digits[(frac_start + 1) as usize..].iter().any(|&d| d != 0)
            };
            if frac_start < 0 {
                // First fractional digit is at index `frac_start` < 0, which is 0 < 5!
                RemCmp::LessHalf
            } else if d0 < 5 {
                RemCmp::LessHalf
            } else if d0 > 5 || has_tail {
                RemCmp::GreaterHalf
            } else {
                RemCmp::ExactHalf
            }
        } else {
            RemCmp::LessHalf
        }
    };
    let q_odd = q.last().is_some_and(|&d| (d & 1) == 1);
    (q, rem_cmp, q_odd)
}

fn add_one_be(digits: &mut Vec<u8>) {
    for d in digits.iter_mut().rev() {
        if *d < 9 {
            *d += 1;
            return;
        }
        *d = 0;
    }
    digits.insert(0, 1);
}

fn mul_be_u64(digits: &[u8], factor: u64) -> Vec<u8> {
    if digits.is_empty() || factor == 0 {
        return Vec::new();
    }
    let mut rev = Vec::with_capacity(digits.len() + 4);
    let mut carry: u64 = 0;
    for &d in digits.iter().rev() {
        let prod = (d as u64) * factor + carry;
        rev.push((prod % 10) as u8);
        carry = prod / 10;
    }
    while carry > 0 {
        rev.push((carry % 10) as u8);
        carry /= 10;
    }
    rev.reverse();
    rev
}

/// ECMA-402 `StringToNumber` / `ToIntlMathematicalValue` string parser (preserves full decimal precision).
pub(crate) fn parse_intl_string(s: &str) -> MathVal {
    let t = s.trim_matches(|c: char| c.is_whitespace() || c == '\u{FEFF}');
    if t.is_empty() {
        return MathVal::Finite(Decimal::zero(false));
    }
    if t == "Infinity" || t == "+Infinity" {
        return MathVal::Infinity { negative: false };
    }
    if t == "-Infinity" {
        return MathVal::Infinity { negative: true };
    }
    // Hex / Binary / Octal integer literals (no sign allowed per StringNumericLiteral)
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        return parse_radix_int(hex, 16);
    }
    if let Some(bin) = t.strip_prefix("0b").or_else(|| t.strip_prefix("0B")) {
        return parse_radix_int(bin, 2);
    }
    if let Some(oct) = t.strip_prefix("0o").or_else(|| t.strip_prefix("0O")) {
        return parse_radix_int(oct, 8);
    }
    let (negative, rest) = if let Some(r) = t.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = t.strip_prefix('+') {
        (false, r)
    } else {
        (false, t)
    };
    match Decimal::parse_unsigned(rest, negative) {
        Some(d) => MathVal::Finite(d),
        None => MathVal::NaN,
    }
}

fn parse_radix_int(digits: &str, radix: u32) -> MathVal {
    if digits.is_empty() {
        return MathVal::NaN;
    }
    // Exact decimal conversion via big-endian decimal accumulator
    let mut dec: Vec<u8> = Vec::new();
    for b in digits.bytes() {
        let Some(v) = (b as char).to_digit(radix) else {
            return MathVal::NaN;
        };
        let mut carry = v as u64;
        for d in dec.iter_mut().rev() {
            let p = (*d as u64) * (radix as u64) + carry;
            *d = (p % 10) as u8;
            carry = p / 10;
        }
        while carry > 0 {
            dec.insert(0, (carry % 10) as u8);
            carry /= 10;
        }
    }
    let exp = dec.len() as i64;
    let mut d = Decimal { digits: dec, exp, negative: false };
    d.normalize();
    MathVal::Finite(d)
}

/// ECMA-402 `ToIntlMathematicalValue(value)`: supports Number, BigInt, and arbitrary-precision decimal strings.
pub(crate) fn to_intl_math_value(cx: &mut JsContext<'_>, v: JsValue) -> JsResult<MathVal> {
    let p = cx.to_primitive(v, Hint::Number)?;
    if p.is_bigint() {
        let text = cx.vm.bigint_to_string(p, 10)?;
        let (neg, rest) = match text.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, text.as_str()),
        };
        return Ok(MathVal::Finite(Decimal::parse_unsigned(rest, neg).unwrap_or_else(|| Decimal::zero(neg))));
    }
    if p.is_string() {
        let text = cx.to_string(p)?;
        return Ok(parse_intl_string(&text));
    }
    let n = cx.to_number(p)?;
    Ok(math_val_from_f64(n))
}

pub(crate) fn math_val_from_f64(n: f64) -> MathVal {
    if n.is_nan() {
        MathVal::NaN
    } else if n.is_infinite() {
        MathVal::Infinity { negative: n < 0.0 }
    } else {
        let neg = n.is_sign_negative();
        // The digits a number prints with, as other engines round them: 0.15 is fifteen hundredths.
        let text = n.abs().to_string();
        MathVal::Finite(Decimal::parse_unsigned(&text, neg).unwrap_or_else(|| Decimal::zero(neg)))
    }
}
