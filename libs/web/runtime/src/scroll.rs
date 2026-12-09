#![forbid(unsafe_code)]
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
    /// A wheel-scrolled frame's targets (its document or a box in it) and whether the
    /// event bubbles: their `"scrollend"` for the next frame, fired in their own realm.
    pending_frame_scrollend: Vec<(makepad_web_dom::NodeId, bool)>,
}

impl SmoothScrolls {
    pub fn is_active(&self) -> bool {
        !self.motions.is_empty() || !self.pending_scroll.is_empty() || !self.pending_scrollend.is_empty()
            || !self.pending_frame_scrollend.is_empty()
    }
    pub fn clear(&mut self) {
        self.motions.clear();
        self.pending_scroll.clear();
        self.pending_scrollend.clear();
        self.pending_frame_scrollend.clear();
    }
    fn queue(&mut self, port: ScrollPort, scroll: bool, end: bool) {
        if scroll && !self.pending_scroll.contains(&port) {
            self.pending_scroll.push(port);
        }
        if end && !self.pending_scrollend.contains(&port) {
            self.pending_scrollend.push(port);
        }
    }
}

impl WebHost {
    pub(crate) fn scroll_to(&mut self, port: ScrollPort, to: Point, smooth: bool) -> bool {
        self.scroll_to_with_events(port, to, smooth, true, true)
    }

    /// [`Self::scroll_to`], queueing the instant move's `scroll` and `scrollend`
    /// events only when asked (a caller that fires them itself asks for neither).
    pub(crate) fn scroll_to_with_events(&mut self, port: ScrollPort, to: Point, smooth: bool, queue_scroll: bool, queue_end: bool) -> bool {
        let Some(movement) = ScrollMove::apply(&mut self.paint_tree, port, to) else { return false };
        let changed = movement.from != movement.to;
        self.finish_scroll_with(movement, smooth, self.clock.now(), (queue_scroll, queue_end));
        changed
    }

    /// Commit an instant move, or restore its starting position for the
    /// animation. A new request supersedes any motion on this scrollport.
    pub(crate) fn finish_scroll(&mut self, movement: ScrollMove, smooth: bool, now: f64) {
        self.finish_scroll_with(movement, smooth, now, (true, true));
    }

    fn finish_scroll_with(&mut self, movement: ScrollMove, smooth: bool, now: f64, (queue_scroll, queue_end): (bool, bool)) {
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
            crate::interaction::carousel_active::on_scroll(self);
            // A script that scrolls may add its listeners right after the call
            // (`scrollTo(x, y)`, then wait for `scrollend`): with scripts the events wait
            // for the next frame whether or not anyone listens yet.
            if queue_scroll || queue_end {
                let require_listener = !self.config.enable_js;
                self.queue_scroll_events_for(port, queue_scroll, queue_end, require_listener);
            }
        }
    }

    /// The element a port's events go to: the document for the viewport.
    pub(crate) fn scroll_target(&self, port: ScrollPort) -> Option<makepad_web_dom::NodeId> {
        match port {
            Some(id) => crate::tree_build::dom_node(id, &self.owners),
            None => Some(self.page.doc),
        }
    }

    /// Whether a `kind` (`scroll`/`scrollend`) listener can hear `port`'s event:
    /// the viewport's also counts `<body>`'s event handler attribute, which is the window's.
    pub(crate) fn has_scroll_listener(&self, port: ScrollPort, kind: &str) -> bool {
        let dom = &self.page.dom;
        let Some(node) = self.scroll_target(port) else { return false };
        if self.events.has_any_listener(dom, node, kind) {
            return true;
        }
        let attr = if kind == "scroll" { "onscroll" } else { "onscrollend" };
        port.is_none() && dom.document_element(self.page.doc)
            .and_then(|html| dom.children(html).find(|&c| dom.element_data(c).is_some_and(|e| e.is_html("body"))))
            .is_some_and(|body| dom.has_attr(body, attr))
    }

    /// Queues `port`'s `scroll` and (with `end`) `scrollend` events for the next frame,
    /// each only when a listener can hear it. During a scroll gesture the `scrollend`
    /// waits for the gesture's end.
    pub(crate) fn queue_scroll_events(&mut self, port: ScrollPort, end: bool) {
        self.queue_scroll_events_for(port, true, end, true);
    }

    /// [`Self::queue_scroll_events`]; without `require_listener` the events are queued even
    /// with no listener yet, and the next frame fires them to whoever listens by then.
    fn queue_scroll_events_for(&mut self, port: ScrollPort, scroll: bool, end: bool, require_listener: bool) {
        let scroll = scroll && (!require_listener || self.has_scroll_listener(port, "scroll"));
        let gesture = end && self.input.scroll_gesture_active;
        if gesture && !self.input.gesture_scrolled_ports.contains(&port) {
            self.input.gesture_scrolled_ports.push(port);
        }
        let end = end && !gesture && (!require_listener || self.has_scroll_listener(port, "scrollend"));
        self.smooth_scrolls.queue(port, scroll, end);
    }
}

