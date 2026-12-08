#![forbid(unsafe_code)]
//! The pure-Rust page engine behind the page area: one `PageSession` per tab,
//! each with its own fetch worker, all shown through one `WebSurface`.
//!
//! Cost on the UI thread: a command or a worker's answer runs only the style,
//! layout and paint it dirtied, for that tab. A scroll builds the display list
//! again and nothing else. A tab switch swaps two resource stores and uploads
//! nothing. Fetching and picture decoding stay on the workers, which signal
//! the UI when they have an answer.

use crate::gpu_permissions::{canonical_origin, Tab3d, Web3dSettings};
use crate::media_perm::{AudioActivity, MediaPermStore, MediaPrompt, PromptChoice, RtcFlags, TabAudio, TabMedia};
use crate::tabs::{Tab, TabId};
use crate::webview::WebViewAction;
use makepad_web_media_host::HostMediaBackend;
use makepad_web_renderer::{wt, WebFonts, WebResourceStore, WebSurface};
use makepad_web_runtime::{
    CacheStorageHub, IdbEngine, IdbStorageProvider, NavigationInitiator, ServiceWorkerRegistry, OriginStorage, PageSession, PageStats, ResourceOp, RuntimeConfig, RuntimeEvent, SharedCookieJar, WakeFn,
};
use makepad_widgets::*;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::Duration;
use std::rc::Rc;
use std::sync::Arc;

/// The viewport a page is laid out in until the page area has been drawn once.
const FIRST_VIEWPORT: (f32, f32) = (1280.0, 770.0);

#[derive(Clone)]
pub struct ConsoleEntry { pub seq: u64, pub from_page: bool, pub level: u8, pub text: Rc<str> }

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct SessionChromeSnapshot {
    url: String,
    title: String,
    loading: bool,
    can_go_back: bool,
    can_go_forward: bool,
}

pub(crate) struct NativeTab {
    frame_revision: u64,
    pub(crate) upload_us: u32,
    log: VecDeque<ConsoleEntry>,
    log_revision: u64,
    pub(crate) session: PageSession,
    os_snapshot: Option<wt::WebA11ySnapshot>,
    published_document: Option<u64>,
    last_tool_snapshot: Option<u64>,
    display_list: Option<Rc<wt::DisplayList>>,
    /// This tab's pictures and fonts. While the tab is shown they live in the surface.
    resources: WebResourceStore,
    cursor: wt::CursorKind,
    hovered_url: Option<Rc<str>>,
    stats: PageStats,
    /// The size and density the session was last told.
    viewport: Option<(f32, f32, f32)>,
    /// Last session state pushed to chrome so any loading/URL/history transition is noticed immediately.
    chrome: SessionChromeSnapshot,
    nav_generation: u64,
    history_visit_pending: bool,
    /// What this document did with 3D graphics.
    web3d: Tab3d,
    /// The page's live camera / microphone capture, its waiting prompt, and the tab's mute.
    capture: wt::rtc::ActiveCaptureState,
    prompt: Option<MediaPrompt>,
    muted: bool,
    /// What the page does with sound now (the runtime's audio signals).
    audio: AudioActivity,
    /// The page zoom (`crate::zoom`), kept across navigations.
    zoom: f32,
}

impl NativeTab {
    /// The display list as the surface draws it: scaled when the tab is zoomed.
    fn surface_list(&self) -> Option<Rc<wt::DisplayList>> {
        let list = self.display_list.as_ref()?;
        Some(if crate::zoom::is_default(self.zoom) { list.clone() } else { Rc::new(crate::zoom::zoomed_list(list, self.zoom)) })
    }

    fn append_log(&mut self, from_page: bool, level: u8, text: String) {
        if self.log.len() == 500 { self.log.pop_front(); }
        self.log.push_back(ConsoleEntry { from_page, seq: self.log_revision + 1, level, text: text.into() });
        self.log_revision += 1;
    }

