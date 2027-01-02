//! Source text to tokens (ECMA-262 §12).

use crate::atom::AtomTable;
use crate::token::{Kw, ParseError, Tok, Token, P};
use crate::value::is_js_whitespace;
use crate::wtf16::{LiteralStr, Utf16Builder};
use std::rc::Rc;

// Every token moves through the parser's lookahead by value.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<Tok>() <= 48 && std::mem::size_of::<Token>() <= 96);

pub struct Lexer<'a> {
    src: &'a str,
    surrogates: &'a [(usize, u16)],
    pos: usize,
    line: u32,
    /// Annex B `<!--` and `-->` comments (scripts, not modules).
    allow_html_comments: bool,
    /// No token has been produced yet: a `-->` here starts a comment.
    at_line_start: bool,
    /// The text of a literal that its source does not spell out: separators
    /// dropped, escapes decoded. Its capacity serves the whole source.
    scratch: Utf16Builder,
}

/// A lookahead lexes on from here with a scratch buffer of its own.
impl Clone for Lexer<'_> {
    fn clone(&self) -> Self {
        Lexer { scratch: Utf16Builder::new(), ..*self }
    }
}

/// A string literal that reaches a line break or the end of the source: V8's message, with what was wrong.
const UNTERMINATED_STRING: &str = "Invalid or unexpected token: unterminated string literal";

