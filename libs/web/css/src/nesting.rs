#![forbid(unsafe_code)]
//! CSS Nesting 1: a style rule's block may hold nested style rules and
//! nested `@media`, `@supports`, `@container` and `@layer` rules. They are desugared while
//! parsing into flat rules: `&` becomes `:is(<parent>)` (so it carries the
//! parent's specificity, §3), a nested selector without `&` is relative to
//! `:is(<parent>)`, and declarations after a nested rule form a rule of their
//! own that follows it, so source order in the cascade is exact (§4.1).
//!
//! Cost: one pass over the block's tokens per nesting level; a nested
//! selector is copied once with the parent's prelude spliced in.

use std::borrow::Cow;

use crate::mixin::{Context, Frame};
use crate::parser::{
    declaration_bound, definition_rule, group_rule, items, layer_statement, parse_declaration, parse_scope_prelude,
    scope_bounds, scope_prelude_in, trim_ws, CssRule, Declaration, List, Source, StyleRule,
};
use crate::selector::{parse_selector_list, SelectorList};
use crate::tokenizer::{component_end, Token};
use crate::values::comma_items;

/// Deepest nesting of style rules and conditional rules inside them.
pub const MAX_NEST_DEPTH: usize = 32;
const MAX_NESTED_PRELUDE_TOKENS: usize = 65_536;

/// Desugars `&` and leading relative combinators (`>`, `+`, `~`) inside an `@scope`
/// rule body (`for_end = false` -> `:where(:scope)` with zero specificity) or `<scope-end>`
/// prelude (`for_end = true` -> `:scope`).
pub(crate) fn desugar_scope_selector(tokens: &[Token], for_end: bool) -> Vec<Token> {
    let push_scope = |out: &mut Vec<Token>| {
        if for_end {
            out.push(Token::Colon);
            out.push(Token::Ident("scope".into()));
        } else {
            out.push(Token::Colon);
            out.push(Token::Function("where".into()));
            out.push(Token::Colon);
            out.push(Token::Ident("scope".into()));
            out.push(Token::RightParen);
        }
    };
    let mut out = Vec::with_capacity(tokens.len() + 8);
    for (i, arm) in comma_items(tokens).enumerate() {
        if i > 0 {
            out.push(Token::Comma);
        }
        let arm = trim_ws(arm);
        if matches!(arm.first(), Some(Token::Delim('>' | '+' | '~'))) {
            push_scope(&mut out);
            out.push(Token::Whitespace);
        }
        for tok in arm {
            if *tok == Token::Delim('&') {
                push_scope(&mut out);
            } else {
                out.push(tok.clone());
            }
        }
    }
    out
}

/// Declarations and `&` in an `@scope` body refer to `:where(:scope)`.
pub(crate) fn parse_scoped_block<'a>(block: &'a [Token], depth: usize, out: &mut Vec<CssRule>,
    src: Option<Source>, frame: &mut Frame<'a>) {
    let root = desugar_scope_selector(&[Token::Delim('&')], false);
    if let Ok(scope) = parse_selector_list(&root) {
        contents(None, Cow::Owned(scope), block, depth, out, src, frame);
    }
}

/// Parses a top-level style rule and its nested rules. Even an empty rule with valid
/// selectors ends the stylesheet's import prefix.
pub(crate) fn parse_style_rule(prelude: &[Token], block: &[Token], out: &mut Vec<CssRule>, src: Option<Source>, mixins: Context) -> bool {
    let Ok(selectors) = parse_selector_list(prelude) else { return false };
    if !looks_like_custom_property(prelude) {
        style_block(trim_ws(prelude), Cow::Owned(selectors), block, 0, out, src, &mut Frame::new(mixins));
    }
    true
}

/// `--name:` opening a rule's prelude: the rule is ignored (CSS Syntax 3 §5.4.3), since
/// the same text in a style block is a declaration.
pub(crate) fn looks_like_custom_property(prelude: &[Token]) -> bool {
    matches!(trim_ws(prelude), [Token::Ident(name), rest @ ..]
        if name.starts_with("--") && matches!(rest.iter().find(|t| **t != Token::Whitespace), Some(Token::Colon)))
}

