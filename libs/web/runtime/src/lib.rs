#![forbid(unsafe_code)]

//! The headless static HTML+CSS page runtime of the MakepadOS web browser.
//!
//! A [`PageSession`] takes `PageCommand`s and answers with [`RuntimeEvent`]s:
//! page events (a `DisplayList` included) and the pictures that list names.
//! It parses, styles, lays out and paints on the caller's thread; fetching and
//! picture decoding run on its fetch workers ([`FetchWorkerHandle`]). An explicit
//! synchronous XMLHttpRequest waits for its own worker result or its deadline.
//! The crate has no widget, GPU or platform
//! dependency: text is measured through the caller's `TextMeasurer`.
//!
//! Each scripted document has its own JavaScript realm and event loop.

pub mod a11y;
pub mod a11y_actions;
pub mod a11y_diff;
pub mod a11y_settle;
pub mod a11y_tree;
pub mod charset;
pub mod dom_adapter;
pub mod fetch_worker;
pub mod history;
pub mod protocol_check;
pub mod site_host;
pub mod site_wire;
mod canvas2d;
mod cssom_extra;
mod cssom_js;
mod cssom_runtime;
mod cssom_view_js;
mod dom_bindings;
mod dom_node_ops;
mod dom_replace;
mod documents;
mod attributes;
mod ranges;
mod traversal;
mod dom_exception;
mod character_data;
mod custom_elements_js;
mod dom_extra_js;
mod shadow_js;
mod sri;
mod streams_js;
mod transform_stream_js;
mod compression_stream_js;
mod writable_stream_js;
mod elem_bindings;
mod events_extra;
mod events_js;
mod favicon;
mod fetch_js;
mod headers_js;
mod xhr_js;
mod font_unit_metrics;
mod fonts_js;
mod frames;
mod frames_nav;
mod frame_render;
mod frame_input;
mod data_url;
mod hit_test_extra;
mod collections_js;
mod html_controls;
mod html_interfaces;
mod web_apis;
mod ws_js;
mod webtransport_host;
mod webtransport_js;
mod abort_js;
mod anim_composite;
mod anim_custom_interp;
mod anim_extra;
mod anim_interp;
mod anim_runtime;
mod anim_transform3d;
mod web_anim_engine;
mod web_anim_js;
mod observers_js;
mod interaction;
mod js_host;
mod page;
mod blob_js;
mod platform_js;
mod navigator_js;
mod devtools_inspect;
mod devtools_net;
mod devtools_perf;
mod devtools_resources;
mod import_map;
mod media_js;
mod lazy_images;
mod picture_src;
mod media_codecs;
mod webcodecs_js;
mod webcodecs_media;
mod webcodecs_codecs;
mod webcodecs_image;
mod mse_engine;
mod mse_js;
mod html_media;
mod media_stream_player;
#[cfg(feature = "rtc")]
mod rtc_js;
#[cfg(feature = "rtc")]
mod media_devices_js;
#[cfg(feature = "rtc")]
mod rtc_peer_js;
#[cfg(feature = "rtc")]
mod rtc_dc_js;
mod media_youtube_apis;
mod modules_js;
mod scripts;
mod selector_match;
mod selector_query;
mod svg_embed;
mod svg_embed_props;
mod timers;
mod scroll;
mod scroll_fast;
mod hover_fast;
mod style_inval;
mod style_patch;
mod anim_patch;
mod relayout_local;
mod style_parallel;
mod session;
mod session_ext;
mod tree_build;
mod form_build;
mod form_data;
mod gpu_bridge;
mod platform_subsystems;
mod structured_wire;
mod messaging_js;
mod broadcast_hub;
mod origin_storage;
mod perf_observer_js;
mod trusted_types_js;
mod subtle_js;
mod idb_js;
mod idb_req_js;
pub use makepad_web_idb::{IdbEngine, IdbStorageProvider};
mod editable;
mod editable_cmd;
mod editable_js;
mod clipboard_js;
mod js_turns;
mod worker_wire;
#[cfg(feature = "wasm")]
mod wasm_host;
#[cfg(feature = "wasm")]
mod wasm_js;
mod worker_js;
mod locks_js;
pub mod opfs_store;
mod opfs_js;
mod permissions_js;
mod view_transitions_js;
mod worker_thread;
mod worker_scope;
mod cache_storage;
mod cache_js;
mod sw_registry;
mod sw_thread;
mod sw_js;
#[cfg(feature = "audio")] mod audio_host;
#[cfg(feature = "audio")] mod audio_js;
#[cfg(feature = "audio")] mod audio_nodes_js;
#[cfg(feature = "audio")] mod audio_param_js;
pub use cache_storage::{CacheStorageHub, CACHE_STORAGE_ORIGIN_QUOTA};
pub use sw_registry::{
    ServiceWorkerFetchHook, ServiceWorkerRegistry, SwFetchInterceptRequest, SwFetchInterceptResult, SwState, MAX_SW_THREADS,
    SW_FETCH_DEADLINE,
};

