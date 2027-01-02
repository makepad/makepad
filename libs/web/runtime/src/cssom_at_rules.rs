#![forbid(unsafe_code)]
//! The CSSOM of the descriptor at-rules the style engine keeps as text: `CSSPageRule` (CSSOM
//! §6.4.6), `CSSCounterStyleRule` (CSS Counter Styles 3 §9.1), `CSSFontPaletteValuesRule` and
//! `CSSFontFeatureValuesRule` (CSS Fonts 4 §9), `CSSPositionTryRule` (CSS Anchor Positioning 1
//! §5.1), and in [`functions`] `CSSFunctionRule`. `@page` and `@position-try` accept only the properties of their context. A descriptor reads the last declaration of it
//! that is valid there. No descriptor takes a value that needs an element: `random()`,
//! `random-item()` (CSS Values 5 §9) and `sibling-index()` / `sibling-count()` (§11.1) make a
//! declaration invalid in every descriptor context, `@font-face` and `@page` included.

use super::{font_face_src, own, rule_location, rule_prop, set_rule_prop, sheets, with_host, HostClass, RuleKind, RuleTree, TopRule};
use crate::js_host::{host_parts, accessor, arg, field, method, WebHost};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::object::SlotValue;
use makepad_js::{Atom, JsContext, JsValue, ObjId, PropFlags};
use makepad_web_css::cssom::{dashed_name, serialize_selector};
use crate::paint_worklet_css::cssom_rules;
use makepad_web_css::parser::{is_page_margin, page_size_keywords, RuleContext};
use makepad_web_css::tokenizer::{block_end, serialize};
use makepad_web_css::tree_count::needs_element;
use makepad_web_css::{css_escape, eval_supports_str, parse_declaration_list, tokenize, Declaration, PropertyDescriptors, Token, ViewportCtx};
use super::SheetOwner;

#[path = "cssom_function.rs"]
pub(super) mod functions;

/// At-keyword, interface and base interface, in installation order. Margin
/// boxes have several keywords and function declarations have none.
pub(super) const INTERFACES: &[(Option<&str>, &str, &str)] = &[
    (Some("page"), "CSSPageRule", "CSSGroupingRule"),
    (Some("counter-style"), "CSSCounterStyleRule", "CSSRule"),
    (Some("font-palette-values"), "CSSFontPaletteValuesRule", "CSSRule"),
    (Some("font-feature-values"), "CSSFontFeatureValuesRule", "CSSRule"),
    (Some("position-try"), "CSSPositionTryRule", "CSSRule"),
    (Some("namespace"), "CSSNamespaceRule", "CSSRule"),
    (Some("container"), "CSSContainerRule", "CSSConditionRule"),
    (Some("property"), "CSSPropertyRule", "CSSRule"),
    (None, "CSSMarginRule", "CSSRule"),
    (Some("view-transition"), "CSSViewTransitionRule", "CSSRule"),
    (Some("function"), functions::RULE, "CSSGroupingRule"),
    (None, functions::DECLARATIONS, "CSSRule"),
];

/// `CSSRule.type` (CSSOM §6.4.2); rules added since the constants were frozen report 0.
pub(super) fn rule_type(rule: &TopRule) -> f64 {
    match interface(rule) {
        "CSSStyleRule" => 1., "CSSImportRule" => 3., "CSSMediaRule" => 4., "CSSFontFaceRule" => 5.,
        "CSSPageRule" => 6., "CSSKeyframesRule" => 7., "CSSKeyframeRule" => 8., "CSSMarginRule" => 9., "CSSNamespaceRule" => 10.,
        "CSSCounterStyleRule" => 11., "CSSSupportsRule" => 12., "CSSFontFeatureValuesRule" => 14., _ => 0.,
    }
}

/// The rules of sheet text as the CSSOM exposes them.
pub(super) fn parse_sheet(css: &str) -> Vec<TopRule> {
    let mut rules = cssom_rules(css, RuleContext::Sheet, false);
    let default_namespace = declares_default_namespace(&rules);
    normalize(&mut rules, true, default_namespace);
    rules
}

pub(super) fn declares_default_namespace(rules: &[TopRule]) -> bool {
    rules.iter().any(|r| namespace(r).is_some_and(|(prefix, _)| prefix.is_empty()))
}

/// `@namespace <prefix>? [ <url> | <string> ];` as `(prefix, uri)`.
fn namespace(rule: &TopRule) -> Option<(String, String)> {
    if !matches!(rule.kind, RuleKind::Other) || rule.body.is_some() || at_keyword(rule) != "namespace" {
        return None;
    }
    let tokens = tokenize(&rule.prelude);
    let (prefix, uri) = makepad_web_css::selector::parse_namespace(tokens.get(1..)?)?;
    Some((prefix.unwrap_or_default().to_owned(), uri.to_owned()))
}

pub(super) fn string(value: &str) -> String {
    serialize(&[Token::String(value.into())])
}

/// A `<page-selector>` (CSS Paged Media 3 §4): a name, then `:left`, `:right`, `:first` or
/// `:blank` pseudo-pages with nothing in between.
pub(super) fn page_selector(text: &str) -> Option<String> {
    let text = text.trim();
    let mut parts = text.split(':');
    let name = parts.next()?;
    if !name.is_empty() && !matches!(tokenize(name).as_slice(), [Token::Ident(_)]) {
        return None;
    }
    let mut out = name.to_owned();
    for pseudo in parts {
        let pseudo = pseudo.to_ascii_lowercase();
        if !matches!(pseudo.as_str(), "left" | "right" | "first" | "blank") { return None; }
        out.push(':');
        out.push_str(&pseudo);
    }
    Some(out)
}

pub(super) fn page_prelude(selector: &str) -> String {
    if selector.is_empty() { "@page".to_owned() } else { format!("@page {selector}") }
}

/// Rewrites parsed rules into their canonical serialization and drops the invalid ones.
/// Returns whether any text changed, so a grouping rule rebuilds its own.
pub(super) fn normalize(rules: &mut Vec<TopRule>, top: bool, default_namespace: bool) -> bool {
    normalize_in(rules, top, false, default_namespace)
}

/// Serializes the media queries that end an `@import` prelude; `false` when they already were.
fn normalize_import(media: &mut Vec<String>, prelude: &mut String) -> bool {
    let queries = sheets::media_queries(&media.join(", "));
    if queries == *media { return false; }
    let mut head = prelude.as_str();
    for (i, query) in media.iter().enumerate().rev() {
        let Some(before) = head.strip_suffix(query.as_str()).map(str::trim_end) else { return false };
        let Some(before) = (if i == 0 { Some(before) } else { before.strip_suffix(',') }) else { return false };
        head = before.trim_end();
    }
    *prelude = format!("{head} {}", queries.join(", "));
    *media = queries;
    true
}

