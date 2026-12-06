//! The HTML tokenizer of the WHATWG HTML standard (section 13.2.5).
//!
//! The state machine takes one input character per step, so it stops cleanly
//! wherever the input ends and carries on when more arrives. The few places
//! that look ahead (`<!--`, `DOCTYPE`, `[CDATA[`, `PUBLIC`/`SYSTEM`, character
//! references) wait until enough input is there to decide.
//!
//! Character tokens leave as runs: a run of whitespace, a run of other
//! characters, or a single NUL, which is what tree construction tells apart.

use std::collections::VecDeque;

use crate::entities::{c1_replacement, match_entity_prefix, MAX_ENTITY_NAME_LEN};

/// A start or end tag token.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tag {
    pub name: String,
    /// In source order, without duplicates (the first of a name wins).
    pub attrs: Vec<(String, String)>,
    pub self_closing: bool,
}

impl Tag {
    pub fn named(name: &str) -> Tag {
        Tag { name: name.to_string(), attrs: Vec::new(), self_closing: false }
    }

    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }
}

/// A DOCTYPE token.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Doctype {
    pub name: Option<String>,
    pub public_id: Option<String>,
    pub system_id: Option<String>,
    pub force_quirks: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Token {
    Doctype(Doctype),
    StartTag(Tag),
    EndTag(Tag),
    Comment(String),
    /// A run of tab, line feed, form feed, carriage return and space.
    Whitespace(String),
    /// A run of characters that are neither whitespace nor NUL.
    Text(String),
    /// One U+0000 from the data state or a CDATA section.
    Null,
    Eof,
}

/// The raw-text flavours that share the "less-than sign", "end tag open" and
/// "end tag name" states.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Raw {
    Rcdata,
    Rawtext,
    ScriptData,
    ScriptDataEscaped,
}

/// Tokenizer states, named after the standard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Data,
    Rcdata,
    Rawtext,
    ScriptData,
    Plaintext,
    TagOpen,
    EndTagOpen,
    TagName,
    RawLessThan(Raw),
    RawEndTagOpen(Raw),
    RawEndTagName(Raw),
    ScriptDataEscapeStart,
    ScriptDataEscapeStartDash,
    ScriptDataEscaped,
    ScriptDataEscapedDash,
    ScriptDataEscapedDashDash,
    ScriptDataDoubleEscapeStart,
    ScriptDataDoubleEscaped,
    ScriptDataDoubleEscapedDash,
    ScriptDataDoubleEscapedDashDash,
    ScriptDataDoubleEscapedLessThan,
    ScriptDataDoubleEscapeEnd,
    BeforeAttributeName,
    AttributeName,
    AfterAttributeName,
    BeforeAttributeValue,
    AttributeValueDouble,
    AttributeValueSingle,
    AttributeValueUnquoted,
    AfterAttributeValueQuoted,
    SelfClosingStartTag,
    BogusComment,
    MarkupDeclarationOpen,
    CommentStart,
    CommentStartDash,
    Comment,
    CommentLessThan,
    CommentLessThanBang,
    CommentLessThanBangDash,
    CommentLessThanBangDashDash,
    CommentEndDash,
    CommentEnd,
    CommentEndBang,
    Doctype,
    BeforeDoctypeName,
    DoctypeName,
    AfterDoctypeName,
    AfterDoctypePublicKeyword,
    BeforeDoctypePublicId,
    DoctypePublicIdDouble,
    DoctypePublicIdSingle,
    AfterDoctypePublicId,
    BetweenDoctypePublicAndSystem,
    AfterDoctypeSystemKeyword,
    BeforeDoctypeSystemId,
    DoctypeSystemIdDouble,
    DoctypeSystemIdSingle,
    AfterDoctypeSystemId,
    BogusDoctype,
    CdataSection,
    CdataSectionBracket,
    CdataSectionEnd,
}

enum CharRef {
    /// More input is needed to decide.
    Stall,
    /// The `&` stands for itself.
    Literal,
    Named(&'static str),
    Numeric(char),
}

fn is_ws(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\x0C' | ' ')
}

/// The character a numeric reference stands for.
fn numeric_reference(code: u32) -> char {
    match code {
        0 | 0xD800..=0xDFFF => '\u{FFFD}',
        0x80..=0x9F => c1_replacement(code).or(char::from_u32(code)).unwrap_or('\u{FFFD}'),
        _ => char::from_u32(code).unwrap_or('\u{FFFD}'),
    }
}

/// The tokenizer: an input stream and the state machine over it.
#[derive(Debug)]
pub struct Tokenizer {
    input: Vec<char>,
    pos: usize,
    /// No more input will be fed.
    eof: bool,
    /// The last fed character was a CR (already turned into LF).
    pending_cr: bool,
    /// Where `document.write` text goes, one entry per running script.
    insertion_points: Vec<usize>,
    /// Stop at the innermost insertion point instead of the input's end.
    limited: bool,
    state: State,
    queue: VecDeque<Token>,
    run: String,
    run_is_ws: bool,
    tag: Tag,
    tag_is_end: bool,
    attr: Option<(String, String)>,
    comment: String,
    doctype: Doctype,
    temp: String,
    last_start_tag: String,
    /// Set by tree construction: the adjusted current node is not HTML.
    cdata_allowed: bool,
    eof_emitted: bool,
}

impl Default for Tokenizer {
    fn default() -> Self {
        Self::new()
    }
}

impl Tokenizer {
    pub fn new() -> Tokenizer {
        Tokenizer {
            input: Vec::new(),
            pos: 0,
            eof: false,
            pending_cr: false,
            insertion_points: Vec::new(),
            limited: false,
            state: State::Data,
            queue: VecDeque::new(),
            run: String::new(),
            run_is_ws: false,
            tag: Tag::default(),
            tag_is_end: false,
            attr: None,
            comment: String::new(),
            doctype: Doctype::default(),
            temp: String::new(),
            last_start_tag: String::new(),
            cdata_allowed: false,
            eof_emitted: false,
        }
    }

