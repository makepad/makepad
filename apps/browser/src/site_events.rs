#![forbid(unsafe_code)]
//! The sites' news on the UI thread. Each beat (a signal or a frame) takes at most
//! `EVENT_BUDGET` events from every site, in order: a turn's resources arrive before its frame,
//! so the pictures and fonts a display list draws are uploaded before the list is installed;
//! the ones it lets go of are removed once its frame is installed, never under a shown one.
//! A frame is an O(1) swap plus one copy of its list into the surface's `Rc`; a frame that only
//! acknowledges a scroll or a render opportunity and carries the same list installs nothing.

use super::site_tab::{compositor_frame, frame_key, ChromeState};
use super::NativeBackend;
use crate::gpu_permissions::Tab3d;
use crate::media_perm::{AudioActivity, MediaPrompt};
use crate::tabs::TabId;
use crate::webview::WebViewAction;
use makepad_web_renderer::{wt, FrameInstallAction, WebSurface};
use makepad_web_runtime::{CommittedFrame, PageStats, ResourceOp, RuntimeEvent, SiteEvent, SiteKey, SiteReply};
use makepad_widgets::*;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

/// Events taken from one site per beat; more wait for the next signal, which is raised at once.
const EVENT_BUDGET: usize = 256;

fn wire_of(event: &SiteEvent) -> Option<u64> {
    match event {
        SiteEvent::Frame(frame) => Some(frame.tab_id),
        SiteEvent::Resources { tab_id, .. } | SiteEvent::Page { tab_id, .. } | SiteEvent::Runtime { tab_id, .. }
        | SiteEvent::ChromeSnapshot { tab_id, .. } | SiteEvent::HoverUrl { tab_id, .. }
        | SiteEvent::NeedsRender { tab_id, .. } | SiteEvent::RenderAck { tab_id, .. } | SiteEvent::Unresponsive { tab_id, .. }
        | SiteEvent::Crashed { tab_id, .. } => Some(*tab_id),
        SiteEvent::QueryReply { .. } => None,
    }
}

impl NativeBackend {
    /// Takes the sites' news; never waits. True when there was any.
    pub fn drain_events(&mut self, cx: &mut Cx, surface: &mut WebSurface) -> bool {
        self.check_fonts(cx);
        self.retry_sends();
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
        self.clipboard.flush(cx);
        any
    }

    /// One event from the thread of `key`; events of a page the tab no longer shows are dropped.
    pub(crate) fn site_event(&mut self, cx: &mut Cx, surface: &mut WebSurface, key: &SiteKey, event: SiteEvent) {
        if let SiteEvent::Crashed { reason, .. } = event {
            return self.site_gone(cx, surface, key, format!("Page crashed — {reason}"));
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
            return self.query_reply(cx, surface, req_id, reply);
        }
        let Some(&id) = wire_of(&event).and_then(|wire| self.wire_to_tab.get(&wire)) else { return };
        let Some(tab) = self.tabs.get_mut(&id).filter(|tab| tab.site_key == *key && Some(tab.wire_id) == wire_of(&event)) else { return };
        tab.query_backoff_until.set(None);
        match event {
            SiteEvent::Frame(frame) => self.install_frame(cx, surface, id, frame),
            SiteEvent::Resources { ops, .. } => {
                tab.revision += 1;
                for op in ops { self.resource_op(cx, surface, id, op); }
            }
            SiteEvent::Page { event, .. } => self.page_event(cx, surface, id, event),
            SiteEvent::Runtime { event, .. } => self.runtime_event(cx, surface, id, event),
            SiteEvent::ChromeSnapshot { url, title, loading, can_go_back, can_go_forward, stats, .. } => {
                self.chrome_snapshot(cx, id, ChromeState { url, title, loading, can_go_back, can_go_forward }, stats);
            }
            SiteEvent::HoverUrl { url, .. } => {
                tab.hovered_url = url.map(Rc::from);
                // Only the shown tab's link is in the status bar.
                self.hover_changed |= self.active == Some(id);
            }
            // Only the cycle's own answer ends it (a frame of it, or this), never `NeedsRender`.
            SiteEvent::NeedsRender { has_raf, .. } => tab.needs_raf = has_raf,
            SiteEvent::RenderAck { nav_epoch, cycle_id, .. } => {
                let shown = self.active == Some(id);
                if shown { surface.compositor_mut() } else { &mut tab.compositor }.on_render_ack(nav_epoch, cycle_id);
            }
            SiteEvent::QueryReply { .. } | SiteEvent::Unresponsive { .. } | SiteEvent::Crashed { .. } => {}
        }
    }

