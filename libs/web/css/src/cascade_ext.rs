#![forbid(unsafe_code)]
//! CSSOM keeps grouping and nested style rules in their authored tree.
//! The cascade desugars selectors, so its flattened style rules cannot supply selectorText.

use super::{FunctionParameter, FunctionSignature, block_items, layer_name, parse_declaration, scope_prelude_in, scope_bounds, trim_ws, Source};
use crate::tokenizer::{block_end, serialize, serialize_into, Token};
use crate::values::comma_items;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RuleContext { Sheet, Group, Scope, Style, Mixin, Keyframes }

impl RuleContext {
    fn style(self) -> bool { matches!(self, Self::Style | Self::Mixin) }
}

#[derive(Clone)]
pub enum RuleKind {
    Style,
    Scope { start: Option<String>, end: Option<String> },
    LayerBlock(String),
    LayerStatement(Vec<String>),
    Import { layer: Option<String>, media: Vec<String> },
    Media,
    CustomMedia,
    Supports,
    Container,
    StartingStyle,
    FontFace,
    Navigation,
    Location,
    Mixin,
    Private,
    Apply,
    Contents,
    NestedDeclarations,
    Keyframes(String),
    Keyframe,
    Other,
}

impl RuleKind {
    pub fn interface(&self) -> &'static str {
        match self {
            Self::Style | Self::Private => "CSSStyleRule", Self::Scope { .. } => "CSSScopeRule",
            Self::LayerBlock(_) => "CSSLayerBlockRule", Self::LayerStatement(_) => "CSSLayerStatementRule",
            Self::Import { .. } => "CSSImportRule", Self::Media => "CSSMediaRule",
            Self::Keyframes(_) => "CSSKeyframesRule", Self::Keyframe => "CSSKeyframeRule",
            Self::Navigation => "CSSConditionRule",
            Self::Mixin => "CSSGroupingRule",
            Self::Apply | Self::Contents | Self::Location | Self::CustomMedia => "CSSRule",
            Self::NestedDeclarations => "CSSNestedDeclarations", Self::FontFace => "CSSFontFaceRule", Self::Supports => "CSSSupportsRule", Self::Container => "CSSContainerRule", Self::StartingStyle => "CSSStartingStyleRule", Self::Other => "CSSRule",
        }
    }
}

#[derive(Clone)]
pub struct CssomRule {
    pub kind: RuleKind,
    pub text: String,
    pub prelude: String,
    pub body: Option<String>,
    pub children: Vec<CssomRule>,
    pub child_context: RuleContext,
}

impl CssomRule {
    pub fn refresh(&mut self) {
        // A style block assigned as text takes declarations only: nested rules are not part of it.
        if matches!(self.kind, RuleKind::Style | RuleKind::NestedDeclarations) {
            if let Some(body) = self.body.as_mut().filter(|b| b.contains('{')) {
                *body = super::with_source(body, |tokens, src| parse_list(tokens, RuleContext::Style, 0, true, false, src).0);
            }
        }
        let declarations = self.body.as_deref().unwrap_or("");
        if matches!(self.kind, RuleKind::NestedDeclarations) {
            self.text = declarations.to_owned();
            return;
        }
        if self.body.is_some() && self.children.is_empty() {
            self.text = if declarations.is_empty() { format!("{} {{ }}", self.prelude) }
                else { format!("{} {{ {} }}", self.prelude, declarations) };
        } else if matches!(self.kind, RuleKind::Other) && self.prelude.split_whitespace().next() == Some("@page") {
            // CSSOM serializes margin rules inline after the page declarations.
            let body = std::iter::once(declarations).chain(self.children.iter().map(|r| r.text.as_str()))
                .filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
            self.text = format!("{} {{ {body} }}", self.prelude);
        } else {
            // CSSOM "serialize a CSS rule": each child's text is indented once, at its first line.
            let mut s = format!("{} {{\n", self.prelude);
            for child in std::iter::once(declarations).chain(self.children.iter().map(|r| r.text.as_str())).filter(|c| !c.is_empty()) {
                s.push_str("  ");
                s.push_str(child);
                s.push('\n');
            }
            s.push('}');
            self.text = s;
        }
    }
}

fn layer(tokens: &[Token]) -> Option<String> {
    Some(layer_name(trim_ws(tokens))?.iter().map(|s| crate::cssom::css_escape(s)).collect::<Vec<_>>().join("."))
}

/// Trim whitespace immediately inside functional pseudo-elements in a serialized selector.
fn trim_pseudo_element_args(s: &str) -> String {
    if !s.contains("::") { return s.to_owned(); }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.char_indices().peekable();
    let mut parens = Vec::new();
    while let Some((start, c)) = chars.next() {
        if c.is_ascii_whitespace() {
            while chars.next_if(|(_, c)| c.is_ascii_whitespace()).is_some() {}
            let end = chars.peek().map_or(s.len(), |&(i, _)| i);
            if !(matches!(chars.peek(), Some((_, ')'))) && parens.last() == Some(&true)) {
                out.push_str(&s[start..end]);
            }
            continue;
        }
        out.push(c);
        match c {
            '/' if chars.next_if(|&(_, c)| c == '*').is_some() => {
                out.push('*');
                while let Some((_, c)) = chars.next() {
                    out.push(c);
                    if c == '*' && chars.next_if(|&(_, c)| c == '/').is_some() {
                        out.push('/');
                        break;
                    }
                }
            }
            '\\' => { if let Some((_, escaped)) = chars.next() { out.push(escaped); } }
            '"' | '\'' => {
                while let Some((_, q)) = chars.next() {
                    out.push(q);
                    if q == c { break; }
                    if q == '\\' {
                        if let Some((_, escaped)) = chars.next() { out.push(escaped); }
                    }
                }
            }
            ':' if chars.next_if(|&(_, c)| c == ':').is_some() => {
                out.push(':');
                let name_start = out.len();
                while let Some((_, c)) = chars.next_if(|&(_, c)| c.is_alphanumeric() || matches!(c, '-' | '_') || !c.is_ascii()) {
                    out.push(c);
                }
                if out.len() > name_start && chars.next_if(|&(_, c)| c == '(').is_some() {
                    out.push('(');
                    parens.push(true);
                    while chars.next_if(|(_, c)| c.is_ascii_whitespace()).is_some() {}
                }
            }
            '(' => parens.push(false),
            ')' => { parens.pop(); }
            _ => {}
        }
    }
    out
}

