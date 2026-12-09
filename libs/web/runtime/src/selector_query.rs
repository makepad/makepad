#![forbid(unsafe_code)]
//! Selectors Level 4 parser for DOM selector APIs (`querySelector`,
//! `querySelectorAll`, `Element.matches`, `Element.closest`).
//!
//! Matched against live DOM state by [`crate::selector_match`].
use makepad_web_css::tokenizer::{block_end, tokenize, Token};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum NsFilter {
    Any,
    None,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum AttrOp {
    Exists,
    Equals,
    Includes,
    DashMatch,
    Prefix,
    Suffix,
    Substring,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum AttrCase {
    Default,
    Insensitive,
    Sensitive,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Comb {
    Descendant,
    Child,
    NextSibling,
    SubsequentSibling,
}

pub(crate) enum Simple {
    Universal(NsFilter),
    Type(NsFilter, String),
    Id(String),
    Class(String),
    Attr { ns: NsFilter, name: String, op: AttrOp, value: String, case: AttrCase },
    Pseudo(Pseudo),
}

pub(crate) enum Pseudo {
    FirstChild, LastChild, OnlyChild,
    FirstOfType, LastOfType, OnlyOfType,
    NthChild { a: i32, b: i32, of: Option<Vec<Complex>> },
    NthLastChild { a: i32, b: i32, of: Option<Vec<Complex>> },
    NthOfType { a: i32, b: i32 },
    NthLastOfType { a: i32, b: i32 },
    Not(Vec<Complex>),
    Is(Vec<Complex>),
    Where(Vec<Complex>),
    Has(Vec<Relative>),
    Hover, Active, Focus, FocusWithin,
    Checked, Disabled, Enabled, Required, Optional, ReadOnly, ReadWrite,
    Link, Visited, AnyLink, Root, Scope, Empty, Defined,
    Target, TargetCurrent, TargetBefore, TargetAfter, Modal, PopoverOpen, Valid, Invalid,
    Dir(String),
    Host(Option<Compound>),
    Lang(Vec<String>),
    Never,
}

pub(crate) struct Compound {
    pub(crate) simples: Vec<Simple>,
    pub(crate) comb: Comb,
}

pub(crate) struct Complex {
    pub(crate) compounds: Vec<Compound>, // right-to-left (index 0 = subject)
    pub(crate) has_pseudo_element: bool,
}

pub(crate) struct Relative {
    pub(crate) leading: Comb,
    pub(crate) selector: Complex,
}

pub(crate) struct QueryList {
    pub(crate) selectors: Vec<Complex>,
}

pub(crate) fn parse_query_selector(input: &str) -> Result<QueryList, ()> {
    let trimmed = input.trim();
    if trimmed.is_empty() || trimmed.starts_with(',') || trimmed.ends_with(',') {
        return Err(());
    }
    let tokens = tokenize(input);
    let mut p = Parser { t: &tokens, pos: 0, in_has: false };
    let selectors = p.parse_list(false)?;
    if selectors.is_empty() {
        return Err(());
    }
    Ok(QueryList { selectors })
}

#[derive(Clone, Copy)]
enum PostState { Ordinary, Marker, Button }

struct Parser<'a> {
    t: &'a [Token],
    pos: usize,
    in_has: bool,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&'a Token> { self.t.get(self.pos) }
    fn peek_n(&self, n: usize) -> Option<&'a Token> { self.t.get(self.pos + n) }
    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(Token::Whitespace)) { self.pos += 1; }
    }

    fn parse_list(&mut self, forgiving: bool) -> Result<Vec<Complex>, ()> {
        let mut out = Vec::new();
        loop {
            self.skip_ws();
            let start = self.pos;
            match self.parse_complex() {
                Ok(c) => out.push(c),
                Err(()) if forgiving => {
                    self.pos = start;
                    while let Some(tok) = self.peek() {
                        if *tok == Token::Comma { break; }
                        self.pos = if tok.is_open() {
                            (block_end(self.t, self.pos) + 1).min(self.t.len())
                        } else {
                            self.pos + 1
                        };
                    }
                }
                Err(()) => return Err(()),
            }
            self.skip_ws();
            match self.peek() {
                None => break,
                Some(Token::Comma) => {
                    self.pos += 1;
                    self.skip_ws();
                    if self.peek().is_none() {
                        if forgiving { break; } else { return Err(()); }
                    }
                }
                _ => return Err(()),
            }
        }
        Ok(out)
    }

    fn parse_complex(&mut self) -> Result<Complex, ()> {
        let mut chain: Vec<(Compound, Comb)> = Vec::new();
        let mut has_pe = false;
        let first = self.parse_compound(&mut has_pe)?;
        chain.push((first, Comb::Descendant));
        loop {
            let mut saw_ws = false;
            while matches!(self.peek(), Some(Token::Whitespace)) { saw_ws = true; self.pos += 1; }
            let comb = match self.peek() {
                None | Some(Token::Comma) => break,
                Some(Token::Delim('>')) => { self.pos += 1; self.skip_ws(); Comb::Child }
                Some(Token::Delim('+')) => { self.pos += 1; self.skip_ws(); Comb::NextSibling }
                Some(Token::Delim('~')) => { self.pos += 1; self.skip_ws(); Comb::SubsequentSibling }
                _ if saw_ws => Comb::Descendant,
                _ => return Err(()),
            };
            if has_pe { return Err(()); }
            let next = self.parse_compound(&mut has_pe)?;
            chain.push((next, comb));
        }
        // Reverse into right-to-left order where compounds[i].comb links i to i+1.
        let mut compounds = Vec::with_capacity(chain.len());
        while let Some((mut c, comb)) = chain.pop() {
            c.comb = comb;
            compounds.push(c);
        }
        Ok(Complex { compounds, has_pseudo_element: has_pe })
    }

    fn parse_compound(&mut self, has_pe: &mut bool) -> Result<Compound, ()> {
        let mut simples = Vec::new();
        // Optional type/universal selector with optional namespace prefix (`*|` or `|`).
        match (self.peek(), self.peek_n(1)) {
            (Some(Token::Delim('*')), Some(Token::Delim('|'))) => {
                self.pos += 2;
                match self.peek() {
                    Some(Token::Delim('*')) => { self.pos += 1; simples.push(Simple::Universal(NsFilter::Any)); }
                    Some(Token::Ident(name)) => { self.pos += 1; simples.push(Simple::Type(NsFilter::Any, name.clone())); }
                    _ => return Err(()),
                }
            }
            (Some(Token::Delim('|')), _) => {
                self.pos += 1;
                match self.peek() {
                    Some(Token::Delim('*')) => { self.pos += 1; simples.push(Simple::Universal(NsFilter::None)); }
                    Some(Token::Ident(name)) => { self.pos += 1; simples.push(Simple::Type(NsFilter::None, name.clone())); }
                    _ => return Err(()),
                }
            }
            (Some(Token::Ident(_)), Some(Token::Delim('|'))) => return Err(()), // undeclared ns prefix
            (Some(Token::Delim('*')), _) => {
                self.pos += 1;
                simples.push(Simple::Universal(NsFilter::Any));
            }
            (Some(Token::Ident(name)), _) => {
                self.pos += 1;
                simples.push(Simple::Type(NsFilter::Any, name.clone()));
            }
            _ => {}
        }
        loop {
            match self.peek() {
                Some(Token::Hash { value, is_id: true }) => {
                    simples.push(Simple::Id(value.clone()));
                    self.pos += 1;
                }
                Some(Token::Delim('.')) => {
                    self.pos += 1;
                    let Some(Token::Ident(cls)) = self.peek() else { return Err(()) };
                    simples.push(Simple::Class(cls.clone()));
                    self.pos += 1;
                }
                Some(Token::LeftBracket) => {
                    let end = block_end(self.t, self.pos);
                    if end < self.t.len() && self.t[end] != Token::RightBracket { return Err(()); }
                    let inner = &self.t[self.pos + 1..end];
                    self.pos = (end + 1).min(self.t.len());
                    simples.push(parse_attr(inner)?);
                }
                Some(Token::Colon) => {
                    self.pos += 1;
                    if self.peek() == Some(&Token::Colon) {
                        self.pos += 1;
                        let kind = self.parse_pseudo_element()?;
                        self.parse_post_states(kind)?;
                        *has_pe = true;
                        break;
                    }
                    self.parse_pseudo_class(&mut simples, has_pe)?;
                    if *has_pe {
                        self.parse_post_states(PostState::Ordinary)?;
                        break;
                    }
                }
                _ => break,
            }
        }
        if simples.is_empty() && !*has_pe {
            return Err(());
        }
        Ok(Compound { simples, comb: Comb::Descendant })
    }

    fn parse_pseudo_element(&mut self) -> Result<PostState, ()> {
        match self.peek() {
            Some(Token::Ident(name)) => {
                self.pos += 1;
                let low = name.to_ascii_lowercase();
                if low == "scroll-marker" { return Ok(PostState::Marker); }
                if low == "column" && matches!(self.t.get(self.pos..self.pos + 3),
                    Some([Token::Colon, Token::Colon, Token::Ident(n)]) if n.eq_ignore_ascii_case("scroll-marker")) {
                    self.pos += 3;
                    return Ok(PostState::Marker);
                }
                if matches!(
                    low.as_str(),
                    "column" | "scroll-marker-group" | "before" | "after" | "first-line" | "first-letter" | "marker" | "placeholder"
                        | "selection" | "backdrop" | "file-selector-button" | "cue"
                ) || low.starts_with("-webkit-") || low.starts_with("-moz-") {
                    Ok(PostState::Ordinary)
                } else {
                    Err(())
                }
            }
            Some(Token::Function(name)) => {
                let low = name.to_ascii_lowercase();
                if low == "scroll-button" {
                    let end = block_end(self.t, self.pos);
                    if self.t.get(end) != Some(&Token::RightParen) { return Err(()); }
                    match trim_ws(&self.t[self.pos + 1..end]) {
                        [Token::Delim('*')] => {}
                        [Token::Ident(n)] if matches!(n.to_ascii_lowercase().as_str(),
                            "up" | "down" | "left" | "right" | "block-start" | "block-end" | "inline-start" | "inline-end") => {}
                        _ => return Err(()),
                    }
                    self.pos = end + 1;
                    return Ok(PostState::Button);
                }
                if !matches!(low.as_str(), "part" | "slotted" | "highlight" | "view-transition-group" | "view-transition-image-pair" | "view-transition-old" | "view-transition-new") {
                    return Err(());
                }
                self.pos = (block_end(self.t, self.pos) + 1).min(self.t.len());
                Ok(PostState::Ordinary)
            }
            _ => Err(()),
        }
    }

    /// Validate the state tests on a pseudo-element. It cannot itself be returned by a DOM query.
    fn parse_post_states(&mut self, kind: PostState) -> Result<(), ()> {
        while self.peek() == Some(&Token::Colon) {
            self.pos += 1;
            match self.peek() {
                Some(Token::Ident(n)) => {
                    let allowed = match n.to_ascii_lowercase().as_str() {
                        "hover" | "active" | "focus" | "focus-visible" | "focus-within" => true,
                        "enabled" | "disabled" => matches!(kind, PostState::Button),
                        "target-current" | "target-before" | "target-after" => matches!(kind, PostState::Marker),
                        _ => false,
                    };
                    if !allowed { return Err(()); }
                    self.pos += 1;
                }
                Some(Token::Function(n)) if matches!(n.to_ascii_lowercase().as_str(), "not" | "is" | "where") => {
                    self.pos += 1;
                    loop {
                        self.skip_ws();
                        if self.peek() != Some(&Token::Colon) { return Err(()); }
                        self.parse_post_states(kind)?;
                        self.skip_ws();
                        match self.peek() {
                            Some(Token::Comma) => self.pos += 1,
                            Some(Token::RightParen) => { self.pos += 1; break; }
                            _ => return Err(()),
                        }
                    }
                }
                _ => return Err(()),
            }
        }
        Ok(())
    }

    fn parse_pseudo_class(&mut self, simples: &mut Vec<Simple>, has_pe: &mut bool) -> Result<(), ()> {
        use Pseudo as P;
        match self.peek() {
            Some(Token::Ident(raw)) => {
                self.pos += 1;
                let name = raw.to_ascii_lowercase();
                let pc = match name.as_str() {
                    "first-child" => P::FirstChild,
                    "last-child" => P::LastChild,
                    "only-child" => P::OnlyChild,
                    "first-of-type" => P::FirstOfType,
                    "last-of-type" => P::LastOfType,
                    "only-of-type" => P::OnlyOfType,
                    "hover" => P::Hover,
                    "active" => P::Active,
                    "focus" | "focus-visible" => P::Focus,
                    "focus-within" => P::FocusWithin,
                    "checked" => P::Checked,
                    "disabled" => P::Disabled,
                    "enabled" => P::Enabled,
                    "required" => P::Required,
                    "optional" => P::Optional,
                    "read-only" => P::ReadOnly,
                    "read-write" => P::ReadWrite,
                    "link" => P::Link,
                    "visited" => P::Visited,
                    "any-link" => P::AnyLink,
                    "root" => P::Root,
                    "scope" => P::Scope,
                    "empty" => P::Empty,
                    "defined" => P::Defined,
                    "target" => P::Target,
                    "target-current" => P::TargetCurrent,
                    "target-before" => P::TargetBefore,
                    "target-after" => P::TargetAfter,
                    "modal" => P::Modal,
                    "popover-open" => P::PopoverOpen,
                    "valid" => P::Valid,
                    "invalid" => P::Invalid,
                    "host" => P::Host(None),
                    "indeterminate" | "placeholder-shown" | "default" | "in-range" | "out-of-range"
                    | "fullscreen" | "autofill" | "user-invalid" | "user-valid"
                    | "target-within" | "picture-in-picture" | "playing" | "paused" => P::Never,
                    "before" | "after" | "first-line" | "first-letter" => {
                        *has_pe = true;
                        return Ok(());
                    }
                    n if n.starts_with("-webkit-") || n.starts_with("-moz-") || n.starts_with("-ms-") => P::Never,
                    _ => return Err(()),
                };
                simples.push(Simple::Pseudo(pc));
                Ok(())
            }
            Some(Token::Function(raw)) => {
                let end = block_end(self.t, self.pos);
                if end >= self.t.len() || self.t[end] != Token::RightParen { return Err(()); }
                let args = &self.t[self.pos + 1..end];
                self.pos = end + 1;
                let name = raw.to_ascii_lowercase();
                let in_has = self.in_has;
                let sub = |t: &[Token], forgiving: bool| -> Result<Vec<Complex>, ()> {
                    let mut list = Parser { t, pos: 0, in_has }.parse_list(forgiving)?;
                    let n = list.len();
                    list.retain(|s| !s.has_pseudo_element);
                    if !forgiving && (list.len() != n || n == 0) {
                        return Err(());
                    }
                    Ok(list)
                };
                let pc = match name.as_str() {
                    "not" => P::Not(sub(args, false)?),
                    "is" | "matches" | "-webkit-any" | "-moz-any" => P::Is(sub(args, true)?),
                    "where" => P::Where(sub(args, true)?),
                    "has" if !in_has => P::Has(parse_relative_list(args)?),
                    "nth-child" | "nth-last-child" => {
                        let of_at = args.iter().position(|t| matches!(t, Token::Ident(n) if n.eq_ignore_ascii_case("of")));
                        let (anb, of) = match of_at {
                            Some(i) => (&args[..i], Some(sub(&args[i + 1..], false)?)),
                            None => (args, None),
                        };
                        let (a, b) = parse_an_plus_b(anb)?;
                        if name == "nth-child" { P::NthChild { a, b, of } } else { P::NthLastChild { a, b, of } }
                    }
                    "nth-of-type" | "nth-last-of-type" => {
                        let (a, b) = parse_an_plus_b(args)?;
                        if name == "nth-of-type" { P::NthOfType { a, b } } else { P::NthLastOfType { a, b } }
                    }
                    "host" => {
                        let mut p = Parser { t: args, pos: 0, in_has };
                        p.skip_ws();
                        let mut pe = false;
                        let c = p.parse_compound(&mut pe)?;
                        p.skip_ws();
                        if pe || p.peek().is_some() { return Err(()); }
                        P::Host(Some(c))
                    }
                    "dir" => {
                        let trimmed = trim_ws(args);
                        match trimmed {
                            [Token::Ident(d)] => P::Dir(d.to_ascii_lowercase()),
                            _ => return Err(()),
                        }
                    }
                    "lang" => {
                        let mut langs = Vec::new();
                        for part in split_commas(args) {
                            match trim_ws(part) {
                                [Token::Ident(s) | Token::String(s)] if !s.is_empty() => langs.push(s.to_ascii_lowercase()),
                                _ => return Err(()),
                            }
                        }
                        if langs.is_empty() { return Err(()); }
                        P::Lang(langs)
                    }
                    "host-context" | "state" => P::Never,
                    _ => return Err(()),
                };
                simples.push(Simple::Pseudo(pc));
                Ok(())
            }
            _ => Err(()),
        }
    }
}

