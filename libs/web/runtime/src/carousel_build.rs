#![forbid(unsafe_code)]
//! CSS Overflow 5 carousels, the builder half: each carousel box as a layout node with its
//! persistent id, placed where `carousel.rs` says (the group beside its scroll container, the
//! buttons after it, each marker where its originating element is).

use super::*;

impl<'a> Builder<'a> {
    /// One carousel box: a pseudo-element box with its persistent id, showing its `content`.
    fn carousel_box(&mut self, b: &'a CarouselBox, tag: &str, depth: u32) -> Option<LayoutInputNode> {
        let style = &b.style;
        if style.box_style.display == Display::None {
            return None;
        }
        let owner = b.target.owner();
        self.owners.insert(b.id, owner);
        self.counters.enter(depth, style, false);
        if let Some(replacement) = self.content_replacement(style) {
            return Some(element_node(b.id, tag, self.cx.pictures.used_style(style), vec![], replacement, None));
        }
        let text = self.content_text(&style.box_style.misc.content).unwrap_or_default();
        // A scroll button lays out as a `<button>` does: a native face unless `appearance: none`
        // drops it or its display asks for its contents as boxes.
        let structured = style.box_style.paint.appearance_none || matches!(style.box_style.display,
            Display::Contents | Display::Grid | Display::InlineGrid | Display::Flex | Display::InlineFlex);
        if matches!(b.target, CarouselTarget::ScrollButton { .. }) && !structured {
            let form = makepad_web_types::FormControlKind::Button { label: crate::form_build::collapsed(&text), pressed: false };
            let replacement = Replacement { content: Some(makepad_web_layout::PaintContent::Form(form.into())), ..Replacement::default() };
            return Some(element_node(b.id, tag, self.cx.pictures.used_style(style), vec![], replacement, None));
        }
        // Flattening display:contents removes the marker's element box. Its text fragment
        // then carries the persistent hit-test id so an activation still identifies the marker.
        let generated = self.generated_id(owner);
        let (box_id, text_id) = if b.target.is_marker() && style.box_style.display == Display::Contents {
            (generated, b.id)
        } else { (b.id, generated) };
        let text = LayoutInputNode::Text { id: text_id, text };
        Some(element_node(box_id, tag, self.cx.pictures.used_style(style), vec![text], Replacement::default(), None))
    }

    /// Builds `node`'s `::scroll-marker` where its counters stand, for its group to show.
    /// Called right after the counters entered `node`.
    pub(in crate::tree_build) fn carousel_marker(&mut self, node: NodeId, depth: u32) {
        let carousel: &'a CarouselStyles = &self.cx.pictures.carousel;
        let Some(&(scroller, index)) = carousel.marker_of.get(&node) else { return };
        let Some(b) = carousel.scrollers.get(&scroller).and_then(|s| s.markers.get(index)) else { return };
        if let Some(marker) = self.carousel_box(b, "::scroll-marker", depth) {
            self.carousel_pending.entry(scroller).or_default().push((b.id, marker));
        }
    }

    /// The `::scroll-marker-group` of `scroller` holding its markers built so far.
    fn carousel_group(&mut self, scroller: NodeId, boxes: &'a ScrollerBoxes, depth: u32) -> Option<LayoutInputNode> {
        let mut built = self.carousel_pending.remove(&scroller).unwrap_or_default().into_iter().peekable();
        let group = boxes.group.as_ref()?;
        if group.style.box_style.display == Display::None {
            return None;
        }
        self.owners.insert(group.id, scroller);
        // The group is a sibling of its scroller in the box tree but no element of the
        // document: a `counter-reset` on it must not reach the scroller's following siblings.
        let outer = self.counters.clone();
        self.counters.enter(depth, &group.style, false);
        let mut children = Vec::with_capacity(boxes.markers.len());
        for b in &boxes.markers {
            if matches!(b.target, CarouselTarget::ColumnMarker { .. }) {
                children.extend(self.carousel_box(b, "::column::scroll-marker", depth + 1));
            } else if built.peek().is_some_and(|(id, _)| *id == b.id) {
                children.extend(built.next().map(|(_, node)| node));
            }
        }
        self.counters = outer;
        Some(element_node(group.id, "::scroll-marker-group", self.cx.pictures.used_style(&group.style), children,
            Replacement::default(), None))
    }

    fn carousel_buttons(&mut self, boxes: &'a ScrollerBoxes, depth: u32, out: &mut Vec<LayoutInputNode>) {
        for b in &boxes.buttons {
            out.extend(self.carousel_box(b, "::scroll-button", depth));
        }
    }

    /// Puts `node`'s box (`built`) into its parent's `out` with the carousel boxes it
    /// generates around it: a `before` group, the box, its buttons, an `after` group.
    pub(in crate::tree_build) fn carousel_siblings(&mut self, node: NodeId, depth: u32, built: Option<LayoutInputNode>, out: &mut Vec<LayoutInputNode>) {
        let carousel: &'a CarouselStyles = &self.cx.pictures.carousel;
        let Some(boxes) = carousel.scrollers.get(&node).filter(|b| !b.is_root) else {
            out.extend(built);
            return;
        };
        let Some(built) = built else {
            self.carousel_pending.remove(&node);
            return;
        };
        let mut group = self.carousel_group(node, boxes, depth);
        if boxes.pos == ScrollMarkerGroupPos::Before {
            out.extend(group.take());
        }
        out.push(built);
        self.carousel_buttons(boxes, depth, out);
        out.extend(group);
    }

    /// The viewport's carousel boxes, as the first or last children of the root box.
    pub(in crate::tree_build) fn carousel_root(&mut self, root: NodeId, children: &mut Vec<LayoutInputNode>) {
        let carousel: &'a CarouselStyles = &self.cx.pictures.carousel;
        let Some(boxes) = carousel.scrollers.get(&root).filter(|b| b.is_root) else { return };
        let mut group = self.carousel_group(root, boxes, 1);
        if boxes.pos == ScrollMarkerGroupPos::Before {
            if let Some(group) = group.take() {
                children.insert(0, group);
            }
        }
        self.carousel_buttons(boxes, 1, children);
        children.extend(group);
    }
}
