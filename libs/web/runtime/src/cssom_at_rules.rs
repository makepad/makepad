#![forbid(unsafe_code)]
//! The CSSOM of the descriptor at-rules the style engine keeps as text: `CSSPageRule` (CSSOM
//! §6.4.6), `CSSCounterStyleRule` (CSS Counter Styles 3 §9.1), `CSSFontPaletteValuesRule` and
//! `CSSFontFeatureValuesRule` (CSS Fonts 4 §9), `CSSPositionTryRule` (CSS Anchor Positioning 1
//! §5.1). `@page` and `@position-try` accept only the properties of their context. A descriptor reads the last declaration of it
//! that is valid there. No descriptor takes a value that needs an element: `random()`,
//! `random-item()` (CSS Values 5 §9) and `sibling-index()` / `sibling-count()` (§11.1) make a
//! declaration invalid in every descriptor context, `@font-face` and `@page` included.

use super::{own, rule_at, rule_location, rule_prop, sheet_rules, with_host, HostClass, RuleKind, TopRule};
use crate::js_host::{accessor, WebHost};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue};
use makepad_web_css::tokenizer::block_end;
use makepad_web_css::{parse_declaration_list, tokenize, Declaration, Token};

/// The interfaces this module adds, each over `CSSRule`.
pub(super) const INTERFACES: [&str; 5] =
    ["CSSPageRule", "CSSCounterStyleRule", "CSSFontPaletteValuesRule", "CSSFontFeatureValuesRule", "CSSPositionTryRule"];

/// The interface of `rule`: the engine's for the rules it models, else by at-keyword.
pub(super) fn interface(rule: &TopRule) -> &'static str {
    if !matches!(rule.kind, RuleKind::Other) {
        return rule.kind.interface();
    }
    match at_keyword(rule).as_str() {
        "page" => "CSSPageRule",
        "counter-style" => "CSSCounterStyleRule",
        "font-palette-values" => "CSSFontPaletteValuesRule",
        "font-feature-values" => "CSSFontFeatureValuesRule",
        "position-try" => "CSSPositionTryRule",
        _ => "CSSRule",
    }
}

fn at_keyword(rule: &TopRule) -> String {
    let head = rule.prelude.trim_start().strip_prefix('@').unwrap_or("");
    head.split(|c: char| c.is_whitespace() || c == '{').next().unwrap_or("").to_ascii_lowercase()
}

/// The prelude after the at-keyword: a counter style's or palette's name, a page selector.
fn prelude_rest(rule: &TopRule) -> String {
    let head = rule.prelude.trim_start().strip_prefix('@').unwrap_or("");
    head.split_once(char::is_whitespace).map_or("", |(_, rest)| rest).trim().to_owned()
}

/// The contents of the rule's block, which the engine keeps only in the rule's text.
fn block(rule: &TopRule) -> Vec<Token> {
    let tokens = tokenize(&rule.text);
    let Some(open) = tokens.iter().position(|t| *t == Token::LeftBrace) else { return Vec::new() };
    let end = block_end(&tokens, open).min(tokens.len());
    tokens[open + 1..end].to_vec()
}

/// Whether a descriptor value avoids the functions that only an element gives a value.
fn element_free(value: &[Token]) -> bool {
    !value.iter().any(|t| matches!(t, Token::Function(f)
        if ["random", "random-item", "sibling-index", "sibling-count"].iter().any(|n| f.eq_ignore_ascii_case(n))))
}

/// Whether the page context takes `name` (CSS Paged Media 3 §3.5 and §7): the page
/// descriptors and the properties of the page box (its margins, padding, borders,
/// backgrounds, size, fonts and counters), custom properties too.
fn page_property(name: &str) -> bool {
    let boxes = ["margin", "padding", "border", "background", "font", "counter-", "outline"].iter().any(|p| name.starts_with(p))
        && !matches!(name, "border-collapse" | "border-spacing" | "margin-trim");
    name.starts_with("--") || boxes || matches!(name, "size" | "page-orientation" | "marks" | "bleed" | "color" | "direction"
        | "line-height" | "quotes" | "visibility" | "box-shadow" | "box-decoration-break" | "z-index"
        | "width" | "height" | "min-width" | "min-height" | "max-width" | "max-height")
}

/// Whether `@position-try` takes `name` (CSS Anchor Positioning 1 §5.1): the inset, margin,
/// sizing and self-alignment properties, `position-anchor` and `position-area`.
fn position_try_property(name: &str) -> bool {
    let inset = matches!(name, "top" | "right" | "bottom" | "left" | "inset") || name.starts_with("inset-");
    let margin = name == "margin" || (name.starts_with("margin-") && name != "margin-trim");
    let size = name.strip_prefix("min-").or_else(|| name.strip_prefix("max-")).unwrap_or(name);
    inset || margin || matches!(size, "width" | "height" | "block-size" | "inline-size")
        || matches!(name, "align-self" | "justify-self" | "place-self" | "position-anchor" | "position-area")
}

