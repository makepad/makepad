#![forbid(unsafe_code)]
//! Owned messages shared by site threads and the browser compositor.

pub mod codec;
pub use codec::{BulkHeader, SITE_WIRE_MAGIC};
/// Process envelope version, shared by all transports. WebMCP extends the
/// nested record schema without changing envelope framing or flow control.
/// Version 8: placements frozen in place (`FreezeTab`, `ThawTab`, `FreezeOutcome`).
/// Version 9: a wheel says what the site does with it (`WheelAct`).
pub const SITE_WIRE_VERSION: u8 = 9;
// Envelopes and nested records share the magic and header layout: an envelope
// read as a record must fail at its version byte, so the two never share a number.
const _: () = assert!(!matches!(SITE_WIRE_VERSION,
    codec::SITE_WIRE_VERSION | codec::WEBMCP_WIRE_VERSION | codec::SCENE_WIRE_VERSION | codec::RENDERER_INIT_WIRE_VERSION));

use crate::{
    DevToolsBoxModel, DevToolsDomSnapshot, DevToolsHighlightGeometry, DevToolsMatchedStyles,
    DevToolsNetEntry, DevToolsSourceEntry, DevToolsStorageKind, DevToolsStyleEntry,
    NavigationInitiator, PageStats, PerfFrameSample, PerfRollingStats, PerfTrace, ResourceOp,
    RuntimeConfig, RuntimeEvent,
};
use makepad_web_net::{Headers, Origin, Url};
use makepad_web_types as wt;
use std::{fmt, net::Ipv4Addr, sync::Arc};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SiteKey(pub String);

impl SiteKey {
    /// Opaque documents use a private placement per tab.
    pub fn owns(&self, url: &str) -> bool {
        self.matches(&Self::from_url(url))
    }

    pub(crate) fn matches(&self, other: &Self) -> bool {
        self == other || (self.0.starts_with("opaque:") && other.0.starts_with("opaque:"))
    }

    pub fn from_url(url: &str) -> Self {
        let Ok(url) = Url::parse(url) else { return Self("opaque:invalid".into()) };
        Self::from_parsed_url(&url)
    }

    pub(crate) fn from_parsed_url(url: &Url) -> Self {
        let origin = url.origin();
        let Origin::Tuple { scheme, host, port } = &origin else {
            return Self(format!("opaque:{}", url.scheme()));
        };
        let mut site = host.as_str();
        if !host.starts_with('[') && host.contains('.') && host.parse::<Ipv4Addr>().is_err() {
            // The shortest same-site suffix is the registrable domain under the net crate's PSL.
            for (i, _) in host.match_indices('.').rev() {
                let candidate = &host[i + 1..];
                if !candidate.is_empty() && origin.same_site(&Origin::Tuple {
                    scheme: scheme.clone(), host: candidate.into(), port: *port,
                }) {
                    site = candidate;
                    break;
                }
            }
        }
        Self(format!("{scheme}://{site}"))
    }
}

#[derive(Clone)]
pub(crate) enum ServiceEndpoint {
    Local,
    Host(Arc<crate::process_transport::HostTransportServices>),
    Channel(Arc<dyn crate::RendererBrokerChannel>),
    Renderer(Arc<crate::process_transport::Client>),
}

impl ServiceEndpoint {
    fn channel(&self) -> Option<Arc<dyn crate::RendererBrokerChannel>> {
        match self {
            Self::Local | Self::Host(_) => None,
            Self::Channel(channel) => Some(channel.clone()),
            Self::Renderer(client) => Some(client.clone()),
        }
    }
}

#[derive(Clone)]
pub struct BrowserServicesHandle {
    pub config: RuntimeConfig,
    pub(crate) endpoint: ServiceEndpoint,
    pub frame_placements: crate::embedded_navigation::FramePlacements,
    pub timezone: Option<String>,
    pub cache_budget: Arc<crate::BfCacheBudget>,
    pub(crate) hsts: Option<Arc<crate::context_fork::ProfileHsts>>,
}

impl BrowserServicesHandle {
    pub fn from_config(config: RuntimeConfig) -> Self {
        Self { config, endpoint: ServiceEndpoint::Local, timezone: None, hsts: None, cache_budget: Arc::default(), frame_placements: Default::default() }
    }