    fn sync_snapshot(&mut self, loading_started_in_events: bool) -> bool {
        let next = SessionChromeSnapshot {
            url: self.session.url().to_string(),
            title: self.session.title().to_string(),
            loading: self.session.is_loading(),
            can_go_back: self.session.can_go_back(),
            can_go_forward: self.session.can_go_forward(),
        };
        if next == self.chrome {
            return false;
        }
        if next.loading && !self.chrome.loading && !loading_started_in_events {
            self.nav_generation += 1;
            self.hovered_url = None;
        }
        self.chrome = next;
        true
    }
}

pub struct NativeBackend {
    timezone: Option<String>,
    pub(crate) inspector: Option<crate::devtools::DevToolsTab>,
    pub(crate) inspector_revision: Option<(TabId, crate::devtools::DevToolsTab, u64, u64, u64)>,
    pub(crate) webview_uid: WidgetUid,
    storage: Arc<OriginStorage>,
    idb: Arc<IdbEngine>,
    /// The profile's cookies, shared by every tab and kept on disk between runs.
    pub(crate) cookies: Arc<SharedCookieJar>,
    media_host: Arc<HostMediaBackend>,
    audio_installed: bool,
    next_eval: u64,
    pub(crate) tabs: HashMap<TabId, NativeTab>,
    active: Option<TabId>,
    last_font_generation: u64,
    wake: WakeFn,
    dark: bool,
    viewport: Option<(f32, f32, f32)>,
    /// Something the chrome shows is different since [`Self::take_changed`].
    changed: bool,
    /// Only the address under the pointer changed: the hover pill, not the tabs.
    hover_changed: bool,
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
        let cookies = match profile_dir {
            Some(dir) => SharedCookieJar::load_or_create(dir.join("cookies.json")),
            None => SharedCookieJar::in_memory(),
        };
        NativeBackend {
            timezone,
            inspector: None, inspector_revision: None,
            webview_uid,
            idb: Arc::new(IdbEngine::new(idb, Default::default())),
            tabs: HashMap::new(), storage: Arc::default(), next_eval: 0, cookies: Arc::new(cookies),
            media_host, audio_installed: false,
            active: None,
            last_font_generation: 0,
            wake: Arc::new(|| SignalToUI::set_ui_signal()),
            dark,
            web3d: Web3dSettings::from_process(),
            web_audio: crate::media_perm::web_audio_from_process(),
            viewport: None,
            changed: false,
            hover_changed: false,
            hubs: (makepad_web_runtime::BroadcastHub::new(), makepad_web_runtime::PortHub::new()),
            clipboard: Arc::default(), sw, rtc,
            #[cfg(feature = "rtc")]
            media_devices,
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
        std::mem::take(&mut self.changed)
    }

    /// Whether the address under the pointer changed since it was last taken.
    pub fn has_hover_change(&self) -> bool {
        self.hover_changed
    }

    pub fn take_hover_change(&mut self) -> bool {
        std::mem::take(&mut self.hover_changed)
    }

    /// A trackpad scroll gesture on the shown page starts or ends: the page holds
    /// its `:hover` until the end.
    pub fn set_scroll_gesture_active(&mut self, cx: &mut Cx, surface: &mut WebSurface, active: bool) {
        let Some(id) = self.active else { return };
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        let events = tab.session.set_scroll_gesture_active(active, &mut surface.text_measurer(cx));
        self.apply(cx, surface, id, events);
    }

    /// Record the current system font generation before opening tabs so the first
    /// draw does not needlessly invalidate fonts that were already loaded.
    pub fn sync_font_generation(&mut self, cx: &mut Cx) {
        self.last_font_generation = WebFonts::generation(cx);
    }

