#![forbid(unsafe_code)]
//! The UI's side of the site threads: which `SiteTransport` hosts which tab, placing a page on
//! its site's thread (and moving it when it goes to another site), commands and questions that
//! never block, the shared font catalog, and taking a dead or idle site's thread down off the UI
//! thread.
//!
//! Every placement gets a new `wire_id`; news is taken only from the transport and wire id the
//! tab is placed on now, so a late event of a page the tab left can never reach it.

use super::{NativeBackend, Start, FALLBACK_VIEWPORT};
use crate::{tabs::TabId, webview::WebView};
use makepad_web_renderer::{wt, FontCatalog, SiteTextMeasurer, WebFonts, WebSurface};
use makepad_web_runtime::{
    process_transport::{site_peer, HostTransportServices}, BrowserContextId, BrowserHost, IsolatedBrowserHost, PageSession,
    BrowserServicesHandle, HostServiceBundle, RendererInitConfig, RuntimeConfig, SiteCommand, SiteError, SiteKey, SiteQuery, SiteReply,
    site_wire::SerializingSiteTransport, SiteTextMeasurerOps, SiteTransport, SiteTransportConfig, ThreadSiteTransport, WakeFn,
};
use makepad_widgets::makepad_platform::thread::Class;
use makepad_widgets::*;
use std::collections::HashSet;
use std::sync::Arc;
#[cfg(test)]
use std::time::Duration;

/// Tests check what a site answers, not how fast: a JIT box compiles a site's code on first use.
#[cfg(test)]
pub(crate) const PAGE_TIMEOUT: Duration = Duration::from_secs(10);

/// What is done with a page's answer, on the beat that brings it.
pub(crate) type Then = Box<dyn FnOnce(&mut WebView, &mut Cx, Result<SiteReply, SiteError>)>;

/// A request under way: the tab it asks, and who wants to hear (`None`: the backend itself).
pub(crate) struct Asked { pub(crate) tab: TabId, pub(crate) then: Option<Then> }

/// One site's thread and the tabs placed on it.
pub(crate) struct SiteEntry {
    pub transport: Box<dyn SiteTransport>,
    pub tabs: HashSet<TabId>,
    /// Wires of pages parked on the thread for Back and Forward (see `bfcache_host`).
    pub parked_wires: HashSet<u64>,
    pub(super) placements: makepad_web_runtime::embedded_navigation::FramePlacements,
    /// The thread was reported busy; any later news from it clears its tabs' warnings.
    pub unresponsive: bool,
    /// Latest catalog generation confirmed delivered to this transport.
    pub sent_catalog_gen: u64,
    /// The JIT switch this transport has been told.
    pub sent_jit: bool,
    /// The time zone this transport has been told.
    pub sent_timezone: Option<String>,
}

/// The site thread's text measurer: its own shaping caches over the process' font catalog.
struct CatalogMeasurer(SiteTextMeasurer);

impl wt::TextMeasurer for CatalogMeasurer {
    fn font_metrics(&mut self, font: &wt::FontSpec) -> wt::FontMetrics { self.0.font_metrics(font) }
    fn measure_width(&mut self, font: &wt::FontSpec, text: &str) -> f32 { self.0.measure_width(font, text) }
}

impl SiteTextMeasurerOps for CatalogMeasurer {
    fn put_web_font(&mut self, family: String, weight: u16, italic: bool, data: Arc<[u8]>) {
        self.0.put_web_font(family, weight, italic, data);
    }
    fn put_web_font_with_range(&mut self, family: String, weight_min: u16, weight_max: u16, italic: bool, data: Arc<[u8]>) {
        self.0.put_web_font_with_range(family, weight_min, weight_max, italic, data);
    }
    fn clear_web_fonts(&mut self) { self.0.clear_web_fonts(); }
    fn sync_generation(&mut self) -> bool { self.0.sync_generation() }
    fn intern_web_font(&self, bytes: &[u8]) -> Arc<[u8]> { self.0.intern_web_font_bytes(bytes) }
    fn prune_web_fonts(&self) { self.0.prune_web_fonts() }
    fn shaper_catalog(&self) -> Option<Arc<makepad_web_renderer::ShaperCatalog>> { Some(self.0.catalog().shaper().clone()) }
}

/// Whether `url` is the app's own start page, which wants nothing of the profile.
fn is_start_page(url: &str) -> bool { url == crate::theme::native_welcome_url(&crate::palette()) }