impl PageSession {
    /// After the user moved `port` (a wheel tick, the host's scroll bar): its one `scroll`
    /// event now, its `scrollend` next frame or, during a gesture, at the gesture's end.
    /// After a wheel tick moved `port` of the frame `iframe` holds (`None`: its viewport):
    /// the `scroll` at its document or box now, in the frame's realm, and its `scrollend`
    /// next frame, each only when a listener can hear it.
    pub(crate) fn frame_scrolled(&mut self, iframe: makepad_web_dom::NodeId, port: ScrollPort, events: &mut Events) {
        let frame = self.host.frames.by_iframe.get(&iframe);
        let Some(target) = frame.and_then(|f| match port {
            Some(id) => crate::tree_build::dom_node(id, &f.render.owners),
            None => Some(f.doc),
        }) else { return };
        let bubbles = port.is_none();
        let dom = &self.host.page.dom;
        if self.host.events.has_any_listener(dom, target, "scrollend") {
            let pending = &mut self.host.smooth_scrolls.pending_frame_scrollend;
            if !pending.contains(&(target, bubbles)) { pending.push((target, bubbles)); }
        }
        if self.host.events.has_any_listener(&self.host.page.dom, target, "scroll") {
            self.fire_node(target, "scroll", "Event", bubbles, false, Default::default(), events);
        }
    }

    pub(crate) fn user_scrolled(&mut self, port: ScrollPort, events: &mut Events) {
        self.host.queue_scroll_events_for(port, false, true, true);
        if self.host.has_scroll_listener(port, "scroll") {
            if let Some(node) = self.host.scroll_target(port) {
                self.fire(Some(node), "scroll", "Event", port.is_none(), false, Default::default(), events);
            }
        }
    }

    /// The end of a scroll gesture: the `:hover` update it deferred, then the
    /// `scrollend` of every port it scrolled, once each, at the resting position.
    pub(crate) fn end_scroll_gesture(&mut self, events: &mut Events) {
        let document = self.document;
        if std::mem::take(&mut self.host.input.hover_deferred) {
            if let Some(p) = self.host.input.last_pointer() {
                self.pointer(p, events);
            }
        }
        for port in std::mem::take(&mut self.host.input.gesture_scrolled_ports) {
            if self.document != document {
                return;
            }
            if let Some(node) = self.host.scroll_target(port).filter(|_| self.host.has_scroll_listener(port, "scrollend")) {
                self.fire(Some(node), "scrollend", "Event", port.is_none(), false, Default::default(), events);
            }
        }
    }