/// [`normalize`] for the rules of a `@page` block (`in_page`), which also hold margin rules.
pub(super) fn normalize_in(rules: &mut Vec<TopRule>, top: bool, in_page: bool, default_namespace: bool) -> bool {
    let mut changed = false;
    let mut namespaces_allowed = top;
    let before = rules.len();
    rules.retain_mut(|rule| {
        let other = matches!(rule.kind, RuleKind::Other);
        let at = if other { at_keyword(rule) } else { String::new() };
        let text_rule = other && rule.text.starts_with('@');
        // Discarded rules and these special at-rules do not close the namespace preamble.
        match (text_rule, at.as_str()) {
            (true, "namespace") => if !namespaces_allowed { return false; },
            (true, "property") => {}
            (true, "view-transition") => if !prelude_rest(rule).is_empty() { return false; },
            (true, "position-try") => {
                // The prelude holds the name unescaped, so its characters are not judged.
                let name = prelude_rest(rule);
                if name.len() <= 2 || !name.starts_with("--") || name.contains(char::is_whitespace) { return false; }
            }
            (true, margin) if is_page_margin(margin) => if !in_page { return false; },
            (true, name) if at_interface(name).is_none() => return false,
            _ => namespaces_allowed &= matches!(rule.kind, RuleKind::Import { .. } | RuleKind::LayerStatement(_)),
        }
        let page = at == "page";
        if at == "function" { rule.children = functions::body(&block(rule)); }
        let mut children_changed = normalize_in(&mut rule.children, false, page, default_namespace);
        let mut prelude = None;
        let mut text = None;
        match &mut rule.kind {
            RuleKind::Import { media, .. } => {
                if normalize_import(media, &mut rule.prelude) { text = Some(format!("{};", rule.prelude)); }
            }
            RuleKind::Style => prelude = Some(serialize_selector(&rule.prelude, default_namespace)),
            RuleKind::Media => {
                let queries = sheets::media_queries(sheets::media_prelude(&rule.prelude)).join(", ");
                prelude = Some(format!("@media {queries}"));
            }
            RuleKind::Keyframes(name) => {
                let reserved = ["none", "inherit", "initial", "revert", "revert-layer", "unset", "default"]
                    .iter().any(|k| name.eq_ignore_ascii_case(k));
                let name = if reserved || name.is_empty() { string(name) } else { css_escape(name) };
                prelude = Some(format!("@keyframes {name}"));
            }
            RuleKind::Other => match at.as_str() {
                "namespace" => {
                    let Some((prefix, uri)) = namespace(rule) else { return !text_rule };
                    let prefix = if prefix.is_empty() { prefix } else { format!("{} ", css_escape(&prefix)) };
                    rule.prelude = format!("@namespace {prefix}url({})", string(&uri));
                    text = Some(format!("{};", rule.prelude));
                }
                "property" => {
                    let Some(parts) = property_parts(rule) else { return !text_rule };
                    rule.prelude = format!("@property {}", css_escape(&parts.name));
                    let initial = parts.initial.map_or_else(String::new, |v| format!(" initial-value: {v};"));
                    text = Some(format!("{} {{ syntax: {}; inherits: {};{initial} }}", rule.prelude, string(&parts.syntax), parts.inherits));
                }
                "view-transition" => {
                    let decls: String = view_transition_descriptors(rule).iter()
                        .map(|(name, value)| format!("{name}: {value}; ")).collect();
                    rule.prelude = "@view-transition".to_owned();
                    text = Some(format!("@view-transition {{ {decls}}}"));
                }
                // `@page` with margin rules keeps its text. `@position-try` has no nested rules.
                "position-try" | "page" if !page || !block(rule).contains(&Token::LeftBrace) => {
                    let rest = prelude_rest(rule);
                    let head = if page {
                        rule.prelude = page_prelude(page_selector(rest).as_deref().unwrap_or(rest));
                        rule.prelude.clone()
                    } else {
                        let head = format!("@position-try {}", css_escape(rest));
                        rule.prelude = format!("@position-try {rest}");
                        head
                    };
                    let decls = declaration_text(rule);
                    let decls = if decls.is_empty() { String::new() } else { format!("{decls} ") };
                    text = Some(format!("{head} {{ {decls}}}"));
                }
                _ => {}
            }
            _ => {}
        }
        if let Some(text) = text {
            changed |= rule.text != text;
            rule.text = text;
        }
        if let Some(p) = prelude.filter(|p| *p != rule.prelude) {
            rule.prelude = p;
            children_changed = true;
        }
        if at == "function" || (!other && children_changed && rule.text.ends_with('}')) {
            let old = std::mem::take(&mut rule.text);
            if other { functions::refresh(rule); } else { rule.refresh(); }
            changed |= rule.text != old;
        }
        true
    });
    changed || rules.len() != before
}

/// Rebuilds the text of a rule whose block or children changed.
pub(super) fn rebuild(rule: &mut TopRule) {
    match (&rule.kind, interface(rule)) {
        (RuleKind::Other, functions::RULE) => functions::refresh(rule),
        (RuleKind::Other, "CSSPageRule") => rule.refresh(),
        (RuleKind::Other | RuleKind::Import { .. } | RuleKind::LayerStatement(_), _) => {}
        _ => rule.refresh(),
    }
}

/// The interface of `rule`: the engine's for the rules it models, else by at-keyword.
pub(super) fn interface(rule: &TopRule) -> &'static str {
    if !matches!(rule.kind, RuleKind::Other) {
        return rule.kind.interface();
    }
    if rule.prelude.is_empty() { return functions::DECLARATIONS; }
    at_interface(&at_keyword(rule)).unwrap_or("CSSRule")
}

/// Interfaces of text-only rules. Unknown at-rules are dropped during normalization.
fn at_interface(name: &str) -> Option<&'static str> {
    match name {
        "starting-style" | "-moz-document" | "color-profile" => Some("CSSRule"),
        margin if is_page_margin(margin) => Some("CSSMarginRule"),
        _ => INTERFACES.iter().find(|row| row.0 == Some(name)).map(|row| row.1),
    }
}

fn property_parts(rule: &TopRule) -> Option<PropertyDescriptors> {
    if !matches!(rule.kind, RuleKind::Other) || at_keyword(rule) != "property" { return None; }
    PropertyDescriptors::parse(&tokenize(prelude_rest(rule)), &block(rule))
}

fn at_keyword(rule: &TopRule) -> String {
    let head = rule.prelude.trim_start().strip_prefix('@').unwrap_or("");
    head.split(|c: char| c.is_whitespace() || c == '{').next().unwrap_or("").to_ascii_lowercase()
}

/// The prelude after the at-keyword: a counter style's or palette's name, a page selector.
fn prelude_rest(rule: &TopRule) -> &str {
    let head = rule.prelude.trim_start().strip_prefix('@').unwrap_or("");
    head.split_once(char::is_whitespace).map_or("", |(_, rest)| rest).trim()
}

