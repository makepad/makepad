#![forbid(unsafe_code)]

//! Lexical rules shared by GLSL ES and WGSL. Each front end handles its own
//! keywords, numeric suffixes, representable ranges and diagnostics.

pub(super) fn vector_width(head: &[u8]) -> Option<u8> {
    let &[b'v', b'e', b'c', n @ b'2'..=b'4'] = head else { return None };
    Some(n - b'0')
}

pub(super) fn matrix_shape(head: &[u8]) -> Option<(u8, u8)> {
    let &[b'm', b'a', b't', c @ b'2'..=b'4', b'x', r @ b'2'..=b'4'] = head else { return None };
    Some((c - b'0', r - b'0'))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Number { Hex, Integer, Float }

/// Scan through the last digit, leaving suffixes and WGSL hex floats to the
/// caller. The numeric parser diagnoses missing digits in an exponent.
pub(crate) fn scan_number(bytes: &[u8], start: usize) -> Option<(Number, usize)> {
    let first = bytes[start];
    if !first.is_ascii_digit() && !(first == b'.' && bytes.get(start + 1).is_some_and(u8::is_ascii_digit)) {
        return None;
    }
    let mut i = start;
    if first == b'0' && matches!(bytes.get(i + 1), Some(b'x' | b'X')) {
        i += 2;
        while bytes.get(i).is_some_and(u8::is_ascii_hexdigit) { i += 1; }
        return Some((Number::Hex, i));
    }
    let mut kind = Number::Integer;
    while bytes.get(i).is_some_and(u8::is_ascii_digit) { i += 1; }
    if bytes.get(i) == Some(&b'.') {
        kind = Number::Float;
        i += 1;
        while bytes.get(i).is_some_and(u8::is_ascii_digit) { i += 1; }
    }
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        kind = Number::Float;
        i += 1;
        if matches!(bytes.get(i), Some(b'+' | b'-')) { i += 1; }
        while bytes.get(i).is_some_and(u8::is_ascii_digit) { i += 1; }
    }
    Some((kind, i))
}

/// Longest match first. Emit directly into either public token enum.
macro_rules! punctuation {
    ($bytes:expr, $kind:ident) => {
        match $bytes {
            [b'<', b'<', b'=', ..] => Some(($kind::ShlAssign, 3)),
            [b'>', b'>', b'=', ..] => Some(($kind::ShrAssign, 3)),
            [b'+', b'+', ..] => Some(($kind::PlusPlus, 2)),
            [b'-', b'-', ..] => Some(($kind::MinusMinus, 2)),
            [b'<', b'<', ..] => Some(($kind::Shl, 2)),
            [b'>', b'>', ..] => Some(($kind::Shr, 2)),
            [b'<', b'=', ..] => Some(($kind::Le, 2)),
            [b'>', b'=', ..] => Some(($kind::Ge, 2)),
            [b'=', b'=', ..] => Some(($kind::EqEq, 2)),
            [b'!', b'=', ..] => Some(($kind::BangEq, 2)),
            [b'&', b'&', ..] => Some(($kind::AndAnd, 2)),
            [b'|', b'|', ..] => Some(($kind::OrOr, 2)),
            [b'+', b'=', ..] => Some(($kind::PlusAssign, 2)),
            [b'-', b'=', ..] => Some(($kind::MinusAssign, 2)),
            [b'*', b'=', ..] => Some(($kind::StarAssign, 2)),
            [b'/', b'=', ..] => Some(($kind::SlashAssign, 2)),
            [b'%', b'=', ..] => Some(($kind::PercentAssign, 2)),
            [b'&', b'=', ..] => Some(($kind::AmpAssign, 2)),
            [b'|', b'=', ..] => Some(($kind::PipeAssign, 2)),
            [b'^', b'=', ..] => Some(($kind::CaretAssign, 2)),
            [b'(', ..] => Some(($kind::LParen, 1)),
            [b')', ..] => Some(($kind::RParen, 1)),
            [b'{', ..] => Some(($kind::LBrace, 1)),
            [b'}', ..] => Some(($kind::RBrace, 1)),
            [b'[', ..] => Some(($kind::LBracket, 1)),
            [b']', ..] => Some(($kind::RBracket, 1)),
            [b';', ..] => Some(($kind::Semi, 1)),
            [b',', ..] => Some(($kind::Comma, 1)),
            [b'.', ..] => Some(($kind::Dot, 1)),
            [b':', ..] => Some(($kind::Colon, 1)),
            [b'+', ..] => Some(($kind::Plus, 1)),
            [b'-', ..] => Some(($kind::Minus, 1)),
            [b'*', ..] => Some(($kind::Star, 1)),
            [b'/', ..] => Some(($kind::Slash, 1)),
            [b'%', ..] => Some(($kind::Percent, 1)),
            [b'!', ..] => Some(($kind::Bang, 1)),
            [b'~', ..] => Some(($kind::Tilde, 1)),
            [b'&', ..] => Some(($kind::Amp, 1)),
            [b'|', ..] => Some(($kind::Pipe, 1)),
            [b'^', ..] => Some(($kind::Caret, 1)),
            [b'<', ..] => Some(($kind::Lt, 1)),
            [b'>', ..] => Some(($kind::Gt, 1)),
            [b'=', ..] => Some(($kind::Assign, 1)),
            _ => None,
        }
    };
}
pub(crate) use punctuation;