impl NativeBackend {
    /// The thread a page at `url` in tab `id` runs on: its site, or the tab's own for an opaque
    /// origin (`about:`, `data:`, `file:`), so such pages never share a thread with another tab.
    pub(crate) fn site_key_for(id: TabId, url: &str) -> SiteKey {
        let key = SiteKey::from_url(url);
        if key.0.starts_with("opaque:") { SiteKey(format!("opaque:tab{}", id.0)) } else { key }
    }

    // A popup can sever its opener on response headers, before script runs.
    // Keep its transport private from creation, including across redirects.
    fn pool_key(&self, id: TabId, site: &SiteKey) -> SiteKey {
        // The start page's thread has no profile, so no page to come may join it.
        if self.awaits_profile() && site.0.starts_with("opaque:") {
            SiteKey(format!("opaque:start{}", id.0))
        } else if self.popup_members.contains_key(&id) && !site.0.starts_with("opaque:") {
            SiteKey(format!("{}#popup-{}", site.0, id.0))
        } else { site.clone() }
    }

    /// The process' font catalog, made on first use; a site's missing system font wakes the UI.
    pub(crate) fn catalog(&mut self, cx: &mut Cx) -> Arc<FontCatalog> {
        if let Some(catalog) = &self.catalog { return catalog.clone(); }
        let fonts = WebFonts::new(cx);
        let catalog = FontCatalog::from_web_fonts(cx, &fonts);
        catalog.set_lookup_hook(Arc::new(|_, _, _| SignalToUI::set_ui_signal()));
        self.catalog_generation = catalog.shaper().face_generation();
        self.catalog = Some(catalog.clone());
        catalog
    }

    /// Collects system lookups. A new face requires layout, an unavailable
    /// family leaves every site on the fallback it already measured.
    pub fn check_fonts(&mut self, cx: &mut Cx) -> bool {
        let Some(catalog) = self.catalog.clone() else { return false };
        catalog.sync_from_cx(cx);
        let generation = catalog.shaper().face_generation();
        if generation != self.catalog_generation {
            self.catalog_generation = generation;
            self.send_pending_fonts();
            return true;
        }
        false
    }

    pub(crate) fn send_pending_fonts(&mut self) {
        let generation = self.catalog_generation;
        for entry in self.transports.values_mut() {
            if entry.sent_catalog_gen == generation { continue; }
            match entry.transport.send(SiteCommand::FontsChanged { generation }) {
                Ok(()) => entry.sent_catalog_gen = generation,
                Err(SiteError::Busy) => {}
                Err(err) => log!("browser: a site missed a font change: {err}"),
            }
        }
    }

    /// Turns the JIT on or off for every site: each live site thread switches its tabs at once
    /// (off, they drop their compiled code), and a site started later begins that way.
    pub fn set_jit_enabled(&mut self, enabled: bool) {
        self.jit_enabled = enabled;
        self.jit_gate.store(enabled, std::sync::atomic::Ordering::Release);
        self.sw.1.set_jit_enabled(enabled);
        self.send_pending_jit();
    }

    /// Tells each site thread the JIT switch it has not heard; a busy one hears it on a retry, a
    /// dead one never runs again (its replacement starts with the switch).
    fn send_pending_jit(&mut self) {
        let enabled = self.jit_enabled;
        for (key, entry) in self.transports.iter_mut().filter(|(_, e)| e.sent_jit != enabled) {
            match entry.transport.send(SiteCommand::SetJitEnabled(enabled)) {
                Ok(()) => entry.sent_jit = enabled,
                Err(SiteError::Busy) => {}
                Err(err) => { entry.sent_jit = enabled; log!("browser: {} missed the JIT switch: {err}", key.0); }
            }
        }
    }

    /// Reads the machine's time zone again as a page loads: the person may have picked another.
    /// Every site and service worker gets the new one, so a loaded page's next date uses it too.
    pub(crate) fn refresh_timezone(&mut self) { self.set_timezone(PageSession::detect_host_timezone()); }

    pub(crate) fn set_timezone(&mut self, timezone: Option<String>) {
        if self.timezone == timezone { return; }
        self.sw.1.set_timezone(timezone.clone());
        self.timezone = timezone;
        self.send_pending_timezone();
    }

