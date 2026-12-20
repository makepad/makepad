use crate::{ast::*, SplashFrontEnd};

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Word(Word),
    Pipe, And, Or, Semi, Newline, Background,
    Redirect(Port, RedirectMode),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Token {
    pub span: Span,
    pub kind: Kind,
}

pub(crate) fn name_start(c: u8) -> bool {
    c == b'_' || c.is_ascii_alphabetic()
}

pub(crate) fn name(s: &str) -> bool {
    s.as_bytes().first().copied().is_some_and(name_start) &&
        s.bytes().all(|c| name_start(c) || c.is_ascii_digit())
}

fn boundary(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b'|' | b'&' | b';' | b'<' | b'>')
}

struct Scanner<'a> {
    src: &'a str,
    pos: usize,
}

impl Scanner<'_> {
    fn byte(&self) -> u8 {
        self.src.as_bytes().get(self.pos).copied().unwrap_or(0)
    }

    fn rest(&self) -> &str {
        &self.src[self.pos..]
    }

    fn error(&self, msg: &str) -> ParseDiag {
        let n = self.rest().chars().next().map_or(0, char::len_utf8);
        ParseDiag::new(Span::new(self.pos, self.pos + n), msg)
    }

    fn number(&mut self, zero: bool) -> Result<u64, ParseDiag> {
        let start = self.pos;
        while self.byte().is_ascii_digit() { self.pos += 1; }
        let s = &self.src[start..self.pos];
        if s.starts_with('0') && (!zero || s.len() > 1) {
            return Err(self.error("invalid zero or leading zero"));
        }
        s.parse().map_err(|_| self.error("expected an unsigned 64-bit index"))
    }

    fn ident(&mut self) -> String {
        let start = self.pos;
        while name_start(self.byte()) || self.byte().is_ascii_digit() { self.pos += 1; }
        self.src[start..self.pos].into()
    }

    fn dollar(&mut self) -> Result<PartKind, ParseDiag> {
        self.pos += 1;
        if self.byte() == b'(' {
            return Err(self.error("no command substitution, use a separate pipeline or @(expr)"));
        }
        if self.byte() == b'?' {
            self.pos += 1;
            return Ok(PartKind::Ref(Reference { name: "?".into(), selectors: Vec::new() }));
        }
        let braced = self.byte() == b'{';
        if braced { self.pos += 1; }
        let name = match self.byte() {
            b'0'..=b'9' => {
                let n = self.number(false)?;
                if name_start(self.byte()) { return Err(self.error("brace the numeric reference before text")); }
                n.to_string()
            }
            c if name_start(c) => self.ident(),
            _ if braced => return Err(self.error("expected name or block number")),
            _ => return Ok(PartKind::Literal("$".into())),
        };
        let mut selectors = Vec::new();
        loop {
            if self.byte() == b'.' && self.rest().as_bytes().get(1).copied().is_some_and(name_start) {
                self.pos += 1;
                selectors.push(Selector::Field(self.ident()));
            } else if self.byte() == b'[' {
                self.pos += 1;
                selectors.push(Selector::Index(self.number(true)?));
                if self.byte() != b']' { return Err(self.error("expected ]")); }
                self.pos += 1;
            } else {
                break;
            }
        }
        if braced {
            if self.byte() != b'}' { return Err(self.error("expected }")); }
            self.pos += 1;
        }
        Ok(PartKind::Ref(Reference { name, selectors }))
    }

    fn word(&mut self) -> Result<Word, ParseDiag> {
        let start = self.pos;
        let mut parts = Vec::new();
        let mut double = false;
        while self.byte() != 0 && (double || !boundary(self.byte())) {
            let at = self.pos;
            let mut quote = if double { Quote::Double } else { Quote::Bare };
            let kind = match self.byte() {
                b'"' => {
                    self.pos += 1;
                    double = !double;
                    if !double { continue; }
                    quote = Quote::Double;
                    PartKind::Literal(String::new())
                }
                b'\'' if !double => {
                    self.pos += 1;
                    let Some(len) = self.rest().find('\'') else {
                        return Err(ParseDiag::incomplete(Span::new(at, self.src.len()), "missing single quote"));
                    };
                    let text = self.rest()[..len].to_string();
                    self.pos += len + 1;
                    quote = Quote::Single;
                    PartKind::Literal(text)
                }
                b'\\' => {
                    self.pos += 1;
                    let Some(c) = self.rest().chars().next() else {
                        return Err(ParseDiag::incomplete(Span::new(at, self.pos), "trailing escape"));
                    };
                    if self.rest().starts_with("\r\n") || c == '\n' {
                        self.pos += if c == '\r' { 2 } else { 1 };
                        continue;
                    }
                    if double && !matches!(c, '\\' | '"' | '$') {
                        PartKind::Literal("\\".into())
                    } else {
                        self.pos += c.len_utf8();
                        quote = Quote::Escaped;
                        PartKind::Literal(c.to_string())
                    }
                }
                b'$' => self.dollar()?,
                b'(' | b')' | b'{' | b'}' | 96 if !double =>
                    return Err(self.error("quote the literal or use @(expr) for Splash")),
                _ => {
                    // Delimiters are ASCII. Scan whole UTF-8 runs without per-character allocations.
                    while self.byte() != 0 && !matches!(self.byte(), b'"' | b'\\' | b'$') &&
                        (double || (!boundary(self.byte()) && !matches!(self.byte(), b'\'' | b'(' | b')' | b'{' | b'}' | 96))) {
                        self.pos += 1;
                    }
                    PartKind::Literal(self.src[at..self.pos].to_owned())
                }
            };
            parts.push(Part { kind, quote, span: Span::new(at, self.pos) });
        }
        if double {
            return Err(ParseDiag::incomplete(Span::new(start, self.pos), "missing double quote"));
        }
        Ok(Word { span: Span::new(start, self.pos), parts })
    }

    fn op(&mut self) -> Result<Option<Kind>, ParseDiag> {
        let s = self.rest();
        let digits = s.bytes().take_while(u8::is_ascii_digit).count();
        let fd = &s[..digits];
        let op = &s[digits..];
        if op.starts_with(['<', '>']) {
            let port = match (fd, op.starts_with('<')) {
                ("", true) => Port::In,
                ("" | "1", false) => Port::Out,
                ("2", false) => Port::Err,
                _ => return Err(self.error("unsupported file descriptor")),
            };
            let (len, mode) = if op.starts_with(">>") { (2, RedirectMode::Append) }
                else if op.starts_with(">|") { (2, RedirectMode::Replace) }
                else if port == Port::In { (1, RedirectMode::Read) }
                else { (1, RedirectMode::Exclusive) };
            if op[len..].starts_with(['&', '<', '>', '|']) {
                return Err(self.error("unsupported descriptor or redirect combination"));
            }
            self.pos += digits + len;
            return Ok(Some(Kind::Redirect(port, mode)));
        }
        let (len, kind) = if s.starts_with("&&") { (2, Kind::And) }
            else if s.starts_with("||") { (2, Kind::Or) }
            else if s.starts_with("\r\n") { (2, Kind::Newline) }
            else {
                match self.byte() {
                    b'\r' => return Err(self.error("unexpected carriage return")),
                    b'\n' => (1, Kind::Newline),
                    b'|' if !s.starts_with("|&") => (1, Kind::Pipe),
                    b';' if !s.starts_with(";;") => (1, Kind::Semi),
                    b'&' if self.pos > 0 && matches!(self.src.as_bytes()[self.pos - 1], b' ' | b'\t')
                        && !s.starts_with("&>") => (1, Kind::Background),
                    b'&' | b'|' | b';' => return Err(self.error("unsupported operator, quote literal & in URLs")),
                    _ => return Ok(None),
                }
            };
        self.pos += len;
        Ok(Some(kind))
    }
}

