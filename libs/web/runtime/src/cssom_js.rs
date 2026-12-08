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
use crate::js_host::{accessor, arg, field, internal, method, own, with_host, HostClass, WebHost};
use crate::tree_build::layout_id;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::object::ObjectKind;
use makepad_js::{Atom, JsContext, JsValue, NativeCallback, PropFlags};
pub(crate) use makepad_web_css::parser::CssomRule as TopRule;
use makepad_web_css::parser::{cssom_rules, cssom_selector, RuleContext, RuleKind};
use makepad_web_css::{
    css_escape, declared_longhands, eval_supports_str, parse_inline_style,
    serialize_computed_property_with_grid, tokenize, validate_declaration, ComputedStyle, Display, Position, PseudoElement, StyleEngine,
    PropertyRule, RegisterError, CSS_PROP_TABLE,
};
use makepad_web_dom::NodeId;
use makepad_web_types::{Point, Size};
use std::num::NonZeroU32;

/// Marks a rule style declaration. Rule wrappers retain their parent and sibling index.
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
            241 242 243 244 245 246 247 248 249 250 251 252 253 254 255 256 257)
    };
    (@ $f:ident; $($i:literal)*) => { [$($f::<$i> as NativeCallback),*] };
}
const ROWS: usize = 258;
const _: () = assert!(CSS_PROP_TABLE.len() <= ROWS, "grow per_row! with CSS_PROP_TABLE");
static DECL_GET: [NativeCallback; ROWS] = per_row!(decl_get);
static DECL_SET: [NativeCallback; ROWS] = per_row!(decl_set);
static COMPUTED_GET: [NativeCallback; ROWS] = per_row!(computed_get);

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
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
    method(vm, decl, "setProperty", 2, |cx, t, a| {
        let name = cx.to_string(arg(a, 0))?;
        let value = arg(a, 1);
        let value = if value.is_null() { String::new() } else { cx.to_string(value)?.to_string() };
        let priority = match a.get(2) {
            Some(p) if !p.is_null() && !p.is_undefined() => cx.to_string(*p)?.to_string(),
            _ => String::new(),
        };
        crate::elem_bindings::css(cx, t, &name, Some(&value), "set", &priority)
    });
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
    accessor(vm, h.protos["HTMLLinkElement"], "sheet", Some(|cx, t, _| with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        let ok = h.page.dom.is_connected(h.page.doc, n)
            && h.page.dom.get_attr(n, "rel").is_some_and(|r| r.split_ascii_whitespace().any(|t| t.eq_ignore_ascii_case("stylesheet")))
            && h.page.dom.get_attr(n, "href").is_some_and(|u| !u.trim().is_empty());
        Ok(if ok { sheet_obj(vm, h, n) } else { JsValue::NULL })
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
    // CSSRule is installed later in realm setup. Materialize its derived
    // interfaces together on first access, once their real base is available.
    macro_rules! lazy_interfaces {
        ($($name:literal),*) => { $(accessor(vm, vm.global, $name, Some(|cx, _, _| with_host(cx, |vm, h| {
            install_rule_interfaces(vm, h);
            Ok(own(vm, h.protos[$name], "constructor"))
        })), None);)* };
    }
    lazy_interfaces!("CSSStyleRule", "CSSGroupingRule", "CSSConditionRule", "CSSScopeRule",
        "CSSLayerBlockRule", "CSSLayerStatementRule", "CSSImportRule", "CSSMediaRule",
        "CSSSupportsRule", "CSSFontFaceRule", "CSSNestedDeclarations");
    let list = h.protos["CSSRuleList"];
    accessor(vm, list, "length", Some(|cx, t, _| with_host(cx, |vm, h| {
        h.receiver_id(vm, t, HostClass::CssRuleList)?;
        let parent = internal(vm, t, 0);
        let (n, path) = rule_location(vm, h, parent)?;
        let rules = sheet_rules(h, n);
        Ok(JsValue::number(children(&rules, &path).len() as f64))
    })), None);
    method(vm, list, "item", 1, |cx, t, a| {
        let i = cx.to_uint32(arg(a, 0))?;
        with_host(cx, |vm, h| {
            h.receiver_id(vm, t, HostClass::CssRuleList)?;
            let parent = internal(vm, t, 0);
            let (n, path) = rule_location(vm, h, parent)?;
            let rules = sheet_rules(h, n);
            sync_rule_list(vm, h, parent, children(&rules, &path));
            let result = own(vm, t.as_obj().unwrap(), &i.to_string());
            Ok(if result.is_undefined() { JsValue::NULL } else { result })
        })
    });
}

fn install_rule_interfaces(vm: &mut Vm, h: &mut WebHost) {
    if h.protos.contains_key("CSSGroupingRule") { return; }
    let base = h.protos["CSSRule"];
    accessor(vm, base, "cssText", Some(|cx, t, _| rule_prop(cx, t, "cssText")), None);
    accessor(vm, base, "type", Some(|cx, t, _| rule_prop(cx, t, "type")), None);
    accessor(vm, base, "parentRule", Some(|cx, t, _| rule_prop(cx, t, "parentRule")), None);
    accessor(vm, base, "parentStyleSheet", Some(|cx, t, _| rule_prop(cx, t, "parentStyleSheet")), None);
    for (name, parent) in [("CSSGroupingRule", ""), ("CSSConditionRule", "CSSGroupingRule"),
        ("CSSScopeRule", "CSSGroupingRule"), ("CSSLayerBlockRule", "CSSGroupingRule"),
        ("CSSLayerStatementRule", ""), ("CSSImportRule", ""), ("CSSFontFaceRule", ""), ("CSSNestedDeclarations", ""), ("CSSMediaRule", "CSSConditionRule"),
        ("CSSSupportsRule", "CSSConditionRule")] {
        let base = h.protos.get(parent).copied().unwrap_or(base);
        let proto = vm.alloc_object(Some(base), ObjectKind::Ordinary);
        let ctor = vm.new_native_fn(name, 0, |cx, _, _| Err(cx.vm.type_error("Illegal constructor")), true);
        vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
        vm.define_value(proto, Atom::CONSTRUCTOR, JsValue::from_obj(ctor), PropFlags::HIDDEN);
        let parent_ctor = own(vm, base, "constructor").as_obj();
        vm.set_object_proto(ctor, parent_ctor);
        let tag = vm.new_string(name);
        vm.define_value(proto, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
        field(vm, vm.global, name, JsValue::from_obj(ctor));
        h.protos.insert(name, proto);
    }
    let group = h.protos["CSSGroupingRule"];
    accessor(vm, group, "cssRules", Some(rule_list), None);
    method(vm, group, "insertRule", 1, insert_rule);
    method(vm, group, "deleteRule", 1, delete_rule);
    macro_rules! prop {
        ($proto:expr, $key:literal) => {
            accessor(vm, $proto, $key, Some(|cx, t, _| rule_prop(cx, t, $key)), None)
        };
    }
    prop!(h.protos["CSSScopeRule"], "start");
    prop!(h.protos["CSSScopeRule"], "end");
    prop!(h.protos["CSSLayerBlockRule"], "name");
    prop!(h.protos["CSSLayerStatementRule"], "nameList");
    prop!(h.protos["CSSImportRule"], "layerName");
    prop!(h.protos["CSSImportRule"], "media");
    prop!(h.protos["CSSFontFaceRule"], "style");
    prop!(h.protos["CSSNestedDeclarations"], "style");
    let style = h.protos["CSSStyleRule"];
    vm.set_object_proto(style, Some(group));
    let ctor = own(vm, style, "constructor");
    let group_ctor = own(vm, group, "constructor").as_obj();
    vm.set_object_proto(ctor.as_obj().unwrap(), group_ctor);
    field(vm, vm.global, "CSSStyleRule", ctor);
    accessor(vm, style, "selectorText", Some(|cx, t, _| rule_prop(cx, t, "selectorText")),
        Some(|cx, t, a| set_rule_prop(cx, t, "selectorText", arg(a, 0))));
    accessor(vm, style, "style", Some(|cx, t, _| rule_prop(cx, t, "style")),
        Some(|cx, t, a| set_rule_prop(cx, t, "style", arg(a, 0))));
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
            || crate::anim_extra::validate_extra_prop(&first.to_ascii_lowercase(), &value)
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
        if h.styles.elements.get(&a).is_some_and(|s| s.is_positioned() || s.box_style.establishes_abs_cb())
            || crate::cssom_runtime::has_preserve_3d_or_perspective(dom, a)
        {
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
        let Some(idx) = h.paint_tree.index_of(layout_id(n)) else { return Ok(JsValue::number(0.0)) };
        let node = &h.paint_tree.nodes[idx];
        let sticky = h.paint_tree.sticky_offset(idx);
        let origin = parent
            .filter(|&p| !h.page.dom.element_data(p).is_some_and(|e| e.is_html("body")))
            .and_then(|p| h.paint_tree.find(layout_id(p)))
            .map_or(Point::ZERO, |p| Point::new(p.padding_box.x, p.padding_box.y));
        let inline = node.style.box_style.display == Display::Inline;
        let border = node.style.box_style.border_width;
        let v = match key {
            "offsetLeft" => node.border_box.x + sticky.x - origin.x,
            "offsetTop" => node.border_box.y + sticky.y - origin.y,
            "clientLeft" if !inline => border.left,
            "clientTop" if !inline => border.top,
            _ => 0.0,
        };
        Ok(JsValue::number(f64::from(v).round()))
    })
}

/// The style of an element, cascaded on demand when the style pass skipped
/// it (inside `display: none`), from its nearest styled ancestor down.
pub(crate) fn element_style(h: &WebHost, n: NodeId) -> Option<ComputedStyle> {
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

/// `pseudo`: 0 the element, 1 `::before`, 2 `::after`, 4 `::first-line`, 5 `::first-letter`, 6 `::marker`, 7 `::placeholder`, 8 `::selection`.
fn style_for(h: &WebHost, n: NodeId, pseudo: u64) -> Option<ComputedStyle> {
    if pseudo == 9 {
        return crate::cssom_runtime::backdrop_computed_style(h, n);
    }
    let mut element = element_style(h, n)?;
    if pseudo == 0 {
        // CSS Position 4 §4.3: elements in the top layer with position: sticky compute to absolute.
        if element.box_style.position == Position::Sticky
            && (h.media.modal_dialogs.contains(&n) || h.media.open_popovers.contains(&n))
        {
            element.box_style.position = Position::Absolute;
        }
        return Some(element);
    }
    let which = crate::cssom_extra::pseudo_from_code(pseudo)?;
    if matches!(which, PseudoElement::FirstLine | PseudoElement::FirstLetter)
        && matches!(
            element.box_style.display,
            Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid
        )
    {
        return Some(ComputedStyle {
            inherited: element.inherited.clone(),
            box_style: Default::default(),
            custom_properties: element.custom_properties.clone(),
        });
    }
    let cached = match which {
        PseudoElement::Before => h.styles.before.get(&n),
        PseudoElement::After => h.styles.after.get(&n),
        PseudoElement::Marker => h.styles.marker.get(&n),
        _ => None,
    };
    if let Some(s) = cached {
        let mut style = s.clone();
        crate::cssom_extra::adjust_pseudo_display(which, &mut style);
        return Some(style);
    }
    let generated = with_engine(h, n, |e| e.compute_pseudo_style(DomElement::new(&h.page.dom, n), which, &element, h.media_ctx()));
    let mut style = generated.unwrap_or_else(|| ComputedStyle {
        inherited: element.inherited.clone(),
        box_style: Default::default(),
        custom_properties: element.custom_properties.clone(),
    });
    crate::cssom_extra::adjust_pseudo_display(which, &mut style);
    Some(style)
}

/// A `getComputedStyle` value: the id holds the element and, in bits 32..36,
/// the pseudo-element code.
pub(crate) fn computed_property(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    let lower;
    let key = if key.starts_with("--") { key } else { lower = key.to_ascii_lowercase(); &lower };
    with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::ComputedStyle)?;
        let (n, pseudo) = (node_of(id), (id >> 32) & 0xF);
        h.ensure_layout_for_js();
        if pseudo == 3 {
            return Ok(vm.new_string(""));
        }
        if !h.page.dom.is_connected(h.page.doc, n) {
            if let Some(v) = crate::cssom_extra::iframe_computed_property(h, n, pseudo, key) {
                return Ok(vm.new_string(&v));
            }
            return Ok(vm.new_string(""));
        }
        let Some(style) = style_for(h, n, pseudo) else { return Ok(vm.new_string("")) };
        let layout = if pseudo == 0 && style.box_style.display != Display::Contents {
            h.paint_tree.find(layout_id(n))
        } else { None };
        // CSSOM §4.4: `display: contents` generates no box; margin/padding % resolve as computed values.
        if style.box_style.display == Display::Contents {
            let side = |k: &str| match k { "top" => Some(0), "right" => Some(1), "bottom" => Some(2), "left" => Some(3), _ => None };
            if let Some(s) = key.strip_prefix("margin-").and_then(side) {
                if let makepad_web_css::LengthOrAuto::Length(makepad_web_css::LengthPercentage::Percent(p)) = style.box_style.margin.side(s) {
                    return Ok(vm.new_string(&format!("{p}%")));
                }
            } else if let Some(s) = key.strip_prefix("padding-").and_then(side) {
                if let makepad_web_css::LengthPercentage::Percent(p) = style.box_style.padding.side(s) {
                    return Ok(vm.new_string(&format!("{p}%")));
                }
            }
        }
        let cb = if pseudo == 0
            && style.box_style.position == Position::Sticky
            && matches!(key, "top" | "bottom" | "left" | "right" | "inset")
        {
            h.paint_tree
                .index_of(layout_id(n))
                .map_or(h.viewport, |idx| crate::cssom_runtime::sticky_scroll_cb(&h.paint_tree, idx, h.viewport))
        } else {
            layout
                .and_then(|l| l.parent.map(|p| (l, &h.paint_tree.nodes[p])))
                .map_or(h.viewport, |(l, parent)| grid_item_cb(l, parent))
        };
        let grid = layout.and_then(|l| l.grid_tracks.as_ref().map(|(c, r)| (c.as_slice(), r.as_slice())));
        if let Some(l) = layout {
            let parent = l.parent.map(|p| &h.paint_tree.nodes[p]);
            if let Some(m) = crate::cssom_runtime::used_auto_margin(&style, l, parent, h.viewport, key) {
                return Ok(vm.new_string(&m));
            }
        }
        if let Some(l) = layout.filter(|_| !matches!(style.box_style.display, Display::Inline | Display::Contents)) {
            let pad = match key {
                "padding-top" => Some((l.content_box.y - l.padding_box.y).max(0.0)),
                "padding-right" => Some((l.padding_box.right() - l.content_box.right()).max(0.0)),
                "padding-bottom" => Some((l.padding_box.bottom() - l.content_box.bottom()).max(0.0)),
                "padding-left" => Some((l.content_box.x - l.padding_box.x).max(0.0)),
                _ => None,
            };
            if let Some(p) = pad {
                return Ok(vm.new_string(&format_css_px(p)));
            }
        }
        let mut v = serialize_computed_property_with_grid(&style, layout.map(|l| l.border_box), layout.map(|l| l.content_box), cb, grid, key);
        if key == "transform" && (v.starts_with("matrix(") || v.starts_with("matrix3d(")) {
            v = crate::cssom_runtime::format_transform_matrix(&v);
        } else if v.is_empty() && key == "flood-opacity" {
            v = crate::cssom_runtime::computed_flood_opacity(&h.page.dom, n);
        } else if v.contains("url(\"") {
            v = crate::cssom_runtime::resolve_computed_urls(key, &v, &h.page.base);
        }
        Ok(vm.new_string(&v))
    })
}

