//! RFC 3492 Punycode encoding/decoding and WHATWG URL §3.5 domain ASCII validation.

use super::UrlError;
use unicode_bidi::{bidi_class, BidiClass};
use unicode_ccc::{get_canonical_combining_class, CanonicalCombiningClass};
use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};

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
    is_forbidden_host_char(c) || c == '%' || c.is_ascii_control()
}

// UTS #46 as the URL standard calls it: non-transitional, CheckBidi and CheckJoiners on,
// UseSTD3ASCIIRules and CheckHyphens off. The mapping table is not stored: a mapping is
// NFKC and case folding of the workspace's Unicode data, with the exceptions below.

fn nfc(s: String) -> String {
    makepad_js::normalized(&s, false, true).unwrap_or(s)
}

fn nfkc(s: String) -> String {
    makepad_js::normalized(&s, true, true).unwrap_or(s)
}

fn is_ignored(c: char) -> bool {
    matches!(
        c,
        '\u{00ad}' | '\u{034f}' | '\u{180b}'..='\u{180f}' | '\u{200b}' | '\u{2060}'
            | '\u{2064}' | '\u{206a}'..='\u{206f}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}'
            | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}' | '\u{e0100}'..='\u{e01ef}'
            | '\u{115f}' | '\u{1160}' | '\u{17b4}' | '\u{17b5}' | '\u{3164}' | '\u{ffa0}'
    )
}

fn is_label_separator(c: char) -> bool {
    matches!(c, '.' | '\u{3002}' | '\u{ff0e}' | '\u{ff61}')
}

/// The code points that are never part of a label, however they are mapped.
fn is_disallowed(c: char) -> bool {
    // Unicode 18 IdnaMappingTable assigns Small Seal as valid. The workspace
    // general category data still reports this block as unassigned.
    if matches!(c, '\u{3d000}'..='\u{3fc3f}') {
        return false;
    }
    matches!(
        c.general_category(),
        GeneralCategory::Format
            | GeneralCategory::PrivateUse
            | GeneralCategory::Unassigned
            | GeneralCategory::Surrogate
            | GeneralCategory::LineSeparator
            | GeneralCategory::ParagraphSeparator
    ) || c.is_control()
        || matches!(
            c,
            '\u{1680}' | '\u{1806}' | '\u{2ff0}'..='\u{2fff}' | '\u{31ef}' | '\u{fffc}' | '\u{fffd}'
        )
}

/// Case folding followed by compatibility composition, where it differs from
/// `char::to_lowercase`.
fn fold(c: char) -> String {
    let single = |n: u32| char::from_u32(n).unwrap_or(c).to_string();
    match c {
        // Deviation characters stay (non-transitional).
        '\u{df}' | '\u{3c2}' | '\u{200c}' | '\u{200d}' => c.to_string(),
        // Cherokee folds to the capitals.
        '\u{13a0}'..='\u{13f5}' => c.to_string(),
        '\u{13f8}'..='\u{13fd}' => single(c as u32 - 8),
        '\u{ab70}'..='\u{abbf}' => single(c as u32 - 0xab70 + 0x13a0),
        '\u{345}' => '\u{3b9}'.to_string(),
        '\u{3f2}' | '\u{3f9}' => '\u{3c3}'.to_string(),
        // Historic Cyrillic letter forms.
        '\u{1c80}'..='\u{1c88}' => {
            const TO: [u32; 9] = [0x432, 0x434, 0x43e, 0x441, 0x442, 0x442, 0x44a, 0x463, 0xa64b];
            single(TO[(c as u32 - 0x1c80) as usize])
        }
        _ => {
            let lower = |s: &str| s.chars().flat_map(char::to_lowercase).collect::<String>();
            let text = nfkc(lower(&nfkc(c.to_string())));
            // A Greek letter with ypogegrammi folds to the letter and an iota.
            match makepad_js::normalized(&text, false, false) {
                Some(parts) if parts.contains('\u{345}') => nfc(parts.replace('\u{345}', "\u{3b9}")),
                _ => text,
            }
        }
    }
}

/// UTS #46 §4 step 1: appends what `c` maps to. A disallowed code point is kept, and
/// fails its label's validation.
fn map_char(c: char, out: &mut String) {
    if is_label_separator(c) {
        out.push('.');
    } else if is_disallowed(c) && !is_ignored(c) && !matches!(c, '\u{200c}' | '\u{200d}') {
        out.push(c);
    } else if !is_ignored(c) {
        let mapped = fold(c);
        // One that would bring a label separator with it is disallowed too.
        if mapped.chars().any(|m| matches!(m, '.' | '\u{3002}')) {
            out.push(c);
        } else {
            out.push_str(&mapped);
        }
    }
}

/// Whether `c` has status `valid` (or `deviation`): it maps to itself.
fn is_valid(c: char) -> bool {
    if matches!(c, '\u{200c}' | '\u{200d}') {
        return true;
    }
    if is_disallowed(c) || is_ignored(c) || is_label_separator(c) {
        return false;
    }
    fold(c).chars().eq([c])
}

fn is_virama(c: char) -> bool {
    get_canonical_combining_class(c) == CanonicalCombiningClass::Virama
}

/// The Arabic-script joining types `R` and `D` (the letters U+200C may sit between),
/// and `T` for marks.
#[derive(Clone, Copy, PartialEq)]
enum Joining {
    Right,
    Dual,
    Transparent,
    Other,
}

