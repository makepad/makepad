//! Literal and identifier validation of the Rust scanner, after rustc_parse's lexer cooking
//! (`cook_lexer_literal`, `unescape_error_reporting`) and rustc_literal_escaper's unescape
//! rules: bad escapes, bare CRs, non-ASCII in byte literals, wrong digits for a base, empty
//! exponents, unknown prefixes and non-identifier characters. Only the first error is kept.
//! A literal's suffix and an integer's size are judged where rustc lowers the literal
//! (`report_lit_error`), which a cfg-stripped construct never reaches: those errors go to the
//! parser (`validate` answers them) instead of failing the file.

use crate::lexer::{Span32, Tok, TokenRead, T};
use std::borrow::Cow;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Char,
    Byte,
    Str,
    ByteStr,
    CStr,
}

impl Mode {
    fn is_byte(self) -> bool {
        matches!(self, Mode::Byte | Mode::ByteStr)
    }
    fn allow_high_bytes(self) -> bool {
        matches!(self, Mode::Byte | Mode::ByteStr | Mode::CStr)
    }
    fn is_single(self) -> bool {
        matches!(self, Mode::Char | Mode::Byte)
    }
}

type VErr = (u32, Cow<'static, str>);
pub(crate) type Validation = Result<Vec<VErr>, VErr>;

fn err<T>(pos: usize, msg: impl Into<Cow<'static, str>>) -> Result<T, VErr> {
    Err((pos as u32, msg.into()))
}

/// Where a literal's lowering errors go: the file's list for a literal the parser consumes, none
/// for one in a macro's tokens (judged when an expansion's parse consumes it, cooked_*).
type Lowered<'v> = Option<&'v mut Vec<VErr>>;

fn lowered(sink: Lowered, pos: usize, msg: impl Into<Cow<'static, str>>) {
    if let Some(v) = sink {
        v.push((pos as u32, msg.into()));
    }
}

fn char_at(src: &[u8], i: usize) -> Option<char> {
    let n = match src.get(i)? {
        0..=0x7f => 1,
        b if b >> 5 == 0b110 => 2,
        b if b >> 4 == 0b1110 => 3,
        _ => 4,
    };
    std::str::from_utf8(src.get(i..i + n)?).ok()?.chars().next()
}

/// rustc_parse lexer `cook_doc_comment`: a doc comment holds no bare CR (one not followed by LF).
/// The comments are the gaps between tokens (and after the last one).
fn doc_comment_crs(src: &[u8], toks: &(impl TokenRead + ?Sized)) -> Result<(), VErr> {
    let mut prev_hi = 0usize;
    let check = |lo: usize, hi: usize| -> Result<(), VErr> {
        let hi = hi.min(src.len());
        let g = &src[lo.min(hi)..hi];
        let mut i = 0;
        while i < g.len() {
            match g[i] {
                b' ' | b'\t' | b'\n' | b'\r' => i += 1,
                b'/' if g.get(i + 1) == Some(&b'/') => {
                    let doc = (g.get(i + 2) == Some(&b'/') && g.get(i + 3) != Some(&b'/')) || g.get(i + 2) == Some(&b'!');
                    let start = i;
                    while i < g.len() && g[i] != b'\n' { i += 1; }
                    if doc {
                        if let Some(c) = (start..i).find(|&k| g[k] == b'\r' && g.get(k + 1) != Some(&b'\n')) {
                            return err(lo + c, "bare CR not allowed in doc-comment");
                        }
                    }
                }
                b'/' if g.get(i + 1) == Some(&b'*') => {
                    let doc = (g.get(i + 2) == Some(&b'*') && !matches!(g.get(i + 3), Some(b'*') | Some(b'/'))) || g.get(i + 2) == Some(&b'!');
                    let start = i;
                    let mut depth = 0;
                    while i < g.len() {
                        if g[i] == b'/' && g.get(i + 1) == Some(&b'*') { depth += 1; i += 2; }
                        else if g[i] == b'*' && g.get(i + 1) == Some(&b'/') { depth -= 1; i += 2; if depth == 0 { break; } }
                        else { i += 1; }
                    }
                    if doc {
                        if let Some(c) = (start..i.min(g.len())).find(|&k| g[k] == b'\r' && g.get(k + 1) != Some(&b'\n')) {
                            return err(lo + c, "bare CR not allowed in doc-comment");
                        }
                    }
                }
                _ => return Ok(()),
            }
        }
        Ok(())
    };
    for i in 0..toks.len() {
        let span = toks.span_at(i);
        check(prev_hi, span.lo as usize)?;
        prev_hi = span.hi as usize;
    }
    check(prev_hi, src.len())
}

/// `toks[name]` is the single-segment name right after an attribute's `#[` or `#![`.
fn attr_start(toks: &(impl TokenRead + ?Sized), name: usize) -> bool {
    name >= 2
        && toks.kind_at(name) == T::Ident
        && toks.kind_at(name - 1) == T::OpenBracket
        && (toks.kind_at(name - 2) == T::Pound
            || (name >= 3 && toks.kind_at(name - 2) == T::Not && toks.kind_at(name - 3) == T::Pound))
}

/// Validates the tokens of `src`: the first lexer error fails it; the literal errors rustc reports
/// where it lowers a literal are the answer, by position, for the parser to report those outside
/// cfg-stripped code.
pub fn validate(src: &[u8], toks: &[Tok], edition: u16) -> Result<Vec<VErr>, VErr> {
    validate_impl(src, toks, edition)
}

pub fn validate_soa(src: &[u8], kinds: &[T], spans: &[Span32], edition: u16) -> Result<Vec<VErr>, VErr> {
    validate_impl(src, &(kinds, spans), edition)
}

/// The validation of a skeleton lex's `T::LazyBody` once its body is lexed (`validate_soa` skips
/// the body's bytes): `src` is the body's text and `toks` its lex, positions relative to it; the
/// answer's positions are the file's (`base_offset`: where the body starts). A fn body's tokens
/// stand at parse level as at the file's validation, so the answers are the ones it would give.
pub fn validate_body_soa(src: &[u8], toks: &crate::lexer::LexToks, edition: u16, base_offset: u32) -> (Option<crate::lexer::LexError>, Vec<(u32, String)>) {
    match validate_soa(src, &toks.kinds, &toks.spans, edition) {
        Ok(lowers) => (None, lowers.into_iter().map(|(pos, msg)| (pos + base_offset, msg.into_owned())).collect()),
        Err((pos, msg)) => (Some(crate::lexer::LexError { pos: pos + base_offset, msg }), Vec::new()),
    }
}

/// The lexical errors of `src[body_lo..body_hi]` (a `T::LazyBody` that is never parsed: a
/// cfg-stripped fn's body): rustc lexes and cooks every token of a file, stripped or not. The
/// literal lowering errors are not lexical (a stripped literal is never lowered) and are dropped.
#[cfg(test)]
pub fn validate_lazy_slice(src: &[u8], body_lo: u32, body_hi: u32, edition: u16) -> Option<crate::lexer::LexError> {
    let body = &src[body_lo as usize..body_hi as usize];
    let mut toks = crate::lexer::LexToks::with_capacity(body.len() / 4);
    if let Err(e) = crate::lexer::lex_soa_keep_shebang(body, edition, &mut toks) {
        return Some(crate::lexer::LexError { pos: e.pos + body_lo, msg: e.msg });
    }
    validate_body_soa(body, &toks, edition, body_lo).0
}

fn validate_impl(src: &[u8], toks: &(impl TokenRead + ?Sized), edition: u16) -> Validation {
    let len = toks.len();
    // rustc_span source_map `read_file`: a source file is read as a `String`
    if let Err(e) = std::str::from_utf8(src) {
        return err(e.valid_up_to(), "stream did not contain valid UTF-8");
    }
    // With no CR, no token gap can contain a malformed doc comment.
    if crate::lexer::find_byte(src, 0, b'\r') < src.len() { doc_comment_crs(src, toks)?; }
    let text_at = |i| {
        let span = toks.span_at(i);
        &src[span.lo as usize..span.hi as usize]
    };
    // Delimiter stack: true inside a macro invocation/definition or an attribute, whose tokens are
    // not literals yet. rustc cooks a literal's value and suffix when the parser consumes it
    // (`report_lit_error`), so those checks are skipped there; the lexer's own (escapes, digits of a
    // base, exponents, `_` suffix, token starts) apply everywhere.
    let mut stack: Vec<bool> = Vec::new();
    let mut lowers = Vec::new();
    for k in 0..len {
        let kind = toks.kind_at(k);
        // (`#[name = value]`: rustc parses the value as an expression)
        let parse_level = || !stack.last().copied().unwrap_or(false) || (k >= 2 && toks.kind_at(k - 1) == T::Eq && attr_start(toks, k - 2));
        match kind {
            T::OpenParen | T::OpenBracket | T::OpenBrace => {
                let prev = |n: usize| if k >= n { Some(toks.kind_at(k - n)) } else { None };
                let bang = prev(1) == Some(T::Not) || (prev(2) == Some(T::Not) && matches!(prev(1), Some(T::Ident)));
                let attr = kind == T::OpenBracket && (prev(1) == Some(T::Pound) || (prev(1) == Some(T::Not) && prev(2) == Some(T::Pound)));
                // (the std macros that parse their arguments as expressions consume the literals)
                let parsed_args = bang && prev(1) == Some(T::Not) && k >= 2 && toks.kind_at(k - 2) == T::Ident && matches!(text_at(k - 2),
                    b"println" | b"print" | b"eprintln" | b"eprint" | b"format" | b"format_args" | b"write" | b"writeln" | b"panic" | b"assert" | b"assert_eq" | b"assert_ne"
                    | b"debug_assert" | b"debug_assert_eq" | b"debug_assert_ne" | b"vec" | b"unreachable" | b"todo" | b"unimplemented" | b"dbg"
                    | b"concat" | b"env" | b"option_env" | b"include" | b"include_str" | b"include_bytes" | b"compile_error" | b"cfg");
                // (rustc parses `#[cfg(..)]` as a predicate; any other attribute's list is its macro's tokens)
                let cfg = kind == T::OpenParen && prev(1) == Some(T::Ident) && text_at(k - 1) == b"cfg" && attr_start(toks, k - 1);
                stack.push(!cfg && (!parse_level() || (bang && !parsed_args) || attr));
                continue;
            }
            T::CloseParen | T::CloseBracket | T::CloseBrace => { stack.pop(); continue; }
            T::Str | T::ByteStr | T::CStr | T::RawStr | T::Char | T::Byte | T::Int | T::Float | T::Ident | T::RawIdent => {}
            _ => continue,
        }
        let span = toks.span_at(k);
        let (lo, hi) = (span.lo as usize, span.hi as usize);
        let sink = parse_level().then_some(&mut lowers);
        match kind {
            T::Str => quoted(src, lo, hi, 0, b'"', Mode::Str, sink)?,
            T::ByteStr if src[lo + 1] == b'"' => quoted(src, lo, hi, 1, b'"', Mode::ByteStr, sink)?,
            T::CStr if src[lo + 1] == b'"' => quoted(src, lo, hi, 1, b'"', Mode::CStr, sink)?,
            T::ByteStr | T::CStr | T::RawStr => raw(src, lo, hi, kind, sink)?,
            T::Char => quoted(src, lo, hi, 0, b'\'', Mode::Char, sink)?,
            T::Byte => quoted(src, lo, hi, 1, b'\'', Mode::Byte, sink)?,
            T::Int | T::Float => number(src, lo, hi, kind == T::Float, sink)?,
            T::Ident | T::RawIdent => {
                if src[lo..hi].is_ascii() {
                    // an ASCII identifier directly followed by a quote is a reserved prefix
                    // (rustc_lexer `UnknownPrefix`; an error from edition 2021)
                    if edition >= 2021 && kind == T::Ident {
                        if k + 1 < len {
                            let n = toks.at(k + 1);
                            if n.lo as usize == hi && matches!(n.kind, T::Str | T::Char) {
                                return err(lo, format!("prefix `{}` is unknown", String::from_utf8_lossy(&src[lo..hi])));
                            }
                        }
                    }
                } else {
                    ident(src, lo, hi)?;
                }
                if kind == T::RawIdent && matches!(&src[lo + 2..hi], b"self" | b"super" | b"crate" | b"Self" | b"_") {
                    return err(lo, format!("`{}` cannot be a raw identifier", String::from_utf8_lossy(&src[lo + 2..hi])));
                }
            }
            _ => {}
        }
    }
    Ok(lowers)
}

fn ident(src: &[u8], lo: usize, hi: usize) -> Result<(), VErr> {
    let mut i = lo;
    while i < hi {
        let c = match char_at(src, i) {
            Some(c) => c,
            None => return err(i, "invalid UTF-8"),
        };
        // (no Unicode property tables here: only what is certainly not an identifier character is
        // rejected -- the emoji blocks, whitespace, control and format characters)
        if !c.is_ascii() && (is_emoji_approx(c) || c.is_whitespace() || c.is_control() || matches!(c as u32, 0x200B..=0x200F | 0x2028..=0x202E | 0x2060..=0x206F | 0xFEFF)) {
            if c == '\u{1F980}' {
                return err(i, "Ferris cannot be used as an identifier");
            }
            if is_emoji_approx(c) {
                return err(i, format!("identifiers cannot contain emoji: `{}`", String::from_utf8_lossy(&src[lo..hi])));
            }
            return err(i, format!("unknown start of token: \\u{{{:x}}}", c as u32));
        }
        i += c.len_utf8();
    }
    Ok(())
}

fn is_emoji_approx(c: char) -> bool {
    matches!(c as u32, 0x1F000..=0x1FAFF | 0x2190..=0x21FF | 0x2300..=0x23FF | 0x2460..=0x24FF | 0x25A0..=0x27BF
        | 0x2900..=0x297F | 0x2B00..=0x2BFF | 0x3030 | 0x303D | 0x3297 | 0x3299 | 0xA9 | 0xAE | 0x203C | 0x2049 | 0x2122
        | 0x2139 | 0xFE0F | 0x20E3 | 0xE0020..=0xE007F)
}

const NUMBER_SUFFIXES: &[&str] = &["i8", "i16", "i32", "i64", "i128", "isize", "u8", "u16", "u32", "u64", "u128", "usize", "f16", "f32", "f64", "f128"];

/// rustc_session errors.rs fix_base_capitalisation: the suffix of a `0` is `B`/`O`/`X` and digits of that base.
fn fix_base_capitalisation(suffix: &str) -> bool {
    let mut chars = suffix.chars();
    let base = match chars.next() { Some('B') => 2, Some('O') => 8, Some('X') => 16, _ => return false };
    chars.filter(|c| *c != '_').take_while(|c| *c != 'i' && *c != 'u').all(|c| c.to_digit(base).is_some())
}

/// The checks rustc makes when the parser cooks a number literal (its suffix and value), for a
/// literal the token-level validation skipped (macro arguments the parser consumes later).
pub fn cooked_number(text: &[u8], float: bool) -> Result<(), String> {
    let mut lowers = Vec::new();
    number(text, 0, text.len(), float, Some(&mut lowers)).map_err(|e| e.1.into_owned())?;
    lowers.into_iter().next().map_or(Ok(()), |e| Err(e.1.into_owned()))
}

fn number(src: &[u8], lo: usize, hi: usize, float: bool, sink: Lowered) -> Result<(), VErr> {
    let b = &src[lo..hi];
    // the digits of the literal (suffix excluded) and, for an integer, its value
    let body_end;
    let mut radix = 10u32;
    if b.len() >= 2 && b[0] == b'0' && matches!(b[1], b'b' | b'o' | b'x') {
        radix = match b[1] {
            b'b' => 2,
            b'o' => 8,
            _ => 16,
        };
        let mut j = 2;
        let mut digits = 0;
        while j < b.len() && (b[j] == b'_' || b[j].is_ascii_digit() || (radix == 16 && b[j].is_ascii_hexdigit())) {
            if b[j] != b'_' {
                if b[j].is_ascii_digit() && (b[j] - b'0') as u32 >= radix {
                    return err(lo + j, format!("invalid digit for a base {radix} literal"));
                }
                digits += 1;
            }
            j += 1;
        }
        if digits == 0 {
            return err(lo, "E0768: no valid digits found for number");
        }
        body_end = j;
    } else {
        // decimal: digits, optional fraction and exponent, then the suffix; a suffix that starts
        // with `e`/`E` is an exponent without digits
        let mut j = 0;
        while j < b.len() && (b[j].is_ascii_digit() || b[j] == b'_') {
            j += 1;
        }
        if j < b.len() && b[j] == b'.' {
            j += 1;
            while j < b.len() && (b[j].is_ascii_digit() || b[j] == b'_') {
                j += 1;
            }
        }
        if j < b.len() && matches!(b[j], b'e' | b'E') {
            let mut k = j + 1;
            if k < b.len() && matches!(b[k], b'+' | b'-') {
                k += 1;
            }
            while k < b.len() && b[k] == b'_' {
                k += 1;
            }
            if !(k < b.len() && b[k].is_ascii_digit()) {
                return err(lo + j, "expected at least one digit in exponent");
            }
            while k < b.len() && (b[k].is_ascii_digit() || b[k] == b'_') {
                k += 1;
            }
            j = k;
        }
        body_end = j;
    }
    // (an integer's digits are all the literal holds before the suffix)
    let suffix = std::str::from_utf8(&b[body_end..]).unwrap_or("?");
    let Some(sink) = sink else {
        return Ok(());
    };
    if !suffix.is_empty() && !NUMBER_SUFFIXES.contains(&suffix) {
        // rustc_session report_lit_error: `0X1F` is a capitalised base prefix (fix_base_capitalisation)
        if !float && &b[..body_end] == b"0" && fix_base_capitalisation(suffix) {
            lowered(Some(sink), lo, "invalid base prefix for number literal");
        } else {
            lowered(Some(sink), lo + body_end, format!("invalid suffix `{suffix}` for {} literal", if float { "float" } else { "number" }));
        }
        return Ok(());
    }
    if !float {
        let digits = if radix == 10 { &b[..body_end] } else { &b[2..body_end] };
        let mut v: u128 = 0;
        for &c in digits {
            if c == b'_' {
                continue;
            }
            let d = (c as char).to_digit(radix).unwrap_or(0) as u128;
            match v.checked_mul(radix as u128).and_then(|x| x.checked_add(d)) {
                Some(x) => v = x,
                None => {
                    lowered(Some(sink), lo, "integer literal is too large");
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

fn raw(src: &[u8], lo: usize, hi: usize, kind: T, sink: Lowered) -> Result<(), VErr> {
    // prefix: r | br | cr, then #*, then the quote
    let mut i = lo;
    while src[i] != b'#' && src[i] != b'"' {
        i += 1;
    }
    let mut hashes = 0;
    while src[i] == b'#' {
        hashes += 1;
        i += 1;
    }
    if hashes > 255 {
        return err(lo, format!("too many `#` symbols: raw strings may be delimited by up to 255 `#` symbols, but found {hashes}"));
    }
    let body_lo = i + 1;
    // the closing quote: the last quote of the token followed by the hashes
    let mut end = hi;
    while end > body_lo && src[end - 1] != b'"' {
        end -= 1;
    }
    let body_hi = end.saturating_sub(1).max(body_lo);
    suffix(src, (end + hashes).min(hi), hi, sink, match kind {
        T::ByteStr => "byte string",
        T::CStr => "C string",
        _ => "string",
    })?;
    let mut j = body_lo;
    while j < body_hi {
        let c = src[j];
        if c == b'\r' && src.get(j + 1) != Some(&b'\n') {
            return err(j, "bare CR not allowed in raw string");
        }
        if c >= 0x80 && kind == T::ByteStr {
            let ch = char_at(src, j).unwrap_or('\u{fffd}');
            return err(j, "non-ASCII character in raw byte string literal".to_string() + &format!(" ({ch:?})"));
        }
        if c == 0 && kind == T::CStr {
            return err(j, "null characters in C string literals are not supported");
        }
        j += 1;
    }
    Ok(())
}

/// A quoted literal's suffix `src[lo..hi]`: `_` is the lexer's error, any other is judged when the
/// literal is lowered (rustc_session `InvalidLiteralSuffix`, `kind` = `LitKind::descr`).
fn suffix(src: &[u8], lo: usize, hi: usize, sink: Lowered, kind: &str) -> Result<(), VErr> {
    if lo == hi {
        return Ok(());
    }
    if &src[lo..hi] == b"_" {
        return err(lo, "underscore literal suffix is not allowed");
    }
    lowered(sink, lo, format!("suffixes on {kind} literals are invalid"));
    Ok(())
}

/// The suffix of a quoted literal cooked by the parser outside the file validation (an expansion's).
pub fn cooked_quoted(text: &[u8]) -> Result<(), String> {
    // a suffix holds no quotes, and comes after a raw string's hashes
    let Some(q) = text.iter().rposition(|c| matches!(c, b'"' | b'\'')) else {
        return Ok(());
    };
    let lo = q + 1 + text[q + 1..].iter().take_while(|c| **c == b'#').count();
    let kind = match (text[0], text.get(1)) {
        (b'\'', _) => "char",
        (b'b', Some(b'\'')) => "byte",
        (b'b', _) => "byte string",
        (b'c', _) => "C string",
        _ => "string",
    };
    let mut lowers = Vec::new();
    suffix(text, lo, text.len(), Some(&mut lowers), kind).map_err(|(_, msg)| msg.into_owned())?;
    lowers.into_iter().next().map_or(Ok(()), |e| Err(e.1.into_owned()))
}

fn quoted(src: &[u8], lo: usize, hi: usize, prefix: usize, q: u8, mode: Mode, sink: Lowered) -> Result<(), VErr> {
    let body_lo = lo + prefix + 1;
    // the closing quote is the last one of the token (a suffix holds no quotes)
    let mut end = hi;
    while end > body_lo && src[end - 1] != q {
        end -= 1;
    }
    let body_hi = end.saturating_sub(1).max(body_lo);
    suffix(src, end, hi, sink, match mode {
        Mode::Char => "char",
        Mode::Byte => "byte",
        Mode::Str => "string",
        Mode::ByteStr => "byte string",
        Mode::CStr => "C string",
    })?;
    // fast path: nothing to check in plain ASCII text without escapes
    let body = &src[body_lo..body_hi];
    if !mode.is_single() && !body.iter().any(|&c| c == b'\\' || c == b'\r' || c >= 0x80 || c == 0) {
        return Ok(());
    }
    let mut i = body_lo;
    let mut units = 0;
    if body.is_empty() && mode.is_single() {
        return err(lo, "empty character literal");
    }
    while i < body_hi {
        let c = src[i];
        let start = i;
        match c {
            b'\\' => {
                i += 1;
                let Some(&e) = src.get(i).filter(|_| i < body_hi) else {
                    return err(start, "invalid trailing slash in literal");
                };
                i += 1;
                match e {
                    b'"' | b'\'' | b'n' | b'r' | b't' | b'\\' => {}
                    b'0' => {
                        if mode == Mode::CStr {
                            return err(start, "null characters in C string literals are not supported");
                        }
                    }
                    b'x' => {
                        let mut v = 0u32;
                        for k in 0..2 {
                            let Some(&d) = src.get(i).filter(|_| i < body_hi) else {
                                return err(start, "numeric character escape is too short");
                            };
                            let Some(dv) = (d as char).to_digit(16) else {
                                let ch = char_at(src, i).unwrap_or('?');
                                return err(i, format!("invalid character in numeric character escape: `{ch}`"));
                            };
                            v = v * 16 + dv;
                            i += 1;
                            let _ = k;
                        }
                        if !mode.allow_high_bytes() && v > 0x7f {
                            return err(start, "out of range hex escape");
                        }
                        if mode == Mode::CStr && v == 0 {
                            return err(start, "null characters in C string literals are not supported");
                        }
                    }
                    b'u' => {
                        if src.get(i) != Some(&b'{') || i >= body_hi {
                            return err(start, "incorrect unicode escape sequence");
                        }
                        i += 1;
                        let mut value = 0u32;
                        let mut n_digits = 0;
                        let mut closed = false;
                        let mut first = true;
                        while i < body_hi {
                            let d = src[i];
                            if d == b'}' {
                                if first {
                                    return err(start, "empty unicode escape");
                                }
                                i += 1;
                                closed = true;
                                break;
                            }
                            if d == b'_' {
                                if first {
                                    return err(start, "invalid start of unicode escape: `_`");
                                }
                                i += 1;
                                continue;
                            }
                            first = false;
                            let Some(dv) = (d as char).to_digit(16) else {
                                let ch = char_at(src, i).unwrap_or('?');
                                return err(i, format!("invalid character in unicode escape: `{ch}`"));
                            };
                            n_digits += 1;
                            if n_digits > 6 {
                                return err(start, "overlong unicode escape");
                            }
                            value = value * 16 + dv;
                            i += 1;
                        }
                        if !closed {
                            return err(start, "unterminated unicode escape");
                        }
                        if mode.is_byte() {
                            return err(start, "unicode escape in byte string");
                        }
                        if (0xD800..=0xDFFF).contains(&value) || value > 0x10FFFF {
                            return err(start, "invalid unicode character escape");
                        }
                        // rustc_literal_escaper `CStr::char2unit`
                        if mode == Mode::CStr && value == 0 {
                            return err(start, "null characters in C string literals are not supported");
                        }
                    }
                    b'\n' if !mode.is_single() => {
                        while i < body_hi && matches!(src[i], b' ' | b'\n' | b'\t' | b'\r') {
                            i += 1;
                        }
                    }
                    b'\r' if !mode.is_single() && src.get(i) == Some(&b'\n') => {
                        while i < body_hi && matches!(src[i], b' ' | b'\n' | b'\t' | b'\r') {
                            i += 1;
                        }
                    }
                    _ => {
                        let ch = char_at(src, i - 1).unwrap_or('?');
                        let shown = match ch {
                            '\n' => "\\n".to_string(),
                            '\r' => "\\r".to_string(),
                            '\t' => "\\t".to_string(),
                            c => c.to_string(),
                        };
                        let what = if mode.is_byte() { "unknown byte escape" } else { "unknown character escape" };
                        return err(start, format!("{what}: `{shown}`"));
                    }
                }
            }
            b'\r' => {
                if src.get(i + 1) == Some(&b'\n') && !mode.is_single() {
                    i += 1;
                } else if mode.is_single() {
                    return err(i, "character constant must be escaped: `\\r`");
                } else {
                    return err(i, "bare CR not allowed in string, use `\\r` instead");
                }
            }
            // rustc_literal_escaper `unescape_single`: EscapeOnlyChar
            b'\n' | b'\t' | b'\'' if mode.is_single() => {
                let shown = match c {
                    b'\n' => "\\n",
                    b'\t' => "\\t",
                    _ => "'",
                };
                return err(i, format!("{} constant must be escaped: `{shown}`", if mode == Mode::Byte { "byte" } else { "character" }));
            }
            0 if mode == Mode::CStr => return err(i, "null characters in C string literals are not supported"),
            c if c >= 0x80 => {
                let ch = char_at(src, i).unwrap_or('\u{fffd}');
                if mode.is_byte() {
                    return err(i, format!("non-ASCII character in {}", if mode == Mode::Byte { "byte literal" } else { "byte string literal" }));
                }
                i += ch.len_utf8();
            }
            _ => i += 1,
        }
        units += 1;
        if mode.is_single() && units == 1 && i < body_hi {
            return err(lo, "character literal may only contain one codepoint");
        }
    }
    Ok(())
}
