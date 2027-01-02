#![deny(unsafe_code)]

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
pub mod a11y_computed;
pub mod a11y_diff;
pub mod a11y_settle;
pub mod a11y_tree;
pub mod charset;
pub mod dom_adapter;
pub mod fetch_worker;
pub mod history;
pub mod protocol_check;
pub mod site_host;
pub mod browser_host;
pub mod browser_context;
pub use browser_context::{IsolationMode, BrowsingContextGroup};
pub mod process_transport;
pub mod cookies_broker;
pub mod hub_broker;
pub mod domain_transport;
pub mod android_transport;
mod bfcache;
pub use bfcache::{CacheBudget as BfCacheBudget, MemoryPressureLevel};
pub mod context_fork;
pub use browser_host::*;
pub use context_fork::*;
pub mod site_wire;
mod canvas2d;
mod canvas_filter_js;
mod content_visibility;
mod cssom_extra;
mod cssom_js;
mod cssom_runtime;
mod cssom_view_js;
mod dom_bindings;
mod dom_node_ops;
mod dom_replace;
mod csp;
mod link_header;
mod doc_policy;
pub use doc_policy::{DocPolicy, DocumentPrincipal, EffectivePolicy, SandboxFlags};
mod documents;
mod attributes;
mod ranges;
mod text_metrics_js;
mod text_runs;
mod value_range;
mod traversal;
mod dom_exception;
mod character_data;
mod custom_elements_js;
mod element_internals_js;
mod dom_extra_js;
mod shadow_engines;
mod shadow_js;
mod sri;
mod stream_transfer;
mod streams_js;
mod transform_stream_js;
mod compression_stream_js;
mod console_js;
mod writable_stream_js;
mod elem_bindings;
mod elem_image_map;
mod events_extra;
mod events_js;
mod eventsource_js;
mod favicon;
mod fetch_js;
mod headers_js;
mod xhr_js;
mod font_unit_metrics;
mod fonts_js;
mod frames;
mod frame_proxy;
mod frames_nav;
mod frame_render;
mod frame_input;
mod data_url;
mod hit_test_extra;
mod find_in_page;
mod collections_js;
mod color_scheme;
mod view_changes;
mod html_controls;
mod html_interfaces;
mod web_apis;
mod window_attributes;
mod window_find;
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
mod anchor_used;
mod web_anim_engine;
mod web_anim_js;
mod observers_js;
mod interaction;
mod js_host;
mod page;
mod blob_js;
mod platform_js;
mod pseudo_element_js;
mod navigator_js;
mod webmcp_js;
pub use webmcp_js::valid_webmcp_schema;
mod webnn_js;
mod window_ai_js;
mod media_recorder_js;
mod speech_js;
mod webauthn_js;
pub use webauthn_js::{
    attach_webauthn, WebAuthnCredential, WebAuthnError, WebAuthnHost, WebAuthnOperation, WebAuthnRegistration,
    WebAuthnRequest, WebAuthnResponse,
};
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
mod offscreen_js;
mod mse_engine;
mod mse_js;
mod html_media;
pub use html_media::VideoSourceHandoff;
mod media_stream_player;
#[cfg(feature = "rtc")]
mod rtc_js;
#[cfg(feature = "rtc")]
mod media_devices_js;
#[cfg(feature = "rtc")]
mod rtc_peer_js;
#[cfg(feature = "rtc")]
mod rtc_dc_js;
#[cfg(feature = "rtc")]
mod rtc_events_js;
#[cfg(feature = "rtc")]
mod rtc_rtp_js;
#[cfg(feature = "rtc")]
mod rtc_transport_js;
#[cfg(all(feature = "audio", feature = "rtc"))]
mod rtc_webaudio;
mod media_youtube_apis;
mod modules_js;
mod scripts;
mod script_cache;
pub use script_cache::ScriptCache;

impl ScriptCache {
    /// Keeps the compiled scripts in memory within `bytes`; those on disk stay.
    pub fn limit_memory(&self, bytes: usize) { self.code.set_budget_bytes(bytes); }
}