/// The contents of the rule's block, which the engine keeps only in the rule's text.
fn block(rule: &TopRule) -> Vec<Token> {
    let mut tokens = tokenize(&rule.text);
    let Some(open) = tokens.iter().position(|t| *t == Token::LeftBrace) else { return Vec::new() };
    let end = block_end(&tokens, open).min(tokens.len());
    tokens.truncate(end);
    tokens.drain(..=open);
    tokens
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

/// The valid descriptors of an `@view-transition` rule (CSS View Transitions 2 §2.2), the last of
/// each name: `navigation: auto | none` and `types: none | <custom-ident>+`, neither `!important`.
fn view_transition_descriptors(rule: &TopRule) -> Vec<(&'static str, String)> {
    let mut out: Vec<(&'static str, String)> = Vec::new();
    for d in parse_declaration_list(&block(rule)) {
        let words = identifiers(&d.value);
        if d.important || words.is_empty() { continue; }
        let name = d.name.to_ascii_lowercase();
        let value = match name.as_str() {
            "navigation" => {
                let [word] = &words[..] else { continue };
                let word = word.to_ascii_lowercase();
                if !matches!(word.as_str(), "auto" | "none") { continue; }
                ("navigation", word)
            }
            "types" => {
                let wide = |w: &str| ["inherit", "initial", "unset", "revert", "revert-layer", "default"]
                    .iter().any(|k| w.eq_ignore_ascii_case(k));
                let named = words.iter().all(|w| !w.eq_ignore_ascii_case("none") && !wide(w));
                if !(named || words.len() == 1 && words[0].eq_ignore_ascii_case("none")) { continue; }
                ("types", words.iter().map(|w| css_escape(w)).collect::<Vec<_>>().join(" "))
            }
            _ => continue,
        };
        match out.iter_mut().find(|(n, _)| *n == value.0) {
            Some(slot) => *slot = value,
            None => out.push(value),
        }
    }
    out
}

/// `CSSViewTransitionRule.navigation` (empty when unset) and `.types`, a frozen array.
fn view_transition_prop(cx: &mut JsContext, t: JsValue, types: bool) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let found = with_rule(vm, h, t, |_, rule| {
        let wanted = if types { "types" } else { "navigation" };
        view_transition_descriptors(rule).into_iter().find(|(n, _)| *n == wanted).map(|(_, v)| v)
    })?.flatten();
    if !types { return Ok(vm.new_string(&found.unwrap_or_default())); }
    let names: Vec<String> = found.filter(|v| v != "none").map(|v| {
        tokenize(&v).into_iter().filter_map(|t| match t { Token::Ident(w) => Some(w.into()), _ => None }).collect()
    }).unwrap_or_default();
    let items = names.iter().map(|n| vm.new_string(n)).collect();
    let list = vm.new_array(items);
    vm.freeze_object(list);
    Ok(JsValue::from_obj(list))
}

/// The declaration text a `@font-face`, `@page` or `@position-try` rule's `style` reads: its
/// declarations whose values need no element and whose properties its context takes. Any
/// other rule's declarations, as written.
pub(super) fn declaration_text(rule: &TopRule) -> String {
    let body = || rule.body.as_deref().unwrap_or_default();
    let (tokens, takes, important): (_, fn(&str) -> bool, _) = match rule.kind {
        RuleKind::Other => match at_keyword(rule).as_str() {
            "page" => (block(rule), page_property, true),
            // `@position-try` declarations take no `!important` (CSS Anchor Positioning 1 §5.1).
            "position-try" => (block(rule), position_try_property, false),
            _ => return body().into(),
        },
        RuleKind::FontFace => (tokenize(body()), |_| true, true),
        _ => return body().into(),
    };
    let declarations = parse_declaration_list(&tokens);
    descriptor_text(declarations.iter().filter(|d| (important || !d.important) && takes(&d.name) && !needs_element(&d.value)))
}

fn descriptor_text<'a>(declarations: impl Iterator<Item = &'a Declaration>) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for d in declarations {
        if !out.is_empty() { out.push(' '); }
        let bang = if d.important { " !important" } else { "" };
        write!(out, "{}: {}{bang};", d.name, d.declaration_value_text().trim()).unwrap();
    }
    out
}

/// Whether `value` is valid for the descriptor `name`. Every value must be element-free; a
/// counter style's symbols are strings or identifiers (images are not supported).
fn valid(name: &str, value: &[Token]) -> bool {
    let symbols = matches!(name, "negative" | "prefix" | "suffix" | "symbols" | "pad" | "additive-symbols" | "fallback");
    !needs_element(value) && value.iter().any(|t| !matches!(t, Token::Whitespace))
        && (!symbols || value.iter().all(|t| matches!(t, Token::Whitespace | Token::Comma | Token::String(_)
            | Token::Ident(_) | Token::Number { .. })))
}

/// The last valid value of the descriptor `name`, or empty.
fn descriptor(decls: &[Declaration], name: &str) -> String {
    decls.iter().rev().find(|d| d.name.eq_ignore_ascii_case(name) && valid(name, &d.value))
        .map(|d| d.declaration_value_text().trim().to_owned()).unwrap_or_default()
}