    /// Tells each site thread the time zone it has not heard; a busy one hears it on a retry.
    fn send_pending_timezone(&mut self) {
        for (key, entry) in self.transports.iter_mut().filter(|(_, e)| e.sent_timezone != self.timezone) {
            match entry.transport.send(SiteCommand::SetTimezone { timezone: self.timezone.clone() }) {
                Err(SiteError::Busy) => continue,
                Err(err) => log!("browser: {} missed the time zone: {err}", key.0),
                Ok(()) => {}
            }
            entry.sent_timezone = self.timezone.clone();
        }
    }

    pub(super) fn services(&self) -> BrowserServicesHandle {
        let init = RendererInitConfig {
            fetch_favicons: true,
            #[cfg(makepad_os)]
            max_js_heap_bytes: js_heap_limit(makepad_platform::system_info::physical_memory_bytes().unwrap_or(0)),
            web_gpu_policy: self.web3d.policy,
            web_audio_policy: self.web_audio.0,
            clipboard_read_policy: wt::ClipboardReadPolicy::PromptPerOrigin,
            media_device_policy: wt::rtc::MediaDevicePolicy::DenyByDefault,
            rtc_config: self.rtc.0.rtc_config(),
            jit_enabled: self.jit_enabled,
            ..Default::default()
        };
        let services = HostServiceBundle {
            allow_file_urls: names_local_file(&crate::launch::initial_urls()),
            download_sink: self.download_sink.clone(),
            shared_idb: self.idb.clone(),
            shared_cache_storage: self.sw.0.clone(), shared_sw_registry: self.sw.1.clone(),
            shared_cookies: Some(self.cookies.clone()),
            script_cache: Some(self.script_cache.clone()),
            worker_quota: Some(self.worker_quota.clone()),
            broadcast_hub: Some(self.hubs.0.clone()), port_hub: Some(self.hubs.1.clone()),
            media_backend: Some(self.sound.clone()),
            web_3d_permissions: Some(self.web3d.store.clone()),
            gpu_backend: self.web3d.backend.clone(),
            web_audio_permissions: Some(self.web_audio.1.clone()),
            clipboard_host: Some(self.clipboard.clone()),
            media_device_host: self.media_device_host(),
            ..Default::default()
        };
        // Only the trusted thread backend installs the browser's services.
        let mut config = services.in_process(init);
        config.profile_id = self.profile_id.clone();
        config.random_bytes = makepad_platform::makepad_network::os_random;
        config.jit_gate = Some(self.jit_gate.clone());
        let mut services = BrowserServicesHandle::from_config(config).with_timezone(self.timezone.clone());
        services.cache_budget = self.cache_budget.clone();
        services
    }

    /// The live thread of `key`, started if there is none.
    fn ensure_site(&mut self, cx: &mut Cx, surface: &mut WebSurface, key: &SiteKey) -> Result<(), SiteError> {
        if self.transports.get(key).is_some_and(|e| e.transport.is_alive()) { return Ok(()); }
        if self.transports.contains_key(key) {
            let mut reason = "Page crashed — site ended unexpectedly".to_string();
            if let Some(dead) = self.transports.get(key) {
                while let Some(ev) = dead.transport.try_recv() {
                    if let makepad_web_runtime::SiteEvent::Crashed { reason: r, .. } = ev {
                        reason = format!("Page crashed — {r}");
                        break;
                    }
                }
            }
            self.site_gone(cx, surface, key, reason);
        }
        let services = self.services();
        let placements = services.frame_placements.clone();
        let transport = self.spawn_transport(cx, key, services)?;
        self.transports.insert(key.clone(), SiteEntry {
            transport,
            tabs: HashSet::new(), parked_wires: HashSet::new(), placements,
            unresponsive: false,
            sent_catalog_gen: self.catalog_generation,
            sent_jit: self.jit_enabled,
            sent_timezone: self.timezone.clone(),
        });
        Ok(())
    }