mod selector_match;
mod selector_query;
mod svg_embed;
mod svg_embed_props;
mod svg_geometry_js;
mod timers;
mod scroll;
mod scroll_fast;
mod scroll_anchor;
mod scroll_snap;
mod svg_geometry;
mod hover_fast;
mod style_inval;
mod style_patch;
mod style_restyle;
mod transform_patch;
mod anim_patch;
mod relayout_local;
mod style_inline;
mod style_parallel;
mod session;
mod session_ext;
mod tree_build;
mod form_build;
mod form_data;
mod focus_js;
mod form_entries;
mod gpu_bridge;
mod platform_subsystems;
mod structured_wire;
mod messaging_js;
mod broadcast_hub;
mod origin_storage;
pub mod embedded_navigation;
mod storage_broker;
pub use storage_broker::{StorageClient, StorageGrant};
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
mod layout_worklet;
mod paint_worklet;
mod paint_worklet_css;
mod paint_worklet_js;
mod view_transitions_capture;
mod view_transitions_css;
mod view_transitions_js;
mod view_transitions_paint;
mod view_transitions_tree;
mod highlight_css;
mod highlight_js;
mod highlight_paint;
mod target_text;
mod cookie_store_js;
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
    BeaconJob, DecodedPayload, FetchCompleted, FetchId, FetchJob, FetchPool, FetchWorkerHandle, NavFetchJob, NavId, PictureSamples,
    ResourceKind,
};
pub use opfs_store::ProfileId;
pub use makepad_web_net::origin::{ProfileTag, StorageNamespace, StoragePartition};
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
pub use page::print::{PrintSettings, PrintedPage, Printout};
pub use session::{navigation::{NavigationInitiator, PopupAction}, PageSession};
pub use platform_subsystems::{JitCounters, JitStats, JIT_SUPPORTED};
pub use site_host::{SiteTextMeasurerOps, SiteTransport, SiteTransportConfig, ThreadSiteTransport};
pub use site_wire::{BrowserServicesHandle, CommittedFrame, SiteCommand, SiteError, SiteEvent, SiteKey, SiteQuery, SiteReply};

