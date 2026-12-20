//! The CSS a static document keeps: plain style rules, `@media` and `@supports` around them,
//! and declarations that can neither reach for a resource nor move or animate anything outside
//! the document's own box.
//!
//! The text is scanned once, comments removed, and re-emitted rule by rule; anything the scan
//! does not recognise is dropped, never passed through. A declaration is checked on its text with
//! CSS escapes decoded and in lower case, as the CSS parser will read it, so `\75 rl(` is
//! `url(` here too. Cost: linear in the input, plus one copy of each kept declaration.

use std::borrow::Cow;

/// At-rules whose blocks hold rules this module keeps; every other at-rule is dropped whole.
const BLOCK_AT_RULES: [&str; 2] = ["media", "supports"];

/// Value text that names or builds a resource, or runs something.
const FORBIDDEN_VALUE: [&str; 13] = [
    "url(", "image(", "image-set(", "cross-fade(", "element(", "expression(", "paint(", "src(",
    "attr(", "behavior", "-moz-binding", "javascript:", "vbscript:",
];

/// Properties (vendor prefixes removed) that move, animate or hide input from the user, or
/// bind behaviour; each also covers its longhands (`animation-name`, `mask-image`, ...).
const FORBIDDEN_PROPERTY: [&str; 16] = [
    "animation", "transition", "will-change", "filter", "backdrop-filter", "cursor",
    "pointer-events", "clip-path", "mask", "behavior", "binding", "offset", "scroll-timeline",
    "view-timeline", "timeline-scope", "zoom",
];

/// Deepest `@media` / `@supports` nesting kept.
const MAX_NESTING: usize = 8;
/// Longest selector and declaration value kept, in bytes.
const MAX_SELECTOR: usize = 2048;
const MAX_VALUE: usize = 4096;
/// Largest `z-index` kept (either sign).
const MAX_Z_INDEX: i64 = 1000;

/// The kept rules of a style sheet's text. Each declaration dropped for naming a resource adds
/// one to `blocked`, as does each dropped `@import` and `@font-face` that names one.
pub fn sanitize_stylesheet(css: &str, blocked: &mut usize) -> String {
    let clean = strip_comments(css);
    let mut scan = Scan { s: &clean, i: 0 };
    let mut out = String::new();
    scan.rule_list(&mut out, blocked, 0);
    out
}

/// The kept declarations of a `style` attribute (or of one rule's block), `;`-separated.
pub fn sanitize_declarations(text: &str, blocked: &mut usize) -> String {
    let clean = strip_comments(text);
    let mut out = String::new();
    declarations(&clean, &mut out, blocked);
    out
}

/// Text with every comment removed (strings left as they are). An unterminated comment runs
/// to the end, as in CSS.
fn strip_comments(css: &str) -> Cow<'_, str> {
    let mut scan = Scan { s: css, i: 0 };
    let mut out = String::new();
    let mut from = 0;
    while let Some((at, token)) = scan.next_unquoted() {
        if token == b'/' && scan.bytes().get(scan.i) == Some(&b'*') {
            out.push_str(&css[from..at]);
            let body = scan.i + 1;
            scan.i = css[body..].find("*/").map_or(css.len(), |end| body + end + 2);
            from = scan.i;
        }
    }
    if from == 0 { return Cow::Borrowed(css); }
    out.push_str(&css[from..]);
    Cow::Owned(out)
}

/// The index past the string that opens at `start`: past its closing quote, or at the newline
/// or end that cuts it off (a bad string in CSS).
fn string_end(b: &[u8], start: usize) -> usize {
    let quote = b[start];
    let mut i = start + 1;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'\n' | b'\r' | b'\x0c' => return i,
            c if c == quote => return i + 1,
            _ => i += 1,
        }
    }
    b.len()
}

