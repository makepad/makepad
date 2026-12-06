//! CSSOM scrolling samples only the boxes with a pending smooth scroll.
use crate::js_host::WebHost;
use crate::session::{Events, PageSession};
use makepad_web_layout::{LayoutNodeId, PaintableTree};
use makepad_web_types::Point;
use std::collections::BTreeMap;

pub(crate) type ScrollPort = Option<LayoutNodeId>; // None is the viewport.

fn offset(tree: &PaintableTree, port: ScrollPort) -> Option<Point> {
    match port { Some(id) => Some(tree.find(id)?.scroll_offset), None => Some(tree.viewport_scroll) }
}

fn set_offset(tree: &mut PaintableTree, port: ScrollPort, to: Point) -> Option<Point> {
    match port { Some(id) => tree.set_scroll_offset(id, to), None => Some(tree.set_viewport_scroll(to)) }
}

pub(crate) struct ScrollMove {
    port: ScrollPort,
    from: Point,
    to: Point,
}

impl ScrollMove {
    /// Apply the clamped destination now so an enclosing scrollport can
    /// compute its alignment using the final position of every inner port.
    pub fn apply(tree: &mut PaintableTree, port: ScrollPort, to: Point) -> Option<Self> {
        let from = offset(tree, port)?;
        let to = set_offset(tree, port, to)?;
        Some(Self { port, from, to })
    }
}

struct Motion { from: Point, to: Point, start_ms: f64 }

#[derive(Default)]
pub(crate) struct SmoothScrolls(BTreeMap<ScrollPort, Motion>);

impl SmoothScrolls {
    pub fn is_active(&self) -> bool { !self.0.is_empty() }
    pub fn clear(&mut self) { self.0.clear(); }
}

impl WebHost {
    pub(crate) fn scroll_to(&mut self, port: ScrollPort, to: Point, smooth: bool) -> bool {
        let Some(movement) = ScrollMove::apply(&mut self.paint_tree, port, to) else { return false };
        let changed = movement.from != movement.to;
        self.finish_scroll(movement, smooth, self.clock.now());
        changed
    }

    /// Commit an instant move, or restore its starting position for the
    /// animation. A new request supersedes any motion on this scrollport.
    pub(crate) fn finish_scroll(&mut self, movement: ScrollMove, smooth: bool, now: f64) {
        let ScrollMove { port, from, to } = movement;
        self.smooth_scrolls.0.remove(&port);
        if from == to { return; }
        if smooth {
            set_offset(&mut self.paint_tree, port, from);
            self.smooth_scrolls.0.insert(port, Motion { from, to, start_ms: now });
        } else {
            self.dirty.paint = true;
        }
    }
}

impl PageSession {
    pub(crate) fn step_smooth_scrolls(&mut self, events: &mut Events) {
        if !self.host.smooth_scrolls.is_active() { return; }
        let now = self.host.clock.now();
        let host = &mut self.host;
        let mut changed = Vec::new();
        host.smooth_scrolls.0.retain(|&port, motion| {
            let Some(old) = offset(&host.paint_tree, port) else { return false };
            // A quarter-second ease-in-out, with exact endpoints.
            let progress = ((now - motion.start_ms) / 250.).clamp(0., 1.) as f32;
            let k = progress * progress * (3. - 2. * progress);
            let p = if progress == 1. { motion.to } else { Point::new(
                motion.from.x + (motion.to.x - motion.from.x) * k,
                motion.from.y + (motion.to.y - motion.from.y) * k,
            ) };
            if set_offset(&mut host.paint_tree, port, p) != Some(old) {
                host.dirty.paint = true;
                let node = match port { Some(id) => host.owners.get(&id).copied(), None => Some(host.page.doc) };
                if let Some(node) = node { changed.push((node, port.is_none())); }
            }
            progress < 1.
        });
        let nav = self.nav_id;
        for (node, bubbles) in changed {
            if self.nav_id != nav { break; }
            self.fire(Some(node), "scroll", "Event", bubbles, false, Default::default(), events);
        }
    }
}