/// `tokens` ready for [`serialize`]: names escaped again, and the `<an+b>` argument of each
/// `:nth-*()` in its canonical form (CSSOM §6.7.3): `n`, `-n`, `2n+1`, `-n-3`, `5`.
fn canonical_tokens(tokens: &[Token]) -> Vec<Token> {
    let mut out = Vec::with_capacity(tokens.len());
    let mut i = 0;
    let mut attribute = false;
    while i < tokens.len() {
        let t = &tokens[i];
        match t {
            Token::LeftBracket => attribute = true,
            Token::RightBracket => attribute = false,
            // A default namespace applies only to type and universal selectors.
            Token::Ident(prefix) if !attribute && tokens.get(i + 1) == Some(&Token::Delim('|'))
                && crate::selector::declared_prefix(prefix).is_some_and(|ns| ns == crate::selector::default_namespace()) => {
                i += 2;
                continue;
            }
            _ => {}
        }
        out.push(crate::cssom::escaped_token(t));
        let Token::Function(name) = t else { i += 1; continue };
        let end = block_end(tokens, i).min(tokens.len());
        let args = &tokens[i + 1..end];
        i += 1;
        if name.eq_ignore_ascii_case("link-to") {
            if let Some(location) = crate::navigation::Location::parse(args) {
                out.pop();
                out.push(Token::Function("link-to".into()));
                out.extend(crate::tokenizer::tokenize(&location.css()));
                i = end;
            }
            continue;
        }
        if name.eq_ignore_ascii_case("picker") && matches!(trim_ws(args), [Token::Ident(word)] if word.eq_ignore_ascii_case("select")) {
            out.push(Token::Ident("select".into()));
            i = end;
            continue;
        }
        if !["nth-child", "nth-last-child", "nth-of-type", "nth-last-of-type"].iter().any(|n| name.eq_ignore_ascii_case(n)) {
            continue;
        }
        let of_at = args.iter().position(|t| matches!(t, Token::Ident(w) if w.eq_ignore_ascii_case("of"))).unwrap_or(args.len());
        let anb = trim_ws(&args[..of_at]);
        let Some((a, b)) = crate::selector::parse_an_plus_b(anb) else { continue };
        let a_part = match a { 0 => String::new(), 1 => "n".into(), -1 => "-n".into(), a => format!("{a}n") };
        let text = match (a, b) {
            (0, b) => b.to_string(),
            (_, 0) => a_part,
            (_, b) if b > 0 => format!("{a_part}+{b}"),
            (_, b) => format!("{a_part}{b}"),
        };
        out.extend(crate::tokenizer::tokenize(&text));
        if of_at < args.len() {
            out.extend([Token::Whitespace, Token::Ident("of".into()), Token::Whitespace]);
            out.extend(canonical_tokens(trim_ws(&args[of_at + 1..])));
        }
        i = end;
    }
    out
}

pub fn cssom_selector(tokens: &[Token], ctx: RuleContext) -> Option<String> {
    let nested = ctx.style() || ctx == RuleContext::Scope;
    let relative = |arm: &[Token]| matches!(arm.first(), Some(Token::Delim('>' | '+' | '~')));
    // A top-level `&` is `:scope`; only a nested selector may also start with a combinator.
    let desugared;
    let validate = if nested || (tokens.contains(&Token::Delim('&')) && !comma_items(tokens).any(|a| relative(trim_ws(a)))) {
        desugared = crate::nesting::desugar_scope_selector(tokens, false);
        &desugared[..]
    } else { tokens };
    crate::selector::parse_selector_list(validate).ok()?;
    Some(comma_items(tokens).map(|arm| {
        let arm = trim_ws(arm);
        let text = trim_pseudo_element_args(&serialize(&canonical_tokens(arm)));
        // CSS Nesting §2.1: a relative nested selector is written with its `&`.
        if ctx.style() && (relative(arm) || !arm.contains(&Token::Delim('&'))) {
            format!("& {text}")
        } else { text }
    }).collect::<Vec<_>>().join(", "))
}

#[cfg(test)]
#[test]
fn cssom_selector_trims_pseudo_element_args() {
    for (input, expected) in [("::scroll-button( up )", "::scroll-button(up)"),
        ("div::scroll-button(  *)", "div::scroll-button(*)"), ("::picker( SELECT )", "::picker(select)")] {
        assert_eq!(cssom_selector(&crate::tokenizer::tokenize(input), RuleContext::Sheet).as_deref(), Some(expected));
    }
    for input in [":nth-child( 2n+1 )", "div  > .plain", "[title='::part( a )']", "p/* ::part( a ) */"] {
        assert_eq!(trim_pseudo_element_args(input), input);
    }
    assert_eq!(trim_pseudo_element_args("::part( f( x ) ' ) ' )"), "::part(f( x ) ' ) ')");
    for (input, expected) in [(":nth-child(1n+0)", ":nth-child(n)"), (":nth-of-type( +n + 7 )", ":nth-of-type(n+7)"),
        (":nth-last-child(-n\n- 1)", ":nth-last-child(-n-1)"), (":nth-child( 23n + 123 )", ":nth-child(23n+123)"),
        (":nth-child(-n+0)", ":nth-child(-n)"), (":nth-child(EVEN)", ":nth-child(2n)"), (":nth-child( odd )", ":nth-child(2n+1)"),
        (":nth-child(0n+5 of  .a:nth-child(N))", ":nth-child(5 of .a:nth-child(n))")] {
        assert_eq!(cssom_selector(&crate::tokenizer::tokenize(input), RuleContext::Sheet).as_deref(), Some(expected), "{input}");
    }
}

#[cfg(test)]
#[test]
fn cssom_rules_drop_invalid_container_preludes() {
    let count = |p: &str| cssom_rules(&format!("@container {p} {{}}"), RuleContext::Sheet, false).len();
    for valid in ["(width)", "foo not (width)", "(width: 100px), (height: 100px)", "normal (width)"] {
        assert_eq!(count(valid), 1, "{valid}");
    }
    for invalid in ["", "(width),", ",(width)", "(width),,(height)", "name screen", "none not (width)", "foo foo not (width)",
        "\"foo\" not (width)", "and not (width)"] {
        assert_eq!(count(invalid), 0, "{invalid}");
    }
}

/// `@supports` condition text, with `at-rule()`'s at-keyword in its canonical form.
fn supports_text(condition: &[Token]) -> String {
    let (mut out, mut from, mut i) = (String::new(), 0, 0);
    while i < condition.len() {
        if matches!(&condition[i], Token::Function(f) if f.eq_ignore_ascii_case("at-rule")) {
            let end = block_end(condition, i).min(condition.len());
            if let [Token::AtKeyword(name)] = trim_ws(&condition[i + 1..end]) {
                serialize_into(&mut out, &condition[from..=i]);
                out.push_str(&format!("@{})", crate::cssom::css_escape(name)));
                from = (end + 1).min(condition.len());
                i = from;
                continue;
            }
        }
        i += 1;
    }
    serialize_into(&mut out, &condition[from..]);
    out
}

