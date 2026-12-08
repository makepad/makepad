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
pub(crate) struct SmoothScrolls {
    motions: BTreeMap<ScrollPort, Motion>,
    /// Ports with a pending `"scroll"` event for the next frame.
    pending_scroll: Vec<ScrollPort>,
    /// Ports with a pending `"scrollend"` event for the next frame.
    pending_scrollend: Vec<ScrollPort>,
}

impl SmoothScrolls {
    pub fn is_active(&self) -> bool {
        !self.motions.is_empty() || !self.pending_scroll.is_empty() || !self.pending_scrollend.is_empty()
    }
    pub fn clear(&mut self) {
        self.motions.clear();
        self.pending_scroll.clear();
        self.pending_scrollend.clear();
    }
    pub(crate) fn queue_scroll(&mut self, port: ScrollPort, end: bool) {
        if !self.pending_scroll.contains(&port) {
            self.pending_scroll.push(port);
        }
        if end && !self.pending_scrollend.contains(&port) {
            self.pending_scrollend.push(port);
        }
    }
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
        self.smooth_scrolls.motions.remove(&port);
        if from == to { return; }
        if smooth {
            set_offset(&mut self.paint_tree, port, from);
            self.smooth_scrolls.motions.insert(port, Motion { from, to, start_ms: now });
        } else {
            self.dirty.paint = true;
            if port.is_some() {
                self.paint_cache.invalidate_inner_scroll();
            }
            self.smooth_scrolls.queue_scroll(port, true);
        }
    }
}

impl PageSession {
    pub(crate) fn step_smooth_scrolls(&mut self, events: &mut Events) {
        if !self.host.smooth_scrolls.is_active() { return; }
        let now = self.host.clock.now();
        let host = &mut self.host;
        let mut changed = Vec::new();
        let mut ended = Vec::new();
        let resolve = |port: ScrollPort| -> Option<makepad_web_dom::NodeId> {
            match port {
                Some(id) => crate::tree_build::dom_node(id, &host.owners),
                None => Some(host.page.doc),
            }
        };
        for port in std::mem::take(&mut host.smooth_scrolls.pending_scroll) {
            if let Some(node) = resolve(port) { changed.push((node, port.is_none())); }
        }
        for port in std::mem::take(&mut host.smooth_scrolls.pending_scrollend) {
            if let Some(node) = resolve(port) { ended.push((node, port.is_none())); }
        }
        host.smooth_scrolls.motions.retain(|&port, motion| {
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
                if port.is_some() {
                    host.paint_cache.invalidate_inner_scroll();
                }
                if let Some(node) = resolve(port) {
                    if !changed.contains(&(node, port.is_none())) {
                        changed.push((node, port.is_none()));
                    }
                    if progress >= 1. && !ended.contains(&(node, port.is_none())) {
                        ended.push((node, port.is_none()));
                    }
                }
            }
            progress < 1.
        });
        let nav = self.nav_id;
        for (node, bubbles) in changed {
            if self.nav_id != nav { break; }
            if self.host.events.has_any_listener(&self.host.page.dom, node, "scroll") {
                self.fire(Some(node), "scroll", "Event", bubbles, false, Default::default(), events);
            }
        }
        for (node, bubbles) in ended {
            if self.nav_id != nav { break; }
            if self.host.events.has_any_listener(&self.host.page.dom, node, "scrollend") {
                self.fire(Some(node), "scrollend", "Event", bubbles, false, Default::default(), events);
            }
        }
    }
}
