#![forbid(unsafe_code)]
//! The sites' news on the UI thread. Each beat (a signal or a frame) takes at most
//! `EVENT_BUDGET` events from every site, in order: a turn's resources arrive before its frame,
//! so the pictures and fonts a display list draws are uploaded before the list is installed;
//! the ones it lets go of are removed once its frame is installed, never under a shown one.
//! A new base list costs one copy into the surface's `Rc`. Opacity changes update their
//! slots in place, and scroll or render acknowledgements install nothing.

use super::site_tab::{compositor_frame, frame_key, ChromeState};
use super::site_link::Asked;
use super::{FirstFrame, NativeBackend};
use crate::gpu_permissions::Tab3d;
use crate::history_store::{private_address, private_text, private_url};
use crate::media_perm::{AudioActivity, MediaPrompt, PromptChoice};
use crate::tabs::TabId;
use crate::webview::WebViewAction;
use makepad_web_renderer::{wt, FrameInstallAction, VideoPresentation, WebResourceStore, WebSurface};
use makepad_web_runtime::protocol_check::{display_list_resources, ProtocolEvent, ResourceId};
use makepad_web_runtime::{CommittedFrame, PageStats, ResourceOp, RuntimeEvent, SiteEvent, SiteKey, SiteReply};
use makepad_widgets::*;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

/// Events taken from one site per beat; more wait for the next signal, which is raised at once.
pub(super) const EVENT_BUDGET: usize = 256;

fn wire_of(event: &SiteEvent) -> Option<u64> {
    match event {
        SiteEvent::Frame(frame) => Some(frame.tab_id),
        SiteEvent::FrameNavigation { tab_id, .. } | SiteEvent::WheelResult { tab_id, .. } | SiteEvent::FrameMessage { tab_id, .. } | SiteEvent::EmbeddedFrames { tab_id, .. } | SiteEvent::Navigate { tab_id, .. } | SiteEvent::History { tab_id, .. } | SiteEvent::Resources { tab_id, .. } | SiteEvent::Page { tab_id, .. } | SiteEvent::Runtime { tab_id, .. }
        | SiteEvent::ChromeSnapshot { tab_id, .. } | SiteEvent::HoverUrl { tab_id, .. }
        | SiteEvent::NeedsRender { tab_id, .. } | SiteEvent::RenderAck { tab_id, .. } | SiteEvent::Unresponsive { tab_id, .. } | SiteEvent::Responsive { tab_id }
        | SiteEvent::Crashed { tab_id, .. } | SiteEvent::FreezeOutcome { tab_id, .. } => Some(*tab_id),
        SiteEvent::QueryReply { .. } => None,
    }
}

/// New pixels of the shown page: a page frame, shown by the next UI present (news before
/// one present are one frame).
fn note_page_frame(cx: &Cx, surface: &mut WebSurface) {
    surface.compositor_mut().page_frames.note(Instant::now(), cx.repaint_id());
}

// A sparse stream can go several display beats between render callbacks.
fn display_interval_ns(cx: &Cx) -> u64 {
    (cx.display_frame_interval() * 1e9).round() as u64
}

fn sign_in(tab: &super::NativeTab) -> bool {
    private_url(&tab.intended_url) || tab.history.current().is_some_and(|entry| private_url(&entry.url))
}

fn scrub_history(entry: &mut makepad_web_runtime::history::HistoryEntry, private: bool) {
    if private || private_text(&entry.url) || entry.state_json.as_deref().is_some_and(private_text) {
        entry.url = private_address(&entry.url);
        entry.state_json = None;
        entry.html = None;
    }
}

fn diagnostic(text: String) -> String {
    if private_text(&text) { "Private sign-in".into() } else { text }
}

impl NativeBackend {
    /// The storage grant and committed frame are both bound to this live
    /// placement. A site cannot choose the origin of its tools.
    pub(crate) fn webmcp_document(&self, id: TabId) -> Option<(makepad_web_net::Origin, u64, u64)> {
        let tab = self.tabs.get(&id)?;
        let frame = tab.latest_frame.as_ref()?;
        let origin = tab.storage_grant.as_ref()?.origin();
        if self.active != Some(id) || sign_in(tab) || tab.crashed.is_some() || tab.optimistic.is_some()
            || frame.tab_id != tab.wire_id || makepad_web_net::Url::parse(tab.url()).ok()?.origin() != *origin {
            return None;
        }
        Some((origin.clone(), tab.wire_id, frame.doc_incarnation))
    }

    /// Takes the sites' news; never waits. True when there was any.
    pub fn drain_events(&mut self, cx: &mut Cx, surface: &mut WebSurface) -> bool {
        // Decoder pictures and native canvas slots share the same submission timeline.
        WebResourceStore::poll_surface_retirement(cx);
        for handle in surface.resources().retry_canvas_frames(cx) {
            surface.redraw_canvas(cx, handle);
            note_page_frame(cx, surface);
        }
        // Pictures decoded on workers are uploaded by the shown page's next paint.
        if surface.resources().poll_image_work(cx) {
            surface.redraw(cx);
        }
        self.check_fonts(cx);
        self.retry_sends(surface);
        let keys: Vec<SiteKey> = self.transports.keys().cloned().collect();
        let mut any = false;
        for key in keys {
            for taken in 0..=EVENT_BUDGET {
                let Some(event) = self.transports.get(&key).and_then(|e| e.transport.try_recv()) else { break };
                if taken == EVENT_BUDGET {
                    SignalToUI::set_ui_signal();
                }
                any = true;
                self.site_event(cx, surface, &key, event);
            }
        }
        any |= self.drain_children(cx, surface);
        self.clipboard.flush(cx);
        any
    }

