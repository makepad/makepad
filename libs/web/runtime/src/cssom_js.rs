//! CSSOM bindings: `window.CSS`, the CSSOM View offset geometry, the
//! camelCase property accessors of style declarations, `getComputedStyle`
//! values and `document.styleSheets` / `HTMLStyleElement.sheet`.
//!
//! Style sheets carry no state of their own: a `CSSStyleSheet` reads the
//! text of its `<style>` element, and `insertRule` / `deleteRule` write the
//! text back, so the cascade sees edits through the usual DOM reconcile.
//! Every sheet keeps its element's wrapper (and each rule list, rule and
//! rule style keeps its sheet) in `internal`, so the GC keeps a detached
//! `<style>` alive while script can still reach it.
//!
//! Cost: a property access is one inline style parse; a rule access is one
//! tokenize of the sheet text. `getComputedStyle` on an unstyled element
//! (inside `display: none`) cascades its ancestor chain once per read.
use crate::dom_adapter::DomElement;
use crate::js_host::{accessor, arg, field, internal, method, with_host, HostClass, WebHost};
use crate::tree_build::layout_id;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::object::ObjectKind;
use makepad_js::{Atom, JsContext, JsValue, NativeCallback, PropFlags};
use makepad_web_css::tokenizer::{block_end, serialize};
use makepad_web_css::{
    css_escape, declared_longhands, eval_supports_str, parse_declaration_list, parse_inline_style, parse_selector_list,
    serialize_computed_property_with_grid, tokenize, validate_declaration, ComputedStyle, Display, Position, PseudoElement, StyleEngine, Token,
    PropertyRule, RegisterError, CSS_PROP_TABLE,
};
use makepad_web_dom::NodeId;
use makepad_web_types::{Point, Size};
use std::num::NonZeroU32;

/// Marks the id of a `CSSStyleRule`'s `style` declaration; bits 32..63 of
/// rule ids hold the rule index, the low 32 bits the `<style>` element.
const RULE_STYLE: u64 = 1 << 63;

fn node_of(id: u64) -> NodeId {
    NodeId(NonZeroU32::new(id as u32).expect("DOM node id"))
}

fn rule_index(id: u64) -> usize {
    ((id & !RULE_STYLE) >> 32) as usize
}

fn decl_get<const I: usize>(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    match CSS_PROP_TABLE.get(I) {
        Some((_, name)) => crate::elem_bindings::css(cx, t, name, None, "get", ""),
        None => Ok(JsValue::UNDEFINED),
    }
}

fn decl_set<const I: usize>(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let Some((_, name)) = CSS_PROP_TABLE.get(I) else { return Ok(JsValue::UNDEFINED) };
    let value = cx.to_string(arg(a, 0))?;
    crate::elem_bindings::css(cx, t, name, Some(&value), "set", "")
}

fn computed_get<const I: usize>(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    match CSS_PROP_TABLE.get(I) {
        Some((_, name)) => computed_property(cx, t, name),
        None => Ok(JsValue::UNDEFINED),
    }
}

