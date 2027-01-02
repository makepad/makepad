//! The HTML tokenizer of the WHATWG HTML standard (section 13.2.5).
//!
//! The state machine takes one input character per step, so it stops cleanly
//! wherever the input ends and carries on when more arrives. The few places
//! that look ahead (`<!--`, `DOCTYPE`, `[CDATA[`, `PUBLIC`/`SYSTEM`, character
//! references) wait until enough input is there to decide.
//!
//! Character tokens leave as runs: a run of whitespace, a run of other
//! characters, or a single NUL, which is what tree construction tells apart.

mod input;
mod states;

use makepad_compact_str::CompactStr;
use std::collections::VecDeque;

use crate::markers::MarkerKind;

use crate::entities::{c1_replacement, match_entity_prefix_bytes, MAX_ENTITY_NAME_LEN};

/// A start or end tag token.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tag {
    pub name: CompactStr,
    /// In source order, without duplicates (the first of a name wins).
    pub attrs: Vec<(CompactStr, CompactStr)>,
    pub self_closing: bool,
}

impl Tag {
    pub fn named(name: &str) -> Tag {
        Tag { name: name.into(), attrs: Vec::new(), self_closing: false }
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
    Comment(CompactStr),
    /// A run of tab, line feed, form feed, carriage return and space.
    Whitespace(CompactStr),
    /// A run of characters that are neither whitespace nor NUL.
    Text(CompactStr),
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
    Numeric,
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

/// `?target data?` (the text inside a `<?…?>` construct) as a
/// processing instruction's target and data. `xml` and `xml-stylesheet`
/// declarations stay comments.
fn split_instruction(comment: &str) -> Option<(&str, &str)> {
    let rest = comment.strip_prefix('?')?;
    if !rest.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
        return None;
    }
    let end = rest.find(|c: char| is_ws(c) || c == '?').unwrap_or(rest.len());
    let target = &rest[..end];
    if target.eq_ignore_ascii_case("xml") || target.eq_ignore_ascii_case("xml-stylesheet")
        || !target.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return None;
    }
    let data = rest[end..].trim_start_matches(is_ws);
    Some((target, data.strip_suffix('?').unwrap_or(data)))
}