/// True when `item` (up to a `;`) reads as a declaration rather than a
/// nested rule (Syntax 3 §5.5.4): `name :` and, unless it is a custom
/// property, no `{}` block alongside other value tokens.
fn is_declaration(item: &[Token]) -> bool {
    let t = trim_ws(item);
    let Some(Token::Ident(name)) = t.first() else { return false };
    let rest = trim_ws(&t[1..]);
    if rest.first() != Some(&Token::Colon) {
        return false;
    }
    if name.starts_with("--") {
        return true;
    }
    let value = trim_ws(&rest[1..]);
    let has_block = value.iter().any(|tok| *tok == Token::LeftBrace);
    !has_block || (value.first() == Some(&Token::LeftBrace) && component_end(value, 0) >= value.len())
}

/// `tokens` with every `&` replaced by `:is(<parent>)`; `None` past the size limit.
fn substitute_parent(tokens: &[Token], parent: &[Token]) -> Option<Vec<Token>> {
    let amps = tokens.iter().filter(|t| **t == Token::Delim('&')).count();
    if (parent.len() + 3).checked_mul(amps)?.checked_add(tokens.len())? > MAX_NESTED_PRELUDE_TOKENS {
        return None;
    }
    let mut out = Vec::with_capacity(tokens.len());
    for tok in tokens {
        if *tok == Token::Delim('&') {
            out.push(Token::Colon);
            out.push(Token::Function("is".into()));
            out.extend_from_slice(parent);
            out.push(Token::RightParen);
        } else {
            out.push(tok.clone());
        }
    }
    Some(out)
}

/// An `@scope` inside a style rule (CSS Nesting 1 §3.3): the `<scope-start>` is a nested
/// selector, so one without `&` selects descendants of the parent rule.
fn nested_scope_prelude(prelude: &[Token], parent: &[Token]) -> Option<(Option<SelectorList>, Option<SelectorList>)> {
    let (start, end) = scope_bounds(prelude)?;
    let mut out = Vec::new();
    let mut group = |tokens: Vec<Token>| {
        out.push(Token::LeftParen);
        out.extend(tokens);
        out.push(Token::RightParen);
    };
    if let Some(start) = start {
        group(desugar(start, parent)?);
    }
    if let Some(end) = end {
        let end = substitute_parent(end, parent)?;
        out.push(Token::Ident("to".into()));
        out.push(Token::LeftParen);
        out.extend(end);
        out.push(Token::RightParen);
    }
    // The parent rule anchors the start, not an outer `:scope`.
    scope_prelude_in(&out, false)
}

/// Make the selector absolute, checking the size before copying each arm.
fn desugar(nested: &[Token], parent: &[Token]) -> Option<Vec<Token>> {
    let mut out = Vec::new();
    let append_parent = |out: &mut Vec<Token>| {
        out.push(Token::Colon);
        out.push(Token::Function("is".into()));
        out.extend_from_slice(parent);
        out.push(Token::RightParen);
    };
    for (i, part) in comma_items(nested).enumerate() {
        let part = trim_ws(part);
        let amps = part.iter().filter(|t| **t == Token::Delim('&')).count();
        let comma = usize::from(i > 0);
        // A relative selector keeps its implicit `&` even when it also writes one.
        let relative = amps == 0 || matches!(part.first(), Some(Token::Delim('>' | '+' | '~')));
        let implicit = usize::from(relative);
        let added = (parent.len() + 3).checked_mul(amps + implicit)?
            .checked_add(part.len() - amps + implicit + comma)?;
        if added > MAX_NESTED_PRELUDE_TOKENS - out.len() {
            return None;
        }
        if i > 0 {
            out.push(Token::Comma);
        }
        if relative {
            append_parent(&mut out);
            out.push(Token::Whitespace);
        }
        for tok in part {
            if *tok == Token::Delim('&') {
                append_parent(&mut out);
            } else {
                out.push(tok.clone());
            }
        }
    }
    Some(out)
}

fn flush(selectors: &SelectorList, decls: &mut Vec<Declaration>, out: &mut Vec<CssRule>) {
    if !decls.is_empty() {
        out.push(CssRule::Style(StyleRule { selectors: selectors.clone(), declarations: std::mem::take(decls), custom_urls: None }));
    }
}

/// Parses the contents of a style block whose selector is `parent` (as
/// tokens) / `selectors` (parsed), pushing the rules it yields in order.
fn style_block<'a>(parent: &[Token], selectors: Cow<'_, SelectorList>, block: &'a [Token], depth: usize,
    out: &mut Vec<CssRule>, src: Option<Source>, frame: &mut Frame<'a>) {
    let saved = frame.private(block);
    contents(Some(parent), selectors, block, depth, out, src, frame);
    frame.restore(saved);
}