pub use a11y::{sanitize_untrusted, scrub_url, scrub_url_str};
pub use a11y_diff::{
    compute_diff, format_diff_compact, format_diff_json, format_snapshot_compact,
    format_snapshot_json,
};
pub use dom_adapter::DomElement;
pub use makepad_web_types::{
    AiActionError, AiActionResult, AiBatchItemResult, AiBatchResult, AiBrowserAction,
    AiContentLimits, AiLocator, AiNetworkEntry, AiPageState, AiPermissionKind, AiPermissionPrompt,
    AiScrollAlign, AiSecurityNotice, AiSettleOptions, AiSettleReport, AiSettleStatus,
    AiWaitCondition, WebA11yDiff, WebA11yFilter, WebA11yLive, WebA11yNode, WebA11yNodeDelta,
    WebA11yOptionSummary, WebA11yRange, WebA11yRef, WebA11yRemoved, WebA11yRole, WebA11ySnapshot,
    WebA11yStates, WebA11yToggle,
};
pub use fetch_worker::{
    BeaconJob, DecodedPayload, FetchCompleted, FetchId, FetchJob, FetchPool, FetchWorkerHandle, NavFetchJob, NavId,
    ResourceKind,
};
pub use history::{History, HistoryEntry};
pub use devtools_inspect::{
    DevToolsBoxModel, DevToolsDomNode, DevToolsDomSnapshot, DevToolsHighlightGeometry,
    DevToolsMatchedStyles, DevToolsStyleEntry,
};
pub use devtools_net::{DevToolsNetEntry, DevToolsNetState, DevToolsResourceCategory};
pub use devtools_perf::{
    FramePhaseTimings, PerfFrameSample, PerfRollingStats, PerfSlowElement, PerfThrashEvent, PerfTrace,
};
pub use devtools_resources::{DevToolsSourceEntry, DevToolsSourceKind, DevToolsStorageKind};
pub use broadcast_hub::{BroadcastHub, BroadcastOriginKey};
pub use messaging_js::{PortEnvelope, PortHub};
pub use structured_wire::{PortId, WireNode, WirePayload, WireValue};
pub use worker_js::{OriginWorkerQuota, WorkerQuotaLease, WorkerScope, WorkerType, DEFAULT_MAX_WORKERS_PER_DOC};
pub use session::{navigation::NavigationInitiator, PageSession};
pub use site_host::{SiteTextMeasurerOps, SiteTransport, SiteTransportConfig, ThreadSiteTransport};
pub use site_wire::{BrowserServicesHandle, CommittedFrame, SiteCommand, SiteError, SiteEvent, SiteKey, SiteQuery, SiteReply};

use makepad_web_types::{
    media::{MediaDecodeBackend, VideoFrameSurface, VideoHandle},
    CanvasHandle, GpuCanvasSurface, ImageHandle, PageEvent, SvgHandle,
};
pub use makepad_web_types::{GpuBackend, Web3dApi, Web3dPermissionStore, WebGpuPolicy};
pub use makepad_web_types::{AudioAutoplayPolicy, WebAudioPermissionStore, WebAudioPolicy};
pub use makepad_web_types::{
    ActiveCaptureState, IcePrivacyPolicy, MediaDeviceHost, MediaDeviceKind, MediaDevicePolicy, PermissionScope,
    RawMediaDeviceInfo, RtcPolicyConfig, WebRtcPolicy,
};
#[cfg(feature = "audio")]
pub use makepad_web_audio::AudioLimits;
use std::sync::Arc;
pub use origin_storage::OriginStorage;
pub use makepad_js::HeapStats;
pub use makepad_web_net::{SharedCookieJar, WireProfile};

