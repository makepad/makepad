#![forbid(unsafe_code)]
//! CSS Syntax Level 3 tokenizer.
//!
//! [`tokenize`] turns a style sheet (or a declaration list, selector or value)
//! into a flat token stream. Blocks and functions are not nested here: the
//! parser matches their brackets itself.

use makepad_compact_str::CompactStr;
use std::fmt::Write;

#[derive(Clone, Debug, PartialEq)]
pub enum Token {
    Ident(CompactStr),
    /// A name directly followed by `(`. The matching [`Token::RightParen`] closes it.
    Function(CompactStr),
    AtKeyword(CompactStr),
    Hash {
        value: CompactStr,
        /// True when the value is a valid identifier (an ID selector).
        is_id: bool,
    },
    String(CompactStr),
    BadString,
    Url(CompactStr),
    BadUrl,
    Delim(char),
    Number {
        value: f32,
        is_integer: bool,
        /// True when the source carried an explicit `+` or `-`.
        has_sign: bool,
    },
    /// An integer literal whose significant digits would be lost in a float.
    Integer {
        value: i32,
        has_sign: bool,
        /// Significant digits beyond the range of 32-bit properties.
        overflow: Option<std::sync::Arc<str>>,
    },
    UnicodeRange(u32, u32),
    Percentage(f32),
    Dimension {
        value: f32,
        unit: CompactStr,
        is_integer: bool,
        has_sign: bool,
    },
    Whitespace,
    Cdo,
    Cdc,
    Colon,
    Semicolon,
    Comma,
    LeftBracket,
    RightBracket,
    LeftParen,
    RightParen,
    LeftBrace,
    RightBrace,
}

const _: () = assert!(std::mem::size_of::<Token>() <= 32);

impl Token {
    /// Only a consuming integer property clamps an integer token to i32.
    pub(crate) fn number(&self) -> Option<f32> {
        match self {
            Token::Number { value, .. } => Some(*value),
            Token::Integer { value, overflow, .. } => Some(Self::integer_number(*value, overflow.as_deref()) as f32),
            _ => None,
        }
    }

    pub(crate) fn integer_number(value: i32, overflow: Option<&str>) -> f64 {
        overflow.and_then(|s| s.parse().ok()).unwrap_or(f64::from(value))
    }

    /// True for a token that opens a block or function.
    pub fn is_open(&self) -> bool {
        matches!(
            self,
            Token::Function(_) | Token::LeftParen | Token::LeftBracket | Token::LeftBrace
        )
    }

    /// True for a token that closes a block or function.
    pub fn is_close(&self) -> bool {
        matches!(self, Token::RightParen | Token::RightBracket | Token::RightBrace)
    }
}

/// Tokenizes `input`. Never fails: malformed input yields `BadString`,
/// `BadUrl` and `Delim` tokens, as the specification asks.
pub fn tokenize(input: &str) -> Vec<Token> {
    tokenize_impl::<false, false>(input, None).0
}

/// Token starts in the original UTF-8 input, followed by its byte length.
pub fn tokenize_with_offsets(input: &str) -> (Vec<Token>, Vec<u32>) {
    tokenize_impl::<true, false>(input, None)
}

pub(crate) fn tokenize_custom_value(input: &str) -> Vec<Token> {
    tokenize_impl::<false, true>(input, None).0
}

/// The optional end positions exclude comments skipped between adjacent tokens.
pub(crate) fn tokenize_spans(input: &str, ends: &mut Vec<u32>) -> (Vec<Token>, Vec<u32>) {
    tokenize_impl::<true, false>(input, Some(ends))
}

