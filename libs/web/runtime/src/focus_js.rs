#![forbid(unsafe_code)]
//! `focus()` and `blur()`: what can take the focus (HTML's focusable areas), what a shadow host
//! that delegates gives it to, and the `FocusEvent`s of a change.

use crate::dom_adapter::is_disabled;
use crate::form_build::input_type;
use crate::events_js::LiveEvent;
use crate::js_host::{arg, field, prop, with_host, HostClass, WebHost};
use makepad_js::{error::JsResult, vm::Vm, JsContext, JsValue};
use makepad_web_css::{Display, Visibility};
use makepad_web_dom::{Namespace, NodeId};

/// Whether `n` is a focusable area: an element that takes the focus by itself, by `tabindex` or
/// as an editing host, while it is rendered, enabled and not inert. Walks its ancestors.
pub(crate) fn is_focusable(h: &WebHost, n: NodeId) -> bool {
    let dom = &h.page.dom;
    let Some(e) = dom.element_data(n) else { return false };
    if delegates(h, n) || is_disabled(dom, n) { return false; }
    let link = || e.attr("href").is_some() || e.ns == Namespace::Svg && e.attr("xlink:href").is_some();
    let by_itself = match e.tag.as_str() {
        "a" if matches!(e.ns, Namespace::Html | Namespace::Svg) => link(),
        _ if e.ns != Namespace::Html => false,
        "area" => link() && crate::elem_image_map::image_of(h, n).is_some_and(|img| is_rendered(h, img)),
        "button" | "select" | "textarea" | "iframe" => true,
        "input" => input_type(e) != "hidden",
        "audio" | "video" => e.attr("controls").is_some(),
        "summary" => dom.parent(n).is_some_and(|p| dom.is_element(p, Namespace::Html, "details")
            && dom.children(p).find(|&c| dom.is_element(c, Namespace::Html, "summary")) == Some(n)),
        _ => false,
    };
    (by_itself || e.attr("tabindex").is_some_and(|v| v.trim().parse::<i32>().is_ok())
        || crate::editable::editing_host(h, n).is_some_and(|host| host.0 == n))
        && (e.is_html("area") || is_rendered(h, n)) && !is_inert(h, n)
}

/// Whether `n` is visible and being rendered, which `display: contents` leaves to its children
/// (HTML §6.6.2), or would be if it were not the fallback of a canvas.
fn is_rendered(h: &WebHost, n: NodeId) -> bool {
    let display = |n| crate::cssom_js::element_style(h, n).map(|s| (s.box_style.display, s.inherited.visibility));
    let hides_contents = |n| crate::cssom_js::element_style(h, n).is_some_and(|s| s.box_style.skips_contents());
    if !crate::cssom_js::is_rendered_tree(h, n)
        || display(n).is_some_and(|(_, visibility)| visibility != Visibility::Visible) { return false; }
    let mut at = Some(n);
    while let Some(n) = at {
        if display(n).is_some_and(|(display, _)| display == Display::None) { return false; }
        at = crate::relayout_local::flat_tree_parent(&h.page.dom, &h.shadow, n);
        if at.is_some_and(hides_contents) { return false; }
    }
    true
}

/// Whether `n` is inert, which the UA sheet expresses for the `inert` attribute and modal dialogs.
pub(crate) fn is_inert(h: &WebHost, n: NodeId) -> bool {
    crate::cssom_js::element_style(h, n).is_some_and(|s| is_inert_style(&s))
}

pub(crate) fn is_inert_style(style: &makepad_web_css::ComputedStyle) -> bool {
    style.inherited.ext.as_ref().and_then(|e| e.extra(makepad_web_css::PropId::Interactivity)) == Some("inert")
}

fn delegates(h: &WebHost, host: NodeId) -> bool {
    h.page.dom.shadow_root(host).is_some_and(|root| h.page.dom.shadow_delegates_focus(root))
}

/// The focusable area in the shadow tree of `host` that takes its focus: the first with
/// `autofocus`, else the first.
fn focus_delegate(h: &WebHost, host: NodeId) -> Option<NodeId> {
    let dom = &h.page.dom;
    let root = dom.shadow_root(host).filter(|_| delegates(h, host))?;
    let area = |n: NodeId| is_focusable(h, n).then_some(n).or_else(|| focus_delegate(h, n));
    dom.descendants(root).filter(|&n| dom.has_attr(n, "autofocus")).find_map(area)
        .or_else(|| dom.descendants(root).find_map(area))
}

