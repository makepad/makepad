//! Smooth mouse wheels over the shown page: what a glide scrolls ([`Glide`]) and the notches the
//! page may still cancel.
//!
//! A notch over a container the compositor scrolls glides at once. A listener that may cancel it,
//! a child surface, or a scroller only the site can place hears it first (`WheelAct::Ask`): the
//! site scrolls nothing and answers whether it is canceled, and one let through glides like any
//! other. As in Chrome, further notches of that run are then only observed.
//!
//! A glide keeps the container it started from, whatever its scrolling brings under the resting
//! pointer: a frame, another scroller or a listener's element neither stop nor take it. Where
//! only the site can scroll, each frame's step goes to it (`WheelAct::Step`), unheard.
//!
//! Cost: a notch is one or two wheel routes, a step one scroll chain and a flatten.
#![forbid(unsafe_code)]

use super::*;
use crate::scroll_coalesce::{PendingWheel, WheelStart};
use makepad_web_renderer::{SceneView, SiteWheel};

/// What the current run of notches scrolls.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Glide {
    document: (u64, u64),
    /// Where its latest notch was turned, in the page's CSS px.
    at: wt::Point,
    /// The scene's innermost container it scrolls. `None`: each step is hit-tested anew, by the
    /// site or the display-list compositor.
    from: Option<wt::ScrollKey>,
    /// Listeners observe each further notch.
    observed: bool,
}

/// A tab's mouse wheels in flight.
#[derive(Debug, Default)]
pub(crate) struct TabWheels {
    glide: Option<Glide>,
    /// The glide has nowhere left to go.
    ended: bool,
    /// The wheels its site was asked about: their number and place, in surface points.
    asked: VecDeque<(u64, wt::Point)>,
    /// The ones let through, each to glide once a frame took in the wheels up to its number.
    allowed: VecDeque<(u64, PendingWheel)>,
}

impl TabWheels {
    /// The site let `rest` (CSS px) of the wheels up to `seq` through.
    pub(super) fn answered(&mut self, seq: u64, rest: wt::Point, zoom: f32) {
        let mut at = None;
        while let Some((_, p)) = self.asked.pop_front_if(|(asked, _)| *asked <= seq) { at = Some(p); }
        if let Some(at) = at { self.allow(seq, at, wt::Point::new(rest.x * zoom, rest.y * zoom)); }
    }

    pub(super) fn allow(&mut self, seq: u64, at: wt::Point, delta: wt::Point) {
        if delta != wt::Point::ZERO { self.allowed.push_back((seq, PendingWheel { x: at.x, y: at.y, dx: delta.x, dy: delta.y })); }
    }
}

impl NativeTab {
    fn unzoomed(&self, p: wt::Point) -> wt::Point { wt::Point::new(p.x / self.zoom, p.y / self.zoom) }

    fn over_child(&self, surface: &WebSurface, at: wt::Point) -> bool {
        !self.embedded.is_empty() && surface.hit_surface(at).is_some_and(|hit| self.pointer_target(hit).is_some())
    }

    /// Whether the compositor may place a wheel at `at` (surface points) by itself: no resize is
    /// pending, and no child surface, listener transaction or wheel the site has not taken in yet
    /// is ahead of it.
    fn owns_wheel(&self, surface: &WebSurface, at: wt::Point) -> bool {
        let c = surface.compositor();
        let waiting = self.latest_frame.as_ref().is_some_and(|f| c.pending_wheel_seq > f.ack_wheel_seq);
        !waiting && !self.resize_pending() && !self.over_child(surface, at) && !c.in_wheel_transaction(self.unzoomed(at))
    }

    /// Whether a wheel by `delta` over the scene's container `from` still moves something.
    fn moves_from(&self, from: wt::ScrollKey, at: wt::Point, delta: wt::Point) -> bool {
        self.scene.as_ref().filter(|view| view.shows()).is_some_and(|view| {
            let c = view.compositor();
            !c.scrolls().plan_wheel_from(&c.spatial(), from, at, delta).moves.is_empty()
        })
    }

    /// The running glide, when a notch at `at` (CSS px) goes on with it.
    fn continued(&self, surface: &WebSurface, at: wt::Point) -> Option<Glide> {
        let c = surface.compositor();
        self.wheels.glide.filter(|g| g.from.is_some() && g.at == at && g.document == c.document() && c.continues_wheel())
    }

