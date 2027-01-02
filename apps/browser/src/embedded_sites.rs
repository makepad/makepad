//! Browser-owned iframe placements. A live child has a distinct wire, storage grant,
//! compositor frame and resource namespace. Replacing the iframe drops all four.
use super::{site_events::{apply_resource, EVENT_BUDGET}, site_tab::{compositor_frame, NativeTab}, NativeBackend};
use crate::tabs::TabId;
use makepad_web_net::Url;
use makepad_web_renderer::{wt, WebResourceStore, WebSurface};
use makepad_web_runtime::{
    site_host::EmbeddedHit,
    embedded_navigation::FrameRequestId, site_wire::{EmbeddedFrameRequest, WheelAct, WheelDispatch},
    History, ResourceOp, SiteCommand, SiteError, SiteEvent, SiteKey, SiteTransport, StorageGrant,
};
use makepad_widgets::*;
use makepad_web_runtime::protocol_check::{display_list_resources, ProtocolEvent, ResourceId, TraceRecorder};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

#[derive(PartialEq)]
struct WheelRoute {
    root: wt::Point,
    zoom: f32,
    first: makepad_web_renderer::SurfaceHit,
    hops: Vec<EmbeddedHit>,
    /// A clamp at any hop can turn an identical pair into opposing deltas.
    separate: bool,
    act: WheelAct,
    /// The wheel an ask was about, in surface points; zero once nobody waits for the answer.
    asked: wt::Point,
}

/// A transformed child can return a vector on an axis it never received.
/// Keep distinct return paths separate through both transport queues.
fn wheel_dispatch(dispatch: WheelDispatch, separate: bool) -> WheelDispatch {
    if !separate || dispatch == WheelDispatch::Start { return dispatch; }
    if dispatch.is_chained() { WheelDispatch::ChainedSeparate } else { WheelDispatch::ContinueSeparate }
}

#[test]
fn coalesced_child_wheel_returns_each_axis_to_its_original_placement() {
    for dispatch in [WheelDispatch::ContinueProjected, WheelDispatch::Chained] {
        let mut commands = VecDeque::new();
        for (wheel_seq, changed) in [(1, false), (2, true), (3, false)] {
            SiteCommand::Wheel { tab_id: 1, nav_epoch: 1, doc_incarnation: 1, wheel_seq,
                dispatch: wheel_dispatch(dispatch, changed), act: WheelAct::Scroll, prediction: None,
                x: 10., y: 20., dx: 0., dy: 100. }.queue_for_retry(&mut commands);
        }
        // Separate replies can return (50, 50) and (100, 100) to their
        // respective parents, even though no input had an x component.
        assert!(matches!(commands.make_contiguous(), [
            SiteCommand::Wheel { wheel_seq: 1, dy: 100., .. },
            SiteCommand::Wheel { wheel_seq: 3, dy: 200., .. },
        ]));
    }
}

pub(super) struct ChildSite {
    pub(super) wire: wt::SurfaceId,
    request: FrameRequestId,
    ancestors: Vec<(wt::SurfaceId, u64)>,
    responses: Arc<makepad_web_runtime::embedded_navigation::FrameResponses>,
    url: Url,
    origin: String,
    transport: Box<dyn SiteTransport>,
    _storage: Option<StorageGrant>,
    viewport: wt::Size,
    dpi: f32,
    epoch: u64,
    doc_incarnation: Option<u64>,
    loaded: bool,
    pending: VecDeque<(u64, Vec<ResourceOp>)>,
    trace_epoch: u64,
    trace_resources: HashSet<ResourceId>,
    commands: VecDeque<SiteCommand>,
    needs_raf: bool,
    cycle: u64,
    in_flight: bool,
    /// The viewport in which the current placements were painted.
    displayed: wt::Size,
    placements: Vec<wt::EmbeddedSurfacePlacement>,
    projected_wheels: bool,
    wheels: VecDeque<(u64, WheelRoute)>,
    wheel_seq: u64,
}

impl Drop for ChildSite {
    fn drop(&mut self) { self.transport.terminate_detached(); }
}

fn parent_store<'a>(mut store: &'a mut WebResourceStore, path: &[(wt::SurfaceId, u64)]) -> Option<&'a mut WebResourceStore> {
    for &(id, epoch) in path { store = store.embedded_resources(id, epoch)?; }
    Some(store)
}