    /// One event from the thread of `key`; events of a page the tab no longer shows are dropped.
    pub(crate) fn site_event(&mut self, cx: &mut Cx, surface: &mut WebSurface, key: &SiteKey, event: SiteEvent) {
        if let SiteEvent::Crashed { reason, .. } = event {
            return self.site_gone(cx, surface, key, format!("Page crashed — {}", diagnostic(reason)));
        }
        let Some(entry) = self.transports.get_mut(key) else { return };
        if let SiteEvent::Unresponsive { tab_id, elapsed_ms } = event {
            entry.unresponsive = true;
            let named = self.wire_to_tab.get(&tab_id).filter(|id| entry.tabs.contains(id)).copied();
            for id in named.map_or_else(|| entry.tabs.iter().copied().collect(), |id| vec![id]) {
                if let Some(tab) = self.tabs.get_mut(&id) { tab.unresponsive_ms = Some(elapsed_ms); }
            }
            self.changed = true;
            return;
        }
        if std::mem::take(&mut entry.unresponsive) {
            for id in &entry.tabs {
                if let Some(tab) = self.tabs.get_mut(id) { tab.unresponsive_ms = None; }
            }
            self.changed = true;
        }
        if let SiteEvent::QueryReply { req_id, reply } = event {
            // Request IDs belong to the transport hosting the addressed tab.
            if !self.replies.get(&req_id).is_some_and(|asked| entry.tabs.contains(&asked.tab)) { return; }
            return self.query_reply(cx, surface, req_id, reply);
        }
        if let SiteEvent::FreezeOutcome { tab_id, document, eligible, approx_bytes } = event {
            return self.freeze_outcome(cx, key, tab_id, document, eligible, approx_bytes);
        }
        // A batch the page sent before it froze misses its parked store: a thaw would draw without it.
        if let SiteEvent::Resources { tab_id, .. } = event {
            if self.evict_parked_wire(cx, tab_id) { return; }
        }
        let Some(&id) = wire_of(&event).and_then(|wire| self.wire_to_tab.get(&wire)) else { return };
        let Some(tab) = self.tabs.get_mut(&id).filter(|tab| tab.site_key == *key && Some(tab.wire_id) == wire_of(&event)) else { return };
        if self.trace.is_enabled() {
            let wire = tab.wire_id;
            match &event {
                SiteEvent::Frame(frame) if frame.nav_epoch > tab.trace_nav_epoch => {
                    tab.trace_nav_epoch = frame.nav_epoch;
                    self.trace.record(ProtocolEvent::NavCommit { tab_id: wire, nav_epoch: frame.nav_epoch });
                    self.trace.record_site_event(&event);
                }
                // Resource ops are recorded one by one in `resource_op` so `Clear` only frees
                // resources uploaded before it in the same batch.
                SiteEvent::Resources { .. } => {}
                _ => self.trace.record_site_event(&event),
            }
        }
        match event {
            SiteEvent::FrameMessage { nav_epoch, message, .. } => {
                if let Some(parent) = tab.history.current().filter(|e| e.document == nav_epoch) {
                    if let Some(child) = message.child.and_then(|w| tab.embedded.get_mut(&w)) {
                        if let Ok(url) = makepad_web_net::Url::parse(&parent.url) {
                            child.from_parent(url.origin().to_string(), message);
                        }
                    }
                }
            }
            SiteEvent::EmbeddedFrames { nav_epoch, frames, .. } => self.place_children(cx, surface, id, nav_epoch, frames),
            SiteEvent::History { command_seq, updates, .. } => {
                for mut update in updates {
                    use makepad_web_runtime::history::HistoryUpdate;
                    let entry = match &update {
                        HistoryUpdate::Push(e) | HistoryUpdate::Set { entry: e, .. } => Some(e),
                        HistoryUpdate::Go(index) => tab.history.get(*index),
                        _ => None,
                    };
                    if let Some(e) = entry {
                        let owned = tab.storage_grant.as_ref().map_or_else(|| tab.site_key.owns(&e.url), |g|
                            makepad_web_net::Url::parse(&e.url).is_ok_and(|url| &url.origin() == g.origin()));
                        if !owned { continue; }
                    }
                    // Only the live site needs the original target. Keep the
                    // slot and document number, never a reusable sign-in URL.
                    if let HistoryUpdate::Push(e) | HistoryUpdate::Set { entry: e, .. } = &mut update {
                        scrub_history(e, sign_in(tab));
                    }
                    tab.history.apply(update);
                }
                if command_seq == tab.navigation_command_seq && tab.traversal_target == Some(tab.history.cursor()) {
                    tab.traversal_target = None;
                }
                if let Some(entry) = tab.history.current() { tab.documents = tab.documents.max(entry.document); }
                self.prune_parked(cx, id);
            }
            SiteEvent::Navigate { command_seq, load, .. } => {
                if command_seq != tab.navigation_command_seq { return; }
                let Some(load) = tab.frame_responses.as_ref().and_then(|inbox| inbox.navigation(load)) else { return };
                if let Some(url) = load.url(&tab.history) {
                    let key = Self::site_key_for(id, &url);
                    // The same navigation goes on in the site that answered it.
                    let going_on = tab.loading().then_some(tab.navigation);
                    self.place(cx, surface, id, key, load);
                    self.show_until_run(cx, surface, id, None, true);
                    if let Some((tab, navigation)) = self.tabs.get_mut(&id).zip(going_on) { tab.navigation = navigation; }
                }
            }
            SiteEvent::Frame(frame) => self.install_frame(cx, surface, id, frame),
            SiteEvent::Resources { ops, .. } => {
                tab.revision += 1;
                for op in ops { self.resource_op(cx, surface, id, op); }
                self.scene_resources_applied(id);
            }
            SiteEvent::Page { event, .. } => self.page_event(cx, surface, id, event),
            SiteEvent::Runtime { event, .. } => self.runtime_event(cx, surface, id, event),
            SiteEvent::ChromeSnapshot { url, title, loading, stats, .. } => {
                let (can_go_back, can_go_forward) = (tab.history.can_go_back(), tab.history.can_go_forward());
                self.chrome_snapshot(cx, surface, id, ChromeState { url, title, loading, can_go_back, can_go_forward }, stats);
            }
            SiteEvent::HoverUrl { url, .. } => {
                tab.hovered_url = url.filter(|url| !private_text(url)).map(Rc::from);
                // Only the shown tab's link is in the status bar.
                self.hover_changed |= self.active == Some(id);
                if self.active == Some(id) { self.pointed(); }
            }
            // Only the cycle's own answer ends it (a frame of it, or this), never `NeedsRender`.
            SiteEvent::NeedsRender { has_raf, .. } => {
                tab.needs_raf = has_raf;
                if !has_raf && self.active == Some(id) { self.deferred_render = None; }
                if !has_raf && self.active != Some(id) && !tab.video_sources.is_empty() {
                    // Inactive tabs get no display ticks. Reading the schedule
                    // releases stale pictures without taking a current one.
                    let now = wt::media::host_now_ns();
                    tab.video_sources.retain(|_, source| {
                        if source.retired() { return false; }
                        let _ = source.next_due_ns(now, None);
                        true
                    });
                }
            }
            SiteEvent::RenderAck { nav_epoch, cycle_id, .. } => {
                let shown = self.active == Some(id);
                if shown { surface.compositor_mut() } else { &mut tab.compositor }.on_render_ack(nav_epoch, cycle_id);
            }
            SiteEvent::WheelResult { wheel_seq, remainder, .. } => tab.wheels.answered(wheel_seq, remainder, tab.zoom),
            SiteEvent::FrameNavigation { .. } | SiteEvent::QueryReply { .. } | SiteEvent::Unresponsive { .. } | SiteEvent::Responsive { .. } | SiteEvent::Crashed { .. }
            | SiteEvent::FreezeOutcome { .. } => {}
        }
    }

    fn query_reply(&mut self, cx: &mut Cx, surface: &mut WebSurface, req_id: u64, reply: SiteReply) {
        // Fire-and-forget profile records use id 0 and want no answer.
        let Some(Asked { tab: id, then }) = self.replies.remove(&req_id) else { return };
        if let Some(then) = then { return self.answered.push_back((then, Ok(reply))); }
        let shown = self.active == Some(id);
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        if tab.optimistic.as_ref().is_some_and(|o| o.fence == req_id) {
            tab.optimistic = None;
            self.changed = true;
        }
        if tab.a11y_req == Some((req_id, tab.os_gen)) {
            tab.a11y_req = None;
            if let SiteReply::A11yOsSnapshot(snapshot) = reply {
                tab.keep_parts(snapshot);
                if shown { surface.redraw(cx); }
            }
        }
    }

    /// A committed frame, as the tab's compositor takes it ([`Self::show_frame`]); once it is
    /// installed, the resources the page let go of before it go.
    fn install_frame(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, frame: CommittedFrame) {
        if !self.show_frame(cx, surface, id, frame) { return; }
        if matches!(self.first_frame, FirstFrame::Awaited) && self.active == Some(id) {
            self.first_frame = FirstFrame::Shown { tab: id, at: crate::uptime_ms() };
        }
        let retired = self.tabs.get_mut(&id).map(|tab| std::mem::take(&mut tab.deferred_retires)).unwrap_or_default();
        for op in retired { self.resource(cx, surface, id, op); }
    }

    /// A resource op of the site's. A removal waits while a frame that may draw it is shown
    /// (its next frame may yet be deferred or dropped); a put of the same handle, or a clear,
    /// cancels the wait.
    fn resource_op(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, op: ResourceOp) {
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        if self.trace.is_enabled() && tab.wire_id != 0 {
            if let Some(ev) = ProtocolEvent::from_resource_op(tab.wire_id, &op) {
                if let ProtocolEvent::ResourcePut { id: res_id, .. } = ev {
                    if !tab.trace_live_resources.contains(&res_id) {
                        tab.trace_live_resources.push(res_id);
                    }
                }
                self.trace.record(ev);
            }
        }
        let handle = resource_handle(&op);
        if handle.is_some() { tab.deferred_retires.retain(|d| resource_handle(d) != handle); }
        let retire = matches!(op, ResourceOp::RemoveImage { .. } | ResourceOp::RemoveSvg { .. } | ResourceOp::RemoveCanvas { .. }
            | ResourceOp::RemoveVideo { .. } | ResourceOp::RemoveFont { .. });
        if retire && tab.latest_frame.is_some() { return tab.deferred_retires.push(op); }
        if matches!(op, ResourceOp::Clear) { tab.deferred_retires.clear(); }
        self.resource(cx, surface, id, op);
    }

