#![forbid(unsafe_code)]
//! Style sheet, declaration list, media query and `@supports` parser.

#[path = "cascade_ext.rs"]
mod cascade_ext;
pub use cascade_ext::{cssom_rules, cssom_selector, is_page_margin, page_size_keywords, CssomRule, RuleContext, RuleKind};

use crate::selector::SelectorList;
use makepad_compact_str::CompactStr;
use crate::tokenizer::{block_end, component_end, tokenize, tokenize_spans, Token};
pub(crate) use crate::shorthand::trim as trim_ws;
pub use crate::function::{FunctionParameter, FunctionSignature};
pub use crate::media::*;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Stylesheet {
    pub rules: Vec<CssRule>,
}

/// Rebase both unquoted URL tokens and quoted URL functions, leaving local references alone.
pub(crate) fn rebase_value(value: &mut [Token], resolve: &mut dyn FnMut(&str) -> Option<String>) {
    for i in 0..value.len() {
        let at = match &value[i] {
            Token::Url(_) => i,
            Token::Function(n) if n.eq_ignore_ascii_case("url") || n.eq_ignore_ascii_case("src") => {
                let first = i + 1 + value[i + 1..].iter().take_while(|t| **t == Token::Whitespace).count();
                if !matches!(value.get(first), Some(Token::String(_))) { continue; }
                first
            }
            _ => continue,
        };
        if let Token::Url(url) | Token::String(url) = &mut value[at] {
            if !url.is_empty() && !url.starts_with('#') {
                if let Some(absolute) = resolve(url) { *url = absolute.into(); }
            }
        }
    }
}

/// A sheet can be parsed before a script registers a custom property. Keep its URL
/// resolutions available until the winning declaration's syntax is known.
pub(crate) type SheetUrls = std::sync::Arc<std::collections::HashMap<String, String>>;

impl Stylesheet {
    /// Rebase declarations against the stylesheet. Untyped custom properties keep their URLs
    /// as written, while typed ones apply the sheet's resolutions after substitution.
    pub fn rebase_urls(&mut self, resolve: &mut dyn FnMut(&str) -> Option<String>) {
        fn declarations(list: &mut [Declaration], resolve: &mut dyn FnMut(&str) -> Option<String>) {
            for decl in list.iter_mut().filter(|d| !d.name.starts_with("--")) {
                rebase_value(&mut decl.value, resolve);
            }
        }
        fn visit<'a>(rules: &'a mut [CssRule], resolve: &mut dyn FnMut(&str) -> Option<String>,
            custom: &mut Vec<&'a mut StyleRule>) {
            for rule in rules {
                match rule {
                    CssRule::Style(r) => {
                        declarations(&mut r.declarations, resolve);
                        if r.declarations.iter().any(|d| d.name.starts_with("--")) { custom.push(r); }
                    }
                    CssRule::FontFace(r) => {
                        declarations(&mut r.declarations, resolve);
                    }
                    CssRule::Keyframes(r) => {
                        for frame in &mut r.keyframes { declarations(&mut frame.declarations, resolve); }
                    }
                    CssRule::Property(r) => {
                        if r.syntax != crate::Syntax::Universal {
                            if let Some(init) = &mut r.initial { rebase_value(std::sync::Arc::make_mut(init).as_mut_slice(), resolve); }
                        }
                    }
                    _ => if let Some(inner) = rule.children_mut() { visit(inner, resolve, custom); },
                }
            }
        }
        let mut custom = Vec::new();
        visit(&mut self.rules, resolve, &mut custom);
        let mut urls = std::collections::HashMap::new();
        for r in &mut custom {
            for d in r.declarations.iter_mut().filter(|d| d.name.starts_with("--")) {
                rebase_value(&mut d.value, &mut |url| {
                    if !urls.contains_key(url) {
                        if let Some(absolute) = resolve(url).filter(|s| s != url) {
                            urls.insert(url.to_owned(), absolute);
                        }
                    }
                    None
                });
            }
        }
        let urls = (!urls.is_empty()).then(|| std::sync::Arc::new(urls));
        for r in custom { r.custom_urls = urls.clone(); }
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
                if let CssRule::Scope(s) = rule {
                    if s.start.is_none() { s.start = Some(root()); }
                }
                if let Some(inner) = rule.children_mut() { visit(inner, root); }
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

impl CssRule {
    pub(crate) fn children_mut(&mut self) -> Option<&mut Vec<CssRule>> {
        match self {
            Self::Media(r) => Some(&mut r.rules),
            Self::Supports(r) => Some(&mut r.rules),
            Self::Container(r) => Some(&mut r.rules),
            Self::LayerBlock(r) => Some(&mut r.rules),
            Self::Scope(r) => Some(&mut r.rules),
            _ => None,
        }
    }
}

/// The name of the declaration that marks a [`StyleRule`] without selectors as
/// `@position-try --name { ... }` (CSS Anchor Positioning 1 §4.3), its value the
/// name. Such a rule matches no element, and travels with a sheet's rules
/// through whatever regroups them.
const POSITION_TRY: &str = "@position-try";
/// Likewise for `@function`: the value is the whole prelude and block, which
/// the engine parses when it adds the rule.
const FUNCTION: &str = "@function";

/// The marker rule for a valid `@function`.
fn function_rule(prelude: &[Token], block: &[Token]) -> Option<CssRule> {
    FunctionSignature::parse(prelude)?.check(|_, _| {})?;
    let mut value = prelude.to_vec();
    value.push(Token::LeftBrace);
    value.extend_from_slice(block);
    let declarations = vec![Declaration { name: FUNCTION.into(), value, important: false, raw: None }];
    Some(CssRule::Style(StyleRule { selectors: SelectorList::default(), declarations, custom_urls: None }))
}

impl StyleRule {
    /// Like the @function marker, travels through sheet cloning and URL rebasing
    /// without exposing a synthetic selector or property to authors.
    pub(crate) fn marker(kind: &str, head: &[Token], body: &[Token]) -> Self {
        let field = |name: &str, value: &[Token]| Declaration {
            name: name.into(), value: value.to_vec(), important: false, raw: None,
        };
        Self { selectors: Default::default(), custom_urls: None, declarations: vec![field(kind, head), field("@body", body)] }
    }