    pub(super) fn spawn_transport(&mut self, cx: &mut Cx, key: &SiteKey, services: BrowserServicesHandle)
        -> Result<Box<dyn SiteTransport>, SiteError> {
        let embedded = services.config.embedded_document;
        let mut config = SiteTransportConfig::new(key.clone(), services);
        #[cfg(test)]
        { config.create_session = self.create_session; }
        let wake: WakeFn = Arc::new(SignalToUI::set_ui_signal);
        config.ui_wake = Some(wake);
        // The page is what the user waits for.
        config.thread_started = Some(|| { Cx::set_thread_priority(CxThreadPriority::UserInitiated); });
        config.release_heap = Some(makepad_platform::release_unused_heap_pages);
        config.unresponsive_threshold = self.unresponsive_threshold;
        // Keep desktop sites in-process until out-of-process workers broker media decode,
        // font metrics, GPU, downloads, clipboard, media devices, and local AI.
        let mode = if std::env::var_os("MAKEPAD_WEB_ISOLATION").is_none() {
            makepad_web_runtime::IsolationMode::InProcess
        } else {
            makepad_web_runtime::IsolationMode::from_env()?
        };
        if mode != makepad_web_runtime::IsolationMode::InProcess {
            let catalog = self.catalog(cx);
            let host = HostTransportServices::new(config.services.config.host_services(),
                Some(Arc::new(move |family, weight, italic| {
                    let _ = catalog.lookup_system_family(family, weight, italic);
                })));
            let peer = site_peer(BrowserContextId(self.webview_uid.0));
            let browser = cx.global::<IsolatedBrowserHost>();
            return Ok(mode.spawn_with_host(config, peer, browser.capability_broker(), browser.gpu_surface_broker(), host)?);
        }
        config.scenes = self.scenes && !embedded;
        let measurer = Box::new(CatalogMeasurer(SiteTextMeasurer::new(self.catalog(cx))));
        let thread = ThreadSiteTransport::spawn(config, measurer)?;
        Ok(if embedded { Box::new(SerializingSiteTransport::new(thread)) } else { Box::new(thread) })
    }