/// A style rule has parent selector tokens. A scope body has no parent and can
/// contain global definitions. Groups inherit this context until a new scope.
fn contents<'a>(parent: Option<&[Token]>, selectors: Cow<'_, SelectorList>, block: &'a [Token], depth: usize,
    out: &mut Vec<CssRule>, src: Option<Source>, frame: &mut Frame<'a>) {
    let mut decls = if parent.is_some() {
        out.extend(frame.parameter_types.drain(..).map(CssRule::Property));
        std::mem::take(&mut frame.parameters)
    } else {
        Vec::new()
    };
    decls.reserve_exact(declaration_bound(block));
    for item in items(block, List::Nested) {
        match item.head {
            [Token::AtKeyword(name), prelude @ ..] => {
                let name = crate::values::lowercase(name);
                let body = item.body;
                if let Some(parent) = parent.filter(|_| matches!(&*name, "apply" | "contents")) {
                    if depth + 1 >= MAX_NEST_DEPTH { continue }
                    flush(&selectors, &mut decls, out);
                    if name == "apply" {
                        if let Some((inner, mut call)) = frame.enter(prelude, body) {
                            style_block(parent, Cow::Borrowed(&selectors), inner, depth + 1, out, src, &mut call);
                            frame.leave(&call);
                        } else if frame.unresolved(prelude) {
                            out.push(frame.defer(parent, item.full));
                        }
                    } else if trim_ws(prelude).is_empty() {
                        frame.contents(body, |inner, caller| {
                            style_block(parent, Cow::Borrowed(&selectors), inner, depth + 1, out, src, caller);
                        });
                    }
                    continue;
                }
                let Some(inner) = body else {
                    if parent.is_none() && name == "layer" {
                        if let Some(rule) = layer_statement(prelude) {
                            flush(&selectors, &mut decls, out);
                            out.push(rule);
                        }
                    }
                    continue;
                };
                if parent.is_some() {
                    if name == "private" && trim_ws(prelude).is_empty() {
                        frame.emit_private(inner, &mut decls);
                        continue;
                    }
                    if depth + 1 >= MAX_NEST_DEPTH { continue; }
                } else if let Some(rule) = definition_rule(&name, prelude, inner, src) {
                    flush(&selectors, &mut decls, out);
                    out.push(rule);
                    continue;
                }
                let scope = || match parent {
                    Some(tokens) => nested_scope_prelude(prelude, tokens),
                    None => parse_scope_prelude(prelude),
                };
                let Some(mut rule) = group_rule(&name, prelude, src, scope) else { continue };
                flush(&selectors, &mut decls, out);
                let Some(rules) = rule.children_mut() else { continue };
                if parent.is_none() {
                    // Scoped groups don't expand selectors but create recursive
                    // parser, cascade and drop frames. Count those separately.
                    if frame.scope_groups >= 128 { continue; }
                    frame.scope_groups += 1;
                    contents(None, Cow::Borrowed(&selectors), inner, depth, rules, src, frame);
                    frame.scope_groups -= 1;
                } else if name == "scope" {
                    parse_scoped_block(inner, depth + 1, rules, src, frame);
                } else {
                    contents(parent, Cow::Borrowed(&selectors), inner, depth + 1, rules, src, frame);
                }
                out.push(rule);
            }
            prelude => {
                let Some(inner) = item.body else {
                    if is_declaration(prelude) {
                        if let Some(mut d) = parse_declaration(prelude, src) {
                            if parent.is_some() { frame.bind(&mut d); }
                            decls.push(d);
                        }
                    }
                    continue;
                };
                let (tokens, child_depth) = if let Some(parent) = parent {
                    // An empty prelude (`{}`) is invalid, not `&`.
                    if depth + 1 >= MAX_NEST_DEPTH || trim_ws(prelude).is_empty() {
                        continue;
                    }
                    let Some(tokens) = desugar(prelude, parent) else {
                        static WARN: std::sync::Once = std::sync::Once::new();
                        WARN.call_once(|| eprintln!("CSS nesting: expanded selector exceeds {MAX_NESTED_PRELUDE_TOKENS} tokens"));
                        continue;
                    };
                    (tokens, depth + 1)
                } else {
                    (desugar_scope_selector(prelude, false), depth)
                };
                if let Ok(nested) = parse_selector_list(&tokens) {
                    flush(&selectors, &mut decls, out);
                    style_block(trim_ws(&tokens), Cow::Owned(nested), inner, child_depth, out, src, frame);
                }
            }
        }
    }
    // The last rule takes the selectors that the rules before it copied.
    if !decls.is_empty() {
        out.push(CssRule::Style(StyleRule { selectors: selectors.into_owned(), declarations: decls, custom_urls: None }));
    }
}

