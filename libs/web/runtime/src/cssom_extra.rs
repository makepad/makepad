//! Extended CSSOM & CSSOM View runtime helpers:
//! - Read-only `ComputedCSSStyleDeclaration` Proxy handler
//! - Child-iframe `getComputedStyle` (per-frame stylesheets, viewport, layout & keyframes)
//! - Geometry Interfaces (`DOMMatrix`, `DOMPoint`, `DOMRect`, `DOMQuad`) in `geometry.rs`
//! - `Performance` resource-timing entry queries (`getEntries*`)
//! - CSS Text 3 / MathML Core `text-transform` for `HTMLElement.innerText` & `Selection.toString()`
#![forbid(unsafe_code)]

use crate::dom_adapter::DomElement;
use crate::js_host::{arg, field, method, host_parts, with_host, HostClass, WebHost};
use crate::ranges::{for_each_text, same_tree, LiveRange};
use crate::tree_build::{build_input, layout_id, BuildContext, Styles};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, ObjId};
use crate::paint_worklet_css::parse_inline_style;
use makepad_web_css::style::is_supported_property;
use makepad_web_css::{
    serialize_computed_property_with_grid_range, ComputedStyle, Content, Display,
    Float, LengthOrAuto, LengthPercentage, PseudoElement, TextTransform, ViewportCtx,
};
use makepad_web_dom::{Namespace, NodeData, NodeId};
use makepad_web_layout::compute_layout;
use makepad_web_types::{FixedTextMeasurer, Size};
use std::borrow::Cow;

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    geometry::install(vm, h);
    crate::svg_geometry_js::install(vm, h);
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
    let mut name = makepad_web_css::cssom::dashed_name(key);
    if name.starts_with("webkit-") {
        name.insert(0, '-');
    }
    let internal = matches!(name.as_str(), "border-spacing-h" | "border-spacing-v");
    let supported = is_supported_property(&name)
        || crate::svg_embed::is_svg_presentation_prop(&name)
        || matches!(name.as_str(), "transition-behavior" | "animation-composition");
    (!internal && !name.starts_with("--") && supported).then_some(name)
}