/// One callback per row of `CSS_PROP_TABLE`, so each accessor knows its property.
macro_rules! per_row {
    ($f:ident) => {
        per_row!(@ $f; 0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31 32 33 34 35
            36 37 38 39 40 41 42 43 44 45 46 47 48 49 50 51 52 53 54 55 56 57 58 59 60 61 62 63 64 65 66 67 68 69 70 71
            72 73 74 75 76 77 78 79 80 81 82 83 84 85 86 87 88 89 90 91 92 93 94 95 96 97 98 99 100 101 102 103 104 105
            106 107 108 109 110 111 112 113 114 115 116 117 118 119 120 121 122 123 124 125 126 127 128 129 130 131 132
            133 134 135 136 137 138 139 140 141 142 143 144 145 146 147 148 149 150 151 152 153 154 155 156 157 158 159
            160 161 162 163 164 165 166 167 168 169 170 171 172 173 174 175 176 177 178 179 180 181 182 183 184 185 186
            187 188 189 190 191 192 193 194 195 196 197 198 199 200 201 202 203 204 205 206 207 208 209 210 211 212 213
            214 215 216 217 218 219 220 221 222 223 224 225 226 227 228 229 230 231 232 233 234 235 236 237 238 239 240
            241 242 243 244 245 246 247 248 249 250 251 252 253 254 255)
    };
    (@ $f:ident; $($i:literal)*) => { [$($f::<$i> as NativeCallback),*] };
}
const ROWS: usize = 256;
const _: () = assert!(CSS_PROP_TABLE.len() <= ROWS, "grow per_row! with CSS_PROP_TABLE");
static DECL_GET: [NativeCallback; ROWS] = per_row!(decl_get);
static DECL_SET: [NativeCallback; ROWS] = per_row!(decl_set);
static COMPUTED_GET: [NativeCallback; ROWS] = per_row!(computed_get);

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    let css = vm.new_object();
    method(vm, css, "supports", 2, supports);
    method(vm, css, "registerProperty", 1, register_property);
    method(vm, css, "escape", 1, |cx, _, a| {
        let ident = cx.to_string(arg(a, 0))?;
        Ok(cx.vm.new_string(&css_escape(&ident)))
    });
    field(vm, vm.global, "CSS", JsValue::from_obj(css));
    let el = h.protos["Element"];
    accessor(vm, el, "offsetParent", Some(|cx, t, _| geometry(cx, t, "offsetParent")), None);
    accessor(vm, el, "offsetLeft", Some(|cx, t, _| geometry(cx, t, "offsetLeft")), None);
    accessor(vm, el, "offsetTop", Some(|cx, t, _| geometry(cx, t, "offsetTop")), None);
    accessor(vm, el, "clientLeft", Some(|cx, t, _| geometry(cx, t, "clientLeft")), None);
    accessor(vm, el, "clientTop", Some(|cx, t, _| geometry(cx, t, "clientTop")), None);
    let (decl, computed) = (h.protos["CSSStyleDeclaration"], h.protos["ComputedCSSStyleDeclaration"]);
    for (i, (camel, name)) in CSS_PROP_TABLE.iter().enumerate() {
        for key in [*camel, *name].iter().take(if camel == name { 1 } else { 2 }) {
            accessor(vm, decl, key, Some(DECL_GET[i]), Some(DECL_SET[i]));
            accessor(vm, computed, key, Some(COMPUTED_GET[i]), Some(readonly));
        }
    }
    accessor(vm, computed, "cssText", Some(|cx, _, _| Ok(cx.vm.new_string(""))), Some(readonly));
    accessor(vm, decl, "length", Some(|cx, t, _| declared(cx, t, None)), None);
    method(vm, decl, "item", 1, |cx, t, a| {
        let i = cx.to_number(arg(a, 0))?;
        declared(cx, t, Some(i))
    });
    accessor(vm, h.protos["Document"], "styleSheets", Some(style_sheets), None);
    accessor(vm, h.protos["HTMLStyleElement"], "sheet", Some(|cx, t, _| with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        Ok(if h.page.dom.is_connected(h.page.doc, n) { sheet_obj(vm, h, n) } else { JsValue::NULL })
    })), None);
    let sheet = h.protos["CSSStyleSheet"];
    accessor(vm, sheet, "cssRules", Some(rule_list), None);
    accessor(vm, sheet, "rules", Some(rule_list), None);
    accessor(vm, sheet, "ownerNode", Some(|cx, t, _| with_host(cx, |vm, h| {
        if h.try_id(vm, t, HostClass::ConstructedStyleSheet).is_some() { return Ok(JsValue::NULL); }
        Ok(internal(vm, t, 0))
    })), None);
    method(vm, sheet, "insertRule", 2, insert_rule);
    method(vm, sheet, "deleteRule", 1, delete_rule);
    let list = h.protos["CSSRuleList"];
    accessor(vm, list, "length", Some(|cx, t, _| with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::CssRuleList)?;
        Ok(JsValue::number(top_rules(&h.page.dom.text_content(n)).len() as f64))
    })), None);
    method(vm, list, "item", 1, |cx, t, a| {
        let i = cx.to_number(arg(a, 0))?;
        with_host(cx, |vm, h| {
            let n = h.node(vm, t, HostClass::CssRuleList)?;
            let count = top_rules(&h.page.dom.text_content(n)).len();
            let sheet = internal(vm, t, 0);
            Ok(if i >= 0.0 && (i as usize) < count { rule_obj(vm, h, n, i as usize, sheet) } else { JsValue::NULL })
        })
    });
    let rule = h.protos["CSSStyleRule"];
    for key in ["selectorText", "cssText", "style", "type", "parentStyleSheet"] {
        let get: NativeCallback = match key {
            "selectorText" => |cx, t, _| rule_prop(cx, t, "selectorText"),
            "cssText" => |cx, t, _| rule_prop(cx, t, "cssText"),
            "style" => |cx, t, _| rule_prop(cx, t, "style"),
            "type" => |cx, t, _| rule_prop(cx, t, "type"),
            _ => |cx, t, _| Ok(internal(cx.vm, t, 0)),
        };
        accessor(vm, rule, key, Some(get), None);
    }
}

