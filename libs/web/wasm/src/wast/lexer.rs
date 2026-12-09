//! Lexer and S-expression reader for the WebAssembly text format and `.wast` scripts.
//!
//! Comments (`;; line` and nested `(; block ;)`) and annotations (`(@name ...)`) are skipped.
//! Anything that is not a well-formed token is reported as malformed, as the text format
//! requires (illegal characters, unterminated strings or comments, bad escapes, bad UTF-8).

use super::WatError;

/// One token that is not a parenthesis.
#[derive(Clone, Debug, PartialEq)]
pub enum Atom {
    /// A keyword, number or any other run of identifier characters (`i32.add`, `0x10`, `offset=4`).
    Word(String),
    /// An identifier without its `$`: `$name` and `$"name"` both give `name`.
    Id(String),
    /// A string literal, with escapes resolved to raw bytes.
    Str(Vec<u8>),
    /// A reserved token: legal only inside annotations, malformed everywhere else.
    Reserved(String),
}

/// An S-expression with the 1-based line where it starts.
#[derive(Clone, Debug)]
pub enum Sexpr {
    Atom(Atom, u32),
    List(Vec<Sexpr>, u32),
}

impl Sexpr {
    pub fn line(&self) -> u32 {
        match self { Sexpr::Atom(_, l) | Sexpr::List(_, l) => *l }
    }
    pub fn list(&self) -> Option<&[Sexpr]> {
        match self { Sexpr::List(items, _) => Some(items), _ => None }
    }
    pub fn word(&self) -> Option<&str> {
        match self { Sexpr::Atom(Atom::Word(w), _) => Some(w), _ => None }
    }
    pub fn id(&self) -> Option<&str> {
        match self { Sexpr::Atom(Atom::Id(w), _) => Some(w), _ => None }
    }
    pub fn string(&self) -> Option<&[u8]> {
        match self { Sexpr::Atom(Atom::Str(s), _) => Some(s), _ => None }
    }
    /// The keyword that starts a list, e.g. `module` for `(module ...)`.
    pub fn head(&self) -> Option<&str> {
        self.list()?.first()?.word()
    }
    /// True for a list whose first item is the keyword `name`.
    pub fn is(&self, name: &str) -> bool { self.head() == Some(name) }
    /// A short rendering for diagnostics.
    pub fn describe(&self) -> String {
        match self {
            Sexpr::Atom(Atom::Word(w), _) | Sexpr::Atom(Atom::Reserved(w), _) => w.clone(),
            Sexpr::Atom(Atom::Id(w), _) => format!("${w}"),
            Sexpr::Atom(Atom::Str(s), _) => format!("{:?}", String::from_utf8_lossy(s)),
            Sexpr::List(items, _) => match items.first() {
                Some(first) => format!("({} ...)", first.describe()),
                None => "()".into(),
            },
        }
    }
}

fn malformed(message: &str) -> WatError { WatError::Malformed(message.into()) }

