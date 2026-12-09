#![forbid(unsafe_code)]
//! The pure-Rust page engine behind the page area. Every page runs on the thread of its site
//! (`ThreadSiteTransport`: one thread per similar-origin site, a private one per tab for opaque
//! origins); the UI thread keeps what the chrome, the surface and the tools show of each tab
//! and never waits on a page.
//!
//! Cost on the UI thread: a command is a non-blocking send. The sites' news is drained on a
//! signal or a frame, bounded per site and beat: resource uploads first, then an O(1) swap of the
//! committed frame (one copy of its display list into the surface's `Rc`). A tab switch swaps two
//! resource stores and uploads nothing. Tools ask a site with a bounded timeout; draws never ask.

use crate::gpu_permissions::{canonical_origin, Tab3d, Web3dSettings};
use crate::media_perm::{MediaPermStore, MediaPrompt, PromptChoice, RtcFlags, TabAudio, TabMedia};
use crate::tabs::{Tab, TabId};
use makepad_web_media_host::HostMediaBackend;
use makepad_web_renderer::{wt, CompositorScrollResult, FontCatalog, ScrollFallbackReason, WebSurface};
use makepad_web_runtime::{
    CacheStorageHub, IdbEngine, IdbStorageProvider, NavigationInitiator, OriginStorage, PageSession, PageStats,
    PerfFrameSample, ServiceWorkerRegistry, SharedCookieJar, SiteCommand, SiteKey, SiteQuery,
};
use makepad_widgets::*;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

#[path = "site_events.rs"]
mod site_events;
#[path = "site_link.rs"]
mod site_link;
#[path = "site_tab.rs"]
mod site_tab;
pub(crate) use site_link::{SiteEntry, Start, PAGE_TIMEOUT, TOOL_TIMEOUT};
pub(crate) use site_tab::NativeTab;
use site_tab::Optimistic;

/// The viewport a page is laid out in until the page area has been drawn once.
const FIRST_VIEWPORT: (f32, f32) = (1280.0, 770.0);

#[derive(Clone)]
pub struct ConsoleEntry { pub seq: u64, pub from_page: bool, pub level: u8, pub text: Rc<str> }

pub struct NativeBackend {
    timezone: Option<String>,
    pub(crate) perf_hud_active: bool,
    pub(crate) inspector: Option<crate::devtools::DevToolsTab>,
    pub(crate) inspector_revision: Option<(TabId, crate::devtools::DevToolsTab, u64)>,
    pub(crate) inspector_sent: Option<std::time::Instant>,
    pub(crate) webview_uid: WidgetUid,
    storage: Arc<OriginStorage>,
    idb: Arc<IdbEngine>,
    /// The profile's cookies, shared by every tab and kept on disk between runs.
    pub(crate) cookies: Arc<SharedCookieJar>,
    media_host: Arc<HostMediaBackend>,
    audio_installed: bool,
    next_eval: u64,
    pub(crate) tabs: HashMap<TabId, NativeTab>,
    /// Every site's thread and the tabs on it; a thread ends with its last tab.
    pub(crate) transports: HashMap<SiteKey, SiteEntry>,
    /// The page id each tab has on its site's thread now.
    pub(crate) wire_to_tab: HashMap<u64, TabId>,
    /// The URL each tab's page last committed, and the origin its shown favicon came from: a
    /// navigation to another origin drops the icon before the new page has one.
    pub(crate) tab_urls: HashMap<TabId, String>,
    pub(crate) favicon_origins: HashMap<TabId, String>,
    next_wire: u64,
    /// Requests whose answers come back with the sites' news, and the tab that asked.
    replies: HashMap<u64, TabId>,
    next_req: u64,
    render_cycle: u64,
    /// The last display frame's vsync time, its interval telling a 120 Hz display from 60 Hz.
    last_vsync_ns: u64,
    vsync_interval_ns: u64,
    /// The fonts every site measures with, and its generation the sites were last told.
    catalog: Option<Arc<FontCatalog>>,
    catalog_generation: u64,
    /// How long a page's turn runs before the site reports it unresponsive.
    pub(crate) unresponsive_threshold: Duration,
    /// Tests: wait for each command's turn and take its news before going on.
    #[cfg(test)]
    pub(crate) settle_each_turn: bool,
    active: Option<TabId>,
    dark: bool,
    viewport: Option<(f32, f32, f32)>,
    /// Something the chrome shows is different since [`Self::take_changed`].
    changed: bool,
    /// Only the address under the pointer changed: the hover pill, not the tabs.
    hover_changed: bool,
    /// The active page has fresh counters for the status bar.
    status_changed: bool,
    /// Which sites may use WebGL and WebGPU, and the GPU they get.
    pub(crate) web3d: Web3dSettings,
    /// Whether pages get WebAudio, and the sites granted it.
    pub(crate) web_audio: (wt::WebAudioPolicy, Arc<wt::WebAudioPermissionStore>),
    /// `BroadcastChannel` and `MessagePort` queues shared by every tab.
    hubs: (Arc<makepad_web_runtime::BroadcastHub>, Arc<makepad_web_runtime::PortHub>),
    /// The system clipboard the pages write and, with a grant, read.
    pub(crate) clipboard: Arc<crate::clipboard_bridge::BrowserClipboardBridge>,
    /// The profile's `caches` (`cache_storage/`) and service worker registrations, shared by every tab.
    sw: (Arc<CacheStorageHub>, Arc<ServiceWorkerRegistry>),
    /// Camera, microphone and WebRTC: the flags and the profile's per-site decisions.
    pub(crate) rtc: (RtcFlags, Arc<MediaPermStore>),
    /// The cameras and microphones pages reach (`None` when the flags turn capture off).
    #[cfg(feature = "rtc")]
    media_devices: Option<Arc<crate::media_devices::BrowserMediaDeviceHost>>,
    /// Last audio output list handed to `Cx::use_audio_outputs`, to skip redundant re-selections.
    last_audio_outputs: Option<Vec<makepad_widgets::makepad_platform::audio::AudioDeviceId>>,
}

