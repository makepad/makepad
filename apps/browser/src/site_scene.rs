//! Pages drawn from their scenes (`MAKEPAD_WEB_SCENES=0` opts out). A placement asks its site for scenes
//! as it starts; every frame's scene goes into the tab's [`SceneView`], in order, whatever
//! becomes of the frame. While the view holds the current document's scene, the surface draws a
//! list flattened from it: culled to the viewport, at the compositor's own scroll offsets and
//! animated values. Wheels and scroll moves go to the scene's compositor, which tells the site
//! where its containers went (`SiteCommand::SyncScrolls`) and leaves to the page the wheels a
//! listener may cancel.
//!
//! A list frame uses the display-list compositor until a scene installs again. If the wire
//! refuses a scene-only frame, the last presentation stays up through resynchronization.
//! The compositors number the placement's moves and site wheels as one.
//!
//! Cost: a frame with changed ink visits blocks for culling and copies visible items. A
//! property move refreshes their surrounding scopes, splicing newly visible edge blocks.
//! Acknowledgments of the positions already shown leave the surface alone.
#![forbid(unsafe_code)]

use super::*;
use makepad_web_renderer::{SceneView, SiteWheel};
use makepad_web_runtime::CommittedFrame;

/// Whether a tab drew from its scene before a frame, and after it.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct SceneDraw {
    pub was: bool,
    pub now: bool,
    /// The commit only acknowledges scroll positions already on screen.
    pub acknowledged: bool,
    /// A no-delta acknowledgment corrected a live offset.
    pub adjusted: bool,
    /// No drawable replacement. Keep the last presentation through resync.
    pub refused: bool,
}

impl NativeTab {
    pub(crate) fn wheel_coalescing(&self) -> wt::input::WheelCoalescing {
        use wt::input::WheelCoalescing::*;
        if self.resize_pending() { return Separate; }
        if let Some(view) = self.scene.as_ref().filter(|v| v.shows()) {
            return view.compositor().culler().wheel_coalescing();
        }
        let Some(f) = &self.latest_frame else { return Separate };
        if f.nested_scroll_rects.iter().any(|r| r.projected) { Separate } else { Parallel }
    }

    pub(super) fn resize_pending(&self) -> bool {
        self.viewport.zip(self.latest_frame.as_ref()).is_some_and(|((w, h, dpi), f)| f.viewport != wt::Size::new(w, h) || f.dpi != dpi)
    }

    /// Keep the association of each item with its source block through installation.
    pub(crate) fn show_scene_on(&self, cx: &mut Cx, surface: &mut WebSurface) -> bool {
        let Some(view) = self.scene.as_ref().filter(|view| view.shows()) else { return false };
        let Some(frame) = &self.latest_frame else { return false };
        let viewport = wt::Rect::new(0., 0., frame.viewport.width, frame.viewport.height);
        if crate::zoom::is_default(self.zoom) {
            surface.set_scene(cx, view, viewport);
        } else {
            let list = view.flatten(viewport);
            surface.set_display_list(cx, Rc::new(crate::zoom::zoomed_list(&list, self.zoom)));
        }
        true
    }

    /// Shows the page on `surface`, the tab being the shown one: its scene when it draws from
    /// one, else its frame's list.
    pub(crate) fn show_on(&self, cx: &mut Cx, surface: &mut WebSurface) {
        if self.show_scene_on(cx, surface) { return; }
        if let Some(list) = self.make_surface_list() { surface.set_display_list_with_gen(cx, list, self.structure_gen(), self.zoom); }
    }
}

impl NativeBackend {
    pub(crate) fn wheel_coalescing(&self) -> wt::input::WheelCoalescing {
        use wt::input::WheelCoalescing::Separate;
        // Before hit testing we don't know the child's axes or placement.
        self.active.and_then(|id| self.tabs.get(&id)).filter(|tab| tab.embedded.is_empty())
            .map_or(Separate, NativeTab::wheel_coalescing)
    }