impl ChildSite {
    fn parent(&self) -> Option<wt::SurfaceId> { self.ancestors.last().map(|p| p.0) }

    pub(super) fn retire(&mut self, trace: &mut TraceRecorder) {
        if !trace.is_enabled() { return; }
        let tab_id = self.wire.0;
        trace.record(ProtocolEvent::NavCommit { tab_id, nav_epoch: self.epoch.saturating_add(1) });
        trace.record(ProtocolEvent::ResourceRetire { tab_id, id: None });
        for id in self.trace_resources.drain() { trace.record(ProtocolEvent::ResourceFreed { tab_id, id }); }
    }

    fn trace_resource(&mut self, trace: &mut TraceRecorder, op: &ResourceOp) {
        if !trace.is_enabled() { return; }
        let tab_id = self.wire.0;
        let Some(event) = ProtocolEvent::from_resource_op(tab_id, op) else { return };
        trace.record(event.clone());
        match event {
            ProtocolEvent::ResourcePut { id, .. } => { self.trace_resources.insert(id); }
            ProtocolEvent::ResourceRetire { id: Some(id), .. } if self.trace_resources.remove(&id) =>
                trace.record(ProtocolEvent::ResourceFreed { tab_id, id }),
            ProtocolEvent::ResourceRetire { id: None, .. } => {
                for id in self.trace_resources.drain() { trace.record(ProtocolEvent::ResourceFreed { tab_id, id }); }
            }
            _ => {}
        }
    }

    pub(super) fn trace_present(&self, trace: &mut TraceRecorder, store: &WebResourceStore) {
        if !trace.is_enabled() { return; }
        let tab_id = self.wire.0;
        let Some(c) = store.surface_compositor(self.wire) else { return };
        let Some(f) = c.committed.as_ref() else { return };
        trace.record(ProtocolEvent::Vsync { tab_id });
        trace.record(ProtocolEvent::DeadlinePresent { tab_id, nav_epoch: Some(f.nav_epoch), scroll_y: c.displayed_scroll.y,
            resources: display_list_resources(&f.display_list) });
        trace.record(ProtocolEvent::GpuFrameDone { tab_id });
    }

    pub(super) fn answer_media(&mut self, prompt: &crate::media_perm::MediaPrompt, choice: crate::media_perm::PromptChoice) -> bool {
        if prompt.origin != self.origin || self.origin == "null" { return false; }
        for cmd in prompt.decisions(choice) { self.send(SiteCommand::Page { tab_id: self.wire.0, cmd }); }
        true
    }

    fn send(&mut self, cmd: SiteCommand) {
        cmd.queue_for_retry(&mut self.commands);
        self.flush();
    }

    fn flush(&mut self) {
        while let Some(cmd) = self.commands.front() {
            match self.transport.send(cmd.clone()) {
                Ok(()) => { self.commands.pop_front(); }
                Err(SiteError::Busy) => break,
                Err(err) => {
                    match self.commands.pop_front().unwrap() {
                        SiteCommand::RenderOpportunity { cycle_id, .. } if cycle_id == self.cycle => self.in_flight = false,
                        SiteCommand::Wheel { wheel_seq, .. } => self.wheels.retain(|(seq, _)| *seq != wheel_seq),
                        _ => {}
                    }
                    log!("browser: frame command failed: {err}");
                }
            }
        }
    }

    pub(super) fn can_render(&self) -> bool { self.needs_raf && !self.in_flight }

    pub(super) fn offer_render(&mut self, vsync_ns: u64, trace: &mut TraceRecorder) {
        if self.can_render() {
            self.cycle += 1;
            self.in_flight = true;
            let cmd = SiteCommand::RenderOpportunity { tab_id: self.wire.0, cycle_id: self.cycle, vsync_ns };
            trace.record_command(&cmd);
            self.send(cmd);
        }
    }

    pub(super) fn from_parent(&mut self, origin: String, message: makepad_web_runtime::site_wire::FrameMessage) {
        if self.parent().is_none() { self.deliver(origin, message); }
    }

    fn deliver(&mut self, origin: String, message: makepad_web_runtime::site_wire::FrameMessage) {
        if message.target_origin == "*" || message.target_origin == self.origin {
            self.send(SiteCommand::DeliverFrameMessage { tab_id: self.wire.0, nav_epoch: self.epoch, source: None,
                origin, target_origin: message.target_origin, payload: message.payload });
        }
    }