    fn query_reply(&mut self, cx: &mut Cx, surface: &mut WebSurface, req_id: u64, reply: SiteReply) {
        // Fire-and-forget profile records use id 0 and want no answer.
        let Some(id) = self.replies.remove(&req_id) else { return };
        let shown = self.active == Some(id);
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        tab.query_backoff_until.set(None);
        if tab.optimistic.as_ref().is_some_and(|o| o.fence == req_id) {
            tab.optimistic = None;
            self.changed = true;
        }
        if tab.a11y_req == Some((req_id, tab.os_gen)) {
            tab.a11y_req = None;
            if let SiteReply::A11ySnapshot(snapshot) = reply {
                tab.os_key = tab.latest_frame.as_ref().map(frame_key);
                tab.os_snapshot = Some(snapshot);
                if shown { surface.redraw(cx); }
            }
        }
    }

    /// A committed frame, as the tab's compositor takes it ([`Self::show_frame`]); once it is
    /// installed, the resources the page let go of before it go.
    fn install_frame(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, frame: CommittedFrame) {
        if !self.show_frame(cx, surface, id, frame) { return; }
        let retired = self.tabs.get_mut(&id).map(|tab| std::mem::take(&mut tab.deferred_retires)).unwrap_or_default();
        for op in retired { self.resource(cx, surface, id, op); }
    }

    /// A resource op of the site's. A removal waits while a frame that may draw it is shown
    /// (its next frame may yet be deferred or dropped); a put of the same handle, or a clear,
    /// cancels the wait.
    fn resource_op(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, op: ResourceOp) {
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        let handle = resource_handle(&op);
        if handle.is_some() { tab.deferred_retires.retain(|d| resource_handle(d) != handle); }
        let retire = matches!(op, ResourceOp::RemoveSvg { .. } | ResourceOp::RemoveCanvas { .. }
            | ResourceOp::RemoveVideo { .. } | ResourceOp::RemoveFont { .. });
        if retire && tab.latest_frame.is_some() { return tab.deferred_retires.push(op); }
        if matches!(op, ResourceOp::Clear) { tab.deferred_retires.clear(); }
        self.resource(cx, surface, id, op);
    }