    /// The shown tab, with a wheel at `at` by `delta` (surface points) in its CSS px, when its
    /// compositor may place the wheel by itself: no resize is pending, and no child surface,
    /// listener transaction or wheel the site has not taken in yet is ahead of it.
    fn own_wheel(&self, surface: &WebSurface, at: wt::Point, delta: wt::Point) -> Option<(&NativeTab, wt::Point, wt::Point)> {
        let tab = self.tabs.get(&self.active?)?;
        let waiting = tab.latest_frame.as_ref().is_some_and(|f| surface.compositor().pending_wheel_seq > f.ack_wheel_seq);
        if waiting || tab.resize_pending() || surface.hit_surface(at).is_some() { return None; }
        let (at, delta) = (wt::Point::new(at.x / tab.zoom, at.y / tab.zoom), wt::Point::new(delta.x / tab.zoom, delta.y / tab.zoom));
        (!surface.compositor().in_wheel_transaction(at)).then_some((tab, at, delta))
    }

    /// Whether the shown page's compositor scrolls a wheel at `at` by `delta` (surface points)
    /// by itself, so a smooth glide may carry it over frames: no listener may cancel it, and
    /// with wheels kept separate only the root moves. Passive listeners hear its notch once.
    pub(crate) fn may_glide(&self, surface: &WebSurface, at: wt::Point, delta: wt::Point) -> bool {
        let separate = self.wheel_coalescing() == wt::input::WheelCoalescing::Separate;
        let Some((tab, at, delta)) = self.own_wheel(surface, at, delta) else { return false };
        let Some(view) = tab.scene.as_ref().filter(|view| view.shows()) else {
            return !separate && surface.compositor().can_async_scroll(at.x, at.y, delta.x, delta.y).is_ok();
        };
        let plan = view.compositor().plan_wheel(at, delta);
        !matches!(plan.site, SiteWheel::Decides { .. }) && !plan.moves.is_empty()
            && (!separate || plan.moves.iter().all(|(port, _)| port.scroll_node == 0))
    }

    /// Whether a wheel by `delta` lands at `to` as at `from` (surface points): the shown page's
    /// compositor places it by itself at both, moving the same containers alike, and no listener
    /// may cancel it at either. Two plans; O(wheel regions + scroll chain) each.
    pub(crate) fn wheel_lands_alike(&self, surface: &WebSurface, from: wt::Point, to: wt::Point, delta: wt::Point) -> bool {
        let (Some((tab, from, delta)), Some((_, to, _))) = (self.own_wheel(surface, from, delta), self.own_wheel(surface, to, delta)) else { return false };
        let Some(view) = tab.scene.as_ref().filter(|view| view.shows()) else {
            return surface.compositor().wheel_lands_alike(from, to, delta);
        };
        let plan = |at| Some(view.compositor().plan_wheel(at, delta)).filter(|plan| !matches!(plan.site, SiteWheel::Decides { .. }));
        plan(from).is_some_and(|plan_from| plan(to) == Some(plan_from))
    }

    /// Create a placement's view before its first scene can arrive.
    pub(super) fn start_scenes(&mut self, cx: &mut Cx, id: TabId, wire: u64) {
        let fonts = self.catalog(cx).shaper().clone();
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        tab.scene = Some(SceneView::new(wire, wt::SurfaceId(wire), fonts));
        tab.scene_asked = false;
    }

    /// The host applied one of the tab's `Resources` batches: the scenes painted after it may
    /// install.
    pub(super) fn scene_resources_applied(&mut self, id: TabId) {
        if let Some(view) = self.tabs.get_mut(&id).and_then(|tab| tab.scene.as_mut()) { view.resources_applied(); }
    }