fn tokenize_impl<const OFFSETS: bool, const EACH_SPACE: bool>(input: &str, mut ends: Option<&mut Vec<u32>>) -> (Vec<Token>, Vec<u32>) {
    let mut t = Tokenizer { input, pos: 0, numeric: if EACH_SPACE { NumericSyntax::Exact } else { NumericSyntax::Default } };
    // CSS runs at about four bytes a token; the bound is for the odd sheet that is one data URL.
    let mut out = Vec::with_capacity((input.len() / 4).min(1024) + 1);
    let mut property = None;
    let mut offsets = Vec::new();
    loop {
        t.skip_comments();
        let start = t.pos;
        let Some(tok) = t.next_token(EACH_SPACE) else { break };
        if OFFSETS {
            offsets.push(start as u32);
            if let Some(ends) = ends.as_mut() {
                ends.push(t.pos as u32);
            }
        }
        match &tok {
            Token::Whitespace => {}
            Token::Colon => {
                let name: &str = property.take().and_then(|i: usize| match &out[i] {
                    Token::Ident(s) => Some(s.as_str()),
                    _ => None,
                }).unwrap_or_default();
                t.numeric = if name.starts_with("--") || ["counter-reset", "counter-increment", "counter-set"]
                    .iter().any(|n| name.eq_ignore_ascii_case(n)) {
                    NumericSyntax::Exact
                } else if name.eq_ignore_ascii_case("unicode-range") {
                    NumericSyntax::UnicodeRange
                } else if name.eq_ignore_ascii_case("order") || name.eq_ignore_ascii_case("z-index") {
                    NumericSyntax::Integer
                } else {
                    NumericSyntax::Default
                };
            }
            Token::Ident(_) => property = Some(out.len()),
            Token::Semicolon | Token::LeftBrace | Token::RightBrace => {
                property = None;
                t.numeric = NumericSyntax::Default;
            }
            _ => property = None,
        }
        out.push(tok);
    }
    if OFFSETS { offsets.push(input.len() as u32); }
    (out, offsets)
}

pub(crate) fn matching_close(t: &Token) -> Option<Token> {
    match t {
        Token::Function(_) | Token::LeftParen => Some(Token::RightParen),
        Token::LeftBracket => Some(Token::RightBracket),
        Token::LeftBrace => Some(Token::RightBrace),
        _ => None,
    }
}

/// Index of the token that closes the block or function opened at `open`,
/// or `tokens.len()` when it is never closed.
pub fn block_end(tokens: &[Token], open: usize) -> usize {
    block_end_by(tokens, open, |t| t)
}

/// Match blocks in plain tokens or tokens carrying substitution metadata.
pub(crate) fn block_end_by<T>(tokens: &[T], open: usize, token: impl Fn(&T) -> &Token) -> usize {
    let Some(want) = tokens.get(open).map(&token).and_then(matching_close) else {
        return open;
    };
    // A flat block only needs the outer delimiter.
    let mut stack = Vec::new();
    let mut i = open + 1;
    while i < tokens.len() {
        let current = token(&tokens[i]);
        if let Some(close) = matching_close(current) {
            stack.push(close);
        } else if stack.last().unwrap_or(&want) == current {
            if stack.pop().is_none() {
                return i;
            }
        }
        i += 1;
    }
    tokens.len()
}

/// The index after one component value. An unclosed block consumes the rest of the input.
pub(crate) fn component_end(tokens: &[Token], i: usize) -> usize {
    if tokens[i].is_open() { (block_end(tokens, i) + 1).min(tokens.len()) } else { i + 1 }
}

/// The first top-level token at or after `i` matching `stop`, or the end of the input.
pub(crate) fn find_top_level(tokens: &[Token], mut i: usize, stop: impl Fn(&Token) -> bool) -> usize {
    while i < tokens.len() && !stop(&tokens[i]) {
        i = component_end(tokens, i);
    }
    i
}

/// Split at top-level separators, preserving empty items, including after a trailing separator.
pub(crate) fn split_top_level(tokens: &[Token], separator: Token) -> impl Iterator<Item = &[Token]> {
    let mut start = 0;
    std::iter::from_fn(move || {
        if start > tokens.len() { return None; }
        let end = find_top_level(tokens, start, |t| *t == separator);
        let part = &tokens[start..end];
        start = end + 1;
        Some(part)
    })
}

/// Check before entering a recursive grammar. A stray closing token must
/// not hide a still-open function from the nesting guard.
pub(crate) fn within_nesting_limit(tokens: &[Token]) -> bool {
    const LIMIT: usize = crate::nesting::MAX_NEST_DEPTH;
    if tokens.len() <= LIMIT { return true; }
    let mut stack = Vec::new();
    for token in tokens {
        if let Some(close) = matching_close(token) {
            if stack.len() == LIMIT { return false; }
            stack.push(close);
        } else if stack.last() == Some(token) {
            stack.pop();
        }
    }
    true
}