fn import_rule(p: &[Token]) -> Option<(RuleKind, String)> {
    let (parsed, _) = super::import_condition(p)?;
    let end = if matches!(p.first(), Some(Token::Function(_))) { block_end(p, 0) + 1 } else { 1 };
    let mut rest = trim_ws(p.get(end..)?);
    let mut text = match &parsed.request {
        Some(request) => format!("@import {}", request.css()),
        None => format!("@import {}", crate::tokenizer::quoted_function("url", &parsed.url)),
    };
    let name = parsed.layer.map(|v| v.iter().map(|s| crate::cssom::css_escape(s)).collect::<Vec<_>>().join("."));
    if let Some(name) = &name {
        text.push_str(" layer");
        if !name.is_empty() { text.push_str(&format!("({name})")); }
        rest = trim_ws(&rest[(block_end(rest, 0) + 1).min(rest.len())..]);
    }
    let modifiers = rest;
    if parsed.scope.is_some() { rest = trim_ws(&rest[block_end(rest, 0) + 1..]); }
    if matches!(rest.first(), Some(Token::Function(f)) if f.eq_ignore_ascii_case("supports")) {
        rest = trim_ws(&rest[(block_end(rest, 0) + 1).min(rest.len())..]);
    }
    let modifiers = trim_ws(&modifiers[..modifiers.len() - rest.len()]);
    if !modifiers.is_empty() { text.push(' '); serialize_into(&mut text, modifiers); }
    // Serialize invalid queries individually, preserving adjacent valid queries.
    let mut media = Vec::new();
    if !rest.is_empty() {
        for (tokens, query) in comma_items(rest).zip(&parsed.media.queries) {
            let item = if matches!(query.condition, Some(crate::media::Condition::Invalid)) {
                "not all".to_owned()
            } else {
                serialize(trim_ws(tokens))
            };
            text.push_str(if media.is_empty() { " " } else { ", " });
            text.push_str(&item);
            media.push(item);
        }
    }
    Some((RuleKind::Import { layer: name, media }, text))
}