use makepad_web_types::{
    self as wt,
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
use makepad_js::bytecode::DEFAULT_MAX_HEAP_BYTES;
pub use origin_storage::OriginStorage;
pub use relayout_local::RenderWorkStats;
pub use makepad_js::HeapStats;
pub use makepad_web_net::{SharedCookieJar, WireProfile};

/// Optional callback invoked by the background fetch worker whenever a fetch
/// completes, so a UI host can call `SignalToUI::set_ui_signal()`.
pub type WakeFn = Arc<dyn Fn() + Send + Sync>;

/// A host that can save streaming downloads. Return false when the writer is gone.
pub type DownloadSink = Arc<dyn Fn(RuntimeEvent, &fetch_worker::DownloadControl) -> bool + Send + Sync>;

#[derive(Clone)]
pub struct RuntimeConfig {
    /// Allow top-level `file://` navigation (desktop mode). Even when true,
    /// subresources loaded by `http://` or `https://` pages are NEVER allowed
    /// to read `file://` URLs.
    pub allow_file_urls: bool,
    /// Let documents of the public network connect to this machine, its link and private networks
    /// (default: false). For pages whose fixtures listen on loopback; a page under a transport of
    /// its own ([`PageSession::with_transport`]) is never restricted.
    pub allow_local_network: bool,
    /// The most memory one Argon2 derivation of `SubtleCrypto` may take, in KiB (default: 64 MiB).
    pub max_argon2_memory_kib: u32,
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
    /// A blocking sink called only by network workers. A slow disk backpressures
    /// the socket directly, without queuing file contents on the page or UI.
    pub download_sink: Option<DownloadSink>,
    pub enable_js: bool,
    /// Start each document's page clock at zero and advance it only on host requests.
    pub deterministic_clock: bool,
    /// Compile hot WebAssembly and JavaScript to native code through the Relax backend (default:
    /// false). Off, no JIT backend is made and no executable page is mapped; without the `jit`
    /// feature, or on a host other than a supported 64-bit target, it changes nothing.
    /// [`PageSession::set_jit_enabled`] switches a live session.
    pub jit_enabled: bool,
    /// Shared live profile gate overriding `jit_enabled` for newly spawned workers and service
    /// workers (`None` in standalone `PageSession` tests).
    #[doc(hidden)]
    pub jit_gate: Option<Arc<std::sync::atomic::AtomicBool>>,
    pub script_ops_budget: u64,
    /// Longest a synchronous Window XHR may hold its script turn, including queue time.
    pub sync_xhr_timeout: std::time::Duration,
    pub turn_ops_budget: u64,
    /// Longest one script turn may run before it is aborted, as a browser stops an
    /// unresponsive page (`None`: no limit, as for workers).
    pub turn_time_budget: Option<std::time::Duration>,
    /// Safepoints one audio worklet call may pass: the render thread cannot wait out a turn.
    pub worklet_ops_budget: u64,
    pub max_js_heap_bytes: usize,
    /// Total bytes available for live Canvas2D backing stores in this page.
    pub max_canvas_bytes: usize,
    pub max_call_depth: usize,
    /// Native Rust stack bytes allowed per JS turn; defaults to 1 MiB for 2 MiB test threads
    /// and is raised automatically on larger site worker stacks.
    pub max_native_stack_bytes: usize,
    /// Jobs one microtask checkpoint may run; the turn's time budget already ends an
    /// endless promise chain, so pages default to no count limit.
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
    /// The dial behind `new WebSocket()` in this page, its frames and its workers; `None` uses
    /// [`makepad_web_net::SocketWsTransport`] (TCP, and TLS with Web PKI verification).
    pub ws_transport: Option<Arc<dyn makepad_web_net::WsTransport>>,
    pub max_timers: usize,
    /// Live DOM nodes, including detached trees. The default budgets one eighth of the
    /// target's JS heap limit for arena slots, leaving room for side tables, text and layout.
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
    /// Trusted browser profiles can warm the script cache from encrypted storage.
    pub script_cache: Option<Arc<ScriptCache>>,
    pub shared_idb: Arc<IdbEngine>,
    pub profile_id: Arc<ProfileId>,
    /// The profile's `caches`, shared by its tabs, workers and service workers.
    pub shared_cache_storage: Arc<CacheStorageHub>,
    /// The profile's service worker registrations; fetch pools route requests through it.
    pub shared_sw_registry: Arc<ServiceWorkerRegistry>,
    /// Set by the runtime in a service worker's own realm and pool: its fetches skip every
    /// service worker. `pub` only so `..RuntimeConfig::default()` works outside the crate.
    #[doc(hidden)]
    pub skip_service_worker: bool,
    pub embedded_document: bool,
    pub frame_responses: Option<Arc<embedded_navigation::FrameResponses>>,
    pub storage_client: Option<StorageClient>,
    pub shared_storage: Option<Arc<OriginStorage>>,
    /// Measure the W3C Ahem test font with its exact metrics in layouts
    /// script forces before the first frame (default: false).
    pub enable_ahem_font: bool,
    /// Capability snapshots supplied to isolated renderers at startup.
    pub media_capabilities: wt::media::MediaCodecSupport,
    pub gpu_init: Option<wt::gpu::GpuInitInfo>,
    /// Optional host media decode backend (hardware video decode + realtime audio mixer).
    pub media_backend: Option<Arc<dyn MediaDecodeBackend>>,
    /// Host-provided WebNN contexts. No service is exposed by default.
    pub web_nn: Option<Arc<dyn wt::ai::WebNnBackend>>,
    /// Local inference sessions isolated by browser context and origin.
    pub window_ai: Option<Arc<dyn wt::ai::WindowAiBackend>>,
    /// Host speech recognition and synthesis for authorized documents.
    pub speech: Option<Arc<dyn wt::ai::SpeechBackend>>,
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

// Keep each boundary field in one list for projection and reconstruction. New
// RuntimeConfig fields stay local until explicitly classified.
macro_rules! config_projections {
    (renderer { $($(#[$attr:meta])* $field:ident: $ty:ty = $default:expr,)* }
     host { $($service:ident: $backend:ty,)* }) => {
        /// Settings safe to send to a renderer at startup.
        #[derive(Clone, Debug, PartialEq)]
        pub struct RendererInitConfig {
            $($(#[$attr])* pub $field: $ty,)*
        }

        impl Default for RendererInitConfig {
            fn default() -> Self {
                Self { $($(#[$attr])* $field: $default,)* }
            }
        }

        /// Process-local stores and navigation policy. Has no wire representation.
        #[derive(Clone, Default)]
        pub struct HostServiceBundle {
            $(pub $service: $backend,)*
        }

        impl RuntimeConfig {
            pub fn renderer_init(&self) -> RendererInitConfig {
                RendererInitConfig { $($(#[$attr])* $field: self.$field.clone(),)* }
            }

            pub fn host_services(&self) -> HostServiceBundle {
                HostServiceBundle { $($service: self.$service.clone(),)* }
            }

            pub fn from_renderer_init(init: RendererInitConfig) -> Self {
                HostServiceBundle::default().in_process(init)
            }
        }

        impl HostServiceBundle {
            /// Only the trusted thread transport may install process-local services.
            pub fn in_process(self, init: RendererInitConfig) -> RuntimeConfig {
                RuntimeConfig {
                    $($(#[$attr])* $field: init.$field,)*
                    $($service: self.$service,)*
                    profile_id: ProfileId::allocate(),
                    storage_client: None,
                    random_bytes: web_apis::system_random,
                    wake: None,
                    jit_gate: None,
                    worker_scope: None,
                }
            }
        }
    };
}

/// The fetch threads a session starts with, from its first request on; its pool grows past them
/// while more requests are in flight. Two on a machine of six cores or fewer, which paints and
/// runs the page on the same cores.
fn default_fetch_workers() -> usize {
    static COUNT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *COUNT.get_or_init(|| std::thread::available_parallelism().map_or(4, |n| if n.get() <= 6 { 2 } else { 4 }))
}

/// The user agent a browser starts with. `MAKEPAD_BROWSER_PROFILE` picks another than the default,
/// which names this browser beside the Chrome release it is compatible with: `chromium` is Chrome's
/// own, `makepad` names this browser alone.
fn default_user_agent() -> &'static str {
    static AGENT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    AGENT.get_or_init(|| {
        let profile = std::env::var("MAKEPAD_BROWSER_PROFILE").ok();
        user_agent_of(profile.as_deref()).unwrap_or_else(|| {
            eprintln!("browser: MAKEPAD_BROWSER_PROFILE={:?} is not \"chromium\" or \"makepad\"; using the default", profile.unwrap_or_default());
            makepad_web_net::BROWSER_USER_AGENT.into()
        })
    })
}

/// The user agent of the named profile; none for a name that is no profile.
fn user_agent_of(profile: Option<&str>) -> Option<String> {
    match profile {
        None | Some("") => Some(makepad_web_net::BROWSER_USER_AGENT.into()),
        Some("chromium") => Some(makepad_web_net::CHROMIUM_USER_AGENT.into()),
        Some("makepad") => Some(makepad_web_net::ClientProfile::makepad().user_agent),
        Some(_) => None,
    }
}

config_projections! {
    renderer {
        max_argon2_memory_kib: u32 = 64 << 10,
        fetch_favicons: bool = false,
        wire_profile: WireProfile = WireProfile::ChromiumMacOs,
        user_agent: String = default_user_agent().to_string(),
        accept_language: String = makepad_web_net::SAFARI_ACCEPT_LANGUAGE.to_string(),
        max_import_depth: u8 = 4,
        max_subresources: usize = 4096,
        enable_js: bool = true,
        deterministic_clock: bool = false,
        jit_enabled: bool = false,
        script_ops_budget: u64 = u64::MAX / 4,
        sync_xhr_timeout: std::time::Duration = std::time::Duration::from_secs(30),
        turn_ops_budget: u64 = u64::MAX / 4,
        turn_time_budget: Option<std::time::Duration> = Some(std::time::Duration::from_secs(10)),
        worklet_ops_budget: u64 = 25_000_000,
        max_js_heap_bytes: usize = DEFAULT_MAX_HEAP_BYTES,
        max_canvas_bytes: usize = 256 << 20,
        max_call_depth: usize = 4096,
        max_native_stack_bytes: usize = 1 << 20,
        max_microtasks_per_turn: usize = usize::MAX,
        max_blob_bytes: usize = 64 * 1024 * 1024,
        max_modules_per_document: usize = 256,
        max_module_graph_depth: usize = 64,
        max_fonts_per_document: usize = 64,
        max_font_bytes: usize = 16 << 20,
        max_blob_urls: usize = 256,
        max_animations: usize = 4096,
        max_websockets: usize = 32,
        max_ws_message_bytes: usize = 16 * 1024 * 1024,
        max_timers: usize = 1_024,
        max_dom_nodes: usize = DEFAULT_MAX_HEAP_BYTES / 8 / std::mem::size_of::<Option<makepad_web_dom::Node>>(),
        max_shadow_depth: usize = 64,
        max_custom_elements: usize = 16_384,
        max_adopted_stylesheets: usize = 1024,
        max_inflight_fetches: usize = 32,
        fetch_workers: usize = default_fetch_workers(),
        storage_quota_bytes: usize = RuntimeConfig::DEFAULT_STORAGE_QUOTA_BYTES,
        skip_service_worker: bool = false,
        embedded_document: bool = false,
        enable_ahem_font: bool = false,
        media_capabilities: wt::media::MediaCodecSupport = Default::default(),
        gpu_init: Option<wt::gpu::GpuInitInfo> = None,
        max_video_buffer_bytes: usize = mse_engine::MAX_VIDEO_BUFFER_BYTES,
        max_audio_buffer_bytes: usize = mse_engine::MAX_AUDIO_BUFFER_BYTES,
        web_gpu_policy: WebGpuPolicy = WebGpuPolicy::Disabled,
        max_workers_per_document: usize = DEFAULT_MAX_WORKERS_PER_DOC,
        clipboard_read_policy: makepad_web_types::ClipboardReadPolicy = Default::default(),
        web_audio_policy: WebAudioPolicy = WebAudioPolicy::Disabled,
        audio_autoplay: AudioAutoplayPolicy = AudioAutoplayPolicy::RequireUserGesture,
        #[cfg(feature = "audio")]
        audio_limits: AudioLimits = AudioLimits::default(),
        media_device_policy: MediaDevicePolicy = MediaDevicePolicy::DenyByDefault,
        rtc_config: RtcPolicyConfig = RtcPolicyConfig::default(),
    }
    host {
        shared_cookies: Option<Arc<SharedCookieJar>>,
        script_cache: Option<Arc<ScriptCache>>,
        shared_idb: Arc<IdbEngine>,
        shared_cache_storage: Arc<CacheStorageHub>,
        shared_sw_registry: Arc<ServiceWorkerRegistry>,
        shared_storage: Option<Arc<OriginStorage>>,
        frame_responses: Option<Arc<embedded_navigation::FrameResponses>>,
        download_sink: Option<DownloadSink>,
        media_backend: Option<Arc<dyn MediaDecodeBackend>>,
        web_nn: Option<Arc<dyn wt::ai::WebNnBackend>>,
        window_ai: Option<Arc<dyn wt::ai::WindowAiBackend>>,
        speech: Option<Arc<dyn wt::ai::SpeechBackend>>,
        web_3d_permissions: Option<Arc<Web3dPermissionStore>>,
        gpu_backend: Option<Arc<dyn GpuBackend>>,
        broadcast_hub: Option<Arc<BroadcastHub>>,
        port_hub: Option<Arc<PortHub>>,
        worker_quota: Option<Arc<OriginWorkerQuota>>,
        clipboard_host: Option<Arc<dyn makepad_web_types::ClipboardHost>>,
        web_audio_permissions: Option<Arc<WebAudioPermissionStore>>,
        media_device_host: Option<Arc<dyn MediaDeviceHost>>,
        ws_transport: Option<Arc<dyn makepad_web_net::WsTransport>>,
        allow_file_urls: bool,
        allow_local_network: bool,
    }
}

/// Requests carry no caller identity. The endpoint supplies its authenticated peer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BrokerOp {
    Network { origin: makepad_web_net::Origin, local: bool, file: bool },
    Clipboard { origin: makepad_web_net::Origin, write: bool },
    Download { origin: makepad_web_net::Origin },
    ReadVideo { tab: TabHandle, frame: FrameId, document: DocIncarnation },
    ReadAudio { tab: TabHandle, frame: FrameId, document: DocIncarnation },
    Storage { areas: StorageAreas, bytes: u64 },
    Gpu { origin: makepad_web_net::Origin, api: Web3dApi, bytes: u64 },
    Capture { origin: makepad_web_net::Origin, kind: MediaDeviceKind, source: u64 },
    Messaging { origin: makepad_web_net::Origin, broadcast: bool },
    ServiceWorker { url: String },
}

impl BrokerOp {
    pub fn permitted_by(&self, scope: &CapabilityScope) -> bool {
        match (self, scope) {
            (Self::Network { origin, local, file }, CapabilityScope::Network {
                origin: allowed, allow_local_network, allow_file_origin, ..
            }) => origin == allowed && (!local || *allow_local_network) && (!file || *allow_file_origin),
            (Self::Clipboard { origin, write }, CapabilityScope::Clipboard { origin: allowed, allow_read, allow_write }) =>
                origin == allowed && if *write { *allow_write } else { *allow_read },
            (Self::Download { origin }, CapabilityScope::Downloads { origin: allowed }) => origin == allowed,
            (Self::Storage { areas, bytes }, CapabilityScope::Storage { areas: allowed, quota_bytes, .. }) =>
                areas.0 != 0 && allowed.contains(*areas) && bytes <= quota_bytes,
            (Self::Gpu { origin, api, bytes }, CapabilityScope::GpuSurfacePool {
                origin: allowed, api: granted, vram_quota_bytes,
            }) => origin == allowed && api == granted && bytes <= vram_quota_bytes,
            (Self::Capture { origin, kind, source }, CapabilityScope::MediaCapture {
                origin: allowed, kind: granted, source_incarnation,
            }) => origin == allowed && kind == granted && source == source_incarnation,
            (Self::Messaging { origin, broadcast }, CapabilityScope::MessagingHub {
                origin: allowed, allow_broadcast, allow_ports,
            }) => origin == allowed && if *broadcast { *allow_broadcast } else { *allow_ports },
            (Self::ServiceWorker { url }, CapabilityScope::ServiceWorker { origin, scope_prefix }) =>
                makepad_web_net::Url::parse(url).is_ok_and(|parsed|
                    &parsed.origin() == origin && parsed.as_str().starts_with(scope_prefix)),
            (Self::ReadAudio { tab, frame, document }, CapabilityScope::AiMediaTap {
                tab_id, frame_id, doc_incarnation, audio: true, ..
            }) => tab == tab_id && frame == frame_id && document == doc_incarnation,
            (Self::ReadVideo { tab, frame, document }, CapabilityScope::AiMediaTap {
                tab_id, frame_id, doc_incarnation, video: true, ..
            }) => tab == tab_id && frame == frame_id && document == doc_incarnation,
            _ => false,
        }
    }
}

pub trait RendererBrokerChannel: Send + Sync {
    fn for_wire(&self, _wire: u64) -> Option<Arc<dyn RendererBrokerChannel>> { None }
    fn cache_reserve(&self, _bytes: usize) -> bool { false }
    fn cache_release(&self, _bytes: usize) {}
    fn network_stream(&self, _: makepad_web_net::StreamRequest, _: makepad_web_net::CancelToken)
        -> Result<makepad_web_net::StreamResponse, makepad_web_net::NetError> {
        Err(makepad_web_net::NetError::Aborted)
    }
    fn network(&self, _: &makepad_web_net::RawHttpRequest, _: &makepad_web_net::NetLimits)
        -> Result<makepad_web_net::RawHttpResponse, makepad_web_net::NetError> {
        Err(makepad_web_net::NetError::Aborted)
    }

    fn authorize(&self, id: CapabilityId, op: BrokerOp) -> Result<(), BrokerError>;
}

impl CapabilityBroker {
    /// Time base for capability deadlines. A new endpoint cannot reset it.
    pub fn capability_time_ms() -> u64 {
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        START.get_or_init(std::time::Instant::now).elapsed().as_millis().try_into().unwrap_or(u64::MAX)
    }

    /// The peer is fixed by the accepting host, outside the renderer protocol.
    pub fn channel(self: &Arc<Self>, peer: AuthenticatedPeer) -> Arc<dyn RendererBrokerChannel> {
        Arc::new(BrokerEndpoint { broker: self.clone(), peer })
    }
}

struct BrokerEndpoint {
    broker: Arc<CapabilityBroker>,
    peer: AuthenticatedPeer,
}

impl RendererBrokerChannel for BrokerEndpoint {
    fn authorize(&self, id: CapabilityId, op: BrokerOp) -> Result<(), BrokerError> {
        self.broker.authorize(self.peer, id, CapabilityBroker::capability_time_ms(), |scope| op.permitted_by(scope))
    }
}

impl RuntimeConfig {
    /// A desktop Chrome on a Mac.
    pub fn chromium_macos() -> Self {
        Self {
            user_agent: makepad_web_net::ClientProfile::chromium_macos(makepad_web_net::CHROMIUM_MAJOR_VERSION).user_agent,
            ..Self::default()
        }
    }

    /// This browser under its own name alone, on the system it runs on.
    pub fn makepad() -> Self {
        Self { user_agent: makepad_web_net::ClientProfile::makepad().user_agent, ..Self::default() }
    }

    /// A desktop Safari on a Mac.
    pub fn safari_macos() -> Self {
        Self {
            wire_profile: WireProfile::SafariMacOs,
            user_agent: makepad_web_net::SAFARI_USER_AGENT.to_string(),
            ..Self::default()
        }
    }

    /// The `User-Agent` the wire profile sends: a stock user agent of the other profile follows
    /// the profile, so switching only `wire_profile` never sends a mixed identity.
    pub fn effective_user_agent(&self) -> &str {
        use makepad_web_net::{ClientProfile, BROWSER_USER_AGENT, SAFARI_USER_AGENT};
        match self.wire_profile {
            WireProfile::ChromiumMacOs if self.user_agent == SAFARI_USER_AGENT => BROWSER_USER_AGENT,
            WireProfile::SafariMacOs if ClientProfile::is_stock_chromium(&self.user_agent) => SAFARI_USER_AGENT,
            _ => &self.user_agent,
        }
    }

    pub fn client_profile(&self) -> makepad_web_net::ClientProfile {
        use makepad_web_net::ClientProfile;
        let user_agent = self.effective_user_agent();
        let mut profile = match self.wire_profile {
            WireProfile::SafariMacOs => ClientProfile { user_agent: user_agent.into(), ..ClientProfile::safari_macos() },
            WireProfile::ChromiumMacOs => ClientProfile::for_user_agent(user_agent),
        };
        profile.accept_language.clone_from(&self.accept_language);
        profile
    }

    /// Whether JIT execution should be active for a newly installed realm (`jit_gate` wins when attached).
    pub fn effective_jit_enabled(&self) -> bool {
        self.jit_gate.as_ref().map_or(self.jit_enabled, |g| g.load(std::sync::atomic::Ordering::Acquire))
    }

    pub const DEFAULT_STORAGE_QUOTA_BYTES: usize = 5 * 1024 * 1024;
}

impl Default for RuntimeConfig {
    fn default() -> Self { Self::from_renderer_init(RendererInitConfig::default()) }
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
    /// Predecoded pixels, when available, and the compressed source for GPU eviction.
    PutImageEncoded {
        handle: ImageHandle,
        width: u32,
        height: u32,
        rgba: Option<Arc<Vec<u8>>>,
        encoded: Arc<Vec<u8>>,
        max_dim: u32,
    },
    RemoveImage { handle: ImageHandle },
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
        /// The display's end of the pictures that follow this one, for the host to take once.
        schedule: VideoSourceHandoff,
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
    WebMcpToolsChanged { doc_incarnation: u64, tool_count: u32 },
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
    /// The final navigation response has headers. Chunks follow in order on
    /// the fetch worker, with exactly one terminal event per started download.
    DownloadStarted { id: u64, url: String, referrer: Option<String>, filename: String, mime: String, total_bytes: Option<u64> },
    DownloadChunk { id: u64, bytes: Vec<u8> },
    DownloadFinished { id: u64 },
    DownloadFailed { id: u64, error: String },
    /// The document's site icon changed (`None` when a new document commits without one yet).
    FaviconChanged(Option<FaviconImage>),
}