fn needs_comment_sep(prev: &Token, next: &Token) -> bool {
    let starts_plus = matches!(
        next,
        Token::Number { has_sign: true, value, .. } | Token::Dimension { has_sign: true, value, .. } if value.is_sign_positive()
    ) || matches!(next, Token::Integer { value: 0.., has_sign: true, .. });
    let starts_minus = matches!(
        next,
        Token::Number { value, .. } | Token::Dimension { value, .. } if *value < 0.0
    ) || matches!(next, Token::Integer { value: ..0, .. });
    match prev {
        Token::Ident(_) => match next {
            Token::Ident(_) | Token::Function(_) | Token::Url(_) | Token::BadUrl
            | Token::Delim('-') | Token::Percentage(_) | Token::Cdc | Token::LeftParen => true,
            Token::Number { .. } | Token::Integer { .. } | Token::Dimension { .. } => !starts_plus,
            _ => false,
        },
        Token::AtKeyword(_) | Token::Hash { .. } | Token::Dimension { .. } => match next {
            Token::Ident(_) | Token::Function(_) | Token::Url(_) | Token::BadUrl
            | Token::Delim('-') | Token::Percentage(_) | Token::Cdc => true,
            Token::Number { .. } | Token::Integer { .. } | Token::Dimension { .. } => !starts_plus && !starts_minus,
            _ => false,
        },
        Token::Number { .. } | Token::Integer { .. } => match next {
            Token::Ident(_) | Token::Function(_) | Token::Url(_) | Token::BadUrl
            | Token::Percentage(_) | Token::Delim('%') => true,
            Token::Number { .. } | Token::Integer { .. } | Token::Dimension { .. } => !starts_plus && !starts_minus,
            _ => false,
        },
        Token::Delim('#') | Token::Delim('-') => matches!(
            next,
            Token::Ident(_) | Token::Function(_) | Token::Url(_) | Token::BadUrl
                | Token::Delim('-') | Token::Number { .. } | Token::Integer { .. } | Token::Percentage(_) | Token::Dimension { .. }
        ) && !starts_plus,
        Token::Delim('@') => matches!(
            next,
            Token::Ident(_) | Token::Function(_) | Token::Url(_) | Token::BadUrl | Token::Delim('-')
        ),
        Token::Delim('.') | Token::Delim('+') => {
            matches!(next, Token::Number { .. } | Token::Integer { .. } | Token::Percentage(_) | Token::Dimension { .. })
                && !starts_plus && !starts_minus
        }
        Token::Delim('/') => matches!(next, Token::Delim('*')),
        _ => false,
    }
}

/// CSSOM §2.1. Escape controls so the string can be parsed again, including
/// a newline that would otherwise end the token.
pub(crate) fn push_string(css: &mut String, text: &str) {
    css.push('"');
    for c in text.chars() {
        match c {
            '\x01'..='\x1f' | '\x7f' => { let _ = write!(css, "\\{:x} ", c as u32); }
            '"' | '\\' => { css.push('\\'); css.push(c); }
            '\0' => css.push('�'),
            _ => css.push(c),
        }
    }
    css.push('"');
}

pub(crate) fn quoted_string(text: &str) -> String {
    let mut css = String::with_capacity(text.len() + 2);
    push_string(&mut css, text);
    css
}

/// The string argument stays quoted, even for an unquoted source URL.
pub(crate) fn quoted_function(name: &str, text: &str) -> String {
    let mut css = String::with_capacity(name.len() + text.len() + 4);
    css.push_str(name);
    css.push('(');
    push_string(&mut css, text);
    css.push(')');
    css
}

/// Writes tokens back as CSS text.
pub fn serialize(tokens: &[Token]) -> String {
    serialize_spelled(tokens, std::iter::empty())
}

/// [`serialize`], appended to `out`.
pub fn serialize_into(out: &mut String, tokens: &[Token]) {
    spell_into(out, tokens, std::iter::empty());
}

/// Keep the spelling inside a substituted variable. Its boundary tokens
/// still decide whether the adjacent values need a separating comment.
pub(crate) fn serialize_spelled<'a>(tokens: &[Token], spans: impl Iterator<Item = (std::ops::Range<usize>, &'a str)>) -> String {
    let mut out = String::new();
    spell_into(&mut out, tokens, spans);
    out
}

