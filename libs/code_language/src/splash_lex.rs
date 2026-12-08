//! Source-only Splash lexer shared by the editor and the text frontend.
//!
//! Token grammar is copied from `platform/script/src/tokenizer.rs`
//! (`ScriptTokenizer::tokenize`). That tokenizer is char-indexed, retains the
//! whole original text, interns identifiers as `LiveId` on a `ScriptHeap`, and
//! has no cancellation or `Eq`/`Hash` continuation, so it cannot serve as a
//! leaf byte lexer. This module keeps the same classification decisions as a
//! cancellable byte lexer with per-line continuation.
//!
//! Keywords are the parser reserved set listed in
//! `platform/script/src/parser.rs` (the highlighting subset named in the
//! text-formats design). `#(...)` bodies are not lexed as Rust.

use crate::cpp_lex::LexError;
use crate::token::{TokenRole, TokenSpan};

/// Version of this lexer; part of parse and search cache identity.
pub const SPLASH_LEXER_VERSION: u32 = 3;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
enum SplashMode {
    #[default]
    Normal,
    BlockComment,
    String,
    /// Inside `r"…"` or `r#"…"#` (no escapes; may span lines).
    RawString,
}

/// Provider-owned line continuation. Default is Normal.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct SplashState {
    mode: SplashMode,
    /// Nesting depth of `/* */` comments. Capped at 255.
    comment_depth: u8,
    /// `true` = `"..."`, `false` = `'...'`. Meaningful in `String` mode.
    string_double: bool,
    /// The `#`s of the raw string open (`RawString` mode): it closes at a
    /// `"` followed by as many.
    raw_hashes: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplashKind {
    Whitespace,
    Comment,
    Identifier,
    Keyword,
    Number,
    String,
    Color,
    RustValue,
    Punctuator,
    Delimiter,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SplashToken {
    pub start: u32,
    pub end: u32,
    pub kind: SplashKind,
}

impl SplashKind {
    pub fn role(self) -> TokenRole {
        match self {
            SplashKind::Whitespace => TokenRole::Whitespace,
            SplashKind::Comment => TokenRole::Comment,
            SplashKind::Identifier => TokenRole::Identifier,
            SplashKind::Keyword => TokenRole::Keyword,
            SplashKind::Number => TokenRole::Number,
            SplashKind::String => TokenRole::String,
            SplashKind::Color => TokenRole::Constant,
            SplashKind::RustValue => TokenRole::Preprocessor,
            SplashKind::Punctuator => TokenRole::Punctuator,
            SplashKind::Delimiter => TokenRole::Delimiter,
            SplashKind::Unknown => TokenRole::Unknown,
        }
    }
}

/// Parser reserved words that this lexer highlights. Sorted for binary search.
const KEYWORDS: &[&str] = &[
    "and", "break", "continue", "do", "else", "false", "fn", "for", "if", "in", "is", "let", "loop",
    "match", "nil", "or", "return", "self", "true", "try", "use", "var", "while",
];

fn is_keyword(ident: &str) -> bool {
    KEYWORDS.binary_search(&ident).is_ok()
}

fn classify_identifier(ident: &str, next_is_paren: bool) -> TokenRole {
    match ident {
        "if" | "else" | "match" | "return" | "try" => TokenRole::BranchKeyword,
        "for" | "in" | "while" | "loop" | "break" | "continue" => TokenRole::LoopKeyword,
        "true" | "false" | "nil" => TokenRole::Constant,
        other if is_keyword(other) => TokenRole::Keyword,
        _ if next_is_paren => TokenRole::Function,
        _ if ident
            .chars()
            .next()
            .map(|c| c.is_uppercase())
            .unwrap_or(false) =>
        {
            TokenRole::Typename
        }
        _ => TokenRole::Identifier,
    }
}

fn is_space(b: u8) -> bool {
    b == b' ' || b == b'\t' || b == 0x0b || b == 0x0c
}

fn is_newline(b: u8) -> bool {
    b == b'\n' || b == b'\r'
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$' || b >= 0x80
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

fn is_operator_char(b: u8) -> bool {
    matches!(
        b,
        b'!' | b'^' | b'&' | b'*' | b'+' | b'-' | b'|' | b'?' | b':' | b'=' | b'@' | b'>' | b'<'
            | b'.' | b'/' | b'~' | b'%'
    )
}

fn is_hex(b: u8) -> bool {
    b.is_ascii_hexdigit()
}

/// Advance one UTF-8 scalar if `bytes[i]` starts a valid sequence; otherwise
/// one byte. Never splits a valid scalar.
fn bump_char(bytes: &[u8], i: usize) -> usize {
    let Some(&b) = bytes.get(i) else {
        return i;
    };
    let want = if b < 0x80 {
        1
    } else if b & 0xe0 == 0xc0 {
        2
    } else if b & 0xf0 == 0xe0 {
        3
    } else if b & 0xf8 == 0xf0 {
        4
    } else {
        1
    };
    if i + want <= bytes.len() && std::str::from_utf8(&bytes[i..i + want]).is_ok() {
        i + want
    } else {
        i + 1
    }
}

fn push_role(end: usize, role: TokenRole, out: &mut Vec<(usize, TokenRole)>) {
    if end == 0 {
        return;
    }
    if out.last().map(|(_, r)| *r) == Some(role) {
        out.last_mut().unwrap().0 = end;
    } else {
        out.push((end, role));
    }
}

/// Longest valid operator at `i`. Comments (`//` `/*`) are not operators.
fn operator_len(bytes: &[u8], i: usize) -> usize {
    let rest = &bytes[i..];
    if rest.starts_with(b"===")
        || rest.starts_with(b"!==")
        || rest.starts_with(b"<<=")
        || rest.starts_with(b">>=")
        || rest.starts_with(b"...")
    {
        return 3;
    }
    if rest.len() >= 2 {
        match &rest[..2] {
            b"==" | b"!=" | b"<=" | b">=" | b"&&" | b"||" | b"|?" | b"+=" | b"-=" | b"*="
            | b"/=" | b"%=" | b"&=" | b"|=" | b"^=" | b":=" | b"<<" | b">>" | b".." | b"->"
            | b".?" | b">:" | b"<:" | b"^:" | b"+:" | b"?=" | b"++" | b"-:" | b"=>" => {
                return 2;
            }
            b"/*" | b"//" => return 0,
            _ => {}
        }
    }
    if rest.first().copied().map(is_operator_char).unwrap_or(false) {
        1
    } else {
        0
    }
}

fn consume_string_escape(bytes: &[u8], i: &mut usize) {
    if bytes.get(*i) != Some(&b'\\') {
        return;
    }
    *i += 1;
    let Some(&c) = bytes.get(*i) else {
        return;
    };
    if is_newline(c) {
        return;
    }
    match c {
        b'x' => {
            *i += 1;
            let mut n = 0;
            while n < 2 && bytes.get(*i).copied().map(is_hex).unwrap_or(false) {
                *i += 1;
                n += 1;
            }
        }
        b'u' => {
            *i += 1;
            if bytes.get(*i) == Some(&b'{') {
                *i += 1;
                while *i < bytes.len() && bytes[*i] != b'}' && !is_newline(bytes[*i]) {
                    *i += 1;
                }
                if bytes.get(*i) == Some(&b'}') {
                    *i += 1;
                }
            } else {
                let mut n = 0;
                while n < 4 && bytes.get(*i).copied().map(is_hex).unwrap_or(false) {
                    *i += 1;
                    n += 1;
                }
            }
        }
        _ => {
            *i += 1;
        }
    }
}

fn scan_string_body(bytes: &[u8], i: &mut usize, double: bool) -> bool {
    let quote = if double { b'"' } else { b'\'' };
    while *i < bytes.len() {
        let c = bytes[*i];
        if c == b'\\' {
            consume_string_escape(bytes, i);
            continue;
        }
        if c == quote {
            *i += 1;
            return true;
        }
        *i += 1;
    }
    false
}

/// A raw string's body up to and past its close (`"` and `hashes` `#`s);
/// false when the line ends first.
fn scan_raw_string_body(bytes: &[u8], i: &mut usize, hashes: u8) -> bool {
    while *i < bytes.len() {
        if bytes[*i] == b'"' && (1..=hashes as usize).all(|k| bytes.get(*i + k) == Some(&b'#')) {
            *i += 1 + hashes as usize;
            return true;
        }
        *i += 1;
    }
    false
}

fn scan_block_comment(bytes: &[u8], i: &mut usize, state: &mut SplashState) -> bool {
    while *i < bytes.len() {
        if bytes[*i] == b'/' && bytes.get(*i + 1) == Some(&b'*') {
            *i += 2;
            if state.comment_depth < 255 {
                state.comment_depth = state.comment_depth.saturating_add(1);
            }
            continue;
        }
        if bytes[*i] == b'*' && bytes.get(*i + 1) == Some(&b'/') {
            *i += 2;
            state.comment_depth = state.comment_depth.saturating_sub(1);
            if state.comment_depth == 0 {
                state.mode = SplashMode::Normal;
                return true;
            }
            continue;
        }
        *i += 1;
    }
    false
}

/// `#(` ... matching `)`. Balanced parens; strings inside respected; stops at
/// the line terminator. Unclosed runs to line end (newline not consumed).
fn scan_hash_paren(bytes: &[u8], i: &mut usize) {
    let mut depth: u32 = 1;
    let mut in_string = false;
    let mut double = false;
    while *i < bytes.len() {
        let c = bytes[*i];
        if is_newline(c) {
            return;
        }
        if in_string {
            if c == b'\\' {
                consume_string_escape(bytes, i);
                continue;
            }
            let q = if double { b'"' } else { b'\'' };
            if c == q {
                in_string = false;
            }
            *i += 1;
            continue;
        }
        match c {
            b'"' => {
                in_string = true;
                double = true;
                *i += 1;
            }
            b'\'' => {
                in_string = true;
                double = false;
                *i += 1;
            }
            b'(' => {
                depth = depth.saturating_add(1);
                *i += 1;
            }
            b')' => {
                *i += 1;
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return;
                }
            }
            _ => {
                *i += 1;
            }
        }
    }
}

/// Integer type suffixes: all a hex, binary or octal literal takes.
const INT_SUFFIXES: [&[u8]; 10] = [b"u8", b"u16", b"u32", b"u64", b"i8", b"i16", b"i32", b"i64", b"u", b"i"];
/// Every type suffix and the standard units a decimal literal takes.
const DECIMAL_SUFFIXES: [&[u8]; 24] = [
    b"u8", b"u16", b"u32", b"u64", b"i8", b"i16", b"i32", b"i64", b"u", b"i",
    b"f16", b"f32", b"f64", b"f", b"h", b"px", b"deg", "°".as_bytes(), b"rad", b"ms", b"s", b"m", b"cm", b"mm",
];

/// A number as the Splash tokenizer reads one: `0x`/`0b`/`0o` integers,
/// `_` separators, a fraction (not before `.` or a name: `0.abs()`, `1..2`),
/// an exponent, and a type suffix or standard unit as part of the number.
fn scan_number(bytes: &[u8], i: &mut usize) {
    let start = *i;
    let radix = match (bytes.get(start), bytes.get(start + 1)) {
        (Some(b'0'), Some(b'x' | b'X')) => 16,
        (Some(b'0'), Some(b'b' | b'B')) => 2,
        (Some(b'0'), Some(b'o' | b'O')) => 8,
        _ => 10,
    };
    let digits = |i: &mut usize, radix: u32| {
        while *i < bytes.len() && (bytes[*i] == b'_' || (bytes[*i] as char).is_digit(radix)) {
            *i += 1;
        }
    };
    let suffix = |i: &mut usize, list: &[&[u8]], is_float: bool| {
        // The whole name run must be the suffix (`1ms`, not `1m` and `s`).
        let run = bytes[*i..].iter().take_while(|&&c| is_ident_continue(c)).count();
        let had_sep = *i > start && bytes[*i - 1] == b'_';
        if let Some(s) = list.iter().find(|s| s.len() == run && bytes[*i..].starts_with(s)) {
            *i += s.len();
        } else if radix == 10
            && !had_sep
            && !bytes.get(*i + 1).is_some_and(u8::is_ascii_digit)
            && match bytes.get(*i) {
                Some(b'f' | b'h') => true,
                Some(b'u' | b'i') => !is_float,
                _ => false,
            }
        {
            // `1ux`: the type letter belongs to the number, the rest is a name
            // (as the tokenizer reads it; `4.7uF`, `1_ux`, `1u128` and
            // `0x10ux` keep the whole run a name).
            *i += 1;
        }
    };
    if radix != 10 {
        // Hex letters are digits; only an integer type can follow, and a
        // radix integer has no fraction (`0x10.to_f32()`, `0x0..0x10`).
        *i += 2;
        digits(i, radix);
        suffix(i, &INT_SUFFIXES, false);
        return;
    }
    let mut is_float = false;
    if bytes.get(*i) == Some(&b'.') {
        is_float = true;
        *i += 1;
    }
    digits(i, 10);
    if !is_float && bytes.get(*i) == Some(&b'.') && bytes.get(*i + 1).is_none_or(|&c| c != b'.' && !is_ident_start(c)) {
        is_float = true;
        *i += 1;
        digits(i, 10);
    }
    if matches!(bytes.get(*i), Some(b'e' | b'E')) {
        // An exponent needs a digit (`1e-5`); `1em` is a unit.
        let mut j = *i + 1;
        if matches!(bytes.get(j), Some(b'+' | b'-')) {
            j += 1;
        }
        while bytes.get(j) == Some(&b'_') {
            j += 1;
        }
        if bytes.get(j).is_some_and(u8::is_ascii_digit) {
            is_float = true;
            *i = j;
            digits(i, 10);
        }
    }
    suffix(i, &DECIMAL_SUFFIXES, is_float);
}

fn consume_ident(bytes: &[u8], i: &mut usize) {
    *i = bump_char(bytes, *i);
    while *i < bytes.len() && is_ident_continue(bytes[*i]) {
        *i = bump_char(bytes, *i);
    }
}

fn next_is_paren(bytes: &[u8], mut i: usize) -> bool {
    while i < bytes.len() && is_space(bytes[i]) {
        i += 1;
    }
    bytes.get(i) == Some(&b'(')
}

fn ident_kind(bytes: &[u8], start: usize, end: usize) -> SplashKind {
    let ident = std::str::from_utf8(&bytes[start..end]).unwrap_or("");
    if is_keyword(ident) {
        SplashKind::Keyword
    } else {
        SplashKind::Identifier
    }
}

fn lex_one(
    bytes: &[u8],
    i: &mut usize,
    state: &mut SplashState,
) -> Result<SplashToken, LexError> {
    let start = *i as u32;
    if *i >= bytes.len() {
        return Err(LexError::Nonprogress { at: start });
    }

    match state.mode {
        SplashMode::BlockComment => {
            let _ = scan_block_comment(bytes, i, state);
            if (*i as u32) <= start {
                return Err(LexError::Nonprogress { at: start });
            }
            return Ok(SplashToken {
                start,
                end: *i as u32,
                kind: SplashKind::Comment,
            });
        }
        SplashMode::String => {
            let closed = scan_string_body(bytes, i, state.string_double);
            if closed {
                state.mode = SplashMode::Normal;
            }
            if (*i as u32) <= start {
                return Err(LexError::Nonprogress { at: start });
            }
            return Ok(SplashToken {
                start,
                end: *i as u32,
                kind: SplashKind::String,
            });
        }
        SplashMode::RawString => {
            if scan_raw_string_body(bytes, i, state.raw_hashes) {
                state.mode = SplashMode::Normal;
            }
            if (*i as u32) <= start {
                return Err(LexError::Nonprogress { at: start });
            }
            return Ok(SplashToken {
                start,
                end: *i as u32,
                kind: SplashKind::String,
            });
        }
        SplashMode::Normal => {}
    }

    let b = bytes[*i];
    if b == b'\r' {
        *i += 1;
        if bytes.get(*i) == Some(&b'\n') {
            *i += 1;
        }
        return Ok(SplashToken {
            start,
            end: *i as u32,
            kind: SplashKind::Whitespace,
        });
    }
    if b == b'\n' {
        *i += 1;
        return Ok(SplashToken {
            start,
            end: *i as u32,
            kind: SplashKind::Whitespace,
        });
    }
    if is_space(b) {
        *i += 1;
        while *i < bytes.len() && is_space(bytes[*i]) {
            *i += 1;
        }
        return Ok(SplashToken {
            start,
            end: *i as u32,
            kind: SplashKind::Whitespace,
        });
    }

    if b == b'/' && bytes.get(*i + 1) == Some(&b'/') {
        *i += 2;
        while *i < bytes.len() && !is_newline(bytes[*i]) {
            *i += 1;
        }
        return Ok(SplashToken {
            start,
            end: *i as u32,
            kind: SplashKind::Comment,
        });
    }
    if b == b'/' && bytes.get(*i + 1) == Some(&b'*') {
        *i += 2;
        state.mode = SplashMode::BlockComment;
        state.comment_depth = 1;
        let _ = scan_block_comment(bytes, i, state);
        if (*i as u32) <= start {
            return Err(LexError::Nonprogress { at: start });
        }
        return Ok(SplashToken {
            start,
            end: *i as u32,
            kind: SplashKind::Comment,
        });
    }

    if b == b'#' && bytes.get(*i + 1) == Some(&b'(') {
        *i += 2;
        scan_hash_paren(bytes, i);
        return Ok(SplashToken {
            start,
            end: *i as u32,
            kind: SplashKind::RustValue,
        });
    }
    if b == b'#' {
        *i += 1;
        if bytes.get(*i) == Some(&b'x') || bytes.get(*i) == Some(&b'X') {
            *i += 1;
        }
        let mut n = 0u8;
        while n < 8 && bytes.get(*i).copied().map(is_hex).unwrap_or(false) {
            *i += 1;
            n += 1;
        }
        if (*i as u32) <= start {
            return Err(LexError::Nonprogress { at: start });
        }
        return Ok(SplashToken {
            start,
            end: *i as u32,
            kind: SplashKind::Color,
        });
    }

    if b == b'@' && bytes.get(*i + 1) == Some(&b'(') {
        *i += 2;
        while *i < bytes.len() && bytes[*i].is_ascii_digit() {
            *i += 1;
        }
        if bytes.get(*i) == Some(&b')') {
            *i += 1;
        }
        return Ok(SplashToken {
            start,
            end: *i as u32,
            kind: SplashKind::RustValue,
        });
    }

    // `r"…"`, `r#"…"#`: a raw string (an `r` not inside a name).
    if b == b'r' && (*i == 0 || !(bytes[*i - 1].is_ascii_alphanumeric() || bytes[*i - 1] == b'_')) {
        let mut k = *i + 1;
        while bytes.get(k) == Some(&b'#') {
            k += 1;
        }
        if bytes.get(k) == Some(&b'"') {
            let hashes = (k - *i - 1).min(255) as u8;
            *i = k + 1;
            if scan_raw_string_body(bytes, i, hashes) {
                state.mode = SplashMode::Normal;
            } else {
                state.mode = SplashMode::RawString;
                state.raw_hashes = hashes;
            }
            return Ok(SplashToken {
                start,
                end: *i as u32,
                kind: SplashKind::String,
            });
        }
    }

    if b == b'"' || b == b'\'' {
        state.string_double = b == b'"';
        *i += 1;
        let closed = scan_string_body(bytes, i, state.string_double);
        if closed {
            state.mode = SplashMode::Normal;
        } else {
            state.mode = SplashMode::String;
        }
        return Ok(SplashToken {
            start,
            end: *i as u32,
            kind: SplashKind::String,
        });
    }

    if b.is_ascii_digit() || (b == b'.' && bytes.get(*i + 1).map(|c| c.is_ascii_digit()).unwrap_or(false))
    {
        scan_number(bytes, i);
        return Ok(SplashToken {
            start,
            end: *i as u32,
            kind: SplashKind::Number,
        });
    }

    if is_ident_start(b) {
        consume_ident(bytes, i);
        let kind = ident_kind(bytes, start as usize, *i);
        return Ok(SplashToken {
            start,
            end: *i as u32,
            kind,
        });
    }

    match b {
        b'(' | b')' | b'{' | b'}' | b'[' | b']' => {
            *i += 1;
            return Ok(SplashToken {
                start,
                end: *i as u32,
                kind: SplashKind::Delimiter,
            });
        }
        b',' | b';' => {
            *i += 1;
            return Ok(SplashToken {
                start,
                end: *i as u32,
                kind: SplashKind::Punctuator,
            });
        }
        _ => {}
    }

    let n = operator_len(bytes, *i);
    if n > 0 {
        *i += n;
        return Ok(SplashToken {
            start,
            end: *i as u32,
            kind: SplashKind::Punctuator,
        });
    }

    *i = bump_char(bytes, *i);
    if (*i as u32) <= start {
        *i = start as usize + 1;
    }
    Ok(SplashToken {
        start,
        end: *i as u32,
        kind: SplashKind::Unknown,
    })
}

fn token_role(bytes: &[u8], t: SplashToken, next_paren: bool) -> TokenRole {
    if t.kind == SplashKind::Keyword || t.kind == SplashKind::Identifier {
        let ident = std::str::from_utf8(&bytes[t.start as usize..t.end as usize]).unwrap_or("");
        classify_identifier(ident, next_paren)
    } else {
        t.kind.role()
    }
}

/// Tokenize an entire document. Spans are byte offsets into `bytes`.
pub fn lex_document_cancellable(
    bytes: &[u8],
    cancel: &dyn Fn() -> bool,
) -> Result<Vec<SplashToken>, LexError> {
    let mut tokens = Vec::new();
    let mut state = SplashState::default();
    let mut i = 0usize;
    let token_cap = bytes.len().saturating_add(8);
    while i < bytes.len() {
        if tokens.len() & 255 == 0 && cancel() {
            return Err(LexError::Cancelled);
        }
        if tokens.len() > token_cap {
            return Err(LexError::Nonprogress { at: i as u32 });
        }
        let start_i = i;
        match lex_one(bytes, &mut i, &mut state) {
            Ok(t) => {
                if t.end <= t.start {
                    return Err(LexError::Nonprogress { at: t.start });
                }
                tokens.push(t);
            }
            Err(e) => return Err(e),
        }
        if i == start_i {
            return Err(LexError::Nonprogress { at: i as u32 });
        }
    }
    Ok(tokens)
}

/// Tokenize one display line (without the newline) given incoming continuation.
/// Each pair is `(end_index, role)` covering `[prev_end, end)` of `line`.
pub fn lex_line(line: &str, incoming: SplashState) -> (SplashState, Vec<(usize, TokenRole)>) {
    let bytes = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut state = incoming;
    while i < bytes.len() {
        let start = i;
        match lex_one(bytes, &mut i, &mut state) {
            Ok(t) => {
                let end = (t.end as usize).min(bytes.len()).max(start);
                if end > start {
                    let next_paren = next_is_paren(bytes, end);
                    let role = token_role(bytes, t, next_paren);
                    push_role(end, role, &mut out);
                }
                i = end.max(i);
            }
            Err(LexError::Nonprogress { .. }) => {
                if i == start && i < bytes.len() {
                    i += 1;
                    push_role(i, TokenRole::Unknown, &mut out);
                } else {
                    break;
                }
            }
            Err(_) => break,
        }
        if i == start {
            if i < bytes.len() {
                i += 1;
                push_role(i, TokenRole::Unknown, &mut out);
            } else {
                break;
            }
        }
    }
    if i < bytes.len() {
        let role = match state.mode {
            SplashMode::BlockComment => TokenRole::Comment,
            SplashMode::String | SplashMode::RawString => TokenRole::String,
            SplashMode::Normal => TokenRole::Unknown,
        };
        push_role(bytes.len(), role, &mut out);
    }
    (state, out)
}

/// Convert document tokens into public spans, classifying keywords and
/// function names with one-token lookahead.
pub fn document_spans(bytes: &[u8], tokens: &[SplashToken]) -> Vec<TokenSpan> {
    let mut out = Vec::with_capacity(tokens.len());
    for (i, t) in tokens.iter().enumerate() {
        let next_paren = if t.kind == SplashKind::Keyword || t.kind == SplashKind::Identifier {
            let mut j = i + 1;
            while j < tokens.len() && tokens[j].kind.role().is_trivia() {
                j += 1;
            }
            j < tokens.len()
                && tokens[j].kind == SplashKind::Delimiter
                && bytes.get(tokens[j].start as usize) == Some(&b'(')
        } else {
            false
        };
        out.push(TokenSpan::new(t.start, t.end, token_role(bytes, *t, next_paren)));
    }
    out
}

#[cfg(test)]
mod raw_string_tests {
    use super::*;

    /// The texts the Splash highlighter colours as numbers.
    fn numbers(line: &str) -> Vec<&str> {
        let (bytes, mut i, mut state) = (line.as_bytes(), 0, SplashState::default());
        let mut out = Vec::new();
        while i < bytes.len() {
            let start = i;
            match lex_one(bytes, &mut i, &mut state) {
                Ok(t) => {
                    if t.kind == SplashKind::Number {
                        out.push(&line[t.start as usize..t.end as usize]);
                    }
                    i = (t.end as usize).max(start + 1);
                }
                Err(_) => i = start + 1,
            }
        }
        out
    }

    #[test]
    fn editor_highlight_radix_and_suffixes() {
        for whole in ["0x0f0f_0f0fu32", "0b1010u8", "0o755i16", "1_000.5_f32", "0xffff_ffff_ffff_ffffu64", "1e-5", "90°", "10px", "2.5f64", "6."] {
            assert_eq!(numbers(whole), [whole], "{whole} is one number");
        }
        assert_eq!(numbers("0.abs()"), ["0"], "0.abs(): the dot is a method call");
        assert_eq!(numbers("0x10.to_f32()"), ["0x10"], "0x10.to_f32(): a radix integer has no fraction");
        assert_eq!(numbers("0x0..0x10"), ["0x0", "0x10"], "a radix range");
        assert_eq!(numbers("1..2"), ["1", "2"], "a range");
        assert_eq!(numbers("1em 1ux"), ["1", "1u"], "unknown suffixes stay names");
        // Where the tokenizer keeps no type letter, neither does the highlighter.
        assert_eq!(numbers("4.7uF"), ["4.7"], "4.7uF: a fraction takes no integer type letter");
        assert_eq!(numbers("1e3ux"), ["1e3"], "1e3ux: an exponent takes no integer type letter");
        assert_eq!(numbers("1u128"), ["1"], "1u128: a type letter run into digits is no type");
        assert_eq!(numbers("1.5f128"), ["1.5"], "1.5f128: a type letter run into digits is no type");
        assert_eq!(numbers("0x10ux"), ["0x10"], "0x10ux: a radix integer takes only a whole integer type");
        assert_eq!(numbers("1_ux"), ["1_"], "1_ux: no type letter after a separator");
        assert_eq!(numbers("2.5fx"), ["2.5f"], "2.5fx: a float letter keeps its fraction");
    }

    fn roles(line: &str, state: SplashState) -> (SplashState, Vec<(usize, TokenRole)>) {
        lex_line(line, state)
    }

    #[test]
    fn raw_strings_are_strings_across_lines() {
        // On one line, with a quote and backslashes inside.
        let (state, out) = roles(r##"let a = r#"\draw "q" \x"# b"##, SplashState::default());
        assert_eq!(state, SplashState::default());
        let string_end = r##"let a = r#"\draw "q" \x"#"##.len();
        assert!(out.iter().any(|(end, role)| *end == string_end && *role == TokenRole::String), "{out:?}");
        // Opened on one line, closed on the next.
        let (state, _) = roles(r#"let b = r"first"#, SplashState::default());
        assert_eq!(state.mode, SplashMode::RawString);
        let (state, out) = roles(r#"second" c"#, state);
        assert_eq!(state.mode, SplashMode::Normal);
        assert_eq!(out.first(), Some(&(7, TokenRole::String)), "{out:?}");
        // An `r` ending a name is not a raw string.
        let (state, _) = roles(r#"let var = "x""#, SplashState::default());
        assert_eq!(state.mode, SplashMode::Normal);
    }
}