#[test]
fn import_media_recovers_each_query_after_modifiers() {
    let rules = cssom_rules("@import 'a' layer(b) supports(display: grid) screen, only, print; @import 'b' layer() screen, print;",
        RuleContext::Sheet, false);
    assert_eq!(rules.len(), 2);
    assert_eq!(rules[0].text, r#"@import url("a") layer(b) supports(display: grid) screen, not all, print;"#);
    assert_eq!(rules[1].text, r#"@import url("b") not all, print;"#);
    let RuleKind::Import { layer, media } = &rules[1].kind else { panic!("import expected") };
    assert!(layer.is_none());
    assert_eq!(media, &["not all", "print"]);
}

fn location_descriptors(tokens: &[Token]) -> String {
    const NAMES: [&str; 10] = ["pattern", "protocol", "username", "password", "hostname", "port",
        "pathname", "search", "hash", "base-url"];
    let mut values: [Option<String>; NAMES.len()] = Default::default();
    for d in super::parse_declaration_list(tokens) {
        if d.important { continue; }
        let Some(i) = NAMES.iter().position(|&n| d.name == n) else { continue };
        let t = trim_ws(&d.value);
        if d.name == "pattern" {
            if let Some(loc @ crate::navigation::Location::Pattern(_)) = crate::navigation::Location::parse(t) {
                values[i] = Some(loc.css());
            }
        } else if matches!(t, [Token::String(_)]) {
            values[i] = Some(serialize(t));
        }
    }
    NAMES.into_iter().zip(values).filter_map(|(name, value)| Some(format!("{name}: {};", value?)))
        .collect::<Vec<_>>().join(" ")
}

/// A navigation location is a reference to a named location, a URL pattern or a URL.
fn navigation_location(t: &[Token]) -> Option<String> {
    Some(crate::navigation::Location::parse(t)?.css())
}

/// CSS Navigation location predicates and their boolean combinations. Each
/// parenthesized group has a single operator. Consume nested groups once.
fn navigation_condition(tokens: &[Token]) -> Option<String> {
    let mut groups = Vec::new();
    let mut op = None;
    let mut operand = true;
    let mut text = String::new();
    let mut rest = tokens;
    while let Some((token, tail)) = rest.split_first() {
        rest = tail;
        match token {
            Token::Whitespace => {}
            Token::Ident(word) if operand && op.is_none() && word.eq_ignore_ascii_case("not") => {
                op = Some("not");
                text.push_str("not ");
            }
            Token::Ident(word) if !operand => {
                let join = ["and", "or"].into_iter().find(|j| word.eq_ignore_ascii_case(j))?;
                if op.is_some_and(|prev| prev != join) { return None; }
                op = Some(join);
                operand = true;
                text.push(' ');
                text.push_str(join);
                text.push(' ');
            }
            Token::LeftParen if operand => {
                text.push('(');
                let mut look = rest.iter().filter(|t| **t != Token::Whitespace);
                if let (Some(Token::Ident(name)), Some(Token::Colon)) = (look.next(), look.next()) {
                    let open = tokens.len() - rest.len() - 1;
                    let end = block_end(tokens, open);
                    let args = crate::values::split_components(&tokens[open + 1..end]);
                    let name = name.to_ascii_lowercase();
                    let location = match (name.as_str(), args.as_slice()) {
                        ("at" | "from" | "to", [_, _, loc]) => navigation_location(loc)?,
                        ("between", [_, _, a, and, b]) if crate::shorthand::ident_in(and, &["and"]) =>
                            format!("{} and {}", navigation_location(a)?, navigation_location(b)?),
                        _ => return None,
                    };
                    text.push_str(&format!("{name}: {location})"));
                    rest = tokens.get(end + 1..)?;
                    operand = false;
                } else {
                    groups.push(op.take());
                }
            }
            Token::RightParen if !operand => {
                op = groups.pop()?;
                text.push(')');
            }
            _ => return None,
        }
    }
    (!operand && groups.is_empty()).then_some(text)
}

/// A single type needs no type() wrapper. The universal syntax is implicit.
fn definition_type(tokens: &[Token]) -> String {
    let t = trim_ws(tokens);
    let t = if matches!(t.first(), Some(Token::Function(_))) { trim_ws(&t[1..t.len() - 1]) } else { t };
    if t == [Token::Delim('*')] { return String::new(); }
    let parts: Vec<_> = t.split(|t| *t == Token::Delim('|')).map(|part| {
        crate::cssom::serialize_escaped(trim_ws(part))
    }).collect();
    if parts.len() > 1 { format!("type({})", parts.join(" | ")) } else { parts.join("") }
}

fn write_parameter(text: &mut String, param: FunctionParameter<'_>) {
    text.push_str(&crate::cssom::css_escape(param.name));
    let ty = definition_type(param.ty);
    if !ty.is_empty() {
        text.push(' ');
        text.push_str(&ty);
    }
    if let Some(default) = param.default {
        text.push_str(": ");
        text.push_str(&crate::cssom::serialize_escaped(default));
    }
}

/// Both definitions take the same parameter grammar, including braced defaults.
fn definition_prelude(p: &[Token], mixin: bool) -> Option<String> {
    let escape = crate::cssom::css_escape;
    if mixin {
        let (name, args) = crate::mixin::call(p)?;
        if trim_ws(args).is_empty() { return Some(format!("@mixin {}", escape(name))); }
    }
    let signature = FunctionSignature::parse(p)?;
    let keyword = if mixin { "mixin" } else { "function" };
    let mut text = format!("@{keyword} {}(", escape(signature.name));
    let mut first = true;
    signature.check(|param, _| {
        if !first { text.push_str(", "); }
        first = false;
        write_parameter(&mut text, param);
    })?;
    text.push(')');
    if let Some(rest) = signature.returns {
        let ty = definition_type(rest);
        if !ty.is_empty() { text.push_str(" returns "); text.push_str(&ty); }
    }
    Some(text)
}

/// CSS Syntax closes unfinished blocks at EOF. Write those closers explicitly so
/// a subsequent edit cannot become part of the final argument.
fn eof_closers(p: &[Token], strict: bool) -> Option<Vec<Token>> {
    let mut stack = Vec::new();
    for token in p {
        if let Some(close) = crate::tokenizer::matching_close(token) {
            stack.push(close);
        } else if stack.last() == Some(token) {
            stack.pop();
        } else if strict && token.is_close() {
            return None;
        }
    }
    stack.reverse();
    Some(stack)
}

fn apply_prelude(p: &[Token], src: Option<Source>) -> Option<String> {
    let stack = eof_closers(p, true)?;
    let closed;
    let head = if stack.is_empty() { p } else {
        closed = p.iter().cloned().chain(stack).collect::<Vec<_>>();
        &closed
    };
    let (name, args) = crate::mixin::call(head)?;
    // If only the call itself needed closing, its arguments still have source spans.
    let (args, src) = match head.len() - p.len() {
        0 => (args, src),
        1 => (&p[1..], src),
        _ => (args, None),
    };
    if !crate::function::valid_call_args(args, true) { return None; }
    let mut text = format!("@apply {}", crate::cssom::css_escape(name));
    if !trim_ws(args).is_empty() {
        let parts = comma_items(args).map(|arg| {
            let arg = trim_ws(arg);
            let inner = trim_ws(crate::values::unwrap_braces(arg));
            let raw = src.and_then(|s| s.raw(inner, true));
            let value = match (raw, inner) {
                (Some(raw), _) if super::trim_safe_tail(&raw, inner.last()) == raw.as_ref() => raw.to_string(),
                (Some(_), [Token::Url(url)]) => format!("url({})", crate::cssom::css_escape(url)),
                _ => crate::cssom::serialize_escaped(inner),
            };
            if arg.first() == Some(&Token::LeftBrace) { format!("{{ {value} }}") } else { value }
        }).collect::<Vec<_>>();
        text.push('(');
        text.push_str(&parts.join(", "));
        text.push(')');
    }
    Some(text)
}

fn parse_rule(head: &[Token], block: Option<&[Token]>, ctx: RuleContext, depth: usize, constructed: bool, src: Option<Source>) -> Option<CssomRule> {
    let head = trim_ws(head);
    let mut prelude = serialize(head);
    let mut next = ctx;
    let kind = if ctx == RuleContext::Keyframes {
        block?;
        prelude = super::keyframe_selector(head)?;
        RuleKind::Keyframe
    } else if let [Token::AtKeyword(at), rest @ ..] = head {
        let p = trim_ws(rest);
        let at = at.to_ascii_lowercase();
        // CSS Nesting §2.2: a style rule holds only conditional and grouping at-rules.
        if ctx.style() {
            match at.as_str() {
                "media" | "supports" | "container" | "scope" | "starting-style" | "navigation" if block.is_some() => {}
                "layer" if ctx == RuleContext::Style && block.is_some() => {}
                "apply" | "private" => {}
                "contents" if ctx == RuleContext::Mixin && p.is_empty() => {}
                _ => return None,
            }
        }
        match (at.as_str(), block.is_some()) {
            ("charset", _) => return None,
            ("namespace", false) if ctx == RuleContext::Sheet => {
                prelude = format!("@namespace {}", crate::cssom::serialize_escaped(p));
                RuleKind::Other
            }
            ("namespace", _) => return None,
            ("location", true) => {
                let name = crate::values::dashed_ident(p)?;
                prelude = format!("@location {}", crate::cssom::css_escape(name));
                RuleKind::Location
            }
            ("navigation", true) => {
                prelude = format!("@navigation {}", navigation_condition(p)?);
                RuleKind::Navigation
            }
            ("location" | "navigation", _) => return None,
            ("mixin", true) => {
                prelude = definition_prelude(p, true)?;
                next = RuleContext::Mixin;
                RuleKind::Mixin
            }
            ("private", true) if ctx.style() && p.is_empty() => {
                prelude = "@private".into();
                RuleKind::Private
            }
            ("private", _) => return None,
            ("apply", _) if ctx.style() => {
                prelude = apply_prelude(p, src)?;
                RuleKind::Apply
            }
            ("contents", _) if ctx == RuleContext::Mixin => {
                prelude = "@contents".into();
                RuleKind::Contents
            }
            ("mixin" | "apply" | "contents", _) => return None,
            ("scope", true) => {
                scope_prelude_in(p, ctx.style() || ctx == RuleContext::Scope)?;
                let (start, end) = scope_bounds(p)?;
                let (start, end) = (start.map(serialize), end.map(serialize));
                prelude = "@scope".into();
                if let Some(s) = &start { prelude.push_str(&format!(" ({s})")); }
                if let Some(s) = &end { prelude.push_str(&format!(" to ({s})")); }
                if ctx != RuleContext::Mixin { next = RuleContext::Scope; }
                RuleKind::Scope { start, end }
            }
            ("layer", true) => {
                let name = if p.is_empty() { String::new() } else { layer(p)? };
                prelude = if name.is_empty() { "@layer".into() } else { format!("@layer {name}") };
                RuleKind::LayerBlock(name)
            }
            ("layer", false) => {
                let names: Vec<_> = comma_items(p).map(|n| layer(n)).collect::<Option<_>>()?;
                prelude = format!("@layer {}", names.join(", "));
                RuleKind::LayerStatement(names)
            }
            ("import", false) if ctx == RuleContext::Sheet => {
                let (kind, text) = import_rule(p)?;
                prelude = text;
                kind
            }
            ("keyframes" | "-webkit-keyframes", true) => {
                let name = super::keyframes_name(p)?;
                next = RuleContext::Keyframes;
                RuleKind::Keyframes(name.to_owned())
            }
            ("media", true) => RuleKind::Media,
            ("custom-media", false) if ctx == RuleContext::Sheet => {
                let (name, query) = crate::media::custom_media(p)?;
                prelude = format!("@custom-media {}", crate::cssom::css_escape(name));
                if !query.is_empty() {
                    prelude.push(' ');
                    prelude.push_str(&crate::cssom::serialize_escaped(query));
                }
                RuleKind::CustomMedia
            }
            ("custom-media", _) => return None,
            ("property", true) => {
                let name = crate::values::dashed_ident(p)?;
                prelude = format!("@property {}", crate::cssom::css_escape(name));
                let text = format!("{prelude} {{{}}}", crate::cssom::serialize_escaped(block?));
                return Some(CssomRule { kind: RuleKind::Other, text, prelude, body: None,
                    children: Vec::new(), child_context: RuleContext::Group });
            }
            ("property", _) => return None,
            ("page", _) => return page_rule(p, block?, src),
            // `<container-condition>#`: every entry present and valid.
            ("container", true) if !p.is_empty() && crate::container_query::parse_container_list(p, None).is_some() => {
                prelude = format!("@container {}", crate::container_query::serialize_container_list(p, src));
                RuleKind::Container
            }
            ("container", _) => return None,
            ("supports", true) => {
                prelude = format!("@supports {}", supports_text(p));
                RuleKind::Supports
            }
            ("font-feature-values" | "font-palette-values", _) => {
                let block = block?;
                let (name, body) = if at == "font-feature-values" {
                    (descriptor_families(p)?, feature_values(block))
                } else {
                    let name = crate::values::comp_ident(p).filter(|n| n.starts_with("--"))?;
                    (name.to_owned(), palette_values(block))
                };
                let prelude = format!("@{at} {name}");
                let text_name = if at == "font-palette-values" { crate::cssom::css_escape(&name) } else { name };
                return Some(CssomRule { kind: RuleKind::Other, text: format!("@{at} {text_name} {{{body} }}"),
                    prelude, body: None, children: Vec::new(), child_context: RuleContext::Group });
            }
            ("counter-style", _) => {
                let name = crate::counter_style::rule_name(p)?;
                let body = crate::counter_style::css_text(block?)?;
                let prelude = format!("@counter-style {}", crate::cssom::css_escape(&name));
                return Some(CssomRule { kind: RuleKind::Other, text: format!("{prelude} {{ {body} }}"),
                    prelude, body: None, children: Vec::new(), child_context: RuleContext::Group });
            }
            ("function", true) => {
                prelude = definition_prelude(p, false)?;
                RuleKind::Other
            }
            ("function", _) => return None,
            ("font-face", true) if p.is_empty() => RuleKind::FontFace,
            ("starting-style", true) if p.is_empty() => {
                prelude = "@starting-style".into();
                RuleKind::StartingStyle
            }
            ("starting-style", _) => return None,
            ("scope" | "import", _) => return None,
            _ => RuleKind::Other,
        }
    } else {
        block?;
        if !ctx.style() && crate::nesting::looks_like_custom_property(head) {
            return None;
        }
        prelude = cssom_selector(head, ctx)?;
        if ctx != RuleContext::Mixin { next = RuleContext::Style; }
        RuleKind::Style
    };
    if next == RuleContext::Sheet { next = RuleContext::Group; }
    let mut rule = CssomRule { kind, prelude, text: String::new(), body: None, children: Vec::new(), child_context: next };
    match block {
        Some(b) if matches!(rule.kind, RuleKind::Private) => {
            let mut positions = std::collections::HashMap::new();
            let mut lines = Vec::new();
            for (field, _) in crate::mixin::private_declarations(b) {
                let mut line = String::new();
                write_parameter(&mut line, field);
                line.push(';');
                if let Some(&i) = positions.get(field.name) {
                    lines[i] = line;
                } else {
                    positions.insert(field.name, lines.len());
                    lines.push(line);
                }
            }
            rule.body = Some(lines.join(" "));
            rule.refresh();
        }
        Some(b) if matches!(rule.kind, RuleKind::Location) => {
            rule.body = Some(location_descriptors(b));
            rule.refresh();
        }
        Some(b) if matches!(rule.kind, RuleKind::Keyframe) => {
            rule.body = Some(super::keyframe_text_in(b, src));
            rule.refresh();
        }
        Some(b) if matches!(rule.kind, RuleKind::FontFace) => {
            let mut text = crate::font_face::descriptor_text(b);
            text.push_str(&serialize(&eof_closers(b, false)?));
            rule.body = Some(text);
            rule.refresh();
        }
        Some(b) if matches!(rule.kind, RuleKind::Other) || depth >= crate::nesting::MAX_NEST_DEPTH => {
            rule.text = format!("{} {{{}}}", rule.prelude, serialize(b));
        }
        Some(b) => {
            let leading = matches!(rule.kind, RuleKind::Style | RuleKind::Apply | RuleKind::Contents);
            let (decls, children) = parse_list(b, next, depth + 1, leading, constructed, src);
            if leading { rule.body = Some(decls); }
            rule.children = children;
            rule.refresh();
        }
        None => rule.text = format!("{};", rule.prelude),
    }
    Some(rule)
}

/// A page selector is a name and/or pseudo-pages with no intervening whitespace.
fn page_selector(tokens: &[Token]) -> Option<String> {
    let mut rest = trim_ws(tokens);
    if rest.is_empty() { return None; }
    let mut out = String::new();
    if let [Token::Ident(name), tail @ ..] = rest {
        if name.starts_with("--") { return None; }
        out = crate::cssom::css_escape(name);
        rest = tail;
    }
    while !rest.is_empty() {
        let [Token::Colon, Token::Ident(pseudo), tail @ ..] = rest else { return None };
        let pseudo = pseudo.to_ascii_lowercase();
        if !matches!(pseudo.as_str(), "left" | "right" | "first" | "blank") { return None; }
        out.push(':');
        out.push_str(&pseudo);
        rest = tail;
    }
    Some(out)
}

/// Nested margin rules of `@page` (CSS Paged Media 3 §5.2).
pub fn is_page_margin(name: &str) -> bool {
    matches!(name,
        "top-left-corner" | "top-left" | "top-center" | "top-right" | "top-right-corner" |
        "bottom-left-corner" | "bottom-left" | "bottom-center" | "bottom-right" | "bottom-right-corner" |
        "left-top" | "left-middle" | "left-bottom" | "right-top" | "right-middle" | "right-bottom")
}

/// Names and orientations in the `@page` size descriptor (Paged Media §7.1).
/// The input is lowercase. Named sheets default to portrait.
pub fn page_size_keywords(words: &[String]) -> Option<String> {
    let (mut sheet, mut orientation) = (None, None);
    for word in words {
        match word.as_str() {
            "auto" if words.len() == 1 => return Some("auto".into()),
            "portrait" | "landscape" if orientation.is_none() => orientation = Some(word.as_str()),
            "a5" | "a4" | "a3" | "b5" | "b4" | "jis-b5" | "jis-b4" | "letter" | "legal" | "ledger"
                if sheet.is_none() => sheet = Some(word.as_str()),
            _ => return None,
        }
    }
    match (sheet, orientation) {
        (Some(name), Some("landscape")) => Some(format!("{name} landscape")),
        _ => sheet.or(orientation).map(str::to_owned),
    }
}

fn page_size(tokens: &[Token]) -> Option<String> {
    let parts = crate::values::split_components(tokens);
    if !(1..=2).contains(&parts.len()) { return None; }
    if let Some(words) = crate::props_ext::words(&parts) {
        return page_size_keywords(&words);
    }
    let ctx = crate::LengthCtx::default();
    let lengths = parts.iter().map(|t| crate::props_ext::length(t, &ctx, Some(0.)).map(|p| p.0))
        .collect::<Option<Vec<_>>>()?;
    Some(lengths.join(" "))
}

fn page_rule(prelude: &[Token], tokens: &[Token], src: Option<Source>) -> Option<CssomRule> {
    let mut head = String::from("@page");
    if !prelude.is_empty() {
        let selectors = comma_items(prelude).map(page_selector).collect::<Option<Vec<_>>>()?;
        head.push(' ');
        head.push_str(&selectors.join(", "));
    }
    let mut declarations = Vec::new();
    let mut margins = Vec::new();
    let mut descriptors: [Option<(usize, bool)>; 2] = [None, None];
    for (item, block) in block_items(tokens, true) {
        if let Some(block) = block {
            let [Token::AtKeyword(at)] = trim_ws(item) else { continue };
            let name = at.to_ascii_lowercase();
            if !is_page_margin(&name) { continue; }
            let mut margin = CssomRule { kind: RuleKind::Other, prelude: format!("@{name}"),
                text: String::new(), body: Some(serialize(trim_ws(block))), children: Vec::new(),
                child_context: RuleContext::Group };
            margin.refresh();
            margins.push(margin);
            continue;
        }
        let Some(d) = parse_declaration(item, src) else { continue };
        let value = trim_ws(&d.value);
        let text = match d.name.as_str() {
            "size" | "page-orientation" if crate::attr::contains_subst(value) => {
                crate::attr::valid_subst_calls(value, false).then(|| d.declaration_value_text().into_owned())
            }
            "size" => page_size(value),
            "page-orientation" => crate::props_ext::one_of(&[value], &["upright", "rotate-left", "rotate-right"]),
            _ => Some(d.declaration_value_text().into_owned()),
        };
        let Some(text) = text else { continue };
        let priority = if d.important { " !important" } else { "" };
        let line = format!("{}: {text}{priority};", crate::cssom::css_escape(&d.name));
        if matches!(d.name.as_str(), "size" | "page-orientation") {
            let slot = &mut descriptors[usize::from(d.name == "page-orientation")];
            if let Some((i, important)) = *slot {
                if !important || d.important {
                    declarations[i] = line;
                    *slot = Some((i, d.important));
                }
                continue;
            }
            *slot = Some((declarations.len(), d.important));
        }
        declarations.push(line);
    }
    let mut rule = CssomRule { kind: RuleKind::Other, text: String::new(), prelude: head,
        body: Some(declarations.join(" ")), children: margins, child_context: RuleContext::Group };
    rule.refresh();
    Some(rule)
}

#[test]
fn cssom_keeps_whole_value_blocks_distinct_from_nested_rules() {
    let rules = cssom_rules(".a {color: red; color: { var(--ink) }; width: 1px; &:hover { color: green }}", RuleContext::Sheet, false);
    let body = rules[0].body.as_deref().unwrap();
    assert_eq!(crate::get_inline_property(body, "color"), "{ var(--ink) }");
    assert_eq!(crate::get_inline_property(body, "width"), "1px");
    assert_eq!(rules[0].children.len(), 1);
}

#[test]
fn page_rules_validate_selectors_and_separate_margin_boxes() {
    let text = "@page { @top-left { } @right-middle { } }";
    assert_eq!(cssom_rules(text, RuleContext::Sheet, false)[0].text, text);
    let rules = cssom_rules("@page A:LEFT,b:first:right { size: landscape A4; @top-center { content: 'a'; }
        size: 10px 20%; page-orientation: ROTATE-left; @page ignored {} page-orientation: inherit; }
        @page a :left {} @page ,b {} @page a, {} @page :visited {} @page 123 {}
        @page { size: portrait letter; } @page { size: 8.5in 11in; }", RuleContext::Sheet, false);
    assert_eq!(rules.len(), 3);
    assert_eq!(rules[0].prelude, "@page A:left, b:first:right");
    assert_eq!(rules[0].body.as_deref(), Some("size: a4 landscape; page-orientation: rotate-left;"));
    assert_eq!(rules[0].children.len(), 1);
    assert_eq!(rules[0].children[0].prelude, "@top-center");
    assert_eq!(rules[1].text, "@page { size: letter; }");
    assert_eq!(rules[2].text, "@page { size: 8.5in 11in; }");
    let rules = cssom_rules("@page { size: A5 !important; page-orientation: rotate-right;
        size: auto; page-orientation: rotate-left; page-orientation: inherit }", RuleContext::Sheet, false);
    assert_eq!(rules[0].text, "@page { size: a5 !important; page-orientation: rotate-left; }");
}

#[test]
fn cssom_round_trips_escaped_custom_names() {
    let rules = cssom_rules(r"@property --tab\9 tab { syntax: '*'; } div { --a\,fail: 12px; }", RuleContext::Sheet, false);
    assert_eq!(rules[0].prelude, r"@property --tab\9 tab");
    assert_eq!(crate::get_inline_property(rules[1].body.as_deref().unwrap(), "--a,fail"), "12px");
}

/// Font at-rules name families, so a generic keyword must be quoted.
fn descriptor_families(tokens: &[Token]) -> Option<String> {
    for part in comma_items(tokens) {
        if matches!(trim_ws(part), [Token::Ident(word)] if crate::fonts_props::is_generic(word) || word.starts_with("--")) {
            return None;
        }
    }
    crate::fonts_props::serialize_family_list(tokens)
}

fn font_index(tokens: &[Token]) -> Option<String> {
    match tokens {
        [Token::Number { value, is_integer: true, .. }] if *value >= 0.0 => Some((*value as u32).to_string()),
        _ => None,
    }
}

/// Palette overrides are absolute colors even inside a color-mix().
fn palette_overrides(tokens: &[Token]) -> Option<String> {
    let mut entries = Vec::new();
    for pair in comma_items(tokens) {
        let parts = crate::values::split_components(pair);
        let [index, color] = parts.as_slice() else { return None };
        if color.iter().any(|token| match token {
            Token::Ident(n) => n.eq_ignore_ascii_case("currentcolor") || crate::color::is_system_color_name(n),
            Token::Function(n) => n.eq_ignore_ascii_case("light-dark"),
            _ => false,
        }) { return None; }
        entries.push(format!("{} {}", font_index(index)?, crate::color_serialize::serialize_specified_color(color)?));
    }
    Some(entries.join(", "))
}

fn palette_values(tokens: &[Token]) -> String {
    const NAMES: [&str; 3] = ["font-family", "base-palette", "override-colors"];
    let mut values = [None, None, None];
    for d in super::parse_declaration_list(tokens) {
        if d.important { continue; }
        let Some(i) = NAMES.iter().position(|&n| d.name == n) else { continue };
        let t = trim_ws(&d.value);
        let value = match i {
            0 => descriptor_families(t),
            1 => font_index(t).or_else(|| {
                let keyword = crate::values::comp_ident(t)?.to_ascii_lowercase();
                matches!(keyword.as_str(), "light" | "dark").then_some(keyword)
            }),
            _ => palette_overrides(t),
        };
        if value.is_some() { values[i] = value; }
    }
    NAMES.into_iter().zip(values).filter_map(|(name, value)| Some(format!(" {name}: {};", value?))).collect()
}

#[test]
fn palette_rule_keeps_last_valid_descriptors_and_only_absolute_colors() {
    let rules = cssom_rules("@font-palette-values plain {} @font-palette-values --colors {
        base-palette: light; base-palette: 3; base-palette: -1;
        font-family: Example, serif; override-colors: 7 #123;
        override-colors: 1 red, 2 color-mix(in srgb, currentcolor, blue);
    }", RuleContext::Sheet, false);
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].text, "@font-palette-values --colors { base-palette: 3; override-colors: 7 rgb(17, 34, 51); }");
}

