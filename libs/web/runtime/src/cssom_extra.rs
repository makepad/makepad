//! Extended CSSOM & CSSOM View runtime helpers:
//! - Read-only `ComputedCSSStyleDeclaration` Proxy handler
//! - Child-iframe `getComputedStyle` (per-frame stylesheets, viewport, layout & keyframes)
//! - `SVGTextContentElement` (`getNumberOfChars`, `getStartPositionOfChar`)
//! - Minimal `DOMMatrixReadOnly` / `DOMMatrix`
//! - `Performance` resource-timing entry queries (`getEntries*`)
//! - CSS Text 3 / MathML Core `text-transform` for `HTMLElement.innerText` & `Selection.toString()`
#![forbid(unsafe_code)]

use crate::anim_runtime::AnimationEngine;
use crate::dom_adapter::DomElement;
use crate::js_host::{arg, field, method, prop, with_host, HostClass, WebHost};
use crate::ranges::{compare, same_tree, LiveRange, Point as RangePoint};
use crate::tree_build::{build_input, compute_styles, layout_id, presentational_hints, BuildContext, Styles};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{Atom, JsContext, JsValue, ObjId, ObjectKind, PropFlags};
use makepad_web_css::style::is_supported_property;
use makepad_web_css::{
    parse_inline_style, parse_stylesheet, resolve_transform_matrix,
    resolve_transform_matrix3d, serialize_computed_property_with_grid, ComputedStyle, Display,
    Float, PseudoElement, StyleEngine, TextTransform, TransformOrigin, ViewportCtx,
    WhiteSpace,
};
use makepad_web_dom::{Dom, Namespace, NodeData, NodeId};
use makepad_web_layout::compute_layout;
use makepad_web_types::{FixedTextMeasurer, Rect, Size};
use std::cmp::Ordering;
use std::collections::HashMap;

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    install_dom_matrix(vm, h);
    install_svg_text_methods(vm, h);
    install_performance_entries(vm, h);
}

// ----- ComputedCSSStyleDeclaration Proxy handler -----

pub(crate) fn css_prop_key(key: &str) -> Option<String> {
    if key == "cssFloat" {
        return Some("float".into());
    }
    if key.is_empty() || key.starts_with("--") || !key.is_ascii() {
        return None;
    }
    let mut name = String::with_capacity(key.len() + 4);
    for c in key.chars() {
        if c.is_ascii_uppercase() {
            name.push('-');
            name.push(c.to_ascii_lowercase());
        } else {
            name.push(c);
        }
    }
    if let Some(rest) = name.strip_prefix("webkit-") {
        name = format!("-webkit-{rest}");
    }
    let internal = matches!(name.as_str(), "border-spacing-h" | "border-spacing-v");
    let supported = is_supported_property(&name)
        || crate::svg_embed::is_svg_presentation_prop(&name)
        || matches!(name.as_str(), "transition-behavior" | "animation-composition");
    (!internal && !name.starts_with("--") && supported).then_some(name)
}

pub(crate) fn build_computed_style_handler(vm: &mut Vm) -> ObjId {
    let handler = vm.alloc_object(None, ObjectKind::Ordinary);
    method(vm, handler, "get", 3, |cx, _, a| {
        let target = a[0].as_obj().unwrap();
        let key = cx.to_property_key(a[1])?;
        if a[1].is_symbol() || cx.vm.has_property(target, key) {
            return cx.get_prop(target, key, a[2]);
        }
        let name = cx.to_string(a[1])?;
        if let Ok(index) = name.parse::<u32>() {
            let names = makepad_web_css::computed_longhand_names();
            return Ok(names.get(index as usize).map_or(JsValue::UNDEFINED, |n| cx.vm.new_string(n)));
        }
        match css_prop_key(&name) {
            Some(css) => crate::cssom_js::computed_property(cx, a[0], &css),
            None => Ok(JsValue::UNDEFINED),
        }
    });
    method(vm, handler, "set", 4, |cx, _, a| {
        let target = a[0].as_obj().unwrap();
        let key = cx.to_property_key(a[1])?;
        if !a[1].is_symbol() {
            let name = cx.to_string(a[1])?;
            if &*name == "cssText" || css_prop_key(&name).is_some() {
                return with_host(cx, |vm, h| {
                    Err(h.dom_exception(vm, "NoModificationAllowedError", "Computed styles are read-only"))
                });
            }
        }
        cx.set_prop(target, key, a[2], a[3]).map(JsValue::from_bool)
    });
    method(vm, handler, "has", 2, |cx, _, a| {
        if !a[1].is_symbol() && css_prop_key(&cx.to_string(a[1])?).is_some() {
            return Ok(JsValue::TRUE);
        }
        let key = cx.to_property_key(a[1])?;
        cx.mop_has(a[0].as_obj().unwrap(), key).map(JsValue::from_bool)
    });
    handler
}