/// Optional callback invoked by the background fetch worker whenever a fetch
/// completes, so a UI host can call `SignalToUI::set_ui_signal()`.
pub type WakeFn = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
pub struct RuntimeConfig {
    /// Allow top-level `file://` navigation (desktop mode). Even when true,
    /// subresources loaded by `http://` or `https://` pages are NEVER allowed
    /// to read `file://` URLs.
    pub allow_file_urls: bool,
    /// Fetch the shown document's site icon (`<link rel="icon">`, else `/favicon.ico`) and report
    /// it as [`RuntimeEvent::FaviconChanged`] (default: false, so a headless session asks for
    /// nothing the page did not).
    pub fetch_favicons: bool,
    /// Host OS entropy provider shared by the integer views and UUID generator.
    pub random_bytes: fn(&mut [u8]) -> std::io::Result<()>,
    /// Browser profile used for requests, HTTP/2 sessions and JavaScript identity.
    pub wire_profile: WireProfile,
    /// User-Agent header sent on HTTP/HTTPS requests, and `navigator.userAgent`.
    pub user_agent: String,
    /// Accept-Language header, and `navigator.language(s)`.
    pub accept_language: String,
    /// Maximum `@import` recursion depth per stylesheet (default: 4).
    pub max_import_depth: u8,
    /// Maximum subresource fetches per navigation (default: 1024). Frame documents count
    /// against a budget of the same size of their own; `0` turns every subresource off.
    pub max_subresources: usize,
    /// Optional UI wakeup callback (e.g., `SignalToUI::set_ui_signal`).
    pub wake: Option<WakeFn>,
    pub enable_js: bool,
    pub script_ops_budget: u64,
    /// Longest a synchronous Window XHR may hold its script turn, including queue time.
    pub sync_xhr_timeout: std::time::Duration,
    pub turn_ops_budget: u64,
    pub max_js_heap_bytes: usize,
    pub max_call_depth: usize,
    pub max_microtasks_per_turn: usize,
    pub max_blob_bytes: usize,
    pub max_modules_per_document: usize,
    pub max_module_graph_depth: usize,
    pub max_fonts_per_document: usize,
    pub max_font_bytes: usize,
    pub max_blob_urls: usize,
    pub max_animations: usize,
    pub max_websockets: usize,
    pub max_ws_message_bytes: usize,
    pub max_timers: usize,
    pub max_dom_nodes: usize,
    /// Nesting of shadow trees (a host inside a shadow tree inside ...).
    pub max_shadow_depth: usize,
    pub max_custom_elements: usize,
    pub max_adopted_stylesheets: usize,
    pub max_inflight_fetches: usize,
    pub fetch_workers: usize,
    pub storage_quota_bytes: usize,
    /// The profile's cookie jar, shared by every tab; `None` gives this session its own.
    pub shared_cookies: Option<Arc<SharedCookieJar>>,
    pub shared_idb: Arc<IdbEngine>,
    /// The profile's `caches`, shared by its tabs, workers and service workers.
    pub shared_cache_storage: Arc<CacheStorageHub>,
    /// The profile's service worker registrations; fetch pools route requests through it.
    pub shared_sw_registry: Arc<ServiceWorkerRegistry>,
    /// Set by the runtime in a service worker's own realm and pool: its fetches skip every
    /// service worker. `pub` only so `..RuntimeConfig::default()` works outside the crate.
    #[doc(hidden)]
    pub skip_service_worker: bool,
    pub shared_storage: Option<Arc<OriginStorage>>,
    /// Measure the W3C Ahem test font with its exact metrics in layouts
    /// script forces before the first frame (default: false).
    pub enable_ahem_font: bool,
    /// Optional host media decode backend (hardware video decode + realtime audio mixer).
    pub media_backend: Option<Arc<dyn MediaDecodeBackend>>,
    /// Per-SourceBuffer video coded-frame budget in bytes (default: 150 MiB).
    pub max_video_buffer_bytes: usize,
    /// Per-SourceBuffer audio coded-frame budget in bytes (default: 16 MiB).
    pub max_audio_buffer_bytes: usize,
    /// Opt-in policy for WebGL 1/2 and WebGPU (default: `WebGpuPolicy::Disabled`).
    pub web_gpu_policy: WebGpuPolicy,
    /// Per-origin opt-in table shared by the tabs of a profile (`PromptPerOrigin`).
    pub web_3d_permissions: Option<Arc<Web3dPermissionStore>>,
    /// The host's 3D GPU service; `None` keeps WebGL and WebGPU off whatever the policy.
    pub gpu_backend: Option<Arc<dyn GpuBackend>>,
    /// `BroadcastChannel` and `MessagePort` hubs shared by the tabs of a profile; `None` gives each document its own.
    pub broadcast_hub: Option<Arc<BroadcastHub>>,
    pub port_hub: Option<Arc<PortHub>>,
    /// Live dedicated workers per origin, shared by the tabs of a profile; `None` gives each document its own count.
    pub worker_quota: Option<Arc<OriginWorkerQuota>>,
    pub max_workers_per_document: usize,
    /// Set by the runtime in the realm of a dedicated worker; `None` in a document.
    pub worker_scope: Option<Arc<WorkerScope>>,
    /// The system clipboard behind copy, cut, paste and `navigator.clipboard`; `None` has none.
    pub clipboard_host: Option<Arc<dyn makepad_web_types::ClipboardHost>>,
    /// Who may read it through `navigator.clipboard` (default: nobody).
    pub clipboard_read_policy: makepad_web_types::ClipboardReadPolicy,
    /// Opt-in policy for WebAudio (default: `WebAudioPolicy::Disabled`, no `AudioContext` at all).
    pub web_audio_policy: WebAudioPolicy,
    /// Per-origin WebAudio grants shared by the tabs of a profile (`PromptPerOrigin`).
    pub web_audio_permissions: Option<Arc<WebAudioPermissionStore>>,
    /// Autoplay gating for live `AudioContext`s (default: a user gesture first).
    pub audio_autoplay: AudioAutoplayPolicy,
    /// WebAudio quotas: contexts, nodes, decoded bytes, delay and more.
    #[cfg(feature = "audio")]
    pub audio_limits: AudioLimits,
    /// Camera and microphone access (default: `DenyByDefault`, every `getUserMedia` asks the user).
    pub media_device_policy: MediaDevicePolicy,
    /// The host's cameras, microphones and permission prompt; `None` rejects every `getUserMedia`.
    pub media_device_host: Option<Arc<dyn MediaDeviceHost>>,
    /// WebRTC opt-in and limits (default: off, no `RTCPeerConnection` at all).
    pub rtc_config: RtcPolicyConfig,
}

