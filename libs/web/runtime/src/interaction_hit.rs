#![forbid(unsafe_code)]
//! Pointer targeting for [`PageSession`]: pointer capture and hit testing,
//! hover chains and cursors, link targets, `:active`, drag selection and wheel
//! scrolling of the innermost scrollable box.

use super::*;

impl PageSession {
    pub(super) fn capture_target(&mut self) -> Option<NodeId> {
        let host = &self.host;
        let capture = host.input.capture.filter(|&n| host.is_in_active_doc(n));
        self.host.input.capture = capture;
        capture
    }

    /// `node` and the elements around it, innermost first, continuing through the
    /// `<iframe>`s that hold its document (so hover and `:active` reach the iframe too).
    pub(super) fn hover_chain(&self, node: NodeId) -> Vec<NodeId> {
        let mut out = chain(&self.host.page.dom, node);
        let mut at = node;
        for _ in 0..crate::frames::MAX_IFRAME_DEPTH {
            let Some(iframe) = self.node_frame(at) else { break };
            out.extend(chain(&self.host.page.dom, iframe));
            at = iframe;
        }
        out
    }

    /// Undo the same ancestor maps as bounding_client_rect, including outside a capture target.
    pub(super) fn local_point(&self,n: NodeId,mut p: Point) -> Option<Point> {
        let tree = &self.host.paint_tree;
        let index = tree.index_of(layout_id(n))?;
        let path: Vec<_> = std::iter::successors(Some(index),|&i| tree.nodes[i].parent).collect();
        if !path.iter().any(|&i| tree.is_viewport_fixed(i)) {
            p.x += tree.viewport_scroll.x; p.y += tree.viewport_scroll.y;
        }
        for i in path.into_iter().rev() {
            let sticky = tree.sticky_offset(i);
            p.x -= sticky.x; p.y -= sticky.y;
            if let Some(matrix) = tree.node_transform(i) {
                p = makepad_web_css::map_point(makepad_web_css::invert_affine(matrix)?,p);
            }
            if i != index && i != 0 {
                p.x += tree.nodes[i].scroll_offset.x; p.y += tree.nodes[i].scroll_offset.y;
            }
        }
        let rect = tree.nodes[index].border_box;
        Some(Point::new(p.x-rect.x,p.y-rect.y))
    }

    pub(super) fn drag_range(&mut self,p: Point,events: &mut Events) {
        let Some((n,_)) = self.host.input.dragging_range else { return };
        let dom = &self.host.page.dom;
        let Some(data) = dom.element_data(n).filter(|e| is_range(e) && !is_disabled(dom,n)) else { return };
        let Some(local) = self.local_point(n,p) else { return };
        let Some(rect) = self.host.paint_tree.border_box(layout_id(n)) else { return };
        let radius = (rect.height * 0.5).clamp(6.,10.);
        let travel = rect.width - 2. * radius;
        let t = if travel > 0. { ((local.x-radius)/travel).clamp(0.,1.) as f64 } else { 0.5 };
        let params = range_params(data);
        let value = params.snap((1.-t)*params.min + t*params.max);
        if value != params.value(data) {
            self.set_value(n,value.to_string());
            self.fire(Some(n),"input","Event",true,false,Default::default(),events);
        }
    }

    pub(crate) fn mouse(&mut self,n: NodeId,kind: &str,bubbles: bool,cancelable: bool,button: u8,events: &mut Events) -> bool {
        if matches!(kind, "pointermove" | "mousemove" | "mouseover" | "mouseout" | "mouseenter" | "mouseleave")
            && !self.host.events.has_any_listener(&self.host.page.dom, n, kind) { return true; }
        let frame = self.node_frame(n);
        let (p, local, scroll) = match frame.and_then(|f| self.host.frames.by_iframe.get(&f).map(|st| (f, st))) {
            None => {
                let p = self.host.input.last_pointer.unwrap_or(Point::ZERO);
                (p, self.local_point(n,p).unwrap_or(p), self.host.paint_tree.viewport_scroll)
            }
            // Inside a frame, client coordinates are the frame viewport's.
            Some((f, st)) => {
                let p = self.host.input.pointer_frame.filter(|&(pf, _)| pf == f).map_or(Point::ZERO, |(_, fp)| fp);
                let rect = st.render.paint_tree.bounding_client_rect(layout_id(n)).unwrap_or(makepad_web_types::Rect::ZERO);
                (p, Point::new(p.x-rect.x,p.y-rect.y), st.render.scroll)
            }
        };
        let motion = self.host.input.movement;
        let pointer = kind.starts_with("pointer");
        let button = if kind == "pointermove" { -1. } else { f64::from(button) };
        let mut numbers = vec![("clientX",p.x as f64),("clientY",p.y as f64),("button",button),
            ("buttons",self.host.input.buttons as f64),("pageX",(p.x+scroll.x) as f64),("pageY",(p.y+scroll.y) as f64),
            ("offsetX",local.x as f64),("offsetY",local.y as f64),("movementX",motion.x as f64),("movementY",motion.y as f64)];
        if pointer { numbers.push(("pointerId",1.)); }
        let init = EventInit {numbers:&numbers,strings:if pointer { &[("pointerType","mouse")] } else { &[] },
            flags:if pointer { &[("isPrimary",true)] } else { &[] },..Default::default()};
        self.fire_node(n,kind,if pointer {"PointerEvent"} else {"MouseEvent"},bubbles,cancelable,init,events)
    }