/// CSS escapes decoded: `\` with up to six hex digits (and one following space), or with any
/// other character; a NUL, surrogate or out-of-range code point becomes U+FFFD.
pub(crate) fn decode_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let Some(next) = chars.next() else { break };
        if let Some(mut value) = next.to_digit(16) {
            for _ in 1..6 {
                let Some(digit) = chars.peek().and_then(|c| c.to_digit(16)) else { break };
                value = value * 16 + digit;
                chars.next();
            }
            chars.next_if(|c| c.is_ascii_whitespace());
            out.push(char::from_u32(value).filter(|_| value != 0).unwrap_or('\u{fffd}'));
        } else if next != '\n' {
            out.push(next);
        }
    }
    out
}

fn normalized(text: &str) -> Cow<'_, str> {
    if !text.contains('\\') {
        return if text.bytes().any(|b| b.is_ascii_uppercase()) {
            Cow::Owned(text.to_ascii_lowercase())
        } else {
            Cow::Borrowed(text)
        };
    }
    let mut lower = decode_escapes(text);
    lower.make_ascii_lowercase();
    Cow::Owned(lower)
}

/// A reference to something off this machine.
pub(crate) fn is_remote(lower: &str) -> bool {
    lower.contains("http:") || lower.contains("https:") || lower.contains("//") || lower.contains("ftp:")
}

#[derive(Clone, Copy)]
struct Scan<'a> {
    s: &'a str,
    i: usize,
}

impl Scan<'_> {
    fn bytes(&self) -> &[u8] {
        self.s.as_bytes()
    }

    fn skip_space(&mut self) {
        while self.bytes().get(self.i).is_some_and(|b| b.is_ascii_whitespace()) {
            self.i += 1;
        }
    }

    /// Advance past the next byte outside a string or escape. Delimiters are ASCII.
    fn next_unquoted(&mut self) -> Option<(usize, u8)> {
        let bytes = self.s.as_bytes();
        while let Some(&token) = bytes.get(self.i) {
            let at = self.i;
            match token {
                b'"' | b'\'' => self.i = string_end(bytes, at),
                b'\\' => self.i = (at + 2).min(bytes.len()),
                _ => {
                    self.i += 1;
                    return Some((at, token));
                }
            }
        }
        None
    }

    /// The next rule boundary outside strings, brackets and parentheses.
    fn rule_end(mut self) -> usize {
        let mut depth = 0usize;
        while let Some((at, token)) = self.next_unquoted() {
            match token {
                b'(' | b'[' => depth += 1,
                b')' | b']' => depth = depth.saturating_sub(1),
                b'{' | b'}' | b';' if depth == 0 => return at,
                _ => {}
            }
        }
        self.s.len()
    }

    /// Move past a block and return the index of its closing brace, or the end.
    fn skip_block(&mut self, open: usize) -> usize {
        self.i = open + 1;
        let mut depth = 1usize;
        while let Some((at, token)) = self.next_unquoted() {
            match token {
                b'{' => depth += 1,
                b'}' if depth == 1 => return at,
                b'}' => depth -= 1,
                _ => {}
            }
        }
        self.s.len()
    }

    /// Rules up to the end, or up to the `}` that closes the block they are in.
    fn rule_list(&mut self, out: &mut String, blocked: &mut usize, depth: usize) {
        loop {
            self.skip_space();
            let rest = &self.s[self.i..];
            if rest.is_empty() || (depth > 0 && rest.starts_with('}')) {
                return;
            }
            if let Some(cd) = ["<!--", "-->"].iter().find(|cd| rest.starts_with(**cd)) {
                self.i += cd.len();
            } else if rest.starts_with('}') {
                self.i += 1;
            } else if rest.starts_with('@') {
                self.at_rule(out, blocked, depth);
            } else {
                self.style_rule(out, blocked);
            }
        }
    }

    fn at_rule(&mut self, out: &mut String, blocked: &mut usize, depth: usize) {
        let b = self.bytes();
        let start = self.i + 1;
        let mut end = start;
        while end < b.len() && (b[end].is_ascii_alphanumeric() || matches!(b[end], b'-' | b'_' | b'\\') || b[end] >= 0x80) {
            end += if b[end] == b'\\' { 2 } else { 1 };
        }
        let end = end.min(b.len());
        let name = normalized(&self.s[start..end]);
        self.i = end;
        let stop = self.rule_end();
        let prelude = &self.s[end..stop];
        let lower = normalized(prelude);
        let names_resource = FORBIDDEN_VALUE.iter().any(|f| lower.contains(f)) || is_remote(&lower);
        match self.bytes().get(stop) {
            Some(b'{') if BLOCK_AT_RULES.contains(&name.as_ref()) && depth < MAX_NESTING && !names_resource
                && !prelude.contains(['<', '@']) =>
            {
                let mark = out.len();
                out.push('@');
                out.push_str(&name);
                out.push(' ');
                out.push_str(prelude.trim());
                self.i = stop + 1;
                append_block(out, mark, |out| self.rule_list(out, blocked, depth + 1));
                if self.bytes().get(self.i) == Some(&b'}') {
                    self.i += 1;
                }
            }
            Some(b'{') => {
                let close = self.skip_block(stop);
                let body = normalized(&self.s[stop..close]);
                if names_resource || ((name == "font-face" || name == "import") && (body.contains("url(") || is_remote(&body))) {
                    *blocked += 1;
                }
            }
            Some(b';') | None => {
                if name == "import" || names_resource {
                    *blocked += 1;
                }
                self.i = (stop + 1).min(self.s.len());
            }
            // A closing brace belongs to the enclosing rule list.
            Some(_) => self.i = stop,
        }
    }

    fn style_rule(&mut self, out: &mut String, blocked: &mut usize) {
        let stop = self.rule_end();
        let selector = self.s[self.i..stop].trim();
        match self.bytes().get(stop) {
            Some(b'{') => {
                let close = self.skip_block(stop);
                let body = &self.s[stop + 1..close];
                if !selector_kept(selector) {
                    return;
                }
                let mark = out.len();
                out.push_str(selector);
                append_block(out, mark, |out| declarations(body, out, blocked));
            }
            Some(b';') => self.i = stop + 1,
            _ => self.i = stop,
        }
    }
}