    /// A committed frame, as the tab's compositor takes it: a stale one is dropped, one behind
    /// the compositor's scroll is shown shifted toward it (or waits behind the shown frame), so
    /// a busy page never snaps the view back. A tab that draws from its scene shows the scene
    /// at its compositor's scroll instead (`site_scene`). The tab's `latest_frame` is the frame
    /// shown, with the scroll it is shown at. Whether it was installed.
    pub(super) fn show_frame(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, mut frame: CommittedFrame) -> bool {
        let scene = self.take_scene(cx, surface, id, &frame);
        let shown = self.active == Some(id);
        let elements = shown && self.inspector == Some(crate::devtools::DevToolsTab::Elements);
        let Some(tab) = self.tabs.get_mut(&id) else { return false };
        // A late delta or its base must never rewind a newer patched list.
        if scene.refused || (!scene.now && tab.latest_frame.as_ref().is_some_and(|f| f.nav_epoch == frame.nav_epoch && f.frame_rev > frame.frame_rev
            && (!frame.opacity.is_empty() || !f.opacity.is_empty()))) {
            let compositor = if shown { surface.compositor_mut() } else { &mut tab.compositor };
            compositor.on_render_ack(frame.nav_epoch, frame.cycle_id);
            return false;
        }
        if let Some((sample, stats)) = &frame.perf { tab.perf.push(sample.clone(), *stats); }
        let same_list = tab.latest_frame.as_ref().is_some_and(|f| f.nav_epoch == frame.nav_epoch
            && f.frame_rev == frame.frame_rev && f.dpi == frame.dpi && f.viewport == frame.viewport);
        let new_document = tab.latest_frame.as_ref().is_some_and(|f| f.nav_epoch != frame.nav_epoch);
        // The surface moves the list it shows itself, unless that is (or was) a scene's.
        let action = match (shown, scene.was || scene.now) {
            (true, false) => surface.install_compositor_frame(cx, compositor_frame(&frame), tab.zoom),
            (true, true) => surface.compositor_mut().on_frame_committed(compositor_frame(&frame)),
            (false, _) => tab.compositor.on_frame_committed(compositor_frame(&frame)),
        };
        // A frame drawn from its scene shows at the scene's scroll.
        let scroll = match action {
            FrameInstallAction::Drop => return false,
            _ if scene.now => {
                let c = if shown { surface.compositor_mut() } else { &mut tab.compositor };
                let view = tab.scene.as_mut().unwrap();
                view.share_numbering(c);
                view.root_scroll().unwrap_or(frame.scroll_offset)
            }
            FrameInstallAction::Install { scroll, .. } => scroll,
            FrameInstallAction::Defer => return false,
        };
        // A passive handler may have installed a cancelable listener on the
        // original target. A later hit or document makes the reply stale.
        if let Some(at) = frame.cancelable_wheel.filter(|&p| shown && tab.wheel_site == Some((wt::SurfaceId::LOCAL, p))
            && tab.latest_frame.as_ref().is_some_and(|f| f.nav_epoch == frame.nav_epoch && f.doc_incarnation == frame.doc_incarnation)) {
            surface.compositor_mut().cancelable_wheel = Some(at);
        }
        // The surface moved its own list already (`install_compositor_frame`), unless it failed.
        let in_place = match shown {
            _ if scene.now => scene.was && !scene.adjusted && (frame.scene.is_none() || scene.acknowledged)
                && tab.latest_frame.as_ref().is_some_and(|f| f.scroll_offset == scroll),
            _ if scene.was => false,
            true => surface.compositor().displayed_scroll == scroll,
            false => tab.latest_frame.as_ref().is_some_and(|f| f.scroll_offset == scroll),
        };
        frame.scroll_offset = scroll;
        if new_document && shown { cx.a11y.retire_parts(self.webview_uid.0); }
        if tab.os_key.is_some_and(|key| key != frame_key(&frame)) {
            tab.os_snapshot = None;
            tab.os_key = None;
            if shown && cx.a11y.on { surface.redraw(cx); }
        }
        let scroll_moved = tab.latest_frame.as_ref().is_some_and(|f| f.scroll_offset != frame.scroll_offset);
        let patched = shown && !(scene.was || scene.now) && !same_list && !scroll_moved && !frame.opacity.is_empty()
            && tab.latest_frame.as_ref().is_some_and(|prev| {
                prev.nav_epoch == frame.nav_epoch && prev.frame_rev < frame.frame_rev
                    && prev.dpi == frame.dpi && prev.viewport == frame.viewport
                    && Arc::ptr_eq(&prev.display_list, &frame.display_list)
                    && surface.patch_display_list_opacity(cx, prev.structure_gen, tab.zoom, &frame.opacity)
            });
        let gen = frame.structure_gen;
        let display = frame.display_list.clone();
        let bind = |surface: &mut WebSurface, cx: &mut Cx| {
            surface.install_compositor_layers(cx, gen, &display.layer_slots);
            surface.install_compositor_animations(gen, &display.compositor_anims);
        };
        if !shown {
            tab.compositor.install_layers(gen, &display.layer_slots);
            tab.compositor.install_animations(gen, &display.compositor_anims);
        }
        // The installed scene is the retained base. A second copy of the
        // transaction would keep old property tables alive after a hide.
        frame.scene = None;
        frame.scene_required = scene.now;
        tab.latest_frame = Some(frame);
        if (same_list || scene.acknowledged) && in_place {
            if shown { bind(surface, cx); }
            if scroll_moved {
                tab.frame_revision += 1;
                if elements { self.page_changed(cx); }
            }
            return true;
        }
        tab.frame_revision += 1;
        tab.revision += 1;
        if shown { note_page_frame(cx, surface); }
        if !patched {
            if shown { tab.show_on(cx, surface) } else { tab.display_list = tab.make_surface_list() }
        }
        if shown { bind(surface, cx); }
        if elements { self.page_changed(cx); }
        true
    }