    pub(crate) fn element_from_layout(&self, layout: makepad_web_layout::LayoutNodeId) -> Option<NodeId> {
        let mut node = dom_node(layout, &self.host.owners)?;
        let dom = &self.host.page.dom;
        while dom.element_data(node).is_none() {
            node = dom.parent(node).or_else(|| dom.shadow_host(node))?;
        }
        Some(node)
    }

    pub(super) fn element_at(&mut self, point: Point) -> Option<(NodeId, CursorKind)> {
        let hit = self.deep_hit_test(point);
        if self.host.input.carousel.has_groups() {
            let pseudo = hit.as_ref().filter(|h| h.frame.is_none()).and_then(|h| carousel_active::pseudo_at(&self.host, h.layout_id));
            carousel_active::set_pointer(&mut self.host, pseudo);
        }
        self.host.input.pointer_frame = hit.as_ref().and_then(|h| h.frame.map(|f| (f, h.frame_point)));
        self.host.input.pointer_doc = hit.as_ref().map(|h| h.doc);
        hit.map(|h| (h.node, h.cursor))
    }

    /// The link around `node`, resolved against its own document's base URL.
    pub(super) fn link_target(&self, node: NodeId) -> Option<Url> {
        let dom = &self.host.page.dom;
        let link = chain(dom, node).into_iter().find(|&n| dom.element_data(n).is_some_and(is_link))?;
        let base = self.host.document_base(self.host.owner_document(link));
        Url::parse_with_base(dom.get_attr(link, "href")?, &base).ok()
    }

    /// Follows the pointer: hover state, cursor and the address under it.
    /// Returns the element there.
    pub(crate) fn pointer(&mut self, point: Point, events: &mut Events) -> Option<NodeId> {
        self.host.input.movement = self.host.input.last_pointer.map_or(Point::ZERO,|p| Point::new(point.x-p.x,point.y-p.y));
        self.host.input.last_pointer = Some(point);
        let found = self.element_at(point);
        self.update_hover(found, events)
    }

    pub(super) fn update_hover(&mut self, found: Option<(NodeId, CursorKind)>, events: &mut Events) -> Option<NodeId> {
        let document = self.document;
        let node = found.map(|(node, _)| node);
        let hover = node.map_or_else(Vec::new, |n| self.hover_chain(n));
        if hover != self.host.input.hover {
            let main_doc = self.host.page.doc;
            for &n in self.host.input.hover.iter().filter(|n| !hover.contains(n)) {
                crate::hover_fast::set_pseudo_for_doc(&mut self.host.page.dom, main_doc, n, PseudoState::HOVER, false);
            }
            for &n in hover.iter().filter(|n| !self.host.input.hover.contains(n)) {
                crate::hover_fast::set_pseudo_for_doc(&mut self.host.page.dom, main_doc, n, PseudoState::HOVER, true);
            }
            let previous = std::mem::replace(&mut self.host.input.hover,hover.clone());
            let mut changed = Vec::new();
            for &n in previous.iter().filter(|n| !hover.contains(n)) { changed.push(n); }
            for &n in hover.iter().filter(|n| !previous.contains(n)) { changed.push(n); }
            if !crate::hover_fast::try_fast_hover_update(&mut self.host, &changed) {
                self.host.dirty.style = true;
            }
            if let Some(&old) = previous.first() {
                self.mouse(old,"mouseout",true,false,0,events);
                if self.document != document { return None; }
            }
            for n in previous.iter().filter(|n| !hover.contains(n)) {
                self.mouse(*n,"mouseleave",false,false,0,events);
                if self.document != document { return None; }
            }
            if let Some(&new) = hover.first() {
                self.mouse(new,"mouseover",true,false,0,events);
                if self.document != document { return None; }
            }
            for n in hover.iter().rev().filter(|n| !previous.contains(n)) {
                self.mouse(*n,"mouseenter",false,false,0,events);
                if self.document != document { return None; }
            }
        }
        let cursor = match found {
            Some((n, _)) if self.host.page.dom.element_data(n).is_some_and(is_text_control) => CursorKind::Text,
            Some((_, cursor)) => cursor,
            None => CursorKind::Default,
        };
        if cursor != self.host.input.cursor {
            self.host.input.cursor = cursor;
            page_event(events, PageEvent::CursorChanged(cursor));
        }
        let url = node.and_then(|n| self.link_target(n)).map(|u| u.to_string());
        if url != self.host.input.hovered_url {
            self.host.input.hovered_url = url.clone();
            events.push(RuntimeEvent::HoverUrlChanged(url));
        }
        node
    }