pub(crate) fn format_css_px(v: f32) -> String {
    let v = if v.abs() < 1e-4 { 0.0 } else { v };
    if (v - v.round()).abs() < 1e-4 {
        format!("{}px", v.round() as i64)
    } else {
        let s = format!("{v:.6}");
        format!("{}px", s.trim_end_matches('0').trim_end_matches('.'))
    }
}

fn grid_item_cb(l: &makepad_web_layout::PaintNode, parent: &makepad_web_layout::PaintNode) -> Size {
    let pr = parent.content_box;
    let fallback = Size::new(pr.width, pr.height);
    if matches!(l.style.box_style.position, Position::Absolute | Position::Fixed) {
        return fallback;
    }
    let Some((cols, rows)) = parent.grid_tracks.as_ref() else {
        return fallback;
    };
    let col_gap = parent.style.box_style.column_gap.resolve(pr.width).max(0.0);
    let row_gap = parent.style.box_style.row_gap.resolve(pr.height).max(0.0);
    let area_axis = |tracks: &[f32], gap: f32, origin: f32, start: f32, end: f32| -> Option<f32> {
        if tracks.is_empty() { return None; }
        let mut ranges = Vec::with_capacity(tracks.len());
        let mut cursor = origin;
        for (i, &sz) in tracks.iter().enumerate() {
            if i > 0 { cursor += gap; }
            ranges.push((cursor, cursor + sz));
            cursor += sz;
        }
        let eps = 0.5;
        let first = ranges.iter().position(|&(_, te)| start < te - eps)
            .or_else(|| ranges.iter().position(|&(_, te)| start <= te + eps))
            .unwrap_or(ranges.len() - 1);
        let last = ranges.iter().rposition(|&(ts, _)| end > ts + eps)
            .unwrap_or(first)
            .max(first);
        Some((ranges[last].1 - ranges[first].0).max(0.0))
    };
    let w = area_axis(cols, col_gap, pr.x, l.border_box.x, l.border_box.right()).unwrap_or(pr.width);
    let h = area_axis(rows, row_gap, pr.y, l.border_box.y, l.border_box.bottom()).unwrap_or(pr.height);
    Size::new(w, h)
}