fn trim_ws(mut t: &[Token]) -> &[Token] {
    while matches!(t.first(), Some(Token::Whitespace)) { t = &t[1..]; }
    while matches!(t.last(), Some(Token::Whitespace)) { t = &t[..t.len() - 1]; }
    t
}

fn split_commas(t: &[Token]) -> Vec<&[Token]> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < t.len() {
        if t[i] == Token::Comma {
            parts.push(&t[start..i]);
            start = i + 1;
            i += 1;
        } else if t[i].is_open() {
            i = (block_end(t, i) + 1).min(t.len());
        } else {
            i += 1;
        }
    }
    parts.push(&t[start..]);
    parts
}

fn parse_attr(inner: &[Token]) -> Result<Simple, ()> {
    let mut i = 0;
    while matches!(inner.get(i), Some(Token::Whitespace)) { i += 1; }
    let (ns, name) = match (inner.get(i), inner.get(i + 1)) {
        (Some(Token::Delim('*')), Some(Token::Delim('|'))) => {
            i += 2;
            let Some(Token::Ident(n)) = inner.get(i) else { return Err(()) };
            i += 1;
            (NsFilter::Any, n.clone())
        }
        (Some(Token::Delim('|')), _) => {
            i += 1;
            let Some(Token::Ident(n)) = inner.get(i) else { return Err(()) };
            i += 1;
            (NsFilter::None, n.clone())
        }
        (Some(Token::Ident(_)), Some(Token::Delim('|')))
            if inner.get(i + 2) != Some(&Token::Delim('=')) => return Err(()),
        (Some(Token::Ident(n)), _) => {
            i += 1;
            (NsFilter::None, n.clone())
        }
        _ => return Err(()),
    };
    while matches!(inner.get(i), Some(Token::Whitespace)) { i += 1; }
    if i >= inner.len() {
        return Ok(Simple::Attr { ns, name, op: AttrOp::Exists, value: String::new(), case: AttrCase::Default });
    }
    let op = match (inner.get(i), inner.get(i + 1)) {
        (Some(Token::Delim('=')), _) => { i += 1; AttrOp::Equals }
        (Some(Token::Delim('~')), Some(Token::Delim('='))) => { i += 2; AttrOp::Includes }
        (Some(Token::Delim('|')), Some(Token::Delim('='))) => { i += 2; AttrOp::DashMatch }
        (Some(Token::Delim('^')), Some(Token::Delim('='))) => { i += 2; AttrOp::Prefix }
        (Some(Token::Delim('$')), Some(Token::Delim('='))) => { i += 2; AttrOp::Suffix }
        (Some(Token::Delim('*')), Some(Token::Delim('='))) => { i += 2; AttrOp::Substring }
        _ => return Err(()),
    };
    while matches!(inner.get(i), Some(Token::Whitespace)) { i += 1; }
    let value = match inner.get(i) {
        Some(Token::Ident(s) | Token::String(s)) => { i += 1; s.clone() }
        _ => return Err(()),
    };
    while matches!(inner.get(i), Some(Token::Whitespace)) { i += 1; }
    let case = match inner.get(i) {
        None => AttrCase::Default,
        Some(Token::Ident(f)) if f.eq_ignore_ascii_case("i") => { i += 1; AttrCase::Insensitive }
        Some(Token::Ident(f)) if f.eq_ignore_ascii_case("s") => { i += 1; AttrCase::Sensitive }
        _ => return Err(()),
    };
    while matches!(inner.get(i), Some(Token::Whitespace)) { i += 1; }
    if i != inner.len() { return Err(()); }
    Ok(Simple::Attr { ns, name, op, value, case })
}

