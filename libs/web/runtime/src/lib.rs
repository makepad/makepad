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

pub mod charset;
pub mod dom_adapter;
pub mod fetch_worker;
pub mod history;
mod canvas2d;
mod cssom_js;
mod dom_bindings;
mod documents;
mod attributes;
mod ranges;
mod traversal;
mod dom_exception;
mod character_data;
mod custom_elements_js;
mod dom_extra_js;
mod shadow_js;
mod elem_bindings;
mod events_js;
mod fetch_js;
mod xhr_js;
mod fonts_js;
mod web_apis;
mod ws_js;
mod anim_runtime;
mod observers_js;
mod interaction;
mod js_host;
mod page;
mod blob_js;
mod platform_js;
mod import_map;
mod modules_js;
mod scripts;
mod timers;
mod scroll;
mod session;
mod tree_build;
mod form_build;
mod form_data;

pub use dom_adapter::DomElement;
pub use fetch_worker::{
    BeaconJob, DecodedPayload, FetchCompleted, FetchId, FetchJob, FetchPool, FetchWorkerHandle, NavFetchJob, NavId,
    ResourceKind,
};
pub use history::{History, HistoryEntry};
pub use session::{navigation::NavigationInitiator, PageSession};

use makepad_web_types::{CanvasHandle, ImageHandle, PageEvent, SvgHandle};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
pub use makepad_js::HeapStats;
pub use makepad_web_net::SharedCookieJar;

/// Origin-scoped storage shared by sessions in a profile.
#[derive(Default)]
pub struct OriginStorage(pub Mutex<HashMap<String, BTreeMap<String, String>>>);

impl OriginStorage {
    pub fn new() -> Self { Self::default() }
}

/// Optional callback invoked by the background fetch worker whenever a fetch
/// completes, so a UI host can call `SignalToUI::set_ui_signal()`.
pub type WakeFn = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
pub struct RuntimeConfig {
    /// Allow top-level `file://` navigation (desktop mode). Even when true,
    /// subresources loaded by `http://` or `https://` pages are NEVER allowed
    /// to read `file://` URLs.
    pub allow_file_urls: bool,
    /// Host OS entropy provider shared by the integer views and UUID generator.
    pub random_bytes: fn(&mut [u8]) -> std::io::Result<()>,
    /// User-Agent header sent on HTTP/HTTPS requests, and `navigator.userAgent`.
    pub user_agent: String,
    /// Accept-Language header, and `navigator.language(s)`.
    pub accept_language: String,
    /// Maximum `@import` recursion depth per stylesheet (default: 4).
    pub max_import_depth: u8,
    /// Maximum subresource fetches per navigation (default: 256).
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
    pub shared_storage: Option<Arc<OriginStorage>>,
    /// Measure the W3C Ahem test font with its exact metrics in layouts
    /// script forces before the first frame (default: false).
    pub enable_ahem_font: bool,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            allow_file_urls: false,
            random_bytes: web_apis::system_random,
            user_agent: makepad_web_net::SAFARI_USER_AGENT.to_string(),
            accept_language: makepad_web_net::SAFARI_ACCEPT_LANGUAGE.to_string(),
            max_import_depth: 4,
            max_subresources: 256,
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
            enable_ahem_font: false,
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
}