    /// Loads `url` in the tab, giving it a session if it has none.
    pub fn open(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, url: &str, initiator: Option<NavigationInitiator>) {
        if !self.audio_installed {
            self.media_host.install_audio_output(cx);
            self.audio_installed = true;
        }
        if !self.tabs.contains_key(&id) {
            let config = RuntimeConfig {
                allow_file_urls: true, shared_storage: Some(self.storage.clone()),
                shared_idb: self.idb.clone(),
                shared_cache_storage: self.sw.0.clone(), shared_sw_registry: self.sw.1.clone(),
                shared_cookies: Some(self.cookies.clone()),
                broadcast_hub: Some(self.hubs.0.clone()), port_hub: Some(self.hubs.1.clone()),
                wake: Some(self.wake.clone()),
                random_bytes: makepad_platform::makepad_network::os_random,
                media_backend: Some(self.media_host.clone()),
                max_js_heap_bytes: 256 << 20,
                web_gpu_policy: self.web3d.policy,
                web_3d_permissions: Some(self.web3d.store.clone()),
                gpu_backend: self.web3d.backend.clone(),
                web_audio_policy: self.web_audio.0, web_audio_permissions: Some(self.web_audio.1.clone()),
                clipboard_host: Some(self.clipboard.clone()), clipboard_read_policy: wt::ClipboardReadPolicy::PromptPerOrigin,
                media_device_policy: wt::rtc::MediaDevicePolicy::DenyByDefault,
                media_device_host: self.media_device_host(), rtc_config: self.rtc.0.rtc_config(),
                ..RuntimeConfig::default()
            };
            let known_viewport = self.viewport;
            let (width, height) = known_viewport.map_or(FIRST_VIEWPORT, |v| (v.0, v.1));
            let mut session = PageSession::new(wt::Size::new(width, height), config);
            session.set_timezone(self.timezone.clone());
            self.tabs.insert(
                id,
                NativeTab {
                    frame_revision: 0, upload_us: 0,
                    log: VecDeque::new(), log_revision: 0,
                    session,
                    os_snapshot: None, published_document: None, last_tool_snapshot: None,
                    display_list: None,
                    resources: WebResourceStore::new(),
                    cursor: wt::CursorKind::Default,
                    hovered_url: None,
                    stats: PageStats::default(),
                    viewport: known_viewport,
                    chrome: SessionChromeSnapshot::default(),
                    nav_generation: 0,
                    history_visit_pending: false,
                    web3d: Tab3d::default(),
                    capture: Default::default(), prompt: None, muted: false,
                    audio: AudioActivity::default(), zoom: 1.0,
                },
            );
            self.command(cx, surface, id, wt::PageCommand::SetDarkMode(self.dark));
            if let Some((w, h, dpi)) = known_viewport {
                if (dpi - 1.0).abs() > f32::EPSILON {
                    self.command(cx, surface, id, wt::PageCommand::Input(wt::WebInputEvent::Resize { width: w, height: h, dpi }));
                }
            }
        }
        if let Some(initiator) = initiator {
            self.changed = true;
            self.run_in_tab(cx, surface, id, |session, measurer| session.open_from(url, initiator, measurer));
        } else {
            self.command(cx, surface, id, wt::PageCommand::Navigate { url: url.to_string() });
        }
    }

    pub fn command(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, command: wt::PageCommand) {
        // A navigation changes what the chrome shows even when it says little.
        self.changed |= !matches!(command, wt::PageCommand::Input(_) | wt::PageCommand::SetDarkMode(_));
        if matches!(&command, wt::PageCommand::Input(wt::WebInputEvent::MouseDown {..} | wt::WebInputEvent::MouseUp {..}
                | wt::WebInputEvent::TextInput {..} | wt::WebInputEvent::KeyDown {..} | wt::WebInputEvent::Wheel {..})) {
            self.invalidate_parts(id);
        }
        self.run_in_tab(cx, surface, id, |session, measurer| session.handle_command(command, measurer));
    }

    /// Loads `url` over the tab's current page, adding nothing to its history.
    pub fn replace(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, url: &str) {
        self.changed = true;
        self.run_in_tab(cx, surface, id, |session, measurer| session.replace(url, measurer));
    }

    fn run_in_tab(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId,
        run: impl FnOnce(&mut PageSession, &mut dyn wt::TextMeasurer) -> Vec<RuntimeEvent>) {
        self.with_session(cx, surface, id, |session, measurer| ((), run(session, measurer)));
    }

    pub fn session(&self, id: TabId) -> Option<&PageSession> {
        self.tabs.get(&id).map(|tab| &tab.session)
    }

    pub fn active_hovered_url(&self) -> Option<&str> {
        self.tabs.get(&self.active?)?.hovered_url.as_deref()
    }

