#![forbid(unsafe_code)]
//! Style sheet, declaration list, media query and `@supports` parser.

#[path = "cascade_ext.rs"]
mod cascade_ext;
pub use cascade_ext::{cssom_rules, cssom_selector, CssomRule, RuleContext, RuleKind};

use crate::selector::SelectorList;
use crate::tokenizer::{block_end, tokenize, tokenize_spans, Token};
pub use crate::media::*;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Stylesheet {
    pub rules: Vec<CssRule>,
}

impl Stylesheet {
    /// Rebase the URLs of the sheet's declarations against the URL of the sheet. A custom property
    /// keeps its URLs as written: what they mean is known only where it is used.
    pub fn rebase_urls(&mut self, resolve: &mut dyn FnMut(&str) -> Option<String>) {
        fn declarations(list: &mut [Declaration], resolve: &mut dyn FnMut(&str) -> Option<String>) {
            for decl in list.iter_mut().filter(|d| !d.name.starts_with("--")) {
                let mut i = 0;
                while i < decl.value.len() {
                    let url = match &decl.value[i] {
                        Token::Url(_) => Some(i),
                        Token::Function(name) if name.eq_ignore_ascii_case("url") => {
                            let end = block_end(&decl.value, i);
                            let args = &decl.value[i + 1..end];
                            let string = matches!(trim_ws(args), [Token::String(_)])
                                .then(|| i + 1 + args.iter().take_while(|t| **t == Token::Whitespace).count());
                            i = end;
                            string
                        }
                        _ => None,
                    };
                    if let Some(Token::Url(url) | Token::String(url)) = url.map(|at| &mut decl.value[at]) {
                        // CSS Values 4 §4.5: empty URLs and fragment-only local URLs never rebase.
                        if !url.is_empty() && !url.starts_with('#') {
                            if let Some(absolute) = resolve(url) { *url = absolute; }
                        }
                    }
                    i += 1;
                }
            }
        }
        fn visit(rules: &mut [CssRule], resolve: &mut dyn FnMut(&str) -> Option<String>) {
            for rule in rules {
                match rule {
                    CssRule::Style(r) => declarations(&mut r.declarations, resolve),
                    CssRule::Media(r) => visit(&mut r.rules, resolve),
                    CssRule::Supports(r) => visit(&mut r.rules, resolve),
                    CssRule::Container(r) => visit(&mut r.rules, resolve),
                    CssRule::LayerBlock(r) => visit(&mut r.rules, resolve),
                    CssRule::Scope(r) => visit(&mut r.rules, resolve),
                    CssRule::FontFace(r) => declarations(&mut r.declarations, resolve),
                    CssRule::Keyframes(r) => {
                        for frame in &mut r.keyframes { declarations(&mut frame.declarations, resolve); }
                    }
                    CssRule::Import(_) | CssRule::LayerStatement(_) | CssRule::Property(_) => {}
                }
            }
        }
        visit(&mut self.rules, resolve);
    }

    /// Puts the rules of a sheet fetched for `@import ... layer(...)` into that
    /// layer (Cascade 5 §6.3); its own `@import`s stay top level and import into it.
    pub fn into_import_layer(mut self, layer: Option<&[String]>) -> Stylesheet {
        let Some(layer) = layer else { return self };
        let (mut imports, rules): (Vec<CssRule>, Vec<CssRule>) =
            std::mem::take(&mut self.rules).into_iter().partition(|r| matches!(r, CssRule::Import(_)));
        for r in &mut imports {
            if let CssRule::Import(i) = r {
                let inner = i.layer.take().unwrap_or_default();
                i.layer = Some(layer.iter().cloned().chain(inner).collect());
            }
        }
        imports.push(CssRule::LayerBlock(LayerBlockRule { name: layer.to_vec(), rules }));
        self.rules = imports;
        self
    }

    /// Bind implicit scope roots to the parent of the sheet's owner. CSSOM
    /// continues to read the authored prelude. Only sheets containing an
    /// implicit scope need the caller to identify an element.
    pub fn bind_scope_root(&mut self, root: impl FnOnce() -> SelectorList) {
        fn visit(rules: &mut [CssRule], root: &mut impl FnMut() -> SelectorList) {
            for rule in rules {
                let inner = match rule {
                    CssRule::Scope(s) => {
                        if s.start.is_none() { s.start = Some(root()); }
                        &mut s.rules
                    }
                    CssRule::Media(s) => &mut s.rules,
                    CssRule::Supports(s) => &mut s.rules,
                    CssRule::LayerBlock(s) => &mut s.rules,
                    CssRule::Container(s) => &mut s.rules,
                    _ => continue,
                };
                visit(inner, root);
            }
        }
        let root = std::cell::LazyCell::new(root);
        visit(&mut self.rules, &mut || root.clone());
    }

