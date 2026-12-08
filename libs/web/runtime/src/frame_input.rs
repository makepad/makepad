//! Input routed into child browsing contexts: hit tests that descend into `<iframe>`
//! documents, wheel scrolling that chains from a frame to its parents, event dispatch in
//! the realm of the target's own document, and the browsing context a link or form
//! targets (`_self`, `_parent`, `_top`, `_blank`, a named frame).
//!
//! Cost: a deep hit test is the top-level indexed hit test plus one full hit-test walk per
//! frame the point lands in (O(frame boxes)); a realm switch is O(1).
#![forbid(unsafe_code)]

use crate::events_js::EventInit;
use crate::js_host::with_host;
use crate::scroll::ScrollPort;
use crate::session::{console, Events, PageSession};
use crate::tree_build::{dom_node, layout_id};
use makepad_js::JsValue;
use makepad_web_css::Overflow;
use makepad_web_dom::{Dom, NodeId};
use makepad_web_layout::{LayoutNodeId, PaintableTree};
use makepad_web_net::Url;
use makepad_web_paint::hit_test;
use makepad_web_types::{CursorKind, Point};
use std::collections::HashMap;
use std::sync::Arc;

/// What a wheel tick over a frame scrolled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WheelScrollResult {
    None,
    /// A frame's document or a box in it: its events stay in that frame.
    Frame,
    /// A port of the top-level document, whose `scroll` the caller sends.
    Top(ScrollPort),
}

pub(crate) struct DeepHit {
    /// `None` = top-level document, `Some(iframe_el)` = innermost active iframe hit.
    pub frame: Option<NodeId>,
    pub doc: NodeId,
    pub node: NodeId,
    pub layout_id: LayoutNodeId,
    /// Point in the hit frame's viewport coordinates.
    pub frame_point: Point,
    pub cursor: CursorKind,
}

/// The browsing context a link or a form submission goes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NavTarget {
    Top,
    Frame(NodeId),
    NewTab,
}

fn element_in(dom: &Dom, owners: &HashMap<LayoutNodeId, NodeId>, layout: LayoutNodeId) -> Option<NodeId> {
    let mut node = dom_node(layout, owners)?;
    while dom.element_data(node).is_none() {
        node = dom.parent(node).or_else(|| dom.shadow_host(node))?;
    }
    Some(node)
}

fn is_frame_element(dom: &Dom, n: NodeId) -> bool {
    dom.element_data(n).is_some_and(|e| e.is_html("iframe") || e.is_html("frame"))
}

/// Scrolls the innermost box at or above `from` in `tree` that can move that way, else the
/// frame's viewport. Returns whether anything moved.
fn scroll_tree(tree: &mut PaintableTree, from: Option<LayoutNodeId>, dx: f32, dy: f32) -> bool {
    let scrolls = |o: Overflow| matches!(o, Overflow::Auto | Overflow::Scroll);
    let moves = |delta: f32, offset: f32, max: f32| (delta > 0.0 && offset < max) || (delta < 0.0 && offset > 0.0);
    let mut at = from.and_then(|id| tree.index_of(id));
    while let Some(index) = at.filter(|&i| i != 0) {
        let node = &tree.nodes[index];
        let (offset, max) = (node.scroll_offset, node.max_scroll());
        let across = scrolls(node.style.box_style.overflow_x) && moves(dx, offset.x, max.x);
        let down = scrolls(node.style.box_style.overflow_y) && moves(dy, offset.y, max.y);
        if let Some(id) = node.id.filter(|_| across || down) {
            let to = Point::new(offset.x + if across { dx } else { 0.0 }, offset.y + if down { dy } else { 0.0 });
            return tree.set_scroll_offset(id, to).is_some_and(|clamped| clamped != offset);
        }
        at = node.parent;
    }
    let from = tree.viewport_scroll;
    tree.set_viewport_scroll(Point::new(from.x + dx, from.y + dy)) != from
}

impl PageSession {
    /// The active `<iframe>` whose document holds `node`; `None` for the top-level document.
    pub(crate) fn node_frame(&self, node: NodeId) -> Option<NodeId> {
        let doc = self.host.owner_document(node);
        if doc == self.host.page.doc { None } else { self.host.frames.frame_of_doc(doc) }
    }

    /// The frame that holds `iframe` itself; `None` when it sits in the top-level document.
    pub(crate) fn parent_frame(&self, iframe: NodeId) -> Option<NodeId> {
        self.node_frame(iframe)
    }

    /// Makes `target`'s Window the global object and returns the realm that was active.
    pub(crate) fn switch_realm(&mut self, target: Option<NodeId>) -> Option<NodeId> {
        let previous = self.host.frames.active_frame;
        if previous == target { return previous; }
        let host = &mut self.host;
        match &mut self.js {
            Some(js) => js.with_context(Some(host), |cx| with_host(cx, |vm, h| Ok(crate::frames::switch_frame(vm, h, target))))
                .unwrap_or(previous),
            None => previous,
        }
    }

