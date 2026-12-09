//! Numeric literals of the text format and LEB128 encoding.
//!
//! Integers accept decimal and `0x` hex digits with single `_` separators between digits.
//! Floats accept decimal and hex forms, `inf`, `nan` and `nan:0x...`; hex floats are rounded
//! to nearest-even by hand, decimal floats by Rust's correctly rounded parser. A literal that
//! rounds to infinity is out of range, as the text format requires.

/// Digit groups separated by single underscores; `None` if malformed or too large for u128.
fn digits(s: &str, radix: u32) -> Option<u128> {
    if s.is_empty() || s.starts_with('_') || s.ends_with('_') || s.contains("__") { return None; }
    let mut n: u128 = 0;
    for c in s.chars().filter(|&c| c != '_') {
        n = n.checked_mul(u128::from(radix))?.checked_add(u128::from(c.to_digit(radix)?))?;
    }
    Some(n)
}

pub(crate) fn parse_hex_digits(s: &str) -> Option<u128> { digits(s, 16) }

/// An unsigned literal (`uN` without sign): decimal or hex.
pub fn parse_nat(s: &str) -> Option<u128> {
    match s.strip_prefix("0x") {
        Some(hex) => digits(hex, 16),
        None => digits(s, 10),
    }
}
pub fn parse_u32(s: &str) -> Option<u32> { parse_nat(s).and_then(|n| u32::try_from(n).ok()) }
pub fn parse_u64(s: &str) -> Option<u64> { parse_nat(s).and_then(|n| u64::try_from(n).ok()) }

/// An `iN` literal: an unsigned value below 2^N, or a signed one in the two's complement
/// range. Returns the N-bit pattern zero-extended to u64.
pub fn parse_int(s: &str, bits: u32) -> Option<u64> {
    let (negative, body) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    let magnitude = parse_nat(body)?;
    let mask: u128 = (1u128 << bits) - 1;
    if negative {
        if magnitude > 1u128 << (bits - 1) { return None; }
        Some((magnitude.wrapping_neg() & mask) as u64)
    } else {
        if magnitude > mask { return None; }
        Some(magnitude as u64)
    }
}

/// Bit layout of an IEEE binary format.
#[derive(Clone, Copy)]
struct Format { mant: u32, exp: u32 }
const F32: Format = Format { mant: 23, exp: 8 };
const F64: Format = Format { mant: 52, exp: 11 };

pub fn parse_f32(s: &str) -> Option<u32> { parse_float(s, F32).map(|b| b as u32) }
pub fn parse_f64(s: &str) -> Option<u64> { parse_float(s, F64) }

fn parse_float(s: &str, f: Format) -> Option<u64> {
    let (negative, body) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    let sign = u64::from(negative) << (f.mant + f.exp);
    let inf = ((1u64 << f.exp) - 1) << f.mant;
    if body == "inf" { return Some(sign | inf); }
    if body == "nan" { return Some(sign | inf | 1 << (f.mant - 1)); }
    if let Some(payload) = body.strip_prefix("nan:0x") {
        let p = digits(payload, 16)?;
        if p == 0 || p >= 1u128 << f.mant { return None; }
        return Some(sign | inf | p as u64);
    }
    let magnitude = match body.strip_prefix("0x") {
        Some(hex) => hex_float(hex, f)?,
        None => decimal_float(body, f)?,
    };
    Some(sign | magnitude)
}

/// Splits `mantissa[e|p exponent]`, validating both parts. Returns the digit strings
/// (without separators) of the integer part, the fraction and the signed exponent.
fn split_float(s: &str, radix: u32, exp_mark: [char; 2]) -> Option<(String, String, i64)> {
    let (mantissa, exponent) = match s.find(exp_mark) {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    };
    let (int, frac) = match mantissa.find('.') {
        Some(i) => (&mantissa[..i], &mantissa[i + 1..]),
        None => (mantissa, ""),
    };
    let clean_radix = |part: &str, radix: u32| -> Option<String> {
        if part.is_empty() { return Some(String::new()); }
        if part.starts_with('_') || part.ends_with('_') || part.contains("__") { return None; }
        let out: String = part.chars().filter(|&c| c != '_').collect();
        out.chars().all(|c| c.is_digit(radix)).then_some(out)
    };
    let clean = |part: &str| clean_radix(part, radix);
    let int = clean(int)?;
    if int.is_empty() { return None; }
    let frac = clean(frac)?;
    let exp = match exponent {
        None => 0,
        Some(e) => {
            let (neg, digits_part) = match e.as_bytes().first() {
                Some(b'-') => (true, &e[1..]),
                Some(b'+') => (false, &e[1..]),
                _ => (false, e),
            };
            let n = clean_radix(digits_part, 10)?;
            if n.is_empty() { return None; }
            // Saturate: any exponent this large already over- or underflows.
            let v = n.trim_start_matches('0');
            let v: i64 = if v.len() > 12 { 1_000_000_000_000 } else { v.parse().unwrap_or(0) };
            if neg { -v } else { v }
        }
    };
    Some((int, frac, exp))
}