fn is_line_terminator(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

fn is_id_start(c: char) -> bool {
    c == '$' || c == '_' || c.is_ascii_alphabetic()
        || (!c.is_ascii() && crate::regexp::UnicodeProp::IdStart.contains(c as u32))
}

fn is_id_part(c: char) -> bool {
    c == '$' || c == '_' || c.is_ascii_alphanumeric() || matches!(c, '\u{200C}' | '\u{200D}')
        || (!c.is_ascii() && crate::regexp::UnicodeProp::IdContinue.contains(c as u32))
}

impl<'a> Lexer<'a> {
    /// A script or eval source: hashbang and HTML-like comments allowed.
    pub fn new(src: &'a str) -> Self {
        Self::new_with_mode(src, true, true)
    }

    pub fn new_with_mode(src: &'a str, allow_hashbang: bool, allow_html_comments: bool) -> Self {
        Self::new_with_surrogates(src, &[], allow_hashbang, allow_html_comments)
    }

    pub(crate) fn new_with_surrogates(
        src: &'a str,
        surrogates: &'a [(usize, u16)],
        allow_hashbang: bool,
        allow_html_comments: bool,
    ) -> Self {
        let mut lx = Lexer { src, surrogates, pos: 0, line: 1, allow_html_comments, at_line_start: true, scratch: Utf16Builder::new() };
        if allow_hashbang && src.starts_with("#!") {
            lx.pos = 2;
            lx.skip_to_line_end();
        }
        lx
    }

    pub(crate) fn set_at_line_start(&mut self, value: bool) {
        self.at_line_start = value;
    }

    /// Resumes lexing at byte `pos` (a token start) on line `line`, past
    /// the first token of the source.
    pub(crate) fn seek(&mut self, pos: usize, line: u32) {
        self.pos = pos;
        self.line = line;
        self.at_line_start = false;
    }

    /// The scratch buffer, emptied.
    fn clear_scratch(&mut self) -> &mut String {
        if let Utf16Builder::Utf16(_) = self.scratch { self.scratch = Utf16Builder::new(); }
        let Utf16Builder::Utf8(text) = &mut self.scratch else { unreachable!() };
        text.clear();
        text
    }

    /// The scratch buffer's text as a literal.
    fn scratch_literal(&mut self) -> LiteralStr {
        match &self.scratch {
            Utf16Builder::Utf8(text) => LiteralStr::Utf8(Rc::from(text.as_str())),
            Utf16Builder::Utf16(_) => std::mem::replace(&mut self.scratch, Utf16Builder::new()).finish(),
        }
    }

    fn surrogate_at(&self, byte_pos: usize) -> Option<u16> {
        if self.surrogates.is_empty() {
            return None;
        }
        self.surrogates.binary_search_by_key(&byte_pos, |&(at, _)| at).ok().map(|i| self.surrogates[i].1)
    }

    pub fn source(&self) -> &'a str {
        self.src
    }

    /// Byte offset of the next unread character.
    pub fn pos(&self) -> usize {
        self.pos
    }

    pub(crate) fn line(&self) -> u32 { self.line }

    fn peek(&self) -> Option<char> {
        let byte = *self.src.as_bytes().get(self.pos)?;
        if byte.is_ascii() { Some(byte as char) } else { self.src[self.pos..].chars().next() }
    }

    fn peek_byte(&self, ahead: usize) -> u8 {
        *self.src.as_bytes().get(self.pos + ahead).unwrap_or(&0)
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        if c == '\n' || (c == '\r' && self.peek_byte(0) != b'\n') || c == '\u{2028}' || c == '\u{2029}' {
            self.line += 1;
        }
        Some(c)
    }

    fn err<T>(&self, message: impl Into<String>) -> Result<T, ParseError> {
        Err(ParseError { message: message.into(), line: self.line })
    }

    /// Advances to the next line terminator without consuming it.
    fn skip_to_line_end(&mut self) {
        while self.peek().is_some_and(|c| !is_line_terminator(c)) {
            self.bump();
        }
    }

    /// Skips whitespace and comments; true when a line terminator was passed.
    fn skip_trivia(&mut self) -> Result<bool, ParseError> {
        let mut newline = false;
        loop {
            match self.peek_byte(0) {
                b' ' | b'\t' | 0x0b | 0x0c => self.pos += 1,
                b'\n' | b'\r' => {
                    newline = true;
                    self.bump();
                }
                0x80..=0xff => {
                    let c = self.peek().unwrap();
                    if !is_js_whitespace(c) { return Ok(newline); }
                    newline |= is_line_terminator(c);
                    self.bump();
                }
                b'/' if self.peek_byte(1) == b'/' => self.skip_to_line_end(),
                b'<' if self.allow_html_comments && self.src[self.pos..].starts_with("<!--") => self.skip_to_line_end(),
                b'-' if self.allow_html_comments && (newline || self.at_line_start) && self.src[self.pos..].starts_with("-->") => {
                    self.skip_to_line_end()
                }
                b'/' if self.peek_byte(1) == b'*' => {
                    self.pos += 2;
                    loop {
                        match self.bump() {
                            Some('*') if self.peek_byte(0) == b'/' => {
                                self.pos += 1;
                                break;
                            }
                            Some('\n' | '\r' | '\u{2028}' | '\u{2029}') => newline = true,
                            Some(_) => {}
                            None => return self.err("Unterminated comment"),
                        }
                    }
                }
                _ => return Ok(newline),
            }
        }
    }

    pub(super) fn regex_literal(&mut self, starts_with_eq: bool) -> Result<(LiteralStr, Rc<str>), ParseError> {
        let start = self.pos - usize::from(starts_with_eq);
        let mut in_class = false;
        let mut escaped = false;
        loop {
            let at = self.pos;
            match self.bump() {
                None | Some('\r' | '\n' | '\u{2028}' | '\u{2029}') => {
                    return self.err("Unterminated regular expression literal");
                }
                Some(_) if escaped => escaped = false,
                Some('\\') => escaped = true,
                Some('[') => in_class = true,
                Some(']') => in_class = false,
                Some('/') if !in_class => {
                    let flag_start = self.pos;
                    while self.peek().is_some_and(is_id_part) { self.bump(); }
                    if self.peek() == Some('\\') { return self.err("Invalid regular expression flags"); }
                    let pat = crate::wtf16::slice_with_surrogates(self.src, self.surrogates, start, at);
                    return Ok((pat, Rc::from(&self.src[flag_start..self.pos])));
                }
                _ => {}
            }
        }
    }

    pub fn next_token(&mut self, atoms: &mut AtomTable) -> Result<Token, ParseError> {
        let nl_before = self.skip_trivia()?;
        let line = self.line;
        let start = self.pos;
        let mut escaped = false;
        let mut strict_error = None;
        let tok = match self.peek() {
            None => Tok::Eof,
            Some(c) if is_id_start(c) || c == '\\' => {
                let (tok, esc) = self.identifier(atoms)?;
                escaped = esc;
                tok
            }
            Some(c) if c.is_ascii_digit() || (c == '.' && self.peek_byte(1).is_ascii_digit()) => {
                let (tok, e) = self.number()?;
                strict_error = e;
                tok
            }
            Some(q) if q == '"' || q == '\'' => match self.string(q, &mut strict_error)? {
                LiteralStr::Utf8(s) => Tok::Str(s),
                LiteralStr::Utf16(u) => Tok::StrUtf16(u),
            },
            Some('`') => { self.bump(); self.template_chunk()? },
            Some('#') => {
                self.bump();
                if !self.peek().is_some_and(|c| is_id_start(c) || c == '\\') {
                    return self.err("Expected a private identifier");
                }
                let (tok, name_escaped) = self.identifier(atoms)?;
                let (Tok::Ident(name) | Tok::Keyword(_, name)) = tok else { unreachable!() };
                if name_escaped {
                    let text = self.clear_scratch();
                    text.push('#');
                    text.push_str(&atoms.to_rc(name));
                    Tok::PrivateIdent(atoms.intern(text))
                } else {
                    Tok::PrivateIdent(atoms.intern_identifier(&self.src[start..self.pos]))
                }
            },
            Some(_) => Tok::Punct(self.punct()?),
        };
        self.at_line_start = false;
        let literal_use_strict = matches!(&self.src[start..self.pos], "'use strict'" | "\"use strict\"");
        Ok(Token { tok, line, end_line: self.line, nl_before, literal_use_strict, escaped, strict_error, start, end: self.pos })
    }

    /// An identifier or keyword; the flag is true when it contained a `\u`
    /// escape (then it is never a keyword token).
    fn identifier(&mut self, atoms: &mut AtomTable) -> Result<(Tok, bool), ParseError> {
        let start = self.pos;
        let mut escaped: Option<String> = None;
        loop {
            match self.peek_byte(0) {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'$' => {
                    if let Some(text) = escaped.as_mut() { text.push(self.peek_byte(0) as char); }
                    self.pos += 1;
                }
                b'\\' => {
                    let first = self.pos == start;
                    let mut text = escaped.take().unwrap_or_else(|| self.src[start..self.pos].to_string());
                    self.bump();
                    if self.bump() != Some('u') {
                        return self.err("Invalid Unicode escape sequence");
                    }
                    let ch = self.unicode_escape_ident()?;
                    if !(if first { is_id_start(ch) } else { is_id_part(ch) }) {
                        return self.err("Invalid Unicode escape sequence");
                    }
                    text.push(ch);
                    escaped = Some(text);
                }
                0x80..=0xff => {
                    let c = self.peek().unwrap();
                    if !is_id_part(c) { break; }
                    self.pos += c.len_utf8();
                    if let Some(text) = escaped.as_mut() {
                        text.push(c);
                    }
                }
                _ => break,
            }
        }
        let text = escaped.as_deref().unwrap_or(&self.src[start..self.pos]);
        let tok = if let Some(kw) = Kw::from_str(text) {
            let atom = atoms.keyword(kw);
            if escaped.is_some() { Tok::Ident(atom) } else { Tok::Keyword(kw, atom) }
        } else {
            Tok::Ident(atoms.intern_identifier(text))
        };
        Ok((tok, escaped.is_some()))
    }

    /// The code point of an identifier's `\u` escape: one code point, never
    /// a surrogate.
    fn unicode_escape_ident(&mut self) -> Result<char, ParseError> {
        let unit = self.unicode_escape_unit()?;
        match char::from_u32(unit) {
            Some(c) => Ok(c),
            None => self.err("Invalid Unicode escape sequence"),
        }
    }

    fn unicode_escape_unit(&mut self) -> Result<u32, ParseError> {
        if self.peek() == Some('{') {
            self.bump();
            let mut v: u32 = 0;
            let mut digits = 0;
            loop {
                match self.bump() {
                    Some('}') if digits > 0 && v <= 0x10ffff => return Ok(v),
                    Some(c) if c.is_ascii_hexdigit() && v <= 0x10FFFF => {
                        v = v * 16 + c.to_digit(16).unwrap_or(0);
                        digits += 1;
                    }
                    _ => return self.err("Invalid Unicode escape sequence"),
                }
            }
        }
        self.hex_digits(4)
    }

    fn hex_digits(&mut self, count: usize) -> Result<u32, ParseError> {
        let mut v = 0;
        for _ in 0..count {
            match self.bump().and_then(|c| c.to_digit(16)) {
                Some(d) => v = v * 16 + d,
                None => return self.err("Invalid hexadecimal escape sequence"),
            }
        }
        Ok(v)
    }

    /// Skips digits of `radix` with `_` separators (only between two
    /// digits); the count of digits.
    fn scan_digits(&mut self, radix: u32) -> Result<usize, ParseError> {
        let mut count = 0;
        let mut prev_sep = false;
        loop {
            let b = self.peek_byte(0);
            if b == b'_' {
                if count == 0 || prev_sep {
                    return self.err("Numeric separators are only allowed between two digits");
                }
                prev_sep = true;
            } else if (b as char).is_digit(radix) {
                count += 1;
                prev_sep = false;
            } else {
                break;
            }
            self.pos += 1;
        }
        if prev_sep {
            return self.err("Numeric separators are only allowed between two digits");
        }
        Ok(count)
    }

    /// A numeric literal and the early error it is in strict code.
    fn number(&mut self) -> Result<(Tok, Option<&'static str>), ParseError> {
        let src = self.src;
        let start = self.pos;
        let next = self.peek_byte(1);
        let mut strict_error = None;
        // An integer literal that a BigInt's `n` may end.
        let mut integer = false;
        let value = if self.peek_byte(0) == b'0' && matches!(next | 0x20, b'x' | b'o' | b'b') {
            let radix = match next | 0x20 { b'x' => 16, b'o' => 8, _ => 2 };
            self.pos += 2;
            if self.scan_digits(radix)? == 0 {
                return self.err("Missing digits after the radix prefix");
            }
            integer = true;
            let digits = src[start + 2..self.pos].chars().filter_map(|c| c.to_digit(radix));
            digits.fold(0.0f64, |v, d| v * radix as f64 + d as f64)
        } else if self.peek_byte(0) == b'0' && next == b'_' {
            return self.err("Numeric separator cannot follow a leading zero");
        } else if self.peek_byte(0) == b'0' && next.is_ascii_digit() {
            while self.peek_byte(0).is_ascii_digit() { self.pos += 1; }
            if self.peek_byte(0) == b'_' {
                return self.err("Numeric separator is not allowed in legacy octal or leading-zero literal");
            }
            let digits = &src.as_bytes()[start..self.pos];
            if digits.iter().all(|&b| b <= b'7') {
                strict_error = Some("Octal literals are not allowed in strict mode.");
                digits.iter().fold(0.0f64, |v, b| v * 8.0 + (b - b'0') as f64)
            } else {
                strict_error = Some("Decimals with leading zeros are not allowed in strict mode.");
                self.decimal_tail(start)?
            }
        } else {
            let digits = if self.peek_byte(0) == b'.' { 0 } else { self.scan_digits(10)? };
            match self.peek_byte(0) {
                b'n' => {
                    integer = true;
                    0.0
                }
                // 19 digits fit a u64, whose conversion rounds as parsing does.
                b if !matches!(b, b'.' | b'e' | b'E') && digits <= 19 => {
                    let digits = src.as_bytes()[start..self.pos].iter().filter(|&&b| b != b'_');
                    digits.fold(0u64, |v, b| v * 10 + (b - b'0') as u64) as f64
                }
                _ => self.decimal_tail(start)?,
            }
        };
        let tok = if self.peek_byte(0) != b'n' {
            Tok::Num(value)
        } else if integer {
            let text = self.bigint_text(start);
            self.pos += 1;
            Tok::BigInt(text)
        } else {
            return self.err("Invalid BigInt syntax");
        };
        match self.peek() {
            Some(c) if is_id_start(c) || c.is_ascii_digit() => self.err("Invalid or unexpected token after a number"),
            _ => Ok((tok, strict_error)),
        }
    }

    /// The BigInt literal from `start` to here without its separators, its
    /// radix prefix in lower case.
    fn bigint_text(&mut self, start: usize) -> Rc<str> {
        let text = &self.src[start..self.pos];
        if !text.contains('_') && !matches!(text.as_bytes().get(1), Some(b'X' | b'O' | b'B')) {
            return Rc::from(text);
        }
        let digits = self.clear_scratch();
        for (i, c) in text.char_indices().filter(|&(_, c)| c != '_') {
            digits.push(if i == 1 { c.to_ascii_lowercase() } else { c });
        }
        Rc::from(digits.as_str())
    }

    /// The optional fraction and exponent of the decimal literal whose
    /// integer digits lie from `start` to here; the literal's value.
    fn decimal_tail(&mut self, start: usize) -> Result<f64, ParseError> {
        if self.peek_byte(0) == b'.' {
            self.pos += 1;
            if self.peek_byte(0) == b'_' {
                return self.err("Numeric separators are only allowed between two digits");
            }
            self.scan_digits(10)?;
        }
        if matches!(self.peek_byte(0), b'e' | b'E') {
            self.pos += 1;
            if matches!(self.peek_byte(0), b'+' | b'-') { self.pos += 1; }
            if self.scan_digits(10)? == 0 {
                return self.err("Invalid or unexpected token after a number");
            }
        }
        // Rust's grammar has every form left here, `1.`, `.5` and `1.e5` too.
        let text = &self.src[start..self.pos];
        let value = if text.contains('_') {
            let digits = self.clear_scratch();
            digits.extend(text.chars().filter(|&c| c != '_'));
            digits.parse()
        } else {
            text.parse()
        };
        value.or_else(|_| self.err("Invalid number"))
    }

    /// Skips the characters of a string that stand for themselves.
    fn skip_plain(&mut self, quote: u8) {
        while let Some(&b) = self.src.as_bytes().get(self.pos) {
            match b {
                b'\\' | b'\n' | b'\r' => break,
                _ if b == quote => break,
                // Any lead byte E2 may start U+2028 or U+2029, which end a line.
                0xe2 => { self.bump(); }
                0xef if self.surrogate_at(self.pos).is_some() => break,
                _ => self.pos += 1,
            }
        }
    }

    fn string(&mut self, quote: char, strict_error: &mut Option<&'static str>) -> Result<LiteralStr, ParseError> {
        let src = self.src;
        self.bump();
        let mut run = self.pos;
        self.skip_plain(quote as u8);
        if self.peek_byte(0) == quote as u8 {
            self.pos += 1;
            return Ok(LiteralStr::Utf8(Rc::from(&src[run..self.pos - 1])));
        }
        self.clear_scratch();
        loop {
            let at = self.pos;
            self.scratch.push_str(&src[run..at]);
            match self.bump() {
                Some(c) if c == quote => return Ok(self.scratch_literal()),
                Some('\\') => self.escape(false, strict_error)?,
                Some('\u{FFFD}') => {
                    if let Some(unit) = self.surrogate_at(at) { self.scratch.push_code_unit(unit); }
                }
                _ => return self.err(UNTERMINATED_STRING),
            }
            run = self.pos;
            self.skip_plain(quote as u8);
        }
    }

    /// Decodes the escape after a `\` into the scratch buffer.
    fn escape(&mut self, template: bool, strict_error: &mut Option<&'static str>) -> Result<(), ParseError> {
        let Some(e) = self.bump() else { return self.err(UNTERMINATED_STRING) };
        match e {
            'n' => self.scratch.push_char('\n'),
            't' => self.scratch.push_char('\t'),
            'r' => self.scratch.push_char('\r'),
            'b' => self.scratch.push_char('\u{8}'),
            'f' => self.scratch.push_char('\u{C}'),
            'v' => self.scratch.push_char('\u{B}'),
            '0' if !self.peek_byte(0).is_ascii_digit() => self.scratch.push_char('\0'),
            'x' => {
                let v = self.hex_digits(2)?;
                self.scratch.push_code_point(v);
            }
            'u' => {
                let v = self.unicode_escape_unit()?;
                self.scratch.push_code_point(v);
            }
            '\r' => {
                if self.peek() == Some('\n') {
                    self.bump();
                }
            }
            '\n' | '\u{2028}' | '\u{2029}' => {}
            '0'..='7' => {
                if template {
                    return self.err("Octal escape sequences are not allowed in template strings.");
                }
                *strict_error = Some("Octal escape sequences are not allowed in strict mode.");
                let mut val = e as u32 - '0' as u32;
                let max_extra = if e <= '3' { 2 } else { 1 };
                for _ in 0..max_extra {
                    match self.peek() {
                        Some(next @ '0'..='7') => {
                            self.bump();
                            val = val * 8 + (next as u32 - '0' as u32);
                        }
                        _ => break,
                    }
                }
                self.scratch.push_code_point(val);
            }
            '8' | '9' => {
                if template {
                    return self.err("Invalid escape in template literal");
                }
                *strict_error = Some("Decimal escape sequences are not allowed in strict mode.");
                self.scratch.push_char(e);
            }
            other => self.scratch.push_char(other),
        }
        Ok(())
    }

    pub(super) fn template_chunk(&mut self) -> Result<Tok, ParseError> {
        let src = self.src;
        let start = self.pos;
        let line = self.line;
        let mut escapes = false;
        let (end, tail) = loop {
            let at = self.pos;
            match self.bump() {
                Some('`') => break (at, true),
                Some('$') if self.peek() == Some('{') => { self.bump(); break (at, false); }
                Some('\\') => { escapes = true; self.bump(); }
                None => return self.err("Unterminated template literal"),
                _ => {}
            }
        };
        let text = &src[start..end];
        // A line break in a template is `\n`, however the source spells it.
        let raw: Rc<str> = if text.contains('\r') {
            let mut lines = text.split('\r');
            let out = self.clear_scratch();
            out.extend(lines.next());
            for line in lines {
                out.push('\n');
                out.push_str(line.strip_prefix('\n').unwrap_or(line));
            }
            Rc::from(out.as_str())
        } else {
            Rc::from(text)
        };
        let cooked = if escapes {
            let after = (self.pos, self.line);
            (self.pos, self.line) = (start, line);
            let cooked = self.cook_template(end);
            (self.pos, self.line) = after;
            cooked
        } else {
            Some(LiteralStr::Utf8(raw.clone()))
        };
        Ok(Tok::Template { cooked, raw, tail })
    }

    /// The template characters from here to `end`, escapes decoded; None
    /// when one is invalid. No escape reads past the delimiter at `end`:
    /// that is no digit, and `\` never precedes it.
    fn cook_template(&mut self, end: usize) -> Option<LiteralStr> {
        self.clear_scratch();
        while self.pos < end {
            match self.bump()? {
                '\\' => self.escape(true, &mut None).ok()?,
                '\r' => {
                    if self.peek_byte(0) == b'\n' { self.pos += 1; }
                    self.scratch.push_char('\n');
                }
                c => self.scratch.push_char(c),
            }
        }
        Some(self.scratch_literal())
    }

    fn punct(&mut self) -> Result<P, ParseError> {
        use P::*;
        let (p, len) = match self.peek_byte(0) {
            b'{' => (LBrace, 1),
            b'}' => (RBrace, 1),
            b'(' => (LParen, 1),
            b')' => (RParen, 1),
            b'[' => (LBracket, 1),
            b']' => (RBracket, 1),
            b';' => (Semi, 1),
            b',' => (Comma, 1),
            b':' => (Colon, 1),
            b'~' => (Tilde, 1),
            b'@' => (At, 1),
            b'.' if self.peek_byte(1) == b'.' && self.peek_byte(2) == b'.' => (Ellipsis, 3),
            b'.' => (Dot, 1),
            b'?' => match self.peek_byte(1) {
                b'?' if self.peek_byte(2) == b'=' => (NullishAssign, 3),
                b'?' => (Nullish, 2),
                b'.' if !self.peek_byte(2).is_ascii_digit() => (QuestionDot, 2),
                _ => (Question, 1),
            },
            b'>' => match self.peek_byte(1) {
                b'>' => match self.peek_byte(2) {
                    b'>' if self.peek_byte(3) == b'=' => (UShrAssign, 4),
                    b'>' => (UShr, 3),
                    b'=' => (ShrAssign, 3),
                    _ => (Shr, 2),
                },
                b'=' => (Ge, 2),
                _ => (Gt, 1),
            },
            b'<' => match self.peek_byte(1) {
                b'<' if self.peek_byte(2) == b'=' => (ShlAssign, 3),
                b'<' => (Shl, 2),
                b'=' => (Le, 2),
                _ => (Lt, 1),
            },
            b'=' => match self.peek_byte(1) {
                b'=' if self.peek_byte(2) == b'=' => (EqEqEq, 3),
                b'=' => (EqEq, 2),
                b'>' => (Arrow, 2),
                _ => (Assign, 1),
            },
            b'!' => match self.peek_byte(1) {
                b'=' if self.peek_byte(2) == b'=' => (NotEqEq, 3),
                b'=' => (NotEq, 2),
                _ => (Bang, 1),
            },
            b'&' => match self.peek_byte(1) {
                b'&' if self.peek_byte(2) == b'=' => (AndAssign, 3),
                b'&' => (AmpAmp, 2),
                b'=' => (AmpAssign, 2),
                _ => (Amp, 1),
            },
            b'|' => match self.peek_byte(1) {
                b'|' if self.peek_byte(2) == b'=' => (OrAssign, 3),
                b'|' => (PipePipe, 2),
                b'=' => (PipeAssign, 2),
                _ => (Pipe, 1),
            },
            b'*' => match self.peek_byte(1) {
                b'*' if self.peek_byte(2) == b'=' => (StarStarAssign, 3),
                b'*' => (StarStar, 2),
                b'=' => (StarAssign, 2),
                _ => (Star, 1),
            },
            b'+' => match self.peek_byte(1) {
                b'+' => (PlusPlus, 2),
                b'=' => (PlusAssign, 2),
                _ => (Plus, 1),
            },
            b'-' => match self.peek_byte(1) {
                b'-' => (MinusMinus, 2),
                b'=' => (MinusAssign, 2),
                _ => (Minus, 1),
            },
            b'/' if self.peek_byte(1) == b'=' => (SlashAssign, 2),
            b'/' => (Slash, 1),
            b'%' if self.peek_byte(1) == b'=' => (PercentAssign, 2),
            b'%' => (Percent, 1),
            b'^' if self.peek_byte(1) == b'=' => (CaretAssign, 2),
            b'^' => (Caret, 1),
            _ => {
                let c = self.peek().unwrap_or(' ');
                return self.err(format!("Invalid or unexpected token '{c}'"));
            }
        };
        self.pos += len;
        Ok(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::atom::Atom;

    #[test]
    fn punctuator_pairs() {
        const TABLE: &[(&str, P)] = &[
            ("...", P::Ellipsis),
            (">>>=", P::UShrAssign),
            ("===", P::EqEqEq),
            ("!==", P::NotEqEq),
            ("**=", P::StarStarAssign),
            ("<<=", P::ShlAssign),
            (">>=", P::ShrAssign),
            (">>>", P::UShr),
            ("=>", P::Arrow),
            ("==", P::EqEq),
            ("!=", P::NotEq),
            ("<=", P::Le),
            (">=", P::Ge),
            ("??=", P::NullishAssign),
            ("&&=", P::AndAssign),
            ("||=", P::OrAssign),
            ("??", P::Nullish),
            ("?.", P::QuestionDot),
            ("&&", P::AmpAmp),
            ("||", P::PipePipe),
            ("++", P::PlusPlus),
            ("--", P::MinusMinus),
            ("+=", P::PlusAssign),
            ("-=", P::MinusAssign),
            ("*=", P::StarAssign),
            ("/=", P::SlashAssign),
            ("%=", P::PercentAssign),
            ("&=", P::AmpAssign),
            ("|=", P::PipeAssign),
            ("^=", P::CaretAssign),
            ("<<", P::Shl),
            (">>", P::Shr),
            ("**", P::StarStar),
            ("{", P::LBrace),
            ("}", P::RBrace),
            ("(", P::LParen),
            (")", P::RParen),
            ("[", P::LBracket),
            ("]", P::RBracket),
            (".", P::Dot),
            (";", P::Semi),
            (",", P::Comma),
            (":", P::Colon),
            ("?", P::Question),
            ("<", P::Lt),
            (">", P::Gt),
            ("+", P::Plus),
            ("-", P::Minus),
            ("*", P::Star),
            ("/", P::Slash),
            ("%", P::Percent),
            ("&", P::Amp),
            ("|", P::Pipe),
            ("^", P::Caret),
            ("!", P::Bang),
            ("~", P::Tilde),
            ("=", P::Assign),
            ("@", P::At),
        ];

        // The longest spelling at each position may cross the join. Call
        // punct directly so comment openers also exercise the dispatcher.
        for &(left, _) in TABLE {
            for &(right, _) in TABLE {
                let src = format!("{left}{right}");
                let mut lx = Lexer::new(&src);
                let mut at = 0;
                while at < src.len() {
                    let &(spelling, p) = TABLE.iter()
                        .filter(|(s, _)| src[at..].starts_with(*s))
                        .max_by_key(|(s, _)| s.len()).unwrap();
                    assert_eq!(lx.punct().unwrap(), p, "{src} at {at}");
                    at += spelling.len();
                    assert_eq!(lx.pos(), at, "{src}");
                }
            }
        }

        let mut atoms = AtomTable::new();
        let mut lx = Lexer::new("a?.5:b?.(x)>>>=...=>");
        use P::*;
        use Tok::{Eof, Ident, Num, Punct};
        for token in [
            Ident(atoms.intern("a")), Punct(Question), Num(0.5), Punct(Colon),
            Ident(atoms.intern("b")), Punct(QuestionDot), Punct(LParen),
            Ident(atoms.intern("x")), Punct(RParen), Punct(UShrAssign),
            Punct(Ellipsis), Punct(Arrow), Eof,
        ] {
            assert_eq!(lx.next_token(&mut atoms).unwrap().tok, token);
        }
    }

    #[test]
    fn identifier_cache_is_charged_once_across_lazy_reparses() {
        let mut atoms = AtomTable::new();
        let id = atoms.intern("viewer");
        let before = atoms.estimated_bytes();
        assert_eq!(Lexer::new("viewer").next_token(&mut atoms).unwrap().tok, Tok::Ident(id));
        let warm = atoms.estimated_bytes();
        assert!(warm > before);
        for _ in 0..8 {
            assert_eq!(Lexer::new("viewer").next_token(&mut atoms).unwrap().tok, Tok::Ident(id));
            assert_eq!(atoms.estimated_bytes(), warm);
        }
        atoms.sweep(&|_| false);
        assert_eq!(atoms.intern("replacement"), id);
        let fresh = atoms.intern("viewer");
        assert_ne!(fresh, id);
        assert_eq!(Lexer::new("viewer").next_token(&mut atoms).unwrap().tok, Tok::Ident(fresh));
    }

    #[test]
    fn identifier_cache_checks_entire_text_and_live_slot() {
        let mut atoms = AtomTable::new();
        let mut lx = Lexer::new(r"abcdefghA abcdefghB abcdefghA abcdefghA \u0061bcdefghA");
        let a = atoms.intern("abcdefghA");
        let b = atoms.intern("abcdefghB");
        assert_eq!(lx.next_token(&mut atoms).unwrap().tok, Tok::Ident(a));
        let mut ahead = lx.clone();
        assert_eq!(ahead.next_token(&mut atoms).unwrap().tok, Tok::Ident(b));
        assert_eq!(lx.next_token(&mut atoms).unwrap().tok, Tok::Ident(b));
        assert_eq!(lx.next_token(&mut atoms).unwrap().tok, Tok::Ident(a));
        atoms.sweep(&|i| i == b.0 as usize);
        assert_eq!(atoms.intern("reused"), a);
        let fresh = atoms.intern("abcdefghA");
        assert_ne!(fresh, a);
        assert_eq!(lx.next_token(&mut atoms).unwrap().tok, Tok::Ident(fresh));
        let escaped = lx.next_token(&mut atoms).unwrap();
        assert!(escaped.escaped);
        assert_eq!(escaped.tok, Tok::Ident(fresh));
    }

    #[test]
    fn keyword_atoms_keep_source_order_across_sweeps() {
        let mut atoms = AtomTable::new();
        let first = Atom(Atom::SYM_ASYNC_DISPOSE.0 + 1);
        let mut lx = Lexer::new(r"var valueX return v\u0061r var");
        assert_eq!(lx.next_token(&mut atoms).unwrap().tok, Tok::Keyword(Kw::Var, first));
        assert_eq!(lx.next_token(&mut atoms).unwrap().tok, Tok::Ident(Atom(first.0 + 1)));
        assert_eq!(lx.next_token(&mut atoms).unwrap().tok, Tok::Keyword(Kw::Return, Atom::RETURN));
        let escaped = lx.next_token(&mut atoms).unwrap();
        assert!(escaped.escaped);
        assert_eq!(escaped.tok, Tok::Ident(first));
        assert_eq!(atoms.lookup("var"), Some(first));
        assert_eq!(atoms.intern("var"), first);
        assert_eq!(atoms.intern_rc(&Rc::from("var")), first);
        assert_eq!(atoms.as_str(first), Some("var"));
        atoms.sweep(&|i| i == first.0 as usize + 1);
        assert_eq!(atoms.lookup("var"), None);
        assert_eq!(atoms.intern("reused"), first);
        let next = atoms.intern("var");
        assert_ne!(next, first);
        assert_eq!(lx.next_token(&mut atoms).unwrap().tok, Tok::Keyword(Kw::Var, next));
    }
}
