#![forbid(unsafe_code)]
//! CSSOM bindings: `window.CSS`, the CSSOM View offset geometry, the
//! camelCase property accessors of style declarations, `getComputedStyle`
//! values and `document.styleSheets` / `HTMLStyleElement.sheet`.
//!
//! An element-backed `CSSStyleSheet` reads the
//! text of its `<style>` element, and `insertRule` / `deleteRule` write the
//! text back, so the cascade sees edits through the usual DOM reconcile.
//! Every sheet keeps its element's wrapper (and each rule list, rule and
//! rule style keeps its sheet) in `internal`, so the GC keeps a detached
//! `<style>` alive while script can still reach it.
//!
//! Cost: a property access is one inline style parse; a rule access is one
//! tokenize of the sheet text. `getComputedStyle` on an unstyled element
//! (inside `display: none`) cascades its ancestor chain once per read.
#[path = "cssom_resolved.rs"]
mod resolved;
#[path = "typed_om.rs"] pub(crate) mod typed_om;
#[path = "cssom_at_rules.rs"] mod at_rules;
#[cfg(test)]
#[path = "b2d_tests.rs"]
mod b2d_tests;
pub(crate) use sheets::media_queries;
pub(crate) use resolved::{computed_property, element_style, format_css_px, named_pseudo_style, pseudo_style, svg_reference_box, svg_viewport, trimmed_margin, used_grid, with_engine};
use crate::js_host::{accessor, arg, field, internal, method, own, node_receiver, node_parts, with_dom_node, host_parts, with_host, HostClass, WebHost};
use crate::paint_worklet_css::{cssom_rules, parse_inline_style, spell, unspelled};
use crate::tree_build::layout_id;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::object::SlotValue;
use makepad_js::{Atom, JsContext, JsValue, NativeCallback, ObjId, PropFlags};
pub(crate) use makepad_web_css::parser::CssomRule as TopRule;
use makepad_web_css::parser::{RuleContext, RuleKind};
use makepad_web_css::tokenizer::{block_end, serialize, Token};
use makepad_web_css::{
    css_escape, declared_longhands, eval_supports_str, tokenize, validate_declaration, Display, LogicalProp,
    Position, PropertyRule, RegisterError, CSS_PROP_TABLE,
};
use makepad_web_dom::NodeId;
use makepad_web_layout::PaintContent;
use makepad_web_types::Point;
use std::num::NonZeroU32;

/// Marks a rule style declaration. Rule wrappers retain their parent and sibling index.
const RULE_STYLE: u64 = 1 << 63;

/// `internal` slots of a sheet or rule wrapper, after its parent in slot 0: its `cssRules`
/// list and its `style` declaration.
const LIST_SLOT: usize = 1;
const STYLE_SLOT: usize = 2;
/// On a top-level rule of a constructed sheet: the sheet's text generation it was made for.
const GENERATION_SLOT: usize = 3;

/// The generation of a constructed sheet's text (`replace` and `replaceSync` start a new
/// one), `None` for anything else.
fn sheet_generation(vm: &Vm, h: &WebHost, sheet: JsValue) -> Option<f64> {
    let id = h.try_id(vm, sheet, HostClass::ConstructedStyleSheet)?;
    h.shadow.sheets.get(&id).map(|s| s.generation as f64)
}

/// A live rule retains its sheet. An old generation of a replaced sheet loses it.
fn parent_sheet(vm: &mut Vm, h: &WebHost, mut rule: JsValue) -> JsValue {
    while h.try_id(vm, rule, HostClass::CssStyleRule).is_some() {
        let parent = internal(vm, rule, 0);
        if let Some(generation) = sheet_generation(vm, h, parent) {
            if internal(vm, rule, GENERATION_SLOT).as_number() != Some(generation) { return JsValue::NULL; }
        }
        rule = parent;
    }
    rule
}

fn set_internal(vm: &mut Vm, t: JsValue, slot: usize, value: JsValue) {
    if let Some(slots) = vm.host_internal_mut(t.as_obj().expect("host object")) {
        if slots.len() <= slot { slots.resize(slot + 1, JsValue::NULL); }
        slots[slot] = value;
    }
}

pub(crate) fn node_of(id: u64) -> NodeId {
    NodeId(NonZeroU32::new(id as u32).expect("DOM node id"))
}

fn rule_index(id: u64) -> usize {
    ((id & !RULE_STYLE) >> 32) as usize
}

/// The logical border longhands, which `CSS_PROP_TABLE` leaves out.
const LOGICAL_BORDERS: [(&str, &str); 12] = [
    ("borderBlockStartWidth", "border-block-start-width"), ("borderBlockStartStyle", "border-block-start-style"),
    ("borderBlockStartColor", "border-block-start-color"), ("borderBlockEndWidth", "border-block-end-width"),
    ("borderBlockEndStyle", "border-block-end-style"), ("borderBlockEndColor", "border-block-end-color"),
    ("borderInlineStartWidth", "border-inline-start-width"), ("borderInlineStartStyle", "border-inline-start-style"),
    ("borderInlineStartColor", "border-inline-start-color"), ("borderInlineEndWidth", "border-inline-end-width"),
    ("borderInlineEndStyle", "border-inline-end-style"), ("borderInlineEndColor", "border-inline-end-color"),
];

/// The attribute and property names of row `i`: the engine's table, then the logical borders.
fn property_row(i: usize) -> Option<&'static (&'static str, &'static str)> {
    CSS_PROP_TABLE.get(i).or_else(|| LOGICAL_BORDERS.get(i.checked_sub(CSS_PROP_TABLE.len())?))
}

fn decl_get<const I: usize>(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    match property_row(I) {
        Some((_, name)) => crate::elem_bindings::css(cx, t, name, None, "get", ""),
        None => Ok(JsValue::UNDEFINED),
    }
}

fn decl_set<const I: usize>(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let Some((_, name)) = property_row(I) else { return Ok(JsValue::UNDEFINED) };
    let value = cx.to_string(arg(a, 0))?;
    crate::elem_bindings::css(cx, t, name, Some(&value), "set", "")
}

fn computed_get<const I: usize>(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    match property_row(I) {
        Some((_, name)) => computed_property(cx, t, name),
        None => Ok(JsValue::UNDEFINED),
    }
}

/// One callback per [`property_row`], so each accessor knows its property.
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
            241 242 243 244 245 246 247 248 249 250 251 252 253 254 255 256 257 258 259 260 261 262 263 264 265 266 267
            268 269 270 271 272 273 274 275 276 277 278 279)
    };
    (@ $f:ident; $($i:literal)*) => { [$($f::<$i> as NativeCallback),*] };
}
const ROWS: usize = 280;
const _: () = assert!(CSS_PROP_TABLE.len() + LOGICAL_BORDERS.len() <= ROWS, "grow per_row! with CSS_PROP_TABLE");
static DECL_GET: [NativeCallback; ROWS] = per_row!(decl_get);
static DECL_SET: [NativeCallback; ROWS] = per_row!(decl_set);
static COMPUTED_GET: [NativeCallback; ROWS] = per_row!(computed_get);

/// Whether `n` is in the flat tree of a rendered document (CSSOM `getComputedStyle()`): a
/// frame's document only while its `<iframe>` is displayed.
pub(crate) fn is_rendered_tree(h: &WebHost, n: NodeId) -> bool {
    let dom = &h.page.dom;
    let mut at = n;
    while let Some(parent) = crate::relayout_local::flat_tree_parent(dom, &h.shadow, at) {
        // A shadow host's unslotted child is outside the flat tree.
        if dom.shadow_root(parent).is_some() && dom.parent(at) == Some(parent) && dom.shadow_host(at) != Some(parent) {
            return false;
        }
        at = parent;
    }
    if at == h.page.doc { return true; }
    let Some(&iframe) = h.frames.by_doc.get(&at) else { return false };
    if h.frames.popups.contains_key(&iframe) { return true; }
    is_rendered_tree(h, iframe) && element_style(h, iframe).is_some_and(|s| s.box_style.display != Display::None)
}

