#![forbid(unsafe_code)]
//! The pure-Rust page engine behind the page area. The UI owns the chrome,
//! surfaces and inspection tools. Each site's transport owns its pages.
//!
//! Cost on the UI thread: a command is a non-blocking send. The sites' news is drained on a
//! signal or a frame, bounded per site and beat: resource uploads first, then an O(1) swap of the
//! committed frame (one copy of its display list into the surface's `Rc`). A tab switch swaps two
//! resource stores and uploads nothing. Tools ask a site and go on; the answer comes with its
//! news (`WebView::ask`). Draws never ask.

use crate::gpu_permissions::{canonical_origin, Tab3d, Web3dSettings};
use crate::media_perm::{MediaPermStore, MediaPrompt, PromptChoice, RtcFlags, TabAudio, TabMedia};
use crate::persist::ProfileWriter;
use crate::tabs::{Tab, TabId};
use makepad_web_media_host::HostMediaBackend;
use makepad_web_net::origin::{ProfileTag, StorageNamespace};
use makepad_web_net::http_cache::ProfileNetwork;
use makepad_web_net::NetworkContext;
use makepad_web_net::storage::{self, paged};
use makepad_web_renderer::{wt, CompositorScrollResult, FontCatalog, ScrollFallbackReason, WebSurface};
#[cfg(test)]
use makepad_web_runtime::protocol_check::{ProtocolEvent, ProtocolViolation};
use makepad_web_runtime::opfs_store::{attach_profile_opfs, OpfsStore};
use makepad_web_runtime::protocol_check::TraceRecorder;
use makepad_web_runtime::site_wire::{WheelAct, WheelDispatch};
use makepad_web_runtime::{
    CacheStorageHub, IdbEngine, NavigationInitiator, OriginStorage, PageSession, PageStats,
    PerfFrameSample, ServiceWorkerRegistry, SharedCookieJar, SiteCommand, SiteError, SiteKey, SiteQuery,
    SiteReply,
};
use makepad_widgets::*;
use makepad_widgets::makepad_platform::hardware_budgets::hardware_budgets_current;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{atomic::{AtomicBool, Ordering}, Arc};
use std::time::Duration;

#[cfg(feature = "web-ai")]
#[path = "live_captions.rs"]
mod live_captions;
#[path = "bfcache_host.rs"]
mod bfcache_host;
#[path = "embedded_sites.rs"]
mod embedded_sites;
#[path = "preconnect.rs"]
pub(crate) mod preconnect;
#[path = "site_events.rs"]
mod site_events;
#[path = "site_scene.rs"]
mod site_scene;
#[path = "wheel_glide.rs"]
mod wheel_glide;
#[path = "site_link.rs"]
mod site_link;
#[path = "site_tab.rs"]
mod site_tab;
pub(crate) use makepad_web_runtime::site_wire::SiteLoad as Start;
pub(crate) use site_link::SiteEntry;
#[cfg(test)]
pub(crate) use site_link::PAGE_TIMEOUT;
use site_link::{Asked, Then};
pub(crate) use site_tab::{NativeTab, TabPerf};
use site_tab::Optimistic;

/// Used by hosts without a drawable page area.
const FALLBACK_VIEWPORT: (f32, f32, f32) = (1280.0, 770.0, 1.0);

/// `known` with the parts of a measured page area that can be one.
fn measured_viewport(known: (f32, f32, f32), size: Vec2d, dpi: f64) -> (f32, f32, f32) {
    let (width, height, dpi) = (size.x as f32, size.y as f32, dpi as f32);
    let sized = width.is_finite() && width > 0. && height.is_finite() && height > 0.;
    let (w, h) = if sized { (width, height) } else { (known.0, known.1) };
    (w, h, if dpi.is_finite() && dpi > 0. { dpi } else { known.2 })
}