fn spell_into<'a>(s: &mut String, tokens: &[Token], mut spans: impl Iterator<Item = (std::ops::Range<usize>, &'a str)>) {
    let mut prev: Option<&Token> = None;
    let mut next = spans.next();
    let mut i = 0;
    while i < tokens.len() {
        let t = &tokens[i];
        if let Some(p) = prev {
            if needs_comment_sep(p, t) {
                s.push_str("/**/");
            }
        }
        if let Some((range, text)) = &next {
            if range.start == i {
                s.push_str(text);
                i = range.end;
                prev = Some(&tokens[i - 1]);
                next = spans.next();
                continue;
            }
        }
        i += 1;
        prev = Some(t);
        match t {
            Token::Ident(v) => s.push_str(v),
            Token::Function(v) => {
                s.push_str(v);
                s.push('(');
            }
            Token::AtKeyword(v) => {
                s.push('@');
                s.push_str(v);
            }
            Token::Hash { value, .. } => {
                s.push('#');
                s.push_str(value);
            }
            Token::String(v) => push_string(s, v),
            Token::BadString => s.push_str("\"\""),
            Token::Url(v) => {
                s.push_str("url(");
                for c in v.chars() {
                    let code = c as u32;
                    if matches!(c, ' ' | '\t' | '\n' | '"' | '\'' | '(' | ')' | '\\') {
                        s.push('\\');
                        s.push(c);
                    } else if code <= 0x1F || code == 0x7F {
                        let _ = write!(s, "\\{code:x} ");
                    } else {
                        s.push(c);
                    }
                }
                s.push(')');
            }
            Token::BadUrl => s.push_str("url(()"),
            Token::Delim(c) => s.push(*c),
            Token::Integer { value, has_sign, overflow } => {
                if *has_sign && *value >= 0 { s.push('+'); }
                if let Some(text) = overflow { s.push_str(text); }
                else { let _ = write!(s, "{value}"); }
            }
            Token::Number { value, has_sign, is_integer } => push_number(s, *value, *has_sign, *is_integer),
            Token::UnicodeRange(start, end) => {
                let _ = write!(s, "U+{start:X}");
                if end != start { let _ = write!(s, "-{end:X}"); }
            }
            Token::Percentage(v) => {
                push_number(s, *v, false, false);
                s.push('%');
            }
            Token::Dimension { value, unit, has_sign, is_integer } => {
                push_number(s, *value, *has_sign, *is_integer);
                s.push_str(unit);
            }
            Token::Whitespace => s.push(' '),
            Token::Cdo => s.push_str("<!--"),
            Token::Cdc => s.push_str("-->"),
            Token::Colon => s.push(':'),
            Token::Semicolon => s.push(';'),
            Token::Comma => s.push(','),
            Token::LeftBracket => s.push('['),
            Token::RightBracket => s.push(']'),
            Token::LeftParen => s.push('('),
            Token::RightParen => s.push(')'),
            Token::LeftBrace => s.push('{'),
            Token::RightBrace => s.push('}'),
        }
    }
}

fn push_number(s: &mut String, value: f32, has_sign: bool, is_integer: bool) {
    if value == 0.0 && value.is_sign_negative() { s.push('0'); return; }
    if has_sign && value >= 0.0 {
        s.push('+');
    }
    // Integers clamp to the `i32` range, whose top `f32` rounds up to 2147483648.
    if is_integer && value.abs() >= i32::MAX as f32 {
        let _ = write!(s, "{}", value as i32);
    } else {
        let _ = write!(s, "{value}");
    }
}

fn is_whitespace(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n')
}

fn is_name_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_' || c >= '\u{80}'
}

fn is_name(c: char) -> bool {
    is_name_start(c) || c.is_ascii_digit() || c == '-'
}

fn valid_escape(c1: char, c2: char) -> bool {
    c1 == '\\' && c2 != '\n'
}

fn would_start_ident(c1: char, c2: char, c3: char) -> bool {
    if c1 == '-' {
        is_name_start(c2) || c2 == '-' || valid_escape(c2, c3)
    } else if is_name_start(c1) {
        true
    } else {
        valid_escape(c1, c2)
    }
}

fn starts_number(c1: char, c2: char, c3: char) -> bool {
    if c1 == '+' || c1 == '-' {
        c2.is_ascii_digit() || (c2 == '.' && c3.is_ascii_digit())
    } else if c1 == '.' {
        c2.is_ascii_digit()
    } else {
        c1.is_ascii_digit()
    }
}