    /// Fires an event at `node` with the node's own document's Window as the global object,
    /// so listeners see their own `window`, `document` and globals.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn fire_node(&mut self, node: NodeId, kind: &str, class: &str, bubbles: bool, cancelable: bool,
        init: EventInit<'_>, events: &mut Events) -> bool {
        let frame = self.node_frame(node);
        if frame == self.host.frames.active_frame {
            return self.fire(Some(node), kind, class, bubbles, cancelable, init, events);
        }
        let document = self.document;
        let previous = self.switch_realm(frame);
        let allowed = self.fire(Some(node), kind, class, bubbles, cancelable, init, events);
        if self.document == document { self.switch_realm(previous); }
        allowed
    }

    /// Hit-tests top-level `paint_tree`, descending recursively into `subframes` whenever the
    /// hit lands inside an active `<iframe>`'s `content_box`.
    pub(crate) fn deep_hit_test(&mut self, viewport_point: Point) -> Option<DeepHit> {
        let mut hit = self.host.hit_test_fast(viewport_point)?;
        let node = self.element_from_layout(hit.node)?;
        let mut out = DeepHit { frame: None, doc: self.host.page.doc, node, layout_id: hit.node, frame_point: viewport_point, cursor: hit.cursor };
        let mut current: Option<Arc<PaintableTree>> = None;
        for _ in 0..crate::frames::MAX_IFRAME_DEPTH {
            let iframe = out.node;
            let dom = &self.host.page.dom;
            if !is_frame_element(dom, iframe) { break; }
            let Some(frame) = self.host.frames.by_iframe.get(&iframe).filter(|f| f.active) else { break };
            let holder: &PaintableTree = current.as_deref().unwrap_or(&self.host.paint_tree);
            let (Some(child), Some(boxed)) = (holder.subframes.get(&layout_id(iframe)).cloned(), holder.find(layout_id(iframe))) else { break };
            let cb = boxed.content_box;
            let local = Point::new(hit.point.x - cb.x, hit.point.y - cb.y);
            // On the iframe's border or padding the iframe element itself is the target.
            if local.x < 0.0 || local.y < 0.0 || local.x >= cb.width || local.y >= cb.height { break; }
            let inner = hit_test(&child, local);
            let target = inner.and_then(|h| element_in(dom, &frame.render.owners, h.node))
                .or_else(|| dom.document_element(frame.doc));
            let Some(target) = target else { break };
            out = DeepHit {
                frame: Some(iframe), doc: frame.doc, node: target,
                layout_id: inner.map_or(layout_id(target), |h| h.node), frame_point: local,
                cursor: inner.map_or(CursorKind::Default, |h| h.cursor),
            };
            let Some(inner) = inner else { break };
            hit = inner;
            current = Some(child);
        }
        Some(out)
    }

    /// Scrolls the innermost scrollable box in `hit.frame` (or that iframe's viewport),
    /// chaining up to parent frames and top-level viewport when at scroll bounds.
    pub(crate) fn wheel_in_frame(&mut self, hit: &DeepHit, dx: f32, dy: f32) -> WheelScrollResult {
        let (mut frame, mut from) = (hit.frame, Some(hit.layout_id));
        for _ in 0..=crate::frames::MAX_IFRAME_DEPTH {
            let Some(iframe) = frame else {
                return self.wheel(from, dx, dy).map_or(WheelScrollResult::None, WheelScrollResult::Top);
            };
            if self.host.with_frame_tree_mut(iframe, |tree| scroll_tree(tree, from, dx, dy)) == Some(true) {
                self.restore = None;
                return WheelScrollResult::Frame;
            }
            from = Some(layout_id(iframe));
            frame = self.parent_frame(iframe);
        }
        WheelScrollResult::None
    }

    /// Where a link or form in `node`'s document goes for target name `target` (the
    /// element's own, else its document's `<base target>`).
    pub(crate) fn resolve_target(&self, node: NodeId, target: Option<&str>) -> NavTarget {
        let dom = &self.host.page.dom;
        let doc = self.host.owner_document(node);
        let base_target = || dom.descendants(doc).find(|&n| dom.element_data(n).is_some_and(|e| e.is_html("base") && e.attr("target").is_some()))
            .and_then(|b| dom.get_attr(b, "target"));
        let name = target.or_else(base_target).unwrap_or("").trim();
        let own = self.node_frame(node);
        let here = |f: Option<NodeId>| f.map_or(NavTarget::Top, NavTarget::Frame);
        match name.to_ascii_lowercase().as_str() {
            "" | "_self" => here(own),
            "_top" => NavTarget::Top,
            "_parent" => here(own.and_then(|f| self.parent_frame(f))),
            "_blank" => NavTarget::NewTab,
            _ => self.host.frames.by_iframe.iter()
                .filter(|(_, f)| f.active)
                .map(|(&i, _)| i)
                .filter(|&i| dom.get_attr(i, "name") == Some(name) && self.host.is_in_active_doc(i))
                .min_by_key(|i| i.0.get())
                .map_or(NavTarget::NewTab, NavTarget::Frame),
        }
    }

    /// Opens `url` in a new tab the way `window.open(url, "_blank")` does, with the page as
    /// opener; without a script engine the link opens in place.
    pub(crate) fn open_in_new_tab(&mut self, url: Url, noreferrer: bool, events: &mut Events) {
        if let Some(js) = &mut self.js {
            let href = url.to_string();
            let opened = js.with_context(Some(&mut self.host), |cx| {
                let mark = cx.root_mark();
                let args = [cx.vm.new_string(&href), cx.vm.new_string("_blank"), cx.vm.new_string(if noreferrer { "noreferrer" } else { "" })];
                for a in args { cx.root(a); }
                let r = crate::session::navigation::window_open(cx, JsValue::UNDEFINED, &args);
                cx.root_reset(mark);
                r.map(|_| ())
            });
            if opened.is_ok() {
                events.append(&mut self.host.events_out);
                return;
            }
        }
        self.navigate(url, false, events);
    }

    /// Navigates `target` to `url` (a GET).
    pub(crate) fn follow(&mut self, target: NavTarget, url: Url, noreferrer: bool, events: &mut Events) {
        match target {
            NavTarget::Top => self.navigate(url, false, events),
            NavTarget::Frame(iframe) => self.navigate_iframe_url(iframe, url, events),
            NavTarget::NewTab => self.open_in_new_tab(url, noreferrer, events),
        }
    }

    /// Runs a `javascript:` URL's code in the realm of `node`'s document.
    pub(crate) fn run_javascript_url(&mut self, node: NodeId, url: &Url, events: &mut Events) {
        let raw = url.to_string();
        let code = crate::session::percent_decoded(raw.split_once(':').map_or("", |(_, c)| c));
        let frame = self.node_frame(node);
        self.set_fuel(self.config.script_ops_budget);
        let Some(js) = &mut self.js else { return console(events, "scripts are disabled on this page".into()) };
        let result = match frame {
            Some(iframe) => js.with_context(Some(&mut self.host), |cx| crate::frames_nav::eval_in_frame_value(cx, iframe, &code, "javascript:")).map(|_| ()),
            None => js.eval_with_host(&code, "javascript:", &mut self.host).map(|_| ()),
        };
        self.record_ops();
        if let Err(e) = result { self.report_error(e); }
        self.microtasks(events);
        self.after_turn(events);
    }

    /// The URL of `node`'s own document (top-level or frame).
    pub(crate) fn document_url_of(&self, node: NodeId) -> Url {
        match self.node_frame(node).and_then(|f| self.host.frames.by_iframe.get(&f)) {
            Some(frame) => frame.url.clone(),
            None => self.host.page.url.clone(),
        }
    }

    /// Moves focus to the next (or, `backwards`, previous) element of the sequential focus
    /// order of the focused element's document: positive `tabindex` ascending, then the
    /// rest in tree order (HTML §6.6.3). Elements without a box are skipped.
    pub(crate) fn tab_focus(&mut self, backwards: bool, events: &mut Events) {
        let doc = self.host.input.focus.map_or(self.host.page.doc, |f| self.host.owner_document(f));
        let frame_tree = self.host.frames.frame_of_doc(doc).and_then(|f| self.host.frames.by_iframe.get(&f)).map(|f| f.render.paint_tree.clone());
        let tree: &PaintableTree = frame_tree.as_deref().unwrap_or(&self.host.paint_tree);
        let dom = &self.host.page.dom;
        let mut order: Vec<(i32, usize, NodeId)> = dom.descendants(doc).enumerate().filter_map(|(i, n)| {
            let e = dom.element_data(n)?;
            let index = e.attr("tabindex").and_then(|t| t.trim().parse::<i32>().ok());
            let natural = (e.is_html("a") || e.is_html("area")) && e.attr("href").is_some()
                || e.is_html("button") || e.is_html("textarea") || e.is_html("select") || e.is_html("iframe")
                || (e.is_html("input") && !e.attr("type").is_some_and(|t| t.eq_ignore_ascii_case("hidden")));
            let index = index.or(natural.then_some(0))?;
            (index >= 0 && !crate::dom_adapter::is_disabled(dom, n) && tree.index_of(layout_id(n)).is_some()).then_some((index, i, n))
        }).collect();
        if order.is_empty() { return; }
        order.sort_unstable_by_key(|&(index, i, _)| (index == 0, index, i));
        let at = self.host.input.focus.and_then(|f| order.iter().position(|&(_, _, n)| n == f));
        let next = match (at, backwards) {
            (Some(i), false) => (i + 1) % order.len(),
            (Some(i), true) => (i + order.len() - 1) % order.len(),
            (None, false) => 0,
            (None, true) => order.len() - 1,
        };
        self.set_focus(Some(order[next].2), events);
    }
}