/// The tokenizer: an input stream and the state machine over it.
#[derive(Debug)]
pub struct Tokenizer {
    /// Normalized UTF-8, addressed by byte offsets throughout.
    input: String,
    partial: [u8; 4],
    partial_len: usize,
    /// (base, accumulated value, in attribute) after the first digit.
    numeric: Option<(u32, u32, bool)>,
    /// Strip one leading BOM for documents, never for fragments.
    pub(crate) strip_bom: bool,
    pos: usize,
    /// Last cursor and one-based source line requested by tree construction.
    line_cursor: usize,
    line: u32,
    /// No more input will be fed.
    eof: bool,
    /// The last fed character was a CR (already turned into LF).
    pending_cr: bool,
    /// Where `document.write` text goes, one `(offset, pending_cr)` entry per
    /// running script so CR+LF pairs split across writes collapse into one LF.
    insertion_points: Vec<(usize, bool)>,
    /// Pending CR when `insert_at_cursor` is called with no active insertion point.
    pending_write_cr: bool,
    /// Stop at the innermost insertion point instead of the input's end.
    limited: bool,
    state: State,
    queue: VecDeque<Token>,
    // Tokens are collected in the `String`s below, which keep their capacity.
    run: String,
    run_is_ws: bool,
    tag: Tag,
    /// Emptied attribute lists of finished tags, for the tags to come.
    spare_attrs: Vec<Vec<(CompactStr, CompactStr)>>,
    tag_name: String,
    tag_is_end: bool,
    /// An attribute is open: its name and value so far are the next two.
    in_attr: bool,
    attr_name: String,
    attr_value: String,
    comment: String,
    /// The open bogus comment began with `<?`.
    instruction_open: bool,
    instruction_quote: Option<char>,
    /// `(data, target)` of each comment token that is a processing instruction,
    /// in emission order.
    pub(crate) instructions: VecDeque<(CompactStr, CompactStr)>,
    /// Read every `<?` construct with a target as a processing instruction;
    /// otherwise only the markers, the rest staying bogus comments.
    pub(crate) all_instructions: bool,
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
            input: String::new(),
            partial: [0; 4],
            partial_len: 0,
            numeric: None,
            strip_bom: false,
            pos: 0,
            line_cursor: 0,
            line: 1,
            eof: false,
            pending_cr: false,
            insertion_points: Vec::new(),
            pending_write_cr: false,
            limited: false,
            state: State::Data,
            queue: VecDeque::new(),
            run: String::new(),
            run_is_ws: false,
            tag: Tag::default(),
            spare_attrs: Vec::new(),
            tag_name: String::new(),
            tag_is_end: false,
            in_attr: false,
            attr_name: String::new(),
            attr_value: String::new(),
            comment: String::new(),
            instruction_open: false,
            instruction_quote: None,
            instructions: VecDeque::new(),
            all_instructions: false,
            doctype: Doctype::default(),
            temp: String::new(),
            last_start_tag: String::new(),
            cdata_allowed: false,
            eof_emitted: false,
        }
    }

    // ----- input stream -----

    /// Marks the current position as the insertion point of a script that is
    /// about to run.
    pub fn push_insertion_point(&mut self) {
        self.insertion_points.push((self.pos, false));
    }

    pub fn pop_insertion_point(&mut self) {
        self.insertion_points.pop();
    }

    pub fn clear_insertion_points(&mut self) {
        self.insertion_points.clear();
        self.pending_write_cr = false;
    }

    /// While set, tokenizing stops at the innermost insertion point.
    pub fn set_limited(&mut self, limited: bool) {
        self.limited = limited;
    }

    fn is_limited(&self) -> bool {
        self.limited && !self.insertion_points.is_empty()
    }

    /// One past the last byte the tokenizer may take now.
    fn end(&self) -> usize {
        match self.insertion_points.last() {
            Some(&(point, _)) if self.limited => point.min(self.input.len()),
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
            let progress = match self.numeric {
                Some((base, code, in_attr)) => self.continue_numeric(base, code, in_attr),
                None => self.step(),
            };
            if !progress {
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
        let run = CompactStr::from(&self.run);
        self.run.clear();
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
        while self.pos < end && self.queue.is_empty() {
            let c = self.input[self.pos..end].chars().next().unwrap();
            if stop(c) {
                break;
            }
            self.pos += c.len_utf8();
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
        let comment = if std::mem::take(&mut self.instruction_open) {
            self.instruction_quote = None;
            let split = split_instruction(&self.comment)
                .filter(|(target, _)| self.all_instructions || MarkerKind::from_target(target).is_some());
            if let Some((target, data)) = split {
                let comment = CompactStr::from(data);
                self.instructions.push_back((comment.clone(), target.into()));
                comment
            } else {
                CompactStr::from(&self.comment)
            }
        } else {
            CompactStr::from(&self.comment)
        };
        self.comment.clear();
        self.emit(Token::Comment(comment));
    }

    fn emit_doctype(&mut self) {
        let doctype = std::mem::take(&mut self.doctype);
        self.emit(Token::Doctype(doctype));
    }

    fn start_tag(&mut self, end: bool) {
        self.tag = Tag::default();
        self.tag_name.clear();
        self.tag_is_end = end;
        self.in_attr = false;
    }

    fn start_attr(&mut self) {
        self.finish_attr();
        self.in_attr = true;
        self.attr_name.clear();
        self.attr_value.clear();
    }

    fn finish_attr(&mut self) {
        if std::mem::take(&mut self.in_attr) && self.tag.attr(&self.attr_name).is_none() {
            if self.tag.attrs.capacity() == 0 {
                self.tag.attrs = self.spare_attrs.pop().unwrap_or_default();
            }
            self.tag.attrs.push(((&self.attr_name).into(), (&self.attr_value).into()));
        }
    }

    fn attr_name_push(&mut self, c: char) {
        if self.in_attr {
            self.attr_name.push(c);
        }
    }

    fn attr_value_push(&mut self, c: char) {
        if self.in_attr {
            self.attr_value.push(c);
        }
    }

    fn emit_tag(&mut self) {
        self.state = State::Data;
        self.finish_attr();
        let mut tag = std::mem::take(&mut self.tag);
        tag.name = (&self.tag_name).into();
        if self.tag_is_end {
            // An end tag carries neither attributes nor a self-closing flag.
            self.recycle(&mut tag);
            tag.self_closing = false;
            self.emit(Token::EndTag(tag));
        } else {
            self.last_start_tag.clear();
            self.last_start_tag.push_str(&tag.name);
            self.emit(Token::StartTag(tag));
        }
    }

    /// Takes back the attribute list of a tag that is done with, keeping its capacity.
    pub(crate) fn recycle(&mut self, tag: &mut Tag) {
        if tag.attrs.capacity() != 0 {
            let mut attrs = std::mem::take(&mut tag.attrs);
            attrs.clear();
            self.spare_attrs.push(attrs);
        }
    }

    /// An upper estimate of the bytes of character data between the last token and the next
    /// tag, as far as the input reaches.
    pub(crate) fn text_ahead(&self) -> usize {
        if !self.queue.is_empty() {
            return 0;
        }
        let rest = self.input.get(self.pos..self.end()).unwrap_or("");
        self.run.len() + rest.find('<').unwrap_or(rest.len())
    }

    fn appropriate_end_tag(&self) -> bool {
        self.tag_is_end && !self.last_start_tag.is_empty() && self.tag_name == self.last_start_tag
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
        let rest = &self.input.as_bytes()[self.pos..self.end()];
        for (i, w) in word.bytes().enumerate() {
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

    // Numeric references may contain arbitrarily many leading zeroes.
    // Once a digit commits us, carry the value instead of retaining and
    // rescanning the entire reference on every subsequent chunk.
    fn continue_numeric(&mut self, base: u32, mut code: u32, in_attr: bool) -> bool {
        let end = self.end();
        while self.pos < end {
            let b = self.input.as_bytes()[self.pos];
            let Some(digit) = (b as char).to_digit(base) else { break };
            code = code.saturating_mul(base).saturating_add(digit);
            self.pos += 1;
        }
        if self.pos == end && !self.closed() {
            self.numeric = Some((base, code, in_attr));
            return false;
        }
        if self.pos < end && self.input.as_bytes()[self.pos] == b';' {
            self.pos += 1;
        }
        self.numeric = None;
        let c = numeric_reference(code);
        if in_attr {
            self.attr_value_push(c);
        } else {
            self.emit_char(c);
        }
        true
    }

    /// Decides what the `&` just consumed stands for, and consumes the rest
    /// of a reference.
    fn char_ref(&mut self, in_attr: bool) -> CharRef {
        let rest = &self.input.as_bytes()[self.pos..self.end()];
        let closed = self.closed();
        match rest.first() {
            None => {
                if closed {
                    CharRef::Literal
                } else {
                    CharRef::Stall
                }
            }
            Some(b'#') => {
                let hex = matches!(rest.get(1), Some(b'x' | b'X'));
                let start = if hex { 2 } else { 1 };
                let radix = if hex { 16 } else { 10 };
                if rest.len() == start && !closed {
                    return CharRef::Stall;
                }
                let Some(code) = rest.get(start).and_then(|&c| (c as char).to_digit(radix)) else {
                    return CharRef::Literal;
                };
                self.pos += start + 1;
                self.numeric = Some((radix, code, in_attr));
                CharRef::Numeric
            }
            Some(c) if c.is_ascii_alphanumeric() => {
                let mut run = 0;
                while run < rest.len() && run <= MAX_ENTITY_NAME_LEN && rest[run].is_ascii_alphanumeric() {
                    run += 1;
                }
                if run == rest.len() && run <= MAX_ENTITY_NAME_LEN && !closed {
                    return CharRef::Stall;
                }
                let end = run + usize::from(rest.get(run) == Some(&b';'));
                let Some((len, value)) = match_entity_prefix_bytes(&rest[..end]) else {
                    return CharRef::Literal;
                };
                if in_attr && rest[len - 1] != b';' {
                    // A legacy name directly before `=` or an alphanumeric is
                    // text in an attribute (`?a=1&copy=2`).
                    if let Some(next) = rest.get(len) {
                        if *next == b'=' || next.is_ascii_alphanumeric() {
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
            CharRef::Numeric => {}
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
                if self.in_attr {
                    self.attr_value.push_str(value);
                }
            }
            CharRef::Numeric => {}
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
}