fn joining(c: char) -> Joining {
    match c as u32 {
        0x622..=0x625 | 0x627 | 0x629 | 0x62f..=0x632 | 0x648 | 0x671..=0x673 | 0x675..=0x677
        | 0x688..=0x699 | 0x6c0 | 0x6c3..=0x6cb | 0x6cd | 0x6cf | 0x6d2 | 0x6d3 | 0x6d5
        | 0x6ee | 0x6ef => Joining::Right,
        0x620 | 0x626 | 0x628 | 0x62a..=0x62e | 0x633..=0x63f | 0x641..=0x647 | 0x649 | 0x64a
        | 0x66e | 0x66f | 0x678..=0x687 | 0x69a..=0x6bf | 0x6c1 | 0x6c2 | 0x6cc | 0x6ce
        | 0x6d0 | 0x6d1 | 0x6fa..=0x6fc | 0x6ff => Joining::Dual,
        _ => match c.general_category() {
            GeneralCategory::NonspacingMark | GeneralCategory::EnclosingMark | GeneralCategory::Format => {
                Joining::Transparent
            }
            _ => Joining::Other,
        },
    }
}

/// RFC 5892 appendix A.1 and A.2.
fn joiners_in_context(label: &[char]) -> bool {
    label.iter().enumerate().all(|(i, &c)| {
        if !matches!(c, '\u{200c}' | '\u{200d}') || (i > 0 && is_virama(label[i - 1])) {
            return true;
        }
        let beside = |mut side: std::slice::Iter<char>, back: bool| {
            let next = |c: &char| joining(*c) != Joining::Transparent || matches!(c, '\u{200c}' | '\u{200d}');
            let found = if back { side.rfind(|c| next(c)) } else { side.find(|c| next(c)) };
            found.map_or(Joining::Other, |&c| joining(c))
        };
        // U+200C also joins a left- or dual-joining letter to a right- or dual-joining one.
        c == '\u{200c}'
            && beside(label[..i].iter(), true) == Joining::Dual
            && matches!(beside(label[i + 1..].iter(), false), Joining::Right | Joining::Dual)
    })
}

/// RFC 5893 §2, the six conditions on a label of a bidirectional domain name.
fn satisfies_bidi_rule(label: &str) -> bool {
    use BidiClass::*;
    let classes = || label.chars().map(bidi_class);
    let last = classes().rev().find(|&c| c != NSM);
    match classes().next() {
        None => true,
        Some(R | AL) => {
            classes().all(|c| matches!(c, R | AL | AN | EN | ES | CS | ET | ON | BN | NSM))
                && matches!(last, Some(R | AL | EN | AN))
                && !(classes().any(|c| c == EN) && classes().any(|c| c == AN))
        }
        Some(L) => {
            classes().all(|c| matches!(c, L | EN | ES | CS | ET | ON | BN | NSM))
                && matches!(last, Some(L | EN))
        }
        Some(_) => false,
    }
}

/// UTS #46 §4.1, the validity criteria of one label in Unicode form.
fn validate_label(label: &str) -> Result<(), UrlError> {
    let chars: Vec<char> = label.chars().collect();
    let mark = |c: &char| {
        matches!(
            c.general_category(),
            GeneralCategory::NonspacingMark | GeneralCategory::SpacingMark | GeneralCategory::EnclosingMark
        )
    };
    // Neither a non-ASCII label nor a decoded one may claim to be Punycode.
    if label.starts_with("xn--")
        || chars.first().is_some_and(mark)
        || !chars.iter().all(|&c| is_valid(c))
        || !joiners_in_context(&chars)
    {
        return Err(UrlError("invalid domain label"));
    }
    Ok(())
}

/// The Unicode form of an `xn--` label.
fn decode_label(suffix: &str, label: &str) -> Result<String, UrlError> {
    let decoded = punycode_decode(suffix)?;
    if nfc(decoded.clone()) != decoded || punycode_encode(&decoded)? != label {
        return Err(UrlError("non-canonical punycode label"));
    }
    Ok(decoded)
}

/// Domain to ASCII (URL §3.3, UTS #46 §4.2) for a domain that is not plain ASCII.
pub(super) fn to_ascii(domain: &str) -> Result<String, UrlError> {
    let mut mapped = String::new();
    domain.chars().for_each(|c| map_char(c, &mut mapped));
    let mapped = nfc(mapped);
    let mut ascii = Vec::new();
    let mut unicode = Vec::new();
    for label in mapped.split('.') {
        let form = match label.strip_prefix("xn--") {
            Some(suffix) if label.is_ascii() => {
                ascii.push(label.to_owned());
                decode_label(suffix, label)?
            }
            _ => {
                ascii.push(if label.is_ascii() { label.to_owned() } else { punycode_encode(label)? });
                label.to_owned()
            }
        };
        // An ASCII label that is not Punycode passes every criterion but the Bidi rule.
        if !label.is_ascii() || label.starts_with("xn--") {
            validate_label(&form)?;
        }
        unicode.push(form);
    }
    let right_to_left = |c| matches!(bidi_class(c), BidiClass::R | BidiClass::AL | BidiClass::AN);
    if unicode.iter().any(|l| l.chars().any(right_to_left)) && !unicode.iter().all(|l| satisfies_bidi_rule(l)) {
        return Err(UrlError("domain breaks the Bidi rule"));
    }
    Ok(ascii.join("."))
}

#[test]
fn small_seal_idna_boundaries() {
    for c in ['\u{3d000}', '\u{3fc3f}'] {
        let domain = format!("{c}.example");
        let ascii = to_ascii(&domain).unwrap();
        assert_eq!(punycode_decode(&ascii[4..ascii.find('.').unwrap()]).unwrap(), c.to_string());
        assert_eq!(to_ascii(&ascii).unwrap(), ascii);
    }
    for c in ['\u{3cfff}', '\u{3fc40}'] {
        assert!(to_ascii(&format!("{c}.example")).is_err());
    }
}