/// The first document the user sees, for the startup log: its frame comes before its numbers.
#[derive(Clone, Copy, Default)]
pub(super) enum FirstFrame { #[default] Awaited, Shown { tab: TabId, at: u128 }, Logged }

/// A document being read for printing: the answer is the log entry that starts with `marker`.
struct PendingPrint { tab: TabId, wire_id: u64, marker: String }

#[derive(Clone)]
pub struct ConsoleEntry { pub seq: u64, pub from_page: bool, pub level: u8, pub text: Rc<str> }

/// A page that needs the profile (its cookies, its HTTPS-only sites), and how it was to start.
struct Held { tab: TabId, key: SiteKey, start: Start }

pub struct NativeBackend {
    pub(crate) download_sink: Option<makepad_web_runtime::DownloadSink>,
    /// While the profile is still being opened: the pages that wait for it.
    held: Option<Vec<Held>>,
    timezone: Option<String>,
    pub(crate) perf_hud_active: bool,
    pub(crate) inspector: Option<crate::devtools::DevToolsTab>,
    pub(crate) inspector_revision: Option<(TabId, crate::devtools::DevToolsTab, u64)>,
    pub(crate) inspector_sent: Option<std::time::Instant>,
    pub(crate) webview_uid: WidgetUid,
    storage: Arc<OriginStorage>,
    #[cfg(test)]
    pub(crate) create_session: fn(wt::Size, makepad_web_runtime::RuntimeConfig) -> PageSession,
    idb: Arc<IdbEngine>,
    profile_id: Arc<makepad_web_runtime::ProfileId>,
    _passkeys: makepad_web_runtime::WebAuthnRegistration,
    /// Puts the profile's changes on disk, off this thread.
    profile: Arc<ProfileWriter>,
    /// The profile's cookies, shared by every tab and kept on disk between runs.
    pub(crate) cookies: Arc<SharedCookieJar>,
    network: Option<Arc<ProfileNetwork>>,
    script_cache: Arc<makepad_web_runtime::ScriptCache>,
    media_host: Arc<HostMediaBackend>,
    #[cfg(feature = "web-ai")]
    captions: Option<live_captions::HostAiBridge>,
    audio_installed: bool,
    /// Pages ask for sound here; the output starts with the first that does.
    sound: Arc<SoundDemand>,
    /// The device list that came before the output did.
    initial_outputs: Option<makepad_widgets::makepad_platform::audio::AudioDevicesEvent>,
    pub(super) first_frame: FirstFrame,
    next_eval: u64,
    print_pending: Option<PendingPrint>,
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
    /// Requests whose answers come back with the sites' news.
    pub(crate) replies: HashMap<u64, Asked>,
    next_req: u64,
    /// Answers that are in, for [`crate::WebView::take_answers`].
    answered: VecDeque<(Then, Result<SiteReply, SiteError>)>,
    /// What the open DevTools pane has asked the shown page.
    pub(crate) panes: crate::devtools_backend::PaneAnswers,
    render_cycle: u64,
    /// The last display frame's vsync time, its interval telling a 120 Hz display from 60 Hz.
    last_vsync_ns: u64,
    /// Placement and document awaiting the latest display tick behind an outstanding cycle.
    deferred_render: Option<(u64, (u64, u64))>,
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
    /// While absent, startup placements and all later commands wait in each tab's send queue.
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
    /// Whether every site runs hot WebAssembly and JavaScript natively (Settings' JIT switch).
    pub(crate) jit_enabled: bool,
    /// The Settings card's switches as the person left them, kept with the profile.
    pub(crate) settings: crate::settings_page::SavedSettings,
    /// Profile-wide live JIT gate shared with worker and service-worker configs.
    pub(crate) jit_gate: Arc<std::sync::atomic::AtomicBool>,
    /// `BroadcastChannel` and `MessagePort` queues shared by every tab.
    popup_groups: HashMap<u64, makepad_web_runtime::BrowsingContextGroup>,
    popup_members: HashMap<TabId, u64>,
    storage_events: (std::sync::mpsc::Sender<SiteCommand>, std::sync::mpsc::Receiver<SiteCommand>),
    worker_quota: Arc<makepad_web_runtime::OriginWorkerQuota>,
    cache_budget: Arc<makepad_web_runtime::BfCacheBudget>,
    hubs: (Arc<makepad_web_runtime::BroadcastHub>, Arc<makepad_web_runtime::PortHub>),
    /// The system clipboard the pages write and, with a grant, read.
    pub(crate) clipboard: Arc<crate::clipboard_bridge::BrowserClipboardBridge>,
    /// The profile's `caches` and service worker registrations, shared by every tab.
    sw: (Arc<CacheStorageHub>, Arc<ServiceWorkerRegistry>),
    /// Camera, microphone and WebRTC: the flags and the profile's per-site decisions.
    pub(crate) rtc: (RtcFlags, Arc<MediaPermStore>),
    /// The cameras and microphones pages reach (`None` when the flags turn capture off).
    #[cfg(feature = "rtc")]
    media_devices: Option<Arc<crate::media_devices::BrowserMediaDeviceHost>>,
    /// Last audio output list handed to `Cx::use_audio_outputs`, to skip redundant re-selections.
    last_audio_outputs: Option<Vec<makepad_widgets::makepad_platform::audio::AudioDeviceId>>,
    /// Live compositor ⇄ site protocol trace recorder (active when `MAKEPAD_WEB_TRACE_CHECK=1`).
    pub(crate) trace: TraceRecorder,
    /// Pages are drawn from their scenes. `MAKEPAD_WEB_SCENES=0` selects display lists.
    pub(crate) scenes: bool,
    /// Connections opened ahead of the navigations the pointer and the address bar point at.
    preconnect: preconnect::Preconnector,
    /// Pages left for another site, kept frozen for Back and Forward.
    bfcache: bfcache_host::HostBfCache,
}

/// The folder of the browser profile: `.makepad-native-browser` in the home
/// folder. Hidden (automated) runs keep no profile on disk.
pub(crate) fn default_profile_dir() -> Option<PathBuf> {
    if crate::persist::incognito() || std::env::var_os("MAKEPAD_HIDE_WINDOWS").is_some() {
        return None;
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).filter(|h| !h.is_empty())?;
    Some(PathBuf::from(home).join(".makepad-native-browser"))
}

/// The profile's databases, opened when a page first uses one.
fn profile_idb(root: PathBuf) -> IdbEngine {
    IdbEngine::deferred(move || {
        let owner = storage::profile(&root).map_err(std::io::Error::other)?;
        let legacy = root.join("indexeddb");
        let legacy = if legacy.try_exists()? {
            Some(Arc::new(paged::StdFs::existing(legacy)?) as Arc<dyn paged::StorageFs>)
        } else { None };
        let config = paged::ProfileConfig { page_budget: owner.page_budget() };
        Ok((Arc::new(paged::StdFs::new(root.join("idb"))?), legacy, config))
    }, Default::default())
}

impl Drop for NativeBackend {
    fn drop(&mut self) {
        if self.trace.is_enabled() {
            if let Err(violation) = self.trace.check() {
                log!("browser: protocol trace check violation: {violation}");
            }
        }
    }
}

/// Open the stores as one unit. No first request can race cookie/HSTS recovery
/// or invalidate a cache entry while an older index is being restored.
pub(crate) struct NativeProfile {
    profile: Arc<ProfileWriter>,
    profile_id: Arc<makepad_web_runtime::ProfileId>,
    cookies: Arc<SharedCookieJar>,
    network: Option<Arc<ProfileNetwork>>,
    storage: Arc<OriginStorage>,
    script_cache: Arc<makepad_web_runtime::ScriptCache>,
    idb: IdbEngine,
    sw: (Arc<CacheStorageHub>, Arc<ServiceWorkerRegistry>),
    rtc: (RtcFlags, Arc<MediaPermStore>),
    timezone: Option<String>,
    settings: crate::settings_page::SavedSettings,
}

impl NativeProfile {
    pub(crate) fn open(profile: Arc<ProfileWriter>) -> Self {
        let profile_dir = profile.dir().map(Path::to_path_buf);
        let memory = bfcache_host::CacheShares::of(&hardware_budgets_current());
        memory.pages.set_default();
        PageSession::set_diag_enabled(crate::launch::diag_enabled());
        let timezone = PageSession::detect_host_timezone();
        let sw = (Arc::new(profile_dir.clone().map(CacheStorageHub::profile).unwrap_or_default()),
            Arc::new(profile_dir.clone().map(ServiceWorkerRegistry::profile).unwrap_or_default()));
        sw.1.set_timezone(timezone.clone());
        let rtc = (RtcFlags::from_process(), Arc::new(MediaPermStore::load(profile.file("media_permissions.json"))));
        let settings = crate::settings_page::SavedSettings::load(profile.file("settings.json"));
        rtc.0.origins.iter().for_each(|origin| rtc.1.preset(origin));
        let network = profile_dir.as_ref().and_then(|dir| ProfileNetwork::open(dir)
            .map_err(|e| log!("browser: profile network state unavailable: {e}")).ok());
        let cookies = network.as_ref().map(|n| n.cookies.clone()).unwrap_or_else(|| Arc::new(match &profile_dir {
            Some(dir) => SharedCookieJar::load_or_create(dir.join("cookies.json")),
            None => SharedCookieJar::in_memory(),
        }));
        let storage = match &profile_dir {
            Some(dir) => OriginStorage::profile(dir),
            None => OriginStorage::in_memory(),
        };
        let storage = Arc::new(storage);
        let saved = (cookies.clone(), storage.clone());
        let script_cache = Arc::new(makepad_web_runtime::ScriptCache::new(profile_dir.clone(), profile.wake_sender()));
        script_cache.limit_memory(memory.scripts);
        if let Some(cache) = network.clone() {
            cache.limit_cache_memory(memory.responses);
            cache.defer_cache_writes(profile.wake_sender());
            let scripts = script_cache.clone();
            cache.on_cache_clear(move |origin| scripts.clear(origin));
            let scripts = script_cache.clone();
            profile.add("script cache", move || scripts.flush().map_err(std::io::Error::other));
            profile.wake();
            let predictor = cache.clone();
            profile.add("HTTP cache", move || cache.flush_cache().map_err(std::io::Error::other));
            profile.add("net-predictor", move || predictor.flush_predictor().map_err(std::io::Error::other));
        }
        NetworkContext::of(&cookies).predictor().exclude(|page| crate::history_store::private_url(&page.as_str()));
        profile.add("cookies", move || saved.0.flush_if_dirty());
        profile.add("localStorage", move || saved.1.flush_if_dirty());
        let namespace = match &profile_dir {
            Some(dir) => StorageNamespace::Persistent(ProfileTag::from_root(dir)),
            None => StorageNamespace::transient(),
        };
        let profile_id = Arc::new(makepad_web_runtime::ProfileId(namespace));
        let opfs = attach_profile_opfs(&profile_id, profile_dir.clone().map(OpfsStore::profile).unwrap_or_else(OpfsStore::memory));
        profile.add("OPFS", move || opfs.flush_pending());
        let idb = profile_dir.map_or_else(IdbEngine::default, profile_idb);
        Self { profile, profile_id, cookies, network, storage, script_cache, idb, sw, rtc, timezone, settings }
    }
}

impl NativeBackend {
    #[cfg(test)]
    pub(crate) fn new(webview_uid: WidgetUid, dark: bool, profile: Arc<ProfileWriter>) -> Self {
        Self::from_profile(webview_uid, dark, NativeProfile::open(profile))
    }

    pub(crate) fn from_profile(webview_uid: WidgetUid, dark: bool, opened: NativeProfile) -> Self {
        let NativeProfile { profile, profile_id, cookies, network, storage, script_cache, idb, sw, rtc, timezone, settings } = opened;
        let media_host = Arc::new(HostMediaBackend::new());
        #[cfg(feature = "rtc")]
        let media_devices = Self::media_devices(&rtc, &media_host);
        let mut backend = NativeBackend {
            network, script_cache,
            download_sink: None, held: None,
            timezone,
            perf_hud_active: false,
            inspector: None, inspector_revision: None, inspector_sent: None,
            webview_uid,
            #[cfg(test)]
            create_session: PageSession::with_realm_on_demand,
            _passkeys: makepad_web_webauthn::attach_platform(&profile_id),
            profile_id,
            profile,
            idb: Arc::new(idb),
            tabs: HashMap::new(), storage, next_eval: 0, print_pending: None, cookies,
            transports: HashMap::new(), wire_to_tab: HashMap::new(), next_wire: 0,
            tab_urls: HashMap::new(), favicon_origins: HashMap::new(),
            replies: HashMap::new(), next_req: 0, answered: VecDeque::new(), panes: Default::default(),
            render_cycle: 0, last_vsync_ns: 0, deferred_render: None,
            catalog: None, catalog_generation: 0,
            // The transport's own default.
            unresponsive_threshold: Duration::from_secs(3),
            #[cfg(test)]
            settle_each_turn: true,
            sound: Arc::new(SoundDemand { host: media_host.clone(), wanted: AtomicBool::new(false) }),
            media_host, audio_installed: false, initial_outputs: None,
            #[cfg(feature = "web-ai")]
            captions: None,
            active: None,
            dark,
            web3d: Web3dSettings::from_process(),
            web_audio: crate::media_perm::web_audio_from_process(),
            jit_enabled: false,
            settings,
            jit_gate: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            viewport: Some(FALLBACK_VIEWPORT),
            first_frame: FirstFrame::default(),
            changed: false,
            hover_changed: false,
            status_changed: false,
            popup_groups: HashMap::new(), popup_members: HashMap::new(), storage_events: std::sync::mpsc::channel(),
            worker_quota: Arc::default(), cache_budget: Arc::new(makepad_web_runtime::BfCacheBudget::new(hardware_budgets_current().retained_snapshot_bytes)),
            hubs: (makepad_web_runtime::BroadcastHub::new(), makepad_web_runtime::PortHub::new()),
            clipboard: Arc::default(), sw, rtc,
            #[cfg(feature = "rtc")]
            media_devices,
            last_audio_outputs: None,
            trace: TraceRecorder::from_env(),
            scenes: std::env::var_os("MAKEPAD_WEB_SCENES").is_none_or(|v| v != "0"),
            preconnect: Default::default(),
            bfcache: Default::default(),
        };
        if backend.starts_with_jit() { backend.set_jit_enabled(true); }
        backend
    }