fn readonly(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| Err(h.dom_exception(vm, "NoModificationAllowedError", "Computed styles are read-only")))
}

/// `CSS.supports(property, value)` or `CSS.supports(conditionText)`.
fn supports(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let first = cx.to_string(arg(a, 0))?;
    let result = if a.len() >= 2 {
        let value = cx.to_string(a[1])?;
        validate_declaration(&first, &value).is_some()
    } else {
        eval_supports_str(&first)
    };
    Ok(JsValue::from_bool(result))
}

/// `CSS.registerProperty(definition)` (CSS Properties and Values API 1 §2.1). The registration
/// lives in the document's style engine and is carried over when its sheets change.
fn register_property(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let def = arg(a, 0);
    if !def.is_object() {
        return Err(cx.vm.type_error("CSS.registerProperty expects a property definition"));
    }
    let member = |cx: &mut JsContext, key: &str| -> JsResult<Option<String>> {
        let v = cx.get_named(def, key)?;
        if v.is_undefined() { Ok(None) } else { Ok(Some(cx.to_string(v)?.to_string())) }
    };
    let Some(name) = member(cx, "name")? else { return Err(cx.vm.type_error("The definition has no name")) };
    let syntax = member(cx, "syntax")?.unwrap_or_else(|| "*".to_string());
    let inherits = cx.get_named(def, "inherits")?;
    if inherits.is_undefined() {
        return Err(cx.vm.type_error("The definition has no inherits member"));
    }
    let inherits = cx.vm.truthy(inherits);
    let initial = member(cx, "initialValue")?.map(|text| tokenize(&text));
    with_host(cx, |vm, h| {
        if !name.starts_with("--") || name.len() < 3 {
            return Err(h.dom_exception(vm, "SyntaxError", "The name is not a custom property name"));
        }
        let Some(rule) = PropertyRule::new(&name, &syntax, inherits, initial.as_deref()) else {
            let duplicate = h.engine.registry().is_script(&name);
            return Err(if duplicate { h.dom_exception(vm, "InvalidModificationError", "The property is already registered") }
                else { h.dom_exception(vm, "SyntaxError", "The syntax or the initial value is not valid") });
        };
        if h.engine.register_property(rule) == Err(RegisterError::Duplicate) {
            return Err(h.dom_exception(vm, "InvalidModificationError", "The property is already registered"));
        }
        // The next style pass rebuilds the engines, which hands the registration to shadow trees.
        h.dirty.engine = true;
        Ok(JsValue::UNDEFINED)
    })
}

/// CSSOM View §7: the nearest positioned (or transformed) ancestor, the body,
/// or for a static element the nearest table cell or table.
fn offset_parent(h: &WebHost, n: NodeId) -> Option<NodeId> {
    let dom = &h.page.dom;
    let e = dom.element_data(n)?;
    if e.is_html("html") || e.is_html("body") || h.paint_tree.find(layout_id(n)).is_none() {
        return None;
    }
    let position = h.styles.elements.get(&n)?.box_style.position;
    if position == Position::Fixed {
        return None;
    }
    for a in dom.ancestors(n) {
        let Some(ae) = dom.element_data(a) else { break };
        if ae.is_html("body") {
            return Some(a);
        }
        if h.styles.elements.get(&a).is_some_and(|s| s.is_positioned() || s.has_transform()) {
            return Some(a);
        }
        if position == Position::Static && (ae.is_html("td") || ae.is_html("th") || ae.is_html("table")) {
            return Some(a);
        }
    }
    None
}