/// The folder of the browser profile: `.makepad-native-browser` in the home
/// folder. Hidden (automated) runs keep no profile on disk.
pub(crate) fn default_profile_dir() -> Option<PathBuf> {
    if std::env::var_os("MAKEPAD_HIDE_WINDOWS").is_some() {
        return None;
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).filter(|h| !h.is_empty())?;
    Some(PathBuf::from(home).join(".makepad-native-browser"))
}

impl Drop for NativeBackend {
    fn drop(&mut self) {
        let _ = self.cookies.flush_if_dirty();
        let _ = self.storage.flush_if_dirty();
    }
}

impl NativeBackend {
    pub fn new(webview_uid: WidgetUid, dark: bool) -> Self {
        Self::new_with_profile_dir(webview_uid, dark, default_profile_dir())
    }

    /// A backend whose cookies persist in `profile_dir/cookies.json`; `None`
    /// keeps them in memory only.
    pub fn new_with_profile_dir(webview_uid: WidgetUid, dark: bool, profile_dir: Option<PathBuf>) -> Self {
        PageSession::set_diag_enabled(crate::launch::diag_enabled());
        let timezone = PageSession::detect_host_timezone();
        let idb = profile_dir.clone().map(IdbStorageProvider::profile).unwrap_or_else(IdbStorageProvider::memory);
        let sw = (Arc::new(profile_dir.clone().map(CacheStorageHub::profile).unwrap_or_default()),
            Arc::new(profile_dir.clone().map(ServiceWorkerRegistry::profile).unwrap_or_default()));
        sw.1.set_timezone(timezone.clone());
        let rtc = (RtcFlags::from_process(), Arc::new(MediaPermStore::load(profile_dir.as_ref().map(|d| d.join("media_permissions.json")))));
        rtc.0.origins.iter().for_each(|origin| rtc.1.preset(origin));
        let media_host = Arc::new(HostMediaBackend::new());
        #[cfg(feature = "rtc")]
        let media_devices = rtc.0.capture.then(|| crate::media_devices::BrowserMediaDeviceHost::new(
            rtc.1.clone(), Some(media_host.mixer().clone()), Arc::new(SignalToUI::set_ui_signal)));
        let cookies = match &profile_dir {
            Some(dir) => SharedCookieJar::load_or_create(dir.join("cookies.json")),
            None => SharedCookieJar::in_memory(),
        };
        let storage = match &profile_dir {
            Some(dir) => OriginStorage::load_or_create(dir.join("local_storage.json")),
            None => OriginStorage::in_memory(),
        };
        NativeBackend {
            timezone,
            perf_hud_active: false,
            inspector: None, inspector_revision: None, inspector_sent: None,
            webview_uid,
            idb: Arc::new(IdbEngine::new(idb, Default::default())),
            tabs: HashMap::new(), storage: Arc::new(storage), next_eval: 0, cookies: Arc::new(cookies),
            transports: HashMap::new(), wire_to_tab: HashMap::new(), next_wire: 0,
            tab_urls: HashMap::new(), favicon_origins: HashMap::new(),
            replies: HashMap::new(), next_req: 0, render_cycle: 0, last_vsync_ns: 0, vsync_interval_ns: 0,
            catalog: None, catalog_generation: 0,
            // The transport's own default.
            unresponsive_threshold: Duration::from_secs(3),
            #[cfg(test)]
            settle_each_turn: true,
            media_host, audio_installed: false,
            active: None,
            dark,
            web3d: Web3dSettings::from_process(),
            web_audio: crate::media_perm::web_audio_from_process(),
            viewport: None,
            changed: false,
            hover_changed: false,
            status_changed: false,
            hubs: (makepad_web_runtime::BroadcastHub::new(), makepad_web_runtime::PortHub::new()),
            clipboard: Arc::default(), sw, rtc,
            #[cfg(feature = "rtc")]
            media_devices,
            last_audio_outputs: None,
        }
    }

    /// The host behind `navigator.mediaDevices`; without one every `getUserMedia` is refused.
    fn media_device_host(&self) -> Option<Arc<dyn wt::rtc::MediaDeviceHost>> {
        #[cfg(feature = "rtc")]
        return self.media_devices.clone().map(|host| host as Arc<dyn wt::rtc::MediaDeviceHost>);
        #[cfg(not(feature = "rtc"))]
        None
    }

    /// Whether the chrome has to read the tabs again.
    pub fn has_changes(&self) -> bool {
        self.changed
    }

    pub fn take_changed(&mut self) -> bool {
        self.hover_changed = false;
        self.status_changed = false;
        std::mem::take(&mut self.changed)
    }

    pub fn has_status_change(&self) -> bool {
        self.status_changed
    }

    pub fn take_status_changed(&mut self) -> bool {
        std::mem::take(&mut self.status_changed)
    }

    /// Whether the address under the pointer changed since it was last taken.
    pub fn has_hover_change(&self) -> bool {
        self.hover_changed
    }

    pub fn take_hover_change(&mut self) -> bool {
        std::mem::take(&mut self.hover_changed)
    }

    /// Defer hover during trackpad gestures and smooth mouse-wheel coasts.
    pub fn set_scroll_gesture_active(&mut self, cx: &mut Cx, surface: &mut WebSurface, active: bool) {
        let Some(id) = self.active else { return };
        self.send_tab(cx, surface, id, |tab_id| SiteCommand::SetScrollGestureActive { tab_id, active });
    }