#[cfg(test)]
mod tests {
    use crate::parser::{parse_stylesheet, CssRule};
    use crate::selector::Specificity;

    fn style_specificities(rules: &[CssRule]) -> Vec<Specificity> {
        rules.iter().flat_map(|r| match r {
            CssRule::Style(s) => s.selectors.selectors.iter().map(|s| s.specificity).collect(),
            CssRule::Scope(s) => style_specificities(&s.rules),
            _ => Vec::new(),
        }).collect()
    }

    #[test]
    fn excessive_nesting_recovers_at_the_next_rule() {
        for open in ["@media all {", "@scope (.s) {", ".x {"] {
            let css = format!("{} * {{ color:red }} {} #ok {{ color:green }}", open.repeat(5000), "}".repeat(5000));
            let sheet = parse_stylesheet(&css);
            assert!(matches!(sheet.rules.last(), Some(CssRule::Style(s)) if s.selectors.selectors[0].specificity == Specificity(1, 0, 0)));
        }
        let selector = format!("{}x{}", ":not(".repeat(5000), ")".repeat(5000));
        assert!(crate::parse_selector_str(&selector).is_err());
    }

    #[test]
    fn scoped_groups_order_declarations_and_global_definitions() {
        let sheet = parse_stylesheet("@scope (.a) { @media all { color: red; @layer x, y;
            @font-face { font-family: x } @-webkit-keyframes k { from { top: 0 } }
            &.b { @font-face { font-family: ignored } color: blue } color: green } }");
        let [CssRule::Scope(scope)] = sheet.rules.as_slice() else { panic!() };
        let [CssRule::Media(media)] = scope.rules.as_slice() else { panic!() };
        assert!(matches!(media.rules.as_slice(), [CssRule::Style(_), CssRule::LayerStatement(_),
            CssRule::FontFace(_), CssRule::Keyframes(_), CssRule::Style(_), CssRule::Style(_)]));
        assert_eq!(style_specificities(&media.rules), [Specificity(0, 0, 0), Specificity(0, 1, 0), Specificity(0, 0, 0)]);
    }

    #[test]
    fn empty_valid_rules_close_the_import_prefix() {
        for prefix in ["a {}", "@scope {}", "@property bad {}", "@supports (foo: bar) {}"] {
            assert!(parse_stylesheet(&format!("{prefix} @import 'late.css';")).imports().next().is_none());
        }
        let sheet = parse_stylesheet("@starting-style bad {} @layer a; @import 'ok.css';");
        assert_eq!(sheet.imports().count(), 1);
    }

    #[test]
    fn relative_selector_keeps_its_implicit_parent() {
        let sheet = parse_stylesheet("#a { > .b & { color: red } }");
        assert_eq!(style_specificities(&sheet.rules), [Specificity(2, 1, 0)]);
    }

    #[test]
    fn nested_scope_body_has_scope_specificity() {
        let sheet = parse_stylesheet(".a { @scope (&) { color: red; .b { color: red } } }");
        assert_eq!(style_specificities(&sheet.rules), [Specificity(0, 0, 0), Specificity(0, 1, 0)]);
    }

    #[test]
    fn scopes_nest_past_the_style_rule_limit() {
        let depth = super::MAX_NEST_DEPTH * 3;
        let css = format!("{}span {{ color: green }}{}", "@scope (.s) { ".repeat(depth), "}".repeat(depth));
        assert_eq!(style_specificities(&parse_stylesheet(&css).rules), [Specificity(0, 0, 1)]);
    }

    #[test]
    fn top_level_nesting_selector_keeps_its_rules() {
        let sheet = parse_stylesheet("& { @media screen { &.b { color: green } } }");
        assert_eq!(sheet.rules.len(), 1);
    }
}