/// Write directly into the stylesheet, rolling back the prelude when nothing is kept.
fn append_block(out: &mut String, mark: usize, emit: impl FnOnce(&mut String)) {
    out.push('{');
    let body = out.len();
    emit(out);
    if out.len() == body {
        out.truncate(mark);
    } else {
        out.push_str("}\n");
    }
}

fn selector_kept(selector: &str) -> bool {
    !selector.is_empty() && selector.len() <= MAX_SELECTOR && !selector.contains(['{', '}', ';', '@', '<'])
}

/// The kept declarations of a block's text into `out`. A nested rule (CSS nesting) is dropped
/// whole.
fn declarations(text: &str, out: &mut String, blocked: &mut usize) {
    let mut scan = Scan { s: text, i: 0 };
    let body = out.len();
    let (mut start, mut depth, mut nested) = (0, 0usize, false);
    while let Some((at, token)) = scan.next_unquoted() {
        match token {
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth = depth.saturating_sub(1),
            b'{' => {
                // A nested rule: everything from the last declaration to its block's end.
                scan.skip_block(at);
                start = scan.i;
                nested = false;
            }
            b'}' if depth == 0 => nested = true,
            b';' if depth == 0 => {
                if !nested { declaration(&text[start..at], out, body, blocked); }
                start = scan.i;
                nested = false;
            }
            _ => {}
        }
    }
    if !nested { declaration(&text[start..], out, body, blocked); }
}