    pub fn frame_revision(&self, id: TabId) -> Option<u64> {
        Some(self.tabs.get(&id)?.frame_revision)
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
        canonical_origin(self.tabs.get(&id)?.session.url()).filter(|o| o.starts_with("http"))
    }

    pub fn zoom(&self, id: TabId) -> Option<f32> { self.tabs.get(&id).map(|tab| tab.zoom) }

    /// Zooms the tab: it is laid out again for its new viewport and drawn scaled at once.
    pub fn set_zoom(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, zoom: f32) {
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        tab.zoom = crate::zoom::clamp(zoom);
        tab.viewport = None;
        self.changed = true;
        if self.active != Some(id) { return; }
        if let Some(list) = tab.surface_list() { surface.set_display_list_with_gen(cx, list, tab.session.frame_structure_gen(), tab.zoom); }
        if let Some(raw) = self.viewport { self.tell_viewport(cx, surface, id, raw); }
    }

    /// App exit: every session ends (their captures, peer connections and workers with them),
    /// the camera and microphone close, and the cookies reach the disk.
    pub fn shutdown(&mut self, cx: &mut Cx) {
        self.active = None;
        for (_, mut tab) in self.tabs.drain() { tab.resources.clear_with_cx(cx); }
        #[cfg(feature = "rtc")]
        if let Some(host) = &self.media_devices { host.apply_pending_cx_ops(cx); }
        let _ = self.cookies.flush_if_dirty();
    }

    pub fn tool_snapshot(&self, id: TabId) -> Option<u64> {
        self.tabs.get(&id)?.last_tool_snapshot
    }

    pub fn remember_snapshot(&mut self, id: TabId, snapshot: u64) {
        if let Some(tab) = self.tabs.get_mut(&id) { tab.last_tool_snapshot = Some(snapshot); }
    }

    pub fn with_session<R>(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId,
        run: impl FnOnce(&mut PageSession, &mut dyn wt::TextMeasurer) -> (R, Vec<RuntimeEvent>)) -> Option<R> {
        let tab = self.tabs.get_mut(&id)?;
        let mut measurer = if self.active == Some(id) { surface.text_measurer(cx) }
            else { surface.text_measurer_with(cx, &tab.resources) };
        let (result, events) = run(&mut tab.session, &mut measurer);
        self.apply(cx, surface, id, events);
        Some(result)
    }

    pub fn os_snapshot(&self) -> Option<&wt::WebA11ySnapshot> {
        self.tabs.get(&self.active?)?.os_snapshot.as_ref()
    }

    pub fn invalidate_parts(&mut self, id: TabId) {
        if let Some(tab) = self.tabs.get_mut(&id) { tab.os_snapshot = None; }
    }

    pub fn prepare_parts(&mut self, cx: &mut Cx, surface: &mut WebSurface) {
        let Some(tab) = self.active.and_then(|id| self.tabs.get_mut(&id)) else { return };
        if tab.os_snapshot.is_some() { return; }
        let filter = wt::WebA11yFilter { limits: wt::AiContentLimits {
            max_nodes: 2000, max_snapshot_bytes: 64 * 1024, ..Default::default()
        }, ..Default::default() };
        let snapshot = tab.session.a11y_snapshot(&filter, &mut surface.text_measurer(cx));
        tab.published_document = Some(snapshot.doc_id);
        tab.os_snapshot = Some(snapshot);
    }

    /// What the user did over the page.
    pub fn input(&mut self, cx: &mut Cx, surface: &mut WebSurface, input: wt::WebInputEvent) {
        if let Some(id) = self.active {
            let zoom = self.tabs.get(&id).map_or(1.0, |tab| tab.zoom);
            self.command(cx, surface, id, wt::PageCommand::Input(crate::zoom::unzoom_input(input, zoom)));
        }
    }