/// CSS Fonts 4 §6.8: feature names are case-sensitive. Reassigning a
/// name updates its value without moving its place in the feature block.
fn feature_values(tokens: &[Token]) -> String {
    const KINDS: [&str; 7] = ["swash", "stylistic", "ornaments", "annotation", "character-variant", "styleset", "historical-forms"];
    #[derive(Default)]
    struct Features<'a> {
        positions: std::collections::BTreeMap<&'a str, usize>,
        entries: Vec<(&'a str, String)>,
    }
    let mut groups: [Features<'_>; KINDS.len()] = Default::default();
    let mut text = String::new();
    for (head, block) in block_items(tokens, false) {
        let Some(block) = block else {
            if let Some(d) = parse_declaration(head, None) {
                if d.name == "font-display" && !d.important {
                    if let [Token::Ident(word)] = trim_ws(&d.value) {
                        if crate::font_face::FontDisplay::parse(word).is_some() {
                            text = format!(" font-display: {};", word.to_ascii_lowercase());
                        }
                    }
                }
            }
            continue;
        };
        let [Token::AtKeyword(at)] = trim_ws(head) else { continue };
        let Some(i) = KINDS.iter().position(|k| k.eq_ignore_ascii_case(at)) else { continue };
        let group = &mut groups[i];
        let limit = match KINDS[i] { "styleset" => usize::MAX, "character-variant" => 2, _ => 1 };
        for (item, nested) in block_items(block, false) {
            if nested.is_some() { continue; }
            let Some(name) = crate::effects::custom_ident(&item[..1], &[]) else { continue };
            let [Token::Colon, value @ ..] = trim_ws(&item[1..]) else { continue };
            let Some(values) = crate::values::components(value).map(font_index).collect::<Option<Vec<_>>>() else { continue };
            if values.is_empty() || values.len() > limit { continue; }
            let entry = (name, values.join(" "));
            if let Some(&j) = group.positions.get(name) {
                group.entries[j] = entry;
            } else {
                group.positions.insert(name, group.entries.len());
                group.entries.push(entry);
            }
        }
    }
    for (kind, group) in KINDS.into_iter().zip(groups) {
        if group.entries.is_empty() { continue; }
        text.push_str(&format!(" @{kind} {{"));
        for (name, values) in group.entries {
            text.push_str(&format!(" {}: {values};", crate::cssom::css_escape(name)));
        }
        text.push_str(" }");
    }
    text
}

#[test]
fn feature_rule_merges_blocks_and_recovers_invalid_entries() {
    let rules = cssom_rules(r#"@font-feature-values Foo, serif {}
        @font-feature-values "Foo" { @styleset { x: 1; X: 2; } @swash { ok: 4; bad: 2 3; }
            @styleset { \78: 3 4; X: -1; } font-display: SWAP; }"#, RuleContext::Sheet, false);
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].text, "@font-feature-values Foo { font-display: swap; @swash { ok: 4; } @styleset { x: 3 4; X: 2; } }");
}