fn declaration(text: &str, out: &mut String, body: usize, blocked: &mut usize) {
    let text = text.trim();
    let Some(colon) = text.find(':') else { return };
    let (name, value) = (text[..colon].trim(), text[colon + 1..].trim());
    if name.is_empty() || value.is_empty() || value.len() > MAX_VALUE
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        || value.contains(['{', '}', ';', '<'])
    {
        return;
    }
    let name = normalized(name);
    let lower = normalized(value);
    if FORBIDDEN_VALUE.iter().any(|f| lower.contains(f)) {
        if lower.contains("url(") || lower.contains("image") || lower.contains("src(") || is_remote(&lower) {
            *blocked += 1;
        }
        return;
    }
    let base = ["-webkit-", "-moz-", "-ms-", "-o-"].iter().find_map(|p| name.strip_prefix(p)).unwrap_or(&name);
    if FORBIDDEN_PROPERTY.iter().any(|p| base == *p || base.strip_prefix(p).is_some_and(|rest| rest.starts_with('-'))) {
        return;
    }
    let bang = lower.rfind('!').filter(|&at| lower[at + 1..].trim() == "important");
    let important = bang.is_some();
    let bare = lower[..bang.unwrap_or(lower.len())].trim();
    let value = match base {
        "position" if matches!(bare, "fixed" | "sticky" | "-webkit-sticky") => Cow::Borrowed("static"),
        "z-index" => match bare.parse::<i64>() {
            Ok(z) => Cow::Owned(z.clamp(-MAX_Z_INDEX, MAX_Z_INDEX).to_string()),
            Err(_) if bare.bytes().all(|b| b.is_ascii_alphabetic() || b == b'-') => Cow::Borrowed(bare),
            Err(_) => return,
        },
        "font-size" => match font_size(bare) {
            Some(size) => size,
            None => return,
        },
        "font" if bare.split(|c: char| c.is_ascii_whitespace() || c == '/').any(|token| absurd_length(token)) => return,
        // The source's own trailing `!important` comes off here and goes back on below.
        _ if important => Cow::Borrowed(value.rsplit_once('!').map_or(value, |(v, _)| v.trim_end())),
        _ => Cow::Borrowed(value),
    };
    if out.len() > body {
        out.push(';');
    }
    out.push_str(&name);
    out.push(':');
    out.push_str(&value);
    if important {
        out.push_str(" !important");
    }
}

/// The caps of a font size per unit: anything larger is held to the cap.
const FONT_SIZE_CAPS: [(&str, f32); 12] = [
    ("px", 160.0), ("pt", 120.0), ("pc", 10.0), ("em", 10.0), ("rem", 10.0), ("ex", 20.0),
    ("ch", 20.0), ("%", 1000.0), ("in", 1.7), ("cm", 4.2), ("mm", 42.0), ("q", 168.0),
];

/// A number and its unit, when `token` is one.
fn length(token: &str) -> Option<(f32, &str)> {
    let digits = token.bytes().take_while(|b| b.is_ascii_digit() || matches!(b, b'.' | b'+' | b'-')).count();
    let (number, unit) = token.split_at(digits);
    Some((number.parse::<f32>().ok().filter(|n| n.is_finite())?, unit))
}

fn absurd_length(token: &str) -> bool {
    let Some((n, unit)) = length(token) else { return false };
    if unit.is_empty() {
        return false;
    }
    match FONT_SIZE_CAPS.iter().find(|(u, _)| *u == unit) {
        Some((_, cap)) => n > *cap || n < 0.0,
        None => true,
    }
}

/// A font size held to its cap, a keyword as it is, `None` for anything else (viewport and
/// container units, `calc()`): the size is then inherited.
fn font_size(bare: &str) -> Option<Cow<'_, str>> {
    if bare.bytes().all(|b| b.is_ascii_alphabetic() || b == b'-') {
        return Some(Cow::Borrowed(bare));
    }
    let (n, unit) = length(bare)?;
    let (_, cap) = FONT_SIZE_CAPS.iter().find(|(u, _)| *u == unit)?;
    (n >= 0.0).then(|| Cow::Owned(format!("{}{unit}", n.min(*cap))))
}