    // ----- input stream -----

    /// Appends input. CR and CR LF become LF, also across two calls.
    pub fn feed(&mut self, chunk: &str) {
        // Drop the consumed part once it dominates the buffer. Insertion
        // points are offsets into it, so it stays while a script runs.
        if self.insertion_points.is_empty() && self.pos > 4096 && self.pos * 2 > self.input.len() {
            self.input.drain(..self.pos);
            self.pos = 0;
        }
        self.input.reserve(chunk.len());
        for c in chunk.chars() {
            match c {
                '\r' => {
                    self.input.push('\n');
                    self.pending_cr = true;
                }
                '\n' if self.pending_cr => self.pending_cr = false,
                c => {
                    self.input.push(c);
                    self.pending_cr = false;
                }
            }
        }
    }

    /// Declares the end of the input.
    pub fn set_eof(&mut self) {
        self.eof = true;
    }

    /// Inserts text at the insertion point of the running script, or at the
    /// current position when no script runs. Later calls insert after earlier
    /// ones, as `document.write` does.
    pub fn insert_at_cursor(&mut self, text: &str) {
        let mut chars: Vec<char> = Vec::with_capacity(text.len());
        let mut cr = false;
        for c in text.chars() {
            match c {
                '\r' => {
                    chars.push('\n');
                    cr = true;
                }
                '\n' if cr => cr = false,
                c => {
                    chars.push(c);
                    cr = false;
                }
            }
        }
        let at = self.insertion_points.last().copied().unwrap_or(self.pos).min(self.input.len());
        let len = chars.len();
        self.input.splice(at..at, chars);
        // Every outer insertion point lies at or after the innermost one.
        for point in &mut self.insertion_points {
            *point += len;
        }
    }

    /// Marks the current position as the insertion point of a script that is
    /// about to run.
    pub fn push_insertion_point(&mut self) {
        self.insertion_points.push(self.pos);
    }

    pub fn pop_insertion_point(&mut self) {
        self.insertion_points.pop();
    }

    pub fn clear_insertion_points(&mut self) {
        self.insertion_points.clear();
    }

    /// While set, tokenizing stops at the innermost insertion point.
    pub fn set_limited(&mut self, limited: bool) {
        self.limited = limited;
    }

    fn is_limited(&self) -> bool {
        self.limited && !self.insertion_points.is_empty()
    }

    /// One past the last character the tokenizer may take now.
    fn end(&self) -> usize {
        match self.insertion_points.last() {
            Some(&point) if self.limited => point.min(self.input.len()),
            _ => self.input.len(),
        }
    }

    /// True when the characters up to `end()` are all there will ever be.
    fn closed(&self) -> bool {
        self.eof && !self.is_limited()
    }

    // ----- tree construction's controls -----