/// The declaration text a `@font-face`, `@page` or `@position-try` rule's `style` reads: its
/// declarations whose values need no element and whose properties its context takes. Any
/// other rule's declarations, as written.
pub(super) fn declaration_text(rule: &TopRule) -> String {
    let context: Option<fn(&str) -> bool> = match rule.kind {
        RuleKind::Other => match at_keyword(rule).as_str() {
            "page" => Some(page_property),
            "position-try" => Some(position_try_property),
            _ => return rule.body.clone().unwrap_or_default(),
        },
        RuleKind::FontFace => None,
        _ => return rule.body.clone().unwrap_or_default(),
    };
    let decls = if context.is_some() { parse_declaration_list(&block(rule)) } else {
        parse_declaration_list(&tokenize(rule.body.as_deref().unwrap_or_default()))
    };
    let takes = |name: &str| context.is_none_or(|takes| takes(&name.to_ascii_lowercase()));
    decls.iter().filter(|d| element_free(&d.value) && takes(&d.name)).map(|d| {
        format!("{}: {}{};", d.name, d.declaration_value_text().trim(), if d.important { " !important" } else { "" })
    }).collect::<Vec<_>>().join(" ")
}

/// Whether `value` is valid for the descriptor `name`. Every value must be element-free; a
/// counter style's symbols are strings or identifiers (images are not supported).
fn valid(name: &str, value: &[Token]) -> bool {
    let symbols = matches!(name, "negative" | "prefix" | "suffix" | "symbols" | "pad" | "additive-symbols" | "fallback");
    element_free(value) && value.iter().any(|t| !matches!(t, Token::Whitespace))
        && (!symbols || value.iter().all(|t| matches!(t, Token::Whitespace | Token::Comma | Token::String(_)
            | Token::Ident(_) | Token::Number { .. })))
}

/// The value of the descriptor `name` of `rule`, or empty.
fn descriptor(rule: &TopRule, name: &str) -> String {
    let decls: Vec<Declaration> = parse_declaration_list(&block(rule));
    decls.iter().rev().find(|d| d.name.eq_ignore_ascii_case(name) && valid(name, &d.value))
        .map(|d| d.declaration_value_text().trim().to_owned()).unwrap_or_default()
}

/// The entries of `rule`'s `@<kind>` feature blocks: each name with its non-negative integers,
/// a later valid declaration of a name replacing an earlier one.
fn feature_values(rule: &TopRule, kind: &str) -> Vec<(String, Vec<f64>)> {
    let tokens = block(rule);
    let mut out: Vec<(String, Vec<f64>)> = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let Token::AtKeyword(name) = &tokens[i] else { i += 1; continue };
        let Some(open) = tokens[i..].iter().position(|t| *t == Token::LeftBrace).map(|p| p + i) else { break };
        let end = block_end(&tokens, open).min(tokens.len());
        if name.eq_ignore_ascii_case(kind) {
            for d in parse_declaration_list(&tokens[open + 1..end]) {
                let values: Option<Vec<f64>> = d.value.iter().filter(|t| !matches!(t, Token::Whitespace)).map(|t| match t {
                    Token::Number { value, .. } if *value >= 0.0 && value.fract() == 0.0 => Some(f64::from(*value)),
                    _ => None,
                }).collect();
                if let Some(values) = values.filter(|v| !v.is_empty()) {
                    out.retain(|(k, _)| *k != d.name);
                    out.push((d.name.clone(), values));
                }
            }
        }
        i = end + 1;
    }
    out
}

/// The rule `t` is, read from its sheet's current text.
fn with_rule<R>(vm: &mut Vm, h: &WebHost, t: JsValue, f: impl FnOnce(&mut Vm, &TopRule) -> R) -> JsResult<Option<R>> {
    h.receiver_id(vm, t, HostClass::CssStyleRule)?;
    let (n, path) = rule_location(vm, h, t)?;
    let rules = sheet_rules(h, n);
    Ok(rule_at(&rules, &path).map(|rule| f(vm, rule)))
}

fn text_prop(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let text = with_rule(vm, h, t, |_, rule| match key {
            "name" | "selectorText" => prelude_rest(rule),
            "fontFamily" if at_keyword(rule) == "font-feature-values" => prelude_rest(rule),
            _ => descriptor(rule, &css_name(key)),
        })?;
        Ok(vm.new_string(&text.unwrap_or_default()))
    })
}