    fn resource(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, op: ResourceOp) {
        let shown = self.active == Some(id);
        let monitoring = self.perf_monitoring_active();
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        if let ResourceOp::PutVideoFrame { handle, frame, schedule } = op {
            let store = if shown { surface.resources() } else { &mut tab.resources };
            // A display tick can have shown this frame during the site turn.
            let duplicate = store.video(handle).is_some_and(|v| v.frame_id == frame.frame_id);
            let start = (shown && !duplicate && (monitoring || tab.perf.recording)).then(Instant::now);
            let result = if duplicate {
                VideoPresentation::Visible
            } else if shown {
                surface.offer_video_frame(cx, handle, frame)
            } else if tab.resources.defer_video_frame(cx, handle, frame) {
                VideoPresentation::Offscreen
            } else {
                VideoPresentation::Refused
            };
            if let Some(start) = start {
                tab.upload_us = tab.upload_us.saturating_add(start.elapsed().as_micros().min(u32::MAX as u128) as u32);
            }
            let source = if shown && result != VideoPresentation::Refused {
                if !duplicate && result == VideoPresentation::Visible {
                    surface.redraw_video(cx, handle);
                    note_page_frame(cx, surface);
                }
                let now = wt::media::host_now_ns();
                schedule.take_at(now, now.saturating_add(display_interval_ns(cx)))
            } else {
                // Keep the first picture due until the display can accept it.
                schedule.take()
            };
            match source {
                Some(mut source) => {
                    source.set_presenter_wake(Arc::new(SignalToUI::set_ui_signal));
                    tab.video_sources.insert(handle, source);
                }
                None => { tab.video_sources.remove(&handle); }
            }
            return;
        }
        match &op {
            ResourceOp::Clear => tab.video_sources.clear(),
            ResourceOp::RemoveVideo { handle } => { tab.video_sources.remove(handle); }
            _ => {}
        }
        let canvas = match op {
            ResourceOp::PutCanvasRgba { handle, width, height, rgba } if !shown || surface.defer_canvas_upload(cx, handle) => {
                let store = if shown { surface.resources() } else { &mut tab.resources };
                store.defer_canvas_rgba(handle, width, height, rgba);
                return;
            }
            ResourceOp::PutCanvasGpu { handle, surface: picture } if !shown || surface.defer_canvas_upload(cx, handle) => {
                let store = if shown { surface.resources() } else { &mut tab.resources };
                store.defer_canvas_gpu(handle, picture);
                return;
            }
            ResourceOp::PutCanvasRgba { handle, .. } | ResourceOp::PutCanvasGpu { handle, .. } => Some(handle),
            _ => None,
        };
        let redraw = shown && matches!(op, ResourceOp::RemoveCanvas { .. } | ResourceOp::RemoveVideo { .. }
            | ResourceOp::RemoveSvg { .. } | ResourceOp::RemoveImage { .. });
        if let ResourceOp::RemoveSvg { handle } = op {
            if shown { surface.remove_svg(handle) } else { tab.resources.remove_svg(handle) }
            if self.trace.is_enabled() && tab.wire_id != 0 {
                let res_id = ResourceId::Svg(handle.0);
                tab.trace_live_resources.retain(|r| *r != res_id);
                self.trace.record(ProtocolEvent::ResourceFreed { tab_id: tab.wire_id, id: res_id });
            }
            if redraw { surface.redraw(cx); }
            return;
        }
        let upload = shown && matches!(op, ResourceOp::PutImageRgba { .. }
            | ResourceOp::PutImageEncoded { .. } | ResourceOp::PutCanvasRgba { .. }
            | ResourceOp::PutCanvasGpu { .. });
        let start = (upload && (monitoring || tab.perf.recording)).then(Instant::now);
        let store = if shown { surface.resources() } else { &mut tab.resources };
        let cleared = matches!(op, ResourceOp::Clear);
        let freed_id = match &op {
            ResourceOp::RemoveImage { handle } => Some(ResourceId::Image(handle.0)),
            ResourceOp::RemoveFont { handle } => Some(ResourceId::Font(handle.0)),
            ResourceOp::RemoveCanvas { handle } => Some(ResourceId::Canvas(handle.0)),
            ResourceOp::RemoveVideo { handle } => Some(ResourceId::Video(handle.0)),
            _ => None,
        };
        let before = store.fonts_generation();
        let put = if let ResourceOp::PutCanvasGpu { handle, surface: picture } = op {
            if !store.put_canvas_gpu(cx, handle, picture) { return; }
            Ok(())
        } else {
            apply_resource(cx, store, op)
        };
        let fonts_changed = store.fonts_generation() != before;
        if let Some(res_id) = freed_id {
            if self.trace.is_enabled() && tab.wire_id != 0 {
                tab.trace_live_resources.retain(|r| *r != res_id);
                self.trace.record(ProtocolEvent::ResourceFreed { tab_id: tab.wire_id, id: res_id });
            }
        }
        if let Some(start) = start {
            tab.upload_us = tab.upload_us.saturating_add(start.elapsed().as_micros().min(u32::MAX as u128) as u32);
        }
        // The site measures with its own copy of the fonts; the surface only draws with them.
        if cleared {
            tab.latest_frame = None;
            tab.display_list = None;
            if let Some(view) = &mut tab.scene { view.release(); }
            if shown { surface.clear_display_list(cx); }
            if shown { surface.compositor_mut() } else { &mut tab.compositor }.clear_committed();
            if self.trace.is_enabled() && tab.wire_id != 0 {
                tab.trace_nav_epoch += 1;
                self.trace.record(ProtocolEvent::NavCommit { tab_id: tab.wire_id, nav_epoch: tab.trace_nav_epoch });
                for res_id in tab.trace_live_resources.drain(..) {
                    self.trace.record(ProtocolEvent::ResourceFreed { tab_id: tab.wire_id, id: res_id });
                }
            }
        }
        if redraw || (shown && fonts_changed) { surface.redraw(cx); }
        if let Some(handle) = canvas.filter(|_| put.is_ok()) {
            surface.redraw_canvas(cx, handle);
            note_page_frame(cx, surface);
        }
        if let Err(err) = put {
            log!("browser: a page resource could not be used: {}", diagnostic(err.to_string()));
        }
    }

    fn page_event(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, event: wt::PageEvent) {
        let shown = self.active == Some(id);
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        tab.revision += 1;
        match event {
            wt::PageEvent::Frame(_) => {}
            wt::PageEvent::CursorChanged(cursor) => {
                tab.cursor = cursor;
                if shown { surface.apply_event(cx, &wt::PageEvent::CursorChanged(cursor)); }
            }
            wt::PageEvent::LoadingChanged(loading) => {
                if loading {
                    if shown { cx.a11y.retire_parts(self.webview_uid.0); }
                    tab.os_snapshot = None;
                    tab.os_key = None;
                    tab.loading_event_seen = true;
                    tab.history_visit_pending = false;
                    // A navigation the UI already showed as started keeps its generation.
                    if tab.optimistic.as_ref().is_none_or(|o| !o.loading) { tab.navigation.begin(); }
                    // A link under the pointer when the load started leaves the status bar to "Loading".
                    tab.hovered_url = None;
                    tab.web3d = Tab3d::default();
                    // The runtime dropped the old document's requests with it, and its sound.
                    tab.audio = AudioActivity::default();
                    self.take_prompt(cx, surface, id);
                }
                self.changed = true;
            }
            wt::PageEvent::UrlChanged(url) => self.committed_url(id, url),
            wt::PageEvent::Web3dBlocked { origin, .. } => { tab.web3d.note_blocked(origin); self.changed = true; }
            wt::PageEvent::Web3dActive { origin, .. } => { tab.web3d.note_active(origin); self.changed = true; }
            wt::PageEvent::Console { level, message } => {
                if !sign_in(tab) { tab.append_log(true, level, diagnostic(message)); self.changed = true; }
            }
            wt::PageEvent::EvalResult { ok, value, .. } => {
                if sign_in(tab) { return; }
                tab.append_log(false, if ok { 5 } else { 3 }, diagnostic(value));
                self.changed = true;
            }
            _ => self.changed = true,
        }
    }

    fn runtime_event(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, event: RuntimeEvent) {
        let shown = self.active == Some(id);
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        tab.revision += 1;
        match event {
            RuntimeEvent::WebMcpToolsChanged { .. } => {
                if shown && !sign_in(tab) {
                    self.answered.push_back((Box::new(move |view, cx, _| {
                        view.webmcp_site_changed(cx, id);
                    }), Ok(SiteReply::Done)));
                }
            }
            RuntimeEvent::Page(event) => self.page_event(cx, surface, id, event),
            RuntimeEvent::Resource(op) => self.resource(cx, surface, id, op),
            RuntimeEvent::OpenUrl { url, new_tab, initiator } => {
                cx.widget_action(self.webview_uid, WebViewAction::OpenUrl { source: id, url, new_tab, initiator });
            }
            RuntimeEvent::NavigationStateChanged { .. } => {
                tab.history_visit_pending = true;
                self.changed = true;
            }
            RuntimeEvent::HoverUrlChanged(url) => {
                tab.hovered_url = url.filter(|url| !private_text(url)).map(Rc::from);
                self.hover_changed |= shown;
                if shown { self.pointed(); }
            }
            RuntimeEvent::StatsUpdated(stats) => self.status_changed |= set_stats(&mut tab.stats, stats) && shown,
            RuntimeEvent::MediaPermissionPrompt { request_id, origin, audio, video } => {
                let wire = tab.wire_id;
                if tab.prompt_wire != wire || tab.prompt.as_ref().is_some_and(|p| p.origin != origin) {
                    // A page that is still there waits for its answer, which this card no longer gives.
                    if let Some((old, _)) = self.take_prompt(cx, surface, id).filter(|(_, asked)| *asked == wire) {
                        old.decisions(PromptChoice::Dismiss).into_iter().for_each(|decision| self.command(cx, surface, id, decision));
                        self.rtc.1.forget_denied(&old.origin, old.audio, old.video);
                    }
                }
                let Some(tab) = self.tabs.get_mut(&id).filter(|tab| tab.wire_id == wire) else { return };
                tab.prompt_wire = wire;
                MediaPrompt::queue(&mut tab.prompt, request_id, origin, audio, video);
                self.changed = true;
                cx.widget_action(self.webview_uid, WebViewAction::MediaPromptChanged);
                self.announce_prompt(cx, surface, id);
            }
            RuntimeEvent::MediaCaptureStateChanged(state) => {
                tab.capture = state;
                self.changed = true;
                cx.widget_action(self.webview_uid, WebViewAction::CaptureStateChanged);
            }
            RuntimeEvent::WebAudioBlocked { .. } => { tab.audio.blocked = true; self.changed = true; }
            RuntimeEvent::WebAudioActive { active, .. } => { tab.audio.web_audio = active; self.changed = true; }
            RuntimeEvent::AudioPlaybackChanged { playing } => { tab.audio.playing = playing; self.changed = true; }
            RuntimeEvent::FaviconChanged(image) => {
                tab.favicon = image.and_then(|image| crate::favicon::upload_favicon(cx, &image));
                // The icon is the committed page's (an old page's late one is dropped when the
                // new page commits), not the one a navigation just asked for.
                if tab.favicon.is_some() {
                    let url = self.tab_urls.get(&id).map_or_else(|| tab.url(), String::as_str);
                    self.favicon_origins.insert(id, origin_key(url));
                } else {
                    self.favicon_origins.remove(&id);
                }
                self.changed = true;
            }
            event @ (RuntimeEvent::DownloadRequested { .. } | RuntimeEvent::DownloadStarted { .. }
                | RuntimeEvent::DownloadChunk { .. } | RuntimeEvent::DownloadFinished { .. } | RuntimeEvent::DownloadFailed { .. }) => {
                cx.widget_action(self.webview_uid, WebViewAction::Download(Arc::new(event)));
            }
        }
    }