    /// Takes `frame`'s scene into its tab's view, before the frame is shown or dropped, and
    /// keeps the two compositors' numbering one. A refused scene that wants a whole one asks
    /// the site for it, once until one installs.
    pub(super) fn take_scene(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, frame: &CommittedFrame) -> SceneDraw {
        let shown = self.active == Some(id);
        let Some(tab) = self.tabs.get_mut(&id) else { return SceneDraw::default() };
        let Some(view) = tab.scene.as_mut() else { return SceneDraw::default() };
        let c = if shown { surface.compositor_mut() } else { &mut tab.compositor };
        let was = view.shows();
        // A frame of an earlier document is dropped, its scene with it.
        if frame.nav_epoch < c.current_nav_epoch { return SceneDraw { was, now: was, refused: true, ..Default::default() }; }
        // After hiding, an in-flight scene can no longer update the saved
        // viewport. The hibernated site sends a fresh full scene on wake.
        if !shown && !was && frame.scene_required && tab.display_list.is_some()
            && tab.latest_frame.as_ref().is_some_and(|f| f.scene_required
                && (f.nav_epoch, f.doc_incarnation) == (frame.nav_epoch, frame.doc_incarnation))
        {
            return SceneDraw { refused: true, ..Default::default() };
        }
        let changed = !tab.latest_frame.as_ref().is_some_and(|f|
            (f.nav_epoch, f.doc_incarnation, f.frame_rev) == (frame.nav_epoch, frame.doc_incarnation, frame.frame_rev));
        // A scene-only frame carries no list. If the wire rejected its
        // companion scene, it asked for a full one and this is only an ack.
        if frame.scene_required && frame.scene.is_none() && (changed || !was) {
            return SceneDraw { was, now: was, refused: true, ..Default::default() };
        }
        view.share_numbering(c);
        let taken = view.take_frame(frame.doc_incarnation, frame.nav_epoch, frame.scene.as_deref(), changed);
        let acknowledged = matches!(&taken, Ok(true));
        let adjusted = taken.is_ok() && frame.scene.is_none() && view.shows()
            && view.acknowledge_frame(frame.ack_scroll_seq, frame.ack_wheel_seq);
        view.share_numbering(c);
        if was && !view.shows() && frame.scene.is_none() { view.release(); }
        let draw = SceneDraw { was, now: view.shows(), acknowledged, adjusted, refused: taken.is_err() };
        let ask = match taken {
            Ok(_) => {
                tab.scene_asked &= frame.scene.is_none();
                false
            }
            Err(refusal) => refusal.wants_full_scene() && !std::mem::replace(&mut tab.scene_asked, true),
        };
        if ask { self.send_tab(cx, surface, id, |tab_id| SiteCommand::RequestFullScene { tab_id }); }
        draw
    }

    /// A wheel at `at` by `delta` (the page's CSS px) over the shown page, when it draws from its
    /// scene: the scene's compositor moves its containers now, without the site, and tells the
    /// site where they went; a wheel a listener may cancel goes to the page, numbered. Passive
    /// listeners hear `heard` (see [`Self::wheel_step`]). Whether the page draws from a scene.
    /// O(wheel regions + scroll chain), plus a flatten on a move.
    pub(super) fn scene_wheel(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, at: wt::Point, delta: wt::Point,
        dispatch: WheelDispatch, heard: Option<wt::Point>) -> bool {
        let Some(view) = self.tabs.get_mut(&id).and_then(|tab| tab.scene.as_mut()).filter(|view| view.shows()) else { return false };
        let plan = view.compositor_mut().wheel(at, delta);
        let c = surface.compositor_mut();
        view.share_numbering(c);
        if matches!(plan.site, SiteWheel::Decides { .. }) { c.fallback_scroll_hits += 1; }
        else if !plan.moves.is_empty() { c.async_scroll_hits += 1; }
        if let Some(heard) = heard.filter(|_| matches!(plan.site, SiteWheel::Observes)) {
            self.send_wheel(cx, surface, id, None, at, heard, dispatch, None);
        }
        if !plan.moves.is_empty() { self.scene_moved(cx, surface, id); }
        if let SiteWheel::Decides { wheel_seq, .. } = plan.site {
            self.send_wheel(cx, surface, id, Some(wheel_seq), at, delta, dispatch, None);
        }
        true
    }