#[derive(Clone, Copy, PartialEq)]
enum NumericSyntax {
    Default,
    UnicodeRange,
    Integer,
    Exact,
}

/// Scans the source in place. Its preprocessing (CSS Syntax 3 §3.3: CRLF, CR and FF are one
/// newline, NUL is U+FFFD) happens as each code point is read, so positions stay source bytes.
struct Tokenizer<'a> {
    input: &'a str,
    numeric: NumericSyntax,
    /// Byte position, always at a code point.
    pos: usize,
}

/// A byte that is all of a name's code point, or part of a longer one: every code point
/// from U+0080 up is a name's.
fn is_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | 0x80..)
}

impl<'a> Tokenizer<'a> {
    /// The preprocessed code point at byte `pos` and its source length, or `('\0', 0)` at the
    /// end of input.
    #[inline]
    fn decode(&self, pos: usize) -> (char, usize) {
        let bytes = self.input.as_bytes();
        match bytes.get(pos) {
            None => ('\0', 0),
            Some(b'\0') => ('\u{FFFD}', 1),
            Some(b'\r') => ('\n', if bytes.get(pos + 1) == Some(&b'\n') { 2 } else { 1 }),
            Some(b'\x0C') => ('\n', 1),
            Some(&b) if b.is_ascii() => (b as char, 1),
            Some(_) => self.input[pos..].chars().next().map_or(('\0', 0), |c| (c, c.len_utf8())),
        }
    }

    /// The code point `offset` places ahead, or NUL at the end of input
    /// (a NUL in the source reads as U+FFFD).
    #[inline]
    fn at(&self, offset: usize) -> char {
        let mut pos = self.pos;
        for _ in 0..offset {
            pos += self.decode(pos).1;
        }
        self.decode(pos).0
    }

    /// Consumes one code point.
    #[inline]
    fn bump(&mut self) -> char {
        let (c, len) = self.decode(self.pos);
        self.pos += len;
        c
    }

    fn eof(&self) -> bool {
        self.pos >= self.input.len()
    }