    pub(crate) fn host_transport(&self, network: Arc<dyn makepad_web_net::NetTransport>)
        -> Arc<dyn makepad_web_net::NetTransport> {
        match &self.hsts { Some(policy) => policy.transport(network), None => network }
    }

    pub fn for_sandboxed_renderer(init: crate::RendererInitConfig, broker: Arc<dyn crate::RendererBrokerChannel>) -> Self {
        Self::sandboxed(init, ServiceEndpoint::Channel(broker))
    }

    pub(crate) fn sandboxed(init: crate::RendererInitConfig, endpoint: ServiceEndpoint) -> Self {
        let mut config = RuntimeConfig::from_renderer_init(init);
        config.worker_quota = Some(Arc::default());
        config.port_hub = Some(crate::PortHub::new());
        config.broadcast_hub = Some(crate::BroadcastHub::new());
        let cache_budget = Arc::new(crate::bfcache::CacheBudget::remote(endpoint.channel().expect("renderer channel")));
        Self { endpoint, cache_budget, ..Self::from_config(config) }
    }

    pub fn authorize(&self, id: crate::CapabilityId, op: crate::BrokerOp) -> Result<(), crate::BrokerError> {
        self.endpoint.channel().ok_or_else(|| crate::BrokerError::Unavailable("no broker endpoint".into()))?.authorize(id, op)
    }

    /// A brokered endpoint has a single authenticated profile. Its host's
    /// private storage namespace never crosses that endpoint.
    pub(crate) fn grant_scope(&self, tab_id: u64) -> wt::AiGrantScope {
        if matches!(self.endpoint, ServiceEndpoint::Channel(_) | ServiceEndpoint::Renderer(_)) {
            wt::AiGrantScope { context_id: 0, tab_id }
        } else {
            crate::a11y::grant_scope(&self.config.profile_id, tab_id)
        }
    }

    pub(crate) fn for_wire(&self, wire: u64) -> Self {
        let mut services = self.clone();
        match &self.endpoint {
            ServiceEndpoint::Renderer(client) => services.endpoint = ServiceEndpoint::Renderer(client.on_wire(wire)),
            ServiceEndpoint::Channel(broker) => {
                if let Some(channel) = broker.for_wire(wire) { services.endpoint = ServiceEndpoint::Channel(channel); }
            }
            _ => {}
        }
        services
    }

    pub(crate) fn create_session(&self, viewport: wt::Size, mut config: RuntimeConfig,
        create: fn(wt::Size, RuntimeConfig) -> crate::PageSession) -> crate::PageSession {
        let Some(broker) = self.endpoint.channel() else {
            if let Some(engine) = config.storage_client.as_ref().and_then(|c| c.bound_idb()) {
                config.shared_idb = engine;
            }
            return create(viewport, config);
        };
        // Never dial a socket or use the thread host's profile in the absence
        // of a broker transport. Each document starts with isolated stores.
        let wake = config.wake.take();
        let mut sandbox = RuntimeConfig::from_renderer_init(config.renderer_init());
        // These registries are local to the renderer. Only the IPC client
        // below may reach a database, storage area or host transport.
        sandbox.profile_id = config.storage_client.as_ref().and_then(|c| c.remote_profile(&config.profile_id))
            .unwrap_or(config.profile_id);
        sandbox.shared_sw_registry = config.shared_sw_registry;
        sandbox.shared_cache_storage = config.shared_cache_storage;
        sandbox.worker_quota = config.worker_quota;
        sandbox.port_hub = config.port_hub;
        sandbox.broadcast_hub = config.broadcast_hub;
        sandbox.wake = wake;
        sandbox.frame_responses = config.frame_responses.take();
        sandbox.random_bytes = config.random_bytes;
        sandbox.storage_client = config.storage_client.take();
        if let Some(engine) = sandbox.storage_client.as_ref().and_then(|c| c.bound_idb()) {
            sandbox.shared_idb = engine;
        }
        if let Some(caches) = sandbox.storage_client.as_ref().and_then(|c| c.remote_cache()) {
            sandbox.shared_cache_storage = caches;
        }
        sandbox.ws_transport = Some(Arc::new(DenyNetwork));
        sandbox.rtc_config.enable_webrtc = false;
        if let ServiceEndpoint::Renderer(client) = &self.endpoint { client.install(&mut sandbox); }
        crate::PageSession::with_transport(viewport, sandbox, crate::process_transport::BrokerNetTransport(broker))
    }