    /// Ends a site's thread without waiting for it here: its JavaScript is interrupted at once and
    /// a pool thread (or dedicated reaper thread) waits for the exit, then gives the freed heap
    /// pages back to the system. With neither, the threads are left to end on their own.
    pub(crate) fn retire(cx: &mut Cx, entry: SiteEntry) {
        entry.transport.terminate();
        let slot = Arc::new(std::sync::Mutex::new(Some(entry.transport)));
        // The transport stays in `slot` until a reaper runs: a reaper that never starts leaves it here.
        let reap = |slot: Arc<std::sync::Mutex<Option<Box<dyn SiteTransport>>>>| move || {
            let transport = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
            drop(transport);
            makepad_platform::release_unused_heap_pages();
        };
        match cx.task_pool().submit(Class::Background, reap(Arc::clone(&slot))) {
            Ok(task) => task.detach(),
            Err(_err) => {
                if let Err(err) = std::thread::Builder::new().name("site-reap".into()).spawn(reap(Arc::clone(&slot))) {
                    log!("browser: a site thread is left to end on its own: {err}");
                    if let Some(mut transport) = slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
                        transport.terminate_detached();
                    }
                }
            }
        }
    }

    /// Takes the tab's page off its site's thread; the thread ends with its last tab.
    pub(crate) fn unplace(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId) {
        self.unanswered(id, SiteError::Disconnected);
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        let (key, wire) = (tab.site_key.clone(), std::mem::take(&mut tab.wire_id));
        tab.retire_placements((self.active == Some(id)).then_some(surface), &mut self.trace);
        if let Some(entry) = self.transports.get(&key) { entry.placements.remove(wire); }
        self.wire_to_tab.remove(&wire);
        let Some(entry) = self.transports.get_mut(&key) else { return };
        // A close is never refused for a full inbox.
        let _ = entry.transport.send(SiteCommand::CloseTab { tab_id: wire });
        entry.tabs.remove(&id);
        if entry.tabs.is_empty() && entry.parked_wires.is_empty() {
            if let Some(entry) = self.transports.remove(&key) { Self::retire(cx, entry); }
        }
    }

    /// Starts the tab's page on the thread of `key`, leaving the page it had (parked for Back
    /// and Forward, or closed): a fresh document with a fresh wire id, so nothing the old page
    /// still sends can reach the tab. Going to an entry whose page is parked thaws it instead.
    pub(crate) fn place(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, key: SiteKey, start: Start) {
        if let Start::Traverse(index) = start {
            if self.thaw(cx, surface, id, index) { return; }
        }
        if self.awaits_profile() && !self.tabs.get(&id).and_then(|tab| start.url(&tab.history)).is_some_and(|url| is_start_page(&url)) {
            return self.hold(id, key, start);
        }
        self.leave_placement(cx, surface, id, &start);
        let site = key;
        let key = self.pool_key(id, &site);
        let shown = self.active == Some(id);
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        if shown {
            surface.resources().clear_with_cx(cx);
            surface.clear_display_list(cx);
            // The new page numbers its documents, scrolls and frames from the start.
            *surface.compositor_mut() = Default::default();
            surface.set_cursor(wt::CursorKind::Default);
            cx.a11y.retire_parts(self.webview_uid.0);
        } else {
            tab.resources.clear_with_cx(cx);
        }
        tab.reset_document();
        tab.intended_url = start.url(&tab.history).unwrap_or_default();
        tab.site_key = key.clone();
        self.relieve_memory(cx, makepad_platform::hardware_budgets::memory_pressure());
        if let Err(err) = self.ensure_site(cx, surface, &key) {
            log!("browser: no thread for {}: {err}", key.0);
            if let Some(tab) = self.tabs.get_mut(&id) { tab.crashed = Some(format!("Page could not start — {err}")); }
            self.changed = true;
            return;
        }
        self.next_wire += 1;
        let wire = self.next_wire;
        self.wire_to_tab.insert(wire, id);
        if let Some(entry) = self.transports.get_mut(&key) { entry.tabs.insert(id); }
        let (monitoring, network) = (shown && self.perf_monitoring_active(), shown && self.network_tools_open());
        let raw = self.viewport;
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        let url = makepad_web_net::Url::parse(&tab.intended_url).ok();
        tab.storage_grant = url.as_ref().and_then(|u| makepad_web_runtime::StorageGrant::for_document(u, u,
            self.storage.clone(), tab.session_storage.clone(), RuntimeConfig::DEFAULT_STORAGE_QUOTA_BYTES));
        if let (Some(grant), Some(url)) = (&tab.storage_grant, &url) {
            grant.observe(wire, url, self.storage_events.0.clone(), Arc::new(SignalToUI::set_ui_signal));
            if let Err(err) = grant.bind_idb(self.idb.clone()) { log!("browser: IDB grant failed: {err:?}"); }
        }
        tab.frame_responses = Some(self.transports[&key].placements.register(wire, tab.storage_grant.as_ref().map(|g| g.client())));
        tab.wire_id = wire;
        tab.viewport = raw.map(|raw| crate::zoom::page_viewport(raw, tab.zoom));
        let (width, height, dpi) = tab.viewport.unwrap_or(FALLBACK_VIEWPORT);
        let (muted, dark) = (tab.muted, self.dark);
        let viewport = wt::Size::new(width, height);
        let history = Arc::new(tab.history.for_site(|u| site.owns(u) && tab.storage_grant.as_ref().is_none_or(|g|
            makepad_web_net::Url::parse(u).is_ok_and(|url| g.origin() == &url.origin()))));
        let documents = tab.documents;
        tab.trace_nav_epoch = documents;
        // The view counts the placement's resource batches from its first.
        if self.scenes { self.start_scenes(cx, id, wire); }
        self.send_tab(cx, surface, id, |tab_id| SiteCommand::PlaceTab {
            tab_id, site, history, documents, load: start, viewport, dpi, dark, network_tools_open: network,
        });
        if !shown { self.send_tab(cx, surface, id, |tab_id| SiteCommand::SetVisible { tab_id, visible: false }); }
        if muted { self.send_tab(cx, surface, id, |tab_id| SiteCommand::Page { tab_id, cmd: wt::PageCommand::SetMuted(true) }); }
        if monitoring { self.send_tab(cx, surface, id, |tab_id| SiteCommand::SetPerfMonitoring { tab_id, enabled: true }); }
        if self.scenes && !self.transports.get(&key).is_some_and(|entry| entry.transport.starts_scenes()) {
            self.send_tab(cx, surface, id, |tab_id| SiteCommand::RequestFullScene { tab_id });
        }
    }

    /// Whether the tab currently has a live placement on its site's thread.
    pub(crate) fn has_live_placement(&self, id: TabId) -> bool {
        self.tabs.get(&id).is_some_and(|tab| {
            tab.wire_id != 0 && tab.crashed.is_none()
                && self.transports.get(&tab.site_key).is_some_and(|e| e.transport.is_alive() && e.tabs.contains(&id))
        })
    }

    /// Whether a page for `url` has to move: another site, or no live thread behind the tab.
    pub(crate) fn needs_placement(&self, id: TabId, key: &SiteKey, url: &str) -> bool {
        self.awaits_profile() && !is_start_page(url) || self.tabs.get(&id).is_none_or(|tab| tab.site_key != self.pool_key(id, key) || !self.has_live_placement(id)
            || tab.storage_grant.as_ref().is_some_and(|g| makepad_web_net::Url::parse(url).is_ok_and(|url| g.origin() != &url.origin())))
    }

    /// Sends one of the tab's commands without waiting. A full inbox keeps it (and every later
    /// command, in order) until the transport wakes the UI on making room.
    pub(crate) fn send_tab(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, cmd: impl FnOnce(u64) -> SiteCommand) -> bool {
        let Some(tab) = self.tabs.get_mut(&id) else { return false };
        let Some(entry) = self.transports.get_mut(&tab.site_key).filter(|_| tab.crashed.is_none() && tab.wire_id != 0) else { return false };
        let cmd = cmd(tab.wire_id);
        if cmd.supersedes_navigation() {
            tab.navigation_command_seq += 1;
            tab.traversal_target = match &cmd {
                SiteCommand::TraverseTo { index, .. } | SiteCommand::PlaceTab { load: Start::Traverse(index), .. }
                | SiteCommand::ThawTab { index, .. } => Some(*index),
                _ => None,
            };
        }
        if entry.sent_jit != self.jit_enabled {
            match entry.transport.send(SiteCommand::SetJitEnabled(self.jit_enabled)) {
                Ok(()) => entry.sent_jit = self.jit_enabled,
                Err(SiteError::Busy) => {
                    self.trace.record_command(&cmd);
                    cmd.queue_for_retry(&mut tab.retry);
                    return true;
                }
                Err(err) => {
                    entry.sent_jit = self.jit_enabled;
                    log!("browser: {} missed the JIT switch: {err}", tab.site_key.0);
                    return false;
                }
            }
        }
        if self.viewport.is_none() || !tab.retry.is_empty() {
            self.trace.record_command(&cmd);
            cmd.queue_for_retry(&mut tab.retry);
            return true;
        }
        match entry.transport.send(cmd.clone()) {
            Ok(()) => {
                self.trace.record_command(&cmd);
            }
            Err(SiteError::Busy) => {
                // Repeated input and render requests compact while the site is busy.
                if !cmd.can_coalesce() { log!("browser: {} is busy; its commands wait for the next frame", tab.site_key.0); }
                self.trace.record_command(&cmd);
                cmd.queue_for_retry(&mut tab.retry);
                return true;
            }
            Err(err) => {
                log!("browser: a command did not reach {}: {err}", tab.site_key.0);
                return false;
            }
        }
        #[cfg(test)]
        if self.settle_each_turn { self.settle_tab(cx, surface, id); }
        let _ = (cx, surface);
        true
    }

    /// Commands the sites refused while busy, in order, until one is refused again.
    pub(crate) fn retry_sends(&mut self, surface: &mut WebSurface) {
        if self.viewport.is_none() { return; }
        self.send_pending_fonts();
        self.send_pending_jit();
        self.send_pending_timezone();
        let enabled = self.jit_enabled;
        let mut dropped = Vec::new();
        for (id, tab) in self.tabs.iter_mut().filter(|(_, tab)| !tab.retry.is_empty()) {
            let entry = self.transports.get(&tab.site_key);
            if entry.is_some_and(|e| e.sent_jit != enabled) { continue; }
            while let Some(cmd) = tab.retry.front() {
                let sent = entry.ok_or(SiteError::Disconnected).and_then(|e| e.transport.send(cmd.clone()));
                if matches!(sent, Err(SiteError::Busy)) { break; }
                let cmd = tab.retry.pop_front().unwrap();
                // A rejected message does not invalidate later commands. In
                // particular, a queued render must still run or retire its cycle.
                if let Err(err) = sent {
                    match cmd {
                        SiteCommand::Query { req_id, .. } => dropped.push((req_id, err)),
                        SiteCommand::RenderOpportunity { cycle_id, .. } => {
                            let c = if self.active == Some(*id) { surface.compositor_mut() } else { &mut tab.compositor };
                            c.on_render_ack(c.current_nav_epoch, cycle_id);
                            log!("browser: render request failed: {err}");
                        }
                        _ => log!("browser: a queued command did not reach {}: {err}", tab.site_key.0),
                    }
                }
            }
        }
        if !dropped.is_empty() {
            for (req_id, err) in dropped {
                if let Some(then) = self.replies.remove(&req_id).and_then(|asked| asked.then) {
                    self.answered.push_back((then, Err(err)));
                }
            }
            SignalToUI::set_ui_signal();
        }
    }

    /// A request id whose reply, arriving with the site's news, belongs to tab `id`.
    pub(crate) fn alloc_req(&mut self, id: TabId) -> u64 {
        self.next_req += 1;
        self.replies.insert(self.next_req, Asked { tab: id, then: None });
        self.next_req
    }

    /// A query that does not wait; its reply arrives with the site's news under `req_id`.
    pub(crate) fn send_query(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, req_id: u64, query: SiteQuery) -> bool {
        let sent = self.send_tab(cx, surface, id, |tab_id| SiteCommand::Query { req_id, tab_id, query });
        if !sent { self.replies.remove(&req_id); }
        sent
    }

    /// Asks the tab's page; `then` gets the answer with the site's news, or the reason there
    /// will be none. Nothing waits: a busy page answers when it is free.
    pub(crate) fn ask(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, query: SiteQuery, then: Then) {
        let req = self.alloc_req(id);
        if let Some(asked) = self.replies.get_mut(&req) { asked.then = Some(then); }
        if !self.send_tab(cx, surface, id, |tab_id| SiteCommand::Query { req_id: req, tab_id, query }) {
            let error = self.tabs.get(&id).map_or(SiteError::TabNotFound(id.0), |tab|
                tab.crashed.clone().map_or(SiteError::Disconnected, SiteError::Crashed));
            if let Some(then) = self.replies.remove(&req).and_then(|asked| asked.then) {
                self.answered.push_back((then, Err(error)));
            }
        }
    }

    /// The tab's page is gone: whoever waits for an answer of it hears so, in the order they asked.
    pub(super) fn unanswered(&mut self, id: TabId, error: SiteError) {
        let mut gone: Vec<u64> = self.replies.iter().filter(|(_, asked)| asked.tab == id).map(|(req, _)| *req).collect();
        gone.sort_unstable();
        for req in gone {
            if let Some(then) = self.replies.remove(&req).and_then(|asked| asked.then) {
                self.answered.push_back((then, Err(error.clone())));
                SignalToUI::set_ui_signal();
            }
        }
    }

    /// Stop on an unresponsive page: its site's thread is ended (every tab on it shows why) and
    /// Reload starts a fresh one.
    pub(crate) fn terminate_site(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId) {
        let Some(key) = self.tabs.get(&id).map(|tab| tab.site_key.clone()) else { return };
        self.site_gone(cx, surface, &key, "Page terminated while unresponsive".into());
    }

    /// The site's thread is gone (crashed or terminated): its tabs keep their last frame and say why.
    pub(crate) fn site_gone(&mut self, cx: &mut Cx, surface: &mut WebSurface, key: &SiteKey, reason: String) {
        let Some(entry) = self.transports.remove(key) else { return };
        let mut active_gone = false;
        for id in &entry.tabs {
            self.unanswered(*id, SiteError::Crashed(reason.clone()));
            let Some(tab) = self.tabs.get_mut(id) else { continue };
            self.wire_to_tab.remove(&tab.wire_id);
            tab.retire_placements((self.active == Some(*id)).then_some(&mut *surface), &mut self.trace);
            tab.wire_id = 0;
            tab.video_sources.clear();
            tab.crashed = Some(reason.clone());
            tab.unresponsive_ms = None;
            tab.needs_raf = false;
            tab.compositor.in_flight_cycle = None;
            if self.active == Some(*id) { surface.compositor_mut().in_flight_cycle = None; }
            tab.deferred_retires.clear();
            tab.retry.clear();
            tab.optimistic = None;
            tab.chrome.loading = false;
            tab.hovered_url = None;
            tab.prompt = None;
            tab.prompt_wire = 0;
            tab.audio = Default::default();
            tab.capture = Default::default();
            tab.os_snapshot = None;
            tab.os_key = None;
            tab.os_gen = tab.os_gen.wrapping_add(1);
            tab.a11y_req = None;
            active_gone |= self.active == Some(*id);
        }
        if active_gone {
            cx.a11y.retire_parts(self.webview_uid.0);
        }
        log!("browser: site {} ended: {reason}", key.0);
        self.forget_parked_site(cx, key);
        Self::retire(cx, entry);
        self.changed = true;
        surface.redraw(cx);
    }
}