    /// Makes the font catalog every site measures with, before the first tab opens.
    pub fn init_fonts(&mut self, cx: &mut Cx) {
        self.catalog(cx);
    }

    /// Loads `url` in the tab, placing its page on the site's thread when it goes to another site.
    pub fn open(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, url: &str, initiator: Option<NavigationInitiator>) {
        if !self.audio_installed {
            self.media_host.install_audio_output(cx);
            self.audio_installed = true;
        }
        self.tabs.entry(id).or_insert_with(NativeTab::new).intended_url = url.to_string();
        self.forget_foreign_favicon(id, url);
        self.changed = true;
        let key = Self::site_key_for(id, url);
        if self.needs_placement(id, &key) {
            // A script's opener context stays with its own site: a page on another thread
            // starts as a browser navigation.
            self.place(cx, surface, id, key, Start::Url(url));
        } else if let Some(initiator) = initiator {
            let url = url.to_string();
            self.send_tab(cx, surface, id, |tab_id| SiteCommand::OpenFrom { tab_id, url, initiator });
        } else {
            let url = url.to_string();
            self.send_tab(cx, surface, id, |tab_id| SiteCommand::Page { tab_id, cmd: wt::PageCommand::Navigate { url } });
        }
        self.show_until_run(cx, surface, id, Some(url.to_string()), true);
    }

    /// Shows the tab as loading (or stopped) at once, until the site has run the command just sent.
    fn show_until_run(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, url: Option<String>, loading: bool) {
        let settled = self.tabs.get(&id).is_none_or(|tab| tab.crashed.is_some());
        if settled { return; }
        let fence = self.alloc_req(id);
        if let Some(tab) = self.tabs.get_mut(&id) {
            if loading && !tab.loading() {
                tab.nav_generation += 1;
                tab.hovered_url = None;
            }
            tab.optimistic = Some(Optimistic { fence, url, loading });
        }
        let query = SiteQuery::Custom { kind: "fence".into(), payload: String::new() };
        if !self.send_query(cx, surface, id, fence, query) {
            if let Some(tab) = self.tabs.get_mut(&id) { tab.optimistic = None; }
        }
    }

    pub fn command(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, command: wt::PageCommand) {
        // A navigation changes what the chrome shows even when it says little.
        self.changed |= !matches!(command, wt::PageCommand::Input(_) | wt::PageCommand::SetDarkMode(_));
        if matches!(&command, wt::PageCommand::Input(wt::WebInputEvent::MouseDown {..} | wt::WebInputEvent::MouseUp {..}
                | wt::WebInputEvent::TextInput {..} | wt::WebInputEvent::KeyDown {..} | wt::WebInputEvent::Wheel {..})) {
            self.invalidate_parts(id);
        }
        let live = self.has_live_placement(id);
        let Some(tab) = self.tabs.get(&id) else { return };
        let (crashed, unresponsive) = (tab.crashed.is_some(), tab.unresponsive_ms.is_some());
        let url = tab.url().to_string();
        let (can_back, can_forward) = (tab.chrome.can_go_back, tab.chrome.can_go_forward);
        match command {
            wt::PageCommand::Navigate { url } => self.open(cx, surface, id, &url, None),
            wt::PageCommand::LoadHtml { base_url, html } => {
                self.forget_foreign_favicon(id, &base_url);
                let key = Self::site_key_for(id, &base_url);
                if self.needs_placement(id, &key) {
                    self.place(cx, surface, id, key, Start::Html { base_url, html });
                } else {
                    if let Some(tab) = self.tabs.get_mut(&id) { tab.intended_url = base_url.clone(); }
                    self.send_tab(cx, surface, id, |tab_id| SiteCommand::Page { tab_id, cmd: wt::PageCommand::LoadHtml { base_url, html } });
                }
            }
            wt::PageCommand::Stop if unresponsive => self.terminate_site(cx, surface, id),
            // A crashed or unplaced page starts again on a fresh thread of its site.
            wt::PageCommand::Reload | wt::PageCommand::Back | wt::PageCommand::Forward if crashed || !live => {
                let key = Self::site_key_for(id, &url);
                self.place(cx, surface, id, key, Start::Url(&url));
                self.show_until_run(cx, surface, id, None, true);
            }
            cmd => {
                let loading = match cmd {
                    wt::PageCommand::Stop => Some(false),
                    wt::PageCommand::Reload => Some(true),
                    wt::PageCommand::Back if can_back => Some(true),
                    wt::PageCommand::Forward if can_forward => Some(true),
                    _ => None,
                };
                self.send_tab(cx, surface, id, |tab_id| SiteCommand::Page { tab_id, cmd });
                if let Some(loading) = loading { self.show_until_run(cx, surface, id, None, loading); }
            }
        }
    }

    /// Loads `url` over the tab's current page, adding nothing to its history.
    pub fn replace(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, url: &str) {
        self.changed = true;
        self.forget_foreign_favicon(id, url);
        let key = Self::site_key_for(id, url);
        if self.needs_placement(id, &key) {
            self.place(cx, surface, id, key, Start::Url(url));
        } else {
            let url = url.to_string();
            self.send_tab(cx, surface, id, |tab_id| SiteCommand::Replace { tab_id, url });
        }
    }

    pub fn active_hovered_url(&self) -> Option<&str> {
        self.tabs.get(&self.active?)?.hovered_url.as_deref()
    }

    pub fn frame_revision(&self, id: TabId) -> Option<u64> {
        Some(self.tabs.get(&id)?.frame_revision)
    }

    /// The last frame the tab's site committed (its scroll, viewport and size).
    pub fn latest_frame(&self, id: TabId) -> Option<&makepad_web_runtime::CommittedFrame> {
        self.tabs.get(&id)?.latest_frame.as_ref()
    }