impl RuntimeConfig {
    pub fn chromium_macos() -> Self {
        Self {
            wire_profile: WireProfile::ChromiumMacOs,
            user_agent: makepad_web_net::CHROMIUM_USER_AGENT.to_string(),
            ..Self::default()
        }
    }

    pub fn effective_user_agent(&self) -> &str {
        if self.wire_profile == WireProfile::ChromiumMacOs && self.user_agent == makepad_web_net::SAFARI_USER_AGENT {
            makepad_web_net::CHROMIUM_USER_AGENT
        } else {
            &self.user_agent
        }
    }

    pub fn client_profile(&self) -> makepad_web_net::ClientProfile {
        use makepad_web_net::{ClientProfile, CHROMIUM_MAJOR_VERSION};
        let mut profile = match self.wire_profile {
            WireProfile::SafariMacOs => ClientProfile::safari_macos(),
            WireProfile::ChromiumMacOs => ClientProfile::chromium_macos(CHROMIUM_MAJOR_VERSION),
        };
        profile.user_agent = self.effective_user_agent().to_string();
        profile.accept_language.clone_from(&self.accept_language);
        profile
    }
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            allow_file_urls: false,
            fetch_favicons: false,
            random_bytes: web_apis::system_random,
            wire_profile: WireProfile::SafariMacOs,
            user_agent: makepad_web_net::SAFARI_USER_AGENT.to_string(),
            accept_language: makepad_web_net::SAFARI_ACCEPT_LANGUAGE.to_string(),
            max_import_depth: 4,
            max_subresources: 1024,
            wake: None,
            enable_js: true,
            script_ops_budget: 25_000_000,
            sync_xhr_timeout: std::time::Duration::from_secs(30),
            turn_ops_budget: 25_000_000,
            max_js_heap_bytes: 64 * 1024 * 1024,
            max_call_depth: 256,
            max_microtasks_per_turn: 4_096,
            max_blob_bytes: 64 * 1024 * 1024,
            max_modules_per_document: 256,
            max_module_graph_depth: 64,
            max_fonts_per_document: 64,
            max_font_bytes: 16 << 20,
            max_blob_urls: 256,
            max_animations: 4096,
            max_websockets: 32,
            max_ws_message_bytes: 16 * 1024 * 1024,
            max_timers: 1_024,
            max_dom_nodes: 200_000,
            max_shadow_depth: 32,
            max_custom_elements: 1024,
            max_adopted_stylesheets: 64,
            max_inflight_fetches: 32,
            fetch_workers: 4,
            storage_quota_bytes: 5 * 1024 * 1024,
            shared_cookies: None,
            shared_storage: None,
            shared_idb: Arc::default(),
            shared_cache_storage: Arc::default(),
            shared_sw_registry: Arc::default(),
            skip_service_worker: false,
            enable_ahem_font: false,
            media_backend: None,
            max_video_buffer_bytes: mse_engine::MAX_VIDEO_BUFFER_BYTES,
            max_audio_buffer_bytes: mse_engine::MAX_AUDIO_BUFFER_BYTES,
            web_gpu_policy: WebGpuPolicy::Disabled,
            web_3d_permissions: None,
            gpu_backend: None,
            broadcast_hub: None,
            port_hub: None,
            worker_quota: None,
            max_workers_per_document: DEFAULT_MAX_WORKERS_PER_DOC,
            worker_scope: None,
            clipboard_host: None,
            clipboard_read_policy: Default::default(),
            web_audio_policy: WebAudioPolicy::Disabled,
            web_audio_permissions: None,
            audio_autoplay: AudioAutoplayPolicy::RequireUserGesture,
            #[cfg(feature = "audio")]
            audio_limits: AudioLimits::default(),
            media_device_policy: MediaDevicePolicy::DenyByDefault,
            media_device_host: None,
            rtc_config: RtcPolicyConfig::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FontHandle(pub u64);

/// GPU/renderer resource updates paired with `DisplayList` handles.
/// Decoded off the UI thread by `FetchWorker` so the UI thread never blocks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResourceOp {
    Clear,
    PutFont {
        handle: FontHandle, family: String, weight_min: u16, weight_max: u16, italic: bool,
        unicode_ranges: Vec<(u32,u32)>, sfnt_bytes: Arc<Vec<u8>>,
    },
    SetFontOrder { handles: Vec<FontHandle> },
    RemoveFont { handle: FontHandle },
    PutCanvasRgba { handle: CanvasHandle, width: u32, height: u32, rgba: Vec<u8> },
    RemoveCanvas { handle: CanvasHandle },
    /// A WebGL/WebGPU canvas frame: a shared GPU texture, or RGBA pixels where sharing is
    /// unavailable. Its lease keeps the swapchain slot until the renderer lets go of it.
    PutCanvasGpu { handle: CanvasHandle, surface: GpuCanvasSurface },
    PutImageRgba {
        handle: ImageHandle,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
    PutSvg {
        handle: SvgHandle,
        source: String,
    },
    RemoveSvg {
        handle: SvgHandle,
    },
    PutVideoFrame {
        handle: VideoHandle,
        frame: VideoFrameSurface,
    },
    RemoveVideo {
        handle: VideoHandle,
    },
}

/// Decoded site favicon ready for browser chrome upload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FaviconImage {
    /// Upright pixels, row by row from the top, not premultiplied.
    Rgba { width: u32, height: u32, rgba: Vec<u8> },
    /// An SVG document's source, for the host to rasterize at the size it shows it.
    Svg { source: String },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PageStats {
    pub dom_nodes: usize,
    pub layout_boxes: usize,
    pub display_items: usize,
    pub fonts_loaded: usize,
    pub images_loaded: usize,
    pub stylesheets_loaded: usize,
    pub load_ms: u64,
    pub scripts_executed: usize,
    pub js_ops: u64,
    pub js_errors: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub enum RuntimeEvent {
    Page(PageEvent),
    OpenUrl { url: String, new_tab: bool, initiator: NavigationInitiator },
    Resource(ResourceOp),
    HoverUrlChanged(Option<String>),
    NavigationStateChanged {
        can_go_back: bool,
        can_go_forward: bool,
    },
    StatsUpdated(PageStats),
    /// Page script asked for the camera and/or microphone; answer with
    /// `PageCommand::MediaPermissionDecision { request_id, .. }`.
    MediaPermissionPrompt { request_id: u64, origin: String, audio: bool, video: bool },
    /// The tab's live camera / microphone capture changed (drives the recording indicator).
    MediaCaptureStateChanged(ActiveCaptureState),
    /// The document tried to make an `AudioContext` and its origin has no WebAudio grant;
    /// reported once per document.
    WebAudioBlocked { origin: String },
    /// A realtime `AudioContext` of the document started or stopped running.
    WebAudioActive { origin: String, active: bool },
    /// An unmuted `<audio>` / `<video>` of the document started or stopped playing.
    AudioPlaybackChanged { playing: bool },
    /// A navigation answered with something to save, not show (`Content-Disposition:
    /// attachment`, an `<a download>` link or a type no page can show). The document on
    /// screen stays; the host writes `bytes` under `filename`.
    DownloadRequested {
        id: u64,
        url: String,
        filename: String,
        mime: String,
        bytes: Vec<u8>,
    },
    /// The document's site icon changed (`None` when a new document commits without one yet).
    FaviconChanged(Option<FaviconImage>),
}