    /// The launch's flag, else the person's saved switch: starting with it saves nothing.
    fn starts_with_jit(&self) -> bool {
        crate::launch::js_jit_override().or(self.settings.jit).unwrap_or(crate::launch::JS_JIT_DEFAULT)
            && self.engine_switch(crate::settings_page::EngineSwitch::Jit).editable
    }

    #[cfg(feature = "rtc")]
    fn media_devices(rtc: &(RtcFlags, Arc<MediaPermStore>), media_host: &HostMediaBackend) -> Option<Arc<crate::media_devices::BrowserMediaDeviceHost>> {
        rtc.0.capture.then(|| crate::media_devices::BrowserMediaDeviceHost::new(
            rtc.1.clone(), Some(media_host.mixer().clone()), Arc::new(SignalToUI::set_ui_signal)))
    }

    /// A backend for the start page while the profile is being opened: whatever else is asked for
    /// waits for [`Self::adopt`].
    pub(crate) fn before_profile(webview_uid: WidgetUid, dark: bool) -> Self {
        let mut backend = Self::from_profile(webview_uid, dark, NativeProfile::open(Default::default()));
        backend.held = Some(Vec::new());
        backend
    }

    pub(crate) fn awaits_profile(&self) -> bool { self.held.is_some() }

    /// Takes on the opened profile and starts the pages that waited for it. The start page keeps
    /// its thread, which no other page is ever put on ([`Self::pool_key`]).
    pub(crate) fn adopt(&mut self, cx: &mut Cx, surface: &mut WebSurface, opened: NativeProfile) {
        let NativeProfile { profile, profile_id, cookies, network, storage, script_cache, idb, sw, rtc, timezone, mut settings } = opened;
        // A switch turned meanwhile is what the person wants now.
        let switched = (self.jit_enabled != self.starts_with_jit()).then_some(self.jit_enabled);
        if let Some(on) = switched { settings.set_jit(on); }
        #[cfg(feature = "rtc")]
        { self.media_devices = Self::media_devices(&rtc, &self.media_host); }
        self._passkeys = makepad_web_webauthn::attach_platform(&profile_id);
        self.idb = Arc::new(idb);
        (self.profile, self.profile_id, self.cookies, self.network) = (profile, profile_id, cookies, network);
        (self.storage, self.script_cache, self.sw, self.rtc, self.settings) = (storage, script_cache, sw, rtc, settings);
        self.set_timezone(timezone);
        let jit = switched.unwrap_or_else(|| self.starts_with_jit());
        self.set_jit_enabled(jit);
        self.changed = true;
        for Held { tab, key, start } in self.held.take().unwrap_or_default() {
            match start {
                // Again from the top: the profile may know the site as HTTPS only.
                Start::Navigate { url, initiator } => self.open(cx, surface, tab, &url, initiator),
                start => {
                    self.place(cx, surface, tab, key, start);
                    self.show_until_run(cx, surface, tab, None, true);
                }
            }
        }
    }

    /// Leaves the tab as it is, loading, until the profile is there.
    fn hold(&mut self, id: TabId, key: SiteKey, start: Start) {
        self.drop_held(id);
        let Some((held, tab)) = self.held.as_mut().zip(self.tabs.get_mut(&id)) else { return };
        let url = start.url(&tab.history);
        if !tab.loading() { tab.navigation.begin(); }
        // No answer carries fence 0.
        tab.optimistic = Some(Optimistic { fence: 0, url, loading: true });
        held.push(Held { tab: id, key, start });
        self.changed = true;
    }

    /// Forgets what the tab was to load; whether there was such a page.
    fn drop_held(&mut self, id: TabId) -> bool {
        let waited = self.held.as_mut().is_some_and(|held| held.extract_if(.., |h| h.tab == id).count() > 0);
        if let Some(tab) = self.tabs.get_mut(&id).filter(|_| waited) { tab.optimistic = None; }
        waited
    }

    fn holds(&self, id: TabId) -> bool { self.held.as_ref().is_some_and(|held| held.iter().any(|h| h.tab == id)) }

    /// The address a held tab opens has become `url`.
    pub(crate) fn readdress_held(&mut self, id: TabId, url: &str) {
        for held in self.held.iter_mut().flatten().filter(|h| h.tab == id) {
            held.start = Start::Navigate { url: url.into(), initiator: None };
        }
    }

    /// The host behind `navigator.mediaDevices`; without one every `getUserMedia` is refused.
    fn media_device_host(&self) -> Option<Arc<dyn wt::rtc::MediaDeviceHost>> {
        #[cfg(feature = "rtc")]
        return self.media_devices.clone().map(|host| Arc::new(DevicesWithSound { host, sound: self.sound.clone() }) as Arc<dyn wt::rtc::MediaDeviceHost>);
        #[cfg(not(feature = "rtc"))]
        None
    }

    /// Enables live protocol trace recording (also activated by `MAKEPAD_WEB_TRACE_CHECK=1`).
    #[cfg(test)]
    pub fn enable_trace_check(&mut self) {
        self.trace.set_enabled(true);
    }

    /// Marks `id` as quiescent at a synchronization checkpoint for invariant 6 checking.
    #[cfg(test)]
    pub fn record_quiescent(&mut self, id: TabId) {
        if self.trace.is_enabled() {
            if let Some(tab) = self.tabs.get(&id).filter(|t| t.wire_id != 0) {
                self.trace.record(ProtocolEvent::Quiescent { tab_id: tab.wire_id });
            }
        }
    }

    /// Returns the recorded protocol events collected while trace checking is enabled.
    #[cfg(test)]
    pub fn protocol_trace_events(&self) -> &[ProtocolEvent] {
        self.trace.events()
    }