/// CSSOM §6.7. Indexed longhands precede the custom properties in code point order.
/// With no index, return the length. An invalid pseudo-element or a node outside
/// the rendered tree lists nothing.
pub(crate) fn computed_entry(cx: &mut JsContext, t: JsValue, index: Option<usize>) -> JsResult<Option<JsValue>> {
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm, t, HostClass::ComputedStyle)?;
    let pseudo = id >> 32;
    let n = node_of(id);
    if pseudo == 3 || !is_rendered_tree(h, n) {
        return Ok(None);
    }
    let names = resolved::computed_names();
    if let Some(name) = index.and_then(|i| names.get(i)) {
        return Ok(Some(vm.new_string(name)));
    }
    let custom = if !h.is_in_active_doc(n) {
        None
    } else if h.page.dom.composed_root(n) == h.page.doc {
        h.prepare_style_only();
        resolved::custom_properties(h, n, pseudo)
    } else {
        h.ensure_layout_for_js();
        h.holder_styles(n).filter(|_| pseudo == 0).and_then(|s| s.elements.get(&n))
            .map(|s| s.custom_properties.clone())
    };
    let Some(i) = index else {
        // keys() excludes the private names of mixins.
        let count = custom.map_or(0, |p| p.keys().count());
        return Ok(Some(JsValue::number((names.len() + count) as f64)));
    };
    let Some(custom) = custom else { return Ok(None) };
    let i = i - names.len();
    let mut keys: Vec<_> = custom.keys().collect();
    if i >= keys.len() { return Ok(None); }
    Ok(Some(vm.new_string(keys.select_nth_unstable(i).1)))
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let css = vm.new_object();
    method(vm, css, "supports", 1, supports);
    method(vm, css, "registerProperty", 1, register_property);
    vm.define_tag(css, "CSS");
    method(vm, css, "escape", 1, |cx, _, a| {
        if a.is_empty() { return Err(cx.vm.type_error("CSS.escape requires 1 argument")); }
        let ident = cx.to_string(arg(a, 0))?;
        Ok(cx.vm.new_string(&css_escape(&ident)))
    });
    let key = vm.atoms.intern("CSS");
    vm.define_value(vm.global, key, JsValue::from_obj(css), PropFlags::HIDDEN);
    crate::cssom_extra::install_get_computed_style(vm);
    let el = h.bootstrap_root_proto("Element");
    typed_om::install_typed_om(vm, h, el);
    let html = h.bootstrap_root_proto("HTMLElement");
    accessor(vm, html, "offsetParent", Some(|cx, t, _| geometry(cx, t, "offsetParent")), None);
    accessor(vm, html, "offsetLeft", Some(|cx, t, _| geometry(cx, t, "offsetLeft")), None);
    accessor(vm, html, "offsetTop", Some(|cx, t, _| geometry(cx, t, "offsetTop")), None);
    // `offsetWidth` and `offsetHeight` belong to `HTMLElement`, not to every element.
    for name in ["offsetWidth", "offsetHeight"] {
        let key = vm.atoms.intern(name);
        if let Some((SlotValue::Accessor { get: Some(get), .. }, _)) = vm.get_own(el, key) {
            vm.delete_own(el, key);
            vm.define_accessor(html, key, get, true, PropFlags(PropFlags::ENUMERABLE | PropFlags::CONFIGURABLE));
        }
    }
    accessor(vm, el, "currentCSSZoom", Some(|cx, t, _| with_dom_node(cx, t, |_, h, n| {
        h.ensure_layout_for_js();
        let connected = h.is_in_active_doc(n);
        let zoom = element_style(h, n).filter(|s| connected && s.box_style.display != Display::None)
            .map_or(1.0, |s| s.inherited.effective_zoom());
        Ok(JsValue::number(zoom))
    })), None);
    let image = h.bootstrap_root_proto("HTMLImageElement");
    accessor(vm, image, "x", Some(|cx, t, _| geometry(cx, t, "x")), None);
    accessor(vm, image, "y", Some(|cx, t, _| geometry(cx, t, "y")), None);
    accessor(vm, el, "clientLeft", Some(|cx, t, _| geometry(cx, t, "clientLeft")), None);
    accessor(vm, el, "clientTop", Some(|cx, t, _| geometry(cx, t, "clientTop")), None);
    let (decl, computed) = (h.bootstrap_root_proto("CSSStyleDeclaration"), h.bootstrap_root_proto("ComputedCSSStyleDeclaration"));
    for (i, (camel, name)) in (0..).map_while(property_row).enumerate() {
        let keys = [Some(*camel), (camel != name).then_some(*name),
            (*name == "overflow-wrap").then_some("wordWrap"), (*name == "overflow-wrap").then_some("word-wrap")];
        for key in keys.into_iter().flatten() {
            accessor(vm, decl, key, Some(DECL_GET[i]), Some(DECL_SET[i]));
            accessor(vm, computed, key, Some(COMPUTED_GET[i]), Some(readonly));
        }
    }
    method(vm, decl, "setProperty", 2, |cx, t, a| at_rules::set_property(cx, t, a, false));
    accessor(vm, computed, "cssText", Some(|cx, _, _| Ok(cx.vm.new_string(""))), Some(readonly));
    accessor(vm, computed, "length", Some(|cx, t, _| {
        Ok(computed_entry(cx, t, None)?.unwrap_or(JsValue::number(0.0)))
    }), None);
    method(vm, computed, "getPropertyValue", 1, |cx, t, a| {
        crate::dom_bindings::require_args(cx, a, 1)?;
        let name = cx.to_string(arg(a, 0))?;
        computed_property(cx, t, &name)
    });
    method(vm, computed, "getPropertyPriority", 1, |cx, _, a| {
        crate::dom_bindings::require_args(cx, a, 1)?;
        Ok(cx.vm.new_string(""))
    });
    method(vm, computed, "setProperty", 2, |cx, t, a| {
        crate::dom_bindings::require_args(cx, a, 2)?;
        readonly(cx, t, a)
    });
    method(vm, computed, "removeProperty", 1, |cx, t, a| {
        crate::dom_bindings::require_args(cx, a, 1)?;
        readonly(cx, t, a)
    });
    method(vm, computed, "item", 1, |cx, t, a| {
        crate::dom_bindings::require_args(cx, a, 1)?;
        let i = cx.to_number(arg(a, 0))?;
        if !(i >= 0.0) { return Ok(cx.vm.new_string("")); }
        Ok(computed_entry(cx, t, Some(i as usize))?.unwrap_or_else(|| cx.vm.new_string("")))
    });
    vm.define_value(computed, Atom::SYM_ITERATOR, JsValue::from_obj(vm.realm.array_values), PropFlags::HIDDEN);
    accessor(vm, decl, "length", Some(|cx, t, _| declared(cx, t, None)), None);
    vm.define_value(decl, Atom::SYM_ITERATOR, JsValue::from_obj(vm.realm.array_values), PropFlags::HIDDEN);
    for proto in [decl, computed] {
        accessor(vm, proto, "parentRule", Some(parent_rule), None);
    }
    method(vm, decl, "item", 1, |cx, t, a| {
        crate::dom_bindings::require_args(cx, a, 1)?;
        let i = cx.to_number(arg(a, 0))?;
        declared(cx, t, Some(i))
    });
    method(vm, decl, "getPropertyValue", 1, |cx, t, a| style_property_op(cx, t, a, "get"));
    method(vm, decl, "getPropertyPriority", 1, |cx, t, a| style_property_op(cx, t, a, "priority"));
    method(vm, decl, "removeProperty", 1, |cx, t, a| style_property_op(cx, t, a, "remove"));
    for proto in [h.bootstrap_root_proto("Document"), h.bootstrap_root_proto("ShadowRoot")] {
        accessor(vm, proto, "styleSheets", Some(style_sheets), None);
    }
    for name in ["HTMLStyleElement", "SVGStyleElement"] {
        accessor(vm, h.bootstrap_root_proto(name), "sheet", Some(|cx, t, _| with_dom_node(cx, t, |vm, h, n| {
            Ok(if in_any_document(&h.page.dom, n) { sheet_obj(vm, h, n) } else { JsValue::NULL })
        })), None);
    }
    // No `xml-stylesheet` processing instruction is applied, so none has a sheet.
    accessor(vm, h.bootstrap_root_proto("ProcessingInstruction"), "sheet", Some(|cx, t, _| with_host(cx, |vm, h| {
        h.node(vm, t, HostClass::Node)?;
        Ok(JsValue::NULL)
    })), None);
    // HTML §4.2.6: `<style>.disabled` is its sheet's flag, inert while there is no sheet.
    accessor(vm, h.bootstrap_root_proto("HTMLStyleElement"), "disabled", Some(|cx, t, _| with_dom_node(cx, t, |_, h, n| {
        Ok(JsValue::from_bool(in_any_document(&h.page.dom, n) && h.sheet_off(n)))
    })), Some(|cx, t, a| {
        let n = node_receiver(cx, t)?;
        if with_host(cx, |_, h| Ok(!in_any_document(&h.page.dom, n)))? { return Ok(JsValue::UNDEFINED); }
        let sheet = with_host(cx, |vm, h| Ok(sheet_obj(vm, h, n)))?;
        let key = cx.vm.atoms.intern("disabled");
        cx.set_v(sheet, key, arg(a, 0))?;
        Ok(JsValue::UNDEFINED)
    }));
    accessor(vm, h.bootstrap_root_proto("HTMLLinkElement"), "sheet", Some(|cx, t, _| with_dom_node(cx, t, |vm, h, n| {
        let ok = in_any_document(&h.page.dom, n) && h.page.dom.element_data(n).is_some_and(is_stylesheet_link);
        Ok(if ok { sheet_obj(vm, h, n) } else { JsValue::NULL })
    })), None);
    let sheet = h.bootstrap_root_proto("CSSStyleSheet");
    accessor(vm, sheet, "cssRules", Some(rule_list), None);
    accessor(vm, sheet, "rules", Some(rule_list), None);
    // CSSOM §6.1: a removed sheet's owner node is null.
    accessor(vm, sheet, "ownerNode", Some(|cx, t, _| with_host(cx, |vm, h| {
        if h.try_id(vm, t, HostClass::ConstructedStyleSheet).is_some() { return Ok(JsValue::NULL); }
        let n = node_of(h.receiver_id(vm, t, HostClass::CssStyleSheet)?);
        let dom = &h.page.dom;
        let owns = in_any_document(dom, n)
            && dom.element_data(n).is_some_and(|e| !e.is_html("link") || is_stylesheet_link(e));
        Ok(if owns { internal(vm, t, 0) } else { JsValue::NULL })
    })), None);
    sheets::install(vm, h);
    method(vm, sheet, "insertRule", 1, insert_rule);
    method(vm, sheet, "deleteRule", 1, delete_rule);
    // CSSOM §6.1.2.1 legacy members: `addRule` inserts `selector { block }` (at the end by
    // default) and answers -1; `removeRule` deletes the first rule by default.
    method(vm, sheet, "addRule", 0, |cx, t, a| {
        let selector = cx.to_string(arg(a, 0))?.to_string();
        let block = cx.to_string(arg(a, 1))?.to_string();
        let text = if block.is_empty() { format!("{selector} {{ }}") } else { format!("{selector} {{ {block} }}") };
        let index = match a.get(2) {
            Some(&i) if !i.is_undefined() => i,
            _ => { let rules = crate::js_host::prop(cx, t, "cssRules")?; JsValue::number(cx.length_of(rules)? as f64) }
        };
        let text = cx.vm.new_string(&text);
        insert_rule(cx, t, &[text, index])?;
        Ok(JsValue::number(-1.))
    });
    method(vm, sheet, "removeRule", 0, |cx, t, a| delete_rule(cx, t, &[a.first().copied().unwrap_or(JsValue::number(0.))]));
    install_style_sheet_list(vm, h);
    split_style_declaration(vm, h);
    install_css_rule(vm, h);
    install_rule_interfaces(vm, h);
    let list = h.bootstrap_root_proto("CSSRuleList");
    // CSSOM §6.4.1: `CSSRuleList` is an indexed, iterable list.
    vm.define_value(list, Atom::SYM_ITERATOR, JsValue::from_obj(vm.realm.array_values), PropFlags::HIDDEN);
    accessor(vm, list, "length", Some(|cx, t, _| with_host(cx, |vm, h| {
        h.receiver_id(vm, t, HostClass::CssRuleList)?;
        let parent = internal(vm, t, 0);
        let tree = RuleTree::read(vm, h, parent)?;
        Ok(JsValue::number(tree.children().len() as f64))
    })), None);
    method(vm, list, "item", 1, |cx, t, a| {
        crate::dom_bindings::require_args(cx, a, 1)?;
        let i = cx.to_uint32(arg(a, 0))?;
        let (vm, h) = host_parts(cx)?;
        h.receiver_id(vm, t, HostClass::CssRuleList)?;
        let parent = internal(vm, t, 0);
        let tree = RuleTree::read(vm, h, parent)?;
        sync_rule_list(vm, h, parent, tree.children());
        let result = own(vm, t.as_obj().unwrap(), &i.to_string());
        Ok(if result.is_undefined() { JsValue::NULL } else { result })
    });
}

