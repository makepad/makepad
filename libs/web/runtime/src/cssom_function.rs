#![forbid(unsafe_code)]
//! The CSSOM of `@function` (CSS Functions and Mixins 1 §5): `CSSFunctionRule`, the
//! `CSSFunctionDeclarations` between its conditional rules, and their `CSSFunctionDescriptors`.
//! The engine keeps such a rule as text, so its rules are built from its block here.
use super::{at_keyword, descriptors_proto, prelude_rest, with_rule};
use super::super::{decl_text, rule_prop, set_rule_prop, write_decl_text};
use crate::js_host::{accessor, arg, field, method, host_parts, with_host, WebHost};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue};
use makepad_web_css::parser::{cssom_rules, CssomRule, RuleContext, RuleKind};
use makepad_web_css::tokenizer::{block_end, serialize};
use makepad_web_css::{css_escape, parse_declaration_list, tokenize, Token};

pub(crate) const RULE: &str = "CSSFunctionRule";
pub(crate) const DECLARATIONS: &str = "CSSFunctionDeclarations";
pub(crate) const DESCRIPTORS: &str = "CSSFunctionDescriptors";

/// Serializes an `@function` rule around its children.
pub(super) fn refresh(rule: &mut CssomRule) {
    let body: String = rule.children.iter().map(|child| format!("{} ", child.text)).collect();
    rule.text = format!("{} {{ {body}}}", rule.prelude);
}

/// The rules of a function body: conditional rules, and one rule for each run of valid
/// declarations between them.
pub(crate) fn body(tokens: &[Token]) -> Vec<CssomRule> {
    let mut rules = Vec::new();
    let mut run = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        if matches!(tokens[i], Token::Whitespace | Token::Semicolon) { i += 1; continue; }
        let start = i;
        let at_rule = matches!(tokens[i], Token::AtKeyword(_));
        let named = tokens[i + 1..].iter().find(|t| !matches!(t, Token::Whitespace)) == Some(&Token::Colon);
        let declaration = named && matches!(tokens[i], Token::Ident(_));
        // A declaration goes on after a `{}` block in its value; any other rule ends with it.
        while i < tokens.len() && tokens[i] != Token::Semicolon && (declaration || tokens[i] != Token::LeftBrace) {
            i = block_end(tokens, i) + 1;
        }
        let open = i.min(tokens.len());
        if declaration {
            run.extend_from_slice(&tokens[start..open]);
            run.push(Token::Semicolon);
            continue;
        }
        if tokens.get(open) != Some(&Token::LeftBrace) { continue; }
        let end = block_end(tokens, open).min(tokens.len());
        i = end + 1;
        if !at_rule { continue; }
        let head = cssom_rules(&format!("{} {{}}", serialize(&tokens[start..open])), RuleContext::Group, false);
        let conditional = head.into_iter().next()
            .filter(|r| matches!(r.kind, RuleKind::Media | RuleKind::Supports | RuleKind::Container));
        if let Some(mut rule) = conditional {
            rules.extend(declarations_rule(&std::mem::take(&mut run)));
            rule.children = body(&tokens[open + 1..end]);
            rule.refresh();
            rules.push(rule);
        }
    }
    rules.extend(declarations_rule(&run));
    rules
}

fn declarations_rule(run: &[Token]) -> Option<CssomRule> {
    let text = text(&descriptors(run));
    (!text.is_empty()).then(|| CssomRule { kind: RuleKind::Other, prelude: String::new(), body: Some(text.clone()), text,
        children: Vec::new(), child_context: RuleContext::Group })
}

/// The local variables and `result` that `tokens` declares, each with its last valid value.
/// A function body takes no `!important`.
fn descriptors(tokens: &[Token]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for d in parse_declaration_list(tokens) {
        let name = descriptor_name(&d.name);
        if d.important || !(name == "result" || name.len() > 2 && name.starts_with("--")) { continue; }
        out.retain(|(n, _)| *n != name);
        out.push((name, d.declaration_value_text().trim().to_owned()));
    }
    out
}