    pub(super) fn resize(&mut self, viewport: Option<wt::Size>, dpi: f32) {
        let viewport = viewport.unwrap_or(self.viewport);
        if self.viewport == viewport && self.dpi == dpi { return; }
        self.viewport = viewport;
        self.dpi = dpi;
        self.send(SiteCommand::Resize { tab_id: self.wire.0, width: viewport.width, height: viewport.height, dpi });
    }

    pub(super) fn set_visible(&mut self, visible: bool) {
        self.send(SiteCommand::SetVisible { tab_id: self.wire.0, visible });
    }

    pub(super) fn input(&mut self, input: wt::WebInputEvent) {
        self.send(SiteCommand::Page { tab_id: self.wire.0, cmd: wt::PageCommand::Input(input) });
    }

    fn set_document(&mut self, epoch: u64, incarnation: Option<u64>) {
        if self.epoch != epoch {
            self.pending.clear();
            self.epoch = epoch;
        } else if incarnation.is_none() || incarnation == self.doc_incarnation {
            return;
        }
        self.doc_incarnation = incarnation;
        self.wheels.clear();
        self.commands.retain(|c| !matches!(c, SiteCommand::Wheel { .. }));
    }

    /// The user did something else: an answer still out moves nothing.
    pub(super) fn drop_asks(&mut self) {
        for (_, route) in &mut self.wheels { route.asked = wt::Point::ZERO; }
    }

    fn separate_wheels(&self) -> bool { self.projected_wheels || self.displayed != self.viewport }

    fn wheel(&mut self, mut route: WheelRoute, p: wt::Point, delta: wt::Point, dispatch: WheelDispatch) {
        let Some(doc_incarnation) = self.doc_incarnation else { return };
        let (dx, dy) = (delta.x, delta.y);
        self.wheel_seq += 1;
        route.separate |= self.separate_wheels();
        // Each ask gets its own answer.
        let dispatch = wheel_dispatch(dispatch, route.separate || route.act == WheelAct::Ask || self.wheels.back().is_some_and(|(_, prev)| *prev != route));
        let cmd = SiteCommand::Wheel { tab_id: self.wire.0, nav_epoch: self.epoch, doc_incarnation,
            wheel_seq: self.wheel_seq, dispatch, act: route.act, prediction: None, x: p.x, y: p.y, dx, dy };
        // Keep one route per queued command under backpressure.
        let len = self.commands.len();
        cmd.queue_for_retry(&mut self.commands);
        if self.commands.len() == len { self.wheels.pop_back(); }
        self.wheels.push_back((self.wheel_seq, route));
        self.flush();
    }
}

impl NativeTab {
    /// Descend only through live, direct child bindings. A display list may name
    /// another tab's surface. Geometry alone conveys no input authority.
    fn descend(&self, first: &makepad_web_renderer::SurfaceHit, mut visit: impl FnMut(EmbeddedHit))
        -> Option<(wt::SurfaceId, wt::Point)> {
        let mut current = self.embedded.get(&first.id).filter(|c| c.parent().is_none())?;
        let mut at = first.point;
        loop {
            let Some((child, hit)) = current.placements.iter().rev().find_map(|p| {
                let child = self.embedded.get(&p.surface_id)?;
                if child.ancestors.last() != Some(&(current.wire, current.epoch)) || child.epoch == 0 { return None; }
                Some((child, EmbeddedHit::hit(current.wire, at, p, child.viewport)?))
            }) else { break };
            at = hit.local;
            visit(hit);
            current = child;
        }
        Some((current.wire, at))
    }

    pub(super) fn pointer_target(&self, first: makepad_web_renderer::SurfaceHit) -> Option<(wt::SurfaceId, wt::Point)> {
        self.descend(&first, |_| {})
    }