    /// Makes `glide` the tab's; whether it scrolls what the one before it did.
    fn take_glide(&mut self, glide: Glide) -> WheelStart {
        let before = self.wheels.glide.replace(glide);
        WheelStart::Glide { joins: before.is_some_and(|g| (g.document, g.from) == (glide.document, glide.from)) }
    }
}

impl NativeBackend {
    /// How a smooth notch at `at` by `delta` (surface points) starts over the shown page.
    pub(crate) fn start_glide(&mut self, surface: &WebSurface, at: wt::Point, delta: wt::Point) -> WheelStart {
        let Some(tab) = self.active.and_then(|id| self.tabs.get_mut(&id)).filter(|tab| tab.latest_frame.is_some()) else { return WheelStart::Whole };
        let (point, css) = (tab.unzoomed(at), tab.unzoomed(delta));
        if tab.continued(surface, point).and_then(|g| g.from).is_some_and(|from| tab.moves_from(from, point, css)) {
            return WheelStart::Glide { joins: true };
        }
        if !tab.owns_wheel(surface, at) { return WheelStart::Ask; }
        let document = surface.compositor().document();
        let (from, observed) = if let Some(view) = tab.scene.as_ref().filter(|view| view.shows()) {
            let plan = view.compositor().plan_wheel(point, css);
            if matches!(plan.site, SiteWheel::Decides { .. }) { return WheelStart::Ask; }
            if plan.moves.is_empty() { return WheelStart::Whole; }
            (view.compositor().glide_start(point, css), plan.site == SiteWheel::Observes)
        } else {
            match surface.compositor().can_async_scroll(point.x, point.y, css.x, css.y) {
                // Past the painted margin the list shows what it has while the site refills it.
                Ok(_) | Err(ScrollFallbackReason::OutsideOverscan { .. }) => (None, false),
                Err(_) => return WheelStart::Ask,
            }
        };
        tab.take_glide(Glide { document, at: point, from, observed })
    }

    /// Whether a notch at `at` (surface points) goes on with a glide the page already let through.
    pub(crate) fn glides_on(&self, surface: &WebSurface, at: wt::Point) -> bool {
        self.active.and_then(|id| self.tabs.get(&id)).is_some_and(|tab| tab.continued(surface, tab.unzoomed(at)).is_some())
    }

    /// The next notch the page let through, and whether it joins the running glide.
    pub(crate) fn next_allowed_wheel(&mut self, surface: &WebSurface) -> Option<(PendingWheel, bool)> {
        let tab = self.tabs.get_mut(&self.active?)?;
        let acked = tab.latest_frame.as_ref()?.ack_wheel_seq;
        while let Some((_, w)) = tab.wheels.allowed.pop_front_if(|(seq, _)| *seq <= acked) {
            let at = wt::Point::new(w.x, w.y);
            let (point, css) = (tab.unzoomed(at), tab.unzoomed(wt::Point::new(w.dx, w.dy)));
            let scene = tab.scene.as_ref().filter(|view| view.shows() && !tab.over_child(surface, at) && !tab.resize_pending());
            let from = scene.and_then(|view| view.compositor().glide_start(point, css));
            // Nothing there has room for it.
            if from.is_some_and(|from| !tab.moves_from(from, point, css)) { continue; }
            let start = tab.take_glide(Glide { document: surface.compositor().document(), at: point, from, observed: true });
            return Some((w, start == WheelStart::Glide { joins: true }));
        }
        None
    }

    /// The user did something else: a notch the page was asked about no longer scrolls it.
    pub(crate) fn drop_wheel_asks(&mut self) {
        let Some(tab) = self.active.and_then(|id| self.tabs.get_mut(&id)) else { return };
        tab.wheels.asked.clear();
        tab.wheels.allowed.clear();
        for child in tab.embedded.values_mut() { child.drop_asks(); }
    }

    /// Whether the last step found the glide at its end.
    pub(crate) fn take_glide_ended(&mut self) -> bool {
        self.active.and_then(|id| self.tabs.get_mut(&id)).is_some_and(|tab| std::mem::take(&mut tab.wheels.ended))
    }