    pub fn with_timezone(mut self, timezone: Option<String>) -> Self {
        self.timezone = timezone;
        self
    }
}

struct DenyNetwork;

impl makepad_web_net::NetTransport for DenyNetwork {
    fn round_trip(&self, _: &makepad_web_net::RawHttpRequest, _: &makepad_web_net::NetLimits)
        -> Result<makepad_web_net::RawHttpResponse, makepad_web_net::NetError> {
        Err(makepad_web_net::NetError::Aborted)
    }
}

impl makepad_web_net::WsTransport for DenyNetwork {
    fn connect(&self, _: &Url, _: std::time::Duration)
        -> Result<Box<dyn makepad_web_net::WsStream>, makepad_web_net::WsError> {
        Err(makepad_web_net::WsError::HandshakeFailed("no network grant".into()))
    }
}

#[derive(Clone, Debug, Default)]
pub struct CommittedFrame {
    pub doc_incarnation: u64,
    /// Content clip in CSS pixels, excluding the root's reserved scrollbar gutters.
    pub clip_rect: wt::Rect,
    pub embedded_surfaces: Vec<wt::EmbeddedSurfacePlacement>,
    /// Paint revision within this placement, repeated on acknowledgements with no new paint.
    pub frame_rev: u64,
    pub surface_id: wt::SurfaceId,
    /// Root layout generation used to produce this frame.
    pub layout_gen: u64,
    pub tab_id: u64,
    pub nav_epoch: u64,
    pub cycle_id: u64,
    pub structure_gen: u64,
    /// Latest compositor scroll incorporated into this frame.
    pub ack_scroll_seq: u64,
    /// Latest wheel the compositor left to the site (`SiteCommand::Wheel`) taken in: the inner
    /// scroll offsets in `nested_scroll_rects` include it.
    pub ack_wheel_seq: u64,
    pub viewport: wt::Size,
    pub dpi: f32,
    pub scroll_offset: wt::Point,
    pub content_size: wt::Size,
    /// The root's smallest scroll offset: negative on an axis whose overflow grows to the left
    /// or up (right-to-left, `vertical-rl`, reversed flex); the range is as long as
    /// `content_size` exceeds `viewport`.
    pub min_scroll: wt::Point,
    /// The compositor may move the root scroll of `display_list` itself (by `shift_plan`),
    /// keeping the viewport inside `overscan_rect`, the document rectangle the list covers.
    pub can_shift_scroll: bool,
    pub overscan_rect: wt::Rect,
    /// Viewport-relative regions in which the site may cancel a wheel event: the whole
    /// viewport when any wheel listener could, none otherwise.
    pub non_passive_wheel_rects: Vec<wt::Rect>,
    /// A list compositor forwards wheels for observation even when it scrolls
    /// locally. A scene carries this in its wheel regions.
    pub observes_wheel: bool,
    /// A target that received passive observations can now cancel the
    /// transaction still at this point, even if its box has moved away.
    pub cancelable_wheel: Option<wt::Point>,
    /// The items of `display_list` that follow the root scroll; shared by every frame that
    /// only scrolled the same list.
    pub shift_plan: Arc<makepad_web_paint::ScrollShiftPlan>,
    /// Inner scroll containers and scrollable iframes, whose wheels the site handles.
    pub nested_scroll_rects: Vec<makepad_web_paint::NestedScrollRect>,
    /// Immutable base shared by frames that only move scroll or change opacity.
    /// Empty for a scene placement, where the compositor retains the paint.
    pub display_list: Arc<wt::DisplayList>,
    /// Current PushOpacity values by item index since the base was published. Includes
    /// resets to the base value, so a compositor may skip any intermediate revisions.
    pub opacity: Vec<(usize, f32)>,
    pub perf: Option<(PerfFrameSample, PerfRollingStats)>,
    /// The scene of this frame, for a tab that asked with `SiteCommand::RequestFullScene`:
    /// `None` when nothing a scene reads changed. Its `resource_rev` is one more than the
    /// tab's `SiteEvent::Resources` so far. Across a byte boundary it is the v7 scene frame
    /// sent beside the frame's own.
    pub scene: Option<Arc<wt::SceneCommit>>,
    /// True for a placement whose pixels are only in the scene. The event's
    /// wire version preserves it independently of the companion packet.
    pub scene_required: bool,
}