/// A `CSSFontFeatureValuesMap` (CSS Fonts 4 §9.1.1), a maplike of names to integer lists,
/// as a `Map` snapshot of the rule's blocks of `kind`.
fn feature_map(cx: &mut JsContext, t: JsValue, kind: &str) -> JsResult<JsValue> {
    let entries = with_host(cx, |vm, h| {
        let pairs = with_rule(vm, h, t, |vm, rule| {
            feature_values(rule, kind).into_iter().map(|(name, values)| {
                let key = vm.new_string(&name);
                let list = vm.new_array(values.into_iter().map(JsValue::number).collect());
                JsValue::from_obj(vm.new_array(vec![key, JsValue::from_obj(list)]))
            }).collect::<Vec<_>>()
        })?.unwrap_or_default();
        Ok(JsValue::from_obj(vm.new_array(pairs)))
    })?;
    let global = cx.vm.global;
    let map = own(cx.vm, global, "Map");
    cx.construct(map, &[entries], map)
}

/// `additiveSymbols` → `additive-symbols`.
fn css_name(idl: &str) -> String {
    let mut out = String::with_capacity(idl.len() + 4);
    for c in idl.chars() {
        if c.is_ascii_uppercase() { out.push('-'); out.push(c.to_ascii_lowercase()); } else { out.push(c); }
    }
    out
}

/// Installs the attributes of [`INTERFACES`] on their prototypes.
pub(super) fn install(vm: &mut Vm, h: &WebHost) {
    macro_rules! text {
        ($proto:expr, $($key:literal),+) => { $(accessor(vm, $proto, $key, Some(|cx, t, _| text_prop(cx, t, $key)), None);)+ };
    }
    macro_rules! maps {
        ($proto:expr, $($key:literal => $kind:literal),+) => { $(accessor(vm, $proto, $key, Some(|cx, t, _| feature_map(cx, t, $kind)), None);)+ };
    }
    let page = h.protos["CSSPageRule"];
    text!(page, "selectorText");
    accessor(vm, page, "style", Some(|cx, t, _| rule_prop(cx, t, "style")), None);
    text!(h.protos["CSSCounterStyleRule"], "name", "system", "symbols", "additiveSymbols", "negative", "prefix",
        "suffix", "range", "pad", "speakAs", "fallback");
    text!(h.protos["CSSFontPaletteValuesRule"], "name", "fontFamily", "basePalette", "overrideColors");
    let position_try = h.protos["CSSPositionTryRule"];
    text!(position_try, "name");
    accessor(vm, position_try, "style", Some(|cx, t, _| rule_prop(cx, t, "style")), None);
    let features = h.protos["CSSFontFeatureValuesRule"];
    text!(features, "fontFamily");
    maps!(features, "annotation" => "annotation", "ornaments" => "ornaments", "stylistic" => "stylistic",
        "swash" => "swash", "characterVariant" => "character-variant", "styleset" => "styleset");
}

/// Style declaration attributes of properties the style engine does not model: `font-stretch`
/// (CSS Fonts 4 §2.3) and the scroll-driven `animation-timeline` / `animation-range-*`
/// longhands of `animation`. Each reads as declared text, the last `!important` declaration
/// else the last one; writes go through the declaration's validation.
pub(super) fn install_declared_only(vm: &mut Vm, decl: makepad_js::ObjId) {
    macro_rules! declared {
        ($($camel:literal / $name:literal),+) => {$(
            for key in [$camel, $name] {
                accessor(vm, decl, key, Some(|cx, t, _| declared_text(cx, t, $name)), Some(|cx, t, a| {
                    let value = cx.to_string(a.first().copied().unwrap_or(JsValue::UNDEFINED))?;
                    crate::elem_bindings::css(cx, t, $name, Some(&value), "set", "")
                }));
            }
        )+};
    }
    declared!("fontStretch" / "font-stretch", "animationTimeline" / "animation-timeline",
        "animationRangeStart" / "animation-range-start", "animationRangeEnd" / "animation-range-end");
}

fn declared_text(cx: &mut JsContext, t: JsValue, name: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let (_, text) = super::decl_text(vm, h, t)?;
        let decls = makepad_web_css::parse_inline_style(&text);
        let named = || decls.iter().rev().filter(|d| d.name.eq_ignore_ascii_case(name));
        let pick = named().find(|d| d.important).or_else(|| named().next());
        Ok(vm.new_string(pick.map(|d| d.declaration_value_text()).as_deref().unwrap_or_default().trim()))
    })
}