    /// Scrolls by the glide's step `w`; the page's listeners hear `heard`, the notch it starts
    /// (both in surface points).
    pub(crate) fn glide_step(&mut self, cx: &mut Cx, surface: &mut WebSurface, w: PendingWheel, heard: Option<wt::Point>) {
        let Some(id) = self.active else { return };
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        let Some(glide) = tab.wheels.glide else { return };
        if glide.document != surface.compositor().document() {
            (tab.wheels.glide, tab.wheels.ended) = (None, true);
            return;
        }
        let css = tab.unzoomed(wt::Point::new(w.dx, w.dy));
        let heard_css = heard.map(|h| tab.unzoomed(h));
        if let Some(from) = glide.from.filter(|_| tab.scene.as_ref().is_some_and(SceneView::shows)) {
            if let Some(notch) = heard_css {
                if !surface.compositor_mut().begin_wheel(std::time::Instant::now()) { tab.wheel_site = None; }
                let dispatch = if tab.wheel_site.take() != Some((wt::SurfaceId::LOCAL, glide.at)) { WheelDispatch::Start }
                    else { WheelDispatch::continuation(tab.wheel_coalescing()) };
                if glide.observed { self.send_wheel(cx, surface, id, None, glide.at, notch, dispatch, None, WheelAct::Step); }
            }
            let Some(tab) = self.tabs.get_mut(&id) else { return };
            let Some(view) = tab.scene.as_mut() else { return };
            let plan = view.compositor_mut().wheel_from(from, glide.at, css);
            if !matches!(plan.site, SiteWheel::Decides { .. }) {
                view.share_numbering(surface.compositor_mut());
                if plan.moves.is_empty() {
                    tab.wheels.ended = css != wt::Point::ZERO;
                } else {
                    surface.compositor_mut().async_scroll_hits += 1;
                    self.scene_moved(cx, surface, id);
                }
                return;
            }
            // A held displacement follows it now: the site takes the rest.
            tab.wheels.glide = Some(Glide { from: None, ..glide });
        }
        if css != wt::Point::ZERO || heard.is_some() { self.wheel_step(cx, surface, w.x, w.y, w.dx, w.dy, heard, WheelAct::Step); }
    }

    /// Lets the page's listeners hear a wheel at `at` by `delta` (surface points); it scrolls
    /// nothing until the site's answer.
    pub(super) fn ask_wheel(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, at: wt::Point, delta: wt::Point, dispatch: WheelDispatch) {
        let Some(tab) = self.tabs.get_mut(&id).filter(|tab| tab.latest_frame.is_some()) else { return };
        let c = surface.compositor_mut();
        c.fallback_scroll_hits += 1;
        c.pending_wheel_seq += 1;
        let seq = c.pending_wheel_seq;
        if let Some(view) = &mut tab.scene { view.share_numbering(c); }
        tab.wheels.asked.push_back((seq, at));
        let (point, css) = (tab.unzoomed(at), tab.unzoomed(delta));
        self.send_wheel(cx, surface, id, Some(seq), point, css, dispatch, None, WheelAct::Ask);
    }

    /// Whether a wheel by `delta` lands at `to` as at `from` (surface points): the shown page's
    /// compositor places it by itself at both, moving the same containers alike, and no listener
    /// may cancel it at either. Two plans; O(wheel regions + scroll chain) each.
    pub(crate) fn wheel_lands_alike(&self, surface: &WebSurface, from: wt::Point, to: wt::Point, delta: wt::Point) -> bool {
        let Some(tab) = self.active.and_then(|id| self.tabs.get(&id)) else { return false };
        if !tab.owns_wheel(surface, from) || !tab.owns_wheel(surface, to) { return false; }
        let (from, to, delta) = (tab.unzoomed(from), tab.unzoomed(to), tab.unzoomed(delta));
        let Some(view) = tab.scene.as_ref().filter(|view| view.shows()) else {
            return surface.compositor().wheel_lands_alike(from, to, delta);
        };
        let plan = |at| Some(view.compositor().plan_wheel(at, delta)).filter(|plan| !matches!(plan.site, SiteWheel::Decides { .. }));
        plan(from).is_some_and(|plan_from| plan(to) == Some(plan_from))
    }
}
