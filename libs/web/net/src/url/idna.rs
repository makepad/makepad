//! RFC 3492 Punycode encoding/decoding and WHATWG URL §3.5 domain ASCII validation.

use super::UrlError;

const BASE: u64 = 36;
const TMIN: u64 = 1;
const TMAX: u64 = 26;
const SKEW: u64 = 38;
const DAMP: u64 = 700;
const INITIAL_BIAS: u64 = 72;
const INITIAL_N: u64 = 128;

fn adapt(mut delta: u64, num_points: u64, first_time: bool) -> u64 {
    delta /= if first_time { DAMP } else { 2 };
    delta += delta / num_points;
    let mut k = 0u64;
    while delta > ((BASE - TMIN) * TMAX) / 2 {
        delta /= BASE - TMIN;
        k += BASE;
    }
    k + ((BASE - TMIN + 1) * delta) / (delta + SKEW)
}

fn encode_digit(n: u64) -> char {
    if n < 26 {
        (b'a' + n as u8) as char
    } else {
        (b'0' + (n - 26) as u8) as char
    }
}

fn decode_digit(b: u8) -> Option<u64> {
    match b {
        b'a'..=b'z' => Some((b - b'a') as u64),
        b'A'..=b'Z' => Some((b - b'A') as u64),
        b'0'..=b'9' => Some((b - b'0' + 26) as u64),
        _ => None,
    }
}

/// RFC 3492 Bootstring encoding for a non-ASCII DNS label (returns `xn--...`).
pub(super) fn punycode_encode(s: &str) -> Result<String, UrlError> {
    let chars: Vec<u64> = s.chars().map(|c| c as u64).collect();
    let mut out: String = s.chars().filter(char::is_ascii).collect();
    let basic = out.len();
    let mut handled = basic;
    if basic > 0 {
        out.push('-');
    }
    let (mut n, mut delta, mut bias) = (INITIAL_N, 0u64, INITIAL_BIAS);
    while handled < chars.len() {
        let m = *chars
            .iter()
            .filter(|&&c| c >= n)
            .min()
            .ok_or(UrlError("invalid IDN"))?;
        delta = (m - n)
            .checked_mul(handled as u64 + 1)
            .and_then(|v| v.checked_add(delta))
            .ok_or(UrlError("IDN overflow"))?;
        n = m;
        for &c in &chars {
            if c < n {
                delta = delta.checked_add(1).ok_or(UrlError("IDN overflow"))?;
            }
            if c != n {
                continue;
            }
            let mut q = delta;
            let mut k = BASE;
            loop {
                let t = k.saturating_sub(bias).clamp(TMIN, TMAX);
                if q < t {
                    break;
                }
                out.push(encode_digit(t + (q - t) % (BASE - t)));
                q = (q - t) / (BASE - t);
                k += BASE;
            }
            out.push(encode_digit(q));
            bias = adapt(delta, handled as u64 + 1, handled == basic);
            handled += 1;
            delta = 0;
        }
        delta += 1;
        n += 1;
    }
    Ok(format!("xn--{out}"))
}

/// RFC 3492 Bootstring decoding of the suffix after `xn--`.
pub(super) fn punycode_decode(input: &str) -> Result<String, UrlError> {
    if input.is_empty() || !input.is_ascii() {
        return Err(UrlError("invalid punycode"));
    }
    let bytes = input.as_bytes();
    let (basic_part, encoded) = match bytes.iter().rposition(|&b| b == b'-') {
        Some(0) => return Err(UrlError("invalid punycode delimiter")),
        Some(pos) => (&bytes[..pos], &bytes[pos + 1..]),
        None => (&bytes[..0], bytes),
    };
    if encoded.is_empty() {
        return Err(UrlError("empty punycode delta"));
    }
    let mut output: Vec<char> = basic_part.iter().map(|&b| b as char).collect();
    let (mut n, mut i, mut bias) = (INITIAL_N, 0u64, INITIAL_BIAS);
    let mut pos = 0usize;
    let mut inserted_non_ascii = false;
    while pos < encoded.len() {
        let old_i = i;
        let mut w = 1u64;
        let mut k = BASE;
        loop {
            let &byte = encoded.get(pos).ok_or(UrlError("truncated punycode"))?;
            pos += 1;
            let digit = decode_digit(byte).ok_or(UrlError("invalid punycode digit"))?;
            let step = digit.checked_mul(w).ok_or(UrlError("punycode overflow"))?;
            i = i.checked_add(step).ok_or(UrlError("punycode overflow"))?;
            let t = k.saturating_sub(bias).clamp(TMIN, TMAX);
            if digit < t {
                break;
            }
            w = w
                .checked_mul(BASE - t)
                .ok_or(UrlError("punycode overflow"))?;
            k += BASE;
        }
        let len = output.len() as u64 + 1;
        bias = adapt(i - old_i, len, old_i == 0);
        n = n.checked_add(i / len).ok_or(UrlError("punycode overflow"))?;
        i %= len;
        let ch = u32::try_from(n)
            .ok()
            .and_then(char::from_u32)
            .ok_or(UrlError("invalid punycode scalar"))?;
        if !ch.is_ascii() {
            inserted_non_ascii = true;
        }
        output.insert(i as usize, ch);
        i += 1;
    }
    if !inserted_non_ascii {
        return Err(UrlError("redundant ASCII punycode"));
    }
    Ok(output.into_iter().collect())
}

pub(super) fn is_forbidden_host_char(c: char) -> bool {
    "\0\t\n\r #/:<>?@[\\]^|".contains(c)
}

pub(super) fn is_forbidden_domain_char(c: char) -> bool {
    is_forbidden_host_char(c)
        || c == '%'
        || c.is_control()
        || c.is_whitespace()
        || matches!(
            c,
            '\u{200b}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2060}'
                | '\u{feff}'
                | '\u{fffd}'
        )
}

/// Applies UTS #46 / WHATWG URL §3.5 domain mapping (soft-hyphen removal,
/// fullwidth & ideographic label separators, fullwidth ASCII folding, and
/// Unicode lowercasing).
pub(super) fn map_domain(domain: &str) -> String {
    domain
        .chars()
        .filter_map(|c| match c {
            '\u{00ad}' => None,
            '\u{3002}' | '\u{ff61}' => Some('.'),
            '\u{ff01}'..='\u{ff5e}' => char::from_u32(c as u32 - 0xfee0),
            c => Some(c),
        })
        .flat_map(char::to_lowercase)
        .collect()
}

/// Validates an already-lowercased `xn--` ASCII label per UTS #46 / WHATWG URL §3.5.
pub(super) fn validate_xn_label(label: &str) -> Result<(), UrlError> {
    let suffix = label
        .strip_prefix("xn--")
        .ok_or(UrlError("expected xn-- label"))?;
    let decoded = punycode_decode(suffix)?;
    if decoded.chars().any(|c| {
        c == '.' || c.is_ascii_uppercase() || is_forbidden_domain_char(c)
    }) || map_domain(&decoded) != decoded
    {
        return Err(UrlError("forbidden character in punycode label"));
    }
    if punycode_encode(&decoded)? != label {
        return Err(UrlError("non-canonical punycode label"));
    }
    Ok(())
}