impl WebView {
    /// Asks tab `id`'s page without waiting; `then` runs once the answer is in (with a page that
    /// is already gone, before this returns).
    pub(crate) fn ask(&mut self, cx: &mut Cx, id: TabId, query: SiteQuery,
        then: impl FnOnce(&mut WebView, &mut Cx, Result<SiteReply, SiteError>) + 'static) {
        let Some(native) = &mut self.native else { return then(self, cx, Err(SiteError::Disconnected)) };
        native.ask(cx, &mut self.native_surface, id, query, Box::new(then));
        self.take_answers(cx);
    }

    /// Hands the answers that came with the sites' news to whoever asked.
    pub(crate) fn take_answers(&mut self, cx: &mut Cx) {
        while let Some((then, reply)) = self.native.as_mut().and_then(|native| native.answered.pop_front()) {
            then(self, cx, reply);
        }
    }
}

#[cfg(test)]
impl NativeBackend {
    /// Asks the tab's site and waits for it, as a test may.
    pub(crate) fn query_tab(&self, id: TabId, query: SiteQuery, timeout: Duration) -> Result<SiteReply, SiteError> {
        let tab = self.tabs.get(&id).ok_or(SiteError::TabNotFound(id.0))?;
        if let Some(reason) = &tab.crashed { return Err(SiteError::Crashed(reason.clone())); }
        let entry = self.transports.get(&tab.site_key).filter(|e| e.tabs.contains(&id)).ok_or(SiteError::Disconnected)?;
        entry.transport.query_sync(tab.wire_id, query, timeout)
    }