fn geometry(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        h.ensure_layout_for_js();
        let parent = offset_parent(h, n);
        if key == "offsetParent" {
            return Ok(parent.map_or(JsValue::NULL, |p| h.wrap_node(vm, p)));
        }
        let Some(node) = h.paint_tree.find(layout_id(n)) else { return Ok(JsValue::number(0.0)) };
        let origin = parent
            .filter(|&p| !h.page.dom.element_data(p).is_some_and(|e| e.is_html("body")))
            .and_then(|p| h.paint_tree.find(layout_id(p)))
            .map_or(Point::ZERO, |p| Point::new(p.padding_box.x, p.padding_box.y));
        let inline = node.style.box_style.display == Display::Inline;
        let border = node.style.box_style.border_width;
        let v = match key {
            "offsetLeft" => node.border_box.x - origin.x,
            "offsetTop" => node.border_box.y - origin.y,
            "clientLeft" if !inline => border.left,
            "clientTop" if !inline => border.top,
            _ => 0.0,
        };
        Ok(JsValue::number(f64::from(v).round()))
    })
}

/// The style of an element, cascaded on demand when the style pass skipped
/// it (inside `display: none`), from its nearest styled ancestor down.
fn element_style(h: &WebHost, n: NodeId) -> Option<ComputedStyle> {
    if let Some(s) = h.styles.elements.get(&n) {
        return Some(s.clone());
    }
    let dom = &h.page.dom;
    dom.element_data(n)?;
    let mut chain = vec![n];
    let mut style = None;
    for a in dom.ancestors(n) {
        if dom.element_data(a).is_none() {
            break;
        }
        if let Some(s) = h.styles.elements.get(&a) {
            style = Some(s.clone());
            break;
        }
        chain.push(a);
    }
    // The top of a shadow tree inherits from its host.
    let root = dom.subtree_root(n);
    if let Some(host) = dom.shadow_host(root).filter(|_| style.is_none() && dom.parent(chain[chain.len() - 1]) == Some(root)) {
        style = element_style(h, host);
    }
    let vp = h.media_ctx();
    with_engine(h, n, |engine| {
        for &node in chain.iter().rev() {
            let inline = dom.element_data(node).and_then(|e| e.attr("style")).map(parse_inline_style).unwrap_or_default();
            style = Some(engine.compute_style(DomElement::new(dom, node), style.as_ref(), &inline, vp));
        }
    });
    style
}

/// Runs `f` with the engine `n` is matched in: its shadow tree's (a bare
/// user-agent one for a tree without), never the document's for an element
/// in a shadow tree, as the style pass picks it.
fn with_engine<R>(h: &WebHost, n: NodeId, f: impl FnOnce(&StyleEngine) -> R) -> R {
    let root = h.page.dom.subtree_root(n);
    if h.page.dom.shadow_host(root).is_none() { return f(&h.engine); }
    match h.shadow.shadow_engines.get(&root) { Some(engine) => f(engine), None => f(&StyleEngine::new()) }
}

/// `pseudo`: 0 the element, 1 `::before`, 2 `::after`.
fn style_for(h: &WebHost, n: NodeId, pseudo: u64) -> Option<ComputedStyle> {
    let element = element_style(h, n)?;
    let (map, which) = match pseudo {
        0 => return Some(element),
        1 => (&h.styles.before, PseudoElement::Before),
        _ => (&h.styles.after, PseudoElement::After),
    };
    if let Some(s) = map.get(&n) {
        return Some(s.clone());
    }
    let generated = with_engine(h, n, |e| e.compute_pseudo_style(DomElement::new(&h.page.dom, n), which, &element, h.media_ctx()));
    Some(generated.unwrap_or_else(|| ComputedStyle {
        inherited: element.inherited.clone(),
        box_style: Default::default(),
        custom_properties: element.custom_properties.clone(),
    }))
}