    pub(super) fn embedded_wheel(&mut self, first: makepad_web_renderer::SurfaceHit, root: wt::Point, dx: f32, dy: f32, act: WheelAct) -> bool {
        let mut hops = Vec::new();
        let Some((id, p)) = self.descend(&first, |hop| hops.push(hop)) else { return false };
        let delta = hops.iter().fold(first.child_delta(dx, dy), |d, hit| hit.child_delta(d));
        // A step leaves the transaction where the physical wheel put it.
        let site = if act == WheelAct::Step { self.wheel_site } else { self.wheel_site.replace((id, p)) };
        let dispatch = if site == Some((id, p)) { WheelDispatch::ContinueProjected } else { WheelDispatch::Start };
        let separate = self.wheel_coalescing() == wt::input::WheelCoalescing::Separate || first.mixes_wheel_axes()
            || hops.iter().any(|hit| hit.mixes_wheel_axes() || self.embedded[&hit.parent].separate_wheels());
        let route = WheelRoute { root, zoom: self.zoom, first, hops, separate, act,
            asked: if act == WheelAct::Ask { wt::Point::new(dx, dy) } else { wt::Point::ZERO } };
        self.embedded.get_mut(&id).unwrap().wheel(route, p, delta, dispatch);
        true
    }

    fn prune_descendants(&mut self, trace: &mut TraceRecorder) {
        let epochs: HashMap<_,_> = self.embedded.iter().map(|(&w, c)| (w, c.epoch)).collect();
        self.embedded.retain(|_, child| {
            if child.ancestors.iter().all(|(w, e)| epochs.get(w) == Some(e)) { return true; }
            child.retire(trace);
            false
        });
        self.focused_surface = self.focused_surface.filter(|w| self.embedded.contains_key(w));
        self.hovered_surface = self.hovered_surface.filter(|w| self.embedded.contains_key(w));
    }

    pub(super) fn retire_placements(&mut self, shown: Option<&mut WebSurface>, trace: &mut TraceRecorder) {
        let store = shown.map_or(&mut self.resources, WebSurface::resources);
        for (wire, mut child) in self.embedded.drain() {
            child.retire(trace);
            store.remove_surface(wire);
        }
        self.focused_surface = None;
        self.hovered_surface = None;
        self.frame_responses = None;
        self.storage_grant = None;
    }
}

impl NativeBackend {
    pub(super) fn place_children(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, epoch: u64,
        frames: Vec<EmbeddedFrameRequest>) {
        self.place_descendants(cx, surface, id, None, epoch, frames);
    }

    fn send_frame(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, parent: Option<wt::SurfaceId>,
        cmd: impl FnOnce(u64) -> SiteCommand) {
        if let Some(w) = parent {
            if let Some(child) = self.tabs.get_mut(&id).and_then(|t| t.embedded.get_mut(&w)) { child.send(cmd(w.0)); }
        } else {
            self.send_tab(cx, surface, id, cmd);
        }
    }