fn parse_list(tokens: &[Token], ctx: RuleContext, depth: usize, style_rule: bool, constructed: bool, src: Option<Source>) -> (String, Vec<CssomRule>) {
    let mut leading = String::new();
    let flush = |pending: &mut Vec<String>, rules: &mut Vec<CssomRule>, leading: &mut String| {
        if pending.is_empty() { return; }
        let text = pending.join(" ");
        pending.clear();
        if style_rule && rules.is_empty() {
            *leading = text;
        } else {
            rules.push(CssomRule { kind: RuleKind::NestedDeclarations, text: text.clone(), prelude: String::new(),
                body: Some(text), children: Vec::new(), child_context: ctx });
        }
    };
    let (mut declarations, mut rules) = (Vec::new(), Vec::new());
    let mut namespaces_allowed = ctx == RuleContext::Sheet;
    for (head, block) in block_items(tokens, ctx.style() || ctx == RuleContext::Scope) {
        if block.is_none() && (ctx.style() || ctx == RuleContext::Scope) {
            if let Some(d) = parse_declaration(head, src) {
                if ctx == RuleContext::Mixin && !d.name.starts_with("--") && !crate::prop_id::is_supported_property(&d.name) {
                    continue;
                }
                let tokens = trim_ws(&d.value);
                // CSS Syntax 3 §5.4.6: a value its property's grammar rejects drops the declaration.
                // Names this engine does not implement stay, as the sheet text is rebuilt from these.
                if !d.name.starts_with("--") && crate::prop_id::is_supported_property(&d.name)
                    && crate::cssom::validate_tokens(&d.name, tokens).is_none() {
                    continue;
                }
                let mut value = d.declaration_value_text().into_owned();
                if constructed && style_rule && ctx != RuleContext::Mixin && !value.eq_ignore_ascii_case("currentcolor") && matches!(d.name.as_str(),
                    "color" | "background-color" | "border-color" | "border-top-color" | "border-right-color" |
                    "border-bottom-color" | "border-left-color" | "outline-color" | "fill" | "stroke") {
                    if let Some(color) = crate::color::parse_color(tokens, makepad_web_types::Color::BLACK) {
                        value = crate::cssom_serialize::color(color);
                    }
                }
                // A block the end of input closed (CSS Syntax 3 §5.4.9) would swallow a `;`.
                let sep = if ends_open(tokens) { "" } else { ";" };
                let name = if d.name.starts_with("--") { crate::cssom::css_escape(&d.name).into() } else { d.name };
                declarations.push(format!("{name}: {}{}{sep}", value, if d.important { " !important" } else { "" }));
                continue;
            }
        }
        if let Some(rule) = parse_rule(head, block, ctx, depth, constructed, src) {
            if let [Token::AtKeyword(at), prelude @ ..] = head {
                if at.eq_ignore_ascii_case("namespace") {
                    if !namespaces_allowed || block.is_some() || !crate::selector::declare_namespace(prelude) { continue; }
                } else if !matches!(rule.kind, RuleKind::Import { .. })
                    && !(matches!(rule.kind, RuleKind::LayerStatement(_)) && !crate::selector::has_namespaces()) {
                    namespaces_allowed = false;
                }
            } else {
                namespaces_allowed = false;
            }
            flush(&mut declarations, &mut rules, &mut leading);
            rules.push(rule);
        }
    }
    flush(&mut declarations, &mut rules, &mut leading);
    (leading, rules)
}

