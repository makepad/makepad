//! Source text to tokens (ECMA-262 §12).

use crate::atom::AtomTable;
use crate::token::{Kw, ParseError, Tok, Token, P};
use crate::value::is_js_whitespace;
use std::rc::Rc;

#[derive(Clone)]
pub struct Lexer<'a> {
    src: &'a str,
    surrogates: &'a [(usize, u16)],
    pos: usize,
    line: u32,
    /// Annex B `<!--` and `-->` comments (scripts, not modules).
    allow_html_comments: bool,
    /// No token has been produced yet: a `-->` here starts a comment.
    at_line_start: bool,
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
        let mut lx = Lexer { src, surrogates, pos: 0, line: 1, allow_html_comments, at_line_start: true };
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

    pub(super) fn regex_literal(&mut self, starts_with_eq: bool) -> Result<(crate::wtf16::LiteralStr, Rc<str>), ParseError> {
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
                crate::wtf16::LiteralStr::Utf8(s) => Tok::Str(s),
                crate::wtf16::LiteralStr::Utf16(u) => Tok::StrUtf16(u),
            },
            Some('`') => { self.bump(); self.template_chunk()? },
            Some('#') => {
                self.bump();
                if !self.peek().is_some_and(|c| is_id_start(c) || c == '\\') {
                    return self.err("Expected a private identifier");
                }
                let name = match self.identifier(atoms)?.0 { Tok::Ident(a) | Tok::Keyword(_, a) => a, _ => unreachable!() };
                Tok::PrivateIdent(atoms.intern(&format!("#{}", atoms.to_rc(name))))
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

    /// Digits of `radix` with `_` separators (only between two digits, when
    /// `allow_sep`), appended to `out` without the separators; the count.
    fn scan_digits(&mut self, radix: u32, allow_sep: bool, out: &mut String) -> Result<usize, ParseError> {
        let mut count = 0;
        let mut prev_sep = false;
        while let Some(c) = self.peek() {
            if c == '_' {
                if !allow_sep || count == 0 || prev_sep {
                    return self.err("Numeric separators are only allowed between two digits");
                }
                prev_sep = true;
            } else if c.is_digit(radix) {
                out.push(c);
                count += 1;
                prev_sep = false;
            } else {
                break;
            }
            self.bump();
        }
        if prev_sep {
            return self.err("Numeric separators are only allowed between two digits");
        }
        Ok(count)
    }

    /// A numeric literal and the early error it is in strict code.
    fn number(&mut self) -> Result<(Tok, Option<&'static str>), ParseError> {
        let next = self.peek_byte(1);
        let mut strict_error = None;
        // The text of an integer literal that ends in a BigInt's `n`.
        let mut integer = None;
        let value = if self.peek_byte(0) == b'0' && matches!(next | 0x20, b'x' | b'o' | b'b') {
            let radix = match next | 0x20 { b'x' => 16, b'o' => 8, _ => 2 };
            self.pos += 2;
            let mut digits = String::new();
            if self.scan_digits(radix, true, &mut digits)? == 0 {
                return self.err("Missing digits after the radix prefix");
            }
            if self.peek() == Some('n') {
                integer = Some(format!("0{}{digits}", (next | 0x20) as char));
                0.0
            } else {
                digits.chars().fold(0.0f64, |v, c| v * radix as f64 + c.to_digit(radix).unwrap_or(0) as f64)
            }
        } else if self.peek_byte(0) == b'0' && next == b'_' {
            return self.err("Numeric separator cannot follow a leading zero");
        } else if self.peek_byte(0) == b'0' && next.is_ascii_digit() {
            let mut text = String::new();
            while let Some(c) = self.peek() {
                if c == '_' {
                    return self.err("Numeric separator is not allowed in legacy octal or leading-zero literal");
                }
                if !c.is_ascii_digit() {
                    break;
                }
                text.push(c);
                self.bump();
            }
            if text.bytes().all(|b| b <= b'7') {
                strict_error = Some("Octal literals are not allowed in strict mode.");
                text.bytes().fold(0.0f64, |v, b| v * 8.0 + (b - b'0') as f64)
            } else {
                strict_error = Some("Decimals with leading zeros are not allowed in strict mode.");
                self.decimal_tail(&mut text)?
            }
        } else {
            let mut text = String::new();
            if self.peek_byte(0) != b'.' {
                self.scan_digits(10, true, &mut text)?;
            }
            if self.peek() == Some('n') {
                integer = Some(text);
                0.0
            } else {
                self.decimal_tail(&mut text)?
            }
        };
        let tok = match (self.peek(), integer) {
            (Some('n'), Some(text)) => {
                self.bump();
                Tok::BigInt(Rc::from(text))
            }
            (Some('n'), None) => return self.err("Invalid BigInt syntax"),
            _ => Tok::Num(value),
        };
        match self.peek() {
            Some(c) if is_id_start(c) || c.is_ascii_digit() => self.err("Invalid or unexpected token after a number"),
            _ => Ok((tok, strict_error)),
        }
    }

    /// The optional fraction and exponent of a decimal literal whose integer
    /// digits are in `text`; the literal's value.
    fn decimal_tail(&mut self, text: &mut String) -> Result<f64, ParseError> {
        if self.peek() == Some('.') {
            self.bump();
            if self.peek() == Some('_') {
                return self.err("Numeric separators are only allowed between two digits");
            }
            text.push('.');
            self.scan_digits(10, true, text)?;
        }
        if matches!(self.peek(), Some('e' | 'E')) {
            self.bump();
            text.push('e');
            if let Some(sign @ ('+' | '-')) = self.peek() {
                self.bump();
                text.push(sign);
            }
            if self.scan_digits(10, true, text)? == 0 {
                return self.err("Invalid or unexpected token after a number");
            }
        }
        if text.starts_with('.') {
            text.insert(0, '0');
        }
        if text.ends_with('.') {
            text.push('0');
        }
        text.replace(".e", ".0e").parse::<f64>().or_else(|_| self.err("Invalid number"))
    }

    fn string(&mut self, quote: char, strict_error: &mut Option<&'static str>) -> Result<crate::wtf16::LiteralStr, ParseError> {
        self.bump();
        let mut out = crate::wtf16::Utf16Builder::new();
        loop {
            let pos = self.pos;
            let Some(c) = self.bump() else { return self.err(UNTERMINATED_STRING) };
            match c {
                c if c == quote => break,
                '\n' | '\r' => return self.err(UNTERMINATED_STRING),
                '\\' => {
                    self.escape(&mut out, false, strict_error)?;
                }
                '\u{FFFD}' => {
                    if let Some(u) = self.surrogate_at(pos) {
                        out.push_code_unit(u);
                    } else {
                        out.push_char(c);
                    }
                }
                c => out.push_char(c),
            }
        }
        Ok(out.finish())
    }

    fn escape(&mut self, out: &mut crate::wtf16::Utf16Builder, template: bool, strict_error: &mut Option<&'static str>) -> Result<(), ParseError> {
        let Some(e) = self.bump() else { return self.err(UNTERMINATED_STRING) };
        match e {
            'n' => out.push_char('\n'),
            't' => out.push_char('\t'),
            'r' => out.push_char('\r'),
            'b' => out.push_char('\u{8}'),
            'f' => out.push_char('\u{C}'),
            'v' => out.push_char('\u{B}'),
            '0' if !self.peek_byte(0).is_ascii_digit() => out.push_char('\0'),
            'x' => {
                let v = self.hex_digits(2)?;
                out.push_code_point(v);
            }
            'u' => out.push_code_point(self.unicode_escape_unit()?),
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
                out.push_code_point(val);
            }
            '8' | '9' => {
                if template {
                    return self.err("Invalid escape in template literal");
                }
                *strict_error = Some("Decimal escape sequences are not allowed in strict mode.");
                out.push_char(e);
            }
            other => out.push_char(other),
        }
        Ok(())
    }

    pub(super) fn template_chunk(&mut self) -> Result<Tok, ParseError> {
        let start = self.pos;
        let (end, tail) = loop {
            let at = self.pos;
            match self.bump() {
                Some('`') => break (at, true),
                Some('$') if self.peek() == Some('{') => { self.bump(); break (at, false); }
                Some('\\') => { self.bump(); }
                None => return self.err("Unterminated template literal"),
                _ => {}
            }
        };
        let raw: Rc<str> = Rc::from(self.src[start..end].replace("\r\n", "\n").replace('\r', "\n"));
        let mut chunk = Lexer::new_with_mode(&raw, false, false);
        let mut out = crate::wtf16::Utf16Builder::new();
        let mut valid = true;
        let mut unused = None;
        while let Some(c) = chunk.bump() {
            if c == '\\' {
                if chunk.escape(&mut out, true, &mut unused).is_err() { valid = false; break; }
            } else { out.push_char(c); }
        }
        Ok(Tok::Template { cooked: valid.then(|| out.finish()), raw, tail })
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