/// The entries of the `@<kind>` feature blocks: each name with its non-negative integers,
/// a later valid declaration of a name replacing an earlier one.
fn feature_values(tokens: &[Token], kind: &str) -> Vec<(String, Vec<f64>)> {
    let mut out: Vec<(String, Vec<f64>)> = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let Token::AtKeyword(name) = &tokens[i] else { i += 1; continue };
        let Some(open) = tokens[i..].iter().position(|t| *t == Token::LeftBrace).map(|p| p + i) else { break };
        let end = block_end(tokens, open).min(tokens.len());
        if name.eq_ignore_ascii_case(kind) {
            for d in parse_declaration_list(&tokens[open + 1..end]) {
                let values: Option<Vec<f64>> = d.value.iter().filter(|t| !matches!(t, Token::Whitespace)).map(|t| match t {
                    Token::Number { value, .. } if *value >= 0.0 && value.fract() == 0.0 => Some(f64::from(*value)),
                    _ => None,
                }).collect();
                if let Some(values) = values.filter(|v| !v.is_empty()) {
                    out.retain(|(k, _)| d.name != *k);
                    out.push((d.name.into(), values));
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
    Ok(RuleTree::read(vm, h, t)?.rule().map(|rule| f(vm, rule)))
}

fn text_prop(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let text = with_rule(vm, h, t, |_, rule| match key {
        "name" if interface(rule) == "CSSMarginRule" => at_keyword(rule),
        "name" if interface(rule) == "CSSPositionTryRule" => css_escape(prelude_rest(rule)),
        "name" | "selectorText" => prelude_rest(rule).to_owned(),
        "fontFamily" if at_keyword(rule) == "font-feature-values" => prelude_rest(rule).to_owned(),
        _ => descriptor(&parse_declaration_list(&block(rule)), &dashed_name(key)),
    })?;
    Ok(vm.new_string(&text.unwrap_or_default()))
}

/// The `Map.prototype` member `name`, which a `CSSFontFeatureValuesMap` receiver (a `Map`) answers with.
fn map_member(cx: &mut JsContext, name: &str) -> JsResult<(JsValue, ObjId)> {
    let (vm, _) = host_parts(cx)?;
    let global = vm.global;
    let map_ctor = own(vm, global, "Map").as_obj().expect("Map");
    let map_proto = own(vm, map_ctor, "prototype").as_obj().expect("Map.prototype");
    Ok((own(vm, map_proto, name), map_proto))
}

/// The `CSSFontFeatureValuesMap` interface (maplike): its members forward to the `Map` each
/// instance is.
fn install_feature_map_interface(vm: &mut Vm, h: &mut WebHost) {
    let proto = crate::js_host::nonconstructible(vm, h, "CSSFontFeatureValuesMap", "");
    macro_rules! forward {
        ($($name:literal / $length:literal),+) => { $(method(vm, proto, $name, $length, |cx, t, a| {
            if $length == 2 { crate::dom_bindings::require_args(cx, a, 2)?; }
            let (member, _) = map_member(cx, $name)?;
            cx.call(member, t, a)
        });)+ };
    }
    forward!("get" / 1, "has" / 1, "forEach" / 1, "entries" / 0, "keys" / 0, "values" / 0, "set" / 2, "delete" / 1,
        "clear" / 0);
    accessor(vm, proto, "size", Some(|cx, t, _| {
        let (_, map_proto) = map_member(cx, "size")?;
        let key = cx.vm.atoms.intern("size");
        cx.get_prop(map_proto, key, t)
    }), None);
    let entries = own(vm, proto, "entries");
    vm.define_value(proto, Atom::SYM_ITERATOR, entries, PropFlags::HIDDEN);
}

/// A `CSSFontFeatureValuesMap` (CSS Fonts 4 §9.1.1), a maplike of names to integer lists,
/// as a `Map` snapshot of the rule's blocks of `kind`.
fn feature_map(cx: &mut JsContext, t: JsValue, kind: &str) -> JsResult<JsValue> {
    let entries = with_host(cx, |vm, h| {
        let pairs = with_rule(vm, h, t, |vm, rule| {
            feature_values(&block(rule), kind).into_iter().map(|(name, values)| {
                let key = vm.new_string(&name);
                let list = vm.new_array(values.into_iter().map(JsValue::number).collect());
                JsValue::from_obj(vm.new_array(vec![key, JsValue::from_obj(list)]))
            }).collect::<Vec<_>>()
        })?.unwrap_or_default();
        Ok(JsValue::from_obj(vm.new_array(pairs)))
    })?;
    let global = cx.vm.global;
    let ctor = own(cx.vm, global, "Map");
    let mark = cx.root_mark();
    cx.root(entries);
    let result = cx.construct(ctor, &[entries], ctor).and_then(|map| {
        cx.root(map);
        let proto = with_host(cx, |vm, h| Ok(h.proto(vm, "CSSFontFeatureValuesMap")))?;
        cx.vm.set_object_proto(map.as_obj().expect("Map"), Some(proto));
        let commit = cx.vm.new_native_fn("commitFeatureValues", 3, commit_features, false);
        cx.root(JsValue::from_obj(commit));
        let install = crate::cache_js::compile_function(cx, FEATURE_MAP, "font-feature-values")?;
        cx.root(JsValue::from_obj(install));
        let kind = cx.vm.new_string(kind);
        cx.call(JsValue::from_obj(install), JsValue::UNDEFINED, &[map, t, kind, JsValue::from_obj(commit)])?;
        Ok(map)
    });
    cx.root_reset(mark);
    result
}

/// The writing members of a `CSSFontFeatureValuesMap`: each edits the snapshot, then
/// writes its entries back into the rule.
const FEATURE_MAP: &str = r#"((map, rule, kind, commit) => {
'use strict';
for (const name of ['set', 'delete', 'clear']) {
  const base = Map.prototype[name];
  Object.defineProperty(map, name, { configurable: true, writable: true, value: (...args) => {
    if (name === 'set') {
      const values = typeof args[1] === 'object' ? Array.from(args[1], Number) : [Number(args[1])];
      args = [String(args[0]), values.map(v => v >>> 0)];
    }
    const result = base.apply(map, args);
    commit(rule, kind, Array.from(map, ([key, values]) => [key, values.join(' ')]));
    return result;
  } });
}
});
"#;

/// The feature blocks of `@font-feature-values`.
const FEATURE_KINDS: [&str; 7] = ["annotation", "ornaments", "stylistic", "swash", "character-variant", "styleset",
    "historical-forms"];

/// `(rule, kind, entries)`: replaces the rule's `@<kind>` block with `entries`.
fn commit_features(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let [rule, kind, entries, ..] = a else { return Ok(JsValue::UNDEFINED) };
    let kind = cx.to_string(*kind)?.to_string();
    let mut body = String::new();
    for i in 0..cx.length_of(*entries)? {
        let entry = cx.get_index(*entries, i as usize)?;
        let name = cx.get_index(entry, 0)?;
        let name = cx.to_string(name)?.to_string();
        let values = cx.get_index(entry, 1)?;
        let values = cx.to_string(values)?.to_string();
        body.push_str(&format!(" {}: {values};", css_escape(&name)));
    }
    let (vm, h) = host_parts(cx)?;
    h.receiver_id(vm, *rule, HostClass::CssStyleRule)?;
    let mut tree = RuleTree::read(vm, h, *rule)?;
    let Some(current) = tree.rule() else { return Ok(JsValue::UNDEFINED) };
    let tokens = block(current);
    let mut blocks = String::new();
    for other in FEATURE_KINDS {
        let entries = if other == kind { body.clone() } else {
            feature_values(&tokens, other).into_iter().map(|(name, values)| {
                let values: Vec<String> = values.iter().map(|v| v.to_string()).collect();
                format!(" {}: {};", css_escape(&name), values.join(" "))
            }).collect()
        };
        if !entries.is_empty() { blocks.push_str(&format!(" @{other} {{{entries} }}")); }
    }
    let text = format!("{} {{{blocks} }}", current.prelude.trim());
    tree.edit(h, |r| r.text = text);
    Ok(JsValue::UNDEFINED)
}

fn set_font_family(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let family = cx.to_string(arg(a, 0))?;
    let result = with_host(cx, |vm, h| {
        h.receiver_id(vm, t, HostClass::CssStyleRule)?;
        let mut tree = RuleTree::read(vm, h, t)?;
        tree.edit(h, |r| {
            r.prelude = format!("@font-feature-values {family}");
            if let Some(open) = r.text.find('{') { r.text = format!("{} {}", r.prelude, &r.text[open..]); }
        });
        Ok(JsValue::UNDEFINED)
    })?;
    crate::observers_js::mutated(cx, result)
}

/// The setters of `CSSCounterStyleRule` (CSS Counter Styles 3 §7.1): a name, or a descriptor's
/// value, that leaves no valid rule with that descriptor changes nothing, and neither does a
/// `system` of another algorithm.
fn set_counter_style(cx: &mut JsContext, t: JsValue, key: &str, value: JsValue) -> JsResult<JsValue> {
    with_host(cx, |vm, h| h.receiver_id(vm, t, HostClass::CssStyleRule))?;
    let value = cx.to_string(value)?.to_string();
    if tokenize(&value).iter().any(|t| matches!(t, Token::Semicolon | Token::LeftBrace | Token::RightBrace)) {
        return Ok(JsValue::UNDEFINED);
    }
    let name = dashed_name(key);
    with_host(cx, |vm, h| {
        let mut tree = RuleTree::read(vm, h, t)?;
        let Some(rule) = tree.rule() else { return Ok(JsValue::UNDEFINED) };
        let current = parse_declaration_list(&block(rule));
        let mut declarations: Vec<(String, String)> = current.iter()
            .map(|d| (d.name.to_ascii_lowercase(), d.declaration_value_text().trim().to_owned())).collect();
        let mut head = rule.prelude.clone();
        if key == "name" {
            head = format!("@counter-style {value}");
        } else {
            let at = declarations.iter().position(|(d, _)| *d == name).unwrap_or(declarations.len());
            declarations.retain(|(d, _)| *d != name);
            declarations.insert(at, (name.clone(), value.trim().to_owned()));
        }
        let body: String = declarations.iter().map(|(name, value)| format!(" {name}: {value};")).collect();
        let mut parsed = parse_sheet(&format!("{head} {{{body} }}"));
        let Some(edited) = parsed.pop().filter(|r| parsed.is_empty() && interface(r) == "CSSCounterStyleRule") else {
            return Ok(JsValue::UNDEFINED);
        };
        let next = parse_declaration_list(&block(&edited));
        let algorithm = |decls: &[Declaration]| {
            descriptor(decls, "system").split_whitespace().next().unwrap_or("symbolic").to_ascii_lowercase()
        };
        if (key != "name" && descriptor(&next, &name).is_empty()) || algorithm(&next) != algorithm(&current) {
            return Ok(JsValue::UNDEFINED);
        }
        tree.edit(h, |r| *r = edited);
        Ok(JsValue::UNDEFINED)
    })?;
    crate::observers_js::mutated(cx, JsValue::UNDEFINED)
}

/// `conditionText`, and `CSSContainerRule`'s `containerName` / `containerQuery`.
fn condition_prop(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let text = with_rule(vm, h, t, |_, rule| {
        let rest = prelude_rest(rule);
        if matches!(rule.kind, RuleKind::Media) {
            return sheets::media_prelude(&rule.prelude).to_owned();
        }
        if key == "conditionText" { return rest.to_owned(); }
        // Both are empty for a rule with several conditions.
        let [only] = split_conditions(rest)[..] else { return String::new() };
        let (name, query) = container_condition(only);
        if key == "containerName" { name.to_owned() } else { query.to_owned() }
    })?;
    Ok(vm.new_string(&text.unwrap_or_default()))
}

/// One `@container` condition as its name and query. The name is the identifier before the
/// query; `not` starts a query.
fn container_condition(text: &str) -> (&str, &str) {
    match text.split_once(char::is_whitespace) {
        Some((name, query)) if !name.contains('(') && !name.eq_ignore_ascii_case("not") => (name, query.trim()),
        None if !text.contains('(') => (text, ""),
        _ => ("", text),
    }
}

/// The comma-separated conditions of an `@container` prelude.
fn split_conditions(text: &str) -> Vec<&str> {
    let (mut depth, mut start, mut entries) = (0usize, 0, Vec::new());
    for (i, c) in text.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                entries.push(text[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    entries.push(text[start..].trim());
    entries
}

/// `CSSContainerRule.conditions`: one `{name, query}` per comma-separated condition.
fn container_conditions(cx: &mut JsContext, t: JsValue) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let text = with_rule(vm, h, t, |_, rule| prelude_rest(rule).to_owned())?.unwrap_or_default();
    let entries = split_conditions(&text);
    let mark = vm.temp_roots.len();
    let mut items = Vec::with_capacity(entries.len());
    for entry in entries {
        let (name, query) = container_condition(entry);
        let object = vm.alloc_ordinary(Some(vm.realm.object_proto));
        vm.temp_roots.push(JsValue::from_obj(object));
        for (key, value) in [("name", name), ("query", query)] {
            let value = vm.new_string(value);
            field(vm, object, key, value);
        }
        items.push(JsValue::from_obj(object));
    }
    let list = vm.new_array(items);
    vm.freeze_object(list);
    vm.temp_roots.truncate(mark);
    Ok(JsValue::from_obj(list))
}

/// `CSSMediaRule.matches` / `CSSSupportsRule.matches`.
fn condition_matches(cx: &mut JsContext, t: JsValue) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    h.receiver_id(vm, t, HostClass::CssStyleRule)?;
    let (owner, path) = rule_location(vm, h, t)?;
    let doc = match owner {
        SheetOwner::Element(n) => h.owner_document(n),
        SheetOwner::Constructed(_) => h.page.doc,
    };
    let frame = h.frames.frame_of_doc(doc);
    if frame.is_some() { h.ensure_layout_for_js(); }
    let matches = RuleTree::at(h, owner, path).rule().is_some_and(|rule| match rule.kind {
        RuleKind::Media => {
            let tokens = tokenize(sheets::media_prelude(&rule.prelude));
            // A frame document's viewport is its `<iframe>`'s content box.
            let size = frame.map_or(h.viewport, |id| h.holder_tree(id)
                .and_then(|t| t.find(crate::tree_build::layout_id(id)))
                .map_or(makepad_web_types::Size::ZERO, |n| makepad_web_types::Size::new(n.content_box.width, n.content_box.height)));
            let vp = ViewportCtx { width: size.width, height: size.height, dpi: h.dpi, dark_mode: h.prefers_dark_in(frame) };
            makepad_web_css::parse_media_query_list(&tokens).matches(&vp)
        }
        _ => eval_supports_str(prelude_rest(rule)),
    });
    Ok(JsValue::from_bool(matches))
}

/// An attribute of `CSSPropertyRule`.
fn property_prop(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let parts = with_rule(vm, h, t, |_, rule| property_parts(rule))?.flatten();
    let Some(parts) = parts else { return Ok(JsValue::NULL) };
    Ok(match key {
        "name" => vm.new_string(&parts.name),
        "syntax" => vm.new_string(&parts.syntax),
        "inherits" => JsValue::from_bool(parts.inherits),
        _ => parts.initial.map_or(JsValue::NULL, |v| vm.new_string(&v)),
    })
}

fn namespace_prop(cx: &mut JsContext, t: JsValue, uri: bool) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let value = with_rule(vm, h, t, |_, rule| namespace(rule))?.flatten();
    Ok(vm.new_string(&value.map(|(p, u)| if uri { u } else { p }).unwrap_or_default()))
}