    fn chrome_snapshot(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, mut next: ChromeState, stats: PageStats) {
        let shown = self.active == Some(id);
        let private = private_url(&next.url) || private_text(&next.title) || self.tabs.get(&id).is_some_and(sign_in);
        if private {
            if !next.url.is_empty() { next.url = private_address(&next.url); }
            next.title = "Private sign-in".into();
        }
        if !next.url.is_empty() && self.tab_urls.get(&id) != Some(&next.url) { self.committed_url(id, next.url.clone()); }
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        tab.revision += 1;
        let (mut left, mut hid) = (false, false);
        if next != tab.chrome {
            if next.loading && !tab.chrome.loading && !tab.loading_event_seen
                && tab.optimistic.as_ref().is_none_or(|o| !o.loading)
            {
                tab.navigation.begin();
                tab.hovered_url = None;
            }
            left = tab.prompt.as_ref().is_some_and(|p| crate::gpu_permissions::canonical_origin(&next.url).as_deref() != Some(p.origin.as_str()));
            hid = private && !private_url(&tab.chrome.url);
            tab.chrome = next;
            self.changed = true;
        }
        tab.loading_event_seen = false;
        self.status_changed |= set_stats(&mut tab.stats, stats) && shown;
        match self.first_frame {
            FirstFrame::Shown { tab: first, at } if first == id => {
                // A document still loading has no load time yet: how long it has been at it.
                let load = if tab.chrome.loading { tab.navigation.began.elapsed().as_millis() as u64 } else { stats.load_ms };
                log!("browser: first page frame at {at} ms (load={load} ms, dom={} boxes={} items={})",
                    stats.dom_nodes, stats.layout_boxes, stats.display_items);
                self.first_frame = FirstFrame::Logged;
            }
            _ => {}
        }
        if tab.history_visit_pending && !tab.chrome.loading {
            tab.history_visit_pending = false;
            crate::history_store::emit_visit(cx, self.webview_uid, &tab.chrome.url, &tab.chrome.title);
        }
        if left {
            self.take_prompt(cx, surface, id);
        } else if hid {
            // What the page asked for before it turned into a sign-in is not the sign-in's to have.
            self.respond_media_permission(cx, surface, id, PromptChoice::Dismiss);
        }
    }

    /// A display frame: the shown page, when it wants one, may run its animation frame now. The
    /// present never waits for the page; one that goes ahead past the display's deadline while
    /// a render cycle is out is counted.
    pub fn render_frame(&mut self, cx: &mut Cx, surface: &mut WebSurface, vsync_ns: u64) {
        self.last_vsync_ns = vsync_ns;
        self.deferred_render = None;
        let Some(id) = self.active else { return };
        if surface.tick_compositor_animations(cx, vsync_ns) | self.tick_scene(cx, surface, id, vsync_ns) { note_page_frame(cx, surface); }
        // The site can be busy running script or laying out a page. Advance
        // decoded pictures at display time without waiting for its render ack.
        let monitoring = self.perf_monitoring_active();
        if let Some(tab) = self.tabs.get_mut(&id).filter(|tab| !tab.video_sources.is_empty()) {
            let now_ns = wt::media::host_now_ns();
            // The frame handed to composition now covers the next presentation.
            let expected_display_host_ns = now_ns.saturating_add(display_interval_ns(cx));
            let mut changed = false;
            tab.video_sources.retain(|&handle, source| {
                if !surface.resources().video_admits(cx, handle) { return !source.retired(); }
                if let Some((stamp, frame)) = source.take_due(expected_display_host_ns, None) {
                    let start = (monitoring || tab.perf.recording).then(Instant::now);
                    let (width, height) = frame.display_size();
                    let meta = wt::media::VideoPresentedMeta {
                        stamp, presented_host_ns: now_ns, expected_display_host_ns,
                        media_time_ns: frame.pts_ns, width, height, presented_frames: 0, skipped_frames: 0,
                        processing_ns: None, rtp: None,
                    };
                    let result = surface.offer_video_frame(cx, handle, Arc::unwrap_or_clone(frame));
                    if result == VideoPresentation::Refused {
                        // This stream already had ring credit before take_due.
                        // A producer error must not strand the last frame at EOS.
                        source.rejected(stamp);
                        return !source.retired();
                    }
                    if let Some(start) = start {
                        tab.upload_us = tab.upload_us.saturating_add(start.elapsed().as_micros().min(u32::MAX as u128) as u32);
                    }
                    if result == VideoPresentation::Visible {
                        surface.redraw_video(cx, handle);
                        changed = true;
                    }
                    source.presented(meta);
                }
                !source.retired()
            });
            if changed {
                note_page_frame(cx, surface);
            }
        }
        let hz120 = display_interval_ns(cx) < 10_000_000;
        let c = surface.compositor_mut();
        if c.should_deadline_present(Instant::now(), hz120) { c.deadline_presents += 1; }
        if self.trace.is_enabled() {
            if let Some(tab) = self.tabs.get(&id).filter(|t| t.wire_id != 0) {
                let wire = tab.wire_id;
                let nav_epoch = surface.compositor().committed.as_ref().map(|f| f.nav_epoch);
                let scroll_y = surface.compositor().local_scroll.y;
                let resources = if nav_epoch.is_some() {
                    surface.display_list()
                        .map(|list| display_list_resources(list))
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                self.trace.record(ProtocolEvent::Vsync { tab_id: wire });
                self.trace.record(ProtocolEvent::DeadlinePresent { tab_id: wire, nav_epoch, scroll_y, resources });
                self.trace.record(ProtocolEvent::GpuFrameDone { tab_id: wire });
            }
        }
        if let Some(tab) = self.tabs.get_mut(&id) {
            for child in tab.embedded.values_mut() {
                child.trace_present(&mut self.trace, surface.resources());
                child.offer_render(vsync_ns, &mut self.trace);
            }
        }
        if let Some(tab) = self.tabs.get(&id).filter(|tab| tab.needs_raf) {
            if surface.compositor().in_flight_cycle.is_some() {
                self.deferred_render = Some((tab.wire_id, surface.compositor().document()));
            } else {
                self.offer_render(cx, surface, id, vsync_ns);
            }
        }
    }

    /// Input or compositor animation can keep ticking during a long site turn.
    /// Once the answer arrives, use the latest of those ticks without waiting
    /// for another one. The site still has at most one cycle outstanding.
    pub(crate) fn resume_render(&mut self, cx: &mut Cx, surface: &mut WebSurface) {
        if surface.compositor().in_flight_cycle.is_some() { return; }
        let Some((wire, document)) = self.deferred_render.take() else { return };
        let Some(id) = self.active else { return };
        if surface.compositor().document() == document && self.tabs.get(&id).is_some_and(|tab| tab.wire_id == wire && tab.needs_raf) {
            self.offer_render(cx, surface, id, self.last_vsync_ns);
        }
    }

    /// One render cycle for the shown page at a time: a new one goes out once the site has
    /// answered the last (a frame of its cycle, or `RenderAck`), also across hiding the tab.
    /// A page busy in a script gets none until it answers; the compositor scrolls meanwhile.
    pub(crate) fn offer_render(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, vsync_ns: u64) {
        if surface.compositor().in_flight_cycle.is_some() { return; }
        self.deferred_render = None;
        self.render_cycle += 1;
        let cycle_id = self.render_cycle;
        surface.compositor_mut().in_flight_cycle = Some((cycle_id, Instant::now()));
        if !self.send_tab(cx, surface, id, |tab_id| makepad_web_runtime::SiteCommand::RenderOpportunity { tab_id, cycle_id, vsync_ns }) {
            surface.compositor_mut().in_flight_cycle = None;
        }
    }
}

impl NativeBackend {
    /// The tab's page committed `url`: a favicon of another origin goes.
    fn committed_url(&mut self, id: TabId, url: String) {
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        let url = if sign_in(tab) || private_url(&url) {
            let address = private_address(&url);
            tab.intended_url.clone_from(&address);
            address
        } else { url };
        self.forget_foreign_favicon(id, &url);
        self.tab_urls.insert(id, url);
        self.changed = true;
    }