    /// The shown page's OS snapshot, waited for.
    pub(crate) fn prepare_parts_now(&mut self, cx: &mut Cx, surface: &mut WebSurface) {
        self.prepare_parts(cx, surface);
        if let Some(id) = self.active { self.settle_tab(cx, surface, id); }
    }

    /// Waits until the tab's site has run every command sent to it so far, then takes the news.
    pub(crate) fn settle_tab(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId) {
        let barrier = SiteQuery::Custom { kind: "settle".into(), payload: String::new() };
        if let Some(tab) = self.tabs.get(&id) {
            if let Some(entry) = self.transports.get(&tab.site_key) {
                let _ = entry.transport.query_sync(tab.wire_id, barrier, Duration::from_secs(10));
            }
        }
        self.drain_events(cx, surface);
    }

    /// Takes the site's news until the page has nothing in flight (or `timeout` passes).
    pub(crate) fn settle_idle(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, timeout: Duration) {
        let end = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < end {
            self.settle_tab(cx, surface, id);
            let Ok(SiteReply::A11ySettleStatus(status)) = self.query_tab(id, SiteQuery::A11ySettleStatus, timeout) else { return };
            if !status.loading && status.inflight_fetches + status.inflight_xhrs + status.inflight_subresources == 0 {
                return self.settle_tab(cx, surface, id);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Whether the user named a local file to open. Only then do tabs show local files at all, and
/// even then none of them reads another.
fn names_local_file(urls: &[String]) -> bool {
    urls.iter().any(|url| url.get(..5).is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:")))
}

/// The JavaScript heap a page may fill on MakepadOS, whose small boards have no swap to fall back
/// on: an eighth of the machine's memory, at most 1 GiB up to 16 GiB of it, and on a larger one what
/// every page may on a desktop. A machine that does not say how much it has is taken for a small one.
#[cfg(any(makepad_os, test))]
fn js_heap_limit(ram: u64) -> usize {
    let desktop = RuntimeConfig::default().max_js_heap_bytes as u64;
    let most = if ram <= 16 << 30 { desktop.min(1 << 30) } else { desktop };
    (ram / 8).clamp(256 << 20, most) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_heap_grows_with_the_machine_up_to_the_desktop_limit() {
        assert_eq!([0, 2 << 30, 4 << 30].map(js_heap_limit), [256 << 20, 256 << 20, 512 << 20]);
        assert_eq!([8 << 30, 16 << 30].map(js_heap_limit), [1 << 30; 2]);
        assert_eq!([24 << 30, 64 << 30].map(js_heap_limit), [RuntimeConfig::default().max_js_heap_bytes; 2]);
    }

    #[test]
    fn tabs_show_local_files_only_when_the_user_names_one() {
        let backend = NativeBackend::new(WidgetUid(1), false, Default::default());
        let config = backend.services().config;
        assert!(!config.allow_file_urls && !config.allow_local_network, "what the browser ships with");
        let named = |url: &str| names_local_file(&["https://home.test/file:".into(), url.into()]);
        assert!(named("file:///page.html") && named("FILE:///page.html"));
        assert!(!named("https://home.test/?file:///page.html") && !names_local_file(&[]));
    }
}