/// Characters allowed in keywords, numbers and identifiers.
pub fn is_idchar(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-./:<=>?@\\^_`|~".contains(&b)
}

enum Tok { Open, Annot, Close, Atom(Atom) }

struct Lexer<'a> { src: &'a [u8], pos: usize, line: u32, in_annotation: bool }

impl Lexer<'_> {
    fn peek(&self, at: usize) -> Option<u8> { self.src.get(self.pos + at).copied() }

    fn skip_space(&mut self) -> Result<(), WatError> {
        loop {
            match (self.peek(0), self.peek(1)) {
                (Some(b'\n'), _) => { self.line += 1; self.pos += 1; }
                (Some(b' ' | b'\t' | b'\r'), _) => self.pos += 1,
                (Some(b';'), Some(b';')) => {
                    while let Some(c) = self.peek(0) {
                        if c == b'\n' || c == b'\r' { break; }
                        self.pos += 1;
                    }
                }
                (Some(b'('), Some(b';')) => self.block_comment()?,
                _ => return Ok(()),
            }
        }
    }

    fn block_comment(&mut self) -> Result<(), WatError> {
        let mut depth = 0usize;
        loop {
            match (self.peek(0), self.peek(1)) {
                (None, _) => return Err(malformed("unclosed comment")),
                (Some(b'('), Some(b';')) => { depth += 1; self.pos += 2; }
                (Some(b';'), Some(b')')) => {
                    depth -= 1; self.pos += 2;
                    if depth == 0 { return Ok(()); }
                }
                (Some(c), _) => { if c == b'\n' { self.line += 1; } self.pos += 1; }
            }
        }
    }

    /// Reads a string literal starting at the opening quote.
    fn string(&mut self) -> Result<Vec<u8>, WatError> {
        self.pos += 1;
        let mut out = Vec::new();
        loop {
            let Some(c) = self.peek(0) else { return Err(malformed("unclosed string")) };
            self.pos += 1;
            match c {
                b'"' => return Ok(out),
                b'\\' => {
                    let Some(e) = self.peek(0) else { return Err(malformed("unclosed string")) };
                    self.pos += 1;
                    match e {
                        b't' => out.push(b'\t'), b'n' => out.push(b'\n'), b'r' => out.push(b'\r'),
                        b'"' => out.push(b'"'), b'\'' => out.push(b'\''), b'\\' => out.push(b'\\'),
                        b'u' => {
                            if self.peek(0) != Some(b'{') { return Err(malformed("illegal escape")); }
                            self.pos += 1;
                            let start = self.pos;
                            while self.peek(0).is_some_and(|c| c != b'}') { self.pos += 1; }
                            if self.peek(0).is_none() { return Err(malformed("unclosed string")); }
                            let digits = std::str::from_utf8(&self.src[start..self.pos]).unwrap_or("");
                            self.pos += 1;
                            let code = super::num::parse_hex_digits(digits)
                                .and_then(|n| u32::try_from(n).ok()).and_then(char::from_u32)
                                .ok_or_else(|| malformed("illegal escape"))?;
                            let mut buf = [0; 4];
                            out.extend_from_slice(code.encode_utf8(&mut buf).as_bytes());
                        }
                        h if h.is_ascii_hexdigit() => {
                            let l = self.peek(0).filter(u8::is_ascii_hexdigit)
                                .ok_or_else(|| malformed("illegal escape"))?;
                            self.pos += 1;
                            out.push(hex_value(h) * 16 + hex_value(l));
                        }
                        _ => return Err(malformed("illegal escape")),
                    }
                }
                c if c < 0x20 || c == 0x7f => return Err(malformed("illegal character")),
                c => out.push(c),
            }
        }
    }

    fn next(&mut self) -> Result<Option<(Tok, u32)>, WatError> {
        self.skip_space()?;
        let line = self.line;
        let Some(c) = self.peek(0) else { return Ok(None) };
        match c {
            b'(' => {
                // Inside an annotation every parenthesis only nests; outside, `(@` must name one.
                if self.peek(1) == Some(b'@') && !self.in_annotation {
                    let named = self.peek(2).is_some_and(|c| is_idchar(c) || c == b'"');
                    if !named { return Err(malformed("empty annotation id")); }
                    self.pos += 2;
                    if self.peek(0) == Some(b'"') {
                        let id = self.string()?;
                        if id.is_empty() { return Err(malformed("empty annotation id")); }
                        if std::str::from_utf8(&id).is_err() { return Err(malformed("malformed UTF-8 encoding")); }
                    }
                    return Ok(Some((Tok::Annot, line)));
                }
                self.pos += 1;
                return Ok(Some((Tok::Open, line)));
            }
            b')' => { self.pos += 1; return Ok(Some((Tok::Close, line))); }
            _ => {}
        }
        let start = self.pos;
        let mut strings: Vec<Vec<u8>> = Vec::new();
        let mut string_at = Vec::new();
        let mut reserved = false;
        while let Some(c) = self.peek(0) {
            match c {
                b'"' => { string_at.push(self.pos - start); strings.push(self.string()?); }
                b'(' | b')' | b' ' | b'\t' | b'\n' | b'\r' => break,
                b';' if self.peek(1) == Some(b';') => break,
                b',' | b';' | b'[' | b']' | b'{' | b'}' => { reserved = true; self.pos += 1; }
                c if is_idchar(c) => self.pos += 1,
                _ => return Err(malformed("illegal character")),
            }
        }
        let text = &self.src[start..self.pos];
        let atom = if !reserved && strings.len() == 1 && string_at[0] == 0 && text.last() == Some(&b'"')
            && self.string_spans_all(text) {
            Atom::Str(strings.pop().unwrap())
        } else if !reserved && strings.len() == 1 && string_at[0] == 1 && text[0] == b'$' && self.string_spans_all(&text[1..]) {
            let name = String::from_utf8(strings.pop().unwrap()).map_err(|_| malformed("malformed UTF-8 encoding"))?;
            if name.is_empty() { return Err(malformed("empty identifier")); }
            Atom::Id(name)
        } else if !reserved && strings.is_empty() {
            let word = String::from_utf8_lossy(text).into_owned();
            match word.strip_prefix('$') {
                Some(id) if !id.is_empty() => Atom::Id(id.to_string()),
                Some(_) => Atom::Reserved(word),
                None => Atom::Word(word),
            }
        } else {
            Atom::Reserved(String::from_utf8_lossy(text).into_owned())
        };
        Ok(Some((Tok::Atom(atom), line)))
    }

    /// True when `text` is exactly one string literal: a quote, its body, a closing quote.
    fn string_spans_all(&self, text: &[u8]) -> bool {
        // Re-scan to find where the first string literal ends.
        let mut i = 1;
        while i < text.len() {
            match text[i] {
                b'\\' => i += 2,
                b'"' => return i + 1 == text.len(),
                _ => i += 1,
            }
        }
        false
    }
}

fn hex_value(c: u8) -> u8 {
    match c { b'0'..=b'9' => c - b'0', b'a'..=b'f' => c - b'a' + 10, _ => c - b'A' + 10 }
}

/// Reads a whole source text into its top-level S-expressions.
pub fn read(src: &[u8]) -> Result<Vec<Sexpr>, WatError> {
    if std::str::from_utf8(src).is_err() { return Err(malformed("malformed UTF-8 encoding")); }
    let mut lx = Lexer { src, pos: 0, line: 1, in_annotation: false };
    let mut stack: Vec<(Vec<Sexpr>, u32)> = vec![(Vec::new(), 1)];
    let mut annotation = 0usize;
    loop {
        lx.in_annotation = annotation > 0;
        let Some((tok, line)) = lx.next()? else { break };
        if annotation > 0 {
            match tok {
                Tok::Open | Tok::Annot => annotation += 1,
                Tok::Close => annotation -= 1,
                Tok::Atom(_) => {}
            }
            continue;
        }
        match tok {
            Tok::Annot => annotation = 1,
            Tok::Open => stack.push((Vec::new(), line)),
            Tok::Close => {
                if stack.len() == 1 { return Err(malformed("unexpected token )")); }
                let (items, start) = stack.pop().unwrap();
                stack.last_mut().unwrap().0.push(Sexpr::List(items, start));
            }
            Tok::Atom(atom) => stack.last_mut().unwrap().0.push(Sexpr::Atom(atom, line)),
        }
    }
    if annotation > 0 || stack.len() != 1 { return Err(malformed("unclosed parenthesis")); }
    Ok(stack.pop().unwrap().0)
}
