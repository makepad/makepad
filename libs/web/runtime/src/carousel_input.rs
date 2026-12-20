#![forbid(unsafe_code)]
//! CSS Overflow 5 carousels, the input half: pressing, activating and keyboard navigation of
//! scroll markers and scroll buttons.

use super::*;

impl PageSession {
    fn inert_marker(&self, target: CarouselTarget) -> bool {
        if !target.is_marker() { return false; }
        let carousel = &self.host.page.pictures.carousel;
        carousel.find(target).and_then(|b| b.style.inherited.ext.as_deref())
            .and_then(|e| e.extra(makepad_web_css::PropId::Interactivity)) == Some("inert")
    }

    /// The primary button went down on carousel pseudo-element `target`: it becomes `:active`
    /// and takes focus, with `document.activeElement` its scroll container. A marker of a
    /// `links` group is a link: it takes no focus and leaves no element focused. False for a
    /// disabled button, which takes nothing.
    pub(crate) fn carousel_press(&mut self, target: CarouselTarget, events: &mut Events) -> bool {
        if self.inert_marker(target) { return false; }
        if let CarouselTarget::ScrollButton { scroller, dir } = target {
            if self.host.input.carousel.disabled.get(&(scroller, dir)).copied().unwrap_or(true) {
                return false;
            }
        }
        let link = self.is_link_marker(target);
        if link {
            self.set_focus(None, events);
        } else {
            self.carousel_focus(target, events);
        }
        self.host.input.carousel.pressed_pseudo = Some(target);
        self.host.dirty.style = true;
        true
    }

    /// Focuses carousel pseudo-element `target` (a click or Tab), with `document.activeElement`
    /// its scroll container, or no element for a `links` group's marker.
    pub(crate) fn carousel_focus(&mut self, target: CarouselTarget, events: &mut Events) {
        let focus = (!self.is_link_marker(target)).then(|| target.scroller());
        self.set_focus(focus, events);
        self.host.input.carousel.focused_pseudo = Some(target);
        self.host.dirty.style = true;
    }

    fn is_link_marker(&self, target: CarouselTarget) -> bool {
        target.is_marker() && self.host.page.pictures.carousel.scrollers.get(&target.scroller())
            .is_some_and(|b| b.mode == ScrollMarkerGroupMode::Links)
    }

    /// The carousel pseudo-elements Tab stops at for `scroller`, each with the place in tree
    /// order it takes (`(index, 0)` just before the element at `start`, `(index, 2)` just after
    /// its last descendant at `end`): its enabled scroll buttons, then its group's markers, of
    /// which a `tabs` group offers only the active one and a `links` group every one.
    pub(crate) fn carousel_tab_stops(&self, scroller: NodeId, start: usize, end: usize) -> Vec<(usize, u8, CarouselTarget)> {
        let Some(boxes) = self.host.page.pictures.carousel.scrollers.get(&scroller) else { return Vec::new() };
        let st = &self.host.input.carousel;
        let enabled = |t: &CarouselTarget| matches!(*t, CarouselTarget::ScrollButton { dir, .. } if st.disabled.get(&(scroller, dir)) == Some(&false));
        let mut stops: Vec<_> = boxes.buttons.iter().map(|b| b.target).filter(enabled).map(|t| (start, 0, t)).collect();
        if boxes.group.is_some() {
            let (at, side) = if boxes.pos == ScrollMarkerGroupPos::After { (end, 2) } else { (start, 0) };
            let active = st.active_by_group.get(&scroller).copied().unwrap_or(0);
            let tabs = boxes.mode == ScrollMarkerGroupMode::Tabs;
            stops.extend(boxes.markers.iter().enumerate().filter(|&(i, _)| !tabs || i == active).map(|(_, b)| (at, side, b.target)));
        }
        stops
    }

