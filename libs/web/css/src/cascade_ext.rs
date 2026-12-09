#![forbid(unsafe_code)]
//! CSSOM keeps grouping and nested style rules in their authored tree.
//! The cascade desugars selectors, so its flattened style rules cannot supply selectorText.

use super::{layer_name, parse_declaration, scope_prelude_in, scope_bounds, trim_ws, Source};
use crate::tokenizer::{block_end, serialize, Token};
use crate::values::split_commas;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RuleContext { Sheet, Group, Scope, Style, Keyframes }

#[derive(Clone)]
pub enum RuleKind {
    Style,
    Scope { start: Option<String>, end: Option<String> },
    LayerBlock(String),
    LayerStatement(Vec<String>),
    Import { layer: Option<String>, media: Vec<String> },
    Media,
    Supports,
    FontFace,
    NestedDeclarations,
    Keyframes(String),
    Keyframe,
    Other,
}

impl RuleKind {
    pub fn interface(&self) -> &'static str {
        match self {
            Self::Style => "CSSStyleRule", Self::Scope { .. } => "CSSScopeRule",
            Self::LayerBlock(_) => "CSSLayerBlockRule", Self::LayerStatement(_) => "CSSLayerStatementRule",
            Self::Import { .. } => "CSSImportRule", Self::Media => "CSSMediaRule",
            Self::Keyframes(_) => "CSSKeyframesRule", Self::Keyframe => "CSSKeyframeRule",
            Self::NestedDeclarations => "CSSNestedDeclarations", Self::FontFace => "CSSFontFaceRule", Self::Supports => "CSSSupportsRule", Self::Other => "CSSRule",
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
        let declarations = self.body.as_deref().unwrap_or("");
        if matches!(self.kind, RuleKind::NestedDeclarations) {
            self.text = declarations.to_owned();
            return;
        }
        if self.body.is_some() && self.children.is_empty() {
            self.text = if declarations.is_empty() { format!("{} {{ }}", self.prelude) }
                else { format!("{} {{ {} }}", self.prelude, declarations) };
        } else {
            let mut s = format!("{} {{\n", self.prelude);
            for line in std::iter::once(declarations).chain(self.children.iter().map(|r| r.text.as_str())).flat_map(str::lines) {
                s.push_str("  ");
                s.push_str(line);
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

pub fn cssom_selector(tokens: &[Token], ctx: RuleContext) -> Option<String> {
    let nested = matches!(ctx, RuleContext::Style | RuleContext::Scope);
    let desugared;
    let validate = if nested {
        desugared = crate::nesting::desugar_scope_selector(tokens, false);
        &desugared[..]
    } else { tokens };
    crate::selector::parse_selector_list(validate).ok()?;
    Some(split_commas(tokens).iter().map(|arm| {
        let arm = trim_ws(arm);
        let text = trim_pseudo_element_args(&serialize(arm));
        if ctx == RuleContext::Style && matches!(arm.first(), Some(Token::Delim('>' | '+' | '~'))) {
            format!("& {text}")
        } else { text }
    }).collect::<Vec<_>>().join(", "))
}

#[cfg(test)]
#[test]
fn cssom_selector_trims_pseudo_element_args() {
    for (input, expected) in [("::scroll-button( up )", "::scroll-button(up)"),
        ("div::scroll-button(  *)", "div::scroll-button(*)")] {
        assert_eq!(cssom_selector(&crate::tokenizer::tokenize(input), RuleContext::Sheet).as_deref(), Some(expected));
    }
    for input in [":nth-child( 2n+1 )", "div  > .plain", "[title='::part( a )']", "p/* ::part( a ) */"] {
        assert_eq!(trim_pseudo_element_args(input), input);
    }
    assert_eq!(trim_pseudo_element_args("::part( f( x ) ' ) ' )"), "::part(f( x ) ' ) ')");
}

fn import_rule(p: &[Token]) -> Option<(RuleKind, String)> {
    let (parsed, _) = super::import_condition(p)?;
    let end = if matches!(p.first(), Some(Token::Function(_))) { block_end(p, 0) + 1 } else { 1 };
    let mut rest = trim_ws(p.get(end..)?);
    let mut text = match &parsed.request {
        Some(request) => format!("@import {}", request.css()),
        None => format!("@import url({})", serialize(&[Token::String(parsed.url)])),
    };
    let name = parsed.layer.map(|v| v.iter().map(|s| crate::cssom::css_escape(s)).collect::<Vec<_>>().join("."));
    if let Some(name) = &name {
        text.push_str(" layer");
        if !name.is_empty() { text.push_str(&format!("({name})")); }
        rest = trim_ws(&rest[(block_end(rest, 0) + 1).min(rest.len())..]);
    }
    if !rest.is_empty() { text.push(' '); text.push_str(&serialize(rest)); }
    if parsed.scope.is_some() { rest = trim_ws(&rest[block_end(rest, 0) + 1..]); }
    if matches!(rest.first(), Some(Token::Function(f)) if f.eq_ignore_ascii_case("supports")) {
        rest = trim_ws(&rest[(block_end(rest, 0) + 1).min(rest.len())..]);
    }
    let media = if rest.is_empty() { Vec::new() } else { split_commas(rest).iter().map(|v| serialize(trim_ws(v))).collect() };
    Some((RuleKind::Import { layer: name, media }, text))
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
        match (at.to_ascii_lowercase().as_str(), block.is_some()) {
            ("scope", true) => {
                scope_prelude_in(p, matches!(ctx, RuleContext::Scope | RuleContext::Style))?;
                let (start, end) = scope_bounds(p)?;
                let (start, end) = (start.map(serialize), end.map(serialize));
                prelude = "@scope".into();
                if let Some(s) = &start { prelude.push_str(&format!(" ({s})")); }
                if let Some(s) = &end { prelude.push_str(&format!(" to ({s})")); }
                next = RuleContext::Scope;
                RuleKind::Scope { start, end }
            }
            ("layer", true) => {
                let name = if p.is_empty() { String::new() } else { layer(p)? };
                prelude = if name.is_empty() { "@layer".into() } else { format!("@layer {name}") };
                RuleKind::LayerBlock(name)
            }
            ("layer", false) => {
                let names: Vec<_> = split_commas(p).iter().map(|n| layer(n)).collect::<Option<_>>()?;
                prelude = format!("@layer {}", names.join(", "));
                RuleKind::LayerStatement(names)
            }
            ("import", false) if ctx == RuleContext::Sheet => {
                let (kind, text) = import_rule(p)?;
                prelude = text;
                kind
            }
            ("keyframes" | "-webkit-keyframes", true) => {
                let name = match p {
                    [Token::String(s)] => s,
                    [Token::Ident(s)] if !["none", "inherit", "initial", "revert", "revert-layer", "unset", "default"]
                        .iter().any(|k| s.eq_ignore_ascii_case(k)) => s,
                    _ => return None,
                };
                next = RuleContext::Keyframes;
                RuleKind::Keyframes(name.clone())
            }
            ("media", true) => RuleKind::Media,
            ("supports", true) => RuleKind::Supports,
            ("font-face", true) if p.is_empty() => RuleKind::FontFace,
            ("scope" | "import", _) => return None,
            _ => RuleKind::Other,
        }
    } else {
        block?;
        prelude = cssom_selector(head, ctx)?;
        next = RuleContext::Style;
        RuleKind::Style
    };
    if next == RuleContext::Sheet { next = RuleContext::Group; }
    let mut rule = CssomRule { kind, prelude, text: String::new(), body: None, children: Vec::new(), child_context: next };
    match block {
        Some(b) if matches!(rule.kind, RuleKind::Keyframe) => {
            rule.body = Some(super::keyframe_text_in(b, src));
            rule.refresh();
        }
        Some(b) if matches!(rule.kind, RuleKind::FontFace) => {
            rule.body = Some(serialize(b));
            rule.refresh();
        }
        Some(b) if matches!(rule.kind, RuleKind::Other) || depth >= crate::nesting::MAX_NEST_DEPTH => {
            rule.text = format!("{} {{{}}}", rule.prelude, serialize(b));
        }
        Some(b) => {
            let (decls, children) = parse_list(b, next, depth + 1, matches!(rule.kind, RuleKind::Style), constructed, src);
            if matches!(rule.kind, RuleKind::Style) { rule.body = Some(decls); }
            rule.children = children;
            rule.refresh();
        }
        None => rule.text = format!("{};", rule.prelude),
    }
    Some(rule)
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
    let mut i = 0;
    while i < tokens.len() {
        if matches!(tokens[i], Token::Whitespace | Token::Cdo | Token::Cdc | Token::Semicolon) { i += 1; continue; }
        let start = i;
        let custom = matches!(&tokens[start], Token::Ident(s) if s.starts_with("--"))
            && trim_ws(&tokens[start + 1..]).first() == Some(&Token::Colon);
        while i < tokens.len() && tokens[i] != Token::Semicolon && (custom || tokens[i] != Token::LeftBrace) {
            i = block_end(tokens, i) + 1;
        }
        let head = &tokens[start..i.min(tokens.len())];
        let block = if tokens.get(i) == Some(&Token::LeftBrace) {
            let end = block_end(tokens, i);
            let block = &tokens[i + 1..end];
            i = end;
            Some(block)
        } else { None };
        i += 1;
        if block.is_none() && matches!(ctx, RuleContext::Scope | RuleContext::Style) {
            if let Some(d) = parse_declaration(head, src) {
                let tokens = trim_ws(&d.value);
                let mut value = d.declaration_value_text().into_owned();
                if constructed && style_rule && !value.eq_ignore_ascii_case("currentcolor") && matches!(d.name.as_str(),
                    "color" | "background-color" | "border-color" | "border-top-color" | "border-right-color" |
                    "border-bottom-color" | "border-left-color" | "outline-color" | "fill" | "stroke") {
                    if let Some(color) = crate::color::parse_color(tokens, makepad_web_types::Color::BLACK) {
                        value = crate::cssom_serialize::color(color);
                    }
                }
                // A block the end of input closed (CSS Syntax 3 §5.4.9) would swallow a `;`.
                let sep = if ends_open(tokens) { "" } else { ";" };
                declarations.push(format!("{}: {}{}{sep}", d.name, value, if d.important { " !important" } else { "" }));
                continue;
            }
        }
        if let Some(rule) = parse_rule(head, block, ctx, depth, constructed, src) {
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
        if tokens[i].is_open() && block_end(tokens, i) >= tokens.len() {
            return true;
        }
        i = if tokens[i].is_open() { block_end(tokens, i) + 1 } else { i + 1 };
    }
    false
}

pub fn cssom_rules(css: &str, ctx: RuleContext, constructed: bool) -> Vec<CssomRule> {
    super::with_source(css, |tokens, src| parse_list(tokens, ctx, 0, false, constructed, src).1)
}