#[derive(Clone, Copy)]
pub(crate) enum SheetOwner { Element(NodeId), Constructed(u64) }

/// Where a style declaration's text lives.
#[derive(Clone)]
pub(crate) enum DeclOwner {
    Inline(NodeId),
    Rule(SheetOwner, Vec<usize>),
}

/// The declaration text behind an `el.style` or a `CSSStyleRule.style`.
pub(crate) fn decl_text(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<(DeclOwner, String)> {
    if h.try_id(vm, t, HostClass::CssStyleRule).is_some_and(|id| id & RULE_STYLE != 0) {
        let target = h.unwrap_proxy_target(vm, t, HostClass::CssStyleRule);
        let (n, path) = rule_location(vm, h, internal(vm, target, 0))?;
        let body = rule_at(&sheet_rules(h, n), &path).and_then(|r| r.body.clone()).unwrap_or_default();
        return Ok((DeclOwner::Rule(n, path), body));
    }
    let n = h.node(vm, t, HostClass::CssStyleDecl)?;
    Ok((DeclOwner::Inline(n), h.page.dom.get_attr(n, "style").unwrap_or("").to_owned()))
}

pub(crate) fn write_decl_text(h: &mut WebHost, owner: DeclOwner, text: &str) {
    match owner {
        DeclOwner::Inline(n) => crate::custom_elements_js::set_attr(h, n, "style", Some(text)),
        DeclOwner::Rule(n, path) => {
            let mut rules = sheet_rules(h, n);
            if edit_rule(&mut rules, &path, &mut |r| r.body = Some(text.to_owned())).is_some() {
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

pub(crate) fn top_rules(css: &str) -> Vec<TopRule> {
    cssom_rules(css, RuleContext::Sheet, false)
}

fn sheet_rules(h: &WebHost, owner: SheetOwner) -> Vec<TopRule> {
    match owner {
        SheetOwner::Element(n) => top_rules(&crate::scripts::child_text_content(&h.page.dom, n)),
        SheetOwner::Constructed(id) => h.shadow.sheets.get(&id).map_or_else(Vec::new, |s| cssom_rules(&s.raw_css, RuleContext::Sheet, true)),
    }
}

// Each wrapper retains its immediate parent. Indices along that chain address
// nested rules and their live style declarations without a fixed nesting limit.
fn rule_location(vm: &mut Vm, h: &WebHost, mut t: JsValue) -> JsResult<(SheetOwner, Vec<usize>)> {
    let mut path = Vec::new();
    while let Some(id) = h.try_id(vm, t, HostClass::CssStyleRule) {
        path.push(rule_index(id));
        t = internal(vm, t, 0);
    }
    path.reverse();
    let owner = match h.try_id(vm, t, HostClass::ConstructedStyleSheet) {
        Some(id) => SheetOwner::Constructed(id),
        None => SheetOwner::Element(h.node(vm, t, HostClass::CssStyleSheet)?),
    };
    Ok((owner, path))
}

fn rule_at<'a>(rules: &'a [TopRule], path: &[usize]) -> Option<&'a TopRule> {
    let (first, rest) = path.split_first()?;
    let mut rule = rules.get(*first)?;
    for &i in rest { rule = rule.children.get(i)?; }
    Some(rule)
}

fn children<'a>(rules: &'a [TopRule], path: &[usize]) -> &'a [TopRule] {
    if path.is_empty() { rules } else { rule_at(rules, path).map_or(&[], |r| &r.children) }
}

fn edit_rule(rules: &mut [TopRule], path: &[usize], edit: &mut impl FnMut(&mut TopRule)) -> Option<()> {
    let (&first, rest) = path.split_first()?;
    let rule = rules.get_mut(first)?;
    if rest.is_empty() { edit(rule); } else { edit_rule(&mut rule.children, rest, edit)?; }
    rule.refresh();
    Some(())
}

/// Replaces the text of `<style>` `n` with `rules`. The old text nodes are
/// detached (reaped later like any detached node) so wrappers stay valid.
fn write_sheet(h: &mut WebHost, owner: SheetOwner, rules: &[TopRule]) {
    let css = rules.iter().map(|r| r.text.as_str()).collect::<Vec<_>>().join("\n");
    let n = match owner {
        SheetOwner::Element(n) => n,
        SheetOwner::Constructed(id) => {
            let Some(sheet) = h.shadow.sheets.get_mut(&id) else { return };
            let mut parsed = makepad_web_css::parse_stylesheet(&css);
            if let Some(base) = &sheet.base_url {
                parsed.rebase_urls(&mut |url| makepad_web_net::Url::parse_with_base(url, base).ok().map(|u| u.to_string()));
            }
            h.page.traits.scan(&css);
            sheet.parsed = parsed;
            sheet.raw_css = css;
            h.dirty.engine |= h.shadow.document_adopted.iter().any(|&(_, i)| i == id);
            for (root, adopted) in &h.shadow.shadow_adopted {
                if adopted.iter().any(|&(_, i)| i == id) {
                    h.shadow.shadow_engines.remove(root);
                    h.shadow.engines_dirty = true;
                }
            }
            return;
        }
    };
    while let Some(child) = h.page.dom.first_child(n) {
        crate::dom_bindings::detach(h, child);
    }
    let dom = &mut h.page.dom;
    let text = dom.create_text(&css);
    let _ = dom.append_child(n, text);
}

fn sheet_obj(vm: &mut Vm, h: &mut WebHost, n: NodeId) -> JsValue {
    if let Some(&obj) = h.sheet_to_obj.get(&n) {
        return JsValue::from_obj(obj);
    }
    install_rule_interfaces(vm, h);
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

/// The sheet's one rule list (kept in its `internal[1]`), its indices
/// brought up to date with the sheet's rules.
fn rule_list(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        install_rule_interfaces(vm, h);
        let (n, path) = rule_location(vm, h, t)?;
        let list = match internal(vm, t, 1).as_obj() {
            Some(list) => list,
            None => {
                let list = h.alloc(vm, HostClass::CssRuleList, 0, vec![t]).as_obj().expect("rule list");
                if let ObjectKind::Host { internal, .. } = &mut vm.heap.obj_mut(t.as_obj().expect("sheet")).kind {
                    if internal.is_empty() { internal.push(JsValue::NULL); }
                    internal.push(JsValue::from_obj(list));
                }
                list
            }
        };
        sync_rule_list(vm, h, t, children(&sheet_rules(h, n), &path));
        Ok(JsValue::from_obj(list))
    })
}

