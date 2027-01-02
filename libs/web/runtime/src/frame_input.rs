#![forbid(unsafe_code)]
//! Input routed into child browsing contexts: hit tests that descend into `<iframe>`
//! documents, wheel scrolling that chains from a frame to its parents, event dispatch in
//! the realm of the target's own document, and the browsing context a link or form
//! targets (`_self`, `_parent`, `_top`, `_blank`, a named frame).
//!
//! Cost: a deep hit test is the top-level indexed hit test plus one full hit-test walk per
//! frame the point lands in (O(frame boxes)); a realm switch is O(1).

use crate::events_js::EventInit;
use crate::js_host::with_host;
use crate::pseudo_element_js::PseudoKind;
use crate::scroll::{ScrollChain, UserScrolls};
use crate::session::{console, Events, PageSession};
use crate::tree_build::carousel::CarouselTarget;
use crate::tree_build::{dom_node, layout_id, PSEUDO_ID_BASE};
use makepad_js::JsValue;
use makepad_web_dom::{Dom, NodeId};
use makepad_web_layout::transform_3d::{mul4, IDENTITY4};
use makepad_web_layout::{LayoutNodeId, PaintableTree};
use makepad_web_net::Url;
use makepad_web_paint::{hit_test, WheelDelta};
use makepad_web_types::{CursorKind, Point};
use std::collections::HashMap;
use std::sync::Arc;

pub(crate) fn sequential_tab_index(dom: &Dom, n: NodeId) -> Option<i32> {
    let e = dom.element_data(n)?;
    let index = e.attr("tabindex").and_then(|t| t.trim().parse::<i32>().ok());
    let natural = (e.is_html("a") || e.is_html("area")) && e.attr("href").is_some()
        || e.is_html("button") || e.is_html("textarea") || e.is_html("select") || e.is_html("iframe")
        || (e.is_html("input") && !e.attr("type").is_some_and(|t| t.eq_ignore_ascii_case("hidden")));
    let index = index.or(natural.then_some(0))?;
    (index >= 0 && !crate::dom_adapter::is_disabled(dom, n)).then_some(index)
}