/// Installs the attributes of [`INTERFACES`] on their prototypes.
pub(super) fn install(vm: &mut Vm, h: &WebHost) {
    macro_rules! text {
        ($proto:expr, $($key:literal),+) => { $(accessor(vm, $proto, $key, Some(|cx, t, _| text_prop(cx, t, $key)), None);)+ };
    }
    macro_rules! maps {
        ($proto:expr, $($key:literal => $kind:literal),+) => { $(accessor(vm, $proto, $key, Some(|cx, t, _| feature_map(cx, t, $kind)), None);)+ };
    }
    accessor(vm, h.bootstrap_root_proto("CSSConditionRule"), "conditionText", Some(|cx, t, _| condition_prop(cx, t, "conditionText")), None);
    let container = h.bootstrap_root_proto("CSSContainerRule");
    accessor(vm, container, "containerName", Some(|cx, t, _| condition_prop(cx, t, "containerName")), None);
    accessor(vm, container, "containerQuery", Some(|cx, t, _| condition_prop(cx, t, "containerQuery")), None);
    accessor(vm, container, "conditions", Some(|cx, t, _| container_conditions(cx, t)), None);
    for name in ["CSSMediaRule", "CSSSupportsRule"] {
        let proto = h.bootstrap_root_proto(name);
        accessor(vm, proto, "matches", Some(|cx, t, _| condition_matches(cx, t)), None);
    }
    let namespace_rule = h.bootstrap_root_proto("CSSNamespaceRule");
    accessor(vm, namespace_rule, "prefix", Some(|cx, t, _| namespace_prop(cx, t, false)), None);
    accessor(vm, namespace_rule, "namespaceURI", Some(|cx, t, _| namespace_prop(cx, t, true)), None);
    let page = h.bootstrap_root_proto("CSSPageRule");
    accessor(vm, page, "selectorText", Some(|cx, t, _| text_prop(cx, t, "selectorText")),
        Some(|cx, t, a| set_rule_prop(cx, t, "selectorText", a.first().copied().unwrap_or(JsValue::UNDEFINED))));
    accessor(vm, page, "style", Some(|cx, t, _| rule_prop(cx, t, "style")),
        Some(|cx, t, a| set_rule_prop(cx, t, "style", arg(a, 0))));
    let counter_style = h.bootstrap_root_proto("CSSCounterStyleRule");
    macro_rules! counter_style {
        ($($key:literal),+) => { $(accessor(vm, counter_style, $key, Some(|cx, t, _| text_prop(cx, t, $key)),
            Some(|cx, t, a| set_counter_style(cx, t, $key, arg(a, 0))));)+ };
    }
    counter_style!("name", "system", "symbols", "additiveSymbols", "negative", "prefix", "suffix", "range", "pad",
        "speakAs", "fallback");
    text!(h.bootstrap_root_proto("CSSFontPaletteValuesRule"), "name", "fontFamily", "basePalette", "overrideColors");
    let property = h.bootstrap_root_proto("CSSPropertyRule");
    macro_rules! property {
        ($($key:literal),+) => { $(accessor(vm, property, $key, Some(|cx, t, _| property_prop(cx, t, $key)), None);)+ };
    }
    property!("name", "syntax", "inherits", "initialValue");
    let margin = h.bootstrap_root_proto("CSSMarginRule");
    text!(margin, "name");
    accessor(vm, margin, "style", Some(|cx, t, _| rule_prop(cx, t, "style")),
        Some(|cx, t, a| set_rule_prop(cx, t, "style", arg(a, 0))));
    let view_transition = h.bootstrap_root_proto("CSSViewTransitionRule");
    accessor(vm, view_transition, "navigation", Some(|cx, t, _| view_transition_prop(cx, t, false)), None);
    accessor(vm, view_transition, "types", Some(|cx, t, _| view_transition_prop(cx, t, true)), None);
    let position_try = h.bootstrap_root_proto("CSSPositionTryRule");
    text!(position_try, "name");
    accessor(vm, position_try, "style", Some(|cx, t, _| rule_prop(cx, t, "style")),
        Some(|cx, t, a| set_rule_prop(cx, t, "style", arg(a, 0))));
    let features = h.bootstrap_root_proto("CSSFontFeatureValuesRule");
    accessor(vm, features, "fontFamily", Some(|cx, t, _| text_prop(cx, t, "fontFamily")), Some(set_font_family));
    maps!(features, "annotation" => "annotation", "ornaments" => "ornaments", "stylistic" => "stylistic",
        "swash" => "swash", "characterVariant" => "character-variant", "styleset" => "styleset",
        "historicalForms" => "historical-forms");
}