pub fn lex(src: &str, engine: Option<&dyn SplashFrontEnd>) -> Result<Vec<Token>, ParseDiag> {
    if let Some(i) = src.find('\0') { return Err(ParseDiag::new(Span::new(i, i + 1), "NUL in source")); }
    let mut scan = Scanner { src, pos: 0 };
    let mut tokens = Vec::new();
    while scan.pos < src.len() {
        let start = scan.pos;
        if matches!(scan.byte(), b' ' | b'\t') { scan.pos += 1; continue; }
        if scan.byte() == b'#' {
            scan.pos += scan.rest().find(['\r', '\n']).unwrap_or(scan.rest().len());
            continue;
        }
        let kind = if scan.rest().starts_with("@(") {
            let front = engine.ok_or_else(|| scan.error("Splash adapter required"))?;
            let end = front.scan_island(src, start + 1)?;
            if end <= start + 2 || end > src.len() || src.as_bytes()[end - 1] != b')' {
                return Err(scan.error("invalid Splash island boundary"));
            }
            scan.pos = end;
            if scan.byte() != 0 && !boundary(scan.byte()) { return Err(scan.error("island must stand alone")); }
            let inner = Span::new(start + 2, end - 1);
            if src[inner.start..inner.end].trim().is_empty() {
                return Err(ParseDiag::new(inner, "empty Splash expression"));
            }
            let kind = PartKind::Island(front.check_expression(src, inner)?);
            let span = Span::new(start, end);
            Kind::Word(Word { span, parts: vec![Part { span, quote: Quote::Bare, kind }] })
        } else if let Some(op) = scan.op()? {
            op
        } else {
            let word = scan.word()?;
            if word.parts.is_empty() { continue; }
            Kind::Word(word)
        };
        tokens.push(Token { span: Span::new(start, scan.pos), kind });
    }
    Ok(tokens)
}