    /// A committed frame, as the tab's compositor takes it: a stale one is dropped, one behind
    /// the compositor's scroll is shown shifted toward it (or waits behind the shown frame), so
    /// a busy page never snaps the view back. The tab's `latest_frame` is the frame shown, with
    /// the scroll it is shown at. Whether it was installed.
    fn show_frame(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, mut frame: CommittedFrame) -> bool {
        let shown = self.active == Some(id);
        let elements = shown && self.inspector == Some(crate::devtools::DevToolsTab::Elements);
        let Some(tab) = self.tabs.get_mut(&id) else { return false };
        if let Some((sample, stats)) = &frame.perf { tab.perf.push(sample.clone(), *stats); }
        let same_list = tab.latest_frame.as_ref().is_some_and(|f| Arc::ptr_eq(&f.display_list, &frame.display_list));
        let new_document = tab.latest_frame.as_ref().is_some_and(|f| f.nav_epoch != frame.nav_epoch);
        let action = match shown {
            true => surface.install_compositor_frame(cx, compositor_frame(&frame), tab.zoom),
            false => tab.compositor.on_frame_committed(compositor_frame(&frame)),
        };
        let FrameInstallAction::Install { scroll, .. } = action else { return false };
        // The surface moved its own list already (`install_compositor_frame`), unless it failed.
        let in_place = match shown {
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
        tab.latest_frame = Some(frame);
        if same_list && in_place {
            if scroll_moved {
                tab.frame_revision += 1;
                if elements { cx.widget_action(self.webview_uid, WebViewAction::DevToolsChanged); }
            }
            return true;
        }
        tab.frame_revision += 1;
        tab.revision += 1;
        let list = tab.make_surface_list();
        match (shown, list) {
            (true, Some(list)) => surface.set_display_list_with_gen(cx, list, tab.structure_gen(), tab.zoom),
            (_, list) => tab.display_list = list,
        }
        if elements { cx.widget_action(self.webview_uid, WebViewAction::DevToolsChanged); }
        true
    }

    fn resource(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, op: ResourceOp) {
        let shown = self.active == Some(id);
        let monitoring = self.perf_monitoring_active();
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        let redraw = shown && matches!(op,
            ResourceOp::PutCanvasRgba { .. } | ResourceOp::PutCanvasGpu { .. } | ResourceOp::RemoveCanvas { .. }
            | ResourceOp::PutVideoFrame { .. } | ResourceOp::RemoveVideo { .. } | ResourceOp::RemoveSvg { .. });
        if let ResourceOp::RemoveSvg { handle } = op {
            if shown { surface.remove_svg(handle) } else { tab.resources.remove_svg(handle) }
            if redraw { surface.redraw(cx); }
            return;
        }
        let upload = shown && matches!(op, ResourceOp::PutImageRgba { .. } | ResourceOp::PutCanvasRgba { .. }
            | ResourceOp::PutCanvasGpu { .. } | ResourceOp::PutVideoFrame { .. });
        let start = (upload && (monitoring || tab.perf.recording)).then(Instant::now);
        let store = if shown { surface.resources() } else { &mut tab.resources };
        let mut fonts_changed = false;
        let mut cleared = false;
        let put = match op {
            ResourceOp::Clear => {
                fonts_changed = store.has_fonts();
                store.clear_with_cx(cx);
                cleared = true;
                Ok(())
            }
            ResourceOp::PutImageRgba { handle, width, height, rgba } => store.put_image_rgba(cx, handle, width, height, &rgba),
            ResourceOp::PutSvg { handle, source } => store.put_svg(handle, &source).map(|_| ()),
            ResourceOp::RemoveSvg { .. } => Ok(()),
            ResourceOp::PutCanvasRgba { handle, width, height, rgba } => {
                store.put_rgba(cx, handle, width, height, &rgba);
                Ok(())
            }
            ResourceOp::PutFont { handle, family, weight_min, weight_max, italic, unicode_ranges, sfnt_bytes } => {
                let result = store.put_font(cx, handle.0, &family, weight_min, weight_max, italic, unicode_ranges, &sfnt_bytes);
                fonts_changed = result.is_ok();
                result
            }
            ResourceOp::RemoveFont { handle } => {
                fonts_changed = store.remove_font(cx, handle.0);
                Ok(())
            }
            ResourceOp::SetFontOrder { handles } => {
                let order: Vec<_> = handles.into_iter().map(|h| h.0).collect();
                fonts_changed = store.set_font_order(&order);
                Ok(())
            }
            ResourceOp::RemoveCanvas { handle } => { store.remove_canvas(handle); Ok(()) }
            ResourceOp::PutCanvasGpu { handle, surface } => { store.put_canvas_gpu(cx, handle, surface); Ok(()) }
            ResourceOp::PutVideoFrame { handle, frame } => { store.put_video_frame(cx, handle, frame); Ok(()) }
            ResourceOp::RemoveVideo { handle } => { store.remove_video(handle); Ok(()) }
        };
        if let Some(start) = start {
            tab.upload_us = tab.upload_us.saturating_add(start.elapsed().as_micros().min(u32::MAX as u128) as u32);
        }
        // The site measures with its own copy of the fonts; the surface only draws with them.
        if cleared {
            tab.latest_frame = None;
            tab.display_list = None;
            if shown { surface.clear_display_list(cx); }
            if shown { surface.compositor_mut() } else { &mut tab.compositor }.clear_committed();
        }
        if redraw || (shown && fonts_changed) { surface.redraw(cx); }
        if let Err(err) = put {
            log!("browser: a page resource could not be used: {err}");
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
                    if tab.optimistic.as_ref().is_none_or(|o| !o.loading) { tab.nav_generation += 1; }
                    // A link under the pointer when the load started leaves the status bar to "Loading".
                    tab.hovered_url = None;
                    tab.web3d = Tab3d::default();
                    // The runtime dropped the old document's requests with it, and its sound.
                    tab.prompt = None;
                    tab.audio = AudioActivity::default();
                }
                self.changed = true;
            }
            wt::PageEvent::UrlChanged(url) => self.committed_url(id, url),
            wt::PageEvent::Web3dBlocked { origin, .. } => { tab.web3d.note_blocked(origin); self.changed = true; }
            wt::PageEvent::Web3dActive { origin, .. } => { tab.web3d.note_active(origin); self.changed = true; }
            wt::PageEvent::Console { level, message } => { tab.append_log(true, level, message); self.changed = true; }
            wt::PageEvent::EvalResult { ok, value, .. } => {
                tab.append_log(false, if ok { 5 } else { 3 }, value);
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
                tab.hovered_url = url.map(Rc::from);
                self.hover_changed |= shown;
            }
            RuntimeEvent::StatsUpdated(stats) => self.status_changed |= set_stats(&mut tab.stats, stats) && shown,
            RuntimeEvent::MediaPermissionPrompt { request_id, origin, audio, video } => {
                if tab.prompt_wire != tab.wire_id { tab.prompt = None; }
                tab.prompt_wire = tab.wire_id;
                MediaPrompt::queue(&mut tab.prompt, request_id, origin, audio, video);
                self.changed = true;
                cx.widget_action(self.webview_uid, WebViewAction::MediaPromptChanged);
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
            RuntimeEvent::DownloadRequested { url, filename, mime, bytes, .. } => {
                cx.widget_action(self.webview_uid, WebViewAction::DownloadRequested { url, filename, mime, bytes: Arc::new(bytes) });
            }
        }
    }