#[derive(Clone, Copy)]
pub(crate) struct DeepHit {
    /// `None` = top-level document, `Some(iframe_el)` = innermost active iframe hit.
    pub frame: Option<NodeId>,
    pub doc: NodeId,
    pub node: NodeId,
    pub layout_id: LayoutNodeId,
    /// Point in the hit frame's viewport coordinates.
    pub frame_point: Point,
    pub cursor: CursorKind,
    /// The pseudo-element of `node` the point is on.
    pub pseudo: Option<PseudoKind>,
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

impl crate::js_host::WebHost {
    /// Where a link or form in `node`'s document goes for target name `target` (the
    /// element's own, else its document's `<base target>`).
    pub(crate) fn resolve_target(&self, node: NodeId, target: Option<&str>) -> NavTarget {
        let dom = &self.page.dom;
        let doc = self.owner_document(node);
        let base_target = || dom.descendants(doc).find(|&n| dom.element_data(n).is_some_and(|e| e.is_html("base") && e.attr("target").is_some()))
            .and_then(|b| dom.get_attr(b, "target"));
        let name = target.or_else(base_target).unwrap_or("").trim();
        let own = self.frames.frame_of_doc(doc);
        let here = |f: Option<NodeId>| f.map_or(NavTarget::Top, NavTarget::Frame);
        match name.to_ascii_lowercase().as_str() {
            "" | "_self" => here(own),
            "_top" => here(crate::frame_proxy::top_context_of(self, own)),
            "_parent" => here(crate::frame_proxy::parent_context_of(self, own)),
            "_blank" => NavTarget::NewTab,
            _ => crate::frames_nav::named_window(self, own, name).map_or(NavTarget::NewTab, NavTarget::Frame),
        }
    }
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
        if let Some(hit) = self.host.vt_hit(self.host.page.doc, viewport_point).filter(|hit| !hit.is_some_and(|n| self.host.frames.by_iframe.contains_key(&n))) {
            return hit.map(|node| DeepHit { frame: None, doc: self.host.page.doc, node, layout_id: layout_id(node), frame_point: viewport_point, cursor: CursorKind::Default, pseudo: None });
        }
        if !self.host.media.modal_dialogs.is_empty() {
            let under = self.host.hit_test_fast(viewport_point).and_then(|h| self.element_from_layout(h.node));
            if let Some(out) = self.backdrop_hit(None, self.host.page.doc, under, viewport_point) { return Some(out); }
        }
        let mut hit = self.host.hit_test_fast(viewport_point)?;
        if let Some(marker) = hit.text_node.filter(|id| self.host.input.carousel.hit_map.contains_key(id)) {
            hit.node = marker;
        }
        let node = self.element_from_layout(hit.node)?;
        let node = crate::elem_image_map::retarget(&self.host, &self.host.paint_tree, node, viewport_point);
        let mut out = DeepHit { frame: None, doc: self.host.page.doc, node, layout_id: hit.node, frame_point: viewport_point, cursor: hit.cursor,
            pseudo: self.host.pseudo_under(None, node, &hit) };
        let mut current: Option<Arc<PaintableTree>> = None;
        for _ in 0..crate::frames::MAX_IFRAME_DEPTH {
            let iframe = out.node;
            let dom = &self.host.page.dom;
            if !dom.element_data(iframe).is_some_and(crate::frames::is_frame_el) { break; }
            let Some(frame) = self.host.frames.by_iframe.get(&iframe).filter(|f| f.active) else { break };
            let holder: &PaintableTree = current.as_deref().unwrap_or(&self.host.paint_tree);
            let (Some(child), Some(boxed)) = (holder.subframes.get(&layout_id(iframe)).cloned(), holder.find(layout_id(iframe))) else { break };
            let cb = boxed.content_box;
            let local = Point::new(hit.point.x - cb.x, hit.point.y - cb.y);
            // On the iframe's border or padding the iframe element itself is the target.
            if local.x < 0.0 || local.y < 0.0 || local.x >= cb.width || local.y >= cb.height { break; }
            if let Some(node) = self.host.vt_hit(frame.doc, local).and_then(|hit| hit.or_else(|| dom.document_element(frame.doc))) {
                return Some(DeepHit { frame: Some(iframe), doc: frame.doc, node, layout_id: layout_id(node), frame_point: local, cursor: CursorKind::Default, pseudo: None });
            }
            let inner = hit_test(&child, local);
            let target = inner.and_then(|h| element_in(dom, &frame.render.owners, h.node))
                .or_else(|| dom.document_element(frame.doc));
            if let Some(over) = self.backdrop_hit(Some(iframe), frame.doc, target, local) { return Some(over); }
            let Some(target) = target else { break };
            let target = crate::elem_image_map::retarget(&self.host, &child, target, local);
            out = DeepHit {
                frame: Some(iframe), doc: frame.doc, node: target,
                layout_id: inner.map_or(layout_id(target), |h| h.node), frame_point: local,
                cursor: inner.map_or(CursorKind::Default, |h| h.cursor),
                pseudo: inner.and_then(|h| self.host.pseudo_under(Some(iframe), target, &h)),
            };
            let Some(inner) = inner else { break };
            hit = inner;
            current = Some(child);
        }
        if let Some(drawn) = crate::svg_geometry::element_at(&mut self.host, out.node, out.frame_point) {
            out.cursor = crate::svg_geometry::cursor(&self.host, drawn);
            out.node = drawn;
        }
        Some(out)
    }

    /// A hit on the `::backdrop` over `under` in the document `doc` of `frame`, while a modal
    /// dialog is open there. What lies beneath scrolls, so it is a hit on the root's box.
    fn backdrop_hit(&self, frame: Option<NodeId>, doc: NodeId, under: Option<NodeId>, frame_point: Point) -> Option<DeepHit> {
        let node = self.host.modal_over(doc, under)?;
        let root = self.host.page.dom.document_element(doc)?;
        Some(DeepHit { frame, doc, node, layout_id: layout_id(root), frame_point, cursor: CursorKind::Default, pseudo: Some(PseudoKind::Backdrop) })
    }