    /// Moves the shown page's root scroll to `to` (its CSS px, held in range), when it draws
    /// from its scene. Whether it does.
    pub(super) fn scene_scroll_to(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, to: wt::Point) -> bool {
        let Some(tab) = self.tabs.get_mut(&id) else { return false };
        let Some(view) = tab.scene.as_mut().filter(|view| view.shows()) else { return false };
        // Find can reveal a match along an overflow:hidden axis. The
        // scene's user range is pinned there until the page scrolls.
        let key = wt::ScrollKey { placement_id: view.placement_id(), scroll_node: 0 };
        let c = surface.compositor_mut();
        if let (Some(s), Some(frame)) = (view.compositor().scrolls().range(key), &c.committed) {
            let target = frame.clamp_scroll(to);
            if (s.min.x == s.max.x && target.x != s.offset.x) || (s.min.y == s.max.y && target.y != s.offset.y) {
                c.latest_scroll_seq += 1;
                let (seq, zoom) = (c.latest_scroll_seq, tab.zoom);
                view.share_numbering(c);
                self.sync_scroll(cx, surface, id, seq, target, None, zoom);
                return true;
            }
        }
        if view.scroll_root_to(to).is_some() { self.scene_moved(cx, surface, id); }
        true
    }

    /// Advances the shown scene's compositor animations to `vsync_ns`; whether anything moved.
    pub(super) fn tick_scene(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, vsync_ns: u64) -> bool {
        let Some(tab) = self.tabs.get_mut(&id) else { return false };
        let Some(view) = tab.scene.as_mut().filter(|view| view.shows()) else { return false };
        if !view.compositor_mut().tick_animations(vsync_ns) { return false; }
        tab.show_on(cx, surface);
        true
    }