    /// The `@import` rules of this sheet, for the caller to fetch.
    pub fn imports(&self) -> impl Iterator<Item = &ImportRule> {
        self.rules.iter().filter_map(|r| match r {
            CssRule::Import(i) => Some(i),
            _ => None,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum CssRule {
    Style(StyleRule),
    Media(MediaRule),
    Container(ContainerRule),
    Supports(SupportsRule),
    Import(ImportRule),
    FontFace(FontFaceRule),
    Keyframes(KeyframesRule),
    LayerBlock(LayerBlockRule),
    LayerStatement(LayerStatementRule),
    Scope(ScopeRule),
    /// A valid `@property` rule.
    Property(crate::registered::PropertyRule),
}

/// `@scope (<start>)? [to (<end>)]? { ... }`.
#[derive(Clone, Debug, PartialEq)]
pub struct ScopeRule {
    pub start: Option<SelectorList>,
    pub end: Option<SelectorList>,
    pub rules: Vec<CssRule>,
}

/// `@layer a.b { ... }`, or an anonymous `@layer { ... }`.
#[derive(Clone, Debug, PartialEq)]
pub struct LayerBlockRule {
    /// Empty when anonymous; the dot-separated segments otherwise.
    pub name: Vec<String>,
    pub rules: Vec<CssRule>,
}

/// `@layer reset, theme.dark;`: declares layer order.
#[derive(Clone, Debug, PartialEq)]
pub struct LayerStatementRule {
    pub names: Vec<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StyleRule {
    pub selectors: SelectorList,
    pub declarations: Vec<Declaration>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MediaRule {
    pub query: MediaQueryList,
    pub rules: Vec<CssRule>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ContainerRule {
    pub name: Option<String>,
    pub condition: Condition<MediaFeature>,
    pub rules: Vec<CssRule>,
    /// A `style()` query as written (CSS Conditional 5 §2.3), answered by the parent element.
    pub(crate) style: Option<Vec<Token>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SupportsRule {
    /// The condition, evaluated against the properties this engine knows.
    pub supported: bool,
    pub rules: Vec<CssRule>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ImportRule {
    pub url: String,
    pub media: MediaQueryList,
    /// `layer` (anonymous: an empty name) or `layer(<name>)`: the imported
    /// sheet's rules belong to this cascade layer (Cascade 5 §6.3).
    pub layer: Option<Vec<String>>,
    /// Optional import scope. An empty scope uses the stylesheet owner's parent.
    pub scope: Option<(Option<SelectorList>, Option<SelectorList>)>,
    /// The URL's request modifiers (CSS Values 5 §4.5.4), when it has any.
    pub request: Option<crate::UrlRequestSpec>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FontFaceRule {
    pub declarations: Vec<Declaration>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct KeyframesRule {
    pub name: String,
    pub keyframes: Vec<Keyframe>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Keyframe {
    /// Offsets in `0.0..=1.0` (`from` is 0, `to` is 1).
    pub offsets: Vec<f32>,
    pub declarations: Vec<Declaration>,
}

/// One `name: value [!important]` declaration. The value keeps its tokens;
/// shorthands are expanded and values computed by the cascade.
#[derive(Clone, Debug, PartialEq)]
pub struct Declaration {
    /// Lowercase, except for custom properties (`--x`), which keep their case.
    pub name: String,
    pub value: Vec<Token>,
    pub important: bool,
    /// Original spelling for custom values with significant trivia, and for
    /// every pending-substitution value (CSS Variables 1 §3: it serializes as written).
    pub raw: Option<std::sync::Arc<str>>,
}

impl Declaration {
    /// The value as `cssText` writes it. An identifier whose decoded name needs
    /// escaping (`a\ b`, `\31 st`) is written escaped, so the text still reads
    /// back as one identifier when an inline style is serialized or rewritten.
    /// Callers trim the text and may follow it with `;`, so its source spelling
    /// gets a tail that survives both ([`trim_safe_tail`]).
    pub fn declaration_value_text(&self) -> std::borrow::Cow<'_, str> {
        let escape = |t: &Token| matches!(t, Token::Ident(s) | Token::Function(s) if ident_needs_escape(s));
        match &self.raw {
            Some(text) => trim_safe_tail(text, self.value.last()),
            None if !self.name.starts_with("--") && self.value.iter().any(escape) => {
                let last = self.value.iter().rposition(|t| *t != Token::Whitespace);
                let escaped: Vec<Token> = self.value.iter().enumerate().map(|(i, t)| match t {
                    Token::Ident(s) if Some(i) == last && s.ends_with(' ') => {
                        let text = crate::cssom::css_escape(s);
                        Token::Ident(format!("{}\\20", text.strip_suffix("\\ ").unwrap_or(&text)))
                    }
                    Token::Ident(s) => Token::Ident(crate::cssom::css_escape(s)),
                    Token::Function(s) => Token::Function(crate::cssom::css_escape(s)),
                    t => t.clone(),
                }).collect();
                crate::tokenizer::serialize(&escaped).into()
            }
            None => crate::tokenizer::serialize(&self.value).into(),
        }
    }
}

/// The source text `text` of a value ending in `last`, written so that Rust's
/// `trim` and a following `;` leave its tokens as they are. A trimmed `a\ `,
/// `a\` + U+00A0 or `a\` would leave a backslash that escapes the `;`, and an
/// unterminated string or URL would swallow it:
/// - an unterminated URL is closed, a backslash at its EOF written as U+FFFD;
/// - an unterminated string drops what adds nothing at EOF (a backslash, line continuations) and is closed;
/// - a final run `trim` strips but CSS keeps (U+00A0 and other non-ASCII white space,
///   escaped or not) becomes hex escapes (`\a0`); a U+000B delim keeps a comment after it;
/// - an escaped final space or tab becomes a hex escape (`\20`, `\9`);
/// - a `\` delim (it stood before a line break) keeps a line break, held by a comment;
/// - any other backslash at EOF becomes the U+FFFD it decodes to (CSS Syntax 3 §4.3.7).
///
/// Only a value ending in a string or URL pays a tokenize, to see whether it closed.
fn trim_safe_tail<'a>(text: &'a str, last: Option<&Token>) -> std::borrow::Cow<'a, str> {
    use std::borrow::Cow;
    let closed = |s: &str| tokenize(&format!("{s};")).last() == Some(&Token::Semicolon);
    let fffd = |s: &str| format!("{}\u{FFFD}", &s[..s.len() - 1]);
    if matches!(last, Some(Token::Url(_))) && !closed(text) {
        return format!("{})", if odd_backslashes(text) { fffd(text) } else { text.into() }).into();
    }
    if matches!(last, Some(Token::String(_))) && !closed(text) {
        let mut body = text;
        loop {
            let head = body.strip_suffix("\r\n").or_else(|| body.strip_suffix(['\n', '\r', '\x0c'])).unwrap_or(body);
            if !odd_backslashes(head) { break; }
            body = &head[..head.len() - 1];
        }
        return format!("{body}{}", if closed(&format!("{body}\"")) { '"' } else { '\'' }).into();
    }
    let head = text.trim_end_matches(|c: char| c.is_whitespace() && !matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0c'));
    if head.len() < text.len() {
        let escaped = odd_backslashes(head);
        let mut out = head[..head.len() - escaped as usize].to_string();
        for (i, c) in text[head.len()..].chars().enumerate() {
            if c == '\u{b}' && (i > 0 || !escaped) { out.push(c) } else { out += &format!("\\{:x}", c as u32) }
        }
        if out.ends_with('\u{b}') { out += "/**/" }
        return out.into();
    }
    match text.chars().next_back() {
        Some(c) if c.is_whitespace() && odd_backslashes(&text[..text.len() - c.len_utf8()]) => {
            format!("{}\\{:x}", &text[..text.len() - c.len_utf8() - 1], c as u32).into()
        }
        _ if !odd_backslashes(text) => Cow::Borrowed(text),
        _ if last == Some(&Token::Delim('\\')) => format!("{text}\n/**/").into(),
        _ => fffd(text).into(),
    }
}

/// Whether `s` ends in an odd run of backslashes, which escapes the code point after it.
fn odd_backslashes(s: &str) -> bool {
    s.bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 1
}

/// Whether [`crate::cssom::css_escape`] changes `ident`: a leading digit (or `-`
/// and a digit), a lone `-`, or an ASCII character outside `[A-Za-z0-9_-]`.
fn ident_needs_escape(ident: &str) -> bool {
    let b = ident.as_bytes();
    ident == "-"
        || b.first().is_some_and(u8::is_ascii_digit)
        || (b.first() == Some(&b'-') && b.get(1).is_some_and(u8::is_ascii_digit))
        || b.iter().any(|&c| c < 0x80 && !(c == b'-' || c == b'_' || c.is_ascii_alphanumeric()))
}

/// All declaration slices (including nested blocks) borrow the same token allocation.
#[derive(Clone, Copy)]
pub(crate) struct Source<'a> {
    text: &'a str,
    tokens: &'a [Token],
    offsets: &'a [u32],
    ends: &'a [u32],
}

impl Source<'_> {
    /// The trimmed source text of `value` when `keep` asks for it or it holds
    /// significant trivia.
    fn raw(self, value: &[Token], keep: bool) -> Option<std::sync::Arc<str>> {
        if value.is_empty() { return None; }
        let offset = (value.as_ptr() as usize).checked_sub(self.tokens.as_ptr() as usize)?;
        let stride = std::mem::size_of::<Token>();
        if stride == 0 || offset % stride != 0 { return None; }
        let first = offset / stride;
        let last = first.checked_add(value.len() - 1)?;
        let start = *self.offsets.get(first)? as usize;
        let end = *self.ends.get(last)? as usize;
        let text = self.text.get(start..end)?;
        (keep || significant_trivia(text)).then(|| text.into())
    }
}

/// A cheap superset of the texts that call a substitution function
/// ([`crate::attr_ns::contains_subst`]), escaped names included: their
/// pending declarations keep source spelling.
fn may_substitute(text: &str) -> bool {
    const NAMES: [&[u8]; 7] = [b"var", b"env", b"attr", b"if", b"inherit", b"ident", b"random-item"];
    let b = text.as_bytes();
    let ends_with = |i: usize, w: &[u8]| i >= w.len() && b[i - w.len()..i].eq_ignore_ascii_case(w);
    text.contains('\\') || text.match_indices('(').any(|(i, _)| NAMES.iter().any(|w| ends_with(i, w)))
}

fn significant_trivia(text: &str) -> bool {
    text.contains("/*") || text.contains("  ") || text.contains(['\t', '\n', '\r', '\x0c'])
}

fn with_source<T>(text: &str, parse: impl FnOnce(&[Token], Option<Source>) -> T) -> T {
    if !significant_trivia(text) && !may_substitute(text) { return parse(&tokenize(text), None); }
    let mut ends = Vec::new();
    let (tokens, offsets) = tokenize_spans(text, &mut ends);
    parse(&tokens, Some(Source { text, tokens: &tokens, offsets: &offsets, ends: &ends }))
}

pub fn parse_stylesheet(css: &str) -> Stylesheet {
    with_source(css, |t, src| Stylesheet { rules: Parser { t, pos: 0, src }.parse_rule_list(true) })
}

/// Parses the contents of a `style` attribute.
pub fn parse_inline_style(css: &str) -> Vec<Declaration> {
    let mut decls = with_source(css, parse_declaration_list_in);
    // CSSOM inline-style serialization appends a trailing `;` after each declaration.
    // When a non-custom property ends with an unclosed `(`, `[` or `{` at EOF (valid per
    // CSS Syntax 3 §5.4.8), that trailing `;` was absorbed into the unclosed block; strip
    // it and auto-close the open delimiters so parsers and subsequent edits see balanced tokens.
    for d in &mut decls {
        if d.name.starts_with("--") {
            continue;
        }
        let mut stack: Vec<Token> = Vec::new();
        for tok in &d.value {
            match tok {
                Token::Function(_) | Token::LeftParen => stack.push(Token::RightParen),
                Token::LeftBracket => stack.push(Token::RightBracket),
                Token::LeftBrace => stack.push(Token::RightBrace),
                t if stack.last() == Some(t) => {
                    stack.pop();
                }
                _ => {}
            }
        }
        if !stack.is_empty() && d.value.last() == Some(&Token::Semicolon) {
            d.value.pop();
            while d.value.last() == Some(&Token::Whitespace) {
                d.value.pop();
            }
            if let Some(raw) = &d.raw {
                // The source text loses the absorbed `;` and the whitespace before
                // it (not an escaped space or tab), and gains the closers.
                let body = raw.strip_suffix(';').unwrap_or(raw);
                let mut end = body.trim_end_matches([' ', '\t', '\n', '\r', '\x0c']).len();
                if odd_backslashes(&body[..end]) && matches!(body[end..].chars().next(), Some(' ' | '\t')) {
                    end += 1;
                }
                let mut text = trim_safe_tail(&body[..end], d.value.last()).into_owned();
                text.extend(stack.iter().rev().map(|t| match t { Token::RightBracket => ']', Token::RightBrace => '}', _ => ')' }));
                d.raw = Some(text.into());
            }
            d.value.extend(stack.into_iter().rev());
        }
    }
    decls
}

struct Parser<'a> {
    src: Option<Source<'a>>,
    t: &'a [Token],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn parse_rule_list(&mut self, top_level: bool) -> Vec<CssRule> {
        let mut rules = Vec::new();
        let mut imports_allowed = top_level;
        loop {
            match self.t.get(self.pos) {
                None => break,
                Some(Token::Whitespace) => self.pos += 1,
                Some(Token::Cdo) | Some(Token::Cdc) if top_level => self.pos += 1,
                Some(Token::AtKeyword(name)) => {
                    let name = name.to_ascii_lowercase();
                    self.pos += 1;
                    self.parse_at_rule(&name, &mut rules, &mut imports_allowed);
                }
                Some(_) => {
                    let before = rules.len();
                    // A valid style rule ends the `@import` prefix even with an empty block (`foo{}`).
                    if self.parse_qualified_rule(&mut rules) || rules.len() > before {
                        imports_allowed = false;
                    }
                }
            }
        }
        rules
    }

    /// Skips one component value: a whole block or function, or one token.
    fn skip_component_value(&mut self) {
        if self.t[self.pos].is_open() {
            self.pos = (block_end(self.t, self.pos) + 1).min(self.t.len());
        } else {
            self.pos += 1;
        }
    }

    /// Consumes a prelude up to a top-level `{` (or `;` for an at-rule).
    fn consume_prelude(&mut self, at_rule: bool) -> &'a [Token] {
        let start = self.pos;
        while let Some(tok) = self.t.get(self.pos) {
            match tok {
                Token::LeftBrace => break,
                Token::Semicolon if at_rule => break,
                _ => self.skip_component_value(),
            }
        }
        &self.t[start..self.pos]
    }

    /// Consumes the `{}` block at the cursor and returns its contents.
    fn consume_block(&mut self) -> &'a [Token] {
        let start = self.pos + 1;
        let end = block_end(self.t, self.pos);
        self.pos = (end + 1).min(self.t.len());
        &self.t[start.min(end)..end]
    }

    fn sub_rules(&self, block: &[Token]) -> Vec<CssRule> {
        Parser { t: block, pos: 0, src: self.src }.parse_rule_list(false)
    }

    /// Parses one qualified rule; true when its prelude is a valid selector list.
    fn parse_qualified_rule(&mut self, rules: &mut Vec<CssRule>) -> bool {
        let prelude = self.consume_prelude(false);
        if self.t.get(self.pos).is_none() {
            return false;
        }
        let block = self.consume_block();
        let valid = crate::selector::parse_selector_list(prelude).is_ok();
        crate::nesting::parse_style_rule(prelude, block, rules, self.src);
        valid
    }

    fn parse_at_rule(&mut self, name: &str, rules: &mut Vec<CssRule>, imports_allowed: &mut bool) {
        let prelude = self.consume_prelude(true);
        let block = match self.t.get(self.pos) {
            Some(Token::Semicolon) => {
                self.pos += 1;
                None
            }
            Some(Token::LeftBrace) => Some(self.consume_block()),
            _ => None,
        };
        match (name, block) {
            ("charset", None) => {}
            ("import", None) if *imports_allowed => {
                if let Some(rule) = parse_import(prelude) {
                    rules.push(CssRule::Import(rule));
                }
            }
            ("import", None) => {}
            ("layer", None) => {
                let names: Option<Vec<_>> = crate::values::split_commas(prelude).into_iter().map(|n| layer_name(trim_ws(n))).collect();
                if let Some(names) = names {
                    rules.push(CssRule::LayerStatement(LayerStatementRule { names }));
                }
            }
            ("media", Some(b)) => {
                *imports_allowed = false;
                rules.push(CssRule::Media(MediaRule {
                    query: parse_media_query_list(prelude),
                    rules: self.sub_rules(b),
                }));
            }
            ("supports", Some(b)) => {
                *imports_allowed = false;
                rules.push(CssRule::Supports(SupportsRule {
                    supported: eval_supports(prelude),
                    rules: self.sub_rules(b),
                }));
            }
            ("container", Some(b)) => {
                *imports_allowed = false;
                if let Some(mut rule) = ContainerRule::parse(prelude) {
                    rule.rules = self.sub_rules(b);
                    rules.push(CssRule::Container(rule));
                }
            }
            ("font-face", Some(b)) => {
                *imports_allowed = false;
                rules.push(CssRule::FontFace(FontFaceRule {
                    declarations: parse_declaration_list_in(b, self.src),
                }));
            }
            ("keyframes" | "-webkit-keyframes" | "-moz-keyframes", Some(b)) => {
                *imports_allowed = false;
                rules.push(CssRule::Keyframes(parse_keyframes(prelude, b, self.src)));
            }
            ("layer", Some(b)) => {
                *imports_allowed = false;
                let p = trim_ws(prelude);
                if let Some(name) = if p.is_empty() { Some(Vec::new()) } else { layer_name(p) } {
                    rules.push(CssRule::LayerBlock(LayerBlockRule { name, rules: self.sub_rules(b) }));
                }
            }
            ("scope", Some(b)) => {
                *imports_allowed = false;
                if let Some((start, end)) = scope_prelude_in(prelude, false) {
                    let mut inner = Vec::new();
                    let scope_sel = crate::selector::parse_selector_str(":where(:scope)").unwrap_or_default();
                    let parent_toks = [
                        Token::Colon,
                        Token::Function("where".into()),
                        Token::Colon,
                        Token::Ident("scope".into()),
                        Token::RightParen,
                    ];
                    crate::nesting::parse_scoped_block(&parent_toks, &scope_sel, b, &mut inner, self.src);
                    rules.push(CssRule::Scope(ScopeRule { start, end, rules: inner }));
                }
            }
            ("property", Some(b)) => {
                *imports_allowed = false;
                if let Some(rule) = crate::registered::parse_property_rule(prelude, b) {
                    rules.push(CssRule::Property(rule));
                }
            }
            _ => {}
        }
    }
}

pub(crate) fn trim_ws(mut t: &[Token]) -> &[Token] {
    while let [Token::Whitespace, rest @ ..] = t {
        t = rest;
    }
    while let [rest @ .., Token::Whitespace] = t {
        t = rest;
    }
    t
}

/// `<ident> [ '.' <ident> ]*` with nothing between the parts (Cascade 5 §6.1).
pub(crate) fn layer_name(t: &[Token]) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for (i, tok) in t.iter().enumerate() {
        match (i % 2, tok) {
            (0, Token::Ident(n)) => out.push(n.clone()),
            (1, Token::Delim('.')) => {}
            _ => return None,
        }
    }
    (t.len() % 2 == 1).then_some(out)
}

/// Parses `@scope` prelude: `[ ( <scope-start> ) ]? [ to ( <scope-end> ) ]?`.
pub(crate) fn parse_scope_prelude(prelude: &[Token]) -> Option<(Option<SelectorList>, Option<SelectorList>)> {
    scope_prelude_in(prelude, true)
}

fn scope_prelude_in(prelude: &[Token], nested: bool) -> Option<(Option<SelectorList>, Option<SelectorList>)> {
    let (start, end) = scope_bounds(prelude)?;
    let parse = |tokens: &[Token], relative: bool| {
        let relative_tokens;
        let tokens = if relative {
            relative_tokens = crate::nesting::desugar_scope_selector(tokens, true);
            &relative_tokens[..]
        } else { tokens };
        let mut list = crate::selector::parse_selector_list_forgiving(tokens);
        if list.selectors.len() != crate::values::split_commas(tokens).len() || list.selectors.is_empty() {
            return None;
        }
        for selector in &mut list.selectors {
            if selector.pseudo_element.is_some() || selector.slotted.is_some() { return None; }
            if relative && !selector.has_scope() {
                // An unanchored relative selector uses the descendant combinator.
                use crate::selector::{Combinator, Compound, PseudoClass, SimpleSelector};
                selector.compounds.push(Compound {
                    simples: vec![SimpleSelector::Pseudo(PseudoClass::Scope)], combinator: Combinator::Descendant,
                });
            }
        }
        Some(list)
    };
    Some((match start { Some(t) => Some(parse(t, nested)?), None => None },
          match end { Some(t) => Some(parse(t, true)?), None => None }))
}

fn scope_bounds(prelude: &[Token]) -> Option<(Option<&[Token]>, Option<&[Token]>)> {
    fn group<'a>(tokens: &mut &'a [Token]) -> Option<&'a [Token]> {
        if tokens.first() != Some(&Token::LeftParen) { return None; }
        let close = block_end(tokens, 0);
        let rest = tokens.get(close + 1..)?;
        let inner = trim_ws(&tokens[1..close]);
        *tokens = trim_ws(rest);
        Some(inner)
    }
    let mut t = trim_ws(prelude);
    let start = if t.first() == Some(&Token::LeftParen) { Some(group(&mut t)?) } else { None };
    let end = if let [Token::Ident(word), rest @ ..] = t {
        if !word.eq_ignore_ascii_case("to") { return None; }
        t = trim_ws(rest);
        Some(group(&mut t)?)
    } else { None };
    t.is_empty().then_some((start, end))
}

fn parse_import(prelude: &[Token]) -> Option<ImportRule> {
    let (import, supported) = import_condition(prelude)?;
    supported.then_some(import)
}

fn import_condition(prelude: &[Token]) -> Option<(ImportRule, bool)> {
    let p = trim_ws(prelude);
    let (url, request, mut rest) = match p {
        [Token::String(u), rest @ ..] | [Token::Url(u), rest @ ..] => (u.clone(), None, rest),
        [Token::Function(f), ..] if f.eq_ignore_ascii_case("url") || f.eq_ignore_ascii_case("src") => {
            let end = block_end(p, 0);
            let request = crate::url_mod::parse_url_request(&p[..(end + 1).min(p.len())])?;
            (request.url.clone(), request.has_modifiers().then_some(request), &p[(end + 1).min(p.len())..])
        }
        _ => return None,
    };
    rest = trim_ws(rest);
    // Optional `layer` or `layer(<layer-name>)` (Cascade 5 §6.3).
    let mut layer = None;
    match rest {
        [Token::Ident(w), after @ ..] if w.eq_ignore_ascii_case("layer") => {
            layer = Some(Vec::new());
            rest = trim_ws(after);
        }
        [Token::Function(f), ..] if f.eq_ignore_ascii_case("layer") => {
            let end = block_end(rest, 0);
            if let Some(name) = layer_name(trim_ws(&rest[1..end])).filter(|_| end < rest.len()) {
                layer = Some(name);
                rest = trim_ws(&rest[end + 1..]);
            }
        }
        _ => {}
    }
    let mut scope = None;
    if matches!(rest.first(), Some(Token::Function(f)) if f.eq_ignore_ascii_case("scope")) {
        let end = block_end(rest, 0);
        if rest.get(end) != Some(&Token::RightParen) { return None; }
        scope = Some(parse_scope_prelude(&rest[1..end])?);
        rest = trim_ws(&rest[end + 1..]);
    }
    let mut supported = true;
    // Optional `supports(<supports-condition> | <declaration>)` (Cascade 4 §3).
    if let [Token::Function(f), ..] = rest {
        if f.eq_ignore_ascii_case("supports") {
            let end = block_end(rest, 0);
            if end >= rest.len() {
                return None;
            }
            let inner = trim_ws(&rest[1..end]);
            supported = crate::cssom::eval_supports_import(inner)?;
            rest = trim_ws(&rest[end + 1..]);
        }
    }
    Some((ImportRule { url, media: parse_media_query_list(rest), layer, scope, request }, supported))
}

fn keyframe_percentages(tokens: &[Token]) -> Option<Vec<f32>> {
    crate::values::split_commas(tokens).iter().map(|part| match trim_ws(part) {
        [Token::Percentage(p)] if (0.0..=100.0).contains(p) => Some(*p),
        [Token::Ident(s)] if s.eq_ignore_ascii_case("from") => Some(0.),
        [Token::Ident(s)] if s.eq_ignore_ascii_case("to") => Some(100.),
        _ => None,
    }).collect()
}

pub fn keyframe_selector(tokens: &[Token]) -> Option<String> {
    Some(keyframe_percentages(tokens)?.into_iter().map(|k| format!("{k}%")).collect::<Vec<_>>().join(", "))
}

pub fn keyframe_property(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    let n = n.strip_prefix("-webkit-").unwrap_or(&n);
    !matches!(n, "animation") && (!n.starts_with("animation-")
        || matches!(n, "animation-timing-function" | "animation-composition"))
}

fn keyframe_declarations(tokens: &[Token], src: Option<Source>) -> Vec<Declaration> {
    parse_declaration_list_in(tokens, src).into_iter().filter(|d| !d.important && keyframe_property(&d.name)).collect()
}

pub fn keyframe_declaration_text(tokens: &[Token]) -> String {
    keyframe_text_in(tokens, None)
}

/// CSSOM writes a keyframe block from source text, retaining significant declaration trivia.
pub fn keyframe_style_text(text: &str) -> String {
    with_source(text, keyframe_text_in)
}

fn keyframe_text_in(tokens: &[Token], src: Option<Source>) -> String {
    keyframe_declarations(tokens, src).iter().map(|d| format!("{}: {};", d.name, d.declaration_value_text().trim()))
        .collect::<Vec<_>>().join(" ")
}

pub(crate) fn parse_keyframes(prelude: &[Token], block: &[Token], src: Option<Source>) -> KeyframesRule {
    let name = trim_ws(prelude)
        .iter()
        .find_map(|t| match t {
            Token::Ident(n) | Token::String(n) => Some(n.clone()),
            _ => None,
        })
        .unwrap_or_default();
    let mut keyframes = Vec::new();
    let mut p = Parser { t: block, pos: 0, src };
    loop {
        while matches!(p.t.get(p.pos), Some(Token::Whitespace)) {
            p.pos += 1;
        }
        if p.t.get(p.pos).is_none() {
            break;
        }
        let prelude = p.consume_prelude(false);
        if p.t.get(p.pos).is_none() {
            break;
        }
        let body = p.consume_block();
        let Some(keys) = keyframe_percentages(prelude) else { continue };
        let offsets = keys.into_iter().map(|k| k / 100.).collect();
        let declarations = keyframe_declarations(body, src);
        keyframes.push(Keyframe { offsets, declarations });
    }
    KeyframesRule { name, keyframes }
}

/// Parses the contents of a declaration block.
pub fn parse_declaration_list(tokens: &[Token]) -> Vec<Declaration> {
    parse_declaration_list_in(tokens, None)
}

pub(crate) fn parse_declaration_list_in(tokens: &[Token], src: Option<Source>) -> Vec<Declaration> {
    let mut out = Vec::new();
    let mut p = Parser { t: tokens, pos: 0, src };
    loop {
        match p.t.get(p.pos) {
            None => break,
            Some(Token::Whitespace) | Some(Token::Semicolon) => p.pos += 1,
            Some(Token::AtKeyword(_)) => {
                p.pos += 1;
                p.consume_prelude(true);
                match p.t.get(p.pos) {
                    Some(Token::Semicolon) => p.pos += 1,
                    Some(Token::LeftBrace) => {
                        p.consume_block();
                    }
                    _ => {}
                }
            }
            Some(first) => {
                let custom = matches!(first, Token::Ident(n) if n.starts_with("--"));
                let start = p.pos;
                let mut nested_rule = false;
                while let Some(tok) = p.t.get(p.pos) {
                    match tok {
                        Token::Semicolon => break,
                        // A `{}` block that is not a custom property's value
                        // is a nested rule: it ends here and is dropped.
                        Token::LeftBrace if !custom => {
                            p.consume_block();
                            nested_rule = true;
                            break;
                        }
                        _ => p.skip_component_value(),
                    }
                }
                if !nested_rule {
                    if let Some(d) = parse_declaration(&p.t[start..p.pos], src) {
                        out.push(d);
                    }
                }
            }
        }
    }
    out
}

pub(crate) fn parse_declaration(tokens: &[Token], src: Option<Source>) -> Option<Declaration> {
    let t = trim_ws(tokens);
    let Some(Token::Ident(raw_name)) = t.first() else {
        return None;
    };
    let custom = raw_name.starts_with("--");
    if custom && raw_name.len() <= 2 {
        return None;
    }
    let rest = trim_ws(&t[1..]);
    let Some(Token::Colon) = rest.first() else {
        return None;
    };
    let mut value = trim_ws(&rest[1..]);
    let mut important = false;
    if let [head @ .., Token::Ident(word)] = value {
        if word.eq_ignore_ascii_case("important") {
            if let [before @ .., Token::Delim('!')] = trim_ws(head) {
                important = true;
                value = trim_ws(before);
            }
        }
    }
    if !crate::values::valid_declaration_value(value, false) {
        return None;
    }
    if value.is_empty() && !custom {
        return None;
    }
    let name = if custom { raw_name.clone() } else { raw_name.to_ascii_lowercase() };
    let mut val_vec = if custom && value.is_empty() {
        vec![Token::Whitespace]
    } else {
        value.to_vec()
    };
    crate::transform::webkit_unitless_px(&name, &mut val_vec);
    if !custom {
        crate::random_fn::canonicalize_random(&name, &mut val_vec);
    }
    let pending = crate::attr_ns::contains_subst(value);
    // A pending substitution, custom or not, keeps its function case and number spelling.
    let raw = if custom || pending { src.and_then(|s| s.raw(value, pending)) } else { None };
    Some(Declaration { name, value: val_vec, important, raw })
}

fn eval_supports(prelude: &[Token]) -> bool {
    crate::cssom::eval_supports_tokens(prelude)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rules_at_rules_and_declarations() {
        let sheet = parse_stylesheet(
            "@charset \"utf-8\"; @import url(\"a.css\") screen;\n\
             a, b > c { color: red; margin: 0 !important; --x: { a: b }; bad }\n\
             @media (min-width: 10px) { d { top: 1px } }\n\
             @supports (display: flex) and (not (bogus-prop: 1)) { e { left: 0 } }\n\
             @font-face { font-family: X; src: url(x.woff) }\n\
             @keyframes spin { from { opacity: 0 } 50%, to { opacity: 1 } }\n\
             f { g { nested: 1 } color: blue } ] broken { } h { top: 0",
        );
        assert_eq!(sheet.imports().map(|i| i.url.as_str()).collect::<Vec<_>>(), ["a.css"]);
        let layered = parse_stylesheet("@import url(b.css) layer(x.y); @import 'c.css' layer;");
        let layers: Vec<_> = layered.imports().map(|i| i.layer.clone()).collect();
        assert_eq!(layers, [Some(vec!["x".to_owned(), "y".to_owned()]), Some(vec![])], "import layers are kept");
        let inner = parse_stylesheet("@import 'd.css'; a { color: red }").into_import_layer(Some(&["x".to_owned()]));
        assert_eq!(inner.imports().next().and_then(|i| i.layer.clone()), Some(vec!["x".to_owned()]), "nested imports join the layer");
        assert!(matches!(&inner.rules[1], CssRule::LayerBlock(l) if l.name == ["x"] && l.rules.len() == 1));
        let CssRule::Style(first) = &sheet.rules[1] else { panic!("style rule") };
        assert_eq!(first.selectors.selectors.len(), 2);
        let names: Vec<_> = first.declarations.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["color", "margin", "--x"]);
        assert!(first.declarations[1].important && !first.declarations[0].important);
        assert!(matches!(&sheet.rules[2], CssRule::Media(m) if m.rules.len() == 1));
        assert!(matches!(&sheet.rules[3], CssRule::Supports(s) if s.supported));
        assert!(matches!(&sheet.rules[4], CssRule::FontFace(f) if f.declarations.len() == 2));
        let CssRule::Keyframes(k) = &sheet.rules[5] else { panic!("keyframes") };
        assert_eq!(k.name, "spin");
        assert_eq!(k.keyframes[1].offsets, [0.5, 1.0]);
        // CSS Nesting: `g` desugars to `:is(f) g`, and the declaration after
        // it forms a rule of its own that follows it.
        let CssRule::Style(g) = &sheet.rules[6] else { panic!("nested style rule") };
        assert_eq!(g.declarations[0].name, "nested");
        assert_eq!(g.selectors.selectors.len(), 1);
        let CssRule::Style(f) = &sheet.rules[7] else { panic!("style rule f") };
        assert_eq!(f.declarations.len(), 1);
        assert_eq!(f.declarations[0].name, "color");
        // The unclosed last rule still parses.
        assert!(matches!(sheet.rules.last(), Some(CssRule::Style(h)) if h.declarations.len() == 1));
        // End of input closes an open `var(` too (CSS Syntax 3 §5.4.9).
        let open = parse_stylesheet("div\n{\n    width: var(--prop");
        let Some(CssRule::Style(d)) = open.rules.first() else { panic!("open var() rule") };
        assert_eq!(d.declarations.first().map(|d| crate::tokenizer::serialize(&d.value)).as_deref(), Some("var(--prop"));
        let om = cssom_rules("div\n{\n    width: var(--prop", RuleContext::Sheet, false);
        let body = om.first().and_then(|r| r.body.as_deref()).unwrap_or("");
        assert_eq!(crate::cssom::get_inline_property(body, "width"), "var(--prop", "the CSSOM body keeps it open");
    }
}