    /// Place the whole wheel before notifying listeners. Even one coalesced
    /// delta can fill several ports and continue into an enclosing document.
    pub(crate) fn wheel(&mut self, hit: Option<&DeepHit>, point: Point, delta: Point, events: &mut Events) -> bool {
        let mut frame = hit.and_then(|h| h.frame);
        let mut from = hit.map(|h| h.layout_id);
        // Keep the wheel in the top viewport's axes through every frame.
        // Capture their placements before any of the scrolls move them.
        let mut frames = Vec::new();
        while let Some(iframe) = frame {
            let Some(place) = crate::cssom_extra::geometry::frame_to_parent(&self.host, iframe) else { return false };
            frames.push((iframe, place));
            frame = self.parent_frame(iframe);
        }
        let mut outer = IDENTITY4;
        for (_, place) in frames.iter_mut().rev() {
            *place = mul4(&outer, place);
            outer = *place;
        }
        let mut wheel = WheelDelta::new(delta);
        let mut scrolls = UserScrolls::default();
        for (frame, space) in frames.iter().map(|(id, m)| (Some(*id), m)).chain([(None, &IDENTITY4)]) {
            self.host.in_document(frame, |h| {
                let mut chain = ScrollChain::new(h, from);
                while let Some((port, to)) = chain.next(&h.paint_tree, &mut wheel, Some((point, space))) {
                    scrolls.apply(h, frame, port, to);
                }
            });
            if frame.is_none() || scrolls.moved() { self.restore = None; }
            let Some(iframe) = frame.filter(|_| wheel.remaining() != Point::ZERO) else { break };
            from = Some(layout_id(iframe));
        }
        self.host.input.wheel_remainder = wheel.remaining();
        scrolls.notify(self, events)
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
            NavTarget::Frame(iframe) => {
                // A link the user follows adds an entry, loading document or not.
                if self.host.has_user_activation() { self.host.frames.joint.pushing.insert(iframe); }
                let stays = url.scheme() == "javascript" || url.fragment().is_some()
                    && self.host.frames.by_iframe.get(&iframe).is_some_and(|f| f.url.eq_excluding_fragment(&url));
                if !stays { self.ask_before_unload(iframe, events); }
                self.navigate_iframe_url(iframe, url, events)
            }
            NavTarget::NewTab => self.open_in_new_tab(url, noreferrer, events),
        }
    }

    /// Runs a `javascript:` URL's code in the realm of `node`'s document.
    pub(crate) fn run_javascript_url(&mut self, node: NodeId, url: &Url, events: &mut Events) {
        let raw = url.to_string();
        let code = crate::session::percent_decoded(raw.split_once(':').map_or("", |(_, c)| c));
        let frame = self.node_frame(node);
        let doc = self.host.owner_document(node);
        let Some(code) = self.allowed_navigation_code(doc, Some(node), code) else { return self.report_violations(events) };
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
        // The top document's carousel pseudo-elements take their places in the order too.
        let carousel = &self.host.page.pictures.carousel.scrollers;
        let carousel = (doc == self.host.page.doc && !carousel.is_empty()).then_some(carousel);
        let nav = self.host.input.focus_nav_start.take();
        let mut nav_order = None;
        let mut scrollers = Vec::new();
        let mut order: Vec<(i32, usize, u8, NodeId, Option<CarouselTarget>)> = dom.descendants(doc).enumerate().filter_map(|(i, n)| {
            if carousel.is_some_and(|c| c.contains_key(&n)) { scrollers.push((n, i)); }
            if nav.is_some_and(|(node, _)| node == n) { nav_order = Some(i); }
            let index = sequential_tab_index(dom, n)?;
            tree.index_of(layout_id(n)).filter(|&b| !crate::content_visibility::in_skipped(tree, b, false)).map(|_| (index, i, 1, n, None))
        }).collect();
        // A box the user can scroll is a stop when nothing inside it is one.
        let boxes = tree.nodes.iter().filter(|b| b.style.box_style.is_scroll_container() && b.fragment_index == 0).filter_map(|b| dom_node(b.id.filter(|id| id.0 < PSEUDO_ID_BASE)?, &self.host.owners));
        let boxes: Vec<NodeId> = boxes.filter(|&n| !carousel.is_some_and(|c| c.contains_key(&n)) && self.host.is_user_scroller(n) && !order.iter().any(|s| dom.is_shadow_including_ancestor(n, s.3))).collect();
        if !boxes.is_empty() {
            order.extend(dom.descendants(doc).enumerate().filter(|(_, n)| boxes.contains(n)).map(|(i, n)| (0, i, 1, n, None)));
        }
        for (scroller, start) in scrollers {
            let end = start + dom.descendants(scroller).count();
            order.extend(self.carousel_tab_stops(scroller, start, end).into_iter().map(|(i, side, t)| (0, i, side, scroller, Some(t))));
        }
        if order.is_empty() { return; }
        if let (Some((_, inclusive)), Some(start)) = (nav, nav_order) {
            let closest = order.iter().filter(|s| s.4.is_none() && if backwards {
                s.1 < start || (inclusive && s.1 == start)
            } else {
                s.1 > start || (inclusive && s.1 == start)
            }).min_by_key(|s| s.1.abs_diff(start));
            if let Some(s) = closest {
                self.set_focus(Some(s.3), events);
                return;
            }
        }
        order.sort_by_key(|&(index, i, side, ..)| (index == 0, index, i, side));
        let at = if nav_order.is_some() {
            None // The marker started past the last stop in this direction. Wrap.
        } else {
            self.host.input.carousel.focused_pseudo.and_then(|t| order.iter().position(|s| s.4 == Some(t)))
                .or_else(|| self.host.input.focus.and_then(|f| order.iter().position(|s| s.3 == f && s.4.is_none())))
        };
        let next = match (at, backwards) {
            (Some(i), false) => (i + 1) % order.len(),
            (Some(i), true) => (i + order.len() - 1) % order.len(),
            (None, false) => 0,
            (None, true) => order.len() - 1,
        };
        match order[next] {
            (.., Some(target)) => self.carousel_focus(target, events),
            (.., node, None) => self.set_focus(Some(node), events),
        }
    }
}