/// True when a `(`, `[` or `{` in `tokens` is never closed.
fn ends_open(tokens: &[Token]) -> bool {
    let mut i = 0;
    while i < tokens.len() {
        i = block_end(tokens, i) + 1;
        if i > tokens.len() {
            return true;
        }
    }
    false
}

pub fn cssom_rules(css: &str, ctx: RuleContext, constructed: bool) -> Vec<CssomRule> {
    let _namespaces = crate::selector::NamespaceScope::enter();
    super::with_source(css, |tokens, src| parse_list(tokens, ctx, 0, false, constructed, src).1)
}

#[test]
fn cssom_namespace_bindings_are_local_to_a_sheet() {
    let rules = cssom_rules("@namespace 'urn:a'; @namespace a 'urn:a'; @namespace b 'urn:b';
        a|item[a|flag] {} b|item {} @media all { a|item {} } bad|item {} @namespace late 'urn:c'; late|x {}",
        RuleContext::Sheet, false);
    assert_eq!(rules.len(), 6);
    assert_eq!(rules[3].prelude, "item[a|flag]");
    assert_eq!(rules[4].prelude, "b|item");
    assert_eq!(rules[5].children[0].prelude, "item");
    assert!(cssom_rules("a|item {} [a|flag] {}", RuleContext::Sheet, false).is_empty());
    let escaped = cssom_rules(r"@namespace a\:b 'urn:b'; a\:b|item {}", RuleContext::Sheet, false);
    assert_eq!(escaped[0].prelude, r#"@namespace a\:b "urn:b""#);
    assert_eq!(escaped[1].prelude, r"a\:b|item");
    let rules = cssom_rules("@charset 'utf-8'; @namespace a url('urn:a'); @layer b;
        @namespace c 'urn:c'; a|* {} c|* {}", RuleContext::Sheet, false);
    assert_eq!(rules.len(), 3);
    assert_eq!(rules[2].prelude, "a|*");
    for boundary in ["div {}", "@media all {}", "@page {}", "@namespace x 'urn:x'; @layer a;"] {
        let sheet = super::parse_stylesheet(&format!("{boundary} @namespace a 'urn:a'; a|* {{ color:red }}"));
        assert!(!sheet.rules.iter().any(|r| matches!(r, super::CssRule::Style(s) if !s.declarations.is_empty())), "{boundary}");
    }
}

#[test]
fn cssom_mixin_preserves_declaration_order_and_lexical_context() {
    let rules = cssom_rules("@mixin --card(--size type(<length>): 1em) {
        width: var(--size); @media screen { @layer ignored {} > p { color: green } } @contents;
        result: red; @layer bad; } .box { @apply --card(2em) { color: red } } @apply --card;",
        RuleContext::Sheet, false);
    assert_eq!(rules.len(), 2);
    assert_eq!(rules[0].prelude, "@mixin --card(--size <length>: 1em)");
    assert_eq!(rules[0].children.len(), 3);
    assert_eq!(rules[0].children[1].children[0].prelude, "& > p");
    assert_eq!(rules[0].children[2].text, "@contents;");
    assert_eq!(rules[1].children[0].text, "@apply --card(2em) { color: red; }");
}

#[test]
fn private_blocks_keep_valid_typed_declarations_across_sheet_edits() {
    let rules = cssom_rules("@private {} @mixin --paint { @private { --a: blue; --a: red; --a: green;
        color: red; --missing; --size type(<length>): 1em; --bad <length>: red; --b: blue !important; }
        color: var(--a); }", RuleContext::Sheet, false);
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].children[0].text, "@private { --a: green; --size <length>: 1em; }");
    let edited = format!("{} div {{ @apply --paint; }}", rules[0].text);
    let mut engine = crate::StyleEngine::new();
    engine.add_author_stylesheet(crate::parse_stylesheet(&edited));
    let style = engine.compute_style(crate::ua::tests::El("div"), None, &[], Default::default());
    assert_eq!(crate::ua::tests::read(&style, "color"), "rgb(0, 128, 0)");
}

