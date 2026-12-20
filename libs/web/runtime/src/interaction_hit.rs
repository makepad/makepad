#![forbid(unsafe_code)]
//! Pointer targeting for [`PageSession`]: pointer capture and hit testing,
//! hover chains and cursors, link targets, `:active` and drag selection.

use super::*;

impl PageSession {
    pub(super) fn process_capture(&mut self, events: &mut Events) {
        let capture = self.host.input.capture.filter(|&n| self.host.is_in_active_doc(n));
        self.host.input.capture = capture;
        if self.host.input.active_capture == capture { return; }
        let doc = self.document;
        if let Some(old) = self.host.input.active_capture.take() {
            self.mouse(old, "lostpointercapture", true, false, 0, events);
            if self.document != doc { return; }
        }
        if let Some(new) = capture.filter(|&n| self.host.is_in_active_doc(n)) {
            self.host.input.active_capture = Some(new);
            self.mouse(new, "gotpointercapture", true, false, 0, events);
        }
    }

    /// `node` and the elements around it, innermost first, continuing through the
    /// `<iframe>`s that hold its document (so hover and `:active` reach the iframe too).
    pub(super) fn hover_chain(&self, node: NodeId) -> Vec<NodeId> {
        // Selectors §9: `:hover` and `:active` stop at an element in the top layer.
        let chain = |node| {
            let mut out = chain(&self.host.page.dom, node);
            if let Some(top) = out.iter().position(|&n| self.host.media.in_top_layer(n)) { out.truncate(top + 1); }
            out
        };
        let mut out = chain(node);
        let mut at = node;
        for _ in 0..crate::frames::MAX_IFRAME_DEPTH {
            let Some(iframe) = self.node_frame(at) else { break };
            out.extend(chain(iframe));
            at = iframe;
        }
        out
    }

    /// Undo the same ancestor maps as bounding_client_rect, including outside a capture target.
    pub(super) fn local_point(&self,n: NodeId,p: Point) -> Option<Point> {
        self.local_point_in(&self.host.paint_tree, n, p)
    }