/// A `getComputedStyle` value: the id holds the element and, in bits 32..34,
/// the pseudo-element (0 none, 1 `::before`, 2 `::after`, 3 unknown).
pub(crate) fn computed_property(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    let lower;
    let key = if key.starts_with("--") { key } else { lower = key.to_ascii_lowercase(); &lower };
    with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::ComputedStyle)?;
        let (n, pseudo) = (node_of(id), (id >> 32) & 3);
        h.ensure_layout_for_js();
        if pseudo == 3 || !h.page.dom.is_connected(h.page.doc, n) {
            return Ok(vm.new_string(""));
        }
        let Some(style) = style_for(h, n, pseudo) else { return Ok(vm.new_string("")) };
        let layout = if pseudo == 0 { h.paint_tree.find(layout_id(n)) } else { None };
        let cb = layout
            .and_then(|l| l.parent)
            .map_or(h.viewport, |p| { let r = h.paint_tree.nodes[p].content_box; Size::new(r.width, r.height) });
        let grid = layout.and_then(|l| l.grid_tracks.as_ref().map(|(c, r)| (c.as_slice(), r.as_slice())));
        let v = serialize_computed_property_with_grid(&style, layout.map(|l| l.border_box), layout.map(|l| l.content_box), cb, grid, key);
        Ok(vm.new_string(&v))
    })
}

/// Where a style declaration's text lives.
#[derive(Clone, Copy)]
pub(crate) enum DeclOwner {
    Inline(NodeId),
    Rule(NodeId, usize),
}

/// The declaration text behind an `el.style` or a `CSSStyleRule.style`.
pub(crate) fn decl_text(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<(DeclOwner, String)> {
    if let Some(id) = h.try_id(vm, t, HostClass::CssStyleRule).filter(|id| id & RULE_STYLE != 0) {
        let (n, i) = (node_of(id), rule_index(id));
        let body = top_rules(&h.page.dom.text_content(n)).get(i).and_then(|r| r.body.clone()).unwrap_or_default();
        return Ok((DeclOwner::Rule(n, i), body));
    }
    let n = h.node(vm, t, HostClass::CssStyleDecl)?;
    Ok((DeclOwner::Inline(n), h.page.dom.get_attr(n, "style").unwrap_or("").to_owned()))
}

pub(crate) fn write_decl_text(h: &mut WebHost, owner: DeclOwner, text: &str) {
    match owner {
        DeclOwner::Inline(n) => crate::custom_elements_js::set_attr(h, n, "style", Some(text)),
        DeclOwner::Rule(n, i) => {
            let mut rules = top_rules(&h.page.dom.text_content(n));
            if let Some(rule) = rules.get_mut(i).filter(|r| r.body.is_some()) {
                rule.text = format!("{} {{ {} }}", rule.prelude, text);
                write_sheet(h, n, &rules);
            }
        }
    }
}

/// `length` (`index == None`) or `item(index)` of a style declaration.
fn declared(cx: &mut JsContext, t: JsValue, index: Option<f64>) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        if h.try_id(vm, t, HostClass::ComputedStyle).is_some() {
            return Ok(if index.is_none() { JsValue::number(0.0) } else { vm.new_string("") });
        }
        let (_, text) = decl_text(vm, h, t)?;
        let names = declared_longhands(&text);
        Ok(match index {
            None => JsValue::number(names.len() as f64),
            Some(i) if i >= 0.0 => vm.new_string(names.get(i as usize).map_or("", String::as_str)),
            Some(_) => vm.new_string(""),
        })
    })
}

/// `style[i]`: the declared longhand at `i`, as `item(i)` gives it, but
/// `undefined` past the end.
pub(crate) fn declared_at(cx: &mut JsContext, t: JsValue, i: u32) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        if h.try_id(vm, t, HostClass::ComputedStyle).is_some() { return Ok(JsValue::UNDEFINED); }
        let (_, text) = decl_text(vm, h, t)?;
        Ok(declared_longhands(&text).get(i as usize).map_or(JsValue::UNDEFINED, |name| vm.new_string(name)))
    })
}

/// A top-level rule of a style sheet's text.
#[derive(Clone)]
struct TopRule {
    text: String,
    prelude: String,
    /// The declarations of a style rule; `None` for an at-rule.
    body: Option<String>,
}