fn descriptor_name(name: &str) -> String {
    if name.starts_with("--") { name.to_owned() } else { name.to_ascii_lowercase() }
}

fn text(descriptors: &[(String, String)]) -> String {
    descriptors.iter().map(|(name, value)| format!("{}: {value};", css_escape(name))).collect::<Vec<_>>().join(" ")
}

/// The names of the descriptors in the declaration text `css`, in order.
pub(crate) fn names(css: &str) -> Vec<String> {
    descriptors(&tokenize(css)).into_iter().map(|(name, _)| name).collect()
}

struct Parameter {
    name: String,
    ty: String,
    default: Option<String>,
}

/// The name, parameters and return type in an `@function` prelude.
fn signature(rule: &CssomRule) -> Option<(String, Vec<Parameter>, String)> {
    let tokens = tokenize(prelude_rest(rule));
    let Some(Token::Function(name)) = tokens.first() else { return None };
    let end = block_end(&tokens, 0).min(tokens.len());
    let mut parameters = Vec::new();
    let mut start = 1;
    while start < end {
        let mut stop = start;
        let mut colon = None;
        while stop < end && tokens[stop] != Token::Comma {
            if tokens[stop] == Token::Colon && colon.is_none() { colon = Some(stop); }
            stop = block_end(&tokens, stop) + 1;
        }
        let stop = stop.min(end);
        let at = tokens[start..stop].iter().position(|t| matches!(t, Token::Ident(_))).map(|i| start + i)?;
        let Token::Ident(name) = &tokens[at] else { return None };
        parameters.push(Parameter { name: name.to_string(), ty: type_text(&tokens[at + 1..colon.unwrap_or(stop)]),
            default: colon.map(|c| serialize(&tokens[c + 1..stop]).trim().to_owned()) });
        start = stop + 1;
    }
    let returns = tokens.get(end + 1..).unwrap_or_default();
    let keyword = returns.iter().position(|t| matches!(t, Token::Ident(_))).map_or(returns.len(), |i| i + 1);
    Some((name.to_string(), parameters, type_text(&returns[keyword..])))
}

/// A CSS type without its `type()` wrapper; one that is left out is `*`.
fn type_text(tokens: &[Token]) -> String {
    let text = serialize(tokens);
    let text = text.trim();
    let text = text.strip_prefix("type(").and_then(|t| t.strip_suffix(')')).map_or(text, str::trim);
    if text.is_empty() { "*".to_owned() } else { text.to_owned() }
}

fn function_prop(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let signature = with_rule(vm, h, t, |_, rule| if at_keyword(rule) == "function" { signature(rule) } else { None })?.flatten();
    let Some((name, parameters, returns)) = signature else { return Err(vm.type_error("Expected CSSFunctionRule")) };
    Ok(match key {
        "name" => vm.new_string(&name),
        "returnType" => vm.new_string(&returns),
        _ => {
            let items = parameters.iter().map(|p| {
                let item = vm.new_object();
                let mut members = vec![("name", &p.name), ("type", &p.ty)];
                members.extend(p.default.as_ref().map(|d| ("defaultValue", d)));
                for (key, text) in members { let text = vm.new_string(text); field(vm, item, key, text); }
                JsValue::from_obj(item)
            }).collect();
            JsValue::from_obj(vm.new_array(items))
        }
    })
}

/// The value of the descriptor `name` in the declarations `t`.
fn read(cx: &mut JsContext, t: JsValue, name: &str) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let (_, css) = decl_text(vm, h, t)?;
    let name = descriptor_name(name);
    let value = descriptors(&tokenize(&css)).into_iter().find(|(n, _)| *n == name);
    Ok(vm.new_string(value.as_ref().map_or("", |(_, value)| value)))
}

