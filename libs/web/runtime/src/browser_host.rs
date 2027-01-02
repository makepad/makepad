#![forbid(unsafe_code)]
//! Browser authority and the headless, in-process host. Renderer requests carry
//! capability IDs. Their identity comes from the authenticated endpoint.

pub use crate::{HostServiceBundle, RendererBrokerChannel, RendererInitConfig};
use crate::context_fork::{
    ForkAdmissionError, ForkOptions, ForkReceipt, RetentionActionReport, RetentionController,
    RetentionPressureReport,
};
use crate::site_wire::SiteLoad;
use crate::web_apis::shows_as;
use crate::{
    BrowserServicesHandle, CommittedFrame, PageSession, ProfileId, RuntimeEvent,
    SiteCommand, SiteError, SiteEvent, SiteKey, SiteQuery, SiteReply, SiteTransport,
    SiteTransportConfig, StorageNamespace, StoragePartition, WakeFn,
};
use makepad_web_net::{origin::SchemefulSite, CancelToken, Origin, Url};
use makepad_web_types as wt;
use wt::webmcp::{WebMcpErrorCode, WebMcpInvocation, WebMcpOutcome, WebMcpToolDescriptor};
use wt::gpu_surface::{
    GpuFenceToken, GpuSurfaceBroker, GpuSurfaceRegistry, InMemorySurfaceBroker, LeaseError,
    SurfaceAccess, SurfaceBrokerStats, SurfaceDenied, SurfaceGrant, SurfaceLeaseToken, SurfaceProducerKind,
    SurfaceSlotId, SurfaceSlotSpec, SurfaceSlotState,
};
use wt::ExternalSurfaceId;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const CAPABILITY_PROTOCOL_VERSION: u16 = 1;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BrowserContextId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ProcessIncarnation(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TabHandle(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FrameId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DocIncarnation(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CapabilityId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct IsolatedWorldId(pub u64);

/// Only an exact match permits reuse. Opaque frames use a fresh nonzero nonce.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ProcessIsolationKey {
    pub context_id: BrowserContextId,
    pub site: SiteKey,
    pub coop_group: u64,
    pub sandbox_nonce: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct StorageAreas(pub u32);

impl StorageAreas {
    pub const LOCAL: Self = Self(1);
    pub const SESSION: Self = Self(1 << 1);
    pub const IDB: Self = Self(1 << 2);
    pub const CACHE_STORAGE: Self = Self(1 << 3);
    pub const OPFS: Self = Self(1 << 4);

    pub fn contains(self, areas: Self) -> bool { self.0 & areas.0 == areas.0 }
}

impl std::ops::BitOr for StorageAreas {
    type Output = Self;
    fn bitor(self, other: Self) -> Self { Self(self.0 | other.0) }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CapabilityScope {
    Storage {
        partition: StoragePartition,
        areas: StorageAreas,
        quota_bytes: u64,
    },
    Network {
        origin: Origin,
        top_site: Option<SchemefulSite>,
        allow_local_network: bool,
        allow_file_origin: bool,
    },
    GpuSurfacePool {
        origin: Origin,
        api: wt::Web3dApi,
        vram_quota_bytes: u64,
    },
    MediaCapture {
        origin: Origin,
        kind: wt::MediaDeviceKind,
        source_incarnation: u64,
    },
    Clipboard {
        origin: Origin,
        allow_read: bool,
        allow_write: bool,
    },
    Downloads {
        origin: Origin,
    },
    MessagingHub {
        origin: Origin,
        allow_broadcast: bool,
        allow_ports: bool,
    },
    ServiceWorker {
        origin: Origin,
        scope_prefix: String,
    },
    /// Permissioned read-only visual/audio frame tap.
    AiMediaTap {
        tab_id: TabHandle,
        frame_id: FrameId,
        doc_incarnation: DocIncarnation,
        video: bool,
        audio: bool,
    },
    /// Invoke one host-approved tool in the document that registered it.
    WebMcpTool {
        tab_id: TabHandle,
        frame_id: FrameId,
        doc_incarnation: DocIncarnation,
        origin: Origin,
        name: String,
    },
    /// Allocate tensors and dispatch graphs within a document's quota.
    WebNn {
        tab_id: TabHandle,
        frame_id: FrameId,
        doc_incarnation: DocIncarnation,
        origin: Origin,
        vram_quota_bytes: u64,
    },
    /// Use one local inference task for the approved document and origin.
    WindowAi {
        tab_id: TabHandle,
        frame_id: FrameId,
        doc_incarnation: DocIncarnation,
        origin: Origin,
        kind: wt::ai::WindowAiTaskKind,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapabilityLifetime {
    /// Auto-revoked when `frame_id` commits a new `doc_incarnation` or unloads.
    Document { frame_id: FrameId, doc_incarnation: DocIncarnation },
    /// Auto-revoked when `tab_id` closes or re-places.
    Tab { tab_id: TabHandle },
    /// Auto-revoked on `BrowserHost::destroy_context`.
    Context,
    /// Auto-revoked on first successful consumption or when `monotonic_ms >= deadline_ms`.
    OneShot { deadline_ms: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapabilityGrant {
    pub id: CapabilityId,
    pub version: u16,
    pub context_id: BrowserContextId,
    pub process_incarnation: ProcessIncarnation,
    pub scope: CapabilityScope,
    pub lifetime: CapabilityLifetime,
    pub revoked: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuthenticatedPeer {
    pub context_id: BrowserContextId,
    pub process_incarnation: ProcessIncarnation,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BrokerError {
    UnsupportedVersion { expected: u16, found: u16 },
    UnknownCapability(CapabilityId),
    Revoked(CapabilityId),
    Expired(CapabilityId),
    PeerMismatch { expected_process: ProcessIncarnation, actual_process: ProcessIncarnation },
    ContextMismatch { expected_context: BrowserContextId, actual_context: BrowserContextId },
    ContextDraining(BrowserContextId),
    ScopeViolation { detail: String },
    QuotaExceeded { limit: u64, requested: u64 },
    Unavailable(String),
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub enum ContextDestroyState {
    #[default]
    Live,
    Draining,
    Terminated,
    Reclaimed,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContextDestroyReport {
    pub context_id: BrowserContextId,
    pub state: ContextDestroyState,
    pub revoked_capabilities: usize,
    pub cancelled_network_streams: usize,
    pub closed_messaging_endpoints: usize,
    pub terminated_workers: usize,
    pub aborted_storage_txs: usize,
    pub released_storage_pins: usize,
    pub stopped_media_captures: usize,
    pub retired_gpu_leases: usize,
    pub cancelled_agent_subscriptions: usize,
    pub killed_processes: usize,
    /// Must all be `0` when `state == ContextDestroyState::Reclaimed`.
    pub residual_live_capabilities: usize,
    pub residual_live_processes: usize,
    pub residual_live_streams: usize,
    pub residual_live_captures: usize,
    pub residual_live_pins: usize,
}

impl ContextDestroyReport {
    pub fn is_clean(&self) -> bool {
        self.state == ContextDestroyState::Reclaimed && self.no_residuals()
    }

    fn no_residuals(&self) -> bool {
        self.residual_live_capabilities == 0
            && self.residual_live_processes == 0
            && self.residual_live_streams == 0
            && self.residual_live_captures == 0
            && self.residual_live_pins == 0
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ContextSpec {
    pub namespace: StorageNamespace,
    pub incognito: bool,
    pub init: RendererInitConfig,
    /// Host-enforced defaults (never passed to renderers as mutable flags).
    pub allow_local_network: bool,
    pub allow_file_urls: bool,
    pub label: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextInfo {
    pub id: BrowserContextId,
    pub namespace: StorageNamespace,
    pub incognito: bool,
    pub parent_fork: Option<BrowserContextId>,
    pub state: ContextDestroyState,
    pub tab_count: usize,
    pub process_count: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TabSpec {
    pub initial_url: String,
    pub viewport: wt::Size,
    pub dpi: f32,
    pub dark: bool,
    pub visible: bool,
}

impl TabSpec {
    /// These settings for a tab at another address.
    fn at(&self, initial_url: String) -> Self {
        let Self { initial_url: _, viewport, dpi, dark, visible } = *self;
        Self { initial_url, viewport, dpi, dark, visible }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TabSummary {
    pub context_id: BrowserContextId,
    pub tab_id: TabHandle,
    pub root_frame_id: FrameId,
    pub url: String,
    pub title: String,
    pub loading: bool,
    pub private_sign_in: bool,
    pub crashed: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FrameNodeInfo {
    pub frame_id: FrameId,
    pub parent_frame_id: Option<FrameId>,
    pub surface_id: wt::SurfaceId,
    pub doc_incarnation: DocIncarnation,
    pub process_incarnation: ProcessIncarnation,
    pub url: String,
    pub origin: Origin,
    pub is_oopif: bool,
    pub placement: Option<wt::EmbeddedSurfacePlacement>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FrameTreeSnapshot {
    pub context_id: BrowserContextId,
    pub tab_id: TabHandle,
    pub root_frame_id: FrameId,
    pub frames: Vec<FrameNodeInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IsolatedWorldSpec {
    pub name: String,
    /// Explicit access policy (e.g. read-only DOM inspection vs event observation).
    pub allow_dom_mutation: bool,
    pub allow_network: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryAction { Back, Forward, Reload, Stop }

impl HistoryAction {
    pub(crate) fn index(self, history: &crate::History) -> Option<usize> {
        let current = history.cursor();
        match self {
            Self::Back => current.checked_sub(1),
            Self::Forward => (current + 1 < history.len()).then_some(current + 1),
            Self::Reload => Some(current),
            Self::Stop => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostEventKind {
    WebMcpToolsChanged { tab_id: TabHandle, frame_id: FrameId, doc_incarnation: DocIncarnation, tool_count: u32 },
    FrameCommitted { tab_id: TabHandle, frame_id: FrameId, surface_id: wt::SurfaceId, frame_rev: u64, doc_incarnation: DocIncarnation },
    NavigationCommitted { tab_id: TabHandle, frame_id: FrameId, doc_incarnation: DocIncarnation, url: String },
    LoadFinished { tab_id: TabHandle, frame_id: FrameId, doc_incarnation: DocIncarnation },
    DomSettled { tab_id: TabHandle, frame_id: FrameId, dom_generation: u64 },
    NetworkActivityChanged { tab_id: TabHandle, inflight: usize },
    ConsoleMessage { tab_id: TabHandle, frame_id: FrameId, level: u8, message: String },
    PopupOpened { opener_tab: TabHandle, new_tab: TabHandle, url: String },
    DownloadEvent { tab_id: TabHandle, download_id: u64, finished: bool, failed: Option<String> },
    PermissionPromptChanged { tab_id: TabHandle, pending_count: usize },
    ProcessCrashed { tab_id: TabHandle, frame_id: FrameId, process: ProcessIncarnation, reason: String },
    ContextDestroyed { context_id: BrowserContextId },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostEvent {
    /// Strictly monotonic per `BrowserContextId`.
    pub seq: u64,
    pub context_id: BrowserContextId,
    pub kind: HostEventKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostError {
    ContextNotFound(BrowserContextId),
    ContextDraining(BrowserContextId),
    TabNotFound(TabHandle),
    FrameNotFound(FrameId),
    PrivateTabRefused,
    NotAuthorized(String),
    ForkFailed(ForkAdmissionError),
    Broker(BrokerError),
    Site(SiteError),
    ResourcePressure(String),
}

/// Explicitly targeted browser operations for UI and headless hosts.
/// Blocking queries belong on a control worker, outside the UI event loop.
pub trait BrowserHost: Send + Sync {
    // --- Context lifecycle & storage-context forking ---
    fn create_context(&self, spec: ContextSpec) -> Result<BrowserContextId, HostError>;
    fn fork_context(&self, parent: BrowserContextId, opts: ForkOptions) -> Result<ForkReceipt, HostError>;
    fn destroy_context(&self, ctx: BrowserContextId) -> Result<ContextDestroyReport, HostError>;
    fn context_info(&self, ctx: BrowserContextId) -> Option<ContextInfo>;
    fn list_contexts(&self) -> Vec<BrowserContextId>;

    // --- Retention & memory pressure ---
    fn retention_pressure(&self, ctx: BrowserContextId) -> Result<RetentionPressureReport, HostError>;
    fn enforce_retention_budget(&self, ctx: BrowserContextId) -> Result<RetentionActionReport, HostError>;

    // --- Tab & frame topology ---
    fn create_tab(&self, ctx: BrowserContextId, spec: TabSpec) -> Result<TabHandle, HostError>;
    fn close_tab(&self, ctx: BrowserContextId, tab: TabHandle) -> Result<(), HostError>;
    fn list_tabs(&self, ctx: BrowserContextId) -> Result<Vec<TabSummary>, HostError>;
    fn navigate(&self, ctx: BrowserContextId, tab: TabHandle, url: String) -> Result<(), HostError>;
    fn frame_tree(&self, ctx: BrowserContextId, tab: TabHandle) -> Result<FrameTreeSnapshot, HostError>;

    // --- Committed frames & event-driven observation ---
    fn latest_frame(&self, ctx: BrowserContextId, tab: TabHandle, frame: FrameId) -> Result<Option<CommittedFrame>, HostError>;
    /// Returns events with `event.seq > since_seq` plus current head `seq` (prevents lost wakeups!).
    fn poll_events(&self, ctx: BrowserContextId, since_seq: u64, limit: usize) -> Result<(u64, Vec<HostEvent>), HostError>;
    /// Registers a non-blocking wakeup callback fired when new events arrive for `ctx`.
    fn set_event_wake(&self, ctx: BrowserContextId, wake: Option<WakeFn>) -> Result<(), HostError>;

    // --- Semantic inspection & host-authorized action decisions ---
    fn a11y_snapshot(&self, ctx: BrowserContextId, tab: TabHandle, frame: FrameId, filter: wt::WebA11yFilter)
        -> Result<wt::WebA11ySnapshot, HostError>;
    fn a11y_diff(&self, ctx: BrowserContextId, tab: TabHandle, frame: FrameId, since_id: Option<u64>, filter: wt::WebA11yFilter)
        -> Result<wt::WebA11yDiff, HostError>;
    fn a11y_page_state(&self, ctx: BrowserContextId, tab: TabHandle, frame: FrameId) -> Result<wt::AiPageState, HostError>;
    fn a11y_settle_status(&self, ctx: BrowserContextId, tab: TabHandle, frame: FrameId) -> Result<wt::AiSettleStatus, HostError>;
    fn a11y_grant(&self, ctx: BrowserContextId, tab: TabHandle, frame: FrameId, actions: &[wt::AiBrowserAction])
        -> Result<Vec<Result<wt::AiActionGrant, wt::AiActionError>>, HostError>;
    fn a11y_execute_granted(&self, ctx: BrowserContextId, tab: TabHandle, frame: FrameId, grant: &wt::AiActionGrant)
        -> Result<Result<wt::AiActionResult, wt::AiActionError>, HostError>;

    // --- Document-scoped WebMCP, after the embedding host's approval decision ---
    fn webmcp_list(&self, ctx: BrowserContextId, tab: TabHandle, frame: FrameId)
        -> Result<Vec<WebMcpToolDescriptor>, HostError>;
    fn webmcp_invoke(&self, ctx: BrowserContextId, tab: TabHandle, frame: FrameId, call: WebMcpInvocation)
        -> Result<WebMcpOutcome, HostError>;
    fn webmcp_cancel(&self, ctx: BrowserContextId, tab: TabHandle, frame: FrameId, call_id: u64)
        -> Result<WebMcpOutcome, HostError>;

    // --- Isolated worlds ---
    fn create_isolated_world(&self, ctx: BrowserContextId, tab: TabHandle, frame: FrameId, spec: IsolatedWorldSpec)
        -> Result<IsolatedWorldId, HostError>;
    fn destroy_isolated_world(&self, ctx: BrowserContextId, world: IsolatedWorldId) -> Result<(), HostError>;

    // --- Shared broker handles ---
    fn gpu_surface_broker(&self) -> Arc<dyn wt::gpu_surface::GpuSurfaceBroker>;
    /// The registry every site's surface reference resolves through.
    fn gpu_surface_registry(&self) -> Arc<dyn wt::gpu_surface::GpuSurfaceRegistry>;
}

#[derive(Default)]
struct GrantTable {
    last_id: u64,
    live: HashMap<CapabilityId, CapabilityGrant>,
    frames: HashMap<(BrowserContextId, FrameId), TabHandle>,
    draining: HashSet<BrowserContextId>,
    owners: HashMap<ProcessIncarnation, BrowserContextId>,
    dead: HashSet<ProcessIncarnation>,
}

impl GrantTable {
    fn check_live(&self, ctx: BrowserContextId) -> Result<(), BrokerError> {
        if self.draining.contains(&ctx) { return Err(BrokerError::ContextDraining(ctx)); }
        Ok(())
    }

    fn revoke(&mut self, matches: impl Fn(&CapabilityGrant) -> bool) -> usize {
        let before = self.live.len();
        self.live.retain(|_, grant| !matches(grant));
        before - self.live.len()
    }
}

/// Only the host holds this registry. Returned grants are descriptive copies.
/// Removing a live entry revokes it forever because IDs never repeat.
#[derive(Default)]
pub struct CapabilityBroker(Mutex<GrantTable>);

impl CapabilityBroker {
    pub fn new() -> Self { Self::default() }

    pub fn bind_frame(&self, ctx: BrowserContextId, tab: TabHandle, frame: FrameId) -> Result<(), BrokerError> {
        let mut table = self.0.lock().unwrap();
        table.check_live(ctx)?;
        if *table.frames.entry((ctx, frame)).or_insert(tab) != tab {
            return Err(BrokerError::ScopeViolation { detail: "frame belongs to another tab".into() });
        }
        Ok(())
    }

    pub fn mint(&self, peer: AuthenticatedPeer, scope: CapabilityScope, lifetime: CapabilityLifetime)
        -> Result<CapabilityGrant, BrokerError>
    {
        let mut table = self.0.lock().unwrap();
        table.check_live(peer.context_id)?;
        if table.dead.contains(&peer.process_incarnation) {
            return Err(BrokerError::Unavailable("renderer terminated".into()));
        }
        if let CapabilityLifetime::Document { frame_id, .. } = lifetime {
            if !table.frames.contains_key(&(peer.context_id, frame_id)) {
                return Err(BrokerError::ScopeViolation { detail: "unbound frame".into() });
            }
        }
        if matches!(scope, CapabilityScope::Network { .. })
            && !matches!(lifetime, CapabilityLifetime::Document { .. } | CapabilityLifetime::OneShot { .. })
        {
            return Err(BrokerError::ScopeViolation { detail: "network grants require a navigation or document".into() });
        }
        if let CapabilityScope::AiMediaTap { tab_id, frame_id, doc_incarnation, .. }
            | CapabilityScope::WebMcpTool { tab_id, frame_id, doc_incarnation, .. }
            | CapabilityScope::WebNn { tab_id, frame_id, doc_incarnation, .. }
            | CapabilityScope::WindowAi { tab_id, frame_id, doc_incarnation, .. } = &scope
        {
            if table.frames.get(&(peer.context_id, *frame_id)) != Some(tab_id)
                || lifetime != (CapabilityLifetime::Document { frame_id: *frame_id, doc_incarnation: *doc_incarnation })
            {
                return Err(BrokerError::ScopeViolation { detail: "grant is outside the live document".into() });
            }
        }
        let owner = *table.owners.entry(peer.process_incarnation).or_insert(peer.context_id);
        if owner != peer.context_id {
            return Err(BrokerError::ContextMismatch { expected_context: owner, actual_context: peer.context_id });
        }
        table.last_id = table.last_id.checked_add(1)
            .ok_or_else(|| BrokerError::Unavailable("capability ID space exhausted".into()))?;
        let grant = CapabilityGrant {
            id: CapabilityId(table.last_id), version: CAPABILITY_PROTOCOL_VERSION,
            context_id: peer.context_id, process_incarnation: peer.process_incarnation,
            scope, lifetime, revoked: false,
        };
        table.live.insert(grant.id, grant.clone());
        Ok(grant)
    }

    /// The scope predicate must be pure. Successful one-shots are consumed
    /// under the same lock as verification, before the caller can act.
    pub fn authorize(&self, peer: AuthenticatedPeer, id: CapabilityId, now_ms: u64,
        check_scope: impl FnOnce(&CapabilityScope) -> bool) -> Result<(), BrokerError>
    {
        let mut table = self.0.lock().unwrap();
        table.check_live(peer.context_id)?;
        let Some(grant) = table.live.get(&id) else {
            return Err(if (1..=table.last_id).contains(&id.0) { BrokerError::Revoked(id) }
                else { BrokerError::UnknownCapability(id) });
        };
        if grant.version != CAPABILITY_PROTOCOL_VERSION {
            return Err(BrokerError::UnsupportedVersion { expected: CAPABILITY_PROTOCOL_VERSION, found: grant.version });
        }
        if grant.context_id != peer.context_id {
            return Err(BrokerError::ContextMismatch { expected_context: grant.context_id, actual_context: peer.context_id });
        }
        if grant.process_incarnation != peer.process_incarnation {
            return Err(BrokerError::PeerMismatch { expected_process: grant.process_incarnation, actual_process: peer.process_incarnation });
        }
        if let CapabilityLifetime::OneShot { deadline_ms } = grant.lifetime {
            if now_ms >= deadline_ms {
                table.live.remove(&id);
                return Err(BrokerError::Expired(id));
            }
        }
        if !check_scope(&grant.scope) {
            return Err(BrokerError::ScopeViolation { detail: "operation outside grant".into() });
        }
        if matches!(grant.lifetime, CapabilityLifetime::OneShot { .. }) {
            table.live.remove(&id);
        }
        Ok(())
    }

    /// The trusted compositor supplies its installed document and frame guard.
    /// The endpoint supplies the peer. Neither is taken from a wire token.
    pub fn acquire_video_tap(&self, peer: AuthenticatedPeer, id: CapabilityId, tab: TabHandle,
        frame: FrameId, document: DocIncarnation, source: &wt::GpuSurfaceLease)
        -> Result<wt::GpuSurfaceLease, BrokerError>
    {
        let token = source.token();
        let request = crate::BrokerOp::ReadVideo { tab, frame, document };
        self.authorize(peer, id, Self::capability_time_ms(), |scope| {
            token.context_id == peer.context_id.0 && token.process_incarnation == peer.process_incarnation.0
                && request.permitted_by(scope)
        })?;
        source.acquire_readonly_tap().map_err(|e| BrokerError::Unavailable(format!("video frame: {e:?}")))
    }

    pub fn revoke_document(&self, ctx: BrowserContextId, frame_id: FrameId, doc_incarnation: DocIncarnation) -> usize {
        self.0.lock().unwrap().revoke(|g| g.context_id == ctx
            && g.lifetime == CapabilityLifetime::Document { frame_id, doc_incarnation })
    }

    pub fn revoke_tab(&self, ctx: BrowserContextId, tab: TabHandle) -> usize {
        let mut table = self.0.lock().unwrap();
        let mut frames = HashSet::new();
        table.frames.retain(|&(context, frame), owner| {
            if context != ctx || *owner != tab { return true; }
            frames.insert(frame);
            false
        });
        table.revoke(|g| g.context_id == ctx && match g.lifetime {
            CapabilityLifetime::Tab { tab_id } => tab == tab_id,
            CapabilityLifetime::Document { frame_id, .. } => frames.contains(&frame_id),
            _ => false,
        })
    }

    pub fn revoke_process(&self, process: ProcessIncarnation) -> usize {
        let mut table = self.0.lock().unwrap();
        table.owners.remove(&process);
        table.dead.insert(process);
        table.revoke(|g| g.process_incarnation == process)
    }

    pub fn revoke_context(&self, ctx: BrowserContextId) -> usize {
        let mut table = self.0.lock().unwrap();
        table.draining.insert(ctx);
        let GrantTable { owners, dead, .. } = &mut *table;
        owners.retain(|&process, owner| {
            if *owner != ctx { return true; }
            dead.insert(process);
            false
        });
        table.frames.retain(|&(context, _), _| context != ctx);
        table.revoke(|g| g.context_id == ctx)
    }

    pub fn live_capabilities(&self, ctx: BrowserContextId) -> usize {
        self.0.lock().unwrap().live.values().filter(|g| g.context_id == ctx).count()
    }
}

impl From<BrokerError> for HostError {
    fn from(error: BrokerError) -> Self { Self::Broker(error) }
}

impl From<SiteError> for HostError {
    fn from(error: SiteError) -> Self { Self::Site(error) }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IsolatedWorld {
    pub id: IsolatedWorldId,
    pub frame_id: FrameId,
    pub doc_incarnation: DocIncarnation,
    pub realm_id: u16,
    pub realm_incarnation: u64,
    pub spec: IsolatedWorldSpec,
}

fn invalid_reply(detail: &str) -> SiteError { SiteError::InvalidMessage(detail.into()) }

pub(crate) const QUERY_TIMEOUT: Duration = Duration::from_secs(3);

/// Bare realms share neither the page's job queue nor its dynamic import hooks.
/// A separate VM is allocated on demand and released with the document.
pub(crate) struct IsolatedRealms {
    js: makepad_js::JsRuntime,
    live: HashSet<(u16, u64)>,
}

fn world_budget(s: &PageSession) -> Option<makepad_js::JsBudget> {
    let page = s.js.as_ref()?;
    let config = &s.config;
    Some(makepad_js::JsBudget {
        ops_remaining: config.script_ops_budget.min(config.turn_ops_budget),
        max_run_time: Some(config.turn_time_budget.unwrap_or(QUERY_TIMEOUT).min(QUERY_TIMEOUT)),
        max_heap_bytes: config.max_js_heap_bytes.saturating_sub(page.heap_stats().allocated_bytes),
        enable_shared_array_buffer: false,
        ..page.budget()
    })
}

pub(crate) fn create_realm(s: &mut PageSession, doc_incarnation: u64) -> SiteReply {
    let Some(budget) = world_budget(s).filter(|_| s.host.document_incarnation() == doc_incarnation) else {
        return SiteReply::Error(invalid_reply("no live document realm"));
    };
    let worlds = s.isolated.get_or_insert_with(|| {
        let mut js = makepad_js::JsRuntime::with_budget(budget);
        let clock = s.host.clock.clone();
        js.set_clock_hook(Some(Box::new(move || clock.date_now())));
        js.set_abort_flag(Some(s.host.js_abort.clone()));
        js.set_console_hook(Some(Box::new(|_, _| {})));
        Box::new(IsolatedRealms { js, live: HashSet::new() })
    });
    worlds.js.set_budget(budget);
    let Ok((id, realm_incarnation)) = worlds.js.with_context(None, |cx| {
        cx.reserve_realm()?;
        let (id, _) = cx.vm.create_realm_id();
        Ok((id, cx.vm.realm_incarnation(id).expect("just allocated")))
    }) else { return SiteReply::Error(SiteError::Busy) };
    if worlds.js.heap_stats().allocated_bytes > budget.max_heap_bytes {
        worlds.js.drop_realm(id);
        worlds.js.collect_garbage(None);
        return SiteReply::Error(SiteError::Busy);
    }
    worlds.live.insert((id.0, realm_incarnation));
    SiteReply::IsolatedWorld { doc_incarnation, realm_id: id.0, realm_incarnation }
}

pub(crate) fn eval_in_world(s: &mut PageSession, doc: u64, realm_id: u16, generation: u64, source: &str) -> SiteReply {
    let Some(budget) = world_budget(s) else { return SiteReply::Error(invalid_reply("no live document realm")) };
    let Some(worlds) = s.isolated.as_mut().filter(|w| s.host.document_incarnation() == doc && w.live.contains(&(realm_id, generation))) else {
        return SiteReply::Error(invalid_reply("stale isolated realm"));
    };
    let js = &mut worlds.js;
    if source.len() > budget.max_heap_bytes.saturating_sub(js.heap_stats().allocated_bytes) {
        return SiteReply::Error(SiteError::Busy);
    }
    js.set_budget(budget);
    let result = js.with_context(None, |cx| {
        let caller = cx.vm.current_realm();
        cx.vm.switch_realm(makepad_js::RealmId(realm_id));
        let eval = makepad_js::JsValue::from_obj(cx.vm.realm.eval_fn);
        let source = cx.vm.new_string(source);
        let mark = cx.root_mark();
        let value = cx.call(eval, makepad_js::JsValue::UNDEFINED, &[source])
            .and_then(|v| { cx.root(v); cx.to_string(v) });
        cx.root_reset(mark);
        cx.vm.switch_realm(caller);
        value.map(|s| SiteReply::WorldResult(s.to_string()))
    });
    // This synchronous inspection API never schedules work beyond its turn.
    js.clear_microtasks();
    let _ = js.take_promise_rejections();
    result.unwrap_or_else(|_| SiteReply::Error(invalid_reply("isolated evaluation failed")))
}

pub(crate) fn destroy_realm(s: &mut PageSession, doc: u64, realm_id: u16, generation: u64) -> SiteReply {
    let Some(worlds) = s.isolated.as_mut().filter(|_| s.host.document_incarnation() == doc) else {
        return SiteReply::Error(invalid_reply("stale isolated document"));
    };
    // Entering the VM also releases its last thrown value, which may root
    // the whole detached realm even after its inspection has failed.
    if !worlds.live.remove(&(realm_id, generation))
        || !worlds.js.with_context(None, |cx| Ok(cx.vm.drop_realm(makepad_js::RealmId(realm_id)))).unwrap_or(false)
    {
        return SiteReply::Error(invalid_reply("stale isolated realm"));
    }
    // Keep the VM's incarnation counter, but release unreferenced realm slots
    // and inspection results even if the document never evaluates again.
    if worlds.live.is_empty() { worlds.js.collect_garbage(None); }
    else { worlds.js.maybe_collect_idle(None, usize::MAX); }
    SiteReply::Done
}

/// Host-owned resources live only as long as their context. The callbacks
/// signal cancellation without joining a worker or waiting for the renderer.
#[derive(Default)]
pub struct ContextResources {
    pub network: Vec<CancelToken>,
    pub ports: Vec<(Arc<crate::PortHub>, crate::PortId)>,
    pub broadcasts: Vec<(Arc<crate::BroadcastHub>, u64)>,
    pub workers: Vec<Box<dyn FnOnce() + Send>>,
    pub storage_transactions: Vec<Box<dyn FnOnce() + Send>>,
    pub storage_grants: Vec<crate::StorageGrant>,
    pub storage_pins: Vec<Box<dyn Send>>,
    pub microphones: Vec<Arc<dyn wt::AudioCaptureHandle>>,
    pub cameras: Vec<Arc<dyn wt::VideoCaptureHandle>>,
    pub subscriptions: Vec<CancelToken>,
}

struct Renderer {
    id: ProcessIncarnation,
    transport: Box<dyn SiteTransport + Sync>,
    placements: crate::embedded_navigation::FramePlacements,
}

impl Drop for Renderer {
    fn drop(&mut self) { self.transport.terminate_detached(); }
}

#[derive(Clone, Copy)]
struct Embed {
    parent: TabHandle,
    request: crate::embedded_navigation::FrameRequestId,
}

struct Tab {
    embed: Option<Embed>,
    responses: Arc<crate::embedded_navigation::FrameResponses>,
    storage: Option<crate::StorageGrant>,
    session_storage: Arc<crate::OriginStorage>,
    summary: TabSummary,
    spec: TabSpec,
    history: Arc<crate::History>,
    documents: u64,
    navigation_command_seq: u64,
    key: ProcessIsolationKey,
    origin: Origin,
    latest: Option<CommittedFrame>,
    network: Option<CapabilityId>,
    grants: Vec<wt::AiActionGrant>,
    worlds: BTreeMap<IsolatedWorldId, IsolatedWorld>,
}

impl Tab {
    fn document(&self) -> DocIncarnation {
        DocIncarnation(self.latest.as_ref().map_or(0, |f| f.doc_incarnation))
    }

    fn check(&self, frame: FrameId) -> Result<(), HostError> {
        if self.summary.root_frame_id != frame { return Err(HostError::FrameNotFound(frame)); }
        if self.summary.private_sign_in { return Err(HostError::PrivateTabRefused); }
        Ok(())
    }

    fn apply_history(&mut self, updates: Vec<crate::history::HistoryUpdate>) {
        use crate::history::HistoryUpdate::*;
        let history = Arc::make_mut(&mut self.history);
        let owns = |entry: &crate::HistoryEntry| owns_history(&self.origin, &self.spec.initial_url, &entry.url);
        for update in updates {
            // A site may see the length of the joint history, never another
            // origin's entries. Preserve that boundary on the return path.
            let next = self.documents.saturating_add(1);
            let valid = |entry: &crate::HistoryEntry| owns(entry) && (entry.document == next
                || history.current().is_some_and(|e| e.document == entry.document && owns(e)));
            let allowed = match &update {
                Push(entry) => valid(entry),
                Set { index, entry } => valid(entry) && history.get(*index).is_some_and(owns),
                Go(index) => history.get(*index).is_some_and(owns),
                Scroll { .. } => history.current().is_some_and(owns),
                Renumber { old, new } => *new == next && history.entries.iter().flatten()
                    .filter(|e| e.document == *old).all(owns),
            };
            if allowed {
                history.apply(update);
                if let Some(entry) = history.current() { self.documents = self.documents.max(entry.document); }
            }
        }
    }
}

fn owns_history(origin: &Origin, initial: &str, url: &str) -> bool {
    match origin {
        Origin::Opaque(_) => initial == url && url == "about:blank",
        _ => Url::parse(url).is_ok_and(|u| u.origin().same_origin(origin)),
    }
}

/// Sharing a namespace shares its stores and worker registries. Browsing
/// groups, renderer processes and sessionStorage stay with the context.
struct StorageProfile {
    id: Arc<ProfileId>,
    incognito: bool,
    hsts: Arc<crate::context_fork::ProfileHsts>,
    services: HostServiceBundle,
    cookie_hosts: Mutex<std::collections::BTreeSet<String>>,
    retention: Arc<Mutex<RetentionController>>,
}

impl StorageProfile {
    fn new(spec: &ContextSpec, retention: Arc<Mutex<RetentionController>>, hsts: Arc<crate::context_fork::ProfileHsts>) -> Self {
        let services = HostServiceBundle {
            worker_quota: Some(Arc::default()),
            shared_cookies: Some(Arc::default()), shared_storage: Some(Arc::new(crate::OriginStorage::new())),
            broadcast_hub: Some(crate::BroadcastHub::new()), port_hub: Some(crate::PortHub::new()),
            ..Default::default()
        };
        Self { id: Arc::new(ProfileId(spec.namespace)), incognito: spec.incognito, hsts,
            services, cookie_hosts: Default::default(), retention }
    }
}

struct WebMcpWaiter {
    process: ProcessIncarnation,
    frame: FrameId,
    ready: std::sync::mpsc::SyncSender<()>,
    reply: Option<SiteReply>,
}

#[derive(Default)]
struct ContextWake {
    callback: Option<WakeFn>,
    calls: HashMap<u64, WebMcpWaiter>,
}

struct Context {
    id: BrowserContextId,
    spec: ContextSpec,
    parent: Option<BrowserContextId>,
    state: ContextDestroyState,
    profile: Arc<StorageProfile>,
    manifest: Option<crate::context_fork::ContextForkManifest>,
    resources: ContextResources,
    tabs: BTreeMap<TabHandle, Tab>,
    // Each placement gets a fresh wire ID. Late replies to a replaced
    // renderer can never update the new frame of the same logical tab.
    routes: HashMap<FrameId, TabHandle>,
    groups: HashMap<u64, crate::BrowsingContextGroup>,
    pending_storage: Option<SiteCommand>,
    storage_events: (std::sync::mpsc::Sender<SiteCommand>, std::sync::mpsc::Receiver<SiteCommand>),
    cache_budget: Arc<crate::bfcache::CacheBudget>,
    processes: HashMap<ProcessIsolationKey, Arc<Renderer>>,
    events: Vec<HostEvent>,
    wake: Arc<Mutex<ContextWake>>,
}

impl Context {
    fn new(id: BrowserContextId, spec: ContextSpec, parent: Option<BrowserContextId>,
        profile: Arc<StorageProfile>) -> Self
    {
        Self {
            id, spec, parent, state: ContextDestroyState::Live, profile, manifest: None, resources: Default::default(),
            groups: HashMap::new(), pending_storage: None, storage_events: std::sync::mpsc::channel(),
            tabs: BTreeMap::new(), routes: HashMap::new(), cache_budget: Arc::default(), processes: HashMap::new(),
            events: Vec::new(), wake: Arc::default(),
        }
    }

    fn tab(&self, tab: TabHandle) -> Result<&Tab, HostError> {
        self.tabs.get(&tab).ok_or(HostError::TabNotFound(tab))
    }

    fn root(&self, mut tab: TabHandle) -> Result<TabHandle, HostError> {
        while let Some(embed) = self.tab(tab)?.embed { tab = embed.parent; }
        Ok(tab)
    }

    fn resolve(&self, tab: TabHandle, frame: FrameId) -> Result<TabHandle, HostError> {
        if self.tab(tab)?.summary.private_sign_in { return Err(HostError::PrivateTabRefused); }
        let Some(&target) = self.routes.get(&frame) else { return Err(HostError::FrameNotFound(frame)) };
        if self.root(target)? != tab { return Err(HostError::FrameNotFound(frame)); }
        Ok(target)
    }

    fn webmcp_allowed(&self, mut target: TabHandle) -> Result<bool, HostError> {
        loop {
            let t = self.tab(target)?;
            if t.summary.private_sign_in || t.summary.crashed.is_some() || t.document().0 == 0
                || !Url::parse(&t.origin.to_string()).is_ok_and(|url|
                    matches!(url.scheme(), "http" | "https") && makepad_web_net::is_potentially_trustworthy(&url))
            {
                return Ok(false);
            }
            let Some(embed) = t.embed else { return Ok(true) };
            let placed = self.tab(embed.parent)?.latest.as_ref().is_some_and(|parent|
                parent.embedded_surfaces.iter().any(|p| p.surface_id.0 == t.summary.root_frame_id.0
                    && p.effective_opacity > 0. && p.visible_clip_rect.width > 0. && p.visible_clip_rect.height > 0.));
            if !placed { return Ok(false); }
            target = embed.parent;
        }
    }

    fn retire_calls(&self, frame: FrameId) {
        self.wake.lock().unwrap().calls.retain(|_, call| call.frame != frame);
    }

    fn event(&mut self, kind: HostEventKind) {
        self.events.push(HostEvent { seq: self.events.len() as u64 + 1, context_id: self.id, kind });
    }

    fn network_scope(&self, origin: Origin, file: bool) -> CapabilityScope {
        CapabilityScope::Network {
            top_site: SchemefulSite::from_origin(&origin), origin,
            allow_file_origin: file && self.spec.allow_file_urls,
            allow_local_network: self.spec.allow_local_network,
        }
    }

    fn accept<const I: bool>(&mut self, host: &BrowserContext<I>, process: ProcessIncarnation, event: SiteEvent) -> Result<(), HostError> {
        if let SiteEvent::QueryReply { req_id, reply } = event {
            let mut state = self.wake.lock().unwrap();
            if let Some(call) = state.calls.get_mut(&req_id) {
                if call.process == process && call.reply.is_none() {
                    call.reply = Some(reply);
                    let _ = call.ready.try_send(());
                }
            }
            return Ok(());
        }
        let wire_id = match &event {
            SiteEvent::Frame(f) => f.tab_id,
            SiteEvent::ChromeSnapshot { tab_id, .. } | SiteEvent::Page { tab_id, .. } | SiteEvent::History { tab_id, .. }
            | SiteEvent::Crashed { tab_id, .. } | SiteEvent::Runtime { tab_id, .. }
            | SiteEvent::EmbeddedFrames { tab_id, .. } | SiteEvent::FrameMessage { tab_id, .. }
            | SiteEvent::FrameNavigation { tab_id, .. } | SiteEvent::Navigate { tab_id, .. } => *tab_id,
            _ => return Ok(()),
        };
        let frame_id = FrameId(wire_id);
        let Some(&tab_id) = self.routes.get(&frame_id) else { return Ok(()) };
        let tab = self.tab(tab_id)?;
        if self.processes[&tab.key].id != process { return Ok(()); }
        let doc = tab.document();
        let top = self.root(tab_id)?;
        let kind = match event {
            SiteEvent::Runtime { event: RuntimeEvent::OpenUrl { url, new_tab, mut initiator }, .. } => {
                if tab.embed.is_some() || !tab.origin.same_origin(&initiator.origin) { return Ok(()); }
                let group = tab.key.coop_group;
                let proxy = initiator.popup_proxy_id;
                if initiator.popup_action != crate::PopupAction::Open {
                    let Some((target, remote)) = proxy.and_then(|id| self.groups.get(&group)?.route(tab_id, id)) else { return Ok(()) };
                    let dest = self.tab(target)?;
                    match &initiator.popup_action {
                        crate::PopupAction::Close if remote == 0 => host.close(self, target)?,
                        crate::PopupAction::Sever if remote == 0 => return Ok(()),
                        crate::PopupAction::Focus | crate::PopupAction::Close => {}
                        action => {
                            if let crate::PopupAction::Message { target_origin, .. } = action {
                                if target_origin != "*" && !shows_as(&dest.origin, target_origin) { return Ok(()); }
                            }
                            self.processes[&dest.key].transport.send(SiteCommand::Popup {
                                tab_id: dest.summary.root_frame_id.0, proxy: remote, origin: tab.origin.to_string(), action: action.clone(),
                            })?;
                            if *action == crate::PopupAction::Sever {
                                self.groups.get_mut(&group).unwrap().remove(tab_id);
                                let group = host.id()?;
                                let key = &mut self.tabs.get_mut(&tab_id).unwrap().key;
                                let renderer = self.processes.remove(key).unwrap();
                                key.coop_group = group;
                                self.processes.insert(key.clone(), renderer);
                            }
                        }
                    }
                    return Ok(());
                }
                let group = if new_tab && initiator.noopener { host.id()? } else { group };
                let target = if !new_tab { tab_id } else {
                    self.groups.get(&group).and_then(|g| g.named(&initiator.target)).unwrap_or(TabHandle(host.id()?))
                };
                if new_tab && !initiator.noopener {
                    initiator.opener_group_id = Some(group);
                    initiator.opener_tab_id = Some(tab_id.0);
                }
                let spec = tab.spec.at(url.clone());
                // Only a popup the opener can reach is registered, under its name.
                let named = proxy.filter(|_| new_tab).map(|proxy| (proxy, initiator.target.clone()));
                let load = SiteLoad::Navigate { url: url.clone(), initiator: Some(initiator) };
                // Until its response policy is known, a popup must not share
                // the opener's process. A COOP split can then rekey it in place.
                let nonce = if new_tab { host.id()? } else { tab.key.sandbox_nonce };
                host.place(self, target, spec, Some(load), group, nonce)?;
                if !new_tab { return Ok(()); }
                if let Some((proxy, name)) = named {
                    self.groups.entry(group).or_insert_with(|| crate::BrowsingContextGroup::new(group))
                        .register(tab_id, target, proxy, &name);
                }
                HostEventKind::PopupOpened { opener_tab: tab_id, new_tab: target, url }
            }
            SiteEvent::EmbeddedFrames { nav_epoch, frames, .. } => {
                return host.place_children(self, tab_id, nav_epoch, frames);
            }
            SiteEvent::FrameMessage { nav_epoch, message, .. } => {
                if tab.latest.as_ref().is_some_and(|f| f.nav_epoch != nav_epoch) { return Ok(()); }
                let destination = match message.child {
                    Some(w) => self.routes.get(&FrameId(w.0)).copied().filter(|id|
                        self.tabs[id].embed.is_some_and(|e| e.parent == tab_id)),
                    None => tab.embed.map(|e| e.parent),
                };
                if let Some(to) = destination {
                    let target = self.tab(to)?;
                    if message.target_origin == "*" || shows_as(&target.origin, &message.target_origin) {
                        self.processes[&target.key].transport.send(SiteCommand::DeliverFrameMessage {
                            tab_id: target.summary.root_frame_id.0, nav_epoch: target.latest.as_ref().map_or(1, |f| f.nav_epoch),
                            source: message.child.is_none().then_some(wt::SurfaceId(wire_id)),
                            origin: tab.origin.to_string(), target_origin: message.target_origin, payload: message.payload,
                        })?;
                    }
                }
                return Ok(());
            }
            SiteEvent::FrameNavigation { navigation, .. } => {
                if let Some(embed) = tab.embed {
                    let parent = self.tab(embed.parent)?;
                    self.processes[&parent.key].transport.send(SiteCommand::NavigateSurface {
                        tab_id: parent.summary.root_frame_id.0, nav_epoch: parent.latest.as_ref().map_or(1, |f| f.nav_epoch),
                        surface_id: wt::SurfaceId(wire_id), navigation,
                    })?;
                }
                return Ok(());
            }
            SiteEvent::History { updates, .. } => {
                self.tabs.get_mut(&tab_id).unwrap().apply_history(updates);
                return Ok(());
            }
            SiteEvent::Navigate { command_seq, load, .. } => {
                if tab.embed.is_some() || command_seq < tab.navigation_command_seq { return Ok(()); }
                let Some(load) = tab.responses.navigation(load) else { return Ok(()) };
                let Some(initial_url) = load.url(&tab.history) else { return Ok(()) };
                let spec = tab.spec.at(initial_url);
                let (group, nonce) = (tab.key.coop_group, tab.key.sandbox_nonce);
                host.place(self, tab_id, spec, Some(load), group, nonce)?;
                return Ok(());
            }
            SiteEvent::Frame(mut frame) => {
                if frame.surface_id != wt::SurfaceId(wire_id) { return Err(invalid_reply("surface owner").into()); }
                let doc_incarnation = DocIncarnation(frame.doc_incarnation);
                let kind = HostEventKind::FrameCommitted {
                    tab_id: top, frame_id, surface_id: frame.surface_id, frame_rev: frame.frame_rev, doc_incarnation,
                };
                if doc != doc_incarnation {
                    let url = tab.summary.url.clone();
                    let file = url.starts_with("file:");
                    let scope = self.network_scope(tab.origin.clone(), file);
                    host.broker.revoke_document(self.id, frame_id, doc);
                    self.retire_calls(frame_id);
                    let grant = host.broker.mint(AuthenticatedPeer { context_id: self.id, process_incarnation: process },
                        scope, CapabilityLifetime::Document { frame_id, doc_incarnation })?;
                    let tab = self.tabs.get_mut(&tab_id).unwrap();
                    tab.network = Some(grant.id);
                    tab.grants.clear();
                    tab.worlds.clear();
                    self.event(HostEventKind::NavigationCommitted { tab_id: top, frame_id, doc_incarnation, url });
                }
                frame.tab_id = top.0;
                self.tabs.get_mut(&tab_id).unwrap().latest = Some(frame);
                kind
            }
            SiteEvent::Page { event: wt::PageEvent::UrlChanged(url), .. } => {
                let tab = self.tabs.get_mut(&tab_id).unwrap();
                tab.grants.clear();
                // A renderer's URL notification cannot change its granted origin.
                if Url::parse(&url).is_ok_and(|u| u.origin().same_origin(&tab.origin)) {
                    tab.summary.url = url;
                }
                return Ok(());
            }
            SiteEvent::ChromeSnapshot { title, url, loading, .. } => {
                let tab = self.tabs.get_mut(&tab_id).unwrap();
                let finished = tab.summary.loading && !loading;
                if Url::parse(&url).is_ok_and(|u| u.origin().same_origin(&tab.origin)) {
                    tab.summary.url = url;
                }
                (tab.summary.title, tab.summary.loading) = (title, loading);
                if !finished { return Ok(()); }
                if let Some(embed) = tab.embed {
                    let parent = self.tab(embed.parent)?;
                    self.processes[&parent.key].transport.send(SiteCommand::CompleteSurfaceLoad {
                        tab_id: parent.summary.root_frame_id.0, nav_epoch: parent.latest.as_ref().map_or(1, |f| f.nav_epoch),
                        surface_id: wt::SurfaceId(wire_id),
                    })?;
                }
                HostEventKind::LoadFinished { tab_id: top, frame_id, doc_incarnation: doc }
            }
            SiteEvent::Page { event: wt::PageEvent::Console { level, message }, .. } =>
                HostEventKind::ConsoleMessage { tab_id: top, frame_id, level, message },
            SiteEvent::Crashed { reason, .. } => {
                host.broker.revoke_process(process);
                self.wake.lock().unwrap().calls.retain(|_, call| call.process != process);
                host.gpu.revoke_process(process.0);
                let affected: Vec<_> = self.tabs.iter().filter_map(|(&id, tab)|
                    (self.processes[&tab.key].id == process).then_some(id)).collect();
                for id in affected {
                    host.close_children(self, id)?;
                    let tab = self.tabs.get_mut(&id).unwrap();
                    tab.summary.crashed = Some(reason.clone());
                    tab.latest = None;
                    tab.storage = None;
                    tab.grants.clear();
                    tab.worlds.clear();
                }
                HostEventKind::ProcessCrashed { tab_id: top, frame_id, process, reason }
            }
            SiteEvent::Runtime { event: RuntimeEvent::WebMcpToolsChanged { doc_incarnation, tool_count }, .. } => {
                if doc_incarnation != doc.0 || self.tab(top)?.summary.private_sign_in { return Ok(()); }
                HostEventKind::WebMcpToolsChanged { tab_id: top, frame_id, doc_incarnation: doc, tool_count }
            }
            SiteEvent::Runtime { event: RuntimeEvent::DownloadStarted { id, .. }, .. } =>
                HostEventKind::DownloadEvent { tab_id, download_id: id, finished: false, failed: None },
            SiteEvent::Runtime { event: RuntimeEvent::DownloadFinished { id }, .. } =>
                HostEventKind::DownloadEvent { tab_id, download_id: id, finished: true, failed: None },
            SiteEvent::Runtime { event: RuntimeEvent::DownloadFailed { id, error }, .. } =>
                HostEventKind::DownloadEvent { tab_id, download_id: id, finished: true, failed: Some(error) },
            _ => return Ok(()),
        };
        self.event(kind);
        Ok(())
    }

    fn drain<const I: bool>(&mut self, host: &BrowserContext<I>) -> Result<(), HostError> {
        while let Some(event) = self.pending_storage.take().or_else(|| self.storage_events.1.try_recv().ok()) {
            let SiteCommand::DeliverStorageEvent { tab_id, .. } = &event else { continue };
            let Some(target) = self.routes.get(&FrameId(*tab_id)) else { continue };
            match self.processes[&self.tabs[target].key].transport.send(event.clone()) {
                Ok(()) | Err(SiteError::Disconnected | SiteError::Crashed(_)) => {}
                Err(SiteError::Busy) => {
                    self.pending_storage = Some(event);
                    break;
                }
                Err(error) => return Err(error.into()),
            }
        }
        let processes: Vec<_> = self.processes.values().cloned().collect();
        for process in processes {
            while let Some(event) = process.transport.try_recv() {
                self.accept(host, process.id, event)?;
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct SurfaceGrants {
    last_handle: u64,
    live: HashMap<ExternalSurfaceId, SurfaceGrant>,
    // A grant racing its process's death must not outlive it.
    dead: HashSet<u64>,
}

/// The host's one GPU surface authority: the lease state machine of every slot and the
/// registry of what each site may name. A site only ever holds an opaque handle this host
/// issued; each use is checked against all seven facts of its grant and against the lease
/// it stands at still holding that frame. Process death drops the grants of that process at
/// once, while reads already on the GPU keep their slots until their fences complete.
pub struct HostGpuSurfaceBroker {
    leases: Arc<InMemorySurfaceBroker>,
    grants: Mutex<SurfaceGrants>,
}

impl Default for HostGpuSurfaceBroker {
    fn default() -> Self { Self::over(Arc::default()) }
}

impl HostGpuSurfaceBroker {
    pub fn new() -> Arc<Self> { Arc::default() }

    /// A broker whose completed destructions reach the HAL owner of the backing allocations.
    pub fn with_reclaimer(reclaim: impl Fn(&[u64]) + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self::over(Arc::new(InMemorySurfaceBroker::with_reclaimer(reclaim))))
    }

    /// Registers grants against an existing lease core, such as a GPU session's.
    pub fn over(leases: Arc<InMemorySurfaceBroker>) -> Self {
        Self { leases, grants: Mutex::default() }
    }

    fn grants(&self) -> std::sync::MutexGuard<'_, SurfaceGrants> {
        self.grants.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn next_handle(&self) -> u64 {
        let mut grants = self.grants();
        grants.last_handle = grants.last_handle.checked_add(1).expect("surface handle space exhausted");
        grants.last_handle
    }

    /// A fresh video handle. Handles are never reused and never derived from a document's ids.
    pub fn issue_video_handle(&self) -> wt::VideoHandle { wt::VideoHandle(self.next_handle()) }

    pub fn issue_canvas_handle(&self) -> wt::CanvasHandle { wt::CanvasHandle(self.next_handle()) }

    pub fn registry(self: &Arc<Self>) -> Arc<dyn GpuSurfaceRegistry> { self.clone() }

    /// `backend` with its devices resolving surface leases through this registry.
    pub fn attach_backend(self: &Arc<Self>, backend: Arc<dyn wt::GpuBackend>) -> Arc<dyn wt::GpuBackend> {
        Arc::new(RegisteredGpuBackend { backend, registry: self.clone() })
    }

    pub fn live_grants(&self) -> usize { self.grants().live.len() }

    pub fn state(&self, slot: SurfaceSlotId) -> Option<SurfaceSlotState> { self.leases.state(slot) }

    // The grant names a frame. It stays usable only while its slot still holds that frame.
    fn lease_is_live(&self, grant: &SurfaceGrant, lease: SurfaceLeaseToken) -> bool {
        lease.context_id == grant.browser_context && match self.leases.state(lease.slot) {
            Some(SurfaceSlotState::Submitted { frame_seq, .. } | SurfaceSlotState::Ready { frame_seq }
                | SurfaceSlotState::CompositorOwned { frame_seq, .. }) => frame_seq == lease.frame_seq,
            _ => false,
        }
    }

    /// Revokes the process's grants first, so no use resolves while its leases retire.
    pub fn revoke_process(&self, process_incarnation: u64) -> Vec<u64> {
        GpuSurfaceRegistry::revoke_process(self, process_incarnation);
        self.leases.revoke_process(process_incarnation)
    }

    pub fn revoke_context(&self, context_id: u64) -> Vec<u64> {
        self.grants().live.retain(|_, grant| grant.browser_context != context_id);
        self.leases.revoke_context(context_id)
    }

    pub fn live_allocations_for_context(&self, context_id: u64) -> usize {
        self.leases.live_allocations_for_context(context_id)
    }
}

impl GpuSurfaceRegistry for HostGpuSurfaceBroker {
    fn grant(&self, surface: ExternalSurfaceId, grant: SurfaceGrant) {
        let mut grants = self.grants();
        if grants.dead.contains(&grant.process_incarnation) { return; }
        grants.live.insert(surface, grant);
    }

    fn publish(&self, surface: ExternalSurfaceId, resource_gen: u64, lease: Option<SurfaceLeaseToken>) -> Result<(), SurfaceDenied> {
        let mut grants = self.grants();
        let grant = grants.live.get_mut(&surface).ok_or(SurfaceDenied::UnknownSurface)?;
        if resource_gen < grant.resource_gen { return Err(SurfaceDenied::ResourceGen); }
        grant.resource_gen = resource_gen;
        grant.lease = lease;
        Ok(())
    }

    fn resolve(&self, surface: ExternalSurfaceId, access: &SurfaceAccess<'_>) -> Result<SurfaceLeaseToken, SurfaceDenied> {
        let grant = self.grants().live.get(&surface).cloned().ok_or(SurfaceDenied::UnknownSurface)?;
        let lease = grant.verify(access)?;
        if !self.lease_is_live(&grant, lease) { return Err(SurfaceDenied::NoLiveLease); }
        Ok(lease)
    }

    fn revoke(&self, surface: ExternalSurfaceId) { self.grants().live.remove(&surface); }

    fn revoke_process(&self, process_incarnation: u64) {
        let mut grants = self.grants();
        grants.dead.insert(process_incarnation);
        grants.live.retain(|_, grant| grant.process_incarnation != process_incarnation);
    }

    fn revoke_document(&self, placement_id: u64, doc_incarnation: u64) {
        self.grants().live.retain(|_, grant| (grant.placement_id, grant.doc_incarnation) != (placement_id, doc_incarnation));
    }
}

impl GpuSurfaceBroker for HostGpuSurfaceBroker {
    fn create_surface(&self, context: u64, process: u64, producer: SurfaceProducerKind, slots: Vec<SurfaceSlotSpec>)
        -> Result<(wt::GpuSurfaceId, u64), LeaseError> {
        self.leases.create_surface(context, process, producer, slots)
    }

    fn resize_surface(&self, id: wt::GpuSurfaceId, process: u64, slots: Vec<SurfaceSlotSpec>) -> Result<(u64, Vec<u64>), LeaseError> {
        self.leases.resize_surface(id, process, slots)
    }

    fn destroy_surface(&self, id: wt::GpuSurfaceId, process: u64) -> Result<Vec<u64>, LeaseError> {
        self.leases.destroy_surface(id, process)
    }

    fn acquire_for_producer(&self, id: wt::GpuSurfaceId, process: u64) -> Result<SurfaceLeaseToken, LeaseError> {
        self.leases.acquire_for_producer(id, process)
    }

    fn submit_frame(&self, token: SurfaceLeaseToken, fence: GpuFenceToken) -> Result<Vec<u64>, LeaseError> {
        self.leases.submit_frame(token, fence)
    }

    fn abort_producer_slot(&self, token: SurfaceLeaseToken) -> Result<Vec<u64>, LeaseError> {
        self.leases.abort_producer_slot(token)
    }

    fn acquire_for_compositor(&self, id: wt::GpuSurfaceId) -> Result<SurfaceLeaseToken, LeaseError> {
        self.leases.acquire_for_compositor(id)
    }

    fn acquire_readonly_tap(&self, id: wt::GpuSurfaceId) -> Result<SurfaceLeaseToken, LeaseError> {
        self.leases.acquire_readonly_tap(id)
    }

    fn acquire_presented_tap(&self, presented: SurfaceLeaseToken) -> Result<SurfaceLeaseToken, LeaseError> {
        self.leases.acquire_presented_tap(presented)
    }

    fn record_read_fence(&self, slot: SurfaceSlotId, fence: GpuFenceToken) -> Result<(), LeaseError> {
        self.leases.record_read_fence(slot, fence)
    }

    fn release_reader(&self, slot: SurfaceSlotId, fence: Option<GpuFenceToken>) -> Result<Vec<u64>, LeaseError> {
        self.leases.release_reader(slot, fence)
    }

    fn on_fence_complete(&self, fence: GpuFenceToken) -> Vec<u64> { self.leases.on_fence_complete(fence) }
    fn revoke_process(&self, process: u64) -> Vec<u64> { HostGpuSurfaceBroker::revoke_process(self, process) }
    fn revoke_context(&self, context: u64) -> Vec<u64> { HostGpuSurfaceBroker::revoke_context(self, context) }
    fn on_device_lost(&self) -> Vec<u64> { self.leases.on_device_lost() }
    fn stats(&self) -> SurfaceBrokerStats { self.leases.stats() }
    fn live_allocations_for_context(&self, context: u64) -> usize { self.leases.live_allocations_for_context(context) }
}

/// A GPU backend whose devices sample host surfaces through the host registry.
struct RegisteredGpuBackend {
    backend: Arc<dyn wt::GpuBackend>,
    registry: Arc<HostGpuSurfaceBroker>,
}

impl wt::GpuBackend for RegisteredGpuBackend {
    fn adapter_info(&self) -> wt::SanitizedAdapterInfo { self.backend.adapter_info() }
    fn limits(&self) -> wt::GpuLimits { self.backend.limits() }
    fn supports_shader_f16(&self) -> bool { self.backend.supports_shader_f16() }
    fn blends_float32(&self) -> bool { self.backend.blends_float32() }
    fn create_device(&self, origin: &str, api: wt::Web3dApi) -> Result<Box<dyn wt::GpuDevice>, wt::GpuError> {
        self.backend.create_device(origin, api)
    }
    fn destroy_origin(&self, origin: &str) { self.backend.destroy_origin(origin) }
    fn stats_snapshot(&self) -> wt::GpuServiceStats { self.backend.stats_snapshot() }
    fn surface_registry(&self) -> Option<Arc<dyn GpuSurfaceRegistry>> { Some(self.registry.clone()) }
}

#[derive(Default)]
struct Registry {
    contexts: BTreeMap<BrowserContextId, Arc<Mutex<Context>>>,
    namespaces: HashMap<StorageNamespace, (usize, Arc<StorageProfile>)>,
    // Forks can outlive the parent namespace and retain its quota.
    retention: HashMap<StorageNamespace, std::sync::Weak<Mutex<RetentionController>>>,
}

/// Reference implementation for headless control workers. A transport owns
/// each site's sessions and JS heaps. No session or VM enters the registry.
pub struct BrowserContext<const ISOLATED: bool = true> {
    mode: crate::IsolationMode,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    launcher: Option<(fn() -> std::process::Command, Arc<dyn makepad_web_net::NetTransport>)>,
    registry: Mutex<Registry>,
    broker: Arc<CapabilityBroker>,
    idb: makepad_web_idb::IdbBroker,
    gpu: Arc<HostGpuSurfaceBroker>,
}

pub type InProcessBrowserHost = BrowserContext<false>;
pub type IsolatedBrowserHost = BrowserContext<true>;

impl<const I: bool> Default for BrowserContext<I> {
    fn default() -> Self {
        Self::new(HostGpuSurfaceBroker::new())
    }
}

impl IsolatedBrowserHost {
    /// Embed the worker entrypoint in another binary. The host owns the
    /// network transport, including when serving recorded responses.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn with_process_launcher(launch: fn() -> std::process::Command,
        network: Arc<dyn makepad_web_net::NetTransport>) -> Self {
        Self { launcher: Some((launch, network)), ..Self::with_mode(crate::IsolationMode::Process) }
    }

    pub fn with_mode(mode: crate::IsolationMode) -> Self {
        Self { mode, ..Self::default() }
    }
}

impl<const I: bool> BrowserContext<I> {
    pub fn new(gpu: Arc<HostGpuSurfaceBroker>) -> Self {
        Self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            launcher: None,
            mode: if I { crate::IsolationMode::Auto } else { crate::IsolationMode::InProcess },
            registry: Mutex::default(), broker: Arc::default(), idb: Default::default(), gpu,
        }
    }

    pub fn memory_pressure(&self, ctx: BrowserContextId, level: crate::MemoryPressureLevel) -> Result<(), HostError> {
        self.live(ctx, |c| {
            for renderer in c.processes.values() {
                renderer.transport.send(SiteCommand::MemoryPressure(level))?;
            }
            Ok(())
        })
    }

    pub fn capability_broker(&self) -> Arc<CapabilityBroker> { self.broker.clone() }

    /// Scoped endpoint for host-owned clients, including workers that have
    /// no tab. A renderer cannot supply its own origin or namespace.
    pub fn idb_grant(&self, ctx: BrowserContextId, top: &Origin, origin: &Origin)
        -> Result<makepad_web_idb::IdbGrant, HostError>
    {
        self.live(ctx, |c| {
            let partition = c.spec.namespace.storage_partition(top, origin)
                .ok_or_else(|| HostError::NotAuthorized("opaque origin".into()))?;
            self.idb.grant_for_context(&partition, ctx.0).map_err(|e| HostError::NotAuthorized(e.to_string()))
        })
    }

    /// The profile's trusted storage owner publishes committed batches here.
    pub fn storage_commit(&self, ctx: BrowserContextId, changes: BTreeMap<crate::StorageKey, Option<Arc<[u8]>>>)
        -> Result<u64, HostError>
    {
        self.live(ctx, |c| c.profile.retention.lock().unwrap().commit(ctx, changes).map_err(HostError::ForkFailed))
    }

    pub fn storage_read(&self, ctx: BrowserContextId, key: &crate::StorageKey) -> Result<Option<Vec<u8>>, HostError> {
        self.live(ctx, |c| Ok(c.profile.retention.lock().unwrap().read(ctx, key).map(<[u8]>::to_vec)))
    }

    fn id(&self) -> Result<u64, HostError> {
        use std::sync::atomic::Ordering::Relaxed;
        // Multiple hosts may share one GPU service and its revocation table.
        static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        LAST.try_update(Relaxed, Relaxed, |n| n.checked_add(1))
            .map(|n| n + 1).map_err(|_| HostError::ResourcePressure("host ID space exhausted".into()))
    }

    fn handle(&self, id: BrowserContextId) -> Result<Arc<Mutex<Context>>, HostError> {
        self.registry.lock().unwrap().contexts.get(&id).cloned().ok_or(HostError::ContextNotFound(id))
    }

    fn live<T>(&self, id: BrowserContextId, f: impl FnOnce(&mut Context) -> Result<T, HostError>) -> Result<T, HostError> {
        let handle = self.handle(id)?;
        let mut ctx = handle.lock().unwrap();
        if ctx.state != ContextDestroyState::Live { return Err(HostError::ContextDraining(id)); }
        f(&mut ctx)
    }

    /// Register trusted cancellation and release handles. The host takes
    /// ownership only while admission is still open.
    pub fn attach_resources(&self, ctx: BrowserContextId, mut resources: ContextResources) -> Result<(), HostError> {
        self.live(ctx, |c| {
            let r = &mut c.resources;
            r.network.append(&mut resources.network);
            r.ports.append(&mut resources.ports);
            r.broadcasts.append(&mut resources.broadcasts);
            r.workers.append(&mut resources.workers);
            r.storage_transactions.append(&mut resources.storage_transactions);
            r.storage_grants.append(&mut resources.storage_grants);
            r.storage_pins.append(&mut resources.storage_pins);
            r.microphones.append(&mut resources.microphones);
            r.cameras.append(&mut resources.cameras);
            r.subscriptions.append(&mut resources.subscriptions);
            Ok(())
        })
    }

    fn close_children(&self, c: &mut Context, parent: TabHandle) -> Result<(), HostError> {
        let children: Vec<_> = c.tabs.iter().filter_map(|(&id, tab)|
            tab.embed.is_some_and(|e| e.parent == parent).then_some(id)).collect();
        for child in children { self.close(c, child)?; }
        Ok(())
    }

    fn close(&self, c: &mut Context, tab: TabHandle) -> Result<(), HostError> {
        self.close_children(c, tab)?;
        let t = c.tab(tab)?;
        let frame = t.summary.root_frame_id;
        let renderer = &c.processes[&t.key];
        if renderer.transport.is_alive() { renderer.transport.send(SiteCommand::CloseTab { tab_id: frame.0 })?; }
        self.broker.revoke_tab(c.id, tab);
        c.retire_calls(frame);
        c.routes.remove(&frame);
        renderer.placements.remove(frame.0);
        let t = c.tabs.remove(&tab).unwrap();
        if let Some(group) = c.groups.get_mut(&t.key.coop_group) {
            if let Some((opener, proxy)) = group.opener(tab) {
                if let Some(dest) = c.tabs.get(&opener) {
                    let _ = c.processes[&dest.key].transport.send(SiteCommand::Popup {
                        tab_id: dest.summary.root_frame_id.0, proxy, origin: t.origin.to_string(), action: crate::PopupAction::Close,
                    });
                }
            }
            group.remove(tab);
        }
        if !c.tabs.values().any(|other| other.key == t.key) {
            self.broker.revoke_process(renderer.id);
            self.gpu.revoke_process(renderer.id.0);
            renderer.transport.terminate();
            c.processes.remove(&t.key);
        }
        Ok(())
    }

    fn place(&self, c: &mut Context, tab: TabHandle, spec: TabSpec, load: Option<SiteLoad>,
        coop_group: u64, sandbox_nonce: u64) -> Result<TabHandle, HostError>
    {
        self.place_frame(c, tab, spec, load, coop_group, sandbox_nonce, None)
    }

    fn place_frame(&self, c: &mut Context, tab: TabHandle, mut spec: TabSpec, load: Option<SiteLoad>,
        coop_group: u64, sandbox_nonce: u64, embed: Option<Embed>) -> Result<TabHandle, HostError>
    {
        use makepad_web_net::{AddressSpace, Host};
        let mut url = Url::parse(&spec.initial_url).map_err(|e| HostError::NotAuthorized(e.to_string()))?;
        if load.is_none() {
            if let Some(upgrade) = c.profile.hsts.upgrade_cached(&url) {
                spec.initial_url = upgrade.to_string();
                url = upgrade;
            }
        }
        let site = SiteKey::from_parsed_url(&url);
        let policy = load.as_ref().map(crate::embedded_navigation::FrameSandbox::from_load).unwrap_or_default();
        let opaque = policy.opaque();
        let origin = if opaque { Origin::opaque() } else { url.origin() };
        let frame = FrameId(self.id()?);
        let sandbox_nonce = if matches!(origin, Origin::Opaque(_)) { frame.0 } else { sandbox_nonce };
        let mut key = ProcessIsolationKey { context_id: c.id, site, coop_group, sandbox_nonce };
        if c.processes.get(&key).is_some_and(|process| !process.transport.is_alive()) {
            key.sandbox_nonce = frame.0;
        }
        let local = match url.host() {
            Some(Host::Ipv4(ip)) => AddressSpace::of((*ip).into()) != AddressSpace::Public,
            Some(Host::Ipv6(ip)) => AddressSpace::of((*ip).into()) != AddressSpace::Public,
            Some(Host::Domain(name)) => name.trim_end_matches('.') == "localhost" || name.trim_end_matches('.').ends_with(".localhost"),
            None => false,
        };
        let file = url.scheme() == "file";
        if file && !c.spec.allow_file_urls || local && !c.spec.allow_local_network {
            return Err(HostError::NotAuthorized("navigation denied by context policy".into()));
        }
        let process_incarnation = match c.processes.get(&key) {
            Some(process) => process.id,
            None => ProcessIncarnation(self.id()?),
        };
        let peer = AuthenticatedPeer { context_id: c.id, process_incarnation };
        let grant = self.broker.mint(peer, c.network_scope(origin.clone(), file),
            CapabilityLifetime::OneShot { deadline_ms: u64::MAX })?;
        let request = crate::BrokerOp::Network { origin: origin.clone(), local, file };
        self.broker.channel(peer).authorize(grant.id, request)?;
        let renderer = match c.processes.get(&key) {
            Some(process) => process.clone(),
            None => {
                let mut config = c.profile.services.clone().in_process(c.spec.init.clone());
                config.profile_id = c.profile.id.clone();
                if let CapabilityScope::Network { allow_file_origin, allow_local_network, .. } = grant.scope {
                    config.allow_file_urls = allow_file_origin;
                    config.allow_local_network = allow_local_network;
                }
                config.embedded_document = embed.is_some();
                let mut setup = SiteTransportConfig::new(key.site.clone(), BrowserServicesHandle::from_config(config));
                setup.services.cache_budget = c.cache_budget.clone();
                setup.services.hsts = Some(c.profile.hsts.clone());
                let wake = c.wake.clone();
                setup.ui_wake = Some(Arc::new(move || {
                    let callback = {
                        let state = wake.lock().unwrap();
                        // A single outstanding wake covers every queued event.
                        for call in state.calls.values().filter(|c| c.process == process_incarnation) {
                            let _ = call.ready.try_send(());
                        }
                        state.callback.clone()
                    };
                    if let Some(callback) = callback { callback(); }
                }));
                let placements = setup.services.frame_placements.clone();
                let transport: Box<dyn SiteTransport + Sync> = match self.mode {
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    crate::IsolationMode::Process if self.launcher.is_some() => {
                        let (launch, network) = self.launcher.as_ref().unwrap();
                        Box::new(crate::process_transport::ProcessSiteTransport::launch(setup, peer,
                            self.broker.clone(), self.gpu.clone(), network.clone(), launch())?)
                    }
                    mode => mode.spawn(setup, peer, self.broker.clone(), self.gpu.clone())?,
                };
                Arc::new(Renderer { id: process_incarnation, transport, placements })
            }
        };
        let (top, session_storage) = match embed {
            Some(e) => {
                let root = c.tab(c.root(e.parent)?)?;
                (Url::parse(&root.summary.url).map_err(|_| invalid_reply("top URL"))?, root.session_storage.clone())
            }
            None => (url.clone(), c.tabs.get(&tab).map(|t| t.session_storage.clone()).unwrap_or_default()),
        };
        let storage = c.profile.services.shared_storage.as_ref().filter(|_| !opaque).and_then(|store|
            crate::StorageGrant::for_context(c.spec.namespace, &top, &url, store.clone(), session_storage.clone(), c.spec.init.storage_quota_bytes));
        if let Some(grant) = &storage {
            grant.bind_broker(&self.idb, c.id.0).map_err(|e| invalid_reply(&format!("IDB grant: {e:?}")))?;
            let wake = c.wake.clone();
            grant.observe(frame.0, &url, c.storage_events.0.clone(), Arc::new(move || {
                let callback = wake.lock().unwrap().callback.clone();
                if let Some(callback) = callback { callback(); }
            }));
        }
        let responses = renderer.placements.register_document(frame.0, storage.as_ref().map(|g| g.client()), policy);
        let load = load.unwrap_or_else(|| SiteLoad::Navigate { url: spec.initial_url.clone(), initiator: None });
        let (history, documents) = c.tabs.get(&tab).map(|t| (t.history.clone(), t.documents)).unwrap_or_default();
        let site_history = history.for_site(|url| owns_history(&origin, &spec.initial_url, url));
        renderer.transport.send(SiteCommand::PlaceTab {
            tab_id: frame.0, site: key.site.clone(), history: Arc::new(site_history), documents, load,
            viewport: spec.viewport, dpi: spec.dpi, dark: spec.dark, network_tools_open: false,
        })?;
        if !spec.visible {
            if let Err(error) = renderer.transport.send(SiteCommand::SetVisible { tab_id: frame.0, visible: false }) {
                // Close commands bypass the full inbox, so a failed placement
                // cannot leave an invisible session running in a shared site.
                let _ = renderer.transport.send(SiteCommand::CloseTab { tab_id: frame.0 });
                return Err(error.into());
            }
        }
        let private_sign_in = c.tabs.get(&tab).is_some_and(|old| old.summary.private_sign_in);
        if let Some(old) = c.tabs.get(&tab) {
            if old.key == key {
                let prev = old.summary.root_frame_id;
                self.close_children(c, tab)?;
                renderer.placements.remove(prev.0);
                renderer.transport.send(SiteCommand::CloseTab { tab_id: prev.0 })?;
                self.broker.revoke_tab(c.id, tab);
                c.retire_calls(prev);
                c.routes.remove(&prev);
            } else {
                self.close(c, tab)?;
            }
        }
        self.broker.bind_frame(c.id, tab, frame)?;
        if let Origin::Tuple { host, .. } = &origin { c.profile.cookie_hosts.lock().unwrap().insert(host.to_string()); }
        c.routes.insert(frame, tab);
        c.processes.insert(key.clone(), renderer);
        let summary = TabSummary {
            context_id: c.id, tab_id: tab, root_frame_id: frame, url: spec.initial_url.clone(), title: String::new(),
            loading: true, private_sign_in, crashed: None,
        };
        c.tabs.insert(tab, Tab { embed, responses, storage, session_storage, summary, spec, key, origin, latest: None, network: None,
            history, documents, navigation_command_seq: 0, grants: Vec::new(), worlds: BTreeMap::new() });
        Ok(tab)
    }

    fn place_children(&self, c: &mut Context, parent: TabHandle, epoch: u64,
        frames: Vec<crate::site_wire::EmbeddedFrameRequest>) -> Result<(), HostError> {
        let t = c.tab(parent)?;
        let url = Url::parse(&t.summary.url).map_err(|_| invalid_reply("iframe parent"))?;
        let (wire, group, spec) = (t.summary.root_frame_id.0, t.key.coop_group, t.spec.at(String::new()));
        let renderer = c.processes[&t.key].clone();
        let responses = t.responses.clone();
        let mut existing: HashMap<_, _> = c.tabs.iter().filter_map(|(&id, tab)|
            tab.embed.filter(|e| e.parent == parent).map(|e| (e.request, id))).collect();
        for f in frames {
            if let Some(child) = existing.remove(&f.request) {
                let t = c.tab(child)?;
                if f.viewport != t.spec.viewport {
                    c.processes[&t.key].transport.send(SiteCommand::Resize { tab_id: t.summary.root_frame_id.0,
                        width: f.viewport.width, height: f.viewport.height, dpi: spec.dpi })?;
                    c.tabs.get_mut(&child).unwrap().spec.viewport = f.viewport;
                }
                continue;
            }
            let Some(load) = f.consume(&responses, &url) else { continue };
            let Some(initial_url) = load.url(&crate::History::default()) else { continue };
            let child = TabHandle(self.id()?);
            let embed = Embed { parent, request: f.request };
            // A nested A -> B -> A cannot share the root's renderer settings.
            self.place_frame(c, child, TabSpec { viewport: f.viewport, ..spec.at(initial_url) },
                Some(load), group, self.id()?, Some(embed))?;
            let surface_id = wt::SurfaceId(c.tab(child)?.summary.root_frame_id.0);
            if let Err(err) = renderer.transport.send(SiteCommand::BindSurface { tab_id: wire, nav_epoch: epoch,
                request: f.request, surface_id }) {
                self.close(c, child)?;
                return Err(err.into());
            }
        }
        for child in existing.into_values() { self.close(c, child)?; }
        Ok(())
    }

    /// Place host-provided markup through the ordinary site worker, with
    /// explicit browsing-context group and sandbox identity.
    pub fn open_html(&self, ctx: BrowserContextId, spec: TabSpec, html: String,
        coop_group: u64, sandbox_nonce: u64) -> Result<TabHandle, HostError>
    {
        let load = SiteLoad::Html { base_url: spec.initial_url.clone(), html };
        self.live(ctx, |c| self.place(c, TabHandle(self.id()?), spec, Some(load), coop_group, sandbox_nonce))
    }

    pub fn isolated_world(&self, ctx: BrowserContextId, world: IsolatedWorldId) -> Result<IsolatedWorld, HostError> {
        self.live(ctx, |c| {
            c.drain(self)?;
            c.tabs.values().find_map(|tab| tab.worlds.get(&world)).cloned()
                .ok_or_else(|| HostError::NotAuthorized("unknown isolated world".into()))
        })
    }

    /// Only browser-issued worlds of this exact placement can run a script.
    pub fn eval_in_world(&self, ctx: BrowserContextId, tab: TabHandle, frame: FrameId, doc: DocIncarnation,
        world: IsolatedWorldId, source: &str) -> Result<String, HostError>
    {
        let w = self.live(ctx, |c| {
            c.drain(self)?;
            let t = c.tab(c.resolve(tab, frame)?)?;
            t.worlds.get(&world).filter(|w| w.doc_incarnation == doc && t.document() == doc
                && !w.spec.allow_network && !w.spec.allow_dom_mutation).cloned()
                .ok_or_else(|| HostError::NotAuthorized("world does not belong to this document".into()))
        })?;
        match self.query(ctx, tab, frame, SiteQuery::EvalInWorld {
            doc_incarnation: doc.0, realm_id: w.realm_id, realm_incarnation: w.realm_incarnation, source: source.into(),
        })? {
            SiteReply::WorldResult(text) => Ok(text),
            _ => Err(invalid_reply("expected isolated world result").into()),
        }
    }

    /// Read or step the page's own clock, in milliseconds since its time origin.
    pub fn page_clock(&self, ctx: BrowserContextId, tab: TabHandle, frame: FrameId, doc: DocIncarnation,
        advance: Option<Duration>) -> Result<f64, HostError>
    {
        match self.query(ctx, tab, frame, SiteQuery::PageClock { doc_incarnation: doc.0, advance })? {
            SiteReply::PageClock(ms) if ms.is_finite() && ms >= 0. => Ok(ms),
            _ => Err(invalid_reply("expected page clock").into()),
        }
    }

    /// Traverse the browser's joint history. Only the owning renderer receives
    /// a target entry, even when reaching it requires a new placement.
    pub fn history(&self, ctx: BrowserContextId, tab: TabHandle, frame: FrameId, doc: DocIncarnation,
        action: HistoryAction, allow: impl FnOnce(&str) -> bool) -> Result<(), HostError>
    {
        let history = self.live(ctx, |c| {
            c.drain(self)?;
            let t = c.tab(tab)?;
            t.check(frame)?;
            if t.document() != doc || t.embed.is_some() {
                return Err(HostError::NotAuthorized("stale history target".into()));
            }
            Ok(t.history.clone())
        })?;
        let index = action.index(&history);
        if let Some(index) = index {
            let entry = history.get(index).ok_or_else(|| invalid_reply("missing history entry"))?;
            if !allow(&entry.url) { return Err(HostError::NotAuthorized("history destination denied".into())); }
            let replaced = self.live(ctx, |c| {
                let t = c.tab(tab)?;
                t.check(frame)?;
                if t.document() != doc || !Arc::ptr_eq(&history, &t.history) {
                    return Err(HostError::NotAuthorized("stale history target".into()));
                }
                if owns_history(&t.origin, &t.spec.initial_url, &entry.url) { return Ok(false); }
                let spec = t.spec.at(entry.url.clone());
                self.place(c, tab, spec, Some(SiteLoad::Traverse(index)), t.key.coop_group, t.key.sandbox_nonce)?;
                Ok(true)
            })?;
            if replaced { return Ok(()); }
        }
        drop(history);
        match self.query(ctx, tab, frame, SiteQuery::History { doc_incarnation: doc.0, action, index })? {
            SiteReply::HistoryDone { .. } => Ok(()),
            _ => Err(invalid_reply("expected history result").into()),
        }
    }

    pub fn network_capability(&self, ctx: BrowserContextId, tab: TabHandle, frame: FrameId)
        -> Result<Option<CapabilityId>, HostError>
    {
        self.live(ctx, |c| {
            c.drain(self)?;
            let t = c.tab(c.resolve(tab, frame)?)?;
            t.check(frame)?;
            Ok(t.network)
        })
    }

    pub fn set_private_sign_in(&self, ctx: BrowserContextId, tab: TabHandle, private: bool) -> Result<(), HostError> {
        self.live(ctx, |c| {
            let t = c.tabs.get_mut(&tab).ok_or(HostError::TabNotFound(tab))?;
            t.summary.private_sign_in = private;
            if private {
                // A sign-in transition invalidates approvals for the whole
                // tab, including actions issued in a separate child process.
                let frames: Vec<_> = c.tabs.keys().copied().filter(|&id| c.root(id) == Ok(tab)).collect();
                for id in frames {
                    let t = c.tabs.get_mut(&id).unwrap();
                    t.grants.clear();
                    let frame = t.summary.root_frame_id;
                    c.retire_calls(frame);
                    self.broker.0.lock().unwrap().revoke(|g| g.context_id == ctx
                        && matches!(g.scope, CapabilityScope::WebMcpTool { frame_id, .. } if frame_id == frame));
                }
            }
            Ok(())
        })
    }

    // Synchronous queries run on a headless control worker. Never hold a
    // context or registry lock while waiting for the site to reply.
    fn query(&self, ctx: BrowserContextId, tab: TabHandle, frame: FrameId, query: SiteQuery)
        -> Result<SiteReply, HostError>
    {
        let (process, timeout) = self.live(ctx, |c| {
            let t = c.tab(c.resolve(tab, frame)?)?;
            t.check(frame)?;
            // Before the first commit the query also waits behind placement,
            // including cold VM startup. Use the browser's placement barrier.
            let timeout = if t.latest.is_none() { Duration::from_secs(10) } else { QUERY_TIMEOUT };
            Ok((c.processes[&t.key].clone(), timeout))
        })?;
        let history = matches!(query, SiteQuery::History { .. });
        let reply = process.transport.query_sync(frame.0, query, timeout)?;
        self.live(ctx, |c| {
            // Stop and traversal supersede an earlier renderer handoff, even
            // if that handoff was already queued before the synchronous reply.
            if let (true, SiteReply::HistoryDone { command_seq }) = (history, &reply) {
                let target = c.resolve(tab, frame)?;
                let t = c.tabs.get_mut(&target).unwrap();
                t.navigation_command_seq = t.navigation_command_seq.max(*command_seq);
            }
            c.drain(self)?;
            c.tab(c.resolve(tab, frame)?)?.check(frame)?;
            Ok(reply)
        })
    }
}

impl<const I: bool> BrowserHost for BrowserContext<I> {
    fn create_context(&self, spec: ContextSpec) -> Result<BrowserContextId, HostError> {
        if spec.incognito && matches!(spec.namespace, StorageNamespace::Persistent(_)) {
            return Err(HostError::NotAuthorized("private contexts require transient storage".into()));
        }
        let id = BrowserContextId(self.id()?);
        let mut registry = self.registry.lock().unwrap();
        let profile = if let Some((users, profile)) = registry.namespaces.get_mut(&spec.namespace) {
            if *users == 0 { return Err(HostError::ResourcePressure("storage namespace is draining".into())); }
            if profile.incognito != spec.incognito {
                return Err(HostError::NotAuthorized("private and regular contexts cannot share storage".into()));
            }
            *users += 1;
            profile.clone()
        } else {
            let budget = registry.retention.entry(spec.namespace).or_default();
            let retention = budget.upgrade().unwrap_or_else(|| {
                let quota = spec.init.storage_quota_bytes as u64;
                Arc::new(Mutex::new(RetentionController::new(quota, quota, quota / 4, 1)))
            });
            *budget = Arc::downgrade(&retention);
            let mut profile = StorageProfile::new(&spec, retention, crate::context_fork::ProfileHsts::open(None)?);
            profile.services.shared_idb = self.idb.open_namespace(spec.namespace, Default::default())
                .map_err(|e| HostError::ResourcePressure(e.to_string()))?;
            let profile = Arc::new(profile);
            registry.namespaces.insert(spec.namespace, (1, profile.clone()));
            profile
        };
        let context = Context::new(id, spec, None, profile);
        registry.contexts.insert(id, Arc::new(Mutex::new(context)));
        Ok(id)
    }

    fn fork_context(&self, parent: BrowserContextId, opts: ForkOptions) -> Result<ForkReceipt, HostError> {
        self.live(parent, |c| {
            let child = BrowserContextId(self.id()?);
            let mut spec = c.spec.clone();
            spec.label = opts.label.clone();
            let hsts = crate::context_fork::ProfileHsts::open(Some(&c.profile.hsts))?;
            let receipt = c.profile.retention.lock().unwrap().admit_fork(parent, child, opts).map_err(HostError::ForkFailed)?;
            spec.namespace = receipt.fork_namespace;
            let mut profile = StorageProfile::new(&spec, c.profile.retention.clone(), hsts);
            let hosts = c.profile.cookie_hosts.lock().unwrap().clone();
            let manifest = crate::context_fork::ContextForkManifest::capture(&self.idb, &c.profile.id,
                &profile.id, &c.profile.services, &mut profile.services, &hosts).inspect_err(|_| {
                    c.profile.retention.lock().unwrap().terminate(child);
                })?;
            {
                let mut retention = c.profile.retention.lock().unwrap();
                for file in &manifest.files {
                    let (extent, bytes) = file.extent();
                    retention.pin_extent(extent, bytes, child);
                }
            }
            profile.cookie_hosts = Mutex::new(hosts);
            let mut fork = Context::new(child, spec, Some(parent), Arc::new(profile));
            fork.manifest = Some(manifest);
            let mut registry = self.registry.lock().unwrap();
            registry.namespaces.insert(receipt.fork_namespace, (1, fork.profile.clone()));
            registry.contexts.insert(child, Arc::new(Mutex::new(fork)));
            Ok(receipt)
        })
    }

    fn destroy_context(&self, ctx: BrowserContextId) -> Result<ContextDestroyReport, HostError> {
        let handle = self.handle(ctx)?;
        let mut report = ContextDestroyReport { context_id: ctx, ..Default::default() };
        let (mut resources, retention, namespace, manifest) = {
            let mut c = handle.lock().unwrap();
            if c.state != ContextDestroyState::Live { return Err(HostError::ContextDraining(ctx)); }
            c.state = ContextDestroyState::Draining;
            report.revoked_capabilities = self.broker.revoke_context(ctx);
            (std::mem::take(&mut c.resources), c.profile.retention.clone(), c.spec.namespace, c.manifest.take())
        };

        // No callback, cancellation or release runs under the registry lock.
        for stream in &resources.network {
            stream.cancel();
            report.cancelled_network_streams += 1;
            report.residual_live_streams += usize::from(!stream.is_cancelled());
        }
        for (hub, port) in resources.ports {
            hub.close(port);
            report.closed_messaging_endpoints += 1;
        }
        for (hub, subscription) in resources.broadcasts {
            hub.unsubscribe(subscription);
            report.closed_messaging_endpoints += 1;
        }
        for stop in resources.workers {
            stop();
            report.terminated_workers += 1;
        }
        for abort in resources.storage_transactions {
            abort();
            report.aborted_storage_txs += 1;
        }
        report.aborted_storage_txs += self.idb.close_context(namespace, ctx.0);
        let last = {
            let mut registry = self.registry.lock().unwrap();
            let (users, _) = registry.namespaces.get_mut(&namespace).unwrap();
            *users -= 1;
            *users == 0
        };
        if last {
            let close = self.idb.close_namespace(namespace);
            report.aborted_storage_txs += close.aborted_transactions;
            report.residual_live_pins += close.open_handles_after;
            report.released_storage_pins += close.released_pins;
        }
        if let Some(manifest) = manifest {
            report.released_storage_pins += manifest.files.len();
        }
        resources.storage_grants.clear();
        report.released_storage_pins += resources.storage_pins.len();
        resources.storage_pins.clear();
        let retired = retention.lock().unwrap().terminate(ctx);
        report.released_storage_pins += retired.iter().filter(|extent|
            !matches!(extent, crate::PhysicalExtentKind::OpfsCoWVersion { .. })).count();
        for mic in resources.microphones {
            mic.stop();
            report.stopped_media_captures += 1;
        }
        for camera in resources.cameras {
            camera.stop();
            report.stopped_media_captures += 1;
        }
        report.retired_gpu_leases = self.gpu.live_allocations_for_context(ctx.0);
        self.gpu.revoke_context(ctx.0);
        for subscription in resources.subscriptions {
            subscription.cancel();
            report.cancelled_agent_subscriptions += 1;
        }
        let (renderers, wake) = {
            let mut c = handle.lock().unwrap();
            let wake = {
                let mut state = c.wake.lock().unwrap();
                state.calls.clear();
                state.callback.take()
            };
            report.cancelled_agent_subscriptions += usize::from(wake.is_some());
            c.tabs.clear();
            c.routes.clear();
            c.event(HostEventKind::ContextDestroyed { context_id: ctx });
            (std::mem::take(&mut c.processes), wake)
        };
        for renderer in renderers.values() {
            self.broker.revoke_process(renderer.id);
            renderer.transport.terminate();
            report.killed_processes += 1;
        }
        {
            let mut c = handle.lock().unwrap();
            c.state = ContextDestroyState::Terminated;
            report.residual_live_capabilities = self.broker.live_capabilities(ctx);
            report.residual_live_processes = renderers.values().filter(|p| p.transport.is_alive()).count();
            report.residual_live_pins += c.resources.storage_pins.len();
            report.residual_live_captures = c.resources.microphones.len() + c.resources.cameras.len();
            if report.no_residuals() { c.state = ContextDestroyState::Reclaimed; }
            report.state = c.state;
        }
        if last {
            if matches!(namespace, StorageNamespace::Transient(_)) {
                crate::opfs_store::release_profile(namespace);
            }
            self.registry.lock().unwrap().namespaces.remove(&namespace);
        }
        if report.is_clean() {
            self.registry.lock().unwrap().contexts.remove(&ctx);
            drop(renderers);
            drop(handle);
            drop(retention);
            self.registry.lock().unwrap().retention.retain(|_, budget| budget.strong_count() > 0);
        }
        if let Some(wake) = wake { wake(); }
        Ok(report)
    }

    fn context_info(&self, ctx: BrowserContextId) -> Option<ContextInfo> {
        let handle = self.handle(ctx).ok()?;
        let c = handle.lock().unwrap();
        Some(ContextInfo { id: ctx, namespace: c.spec.namespace, incognito: c.spec.incognito,
            parent_fork: c.parent, state: c.state, tab_count: c.tabs.values().filter(|t| t.embed.is_none()).count(), process_count: c.processes.len() })
    }

    fn list_contexts(&self) -> Vec<BrowserContextId> {
        self.registry.lock().unwrap().contexts.keys().copied().collect()
    }

    fn retention_pressure(&self, ctx: BrowserContextId) -> Result<RetentionPressureReport, HostError> {
        self.live(ctx, |c| Ok(c.profile.retention.lock().unwrap().report()))
    }

    fn enforce_retention_budget(&self, ctx: BrowserContextId) -> Result<RetentionActionReport, HostError> {
        let mut report = self.live(ctx, |c| Ok(c.profile.retention.lock().unwrap().plan_relief()))?;
        for &id in &report.started_materializations {
            let (retention, pin) = self.live(id, |c| Ok((c.profile.retention.clone(), c.manifest.as_ref().map(|m| m.idb))))?;
            let mut work = retention.lock().unwrap().materialization(id).map_err(HostError::ForkFailed)?;
            work.copy_base();
            if let Some(pin) = pin {
                self.idb.unpin_snapshot(pin).map_err(|e| HostError::ResourcePressure(e.to_string()))?;
            }
            self.live(id, |c| {
                let mut controller = retention.lock().unwrap();
                let before = controller.report().total_retained_bytes;
                controller.publish(work).map_err(HostError::ForkFailed)?;
                c.manifest = None;
                report.bytes_reclaimed += before.saturating_sub(controller.report().total_retained_bytes);
                report.completed_materializations.push(id);
                Ok(())
            })?;
        }
        for &fork in &report.terminated_ephemeral_forks {
            self.destroy_context(fork)?;
        }
        Ok(report)
    }

    fn create_tab(&self, ctx: BrowserContextId, spec: TabSpec) -> Result<TabHandle, HostError> {
        self.live(ctx, |c| self.place(c, TabHandle(self.id()?), spec, None, 0, 0))
    }

    fn close_tab(&self, ctx: BrowserContextId, tab: TabHandle) -> Result<(), HostError> {
        self.live(ctx, |c| self.close(c, tab))
    }

    fn list_tabs(&self, ctx: BrowserContextId) -> Result<Vec<TabSummary>, HostError> {
        self.live(ctx, |c| {
            c.drain(self)?;
            Ok(c.tabs.values().filter(|t| t.embed.is_none()).map(|t| t.summary.clone()).collect())
        })
    }

    fn navigate(&self, ctx: BrowserContextId, tab: TabHandle, url: String) -> Result<(), HostError> {
        self.live(ctx, |c| {
            c.drain(self)?;
            let t = c.tab(tab)?;
            t.check(t.summary.root_frame_id)?;
            let spec = t.spec.at(url);
            self.place(c, tab, spec, None, t.key.coop_group, t.key.sandbox_nonce)?;
            Ok(())
        })
    }

    fn frame_tree(&self, ctx: BrowserContextId, tab: TabHandle) -> Result<FrameTreeSnapshot, HostError> {
        self.live(ctx, |c| {
            c.drain(self)?;
            let t = c.tab(tab)?;
            let root_frame_id = t.summary.root_frame_id;
            t.check(root_frame_id)?;
            let root = FrameNodeInfo {
                frame_id: root_frame_id, parent_frame_id: None, surface_id: wt::SurfaceId(root_frame_id.0),
                doc_incarnation: t.document(), process_incarnation: c.processes[&t.key].id,
                url: t.summary.url.clone(), origin: t.origin.clone(), is_oopif: false, placement: None,
            };
            let mut frames = vec![root];
            for (&child, node) in &c.tabs {
                let Some(embed) = node.embed else { continue };
                if c.root(child)? != tab { continue; }
                let parent = c.tab(embed.parent)?;
                let frame_id = node.summary.root_frame_id;
                let surface_id = wt::SurfaceId(frame_id.0);
                let placement = parent.latest.as_ref().and_then(|f|
                    f.embedded_surfaces.iter().find(|p| p.surface_id == surface_id)).cloned();
                frames.push(FrameNodeInfo {
                    frame_id, parent_frame_id: Some(parent.summary.root_frame_id), surface_id,
                    doc_incarnation: node.document(), process_incarnation: c.processes[&node.key].id,
                    url: node.summary.url.clone(), origin: node.origin.clone(), is_oopif: true, placement,
                });
            }
            Ok(FrameTreeSnapshot { context_id: ctx, tab_id: tab, root_frame_id, frames })
        })
    }

    fn latest_frame(&self, ctx: BrowserContextId, tab: TabHandle, frame: FrameId) -> Result<Option<CommittedFrame>, HostError> {
        self.live(ctx, |c| {
            c.drain(self)?;
            let t = c.tab(c.resolve(tab, frame)?)?;
            t.check(frame)?;
            Ok(t.latest.clone())
        })
    }

    fn poll_events(&self, ctx: BrowserContextId, since_seq: u64, limit: usize) -> Result<(u64, Vec<HostEvent>), HostError> {
        self.live(ctx, |c| {
            c.drain(self)?;
            let start = since_seq.min(c.events.len() as u64) as usize;
            Ok((c.events.len() as u64, c.events[start..].iter().take(limit).cloned().collect()))
        })
    }

    fn set_event_wake(&self, ctx: BrowserContextId, wake: Option<WakeFn>) -> Result<(), HostError> {
        self.live(ctx, |c| {
            c.wake.lock().unwrap().callback = wake.clone();
            Ok(())
        })?;
        // Arm before signalling, covering the race between the initial
        // snapshot and registration even if site events are still queued.
        if let Some(wake) = wake { wake(); }
        Ok(())
    }

    fn a11y_snapshot(&self, ctx: BrowserContextId, tab: TabHandle, frame: FrameId, filter: wt::WebA11yFilter)
        -> Result<wt::WebA11ySnapshot, HostError>
    {
        match self.query(ctx, tab, frame, SiteQuery::A11ySnapshot { filter })? {
            SiteReply::A11ySnapshot(snapshot) => Ok(snapshot),
            _ => Err(invalid_reply("expected a11y snapshot").into()),
        }
    }

    fn a11y_diff(&self, ctx: BrowserContextId, tab: TabHandle, frame: FrameId,
        since_id: Option<u64>, filter: wt::WebA11yFilter) -> Result<wt::WebA11yDiff, HostError>
    {
        match self.query(ctx, tab, frame, SiteQuery::A11yDiff { since_snapshot_id: since_id, filter })? {
            SiteReply::A11yDiff(diff) => Ok(diff),
            _ => Err(invalid_reply("expected a11y diff").into()),
        }
    }

    fn a11y_page_state(&self, ctx: BrowserContextId, tab: TabHandle, frame: FrameId) -> Result<wt::AiPageState, HostError> {
        match self.query(ctx, tab, frame, SiteQuery::A11yPageState)? {
            SiteReply::A11yPageState(state) => Ok(state),
            _ => Err(invalid_reply("expected page state").into()),
        }
    }

    fn a11y_settle_status(&self, ctx: BrowserContextId, tab: TabHandle, frame: FrameId) -> Result<wt::AiSettleStatus, HostError> {
        match self.query(ctx, tab, frame, SiteQuery::A11ySettleStatus)? {
            SiteReply::A11ySettleStatus(status) => Ok(status),
            _ => Err(invalid_reply("expected settle status").into()),
        }
    }

    fn a11y_grant(&self, ctx: BrowserContextId, tab: TabHandle, frame: FrameId, actions: &[wt::AiBrowserAction])
        -> Result<Vec<Result<wt::AiActionGrant, wt::AiActionError>>, HostError>
    {
        let reply = self.query(ctx, tab, frame, SiteQuery::A11yGrant { actions: actions.to_vec() })?;
        let SiteReply::A11yGrant(mut grants) = reply else { return Err(invalid_reply("expected grants").into()) };
        self.live(ctx, |c| {
            let scope = crate::a11y::grant_scope(&ProfileId(c.spec.namespace), frame.0);
            let target = c.resolve(tab, frame)?;
            let t = c.tabs.get_mut(&target).ok_or(HostError::TabNotFound(tab))?;
            t.check(frame)?;
            if actions.len() != grants.len() || actions.iter().zip(&grants).any(|(action, g)|
                g.as_ref().is_ok_and(|g| g.scope != scope || g.action != *action || g.doc_incarnation != t.document().0))
            {
                return Err(HostError::NotAuthorized("grant does not match the live request".into()));
            }
            for grant in grants.iter_mut().flatten() {
                grant.scope = wt::AiGrantScope { context_id: ctx.0.into(), tab_id: tab.0 };
                t.grants.push(grant.clone());
            }
            Ok(grants)
        })
    }

    fn a11y_execute_granted(&self, ctx: BrowserContextId, tab: TabHandle, frame: FrameId, grant: &wt::AiActionGrant)
        -> Result<Result<wt::AiActionResult, wt::AiActionError>, HostError>
    {
        let grant = self.live(ctx, |c| {
            c.drain(self)?;
            let target = c.resolve(tab, frame)?;
            let t = c.tabs.get_mut(&target).ok_or(HostError::TabNotFound(tab))?;
            t.check(frame)?;
            let idx = t.grants.iter().position(|g| g == grant && g.doc_incarnation == t.document().0)
                .ok_or_else(|| HostError::NotAuthorized("unissued or stale action".into()))?;
            let mut grant = t.grants.swap_remove(idx);
            grant.scope = crate::a11y::grant_scope(&ProfileId(c.spec.namespace), frame.0);
            Ok(grant)
        })?;
        match self.query(ctx, tab, frame, SiteQuery::A11yExecuteGranted { grant })? {
            SiteReply::A11yExecute(result) => Ok(result),
            _ => Err(invalid_reply("expected action result").into()),
        }
    }

    fn webmcp_list(&self, ctx: BrowserContextId, tab: TabHandle, frame: FrameId)
        -> Result<Vec<WebMcpToolDescriptor>, HostError>
    {
        let doc = self.live(ctx, |c| {
            c.drain(self)?;
            if c.tab(tab)?.summary.private_sign_in { return Ok(None); }
            let target = c.resolve(tab, frame)?;
            let doc = c.tab(target)?.document();
            // The placement barrier in query() establishes the first document.
            Ok((doc.0 == 0 || c.webmcp_allowed(target)?).then_some(doc))
        })?;
        let Some(doc) = doc else { return Ok(Vec::new()) };
        let SiteReply::WebMcpTools(mut tools) = self.query(ctx, tab, frame, SiteQuery::WebMcpList)? else {
            return Err(invalid_reply("expected WebMCP descriptors").into());
        };
        let stamp = self.live(ctx, |c| {
            let target = c.resolve(tab, frame)?;
            let t = c.tab(target)?;
            Ok(((doc.0 == 0 || t.document() == doc) && c.webmcp_allowed(target)?)
                .then(|| (t.origin.to_string(), t.document())))
        })?;
        let Some((origin, doc)) = stamp else { return Ok(Vec::new()) };
        for tool in &mut tools {
            tool.origin.clone_from(&origin);
            tool.frame_id = frame.0;
            tool.doc_incarnation = doc.0;
        }
        Ok(tools)
    }

    fn webmcp_invoke(&self, ctx: BrowserContextId, tab: TabHandle, frame: FrameId, call: WebMcpInvocation)
        -> Result<WebMcpOutcome, HostError>
    {
        let rejected = |code| WebMcpOutcome::Error { code, message: "WebMCP tool unavailable".into() };
        if !wt::webmcp::valid_webmcp_name(&call.name) || !crate::site_wire::codec::valid_webmcp_arguments(&call.arguments_json) {
            return Ok(rejected(WebMcpErrorCode::ValidationFailed));
        }
        let doc = DocIncarnation(call.expected_doc_incarnation);
        let req_id = self.id()?;
        // Never block the renderer's command pipe on a Promise. The control
        // worker consumes wakes while the site accepts cancellation/navigation.
        let (ready, rx) = std::sync::mpsc::sync_channel(1);
        let start = self.live(ctx, |c| {
            c.drain(self)?;
            if c.tab(tab)?.summary.private_sign_in { return Ok(Err(WebMcpErrorCode::PrivateTabBlocked)); }
            let target = match c.resolve(tab, frame) {
                Ok(target) => target,
                Err(HostError::FrameNotFound(_)) => return Ok(Err(WebMcpErrorCode::StaleDocument)),
                Err(error) => return Err(error),
            };
            let t = c.tab(target)?;
            if doc != t.document() { return Ok(Err(WebMcpErrorCode::StaleDocument)); }
            if !shows_as(&t.origin, &call.expected_origin) { return Ok(Err(WebMcpErrorCode::OriginMismatch)); }
            if !c.webmcp_allowed(target)? { return Ok(Err(WebMcpErrorCode::PermissionDenied)); }
            let process = &c.processes[&t.key];
            let peer = AuthenticatedPeer { context_id: ctx, process_incarnation: process.id };
            let scope = CapabilityScope::WebMcpTool { tab_id: target, frame_id: frame, doc_incarnation: doc,
                origin: t.origin.clone(), name: call.name.clone() };
            let grant = self.broker.mint(peer, scope.clone(), CapabilityLifetime::Document { frame_id: frame, doc_incarnation: doc })?;
            let send = self.broker.authorize(peer, grant.id, CapabilityBroker::capability_time_ms(), |s| s == &scope)
                .map_err(HostError::from).and_then(|_| process.transport.send(SiteCommand::Query {
                    req_id, tab_id: frame.0, query: SiteQuery::WebMcpInvoke(call),
                }).map_err(HostError::from));
            if let Err(error) = send {
                self.broker.0.lock().unwrap().live.remove(&grant.id);
                return Err(error);
            }
            c.wake.lock().unwrap().calls.insert(req_id, WebMcpWaiter { process: process.id, frame, ready, reply: None });
            Ok(Ok((c.wake.clone(), peer, grant)))
        })?;
        let (wake, peer, grant) = match start {
            Ok(active) => active,
            Err(code) => return Ok(rejected(code)),
        };
        let deadline = std::time::Instant::now() + QUERY_TIMEOUT;
        let result = loop {
            // Drain once after arming as the first wake might precede the subscription.
            let reply = self.live(ctx, |c| {
                c.drain(self)?;
                let mut state = c.wake.lock().unwrap();
                let Some(call) = state.calls.get_mut(&req_id) else {
                    return Ok(Some(rejected(WebMcpErrorCode::StaleDocument)));
                };
                match call.reply.take() {
                    None => Ok(None),
                    Some(SiteReply::WebMcpResult(result)) => {
                        self.broker.authorize(peer, grant.id, CapabilityBroker::capability_time_ms(), |s| s == &grant.scope)?;
                        Ok(Some(result))
                    }
                    Some(SiteReply::Error(error)) => Err(error.into()),
                    Some(_) => Err(invalid_reply("expected WebMCP outcome").into()),
                }
            });
            match reply {
                Ok(Some(outcome)) => break Ok(outcome),
                Err(HostError::ContextDraining(_) | HostError::ContextNotFound(_)) =>
                    break Ok(rejected(WebMcpErrorCode::StaleDocument)),
                Err(error) => break Err(error),
                Ok(None) => {}
            }
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() || rx.recv_timeout(left) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                break Err(SiteError::Timeout.into());
            }
        };
        wake.lock().unwrap().calls.remove(&req_id);
        self.broker.0.lock().unwrap().live.remove(&grant.id);
        result
    }

    fn webmcp_cancel(&self, ctx: BrowserContextId, tab: TabHandle, frame: FrameId, call_id: u64)
        -> Result<WebMcpOutcome, HostError>
    {
        match self.query(ctx, tab, frame, SiteQuery::WebMcpCancel { call_id })? {
            SiteReply::WebMcpResult(outcome) => Ok(outcome),
            _ => Err(invalid_reply("expected WebMCP cancellation").into()),
        }
    }

    fn create_isolated_world(&self, ctx: BrowserContextId, tab: TabHandle, frame: FrameId, spec: IsolatedWorldSpec)
        -> Result<IsolatedWorldId, HostError>
    {
        // A control query fences placement. AiPageState::doc_id is the history
        // epoch, whereas isolated worlds bind to the DOM incarnation.
        self.a11y_settle_status(ctx, tab, frame)?;
        let doc = self.live(ctx, |c| Ok(c.tab(c.resolve(tab, frame)?)?.document().0))?;
        let reply = self.query(ctx, tab, frame, SiteQuery::CreateIsolatedWorld { doc_incarnation: doc })?;
        let SiteReply::IsolatedWorld { realm_id, realm_incarnation, doc_incarnation } = reply else {
            return Err(invalid_reply("expected isolated world").into());
        };
        self.live(ctx, |c| {
            let target = c.resolve(tab, frame)?;
            let t = c.tabs.get_mut(&target).ok_or(HostError::TabNotFound(tab))?;
            t.check(frame)?;
            if realm_id == 0 || doc != doc_incarnation || t.document().0 != doc {
                return Err(HostError::NotAuthorized("stale isolated world".into()));
            }
            let id = IsolatedWorldId(self.id()?);
            t.worlds.insert(id, IsolatedWorld { id, frame_id: frame, doc_incarnation: DocIncarnation(doc),
                realm_id, realm_incarnation, spec });
            Ok(id)
        })
    }

    fn destroy_isolated_world(&self, ctx: BrowserContextId, world: IsolatedWorldId) -> Result<(), HostError> {
        let w = self.isolated_world(ctx, world)?;
        let (target, root) = self.live(ctx, |c| {
            let target = *c.routes.get(&w.frame_id).ok_or(HostError::FrameNotFound(w.frame_id))?;
            Ok((target, c.root(target)?))
        })?;
        let reply = self.query(ctx, root, w.frame_id, SiteQuery::DestroyIsolatedWorld {
            doc_incarnation: w.doc_incarnation.0, realm_id: w.realm_id, realm_incarnation: w.realm_incarnation,
        })?;
        if !matches!(reply, SiteReply::Done) { return Err(invalid_reply("expected isolated world release").into()); }
        self.live(ctx, |c| {
            if let Some(t) = c.tabs.get_mut(&target) { t.worlds.remove(&world); }
            Ok(())
        })
    }

    fn gpu_surface_broker(&self) -> Arc<dyn wt::gpu_surface::GpuSurfaceBroker> { self.gpu.clone() }
    fn gpu_surface_registry(&self) -> Arc<dyn wt::gpu_surface::GpuSurfaceRegistry> { self.gpu.registry() }
}

#[cfg(test)]
mod webmcp_tests {
    use super::*;

    #[test]
    fn w4a_identical_document_open_retires_webmcp_capability() {
        let host = InProcessBrowserHost::default();
        let init = RendererInitConfig { fetch_workers: 1, enable_js: true, ..Default::default() };
        let ctx = host.create_context(ContextSpec {
            namespace: StorageNamespace::transient(), incognito: false, init,
            allow_local_network: false, allow_file_urls: false, label: None,
        }).unwrap();
        let spec = TabSpec { initial_url: "https://shop.test/".into(), viewport: wt::Size::new(240., 140.),
            dpi: 1., dark: false, visible: true };
        let tab = host.open_html(ctx, spec, r#"<p>same</p><script>
            navigator.modelContext.registerTool({name:'replace', description:'Replace document',
                execute() { document.open(); document.write('<p>same</p>'); document.close(); return true; }});
        </script>"#.into(), 0, 0).unwrap();
        let frame = host.frame_tree(ctx, tab).unwrap().root_frame_id;
        let tools = host.webmcp_list(ctx, tab, frame).unwrap();
        assert_eq!(tools.len(), 1);
        let before = host.frame_tree(ctx, tab).unwrap().frames.remove(0);
        let doc = before.doc_incarnation;
        let peer = AuthenticatedPeer { context_id: ctx, process_incarnation: before.process_incarnation };
        let grant = host.broker.mint(peer, CapabilityScope::WebMcpTool {
            tab_id: tab, frame_id: frame, doc_incarnation: doc, origin: before.origin, name: "replace".into(),
        }, CapabilityLifetime::Document { frame_id: frame, doc_incarnation: doc }).unwrap();
        let outcome = host.webmcp_invoke(ctx, tab, frame, WebMcpInvocation {
            call_id: 1, name: tools[0].name.clone(), expected_origin: tools[0].origin.clone(),
            expected_doc_incarnation: doc.0, arguments_json: "{}".into(), user_confirmed: true,
        }).unwrap();
        assert!(matches!(outcome, WebMcpOutcome::Error { code: WebMcpErrorCode::StaleDocument, .. }), "{outcome:?}");
        assert_ne!(host.latest_frame(ctx, tab, frame).unwrap().unwrap().doc_incarnation, doc.0);
        assert_eq!(host.broker.authorize(peer, grant.id, 0, |_| true), Err(BrokerError::Revoked(grant.id)));
        assert!(host.webmcp_list(ctx, tab, frame).unwrap().is_empty());
        assert!(host.destroy_context(ctx).unwrap().is_clean());
    }
}

#[cfg(test)]
mod surface_registry_tests {
    use super::*;
    use wt::gpu_surface::{SurfaceOp, SurfaceOps, SurfacePlaneLayout};

    const ORIGIN: &str = "https://a.test";

    fn surface(broker: &HostGpuSurfaceBroker, context: u64, process: u64) -> wt::GpuSurfaceId {
        let slots = (1..=2).map(|n| SurfaceSlotSpec { backing_alloc: context * 100 + n, vram_bytes: 64, width: 4, height: 4,
            format: wt::GpuTextureFormat::Bgra8Unorm, layout: SurfacePlaneLayout::Bgra8 }).collect();
        broker.create_surface(context, process, SurfaceProducerKind::Canvas2d, slots).unwrap().0
    }

    fn frame(broker: &HostGpuSurfaceBroker, id: wt::GpuSurfaceId, process: u64) -> SurfaceLeaseToken {
        let token = broker.acquire_for_producer(id, process).unwrap();
        broker.submit_frame(token, GpuFenceToken(0)).unwrap();
        token
    }

    fn grant(lease: SurfaceLeaseToken, resource_gen: u64) -> SurfaceGrant {
        SurfaceGrant { process_incarnation: 7, browser_context: 9, placement_id: 30, doc_incarnation: 2, origin: ORIGIN.into(),
            ops: SurfaceOps { present: true, sample: true, readback: false }, surface_incarnation: 1, resource_gen, lease: Some(lease) }
    }

    fn access(resource_gen: u64) -> SurfaceAccess<'static> {
        SurfaceAccess { process_incarnation: 7, browser_context: 9, placement_id: 30, doc_incarnation: 2, origin: ORIGIN,
            op: SurfaceOp::Sample, surface_incarnation: 1, resource_gen }
    }

    #[test]
    fn host_registry_refuses_each_of_seven_facts_and_replayed_leases() {
        use SurfaceDenied::*;
        let broker = HostGpuSurfaceBroker::new();
        let id = surface(&broker, 9, 7);
        let first = frame(&broker, id, 7);
        let canvas = broker.issue_canvas_handle();
        let video = broker.issue_video_handle();
        assert!(canvas.0 != 0 && video.0 > canvas.0, "host handles are fresh and never reused");
        let handle = ExternalSurfaceId::Canvas(canvas);
        broker.grant(handle, grant(first, 1));
        assert_eq!(broker.resolve(handle, &access(1)), Ok(first));
        for (refused, why) in [
            (SurfaceAccess { process_incarnation: 8, ..access(1) }, Process),
            (SurfaceAccess { browser_context: 10, ..access(1) }, BrowserContext),
            (SurfaceAccess { placement_id: 31, ..access(1) }, Placement),
            (SurfaceAccess { doc_incarnation: 3, ..access(1) }, Placement),
            (SurfaceAccess { origin: "https://b.test", ..access(1) }, Origin),
            (SurfaceAccess { origin: "null", ..access(1) }, Origin),
            (SurfaceAccess { op: SurfaceOp::Readback, ..access(1) }, Op),
            (SurfaceAccess { surface_incarnation: 2, ..access(1) }, SurfaceIncarnation),
            (access(0), ResourceGen),
        ] {
            assert_eq!(broker.resolve(handle, &refused), Err(why), "{refused:?}");
        }
        assert_eq!(broker.resolve(ExternalSurfaceId::Canvas(wt::CanvasHandle(canvas.0 + 99)), &access(1)), Err(UnknownSurface));
        assert_eq!(broker.resolve(ExternalSurfaceId::Video(wt::VideoHandle(canvas.0)), &access(1)), Err(UnknownSurface),
            "a canvas grant never answers for a video of the same number");

        // A newer frame retires the first one's slot: replaying that lease finds no live frame.
        let second = frame(&broker, id, 7);
        assert_eq!(broker.state(first.slot), Some(SurfaceSlotState::Free));
        assert_eq!(broker.resolve(handle, &access(1)), Err(NoLiveLease));
        broker.publish(handle, 2, Some(second)).unwrap();
        assert_eq!(broker.resolve(handle, &access(2)), Ok(second));
        assert_eq!(broker.publish(handle, 1, Some(first)), Err(ResourceGen), "a revision never goes back");
        broker.publish(handle, 3, Some(first)).unwrap();
        assert_eq!(broker.resolve(handle, &access(3)), Err(NoLiveLease), "a stale lease does not come back to life");
        broker.publish(handle, 4, None).unwrap();
        assert_eq!(broker.resolve(handle, &access(4)), Err(NoLiveLease), "a released frame");

        // A lease of another context never stands behind this context's grant.
        let foreign = frame(&broker, surface(&broker, 8, 7), 7);
        broker.publish(handle, 5, Some(foreign)).unwrap();
        assert_eq!(broker.resolve(handle, &access(5)), Err(NoLiveLease));
        broker.revoke(handle);
        assert_eq!(broker.resolve(handle, &access(5)), Err(UnknownSurface));
    }

    #[test]
    fn process_death_revokes_site_access_at_once_and_keeps_in_flight_reads_until_their_fence() {
        let host = HostGpuSurfaceBroker::new();
        let id = surface(&host, 9, 7);
        let lease = frame(&host, id, 7);
        let handle = ExternalSurfaceId::Video(host.issue_video_handle());
        host.grant(handle, grant(lease, 1));
        let other_doc = ExternalSurfaceId::Canvas(host.issue_canvas_handle());
        host.grant(other_doc, SurfaceGrant { doc_incarnation: 3, ..grant(lease, 1) });
        host.revoke_document(30, 3);
        assert_eq!(host.resolve(other_doc, &SurfaceAccess { doc_incarnation: 3, ..access(1) }), Err(SurfaceDenied::UnknownSurface));
        assert_eq!(host.acquire_for_compositor(id).unwrap(), lease);
        host.record_read_fence(lease.slot, GpuFenceToken(12)).unwrap();
        assert_eq!(host.resolve(handle, &access(1)), Ok(lease));

        // The endpoint only sees the broker trait when its process dies.
        let broker: Arc<dyn GpuSurfaceBroker> = host.clone();
        broker.revoke_process(7);
        assert_eq!(host.resolve(handle, &access(1)), Err(SurfaceDenied::UnknownSurface));
        host.grant(handle, grant(lease, 1));
        assert_eq!(host.live_grants(), 0, "a grant racing the death of its process is dropped");
        assert_eq!(host.acquire_for_producer(id, 7), Err(LeaseError::ProcessRevoked(7)));
        assert!(matches!(host.state(lease.slot), Some(SurfaceSlotState::CompositorOwned { readers: 1, .. })),
            "the compositor's read keeps the slot it already sampled");
        assert!(host.release_reader(lease.slot, None).unwrap().is_empty());
        assert!(host.on_fence_complete(GpuFenceToken(11)).is_empty());
        assert_eq!(host.on_fence_complete(GpuFenceToken(12)), vec![lease.backing_alloc]);
        assert_eq!(host.stats().live_allocations, 0);
    }

    #[test]
    fn hosts_and_backends_resolve_through_one_registry() {
        let host = InProcessBrowserHost::default();
        let broker = host.gpu.clone();
        let id = surface(&broker, 9, 7);
        let lease = frame(&broker, id, 7);
        let handle = ExternalSurfaceId::Canvas(broker.issue_canvas_handle());
        host.gpu_surface_registry().grant(handle, grant(lease, 1));
        let backend = broker.attach_backend(Arc::new(wt::MockGpuBackend::new()));
        assert_eq!(backend.limits(), wt::GpuBackend::limits(&wt::MockGpuBackend::new()));
        let registry = backend.surface_registry().expect("the host registry");
        assert_eq!(registry.resolve(handle, &access(1)), Ok(lease));
        host.gpu.revoke_context(9);
        assert_eq!(registry.resolve(handle, &access(1)), Err(SurfaceDenied::UnknownSurface));
    }
}