/// The top-level rules of `css`: at-rules whole, and style rules whose
/// selector parses (an invalid one is dropped, as the parser drops it).
fn top_rules(css: &str) -> Vec<TopRule> {
    let tokens = tokenize(css);
    let mut rules = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        if matches!(tokens[i], Token::Whitespace | Token::Cdo | Token::Cdc | Token::Semicolon) {
            i += 1;
            continue;
        }
        let start = i;
        let at = matches!(tokens[i], Token::AtKeyword(_));
        let mut block = None;
        while i < tokens.len() {
            match &tokens[i] {
                Token::Semicolon if at => break,
                Token::LeftBrace => {
                    block = Some(i);
                    i = block_end(&tokens, i);
                    break;
                }
                t if t.is_open() => i = block_end(&tokens, i) + 1,
                _ => i += 1,
            }
        }
        let end = (i + 1).min(tokens.len());
        i = end;
        let Some(open) = block else {
            if at {
                rules.push(TopRule { text: serialize(&tokens[start..end]).trim().to_owned(), prelude: String::new(), body: None });
            }
            continue;
        };
        let prelude_tokens = &tokens[start..open];
        let prelude = serialize(prelude_tokens).trim().to_owned();
        if at {
            rules.push(TopRule { text: serialize(&tokens[start..end]).trim().to_owned(), prelude, body: None });
            continue;
        }
        if parse_selector_list(prelude_tokens).is_err() {
            continue;
        }
        let inner = &tokens[open + 1..end.saturating_sub(1).max(open + 1)];
        let decls: Vec<String> = parse_declaration_list(inner)
            .iter()
            .map(|d| format!("{}: {}{};", d.name, serialize(&d.value).trim(), if d.important { " !important" } else { "" }))
            .collect();
        let body = decls.join(" ");
        let text = if body.is_empty() { format!("{prelude} {{ }}") } else { format!("{prelude} {{ {body} }}") };
        rules.push(TopRule { text, prelude, body: Some(body) });
    }
    rules
}

/// Replaces the text of `<style>` `n` with `rules`. The old text nodes are
/// detached (reaped later like any detached node) so wrappers stay valid.
fn write_sheet(h: &mut WebHost, n: NodeId, rules: &[TopRule]) {
    let css: Vec<&str> = rules.iter().map(|r| r.text.as_str()).collect();
    while let Some(child) = h.page.dom.first_child(n) {
        crate::dom_bindings::detach(h, child);
    }
    let dom = &mut h.page.dom;
    let text = dom.create_text(&css.join("\n"));
    let _ = dom.append_child(n, text);
}

fn sheet_obj(vm: &mut Vm, h: &mut WebHost, n: NodeId) -> JsValue {
    if let Some(&obj) = h.sheet_to_obj.get(&n) {
        return JsValue::from_obj(obj);
    }
    let owner = h.wrap_node(vm, n);
    let sheet = h.alloc(vm, HostClass::CssStyleSheet, u64::from(n.0.get()), vec![owner]);
    h.sheet_to_obj.insert(n, sheet.as_obj().expect("sheet object"));
    sheet
}

fn style_sheets(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let dom = &h.page.dom;
        let styles: Vec<NodeId> =
            dom.descendants(h.page.doc).filter(|&n| dom.element_data(n).is_some_and(|e| e.is_html("style"))).collect();
        let sheets: Vec<JsValue> = styles.into_iter().map(|n| sheet_obj(vm, h, n)).collect();
        Ok(JsValue::from_obj(vm.new_array(sheets)))
    })
}

fn rule_obj(vm: &mut Vm, h: &WebHost, n: NodeId, index: usize, sheet: JsValue) -> JsValue {
    h.alloc(vm, HostClass::CssStyleRule, (index as u64) << 32 | u64::from(n.0.get()), vec![sheet])
}