/// Replaces the descriptor `name`, in place when it is declared. An empty value removes it and
/// one that does not parse changes nothing.
fn write(cx: &mut JsContext, t: JsValue, name: &str, value: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let (owner, css) = decl_text(vm, h, t)?;
        let name = descriptor_name(name);
        let mut current = descriptors(&tokenize(&css));
        let at = current.iter().position(|(n, _)| *n == name);
        if value.trim().is_empty() {
            if let Some(at) = at { current.remove(at); }
        } else {
            let parsed = descriptors(&tokenize(&format!("{}: {value}", css_escape(&name))));
            let [(parsed_name, value)] = &parsed[..] else { return Ok(JsValue::UNDEFINED) };
            if *parsed_name != name { return Ok(JsValue::UNDEFINED); }
            match at {
                Some(at) => current[at].1.clone_from(value),
                None => current.push((name, value.clone())),
            }
        }
        write_decl_text(h, owner, &text(&current));
        Ok(JsValue::UNDEFINED)
    })?;
    crate::observers_js::mutated(cx, JsValue::UNDEFINED)
}

/// The `[LegacyNullToEmptyString] CSSOMString` value `v`.
fn value_text(cx: &mut JsContext, v: JsValue) -> JsResult<String> {
    if v.is_null() { Ok(String::new()) } else { Ok(cx.to_string(v)?.to_string()) }
}

pub(super) fn install(vm: &mut Vm, h: &mut WebHost) {
    let rule = h.bootstrap_root_proto(RULE);
    accessor(vm, rule, "name", Some(|cx, t, _| function_prop(cx, t, "name")), None);
    method(vm, rule, "getParameters", 0, |cx, t, _| function_prop(cx, t, "parameters"));
    accessor(vm, rule, "returnType", Some(|cx, t, _| function_prop(cx, t, "returnType")), None);
    accessor(vm, h.bootstrap_root_proto(DECLARATIONS), "style", Some(|cx, t, _| rule_prop(cx, t, "style")),
        Some(|cx, t, a| set_rule_prop(cx, t, "style", arg(a, 0))));
    let descriptors_proto = descriptors_proto(vm, h, DESCRIPTORS);
    accessor(vm, descriptors_proto, "result", Some(|cx, t, _| read(cx, t, "result")), Some(|cx, t, a| {
        let value = value_text(cx, arg(a, 0))?;
        write(cx, t, "result", &value)
    }));
    accessor(vm, descriptors_proto, "cssText", Some(|cx, t, _| with_host(cx, |vm, h| {
        let (_, css) = decl_text(vm, h, t)?;
        Ok(vm.new_string(&text(&descriptors(&tokenize(&css)))))
    })), Some(|cx, t, a| {
        let css = value_text(cx, arg(a, 0))?;
        with_host(cx, |vm, h| {
            let (owner, _) = decl_text(vm, h, t)?;
            write_decl_text(h, owner, &text(&descriptors(&tokenize(&css))));
            Ok(())
        })?;
        crate::observers_js::mutated(cx, JsValue::UNDEFINED)
    }));
    method(vm, descriptors_proto, "getPropertyValue", 1, |cx, t, a| {
        crate::dom_bindings::require_args(cx, a, 1)?;
        let name = cx.to_string(a[0])?;
        read(cx, t, &name)
    });
    method(vm, descriptors_proto, "getPropertyPriority", 1, |cx, t, a| {
        crate::dom_bindings::require_args(cx, a, 1)?;
        with_host(cx, |vm, h| decl_text(vm, h, t).map(|_| ()))?;
        Ok(cx.vm.new_string(""))
    });
    method(vm, descriptors_proto, "setProperty", 2, |cx, t, a| {
        crate::dom_bindings::require_args(cx, a, 2)?;
        let name = cx.to_string(a[0])?;
        let value = value_text(cx, a[1])?;
        let priority = match arg(a, 2) {
            v if v.is_undefined() => String::new(),
            v => value_text(cx, v)?,
        };
        if priority.is_empty() { write(cx, t, &name, &value) } else { Ok(JsValue::UNDEFINED) }
    });
    method(vm, descriptors_proto, "removeProperty", 1, |cx, t, a| {
        crate::dom_bindings::require_args(cx, a, 1)?;
        let name = cx.to_string(a[0])?;
        let old = read(cx, t, &name)?;
        write(cx, t, &name, "")?;
        Ok(old)
    });
}