/// A browser placement starts directly with its intended load. No intermediate blank
/// document can run script or add an entry to the tab's history.
#[derive(Clone, Debug)]
pub enum SiteLoad {
    Navigate { url: String, initiator: Option<NavigationInitiator> },
    Replace(String),
    Html { base_url: String, html: String },
    Traverse(usize),
    Transfer(Arc<NavigationTransfer>),
}

#[derive(Clone, Debug)]
pub struct NavigationTransfer {
    pub(crate) pending: crate::session::Pending,
    pub(crate) response: Result<FetchedDocument, String>,
    /// When the navigation began; unknown from another process.
    pub(crate) started: Option<std::time::Instant>,
}

impl NavigationTransfer {
    /// Whether the navigation adds a history entry or goes to one, leaving the page it starts
    /// from in the history.
    pub fn leaves_entry(&self) -> bool {
        matches!(self.pending.intent, crate::session::Intent::Push | crate::session::Intent::Traverse(_))
    }

    pub(crate) fn destination(&self) -> &Url {
        self.response.as_ref().map_or_else(|_| &self.pending.url, |doc| &doc.final_url)
    }
}

/// The initial request may have followed redirects. The destination consumes the same
/// response exactly once, with its headers and timing intact.
#[derive(Clone, Debug)]
pub(crate) struct FetchedDocument {
    pub bytes: Vec<u8>,
    pub headers: Headers,
    pub content_type: Option<String>,
    pub mime: String,
    pub final_url: Url,
    pub status: u16,
    pub timing: Option<(makepad_web_net::NetTiming, u8, u64)>,
    /// The body, when it still arrives. Only a page of this process can take it: it never travels.
    pub rest: Option<crate::fetch_worker::LiveBody>,
}