    /// The shown scene's compositor moved a container: the surface draws it there now, and the
    /// site hears where it went.
    fn scene_moved(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId) {
        self.invalidate_parts(id);
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        let Some(view) = tab.scene.as_mut() else { return };
        let sync = view.compositor_mut().take_sync();
        view.share_numbering(surface.compositor_mut());
        let root = view.root_scroll();
        tab.show_on(cx, surface);
        if let Some(root) = root { self.note_view_scroll(id, root); }
        if let Some(sync) = sync { self.send_tab(cx, surface, id, |_| SiteCommand::SyncScrolls(sync)); }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::wait_for;
    use super::*;
    use std::time::Duration;

    const PAGE: &str = "<body style='margin:0'><div style='height:3000px;background:linear-gradient(red,blue)'>tall</div></body>";

    fn scene_shows(native: &NativeBackend, id: TabId) -> bool {
        native.tabs[&id].scene.as_ref().is_some_and(SceneView::shows)
    }

    /// Where the drawn list has its root scroll.
    fn drawn_scroll(surface: &WebSurface) -> Option<wt::Point> {
        surface.display_list()?.items.iter().find_map(|item| match item {
            wt::DisplayItem::PushScroll { id: wt::ScrollId(0), offset } => Some(*offset),
            _ => None,
        })
    }

    #[test]
    fn a_page_drawn_from_its_scene_scrolls_without_its_site_and_the_site_follows() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        let app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
        app.with_webview(&mut cx, |cx, view| {
            let mut native = NativeBackend::new(view.widget_uid(), false, Default::default());
            if std::env::var_os("MAKEPAD_WEB_SCENES").is_none() {
                assert!(native.scenes, "new placements paint scenes by default");
            }
            native.scenes = true;
            view.native = Some(native);
            let id = view.new_tab(cx, "about:blank", true);
            let native = view.native.as_mut().unwrap();
            let surface = &mut view.native_surface;
            native.sync_viewport(cx, surface, dvec2(400., 300.), 1.);
            native.command(cx, surface, id, wt::PageCommand::LoadHtml { base_url: "https://scene.test/".into(), html: PAGE.into() });
            wait_for(cx, native, surface, "the first scene", |n| scene_shows(n, id)
                && n.tabs[&id].latest_frame.as_ref().is_some_and(|f| f.content_size.height >= 3000.));
            let drawn = surface.display_list().cloned().expect("the scene is drawn");
            assert_eq!(drawn.viewport, wt::Size::new(400., 300.));
            assert!(!drawn.items.is_empty());
            assert!(native.tabs[&id].latest_frame.as_ref().unwrap().display_list.items.is_empty(),
                "the site sends the page's paint once");

            // The scene's compositor takes the wheel at once; the surface draws the new offset.
            native.input(cx, surface, wt::WebInputEvent::Wheel { x: 50., y: 50., dx: 0., dy: 700. });
            assert_eq!(drawn_scroll(surface), Some(wt::Point::new(0., 700.)), "the wheel moved the drawn page before the site heard of it");
            assert_eq!(native.tabs[&id].latest_frame.as_ref().unwrap().scroll_offset.y, 700.);
            // The site takes the move in: its frames come back at the compositor's offset, and
            // the display-list compositor numbers on after the scene's move.
            wait_for(cx, native, surface, "the site to take the scroll in", |n|
                n.tabs[&id].latest_frame.as_ref().is_some_and(|f| f.ack_scroll_seq >= 1 && f.scroll_offset.y == 700.));
            assert!(scene_shows(native, id) && surface.compositor().latest_scroll_seq >= 1);
            let stats = native.tabs[&id].scene.as_ref().unwrap().compositor().culler().stats();
            assert_eq!(stats.scroll_ack_scene_rebuilds, 0, "taking the scroll in costs no whole scene");

            // A scroll bar drag moves the root the same way, held in its range.
            native.scroll_page_to(cx, surface, 0., 1e6);
            assert_eq!(drawn_scroll(surface), Some(wt::Point::new(0., 2700.)), "the root stops at the end of its range");
            native.eval_js(cx, surface, id, "console.log('at ' + scrollY)".into());
            wait_for(cx, native, surface, "the page to see the bar's scroll", |n| n.tabs[&id].log.iter()
                .any(|entry| entry.from_page && entry.text.as_ref() == "at 2700"));

            native.eval_js(cx, surface, id, "document.body.style.overflow='hidden'; scrollTo(0,0)".into());
            wait_for(cx, native, surface, "the locked viewport", |n| n.tabs[&id].latest_frame.as_ref()
                .is_some_and(|f| f.scene_required && f.scroll_offset.y == 0.));
            let list = surface.display_list().unwrap();
            assert_eq!(list.content_size.height, list.viewport.height);
            // Find uses this absolute path even when there is no bar to drag.
            native.scroll_page_to(cx, surface, 0., 350.);
            wait_for(cx, native, surface, "the page to reveal the match", |n| n.tabs[&id].latest_frame.as_ref()
                .is_some_and(|f| f.scroll_offset.y == 350.));
            native.wheel_scroll(cx, surface, 50., 50., 0., 70.);
            assert_eq!(drawn_scroll(surface), Some(wt::Point::new(0., 350.)));
            native.settle_idle(cx, surface, id, Duration::from_secs(2));
            assert!(scene_shows(native, id));
        }).unwrap();
    }

    #[test]
    fn without_scenes_the_page_is_drawn_from_its_display_list() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        let app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
        app.with_webview(&mut cx, |cx, view| {
            let mut native = NativeBackend::new(view.widget_uid(), false, Default::default());
            native.scenes = false;
            view.native = Some(native);
            let id = view.new_tab(cx, "about:blank", true);
            let native = view.native.as_mut().unwrap();
            let surface = &mut view.native_surface;
            assert!(!native.scenes, "the display-list fallback stays active");
            native.command(cx, surface, id, wt::PageCommand::LoadHtml { base_url: "https://scene.test/".into(), html: PAGE.into() });
            native.settle_idle(cx, surface, id, Duration::from_secs(2));
            let tab = &native.tabs[&id];
            assert!(tab.scene.is_none() && tab.latest_frame.as_ref().is_some_and(|f| f.scene.is_none()));
            assert!(!tab.latest_frame.as_ref().unwrap().display_list.items.is_empty());
        }).unwrap();
    }
}