/// Preserve the identity of wrappers after an insertion or deletion. A style
/// declaration retains its rule, so it follows the rule when its index changes.
fn shift_rule_list(vm: &mut Vm, container: JsValue, index: usize, len: usize, insert: bool) {
    let Some(list) = internal(vm, container, 1).as_obj() else { return };
    let move_rule = |vm: &mut Vm, from: usize, to: Option<usize>| {
        let Some(key) = Atom::from_index(from as u32) else { return };
        let Some((makepad_js::object::SlotValue::Data(rule), flags)) = vm.get_own(list, key) else { return };
        vm.delete_own(list, key);
        if let Some(obj) = rule.as_obj() {
            if let ObjectKind::Host { data_id, .. } = &mut vm.heap.obj_mut(obj).kind {
                *data_id = (to.unwrap_or(i32::MAX as usize) as u64) << 32;
            }
        }
        if let Some(key) = to.and_then(|i| Atom::from_index(i as u32)) {
            vm.define_value(list, key, rule, flags);
        }
    };
    if insert {
        for from in (index..len).rev() { move_rule(vm, from, Some(from + 1)); }
    } else {
        move_rule(vm, index, None);
        for from in index + 1..len { move_rule(vm, from, Some(from - 1)); }
    }
}

/// Defines the indices of `sheet`'s rule list, if it has one, up to its rule
/// count and deletes those past it, so a held `cssRules` follows edits.
fn sync_rule_list(vm: &mut Vm, h: &WebHost, sheet: JsValue, rules: &[TopRule]) {
    let Some(list) = internal(vm, sheet, 1).as_obj() else { return };
    let count = rules.len() as u32;
    for i in 0.. {
        let Some(key) = Atom::from_index(i) else { break };
        let present = vm.own_flags(list, key).is_some();
        if i < count {
            let proto = h.protos[rules[i as usize].kind.interface()];
            if present && vm.get_own(list, key).is_some_and(|(slot, _)| {
                matches!(slot, makepad_js::object::SlotValue::Data(v) if v.as_obj().is_some_and(|o| vm.object_proto(o) == Some(proto)))
            }) { continue; }
            let id = u64::from(i) << 32;
            let rule = h.alloc_with_proto(vm, HostClass::CssStyleRule, proto, id, vec![sheet]);
            vm.define_value(list, key, rule, PropFlags(PropFlags::ENUMERABLE | PropFlags::CONFIGURABLE));
        } else if i >= count && !(present && vm.delete_own(list, key)) {
            break;
        }
    }
}