    /// The parsed `@function` of a marker rule.
    pub(crate) fn function(&self) -> Option<crate::function::Function> {
        let mark = self.declarations.first().filter(|d| self.selectors.selectors.is_empty() && d.name == FUNCTION)?;
        let brace = mark.value.iter().position(|t| *t == Token::LeftBrace)?;
        crate::function::parse_function(&mark.value[..brace], &mark.value[brace + 1..])
    }

    /// The name and declarations of a `@position-try` rule.
    pub(crate) fn position_try(&self) -> Option<(&str, &[Declaration])> {
        let (mark, declarations) = self.declarations.split_first()?;
        match mark.value.as_slice() {
            [Token::Ident(name)] if self.selectors.selectors.is_empty() && mark.name == POSITION_TRY => {
                Some((name, declarations))
            }
            _ => None,
        }
    }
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
    pub(crate) custom_urls: Option<SheetUrls>,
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
    /// The rule applies when any of these matches.
    pub(crate) conditions: Vec<crate::container_query::ContainerCondition>,
    pub rules: Vec<CssRule>,
    /// This is `@starting-style`: no container is queried, and the rules apply only
    /// under a [`crate::StartingStyleGuard`].
    pub(crate) starting: bool,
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
    pub name: CompactStr,
    pub value: Vec<Token>,
    pub important: bool,
    /// Original spelling for custom values with significant trivia, and for
    /// every pending-substitution value (CSS Variables 1 §3: it serializes as written).
    pub raw: Option<std::sync::Arc<str>>,
}

const _: () = assert!(std::mem::size_of::<Declaration>() <= 72);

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
            // Shorthand components and unitless lengths need the property's grammar.
            None if matches!(self.name.as_str(), "animation-range-start" | "animation-range-end" | "animation-timeline"
                | "border" | "border-top" | "border-right" | "border-bottom" | "border-left" | "border-block" | "border-inline"
                | "border-color" | "border-block-color" | "border-inline-color" | "outline")
                || matches!(self.value.as_slice(), [Token::Number { value: 0.0, .. }]) && !self.name.starts_with("--") => {
                crate::cssom_specified::serialize_specified_property(&self.name, &self.value)
                    .unwrap_or_else(|| crate::tokenizer::serialize(&self.value)).into()
            }
            None if !self.name.starts_with("--") && self.value.iter().any(escape) => {
                let last = self.value.iter().rposition(|t| *t != Token::Whitespace);
                let escaped: Vec<Token> = self.value.iter().enumerate().map(|(i, t)| match t {
                    Token::Ident(s) if Some(i) == last && s.ends_with(' ') => {
                        let text = crate::cssom::css_escape(s);
                        Token::Ident(format_args!("{}\\20", text.strip_suffix("\\ ").unwrap_or(&text)).into())
                    }
                    Token::Ident(s) => Token::Ident(crate::cssom::css_escape(s).into()),
                    Token::Function(s) => Token::Function(crate::cssom::css_escape(s).into()),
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
    pub(crate) fn raw(self, value: &[Token], keep: bool) -> Option<std::sync::Arc<str>> {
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
    let b = text.as_bytes();
    let ends_with = |i: usize, w: &[u8]| i >= w.len() && b[i - w.len()..i].eq_ignore_ascii_case(w);
    text.contains('\\') || text.match_indices('(').any(|(i, _)| {
        crate::attr_ns::SUBSTITUTIONS.iter().any(|(w, _)| ends_with(i, w.as_bytes()))
    })
}

fn significant_trivia(text: &str) -> bool {
    text.contains("/*") || text.contains("  ") || text.contains(['\t', '\n', '\r', '\x0c', '\''])
}

fn with_source<T>(text: &str, parse: impl FnOnce(&[Token], Option<Source>) -> T) -> T {
    // @apply arguments also preserve the author's spelling, including quotes.
    if !significant_trivia(text) && !may_substitute(text)
        && !text.match_indices('@').any(|(i, _)| text.get(i..i + 6).is_some_and(|s| s.eq_ignore_ascii_case("@apply"))) {
        return parse(&tokenize(text), None);
    }
    let mut ends = Vec::new();
    let (tokens, offsets) = tokenize_spans(text, &mut ends);
    parse(&tokens, Some(Source { text, tokens: &tokens, offsets: &offsets, ends: &ends }))
}

pub fn parse_stylesheet(css: &str) -> Stylesheet {
    let _namespaces = crate::selector::NamespaceScope::enter();
    with_source(css, |t, src| {
        // Layer order may have been established by an earlier sheet. Only
        // the engine has the complete definition registry for @apply.
        let mixins = if t.iter().any(|t| matches!(t, Token::AtKeyword(n) if n.eq_ignore_ascii_case("private"))) {
            crate::mixin::Context::Private
        } else { crate::mixin::Context::Plain };
        Stylesheet { rules: Parser { src, mixins, depth: 0 }.parse_rule_list(t) }
    })
}

/// Parses the contents of a `style` attribute.
pub fn parse_inline_style(css: &str) -> Vec<Declaration> {
    let mut decls = with_source(css, |tokens, src| declaration_list(tokens, src, List::Inline));
    let mut system_reset = None;
    // CSSOM inline-style serialization appends a trailing `;` after each declaration.
    // When a non-custom property ends with an unclosed `(`, `[` or `{` at EOF (valid per
    // CSS Syntax 3 §5.4.8), that trailing `;` was absorbed into the unclosed block; strip
    // it and auto-close the open delimiters so parsers and subsequent edits see balanced tokens.
    for (index, d) in decls.iter_mut().enumerate() {
        if d.name.starts_with("--") {
            continue;
        }
        if d.name == "font" && crate::fonts_props::system_font(&d.value).is_some() {
            system_reset = Some((index, d.important));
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
    // A system font replaces the entire font group with opaque values. Keeping
    // a shadowed longhand would turn a later CSSOM write of its old value into
    // a no-op, even though the system font had reset it.
    if let Some((index, important)) = system_reset.filter(|(i, _)| *i > 0) {
        let rest = decls.split_off(index);
        decls.retain(|d| {
            if d.important && !important { return true; }
            let name = crate::prop_id::canonical_property(&d.name);
            !matches!(name, "font" | "font-variant")
                && !crate::PropId::from_name(name).is_some_and(|id| crate::fonts_props::FONT.contains(&id))
        });
        decls.extend(rest);
    }
    decls
}

/// CSS Syntax 3 §5.4. The list grammar determines which separators are
/// significant, and whether a braced component belongs to a declaration.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum List {
    Sheet,
    Group,
    Keyframes,
    Nested,
    Declarations,
    Inline,
    Cssom { declarations: bool },
    Mixins,
}

pub(crate) struct Item<'a> {
    pub head: &'a [Token],
    pub body: Option<&'a [Token]>,
    /// Original spelling including the block or semicolon, for deferred @apply.
    pub full: &'a [Token],
}

pub(crate) fn items(tokens: &[Token], list: List) -> impl Iterator<Item = Item<'_>> {
    let statements = !matches!(list, List::Sheet | List::Group | List::Keyframes);
    let comments = matches!(list, List::Sheet | List::Cssom { .. } | List::Mixins);
    let braced_values = matches!(list, List::Nested | List::Declarations | List::Cssom { declarations: true });
    let mut i = 0;
    std::iter::from_fn(move || {
        while let Some(t) = tokens.get(i) {
            if *t != Token::Whitespace && !(statements && *t == Token::Semicolon)
                && !(comments && matches!(t, Token::Cdo | Token::Cdc)) {
                break;
            }
            i += 1;
        }
        let start = i;
        let first = tokens.get(i)?;
        let at_rule = list != List::Keyframes && matches!(first, Token::AtKeyword(_));
        let braces_are_data = match list {
            // Inline styles consume even invalid declarations up to the semicolon.
            List::Inline => !at_rule,
            List::Declarations => matches!(first, Token::Ident(n) if n.starts_with("--") || n.eq_ignore_ascii_case("initial-value")),
            List::Nested | List::Mixins | List::Cssom { declarations: true } => {
                crate::nesting::looks_like_custom_property(&tokens[start..])
            }
            _ => false,
        };
        while let Some(t) = tokens.get(i) {
            if *t == Token::Semicolon && (statements || at_rule) { break; }
            if *t == Token::LeftBrace && !braces_are_data
                && !(braced_values && is_whole_value_block(tokens, start, i, list != List::Nested)) {
                break;
            }
            i = component_end(tokens, i);
        }
        let head = &tokens[start..i];
        let body = if tokens.get(i) == Some(&Token::LeftBrace) {
            let end = block_end(tokens, i);
            let block = &tokens[i + 1..end];
            i = end;
            Some(block)
        } else {
            None
        };
        i = (i + 1).min(tokens.len());
        Some(Item { head, body, full: &tokens[start..i] })
    })
}

pub(crate) fn block_items(tokens: &[Token], declarations: bool) -> impl Iterator<Item = (&[Token], Option<&[Token]>)> {
    items(tokens, List::Cssom { declarations }).map(|item| (item.head, item.body))
}

struct Parser<'a> {
    depth: usize,
    mixins: crate::mixin::Context<'a>,
    src: Option<Source<'a>>,
}

impl Parser<'_> {
    fn parse_rule_list(&self, tokens: &[Token]) -> Vec<CssRule> {
        let mut rules = Vec::new();
        let top_level = self.depth == 0;
        let mut imports_allowed = top_level;
        let list = if top_level { List::Sheet } else { List::Group };
        for item in items(tokens, list) {
            if let [Token::AtKeyword(name), prelude @ ..] = item.head {
                self.parse_at_rule(&crate::values::lowercase(name), prelude, item.body, &mut rules, &mut imports_allowed);
            } else if let Some(block) = item.body {
                if crate::nesting::parse_style_rule(item.head, block, &mut rules, self.src, self.mixins) {
                    imports_allowed = false;
                }
            }
        }
        rules
    }

    fn sub_rules(&self, block: &[Token]) -> Vec<CssRule> {
        if self.depth + 1 >= crate::nesting::MAX_NEST_DEPTH { return Vec::new(); }
        Parser { depth: self.depth + 1, ..*self }.parse_rule_list(block)
    }

    fn parse_at_rule(&self, name: &str, prelude: &[Token], block: Option<&[Token]>,
        rules: &mut Vec<CssRule>, imports_allowed: &mut bool) {
        let top_level = self.depth == 0;
        match (name, block) {
            ("charset", None) => {}
            // Before every rule but `@charset`, `@import` and layer statements.
            ("namespace", None) if *imports_allowed => {
                crate::selector::declare_namespace(prelude);
            }
            ("import", None) if *imports_allowed && !crate::selector::has_namespaces() => {
                if let Some(rule) = parse_import(prelude) {
                    rules.push(CssRule::Import(rule));
                }
            }
            ("import", None) => {}
            ("layer", None) => {
                if let Some(statement) = layer_statement(prelude) {
                    if crate::selector::has_namespaces() { *imports_allowed = false; }
                    rules.push(statement);
                }
            }
            // Rules handled outside the style cascade still end the sheet's preamble.
            ("page" | "font-feature-values" | "font-palette-values" | "view-transition", Some(_)) => {
                *imports_allowed = false;
            }
            ("custom-media", None) if top_level => {
                if let Some((_, query)) = custom_media(prelude) {
                    *imports_allowed = false;
                    rules.push(CssRule::Style(StyleRule::marker("@custom-media", &trim_ws(prelude)[..1], query)));
                }
            }
            ("location", Some(b)) if top_level => {
                if matches!(crate::navigation::Location::parse(prelude), Some(crate::navigation::Location::Named(_))) {
                    *imports_allowed = false;
                    rules.push(CssRule::Style(StyleRule::marker("@location", trim_ws(prelude), b)));
                }
            }
            ("starting-style", Some(_)) if !trim_ws(prelude).is_empty() => {}
            ("media" | "supports" | "container" | "starting-style" | "layer" | "scope", Some(b)) => {
                *imports_allowed = false;
                if let Some(mut rule) = group_rule(name, prelude, self.src, || scope_prelude_in(prelude, false)) {
                    if let CssRule::Scope(scope) = &mut rule {
                        let mut frame = crate::mixin::Frame::new(self.mixins);
                        crate::nesting::parse_scoped_block(b, 0, &mut scope.rules, self.src, &mut frame);
                    } else if let Some(inner) = rule.children_mut() {
                        *inner = self.sub_rules(b);
                    }
                    rules.push(rule);
                }
            }
            ("keyframes" | "-webkit-keyframes" | "-moz-keyframes" | "font-face" | "function" | "property", Some(b)) => {
                *imports_allowed = false;
                rules.extend(definition_rule(name, prelude, b, self.src));
            }
            ("counter-style", Some(b)) => {
                *imports_allowed = false;
                if let Some(name) = crate::counter_style::rule_name(trim_ws(prelude)) {
                    let mut declarations = parse_declaration_list_in(b, self.src);
                    declarations.insert(0, Declaration { name: "@counter-style".into(), value: vec![Token::Ident(name.into())], important: false, raw: None });
                    rules.push(CssRule::Style(StyleRule { selectors: SelectorList::default(), declarations, custom_urls: None }));
                }
            }
            ("position-try", Some(b)) => {
                *imports_allowed = false;
                if let [t @ Token::Ident(name)] = trim_ws(prelude) {
                    if name.starts_with("--") && name.len() > 2 {
                        // `!important` declarations are invalid in the rule.
                        let mut declarations = parse_declaration_list_in(b, self.src);
                        declarations.retain(|d| !d.important);
                        let name = crate::tokenizer::serialize(std::slice::from_ref(t));
                        let value = vec![Token::Ident(name.into())];
                        declarations.insert(0, Declaration { name: POSITION_TRY.into(), value, important: false, raw: None });
                        rules.push(CssRule::Style(StyleRule { selectors: SelectorList::default(), declarations, custom_urls: None }));
                    }
                }
            }
            ("mixin", Some(b)) => {
                *imports_allowed = false;
                rules.push(CssRule::Style(StyleRule::marker("@mixin", prelude, b)));
            }
            _ => {}
        }
    }
}

pub(crate) fn layer_statement(prelude: &[Token]) -> Option<CssRule> {
    let names = crate::values::comma_items(prelude).map(|n| layer_name(trim_ws(n))).collect::<Option<_>>()?;
    Some(CssRule::LayerStatement(LayerStatementRule { names }))
}

/// Name-defining rules inside an @scope apply globally, just like rules in the stylesheet.
pub(crate) fn definition_rule(name: &str, prelude: &[Token], block: &[Token], src: Option<Source>) -> Option<CssRule> {
    match name {
        "keyframes" | "-webkit-keyframes" | "-moz-keyframes" => parse_keyframes(prelude, block, src).map(CssRule::Keyframes),
        "font-face" => Some(CssRule::FontFace(FontFaceRule { declarations: parse_declaration_list_in(block, src) })),
        "property" => crate::registered::parse_property_rule(prelude, block).map(CssRule::Property),
        "function" => function_rule(prelude, block),
        _ => None,
    }
}

/// Validate a grouping rule before recursing into its body. The caller supplies the
/// context-dependent interpretation of the scope selector.
pub(crate) fn group_rule(name: &str, prelude: &[Token], src: Option<Source>,
    scope: impl FnOnce() -> Option<(Option<SelectorList>, Option<SelectorList>)>) -> Option<CssRule> {
    let rules = Vec::new();
    Some(match name {
        "media" => CssRule::Media(MediaRule { query: parse_media_query_list(prelude), rules }),
        "supports" => CssRule::Supports(SupportsRule { supported: crate::cssom::eval_supports_tokens(prelude), rules }),
        "container" => CssRule::Container(ContainerRule::parse(prelude, src)?),
        "starting-style" if trim_ws(prelude).is_empty() => CssRule::Container(ContainerRule::starting_style(rules)),
        "layer" => {
            let p = trim_ws(prelude);
            let name = if p.is_empty() { Vec::new() } else { layer_name(p)? };
            CssRule::LayerBlock(LayerBlockRule { name, rules })
        }
        "scope" => {
            let (start, end) = scope()?;
            CssRule::Scope(ScopeRule { start, end, rules })
        }
        _ => return None,
    })
}

/// `<ident> [ '.' <ident> ]*` with nothing between the parts (Cascade 5 §6.1).
pub(crate) fn layer_name(t: &[Token]) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for (i, tok) in t.iter().enumerate() {
        match (i % 2, tok) {
            (0, Token::Ident(n)) => out.push(n.to_string()),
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

pub(crate) fn scope_prelude_in(prelude: &[Token], nested: bool) -> Option<(Option<SelectorList>, Option<SelectorList>)> {
    let (start, end) = scope_bounds(prelude)?;
    let parse = |tokens: &[Token], relative: bool| {
        let relative_tokens;
        let tokens = if relative {
            relative_tokens = crate::nesting::desugar_scope_selector(tokens, true);
            &relative_tokens[..]
        } else { tokens };
        let mut list = crate::selector::parse_selector_list_forgiving(tokens);
        if list.selectors.len() != crate::values::comma_items(tokens).count() || list.selectors.is_empty() {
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

pub(crate) fn scope_bounds(prelude: &[Token]) -> Option<(Option<&[Token]>, Option<&[Token]>)> {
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
        [Token::String(u), rest @ ..] | [Token::Url(u), rest @ ..] => (u.to_string(), None, rest),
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

pub(crate) fn keyframes_name(tokens: &[Token]) -> Option<&str> {
    match trim_ws(tokens) {
        [Token::String(s)] if !s.is_empty() => Some(s),
        v => crate::effects::custom_ident(v, &["none"]),
    }
}

fn keyframe_percentages(tokens: &[Token]) -> Option<Vec<(Option<&str>, f32)>> {
    crate::values::comma_items(tokens).map(|part| {
        let part = trim_ws(part);
        match part {
            [Token::Ident(s)] if s.eq_ignore_ascii_case("from") => return Some((None, 0.)),
            [Token::Ident(s)] if s.eq_ignore_ascii_case("to") => return Some((None, 100.)),
            _ => {}
        }
        let (range, value) = match part {
            [Token::Ident(s), rest @ ..] if crate::anim::range::NAMES.iter().any(|n| s.eq_ignore_ascii_case(n)) =>
                (Some(s.as_str()), trim_ws(rest)),
            _ => (None, part),
        };
        let pct = crate::calc::parse_percentage(value, &Default::default())?;
        (range.is_some() || (0.0..=100.0).contains(&pct)).then_some((range, pct))
    }).collect()
}

pub fn keyframe_selector(tokens: &[Token]) -> Option<String> {
    Some(keyframe_percentages(tokens)?.into_iter().map(|(range, pct)| match range {
        Some(name) => format!("{} {pct}%", name.to_ascii_lowercase()),
        None => format!("{pct}%"),
    }).collect::<Vec<_>>().join(", "))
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

fn parse_keyframes(prelude: &[Token], block: &[Token], src: Option<Source>) -> Option<KeyframesRule> {
    let name = keyframes_name(prelude)?.to_owned();
    let mut keyframes = Vec::new();
    for item in items(block, List::Keyframes) {
        let Some(body) = item.body else { continue };
        let Some(keys) = keyframe_percentages(item.head) else { continue };
        // A document timeline has no named ranges.
        let offsets: Vec<_> = keys.into_iter().filter_map(|(range, k)| range.is_none().then_some(k / 100.)).collect();
        if offsets.is_empty() { continue; }
        let declarations = keyframe_declarations(body, src);
        keyframes.push(Keyframe { offsets, declarations });
    }
    Some(KeyframesRule { name, keyframes })
}

/// Parses the contents of a declaration block.
pub fn parse_declaration_list(tokens: &[Token]) -> Vec<Declaration> {
    parse_declaration_list_in(tokens, None)
}

pub(crate) fn parse_declaration_list_in(tokens: &[Token], src: Option<Source>) -> Vec<Declaration> {
    declaration_list(tokens, src, List::Declarations)
}

fn declaration_list(tokens: &[Token], src: Option<Source>, list: List) -> Vec<Declaration> {
    let mut out = Vec::with_capacity(declaration_bound(tokens));
    out.extend(items(tokens, list).filter(|item| item.body.is_none())
        .filter_map(|item| parse_declaration(item.head, src)));
    out
}

/// The most declarations a block of only declarations can hold; 0, for no estimate, when it
/// has a `{}` block.
pub(crate) fn declaration_bound(tokens: &[Token]) -> usize {
    let (mut ends, mut colons) = (0, 0);
    let tokens = trim_ws(tokens);
    for token in tokens {
        match token {
            Token::LeftBrace => return 0,
            Token::Semicolon => ends += 1,
            Token::Colon => colons += 1,
            _ => {}
        }
    }
    (ends + usize::from(tokens.last() != Some(&Token::Semicolon))).min(colons)
}

/// True when the `{}` block at `open` is all of the value of the declaration starting at
/// `start` (CSS Syntax 3 §5.5.6): `name: {…}`, maybe `!important`.
fn is_whole_value_block(t: &[Token], start: usize, open: usize, allow_important: bool) -> bool {
    let named = matches!(trim_ws(&t[start..open]), [Token::Ident(_), rest @ ..] if matches!(trim_ws(rest), [Token::Colon]));
    if !named { return false; }
    match t.get(block_end(t, open) + 1..).unwrap_or_default().iter().find(|t| **t != Token::Whitespace) {
        None | Some(Token::Semicolon) => true,
        Some(Token::Delim('!')) => allow_important,
        _ => false,
    }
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
    // The initial-value descriptor takes a <declaration-value>, including the empty one.
    if value.is_empty() && !custom && !raw_name.eq_ignore_ascii_case("initial-value") {
        return None;
    }
    let name = if custom { raw_name.clone() } else { crate::values::lowercase(raw_name).into() };
    let mut val_vec = if name == "src" {
        crate::font_face::source_value(value)?
    } else if !crate::values::valid_declaration_value(value, false) {
        return None;
    } else if custom && value.is_empty() {
        vec![Token::Whitespace]
    } else {
        value.to_vec()
    };
    crate::transform::webkit_unitless_px(&name, &mut val_vec);
    // A function result is a descriptor. Its random keys belong to the
    // typed result or, if untyped, to the property that receives it.
    if !custom && name != "result" {
        crate::random_fn::canonicalize_random(&name, &mut val_vec);
    }
    let pending = crate::attr_ns::contains_subst(value);
    // A pending substitution, custom or not, keeps its function case and number spelling.
    let raw = if custom || pending { src.and_then(|s| s.raw(value, pending)) } else { None };
    Some(Declaration { name, value: val_vec, important, raw })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn braced_values_and_rule_boundaries_follow_the_list_grammar() {
        let tokens = tokenize("--x: { a: b }; f:hover { opacity: 0 } color: blue; @media all {} top: 0");
        let heads = |list| items(&tokens, list).map(|item| {
            (crate::tokenizer::serialize(trim_ws(item.head)), item.body.is_some())
        }).collect::<Vec<_>>();
        let nested = heads(List::Nested);
        assert_eq!(nested.len(), 5);
        assert_eq!(nested[1], ("f:hover".into(), true));
        assert_eq!(nested[2], ("color: blue".into(), false));
        assert_eq!(nested[3], ("@media all".into(), true));
        assert_eq!(heads(List::Inline).len(), 4);
        let tokens = tokenize("color: {x} !important; color: {y};");
        let blocks = |list| items(&tokens, list).filter(|item| item.body.is_some()).count();
        assert_eq!(blocks(List::Declarations), 0);
        assert_eq!(blocks(List::Nested), 1);
        assert_eq!(blocks(List::Cssom { declarations: false }), 2);
    }

    #[test]
    fn inline_declaration_recovery_pairs_braces() {
        let decls = parse_inline_style("width: 2px; { height: 1px; { top: 0 } } width: 3px; color: red");
        assert_eq!(decls.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), ["width", "color"]);
        assert_eq!(decls[0].value, tokenize("2px"));
    }

    #[test]
    fn border_declaration_text_uses_specified_colors_and_order() {
        let decls = parse_inline_style("border: solid #abc 2px; border-left: #fff dashed; border-color: #000 #000; outline: var(--edge)");
        let text = decls.iter().map(|d| d.declaration_value_text()).collect::<Vec<_>>();
        assert_eq!(text, ["2px solid rgb(170, 187, 204)", "dashed rgb(255, 255, 255)", "rgb(0, 0, 0)", "var(--edge)"]);
    }

    #[test]
    fn keyframes_share_name_validation_and_selectors() {
        let css = r#"@keyframes none {} @keyframes "" {} @keyframes k extra {}
                     @keyframes "none" { entry 20%, calc(25% + 25%) { opacity:.4; animation-delay:1s } }"#;
        let sheet = parse_stylesheet(css);
        let [CssRule::Keyframes(rule)] = sheet.rules.as_slice() else { panic!("only the quoted name is valid") };
        assert_eq!(rule.name, "none");
        assert_eq!(rule.keyframes[0].offsets, [0.5]);
        assert_eq!(rule.keyframes[0].declarations.len(), 1);
        let rules = cssom_rules(css, RuleContext::Sheet, false);
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].children[0].prelude, "entry 20%, 50%");
        assert!(keyframe_selector(&tokenize("10%, 120%")).is_none());
        assert!(keyframe_selector(&tokenize("exit 10px")).is_none());
        assert_eq!(crate::get_inline_property("animation: slide paused 400ms step-end, 'none' 1s", "animation"),
            "400ms steps(1) paused slide, 1s \"none\"");
    }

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