    /// Moves the shown page's viewport to where the surface's scroll bar was
    /// dragged. Like a wheel scroll it builds the display list again and
    /// nothing else.
    pub fn scroll_to(&mut self, cx: &mut Cx, surface: &mut WebSurface, x: f32, y: f32) {
        let zoom = self.active.and_then(|id| self.zoom(id)).unwrap_or(1.0);
        self.scroll_page_to(cx, surface, x / zoom, y / zoom);
    }

    /// Scrolls the shown page to `(x, y)` in its own CSS px.
    pub fn scroll_page_to(&mut self, cx: &mut Cx, surface: &mut WebSurface, x: f32, y: f32) {
        let Some(id) = self.active else { return };
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        let mut measurer = surface.text_measurer(cx);
        let events = tab.session.scroll_viewport_to(x, y, &mut measurer);
        self.apply(cx, surface, id, events);
    }

    /// Takes the workers' answers, for every tab: those in the background load
    /// too.
    pub fn tick(&mut self, cx: &mut Cx, surface: &mut WebSurface, run_raf: bool) {
        let ids: Vec<TabId> = self.tabs.keys().copied().collect();
        for id in ids {
            let Some(tab) = self.tabs.get_mut(&id) else { continue };
            let shown = self.active == Some(id);
            let mut measurer = if shown { surface.text_measurer(cx) } else { surface.text_measurer_with(cx, &tab.resources) };
            let events = tab.session.tick(run_raf, &mut measurer);
            self.apply(cx, surface, id, events);
        }

    }

    pub fn has_pending_raf(&self) -> bool { self.tabs.values().any(|t| t.session.has_pending_raf()) }
    pub fn next_wakeup(&self) -> Option<Duration> { self.tabs.values().filter_map(|t| t.session.next_wakeup()).min() }