    pub(crate) fn step_smooth_scrolls(&mut self, events: &mut Events) {
        if !self.host.smooth_scrolls.is_active() { return; }
        let now = self.host.clock.now();
        let host = &mut self.host;
        let mut changed = Vec::new();
        let mut ended = Vec::new();
        let mut moved = false;
        let resolve = |port: ScrollPort| -> Option<makepad_web_dom::NodeId> {
            match port {
                Some(id) => crate::tree_build::dom_node(id, &host.owners),
                None => Some(host.page.doc),
            }
        };
        for port in std::mem::take(&mut host.smooth_scrolls.pending_scroll) {
            if let Some(node) = resolve(port) { changed.push((node, port)); }
        }
        for port in std::mem::take(&mut host.smooth_scrolls.pending_scrollend) {
            if let Some(node) = resolve(port) { ended.push((node, port)); }
        }
        let frame_ended = std::mem::take(&mut host.smooth_scrolls.pending_frame_scrollend);
        host.smooth_scrolls.motions.retain(|&port, motion| {
            let Some(old) = offset(&host.paint_tree, port) else { return false };
            // A quarter-second ease-in-out, with exact endpoints.
            let progress = ((now - motion.start_ms) / 250.).clamp(0., 1.) as f32;
            let k = progress * progress * (3. - 2. * progress);
            let p = if progress == 1. { motion.to } else { Point::new(
                motion.from.x + (motion.to.x - motion.from.x) * k,
                motion.from.y + (motion.to.y - motion.from.y) * k,
            ) };
            let stepped = set_offset(&mut host.paint_tree, port, p) != Some(old);
            if stepped {
                host.dirty.paint = true;
                moved = true;
                if port.is_some() {
                    host.paint_cache.invalidate_inner_scroll();
                }
            }
            // The motion moved (it starts only when its ends differ), so its end fires
            // `scrollend` even when its last tick lands where the one before it did.
            if let Some(node) = resolve(port) {
                if stepped && !changed.contains(&(node, port)) {
                    changed.push((node, port));
                }
                if progress >= 1. && !ended.contains(&(node, port)) {
                    ended.push((node, port));
                }
            }
            progress < 1.
        });
        if moved {
            crate::interaction::carousel_active::on_scroll(host);
        }
        let nav = self.nav_id;
        // The viewport's listeners include `<body>`'s `onscroll`/`onscrollend` attributes.
        for (node, port) in changed {
            if self.nav_id != nav { break; }
            if self.host.has_scroll_listener(port, "scroll") {
                self.fire(Some(node), "scroll", "Event", port.is_none(), false, Default::default(), events);
            }
        }
        for (node, port) in ended {
            if self.nav_id != nav { break; }
            if self.host.has_scroll_listener(port, "scrollend") {
                self.fire(Some(node), "scrollend", "Event", port.is_none(), false, Default::default(), events);
            }
        }
        for (node, bubbles) in frame_ended {
            if self.nav_id != nav { break; }
            self.fire_node(node, "scrollend", "Event", bubbles, false, Default::default(), events);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{PageSession, RuntimeConfig, RuntimeEvent};
    use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size, WebInputEvent};

    fn page(html: &str, enable_js: bool) -> PageSession {
        let mut page = PageSession::new(Size::new(400., 300.), RuntimeConfig { enable_js, ..RuntimeConfig::default() });
        page.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
        page
    }

    fn input(page: &mut PageSession, input: WebInputEvent) -> Vec<RuntimeEvent> {
        page.handle_command(PageCommand::Input(input), &mut FixedTextMeasurer)
    }

    fn eval(page: &mut PageSession, source: &str) -> String {
        let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
        events.into_iter().find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { value, .. }) => Some(value),
            _ => None,
        }).expect("an eval result")
    }

    fn wheel(dy: f32) -> WebInputEvent {
        WebInputEvent::Wheel { x: 100., y: 100., dx: 0., dy }
    }

    fn hovered(events: &[RuntimeEvent]) -> Vec<Option<String>> {
        events.iter().filter_map(|e| match e { RuntimeEvent::HoverUrlChanged(u) => Some(u.clone()), _ => None }).collect()
    }

    #[test]
    fn wheel_fires_single_scroll_event_and_no_spurious_raf() {
        let tall = "<body style='margin:0'><div style='height:2000px'>tall</div></body>";
        let mut quiet = page(tall, false);
        input(&mut quiet, wheel(40.));
        assert_eq!(quiet.paint_tree().viewport_scroll.y, 40.);
        assert!(!quiet.has_pending_raf(), "no listener, no frame to wake for");
        let mut p = page(tall, true);
        eval(&mut p, "var n=0,e=0;addEventListener('scroll',()=>n++);addEventListener('scrollend',()=>e++)");
        input(&mut p, wheel(40.));
        p.advance_time(std::time::Duration::from_millis(16), true, &mut FixedTextMeasurer);
        assert_eq!(eval(&mut p, "n+'/'+e"), "1/1", "one scroll and one scrollend per wheel tick");
        input(&mut p, wheel(-400.));
        input(&mut p, wheel(-40.));
        p.advance_time(std::time::Duration::from_millis(16), true, &mut FixedTextMeasurer);
        assert_eq!(eval(&mut p, "n"), "2", "a tick at the scroll limit moves nothing and fires nothing");
        // `scrollTo(x, y)`, then a `scrollend` listener added after the call: the instant
        // move's events wait for the next frame, so the late listener still hears its end.
        eval(&mut p, "var late=0;scrollTo(0,120);document.addEventListener('scrollend',()=>late++)");
        p.advance_time(std::time::Duration::from_millis(16), true, &mut FixedTextMeasurer);
        assert_eq!(eval(&mut p, "late"), "1", "a scrollend listener added after scrollTo() hears it");
    }

    #[test]
    fn scroll_gesture_defers_hover_until_end() {
        let mut html = String::from("<body style='margin:0'>");
        for i in 0..50 {
            html.push_str(&format!("<a href='/l{i}' style='display:block;height:40px'>link {i}</a>"));
        }
        let mut p = page(&html, false);
        let ev = input(&mut p, WebInputEvent::MouseMove { x: 100., y: 20. });
        assert_eq!(hovered(&ev), [Some("https://t.test/l0".to_string())]);
        assert!(p.set_scroll_gesture_active(true, &mut FixedTextMeasurer).is_empty());
        let mut during = Vec::new();
        for _ in 0..5 {
            during.extend(hovered(&input(&mut p, wheel(40.))));
        }
        assert!(during.is_empty(), "no hover work during the gesture: {during:?}");
        assert_eq!(p.paint_tree().viewport_scroll.y, 200.);
        let ev = p.set_scroll_gesture_active(false, &mut FixedTextMeasurer);
        assert_eq!(hovered(&ev), [Some("https://t.test/l5".to_string())], "one update at the resting target");
        assert!(hovered(&p.set_scroll_gesture_active(false, &mut FixedTextMeasurer)).is_empty(), "ending twice does nothing");
    }
}