/// A descriptor interface over `CSSStyleDeclaration`: a style declaration with attributes for
/// the descriptors of its rule.
fn descriptors_proto(vm: &mut Vm, h: &mut WebHost, name: &'static str) -> makepad_js::ObjId {
    crate::js_host::nonconstructible(vm, h, name, "CSSStyleDeclarationBase")
}

/// Both spellings of a descriptor attribute, read as declared text and written through the
/// declaration's validation.
macro_rules! declared_attributes {
    ($vm:expr, $proto:expr, $($camel:literal / $name:literal),+) => {$(
        for key in [$camel, $name] {
            accessor($vm, $proto, key, Some(|cx, t, _| declared_text(cx, t, $name)), Some(|cx, t, a| {
                let value = cx.to_string(arg(a, 0))?;
                Attribute::Declared($name).set(cx, t, &value)
            }));
        }
    )+};
}

/// The parsed descriptor setters and `src` check their receiver before coercion.
/// Coercion can run script, so read the current declaration again when writing.
fn checked_value(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<std::rc::Rc<str>> {
    let (vm, h) = host_parts(cx)?;
    super::decl_text(vm, h, t)?;
    cx.to_string(arg(a, 0))
}

/// The attributes whose values are parsed with their own grammar (`auto`, ranges, page
/// sizes), in both spellings.
macro_rules! parsed_attributes {
    ($vm:expr, $proto:expr, $($key:literal => $kind:ident),+) => {$(
        accessor($vm, $proto, $key, Some(|cx, t, _| read_descriptor(cx, t, Descriptor::$kind)),
            Some(|cx, t, a| {
                let value = checked_value(cx, t, a)?;
                Attribute::Parsed(Descriptor::$kind).set(cx, t, &value)
            }));
    )+};
}

/// `getPropertyValue` and `setProperty` of a descriptor declaration: a descriptor with a
/// grammar of its own reads and writes through it.
fn install_descriptor_methods(vm: &mut Vm, proto: makepad_js::ObjId) {
    method(vm, proto, "getPropertyValue", 1, |cx, t, a| {
        crate::dom_bindings::require_args(cx, a, 1)?;
        let name = cx.to_string(arg(a, 0))?;
        match Descriptor::find(&name) {
            Some(kind) => read_descriptor(cx, t, kind),
            None => crate::elem_bindings::css(cx, t, &name, None, "get", ""),
        }
    });
    method(vm, proto, "setProperty", 2, |cx, t, a| set_property(cx, t, a, true));
}

/// CSSOM `setProperty` coercions are shared by declarations and descriptor interfaces.
/// A descriptor with its own grammar ignores the priority argument entirely.
pub(super) fn set_property(cx: &mut JsContext, t: JsValue, a: &[JsValue], descriptors: bool) -> JsResult<JsValue> {
    crate::dom_bindings::require_args(cx, a, 2)?;
    let name = cx.to_string(a[0])?;
    let value = if a[1].is_null() { Default::default() } else { cx.to_string(a[1])? };
    if descriptors {
        if let Some(kind) = Descriptor::find(&name) {
            return Attribute::Parsed(kind).set(cx, t, &value);
        }
        if name.eq_ignore_ascii_case("unicode-range") {
            return Attribute::Declared("unicode-range").set(cx, t, &value);
        }
    }
    let priority = match a.get(2) {
        Some(p) if !p.is_null() && !p.is_undefined() => cx.to_string(*p)?,
        _ => Default::default(),
    };
    crate::elem_bindings::css(cx, t, &name, Some(&value), "set", &priority)
}

/// The properties of `CSSPositionTryDescriptors` that the property table holds.
const POSITION_TRY_PROPERTIES: [&str; 36] = ["margin", "margin-top", "margin-right", "margin-bottom", "margin-left",
    "margin-block", "margin-block-start", "margin-block-end", "margin-inline", "margin-inline-start",
    "margin-inline-end", "inset", "inset-block", "inset-block-start", "inset-block-end", "inset-inline",
    "inset-inline-start", "inset-inline-end", "top", "left", "right", "bottom", "width", "min-width", "max-width",
    "height", "min-height", "max-height", "block-size", "min-block-size", "max-block-size", "inline-size",
    "min-inline-size", "max-inline-size", "align-self", "justify-self"];

/// `CSSFontFaceDescriptors` (CSS Fonts 5 §12.1), the `style` of an `@font-face` rule.
pub(super) fn install_descriptors(vm: &mut Vm, h: &mut WebHost) {
    functions::install(vm, h);
    install_feature_map_interface(vm, h);
    let proto = descriptors_proto(vm, h, "CSSFontFaceDescriptors");
    accessor(vm, proto, "src", Some(|cx, t, _| with_host(cx, |vm, h| {
        super::decl_text(vm, h, t)?;
        let src = font_face_src(vm, h, t, "src")?.unwrap_or_default();
        Ok(vm.new_string(&src))
    })), Some(|cx, t, a| {
        let value = checked_value(cx, t, a)?;
        crate::elem_bindings::css(cx, t, "src", Some(&value), "set", "")
    }));
    parsed_attributes!(vm, proto, "fontWeight" => Weight, "font-weight" => Weight, "fontStyle" => Style,
        "font-style" => Style, "fontStretch" => Width, "font-stretch" => Width, "fontWidth" => Width,
        "font-width" => Width);
    install_descriptor_methods(vm, proto);
    declared_attributes!(vm, proto, "fontFamily" / "font-family", "fontSize" / "font-size",
        "unicodeRange" / "unicode-range", "fontDisplay" / "font-display", "sizeAdjust" / "size-adjust",
        "fontFeatureSettings" / "font-feature-settings", "fontVariationSettings" / "font-variation-settings",
        "fontNamedInstance" / "font-named-instance", "fontLanguageOverride" / "font-language-override",
        "ascentOverride" / "ascent-override", "descentOverride" / "descent-override",
        "lineGapOverride" / "line-gap-override", "superscriptPositionOverride" / "superscript-position-override",
        "subscriptPositionOverride" / "subscript-position-override", "superscriptSizeOverride" / "superscript-size-override",
        "subscriptSizeOverride" / "subscript-size-override");

    // `CSSPositionTryDescriptors` (CSS Anchor Positioning 1 §5.2): the properties `@position-try` allows.
    let proto = descriptors_proto(vm, h, "CSSPositionTryDescriptors");
    for name in POSITION_TRY_PROPERTIES {
        let Some(row) = makepad_web_css::CSS_PROP_TABLE.iter().position(|(_, n)| *n == name) else { continue };
        let camel = makepad_web_css::CSS_PROP_TABLE[row].0;
        for key in [camel, name] {
            accessor(vm, proto, key, Some(super::DECL_GET[row]), Some(super::DECL_SET[row]));
        }
    }
    macro_rules! declared_property {
        ($($camel:literal / $name:literal),+) => { $(for key in [$camel, $name] {
            accessor(vm, proto, key, Some(|cx, t, _| crate::elem_bindings::css(cx, t, $name, None, "get", "")),
                Some(|cx, t, a| {
                    let value = cx.to_string(arg(a, 0))?;
                    crate::elem_bindings::css(cx, t, $name, Some(&value), "set", "")
                }));
        })+ };
    }
    declared_property!("placeSelf" / "place-self", "positionAnchor" / "position-anchor", "positionArea" / "position-area");

    // `CSSPageDescriptors` (CSSOM §6.4.7): the margins read as properties, the rest by grammar.
    let proto = descriptors_proto(vm, h, "CSSPageDescriptors");
    for (key, name) in [("margin", "margin"), ("marginTop", "margin-top"), ("marginRight", "margin-right"),
        ("marginBottom", "margin-bottom"), ("marginLeft", "margin-left"), ("margin-top", "margin-top"),
        ("margin-right", "margin-right"), ("margin-bottom", "margin-bottom"), ("margin-left", "margin-left")] {
        if let Some(row) = makepad_web_css::CSS_PROP_TABLE.iter().position(|(_, n)| *n == name) {
            accessor(vm, proto, key, Some(super::DECL_GET[row]), Some(super::DECL_SET[row]));
        }
    }
    parsed_attributes!(vm, proto, "size" => Size, "pageOrientation" => Orientation, "page-orientation" => Orientation,
        "marks" => Marks, "bleed" => Bleed);
    install_descriptor_methods(vm, proto);
    accessor(vm, proto, "cssText", Some(page_css_text), Some(|cx, t, a| {
        let setter = with_host(cx, |vm, h| {
            let key = vm.atoms.intern("cssText");
            Ok(match vm.get_own(h.proto(vm, "CSSStyleDeclarationBase"), key) {
                Some((SlotValue::Accessor { set: Some(set), .. }, _)) => JsValue::from_obj(set),
                _ => JsValue::UNDEFINED,
            })
        })?;
        cx.call(setter, t, a)
    }));
}

/// The descriptors that take values of their own grammar: `auto` and ranges in `@font-face`
/// (CSS Fonts 4 §4.4), the page size, orientation, marks and bleed of `@page` (CSS Paged
/// Media 3 §7).
#[derive(Clone, Copy)]
enum Descriptor { Weight, Style, Width, Size, Orientation, Marks, Bleed }

impl Descriptor {
    const ALL: [Self; 7] = [Self::Weight, Self::Style, Self::Width, Self::Size, Self::Orientation, Self::Marks, Self::Bleed];

    fn find(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.named(name))
    }

    /// `font-stretch` is an alias for `font-width`.
    fn named(self, name: &str) -> bool {
        name.eq_ignore_ascii_case(self.name()) || matches!(self, Self::Width) && name.eq_ignore_ascii_case("font-stretch")
    }

    fn name(self) -> &'static str {
        match self {
            Self::Weight => "font-weight",
            Self::Style => "font-style",
            Self::Width => "font-width",
            Self::Size => "size",
            Self::Orientation => "page-orientation",
            Self::Marks => "marks",
            Self::Bleed => "bleed",
        }
    }

    /// The canonical text of a valid value.
    fn parse(self, value: &[Token]) -> Option<String> {
        match self {
            Self::Weight => makepad_web_css::parse_face_weight(value).map(|(_, text)| text),
            Self::Style => makepad_web_css::parse_face_style(value).map(|(_, text)| text),
            Self::Width => makepad_web_css::parse_face_width(value),
            Self::Size => page_size(value),
            Self::Orientation => {
                let found = words(value);
                let [word] = &found[..] else { return None };
                ["upright", "rotate-left", "rotate-right"].contains(&word.as_str()).then(|| word.clone())
            }
            Self::Marks => {
                let found = words(value);
                let has = |w: &str| found.iter().any(|f| f == w);
                match found.len() {
                    1 if has("none") => Some("none".into()),
                    1 if has("crop") || has("cross") => Some(found[0].clone()),
                    2 if has("crop") && has("cross") => Some("crop cross".into()),
                    _ => None,
                }
            }
            Self::Bleed => {
                let found = parts(value);
                let [part] = &found[..] else { return None };
                (part.eq_ignore_ascii_case("auto") || is_length(part)).then(|| part.to_ascii_lowercase())
            }
        }
    }
}