    /// Consumes bytes while `keep` holds. It must take every byte from 0x80 up or none, so that
    /// the run ends at a code point.
    fn run(&mut self, keep: impl Fn(u8) -> bool) -> &'a str {
        let input = self.input;
        let start = self.pos;
        let rest = &input.as_bytes()[start..];
        self.pos += rest.iter().position(|&b| !keep(b)).unwrap_or(rest.len());
        &input[start..self.pos]
    }

    fn skip_whitespace(&mut self) {
        self.run(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b'\x0C'));
    }

    fn skip_digits(&mut self) {
        self.run(|b| b.is_ascii_digit());
    }

    fn skip_comments(&mut self) {
        while let Some(comment) = self.input.as_bytes()[self.pos..].strip_prefix(b"/*") {
            let end = comment.windows(2).position(|w| w == b"*/");
            self.pos = end.map_or(self.input.len(), |end| self.pos + end + 4);
        }
    }

    fn next_token(&mut self, each_space: bool) -> Option<Token> {
        if self.eof() {
            return None;
        }
        let c = self.at(0);
        let tok = match c {
            c if is_whitespace(c) => {
                self.bump();
                if !each_space {
                    self.skip_whitespace();
                }
                Token::Whitespace
            }
            '"' | '\'' => {
                self.pos += 1;
                self.consume_string(c)
            }
            '#' => {
                self.pos += 1;
                let (c1, c2) = (self.at(0), self.at(1));
                if is_name(c1) || valid_escape(c1, c2) {
                    let is_id = would_start_ident(c1, c2, self.at(2));
                    Token::Hash { value: self.consume_name(), is_id }
                } else {
                    Token::Delim('#')
                }
            }
            '(' => self.single(Token::LeftParen),
            ')' => self.single(Token::RightParen),
            '[' => self.single(Token::LeftBracket),
            ']' => self.single(Token::RightBracket),
            '{' => self.single(Token::LeftBrace),
            '}' => self.single(Token::RightBrace),
            ',' => self.single(Token::Comma),
            ':' => self.single(Token::Colon),
            ';' => self.single(Token::Semicolon),
            '+' | '.' => {
                if starts_number(c, self.at(1), self.at(2)) {
                    self.consume_numeric()
                } else {
                    self.single(Token::Delim(c))
                }
            }
            '-' => {
                let (c1, c2) = (self.at(1), self.at(2));
                if starts_number(c, c1, c2) {
                    self.consume_numeric()
                } else if c1 == '-' && c2 == '>' {
                    self.pos += 3;
                    Token::Cdc
                } else if would_start_ident(c, c1, c2) {
                    self.consume_ident_like()
                } else {
                    self.single(Token::Delim('-'))
                }
            }
            '<' => {
                if self.input.as_bytes()[self.pos..].starts_with(b"<!--") {
                    self.pos += 4;
                    Token::Cdo
                } else {
                    self.single(Token::Delim('<'))
                }
            }
            '@' => {
                self.pos += 1;
                if would_start_ident(self.at(0), self.at(1), self.at(2)) {
                    Token::AtKeyword(self.consume_name())
                } else {
                    Token::Delim('@')
                }
            }
            '\\' => {
                if valid_escape(c, self.at(1)) {
                    self.consume_ident_like()
                } else {
                    self.single(Token::Delim('\\'))
                }
            }
            c if c.is_ascii_digit() => self.consume_numeric(),
            'u' | 'U' if self.numeric == NumericSyntax::UnicodeRange => {
                let start = self.pos;
                self.pos += 1;
                self.skip_comments();
                if self.at(0) == '+' {
                    self.pos += 1;
                    let after_plus = self.pos;
                    self.skip_comments();
                    // A leading digit must be part of the signed number token.
                    let first = self.at(0);
                    if first == '?' || (first.is_ascii_hexdigit() && (self.pos == after_plus || !first.is_ascii_digit())) {
                        return Some(self.consume_range());
                    }
                }
                self.pos = start;
                self.consume_ident_like()
            }
            c if is_name_start(c) => self.consume_ident_like(),
            c => self.single(Token::Delim(c)),
        };
        Some(tok)
    }

    fn consume_range(&mut self) -> Token {
        let mut start = 0;
        let mut digits = 0;
        while digits < 6 {
            let Some(d) = self.at(0).to_digit(16) else { break };
            start = start * 16 + d;
            self.pos += 1;
            digits += 1;
        }
        let mut end = start;
        self.skip_comments();
        if self.at(0) == '?' {
            while digits < 6 && self.at(0) == '?' {
                start *= 16;
                end = end * 16 + 15;
                self.pos += 1;
                digits += 1;
                self.skip_comments();
            }
        } else if self.at(0) == '-' && self.at(1).is_ascii_hexdigit() {
            self.pos += 1;
            end = 0;
            for _ in 0..6 {
                let Some(d) = self.at(0).to_digit(16) else { break };
                end = end * 16 + d;
                self.pos += 1;
            }
        }
        Token::UnicodeRange(start, end)
    }

    /// Consumes the one code point that is `tok`.
    fn single(&mut self, tok: Token) -> Token {
        self.bump();
        tok
    }

    /// Consumes an escape; the backslash is already consumed.
    fn consume_escape(&mut self) -> char {
        if self.eof() {
            return '\u{FFFD}';
        }
        let c = self.bump();
        if let Some(first) = c.to_digit(16) {
            let mut v = first;
            let mut n = 1;
            while n < 6 {
                let Some(d) = self.at(0).to_digit(16) else { break };
                v = v * 16 + d;
                self.pos += 1;
                n += 1;
            }
            if is_whitespace(self.at(0)) {
                self.bump();
            }
            if v == 0 {
                '\u{FFFD}'
            } else {
                char::from_u32(v).unwrap_or('\u{FFFD}')
            }
        } else {
            c
        }
    }

    fn consume_name(&mut self) -> CompactStr {
        let start = self.pos;
        let name = self.run(is_name_byte);
        // Only an escape or a NUL makes a name differ from its source.
        if !matches!(self.input.as_bytes().get(self.pos), Some(b'\\' | b'\0')) {
            return name.into();
        }
        self.pos = start;
        std::iter::from_fn(|| {
            let c = self.at(0);
            if is_name(c) {
                Some(self.bump())
            } else if valid_escape(c, self.at(1)) {
                self.pos += 1;
                Some(self.consume_escape())
            } else {
                None
            }
        }).collect()
    }

    fn consume_numeric(&mut self) -> Token {
        let start = self.pos;
        let has_sign = matches!(self.at(0), '+' | '-');
        if has_sign {
            self.pos += 1;
        }
        self.skip_digits();
        let mut is_integer = true;
        if self.at(0) == '.' && self.at(1).is_ascii_digit() {
            self.pos += 2;
            is_integer = false;
            self.skip_digits();
        }
        if matches!(self.at(0), 'e' | 'E') {
            let signed = matches!(self.at(1), '+' | '-') && self.at(2).is_ascii_digit();
            if self.at(1).is_ascii_digit() || signed {
                self.pos += if signed { 3 } else { 2 };
                is_integer = false;
                self.skip_digits();
            }
        }
        let text = &self.input[start..self.pos];
        let value = text.parse::<f32>().unwrap_or(0.0);
        if would_start_ident(self.at(0), self.at(1), self.at(2)) {
            Token::Dimension { value, unit: self.consume_name(), is_integer, has_sign }
        } else if self.at(0) == '%' {
            self.pos += 1;
            Token::Percentage(value)
        } else {
            // Preserve all 32 bits of integer declarations without changing
            // floating-point dimensions or growing the common number token.
            if matches!(self.numeric, NumericSyntax::Integer | NumericSyntax::Exact)
                && is_integer && value.abs() >= (1 << f32::MANTISSA_DIGITS) as f32 {
                match text.parse::<i32>() {
                    Ok(n) if f64::from(n) != f64::from(value) =>
                        return Token::Integer { value: n, has_sign, overflow: None },
                    Err(_) if self.numeric == NumericSyntax::Exact => {
                        let overflow = Some(text.trim_start_matches('+').into());
                        return Token::Integer { value: value as i32, has_sign, overflow };
                    }
                    _ => {}
                }
            }
            Token::Number { value, is_integer, has_sign }
        }
    }

    fn consume_ident_like(&mut self) -> Token {
        let name = self.consume_name();
        if self.at(0) != '(' {
            return Token::Ident(name);
        }
        self.pos += 1;
        if !name.eq_ignore_ascii_case("url") {
            return Token::Function(name);
        }
        // `url(` followed by a quote is a function holding a string;
        // anything else is an unquoted URL token.
        let start = self.pos;
        self.skip_whitespace();
        if matches!(self.at(0), '"' | '\'') {
            self.pos = start;
            Token::Function(name)
        } else {
            self.consume_url()
        }
    }

    /// Consumes a string; the opening quote is already consumed.
    fn consume_string(&mut self, ending: char) -> Token {
        let start = self.pos;
        let text = self.run(|b| b != ending as u8 && !matches!(b, b'\\' | b'\n' | b'\r' | b'\x0C' | b'\0'));
        if self.eof() {
            return Token::String(text.into());
        }
        if self.at(0) == ending {
            self.pos += 1;
            return Token::String(text.into());
        }
        // An escape, a NUL or the newline that makes the string bad: read by code point.
        self.pos = start;
        let mut bad = false;
        let text = std::iter::from_fn(|| loop {
            if self.eof() {
                return None;
            }
            match self.at(0) {
                '\n' => {
                    bad = true;
                    return None;
                }
                '\\' => {
                    self.pos += 1;
                    if self.eof() {
                        return None;
                    }
                    if self.at(0) != '\n' {
                        return Some(self.consume_escape());
                    }
                    self.bump();
                }
                c => {
                    self.bump();
                    return (c != ending).then_some(c);
                }
            }
        }).collect();
        if bad { Token::BadString } else { Token::String(text) }
    }

    /// Consumes an unquoted URL from its first code point after `url(` and any whitespace.
    fn consume_url(&mut self) -> Token {
        let start = self.pos;
        let plain = self.run(|b| !matches!(b, b')' | b'"' | b'\'' | b'(' | b'\\' | b'\0' | b' ' | b'\t' | b'\n' | b'\r' | b'\x0C'));
        let url = if matches!(self.input.as_bytes().get(self.pos), Some(b'\\' | b'\0')) {
            self.pos = start;
            std::iter::from_fn(|| {
                let c = self.at(0);
                if valid_escape(c, self.at(1)) {
                    self.pos += 1;
                    return Some(self.consume_escape());
                }
                let ends = self.eof() || is_whitespace(c) || matches!(c, ')' | '"' | '\'' | '(' | '\\');
                (!ends).then(|| self.bump())
            }).collect()
        } else {
            plain.into()
        };
        self.skip_whitespace();
        if self.eof() {
            return Token::Url(url);
        }
        if self.at(0) == ')' {
            self.pos += 1;
            return Token::Url(url);
        }
        // A quote, `(`, a lone backslash, or more text after whitespace.
        self.consume_bad_url();
        Token::BadUrl
    }

    fn consume_bad_url(&mut self) {
        while !self.eof() {
            let c = self.bump();
            if c == ')' {
                return;
            }
            if valid_escape(c, self.at(0)) {
                self.consume_escape();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn top_level_separators_keep_empty_items_and_skip_nested_and_unclosed_blocks() {
        let tokens = tokenize(",a(b,c),,[d,e],{f,g},");
        let text: Vec<_> = split_top_level(&tokens, Token::Comma).map(serialize).collect();
        assert_eq!(text, ["", "a(b,c)", "", "[d,e]", "{f,g}", ""]);
        let tokens = tokenize("a,b(c, [d), e");
        let parts: Vec<_> = split_top_level(&tokens, Token::Comma).collect();
        assert_eq!(parts, [&tokens[..1], &tokens[2..]]);
        assert_eq!(split_top_level(&[], Token::Comma).count(), 1);
    }

    #[test]
    fn a_percentage_keeps_apart_from_a_name() {
        for name in ["@foo", "#foo", "1foo"] {
            let mut tokens = tokenize(name);
            tokens.extend(tokenize("1%"));
            assert_eq!(serialize(&tokens), format!("{name}/**/1%"));
        }
    }

    #[test]
    fn a_bad_url_serializes_to_one() {
        let bad = tokenize("url(a b)");
        assert_eq!(bad, [Token::BadUrl]);
        assert_eq!(tokenize(&serialize(&bad)), bad);
    }

    #[test]
    fn tokenizes_numbers_names_strings_and_urls() {
        let t = tokenize("a.b#c{margin:-1.5e1px 50% +2}/*x*/@media url( x.png ) url(\"y\") 'q\\'s'");
        assert_eq!(t[0], Token::Ident("a".into()));
        assert_eq!(t[1], Token::Delim('.'));
        assert_eq!(t[3], Token::Hash { value: "c".into(), is_id: true });
        assert!(t.contains(&Token::Dimension {
            value: -15.0,
            unit: "px".into(),
            is_integer: false,
            has_sign: true
        }));
        assert!(t.contains(&Token::Percentage(50.0)));
        assert!(t.contains(&Token::Number { value: 2.0, is_integer: true, has_sign: true }));
        assert!(t.contains(&Token::AtKeyword("media".into())));
        assert!(t.contains(&Token::Url("x.png".into())));
        assert!(t.contains(&Token::Function("url".into())));
        assert!(t.contains(&Token::String("q's".into())));
        assert_eq!(serialize(&tokenize("2n+1")), "2n+1");
        assert_eq!(tokenize("\\41 b"), vec![Token::Ident("Ab".into())]);
        assert_eq!(tokenize("\"a\nb")[0], Token::BadString);
    }

    #[test]
    fn preprocessing_happens_in_place_and_keeps_source_offsets() {
        let css = "a\r\n\x0C\rb\0é'x\\\r\ny\0'\"\\";
        let (tokens, offsets) = tokenize_with_offsets(css);
        assert_eq!(tokens, [
            Token::Ident("a".into()), Token::Whitespace, Token::Ident("b\u{FFFD}é".into()),
            Token::String("xy\u{FFFD}".into()), Token::String("".into()),
        ]);
        assert_eq!(offsets, [0, 1, 5, 9, 17, css.len() as u32]);
        assert_eq!(tokenize_custom_value("\r\n\r"), [Token::Whitespace, Token::Whitespace]);
        assert_eq!(tokenize("\\d800 \\110000 \\0\\"), [Token::Ident("\u{FFFD}".repeat(4).as_str().into())]);
        assert_eq!(tokenize("url(a\\)b\0 )url(a\\\n)"), [Token::Url("a)b\u{FFFD}".into()), Token::BadUrl]);
        assert_eq!(tokenize("'a\r\n'"), [Token::BadString, Token::Whitespace, Token::String("".into())]);
    }
}