    /// The shown tab's newest perf samples and their revision, as its frames brought them.
    pub fn active_perf(&self) -> Option<(TabId, u64, &[PerfFrameSample])> {
        let id = self.active?;
        let perf = &self.tabs.get(&id)?.perf;
        Some((id, perf.revision, perf.samples()))
    }

    pub fn cookie_count_for_host(&self, host: &str) -> usize {
        self.cookies.lock().unwrap_or_else(|e| e.into_inner()).count_for_host(host)
    }

    pub fn clear_cookies_for_host(&mut self, host: &str) -> usize {
        let count = self.cookies.lock().unwrap_or_else(|e| e.into_inner()).clear_for_host(host);
        if let Err(err) = self.cookies.flush_if_dirty() {
            log!("browser: could not persist site cookie removal: {err}");
        }
        count
    }

    /// The tab's site (canonical origin), for a page with a real one.
    pub fn tab_origin(&self, id: TabId) -> Option<String> {
        canonical_origin(self.tabs.get(&id)?.url()).filter(|o| o.starts_with("http"))
    }

    pub fn zoom(&self, id: TabId) -> Option<f32> { self.tabs.get(&id).map(|tab| tab.zoom) }

    /// Zooms the tab: it is laid out again for its new viewport and drawn scaled at once.
    pub fn set_zoom(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, zoom: f32) {
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        tab.zoom = crate::zoom::clamp(zoom);
        tab.viewport = None;
        let list = tab.make_surface_list();
        self.changed = true;
        if self.active != Some(id) { tab.display_list = list; return; }
        if let Some(list) = list { surface.set_display_list_with_gen(cx, list, tab.structure_gen(), tab.zoom); }
        if let Some(raw) = self.viewport { self.tell_viewport(cx, surface, id, raw); }
    }

    /// App exit: every site's thread ends (their sessions, captures, peer connections and workers
    /// with them), the camera and microphone close, and the cookies reach the disk.
    pub fn shutdown(&mut self, cx: &mut Cx) {
        self.active = None;
        for (_, mut tab) in self.tabs.drain() { tab.resources.clear_with_cx(cx); }
        self.wire_to_tab.clear();
        (self.tab_urls.clear(), self.favicon_origins.clear());
        self.replies.clear();
        // Signal all transports to abort active JS in parallel before joining/reaping.
        let drained: Vec<_> = self.transports.drain().map(|(_, e)| {
            e.transport.terminate();
            e
        }).collect();
        if !drained.is_empty() {
            #[cfg(test)]
            drop(drained);
            #[cfg(not(test))]
            if let Err(_err) = std::thread::Builder::new().name("site-reap".into()).spawn(move || drop(drained)) {
                // Only reached if OS cannot spawn a thread; OS will reclaim process resources on exit.
            }
        }
        #[cfg(feature = "rtc")]
        if let Some(host) = &self.media_devices { host.apply_pending_cx_ops(cx); }
        let _ = self.cookies.flush_if_dirty();
        let _ = self.storage.flush_if_dirty();
    }

    pub fn tool_snapshot(&self, id: TabId) -> Option<u64> {
        self.tabs.get(&id)?.last_tool_snapshot
    }

    pub fn remember_snapshot(&mut self, id: TabId, snapshot: u64) {
        if let Some(tab) = self.tabs.get_mut(&id) { tab.last_tool_snapshot = Some(snapshot); }
    }

    pub fn os_snapshot(&self) -> Option<&wt::WebA11ySnapshot> {
        self.tabs.get(&self.active?)?.os_snapshot.as_ref()
    }

    pub fn invalidate_parts(&mut self, id: TabId) {
        if let Some(tab) = self.tabs.get_mut(&id) {
            tab.os_snapshot = None;
            tab.os_key = None;
            tab.os_gen = tab.os_gen.wrapping_add(1);
            tab.a11y_req = None;
        }
    }

    fn os_filter() -> wt::WebA11yFilter {
        wt::WebA11yFilter { limits: wt::AiContentLimits { max_nodes: 2000, max_snapshot_bytes: 64 * 1024, ..Default::default() },
            ..Default::default() }
    }

    /// Asks the shown page for its OS accessibility snapshot; it arrives with the site's news.
    /// Safe in a draw: nothing waits.
    pub fn prepare_parts(&mut self, cx: &mut Cx, surface: &mut WebSurface) {
        let Some(id) = self.active else { return };
        let Some(tab) = self.tabs.get(&id).filter(|tab| tab.os_snapshot.is_none() && tab.a11y_req.is_none()) else { return };
        if tab.crashed.is_some() { return; }
        let os_gen = tab.os_gen;
        let req = self.alloc_req(id);
        if let Some(tab) = self.tabs.get_mut(&id) { tab.a11y_req = Some((req, os_gen)); }
        if !self.send_query(cx, surface, id, req, SiteQuery::A11ySnapshot { filter: Self::os_filter() }) {
            if let Some(tab) = self.tabs.get_mut(&id) { tab.a11y_req = None; }
        }
    }

    /// The shown page's OS snapshot now, for an action on one of its parts (an event, not a draw).
    pub fn prepare_parts_now(&mut self, cx: &mut Cx, surface: &mut WebSurface) {
        let Some(id) = self.active else { return };
        if self.tabs.get(&id).is_none_or(|tab| tab.os_snapshot.is_some()) { return; }
        let reply = self.query_tab_now(cx, surface, id, SiteQuery::A11ySnapshot { filter: Self::os_filter() }, PAGE_TIMEOUT);
        if let (Ok(makepad_web_runtime::SiteReply::A11ySnapshot(snapshot)), Some(tab)) = (reply, self.tabs.get_mut(&id)) {
            tab.a11y_req = None;
            tab.os_key = tab.latest_frame.as_ref().map(site_tab::frame_key);
            tab.os_snapshot = Some(snapshot);
        }
    }