    /// [`Self::local_point`] in the document `tree` lays out. An element inside an `<svg>` has
    /// no box of its own: its points count from the outermost `<svg>` (CSSOM View `offsetX`).
    fn local_point_in(&self, tree: &makepad_web_layout::PaintableTree, n: NodeId, p: Point) -> Option<Point> {
        let boxed = crate::svg_geometry::outer_svg(&self.host.page.dom, n).unwrap_or(n);
        let index = tree.index_of(layout_id(boxed))?;
        let p = crate::cssom_extra::geometry::from_viewport(tree, index, p)?;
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

    /// Projects a top-level viewport point into `frame`'s viewport coordinates, even when the
    /// pointer has dragged outside the iframe's bounds during pointer capture.
    pub(super) fn frame_viewport_point(&self, frame: NodeId, mut p: Point) -> Point {
        let mut chain = Vec::new();
        let mut cur = Some(frame);
        for _ in 0..crate::frames::MAX_IFRAME_DEPTH {
            let Some(f) = cur else { break };
            chain.push(f);
            cur = self.node_frame(f);
        }
        let mut tree = &self.host.paint_tree;
        for f in chain.into_iter().rev() {
            let id = layout_id(f);
            if let (Some(bcr), Some(boxed)) = (tree.bounding_client_rect(id), tree.find(id)) {
                p.x -= bcr.x + (boxed.content_box.x - boxed.border_box.x);
                p.y -= bcr.y + (boxed.content_box.y - boxed.border_box.y);
            }
            let Some(st) = self.host.frames.by_iframe.get(&f) else { break };
            tree = &st.render.paint_tree;
        }
        p
    }

    pub(crate) fn mouse(&mut self,n: NodeId,kind: &str,bubbles: bool,cancelable: bool,button: u8,events: &mut Events) -> bool {
        self.mouse_event(n, kind, bubbles, cancelable, button, None, events)
    }

    #[allow(clippy::too_many_arguments)]
    fn mouse_event(&mut self, n: NodeId, kind: &str, bubbles: bool, cancelable: bool, button: u8,
        related: Option<NodeId>, events: &mut Events) -> bool {
        if matches!(kind, "pointermove" | "mousemove" | "mouseover" | "mouseout" | "mouseenter" | "mouseleave"
            | "pointerover" | "pointerout" | "pointerenter" | "pointerleave" | "gotpointercapture" | "lostpointercapture")
            && !self.host.events.has_any_listener(&self.host.page.dom, n, kind) { return true; }
        let frame = self.node_frame(n);
        let (p, local, scroll) = match frame.and_then(|f| self.host.frames.by_iframe.get(&f).map(|st| (f, st))) {
            None => {
                let p = self.host.input.last_pointer.unwrap_or(Point::ZERO);
                (p, self.local_point(n,p).unwrap_or(p), self.host.paint_tree.viewport_scroll)
            }
            // Inside a frame, client coordinates are the frame viewport's.
            Some((f, st)) => {
                let p = self.host.input.pointer_frame.filter(|&(pf, _)| pf == f).map(|(_, fp)| fp)
                    .unwrap_or_else(|| self.frame_viewport_point(f, self.host.input.last_pointer.unwrap_or(Point::ZERO)));
                (p, self.local_point_in(&st.render.paint_tree, n, p).unwrap_or(p), st.render.scroll)
            }
        };
        let motion = self.host.input.movement;
        let pointer = kind.starts_with("pointer") || kind.ends_with("pointercapture");
        let button = if pointer && !matches!(kind, "pointerdown" | "pointerup") { -1. } else { f64::from(button) };
        let mut numbers = vec![("clientX",p.x as f64),("clientY",p.y as f64),("button",button),
            ("buttons",self.host.input.buttons as f64),("pageX",(p.x+scroll.x) as f64),("pageY",(p.y+scroll.y) as f64),
            ("offsetX",local.x as f64),("offsetY",local.y as f64),("movementX",motion.x as f64),("movementY",motion.y as f64)];
        if pointer { numbers.push(("pointerId",1.)); }
        let related_target = related.filter(|&other| self.host.owner_document(other) == self.host.owner_document(n));
        // A boundary event, and one that capture sends to its element, is about no pseudo-element.
        let pseudo = self.host.input.pointer_pseudo.filter(|&(at, pseudo)| at == n && self.host.input.active_capture.is_none()
            && matches!(kind, "pointerdown" | "mousedown" | "pointermove" | "mousemove" | "pointerup" | "mouseup" | "click" | "dblclick")
            && self.host.has_pseudo(at, pseudo)).map(|(_, pseudo)| pseudo);
        let init = EventInit {related_target,numbers:&numbers,pseudo,strings:if pointer { &[("pointerType","mouse")] } else { &[] },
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
        self.host.input.pointer_pseudo = hit.as_ref().and_then(|h| Some((h.node, h.pseudo?)));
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
        let document = self.document;
        self.process_capture(events);
        if self.document != document { return None; }
        let found = self.element_at(point);
        self.update_hover(found, events)
    }

    pub(super) fn update_hover(&mut self, found: Option<(NodeId, CursorKind)>, events: &mut Events) -> Option<NodeId> {
        let document = self.document;
        let node = self.host.input.active_capture.or_else(|| found.map(|(node, _)| node));
        let hover = node.map_or_else(Vec::new, |n| self.hover_chain(n));
        if hover != self.host.input.hover {
            let previous = std::mem::replace(&mut self.host.input.hover, hover.clone());
            move_state(&mut self.host, TrackedPseudo::Hover, &previous, &hover);
            let (old, new) = (previous.first().copied(), hover.first().copied());
            for (out, leave) in [("pointerout", "pointerleave"), ("mouseout", "mouseleave")] {
                if let Some(n) = old {
                    self.mouse_event(n, out, true, true, 0, new, events);
                    if self.document != document { return None; }
                }
                for &n in previous.iter().filter(|n| !hover.contains(n)) {
                    self.mouse_event(n, leave, false, false, 0, new, events);
                    if self.document != document { return None; }
                }
            }
            for (over, enter) in [("pointerover", "pointerenter"), ("mouseover", "mouseenter")] {
                if let Some(n) = new {
                    self.mouse_event(n, over, true, true, 0, old, events);
                    if self.document != document { return None; }
                }
                for &n in hover.iter().rev().filter(|n| !previous.contains(n)) {
                    self.mouse_event(n, enter, false, false, 0, old, events);
                    if self.document != document { return None; }
                }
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

    pub(super) fn set_active(&mut self, active: Vec<NodeId>) {
        if active == self.host.input.active { return; }
        let previous = std::mem::replace(&mut self.host.input.active, active.clone());
        for n in move_state(&mut self.host, TrackedPseudo::Active, &previous, &active) {
            if self.host.page.dom.element_data(n).is_some_and(|e| e.is_html("button") || e.is_html("input")) {
                crate::form_build::show_press(&mut self.host, n);
            }
        }
    }

    pub(crate) fn scroll_viewport(&mut self, to: Point) -> bool {
        self.restore = None;
        self.host.scroll_to(None, to, false)
    }
}