fn parse_relative_list(args: &[Token]) -> Result<Vec<Relative>, ()> {
    let mut out = Vec::new();
    for part in split_commas(args) {
        let part = trim_ws(part);
        let (leading, rest) = match part.first() {
            Some(Token::Delim('>')) => (Comb::Child, &part[1..]),
            Some(Token::Delim('+')) => (Comb::NextSibling, &part[1..]),
            Some(Token::Delim('~')) => (Comb::SubsequentSibling, &part[1..]),
            Some(_) => (Comb::Descendant, part),
            None => return Err(()),
        };
        let mut p = Parser { t: rest, pos: 0, in_has: true };
        p.skip_ws();
        let selector = p.parse_complex()?;
        p.skip_ws();
        if selector.has_pseudo_element || p.peek().is_some() { return Err(()); }
        out.push(Relative { leading, selector });
    }
    if out.is_empty() { return Err(()); }
    Ok(out)
}

fn parse_an_plus_b(tokens: &[Token]) -> Result<(i32, i32), ()> {
    let mut s = String::new();
    for t in trim_ws(tokens) {
        match t {
            Token::Whitespace => s.push(' '),
            Token::Ident(v) => s.push_str(&v.to_ascii_lowercase()),
            Token::Number { value, is_integer: true, has_sign } => {
                if *has_sign && *value >= 0.0 { s.push('+'); }
                s.push_str(&(*value as i32).to_string());
            }
            Token::Dimension { value, unit, is_integer: true, has_sign } => {
                if *has_sign && *value >= 0.0 { s.push('+'); }
                s.push_str(&(*value as i32).to_string());
                s.push_str(&unit.to_ascii_lowercase());
            }
            Token::Delim(c @ ('+' | '-')) => s.push(*c),
            _ => return Err(()),
        }
    }
    let s = s.trim();
    if s == "odd" { return Ok((2, 1)); }
    if s == "even" { return Ok((2, 0)); }
    if let Ok(b) = s.parse::<i32>() { return Ok((0, b)); }
    let (a_part, b_part) = s.split_once('n').ok_or(())?;
    let a = match a_part.trim() {
        "" | "+" => 1,
        "-" => -1,
        v if !v.contains(' ') => v.parse::<i32>().map_err(|_| ())?,
        _ => return Err(()),
    };
    let b_trim = b_part.trim();
    let b = if b_trim.is_empty() {
        0
    } else {
        let compact: String = b_trim.chars().filter(|c| !c.is_ascii_whitespace()).collect();
        if !compact.starts_with(['+', '-']) { return Err(()); }
        compact.parse::<i32>().map_err(|_| ())?
    };
    Ok((a, b))
}