    /// What the user did over the page.
    pub fn input(&mut self, cx: &mut Cx, surface: &mut WebSurface, input: wt::WebInputEvent) {
        if let Some(id) = self.active {
            let zoom = self.tabs.get(&id).map_or(1.0, |tab| tab.zoom);
            self.command(cx, surface, id, wt::PageCommand::Input(crate::zoom::unzoom_input(input, zoom)));
        }
    }

    /// Moves the shown page's viewport to where the surface's scroll bar was dragged.
    pub fn scroll_to(&mut self, cx: &mut Cx, surface: &mut WebSurface, x: f32, y: f32) {
        let zoom = self.active.and_then(|id| self.zoom(id)).unwrap_or(1.0);
        self.scroll_page_to(cx, surface, x / zoom, y / zoom);
    }

    /// Scrolls the shown page to `(x, y)` in its own CSS px (held in its scroll range, which
    /// may run negative): the compositor shows as much of it as the shown frame covers at once
    /// (`displayed_scroll`), and the site, acknowledging it in a frame, the rest.
    pub fn scroll_page_to(&mut self, cx: &mut Cx, surface: &mut WebSurface, x: f32, y: f32) {
        let Some(id) = self.active else { return };
        let zoom = self.tabs.get(&id).map_or(1.0, |tab| tab.zoom);
        let c = surface.compositor();
        let (target, view) = match c.committed.as_ref() {
            Some(f) => {
                let target = f.clamp_scroll(wt::Point::new(x, y));
                (target, f.can_shift_scroll.then(|| f.clamp_covered(target)))
            }
            None => (wt::Point::new(x, y), None),
        };
        let c = surface.compositor_mut();
        c.local_scroll = target;
        c.latest_scroll_seq += 1;
        let scroll_seq = c.latest_scroll_seq;
        let refill = view.is_some_and(|view| view != target);
        self.sync_scroll(cx, surface, id, scroll_seq, target, view, zoom);
        if refill { self.offer_render(cx, surface, id, self.last_vsync_ns); }
    }

    /// A wheel over the shown page, in surface points. The compositor scrolls the shown list
    /// by itself, in this event, when no wheel listener may cancel the wheel and no inner
    /// scroller takes it, and tells the site the new scroll; past the covered rectangle it
    /// shows what it has and asks the site for the rest; else the page takes the wheel,
    /// numbered (`pending_wheel_seq`) so wheels over inner scrollers wait for it to be taken in.
    /// O(wheel regions + fixed and sticky boxes); never waits on the site.
    pub fn wheel_scroll(&mut self, cx: &mut Cx, surface: &mut WebSurface, x: f32, y: f32, dx: f32, dy: f32) {
        let Some(id) = self.active else { return };
        let zoom = self.tabs.get(&id).map_or(1.0, |tab| tab.zoom);
        let (x, y, dx, dy) = (x / zoom, y / zoom, dx / zoom, dy / zoom);
        let sent = surface.compositor().latest_scroll_seq;
        match surface.apply_compositor_scroll(cx, x, y, dx, dy, zoom) {
            CompositorScrollResult::AsyncShifted { scroll_seq, target, needs_refill } => {
                self.invalidate_parts(id);
                self.note_view_scroll(id, target);
                if scroll_seq != sent {
                    let nav_epoch = surface.compositor().current_nav_epoch;
                    self.send_tab(cx, surface, id, |tab_id| SiteCommand::SyncScroll { tab_id, nav_epoch, scroll_seq, x: target.x, y: target.y });
                }
                if needs_refill { self.offer_render(cx, surface, id, self.last_vsync_ns); }
            }
            CompositorScrollResult::FallbackToSite { reason: ScrollFallbackReason::OutsideOverscan { target, .. } } => {
                self.invalidate_parts(id);
                self.scroll_page_to(cx, surface, target.x, target.y);
            }
            CompositorScrollResult::FallbackToSite { .. } => {
                self.invalidate_parts(id);
                let c = surface.compositor_mut();
                c.pending_wheel_seq += 1;
                let wheel_seq = c.pending_wheel_seq;
                self.send_tab(cx, surface, id, |tab_id| SiteCommand::Wheel { tab_id, wheel_seq, x, y, dx, dy });
            }
        }
    }

    /// Shows the shown page at `view` (CSS px, when its frame can be shifted; the compositor's
    /// `displayed_scroll` follows) and tells its site to scroll its document to `target` as
    /// `scroll_seq`.
    fn sync_scroll(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, scroll_seq: u64, target: wt::Point, view: Option<wt::Point>, zoom: f32) {
        if let Some(view) = view.filter(|&view| surface.shift_active_display_list(cx, view, zoom)) {
            self.note_view_scroll(id, view);
        }
        let nav_epoch = surface.compositor().current_nav_epoch;
        self.send_tab(cx, surface, id, |tab_id| SiteCommand::SyncScroll { tab_id, nav_epoch, scroll_seq, x: target.x, y: target.y });
    }

    /// The scroll the shown list has now, for what is drawn over it (find matches, tools).
    fn note_view_scroll(&mut self, id: TabId, view: wt::Point) {
        if let Some(frame) = self.tabs.get_mut(&id).and_then(|tab| tab.latest_frame.as_mut()) {
            frame.scroll_offset = view;
        }
    }

    /// Whether the shown page wants a display frame (its animation frame or a scroll).
    pub fn has_pending_raf(&self) -> bool {
        self.active.and_then(|id| self.tabs.get(&id)).is_some_and(|tab| tab.needs_raf)
    }

