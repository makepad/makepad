#![forbid(unsafe_code)]

//! Preprocessing tokens for GLSL ES: line splicing, comment removal and the split of a source
//! into logical lines, each token keeping the physical line it starts on.

use std::rc::Rc;

use makepad_web_types::GpuError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PpKind {
    Ident,
    Number,
    Punct,
    /// A character outside the GLSL token set (`$`, `"`, `\`, non-ASCII): legal only where
    /// the preprocessor drops it.
    Other,
}

#[derive(Clone, Debug)]
pub(super) struct PpTok {
    pub(super) kind: PpKind,
    pub(super) text: Rc<str>,
    pub(super) line: u32,
    /// Whitespace or a comment came before this token.
    pub(super) ws: bool,
    /// An identifier that named a macro while that macro was being expanded: never expanded.
    pub(super) noexp: bool,
}

impl PpTok {
    pub(super) fn new(kind: PpKind, text: &str, line: u32, ws: bool) -> Self {
        Self { kind, text: Rc::from(text), line, ws, noexp: false }
    }

    pub(super) fn is_punct(&self, p: &str) -> bool {
        self.kind == PpKind::Punct && &*self.text == p
    }

    pub(super) fn is_ident(&self) -> bool {
        self.kind == PpKind::Ident
    }
}

/// One logical source line: a directive (its tokens after `#`) or plain text.
#[derive(Clone, Debug)]
pub(super) struct PpLine {
    pub(super) toks: Vec<PpTok>,
    pub(super) directive: bool,
    pub(super) line: u32,
}

pub(super) fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

pub(super) fn is_ident_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

const PUNCT3: [&str; 2] = ["<<=", ">>="];
const PUNCT2: [&str; 20] = [
    "++", "--", "<<", ">>", "<=", ">=", "==", "!=", "&&", "||", "^^", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=", "##",
];
const PUNCT1: &[u8] = b"(){}[];,.?:+-*/%!~&|^<>=#";

/// Byte cursor over the source that hides `\`-newline splices and carriage returns.
struct Cursor<'a> {
    b: &'a [u8],
    i: usize,
    line: u32,
}

impl Cursor<'_> {
    fn skip_hidden(&mut self) {
        loop {
            match (self.b.get(self.i), self.b.get(self.i + 1), self.b.get(self.i + 2)) {
                (Some(b'\\'), Some(b'\n'), _) => {
                    self.i += 2;
                    self.line += 1;
                }
                (Some(b'\\'), Some(b'\r'), Some(b'\n')) => {
                    self.i += 3;
                    self.line += 1;
                }
                (Some(b'\r'), _, _) => self.i += 1,
                _ => return,
            }
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_hidden();
        self.b.get(self.i).copied()
    }

    fn peek2(&mut self) -> Option<u8> {
        self.skip_hidden();
        let (i, line) = (self.i, self.line);
        self.i += 1;
        let next = self.peek();
        self.i = i;
        self.line = line;
        next
    }

    fn bump(&mut self) -> Option<u8> {
        let c = self.peek()?;
        self.i += 1;
        Some(c)
    }
}