#[cfg(test)]
#[test]
fn carousel_pseudo_elements_parse_and_reject() {
    for s in ["::scroll-marker", "::scroll-marker-group", "::column", "::column::scroll-marker",
        "::scroll-button(*)", "::scroll-button( UP )", "::scroll-button(inline-end):hover",
        "::scroll-button(up):disabled", "::scroll-marker:target-current", "::scroll-marker:not(:focus)",
        "::column::scroll-marker:where(:target-before,:is(:hover:active,:focus-visible))"] {
        assert!(parse_query_selector(s).is_ok(), "{s}");
    }
    for s in ["::scroll-button()", "::scroll-button(up down)", "::scroll-button(foo)",
        "::scroll-marker:checked", "::scroll-button(up):target-current", "::scroll-marker:is(:focus,:checked)"] {
        assert!(parse_query_selector(s).is_err(), "{s}");
    }
    let mut p = crate::PageSession::new(makepad_web_types::Size::new(100.,100.), Default::default());
    use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent};
    p.handle_command(PageCommand::LoadHtml { base_url: "about:blank".into(), html: "<div></div>".into() }, &mut FixedTextMeasurer);
    let events = p.handle_command(PageCommand::EvalJs { id: 1, source: "document.querySelector('div::scroll-marker') === null".into() }, &mut FixedTextMeasurer);
    assert!(events.iter().any(|e| matches!(e, crate::RuntimeEvent::Page(PageEvent::EvalResult { ok: true, value, .. }) if value == "true")));
}