    pub fn console(&self, id: TabId) -> Option<(u64, &VecDeque<ConsoleEntry>)> {
        self.tabs.get(&id).map(|t| (t.log_revision, &t.log))
    }
    pub fn clear_console(&mut self, id: TabId) {
        if let Some(t) = self.tabs.get_mut(&id) { t.log.clear(); t.log_revision += 1; self.changed = true; }
    }
    pub fn eval_js(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, source: String) {
        let Some(t) = self.tabs.get_mut(&id) else { return };
        t.append_log(false, 4, format!("› {source}"));
        self.next_eval += 1;
        self.command(cx, surface, id, wt::PageCommand::EvalJs { id: self.next_eval, source });
    }

    pub(crate) fn perf_monitoring_active(&self) -> bool {
        self.inspector == Some(crate::devtools::DevToolsTab::Performance) || self.perf_hud_active
    }

    /// Tells the shown page's site whether its frames carry perf samples.
    pub(crate) fn sync_perf_monitoring(&mut self) {
        let enabled = self.perf_monitoring_active();
        let Some(tab) = self.active.and_then(|id| self.tabs.get_mut(&id)) else { return };
        if !enabled && !tab.perf.recording { tab.upload_us = 0; }
        if let Some(entry) = self.transports.get(&tab.site_key).filter(|_| tab.wire_id != 0) {
            let _ = entry.transport.send(SiteCommand::SetPerfMonitoring { tab_id: tab.wire_id, enabled });
        }
    }

    /// Shows the tab: its pictures, frame and cursor move into the surface.
    pub fn show(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: Option<TabId>) {
        let id = id.filter(|id| self.tabs.contains_key(id));
        if id == self.active {
            return;
        }
        // The one surface paints every tab, and a static page paints once: without this the
        // layer textures of the tab left behind stay until some later paint trims them.
        surface.release_layers(cx);
        let old_id = self.active.take();
        if let Some(old) = old_id.and_then(|old| self.tabs.get_mut(&old)) {
            old.upload_us = 0;
            // The tab takes its list back (the surface held the only one) and its compositor,
            // with any render cycle still out: the site answers it, hidden or not.
            old.display_list = surface.display_list().cloned();
            std::mem::swap(surface.compositor_mut(), &mut old.compositor);
            std::mem::swap(surface.resources(), &mut old.resources);
        }
        cx.a11y.retire_parts(self.webview_uid.0);
        self.active = id;
        self.changed = true;
        if let Some(old_id) = old_id {
            self.command(cx, surface, old_id, wt::PageCommand::Input(wt::WebInputEvent::MouseLeave));
            self.send_tab(cx, surface, old_id, |tab_id| SiteCommand::SetVisible { tab_id, visible: false });
            self.send_tab(cx, surface, old_id, |tab_id| SiteCommand::SetPerfMonitoring { tab_id, enabled: false });
        }
        let monitoring = self.perf_monitoring_active();
        let Some(tab) = id.and_then(|id| self.tabs.get_mut(&id)) else {
            surface.clear_display_list(cx);
            *surface.compositor_mut() = Default::default();
            surface.set_cursor(wt::CursorKind::Default);
            return;
        };
        std::mem::swap(surface.resources(), &mut tab.resources);
        std::mem::swap(surface.compositor_mut(), &mut tab.compositor);
        surface.set_cursor(tab.cursor);
        match tab.display_list.take() {
            Some(list) => surface.set_display_list_with_gen(cx, list, tab.structure_gen(), tab.zoom),
            None => surface.clear_display_list(cx),
        }
        if let Some(new_id) = id {
            self.send_tab(cx, surface, new_id, |tab_id| SiteCommand::SetVisible { tab_id, visible: true });
            self.send_tab(cx, surface, new_id, |tab_id| SiteCommand::SetPerfMonitoring { tab_id, enabled: monitoring });
        }
    }

    /// Closes the tab's page; its site's thread ends with its last tab, off the UI thread.
    pub fn close(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId) {
        if self.active == Some(id) {
            self.show(cx, surface, None);
        }
        self.unplace(cx, id);
        if let Some(mut tab) = self.tabs.remove(&id) {
            tab.resources.clear_with_cx(cx);
        }
        (self.tab_urls.remove(&id), self.favicon_origins.remove(&id));
        self.replies.retain(|_, tab| *tab != id);
    }

    /// Tells the shown page the size of the page area, before it is drawn.
    pub fn sync_viewport(&mut self, cx: &mut Cx, surface: &mut WebSurface, size: Vec2d, dpi: f64) {
        let viewport = (size.x as f32, size.y as f32, dpi as f32);
        self.viewport = Some(viewport);
        let Some(id) = self.active else { return };
        self.tell_viewport(cx, surface, id, viewport);
    }

    /// The tab's page is told the area of `raw` (points, density), divided by its zoom.
    fn tell_viewport(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, raw: (f32, f32, f32)) {
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        let viewport = crate::zoom::page_viewport(raw, tab.zoom);
        if tab.viewport == Some(viewport) {
            return;
        }
        tab.viewport = Some(viewport);
        let (width, height, dpi) = viewport;
        self.send_tab(cx, surface, id, |tab_id| SiteCommand::Resize { tab_id, width, height, dpi });
    }

    pub fn set_dark(&mut self, cx: &mut Cx, surface: &mut WebSurface, dark: bool) {
        self.dark = dark;
        let ids: Vec<TabId> = self.tabs.keys().copied().collect();
        for id in ids {
            self.command(cx, surface, id, wt::PageCommand::SetDarkMode(dark));
        }
    }