    pub(super) fn patch_form(&mut self, node: NodeId) -> bool {
        let ok = !self.host.dirty.style && !self.host.dirty.layout && crate::form_build::patch_paint_form(
            &mut self.host.paint_tree, &self.host.page.dom, node, self.host.input.focus, self.host.input.caret,
        );
        if ok { self.host.paint_cache.invalidate_paint(); }
        ok
    }

    pub(super) fn set_active(&mut self, active: Vec<NodeId>) {
        if active == self.host.input.active { return; }
        let main_doc = self.host.page.doc;
        for &n in &self.host.input.active {
            crate::hover_fast::set_pseudo_for_doc(&mut self.host.page.dom, main_doc, n, PseudoState::ACTIVE, false);
        }
        for &n in &active {
            crate::hover_fast::set_pseudo_for_doc(&mut self.host.page.dom, main_doc, n, PseudoState::ACTIVE, true);
        }
        let prev = std::mem::replace(&mut self.host.input.active, active);
        let mut changed = Vec::new();
        for &n in prev.iter().filter(|n| !self.host.input.active.contains(n)) { changed.push(n); }
        for &n in self.host.input.active.iter().filter(|n| !prev.contains(n)) { changed.push(n); }
        if !crate::hover_fast::try_fast_active_update(&mut self.host, &changed) {
            self.host.dirty.style = true;
            return;
        }
        for n in changed {
            if self.host.page.dom.element_data(n).is_some_and(|e| e.is_html("button") || e.is_html("input")) {
                if self.patch_form(n) { self.host.dirty.paint = true; }
                else if self.host.paint_tree.find(layout_id(n)).is_none() { self.host.dirty.layout = true; }
            }
        }
    }

    pub(crate) fn scroll_viewport(&mut self, to: Point) -> bool {
        self.restore = None;
        self.host.scroll_to(None, to, false)
    }

    /// Scrolls the innermost box under the point that can move that way, else
    /// the viewport. Positive deltas scroll down and right. Returns the port that moved;
    /// its `scroll` and `scrollend` events are the caller's to send.
    pub(crate) fn wheel(&mut self, hit_node: Option<makepad_web_layout::LayoutNodeId>, dx: f32, dy: f32) -> Option<ScrollPort> {
        let mut at = hit_node.and_then(|id| self.host.paint_tree.index_of(id));
        while let Some(index) = at.filter(|&i| i != 0) {
            let node = &self.host.paint_tree.nodes[index];
            let scrolls = |o: Overflow| matches!(o, Overflow::Auto | Overflow::Scroll);
            let moves = |delta: f32, offset: f32, max: f32| (delta > 0.0 && offset < max) || (delta < 0.0 && offset > 0.0);
            let (offset, max) = (node.scroll_offset, node.max_scroll());
            let across = scrolls(node.style.box_style.overflow_x) && moves(dx, offset.x, max.x);
            let down = scrolls(node.style.box_style.overflow_y) && moves(dy, offset.y, max.y);
            if let Some(id) = node.id.filter(|_| across || down) {
                let to = Point::new(
                    offset.x + if across { dx } else { 0.0 },
                    offset.y + if down { dy } else { 0.0 },
                );
                self.restore = None;
                return self.host.scroll_to_with_events(Some(id), to, false, false, false).then_some(Some(id));
            }
            at = node.parent;
        }
        self.restore = None;
        let from = self.host.paint_tree.viewport_scroll;
        self.host.scroll_to_with_events(None, Point::new(from.x + dx, from.y + dy), false, false, false).then_some(None)
    }
}