fn rule_prop(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::CssStyleRule)?;
        let (n, path) = rule_location(vm, h, t)?;
        let rules = sheet_rules(h, n);
        let Some(rule) = rule_at(&rules, &path) else { return Ok(JsValue::NULL) };
        let strings = |vm: &mut Vm, v: &[String]| {
            let items = v.iter().map(|s| vm.new_string(s)).collect();
            JsValue::from_obj(vm.new_array(items))
        };
        Ok(match key {
            "parentRule" => if path.len() > 1 { internal(vm, t, 0) } else { JsValue::NULL },
            "parentStyleSheet" => {
                let mut sheet = t;
                for _ in &path { sheet = internal(vm, sheet, 0); }
                sheet
            }
            "start" | "end" => match &rule.kind {
                RuleKind::Scope { start, end } => (if key == "start" { start } else { end }).as_ref()
                    .map_or(JsValue::NULL, |s| vm.new_string(s)),
                _ => JsValue::NULL,
            },
            "name" => match &rule.kind { RuleKind::LayerBlock(s) => vm.new_string(s), _ => JsValue::NULL },
            "nameList" => match &rule.kind { RuleKind::LayerStatement(v) => strings(vm, v), _ => JsValue::NULL },
            "layerName" => match &rule.kind {
                RuleKind::Import { layer: Some(s), .. } => vm.new_string(s), _ => JsValue::NULL,
            },
            "media" => match &rule.kind { RuleKind::Import { media, .. } => strings(vm, media), _ => JsValue::NULL },
            "style" => {
                let style = h.protos["CSSStyleDeclaration"];
                let target = h.alloc_with_proto(vm, HostClass::CssStyleRule, style, id | RULE_STYLE, vec![t]);
                vm.temp_roots.push(target);
                vm.has_proxies = true;
                let proxy = vm.alloc_object(None, ObjectKind::Proxy {
                    target: target.as_obj(),
                    handler: Some(h.intrinsics.unwrap().style_handler),
                    callable: false,
                    constructable: false,
                });
                vm.temp_roots.pop();
                JsValue::from_obj(proxy)
            }
            "type" => JsValue::number(match rule.kind {
                RuleKind::Style => 1., RuleKind::Import { .. } => 3., RuleKind::Media => 4.,
                RuleKind::FontFace => 5., RuleKind::Supports => 12., _ => 0.,
            }),
            "selectorText" => vm.new_string(&rule.prelude),
            _ => vm.new_string(&rule.text),
        })
    })
}