    /// Drops the tab's favicon when `url` is not on the origin it came from, so the tab never
    /// shows one site's icon over another's page, even before that page has an icon of its own.
    pub(crate) fn forget_foreign_favicon(&mut self, id: TabId, url: &str) {
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        if tab.favicon.is_some() && self.favicon_origins.get(&id).is_none_or(|o| *o != origin_key(url)) {
            tab.favicon = None;
            self.favicon_origins.remove(&id);
            self.changed = true;
        }
    }
}

/// What a favicon belongs to: the URL's origin (with default ports stripped), or the URL
/// without its fragment for one without a host (`about:`, `data:`, `file:`).
pub(crate) fn origin_key(url: &str) -> String {
    let url = url.trim();
    if let Some(origin) = crate::gpu_permissions::canonical_origin(url) {
        if origin.starts_with("http://") { if let Some(s) = origin.strip_suffix(":80") { return s.to_string(); } }
        else if origin.starts_with("https://") { if let Some(s) = origin.strip_suffix(":443") { return s.to_string(); } }
        return origin;
    }
    url.split('#').next().unwrap_or(url).to_string()
}

/// The picture or font a resource op puts or removes, to match a put against a waiting removal.
fn resource_handle(op: &ResourceOp) -> Option<(u8, u64)> {
    match op {
        ResourceOp::PutImageRgba { handle, .. } | ResourceOp::PutImageEncoded { handle, .. }
            | ResourceOp::RemoveImage { handle } => Some((4, handle.0)),
        ResourceOp::PutSvg { handle, .. } | ResourceOp::RemoveSvg { handle } => Some((0, handle.0)),
        ResourceOp::PutCanvasRgba { handle, .. } | ResourceOp::PutCanvasGpu { handle, .. } | ResourceOp::RemoveCanvas { handle } => Some((1, handle.0)),
        ResourceOp::PutVideoFrame { handle, .. } | ResourceOp::RemoveVideo { handle } => Some((2, handle.0)),
        ResourceOp::PutFont { handle, .. } | ResourceOp::RemoveFont { handle } => Some((3, handle.0)),
        _ => None,
    }
}

/// Takes the page's new numbers; whether they differ.
fn set_stats(current: &mut PageStats, stats: PageStats) -> bool {
    std::mem::replace(current, stats) != stats
}

pub(super) fn apply_resource(cx: &mut Cx, store: &mut WebResourceStore, op: ResourceOp) -> Result<(), String> {
    match op {
        ResourceOp::Clear => { store.clear_with_cx(cx); Ok(()) }
        ResourceOp::PutFont { handle, family, weight_min, weight_max, italic, unicode_ranges, sfnt_bytes } =>
            store.put_font(cx, handle.0, &family, weight_min, weight_max, italic, unicode_ranges, &sfnt_bytes),
        ResourceOp::RemoveFont { handle } => { store.remove_font(cx, handle.0); Ok(()) }
        ResourceOp::SetFontOrder { handles } => { store.set_font_order(&handles.into_iter().map(|h| h.0).collect::<Vec<_>>()); Ok(()) }
        ResourceOp::PutImageRgba { handle, width, height, rgba } => store.put_image_rgba(cx, handle, width, height, &rgba),
        ResourceOp::PutImageEncoded { handle, width, height, rgba: Some(px), encoded, max_dim } =>
            store.put_image_rgba_with_encoded(cx, handle, width, height, &px, &encoded, max_dim),
        ResourceOp::PutImageEncoded { handle, width, height, rgba: None, encoded, max_dim } =>
            store.put_image_encoded(cx, handle, width, height, &encoded, max_dim),
        ResourceOp::RemoveImage { handle } => { store.remove_image(handle); Ok(()) }
        ResourceOp::PutCanvasRgba { handle, width, height, rgba } => { store.put_rgba(cx, handle, width, height, &rgba); Ok(()) }
        ResourceOp::PutCanvasGpu { handle, surface } => {
            store.put_canvas_gpu(cx, handle, surface);
            Ok(())
        }
        ResourceOp::RemoveCanvas { handle } => { store.remove_canvas(handle); Ok(()) }
        ResourceOp::PutSvg { handle, source } => store.put_svg(handle, &source).map(|_| ()),
        ResourceOp::RemoveSvg { handle } => { store.remove_svg(handle); Ok(()) }
        ResourceOp::PutVideoFrame { handle, frame, .. } => { store.put_video_frame(cx, handle, frame); Ok(()) }
        ResourceOp::RemoveVideo { handle } => { store.remove_video(handle); Ok(()) }
    }
}

#[cfg(test)]
mod oauth_handoff {
    use super::*;
    use makepad_web_net::{MockTransport, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, Url};
    use makepad_web_runtime::{HistoryEntry, PageSession};
    use makepad_wm_api::WmEvent;
    use std::time::Duration;

    const TARGET: &str = "https://provider.test/choose?state=s%2Bv&redirect_uri=http%3A%2F%2F127.0.0.1%3A49152%2Fcallback";

    // Only a table of exact in-memory responses. There is no socket or
    // DNS fallback, even on an unexpected navigation or subresource.
    struct Provider(Arc<MockTransport>);
    impl NetTransport for Provider {
        fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
            self.0.round_trip(req, limits)
        }
    }

    #[test]
    fn open_routes_one_foreground_tab_without_a_search() {
        use makepad_ai_services::{port::AiServicePort, wire::{EndpointId, HostedDown, ServiceCall, ServiceDown, ServiceUp, ToolOutcome}};

        // The site factory is a function pointer shared with the site threads.
        static WIRE: std::sync::LazyLock<Arc<MockTransport>> = std::sync::LazyLock::new(|| {
            let mut wire = MockTransport::default();
            let mut response = RawHttpResponse::new(200, "<title>Choose</title>");
            response.headers.push(("Cache-Control".into(), "no-store".into()));
            response.headers.push(("Content-Type".into(), "text/html".into()));
            wire.insert("GET", &Url::parse(TARGET).unwrap(), response);
            Arc::new(wire)
        });
        let before = WIRE.requests().len();
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        let mut app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
        app.with_webview(&mut cx, |cx, view| {
            let mut native = NativeBackend::new(view.widget_uid(), false, Default::default());
            native.create_session = |size, mut config| {
                config.fetch_favicons = false;
                PageSession::with_transport(size, config, Provider(Arc::clone(&WIRE)))
            };
            native.wait_for_first_viewport();
            view.native = Some(native);
            view.new_tab(cx, "about:blank", true);
        }).unwrap();
        let open = |path: &str| Event::Custom(WmEvent::Open { path: path.into() }.to_json());
        for path in ["", "file:///test", "example.test", "javascript:void(0)", "http:///bad",
            "https://user@provider.test/", "http://host:70000", "https://bad host/", "https://test/\n"] {
            app.handle_event(&mut cx, &open(path));
        }
        let (port, link) = AiServicePort::in_process(crate::ai::manifest()).unwrap();
        app.ai_port = Some(port);
        let ServiceUp::Register { port_tag, .. } = link.up.try_recv().unwrap().msg else { panic!("no registration") };
        let endpoint = EndpointId("fixture".into());
        link.down.send(HostedDown {
            to: None, msg: ServiceDown::Registered { port_tag, endpoint: endpoint.clone() },
        }).unwrap();
        // The adopted window can receive Open before its first layout. A
        // second request reaches a browser already serving an active page.
        app.handle_event(&mut cx, &Event::Custom(WmEvent::Adopted.to_json()));
        for count in [2, 3] {
            app.handle_event(&mut cx, &open(TARGET));
            app.with_webview(&mut cx, |cx, view| {
                assert_eq!(view.tab_count(), count);
                let tab = view.tabs.active().unwrap();
                assert_eq!(tab.initial_url, "about:blank#private-sign-in");
                let native = view.native.as_mut().unwrap();
                native.sync_viewport(cx, &mut view.native_surface, dvec2(640.0, 480.0), 1.0);
                native.settle_idle(cx, &mut view.native_surface, tab.id, Duration::from_secs(5));
                let requests = WIRE.requests();
                assert_eq!(requests.len() - before, count - 1);
                assert_eq!(requests.last().unwrap().url.as_str(), TARGET);
                let private = &native.tabs[&tab.id];
                assert_eq!(private.intended_url, "https://provider.test/#private-sign-in");
                assert_eq!(private.history.current().unwrap().url, private.intended_url);
            }).unwrap();
            assert_eq!(app.ai_context, "active tab: private sign-in");
            assert!(!app.shown_url.contains("state="));
        }
        link.down.send(HostedDown { to: Some(endpoint), msg: ServiceDown::Call(ServiceCall {
            call_id: "fixture".into(), tool: "tabs".into(), args: "{}".into(), caller: None,
            origin: makepad_ai_services::CallOrigin::Conversation,
        }) }).unwrap();
        app.handle_event(&mut cx, &Event::Signal);
        let mut refused = false;
        for item in link.up.try_iter() {
            match item.msg {
                ServiceUp::Context(context) => assert!(!private_text(&context.text)),
                ServiceUp::Result(result) => {
                    assert_eq!(result.outcome, ToolOutcome::Refused);
                    assert!(!private_text(&result.data) && !private_text(&result.text));
                    refused = true;
                }
                _ => {}
            }
        }
        assert!(refused);
        assert!(app.history.entries().is_empty());
        app.with_webview(&mut cx, |cx, view| view.shutdown_all(cx)).unwrap();
    }