    pub fn console(&self, id: TabId) -> Option<(u64, &VecDeque<ConsoleEntry>)> {
        self.tabs.get(&id).map(|t| (t.log_revision,&t.log))
    }
    pub fn clear_console(&mut self, id: TabId) {
        if let Some(t) = self.tabs.get_mut(&id) { t.log.clear(); t.log_revision += 1; self.changed = true; }
    }
    pub fn eval_js(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, source: String) {
        let Some(t) = self.tabs.get_mut(&id) else { return };
        t.append_log(false, 4, format!("› {source}"));
        self.next_eval += 1;
        self.command(cx,surface,id,wt::PageCommand::EvalJs {id:self.next_eval,source});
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
            old.session.devtools_set_perf_monitoring(false);
            std::mem::swap(surface.resources(), &mut old.resources);
        }
        cx.a11y.retire_parts(self.webview_uid.0);
        self.active = id;
        self.changed = true;
        if let Some(old_id) = old_id {
            self.command(cx, surface, old_id, wt::PageCommand::Input(wt::WebInputEvent::MouseLeave));
            self.run_in_tab(cx, surface, old_id, |s, m| s.set_visibility(false, m));
        }
        let Some(tab) = id.and_then(|id| self.tabs.get_mut(&id)) else {
            surface.clear_display_list(cx);
            surface.set_cursor(wt::CursorKind::Default);
            return;
        };
        tab.session.devtools_set_perf_monitoring(self.inspector == Some(crate::devtools::DevToolsTab::Performance));
        std::mem::swap(surface.resources(), &mut tab.resources);
        surface.set_cursor(tab.cursor);
        match tab.surface_list() {
            Some(list) => surface.set_display_list_with_gen(cx, list, tab.session.frame_structure_gen(), tab.zoom),
            None => surface.clear_display_list(cx),
        }
        if let Some(new_id) = id {
            self.run_in_tab(cx, surface, new_id, |s, m| s.set_visibility(true, m));
        }
    }

    pub fn close(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId) {
        if self.active == Some(id) {
            self.show(cx, surface, None);
        }
        // The session's worker is left to finish on its own if it is busy.
        if let Some(mut tab) = self.tabs.remove(&id) {
            tab.resources.clear_with_cx(cx);
        }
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
        self.command(cx, surface, id, wt::PageCommand::Input(wt::WebInputEvent::Resize { width, height, dpi }));
    }

    /// True when the fonts text is measured with changed since the last call;
    /// every page then lays out again at its next poll.
    pub fn check_fonts(&mut self, cx: &mut Cx) -> bool {
        let generation = WebFonts::generation(cx);
        if generation == self.last_font_generation {
            return false;
        }
        self.last_font_generation = generation;
        for tab in self.tabs.values_mut() {
            tab.session.invalidate_fonts();
        }
        true
    }

    pub fn set_dark(&mut self, cx: &mut Cx, surface: &mut WebSurface, dark: bool) {
        self.dark = dark;
        let ids: Vec<TabId> = self.tabs.keys().copied().collect();
        for id in ids {
            self.command(cx, surface, id, wt::PageCommand::SetDarkMode(dark));
        }
    }

    /// Copies what the chrome shows from the tab's session into the model.
    pub fn sync_tab(&self, model: &mut Tab, pages: &crate::chrome::ProfilePages) {
        let Some(tab) = self.tabs.get(&model.id) else { return };
        let session = &tab.session;
        model.set_url(session.url(), pages);
        model.title = session.title().to_string();
        model.loading = session.is_loading();
        model.nav_generation = tab.nav_generation;
        model.can_go_back = session.can_go_back();
        model.can_go_forward = session.can_go_forward();
        model.capture = tab.capture;
        model.muted = tab.muted;
        model.speaker = self.tab_audio(tab).speaker();
    }

    fn tab_audio(&self, tab: &NativeTab) -> TabAudio {
        let (policy, store) = (self.web_audio.0, &self.web_audio.1);
        let url = tab.session.url();
        let allowed = canonical_origin(url).is_some_and(|origin| store.is_allowed(policy, &origin));
        // Without the engine there is no WebAudio to switch; mute still silences media elements.
        let policy = if cfg!(feature = "audio") { policy } else { wt::WebAudioPolicy::Disabled };
        TabAudio::new(policy, allowed, url, tab.muted).with_activity(tab.audio)
    }

    /// The tab's camera / microphone use, waiting prompt and sound, for the chrome.
    pub fn media_status(&self, id: TabId) -> Option<TabMedia> {
        let tab = self.tabs.get(&id)?;
        let origin = canonical_origin(tab.session.url());
        let reset_site = origin.filter(|o| self.rtc.1.has_any(o)).map(|o| crate::media_perm::host(&o).to_string());
        Some(TabMedia { capture: tab.capture, prompt: tab.prompt.as_ref().map(MediaPrompt::view), audio: self.tab_audio(tab), reset_site })
    }

    /// The person's answer to the tab's camera / microphone prompt, for every request it shows.
    pub fn respond_media_permission(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, choice: PromptChoice) {
        let Some(prompt) = self.tabs.get_mut(&id).and_then(|tab| tab.prompt.take()) else { return };
        prompt.decisions(choice).into_iter().for_each(|decision| self.command(cx, surface, id, decision));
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
        if let Some(origin) = self.tabs.get(&id).and_then(|tab| canonical_origin(tab.session.url())) {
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
        if let Some(origin) = self.tabs.get(&id).and_then(|tab| canonical_origin(tab.session.url())) {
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

    fn apply(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, events: Vec<RuntimeEvent>) {
        self.apply_inner(cx, surface, id, events, 0);
        self.clipboard.flush(cx);
    }

    /// The answer to a page's clipboard read; whether one of the pages asked for it.
    pub fn deliver_clipboard_read(&mut self, event: &makepad_widgets::makepad_platform::clipboard_read::ClipboardEvent) -> bool { self.clipboard.deliver(event) }

    fn apply_inner(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, events: Vec<RuntimeEvent>, depth: u8) -> bool {
        let gen_before = WebFonts::generation(cx);
        let mut fonts_changed = false;
        let mut loading_started_in_events = false;
        let shown = self.active == Some(id);
        let Some(tab) = self.tabs.get_mut(&id) else { return false };
        if tab.published_document.is_some() {
            let frame_changed = events.iter().any(|e| matches!(e, RuntimeEvent::Page(wt::PageEvent::Frame(_) | wt::PageEvent::UrlChanged(_))));
            if frame_changed || tab.os_snapshot.as_ref().is_some_and(|s| s.dom_generation != tab.session.dom().generation()) {
                let state = tab.session.a11y_page_state();
                let new_document = tab.published_document != Some(state.doc_id);
                if new_document {
                    if shown { cx.a11y.retire_parts(self.webview_uid.0); }
                    tab.published_document = None;
                }
                if new_document || tab.os_snapshot.as_ref().is_some_and(|s|
                    s.dom_generation != state.dom_generation || s.scroll != state.scroll || s.viewport != state.viewport
                    || s.focused_ref != state.active_element_ref || s.content_size != state.content_size)
                {
                    tab.os_snapshot = None;
                    if shown && cx.a11y.on { surface.redraw(cx); }
                }
            }
        }
        for event in events {
            match event {
                RuntimeEvent::Resource(op) => {
                    let redraw = shown && matches!(op,
                        ResourceOp::PutCanvasRgba { .. } | ResourceOp::PutCanvasGpu { .. } | ResourceOp::RemoveCanvas { .. }
                        | ResourceOp::PutVideoFrame { .. } | ResourceOp::RemoveVideo { .. }
                        | ResourceOp::RemoveSvg { .. });
                    if let ResourceOp::RemoveSvg { handle } = op {
                        if shown {
                            surface.remove_svg(handle);
                            surface.redraw(cx);
                        } else {
                            tab.resources.remove_svg(handle);
                        }
                        continue;
                    }
                    let upload = shown && matches!(op, ResourceOp::PutImageRgba {..} | ResourceOp::PutCanvasRgba {..}
                        | ResourceOp::PutCanvasGpu {..} | ResourceOp::PutVideoFrame {..});
                    let start = (upload && self.inspector.is_some() && (self.inspector == Some(crate::devtools::DevToolsTab::Performance)
                        || tab.session.devtools_is_perf_recording())).then(std::time::Instant::now);
                    let store = if shown { surface.resources() } else { &mut tab.resources };
                    let put = match op {
                        ResourceOp::Clear => {
                            let had_fonts = store.has_fonts();
                            store.clear_with_cx(cx);
                            fonts_changed |= had_fonts;
                            Ok(())
                        }
                        ResourceOp::PutImageRgba { handle, width, height, rgba } => {
                            store.put_image_rgba(cx, handle, width, height, &rgba)
                        }
                        ResourceOp::PutSvg { handle, source } => store.put_svg(handle, &source).map(|_| ()),
                        ResourceOp::RemoveSvg { .. } => Ok(()),
                        ResourceOp::PutCanvasRgba { handle, width, height, rgba } => {
                            store.put_rgba(cx, handle, width, height, &rgba);
                            Ok(())
                        }
                        ResourceOp::PutFont { handle, family, weight_min, weight_max, italic, unicode_ranges, sfnt_bytes } => {
                            let result = store.put_font(cx, handle.0, &family, weight_min, weight_max, italic, unicode_ranges, &sfnt_bytes);
                            fonts_changed |= result.is_ok();
                            result
                        }
                        ResourceOp::RemoveFont { handle } => {
                            fonts_changed |= store.remove_font(cx, handle.0);
                            Ok(())
                        }
                        ResourceOp::SetFontOrder { handles } => {
                            let order: Vec<_> = handles.into_iter().map(|h| h.0).collect();
                            fonts_changed |= store.set_font_order(&order);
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
                    if redraw { surface.redraw(cx); }
                    if let Err(err) = put {
                        log!("browser: a page resource could not be used: {err}");
                    }
                }
                RuntimeEvent::Page(wt::PageEvent::Frame(list)) => {
                    tab.frame_revision += 1;
                    if shown && self.inspector == Some(crate::devtools::DevToolsTab::Elements) {
                        cx.widget_action(self.webview_uid, WebViewAction::DevToolsChanged);
                    }
                    tab.display_list = Some(Rc::new(list));
                    if let Some(list) = tab.surface_list().filter(|_| shown) {
                        surface.set_display_list_with_gen(cx, list, tab.session.frame_structure_gen(), tab.zoom);
                    }
                }
                RuntimeEvent::Page(wt::PageEvent::CursorChanged(cursor)) => {
                    tab.cursor = cursor;
                    if shown {
                        surface.apply_event(cx, &wt::PageEvent::CursorChanged(cursor));
                    }
                }
                RuntimeEvent::Page(wt::PageEvent::LoadingChanged(loading)) => {
                    if loading {
                        if shown { cx.a11y.retire_parts(self.webview_uid.0); }
                        tab.os_snapshot = None;
                        loading_started_in_events = true;
                        tab.history_visit_pending = false;
                        tab.nav_generation += 1;
                        // Clear any link URL that was under the pointer when the click started a
                        // load so the status bar immediately flips to "Loading ...".
                        tab.hovered_url = None;
                        tab.web3d = Tab3d::default();
                        // The runtime dropped the old document's requests with it, and its sound.
                        tab.prompt = None;
                        tab.audio = AudioActivity::default();
                    }
                    self.changed = true;
                }
                RuntimeEvent::Page(wt::PageEvent::Web3dBlocked { origin, .. }) => { tab.web3d.note_blocked(origin); self.changed = true; }
                RuntimeEvent::Page(wt::PageEvent::Web3dActive { origin, .. }) => { tab.web3d.note_active(origin); self.changed = true; }
                RuntimeEvent::Page(wt::PageEvent::Console { level, message }) => {
                    tab.append_log(true,level,message); self.changed = true;
                }
                RuntimeEvent::Page(wt::PageEvent::EvalResult { ok, value, .. }) => {
                    tab.append_log(false,if ok { 5 } else { 3 },value); self.changed = true;
                }
                RuntimeEvent::OpenUrl { url, new_tab, initiator } => {
                    cx.widget_action(self.webview_uid, WebViewAction::OpenUrl { source: id, url, new_tab, initiator });
                }
                RuntimeEvent::NavigationStateChanged { .. } => {
                    tab.history_visit_pending = true;
                    self.changed = true;
                }
                RuntimeEvent::Page(_) => self.changed = true,
                RuntimeEvent::HoverUrlChanged(url) => {
                    tab.hovered_url = url.map(Rc::from);
                    self.hover_changed = true;
                }
                RuntimeEvent::StatsUpdated(stats) => {
                    tab.stats = stats;
                    self.changed = true;
                }
                RuntimeEvent::MediaPermissionPrompt { request_id, origin, audio, video } => {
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
                RuntimeEvent::DownloadRequested { url, filename, mime, bytes, .. } => {
                    cx.widget_action(self.webview_uid, WebViewAction::DownloadRequested {
                        url, filename, mime, bytes: Arc::new(bytes),
                    });
                }
            }
        }
        if tab.history_visit_pending && !tab.session.is_loading() {
            tab.history_visit_pending = false;
            crate::history_store::emit_visit(cx, self.webview_uid, tab.session.url(), tab.session.title());
        }
        if tab.sync_snapshot(loading_started_in_events) {
            self.changed = true;
        }
        let stats = tab.session.stats();
        let structural_changed = stats.dom_nodes != tab.stats.dom_nodes
            || stats.layout_boxes != tab.stats.layout_boxes
            || stats.js_ops != tab.stats.js_ops
            || stats.js_errors != tab.stats.js_errors
            || stats.load_ms != tab.stats.load_ms;
        if structural_changed || (stats.display_items != tab.stats.display_items && tab.stats.display_items == 0) {
            self.changed = true;
        }
        tab.stats = stats;
        if fonts_changed && depth == 0 {
            tab.session.invalidate_fonts();
            let mut measurer = if shown { surface.text_measurer(cx) } else { surface.text_measurer_with(cx, &tab.resources) };
            let reflow_events = tab.session.poll(&mut measurer);
            let nested_changed = self.apply_inner(cx, surface, id, reflow_events, 1);
            if shown { surface.redraw(cx); }
            if !nested_changed && gen_before == self.last_font_generation {
                self.last_font_generation = WebFonts::generation(cx);
            }
        }
        fonts_changed
    }
}

#[cfg(test)]
#[path = "native_backend_tests.rs"]
mod tests;