pub(crate) fn build_computed_style_handler(vm: &mut Vm) -> ObjId {
    let handler = vm.alloc_ordinary(None);
    method(vm, handler, "get", 3, |cx, _, a| {
        let target = a[0].as_obj().unwrap();
        let key = cx.to_property_key(a[1])?;
        if a[1].is_symbol() || cx.vm.has_property(target, key) {
            return cx.get_prop(target, key, a[2]);
        }
        let name = cx.to_string(a[1])?;
        if let Ok(index) = name.parse::<u32>() {
            return Ok(crate::cssom_js::computed_entry(cx, a[0], Some(index as usize))?.unwrap_or(JsValue::UNDEFINED));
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

/// `getComputedStyle` pseudo-element codes. The reserved slots are the element
/// itself (0) and an invalid pseudo (3). `::backdrop` (9) cascades separately.
const PSEUDOS: &[Option<PseudoElement>] = {
    use PseudoElement::*;
    &[
        None, Some(Before), Some(After), None, Some(FirstLine), Some(FirstLetter),
        Some(Marker), Some(Placeholder), Some(Selection), Some(Backdrop),
        Some(ScrollMarkerGroup), Some(ScrollMarker), Some(ScrollButtonAny),
        Some(ScrollButtonUp), Some(ScrollButtonDown), Some(ScrollButtonLeft), Some(ScrollButtonRight),
        Some(ScrollButtonBlockStart), Some(ScrollButtonBlockEnd),
        Some(ScrollButtonInlineStart), Some(ScrollButtonInlineEnd),
        Some(Column), Some(ColumnScrollMarker), Some(TargetText), Some(SearchText),
        Some(SpellingError), Some(GrammarError), Some(FileSelectorButton), Some(PickerSelect),
    ]
};

pub(crate) fn pseudo_from_code(code: u64) -> Option<PseudoElement> {
    let element = *PSEUDOS.get(usize::try_from(code).ok()?)?;
    element.filter(|e| *e != PseudoElement::Backdrop)
}

pub(crate) fn pseudo_code(name: &str) -> u64 {
    if !name.starts_with(':') { return 0; }
    let single = !name.starts_with("::");
    // CSS2's four pseudo-elements also accept a single colon.
    let codes = if single { &PSEUDOS[..6] } else { PSEUDOS };
    codes.iter().position(|pseudo| pseudo.is_some_and(|p| {
        let css = p.css_name();
        name.eq_ignore_ascii_case(if single { &css[1..] } else { css })
    })).map_or(3, |i| i as u64)
}

/// `window.getComputedStyle(elt, pseudoElt)`: a read-only declaration Proxy whose id holds
/// the element and, in bits 32 and up, the `pseudo_code`.
pub(crate) fn install_get_computed_style(vm: &mut Vm) {
    method(vm, vm.global, "getComputedStyle", 1, |cx, t, a| {
        crate::window_attributes::receiver(cx, t, true)?;
        let pseudo = match arg(a, 1) {
            v if v.is_undefined() || v.is_null() => 0,
            v => {
                let name = cx.to_string(v)?;
                with_host(cx, |_, h| Ok(h.vt_pseudo_code(&name).or_else(|| h.highlight_code(&name))))?.unwrap_or_else(|| pseudo_code(&name))
            }
        };
        let (vm, h) = host_parts(cx)?;
        let el = arg(a, 0);
        let n = h.node(vm, el, HostClass::Node)?;
        if h.page.dom.element_data(n).is_none() {
            return Err(vm.type_error("Expected an element"));
        }
        let target = h.alloc(vm, HostClass::ComputedStyle, u64::from(n.0.get()) | pseudo << 32, vec![el]);
        vm.temp_roots.push(target);
        let proxy = vm.alloc_proxy(target.as_obj(), Some(h.realm_intrinsics(vm).computed_style_handler), false, false);
        vm.temp_roots.pop();
        Ok(JsValue::from_obj(proxy))
    });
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
            // `normal` computes to `none` on these (CSS Content 3 §2).
            if style.box_style.misc.content == Content::Normal { style.box_style.misc_mut().content = Content::None; }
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

/// A pseudo-element with no matching rule inherits from the originating element.
pub(crate) fn inherited_pseudo(element: &ComputedStyle) -> ComputedStyle {
    ComputedStyle {
        inherited: element.inherited.clone(),
        box_style: Default::default(),
        custom_properties: element.custom_properties.clone(),
    }
}

impl Styles {
    pub(crate) fn cached_pseudo(&self, n: NodeId, which: PseudoElement) -> Option<&ComputedStyle> {
        match which {
            PseudoElement::Before => self.before.get(&n),
            PseudoElement::After => self.after.get(&n),
            PseudoElement::Marker => self.marker.get(&n),
            _ => None,
        }
    }

    /// The elements skipped below `display: none`, from `n` up to the nearest styled ancestor.
    pub(crate) fn unstyled_chain(&self, dom: &makepad_web_dom::Dom, n: NodeId) -> (Vec<NodeId>, Option<(NodeId, &ComputedStyle)>) {
        let mut chain = vec![n];
        for a in dom.ancestors(n) {
            if dom.element_data(a).is_none() {
                break;
            }
            if let Some(s) = self.elements.get(&a) {
                return (chain, Some((a, s)));
            }
            chain.push(a);
        }
        (chain, None)
    }
}

// ----- Child-iframe getComputedStyle -----

/// Computes `getComputedStyle(n, pseudo)[key]` for an element inside a connected child `<iframe>`,
/// reading live styles and animations from the frame's [`FrameRenderState`].
pub(crate) fn iframe_computed_property(h: &mut WebHost, n: NodeId, pseudo: u64, key: &str) -> Option<String> {
    let doc = h.owner_document(n);
    if doc == h.page.doc {
        return None;
    }
    let &iframe = h.frames.by_doc.get(&doc)?;
    if !h.frames.by_iframe.get(&iframe).is_some_and(|f| f.active) {
        return None;
    }
    if !h.is_in_active_doc(iframe) || !h.page.dom.is_connected(doc, n) {
        return None;
    }
    if let Some(extra) = crate::anim_extra::computed_extra_prop(&h.page.dom, n, key) {
        return Some(extra);
    }
    h.ensure_frame_styled(iframe);
    let frame_vp = h.frame_viewport_size(iframe);
    let vp = ViewportCtx {
        width: frame_vp.width,
        height: frame_vp.height,
        dpi: h.dpi,
        dark_mode: h.prefers_dark_in(Some(iframe)),
    };
    let dom = &h.page.dom;
    let frame = h.frames.by_iframe.get(&iframe)?;
    let styles = &frame.render.styles;
    let engine = &frame.render.style_engine;
    let element = if let Some(s) = styles.elements.get(&n) {
        Cow::Borrowed(s)
    } else {
        dom.element_data(n)?;
        let (chain, parent) = styles.unstyled_chain(dom, n);
        let mut style = parent.map(|(_, s)| Cow::Borrowed(s));
        for &node in chain.iter().rev() {
            let inline = dom.element_data(node).and_then(|e| e.attr("style")).map(parse_inline_style).unwrap_or_default();
            style = Some(Cow::Owned(engine.compute_style(DomElement::new(dom, node), style.as_deref(), &inline, vp)));
        }
        style?
    };
    let style = if pseudo == 0 {
        element
    } else if let Some(which) = pseudo_from_code(pseudo) {
        if let Some(s) = styles.cached_pseudo(n, which) {
            Cow::Borrowed(s)
        } else {
            let mut s = engine.compute_pseudo_style(DomElement::new(dom, n), which, &element, vp)
                .unwrap_or_else(|| inherited_pseudo(&element));
            adjust_pseudo_display(which, &mut s);
            Cow::Owned(s)
        }
    } else {
        return Some(String::new());
    };
    let has_doctype = dom.children(doc).any(|c| matches!(dom.node(c).map(|d| &d.data), Some(NodeData::Doctype(_))));
    let quirks_html = dom.document_element(doc).filter(|html| {
        !has_doctype && *html != n && styles.elements.get(html).is_some_and(|s| s.box_style.height == LengthOrAuto::Auto)
    });
    let fallback_tree = if quirks_html.is_some() || frame.render.paint_tree.nodes.is_empty() {
        let mut measurer = FixedTextMeasurer;
        let mut layout_styles = Cow::Borrowed(styles);
        if let Some(html) = quirks_html {
            // Replaced roots already consult this height when building the layout input.
            let root = layout_styles.to_mut().elements.get_mut(&html)?;
            root.box_style.height = LengthOrAuto::Length(LengthPercentage::Percent(100.0));
        }
        let built = build_input(
            doc,
            BuildContext {
                dom,
                styles: &layout_styles,
                url: h.active_doc_url(),
                pictures: &h.page.pictures,
                shadow: &h.shadow,
                selected: &h.attrs.option_selected,
                focus: h.input.focus,
                caret: h.input.caret,
                measurer: &mut measurer,
            },
        );
        built.root.as_ref().map(|root| compute_layout(root, frame_vp, &mut measurer))
    } else {
        None
    };
    let paint_tree = fallback_tree.as_ref().or_else(|| (!frame.render.paint_tree.nodes.is_empty()).then_some(&*frame.render.paint_tree));
    let layout = if pseudo == 0 && style.box_style.display != Display::Contents {
        paint_tree.and_then(|pt| pt.find(layout_id(n)))
    } else {
        None
    };
    let cb = layout
        .and_then(|l| paint_tree.and_then(|pt| l.parent.map(|p| &pt.nodes[p])))
        .map_or(frame_vp, |p| Size::new(p.content_box.width, p.content_box.height));
    // Only a flex or grid item's trimmed margin resolves to zero (CSS Box 4 §3.2).
    let item = dom.parent(n).and_then(|p| styles.elements.get(&p)).is_some_and(|p| matches!(p.box_style.display,
        Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid));
    if item && layout.is_some_and(|l| crate::cssom_js::trimmed_margin(l, key)) {
        return Some("0px".into());
    }
    let grid = layout.and_then(crate::cssom_js::used_grid);
    let value = serialize_computed_property_with_grid_range(
        &style,
        layout.map(|l| l.border_box),
        layout.map(|l| l.content_box),
        cb,
        grid,
        key,
    );
    Some(crate::paint_worklet_css::unspell_computed(value, &style))
}

// ----- Performance resource entries -----

fn install_performance_entries(vm: &mut Vm, h: &WebHost) {
    let Some(perf) = h.try_bootstrap_root_proto("Performance") else { return };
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
    let (vm, h) = host_parts(cx)?;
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
        // A load with request modifiers is keyed `<url>\0<modifiers>`.
        let u = u.split('\0').next().unwrap_or_default();
        if !u.is_empty() && !urls.iter().any(|x| x == u) {
            urls.push(u.to_string());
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
}

#[path = "geometry.rs"] pub(crate) mod geometry;
#[path = "cssom_text_transform.rs"] mod text_xform;
pub(crate) use text_xform::{inner_text_transformed, selection_to_string_transformed, skips_text};