/// The sheet's one rule list (kept in its `internal[1]`), its indices
/// brought up to date with the sheet's rules.
fn rule_list(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if with_host(cx, |vm, h| Ok(h.try_id(vm, t, HostClass::ConstructedStyleSheet).is_some()))? {
        return crate::shadow_js::sheet_op(cx, t, a, "cssRules");
    }
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::CssStyleSheet)?;
        let list = match internal(vm, t, 1).as_obj() {
            Some(list) => list,
            None => {
                let list = h.alloc(vm, HostClass::CssRuleList, u64::from(n.0.get()), vec![t]).as_obj().expect("rule list");
                if let ObjectKind::Host { internal, .. } = &mut vm.heap.obj_mut(t.as_obj().expect("sheet")).kind {
                    internal.push(JsValue::from_obj(list));
                }
                list
            }
        };
        sync_rule_list(vm, h, n, t);
        Ok(JsValue::from_obj(list))
    })
}

/// Defines the indices of `sheet`'s rule list, if it has one, up to its rule
/// count and deletes those past it, so a held `cssRules` follows edits.
fn sync_rule_list(vm: &mut Vm, h: &WebHost, n: NodeId, sheet: JsValue) {
    let Some(list) = internal(vm, sheet, 1).as_obj() else { return };
    let count = top_rules(&h.page.dom.text_content(n)).len() as u32;
    for i in 0.. {
        let Some(key) = Atom::from_index(i) else { break };
        let present = vm.own_flags(list, key).is_some();
        if i < count && !present {
            let rule = rule_obj(vm, h, n, i as usize, sheet);
            vm.define_value(list, key, rule, PropFlags(PropFlags::ENUMERABLE | PropFlags::CONFIGURABLE));
        } else if i >= count && !(present && vm.delete_own(list, key)) {
            break;
        }
    }
}

fn rule_prop(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::CssStyleRule)?;
        let (n, i) = (node_of(id), rule_index(id));
        let rule = top_rules(&h.page.dom.text_content(n)).into_iter().nth(i);
        Ok(match key {
            "style" => {
                let style = h.protos["CSSStyleDeclaration"];
                h.alloc_with_proto(vm, HostClass::CssStyleRule, style, id | RULE_STYLE, vec![internal(vm, t, 0)])
            }
            "type" => JsValue::number(if rule.as_ref().is_some_and(|r| r.body.is_some()) { 1.0 } else { 0.0 }),
            "selectorText" => vm.new_string(&rule.filter(|r| r.body.is_some()).map(|r| r.prelude).unwrap_or_default()),
            _ => vm.new_string(&rule.map(|r| r.text).unwrap_or_default()),
        })
    })
}

fn insert_rule(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if with_host(cx, |vm, h| Ok(h.try_id(vm, t, HostClass::ConstructedStyleSheet).is_some()))? {
        return crate::shadow_js::sheet_op(cx, t, a, "insertRule");
    }
    let text = cx.to_string(arg(a, 0))?;
    let index = if a.len() > 1 { cx.to_uint32(a[1])? as usize } else { 0 };
    let result = with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::CssStyleSheet)?;
        let mut rules = top_rules(&h.page.dom.text_content(n));
        let mut new = top_rules(&text);
        if new.len() != 1 {
            return Err(h.dom_exception(vm, "SyntaxError", "Expected exactly one valid rule"));
        }
        if index > rules.len() {
            return Err(h.dom_exception(vm, "IndexSizeError", "Rule index out of range"));
        }
        rules.insert(index, new.remove(0));
        write_sheet(h, n, &rules);
        sync_rule_list(vm, h, n, t);
        Ok(JsValue::number(index as f64))
    })?;
    crate::observers_js::mutated(cx, result)
}

fn delete_rule(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if with_host(cx, |vm, h| Ok(h.try_id(vm, t, HostClass::ConstructedStyleSheet).is_some()))? {
        return crate::shadow_js::sheet_op(cx, t, a, "deleteRule");
    }
    let index = cx.to_uint32(arg(a, 0))? as usize;
    let result = with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::CssStyleSheet)?;
        let mut rules = top_rules(&h.page.dom.text_content(n));
        if index >= rules.len() {
            return Err(h.dom_exception(vm, "IndexSizeError", "Rule index out of range"));
        }
        rules.remove(index);
        write_sheet(h, n, &rules);
        sync_rule_list(vm, h, n, t);
        Ok(JsValue::UNDEFINED)
    })?;
    crate::observers_js::mutated(cx, result)
}
