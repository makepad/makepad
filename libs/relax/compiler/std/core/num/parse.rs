//! Integer parsing shared by the generated `from_str_radix` of every integer type. Error kinds
//! follow real core exactly, including which error wins (overflow is detected digit by digit,
//! so "300x" as u8 is PosOverflow, not InvalidDigit).

use super::{IntErrorKind, ParseIntError};

const fn err(kind: IntErrorKind) -> ParseIntError {
    ParseIntError { kind }
}

#[track_caller]
const fn check_radix(radix: u32) {
    if radix < 2 || radix > 36 {
        crate::panicking::panic_fmt(format_args!("from_ascii_bytes_radix: radix must lie in the range `[2, 36]` - found {}", radix));
    }
}

#[inline]
const fn digit(c: u8, radix: u32) -> Option<u32> {
    if radix <= 10 {
        // real core's to_digit fast path: one subtract and one compare
        let d = (c as u32).wrapping_sub(b'0' as u32);
        return if d < radix { Some(d) } else { None };
    }
    let d = match c {
        b'0'..=b'9' => (c - b'0') as u32,
        b'a'..=b'z' => (c - b'a') as u32 + 10,
        b'A'..=b'Z' => (c - b'A') as u32 + 10,
        _ => return None,
    };
    if d < radix {
        Some(d)
    } else {
        None
    }
}

/// Splits the sign: (is_positive, digits). A lone sign is an invalid digit; '-' is a sign only
/// for signed types.
const fn split_sign(src: &[u8], signed: bool) -> Result<(bool, &[u8]), ParseIntError> {
    match src {
        [] => Err(err(IntErrorKind::Empty)),
        [b'+' | b'-'] => Err(err(IntErrorKind::InvalidDigit)),
        [b'+', digits @ ..] => Ok((true, digits)),
        [b'-', digits @ ..] if signed => Ok((false, digits)),
        _ => Ok((true, src)),
    }
}

/// Digits a u64 accumulator takes in `radix` without overflowing (radix^n - 1 < 2^64): up to
/// this length the checked multiply/add are skipped (real core's can_not_overflow fast path);
/// the per-digit `> max` check stays, so the error that wins is unchanged.
#[inline]
const fn safe_len(radix: u32) -> usize {
    if radix <= 10 {
        19
    } else if radix <= 16 {
        15
    } else {
        12
    }
}

/// Parses an unsigned value `<= max`.
#[track_caller]
#[relax(hot)]
pub const fn parse_unsigned(src: &[u8], radix: u32, max: u64) -> Result<u64, ParseIntError> {
    check_radix(radix);
    let (_, digits) = match split_sign(src, false) {
        Ok(split) => split,
        Err(e) => return Err(e),
    };
    let mut v: u64 = 0;
    let mut i = 0;
    if digits.len() <= safe_len(radix) {
        while i < digits.len() {
            let d = match digit(digits[i], radix) {
                Some(d) => d,
                None => return Err(err(IntErrorKind::InvalidDigit)),
            };
            v = v * radix as u64 + d as u64;
            if v > max {
                return Err(err(IntErrorKind::PosOverflow));
            }
            i += 1;
        }
        return Ok(v);
    }
    while i < digits.len() {
        let d = match digit(digits[i], radix) {
            Some(d) => d,
            None => return Err(err(IntErrorKind::InvalidDigit)),
        };
        v = match v.checked_mul(radix as u64) {
            Some(x) => x,
            None => return Err(err(IntErrorKind::PosOverflow)),
        };
        v = match v.checked_add(d as u64) {
            Some(x) => x,
            None => return Err(err(IntErrorKind::PosOverflow)),
        };
        if v > max {
            return Err(err(IntErrorKind::PosOverflow));
        }
        i += 1;
    }
    Ok(v)
}

/// Parses a signed value in [min, max].
#[track_caller]
#[relax(hot)]
pub const fn parse_signed(src: &[u8], radix: u32, min: i64, max: i64) -> Result<i64, ParseIntError> {
    check_radix(radix);
    let (positive, digits) = match split_sign(src, true) {
        Ok(split) => split,
        Err(e) => return Err(e),
    };
    let limit: u64 = if positive { max as u64 } else { (min as u64).wrapping_neg() };
    let mut v: u64 = 0;
    let mut i = 0;
    if digits.len() <= safe_len(radix) {
        while i < digits.len() {
            let d = match digit(digits[i], radix) {
                Some(d) => d,
                None => return Err(err(IntErrorKind::InvalidDigit)),
            };
            v = v * radix as u64 + d as u64;
            if v > limit {
                return Err(err(if positive { IntErrorKind::PosOverflow } else { IntErrorKind::NegOverflow }));
            }
            i += 1;
        }
        return Ok(if positive { v as i64 } else { (v as i64).wrapping_neg() });
    }
    while i < digits.len() {
        let d = match digit(digits[i], radix) {
            Some(d) => d,
            None => return Err(err(IntErrorKind::InvalidDigit)),
        };
        let over = if positive { IntErrorKind::PosOverflow } else { IntErrorKind::NegOverflow };
        v = match v.checked_mul(radix as u64) {
            Some(x) => x,
            None => return Err(err(over)),
        };
        v = match v.checked_add(d as u64) {
            Some(x) => x,
            None => return Err(err(over)),
        };
        if v > limit {
            return Err(err(over));
        }
        i += 1;
    }
    Ok(if positive { v as i64 } else { (v as i64).wrapping_neg() })
}

#[track_caller]
#[relax(hot)]
pub const fn parse_u128(src: &[u8], radix: u32) -> Result<u128, ParseIntError> {
    check_radix(radix);
    let (_, digits) = match split_sign(src, false) {
        Ok(split) => split,
        Err(e) => return Err(e),
    };
    let mut v: u128 = 0;
    let mut i = 0;
    while i < digits.len() {
        let d = match digit(digits[i], radix) {
            Some(d) => d,
            None => return Err(err(IntErrorKind::InvalidDigit)),
        };
        v = match v.checked_mul(radix as u128) {
            Some(x) => x,
            None => return Err(err(IntErrorKind::PosOverflow)),
        };
        v = match v.checked_add(d as u128) {
            Some(x) => x,
            None => return Err(err(IntErrorKind::PosOverflow)),
        };
        i += 1;
    }
    Ok(v)
}

#[track_caller]
#[relax(hot)]
pub const fn parse_i128(src: &[u8], radix: u32) -> Result<i128, ParseIntError> {
    check_radix(radix);
    let (positive, digits) = match split_sign(src, true) {
        Ok(split) => split,
        Err(e) => return Err(e),
    };
    let limit: u128 = if positive { i128::MAX as u128 } else { (i128::MAX as u128) + 1 };
    let over = if positive { IntErrorKind::PosOverflow } else { IntErrorKind::NegOverflow };
    let mut v: u128 = 0;
    let mut i = 0;
    while i < digits.len() {
        let d = match digit(digits[i], radix) {
            Some(d) => d,
            None => return Err(err(IntErrorKind::InvalidDigit)),
        };
        v = match v.checked_mul(radix as u128) {
            Some(x) => x,
            None => return Err(err(over)),
        };
        v = match v.checked_add(d as u128) {
            Some(x) => x,
            None => return Err(err(over)),
        };
        if v > limit {
            return Err(err(over));
        }
        i += 1;
    }
    Ok(if positive { v as i128 } else { (v as i128).wrapping_neg() })
}