#[test]
fn font_face_source_names_are_quoted_and_reparse() {
    let rule = r#"@font-face { font-family: SerifTest; src: local(Two Words), url(a.woff) format("woff"),
        local("a\A b"), url("c\A d" crossorigin(anonymous)), local(inherit); }"#;
    let parsed = cssom_rules(rule, RuleContext::Sheet, false);
    let text = &parsed[0].text;
    assert!(text.contains(r#"local("Two Words"), url("a.woff") format("woff")"#));
    assert!(text.contains(r#"local("a\a b"), url("c\a d" crossorigin(anonymous)), local(inherit)"#));
    let declarations = |css: &str| super::parse_declaration_list(&crate::tokenize(css));
    let first = declarations(parsed[0].body.as_deref().unwrap());
    let again = cssom_rules(text, RuleContext::Sheet, false);
    let second = declarations(again[0].body.as_deref().unwrap());
    assert_eq!(crate::parse_font_src_list(&first[1].value), crate::parse_font_src_list(&second[1].value));
}

#[test]
fn nested_cssom_rules_keep_zero_units_and_close_descriptor_functions() {
    let rules = cssom_rules("@supports (width: 0) { div { width: 0; opacity: 0; --n: 0 } @keyframes k { to { left: 0 } } }",
        RuleContext::Sheet, false);
    assert_eq!(rules[0].children[0].text, "div { width: 0px; opacity: 0; --n: 0; }");
    assert_eq!(rules[0].children[1].children[0].text, "100% { left: 0px; }");
    let face = cssom_rules("@font-face { src: url('face'; }", RuleContext::Sheet, false);
    let edited = format!("@supports (color: red) {{ {} }} p {{}}", face[0].text);
    assert_eq!(cssom_rules(&edited, RuleContext::Sheet, false).len(), 2);
}

#[test]
fn cssom_apply_arguments_round_trip_at_eof() {
    let rules = cssom_rules("div { @apply --m({red, blue}, var(--shade, [blue", RuleContext::Sheet, false);
    assert_eq!(rules[0].children[0].text, "@apply --m({ red, blue }, var(--shade, [blue]));");
    let edited = format!("div {{ {} @apply --other; }}", rules[0].children[0].text);
    assert_eq!(cssom_rules(&edited, RuleContext::Sheet, false)[0].children.len(), 2);
    let quotes = cssom_rules("div { @apply --m('blue', 'green", RuleContext::Sheet, false);
    assert_eq!(quotes[0].children[0].text, r#"@apply --m('blue', "green");"#);
    let url = cssom_rules("div { @apply --m(url(a/b", RuleContext::Sheet, false);
    assert_eq!(url[0].children[0].text, r"@apply --m(url(a\/b));");
}

#[test]
fn cssom_navigation_conditions_keep_nested_logic_and_urls() {
    let rules = cssom_rules(":LINK-To( --Page ){} :link-to( URL( /p ) ){} :link-to( Url-Pattern( '/:p/*' ) ){}
        :link-to(--Page bad){} :link-to(url(1 2 3)){} :link-to(url-pattern(bad)){}", RuleContext::Sheet, false);
    assert_eq!(rules.iter().map(|r| r.text.as_str()).collect::<Vec<_>>(), [
        ":link-to(--Page) { }", r#":link-to(url("/p")) { }"#, r#":link-to(url-pattern("/:p/*")) { }"#,
    ]);
    let rules = cssom_rules(r#"@location --Docs { PATHNAME: "/docs/*"; pathname: invalid; HASH: "top" }
        @Navigation ( (FROM: --Docs) OR (between: URL(/a) And url-Pattern( '/b/*' )) ) { a {} }
        @location invalid {} @navigation (at: --a) or (at: --b) and (to: --c) {}
        @navigation (between: --a or --b) {} @navigation not (from: --x) and (to: --y) {}"#,
        RuleContext::Sheet, false);
    assert_eq!(rules.len(), 2);
    assert_eq!(rules[0].text, r#"@location --Docs { pathname: "/docs/*"; hash: "top"; }"#);
    assert_eq!(rules[1].prelude, r#"@navigation ((from: --Docs) or (between: url("/a") and url-pattern("/b/*")))"#);
    assert_eq!(rules[1].children.len(), 1);
}