impl SiteLoad {
    pub fn url(&self, history: &crate::History) -> Option<String> {
        match self {
            Self::Navigate { url, .. } | Self::Replace(url) => Some(url.clone()),
            Self::Html { base_url, .. } => Some(base_url.clone()),
            Self::Traverse(index) => Some(history.get(*index)?.url.clone()),
            Self::Transfer(t) => Some(t.destination().as_str()),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct EmbeddedFrameRequest {
    pub inline_document: Option<Arc<str>>,
    pub sandbox: Option<String>,
    pub request: crate::embedded_navigation::FrameRequestId,
    pub viewport: wt::Size,
}

#[derive(Clone, Debug)]
pub struct FrameNavigation {
    pub url: Url,
    pub method: String,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct FrameMessage {
    /// None denotes the parent of an independent child.
    pub child: Option<wt::SurfaceId>,
    pub target_origin: String,
    pub payload: crate::WirePayload,
}

/// Whether a physical wheel may reuse this site's transaction target.
/// A chained delta arrives asynchronously and has no physical target here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WheelDispatch {
    Start,
    Continue,
    Chained,
    /// Continue, but a change of heading can reverse a transformed scroll axis.
    ContinueProjected,
    /// Keep a distinct packet when the return route changed or a partial
    /// clamp can turn the remainder on the way back to an ancestor.
    ContinueSeparate,
    ChainedSeparate,
}

impl WheelDispatch {
    pub fn is_chained(self) -> bool { matches!(self, Self::Chained | Self::ChainedSeparate) }

    pub fn continuation(mode: wt::input::WheelCoalescing) -> Self {
        use wt::input::WheelCoalescing::*;
        match mode {
            Axes => Self::Continue,
            Parallel => Self::ContinueProjected,
            Separate => Self::ContinueSeparate,
        }
    }

    pub(crate) fn coalescing(self, previous: Self) -> wt::input::WheelCoalescing {
        use wt::input::WheelCoalescing::*;
        if self.is_chained() != previous.is_chained() { return Separate; }
        match self {
            Self::Start | Self::ContinueSeparate | Self::ChainedSeparate => Separate,
            Self::Continue if matches!(previous, Self::Start | Self::Continue) => Axes,
            _ => Parallel,
        }
    }
}

/// What the site does with a wheel left to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WheelAct {
    /// Dispatch it, and scroll by all of it unless a listener cancels it.
    Scroll,
    /// Dispatch it and scroll nothing. `WheelResult` returns the delta, zero when a listener
    /// canceled it: the browser scrolls by it over the next frames.
    Ask,
    /// Scroll by one frame's part of a wheel an `Ask` let through. Listeners heard it whole.
    Step,
}

#[derive(Clone, Debug)]
pub enum SiteCommand {
    PlaceTab { tab_id: u64, site: SiteKey, history: Arc<crate::History>, documents: u64, load: SiteLoad,
        viewport: wt::Size, dpi: f32, dark: bool, network_tools_open: bool },
    /// `network_tools_open`: whether a Network panel shows the tab from its first request on.
    OpenTab { tab_id: u64, url: String, viewport: wt::Size, dpi: f32, dark: bool, network_tools_open: bool },
    DeliverFrameMessage { tab_id: u64, nav_epoch: u64, source: Option<wt::SurfaceId>, origin: String, target_origin: String, payload: crate::WirePayload },
    CompleteSurfaceLoad { tab_id: u64, nav_epoch: u64, surface_id: wt::SurfaceId },
    NavigateSurface { tab_id: u64, nav_epoch: u64, surface_id: wt::SurfaceId, navigation: FrameNavigation },
    BindSurface { tab_id: u64, nav_epoch: u64, request: crate::embedded_navigation::FrameRequestId, surface_id: wt::SurfaceId },
    CloseTab { tab_id: u64 },
    TraverseTo { tab_id: u64, index: usize },
    OpenFrom { tab_id: u64, url: String, initiator: NavigationInitiator },
    Replace { tab_id: u64, url: String },
    Page { tab_id: u64, cmd: wt::PageCommand },
    Resize { tab_id: u64, width: f32, height: f32, dpi: f32 },
    SetVisible { tab_id: u64, visible: bool },
    SetScrollGestureActive { tab_id: u64, active: bool },
    Popup { tab_id: u64, proxy: u64, origin: String, action: crate::PopupAction },
    /// The inner scrollports moved by one wheel, with any remaining motion
    /// taken by the root. Apply the whole chain before firing scroll events.
    SyncLayerScrolls { tab_id: u64, nav_epoch: u64, doc_incarnation: u64, scroll_seq: u64, root: Option<wt::Point>, layers: Vec<(u32, f32, f32)> },
    DeliverStorageEvent { tab_id: u64, origin: String, key: Option<String>, old_value: Option<String>, new_value: Option<String>, url: String },
    /// The compositor scrolled the displayed document to `(x, y)`. A later
    /// document only takes the sequence. (0, 0) addresses the current one.
    SyncScroll { tab_id: u64, nav_epoch: u64, doc_incarnation: u64, scroll_seq: u64, x: f32, y: f32 },
    /// The compositor's scroll offsets for the tab named by `placement_id`. A message whose
    /// `scroll_epoch` is behind the document's, or meant for another document, only gives
    /// its `scroll_seq`.
    SyncScrolls(wt::SyncScrolls),
    /// The tab's next frame carries a whole scene, and each frame after it the scene's change.
    RequestFullScene { tab_id: u64 },
    /// A wheel left to the displayed document. A later document acknowledges
    /// the sequence without dispatching the event or applying its delta.
    /// A list may have predicted the root movement while an earlier wheel
    /// was out. Acknowledge that movement but place the delta at the site's
    /// actual offset after the earlier wheel.
    Wheel { tab_id: u64, nav_epoch: u64, doc_incarnation: u64, wheel_seq: u64, dispatch: WheelDispatch, act: WheelAct,
        prediction: Option<(u64, wt::Point)>, x: f32, y: f32, dx: f32, dy: f32 },
    /// Dispatch an already handled wheel. Only the compositor's subsequent
    /// scroll synchronisation may move the viewport for this event.
    ObserveWheel { tab_id: u64, nav_epoch: u64, doc_incarnation: u64, dispatch: WheelDispatch, x: f32, y: f32, dx: f32, dy: f32 },
    RenderOpportunity { tab_id: u64, cycle_id: u64, vsync_ns: u64 },
    SetPerfMonitoring { tab_id: u64, enabled: bool },
    /// Whether a Network panel shows the tab: open, its answers keep previews; closed (as a
    /// tab starts), none is made or kept.
    SetNetworkToolsOpen { tab_id: u64, open: bool },
    /// The hidden tab lets go of what it builds again when shown (its last frame, paint and
    /// text caches) and collects its script heap; once it is visible again this does nothing.
    HibernateTab { tab_id: u64 },
    /// The browser keeps the placement while another site's page takes the tab: the page is
    /// frozen in place (hidden, `pagehide` persisted, no timers, frames or wakes) and the site
    /// answers with `SiteEvent::FreezeOutcome`.
    FreezeTab { tab_id: u64 },
    /// The frozen placement takes the tab again at history entry `index` of `history`: it goes
    /// on from where it stopped (`pageshow` persisted, `popstate`). A page the site could not keep
    /// loads the entry again instead.
    ThawTab { tab_id: u64, history: Arc<crate::History>, documents: u64, index: usize,
        viewport: wt::Size, dpi: f32, dark: bool, visible: bool, network_tools_open: bool },
    MemoryPressure(crate::MemoryPressureLevel),
    FontsChanged { generation: u64 },
    SetTimezone { timezone: Option<String> },
    /// Every tab of the site, and each one it opens later, runs hot WebAssembly and JavaScript
    /// natively (`true`) or only in the interpreters, its compiled code released (`false`).
    SetJitEnabled(bool),
    Query { req_id: u64, tab_id: u64, query: SiteQuery },
    Terminate,
}

impl SiteCommand {
    /// A later chrome navigation or Stop supersedes an unconsumed page-initiated handoff.
    pub fn supersedes_navigation(&self) -> bool {
        matches!(self, Self::PlaceTab { .. } | Self::TraverseTo { .. } | Self::ThawTab { .. } | Self::Replace { .. } | Self::OpenFrom { .. } |
            Self::Query { query: SiteQuery::History { .. }, .. } |
            Self::Page { cmd: wt::PageCommand::Navigate { .. } | wt::PageCommand::LoadHtml { .. } |
                wt::PageCommand::Back | wt::PageCommand::Forward | wt::PageCommand::Reload | wt::PageCommand::Stop, .. })
    }
}

#[derive(Clone, Debug)]
pub enum SiteEvent {
    FrameNavigation { tab_id: u64, nav_epoch: u64, navigation: FrameNavigation },
    /// What a wheel left over: in a child document, the part the page around it scrolls by; for
    /// `WheelAct::Ask`, all of it or, canceled, nothing.
    WheelResult { tab_id: u64, nav_epoch: u64, wheel_seq: u64, remainder: wt::Point },
    FrameMessage { tab_id: u64, nav_epoch: u64, message: FrameMessage },
    EmbeddedFrames { tab_id: u64, nav_epoch: u64, frames: Vec<EmbeddedFrameRequest> },
    History { tab_id: u64, command_seq: u64, updates: Vec<crate::history::HistoryUpdate> },
    Navigate { tab_id: u64, command_seq: u64, load: SiteLoad },
    Frame(CommittedFrame),
    Resources { tab_id: u64, nav_epoch: u64, frame_rev: u64, ops: Vec<ResourceOp> },
    Page { tab_id: u64, event: wt::PageEvent },
    Runtime { tab_id: u64, event: RuntimeEvent },
    ChromeSnapshot { tab_id: u64, url: String, title: String, loading: bool,
        can_go_back: bool, can_go_forward: bool, stats: PageStats },
    HoverUrl { tab_id: u64, url: Option<String> },
    NeedsRender { tab_id: u64, has_raf: bool, next_wakeup_ms: Option<u64> },
    /// The site ran render opportunity `cycle_id` (or passed it by, hidden or stale) and sent
    /// no frame for it.
    RenderAck { tab_id: u64, nav_epoch: u64, cycle_id: u64 },
    /// Whether the placement of `FreezeTab` is kept frozen, and about how many bytes its realm
    /// holds. A kept placement can still be let go (`eligible: false`), when news it cannot take
    /// while frozen arrives for it.
    FreezeOutcome { tab_id: u64, document: u64, eligible: bool, approx_bytes: usize },
    QueryReply { req_id: u64, reply: SiteReply },
    /// A turn of the page runs for this long already. `Responsive` tells of its end.
    Unresponsive { tab_id: u64, elapsed_ms: u64 },
    Responsive { tab_id: u64 },
    Crashed { tab_id: u64, reason: String },
}

#[derive(Clone, Debug)]
pub enum SiteQuery {
    WebMcpList,
    WebMcpInvoke(wt::webmcp::WebMcpInvocation),
    WebMcpCancel { call_id: u64 },
    DomSnapshot { max_nodes: usize },
    NodeStyles { node_id: u32 },
    HitTest { point: wt::Point },
    HighlightGeometry { node_id: u32 },
    MatchedRules { node_id: u32 },
    SetInlineStyleAttr { node_id: u32, css_text: String },
    SetInspectedNode { node_id: Option<u32> },
    InspectedNode,
    NetworkSnapshot,
    NetworkEntry { id: u64 },
    SetPreserveNetworkLog { preserve: bool },
    ClearNetworkLog,
    StartPerfRecording,
    StopPerfRecording,
    PerfRolling,
    PerfClear,
    RecordRenderProfile { raster_plan_us: u32, raster_draw_us: u32, gpu_upload_us: u32,
        glyph_hit_pct: f32, image_hit_pct: f32, svg_hit_pct: f32, culled_items: usize, layers: usize },
    Sources,
    SourceContent { id: u64 },
    StorageEntries { kind: DevToolsStorageKind },
    SetStorageEntry { kind: DevToolsStorageKind, key: String, value: String },
    RemoveStorageEntry { kind: DevToolsStorageKind, key: String },
    ClearStorage { kind: DevToolsStorageKind },
    FindInPage { query: String },
    A11ySnapshot { filter: wt::WebA11yFilter },
    A11yDiff { since_snapshot_id: Option<u64>, filter: wt::WebA11yFilter },
    A11yPageState,
    A11yNetworkTail { limit: usize, only_errors: bool, since_id: Option<u64> },
    A11ySettleStatus,
    A11yCheckCondition { condition: wt::AiWaitCondition, options: wt::AiSettleOptions },
    /// Does what assistive technology asks of a part.
    A11yExecute { action: wt::AiBrowserAction },
    /// What each action would reach now, for the host to show and authorize.
    A11yGrant { actions: Vec<wt::AiBrowserAction> },
    /// Does one authorized action, if it still reaches what it was authorized for.
    A11yExecuteGranted { grant: wt::AiActionGrant },
    /// The browser shows `prompt` for the page's document `document` (its history number); a
    /// page that has moved on leaves it out.
    A11yRegisterPermissionPrompt { prompt: wt::AiPermissionPrompt, document: u64 },
    A11yClearPermissionPrompt { prompt_id: u64 },
    /// The page for the operating system's assistive technology.
    A11yOsSnapshot { window: wt::WebA11yWindow },
    /// The tab's JIT: whether it is on and what its backends compiled and ran.
    JitStats,
    RenderWork,
    CreateIsolatedWorld { doc_incarnation: u64 },
    DestroyIsolatedWorld { doc_incarnation: u64, realm_id: u16, realm_incarnation: u64 },
    EvalInWorld { doc_incarnation: u64, realm_id: u16, realm_incarnation: u64, source: String },
    /// None reads the page clock. Some advances it and runs one display turn.
    PageClock { doc_incarnation: u64, advance: Option<std::time::Duration> },
    History { doc_incarnation: u64, action: crate::HistoryAction, index: Option<usize> },
    Custom { kind: String, payload: String },
}

#[derive(Clone, Debug)]
pub enum SiteReply {
    WebMcpTools(Vec<wt::webmcp::WebMcpToolDescriptor>),
    WebMcpResult(wt::webmcp::WebMcpOutcome),
    Done,
    Error(SiteError),
    DomSnapshot(DevToolsDomSnapshot),
    NodeStyles(Vec<DevToolsStyleEntry>, Option<DevToolsBoxModel>),
    HitTest(Option<DevToolsHighlightGeometry>),
    HighlightGeometry(Option<DevToolsHighlightGeometry>),
    MatchedRules(DevToolsMatchedStyles),
    InspectedNode(Option<u32>),
    NetworkSnapshot { revision: u64, entries: Vec<DevToolsNetEntry> },
    NetworkEntry(Option<DevToolsNetEntry>),
    StopPerfRecording(PerfTrace),
    PerfRolling { revision: u64, recording: bool, frames: Vec<PerfFrameSample>, stats: PerfRollingStats },
    Sources(Vec<DevToolsSourceEntry>),
    SourceContent(Option<String>),
    StorageEntries(Vec<(String, String)>),
    SetStorageEntry(Result<(), String>),
    RemoveStorageEntry(bool),
    FindInPage(Vec<wt::Rect>),
    A11ySnapshot(wt::WebA11ySnapshot),
    A11yDiff(wt::WebA11yDiff),
    A11yPageState(wt::AiPageState),
    A11yNetworkTail(Vec<wt::AiNetworkEntry>),
    A11ySettleStatus(wt::AiSettleStatus),
    A11yCheckCondition(bool),
    A11yExecute(Result<wt::AiActionResult, wt::AiActionError>),
    A11yGrant(Vec<Result<wt::AiActionGrant, wt::AiActionError>>),
    A11yOsSnapshot(wt::WebA11ySnapshot),
    JitStats(crate::JitStats),
    RenderWork(crate::RenderWorkStats),
    IsolatedWorld { realm_id: u16, realm_incarnation: u64, doc_incarnation: u64 },
    WorldResult(String),
    PageClock(f64),
    HistoryDone { command_seq: u64 },
    Custom { kind: String, payload: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SiteError {
    Timeout,
    Busy,
    Disconnected,
    Crashed(String),
    TabNotFound(u64),
    ProtocolMismatch { expected: u8, found: u8 },
    InvalidMessage(String),
}

impl fmt::Display for SiteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ProtocolMismatch { expected, found } => write!(f, "expected site protocol {expected}, received {found}"),
            Self::InvalidMessage(reason) => write!(f, "invalid site message: {reason}"),
            Self::Timeout => f.write_str("site query timed out"),
            Self::Busy => f.write_str("site command queue is full"),
            Self::Disconnected => f.write_str("site transport disconnected"),
            Self::Crashed(reason) => write!(f, "site crashed: {reason}"),
            Self::TabNotFound(id) => write!(f, "tab {id} not found"),
        }
    }
}

impl std::error::Error for SiteError {}

/// In-process adapter for exercising the same owned messages a process transport will carry.
/// Reconstructs every command, unsolicited event and synchronous reply from its wire image.
pub struct SerializingSiteTransport(crate::ThreadSiteTransport);

impl SerializingSiteTransport {
    pub fn new(transport: crate::ThreadSiteTransport) -> Self {
        transport.serialize_queues();
        Self(transport)
    }
}

impl crate::SiteTransport for SerializingSiteTransport {
    fn send(&self, cmd: SiteCommand) -> Result<(), SiteError> { self.0.send(cmd) }
    fn try_recv(&self) -> Option<SiteEvent> { self.0.try_recv() }
    fn query_sync(&self, tab_id: u64, query: SiteQuery, timeout: std::time::Duration) -> Result<SiteReply, SiteError> {
        self.0.query_sync(tab_id, query, timeout)
    }
    fn terminate(&self) { self.0.terminate(); }
    fn is_alive(&self) -> bool { self.0.is_alive() }
    fn terminate_detached(&mut self) { self.0.terminate_detached(); }
}