/// `CSSRule` (CSSOM §6.4.2) with its historical `type` and constants.
fn install_css_rule(vm: &mut Vm, h: &mut WebHost) {
    let proto = crate::js_host::nonconstructible(vm, h, "CSSRule", "");
    let ctor = own(vm, proto, "constructor").as_obj().unwrap();
    for (name, val) in [
        ("STYLE_RULE", 1.0), ("CHARSET_RULE", 2.0), ("IMPORT_RULE", 3.0), ("MEDIA_RULE", 4.0),
        ("FONT_FACE_RULE", 5.0), ("PAGE_RULE", 6.0), ("KEYFRAMES_RULE", 7.0), ("KEYFRAME_RULE", 8.0),
        ("MARGIN_RULE", 9.0), ("NAMESPACE_RULE", 10.0), ("COUNTER_STYLE_RULE", 11.0), ("SUPPORTS_RULE", 12.0),
        ("FONT_FEATURE_VALUES_RULE", 14.0),
    ] {
        let key = vm.atoms.intern(name);
        vm.define_value(ctor, key, JsValue::number(val), PropFlags(PropFlags::ENUMERABLE));
        vm.define_value(proto, key, JsValue::number(val), PropFlags(PropFlags::ENUMERABLE));
    }
    // CSSOM §6.4.2: assigning `cssText` does nothing.
    accessor(vm, proto, "cssText", Some(|cx, t, _| rule_prop(cx, t, "cssText")),
        Some(|cx, t, _| rule_prop(cx, t, "cssText").map(|_| JsValue::UNDEFINED)));
    accessor(vm, proto, "type", Some(|cx, t, _| rule_prop(cx, t, "type")), None);
    accessor(vm, proto, "parentRule", Some(|cx, t, _| rule_prop(cx, t, "parentRule")), None);
    accessor(vm, proto, "parentStyleSheet", Some(|cx, t, _| rule_prop(cx, t, "parentStyleSheet")), None);
}

/// The rule interfaces derived from `CSSRule`, each a global of its own.
fn install_rule_interfaces(vm: &mut Vm, h: &mut WebHost) {
    let rules = [
        ("CSSKeyframesRule", "CSSRule"), ("CSSKeyframeRule", "CSSRule"), ("CSSGroupingRule", "CSSRule"),
        ("CSSConditionRule", "CSSGroupingRule"), ("CSSScopeRule", "CSSGroupingRule"), ("CSSLayerBlockRule", "CSSGroupingRule"),
        ("CSSStartingStyleRule", "CSSGroupingRule"), ("CSSLayerStatementRule", "CSSRule"), ("CSSImportRule", "CSSRule"),
        ("CSSFontFaceRule", "CSSRule"), ("CSSNestedDeclarations", "CSSRule"), ("CSSMediaRule", "CSSConditionRule"),
        ("CSSSupportsRule", "CSSConditionRule"),
    ];
    let extra = at_rules::INTERFACES.iter().map(|&(_, name, parent)| (name, parent));
    for (name, parent) in rules.into_iter().chain(extra) {
        crate::js_host::nonconstructible(vm, h, name, parent);
    }
    let group = h.bootstrap_root_proto("CSSGroupingRule");
    accessor(vm, group, "cssRules", Some(rule_list), None);
    method(vm, group, "insertRule", 1, insert_rule);
    method(vm, group, "deleteRule", 1, delete_rule);
    macro_rules! prop {
        ($proto:expr, $key:literal) => {
            accessor(vm, $proto, $key, Some(|cx, t, _| rule_prop(cx, t, $key)), None)
        };
        ($proto:expr, $key:literal, put) => {
            accessor(vm, $proto, $key, Some(|cx, t, _| rule_prop(cx, t, $key)),
                Some(|cx, t, a| set_rule_prop(cx, t, "style", arg(a, 0))))
        };
    }
    prop!(h.bootstrap_root_proto("CSSScopeRule"), "start");
    prop!(h.bootstrap_root_proto("CSSScopeRule"), "end");
    prop!(h.bootstrap_root_proto("CSSLayerBlockRule"), "name");
    prop!(h.bootstrap_root_proto("CSSLayerStatementRule"), "nameList");
    prop!(h.bootstrap_root_proto("CSSImportRule"), "layerName");
    prop!(h.bootstrap_root_proto("CSSImportRule"), "href");
    prop!(h.bootstrap_root_proto("CSSImportRule"), "supportsText");
    prop!(h.bootstrap_root_proto("CSSImportRule"), "styleSheet");
    sheets::install_rule_media(vm, h);
    prop!(h.bootstrap_root_proto("CSSFontFaceRule"), "style", put);
    prop!(h.bootstrap_root_proto("CSSNestedDeclarations"), "style", put);
    at_rules::install(vm, h);
    at_rules::install_descriptors(vm, h);
    keyframes::install(vm, h);
    let style = h.bootstrap_root_proto("CSSStyleRule");
    vm.set_object_proto(style, Some(group));
    let ctor = own(vm, style, "constructor");
    let group_ctor = own(vm, group, "constructor").as_obj();
    vm.set_object_proto(ctor.as_obj().unwrap(), group_ctor);
    accessor(vm, style, "selectorText", Some(|cx, t, _| rule_prop(cx, t, "selectorText")),
        Some(|cx, t, a| set_rule_prop(cx, t, "selectorText", arg(a, 0))));
    accessor(vm, style, "style", Some(|cx, t, _| rule_prop(cx, t, "style")),
        Some(|cx, t, a| set_rule_prop(cx, t, "style", arg(a, 0))));
}

