//! Formatting and scalar conversions for JavaScript values.

use super::JsValue;
use std::fmt;

impl fmt::Debug for JsValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(n) = self.as_number() {
            write!(f, "{n}")
        } else if self.is_undefined() {
            write!(f, "undefined")
        } else if self.is_null() {
            write!(f, "null")
        } else if let Some(b) = self.as_bool() {
            write!(f, "{b}")
        } else if self.is_hole() {
            write!(f, "<hole>")
        } else if let Some(id) = self.as_str_id() {
            write!(f, "str#{}", id.0)
        } else if let Some(id) = self.as_sym() {
            write!(f, "sym#{}", id.0)
        } else if let Some(id) = self.as_bigint() {
            write!(f, "bigint#{}", id.0)
        } else if let Some(id) = self.as_obj() {
            write!(f, "obj#{}", id.0)
        } else {
            write!(f, "<internal {:#x}>", self.0)
        }
    }
}

/// `Number::toString(10)` (ECMA-262 §6.1.6.1.20): the shortest digits that
/// round-trip, laid out the way scripts expect.
pub fn number_to_string(n: f64) -> String {
    if n.is_nan() {
        return "NaN".into();
    }
    if n == 0.0 {
        return "0".into();
    }
    if n.is_infinite() {
        return if n > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    if n.fract() == 0.0 && n.abs() < 1e15 {
        return crate::js_string::format_i64_buf(n as i64, &mut [0u8; 24]).to_owned();
    }
    // Rust's `{:e}` prints the shortest round-trip digits: `d.ddde±x`.
    let sci = format!("{:e}", n.abs());
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let k = digits.len() as i32;
    let point = exp.parse::<i32>().unwrap_or(0) + 1; // the spec's `n`
    let mut out = String::new();
    if n < 0.0 {
        out.push('-');
    }
    if k <= point && point <= 21 {
        out.push_str(&digits);
        out.extend(std::iter::repeat('0').take((point - k) as usize));
    } else if 0 < point && point <= 21 {
        out.push_str(&digits[..point as usize]);
        out.push('.');
        out.push_str(&digits[point as usize..]);
    } else if -6 < point && point <= 0 {
        out.push_str("0.");
        out.extend(std::iter::repeat('0').take((-point) as usize));
        out.push_str(&digits);
    } else {
        let e = point - 1;
        out.push_str(&digits[..1]);
        if k > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        out.push(if e < 0 { '-' } else { '+' });
        out.push_str(&e.abs().to_string());
    }
    out
}

/// `Number::toString(radix)` for a radix other than 10.
pub fn number_to_radix_string(n: f64, radix: u32) -> String {
    if n.is_nan() {
        return "NaN".into();
    }
    if n.is_infinite() {
        return if n > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let negative = n < 0.0;
    let n = n.abs();
    let mut int = n.trunc();
    let mut frac = n - int;
    let mut buf = Vec::new();
    if int == 0.0 {
        buf.push(b'0');
    }
    while int > 0.0 {
        let d = (int % radix as f64) as usize;
        buf.push(DIGITS[d]);
        int = (int / radix as f64).trunc();
    }
    if negative {
        buf.push(b'-');
    }
    buf.reverse();
    if frac > 0.0 {
        buf.push(b'.');
        // 52 bits of fraction is all a double holds.
        let mut left = 52;
        while frac > 0.0 && left > 0 {
            frac *= radix as f64;
            let d = frac.trunc();
            buf.push(DIGITS[d as usize]);
            frac -= d;
            left -= 1;
        }
    }
    String::from_utf8(buf).unwrap_or_default()
}

/// `StringToNumber` (ECMA-262 §7.1.4.1.1): whitespace is trimmed, the empty
/// string is `0`, anything unparsable is `NaN`.
pub fn string_to_number(s: &str) -> f64 {
    let t = s.trim_matches(is_js_whitespace);
    if t.is_empty() {
        return 0.0;
    }
    let radix_literal = |prefix: [&str; 2], radix: u32| -> Option<f64> {
        let rest = t.strip_prefix(prefix[0]).or_else(|| t.strip_prefix(prefix[1]))?;
        if rest.is_empty() {
            return Some(f64::NAN);
        }
        let mut v = 0.0f64;
        for c in rest.chars() {
            match c.to_digit(radix) {
                Some(d) => v = v * radix as f64 + d as f64,
                None => return Some(f64::NAN),
            }
        }
        Some(v)
    };
    if let Some(v) = radix_literal(["0x", "0X"], 16)
        .or_else(|| radix_literal(["0o", "0O"], 8))
        .or_else(|| radix_literal(["0b", "0B"], 2))
    {
        return v;
    }
    match t {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    // Rust's parser also takes "inf", "nan" and friends; scripts must not.
    if !t.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-')) {
        return f64::NAN;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

/// WhiteSpace and LineTerminator code points (ECMA-262 §12.2, §12.3).
pub fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{9}' | '\u{A}' | '\u{B}' | '\u{C}' | '\u{D}' | ' ' | '\u{A0}' | '\u{1680}'
            | '\u{2000}'..='\u{200A}' | '\u{2028}' | '\u{2029}' | '\u{202F}' | '\u{205F}'
            | '\u{3000}' | '\u{FEFF}'
    )
}

/// `ToInt32` on a double (ECMA-262 §7.1.6).
#[inline]
pub fn f64_to_int32(n: f64) -> i32 {
    if n.is_finite() && n.abs() < 2147483648.0 {
        return n as i32;
    }
    if !n.is_finite() {
        return 0;
    }
    let m = n.trunc() % 4294967296.0;
    let m = if m < 0.0 { m + 4294967296.0 } else { m };
    m as u32 as i32
}