    /// Checks all recorded protocol events against the six compositor ⇄ site invariants.
    #[cfg(test)]
    pub fn check_protocol_trace(&self) -> Result<(), ProtocolViolation> {
        self.trace.check()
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
        #[cfg(feature = "web-ai")]
        if self.active == Some(id) { self.set_live_captions(cx, false); }
        let upgraded = url.get(..5).filter(|s| s.eq_ignore_ascii_case("http:")).and_then(|_| {
            let parsed = makepad_web_net::Url::parse(url).ok()?;
            makepad_web_net::HstsStore::preload_upgrade(&parsed).or_else(||
                self.network.as_ref()?.hsts.upgrade_cached(&parsed, makepad_civil_time::now_secs())).map(|u| u.as_str())
        });
        let url = upgraded.as_deref().unwrap_or(url);
        self.refresh_timezone();
        if let Some(from) = &initiator {
            if from.noopener || from.opener_tab_id.is_some() {
                let group = if from.noopener { id.0 } else { from.opener_group_id.unwrap_or_default() };
                self.popup_members.insert(id, group);
            }
        }
        self.tabs.entry(id).or_insert_with(NativeTab::new).intended_url = url.to_string();
        self.forget_foreign_favicon(id, url);
        self.changed = true;
        let key = Self::site_key_for(id, url);
        if self.needs_placement(id, &key, url) {
            self.place(cx, surface, id, key, Start::Navigate { url: url.into(), initiator });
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
    pub(super) fn show_until_run(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, url: Option<String>, loading: bool) {
        if self.holds(id) { return; }
        let settled = self.tabs.get(&id).is_none_or(|tab| tab.crashed.is_some());
        if settled { return; }
        let fence = self.alloc_req(id);
        if let Some(tab) = self.tabs.get_mut(&id) {
            if loading && !tab.loading() {
                tab.navigation.begin();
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
        #[cfg(feature = "web-ai")]
        if self.active == Some(id) && matches!(command, wt::PageCommand::LoadHtml { .. } | wt::PageCommand::Back
            | wt::PageCommand::Forward | wt::PageCommand::Reload | wt::PageCommand::SetMuted(true)) {
            self.set_live_captions(cx, false);
        }
        if matches!(command, wt::PageCommand::Reload) { self.refresh_timezone(); }
        // A navigation changes what the chrome shows even when it says little.
        self.changed |= !matches!(command, wt::PageCommand::Input(_) | wt::PageCommand::SetDarkMode(_));
        if matches!(&command, wt::PageCommand::Input(wt::WebInputEvent::MouseDown {..} | wt::WebInputEvent::MouseUp {..}
                | wt::WebInputEvent::TextInput {..} | wt::WebInputEvent::KeyDown {..} | wt::WebInputEvent::Wheel {..}
                | wt::WebInputEvent::CompositionUpdate {..} | wt::WebInputEvent::CompositionEnd {..}
                | wt::WebInputEvent::Paste {..} | wt::WebInputEvent::Cut)) {
            self.invalidate_parts(id);
        }
        if matches!(command, wt::PageCommand::Stop) && self.drop_held(id) { return; }
        let live = self.has_live_placement(id);
        let Some(tab) = self.tabs.get(&id) else { return };
        let (crashed, unresponsive) = (tab.crashed.is_some(), tab.unresponsive_ms.is_some());
        let url = tab.url().to_string();
        match command {
            wt::PageCommand::Navigate { url } => self.open(cx, surface, id, &url, None),
            wt::PageCommand::LoadHtml { base_url, html } => {
                self.forget_foreign_favicon(id, &base_url);
                let key = Self::site_key_for(id, &base_url);
                if self.needs_placement(id, &key, &base_url) {
                    self.place(cx, surface, id, key, Start::Html { base_url, html });
                } else {
                    if let Some(tab) = self.tabs.get_mut(&id) { tab.intended_url = base_url.clone(); }
                    self.send_tab(cx, surface, id, |tab_id| SiteCommand::Page { tab_id, cmd: wt::PageCommand::LoadHtml { base_url, html } });
                }
            }
            wt::PageCommand::Stop if unresponsive => self.terminate_site(cx, surface, id),
            wt::PageCommand::Back | wt::PageCommand::Forward => {
                let delta = if matches!(command, wt::PageCommand::Back) { -1 } else { 1 };
                let from = tab.traversal_target.unwrap_or(tab.history.cursor());
                if let Some(index) = from.checked_add_signed(delta) {
                    let Some(dest) = tab.history.get(index) else { return };
                    let key = Self::site_key_for(id, &dest.url);
                    if self.needs_placement(id, &key, &dest.url) {
                        self.place(cx, surface, id, key, Start::Traverse(index));
                    } else {
                        self.send_tab(cx, surface, id, |tab_id| SiteCommand::TraverseTo { tab_id, index });
                    }
                    self.show_until_run(cx, surface, id, None, true);
                }
            }
            // A crashed or unplaced page starts again on a fresh thread of its site.
            wt::PageCommand::Reload if crashed || !live => {
                let key = Self::site_key_for(id, &url);
                let load = if tab.history.current().is_some_and(|e| e.url == url) {
                    Start::Traverse(tab.history.cursor())
                } else { Start::Replace(url) };
                self.place(cx, surface, id, key, load);
                self.show_until_run(cx, surface, id, None, true);
            }
            cmd => {
                let loading = match cmd {
                    wt::PageCommand::Stop => Some(false),
                    wt::PageCommand::Reload => Some(true),
                    _ => None,
                };
                self.send_tab(cx, surface, id, |tab_id| SiteCommand::Page { tab_id, cmd });
                if let Some(loading) = loading { self.show_until_run(cx, surface, id, None, loading); }
            }
        }
    }

    /// Loads `url` over the tab's current page, adding nothing to its history.
    pub fn replace(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, url: &str) {
        #[cfg(feature = "web-ai")]
        if self.active == Some(id) { self.set_live_captions(cx, false); }
        self.changed = true;
        self.refresh_timezone();
        self.forget_foreign_favicon(id, url);
        let key = Self::site_key_for(id, url);
        if self.needs_placement(id, &key, url) {
            self.place(cx, surface, id, key, Start::Replace(url.into()));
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
        self.cookies.try_count_for_host(host).unwrap_or_default()
    }

    pub fn clear_cookies_for_host(&mut self, host: &str) -> usize {
        let count = self.cookies.clear_for_host_soon(host).unwrap_or_else(|e| {
            log!("browser: could not queue cookie removal: {e}");
            0
        });
        NetworkContext::of(&self.cookies).forget_host(host);
        self.profile.wake();
        count
    }

    pub(crate) fn group(&mut self, id: TabId) -> &mut makepad_web_runtime::BrowsingContextGroup {
        let group = self.popup_members.get(&id).copied().unwrap_or_default();
        self.popup_groups.entry(group).or_insert_with(|| makepad_web_runtime::BrowsingContextGroup::new(group))
    }

    pub(crate) fn sever(&mut self, id: TabId) {
        self.leave_group(id);
        self.popup_members.insert(id, id.0);
    }

    fn leave_group(&mut self, id: TabId) {
        self.group(id).remove(makepad_web_runtime::TabHandle(id.0));
        if let Some(group) = self.popup_members.remove(&id) {
            if group != 0 && !self.popup_members.values().any(|&g| g == group) { self.popup_groups.remove(&group); }
        }
    }

    pub(crate) fn popup_origin(&self, id: TabId) -> Option<String> {
        Some(self.tabs.get(&id)?.storage_grant.as_ref()?.origin().to_string())
    }

    /// The tab's site (canonical origin), for a page with a real one.
    pub fn tab_origin(&self, id: TabId) -> Option<String> {
        canonical_origin(self.tabs.get(&id)?.url()).filter(|o| o.starts_with("http"))
    }

    pub fn zoom(&self, id: TabId) -> Option<f32> { self.tabs.get(&id).map(|tab| tab.zoom) }

    /// Zooms the tab: it is laid out again for its new viewport and drawn scaled at once.
    pub fn set_zoom(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, zoom: f32) {
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        let previous = std::mem::replace(&mut tab.zoom, crate::zoom::clamp(zoom));
        self.changed = true;
        let shown = self.active == Some(id);
        if shown && previous != tab.zoom { surface.begin_page_zoom(tab.zoom); }
        if tab.latest_frame.as_ref().is_some_and(|f| f.scene_required)
            && !tab.scene.as_ref().is_some_and(|v| v.shows())
        {
            // Until the first frame after wake the sole drawable copy is the
            // snapshot taken from the surface, even if the tab is visible.
            let list = if shown { surface.display_list() } else { tab.display_list.as_ref() };
            if let Some(list) = list.filter(|_| previous != tab.zoom) {
                let scaled = Rc::new(crate::zoom::rezoom_snapshot(list, previous, tab.zoom));
                if shown { surface.set_display_list(cx, scaled); } else { tab.display_list = Some(scaled); }
            }
        } else if shown { tab.show_on(cx, surface); }
        else { tab.display_list = tab.make_surface_list(); }
        if !shown { return; }
        if let Some(raw) = self.viewport { self.tell_viewport(cx, surface, id, raw); }
    }

    /// App exit: every site's thread ends (their sessions, captures, peer connections and workers
    /// with them), the camera and microphone close, and the cookies reach the disk.
    pub fn shutdown(&mut self, cx: &mut Cx) {
        self.active = None;
        self.forget_all_parked(cx);
        for (_, mut tab) in self.tabs.drain() { tab.resources.clear_with_cx(cx); }
        self.wire_to_tab.clear();
        (self.tab_urls.clear(), self.favicon_origins.clear());
        self.replies.clear();
        self.answered.clear();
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
        self.profile.finish();
        if self.trace.is_enabled() {
            if let Err(violation) = self.trace.check() {
                log!("browser: protocol trace check violation: {violation}");
            }
        }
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

    /// What an action in the tab is authorized for now; a tab that moves to another site's thread
    /// is another one.
    pub(crate) fn grant_scope(&self, id: TabId) -> Option<wt::AiGrantScope> {
        let tab = self.tabs.get(&id).filter(|tab| tab.wire_id != 0)?;
        Some(makepad_web_runtime::a11y::grant_scope(&self.profile_id, tab.wire_id))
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
        if !self.send_query(cx, surface, id, req, SiteQuery::A11yOsSnapshot { window: Default::default() }) {
            if let Some(tab) = self.tabs.get_mut(&id) { tab.a11y_req = None; }
        }
    }

    /// What the user did over the page.
    pub fn input(&mut self, cx: &mut Cx, surface: &mut WebSurface, mut input: wt::WebInputEvent) {
        use wt::WebInputEvent::*;
        if matches!(input, MouseDown { .. }) { self.pressed(); }
        if let Some(id) = self.active {
            let Some(tab) = self.tabs.get_mut(&id) else { return };
            let zoom = tab.zoom;
            let down = matches!(input, MouseDown { .. });
            let target = match &mut input {
                Wheel { x, y, dx, dy } => return self.wheel_scroll(cx, surface, *x, *y, *dx, *dy),
                MouseMove { x, y } | MouseDown { x, y, .. } | MouseUp { x, y, .. } => {
                    let hit = surface.hit_surface(wt::Point::new(*x, *y)).and_then(|h| tab.pointer_target(h));
                    let target = hit.map(|(wire, _)| wire);
                    if down { tab.focused_surface = target; }
                    if target != tab.hovered_surface {
                        if let Some(old) = tab.hovered_surface.and_then(|w| tab.embedded.get_mut(&w)) { old.input(MouseLeave); }
                        tab.hovered_surface = target;
                    }
                    if let Some((_, p)) = hit { (*x, *y) = (p.x, p.y); }
                    target
                }
                MouseLeave => tab.hovered_surface.take(),
                Resize { .. } => None,
                _ => tab.focused_surface,
            };
            if let Some(child) = target.and_then(|w| tab.embedded.get_mut(&w)) { return child.input(input); }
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
        if self.scene_scroll_to(cx, surface, id, wt::Point::new(x, y)) { return; }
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
    /// by itself, in this event, when no wheel listener may cancel the wheel and the
    /// scroll chain is covered, and tells the site the new offsets. Past the covered rectangle it
    /// shows what it has and asks the site for the rest; else the page takes the wheel,
    /// numbered (`pending_wheel_seq`) so wheels over inner scrollers wait for it to be taken in.
    /// O(wheel regions + fixed and sticky boxes); never waits on the site.
    pub fn wheel_scroll(&mut self, cx: &mut Cx, surface: &mut WebSurface, x: f32, y: f32, dx: f32, dy: f32) {
        self.wheel_step(cx, surface, x, y, dx, dy, Some(wt::Point::new(dx, dy)), WheelAct::Scroll);
    }

    /// [`Self::wheel_scroll`] of all of a wheel, by one step of a smooth glide, or only asking the
    /// page whether it cancels it (`act`). The page's passive listeners hear `heard` (surface
    /// points): the whole notch a step starts, or nothing for a later step, which leaves the
    /// site's wheel transaction as it was.
    pub(crate) fn wheel_step(&mut self, cx: &mut Cx, surface: &mut WebSurface, x: f32, y: f32, dx: f32, dy: f32, heard: Option<wt::Point>, act: WheelAct) {
        let Some(id) = self.active else { return };
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        let at = wt::Point::new(x, y);
        let point = wt::Point::new(x / tab.zoom, y / tab.zoom);
        let c = surface.compositor_mut();
        if heard.is_some() && !c.begin_wheel(std::time::Instant::now()) { tab.wheel_site = None; }
        let held = c.cancelable_wheel == Some(point);
        if !held && heard.is_some() { c.cancelable_wheel = None; }
        if !held && surface.hit_surface(at).is_some_and(|hit| tab.embedded_wheel(hit, at, dx, dy, act)) {
            return;
        }
        // Only a physical wheel targeted at the parent can start its
        // transaction. A child's chained remainder also uses root_wheel.
        let site = if heard.is_some() { tab.wheel_site.take() } else { tab.wheel_site };
        let dispatch = if site != Some((wt::SurfaceId::LOCAL, point)) { WheelDispatch::Start }
            else { WheelDispatch::continuation(tab.wheel_coalescing()) };
        let before = surface.compositor().pending_wheel_seq;
        if act == WheelAct::Ask {
            self.ask_wheel(cx, surface, id, at, wt::Point::new(dx, dy), dispatch);
        } else {
            self.root_wheel(cx, surface, x, y, dx, dy, dispatch, heard, act);
        }
        let c = surface.compositor_mut();
        if c.pending_wheel_seq <= before { return; }
        let Some(tab) = self.tabs.get(&id) else { return };
        let cancelable = held || if let Some(view) = tab.scene.as_ref().filter(|v| v.shows()) {
            view.compositor().culler().scene().wheel_regions.iter().any(|r| r.handling == wt::WheelHandling::Cancelable)
        } else {
            tab.latest_frame.as_ref().is_some_and(|f| !f.non_passive_wheel_rects.is_empty())
        };
        if cancelable { c.cancelable_wheel = Some(point); }
    }

    pub(crate) fn resize_pending(&self) -> bool {
        self.active.and_then(|id| self.tabs.get(&id)).is_some_and(NativeTab::resize_pending)
    }

    /// A wheel the shown page's root document places, `heard` by its passive listeners (see
    /// [`Self::wheel_step`]).
    fn root_wheel(&mut self, cx: &mut Cx, surface: &mut WebSurface, x: f32, y: f32, dx: f32, dy: f32, dispatch: WheelDispatch, heard: Option<wt::Point>, act: WheelAct) {
        let Some(id) = self.active else { return };
        let Some(zoom) = self.tabs.get(&id).filter(|tab| tab.latest_frame.is_some()).map(|tab| tab.zoom) else { return };
        let (x, y, dx, dy) = (x / zoom, y / zoom, dx / zoom, dy / zoom);
        let heard = heard.map(|h| wt::Point::new(h.x / zoom, h.y / zoom));
        let c = surface.compositor();
        let sent = c.latest_scroll_seq;
        let pending = c.committed.as_ref().is_some_and(|f| f.ack_wheel_seq < c.pending_wheel_seq);
        // A pending reflow can move a cancelable listener or change the
        // scroll chain. Let the site hit-test after its queued Resize.
        let result = if self.resize_pending() || surface.compositor().in_wheel_transaction(wt::Point::new(x, y)) {
            surface.compositor_mut().fallback_scroll_hits += 1;
            CompositorScrollResult::FallbackToSite { reason: ScrollFallbackReason::CannotShift }
        } else {
            if self.scene_wheel(cx, surface, id, wt::Point::new(x, y), wt::Point::new(dx, dy), dispatch, heard, act) { return; }
            surface.apply_compositor_scroll(cx, x, y, dx, dy, zoom)
        };
        if let Some(heard) = heard.filter(|_| !pending && matches!(result, CompositorScrollResult::AsyncShifted { .. }
            | CompositorScrollResult::FallbackToSite { reason: ScrollFallbackReason::OutsideOverscan { .. } })
            && self.tabs.get(&id).and_then(|tab| tab.latest_frame.as_ref()).is_some_and(|f| f.observes_wheel)) {
            self.send_wheel(cx, surface, id, None, wt::Point::new(x, y), heard, dispatch, None, act);
        }
        match result {
            CompositorScrollResult::AsyncShifted { scroll_seq, target, needs_refill } if !pending => {
                self.invalidate_parts(id);
                self.note_view_scroll(id, target);
                let (nav_epoch, doc_incarnation) = surface.compositor().document();
                let layers: Vec<_> = surface.compositor_mut().take_scroll_updates()
                    .map(|(node, p)| (node.0, p.x, p.y)).collect();
                if !layers.is_empty() {
                    let root = (scroll_seq != surface.compositor().layers.scroll_seq).then_some(target);
                    self.send_tab(cx, surface, id, |tab_id| SiteCommand::SyncLayerScrolls {
                        tab_id, nav_epoch, doc_incarnation, scroll_seq, root, layers,
                    });
                } else if scroll_seq != sent {
                    self.send_tab(cx, surface, id, |tab_id| SiteCommand::SyncScroll { tab_id, nav_epoch, doc_incarnation, scroll_seq, x: target.x, y: target.y });
                }
                if needs_refill { self.offer_render(cx, surface, id, self.last_vsync_ns); }
            }
            CompositorScrollResult::FallbackToSite { reason: ScrollFallbackReason::OutsideOverscan { target, .. } } if !pending => {
                self.invalidate_parts(id);
                self.scroll_page_to(cx, surface, target.x, target.y);
            }
            _ => {
                self.invalidate_parts(id);
                // A wheel still at the site can move the root before this
                // one. Show the list's prediction but send a relative wheel.
                let prediction = if let CompositorScrollResult::AsyncShifted { scroll_seq, target, .. } = result {
                    self.note_view_scroll(id, target);
                    (scroll_seq != sent).then_some((scroll_seq, target))
                } else { None };
                let c = surface.compositor_mut();
                c.pending_wheel_seq += 1;
                if let Some(view) = self.tabs.get_mut(&id).and_then(|tab| tab.scene.as_mut()) { view.share_numbering(c); }
                let wheel_seq = c.pending_wheel_seq;
                self.send_wheel(cx, surface, id, Some(wheel_seq), wt::Point::new(x, y), wt::Point::new(dx, dy), dispatch, prediction, act);
            }
        }
    }

    /// A numbered wheel awaits the page's decision. A passive notification
    /// precedes the compositor's offset update so the site hit-tests at the
    /// pre-scroll position. Both target the document on screen.
    pub(super) fn send_wheel(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, seq: Option<u64>, at: wt::Point, delta: wt::Point,
        dispatch: WheelDispatch, prediction: Option<(u64, wt::Point)>, act: WheelAct) {
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        let Some(frame) = tab.latest_frame.as_ref() else { return };
        if !dispatch.is_chained() { tab.wheel_site = Some((wt::SurfaceId::LOCAL, at)); }
        let (nav_epoch, doc_incarnation) = (frame.nav_epoch, frame.doc_incarnation);
        let (x, y, dx, dy) = (at.x, at.y, delta.x, delta.y);
        self.send_tab(cx, surface, id, |tab_id| match seq {
            Some(wheel_seq) => SiteCommand::Wheel { tab_id, nav_epoch, doc_incarnation, wheel_seq, dispatch, act, prediction, x, y, dx, dy },
            None => SiteCommand::ObserveWheel { tab_id, nav_epoch, doc_incarnation, dispatch, x, y, dx, dy },
        });
    }

    /// Shows the shown page at `view` (CSS px, when its frame can be shifted; the compositor's
    /// `displayed_scroll` follows) and tells its site to scroll its document to `target` as
    /// `scroll_seq`.
    fn sync_scroll(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId, scroll_seq: u64, target: wt::Point, view: Option<wt::Point>, zoom: f32) {
        if let Some(view) = view.filter(|&view| surface.shift_active_display_list(cx, view, zoom)) {
            self.note_view_scroll(id, view);
        }
        let (nav_epoch, doc_incarnation) = surface.compositor().document();
        self.send_tab(cx, surface, id, |tab_id| SiteCommand::SyncScroll { tab_id, nav_epoch, doc_incarnation, scroll_seq, x: target.x, y: target.y });
    }

    /// The scroll the shown list has now, for what is drawn over it (find matches, tools).
    fn note_view_scroll(&mut self, id: TabId, view: wt::Point) {
        if let Some(frame) = self.tabs.get_mut(&id).and_then(|tab| tab.latest_frame.as_mut()) {
            frame.scroll_offset = view;
        }
    }

    /// A site with an outstanding opportunity wakes us on its frame or ack.
    /// Embedded sites and compositor animations can still advance independently.
    pub fn has_pending_raf(&self, surface: &WebSurface) -> bool {
        self.active.and_then(|id| self.tabs.get(&id)).is_some_and(|tab|
            (tab.needs_raf && surface.compositor().in_flight_cycle.is_none()) || tab.embedded.values().any(|c| c.can_render())
                || tab.scene.as_ref().is_some_and(|view| view.shows() && view.compositor().animation_frame_needed()))
    }

    pub fn next_video_due(&mut self) -> Option<std::time::Instant> {
        let now_ns = wt::media::host_now_ns();
        let due = self.tabs.get_mut(&self.active?)?.video_sources.values_mut().filter_map(|s| s.next_due_ns(now_ns, None)).min();
        due.map(wt::media::host_instant)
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

    /// Asks the tab's page for its printable document without waiting; [`Self::take_print`]
    /// has the answer once the site's news brought it. A later request replaces this one.
    pub fn request_print(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId) -> Result<(), &'static str> {
        let tab = self.tabs.get(&id).ok_or("No page to print")?;
        if tab.crashed.is_some() || tab.unresponsive_ms.is_some() || tab.wire_id == 0 {
            return Err("The page is not responding");
        }
        let wire_id = tab.wire_id;
        self.next_eval += 1;
        let marker = format!("MPPRINT {} {}", self.next_eval, crate::uptime_us());
        let source = crate::print::extract_script(&marker);
        self.print_pending = Some(PendingPrint { tab: id, wire_id, marker });
        self.command(cx, surface, id, wt::PageCommand::EvalJs { id: self.next_eval, source });
        Ok(())
    }

    /// The pending document, or why it will never come. It leaves the console's log.
    pub fn take_print(&mut self) -> Option<Result<String, &'static str>> {
        let pending = self.print_pending.as_ref()?;
        let answer = match self.tabs.get_mut(&pending.tab) {
            Some(tab) if tab.wire_id == pending.wire_id && tab.crashed.is_none() && tab.unresponsive_ms.is_none() => {
                let at = tab.log.iter().rposition(|entry| !entry.from_page && entry.text.starts_with(&pending.marker))?;
                let entry = tab.log.remove(at)?;
                // The answers to requests this one replaced came first.
                tab.log.retain(|entry| entry.from_page || !entry.text.starts_with("MPPRINT "));
                tab.log_revision += 1;
                Ok(entry.text.to_string())
            }
            _ => Err("Printing stopped: the page changed or stopped responding"),
        };
        self.print_pending = None;
        Some(answer)
    }

    pub(crate) fn perf_monitoring_active(&self) -> bool {
        self.inspector == Some(crate::devtools::DevToolsTab::Performance) || self.perf_hud_active
    }

    /// Whether the Network panel is open: only the shown page's answers then keep previews.
    pub(crate) fn network_tools_open(&self) -> bool {
        self.inspector == Some(crate::devtools::DevToolsTab::Network)
    }

    /// Tells the shown page's site whether the Network panel shows it.
    pub(crate) fn sync_network_tools(&mut self, cx: &mut Cx, surface: &mut WebSurface) {
        let open = self.network_tools_open();
        let Some(id) = self.active else { return };
        self.send_tab(cx, surface, id, |tab_id| SiteCommand::SetNetworkToolsOpen { tab_id, open });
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

    /// Shows the tab: its pictures, frame and cursor move into the surface. The tab left behind
    /// hibernates: its pictures that decode again leave the GPU (the first paint after it is
    /// shown again restores them), and its site drops its frame caches and collects its heap.
    pub fn show(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: Option<TabId>) {
        let id = id.filter(|id| self.tabs.contains_key(id));
        if id == self.active {
            return;
        }
        self.deferred_render = None;
        #[cfg(feature = "web-ai")]
        self.set_live_captions(cx, false);
        // The one surface paints every tab, and a static page paints once: without this the
        // layer textures of the tab left behind stay until some later paint trims them.
        surface.release_layers(cx);
        let old_id = self.active.take();
        if let Some(old) = old_id.and_then(|old| self.tabs.get_mut(&old)) {
            old.upload_us = 0;
            // The tab takes its list back (the surface held the only one) and its compositor,
            // with any render cycle still out: the site answers it, hidden or not.
            old.display_list = surface.display_list().cloned();
            if let Some(view) = &mut old.scene { view.release(); }
            std::mem::swap(surface.compositor_mut(), &mut old.compositor);
            old.compositor.cancelable_wheel = None;
            old.wheel_site = None;
            old.wheels = Default::default();
            std::mem::swap(surface.resources(), &mut old.resources);
            old.resources.shed_background_memory();
        }
        cx.a11y.retire_parts(self.webview_uid.0);
        self.active = id;
        self.changed = true;
        if let Some(tab) = id.and_then(|id| self.tabs.get_mut(&id)) {
            std::mem::swap(surface.resources(), &mut tab.resources);
            std::mem::swap(surface.compositor_mut(), &mut tab.compositor);
            surface.set_cursor(tab.cursor);
            let list = tab.display_list.take();
            if !tab.show_scene_on(cx, surface) {
                match list {
                    Some(list) => surface.set_display_list_with_gen(cx, list, tab.structure_gen(), tab.zoom),
                    None => surface.clear_display_list(cx),
                }
            }
        } else {
            surface.clear_display_list(cx);
            *surface.compositor_mut() = Default::default();
            surface.set_cursor(wt::CursorKind::Default);
        }
        if let Some(old_id) = old_id {
            if let Some(tab) = self.tabs.get_mut(&old_id) { for child in tab.embedded.values_mut() { child.set_visible(false); } }
            self.command(cx, surface, old_id, wt::PageCommand::Input(wt::WebInputEvent::MouseLeave));
            self.send_tab(cx, surface, old_id, |tab_id| SiteCommand::SetVisible { tab_id, visible: false });
            self.send_tab(cx, surface, old_id, |tab_id| SiteCommand::SetPerfMonitoring { tab_id, enabled: false });
            self.send_tab(cx, surface, old_id, |tab_id| SiteCommand::SetNetworkToolsOpen { tab_id, open: false });
            self.send_tab(cx, surface, old_id, |tab_id| SiteCommand::HibernateTab { tab_id });
        }
        let (monitoring, network) = (self.perf_monitoring_active(), self.network_tools_open());
        if let Some(new_id) = id {
            if let Some(tab) = self.tabs.get_mut(&new_id) { for child in tab.embedded.values_mut() { child.set_visible(true); } }
            // Before the page hears it is visible: its `visibilitychange` handlers' loads see the panel.
            self.send_tab(cx, surface, new_id, |tab_id| SiteCommand::SetNetworkToolsOpen { tab_id, open: network });
            self.send_tab(cx, surface, new_id, |tab_id| SiteCommand::SetVisible { tab_id, visible: true });
            self.send_tab(cx, surface, new_id, |tab_id| SiteCommand::SetPerfMonitoring { tab_id, enabled: monitoring });
        }
    }

    /// Closes the tab's page; its site's thread ends with its last tab, off the UI thread.
    pub fn close(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId) {
        #[cfg(feature = "web-ai")]
        if self.active == Some(id) { self.set_live_captions(cx, false); }
        use makepad_web_runtime::{TabHandle, PopupAction};
        if let Some((opener, proxy)) = self.group(id).opener(TabHandle(id.0)) {
            let origin = self.tab_origin(id).unwrap_or_default();
            self.send_tab(cx, surface, TabId(opener.0), |tab_id| SiteCommand::Popup {
                tab_id, proxy, origin, action: PopupAction::Close,
            });
        }
        self.leave_group(id);
        self.drop_held(id);
        if self.active == Some(id) {
            self.show(cx, surface, None);
        }
        self.unplace(cx, surface, id);
        if let Some(mut tab) = self.tabs.remove(&id) {
            tab.resources.clear_with_cx(cx);
        }
        self.drop_parked_tab(cx, id);
        (self.tab_urls.remove(&id), self.favicon_origins.remove(&id));
    }

    /// The size and scale pages start with until the first draw measures the page area. A side
    /// that is not known (zero or less) keeps the fallback's.
    pub fn expect_viewport(&mut self, size: Vec2d, dpi: f64) {
        self.viewport = Some(measured_viewport(FALLBACK_VIEWPORT, size, dpi));
    }

    /// Holds every page back until the page area is measured.
    #[cfg(test)]
    pub fn wait_for_first_viewport(&mut self) {
        self.viewport = None;
    }

    /// Tells the shown page the size of the page area, before it is drawn.
    pub fn sync_viewport(&mut self, cx: &mut Cx, surface: &mut WebSurface, size: Vec2d, dpi: f64) {
        let raw = measured_viewport(self.viewport.unwrap_or(FALLBACK_VIEWPORT), size, dpi);
        if self.viewport.replace(raw).is_none() {
            // PlaceTab always leads the queue for a new wire, including for background tabs.
            for tab in self.tabs.values_mut() {
                if let Some(SiteCommand::PlaceTab { viewport, dpi, .. }) = tab.retry.front_mut() {
                    let (w, h, scale) = crate::zoom::page_viewport(raw, tab.zoom);
                    *viewport = wt::Size::new(w, h);
                    *dpi = scale;
                    tab.viewport = Some((w, h, scale));
                }
            }
            self.retry_sends(surface);
        }
        let Some(id) = self.active else { return };
        self.tell_viewport(cx, surface, id, raw);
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
        for child in tab.embedded.values_mut() { child.resize(None, dpi); }
        self.send_tab(cx, surface, id, |tab_id| SiteCommand::Resize { tab_id, width, height, dpi });
    }

    pub fn set_dark(&mut self, cx: &mut Cx, surface: &mut WebSurface, dark: bool) {
        self.dark = dark;
        let ids: Vec<TabId> = self.tabs.keys().copied().collect();
        for id in ids {
            self.command(cx, surface, id, wt::PageCommand::SetDarkMode(dark));
        }
    }

    /// Copies what the chrome shows of the tab into the model.
    pub fn sync_tab(&self, model: &mut Tab, pages: &crate::chrome::ProfilePages) {
        let Some(tab) = self.tabs.get(&model.id) else { return };
        model.set_url(tab.url(), pages);
        model.title = tab.chrome.title.clone();
        model.loading = tab.loading();
        model.unresponsive = tab.unresponsive_ms.is_some();
        model.navigation = tab.navigation;
        model.can_go_back = tab.history.can_go_back();
        model.can_go_forward = tab.history.can_go_forward();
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
        // Without the engine there is no WebAudio to switch; mute still silences media elements.
        let policy = if cfg!(feature = "audio") { self.web_audio.0 } else { wt::WebAudioPolicy::Disabled };
        TabAudio::new(policy, &self.web_audio.1, tab.url(), tab.muted).with_activity(tab.audio)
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
        let Some((prompt, prompt_wire)) = self.take_prompt(cx, surface, id) else { return };
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        // The placement owns the request IDs. The runtime binds each one to
        // the requesting frame's origin and checks its live document token.
        if tab.wire_id == 0 || prompt_wire == 0 { return; }
        let Ok(frame) = makepad_web_net::Url::parse(&prompt.origin) else { return };
        if frame.origin().to_string() != prompt.origin { return; }
        if tab.wire_id == prompt_wire {
            for decision in prompt.decisions(choice) { self.command(cx, surface, id, decision); }
        } else if !tab.embedded.get_mut(&wt::SurfaceId(prompt_wire)).is_some_and(|child| child.answer_media(&prompt, choice)) {
            return;
        }
        if choice == PromptChoice::Dismiss {
            // Esc refuses these requests and remembers nothing: the next one asks again.
            self.rtc.1.forget_denied(&prompt.origin, prompt.audio, prompt.video);
        }
    }

    /// Tells the page that asked of the card the tab shows now, so that it is in its snapshots.
    pub(crate) fn announce_prompt(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId) {
        self.invalidate_parts(id);
        let Some(tab) = self.tabs.get(&id) else { return };
        let Some(prompt) = &tab.prompt else { return };
        let document = tab.history.current().map_or(tab.documents, |entry| entry.document);
        for prompt in prompt.notices() {
            self.send_query(cx, surface, id, 0, SiteQuery::A11yRegisterPermissionPrompt { prompt, document });
        }
    }

    /// Takes the tab's card down, and out of its page's snapshots with it. Every way a card goes
    /// while its page lives on ends here. Also the placement that asked.
    pub(crate) fn take_prompt(&mut self, cx: &mut Cx, surface: &mut WebSurface, id: TabId) -> Option<(MediaPrompt, u64)> {
        let tab = self.tabs.get_mut(&id)?;
        let prompt = tab.prompt.take()?;
        let wire = std::mem::take(&mut tab.prompt_wire);
        let placed = wire != 0 && (wire == tab.wire_id || tab.embedded.contains_key(&wt::SurfaceId(wire)));
        self.changed = true;
        self.invalidate_parts(id);
        if placed {
            for notice in prompt.notices() {
                self.send_query(cx, surface, id, 0, SiteQuery::A11yClearPermissionPrompt { prompt_id: notice.prompt_id });
            }
        }
        Some((prompt, wire))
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
        #[cfg(feature = "web-ai")]
        if self.captions.is_some() && matches!(event, Event::Signal | Event::Draw(_)) {
            self.update_live_captions(cx);
        }
        if !self.audio_installed && self.sound.wanted.load(Ordering::Acquire) {
            self.audio_installed = true;
            self.media_host.install_audio_output(cx);
            if let Some(ev) = self.initial_outputs.take() { select_audio_output_devices(cx, &ev, &mut self.last_audio_outputs); }
        }
        if let Event::AudioDevices(ev) = event {
            if self.audio_installed { select_audio_output_devices(cx, ev, &mut self.last_audio_outputs); }
            else { self.initial_outputs = Some(ev.clone()); }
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

/// The browser's media backend, as the sites get it: the first media element, `AudioContext` or
/// remote track that opens on it asks the UI thread for the audio output. Until then no output
/// device runs.
struct SoundDemand {
    host: Arc<HostMediaBackend>,
    wanted: AtomicBool,
}

impl SoundDemand {
    fn ask(&self) {
        if !self.wanted.swap(true, Ordering::AcqRel) { SignalToUI::set_ui_signal(); }
    }
}

impl wt::media::MediaDecodeBackend for SoundDemand {
    fn capabilities(&self) -> wt::media::MediaCodecSupport { self.host.capabilities() }

    fn create_session(&self, video: wt::VideoHandle, wake: Arc<dyn Fn() + Send + Sync>)
        -> Result<Box<dyn wt::media::MediaDecoderSession>, wt::media::MediaDecodeError> {
        self.ask();
        self.host.create_session(video, wake)
    }

    fn attach_audio_render(&self, source: Box<dyn wt::media::AudioRenderSource>) -> Option<wt::media::AudioOutputHandle> {
        self.ask();
        self.host.attach_audio_render(source)
    }
}

/// The browser's cameras and microphones, whose remote tracks play through its audio output.
#[cfg(feature = "rtc")]
struct DevicesWithSound {
    host: Arc<crate::media_devices::BrowserMediaDeviceHost>,
    sound: Arc<SoundDemand>,
}

#[cfg(feature = "rtc")]
impl wt::rtc::MediaDeviceHost for DevicesWithSound {
    fn enumerate_raw_devices(&self) -> Vec<wt::rtc::RawMediaDeviceInfo> { self.host.enumerate_raw_devices() }
    fn cached_permission(&self, origin: &str, kind: wt::rtc::MediaDeviceKind) -> Option<wt::rtc::PermissionScope> {
        self.host.cached_permission(origin, kind)
    }
    fn set_origin_permission(&self, origin: &str, kind: wt::rtc::MediaDeviceKind, scope: wt::rtc::PermissionScope) {
        self.host.set_origin_permission(origin, kind, scope)
    }
    fn open_video_capture(&self, params: &wt::rtc::VideoCaptureParams, wake: Arc<dyn Fn() + Send + Sync>)
        -> Result<Box<dyn wt::rtc::VideoCaptureHandle>, String> { self.host.open_video_capture(params, wake) }
    fn open_audio_capture(&self, params: &wt::rtc::AudioCaptureParams, wake: Arc<dyn Fn() + Send + Sync>)
        -> Result<Box<dyn wt::rtc::AudioCaptureHandle>, String> { self.host.open_audio_capture(params, wake) }
    fn open_display_capture(&self, video: &wt::rtc::VideoCaptureParams, audio: Option<&wt::rtc::AudioCaptureParams>,
        wake: Arc<dyn Fn() + Send + Sync>) -> Result<wt::rtc::DisplayCapture, wt::rtc::MediaDeviceError> {
        self.host.open_display_capture(video, audio, wake)
    }
    fn open_audio_output(&self) -> Option<Box<dyn wt::rtc::LiveAudioOutputSink>> {
        self.sound.ask();
        self.host.open_audio_output()
    }
    fn on_capture_state_changed(&self, state: wt::rtc::ActiveCaptureState) { self.host.on_capture_state_changed(state) }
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
        let default_out = AudioDeviceId(id!(default_spk));
        let desc = |device_id, device_type, is_default| AudioDeviceDesc {
            device_id, device_type, is_default, has_failed: false, channel_count: 2, name: "dev".into(),
        };
        let ev = AudioDevicesEvent {
            descs: vec![
                desc(AudioDeviceId(id!(mic)), AudioDeviceType::Input, true),
                desc(AudioDeviceId(id!(other_spk)), AudioDeviceType::Output, false),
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
            let mut native = NativeBackend::new(view.widget_uid(), false, Default::default());
            assert_eq!(native.web_audio.0, wt::WebAudioPolicy::PromptPerOrigin);
            assert!(native.web_audio.1.default_allow());
            assert!(native.web_audio.1.is_allowed(native.web_audio.0, "https://a.test"));
            native.media_event(cx, &mut view.native_surface, &Event::AudioDevices(ev));
            assert!(!native.audio_installed && native.last_audio_outputs.is_none(), "no page has asked for sound");
            let backend: &dyn wt::media::MediaDecodeBackend = &*native.sound;
            let _session = backend.create_session(wt::VideoHandle(1), Arc::new(|| {}));
            native.media_event(cx, &mut view.native_surface, &Event::Signal);
            assert!(native.audio_installed && native.initial_outputs.is_none());
            assert_eq!(native.last_audio_outputs, Some(vec![default_out]), "the output takes the list that came before it");
        }).unwrap();
    }
}

#[cfg(test)]
#[path = "native_backend_tests.rs"]
mod tests;
#[cfg(test)]
#[path = "site_transport_tests.rs"]
mod site_transport_tests;

#[test]
fn incognito_browses_in_memory_and_discards_the_session() {
    use crate::persist::TestProfile;
    use makepad_web_net::{FetchRequest, MockTransport, NetLimits, RawHttpResponse, SharedFetchClient, Url};
    use makepad_web_runtime::RuntimeEvent;
    use wt::{FixedTextMeasurer, PageCommand, PageEvent};

    let root = TestProfile::new("incognito");
    std::fs::create_dir(&root.dir).unwrap();
    // Observe even a short-lived .part or staging file removed before shutdown.
    #[cfg(unix)]
    let original = {
        let dir = std::fs::File::open(&root.dir).unwrap();
        dir.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1)).unwrap();
        dir.metadata().unwrap().modified().unwrap()
    };
    let cx = Cx::new(Box::new(|_, _| {}));
    let url = Url::parse("https://private.example/").unwrap();
    let mut persistent_writes = 0;
    for first in [true, false] {
        let writer = Arc::new(ProfileWriter::start_mode(&cx.thread_spawner(), Some(root.dir.clone()), true));
        let backend = NativeBackend::new(WidgetUid(1), false, writer.clone());
        assert!(writer.dir().is_none() && backend.cookies.path().is_none() && backend.storage.path().is_none());
        assert!(matches!(backend.profile_id.0, StorageNamespace::Transient(_)));
        let mut history = crate::history_store::HistoryStore::load(writer.file("history.json"));
        assert!(history.entries().is_empty());
        assert!(backend.cookies.lock().unwrap().cookie_header(&url).is_empty());
        let mut config = backend.services().config;
        config.shared_storage = Some(backend.storage.clone());
        let (wake, ready) = std::sync::mpsc::sync_channel(1);
        config.wake = Some(Arc::new(move || { let _ = wake.try_send(()); }));
        let mut page = PageSession::with_transport(wt::Size::new(600., 400.), config, MockTransport::default());
        let script = if first { r#"
            document.cookie = 'mode=private; Secure; Max-Age=600';
            localStorage.setItem('test', 'memory');
            const cache = await caches.open('private');
            await cache.put('/entry', new Response('body'));
            document.title = [document.cookie, localStorage.test, await (await cache.match('/entry')).text()].join('/');
        "# } else { r#"
            document.title = [document.cookie, localStorage.length, await caches.has('private')].join('/');
        "# };
        page.handle_command(PageCommand::LoadHtml { base_url: url.as_str(), html: "<body>".into() }, &mut FixedTextMeasurer);
        let source = format!("(async () => {{ {script} }})().then(() => console.log('private-ready'), e => console.error(e.name + ': ' + e.message))");
        let mut events = page.handle_command(PageCommand::EvalJs { id: 1, source }, &mut FixedTextMeasurer);
        // Document load completion does not cover the cache worker. Follow
        // the page's wakeups until the last read promise settles.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        'waiting: loop {
            for event in events {
                match event {
                    RuntimeEvent::Page(PageEvent::Console { message, .. }) if message == "private-ready" => break 'waiting,
                    RuntimeEvent::Page(PageEvent::Console { level, message }) if level >= 3 => panic!("{message}"),
                    RuntimeEvent::Page(PageEvent::EvalResult { ok: false, value, .. }) => panic!("{value}"),
                    _ => {}
                }
            }
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!left.is_zero() && ready.recv_timeout(left).is_ok(), "private page did not finish");
            events = page.poll(&mut FixedTextMeasurer);
        }
        assert_eq!(page.title(), if first { "mode=private/memory/body" } else { "/0/false" });
        let mut transport = MockTransport::default();
        let mut response = RawHttpResponse::new(200, b"private".to_vec());
        response.headers.push(("Cache-Control".into(), "max-age=300".into()));
        transport.insert("GET", &url, response);
        let client = SharedFetchClient::with_cookies_and_profile(transport, NetLimits::default(),
            backend.cookies.clone(), Default::default());
        assert_eq!(client.cache_stats().entries, 0);
        if first {
            history.record(&url.as_str(), page.title(), 1);
            assert_eq!(history.entries()[0].title, page.title());
            for _ in 0..2 {
                assert_eq!(client.fetch(FetchRequest::get(url.clone())).unwrap().body, b"private");
            }
            assert_eq!(client.transport.requests().len(), 1);
            assert_eq!(client.cache_stats().hits, 1);
        }
        writer.finish();
        drop((page, history, client, backend, writer));
        persistent_writes += std::fs::read_dir(&root.dir).unwrap().count();
        #[cfg(unix)]
        { persistent_writes += usize::from(root.dir.metadata().unwrap().modified().unwrap() != original); }
    }
    assert_eq!(persistent_writes, 0);
}