    /// Activation behaviour of a carousel pseudo-element (a click, or Enter on its focus).
    pub(crate) fn carousel_activate(&mut self, target: CarouselTarget) {
        if self.inert_marker(target) { return; }
        let carousel = &self.host.page.pictures.carousel;
        let Some(boxes) = carousel.scrollers.get(&target.scroller()) else { return };
        let (scroller, is_root) = (target.scroller(), boxes.is_root);
        let port_id = (!is_root).then(|| layout_id(scroller));
        match target {
            CarouselTarget::ElementMarker { target: item, .. } => {
                let Some(index) = marker_index(carousel, target) else { return };
                let (block, inline) = boxes.markers[index].snap;
                crate::cssom_runtime::scroll_node_into_view(&mut self.host, item, block, inline, true, Some(false), false);
                self.carousel_pin(target, is_root, index);
                self.host.input.focus_nav_start = Some((item, true));
            }
            CarouselTarget::ColumnMarker { multicol, column_idx, .. } => {
                let Some(index) = marker_index(carousel, target) else { return };
                let snap = boxes.markers[index].snap;
                self.host.ensure_layout_for_js();
                let tree = &self.host.paint_tree;
                let columns = tree.find(layout_id(multicol)).map_or(&[][..], |n| column_boxes_of(tree, n));
                let rect = columns.get(column_idx).copied();
                self.host.input.focus_nav_start = columns.get(column_idx..).map(|remaining|
                    column_focus_start(&self.host.page.dom, tree, multicol, remaining));
                if let (Some(rect), Some(p)) = (rect, port(tree, scroller, is_root)) {
                    self.host.scroll_to(port_id, aligned_offset(&p, rect, snap), false);
                }
                self.carousel_pin(target, is_root, index);
            }
            CarouselTarget::ScrollButton { dir, .. } => {
                if self.host.input.carousel.disabled.get(&(scroller, dir)).copied().unwrap_or(true) {
                    return;
                }
                self.host.ensure_layout_for_js();
                let Some(style) = self.host.styles.elements.get(&scroller) else { return };
                let (wm, d) = (style.inherited.writing_mode(), style.inherited.direction);
                let (Some(edge), Some(p)) = (dir.scroll_button_edge(wm, d), port(&self.host.paint_tree, scroller, is_root)) else { return };
                let (dx, dy) = (p.rect.width * BUTTON_STEP, p.rect.height * BUTTON_STEP);
                let to = match edge {
                    PhysicalEdge::Left => Point::new(p.offset.x - dx, p.offset.y),
                    PhysicalEdge::Right => Point::new(p.offset.x + dx, p.offset.y),
                    PhysicalEdge::Top => Point::new(p.offset.x, p.offset.y - dy),
                    PhysicalEdge::Bottom => Point::new(p.offset.x, p.offset.y + dy),
                };
                self.host.input.carousel.pinned_by_group.remove(&scroller);
                self.host.scroll_to(port_id, to, false);
            }
            CarouselTarget::Group { .. } | CarouselTarget::AnchorTarget { .. } => {}
        }
    }

    /// Makes `marker`, at `index`, the active one of its group, pinned at the offset it scrolled to.
    fn carousel_pin(&mut self, marker: CarouselTarget, is_root: bool, index: usize) {
        let scroller = marker.scroller();
        let offset = port(&self.host.paint_tree, scroller, is_root).map_or(Point::ZERO, |p| p.offset);
        let st = &mut self.host.input.carousel;
        st.pinned_by_group.insert(scroller, (marker, offset));
        if st.active_by_group.insert(scroller, index) != Some(index) {
            self.host.dirty.style = true;
        }
    }

    /// Keys on a focused carousel pseudo-element: Enter and Space activate it; in a `tabs`
    /// group the arrow keys move focus to the previous or next marker and activate it.
    /// True when the key was the carousel's.
    pub(crate) fn carousel_key(&mut self, key: &str) -> bool {
        let Some(target) = self.host.input.carousel.focused_pseudo else { return false };
        if matches!(key, "Enter" | " ") {
            self.carousel_activate(target);
            // A `links` marker is a link: following it keeps no focus on it.
            if self.is_link_marker(target) && self.host.input.carousel.focused_pseudo.take().is_some() {
                self.host.dirty.style = true;
            }
            return true;
        }
        let carousel = &self.host.page.pictures.carousel;
        let Some(boxes) = carousel.scrollers.get(&target.scroller()) else { return false };
        if !target.is_marker() || boxes.mode != ScrollMarkerGroupMode::Tabs {
            return false;
        }
        let Some(index) = marker_index(carousel, target) else { return false };
        let flow = self.host.styles.elements.get(&target.scroller()).map(|s| s.inherited.writing_space()).unwrap_or_default();
        // Whether the physical axes run to the left and up.
        let (inline, block) = (flow.mode.is_inline_reversed(flow.dir), flow.mode.is_block_rtl());
        let (left, up) = if flow.inline_is_y() { (block, inline) } else { (inline, false) };
        let next = match key {
            "ArrowRight" | "ArrowLeft" if (key == "ArrowLeft") == left => index + 1,
            "ArrowDown" | "ArrowUp" if (key == "ArrowUp") == up => index + 1,
            "ArrowLeft" | "ArrowRight" | "ArrowUp" | "ArrowDown" => index.wrapping_sub(1),
            "Home" => 0,
            "End" => boxes.markers.len().saturating_sub(1),
            _ => return false,
        };
        let count = boxes.markers.len();
        let next = if next == usize::MAX { count - 1 } else { next % count };
        let next_target = boxes.markers[next].target;
        self.host.input.carousel.focused_pseudo = Some(next_target);
        self.host.dirty.style = true;
        self.carousel_activate(next_target);
        true
    }
}

/// Locate the first focusable origin in the selected column, continuing into later
/// columns or past the multicol element when the selected column contains no stop.
fn column_focus_start(dom: &makepad_web_dom::Dom, tree: &PaintableTree, multicol: NodeId, columns: &[Rect]) -> (NodeId, bool) {
    let mut best = None;
    let mut limit = columns.len();
    let mut last = multicol;
    for node in dom.descendants(multicol) {
        last = node;
        if crate::frame_input::sequential_tab_index(dom, node).is_none() { continue; }
        let Some(rect) = tree.border_box(layout_id(node)) else { continue };
        if let Some(index) = columns[..limit].iter().position(|col| col.intersects(rect)) {
            if index == 0 { return (node, true); }
            best = Some(node);
            limit = index;
        }
    }
    best.map_or((last, false), |node| (node, true))
}