    #[test]
    fn native_page_follows_synthetic_consent_and_posts_before_the_callback_get() {
        use makepad_web_runtime::RuntimeConfig;

        let callback = "http://127.0.0.1:49152/callback?code=c%2Bd&state=s%2Bv";
        let mut wire = MockTransport::default();
        let mut route = |method, url, status, body: &str, headers: &[(&str, &str)]| {
            let mut response = RawHttpResponse::new(status, body.as_bytes().to_vec());
            response.headers = headers.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect();
            wire.insert(method, &Url::parse(url).unwrap(), response);
        };
        route("GET", "https://start.test/", 302, "", &[("Location", TARGET)]);
        route("GET", TARGET, 200,
            "<body><form id=choose method=post action=/step><input name=account id=user></form><script src=/choice.js></script>",
            &[("Content-Type", "text/html"), ("Set-Cookie", "session=synthetic; Secure; HttpOnly; Path=/")]);
        route("GET", "https://provider.test/choice.js", 200, "document.getElementById('user').value='example';",
            &[("Content-Type", "text/javascript")]);
        route("POST", "https://provider.test/step", 200,
            "<body><form id=approve method=post action=/done><input name=confirm value=yes></form>",
            &[("Content-Type", "text/html")]);
        route("POST", "https://provider.test/done", 303, "", &[("Location", callback)]);
        route("GET", callback, 200, "<title>Return to Mail to finish</title>", &[("Content-Type", "text/html")]);
        let wire = Arc::new(wire);
        let mut config = RuntimeConfig::default();
        config.fetch_favicons = false;
        config.skip_service_worker = true;
        let mut page = PageSession::with_transport(wt::Size::new(480., 320.), config, Provider(wire.clone()));
        let mut send = |command| {
            page.handle_command(command, &mut wt::FixedTextMeasurer);
            // This waits on fetch completion. Leave room for cold compilation
            // of the JS engine on the first script, with no delay at idle.
            page.poll_until_idle(&mut wt::FixedTextMeasurer, Duration::from_secs(5));
            assert!(!page.is_loading());
        };
        send(wt::PageCommand::Navigate { url: "https://start.test/".into() });
        for id in ["choose", "approve"] {
            send(wt::PageCommand::EvalJs { id: 1, source: format!("document.getElementById('{id}').submit()") });
        }
        let requests = wire.requests();
        assert_eq!(requests.len(), 6);
        assert_eq!(requests[1].url.as_str(), TARGET);
        assert_eq!(requests[3].body, b"account=example");
        assert_eq!(requests[4].body, b"confirm=yes");
        for post in &requests[3..5] {
            assert_eq!(post.method, "POST");
            assert!(post.headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("cookie") && v.contains("session=synthetic")));
        }
        let last = &requests[5];
        assert_eq!(last.method, "GET");
        assert_eq!(last.url.as_str(), callback);
        assert!(last.body.is_empty());
        assert!(!last.headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("cookie") || name.eq_ignore_ascii_case("authorization")));
        assert_eq!(page.title(), "Return to Mail to finish");
    }

    #[test]
    fn private_traversal_retains_origin_and_document_without_replaying_the_request() {
        let mut entry = HistoryEntry {
            url: TARGET.into(), state_json: Some("state=retained".into()),
            html: Some(Arc::from("code=retained")), document: 15, scroll: Default::default(),
        };
        scrub_history(&mut entry, false);
        assert!(entry.state_json.is_none() && entry.html.is_none());
        assert_eq!(entry.document, 15);
        assert_eq!(entry.url, "https://provider.test/#private-sign-in");
        assert_eq!(diagnostic(format!("redirect to {TARGET}")), "Private sign-in");
        entry.url = "https://second.test/step".into();
        scrub_history(&mut entry, true);
        assert_eq!(entry.url, "https://second.test/#private-sign-in");
    }
}

#[cfg(test)]
fn with_image_tab(test: impl FnOnce(&mut Cx, &mut NativeBackend, &mut WebSurface, TabId)) {
    use super::NativeTab;
    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.init_cx_os();
    let app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
    app.with_webview(&mut cx, |cx, view| {
        let mut native = NativeBackend::new(view.widget_uid(), false, Default::default());
        let surface = &mut view.native_surface;
        let id = TabId(1);
        let mut tab = NativeTab::new();
        tab.wire_id = 1;
        native.tabs.insert(id, tab);
        native.show(cx, surface, Some(id));
        test(cx, &mut native, surface, id);
    }).unwrap();
}

#[test]
fn a_page_starts_on_the_windows_size_and_its_first_frame_is_noted_once() {
    with_image_tab(|cx, native, surface, id| {
        let (size, dpi) = crate::webview::page_area_before_first_draw(cx);
        native.expect_viewport(size, dpi);
        assert_eq!(native.viewport, Some(super::FALLBACK_VIEWPORT), "the default window's page area");
        native.expect_viewport(dvec2(1024., 510.), 1.5);
        assert_eq!(native.viewport, Some((1024., 510., 1.5)));
        native.expect_viewport(dvec2(1024., -90.), 0.);
        assert_eq!(native.viewport, Some(super::FALLBACK_VIEWPORT), "a window with no size yet");

        let stats = PageStats { dom_nodes: 3, ..Default::default() };
        native.chrome_snapshot(cx, surface, id, ChromeState::default(), stats);
        assert!(matches!(native.first_frame, FirstFrame::Awaited), "numbers without a frame");
        native.install_frame(cx, surface, id, CommittedFrame { frame_rev: 1, nav_epoch: 1, tab_id: 1, dpi: 1., ..Default::default() });
        assert!(matches!(native.first_frame, FirstFrame::Shown { tab, .. } if tab == id));
        native.chrome_snapshot(cx, surface, id, ChromeState::default(), stats);
        assert!(matches!(native.first_frame, FirstFrame::Logged));
        native.install_frame(cx, surface, id, CommittedFrame { frame_rev: 2, nav_epoch: 2, tab_id: 1, dpi: 1., ..Default::default() });
        assert!(matches!(native.first_frame, FirstFrame::Logged));
    });
}