    pub fn set_state(&mut self, state: State) {
        self.state = state;
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn set_cdata_allowed(&mut self, allowed: bool) {
        self.cdata_allowed = allowed;
    }

    /// The next token, or `None` when more input is needed (or after EOF).
    pub fn next_token(&mut self) -> Option<Token> {
        loop {
            if let Some(token) = self.queue.pop_front() {
                return Some(token);
            }
            if self.eof_emitted {
                return None;
            }
            if !self.step() {
                // Waiting for input: hand out the text collected so far.
                self.flush_run();
                return self.queue.pop_front();
            }
        }
    }

    // ----- emitting -----

    fn flush_run(&mut self) {
        if self.run.is_empty() {
            return;
        }
        let run = std::mem::take(&mut self.run);
        self.queue.push_back(if self.run_is_ws { Token::Whitespace(run) } else { Token::Text(run) });
    }

    fn emit_char(&mut self, c: char) {
        if c == '\0' {
            self.flush_run();
            self.queue.push_back(Token::Null);
            return;
        }
        let ws = is_ws(c) || c == '\r';
        if ws != self.run_is_ws {
            self.flush_run();
            self.run_is_ws = ws;
        }
        self.run.push(c);
    }

    fn emit_str(&mut self, s: &str) {
        for c in s.chars() {
            self.emit_char(c);
        }
    }

    /// Emits `first` and the plain characters after it, up to one `stop`
    /// accepts. The bulk of a document's text passes through this loop.
    fn emit_text(&mut self, first: char, stop: fn(char) -> bool) {
        self.emit_char(first);
        let end = self.end();
        while self.pos < end {
            let c = self.input[self.pos];
            if stop(c) {
                break;
            }
            self.pos += 1;
            self.emit_char(c);
        }
    }

    fn emit(&mut self, token: Token) {
        self.flush_run();
        self.queue.push_back(token);
    }

    fn emit_eof(&mut self) {
        self.emit(Token::Eof);
        self.eof_emitted = true;
    }

    fn emit_comment(&mut self) {
        let comment = std::mem::take(&mut self.comment);
        self.emit(Token::Comment(comment));
    }

    fn emit_doctype(&mut self) {
        let doctype = std::mem::take(&mut self.doctype);
        self.emit(Token::Doctype(doctype));
    }

    fn start_tag(&mut self, end: bool) {
        self.tag = Tag::default();
        self.tag_is_end = end;
        self.attr = None;
    }

    fn start_attr(&mut self) {
        self.finish_attr();
        self.attr = Some((String::new(), String::new()));
    }

    fn finish_attr(&mut self) {
        if let Some((name, value)) = self.attr.take() {
            if !self.tag.attrs.iter().any(|(n, _)| *n == name) {
                self.tag.attrs.push((name, value));
            }
        }
    }

    fn attr_name_push(&mut self, c: char) {
        if let Some((name, _)) = &mut self.attr {
            name.push(c);
        }
    }

    fn attr_value_push(&mut self, c: char) {
        if let Some((_, value)) = &mut self.attr {
            value.push(c);
        }
    }

    fn emit_tag(&mut self) {
        self.finish_attr();
        let mut tag = std::mem::take(&mut self.tag);
        if self.tag_is_end {
            // An end tag carries neither attributes nor a self-closing flag.
            tag.attrs.clear();
            tag.self_closing = false;
            self.emit(Token::EndTag(tag));
        } else {
            self.last_start_tag.clear();
            self.last_start_tag.push_str(&tag.name);
            self.emit(Token::StartTag(tag));
        }
    }

    fn appropriate_end_tag(&self) -> bool {
        self.tag_is_end && !self.last_start_tag.is_empty() && self.tag.name == self.last_start_tag
    }

    fn raw_state(raw: Raw) -> State {
        match raw {
            Raw::Rcdata => State::Rcdata,
            Raw::Rawtext => State::Rawtext,
            Raw::ScriptData => State::ScriptData,
            Raw::ScriptDataEscaped => State::ScriptDataEscaped,
        }
    }

    // ----- look-ahead helpers -----

    /// Compares the input at the current position with `word`. `None` means
    /// the input ends inside a possible match and more may come.
    fn lookahead(&self, word: &str, ignore_case: bool) -> Option<bool> {
        let rest = &self.input[self.pos..self.end()];
        for (i, w) in word.chars().enumerate() {
            match rest.get(i) {
                Some(&c) => {
                    let same = if ignore_case { c.eq_ignore_ascii_case(&w) } else { c == w };
                    if !same {
                        return Some(false);
                    }
                }
                None => return if self.closed() { Some(false) } else { None },
            }
        }
        Some(true)
    }

    /// Decides what the `&` just consumed stands for, and consumes the rest
    /// of a reference.
    fn char_ref(&mut self, in_attr: bool) -> CharRef {
        let rest = &self.input[self.pos..self.end()];
        let closed = self.closed();
        match rest.first() {
            None => {
                if closed {
                    CharRef::Literal
                } else {
                    CharRef::Stall
                }
            }
            Some('#') => {
                let hex = matches!(rest.get(1), Some('x' | 'X'));
                let start = if hex { 2 } else { 1 };
                let radix = if hex { 16 } else { 10 };
                let mut i = start;
                let mut code: u32 = 0;
                while let Some(digit) = rest.get(i).and_then(|c| c.to_digit(radix)) {
                    code = code.saturating_mul(radix).saturating_add(digit);
                    i += 1;
                }
                if i == rest.len() && !closed {
                    return CharRef::Stall;
                }
                if i == start {
                    return CharRef::Literal;
                }
                if rest.get(i) == Some(&';') {
                    i += 1;
                }
                self.pos += i;
                CharRef::Numeric(numeric_reference(code))
            }
            Some(c) if c.is_ascii_alphanumeric() => {
                let mut run = 0;
                while run < rest.len() && run <= MAX_ENTITY_NAME_LEN && rest[run].is_ascii_alphanumeric() {
                    run += 1;
                }
                if run == rest.len() && run <= MAX_ENTITY_NAME_LEN && !closed {
                    return CharRef::Stall;
                }
                let Some((len, value)) = match_entity_prefix(rest) else {
                    return CharRef::Literal;
                };
                if in_attr && rest[len - 1] != ';' {
                    // A legacy name directly before `=` or an alphanumeric is
                    // text in an attribute (`?a=1&copy=2`).
                    if let Some(next) = rest.get(len) {
                        if *next == '=' || next.is_ascii_alphanumeric() {
                            return CharRef::Literal;
                        }
                    }
                }
                self.pos += len;
                CharRef::Named(value)
            }
            Some(_) => CharRef::Literal,
        }
    }

    /// A character reference in data or RCDATA. Returns `false` to wait.
    fn char_ref_in_text(&mut self) -> bool {
        match self.char_ref(false) {
            CharRef::Stall => {
                self.pos -= 1;
                return false;
            }
            CharRef::Literal => self.emit_char('&'),
            CharRef::Named(value) => self.emit_str(value),
            CharRef::Numeric(c) => self.emit_char(c),
        }
        true
    }

    /// A character reference in an attribute value. Returns `false` to wait.
    fn char_ref_in_attr(&mut self) -> bool {
        match self.char_ref(true) {
            CharRef::Stall => {
                self.pos -= 1;
                return false;
            }
            CharRef::Literal => self.attr_value_push('&'),
            CharRef::Named(value) => {
                if let Some((_, v)) = &mut self.attr {
                    v.push_str(value);
                }
            }
            CharRef::Numeric(c) => self.attr_value_push(c),
        }
        true
    }

    fn markup_declaration_open(&mut self) -> bool {
        match self.lookahead("--", false) {
            None => return false,
            Some(true) => {
                self.pos += 2;
                self.comment.clear();
                self.state = State::CommentStart;
                return true;
            }
            Some(false) => {}
        }
        match self.lookahead("DOCTYPE", true) {
            None => return false,
            Some(true) => {
                self.pos += 7;
                self.state = State::Doctype;
                return true;
            }
            Some(false) => {}
        }
        match self.lookahead("[CDATA[", false) {
            None => return false,
            Some(true) => {
                self.pos += 7;
                if self.cdata_allowed {
                    self.state = State::CdataSection;
                } else {
                    self.comment.clear();
                    self.comment.push_str("[CDATA[");
                    self.state = State::BogusComment;
                }
                return true;
            }
            Some(false) => {}
        }
        self.comment.clear();
        self.state = State::BogusComment;
        true
    }

    // ----- the state machine -----

    /// Runs one state on one input character. Returns `false` when it has to
    /// wait for more input.
    fn step(&mut self) -> bool {
        use State as S;
        if self.state == S::MarkupDeclarationOpen {
            return self.markup_declaration_open();
        }
        let c: Option<char> = if self.pos < self.end() {
            let c = self.input[self.pos];
            self.pos += 1;
            Some(c)
        } else if self.closed() {
            None
        } else {
            return false;
        };
        // Puts the character back and continues in another state.
        macro_rules! reconsume {
            ($state:expr) => {{
                if c.is_some() {
                    self.pos -= 1;
                }
                self.state = $state;
            }};
        }
        match self.state {
            S::Data => match c {
                Some('&') => return self.char_ref_in_text(),
                Some('<') => self.state = S::TagOpen,
                Some(c) => self.emit_text(c, |c| matches!(c, '&' | '<' | '\0')),
                None => self.emit_eof(),
            },
            S::Rcdata => match c {
                Some('&') => return self.char_ref_in_text(),
                Some('<') => self.state = S::RawLessThan(Raw::Rcdata),
                Some('\0') => self.emit_char('\u{FFFD}'),
                Some(c) => self.emit_text(c, |c| matches!(c, '&' | '<' | '\0')),
                None => self.emit_eof(),
            },
            S::Rawtext => match c {
                Some('<') => self.state = S::RawLessThan(Raw::Rawtext),
                Some('\0') => self.emit_char('\u{FFFD}'),
                Some(c) => self.emit_text(c, |c| matches!(c, '<' | '\0')),
                None => self.emit_eof(),
            },
            S::ScriptData => match c {
                Some('<') => self.state = S::RawLessThan(Raw::ScriptData),
                Some('\0') => self.emit_char('\u{FFFD}'),
                Some(c) => self.emit_text(c, |c| matches!(c, '<' | '\0')),
                None => self.emit_eof(),
            },
            S::Plaintext => match c {
                Some('\0') => self.emit_char('\u{FFFD}'),
                Some(c) => self.emit_text(c, |c| c == '\0'),
                None => self.emit_eof(),
            },
            S::TagOpen => match c {
                Some('!') => self.state = S::MarkupDeclarationOpen,
                Some('/') => self.state = S::EndTagOpen,
                Some(c) if c.is_ascii_alphabetic() => {
                    self.start_tag(false);
                    reconsume!(S::TagName);
                }
                Some('?') => {
                    self.comment.clear();
                    reconsume!(S::BogusComment);
                }
                None => {
                    self.emit_char('<');
                    self.emit_eof();
                }
                Some(_) => {
                    self.emit_char('<');
                    reconsume!(S::Data);
                }
            },
            S::EndTagOpen => match c {
                Some(c) if c.is_ascii_alphabetic() => {
                    self.start_tag(true);
                    reconsume!(S::TagName);
                }
                Some('>') => self.state = S::Data,
                None => {
                    self.emit_str("</");
                    self.emit_eof();
                }
                Some(_) => {
                    self.comment.clear();
                    reconsume!(S::BogusComment);
                }
            },
            S::TagName => match c {
                Some(c) if is_ws(c) => self.state = S::BeforeAttributeName,
                Some('/') => self.state = S::SelfClosingStartTag,
                Some('>') => {
                    self.state = S::Data;
                    self.emit_tag();
                }
                Some('\0') => self.tag.name.push('\u{FFFD}'),
                Some(c) => self.tag.name.push(c.to_ascii_lowercase()),
                None => self.emit_eof(),
            },
            S::RawLessThan(raw) => match (raw, c) {
                (_, Some('/')) => {
                    self.temp.clear();
                    self.state = S::RawEndTagOpen(raw);
                }
                (Raw::ScriptData, Some('!')) => {
                    self.state = S::ScriptDataEscapeStart;
                    self.emit_str("<!");
                }
                (Raw::ScriptDataEscaped, Some(ch)) if ch.is_ascii_alphabetic() => {
                    self.temp.clear();
                    self.emit_char('<');
                    reconsume!(S::ScriptDataDoubleEscapeStart);
                }
                _ => {
                    self.emit_char('<');
                    reconsume!(Self::raw_state(raw));
                }
            },
            S::RawEndTagOpen(raw) => match c {
                Some(ch) if ch.is_ascii_alphabetic() => {
                    self.start_tag(true);
                    reconsume!(S::RawEndTagName(raw));
                }
                _ => {
                    self.emit_str("</");
                    reconsume!(Self::raw_state(raw));
                }
            },
            S::RawEndTagName(raw) => {
                let appropriate = self.appropriate_end_tag();
                match c {
                    Some(ch) if is_ws(ch) && appropriate => self.state = S::BeforeAttributeName,
                    Some('/') if appropriate => self.state = S::SelfClosingStartTag,
                    Some('>') if appropriate => {
                        self.state = S::Data;
                        self.emit_tag();
                    }
                    Some(ch) if ch.is_ascii_alphabetic() => {
                        self.tag.name.push(ch.to_ascii_lowercase());
                        self.temp.push(ch);
                    }
                    _ => {
                        self.emit_str("</");
                        let temp = std::mem::take(&mut self.temp);
                        self.emit_str(&temp);
                        reconsume!(Self::raw_state(raw));
                    }
                }
            }
            S::ScriptDataEscapeStart => match c {
                Some('-') => {
                    self.state = S::ScriptDataEscapeStartDash;
                    self.emit_char('-');
                }
                _ => reconsume!(S::ScriptData),
            },
            S::ScriptDataEscapeStartDash => match c {
                Some('-') => {
                    self.state = S::ScriptDataEscapedDashDash;
                    self.emit_char('-');
                }
                _ => reconsume!(S::ScriptData),
            },
            S::ScriptDataEscaped => match c {
                Some('-') => {
                    self.state = S::ScriptDataEscapedDash;
                    self.emit_char('-');
                }
                Some('<') => self.state = S::RawLessThan(Raw::ScriptDataEscaped),
                Some('\0') => self.emit_char('\u{FFFD}'),
                Some(c) => self.emit_text(c, |c| matches!(c, '-' | '<' | '\0')),
                None => self.emit_eof(),
            },
            S::ScriptDataEscapedDash => match c {
                Some('-') => {
                    self.state = S::ScriptDataEscapedDashDash;
                    self.emit_char('-');
                }
                Some('<') => self.state = S::RawLessThan(Raw::ScriptDataEscaped),
                Some('\0') => {
                    self.state = S::ScriptDataEscaped;
                    self.emit_char('\u{FFFD}');
                }
                Some(c) => {
                    self.state = S::ScriptDataEscaped;
                    self.emit_char(c);
                }
                None => self.emit_eof(),
            },
            S::ScriptDataEscapedDashDash => match c {
                Some('-') => self.emit_char('-'),
                Some('<') => self.state = S::RawLessThan(Raw::ScriptDataEscaped),
                Some('>') => {
                    self.state = S::ScriptData;
                    self.emit_char('>');
                }
                Some('\0') => {
                    self.state = S::ScriptDataEscaped;
                    self.emit_char('\u{FFFD}');
                }
                Some(c) => {
                    self.state = S::ScriptDataEscaped;
                    self.emit_char(c);
                }
                None => self.emit_eof(),
            },
            S::ScriptDataDoubleEscapeStart | S::ScriptDataDoubleEscapeEnd => {
                let start = self.state == S::ScriptDataDoubleEscapeStart;
                match c {
                    Some(ch) if is_ws(ch) || ch == '/' || ch == '>' => {
                        let script = self.temp == "script";
                        self.state = if script == start {
                            S::ScriptDataDoubleEscaped
                        } else {
                            S::ScriptDataEscaped
                        };
                        self.emit_char(ch);
                    }
                    Some(ch) if ch.is_ascii_alphabetic() => {
                        self.temp.push(ch.to_ascii_lowercase());
                        self.emit_char(ch);
                    }
                    _ => {
                        if start {
                            reconsume!(S::ScriptDataEscaped);
                        } else {
                            reconsume!(S::ScriptDataDoubleEscaped);
                        }
                    }
                }
            }
            S::ScriptDataDoubleEscaped => match c {
                Some('-') => {
                    self.state = S::ScriptDataDoubleEscapedDash;
                    self.emit_char('-');
                }
                Some('<') => {
                    self.state = S::ScriptDataDoubleEscapedLessThan;
                    self.emit_char('<');
                }
                Some('\0') => self.emit_char('\u{FFFD}'),
                Some(c) => self.emit_text(c, |c| matches!(c, '-' | '<' | '\0')),
                None => self.emit_eof(),
            },
            S::ScriptDataDoubleEscapedDash => match c {
                Some('-') => {
                    self.state = S::ScriptDataDoubleEscapedDashDash;
                    self.emit_char('-');
                }
                Some('<') => {
                    self.state = S::ScriptDataDoubleEscapedLessThan;
                    self.emit_char('<');
                }
                Some('\0') => {
                    self.state = S::ScriptDataDoubleEscaped;
                    self.emit_char('\u{FFFD}');
                }
                Some(c) => {
                    self.state = S::ScriptDataDoubleEscaped;
                    self.emit_char(c);
                }
                None => self.emit_eof(),
            },
            S::ScriptDataDoubleEscapedDashDash => match c {
                Some('-') => self.emit_char('-'),
                Some('<') => {
                    self.state = S::ScriptDataDoubleEscapedLessThan;
                    self.emit_char('<');
                }
                Some('>') => {
                    self.state = S::ScriptData;
                    self.emit_char('>');
                }
                Some('\0') => {
                    self.state = S::ScriptDataDoubleEscaped;
                    self.emit_char('\u{FFFD}');
                }
                Some(c) => {
                    self.state = S::ScriptDataDoubleEscaped;
                    self.emit_char(c);
                }
                None => self.emit_eof(),
            },
            S::ScriptDataDoubleEscapedLessThan => match c {
                Some('/') => {
                    self.temp.clear();
                    self.state = S::ScriptDataDoubleEscapeEnd;
                    self.emit_char('/');
                }
                _ => reconsume!(S::ScriptDataDoubleEscaped),
            },
            S::BeforeAttributeName => match c {
                Some(c) if is_ws(c) => {}
                Some('/') | Some('>') | None => reconsume!(S::AfterAttributeName),
                Some('=') => {
                    self.start_attr();
                    self.attr_name_push('=');
                    self.state = S::AttributeName;
                }
                Some(_) => {
                    self.start_attr();
                    reconsume!(S::AttributeName);
                }
            },
            S::AttributeName => match c {
                Some('/') | Some('>') | None => reconsume!(S::AfterAttributeName),
                Some(c) if is_ws(c) => reconsume!(S::AfterAttributeName),
                Some('=') => self.state = S::BeforeAttributeValue,
                Some('\0') => self.attr_name_push('\u{FFFD}'),
                Some(c) => self.attr_name_push(c.to_ascii_lowercase()),
            },
            S::AfterAttributeName => match c {
                Some(c) if is_ws(c) => {}
                Some('/') => self.state = S::SelfClosingStartTag,
                Some('=') => self.state = S::BeforeAttributeValue,
                Some('>') => {
                    self.state = S::Data;
                    self.emit_tag();
                }
                None => self.emit_eof(),
                Some(_) => {
                    self.start_attr();
                    reconsume!(S::AttributeName);
                }
            },
            S::BeforeAttributeValue => match c {
                Some(c) if is_ws(c) => {}
                Some('"') => self.state = S::AttributeValueDouble,
                Some('\'') => self.state = S::AttributeValueSingle,
                Some('>') => {
                    self.state = S::Data;
                    self.emit_tag();
                }
                _ => reconsume!(S::AttributeValueUnquoted),
            },
            S::AttributeValueDouble | S::AttributeValueSingle => {
                let quote = if self.state == S::AttributeValueDouble { '"' } else { '\'' };
                match c {
                    Some(c) if c == quote => self.state = S::AfterAttributeValueQuoted,
                    Some('&') => return self.char_ref_in_attr(),
                    Some('\0') => self.attr_value_push('\u{FFFD}'),
                    Some(c) => self.attr_value_push(c),
                    None => self.emit_eof(),
                }
            }
            S::AttributeValueUnquoted => match c {
                Some(c) if is_ws(c) => self.state = S::BeforeAttributeName,
                Some('&') => return self.char_ref_in_attr(),
                Some('>') => {
                    self.state = S::Data;
                    self.emit_tag();
                }
                Some('\0') => self.attr_value_push('\u{FFFD}'),
                Some(c) => self.attr_value_push(c),
                None => self.emit_eof(),
            },
            S::AfterAttributeValueQuoted => match c {
                Some(c) if is_ws(c) => self.state = S::BeforeAttributeName,
                Some('/') => self.state = S::SelfClosingStartTag,
                Some('>') => {
                    self.state = S::Data;
                    self.emit_tag();
                }
                None => self.emit_eof(),
                Some(_) => reconsume!(S::BeforeAttributeName),
            },
            S::SelfClosingStartTag => match c {
                Some('>') => {
                    self.tag.self_closing = true;
                    self.state = S::Data;
                    self.emit_tag();
                }
                None => self.emit_eof(),
                Some(_) => reconsume!(S::BeforeAttributeName),
            },
            S::BogusComment => match c {
                Some('>') => {
                    self.state = S::Data;
                    self.emit_comment();
                }
                None => {
                    self.emit_comment();
                    self.emit_eof();
                }
                Some('\0') => self.comment.push('\u{FFFD}'),
                Some(c) => self.comment.push(c),
            },
            S::MarkupDeclarationOpen => {}
            S::CommentStart => match c {
                Some('-') => self.state = S::CommentStartDash,
                Some('>') => {
                    self.state = S::Data;
                    self.emit_comment();
                }
                _ => reconsume!(S::Comment),
            },
            S::CommentStartDash => match c {
                Some('-') => self.state = S::CommentEnd,
                Some('>') => {
                    self.state = S::Data;
                    self.emit_comment();
                }
                None => {
                    self.emit_comment();
                    self.emit_eof();
                }
                Some(_) => {
                    self.comment.push('-');
                    reconsume!(S::Comment);
                }
            },
            S::Comment => match c {
                Some('<') => {
                    self.comment.push('<');
                    self.state = S::CommentLessThan;
                }
                Some('-') => self.state = S::CommentEndDash,
                Some('\0') => self.comment.push('\u{FFFD}'),
                None => {
                    self.emit_comment();
                    self.emit_eof();
                }
                Some(c) => self.comment.push(c),
            },
            S::CommentLessThan => match c {
                Some('!') => {
                    self.comment.push('!');
                    self.state = S::CommentLessThanBang;
                }
                Some('<') => self.comment.push('<'),
                _ => reconsume!(S::Comment),
            },
            S::CommentLessThanBang => match c {
                Some('-') => self.state = S::CommentLessThanBangDash,
                _ => reconsume!(S::Comment),
            },
            S::CommentLessThanBangDash => match c {
                Some('-') => self.state = S::CommentLessThanBangDashDash,
                _ => reconsume!(S::CommentEndDash),
            },
            S::CommentLessThanBangDashDash => reconsume!(S::CommentEnd),
            S::CommentEndDash => match c {
                Some('-') => self.state = S::CommentEnd,
                None => {
                    self.emit_comment();
                    self.emit_eof();
                }
                Some(_) => {
                    self.comment.push('-');
                    reconsume!(S::Comment);
                }
            },
            S::CommentEnd => match c {
                Some('>') => {
                    self.state = S::Data;
                    self.emit_comment();
                }
                Some('!') => self.state = S::CommentEndBang,
                Some('-') => self.comment.push('-'),
                None => {
                    self.emit_comment();
                    self.emit_eof();
                }
                Some(_) => {
                    self.comment.push_str("--");
                    reconsume!(S::Comment);
                }
            },
            S::CommentEndBang => match c {
                Some('-') => {
                    self.comment.push_str("--!");
                    self.state = S::CommentEndDash;
                }
                Some('>') => {
                    self.state = S::Data;
                    self.emit_comment();
                }
                None => {
                    self.emit_comment();
                    self.emit_eof();
                }
                Some(_) => {
                    self.comment.push_str("--!");
                    reconsume!(S::Comment);
                }
            },
            S::Doctype => match c {
                Some(c) if is_ws(c) => self.state = S::BeforeDoctypeName,
                None => {
                    self.doctype = Doctype { force_quirks: true, ..Doctype::default() };
                    self.emit_doctype();
                    self.emit_eof();
                }
                Some(_) => reconsume!(S::BeforeDoctypeName),
            },
            S::BeforeDoctypeName => match c {
                Some(c) if is_ws(c) => {}
                Some('>') => {
                    self.doctype = Doctype { force_quirks: true, ..Doctype::default() };
                    self.state = S::Data;
                    self.emit_doctype();
                }
                None => {
                    self.doctype = Doctype { force_quirks: true, ..Doctype::default() };
                    self.emit_doctype();
                    self.emit_eof();
                }
                Some(c) => {
                    let c = if c == '\0' { '\u{FFFD}' } else { c.to_ascii_lowercase() };
                    self.doctype = Doctype { name: Some(c.to_string()), ..Doctype::default() };
                    self.state = S::DoctypeName;
                }
            },
            S::DoctypeName => match c {
                Some(c) if is_ws(c) => self.state = S::AfterDoctypeName,
                Some('>') => {
                    self.state = S::Data;
                    self.emit_doctype();
                }
                None => self.doctype_eof(),
                Some(c) => {
                    let c = if c == '\0' { '\u{FFFD}' } else { c.to_ascii_lowercase() };
                    self.doctype.name.get_or_insert_with(String::new).push(c);
                }
            },
            S::AfterDoctypeName => match c {
                Some(c) if is_ws(c) => {}
                Some('>') => {
                    self.state = S::Data;
                    self.emit_doctype();
                }
                None => self.doctype_eof(),
                Some(_) => {
                    // The keyword starts at the character just consumed.
                    self.pos -= 1;
                    let public = self.lookahead("PUBLIC", true);
                    let system = self.lookahead("SYSTEM", true);
                    if public == Some(true) {
                        self.pos += 6;
                        self.state = S::AfterDoctypePublicKeyword;
                    } else if system == Some(true) {
                        self.pos += 6;
                        self.state = S::AfterDoctypeSystemKeyword;
                    } else if public.is_none() || system.is_none() {
                        return false;
                    } else {
                        self.doctype.force_quirks = true;
                        self.state = S::BogusDoctype;
                    }
                }
            },
            S::AfterDoctypePublicKeyword | S::BeforeDoctypePublicId => match c {
                Some(c) if is_ws(c) => self.state = S::BeforeDoctypePublicId,
                Some('"') => {
                    self.doctype.public_id = Some(String::new());
                    self.state = S::DoctypePublicIdDouble;
                }
                Some('\'') => {
                    self.doctype.public_id = Some(String::new());
                    self.state = S::DoctypePublicIdSingle;
                }
                Some('>') => self.doctype_abrupt_end(),
                None => self.doctype_eof(),
                Some(_) => {
                    self.doctype.force_quirks = true;
                    reconsume!(S::BogusDoctype);
                }
            },
            S::DoctypePublicIdDouble | S::DoctypePublicIdSingle => {
                let quote = if self.state == S::DoctypePublicIdDouble { '"' } else { '\'' };
                match c {
                    Some(c) if c == quote => self.state = S::AfterDoctypePublicId,
                    Some('>') => self.doctype_abrupt_end(),
                    None => self.doctype_eof(),
                    Some(c) => {
                        let c = if c == '\0' { '\u{FFFD}' } else { c };
                        self.doctype.public_id.get_or_insert_with(String::new).push(c);
                    }
                }
            }
            S::AfterDoctypePublicId | S::BetweenDoctypePublicAndSystem => match c {
                Some(c) if is_ws(c) => self.state = S::BetweenDoctypePublicAndSystem,
                Some('>') => {
                    self.state = S::Data;
                    self.emit_doctype();
                }
                Some('"') => {
                    self.doctype.system_id = Some(String::new());
                    self.state = S::DoctypeSystemIdDouble;
                }
                Some('\'') => {
                    self.doctype.system_id = Some(String::new());
                    self.state = S::DoctypeSystemIdSingle;
                }
                None => self.doctype_eof(),
                Some(_) => {
                    self.doctype.force_quirks = true;
                    reconsume!(S::BogusDoctype);
                }
            },
            S::AfterDoctypeSystemKeyword | S::BeforeDoctypeSystemId => match c {
                Some(c) if is_ws(c) => self.state = S::BeforeDoctypeSystemId,
                Some('"') => {
                    self.doctype.system_id = Some(String::new());
                    self.state = S::DoctypeSystemIdDouble;
                }
                Some('\'') => {
                    self.doctype.system_id = Some(String::new());
                    self.state = S::DoctypeSystemIdSingle;
                }
                Some('>') => self.doctype_abrupt_end(),
                None => self.doctype_eof(),
                Some(_) => {
                    self.doctype.force_quirks = true;
                    reconsume!(S::BogusDoctype);
                }
            },
            S::DoctypeSystemIdDouble | S::DoctypeSystemIdSingle => {
                let quote = if self.state == S::DoctypeSystemIdDouble { '"' } else { '\'' };
                match c {
                    Some(c) if c == quote => self.state = S::AfterDoctypeSystemId,
                    Some('>') => self.doctype_abrupt_end(),
                    None => self.doctype_eof(),
                    Some(c) => {
                        let c = if c == '\0' { '\u{FFFD}' } else { c };
                        self.doctype.system_id.get_or_insert_with(String::new).push(c);
                    }
                }
            }
            S::AfterDoctypeSystemId => match c {
                Some(c) if is_ws(c) => {}
                Some('>') => {
                    self.state = S::Data;
                    self.emit_doctype();
                }
                None => self.doctype_eof(),
                Some(_) => reconsume!(S::BogusDoctype),
            },
            S::BogusDoctype => match c {
                Some('>') => {
                    self.state = S::Data;
                    self.emit_doctype();
                }
                None => {
                    self.emit_doctype();
                    self.emit_eof();
                }
                Some(_) => {}
            },
            S::CdataSection => match c {
                Some(']') => self.state = S::CdataSectionBracket,
                Some(c) => self.emit_char(c),
                None => self.emit_eof(),
            },
            S::CdataSectionBracket => match c {
                Some(']') => self.state = S::CdataSectionEnd,
                _ => {
                    self.emit_char(']');
                    reconsume!(S::CdataSection);
                }
            },
            S::CdataSectionEnd => match c {
                Some(']') => self.emit_char(']'),
                Some('>') => self.state = S::Data,
                _ => {
                    self.emit_str("]]");
                    reconsume!(S::CdataSection);
                }
            },
        }
        true
    }

    /// The input ended inside a DOCTYPE.
    fn doctype_eof(&mut self) {
        self.doctype.force_quirks = true;
        self.emit_doctype();
        self.emit_eof();
    }

    /// A `>` cut a DOCTYPE short.
    fn doctype_abrupt_end(&mut self) {
        self.doctype.force_quirks = true;
        self.state = State::Data;
        self.emit_doctype();
    }
}