    fn chrome_snapshot(&mut self, cx: &mut Cx, id: TabId, next: ChromeState, stats: PageStats) {
        let shown = self.active == Some(id);
        if !next.url.is_empty() && self.tab_urls.get(&id) != Some(&next.url) { self.committed_url(id, next.url.clone()); }
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        tab.revision += 1;
        if next != tab.chrome {
            if next.loading && !tab.chrome.loading && !tab.loading_event_seen
                && tab.optimistic.as_ref().is_none_or(|o| !o.loading)
            {
                tab.nav_generation += 1;
                tab.hovered_url = None;
            }
            if tab.prompt.as_ref().is_some_and(|p| crate::gpu_permissions::canonical_origin(&next.url).as_deref() != Some(p.origin.as_str())) {
                tab.prompt = None;
                tab.prompt_wire = 0;
            }
            tab.chrome = next;
            self.changed = true;
        }
        tab.loading_event_seen = false;
        self.status_changed |= set_stats(&mut tab.stats, stats) && shown;
        if tab.history_visit_pending && !tab.chrome.loading {
            tab.history_visit_pending = false;
            crate::history_store::emit_visit(cx, self.webview_uid, &tab.chrome.url, &tab.chrome.title);
        }
    }

    /// A display frame: the shown page, when it wants one, may run its animation frame now. The
    /// present never waits for the page; one that goes ahead past the display's deadline while
    /// a render cycle is out is counted.
    pub fn render_frame(&mut self, cx: &mut Cx, surface: &mut WebSurface, vsync_ns: u64) {
        if self.last_vsync_ns != 0 && vsync_ns > self.last_vsync_ns { self.vsync_interval_ns = vsync_ns - self.last_vsync_ns; }
        self.last_vsync_ns = vsync_ns;
        let Some(id) = self.active else { return };
        let hz120 = self.vsync_interval_ns != 0 && self.vsync_interval_ns < 10_000_000;
        let c = surface.compositor_mut();
        if c.should_deadline_present(Instant::now(), hz120) { c.deadline_presents += 1; }
        if self.tabs.get(&id).is_some_and(|tab| tab.needs_raf) { self.offer_render(cx, surface, id, vsync_ns); }
    }

    /// One render cycle for the shown page at a time: a new one goes out once the site has
    /// answered the last (a frame of its cycle, or `RenderAck`), also across hiding the tab.
    /// A page busy in a script gets none until it answers; the compositor scrolls meanwhile.
    pub(crate) fn offer_render(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, vsync_ns: u64) {
        if surface.compositor().in_flight_cycle.is_some() { return; }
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
        if !self.tabs.contains_key(&id) { return; }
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