#[test]
fn w2c_compositor_layers_default_on_and_120hz_anims() {
    use makepad_web_runtime::{PageSession, RuntimeConfig};
    use wt::display_list::TimelineBinding;
    let viewport = wt::Size::new(480., 320.);
    let mut page = PageSession::new(viewport, RuntimeConfig::default());
    let html = r#"<!doctype html><style>
        @keyframes slide { from { transform:translateX(0px) } to { transform:translateX(120px) } }
        body { margin:0; height:4000px }
        #box { width:80px; height:30px; background:red; animation:slide 10s linear infinite; animation-timeline:scroll(root) }
        </style><div id=box></div><script>
        document.getElementById('box').animate([{opacity:1},{opacity:0.2}],{duration:5000,iterations:Infinity})
        </script>"#;
    page.handle_command(wt::PageCommand::LoadHtml { base_url: "https://example.test/".into(), html: html.into() }, &mut wt::FixedTextMeasurer);
    page.advance_time(std::time::Duration::ZERO, true, &mut wt::FixedTextMeasurer);
    let list = Arc::new(page.display_list().unwrap().clone());
    assert!(list.layer_slots.len() >= 2 && list.compositor_anims.len() >= 2);
    let slide = list.compositor_anims.iter().find(|t| matches!(t.timeline, TimelineBinding::ScrollTimeline { .. })).unwrap();
    let node = makepad_web_renderer::LayoutNodeId(slide.node);
    let frame = CommittedFrame {
        frame_rev: 1, nav_epoch: 1, structure_gen: 1, tab_id: 1, viewport, dpi: 1.,
        content_size: list.content_size, display_list: list.clone(), can_shift_scroll: true,
        overscan_rect: wt::Rect::new(0., 0., 480., 640.), ..Default::default()
    };
    with_image_tab(|cx, native, surface, id| {
        assert!(native.show_frame(cx, surface, id, frame));
        let before = page.render_work();
        let cycles = native.render_cycle;
        let (mut x, mut alpha) = (-1., 2.);
        for tick in 1..=12 {
            assert!(surface.shift_active_display_list(cx, wt::Point::new(0., tick as f32 * 8.), 1.));
            native.render_frame(cx, surface, tick * 8_333_333);
            let c = surface.compositor();
            let tx = c.layer_transform(node).unwrap()[4];
            let opacity = c.layer_opacity(node).unwrap();
            assert!(tx > x && opacity < alpha, "sample {tick} at x={tx}, alpha={opacity}");
            (x, alpha) = (tx, opacity);
        }
        let c = surface.compositor();
        assert_eq!(c.compositor_ticks, 12);
        assert!(Arc::ptr_eq(&c.committed.as_ref().unwrap().display_list, &list));
        assert_eq!(native.render_cycle, cycles);
        let after = page.render_work();
        assert_eq!(after.boxes_laid_out - before.boxes_laid_out, 0);
        assert_eq!(after.display_lists_rebuilt - before.display_lists_rebuilt, 0);
    });
}

#[test]
fn w2c_contract11_gpu_image_lru_evict_and_restore_no_blank() {
    use makepad_web_runtime::{PageSession, RuntimeConfig};
    use std::fmt::Write;
    const BUDGET: usize = 4 << 20;
    const PIXELS: usize = 512 * 512;
    let mut html = "<!doctype html><body>".to_string();
    for red in 1..=12 {
        let mut bytes = b"qoif".to_vec();
        bytes.extend([0, 0, 2, 0, 0, 0, 2, 0, 4, 0, 0xff, red, 64, 32, 255]);
        let mut left = PIXELS - 1;
        while left > 0 {
            let count = left.min(62);
            bytes.push(0xc0 | (count - 1) as u8);
            left -= count;
        }
        bytes.extend([0, 0, 0, 0, 0, 0, 0, 1]);
        html.push_str("<img src='data:image/qoi,");
        for byte in bytes { write!(html, "%{byte:02X}").unwrap(); }
        html.push_str("'>");
    }
    let mut page = PageSession::new(wt::Size::new(800., 600.), RuntimeConfig::default());
    let events = page.handle_command(wt::PageCommand::LoadHtml { base_url: "https://example.test/".into(), html }, &mut wt::FixedTextMeasurer);
    with_image_tab(|cx, native, surface, id| {
        surface.resources().set_image_budget_bytes(BUDGET);
        let mut refs = Vec::new();
        for event in events {
            let RuntimeEvent::Resource(op) = event else { continue };
            if let ResourceOp::PutImageEncoded { handle, rgba: Some(px), encoded, max_dim, .. } = &op {
                assert!(encoded.starts_with(b"qoif") && *max_dim == 512 && px.len() == PIXELS * 4);
                refs.push((*handle, u32::from_be_bytes([px[3], px[0], px[1], px[2]])));
                native.resource_op(cx, surface, id, op);
            }
        }
        assert_eq!(refs.len(), 12);
        let store = surface.resources();
        assert_eq!(store.initial_ui_decodes(), 0);
        let stats = store.image_memory_stats();
        assert!(stats.evictions >= 8 && stats.resident_bytes <= BUDGET);
        assert!(store.shed_background_memory() > 0);
        assert_eq!(store.image_memory_stats().resident_bytes, 0);
        for &(handle, expected) in refs.iter().rev() {
            assert!(store.ensure_image_for_paint(cx, handle).is_none(), "a paint waited for an evicted image");
            while store.upload_decoded_images(cx) == 0 { std::thread::sleep(std::time::Duration::from_millis(1)); }
            let image = store.image(handle).expect("missing image after eviction");
            let pixels: &[u32] = match image.texture.get_format(cx) {
                TextureFormat::VecBGRAu8_32 { data: Some(data), .. } => data,
                TextureFormat::VecMipBGRAu8_32 { data: Some(data), .. } => data,
                _ => panic!("missing texture upload"),
            };
            assert_eq!(expected >> 24, 255);
            assert!(pixels[..PIXELS].iter().all(|&p| p == expected));
            assert!(store.image_memory_stats().resident_bytes <= BUDGET);
        }
        assert_eq!((store.image_restorations(), store.initial_ui_decodes()), (12, 0));
    });
}

#[test]
fn put_image_encoded_sheds_vram_with_zero_ui_decode_and_remove_image_defers_safely() {
    with_image_tab(|cx, native, surface, id| {
        native.trace.set_enabled(true);
        let handle = wt::ImageHandle(8);
        let pixels = [200, 10, 10, 255].repeat(4);
        let qoi = [&b"qoif"[..], &[0, 0, 0, 2, 0, 0, 0, 2, 4, 0],
            &[0xff, 200, 10, 10, 255].repeat(4), &[0, 0, 0, 0, 0, 0, 0, 1]].concat();
        let put = |rgba, encoded| ResourceOp::PutImageEncoded {
            handle, width: 2, height: 2, rgba, encoded: Arc::new(encoded), max_dim: 2,
        };
        // Invalid compressed data cannot have supplied these resident pixels.
        native.resource_op(cx, surface, id, put(Some(Arc::new(pixels)), vec![0]));
        assert_eq!(surface.resources().image_memory_stats().resident_bytes, 16);
        let frame = |rev| CommittedFrame {
            frame_rev: rev, nav_epoch: 1, tab_id: 1, viewport: wt::Size::new(40., 40.), dpi: 1.,
            ..Default::default()
        };
        native.install_frame(cx, surface, id, frame(1));
        native.resource_op(cx, surface, id, ResourceOp::RemoveImage { handle });
        assert_eq!(native.tabs[&id].deferred_retires.len(), 1);
        native.resource_op(cx, surface, id, put(None, qoi.clone()));
        native.resource_op(cx, surface, id, put(Some(Arc::new([200, 10, 10, 255].repeat(4))), qoi));
        assert!(native.tabs[&id].deferred_retires.is_empty());
        let store = surface.resources();
        assert_eq!(store.image_memory_stats().resident_bytes, 16);
        assert!(store.shed_background_memory() > 0);
        let stats = store.image_memory_stats();
        assert_eq!((stats.resident_bytes, stats.evicted_backed), (0, 1));
        assert!(store.ensure_image_for_paint(cx, handle).is_none());
        while store.upload_decoded_images(cx) == 0 { std::thread::sleep(std::time::Duration::from_millis(1)); }
        assert!(store.image(handle).is_some() && store.initial_ui_decodes() == 0);
        native.resource_op(cx, surface, id, ResourceOp::RemoveImage { handle });
        assert_eq!(native.tabs[&id].deferred_retires.len(), 1);
        assert!(surface.resources().image(handle).is_some());
        native.install_frame(cx, surface, id, frame(2));
        assert!(native.tabs[&id].deferred_retires.is_empty());
        assert!(surface.resources().image(handle).is_none());
        assert_eq!(surface.resources().image_memory_stats().compressed_bytes, 0);
        assert_eq!(native.trace.events().iter().filter(|e| matches!(e,
            ProtocolEvent::ResourceFreed { id: ResourceId::Image(8), .. })).count(), 1);
        native.trace.check().unwrap();
    });
}