/// The non-blank tokens of `value`, serialized individually.
fn parts(value: &[Token]) -> Vec<String> {
    value.iter().filter(|t| !matches!(t, Token::Whitespace)).map(|t| serialize(std::slice::from_ref(t))).collect()
}

fn identifiers(value: &[Token]) -> Vec<&str> {
    value.iter().filter(|t| !matches!(t, Token::Whitespace)).map(|t| match t {
        Token::Ident(word) => Some(word.as_str()),
        _ => None,
    }).collect::<Option<_>>().unwrap_or_default()
}

fn words(value: &[Token]) -> Vec<String> {
    identifiers(value).into_iter().map(str::to_ascii_lowercase).collect()
}

fn is_length(part: &str) -> bool {
    part.bytes().any(|b| b.is_ascii_digit()) && !part.ends_with('%') && makepad_web_css::validate_declaration("width", part).is_some()
}

/// `size` (CSS Paged Media 3 §7.1): `auto`, one or two lengths, or a page size and an
/// orientation in either order.
fn page_size(value: &[Token]) -> Option<String> {
    let found = words(value);
    if found.is_empty() {
        let lengths = parts(value);
        return ((1..=2).contains(&lengths.len()) && lengths.iter().all(|l| is_length(l))).then(|| lengths.join(" "));
    }
    page_size_keywords(&found)
}