fn set_rule_prop(cx: &mut JsContext, t: JsValue, key: &str, v: JsValue) -> JsResult<JsValue> {
    let val = cx.to_string(v)?.to_string();
    let result = with_host(cx, |vm, h| {
        let (n, path) = rule_location(vm, h, t)?;
        if key == "style" {
            write_decl_text(h, DeclOwner::Rule(n, path), &val);
        } else if let Some((_, parent)) = path.split_last() {
            let mut rules = sheet_rules(h, n);
            let ctx = rule_at(&rules, parent).map_or(RuleContext::Sheet, |r| r.child_context);
            if let Some(selector) = cssom_selector(&tokenize(val.trim()), ctx) {
                if edit_rule(&mut rules, &path, &mut |r| r.prelude.clone_from(&selector)).is_some() {
                    write_sheet(h, n, &rules);
                }
            }
        }
        Ok(JsValue::UNDEFINED)
    })?;
    crate::observers_js::mutated(cx, result)
}

fn insert_rule(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let text = cx.to_string(arg(a, 0))?;
    let index = if a.len() > 1 { cx.to_uint32(a[1])? as usize } else { 0 };
    let result = with_host(cx, |vm, h| {
        let (n, path) = rule_location(vm, h, t)?;
        let mut rules = sheet_rules(h, n);
        let ctx = rule_at(&rules, &path).map_or(RuleContext::Sheet, |r| r.child_context);
        let mut added = cssom_rules(&text, ctx, matches!(n, SheetOwner::Constructed(_)));
        if added.len() != 1 { return Err(h.dom_exception(vm, "SyntaxError", "Expected one valid rule")); }
        if matches!(n, SheetOwner::Constructed(_)) && matches!(added[0].kind, RuleKind::Import { .. }) {
            return Err(h.dom_exception(vm, "SyntaxError", "Constructed sheets cannot import rules"));
        }
        let siblings = children(&rules, &path);
        if index > siblings.len() { return Err(h.dom_exception(vm, "IndexSizeError", "Rule index out of range")); }
        let pre_import = |r: &TopRule| matches!(r.kind, RuleKind::Import { .. } | RuleKind::LayerStatement(_));
        if matches!(added[0].kind, RuleKind::Import { .. }) && !siblings[..index].iter().all(pre_import)
            || !pre_import(&added[0]) && siblings[index..].iter().any(|r| matches!(r.kind, RuleKind::Import { .. })) {
            return Err(h.dom_exception(vm, "HierarchyRequestError", "Imports must precede style rules"));
        }
        shift_rule_list(vm, t, index, siblings.len(), true);
        if path.is_empty() { rules.insert(index, added.remove(0)); }
        else { edit_rule(&mut rules, &path, &mut |r| r.children.insert(index, added.remove(0))); }
        write_sheet(h, n, &rules);
        sync_rule_list(vm, h, t, children(&rules, &path));
        Ok(JsValue::number(index as f64))
    })?;
    crate::observers_js::mutated(cx, result)
}

fn delete_rule(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let index = cx.to_uint32(arg(a, 0))? as usize;
    let result = with_host(cx, |vm, h| {
        let (n, path) = rule_location(vm, h, t)?;
        let mut rules = sheet_rules(h, n);
        if index >= children(&rules, &path).len() {
            return Err(h.dom_exception(vm, "IndexSizeError", "Rule index out of range"));
        }
        shift_rule_list(vm, t, index, children(&rules, &path).len(), false);
        if path.is_empty() { rules.remove(index); }
        else { edit_rule(&mut rules, &path, &mut |r| { r.children.remove(index); }); }
        write_sheet(h, n, &rules);
        sync_rule_list(vm, h, t, children(&rules, &path));
        Ok(JsValue::UNDEFINED)
    })?;
    crate::observers_js::mutated(cx, result)
}