fn decimal_float(s: &str, f: Format) -> Option<u64> {
    let (int, frac, exp) = split_float(s, 10, ['e', 'E'])?;
    let text = if frac.is_empty() { format!("{int}e{exp}") } else { format!("{int}.{frac}e{exp}") };
    let bits = if f.mant == 23 {
        let v: f32 = text.parse().ok()?;
        if v.is_infinite() { return None; }
        u64::from(v.to_bits())
    } else {
        let v: f64 = text.parse().ok()?;
        if v.is_infinite() { return None; }
        v.to_bits()
    };
    Some(bits)
}

fn hex_float(s: &str, f: Format) -> Option<u64> {
    let (int, frac, exp) = split_float(s, 16, ['p', 'P'])?;
    let mut m: u64 = 0;
    let mut e: i64 = 0;
    let mut sticky = false;
    for (c, in_frac) in int.chars().map(|c| (c, false)).chain(frac.chars().map(|c| (c, true))) {
        let d = u64::from(c.to_digit(16)?);
        if m >> 56 == 0 {
            m = m << 4 | d;
            if in_frac { e -= 4; }
        } else {
            sticky |= d != 0;
            if !in_frac { e += 4; }
        }
    }
    e = e.saturating_add(exp);
    if m == 0 { return Some(0); }
    round(m, e, sticky, f)
}

/// Rounds `(m + sticky) * 2^e` to nearest-even in format `f`; `None` on overflow.
fn round(m: u64, e: i64, sticky: bool, f: Format) -> Option<u64> {
    let bias = (1i64 << (f.exp - 1)) - 1;
    let emin = 1 - bias;
    let top = 63 - i64::from(m.leading_zeros());
    let exponent = top + e;
    if exponent > bias { return None; }
    let mut q = exponent.max(emin) - i64::from(f.mant);
    let shift = q - e;
    let mut mant: u64 = if shift <= 0 {
        m << (-shift)
    } else if shift > 100 {
        0
    } else {
        let wide = u128::from(m);
        let kept = (wide >> shift) as u64;
        let rem = wide & ((1u128 << shift) - 1);
        let half = 1u128 << (shift - 1);
        let up = rem > half || (rem == half && (sticky || kept & 1 == 1));
        kept + u64::from(up)
    };
    if mant == 1u64 << (f.mant + 1) { mant >>= 1; q += 1; }
    if mant >= 1u64 << f.mant {
        let biased = q + i64::from(f.mant) + bias;
        if biased >= (1i64 << f.exp) - 1 { return None; }
        Some((biased as u64) << f.mant | (mant & ((1u64 << f.mant) - 1)))
    } else {
        Some(mant)
    }
}

/// Lane width in bytes and lane count of a v128 shape.
pub fn shape(name: &str) -> Option<(usize, usize, bool)> {
    Some(match name {
        "i8x16" => (1, 16, false), "i16x8" => (2, 8, false), "i32x4" => (4, 4, false),
        "i64x2" => (8, 2, false), "f32x4" => (4, 4, true), "f64x2" => (8, 2, true),
        _ => return None,
    })
}

/// One v128 lane literal of the given shape, as little-endian bits.
pub fn parse_lane(text: &str, width: usize, float: bool) -> Option<u64> {
    match (float, width) {
        (true, 4) => parse_f32(text).map(u64::from),
        (true, _) => parse_f64(text),
        (false, w) => parse_int(text, w as u32 * 8),
    }
}

pub fn put_lane(out: &mut [u8; 16], lane: usize, width: usize, bits: u64) {
    out[lane * width..(lane + 1) * width].copy_from_slice(&bits.to_le_bytes()[..width]);
}

pub fn uleb(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 { out.push(byte); return; }
        out.push(byte | 0x80);
    }
}

pub fn sleb(out: &mut Vec<u8>, mut v: i64) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        let done = (v == 0 && byte & 0x40 == 0) || (v == -1 && byte & 0x40 != 0);
        if done { out.push(byte); return; }
        out.push(byte | 0x80);
    }
}