    fn place_descendants(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, parent: Option<wt::SurfaceId>,
        epoch: u64, frames: Vec<EmbeddedFrameRequest>) {
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        let Some(entry) = tab.history.current() else { return };
        let Ok(top) = Url::parse(&entry.url) else { return };
        if tab.storage_grant.as_ref().is_none_or(|g| g.origin() != &top.origin()) { return; }
        let (inbox, owner, ancestors) = if let Some(w) = parent {
            let Some(frame) = tab.embedded.get(&w).filter(|c| c.epoch == epoch) else { return };
            let mut path = frame.ancestors.clone();
            path.push((w, epoch));
            (frame.responses.clone(), frame.url.clone(), path)
        } else {
            if entry.document != epoch { return; }
            let Some(inbox) = tab.frame_responses.clone() else { return };
            (inbox, top.clone(), Vec::new())
        };
        let session = Arc::clone(&tab.session_storage);
        let dpi = tab.viewport.map_or(1., |(_, _, dpi)| dpi);
        let shown = self.active == Some(id);
        let wanted: HashSet<_> = frames.iter().map(|f| f.request).collect();
        let store = if shown { surface.resources() } else { &mut tab.resources };
        let Some(store) = parent_store(store, &ancestors) else { return };
        tab.embedded.retain(|wire, child| {
            if child.parent() != parent || wanted.contains(&child.request) { return true; }
            child.retire(&mut self.trace);
            store.remove_surface(*wire);
            false
        });
        tab.prune_descendants(&mut self.trace);
        let live: HashMap<_,_> = tab.embedded.values().filter(|c| c.parent() == parent).map(|c| (c.request, c.wire)).collect();
        for f in frames {
            if let Some(child) = live.get(&f.request).and_then(|wire| self.tabs.get_mut(&id)?.embedded.get_mut(wire)) {
                child.resize(Some(f.viewport), dpi);
                continue;
            }
            let Some(load) = f.consume(&inbox, &owner) else { continue };
            let Some(url) = load.url(&History::default()).and_then(|s| Url::parse(&s).ok()) else { continue };
            let key = SiteKey::from_url(&url.to_string());
            let mut services = self.services();
            let policy = makepad_web_runtime::embedded_navigation::FrameSandbox::from_load(&load);
            let opaque = policy.opaque();
            let grant = if opaque { None } else {
                StorageGrant::for_document(&top, &url, self.storage.clone(), session.clone(), services.config.storage_quota_bytes)
            };
            if let Some(grant) = &grant {
                if let Err(err) = grant.bind_idb(self.idb.clone()) { log!("browser: embedded IDB grant failed: {err:?}"); }
            }
            services.config.embedded_document = true;
            services.config.storage_client = grant.as_ref().map(StorageGrant::client);
            services.config.allow_file_urls = false;
            services.config.fetch_favicons = false;
            self.next_wire += 1;
            let wire = wt::SurfaceId(self.next_wire);
            let responses = services.frame_placements.register_document(wire.0, services.config.storage_client.clone(), policy);
            let transport = match self.spawn_transport(cx, &key, services) {
                Ok(t) => t,
                Err(err) => { log!("browser: could not place embedded document: {err}"); continue; }
            };
            if let Some(grant) = &grant {
                grant.observe(wire.0, &url, self.storage_events.0.clone(), Arc::new(SignalToUI::set_ui_signal));
            }
            let origin = if opaque { "null".into() } else { url.origin().to_string() };
            let mut child = ChildSite { wire, ancestors: ancestors.clone(), request: f.request, origin, responses, url, transport, _storage: grant, viewport: f.viewport, dpi,
                displayed: f.viewport, projected_wheels: true,
                epoch: 0, doc_incarnation: None, loaded: false, trace_epoch: 0, trace_resources: Default::default(), pending: VecDeque::new(), commands: VecDeque::new(), needs_raf: false, cycle: 0, in_flight: false, placements: Vec::new(), wheels: VecDeque::new(), wheel_seq: 0 };
            child.send(SiteCommand::PlaceTab { tab_id: wire.0, site: key,
                history: Arc::new(History::default().for_site(|_| true)), documents: 0, load, viewport: f.viewport, dpi,
                dark: self.dark, network_tools_open: false });
            let tab = self.tabs.get_mut(&id).unwrap();
            let store = if shown { surface.resources() } else { &mut tab.resources };
            if !shown { child.set_visible(false); }
            let Some(store) = parent_store(store, &ancestors) else { continue };
            store.register_surface(wire);
            tab.embedded.insert(wire, child);
            self.send_frame(cx, surface, id, parent, |tab_id| SiteCommand::BindSurface { tab_id, nav_epoch: epoch, request: f.request, surface_id: wire });
        }
        if shown { surface.redraw(cx); }
    }

