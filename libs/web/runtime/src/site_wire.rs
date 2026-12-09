#![forbid(unsafe_code)]
//! Owned messages shared by site threads and the browser compositor.

use crate::{
    DevToolsBoxModel, DevToolsDomSnapshot, DevToolsHighlightGeometry, DevToolsMatchedStyles,
    DevToolsNetEntry, DevToolsSourceEntry, DevToolsStorageKind, DevToolsStyleEntry,
    NavigationInitiator, PageStats, PerfFrameSample, PerfRollingStats, PerfTrace, ResourceOp,
    RuntimeConfig, RuntimeEvent,
};
use makepad_web_net::{Origin, Url};
use makepad_web_types as wt;
use std::{fmt, net::Ipv4Addr, sync::Arc};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SiteKey(pub String);

impl SiteKey {
    pub fn from_url(url: &str) -> Self {
        let Ok(url) = Url::parse(url) else { return Self("opaque:invalid".into()) };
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
pub struct BrowserServicesHandle {
    pub config: RuntimeConfig,
    pub timezone: Option<String>,
}

impl BrowserServicesHandle {
    pub fn from_config(config: RuntimeConfig) -> Self {
        Self { config, timezone: None }
    }

    pub fn with_timezone(mut self, timezone: Option<String>) -> Self {
        self.timezone = timezone;
        self
    }
}

#[derive(Clone, Debug, Default)]
pub struct CommittedFrame {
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
    /// The items of `display_list` that follow the root scroll; shared by every frame that
    /// only scrolled the same list.
    pub shift_plan: Arc<makepad_web_paint::ScrollShiftPlan>,
    /// Inner scroll containers and scrollable iframes, whose wheels the site handles.
    pub nested_scroll_rects: Vec<makepad_web_paint::NestedScrollRect>,
    pub display_list: Arc<wt::DisplayList>,
    pub perf: Option<(PerfFrameSample, PerfRollingStats)>,
}

#[derive(Clone, Debug)]
pub enum SiteCommand {
    OpenTab { tab_id: u64, url: String, viewport: wt::Size, dpi: f32, dark: bool },
    CloseTab { tab_id: u64 },
    OpenFrom { tab_id: u64, url: String, initiator: NavigationInitiator },
    Replace { tab_id: u64, url: String },
    Page { tab_id: u64, cmd: wt::PageCommand },
    Resize { tab_id: u64, width: f32, height: f32, dpi: f32 },
    SetVisible { tab_id: u64, visible: bool },
    SetScrollGestureActive { tab_id: u64, active: bool },
    /// The compositor scrolled the document of `nav_epoch` (0: whichever is current) to
    /// `(x, y)`; a later document only takes the `scroll_seq`.
    SyncScroll { tab_id: u64, nav_epoch: u64, scroll_seq: u64, x: f32, y: f32 },
    /// A wheel the compositor left to the page, numbered so a frame can say it took it in.
    Wheel { tab_id: u64, wheel_seq: u64, x: f32, y: f32, dx: f32, dy: f32 },
    RenderOpportunity { tab_id: u64, cycle_id: u64, vsync_ns: u64 },
    SetPerfMonitoring { tab_id: u64, enabled: bool },
    FontsChanged { generation: u64 },
    SetTimezone { timezone: Option<String> },
    Query { req_id: u64, tab_id: u64, query: SiteQuery },
    Terminate,
}

#[derive(Clone, Debug)]
pub enum SiteEvent {
    Frame(CommittedFrame),
    Resources { tab_id: u64, ops: Vec<ResourceOp> },
    Page { tab_id: u64, event: wt::PageEvent },
    Runtime { tab_id: u64, event: RuntimeEvent },
    ChromeSnapshot { tab_id: u64, url: String, title: String, loading: bool,
        can_go_back: bool, can_go_forward: bool, stats: PageStats },
    HoverUrl { tab_id: u64, url: Option<String> },
    NeedsRender { tab_id: u64, has_raf: bool, next_wakeup_ms: Option<u64> },
    /// The site ran render opportunity `cycle_id` (or passed it by, hidden or stale) and sent
    /// no frame for it.
    RenderAck { tab_id: u64, nav_epoch: u64, cycle_id: u64 },
    QueryReply { req_id: u64, reply: SiteReply },
    Unresponsive { tab_id: u64, elapsed_ms: u64 },
    Crashed { tab_id: u64, reason: String },
}

#[derive(Clone, Debug)]
pub enum SiteQuery {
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
    A11yExecute { action: wt::AiBrowserAction },
    A11yExecuteBatch { actions: Vec<wt::AiBrowserAction>, stop_on_error: bool,
        stop_on_navigation: bool, return_diff: bool },
    A11yRegisterPermissionPrompt { prompt: wt::AiPermissionPrompt },
    A11yClearPermissionPrompt { prompt_id: u64 },
    Custom { kind: String, payload: String },
}

#[derive(Clone, Debug)]
pub enum SiteReply {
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
    A11yExecuteBatch(wt::AiBatchResult),
    Custom { kind: String, payload: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SiteError {
    Timeout,
    Busy,
    Disconnected,
    Crashed(String),
    TabNotFound(u64),
}

impl fmt::Display for SiteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => f.write_str("site query timed out"),
            Self::Busy => f.write_str("site command queue is full"),
            Self::Disconnected => f.write_str("site transport disconnected"),
            Self::Crashed(reason) => write!(f, "site crashed: {reason}"),
            Self::TabNotFound(id) => write!(f, "tab {id} not found"),
        }
    }
}

impl std::error::Error for SiteError {}
