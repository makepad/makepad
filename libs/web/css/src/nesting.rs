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

use crate::parser::{
    layer_name, parse_declaration, parse_declaration_list_in, Source, parse_keyframes, parse_media_query_list,
    parse_scope_prelude, trim_ws, ContainerRule, CssRule, Declaration, FontFaceRule, LayerBlockRule,
    LayerStatementRule, MediaRule, ScopeRule, StyleRule, SupportsRule,
};
use crate::selector::{parse_selector_list, SelectorList};
use crate::tokenizer::{block_end, Token};
use crate::values::split_commas;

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
    for (i, arm) in split_commas(tokens).into_iter().enumerate() {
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

/// Parses the body of an `@scope` rule (which allows both style/at-rules AND direct declarations).
pub(crate) fn parse_scoped_block(parent: &[Token], selectors: &SelectorList, block: &[Token], out: &mut Vec<CssRule>, src: Option<Source>) {
    let mut decls = Vec::new();
    let mut i = 0;
    while i < block.len() {
        match &block[i] {
            Token::Whitespace | Token::Semicolon => i += 1,
            Token::AtKeyword(name) => {
                let name = name.to_ascii_lowercase();
                let prelude_end = find(block, i + 1, |t| matches!(t, Token::LeftBrace | Token::Semicolon));
                let prelude = &block[i + 1..prelude_end];
                if block.get(prelude_end) != Some(&Token::LeftBrace) {
                    if name == "layer" {
                        let names: Option<Vec<_>> = split_commas(prelude).into_iter().map(|n| layer_name(trim_ws(n))).collect();
                        if let Some(names) = names {
                            flush(selectors, &mut decls, out);
                            out.push(CssRule::LayerStatement(LayerStatementRule { names }));
                        }
                    }
                    i = (prelude_end + 1).min(block.len());
                    continue;
                }
                let (inner, next) = block_at(block, prelude_end);
                i = next;
                // Name-defining at-rules inside `@scope` apply globally, unaffected by the scope.
                match name.as_str() {
                    "keyframes" | "-webkit-keyframes" | "-moz-keyframes" => {
                        flush(selectors, &mut decls, out);
                        out.push(CssRule::Keyframes(parse_keyframes(prelude, inner, src)));
                        continue;
                    }
                    "property" => {
                        if let Some(rule) = crate::registered::parse_property_rule(prelude, inner) {
                            flush(selectors, &mut decls, out);
                            out.push(CssRule::Property(rule));
                        }
                        continue;
                    }
                    "font-face" => {
                        flush(selectors, &mut decls, out);
                        out.push(CssRule::FontFace(FontFaceRule {
                            declarations: parse_declaration_list_in(inner, src),
                        }));
                        continue;
                    }
                    _ => {}
                }
                let mut rules = Vec::new();
                let wrap = match name.as_str() {
                    "media" => Some(CssRule::Media(MediaRule { query: parse_media_query_list(prelude), rules: Vec::new() })),
                    "container" => ContainerRule::parse(prelude).map(CssRule::Container),
                    "supports" => Some(CssRule::Supports(SupportsRule {
                        supported: crate::cssom::eval_supports_tokens(prelude),
                        rules: Vec::new(),
                    })),
                    "layer" => {
                        let p = trim_ws(prelude);
                        let lname = if p.is_empty() { Some(Vec::new()) } else { layer_name(p) };
                        lname.map(|name| CssRule::LayerBlock(LayerBlockRule { name, rules: Vec::new() }))
                    }
                    "scope" => parse_scope_prelude(prelude).map(|(start, end)| CssRule::Scope(ScopeRule { start, end, rules: Vec::new() })),
                    _ => None,
                };
                let Some(mut wrap) = wrap else { continue };
                flush(selectors, &mut decls, out);
                parse_scoped_block(parent, selectors, inner, &mut rules, src);
                match &mut wrap {
                    CssRule::Media(m) => m.rules = rules,
                    CssRule::Supports(s) => s.rules = rules,
                    CssRule::Container(c) => c.rules = rules,
                    CssRule::LayerBlock(l) => l.rules = rules,
                    CssRule::Scope(sc) => sc.rules = rules,
                    _ => {}
                }
                out.push(wrap);
            }
            _ => {
                let semi = find(block, i, |t| *t == Token::Semicolon);
                if is_declaration(&block[i..semi]) {
                    if let Some(d) = parse_declaration(&block[i..semi], src) {
                        decls.push(d);
                    }
                    i = (semi + 1).min(block.len());
                    continue;
                }
                let open = find(block, i, |t| matches!(t, Token::LeftBrace | Token::Semicolon));
                if block.get(open) != Some(&Token::LeftBrace) {
                    i = (open + 1).min(block.len());
                    continue;
                }
                let prelude = desugar_scope_selector(&block[i..open], false);
                let (inner, next) = block_at(block, open);
                i = next;
                if let Ok(sel) = parse_selector_list(&prelude) {
                    flush(selectors, &mut decls, out);
                    style_block(trim_ws(&prelude), &sel, inner, 0, out, src);
                }
            }
        }
    }
    flush(selectors, &mut decls, out);
}

/// Parses a top-level style rule and everything nested in it into `out`.
pub(crate) fn parse_style_rule(prelude: &[Token], block: &[Token], out: &mut Vec<CssRule>, src: Option<Source>) {
    let expanded;
    let prelude = if prelude.contains(&Token::Delim('&')) {
        expanded = desugar_scope_selector(prelude, false);
        &expanded
    } else { prelude };
    if let Ok(selectors) = parse_selector_list(prelude) {
        style_block(trim_ws(prelude), &selectors, block, 0, out, src);
    }
}

/// The end (exclusive) of the component value at `i`.
fn skip(t: &[Token], i: usize) -> usize {
    if t[i].is_open() { (block_end(t, i) + 1).min(t.len()) } else { i + 1 }
}

/// The index of the first top-level token at or after `i` matching `stop`, or the end.
fn find(t: &[Token], mut i: usize, stop: impl Fn(&Token) -> bool) -> usize {
    while i < t.len() && !stop(&t[i]) {
        i = skip(t, i);
    }
    i
}

/// The contents of the `{}` block at `open` and the index after it.
fn block_at(t: &[Token], open: usize) -> (&[Token], usize) {
    let end = block_end(t, open);
    (&t[(open + 1).min(end)..end], (end + 1).min(t.len()))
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
    let others = value.iter().filter(|tok| **tok != Token::Whitespace).count();
    !has_block || (value.first() == Some(&Token::LeftBrace) && skip(value, 0) >= value.len() && others > 0)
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
    for (i, part) in split_commas(nested).into_iter().enumerate() {
        let part = trim_ws(part);
        let amps = part.iter().filter(|t| **t == Token::Delim('&')).count();
        let comma = usize::from(i > 0);
        let implicit = usize::from(amps == 0);
        let added = (parent.len() + 3).checked_mul(amps.max(1))?
            .checked_add(part.len() - amps + implicit + comma)?;
        if added > MAX_NESTED_PRELUDE_TOKENS - out.len() {
            return None;
        }
        if i > 0 {
            out.push(Token::Comma);
        }
        if amps == 0 {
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
        out.push(CssRule::Style(StyleRule { selectors: selectors.clone(), declarations: std::mem::take(decls) }));
    }
}

/// Parses the contents of a style block whose selector is `parent` (as
/// tokens) / `selectors` (parsed), pushing the rules it yields in order.
fn style_block(parent: &[Token], selectors: &SelectorList, block: &[Token], depth: usize, out: &mut Vec<CssRule>, src: Option<Source>) {
    let mut decls = Vec::new();
    let mut i = 0;
    while i < block.len() {
        match &block[i] {
            Token::Whitespace | Token::Semicolon => i += 1,
            Token::AtKeyword(name) => {
                let name = name.to_ascii_lowercase();
                let prelude_end = find(block, i + 1, |t| matches!(t, Token::LeftBrace | Token::Semicolon));
                let prelude = &block[i + 1..prelude_end];
                if block.get(prelude_end) != Some(&Token::LeftBrace) {
                    i = prelude_end + 1;
                    continue;
                }
                let (inner, next) = block_at(block, prelude_end);
                i = next;
                if depth + 1 >= MAX_NEST_DEPTH {
                    continue;
                }
                let mut rules = Vec::new();
                let wrap = match name.as_str() {
                    "media" => Some(CssRule::Media(MediaRule { query: parse_media_query_list(prelude), rules: Vec::new() })),
                    "container" => ContainerRule::parse(prelude).map(CssRule::Container),
                    "supports" => Some(CssRule::Supports(SupportsRule {
                        supported: crate::cssom::eval_supports_tokens(prelude),
                        rules: Vec::new(),
                    })),
                    "layer" => {
                        let p = trim_ws(prelude);
                        let name = if p.is_empty() { Some(Vec::new()) } else { layer_name(p) };
                        name.map(|name| CssRule::LayerBlock(LayerBlockRule { name, rules: Vec::new() }))
                    }
                    "scope" => parse_scope_prelude(prelude).map(|(start, end)| CssRule::Scope(ScopeRule { start, end, rules: Vec::new() })),
                    _ => None,
                };
                let Some(mut wrap) = wrap else { continue };
                flush(selectors, &mut decls, out);
                style_block(parent, selectors, inner, depth + 1, &mut rules, src);
                match &mut wrap {
                    CssRule::Media(m) => m.rules = rules,
                    CssRule::Supports(s) => s.rules = rules,
                    CssRule::Container(c) => c.rules = rules,
                    CssRule::LayerBlock(l) => l.rules = rules,
                    CssRule::Scope(sc) => sc.rules = rules,
                    _ => {}
                }
                out.push(wrap);
            }
            _ => {
                let semi = find(block, i, |t| *t == Token::Semicolon);
                if is_declaration(&block[i..semi]) {
                    if let Some(d) = parse_declaration(&block[i..semi], src) {
                        decls.push(d);
                    }
                    i = semi + 1;
                    continue;
                }
                let open = find(block, i, |t| matches!(t, Token::LeftBrace | Token::Semicolon));
                if block.get(open) != Some(&Token::LeftBrace) {
                    // A rule prelude ended by `;` is dropped up to it.
                    i = open + 1;
                    continue;
                }
                let prelude = &block[i..open];
                let (inner, next) = block_at(block, open);
                i = next;
                // A nested rule with an empty prelude (`{}`) is invalid, not `&`.
                if depth + 1 >= MAX_NEST_DEPTH || trim_ws(prelude).is_empty() {
                    continue;
                }
                let Some(tokens) = desugar(prelude, parent) else {
                    static WARN: std::sync::Once = std::sync::Once::new();
                    WARN.call_once(|| eprintln!("CSS nesting: expanded selector exceeds {MAX_NESTED_PRELUDE_TOKENS} tokens"));
                    continue;
                };
                if let Ok(nested) = parse_selector_list(&tokens) {
                    flush(selectors, &mut decls, out);
                    style_block(&tokens, &nested, inner, depth + 1, out, src);
                }
            }
        }
    }
    flush(selectors, &mut decls, out);
}