/// The focused element when the shadow tree of `host`, which delegates, holds it. A child of
/// the host in one of its slots is not in that tree.
fn focused_within(h: &WebHost, host: NodeId) -> Option<NodeId> {
    let root = h.page.dom.shadow_root(host).filter(|_| delegates(h, host))?;
    h.input.focus.filter(|&f| h.page.dom.is_shadow_including_ancestor(root, f))
}

/// `focus()` when `on`, else `blur()`.
pub(crate) fn focus_element(cx: &mut JsContext, t: JsValue, args: &[JsValue], on: bool) -> JsResult<JsValue> {
    let prevent_scroll = if on && arg(args, 0).is_object() {
        let v = prop(cx, arg(args, 0), "preventScroll")?;
        !v.is_undefined() && cx.vm.truthy(v)
    } else { false };
    let change = with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        if !on {
            let n = focused_within(h, n).unwrap_or(n);
            return Ok((h.input.focus == Some(n)).then_some((Some(n), None)));
        }
        // An element of an active child frame's document takes focus as the top document's do.
        if !h.is_in_active_doc(n) { return Ok(None); }
        h.ensure_layout_for_js();
        // A host that delegates leaves the focus where it already is in its tree.
        if focused_within(h, n).is_some() { return Ok(None); }
        // A box the user can scroll takes the focus too, which the arrow keys go by.
        let scroller = |n: NodeId| h.is_user_scroller(n) && !delegates(h, n) && is_rendered(h, n) && !is_inert(h, n);
        let area = |n: NodeId| focus_delegate(h, n).or_else(|| (is_focusable(h, n) || scroller(n)).then_some(n));
        // A label that cannot take the focus itself passes it to its control.
        let dom = &h.page.dom;
        let Some(n) = area(n).or_else(|| dom.is_element(n, Namespace::Html, "label").then(|| crate::interaction::labelled_control(dom, dom.subtree_root(n), n)).flatten().and_then(area))
            else { return Ok(None) };
        if !prevent_scroll {
            use crate::cssom_runtime::{scroll_node_into_view, ScrollAlign::Nearest};
            scroll_node_into_view(h, n, Nearest, Nearest, false, Some(false), true);
        }
        h.input.focus_nav_start = None;
        h.dirty.style |= h.input.carousel.focused_pseudo.take().is_some();
        Ok((h.input.focus != Some(n)).then_some((h.input.focus, Some(n))))
    })?;
    let Some((old, new)) = change else { return Ok(JsValue::UNDEFINED) };
    if let Some(old) = old {
        with_host(cx, |_, h| { crate::hover_fast::clear_focus(h); Ok(()) })?;
        fire(cx, old, "blur", false, new)?;
        fire(cx, old, "focusout", true, new)?;
    }
    let Some(new) = new else { return Ok(JsValue::UNDEFINED) };
    // A listener may have moved the focus on, or taken the element out.
    let taken = with_host(cx, |_, h| {
        let takes = h.input.focus.is_none() && h.is_in_active_doc(new) && !is_disabled(&h.page.dom, new);
        if takes { crate::hover_fast::give_focus(h, new); }
        Ok(takes)
    })?;
    if taken {
        fire(cx, new, "focus", false, old)?;
        fire(cx, new, "focusin", true, old)?;
    }
    Ok(JsValue::UNDEFINED)
}

fn fire(cx: &mut JsContext, n: NodeId, kind: &str, bubbles: bool, related: Option<NodeId>) -> JsResult<()> {
    let (target, event) = with_host(cx, |vm, h| {
        let event = h.new_event(vm, "FocusEvent", LiveEvent::new(kind, bubbles, false, JsValue::NULL)).1;
        vm.temp_roots.push(event);
        describe(vm, h, event, related);
        vm.temp_roots.pop();
        Ok((h.wrap_node(vm, n), event))
    })?;
    crate::events_js::dispatch(cx, target, event).map(|_| ())
}

/// The attributes of the `FocusEvent` `event`.
pub(crate) fn describe(vm: &mut Vm, h: &mut WebHost, event: JsValue, related: Option<NodeId>) {
    let Some(event) = event.as_obj() else { return };
    let related = related.map_or(JsValue::NULL, |n| h.wrap_node(vm, n));
    field(vm, event, "relatedTarget", related);
    field(vm, event, "view", JsValue::from_obj(vm.global));
    field(vm, event, "detail", JsValue::number(0.0));
}