    /// Copies what the chrome shows of the tab into the model; an unresponsive page counts as
    /// loading, so Stop is there to end it.
    pub fn sync_tab(&self, model: &mut Tab, pages: &crate::chrome::ProfilePages) {
        let Some(tab) = self.tabs.get(&model.id) else { return };
        model.set_url(tab.url(), pages);
        model.title = tab.chrome.title.clone();
        model.loading = tab.loading() || tab.unresponsive_ms.is_some();
        model.nav_generation = tab.nav_generation;
        model.can_go_back = tab.chrome.can_go_back;
        model.can_go_forward = tab.chrome.can_go_forward;
        model.capture = tab.capture;
        model.muted = tab.muted;
        model.favicon = tab.favicon.clone();
        model.speaker = self.tab_audio(tab).speaker();
    }

    /// What the status bar says about the tab's site when it is unresponsive or gone.
    pub fn site_status(&self, id: TabId) -> Option<String> {
        self.tabs.get(&id)?.site_status()
    }

    fn tab_audio(&self, tab: &NativeTab) -> TabAudio {
        let (policy, store) = (self.web_audio.0, &self.web_audio.1);
        let url = tab.url();
        let allowed = canonical_origin(url).is_some_and(|origin| store.is_allowed(policy, &origin));
        // Without the engine there is no WebAudio to switch; mute still silences media elements.
        let policy = if cfg!(feature = "audio") { policy } else { wt::WebAudioPolicy::Disabled };
        TabAudio::new(policy, allowed, url, tab.muted).with_activity(tab.audio)
    }

    /// The tab's camera / microphone use, waiting prompt and sound, for the chrome.
    pub fn media_status(&self, id: TabId) -> Option<TabMedia> {
        let tab = self.tabs.get(&id)?;
        let origin = canonical_origin(tab.url());
        let reset_site = origin.filter(|o| self.rtc.1.has_any(o)).map(|o| crate::media_perm::host(&o).to_string());
        Some(TabMedia { capture: tab.capture, prompt: tab.prompt.as_ref().map(MediaPrompt::view), audio: self.tab_audio(tab), reset_site })
    }

    /// The person's answer to the tab's camera / microphone prompt, for every request it shows.
    pub fn respond_media_permission(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, choice: PromptChoice) {
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        let Some(prompt) = tab.prompt.take() else { return };
        let prompt_wire = std::mem::take(&mut tab.prompt_wire);
        // Only apply the decision if the tab is still on the same placement and origin as the prompt.
        let same_doc = tab.wire_id != 0 && tab.wire_id == prompt_wire
            && canonical_origin(tab.url()).as_deref() == Some(prompt.origin.as_str());
        if same_doc {
            prompt.decisions(choice).into_iter().for_each(|decision| self.command(cx, surface, id, decision));
        }
        if choice == PromptChoice::Dismiss {
            // Esc refuses these requests and remembers nothing: the next one asks again.
            self.rtc.1.forget_denied(&prompt.origin, prompt.audio, prompt.video);
        }
        self.changed = true;
    }

    /// Stop & revoke: the tab's capture ends at once (the camera light goes off) and its site's
    /// camera and microphone go back to Ask, so its next request asks again.
    pub fn revoke_media_capture(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId) {
        self.revoke_capture_to_ask(cx, surface, id, true, true);
    }

    /// Ends the tab's camera and/or microphone capture at once and sets those kinds back to Ask:
    /// the runtime's revoke records a block, which the browser's "stop" never means.
    pub fn revoke_capture_to_ask(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, camera: bool, mic: bool) {
        self.command(cx, surface, id, wt::PageCommand::RevokeMediaCapture { camera, mic });
        if let Some(origin) = self.tabs.get(&id).and_then(|tab| canonical_origin(tab.url())) {
            if camera { self.rtc.1.reset(&origin, wt::rtc::MediaDeviceKind::VideoInput); }
            if mic { self.rtc.1.reset(&origin, wt::rtc::MediaDeviceKind::AudioInput); }
        }
        self.changed = true;
        #[cfg(feature = "rtc")]
        if let Some(host) = self.media_devices.clone() { host.apply_pending_cx_ops(cx); }
    }

    pub(crate) fn mark_changed(&mut self) { self.changed = true; }

    /// Forgets the tab's site's camera and microphone decisions (the ⋮ menu's reset).
    pub fn reset_site_media(&mut self, id: TabId) {
        if let Some(origin) = self.tabs.get(&id).and_then(|tab| canonical_origin(tab.url())) {
            self.rtc.1.revoke_origin(&origin);
            self.changed = true;
        }
    }

    /// The OS cameras or microphones changed: pages with a grant hear `devicechange`.
    #[cfg(feature = "rtc")]
    pub fn broadcast_devices_changed(&mut self, cx: &mut Cx, surface: &mut WebSurface) {
        let ids: Vec<TabId> = self.tabs.keys().copied().collect();
        ids.into_iter().for_each(|id| self.command(cx, surface, id, wt::PageCommand::MediaDevicesChanged));
    }

    /// Device lists, OS permission answers and the capture handles' queued ops, on the UI thread.
    pub fn media_event(&mut self, cx: &mut Cx, surface: &mut WebSurface, event: &Event) {
        if let Event::AudioDevices(ev) = event {
            select_audio_output_devices(cx, ev, &mut self.last_audio_outputs);
        }
        #[cfg(feature = "rtc")]
        if let Some(host) = self.media_devices.clone() {
            let changed = match event {
                Event::VideoInputs(ev) => host.on_video_inputs(ev),
                Event::AudioDevices(ev) => host.on_audio_devices(ev),
                Event::PermissionResult(result) => { host.on_permission(result); false }
                Event::Signal => false,
                _ => return,
            };
            host.apply_pending_cx_ops(cx);
            if changed { self.broadcast_devices_changed(cx, surface); }
        }
        #[cfg(not(feature = "rtc"))]
        let _ = (cx, surface, event);
    }