/// Moves the own member `key` of `from` to `to`.
fn move_member(vm: &mut Vm, from: ObjId, to: ObjId, key: Atom) {
    let Some((slot, flags)) = vm.get_own(from, key) else { return };
    match slot {
        SlotValue::Data(value) => vm.define_value(to, key, value, flags),
        SlotValue::Accessor { get, set } => {
            if let Some(get) = get { vm.define_accessor(to, key, get, true, flags); }
            if let Some(set) = set { vm.define_accessor(to, key, set, false, flags); }
        }
    }
    vm.delete_own(from, key);
}

/// CSSOM §6.6: `CSSStyleDeclaration` holds the declaration block's members; the attributes
/// of the CSS properties are `CSSStyleProperties`', over it. Style objects are made over the
/// properties' prototype, the `CSSStyleDeclaration` entry of the prototype table; the
/// declaration interface's prototype is its `CSSStyleDeclarationBase` entry.
fn split_style_declaration(vm: &mut Vm, h: &mut WebHost) {
    let properties = h.bootstrap_root_proto("CSSStyleDeclaration");
    let base = vm.alloc_ordinary(Some(vm.realm.object_proto));
    for name in ["cssText", "length", "parentRule", "item", "getPropertyValue", "getPropertyPriority", "setProperty", "removeProperty"] {
        let key = vm.atoms.intern(name);
        move_member(vm, properties, base, key);
    }
    move_member(vm, properties, base, Atom::SYM_ITERATOR);
    let declaration_ctor = own(vm, properties, "constructor");
    let declaration_ctor = declaration_ctor.as_obj().expect("CSSStyleDeclaration interface object");
    vm.define_value(declaration_ctor, Atom::PROTOTYPE, JsValue::from_obj(base), PropFlags::NONE);
    vm.define_value(base, Atom::CONSTRUCTOR, JsValue::from_obj(declaration_ctor), PropFlags::HIDDEN);
    vm.define_tag(base, "CSSStyleDeclaration");
    let ctor = vm.new_native_fn("CSSStyleProperties", 0, |cx, _, _| Err(cx.vm.type_error("Illegal constructor")), true);
    vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(properties), PropFlags::NONE);
    vm.define_value(properties, Atom::CONSTRUCTOR, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    vm.set_object_proto(ctor, Some(declaration_ctor));
    vm.set_object_proto(properties, Some(base));
    let tag = vm.new_string("CSSStyleProperties");
    vm.define_value(properties, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
    let computed = h.bootstrap_root_proto("ComputedCSSStyleDeclaration");
    vm.define_value(computed, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
    let key = vm.atoms.intern("CSSStyleProperties");
    vm.define_value(vm.global, key, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    h.install_proto("CSSStyleDeclarationBase", base);
}

fn readonly(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| Err(h.dom_exception(vm, "NoModificationAllowedError", "Computed styles are read-only")))
}

/// `CSS.supports(property, value)` or `CSS.supports(conditionText)`.
fn supports(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if a.is_empty() { return Err(cx.vm.type_error("CSS.supports requires 1 argument")); }
    let first = cx.to_string(arg(a, 0))?;
    let result = if a.len() >= 2 {
        let value = spell(&cx.to_string(a[1])?).into_owned();
        // The property name is matched as given: surrounding spaces name no property.
        first.trim() == &*first && (validate_declaration(&first, &value).is_some()
            || crate::anim_extra::validate_extra_prop(&first.to_ascii_lowercase(), &value))
    } else {
        eval_supports_str(&spell(&first))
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
    let inherits = inherits.is_undefined() || cx.vm.truthy(inherits);
    let initial = member(cx, "initialValue")?.map(|text| tokenize(&text));
    let (vm, h) = host_parts(cx)?;
    if !name.starts_with("--") || name.len() < 3 {
        return Err(h.dom_exception(vm, "SyntaxError", "The name is not a custom property name"));
    }
    if h.engine.registry().is_script(&name) {
        return Err(h.dom_exception(vm, "InvalidModificationError", "The property is already registered"));
    }
    // Without an initial value, a typed registration starts at the guaranteed-invalid value.
    let rule = match initial.as_deref() {
        Some(initial) => PropertyRule::new(&name, &syntax, inherits, Some(initial)),
        None => makepad_web_css::parse_syntax(&syntax)
            .map(|syntax| PropertyRule { name: name.clone(), syntax, inherits, initial: None }),
    };
    let Some(rule) = rule else {
        return Err(h.dom_exception(vm, "SyntaxError", "The syntax or the initial value is not valid"));
    };
    if h.engine.register_property(rule) == Err(RegisterError::Duplicate) {
        return Err(h.dom_exception(vm, "InvalidModificationError", "The property is already registered"));
    }
    // The next style pass rebuilds the engines, which hands the registration to shadow trees.
    h.dirty.engine = true;
    crate::paint_worklet::rebuild(h);
    Ok(JsValue::UNDEFINED)
}

/// The document element, or the first `<body>` / `<frameset>` child of an HTML one.
fn is_root_or_body(dom: &makepad_web_dom::Dom, n: NodeId) -> bool {
    let Some(parent) = dom.parent(n) else { return false };
    if dom.node(parent).is_some_and(|p| p.is_document()) { return true; }
    let is_body = |c: NodeId| dom.element_data(c).is_some_and(|e| e.is_html("body") || e.is_html("frameset"));
    dom.parent(parent).and_then(|p| dom.node(p)).is_some_and(|p| p.is_document())
        && dom.children(parent).find(|&c| is_body(c)) == Some(n)
}

/// CSSOM View §7 `offsetParent`: the nearest positioned (or containing-block establishing)
/// ancestor or `<body>`, for a static element also a table cell or table; a fixed box only
/// an ancestor that contains it. A frame document's element is measured in the frame's own
/// layout.
fn offset_parent(h: &WebHost, n: NodeId) -> Option<NodeId> {
    let dom = &h.page.dom;
    let e = dom.element_data(n)?;
    let (tree, styles) = (h.holder_tree(n)?, h.holder_styles(n)?);
    if e.is_html("body") || is_root_or_body(dom, n) || tree.find(layout_id(n)).is_none() {
        return None;
    }
    let own = styles.elements.get(&n)?;
    let (position, zoom) = (own.box_style.position, own.inherited.effective_zoom());
    for a in dom.ancestors(n) {
        let Some(ae) = dom.element_data(a) else { break };
        let style = styles.elements.get(&a);
        let contains_fixed = || style.is_some_and(|s| s.box_style.establishes_abs_cb())
            || crate::cssom_runtime::has_preserve_3d_or_perspective(dom, a);
        if position == Position::Fixed {
            if contains_fixed() { return Some(a); }
            continue;
        }
        if ae.is_html("body") || contains_fixed() || style.is_some_and(|s| s.is_positioned()) {
            return Some(a);
        }
        if position == Position::Static && (ae.is_html("td") || ae.is_html("th") || ae.is_html("table")) {
            return Some(a);
        }
        // Offsets are counted in the element's own zoomed pixels: they end where the zoom changes.
        if style.is_some_and(|s| s.inherited.effective_zoom() != zoom) { return Some(a); }
    }
    None
}

fn geometry(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    let (vm, h, n) = node_parts(cx, t)?;
    // An element without a box has no offset parent, and its offsets are 0 (CSSOM View §7).
    if h.page.dom.element_data(n).is_some_and(|e| e.ns == makepad_web_dom::Namespace::Html) && h.lays_out_no_box(n) {
        return Ok(if key == "offsetParent" { JsValue::NULL } else { JsValue::number(0.0) });
    }
    h.ensure_layout_for_js();
    let parent = offset_parent(h, n);
    if key == "offsetParent" {
        return Ok(parent.map_or(JsValue::NULL, |p| h.wrap_node(vm, p)));
    }
    let Some((tree, idx)) = h.holder_tree(n).and_then(|t| Some((t, t.index_of(layout_id(n))?))) else { return Ok(JsValue::number(0.0)) };
    // `offsetLeft` / `offsetTop` of the root and `<body>` are 0.
    if matches!(key, "offsetLeft" | "offsetTop") && is_root_or_body(&h.page.dom, n) {
        return Ok(JsValue::number(0.0));
    }
    let node = &tree.nodes[idx];
    let sticky = tree.sticky_offset(idx);
    let origin = parent
        .filter(|&p| !h.page.dom.element_data(p).is_some_and(|e| e.is_html("body")))
        .and_then(|p| Some((p, tree.find(layout_id(p))?)))
        .map_or(Point::ZERO, |(p, laid)| {
            if laid.content != PaintContent::Inline {
                return Point::new(laid.padding_box.x, laid.padding_box.y);
            }
            // An inline box is measured from the border edge of its first fragment.
            let mut first = None;
            crate::elem_bindings::each_box_fragment(tree, &h.page.dom, p, |i, fragment| {
                let r = fragment.unwrap_or(tree.nodes[i].border_box);
                first.get_or_insert(Point::new(r.x, r.y));
            });
            first.unwrap_or(Point::new(laid.border_box.x, laid.border_box.y))
        });
    let border = node.style.box_style.border_width;
    let v = match key {
        "offsetLeft" => node.border_box.x + sticky.x - origin.x,
        "offsetTop" => node.border_box.y + sticky.y - origin.y,
        // The border (or a text input's inline padding too) ahead of the client box.
        "clientLeft" | "clientTop" if !crate::elem_bindings::is_inline_box(node)
            && !matches!(node.style.box_style.display, Display::Table | Display::InlineTable) => {
            let client = crate::elem_bindings::client_box(node, &h.page.dom, n);
            let padding = node.padding_box;
            if key == "clientLeft" { border.left + client.x - padding.x } else { border.top + client.y - padding.y }
        }
        "x" => node.border_box.x,
        "y" => node.border_box.y,
        _ => 0.0,
    };
    // An image's `x` and `y` are in the root's pixels, the others in the element's own.
    let zoom = if matches!(key, "x" | "y") { 1.0 } else { f64::from(crate::cssom_view_js::css_zoom(h, n)) };
    Ok(JsValue::number((f64::from(v).round() / zoom).round()))
}

#[derive(Clone, Copy)]
pub(crate) enum SheetOwner { Element(NodeId), Constructed(u64) }

/// Where a style declaration's text lives.
#[derive(Clone)]
pub(crate) enum DeclOwner {
    Inline(NodeId),
    Rule(RuleTree, bool),
}

/// The declaration text behind an `el.style` or a `CSSStyleRule.style`.
pub(crate) fn decl_text(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<(DeclOwner, String)> {
    if h.try_id(vm, t, HostClass::CssStyleRule).is_some_and(|id| id & RULE_STYLE != 0) {
        let target = h.unwrap_proxy_target(vm, t, HostClass::CssStyleRule);
        let tree = RuleTree::read(vm, h, internal(vm, target, 0))?;
        let rule = tree.rule();
        let keyframe = rule.is_some_and(|r| matches!(r.kind, RuleKind::Keyframe));
        let text = rule.map(at_rules::declaration_text).unwrap_or_default();
        let text = match spell(&text) { std::borrow::Cow::Owned(spelled) => spelled, _ => text };
        return Ok((DeclOwner::Rule(tree, keyframe), text));
    }
    let n = h.node(vm, t, HostClass::CssStyleDecl)?;
    Ok((DeclOwner::Inline(n), spell(h.page.dom.get_attr(n, "style").unwrap_or("")).into_owned()))
}

/// `getPropertyValue("src")` of a `@font-face` rule's style: `src` is a descriptor, not a
/// style property, so it is read here. Its declared text when some source parses (CSS Fonts 4
/// §4.3, request URL modifiers included), else empty. `None` for any other declaration.
pub(crate) fn font_face_src(vm: &mut Vm, h: &WebHost, t: JsValue, key: &str) -> JsResult<Option<String>> {
    if !key.eq_ignore_ascii_case("src") || !h.try_id(vm, t, HostClass::CssStyleRule).is_some_and(|id| id & RULE_STYLE != 0) {
        return Ok(None);
    }
    let target = h.unwrap_proxy_target(vm, t, HostClass::CssStyleRule);
    let tree = RuleTree::read(vm, h, internal(vm, target, 0))?;
    let Some(rule) = tree.rule().filter(|r| matches!(r.kind, RuleKind::FontFace)) else { return Ok(None) };
    let decls = parse_inline_style(rule.body.as_deref().unwrap_or_default());
    let src = decls.iter().rev().find(|d| d.name.eq_ignore_ascii_case("src"));
    Ok(Some(src.filter(|d| !makepad_web_css::parse_font_src_requests(&d.value).is_empty()).map(|d| {
        // CSSOM §6.7.2: a `url()` serializes with its URL quoted.
        if !d.value.iter().any(|t| matches!(t, Token::Url(_))) {
            return d.declaration_value_text().trim().to_owned();
        }
        d.value.iter().map(|t| match t {
            Token::Url(url) => format!("url({})", at_rules::string(url)),
            other => serialize(std::slice::from_ref(other)),
        }).collect::<String>().trim().to_owned()
    }).unwrap_or_default()))
}

pub(crate) fn write_decl_text(h: &mut WebHost, owner: DeclOwner, text: &str) {
    let text = &*unspelled(text);
    match owner {
        DeclOwner::Inline(n) => crate::custom_elements_js::set_attr(h, n, "style", Some(text)),
        DeclOwner::Rule(mut tree, keyframe) => {
            let body = if keyframe { makepad_web_css::parser::keyframe_style_text(text) } else { text.to_owned() };
            tree.edit(h, |r| {
                let declarations = at_rules::interface(r) == at_rules::functions::DECLARATIONS;
                let body = r.body.insert(body);
                // A rule kept as text rebuilds it around its block, a page rule with its margin rules.
                if !r.children.is_empty() {
                    r.refresh();
                } else if declarations {
                    r.text.clone_from(body);
                } else if let (RuleKind::Other, Some(open)) = (&r.kind, r.text.find('{')) {
                    r.text = format!("{} {{ {body} }}", r.text[..open].trim_end());
                }
            });
        }
    }
}

/// A declaration's full set of longhands, including the ones still waiting on substitution.
pub(crate) fn initial_longhands(name: &str) -> Vec<String> {
    let ids = makepad_web_css::cssom::initial_longhands(name);
    if name.bytes().any(|b| b.is_ascii_uppercase()) {
        logical_names(&name.to_ascii_lowercase(), ids)
    } else {
        logical_names(name, ids)
    }
}

/// A specified CSSOM declaration retains its logical names. The engine lists
/// the corresponding physical properties in horizontal left-to-right text.
pub(crate) fn logical_names(name: &str, mut longhands: Vec<String>) -> Vec<String> {
    if let [one] = longhands.as_mut_slice() {
        if LogicalProp::from_name(name).is_some() { name.clone_into(one); }
    } else if name.split('-').any(|part| part == "block" || part == "inline") {
        for longhand in &mut longhands {
            if let Some(logical) = flow_relative_name(longhand) { *longhand = logical; }
        }
    }
    longhands
}

/// The logical longhand that is `physical` in horizontal left-to-right text.
fn flow_relative_name(physical: &str) -> Option<String> {
    const CORNERS: [(&str, &str); 4] = [("top-left", "start-start"), ("top-right", "start-end"), ("bottom-left", "end-start"), ("bottom-right", "end-end")];
    const SIDES: [(&str, &str); 4] = [("top", "block-start"), ("bottom", "block-end"), ("left", "inline-start"), ("right", "inline-end")];
    if let Some((corner, logical)) = CORNERS.iter().find(|(corner, _)| physical.contains(corner)) {
        let name = physical.replace(corner, logical);
        return LogicalProp::from_name(&name).is_some().then_some(name);
    }
    let mut parts: Vec<&str> = physical.split('-').collect();
    let (at, side) = parts.iter().enumerate().find_map(|(i, part)| Some((i, SIDES.iter().find(|(side, _)| side == part)?.1)))?;
    parts[at] = side;
    if at == 0 { parts.insert(0, "inset"); }
    let name = parts.join("-");
    LogicalProp::from_name(&name).is_some().then_some(name)
}

/// The longhands the declarations `css` set, in order, each where it was last declared.
fn specified_longhands(css: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for d in parse_inline_style(css) {
        let set = if d.name.starts_with("--") {
            vec![d.name.into()]
        } else {
            let single = format!("{}: {}", d.name, d.declaration_value_text());
            logical_names(&d.name, declared_longhands(&single))
        };
        names.retain(|name| !set.contains(name));
        names.extend(set);
    }
    names
}

/// The names the declarations `t` hold, in order: descriptors of a function, else longhands.
fn declared_names(vm: &mut Vm, h: &mut WebHost, t: JsValue) -> JsResult<Vec<String>> {
    let (_, text) = decl_text(vm, h, t)?;
    let proto = h.unwrap_proxy_target(vm, t, HostClass::CssStyleRule).as_obj().and_then(|o| vm.object_proto(o));
    let function = proto.is_some_and(|p| h.is_proto_any_realm(at_rules::functions::DESCRIPTORS, p));
    Ok(if function { at_rules::functions::names(&text) } else { specified_longhands(&text) })
}

/// `length` (`index == None`) or `item(index)` of a style declaration.
fn declared(cx: &mut JsContext, t: JsValue, index: Option<f64>) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    if h.try_id(vm, t, HostClass::ComputedStyle).is_some() {
        return Ok(if index.is_none() { JsValue::number(0.0) } else { vm.new_string("") });
    }
    let names = declared_names(vm, h, t)?;
    Ok(match index {
        None => JsValue::number(names.len() as f64),
        Some(i) if i >= 0.0 => vm.new_string(names.get(i as usize).map_or("", String::as_str)),
        Some(_) => vm.new_string(""),
    })
}

/// `getPropertyValue`, `getPropertyPriority` or `removeProperty` of a style declaration.
fn style_property_op(cx: &mut JsContext, t: JsValue, a: &[JsValue], op: &str) -> JsResult<JsValue> {
    crate::dom_bindings::require_args(cx, a, 1)?;
    let name = cx.to_string(arg(a, 0))?;
    crate::elem_bindings::css(cx, t, &name, None, op, "")
}

/// `CSSStyleDeclaration.parentRule`: the rule of a rule's style, else `null`.
fn parent_rule(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    if !h.try_id(vm, t, HostClass::CssStyleRule).is_some_and(|id| id & RULE_STYLE != 0) {
        let declaration = h.try_id(vm, t, HostClass::CssStyleDecl).is_some() || h.try_id(vm, t, HostClass::ComputedStyle).is_some();
        return if declaration { Ok(JsValue::NULL) } else { Err(vm.type_error("Illegal invocation")) };
    }
    let target = h.unwrap_proxy_target(vm, t, HostClass::CssStyleRule);
    Ok(internal(vm, target, 0))
}

/// `style[i]`: the declared longhand at `i`, as `item(i)` gives it, but
/// `undefined` past the end.
pub(crate) fn declared_at(cx: &mut JsContext, t: JsValue, i: u32) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    if h.try_id(vm, t, HostClass::ComputedStyle).is_some() { return Ok(JsValue::UNDEFINED); }
    Ok(declared_names(vm, h, t)?.get(i as usize).map_or(JsValue::UNDEFINED, |name| vm.new_string(name)))
}

pub(crate) fn top_rules(css: &str) -> Vec<TopRule> {
    cssom_rules(css, RuleContext::Sheet, false)
}

fn sheet_rules(h: &WebHost, owner: SheetOwner) -> Vec<TopRule> {
    match owner {
        SheetOwner::Element(n) => match sheets::link_sheet(h, n) {
            Some(link) => at_rules::parse_sheet(link.map_or("", |(_, sheet)| sheet.text.as_str())),
            None => at_rules::parse_sheet(&crate::scripts::child_text_content(&h.page.dom, n)),
        },
        SheetOwner::Constructed(id) => h.shadow.sheets.get(&id).map_or_else(Vec::new, |s| {
            let mut rules = at_rules::parse_sheet(&s.raw_css);
            // A constructed sheet imports nothing; an imported one may.
            if !s.imported { rules.retain(|r| !matches!(r.kind, RuleKind::Import { .. })); }
            rules
        }),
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

fn rule_chain<'a>(mut siblings: &'a [TopRule], path: &'a [usize]) -> impl Iterator<Item = &'a TopRule> {
    path.iter().map_while(move |&index| {
        let rule = siblings.get(index)?;
        siblings = &rule.children;
        Some(rule)
    })
}

fn rule_at<'a>(rules: &'a [TopRule], path: &'a [usize]) -> Option<&'a TopRule> {
    rule_chain(rules, path).nth(path.len().checked_sub(1)?)
}

/// A single snapshot of a CSSOM receiver's sheet and the path to its rule.
/// A sheet itself has an empty path. Read after script argument coercion and
/// use only within the host borrow so a mutation sees preceding script edits.
#[derive(Clone)]
pub(crate) struct RuleTree {
    owner: SheetOwner,
    path: Vec<usize>,
    rules: Vec<TopRule>,
}

impl RuleTree {
    fn at(h: &WebHost, owner: SheetOwner, path: Vec<usize>) -> Self {
        Self { owner, path, rules: sheet_rules(h, owner) }
    }

    fn read(vm: &mut Vm, h: &WebHost, t: JsValue) -> JsResult<Self> {
        let (owner, path) = rule_location(vm, h, t)?;
        Ok(Self::at(h, owner, path))
    }

    fn checked(vm: &mut Vm, h: &mut WebHost, t: JsValue) -> JsResult<Self> {
        let (owner, path) = rule_location(vm, h, t)?;
        sheets::check_origin_clean(vm, h, owner)?;
        Ok(Self::at(h, owner, path))
    }

    fn rule(&self) -> Option<&TopRule> { rule_at(&self.rules, &self.path) }

    fn children(&self) -> &[TopRule] {
        if self.path.is_empty() { &self.rules } else { self.rule().map_or(&[], |r| &r.children) }
    }

    fn edit(&mut self, h: &mut WebHost, change: impl FnOnce(&mut TopRule)) -> bool {
        if edit_rule(&mut self.rules, &self.path, change).is_none() { return false; }
        write_sheet(h, self.owner, &self.rules);
        true
    }

    fn list(&self, vm: &mut Vm, h: &mut WebHost, t: JsValue) -> ObjId {
        let list = ensure_rule_list(vm, h, t);
        sync_rule_list(vm, h, t, self.children());
        list
    }

    fn remove(self, vm: &mut Vm, h: &mut WebHost, t: JsValue, index: usize) -> JsResult<JsValue> {
        let siblings = self.children();
        let Some(rule) = siblings.get(index) else {
            return Err(h.dom_exception(vm, "IndexSizeError", "Rule index out of range"));
        };
        if is_namespace(rule) && !siblings.iter().all(precedes_style_rules) {
            return Err(h.dom_exception(vm, "InvalidStateError", "Style rules depend on the namespace"));
        }
        self.splice(vm, h, t, index, None);
        Ok(JsValue::UNDEFINED)
    }

    fn splice(mut self, vm: &mut Vm, h: &mut WebHost, t: JsValue, index: usize, added: Option<TopRule>) {
        shift_rule_list(vm, t, index, self.children().len(), added.is_some());
        let update = |rules: &mut Vec<TopRule>| match added {
            Some(rule) => rules.insert(index, rule),
            None => { rules.remove(index); }
        };
        if self.path.is_empty() { update(&mut self.rules); }
        else { edit_rule(&mut self.rules, &self.path, |r| update(&mut r.children)); }
        write_sheet(h, self.owner, &self.rules);
        sync_rule_list(vm, h, t, self.children());
    }
}

fn edit_rule(rules: &mut [TopRule], path: &[usize], edit: impl FnOnce(&mut TopRule)) -> Option<()> {
    let (&first, rest) = path.split_first()?;
    let rule = rules.get_mut(first)?;
    if rest.is_empty() { edit(rule); } else { edit_rule(&mut rule.children, rest, edit)?; }
    at_rules::rebuild(rule);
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
            let mut parsed = crate::view_transitions_css::parse_stylesheet(&css);
            if let Some(base) = &sheet.base_url {
                parsed.rebase_urls(&mut |url| makepad_web_net::Url::parse_with_base(url, base).ok().map(|u| u.to_string()));
            }
            h.page.traits.scan(&css);
            sheet.parsed = parsed;
            sheet.raw_css = css;
            h.adopted_sheet_changed(id);
            return;
        }
    };
    if let Some(link) = sheets::link_sheet(h, n) {
        // Editing one link's CSSStyleSheet leaves other links' responses intact.
        if let Some((key, base)) = link.map(|(key, sheet)| (key, sheet.base.clone())) {
            if h.media.linked_sheets.contains_key(&n) {
                h.media.linked_sheets.insert(n, crate::page::ExternalSheet::new(css, base));
                h.page.sheets_changed = true;
            } else {
                h.page.cache_stylesheet(key, css, base);
            }
            h.dirty.style = true;
        }
        return;
    }
    h.csp_allows_style(h.owner_document(n), n);
    while let Some(child) = h.page.dom.first_child(n) {
        crate::dom_bindings::detach(h, child);
    }
    let dom = &mut h.page.dom;
    let text = dom.create_text(&css);
    let _ = dom.append_child(n, text);
    h.csp_style_edited(n);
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

fn in_any_document(dom: &makepad_web_dom::Dom, node: NodeId) -> bool {
    dom.node(node).is_some()
        && matches!(dom.node(dom.composed_root(node)).map(|n| &n.data), Some(makepad_web_dom::NodeData::Document { .. }))
}

fn is_stylesheet_link(e: &makepad_web_dom::ElementData) -> bool {
    e.is_html("link") && e.attr("rel").is_some_and(|r| r.split_ascii_whitespace().any(|t| t.eq_ignore_ascii_case("stylesheet")))
        && e.attr("href").is_some_and(|s| !s.trim().is_empty()) && e.attr("disabled").is_none()
}

/// `document.styleSheets` and `shadowRoot.styleSheets`: the tree's one live `StyleSheetList`.
fn style_sheets(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h, tree) = node_parts(cx, t)?;
    let list = h.wrap_owner(vm, tree, HostClass::StyleSheetList, "StyleSheetList");
    sync_style_sheets(vm, h, list)?;
    Ok(list)
}

/// Brings the indexed properties of a `StyleSheetList` up to date with the sheets its tree holds
/// now and returns their count. `internal` keeps the DOM generation and count of the last time.
fn sync_style_sheets(vm: &mut Vm, h: &mut WebHost, t: JsValue) -> JsResult<u32> {
    let tree = h.node(vm, t, HostClass::StyleSheetList)?;
    let list = t.as_obj().expect("host object");
    let generation = h.page.dom.generation() as f64;
    let held = internal(vm, t, 1).as_number().unwrap_or(0.0) as u32;
    if internal(vm, t, 0).as_number() == Some(generation) { return Ok(held); }
    let dom = &h.page.dom;
    let owners: Vec<NodeId> = dom.descendants(tree)
        .filter(|&n| dom.element_data(n).is_some_and(|e| e.is_html("style") || is_stylesheet_link(e))).collect();
    let count = owners.len() as u32;
    vm.temp_roots.push(t);
    for (i, n) in owners.into_iter().enumerate() {
        let sheet = sheet_obj(vm, h, n);
        let Some(key) = Atom::from_index(i as u32) else { break };
        vm.define_value(list, key, sheet, PropFlags(PropFlags::ENUMERABLE | PropFlags::CONFIGURABLE));
    }
    vm.temp_roots.pop();
    for key in (count..held).map_while(Atom::from_index) { vm.delete_own(list, key); }
    if let Some(slots) = vm.host_internal_mut(list) {
        *slots = [generation, f64::from(count)].map(JsValue::number).into();
    }
    Ok(count)
}

fn install_style_sheet_list(vm: &mut Vm, h: &WebHost) {
    let proto = h.bootstrap_root_proto("StyleSheetList");
    accessor(vm, proto, "length", Some(|cx, t, _| with_host(cx, |vm, h| {
        Ok(JsValue::number(f64::from(sync_style_sheets(vm, h, t)?)))
    })), None);
    method(vm, proto, "item", 1, |cx, t, a| {
        crate::dom_bindings::require_args(cx, a, 1)?;
        let i = cx.to_uint32(arg(a, 0))?;
        with_host(cx, |vm, h| sync_style_sheets(vm, h, t))?;
        let item = cx.get_index(t, i as usize)?;
        Ok(if item.is_undefined() { JsValue::NULL } else { item })
    });
    vm.define_value(proto, Atom::SYM_ITERATOR, JsValue::from_obj(vm.realm.array_values), PropFlags::HIDDEN);
}

/// The sheet's one rule list (kept in its `internal[1]`), its indices
/// brought up to date with the sheet's rules.
fn rule_list(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    Ok(JsValue::from_obj(RuleTree::checked(vm, h, t)?.list(vm, h, t)))
}

/// The rule list of a sheet or grouping rule `t`, kept in its `internal` slot.
fn ensure_rule_list(vm: &mut Vm, h: &mut WebHost, t: JsValue) -> makepad_js::ObjId {
    if let Some(list) = internal(vm, t, LIST_SLOT).as_obj() { return list; }
    let list = h.alloc(vm, HostClass::CssRuleList, 0, vec![t]).as_obj().expect("rule list");
    set_internal(vm, t, LIST_SLOT, JsValue::from_obj(list));
    list
}

/// Preserve the identity of wrappers after an insertion or deletion. A style
/// declaration retains its rule, so it follows the rule when its index changes.
fn shift_rule_list(vm: &mut Vm, container: JsValue, index: usize, len: usize, insert: bool) {
    let Some(list) = internal(vm, container, LIST_SLOT).as_obj() else { return };
    let move_rule = |vm: &mut Vm, from: usize, to: Option<usize>| {
        let Some(key) = Atom::from_index(from as u32) else { return };
        let Some((makepad_js::object::SlotValue::Data(rule), flags)) = vm.get_own(list, key) else { return };
        vm.delete_own(list, key);
        if let Some(obj) = rule.as_obj() {
            vm.set_host_data_id(obj, (to.unwrap_or(i32::MAX as usize) as u64) << 32);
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
fn sync_rule_list(vm: &mut Vm, h: &mut WebHost, sheet: JsValue, rules: &[TopRule]) {
    let Some(list) = internal(vm, sheet, LIST_SLOT).as_obj() else { return };
    // A CSSKeyframesRule also exposes all indexed entries on the rule itself.
    let mirror = sheet.as_obj().filter(|&o| vm.object_proto(o).is_some_and(|p| h.is_proto_any_realm("CSSKeyframesRule", p)));
    let generation = sheet_generation(vm, h, sheet);
    let entry = |vm: &mut Vm, key| match vm.get_own(list, key) {
        Some((SlotValue::Data(value), _)) => value,
        _ => JsValue::UNDEFINED,
    };
    let flags = PropFlags(PropFlags::ENUMERABLE | PropFlags::CONFIGURABLE);
    for (i, parsed) in rules.iter().enumerate() {
        let Some(key) = Atom::from_index(i as u32) else { break };
        let proto = h.proto(vm, at_rules::interface(parsed));
        let current = entry(vm, key);
        let same = current.as_obj().is_some_and(|o| vm.object_proto(o) == Some(proto))
            && generation.is_none_or(|g| internal(vm, current, GENERATION_SLOT).as_number() == Some(g));
        if !same {
            let rule = h.alloc_with_proto(vm, HostClass::CssStyleRule, proto, (i as u64) << 32, vec![sheet]);
            vm.define_value(list, key, rule, flags);
            if let Some(g) = generation { set_internal(vm, rule, GENERATION_SLOT, JsValue::number(g)); }
            if matches!(parsed.kind, RuleKind::Keyframes(_)) {
                ensure_rule_list(vm, h, rule);
                sync_rule_list(vm, h, rule, &parsed.children);
            }
        }
        if let Some(obj) = mirror {
            let value = entry(vm, key);
            vm.define_value(obj, key, value, flags);
        }
    }
    for obj in std::iter::once(list).chain(mirror) {
        for key in (rules.len() as u32..).map_while(Atom::from_index) {
            if vm.own_flags(obj, key).is_none() || !vm.delete_own(obj, key) { break; }
        }
    }
}

fn rule_prop(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm, t, HostClass::CssStyleRule)?;
    let tree = RuleTree::read(vm, h, t)?;
    let Some(rule) = tree.rule() else { return Ok(JsValue::NULL) };
    let frozen = |vm: &mut Vm, v: &[String]| {
        let items = v.iter().map(|s| vm.new_string(s)).collect();
        let list = vm.new_array(items);
        vm.freeze_object(list);
        JsValue::from_obj(list)
    };
    Ok(match key {
        "parentRule" => if tree.path.len() > 1 { internal(vm, t, 0) } else { JsValue::NULL },
        "parentStyleSheet" => parent_sheet(vm, h, t),
        "start" | "end" => match &rule.kind {
            RuleKind::Scope { start, end } => (if key == "start" { start } else { end }).as_ref()
                .map_or(JsValue::NULL, |s| vm.new_string(s)),
            _ => JsValue::NULL,
        },
        "name" => match &rule.kind { RuleKind::LayerBlock(s) | RuleKind::Keyframes(s) => vm.new_string(s), _ => JsValue::NULL },
        "nameList" => match &rule.kind { RuleKind::LayerStatement(v) => frozen(vm, v), _ => JsValue::NULL },
        "layerName" => match &rule.kind {
            RuleKind::Import { layer: Some(s), .. } => vm.new_string(s), _ => JsValue::NULL,
        },
        "href" => sheets::import_rule(rule).map_or(JsValue::NULL, |import| vm.new_string(&import.url)),
        "supportsText" => sheets::import_rule(rule).and_then(|import| import.supports)
            .map_or(JsValue::NULL, |s| vm.new_string(&s)),
        "styleSheet" => sheets::imported_sheet(vm, h, t, tree.owner, rule),
        "style" => {
            let cached = internal(vm, t, STYLE_SLOT);
            if cached.as_obj().is_some() { return Ok(cached); }
            let style = match at_rules::interface(rule) {
                "CSSFontFaceRule" => h.proto(vm, "CSSFontFaceDescriptors"),
                "CSSPageRule" => h.proto(vm, "CSSPageDescriptors"),
                "CSSPositionTryRule" => h.proto(vm, "CSSPositionTryDescriptors"),
                at_rules::functions::DECLARATIONS => h.proto(vm, at_rules::functions::DESCRIPTORS),
                _ => h.proto(vm, "CSSStyleDeclaration"),
            };
            let target = h.alloc_with_proto(vm, HostClass::CssStyleRule, style, id | RULE_STYLE, vec![t]);
            vm.temp_roots.push(target);
            let proxy = vm.alloc_proxy(target.as_obj(), Some(h.realm_intrinsics(vm).style_handler), false, false);
            vm.temp_roots.pop();
            set_internal(vm, t, STYLE_SLOT, JsValue::from_obj(proxy));
            JsValue::from_obj(proxy)
        }
        "type" => JsValue::number(at_rules::rule_type(rule)),
        "selectorText" | "keyText" => vm.new_string(&rule.prelude),
        _ => vm.new_string(&rule.text),
    })
}

fn set_rule_prop(cx: &mut JsContext, t: JsValue, key: &str, v: JsValue) -> JsResult<JsValue> {
    let val = cx.to_string(v)?;
    let result = with_host(cx, |vm, h| {
        let mut tree = RuleTree::read(vm, h, t)?;
        if key == "style" || key == "keyframeStyle" {
            write_decl_text(h, DeclOwner::Rule(tree, key == "keyframeStyle"), &val);
        } else if let Some((_, parent)) = tree.path.split_last() {
            let ctx = rule_at(&tree.rules, parent).map_or(RuleContext::Sheet, |r| r.child_context);
            let selector = if tree.rule().is_some_and(|r| at_rules::interface(r) == "CSSPageRule") {
                at_rules::page_selector(&val).map(|s| at_rules::page_prelude(&s))
            } else {
                let default_namespace = at_rules::declares_default_namespace(&tree.rules);
                match &rules_in(&format!("{val} {{}}"), ctx, &tree.rules)[..] {
                    [rule] if matches!(rule.kind, RuleKind::Style) =>
                        Some(makepad_web_css::cssom::serialize_selector(&rule.prelude, default_namespace)),
                    _ => None,
                }
            };
            if let Some(selector) = selector {
                tree.edit(h, |r| {
                    // A rule kept as text rebuilds it around its block.
                    if let (RuleKind::Other, Some(open)) = (&r.kind, r.text.find('{')) {
                        r.text = format!("{selector} {}", &r.text[open..]);
                    }
                    r.prelude = selector;
                });
            }
        }
        Ok(JsValue::UNDEFINED)
    })?;
    crate::observers_js::mutated(cx, result)
}

/// The rules `text` holds in `ctx`, with the `@namespace` rules of its `sheet` in scope.
fn rules_in(text: &str, ctx: RuleContext, sheet: &[TopRule]) -> Vec<TopRule> {
    let namespaces: Vec<&str> = sheet.iter().filter(|r| is_namespace(r)).map(|r| r.text.as_str()).collect();
    let (open, close) = match ctx {
        _ if namespaces.is_empty() => return cssom_rules(text, ctx, false),
        RuleContext::Sheet => ("", ""),
        RuleContext::Group => ("@media all {", "}"),
        RuleContext::Scope => ("@scope {", "}"),
        // Declarations are a rule of their own only after another rule.
        RuleContext::Style => ("a { a {}", "}"),
        RuleContext::Mixin | RuleContext::Keyframes => return cssom_rules(text, ctx, false),
    };
    let mut rules = cssom_rules(&format!("{}{open}{text}{close}", namespaces.concat()), RuleContext::Sheet, false);
    let mut rules = rules.split_off(namespaces.len().min(rules.len()));
    if ctx == RuleContext::Sheet { return rules; }
    match &mut rules[..] {
        [block] => block.children.split_off(usize::from(ctx == RuleContext::Style).min(block.children.len())),
        _ => Vec::new(),
    }
}

/// The one rule `text` holds in `ctx`, or `None` when it is invalid or more follows it.
fn single_rule(text: &str, ctx: RuleContext, sheet: &[TopRule]) -> Option<TopRule> {
    let tokens = tokenize(text);
    let mut i = 0;
    while i < tokens.len() && !matches!(tokens[i], Token::LeftBrace | Token::Semicolon) {
        i = block_end(&tokens, i).min(tokens.len()) + 1;
    }
    if i < tokens.len() && tokens[i] == Token::LeftBrace { i = block_end(&tokens, i); }
    let alone = !tokens.iter().skip(i + 1).any(|t| !matches!(t, Token::Whitespace));
    let mut rules = rules_in(text, ctx, sheet);
    // In a style rule or an `@scope`, a list of declarations is one rule.
    let valid = match &rules[..] {
        [rule] if matches!(rule.kind, RuleKind::NestedDeclarations) => parse_inline_style(text).iter().any(crate::elem_bindings::declaration_parses),
        [_] => alone,
        _ => false,
    };
    if valid { rules.pop() } else { None }
}

fn is_namespace(rule: &TopRule) -> bool {
    at_rules::interface(rule) == "CSSNamespaceRule"
}

fn is_import(rule: &TopRule) -> bool {
    matches!(rule.kind, RuleKind::Import { .. })
}

/// Only `@import`, `@namespace` and `@layer` statements may stand with a `@namespace` rule.
fn precedes_style_rules(rule: &TopRule) -> bool {
    is_import(rule) || is_namespace(rule) || matches!(rule.kind, RuleKind::LayerStatement(_))
}

fn insert_rule(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if a.is_empty() { return Err(cx.vm.type_error("insertRule: 1 argument required, but only 0 present.")); }
    let text = cx.to_string(arg(a, 0))?;
    let index = if a.len() > 1 { cx.to_uint32(a[1])? as usize } else { 0 };
    let result = with_host(cx, |vm, h| {
        let tree = RuleTree::checked(vm, h, t)?;
        let siblings = tree.children();
        // CSSOM §6.4.5 "insert a CSS rule": the index is checked before the text is parsed.
        if index > siblings.len() { return Err(h.dom_exception(vm, "IndexSizeError", "Rule index out of range")); }
        let parent = tree.rule();
        let ctx = parent.map_or(RuleContext::Sheet, |r| r.child_context);
        let default_namespace = at_rules::declares_default_namespace(&tree.rules);
        let in_function = rule_chain(&tree.rules, &tree.path).any(|r| at_rules::interface(r) == at_rules::functions::RULE);
        let mut added: Vec<TopRule> = if in_function {
            Some(at_rules::functions::body(&tokenize(&text))).filter(|body| body.len() == 1).unwrap_or_default()
        } else {
            single_rule(&text, ctx, &tree.rules).into_iter().collect()
        };
        let in_page = parent.is_some_and(|r| at_rules::interface(r) == "CSSPageRule");
        at_rules::normalize_in(&mut added, tree.path.is_empty(), in_page, default_namespace);
        let Some(added_rule) = added.pop() else {
            // A rule that only a sheet takes is misplaced in a grouping rule, not malformed.
            let misplaced = !tree.path.is_empty()
                && single_rule(&text, RuleContext::Sheet, &[]).is_some_and(|r| is_import(&r) || is_namespace(&r));
            let name = if misplaced { "HierarchyRequestError" } else { "SyntaxError" };
            return Err(h.dom_exception(vm, name, "Expected one valid rule"));
        };
        if matches!(tree.owner, SheetOwner::Constructed(_)) && is_import(&added_rule) {
            return Err(h.dom_exception(vm, "SyntaxError", "Constructed sheets cannot import rules"));
        }
        let (before, after) = siblings.split_at(index);
        let layer_statement = matches!(added_rule.kind, RuleKind::LayerStatement(_));
        let misplaced = if is_import(&added_rule) {
            !before.iter().all(|r| is_import(r) || matches!(r.kind, RuleKind::LayerStatement(_)))
        } else if is_namespace(&added_rule) {
            !before.iter().all(precedes_style_rules) || after.iter().any(is_import)
        } else if layer_statement {
            before.iter().any(|r| is_import(r) || is_namespace(r)) && after.iter().any(|r| is_import(r) || is_namespace(r))
        } else {
            after.iter().any(|r| is_import(r) || is_namespace(r))
        };
        if misplaced {
            return Err(h.dom_exception(vm, "HierarchyRequestError", "Imports and namespaces must precede style rules"));
        }
        if is_namespace(&added_rule) && !siblings.iter().all(precedes_style_rules) {
            return Err(h.dom_exception(vm, "InvalidStateError", "The sheet already holds style rules"));
        }
        tree.splice(vm, h, t, index, Some(added_rule));
        Ok(JsValue::number(index as f64))
    })?;
    crate::observers_js::mutated(cx, result)
}

fn delete_rule(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if a.is_empty() { return Err(cx.vm.type_error("deleteRule: 1 argument required, but only 0 present.")); }
    let index = cx.to_uint32(arg(a, 0))? as usize;
    let (vm, h) = host_parts(cx)?;
    let result = RuleTree::checked(vm, h, t)?.remove(vm, h, t, index)?;
    crate::observers_js::mutated(cx, result)
}

#[path = "cssom_keyframes.rs"]
mod keyframes;
#[path = "cssom_sheets.rs"]
mod sheets;