// ----- Pseudo-element style adjustment (CSS Pseudo-Elements 4) -----

pub(crate) fn pseudo_from_code(code: u64) -> Option<PseudoElement> {
    match code {
        1 => Some(PseudoElement::Before),
        2 => Some(PseudoElement::After),
        4 => Some(PseudoElement::FirstLine),
        5 => Some(PseudoElement::FirstLetter),
        6 => Some(PseudoElement::Marker),
        7 => Some(PseudoElement::Placeholder),
        8 => Some(PseudoElement::Selection),
        _ => None,
    }
}

pub(crate) fn adjust_pseudo_display(which: PseudoElement, style: &mut ComputedStyle) {
    match which {
        PseudoElement::FirstLine => {
            style.box_style.display = Display::Inline;
            style.box_style.float = Float::None;
        }
        PseudoElement::FirstLetter => {
            style.box_style.display = if style.box_style.float != Float::None {
                Display::Block
            } else {
                Display::Inline
            };
        }
        PseudoElement::Before | PseudoElement::After => {
            if let Some(ext) = style.box_style.ext.as_mut() {
                match ext.display_css {
                    Some("block math") => {
                        ext.display_css = None;
                        style.box_style.display = Display::Block;
                    }
                    Some("math" | "inline math") => {
                        ext.display_css = None;
                        style.box_style.display = Display::Inline;
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

// ----- Child-iframe getComputedStyle -----

fn frame_viewport_size(h: &WebHost, iframe: NodeId) -> Size {
    if let Some(l) = h.paint_tree.find(layout_id(iframe)) {
        if l.content_box.width > 0.0 || l.content_box.height > 0.0 {
            return Size::new(l.content_box.width, l.content_box.height);
        }
    }
    let attr_px = |k: &str, def: f32| {
        h.page.dom.get_attr(iframe, k).and_then(|s| s.trim().trim_end_matches("px").parse::<f32>().ok()).unwrap_or(def)
    };
    Size::new(attr_px("width", 300.0), attr_px("height", 150.0))
}

fn build_doc_engine(dom: &Dom, doc: NodeId) -> StyleEngine {
    let hints = presentational_hints(dom, doc);
    let mut engine = StyleEngine::new();
    if !hints.rules.is_empty() {
        engine.add_author_stylesheet(hints);
    }
    for n in dom.descendants(doc) {
        if dom.element_data(n).is_some_and(|e| e.is_html("style")) {
            let css = crate::scripts::child_text_content(dom, n);
            if !css.trim().is_empty() {
                engine.add_author_stylesheet(parse_stylesheet(&css));
            }
        }
    }
    engine
}

/// Computes `getComputedStyle(n, pseudo)[key]` for an element inside a connected child `<iframe>`.
pub(crate) fn iframe_computed_property(h: &WebHost, n: NodeId, pseudo: u64, key: &str) -> Option<String> {
    let dom = &h.page.dom;
    let doc = h.owner_document(n);
    if doc == h.page.doc {
        return None;
    }
    let &iframe = h.frames.by_doc.get(&doc)?;
    if !h.frames.by_iframe.get(&iframe).is_some_and(|f| f.active) {
        return None;
    }
    // Verify the iframe chain is connected to the active document tree.
    let mut cur = iframe;
    for _ in 0..16 {
        if dom.is_connected(h.page.doc, cur) {
            break;
        }
        let parent_doc = h.owner_document(cur);
        cur = *h.frames.by_doc.get(&parent_doc)?;
    }
    if !dom.is_connected(h.page.doc, cur) || !dom.is_connected(doc, n) {
        return None;
    }
    if let Some(extra) = crate::anim_extra::computed_extra_prop(dom, n, key) {
        return Some(extra);
    }
    let frame_vp = frame_viewport_size(h, iframe);
    let vp = ViewportCtx {
        width: frame_vp.width,
        height: frame_vp.height,
        dpi: h.dpi,
        dark_mode: h.dark_mode,
    };
    let has_doctype = dom.children(doc).any(|c| matches!(dom.node(c).map(|d| &d.data), Some(NodeData::Doctype(_))));
    let mut engine = build_doc_engine(dom, doc);
    if !has_doctype && dom.document_element(doc) != Some(n) {
        engine.add_author_stylesheet(parse_stylesheet("html { height: 100%; }"));
    }
    let base_styles = compute_styles(dom, doc, &engine, &h.shadow, vp, &HashMap::new());
    let mut styles = Styles {
        elements: base_styles.elements.clone(),
        before: base_styles.before.clone(),
        after: base_styles.after.clone(),
        marker: base_styles.marker.clone(),
        containers: base_styles.containers.clone(),
        max_container_depth: base_styles.max_container_depth,
    };
    if base_styles.elements.values().any(|s| s.box_style.anim.is_some()) {
        let mut anims = AnimationEngine::default();
        let empty = Styles::default();
        let now = h.clock.anim_now();
        anims.reconcile(dom, &empty, &empty, &base_styles, &styles, &engine, &h.shadow.shadow_engines, vp, now, false, h.config.max_animations);
        anims.sample(dom, &base_styles, &mut styles, &engine, vp, now);
    }
    let base_el = styles.elements.get(&n).cloned().or_else(|| {
        dom.element_data(n)?;
        let mut chain = vec![n];
        let mut st = None;
        for a in dom.ancestors(n) {
            if dom.element_data(a).is_none() {
                break;
            }
            if let Some(s) = styles.elements.get(&a) {
                st = Some(s.clone());
                break;
            }
            chain.push(a);
        }
        for &node in chain.iter().rev() {
            let inline = dom.element_data(node).and_then(|e| e.attr("style")).map(parse_inline_style).unwrap_or_default();
            st = Some(engine.compute_style(DomElement::new(dom, node), st.as_ref(), &inline, vp));
        }
        st
    })?;
    let style = if pseudo == 0 {
        base_el
    } else if let Some(which) = pseudo_from_code(pseudo) {
        let mut ps = engine
            .compute_pseudo_style(DomElement::new(dom, n), which, &base_el, vp)
            .unwrap_or_else(|| ComputedStyle {
                inherited: base_el.inherited.clone(),
                box_style: Default::default(),
                custom_properties: base_el.custom_properties.clone(),
            });
        adjust_pseudo_display(which, &mut ps);
        ps
    } else {
        return Some(String::new());
    };
    let mut measurer = FixedTextMeasurer;
    let built = build_input(
        doc,
        BuildContext {
            dom,
            styles: &styles,
            pictures: &h.page.pictures,
            shadow: &h.shadow,
            focus: None,
            caret: 0,
            measurer: &mut measurer,
        },
    );
    let paint_tree = built.root.as_ref().map(|root| compute_layout(root, frame_vp, &mut measurer));
    let layout = if pseudo == 0 && style.box_style.display != Display::Contents {
        paint_tree.as_ref().and_then(|pt| pt.find(layout_id(n)))
    } else {
        None
    };
    let cb = layout
        .and_then(|l| paint_tree.as_ref().and_then(|pt| l.parent.map(|p| &pt.nodes[p])))
        .map_or(frame_vp, |p| Size::new(p.content_box.width, p.content_box.height));
    let grid = layout.and_then(|l| l.grid_tracks.as_ref().map(|(c, r)| (c.as_slice(), r.as_slice())));
    Some(serialize_computed_property_with_grid(
        &style,
        layout.map(|l| l.border_box),
        layout.map(|l| l.content_box),
        cb,
        grid,
        key,
    ))
}

// ----- SVGTextContentElement methods -----

fn svg_text_utf16_count(h: &WebHost, n: NodeId) -> usize {
    fn walk(h: &WebHost, node: NodeId, count: &mut usize) {
        for child in h.page.dom.children(node) {
            match h.page.dom.node(child).map(|d| &d.data) {
                Some(NodeData::Text(t)) => *count += t.encode_utf16().count(),
                Some(NodeData::Element(_)) => {
                    if !h.styles.elements.get(&child).is_some_and(|s| s.box_style.display == Display::None) {
                        walk(h, child, count);
                    }
                }
                _ => {}
            }
        }
    }
    let mut count = 0;
    walk(h, n, &mut count);
    count
}

fn install_svg_text_methods(vm: &mut Vm, h: &WebHost) {
    let Some(&svg_proto) = h.protos.get("SVGElement") else { return };
    method(vm, svg_proto, "getNumberOfChars", 0, |cx, t, _| {
        with_host(cx, |vm, h| {
            let n = h.node(vm, t, HostClass::Node)?;
            h.ensure_layout_for_js();
            if h.styles.elements.get(&n).is_some_and(|s| s.box_style.display == Display::None) {
                return Ok(JsValue::number(0.0));
            }
            Ok(JsValue::number(svg_text_utf16_count(h, n) as f64))
        })
    });
    method(vm, svg_proto, "getStartPositionOfChar", 1, |cx, t, a| {
        let idx = cx.to_uint32(arg(a, 0))? as usize;
        with_host(cx, |vm, h| {
            let n = h.node(vm, t, HostClass::Node)?;
            h.ensure_layout_for_js();
            let total = if h.styles.elements.get(&n).is_some_and(|s| s.box_style.display == Display::None) {
                0
            } else {
                svg_text_utf16_count(h, n)
            };
            if idx >= total {
                return Err(h.dom_exception(vm, "IndexSizeError", "Character index out of range"));
            }
            let base_x = h.page.dom.get_attr(n, "x").and_then(|s| s.trim().parse::<f64>().ok()).unwrap_or(0.0);
            let base_y = h.page.dom.get_attr(n, "y").and_then(|s| s.trim().parse::<f64>().ok()).unwrap_or(0.0);
            let font_size = h.styles.elements.get(&n).map_or(16.0, |s| f64::from(s.inherited.font_size));
            let pt = vm.new_object();
            field(vm, pt, "x", JsValue::number(base_x + (idx as f64) * (font_size * 0.6)));
            field(vm, pt, "y", JsValue::number(base_y));
            Ok(JsValue::from_obj(pt))
        })
    });
}

// ----- Performance resource entries -----

fn install_performance_entries(vm: &mut Vm, h: &WebHost) {
    let Some(&perf) = h.protos.get("Performance") else { return };
    method(vm, perf, "getEntries", 0, |cx, _, _| resource_entries(cx, None, None));
    method(vm, perf, "getEntriesByType", 1, |cx, _, a| {
        let ty = cx.to_string(arg(a, 0))?.to_string();
        resource_entries(cx, Some(&ty), None)
    });
    method(vm, perf, "getEntriesByName", 1, |cx, _, a| {
        let name = cx.to_string(arg(a, 0))?.to_string();
        let ty = if a.len() > 1 && !a[1].is_undefined() {
            Some(cx.to_string(a[1])?.to_string())
        } else {
            None
        };
        resource_entries(cx, ty.as_deref(), Some(&name))
    });
}

fn resource_entries(cx: &mut JsContext, entry_type: Option<&str>, name_filter: Option<&str>) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        if let Some(t) = entry_type {
            if t != "resource" {
                return Ok(JsValue::from_obj(vm.new_array(Vec::new())));
            }
        }
        let mut urls: Vec<String> = Vec::new();
        for u in h.page.image_urls.keys() {
            if !u.is_empty() && !urls.contains(u) {
                urls.push(u.clone());
            }
        }
        for u in &h.page.requested_css {
            if !u.is_empty() && !urls.contains(u) {
                urls.push(u.clone());
            }
        }
        let mark = vm.temp_roots.len();
        let mut items = Vec::new();
        for url in urls {
            if name_filter.is_some_and(|n| n != url) {
                continue;
            }
            let obj = vm.new_object();
            vm.temp_roots.push(JsValue::from_obj(obj));
            let s = vm.new_string(&url);
            field(vm, obj, "name", s);
            let rt = vm.new_string("resource");
            field(vm, obj, "entryType", rt);
            field(vm, obj, "startTime", JsValue::number(0.0));
            field(vm, obj, "duration", JsValue::number(0.0));
            items.push(JsValue::from_obj(obj));
        }
        let arr = JsValue::from_obj(vm.new_array(items));
        vm.temp_roots.truncate(mark);
        Ok(arr)
    })
}

// ----- Minimal DOMMatrixReadOnly / DOMMatrix -----

fn parse_matrix_nums(s: &str) -> Option<Vec<f64>> {
    let inner = s.split('(').nth(1)?.strip_suffix(')')?;
    inner.split(',').map(|p| p.trim().parse::<f64>().ok()).collect()
}

fn matrix_from_css_string(s: &str) -> Option<([f64; 16], bool)> {
    let t = s.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("none") {
        return Some(([1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1.], true));
    }
    let lower = t.to_ascii_lowercase();
    if lower.starts_with("matrix(") && t.ends_with(')') {
        let v = parse_matrix_nums(t)?;
        if v.len() == 6 {
            return Some(([v[0], v[1], 0., 0., v[2], v[3], 0., 0., 0., 0., 1., 0., v[4], v[5], 0., 1.], true));
        }
    }
    if lower.starts_with("matrix3d(") && t.ends_with(')') {
        let v = parse_matrix_nums(t)?;
        if v.len() == 16 {
            let mut m = [0.0; 16];
            m.copy_from_slice(&v);
            return Some((m, false));
        }
    }
    // Fall back to makepad_web_css transform parsing for general transform lists.
    let (mut dom, root) = Dom::new_document();
    let el = dom.create_element(Namespace::Html, "div");
    let _ = dom.append_child(root, el);
    let inline = parse_inline_style(&format!("transform: {t}"));
    let style = StyleEngine::new().compute_style(DomElement::new(&dom, el), None, &inline, ViewportCtx::default());
    if style.box_style.transform.is_empty() {
        return None;
    }
    let origin = TransformOrigin::default();
    if let Some(mat3d) = resolve_transform_matrix3d(&style.box_style.transform, &origin, Rect::ZERO) {
        let mut m = [0.0; 16];
        for (dst, &src) in m.iter_mut().zip(&mat3d) {
            *dst = f64::from(src);
        }
        return Some((m, false));
    }
    let m2 = resolve_transform_matrix(&style.box_style.transform, &origin, Rect::ZERO)?;
    let [a, b, c, d, e, f] = m2.map(f64::from);
    Some(([a, b, 0., 0., c, d, 0., 0., 0., 0., 1., 0., e, f, 0., 1.], true))
}

fn fill_matrix_obj(vm: &mut Vm, obj: ObjId, m: [f64; 16], is_2d: bool) {
    const NAMES: [&str; 16] = [
        "m11", "m12", "m13", "m14", "m21", "m22", "m23", "m24",
        "m31", "m32", "m33", "m34", "m41", "m42", "m43", "m44",
    ];
    for (name, val) in NAMES.iter().zip(m) {
        field(vm, obj, name, JsValue::number(val));
    }
    for (alias, idx) in [("a", 0), ("b", 1), ("c", 4), ("d", 5), ("e", 12), ("f", 13)] {
        field(vm, obj, alias, JsValue::number(m[idx]));
    }
    field(vm, obj, "is2D", JsValue::from_bool(is_2d));
    let ident = [1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1.];
    field(vm, obj, "isIdentity", JsValue::from_bool(m == ident));
}

fn construct_dom_matrix(cx: &mut JsContext, proto_name: &'static str, a: &[JsValue]) -> JsResult<JsValue> {
    let mut m = [1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1.];
    let mut is_2d = true;
    let init = arg(a, 0);
    if !init.is_undefined() {
        if init.is_string() {
            let s = cx.to_string(init)?;
            let Some((parsed, d2)) = matrix_from_css_string(&s) else {
                return with_host(cx, |vm, h| Err(h.dom_exception(vm, "SyntaxError", "Invalid transform string")));
            };
            (m, is_2d) = (parsed, d2);
        } else if init.is_object() {
            let len_v = prop(cx, init, "length")?;
            if !len_v.is_undefined() {
                let len = cx.to_uint32(len_v)? as usize;
                let mut vals = Vec::with_capacity(len);
                for i in 0..len {
                    let elem = cx.get_index(init, i)?;
                    vals.push(cx.to_number(elem)?);
                }
                if len == 6 {
                    m = [vals[0], vals[1], 0., 0., vals[2], vals[3], 0., 0., 0., 0., 1., 0., vals[4], vals[5], 0., 1.];
                } else if len == 16 {
                    m.copy_from_slice(&vals);
                    is_2d = false;
                } else {
                    return Err(cx.vm.type_error("DOMMatrix sequence must have 6 or 16 elements"));
                }
            } else {
                const NAMES: [&str; 16] = [
                    "m11", "m12", "m13", "m14", "m21", "m22", "m23", "m24",
                    "m31", "m32", "m33", "m34", "m41", "m42", "m43", "m44",
                ];
                for (i, name) in NAMES.iter().enumerate() {
                    let v = prop(cx, init, name)?;
                    if !v.is_undefined() {
                        m[i] = cx.to_number(v)?;
                    }
                }
                for (alias, idx) in [("a", 0), ("b", 1), ("c", 4), ("d", 5), ("e", 12), ("f", 13)] {
                    let v = prop(cx, init, alias)?;
                    if !v.is_undefined() {
                        m[idx] = cx.to_number(v)?;
                    }
                }
                let d2 = prop(cx, init, "is2D")?;
                if !d2.is_undefined() {
                    is_2d = cx.vm.truthy(d2);
                }
            }
        }
    }
    let proto = with_host(cx, |_, h| Ok(h.protos[proto_name]))?;
    let obj = cx.vm.alloc_object(Some(proto), ObjectKind::Ordinary);
    fill_matrix_obj(cx.vm, obj, m, is_2d);
    Ok(JsValue::from_obj(obj))
}

fn install_dom_matrix(vm: &mut Vm, h: &mut WebHost) {
    let ro_proto = vm.alloc_object(Some(vm.realm.object_proto), ObjectKind::Ordinary);
    let ro_tag = vm.new_string("DOMMatrixReadOnly");
    vm.define_value(ro_proto, Atom::SYM_TO_STRING_TAG, ro_tag, PropFlags(PropFlags::CONFIGURABLE));
    let rw_proto = vm.alloc_object(Some(ro_proto), ObjectKind::Ordinary);
    let rw_tag = vm.new_string("DOMMatrix");
    vm.define_value(rw_proto, Atom::SYM_TO_STRING_TAG, rw_tag, PropFlags(PropFlags::CONFIGURABLE));
    h.protos.insert("DOMMatrixReadOnly", ro_proto);
    h.protos.insert("DOMMatrix", rw_proto);
    for (name, proto) in [("DOMMatrixReadOnly", ro_proto), ("DOMMatrix", rw_proto)] {
        let ctor = vm.new_native_fn(
            name,
            0,
            if name == "DOMMatrix" {
                |cx, _, a| construct_dom_matrix(cx, "DOMMatrix", a)
            } else {
                |cx, _, a| construct_dom_matrix(cx, "DOMMatrixReadOnly", a)
            },
            true,
        );
        vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
        vm.define_value(proto, Atom::CONSTRUCTOR, JsValue::from_obj(ctor), PropFlags::HIDDEN);
        field(vm, vm.global, name, JsValue::from_obj(ctor));
    }
}

// ----- CSS Text 3 & MathML Core text-transform for innerText & Selection.toString() -----

fn to_full_size_kana(ch: char) -> char {
    match ch {
        'ぁ' => 'あ', 'ぃ' => 'い', 'ぅ' => 'う', 'ぇ' => 'え', 'ぉ' => 'お',
        'っ' => 'つ', 'ゃ' => 'や', 'ゅ' => 'ゆ', 'ょ' => 'よ', 'ゎ' => 'わ',
        'ゕ' => 'か', 'ゖ' => 'け',
        'ァ' => 'ア', 'ィ' => 'イ', 'ゥ' => 'ウ', 'ェ' => 'エ', 'ォ' => 'オ',
        'ッ' => 'ツ', 'ャ' => 'ヤ', 'ュ' => 'ユ', 'ョ' => 'ヨ', 'ヮ' => 'ワ',
        'ヵ' => 'カ', 'ヶ' => 'ケ',
        'ㇰ' => 'ク', 'ㇱ' => 'シ', 'ㇲ' => 'ス', 'ㇳ' => 'ト', 'ㇴ' => 'ヌ',
        'ㇵ' => 'ハ', 'ㇶ' => 'ヒ', 'ㇷ' => 'フ', 'ㇸ' => 'ヘ', 'ㇹ' => 'ホ',
        'ㇺ' => 'ム', 'ㇻ' => 'ラ', 'ㇼ' => 'リ', 'ㇽ' => 'ル', 'ㇾ' => 'レ', 'ㇿ' => 'ロ',
        '\u{1B132}' => '\u{3053}', '\u{1B150}' => '\u{3090}', '\u{1B151}' => '\u{3091}', '\u{1B152}' => '\u{3092}',
        '\u{1B155}' => '\u{30B3}', '\u{1B164}' => '\u{30F0}', '\u{1B165}' => '\u{30F1}', '\u{1B166}' => '\u{30F2}',
        '\u{1B167}' => '\u{30F3}',
        'ｧ' => 'ｱ', 'ｨ' => 'ｲ', 'ｩ' => 'ｳ', 'ｪ' => 'ｴ', 'ｫ' => 'ｵ',
        'ｬ' => 'ﾔ', 'ｭ' => 'ﾕ', 'ｮ' => 'ﾖ', 'ｯ' => 'ﾂ',
        _ => ch,
    }
}

fn to_fullwidth(ch: char) -> char {
    match ch {
        ' ' => '\u{3000}',
        '!'..='~' => char::from_u32(ch as u32 + 0xFEE0).unwrap_or(ch),
        _ => ch,
    }
}

fn to_math_auto_italic(ch: char) -> char {
    let cp = ch as u32;
    let mapped = match cp {
        0x41..=0x5A => 0x1D434 + (cp - 0x41),
        0x61..=0x67 => 0x1D44E + (cp - 0x61),
        0x68 => 0x210E,
        0x69..=0x7A => 0x1D456 + (cp - 0x69),
        0x131 => 0x1D6A4,
        0x237 => 0x1D6A5,
        0x391..=0x3A1 => 0x1D6E2 + (cp - 0x391),
        0x3F4 => 0x1D6F3,
        0x3A3..=0x3A9 => 0x1D6F4 + (cp - 0x3A3),
        0x2207 => 0x1D6FB,
        0x3B1..=0x3C9 => 0x1D6FC + (cp - 0x3B1),
        0x2202 => 0x1D715,
        0x3F5 => 0x1D716,
        0x3D1 => 0x1D717,
        0x3F0 => 0x1D718,
        0x3D5 => 0x1D719,
        0x3F1 => 0x1D71A,
        0x3D6 => 0x1D71B,
        _ => cp,
    };
    char::from_u32(mapped).unwrap_or(ch)
}

fn is_georgian_mkhedruli(ch: char) -> bool {
    let cp = ch as u32;
    (0x10D0..=0x10FA).contains(&cp) || (0x10FD..=0x10FF).contains(&cp)
}

fn is_georgian_mtavruli(ch: char) -> bool {
    let cp = ch as u32;
    (0x1C90..=0x1CBA).contains(&cp) || (0x1CBD..=0x1CBF).contains(&cp)
}

fn is_word_connector(ch: char) -> bool {
    matches!(ch, '_' | '\'' | '\u{2019}' | '\u{00B7}' | '\u{0387}' | '\u{05F4}' | '\u{2027}')
        || matches!(ch as u32, 0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F)
}

fn push_uppercase(out: &mut String, ch: char) {
    if is_georgian_mkhedruli(ch) {
        if let Some(m) = char::from_u32(ch as u32 + 0x0BC0) {
            out.push(m);
            return;
        }
    }
    out.extend(ch.to_uppercase());
}

fn push_lowercase(out: &mut String, ch: char) {
    if is_georgian_mtavruli(ch) {
        if let Some(m) = char::from_u32(ch as u32 - 0x0BC0) {
            out.push(m);
            return;
        }
    }
    out.extend(ch.to_lowercase());
}

fn apply_transform(out: &mut String, text: &str, style: Option<&ComputedStyle>, cap: &mut bool, single_char_elem: bool) {
    let Some(style) = style else {
        for ch in text.chars() {
            out.push(ch);
            if ch.is_alphanumeric() {
                *cap = false;
            } else if !is_word_connector(ch) {
                *cap = true;
            }
        }
        return;
    };
    let extra = style
        .inherited
        .ext
        .as_ref()
        .and_then(|e| e.text_transform_css.as_deref())
        .unwrap_or("");
    if extra == "math-auto" {
        if single_char_elem {
            for ch in text.chars() {
                out.push(to_math_auto_italic(ch));
            }
            return;
        }
        out.push_str(text);
        return;
    }
    let fw = extra.split_ascii_whitespace().any(|w| w == "full-width");
    let fsk = extra.split_ascii_whitespace().any(|w| w == "full-size-kana");
    let start = out.len();
    for ch in text.chars() {
        match style.inherited.text_transform {
            TextTransform::Uppercase => push_uppercase(out, ch),
            TextTransform::Lowercase => push_lowercase(out, ch),
            TextTransform::Capitalize => {
                if *cap && ch.is_alphanumeric() {
                    // Georgian Mkhedruli has no Unicode titlecase mapping (stays unchanged).
                    if is_georgian_mkhedruli(ch) {
                        out.push(ch);
                    } else {
                        out.extend(ch.to_uppercase());
                    }
                    *cap = false;
                } else {
                    out.push(ch);
                    if ch.is_alphanumeric() {
                        *cap = false;
                    } else if !is_word_connector(ch) {
                        *cap = true;
                    }
                }
            }
            TextTransform::None => out.push(ch),
        }
        if style.inherited.text_transform != TextTransform::Capitalize {
            if ch.is_alphanumeric() {
                *cap = false;
            } else if !is_word_connector(ch) {
                *cap = true;
            }
        }
    }
    if fw || fsk {
        let mapped: String = out[start..]
            .chars()
            .map(|c| {
                let c = if fsk { to_full_size_kana(c) } else { c };
                if fw { to_fullwidth(c) } else { c }
            })
            .collect();
        out.truncate(start);
        out.push_str(&mapped);
    }
}

/// Determines whether inline element `n` starts at a word boundary by checking
/// the last character of preceding text inside its nearest non-inline ancestor.
fn starts_at_word_boundary(h: &WebHost, n: NodeId) -> bool {
    if !h.styles.elements.get(&n).is_some_and(|s| s.box_style.display == Display::Inline) {
        return true;
    }
    let dom = &h.page.dom;
    let mut cur = n;
    while let Some(parent) = dom.parent(cur) {
        let mut prev = dom.prev_sibling(cur);
        while let Some(sib) = prev {
            let text = dom.text_content(sib);
            if let Some(last) = text.chars().rev().next() {
                return !last.is_alphanumeric() && !is_word_connector(last);
            }
            prev = dom.prev_sibling(sib);
        }
        if !h.styles.elements.get(&parent).is_some_and(|s| s.box_style.display == Display::Inline) {
            break;
        }
        cur = parent;
    }
    true
}

fn collapses_ws(style: Option<&ComputedStyle>) -> bool {
    style.is_none_or(|s| matches!(s.inherited.white_space, WhiteSpace::Normal | WhiteSpace::NoWrap))
}

pub(crate) fn inner_text_transformed(h: &WebHost, root: NodeId) -> String {
    fn walk(h: &WebHost, node: NodeId, out: &mut String, cap: &mut bool, pending_space: &mut bool) {
        let parent_style = h.styles.elements.get(&node);
        let single_char = h.page.dom.text_content(node).chars().count() == 1;
        let mut c = h.page.dom.first_child(node);
        while let Some(child) = c {
            c = h.page.dom.next_sibling(child);
            if let Some(el) = h.page.dom.element_data(child) {
                if h.styles.elements.get(&child).is_some_and(|s| s.box_style.display == Display::None) {
                    continue;
                }
                if el.ns == Namespace::Html && el.tag == "br" {
                    *pending_space = false;
                    out.push('\n');
                    *cap = true;
                    continue;
                }
                walk(h, child, out, cap, pending_space);
            } else if let Some(NodeData::Text(text)) = h.page.dom.node(child).map(|d| &d.data) {
                if collapses_ws(parent_style) {
                    let mut collapsed = String::with_capacity(text.len());
                    for ch in text.chars() {
                        if matches!(ch, ' ' | '\t' | '\n' | '\r' | '\x0C') {
                            if !out.is_empty() || !collapsed.is_empty() {
                                *pending_space = true;
                            }
                        } else {
                            if *pending_space {
                                collapsed.push(' ');
                                *pending_space = false;
                            }
                            collapsed.push(ch);
                        }
                    }
                    apply_transform(out, &collapsed, parent_style, cap, single_char);
                } else {
                    if *pending_space {
                        out.push(' ');
                        *pending_space = false;
                    }
                    apply_transform(out, text, parent_style, cap, single_char);
                }
            }
        }
    }
    let mut out = String::new();
    let mut cap = starts_at_word_boundary(h, root);
    let mut pending_space = false;
    walk(h, root, &mut out, &mut cap, &mut pending_space);
    out
}

fn utf16_slice(data: &str, start: usize, end: usize) -> String {
    String::from_utf16_lossy(
        &data
            .encode_utf16()
            .skip(start)
            .take(end.saturating_sub(start))
            .collect::<Vec<_>>(),
    )
}

pub(crate) fn selection_to_string_transformed(h: &WebHost, r: LiveRange) -> String {
    let dom = &h.page.dom;
    if r.start == r.end || !same_tree(dom, r.start.node, r.end.node) {
        return String::new();
    }
    let mut out = String::new();
    let mut cap = true;
    let emit = |h: &WebHost, text_node: NodeId, text: &str, out: &mut String, cap: &mut bool| {
        let parent = h.page.dom.parent(text_node);
        let style = parent.and_then(|p| h.styles.elements.get(&p));
        if parent.is_some_and(|p| h.styles.elements.get(&p).is_some_and(|s| s.box_style.display == Display::None)) {
            return;
        }
        let single_char = parent.is_some_and(|p| h.page.dom.text_content(p).chars().count() == 1);
        apply_transform(out, text, style, cap, single_char);
    };
    if r.start.node == r.end.node {
        if let Some(NodeData::Text(t)) = dom.node(r.start.node).map(|d| &d.data) {
            emit(h, r.start.node, &utf16_slice(t, r.start.offset, r.end.offset), &mut out, &mut cap);
            return out;
        }
    }
    let root = crate::ranges::common(dom, r.start.node, r.end.node);
    for n in std::iter::once(root).chain(dom.descendants(root)) {
        if n == root && !dom.node(n).is_some_and(|d| d.is_text()) {
            continue;
        }
        let Some(NodeData::Text(t)) = dom.node(n).map(|d| &d.data) else { continue };
        let Some(parent) = dom.parent(n) else { continue };
        let idx = std::iter::successors(dom.prev_sibling(n), |&s| dom.prev_sibling(s)).count();
        let before_n = RangePoint::new(parent, idx);
        let after_n = RangePoint::new(parent, idx + 1);
        let total = t.encode_utf16().count();
        if n == r.start.node {
            emit(h, n, &utf16_slice(t, r.start.offset, total), &mut out, &mut cap);
        } else if n == r.end.node {
            emit(h, n, &utf16_slice(t, 0, r.end.offset), &mut out, &mut cap);
        } else if compare(dom, r.start, before_n) != Ordering::Greater
            && compare(dom, after_n, r.end) != Ordering::Greater
        {
            emit(h, n, t, &mut out, &mut cap);
        }
    }
    out
}