    pub(super) fn drain_children(&mut self, cx: &mut Cx, surface: &mut WebSurface) -> bool {
        let mut any = false;
        while let Ok(event) = self.storage_events.1.try_recv() {
            let SiteCommand::DeliverStorageEvent { tab_id, .. } = &event else { continue };
            if let Some(&id) = self.wire_to_tab.get(tab_id) {
                self.send_tab(cx, surface, id, |_| event);
            } else if self.evict_parked_wire(cx, *tab_id) {
                // A parked page never hears another document change its storage: it goes.
            } else if let Some(child) = self.tabs.values_mut().find_map(|tab| tab.embedded.get_mut(&wt::SurfaceId(*tab_id))) {
                child.send(event);
            }
            any = true;
        }
        let mut messages = Vec::new();
        let mut chained = Vec::new();
        let mut lifecycle = Vec::new();
        let mut descendants = Vec::new();
        let mut prompts = Vec::new();
        for (&id, tab) in &mut self.tabs {
            let shown = self.active == Some(id);
            let store = if shown { surface.resources() } else { &mut tab.resources };
            let mut redraw = false;
            let mut changed = false;
            tab.embedded.retain(|&wire, child| {
                let Some(store) = parent_store(store, &child.ancestors) else {
                    child.retire(&mut self.trace);
                    changed = true;
                    return false;
                };
                let epoch = child.epoch;
                child.flush();
                for i in 0..EVENT_BUDGET {
                    let Some(event) = child.transport.try_recv() else { break };
                    any = true;
                    if i + 1 == EVENT_BUDGET { SignalToUI::set_ui_signal(); }
                    if self.trace.is_enabled() {
                        if let SiteEvent::Frame(f) = &event {
                            if f.nav_epoch > child.trace_epoch {
                                child.trace_epoch = f.nav_epoch;
                                self.trace.record(ProtocolEvent::NavCommit { tab_id: wire.0, nav_epoch: f.nav_epoch });
                            }
                        }
                        if !matches!(event, SiteEvent::Resources { .. }) { self.trace.record_site_event(&event); }
                    }
                    match event {
                        SiteEvent::Runtime { tab_id, event: makepad_web_runtime::RuntimeEvent::MediaPermissionPrompt {
                            request_id, origin, audio, video,
                        } } if tab_id == wire.0 && origin == child.origin && origin != "null" => {
                            prompts.push((id, wire, request_id, origin, audio, video));
                        }
                        SiteEvent::Resources { tab_id, nav_epoch, frame_rev, ops } if tab_id == wire.0 && nav_epoch >= child.epoch => {
                            child.set_document(nav_epoch, None);
                            if store.surface_compositor(wire).and_then(|c| c.committed.as_ref())
                                .is_none_or(|f| f.nav_epoch != nav_epoch || f.frame_rev <= frame_rev) {
                                child.pending.push_back((frame_rev, ops));
                            }
                        }
                        SiteEvent::Frame(frame) if frame.tab_id == wire.0 && frame.surface_id == wire && frame.nav_epoch >= child.epoch => {
                            child.set_document(frame.nav_epoch, None);
                            if frame.cycle_id >= child.cycle { child.in_flight = false; }
                            let accepted = store.commit_surface(wire, compositor_frame(&frame));
                            if accepted || store.surface_compositor(wire).and_then(|c| c.committed.as_ref())
                                .is_some_and(|c| c.nav_epoch == frame.nav_epoch && c.frame_rev == frame.frame_rev) {
                                while child.pending.front().is_some_and(|(rev, _)| *rev <= frame.frame_rev) {
                                    let (_, ops) = child.pending.pop_front().unwrap();
                                    if let Some(res) = store.embedded_resources(wire, frame.nav_epoch) {
                                        for op in ops {
                                            child.trace_resource(&mut self.trace, &op);
                                            if let Err(err) = apply_resource(cx, res, op) { log!("browser: embedded resource refused: {err}"); }
                                        }
                                    }
                                    redraw = true;
                                }
                                child.set_document(frame.nav_epoch, Some(frame.doc_incarnation));
                                child.displayed = frame.viewport;
                                child.projected_wheels = frame.scene_required || frame.nested_scroll_rects.iter().any(|r| r.projected);
                                child.placements = frame.embedded_surfaces;
                                redraw |= accepted;
                            }
                        }
                        SiteEvent::ChromeSnapshot { tab_id, loading: false, url, .. } if !child.loaded && tab_id == wire.0
                            && Url::parse(&url).is_ok_and(|url| url.as_str() == child.url.as_str() || url.origin().same_origin(&child.url.origin())) => {
                            child.loaded = true;
                            if let Some(entry) = tab.history.current() { lifecycle.push((id,entry.document,wire,None)); }
                        }
                        SiteEvent::FrameNavigation { tab_id, nav_epoch, navigation } if tab_id == wire.0 && nav_epoch == child.epoch => {
                            if let Some(entry) = tab.history.current() { lifecycle.push((id,entry.document,wire,Some(navigation))); }
                        }
                        SiteEvent::WheelResult { tab_id, nav_epoch, wheel_seq, remainder } if tab_id == wire.0 => {
                            let rest = if shown && nav_epoch == child.epoch { remainder } else { wt::Point::ZERO };
                            while child.wheels.front().is_some_and(|&(seq, _)| seq <= wheel_seq) {
                                let (seq, route) = child.wheels.pop_front().unwrap();
                                if seq != wheel_seq || rest == wt::Point::ZERO { continue; }
                                if route.act == WheelAct::Ask {
                                    tab.wheels.allow(0, route.root, route.asked);
                                } else {
                                    chained.push((id, wire, nav_epoch, route, rest));
                                }
                            }
                        }
                        SiteEvent::EmbeddedFrames { tab_id, nav_epoch, frames } if tab_id == wire.0 => {
                            descendants.push((id, wire, nav_epoch, frames));
                        }
                        SiteEvent::FrameMessage { tab_id, nav_epoch, message } if tab_id == wire.0 && nav_epoch == child.epoch => {
                            if let Some(entry) = tab.history.current() {
                                messages.push((id, entry.document, wire, child.origin.clone(), message));
                            }
                        }
                        SiteEvent::NeedsRender { tab_id, has_raf, .. } if tab_id == wire.0 => child.needs_raf = has_raf,
                        SiteEvent::RenderAck { tab_id, cycle_id, .. } if tab_id == wire.0 && cycle_id >= child.cycle => child.in_flight = false,
                        SiteEvent::Crashed { .. } => { changed = true; child.retire(&mut self.trace); store.remove_surface(wire); redraw = true; return false; }
                        _ => {}
                    }
                }
                changed |= epoch != child.epoch;
                true
            });
            if changed { tab.prune_descendants(&mut self.trace); }
            if shown && redraw { surface.redraw(cx); }
        }
        for (id, wire, epoch, frames) in descendants {
            self.place_descendants(cx, surface, id, Some(wire), epoch, frames);
        }
        for (id, wire, request, origin, audio, video) in prompts {
            let Some(tab) = self.tabs.get(&id).filter(|tab| tab.embedded.contains_key(&wire)) else { continue };
            if tab.prompt.is_some() && tab.prompt_wire != wire.0 {
                self.respond_media_permission(cx, surface, id, crate::media_perm::PromptChoice::Dismiss);
            }
            let Some(tab) = self.tabs.get_mut(&id).filter(|tab| tab.embedded.contains_key(&wire)) else { continue };
            tab.prompt_wire = wire.0;
            crate::media_perm::MediaPrompt::queue(&mut tab.prompt, request, origin, audio, video);
            self.changed = true;
            cx.widget_action(self.webview_uid, crate::webview::WebViewAction::MediaPromptChanged);
            self.announce_prompt(cx, surface, id);
        }
        for (id, root_epoch, surface_id, nav) in lifecycle {
            let Some(child) = self.tabs.get(&id).and_then(|t| t.embedded.get(&surface_id)) else { continue };
            let nav_epoch = child.ancestors.last().map_or(root_epoch, |p| p.1);
            self.send_frame(cx, surface, id, child.parent(), |tab_id| match nav {
                Some(navigation) => SiteCommand::NavigateSurface { tab_id, nav_epoch, surface_id, navigation },
                None => SiteCommand::CompleteSurfaceLoad { tab_id, nav_epoch, surface_id },
            });
        }
        for (id, wire, epoch, mut route, remainder) in chained {
            let Some(tab) = self.tabs.get_mut(&id) else { continue };
            if !tab.embedded.get(&wire).is_some_and(|c| c.epoch == epoch) { continue; }
            if let Some(hit) = route.hops.pop() {
                if let (Some(parent), Some(delta)) = (tab.embedded.get_mut(&hit.parent), hit.parent_delta(remainder)) {
                    parent.wheel(route, hit.at, delta, WheelDispatch::Chained);
                }
            } else {
                let delta = route.first.parent_delta(remainder);
                let scale = tab.zoom / route.zoom;
                let separate = route.separate || tab.wheel_coalescing() == wt::input::WheelCoalescing::Separate;
                let dispatch = wheel_dispatch(WheelDispatch::Chained, separate);
                let heard = (route.act != WheelAct::Step).then_some(wt::Point::new(delta.x * scale, delta.y * scale));
                let delta = wt::Point::new(delta.x * scale, delta.y * scale);
                self.root_wheel(cx, surface, route.root.x * scale, route.root.y * scale, delta.x, delta.y, dispatch, heard, route.act);
            }
        }
        for (id, root_epoch, wire, origin, message) in messages {
            let Some(tab) = self.tabs.get_mut(&id) else { continue };
            let Some(child) = tab.embedded.get(&wire) else { continue };
            if let Some(dest) = message.child {
                if let Some(target) = tab.embedded.get_mut(&dest).filter(|c| c.parent() == Some(wire)) {
                    target.deliver(origin, message);
                }
                continue;
            }
            let nav_epoch = child.ancestors.last().map_or(root_epoch, |p| p.1);
            let parent = child.parent();
            self.send_frame(cx, surface, id, parent, |tab_id| SiteCommand::DeliverFrameMessage { tab_id, nav_epoch, source: Some(wire),
                origin, target_origin: message.target_origin, payload: message.payload });
        }
        any
    }
}
