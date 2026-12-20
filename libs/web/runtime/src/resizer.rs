#![forbid(unsafe_code)]
//! The resizer (`resize`, CSS UI 4 §4.2): the user drags the corner of a box to a new size, which
//! goes to its `style` attribute as script would write it. The input that does so is not the
//! page's: it sees no mouse events for it. Cost: the press asks each element around the pointer
//! for its style once; a move of the pointer costs one test while no box is being resized.

use super::*;
use makepad_web_css::{BoxSizing, Direction, PropId};
use makepad_web_types::Size;

/// The side of the square a resizer takes up in its corner, and the least size it leaves a box.
const GRIP: f32 = 15.0;

/// The least change of a size that shows.
const LAYOUT_UNIT: f32 = 1.0 / 64.0;

/// The box being resized.
#[derive(Clone, Copy)]
pub(crate) struct Resizing {
    pub node: NodeId,
    /// Where the pointer took hold, from the corner.
    held: Point,
    at: Point,
}

/// The resizer of a laid out box, and a pointer.
struct Grip {
    /// The pointer from the corner, positive outside the box.
    pointer: Point,
    /// Whether the width and the height change.
    axes: [bool; 2],
    /// What `width` and `height` have to be for the box to keep its size.
    size: Size,
    /// The least of them.
    least: Size,
}

impl PageSession {
    /// Takes the input that starts, continues or ends the resizing of a box.
    pub(super) fn resizer_input(&mut self, input: &WebInputEvent, events: &mut Events) -> bool {
        match *input {
            WebInputEvent::MouseDown { x, y, button: 0, .. } => {
                let at = Point::new(x, y);
                let Some(hit) = self.deep_hit_test(at) else { return false };
                let held = self.hover_chain(hit.node).into_iter().find_map(|node| {
                    let p = self.grip(node, at)?.pointer;
                    (-GRIP..=0.0).contains(&p.x).then_some(())?;
                    (-GRIP..=0.0).contains(&p.y).then_some(Resizing { node, held: p, at })
                });
                self.host.input.resizing = held;
                held.is_some()
            }
            WebInputEvent::MouseMove { x, y } => {
                let Some(resizing) = self.host.input.resizing else { return false };
                self.resize_box(resizing, Point::new(x, y), events);
                true
            }
            WebInputEvent::MouseUp { button: 0, .. } => self.host.input.resizing.take().is_some(),
            _ => false,
        }
    }

    fn resize_box(&mut self, resizing: Resizing, at: Point, events: &mut Events) {
        if at == resizing.at { return; }
        self.host.input.resizing = Some(Resizing { at, ..resizing });
        self.host.ensure_layout_for_js();
        let Some(Grip { pointer, axes, size, least }) = self.grip(resizing.node, at) else { return };
        let sizes = [("width", size.width, pointer.x - resizing.held.x, least.width),
            ("height", size.height, pointer.y - resizing.held.y, least.height)];
        let sizes = sizes.into_iter().zip(axes).filter(|&(_, resizes)| resizes)
            .map(|((name, size, by, least), _)| (name, size, (size + by).max(least)))
            .filter(|&(_, from, to)| (to - from).abs() > LAYOUT_UNIT).map(|(name, _, to)| (name, format!("{to}px")));
        let sizes: Vec<(&str, String)> = sizes.collect();
        if sizes.is_empty() { return; }
        self.in_realm_of(resizing.node, events, |cx| {
            let element = crate::js_host::with_host(cx, |vm, h| Ok(h.wrap_node(vm, resizing.node)))?;
            let style = crate::js_host::prop(cx, element, "style")?;
            for (name, size) in &sizes { crate::elem_bindings::css(cx, style, name, Some(size), "set", "")?; }
            Ok(())
        });
    }

    /// The resizer of `node` and the pointer at `at` in the page's viewport; `None` for a box
    /// without one.
    fn grip(&self, node: NodeId, at: Point) -> Option<Grip> {
        let style = self.host.holder_styles(node)?.elements.get(&node)?;
        let (inherited, bs) = (&style.inherited, &style.box_style);
        let vertical = inherited.writing_mode().is_vertical();
        let axes = match bs.ext.as_ref()?.extra(PropId::Resize)? {
            "both" => [true, true],
            "horizontal" => [true, false],
            "vertical" => [false, true],
            "inline" => [!vertical, vertical],
            "block" => [vertical, !vertical],
            _ => return None,
        };
        if crate::focus_js::is_inert(&self.host, node) { return None; }
        let data = self.host.page.dom.element_data(node)?;
        if !(bs.is_scroll_container() || data.is_html("textarea") || data.is_html("iframe")) { return None; }
        let tree = self.host.holder_tree(node)?;
        let index = tree.index_of(layout_id(node))?;
        let at = self.node_frame(node).map_or(at, |frame| self.frame_viewport_point(frame, at));
        let p = crate::cssom_extra::geometry::from_viewport(tree, index, at)?;
        let n = &tree.nodes[index];
        // The corner is where the scrollbars meet: at the left in a right-to-left box.
        let x = if inherited.direction == Direction::Rtl { n.padding_box.x - p.x } else { p.x - n.padding_box.right() };
        let sized = if bs.limits.box_sizing == BoxSizing::BorderBox { n.border_box } else { n.content_box };
        let zoom = (inherited.effective_zoom() as f32).max(f32::MIN_POSITIVE);
        let least = |border: f32, sized: f32| ((border.min(GRIP) - (border - sized)) / zoom).max(0.0);
        Some(Grip {
            pointer: Point::new(x / zoom, (p.y - n.padding_box.bottom()) / zoom),
            axes,
            size: Size::new(sized.width / zoom, sized.height / zoom),
            least: Size::new(least(n.border_box.width, sized.width), least(n.border_box.height, sized.height)),
        })
    }
}