/// Splits `src` into logical lines of preprocessing tokens. A block comment that spans lines
/// does not end the logical line it sits in.
pub(super) fn pp_lines(src: &str, max_bytes: usize) -> Result<Vec<PpLine>, GpuError> {
    let mut c = Cursor { b: src.as_bytes(), i: 0, line: 1 };
    let mut lines = Vec::new();
    let mut cur: Vec<PpTok> = Vec::new();
    let mut ws = false;
    let mut budget = max_bytes;
    let mut text = String::new();
    while let Some(ch) = c.peek() {
        let line = c.line;
        match ch {
            b'\n' => {
                c.bump();
                c.line += 1;
                flush_line(&mut lines, &mut cur);
                ws = false;
                continue;
            }
            b' ' | b'\t' | 0x0b | 0x0c => {
                c.bump();
                ws = true;
                continue;
            }
            b'/' if c.peek2() == Some(b'/') => {
                while c.peek().is_some_and(|x| x != b'\n') {
                    c.bump();
                }
                ws = true;
                continue;
            }
            b'/' if c.peek2() == Some(b'*') => {
                c.bump();
                c.bump();
                loop {
                    match c.bump() {
                        None => return Err(GpuError::ShaderCompile("unterminated /* block comment".into())),
                        Some(b'\n') => c.line += 1,
                        Some(b'*') if c.peek() == Some(b'/') => {
                            c.bump();
                            break;
                        }
                        Some(_) => {}
                    }
                }
                ws = true;
                continue;
            }
            _ => {}
        }
        text.clear();
        let kind = if is_ident_start(ch) {
            while let Some(x) = c.peek().filter(|x| is_ident_cont(*x)) {
                text.push(x as char);
                c.bump();
            }
            PpKind::Ident
        } else if ch.is_ascii_digit() || (ch == b'.' && c.peek2().is_some_and(|x| x.is_ascii_digit())) {
            while let Some(x) = c.peek().filter(|x| is_ident_cont(*x) || *x == b'.') {
                text.push(x as char);
                c.bump();
                let hex = text.len() > 1 && (text.starts_with("0x") || text.starts_with("0X"));
                if matches!(x, b'e' | b'E') && !hex && matches!(c.peek(), Some(b'+' | b'-')) && c.peek2().is_some_and(|d| d.is_ascii_digit()) {
                    text.push(c.bump().unwrap_or(b'+') as char);
                }
            }
            PpKind::Number
        } else if PUNCT1.contains(&ch) {
            c.bump();
            text.push(ch as char);
            for _ in 0..2 {
                let Some(next) = c.peek() else { break };
                text.push(next as char);
                if PUNCT2.contains(&text.as_str()) || PUNCT3.contains(&text.as_str()) {
                    c.bump();
                } else {
                    text.pop();
                    break;
                }
            }
            PpKind::Punct
        } else {
            // One whole character, whatever its UTF-8 length.
            let start = c.i;
            c.i += 1;
            while c.b.get(c.i).is_some_and(|x| x & 0xc0 == 0x80) {
                c.i += 1;
            }
            text.push_str(&String::from_utf8_lossy(&c.b[start..c.i]));
            PpKind::Other
        };
        if text.len() > budget {
            return Err(GpuError::ShaderCompile("GLSL source exceeds preprocessed byte limit".into()));
        }
        budget -= text.len();
        cur.push(PpTok::new(kind, &text, line, ws));
        ws = false;
    }
    flush_line(&mut lines, &mut cur);
    Ok(lines)
}

fn flush_line(lines: &mut Vec<PpLine>, cur: &mut Vec<PpTok>) {
    let Some(first) = cur.first() else { return };
    let line = first.line;
    let directive = first.is_punct("#");
    let mut toks = std::mem::take(cur);
    if directive {
        toks.remove(0);
    }
    lines.push(PpLine { toks, directive, line });
}

/// Joins tokens back into source text, one output line per source line so later diagnostics
/// keep their line numbers.
pub(super) fn write_tokens(toks: &[PpTok], out: &mut String, cur_line: &mut u32) {
    for t in toks {
        let mut fresh_line = out.is_empty();
        while *cur_line < t.line {
            out.push('\n');
            *cur_line += 1;
            fresh_line = true;
        }
        if !fresh_line && (t.ws || glues(out.as_bytes().last().copied(), t.text.as_bytes()[0])) {
            out.push(' ');
        }
        out.push_str(&t.text);
    }
}

/// Whether writing `next` right after `prev` would lex as one longer token.
fn glues(prev: Option<u8>, next: u8) -> bool {
    let Some(prev) = prev else { return false };
    let word = |b: u8| is_ident_cont(b) || b == b'.';
    (word(prev) && word(next)) || (b"+-<>=!&|^*/%#".contains(&prev) && b"+-<>=&|^*/#".contains(&next))
}