fn read_descriptor(cx: &mut JsContext, t: JsValue, kind: Descriptor) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let (_, text) = super::decl_text(vm, h, t)?;
    let value = makepad_web_css::parse_inline_style(&text).iter().rev()
        .filter(|d| kind.named(&d.name) && !d.important)
        .find_map(|d| kind.parse(&d.value));
    Ok(vm.new_string(value.as_deref().unwrap_or_default()))
}

enum Attribute {
    Parsed(Descriptor),
    Declared(&'static str),
}

impl Attribute {
    /// An empty value removes the descriptor. An invalid one leaves the block intact.
    fn set(self, cx: &mut JsContext, t: JsValue, value: &str) -> JsResult<JsValue> {
        let (vm, h) = host_parts(cx)?;
        let (owner, text) = super::decl_text(vm, h, t)?;
        let candidate = match self {
            Self::Parsed(kind) => {
                let parsed = kind.parse(&tokenize(value));
                if parsed.is_none() && !value.trim().is_empty() { return Ok(JsValue::UNDEFINED); }
                parsed.map(|value| format!("{}: {value}", kind.name()))
            }
            Self::Declared(name) if !value.trim().is_empty() => {
                let candidate = format!("{name}: {}", value.trim());
                if name == "unicode-range" && makepad_web_css::parse_unicode_range_str(value.trim()).is_none()
                    || makepad_web_css::parse_inline_style(&candidate).iter().filter(|d| d.name == name).count() != 1
                {
                    return Ok(JsValue::UNDEFINED);
                }
                Some(candidate)
            }
            Self::Declared(_) => None,
        };
        let mut declarations: Vec<String> = makepad_web_css::parse_inline_style(&text).iter()
            .filter(|d| match self {
                Self::Parsed(kind) => !kind.named(&d.name),
                Self::Declared(name) => !d.name.eq_ignore_ascii_case(name),
            })
            .map(|d| format!("{}: {}{}", d.name, serialize(&d.value).trim(), if d.important { " !important" } else { "" }))
            .collect();
        declarations.extend(candidate);
        let out = if declarations.is_empty() { String::new() } else { format!("{};", declarations.join("; ")) };
        super::write_decl_text(h, owner, &out);
        crate::observers_js::mutated(cx, JsValue::UNDEFINED)
    }
}

/// `cssText` of an `@page` declaration, each declaration as written: `size` and
/// `page-orientation` are descriptors, not shorthands of width and height.
fn page_css_text(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let (_, text) = super::decl_text(vm, h, t)?;
    let out = descriptor_text(makepad_web_css::parse_inline_style(&text).iter());
    Ok(vm.new_string(&out))
}

fn declared_text(cx: &mut JsContext, t: JsValue, name: &str) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let (_, text) = super::decl_text(vm, h, t)?;
    let decls = makepad_web_css::parse_inline_style(&text);
    let named = || decls.iter().rev().filter(|d| d.name.eq_ignore_ascii_case(name));
    let pick = named().find(|d| d.important).or_else(|| named().next());
    Ok(vm.new_string(pick.map(|d| d.declaration_value_text()).as_deref().unwrap_or_default().trim()))
}

#[test]
fn normalization_keeps_specified_values_and_page_children() {
    let mut rules = parse_sheet("@namespace n 'urn:n';
        @property --good { syntax:'<length>'; initial-value:2in; }
        @property --bad { syntax:'<length>'; initial-value:red; }
        @page :left { size: landscape A4; @top-center { content:'header' } }");
    assert_eq!(rules.len(), 3);
    assert_eq!(namespace(&rules[0]), Some(("n".into(), "urn:n".into())));
    assert_eq!(interface(&rules[1]), "CSSPropertyRule");
    assert!(rules[1].text.contains("initial-value: 2in;"));
    assert_eq!(interface(&rules[2].children[0]), "CSSMarginRule");
    assert!(rules[2].text.contains("size: a4 landscape;"));
    assert!(!normalize(&mut rules, true, false));
}