    /// Turns WebAudio on or off for the tab's site and reloads it (its live contexts end).
    pub fn toggle_web_audio(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId) {
        let Some(audio) = self.tabs.get(&id).map(|tab| self.tab_audio(tab)).filter(|a| a.toggleable) else { return };
        if audio.web_audio { self.web_audio.1.revoke_origin(&audio.origin) } else { self.web_audio.1.allow_origin(audio.origin) }
        self.command(cx, surface, id, wt::PageCommand::Reload);
    }

    /// Mutes the tab or unmutes it: its media elements and `AudioContext`s, across navigations.
    pub fn toggle_tab_mute(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId) {
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        let muted = { tab.muted = !tab.muted; tab.muted };
        self.command(cx, surface, id, wt::PageCommand::SetMuted(muted));
    }

    /// The address under the pointer and the page's numbers.
    pub fn status(&self, id: TabId) -> Option<(Option<Rc<str>>, PageStats)> {
        self.tabs.get(&id).map(|tab| (tab.hovered_url.clone(), tab.stats))
    }

    /// What the tab's document did with 3D graphics, for the omnibox pill.
    pub fn web3d_status(&self, id: TabId) -> Option<Tab3d> {
        self.tabs.get(&id).map(|tab| tab.web3d.clone()).filter(|state| state.pill().is_some())
    }

    /// Turns 3D on for the tab's site, or off (its live contexts end at once), and reloads the tab.
    pub fn toggle_web_3d(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId) {
        let Some(origin) = self.tabs.get(&id).filter(|tab| tab.web3d.can_toggle()).map(|tab| tab.web3d.origin.clone()) else { return };
        self.web3d.toggle(&origin);
        self.command(cx, surface, id, wt::PageCommand::Reload);
    }

    /// The `chrome://gpu` page.
    pub fn gpu_status_url(&self, background: &str, foreground: &str) -> String {
        self.web3d.status_page_url(background, foreground)
    }

    /// The answer to a page's clipboard read; whether one of the pages asked for it. The page's
    /// site takes it up on its own next turn.
    pub fn deliver_clipboard_read(&mut self, event: &makepad_widgets::makepad_platform::clipboard_read::ClipboardEvent) -> bool { self.clipboard.deliver(event) }
}

trait AudioOutputSink {
    fn use_audio_outputs(&mut self, devices: &[makepad_widgets::makepad_platform::audio::AudioDeviceId]);
}

impl AudioOutputSink for Cx {
    fn use_audio_outputs(&mut self, devices: &[makepad_widgets::makepad_platform::audio::AudioDeviceId]) {
        CxMediaApi::use_audio_outputs(self, devices);
    }
}

fn select_audio_output_devices(
    out: &mut impl AudioOutputSink,
    ev: &makepad_widgets::makepad_platform::audio::AudioDevicesEvent,
    last: &mut Option<Vec<makepad_widgets::makepad_platform::audio::AudioDeviceId>>,
) {
    let devices = ev.default_output();
    if (last.is_none() && devices.is_empty()) || last.as_ref() == Some(&devices) {
        return;
    }
    out.use_audio_outputs(&devices);
    *last = Some(devices);
}

#[cfg(test)]
mod audio_output_tests {
    use super::*;
    use makepad_widgets::makepad_platform::audio::{AudioDeviceDesc, AudioDeviceId, AudioDeviceType, AudioDevicesEvent};

    struct RecordedOutputs(Vec<Vec<AudioDeviceId>>);

    impl AudioOutputSink for RecordedOutputs {
        fn use_audio_outputs(&mut self, devices: &[AudioDeviceId]) {
            self.0.push(devices.to_vec());
        }
    }

    #[test]
    fn audio_devices_selects_default_output_and_webaudio_starts_allowed() {
        let default_out = AudioDeviceId(live_id!(default_spk));
        let desc = |device_id, device_type, is_default| AudioDeviceDesc {
            device_id, device_type, is_default, has_failed: false, channel_count: 2, name: "dev".into(),
        };
        let ev = AudioDevicesEvent {
            descs: vec![
                desc(AudioDeviceId(live_id!(mic)), AudioDeviceType::Input, true),
                desc(AudioDeviceId(live_id!(other_spk)), AudioDeviceType::Output, false),
                desc(default_out, AudioDeviceType::Output, true),
            ],
        };
        let mut sink = RecordedOutputs(Vec::new());
        let mut last = None;
        select_audio_output_devices(&mut sink, &AudioDevicesEvent { descs: vec![] }, &mut last);
        select_audio_output_devices(&mut sink, &ev, &mut last);
        select_audio_output_devices(&mut sink, &ev, &mut last);
        select_audio_output_devices(&mut sink, &AudioDevicesEvent { descs: vec![] }, &mut last);
        assert_eq!(sink.0, vec![vec![default_out], vec![]]);

        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        let app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
        app.with_webview(&mut cx, |cx, view| {
            let mut native = NativeBackend::new_with_profile_dir(view.widget_uid(), false, None);
            assert_eq!(native.web_audio.0, wt::WebAudioPolicy::PromptPerOrigin);
            assert!(native.web_audio.1.default_allow());
            assert!(native.web_audio.1.is_allowed(native.web_audio.0, "https://a.test"));
            native.media_event(cx, &mut view.native_surface, &Event::AudioDevices(ev));
        }).unwrap();
    }
}

#[cfg(test)]
#[path = "native_backend_tests.rs"]
mod tests;
#[cfg(test)]
#[path = "site_transport_tests.rs"]
mod site_transport_tests;
