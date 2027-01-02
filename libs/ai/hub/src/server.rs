//! The HTTP service: endpoint routing on top of the in-repo
//! `makepad-network` `HttpServer` (same structure as studio/hub gateway.rs),
//! plus workers for realtime speech, heavy GPU jobs, local decode and cloud chat.

use crate::backend::{
    backend_live_supported, create_backend, list_loras, lora_dir, model_availability,
    validate_loras_for_backend, BackendCtx, ContentBackend, GenerateParams, LiveParams,
};
use crate::download::{DownloadProgress, Downloader};
use crate::error::AssetAiError;
use crate::gpu::GpuCache;
use crate::gpu_pacing_shm::{monotonic_ns, PacingMap, SharedGpuPacing, ACTIVE_NS};
use crate::jobs::{JobParams, QueuePolicy, SharedJobs};
use crate::protocol::*;
use crate::realtime::RealtimeSession;
use crate::registry::{ModelSpec, Registry};
use crate::residency::{self, ResidencyConfig};
use makepad_micro_serde::{DeJson, SerJson};
use makepad_strict_json::{self as json, Value};
use makepad_network::http_server::WebSocketOut;
use makepad_network::{
    start_http_server, HttpServer, HttpServerHeaders, HttpServerRequest, HttpServerResponse,
};
use std::collections::HashMap;
use std::fs;
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const POST_MAX_SIZE: u64 = 128 * 1024 * 1024;
/// A 20-minute, 44.1 kHz stereo PCM16 WAV is about 269 MiB after base64.
/// Leave room for the JSON envelope while keeping ordinary POSTs bounded by
/// `POST_MAX_SIZE`.
pub const MAX_JOB_BODY_BYTES: u64 = 384 * 1024 * 1024;

fn job_body_size_overrides() -> Vec<(String, u64)> {
    vec![
        ("/generate".to_string(), MAX_JOB_BODY_BYTES),
        ("/jobs".to_string(), MAX_JOB_BODY_BYTES),
    ]
}

pub struct ServiceConfig {
    /// Bind host, default "0.0.0.0"; forced to loopback when networked hub access is off.
    pub host: String,
    /// 0 picks a free port (tests); the fleet default is `DEFAULT_PORT`.
    pub port: u16,
    pub cache_dir: PathBuf,
    pub registry: Registry,
    pub downloader: Downloader,
    /// Peer-assisted model-cache distribution knobs (all optional; env/file
    /// fallbacks — see [`crate::peer_serve::PeerOptions`]).
    pub peer: crate::peer_serve::PeerOptions,
    /// Partition advertised on `/health` and LAN beacons.
    pub fleet: String,
}

pub struct ServiceHandle {
    pub activity_monitor: crate::activity::Monitor,
    pub addr: SocketAddr,
    pub http_thread: makepad_network::HttpServerThread,
    pub route_thread: JoinHandle<()>,
    pub worker_thread: JoinHandle<()>,
    /// The per-data-dir lock. Hold this for the life of the daemon (main.rs
    /// never drops its handle). Dropping the handle releases it (tests rely
    /// on that for restarts).
    pub singleton: ServiceLock,
    /// The live service state, for hosts that supervise the service
    /// in-process (the machine node's idle clock reads job and residency
    /// facts from here).
    pub shared: Arc<ServiceShared>,
    /// The TLS fronts and the beacon of a network-reachable node (empty on a
    /// loopback node): what [`ServiceHandle::stop`] closes first.
    fleet_run: FleetRun,
    fleet_view_thread: JoinHandle<()>,
    /// The loopback surface: where this machine's apps reach the hub (with the machine token),
    /// the address itself on a loopback node, the server behind the TLS front on a fleet node.
    pub local_addr: SocketAddr,
    /// This hub's entry in `~/.makepad/run` ([`ServiceHandle::register_on_machine`]).
    node_entry: Option<std::path::PathBuf>,
}

/// What a fleet node runs on the network: its TLS front(s) and its beacon.
#[derive(Default)]
struct FleetRun {
    #[cfg(not(target_arch = "wasm32"))]
    fronts: Vec<makepad_network::fleet::front::FrontHandle>,
    beacon: Option<crate::discovery::Beacon>,
}

impl ServiceHandle {
    /// Stops this service in-process (the desktop AI Hub app's Enabled switch, a backend
    /// toggle, an inactivity turn-off): admission closes and running jobs are handed back
    /// (as [`drain_for_stop`]), the beacon stops, the TLS front closes its port, the
    /// loopback server and every worker thread end, the loaded models are released and the
    /// service locks are dropped. A new [`start_service`] may follow in the same process.
    pub fn stop(self) {
        let ServiceHandle { activity_monitor, http_thread, route_thread, worker_thread, singleton, shared, mut fleet_run, fleet_view_thread, node_entry, .. } = self;
        if let Some(entry) = node_entry {
            let _ = std::fs::remove_file(entry);
        }
        drain_for_stop(&shared, Duration::from_secs(3));
        if let Some(beacon) = fleet_run.beacon.as_mut() {
            beacon.stop();
        }
        #[cfg(not(target_arch = "wasm32"))]
        for front in &mut fleet_run.fronts {
            front.stop();
        }
        http_thread.stop();
        // The route thread ends with the last connection, and a client stays connected until it
        // hears something: an app's kernel stream would keep this stop waiting and the app
        // waiting on it, with its link open and nothing ever coming. Their close tells them.
        for (_, socket) in shared.web_sockets.lock().unwrap().take().into_iter().flatten() {
            let _ = socket.send(WebSocketOut::Close);
        }
        shared.stopped.store(true, std::sync::atomic::Ordering::SeqCst);
        fleet_view_thread.thread().unpark();
        let _ = fleet_view_thread.join();
        crate::fleet_report::stop_probe_workers();
        let _ = route_thread.join();
        let _ = worker_thread.join();
        drop(activity_monitor);
        shared.residency_claims.lock().unwrap_or_else(|e| e.into_inner()).clear();
        drop(singleton);
    }

    /// Registers this hub for the apps on this machine: its loopback surface in
    /// `~/.makepad/run` ([`crate::machine`]), reached with the machine token. [`ServiceHandle::stop`]
    /// takes the entry away again.
    pub fn register_on_machine(&mut self) -> std::io::Result<()> {
        let entry = crate::machine::NodeEntry { pid: std::process::id() as u64, port: self.local_addr.port(), pipes_hash: 0 };
        self.node_entry = Some(crate::machine::write_node_entry(&self.shared.node_key, &entry)?);
        Ok(())
    }
}

/// One service per data dir, on every OS alike: the cache-dir lock. A real
/// install keeps one service per data dir; tests run several services at
/// once, each with its own dir.
pub struct ServiceLock {
    _cache_file: fs::File,
}

fn acquire_service_lock(cache_dir: &Path) -> Result<ServiceLock, AssetAiError> {
    let path = cache_dir.join("service.lock");
    let file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| AssetAiError::Io(format!("open {}: {e}", path.display())))?;
    match file.try_lock() {
        Ok(()) => Ok(ServiceLock { _cache_file: file }),
        Err(_) => Err(AssetAiError::Io(format!(
            "another {} service already owns {} — one service per data dir (it serves every GPU); not starting a second",
            crate::SERVICE_NAME,
            cache_dir.display()
        ))),
    }
}

/// Per-model runtime state surfaced on `/models`.
#[derive(Clone, Debug)]
pub enum ModelTrack {
    Absent,
    Downloading {
        done: u64,
        total: Option<u64>,
        file: String,
    },
    Ready,
    Loaded,
    Error(String),
}

pub struct ArtifactMeta {
    /// The file it is kept in; empty when it is kept in memory (`bytes`).
    pub path: PathBuf,
    /// A memory-only job's result (`memory_only`): never written to disk.
    pub bytes: Option<Arc<[u8]>>,
    pub content_type: String,
    /// Lowercase-hex SHA-256 of the artifact bytes, computed at persist time
    /// — the hash-verified handoff contract (JSON `sha256` field + the
    /// `X-Artifact-Sha256` response header fetchers verify against).
    pub sha256: String,
    pub byte_len: u64,
    /// Served to this machine's apps alone. Kept here, not read from the job: its record can go
    /// before the bytes do.
    pub local_only: bool,
}

/// How a job's results are kept.
#[derive(Clone, Copy)]
struct Keep {
    /// In memory, never on disk.
    memory_only: bool,
    local_only: bool,
}

impl Keep {
    /// Results of a domain that stays on this machine never reach the disk either.
    fn new(domain: crate::registry::Domain, memory_only: bool) -> Self {
        let local_only = domain.stays_on_this_machine();
        Self { memory_only: memory_only || local_only, local_only }
    }
}

// Model runtimes can own their own execution threads. Register a process-wide
// probe once, before any worker opens a device. No dependency back on the hub.
#[derive(Default)]
struct HostPacing {
    mapping: Option<PacingMap>,
    local: SharedGpuPacing,
    ai_first: std::sync::atomic::AtomicBool,
}

impl HostPacing {
    fn page(&self) -> &SharedGpuPacing {
        self.mapping.as_deref().unwrap_or(&self.local)
    }

    fn active(&self) -> bool {
        !self.ai_first.load(std::sync::atomic::Ordering::Relaxed) && self.page().is_ui_active(monotonic_ns())
    }

    fn speech_burst<'a>(&'a self, gate: &'a crate::gpu_qos::PreemptGate) -> SpeechBurst<'a> {
        let guard = gate.acquire_realtime();
        let page = self.page();
        page.realtime_ai_active.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        page.seq.fetch_add(1, std::sync::atomic::Ordering::Release);
        SpeechBurst { page, _guard: guard }
    }
}

struct SpeechBurst<'a> {
    page: &'a SharedGpuPacing,
    _guard: crate::gpu_qos::RealtimeGuard<'a>,
}

impl Drop for SpeechBurst<'_> {
    fn drop(&mut self) {
        self.page.realtime_ai_active.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        self.page.seq.fetch_add(1, std::sync::atomic::Ordering::Release);
    }
}

fn host_pacing() -> &'static Arc<HostPacing> {
    static HOST: OnceLock<Arc<HostPacing>> = OnceLock::new();
    HOST.get_or_init(|| {
        let mapping = PacingMap::open().map_err(|e| {
            eprintln!("[gpu] pacing page unavailable, using /control/pacing: {e}");
        }).ok();
        Arc::new(HostPacing { mapping, ..Default::default() })
    })
}

#[cfg(target_os = "macos")]
thread_local! {
    static REALTIME: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn install_gpu_pacing() -> Arc<HostPacing> {
    let pacing = host_pacing().clone();
    pacing.ai_first.store(false, std::sync::atomic::Ordering::Relaxed);
    #[cfg(all(target_os = "macos", feature = "stt"))]
    makepad_ai_speech::whisper::GpuPacing::follow_ui(|| host_pacing().active(), || REALTIME.get());
    #[cfg(all(target_os = "macos", not(feature = "stt"), feature = "ai-common"))]
    makepad_ai_common::backend::metal::install_gpu_pacing(|| host_pacing().active(), || REALTIME.get());
    #[cfg(all(any(target_os = "linux", windows), feature = "cuda"))]
    makepad_ai_cuda::install_gpu_pacing(|| host_pacing().active());
    pacing
}

pub struct ServiceShared {
    pacing: Arc<HostPacing>,
    #[cfg(all(test, feature = "llm"))]
    payload_gates: lifecycle_tests::PayloadGates,
    // The owner and HTTP callers share partial updates to activity and the UI reserve.
    local_use: Mutex<()>,
    pub activity: Arc<crate::activity::ActivityGate>,
    /// The two claude-cli switches (LAN use, PR reviews), set by the hub's owner.
    pub claude: crate::claude_cli::Scopes,
    pub registry: Registry,
    pub cache_dir: PathBuf,
    pub downloader: Downloader,
    pub jobs: SharedJobs,
    pub models: Mutex<HashMap<String, ModelTrack>>,
    pub artifacts: Mutex<HashMap<String, ArtifactMeta>>,
    pub gpu: GpuCache,
    /// Concurrent inspectors share one header read per installed model and session layout.
    #[cfg(feature = "llm")]
    llm_plans: Mutex<HashMap<(String, String, u32), Arc<OnceLock<()>>>>,
    /// Idle-card VRAM ceiling measured before any service model loaded and
    /// refreshed whenever an eviction pass leaves no resident behind.
    pub vram_usable: residency::UsableVram,
    /// Non-loopback nodes: the per-process secret the TLS front stamps on
    /// every request it authenticated ([`crate::front`]). None on a
    /// loopback-only node, whose callers are all machine-local.
    front_secret: Option<String>,
    /// Actual listener state, independent of the role or networking setting.
    lan_listening: bool,
    /// Swap an immutable view under a short lock; no network I/O in route_get.
    fleet_view: Mutex<Arc<crate::fleet_report::FleetView>>,
    /// Which client submitted each job (cancel and leases are owner-only).
    job_owners: Mutex<HashMap<String, String>>,
    /// Random per-start id shared by /health and the discovery beacon.
    pub node_id: u64,
    /// Durable node identity (cache-dir `node-key` file, 32 hex chars):
    /// stable across restarts/redeploys, unlike `node_id`.
    pub node_key: String,
    /// Unix ms this process started (restart observability).
    pub started_ms: u64,
    /// VRAM admission/eviction policy (see [`crate::residency`]).
    pub residency: ResidencyConfig,
    /// Models clients hold resident for a while (`POST /control/model
    /// {"action": "hold"}`): kept like pins until released or run out.
    pub holds: residency::Holds,
    /// Set by the desktop while Voice Control is enabled.
    voice_pinned: std::sync::atomic::AtomicBool,
    /// Last time each model's backend ran a job (LRU input for eviction).
    pub last_used: Mutex<HashMap<String, Instant>>,
    /// Partition advertised on `/health` and LAN beacons.
    pub fleet: String,
    /// Peer-assisted model distribution state: transfer secret, serve
    /// bounds, in-flight serve leases, operator-injected sources.
    pub peer: crate::peer_serve::PeerRuntime,
    /// Remote-owned job leases: work lives only while its origin renews
    /// (aicore §8). Origin-less submits (every legacy client) take no lease
    /// and behave exactly as before — absence is the compatibility story.
    pub leases: Mutex<crate::lease::LeaseTable>,
    /// The service's bound HTTP port, published in machine residency claims
    /// so co-located apps route to this node instead of double-loading.
    pub port: u16,
    /// Machine residency elections this process holds, one guard per loaded
    /// model (aicore §3). Dropping a guard (or dying) reopens the election.
    pub residency_claims: Mutex<HashMap<String, crate::machine::ResidencyGuard>>,
    /// Live/realtime sessions currently running, keyed by job id. Reachable
    /// from both the worker thread (`server::execute_live_job`, which
    /// inserts/removes) and `route_loop` (which feeds it websocket traffic).
    /// At most one entry in practice — one GPU = one job — but keyed by job
    /// id rather than a single `Option` so a session mid-teardown never
    /// collides with a new one for a different job id.
    pub realtime_sessions: Mutex<HashMap<String, Arc<RealtimeSession>>>,
    /// The `stt_stream` utterances queued or running, keyed by job id.
    #[cfg(feature = "stt")]
    stt_sessions: Mutex<HashMap<String, Arc<crate::realtime::SttStreamSession>>>,
    /// `web_socket_id -> job_id`, populated on `ConnectWebSocket` so a later
    /// `BinaryMessage`/`TextMessage`/`DisconnectWebSocket` (which only carry
    /// the socket id) can find the right session.
    pub ws_sessions: Mutex<HashMap<u64, String>>,
    /// The websockets open now, and the sender for each; None once the
    /// service stops, when a new one closes as it comes.
    pub web_sockets: Mutex<Option<HashMap<u64, mpsc::Sender<WebSocketOut>>>>,
    /// The resident backends, shared by every worker thread.
    ///
    /// One map behind one lock because **residency is a whole-device
    /// decision**: admitting a model may evict another, and two threads each
    /// keeping their own map would each believe they owned the GPU and would
    /// evict out from under one another. During generation a worker owns
    /// the synchronous backend or uses a concurrent handle. Neither holds
    /// the map lock while waiting for a speech burst to finish.
    pub backends: Mutex<HashMap<String, Box<dyn ContentBackend>>>,
    /// Models temporarily owned by synchronous workers still occupy the device.
    exclusive_backends: std::sync::atomic::AtomicUsize,
    /// Set by [`ServiceHandle::stop`]: the worker loops and the lease reaper end.
    pub stopped: std::sync::atomic::AtomicBool,
    /// The address this hub's own routed work reaches it at (`/talk`'s stages, routed
    /// `/generate`): its front on a fleet node, else its loopback address. Set when it serves.
    routing_home: OnceLock<String>,
}

fn effective_listen_host(configured: &str, bind_ok: bool) -> &str {
    if bind_ok {
        configured
    } else if configured.contains(':') {
        "[::1]"
    } else {
        "127.0.0.1"
    }
}

pub fn start_service(mut config: ServiceConfig) -> Result<ServiceHandle, AssetAiError> {
    let ip = config.host.trim_start_matches('[').trim_end_matches(']').parse()
        .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));
    config.host = effective_listen_host(&config.host, makepad_network::lan::hub_bind_ok(SocketAddr::new(ip, config.port))).to_string();
    fs::create_dir_all(&config.cache_dir)
        .map_err(|e| AssetAiError::Io(format!("cache dir {}: {e}", config.cache_dir.display())))?;
    // The LoRA drop-box: operators copy adapter safetensors in here and
    // `GET /loras` lists them. Created up front so the directory exists to
    // copy into on a fresh box.
    let loras_dir = lora_dir(&config.cache_dir);
    fs::create_dir_all(&loras_dir)
        .map_err(|e| AssetAiError::Io(format!("loras dir {}: {e}", loras_dir.display())))?;
    // One service per data dir: take its lock before binding or mutating
    // cache state.
    let singleton = acquire_service_lock(&config.cache_dir)?;
    crate::llm_context::load_persisted(&config.cache_dir);
    crate::ram::peaks().keep_at(config.cache_dir.join("host-peaks.tsv"));

    // start_http_server does not report its bound address, so port 0 is
    // resolved by probing for a free port first (bind/drop; tiny race,
    // acceptable — port 0 is a test convenience).
    let port = if config.port == 0 {
        let probe = TcpListener::bind((config.host.trim_start_matches('[').trim_end_matches(']'), 0))
            .map_err(|e| AssetAiError::Http(format!("probe bind {}: {e}", config.host)))?;
        let port = probe
            .local_addr()
            .map_err(|e| AssetAiError::Http(format!("probe addr: {e}")))?
            .port();
        drop(probe);
        port
    } else {
        config.port
    };
    let addr: SocketAddr = format!("{}:{}", config.host, port)
        .parse()
        .map_err(|e| AssetAiError::Http(format!("bad listen address {}:{port}: {e}", config.host)))?;
    // A hub that serves claude-cli does so only as the enabled, LAN-bound,
    // credentialed fleet node (see crate::claude_cli), whoever built the config.
    if config.registry.models.iter().any(|spec| spec.backend == crate::claude_cli::BACKEND) {
        crate::claude_cli::check_serving(addr).map_err(AssetAiError::Io)?;
    }
    if config.registry.models.iter().any(|spec| spec.backend == crate::codex_hub::MODEL_ID) {
        crate::codex_hub::check_serving(addr).map_err(AssetAiError::Io)?;
    }

    let pacing = install_gpu_pacing();

    // Initial model states from what is already in the cache. Use the same
    // full hardware snapshot as request/discovery availability so an empty-
    // artifact backend with hard GPU requirements does not start as Ready on
    // unknown or incompatible hardware.
    // A cold thread makes this a no-op; if startup is ever reached after an
    // in-process service restart, do not publish an allocator-depressed VRAM
    // ceiling inherited from the previous run.
    let startup_trim = residency::trim_cached_pool_with(crate::gpu::query_gpu, || {
        release_worker_thread_device_caches(&mut |_| {});
    });
    let startup_gpu = startup_trim.after_gpu;
    let startup_usable_mb = residency::usable_vram_mb(&startup_gpu);
    let mut models = HashMap::new();
    for spec in &config.registry.models {
        let state = if spec.files.is_empty() {
            if model_availability(spec, &startup_gpu, 0).is_ok() {
                ModelTrack::Ready
            } else {
                ModelTrack::Absent
            }
        } else if spec.files_present(&config.cache_dir) {
            ModelTrack::Ready
        } else {
            ModelTrack::Absent
        };
        models.insert(spec.id.clone(), state);
    }

    let node_id = crate::discovery::mint_node_id();
    let node_key = load_or_create_node_key(&config.cache_dir);
    // A data dir copied or linked from another hub's carries its node key: started, this hub
    // would take that hub's machine entry (this machine's apps would reach it instead) and its
    // fleet identity.
    if let Some(holder) = crate::machine::node_key_holder(&node_key) {
        return Err(AssetAiError::Io(format!(
            "node key {} is held by the hub at pid {} (loopback port {}): the data dir {} carries another hub's identity, as a copied or linked one does; not starting",
            &node_key[..node_key.len().min(8)],
            holder.pid,
            holder.port,
            config.cache_dir.display()
        )));
    }

    // A node reachable from the network serves only through its TLS front,
    // with fleet credentials, and refuses to start without them (no open
    // mode). A loopback-only node is machine-local and needs none.
    let fleet_mode = if addr.ip().to_canonical().is_loopback() {
        None
    } else {
        Some(FleetMode::load(&config.cache_dir, &node_key, &crate::discovery::normalize_fleet(&config.fleet), addr)?)
    };
    let inner_addr = match &fleet_mode {
        None => addr,
        Some(_) => {
            let probe = TcpListener::bind(("127.0.0.1", 0))
                .map_err(|e| AssetAiError::Http(format!("inner bind: {e}")))?;
            let inner = probe.local_addr().map_err(|e| AssetAiError::Http(format!("inner addr: {e}")))?;
            drop(probe);
            inner
        }
    };
    let activity = crate::activity::ActivityGate::new(crate::activity::Config::from_env());
    let jobs = SharedJobs::new();
    jobs.with(|store|store.set_activity(activity.clone()));
    let peer = crate::peer_serve::PeerRuntime::resolve(&config.peer, &config.cache_dir);
    eprintln!(
        "peer-cache: serving {} (secret {}), chunk {} MiB, max {} concurrent serves, {} injected source(s)",
        if peer.serving_enabled() { "ENABLED" } else { "disabled" },
        if peer.secret.is_some() { "present" } else { "absent" },
        peer.chunk_max / (1024 * 1024),
        peer.max_serves,
        peer.env_sources.len()
    );
    let shared = Arc::new(ServiceShared {
        pacing,
        #[cfg(all(test, feature = "llm"))]
        payload_gates: Default::default(),
        local_use: Mutex::new(()),
        activity: activity.clone(),
        claude: Default::default(),
        leases: Mutex::new(crate::lease::LeaseTable::new()),
        port,
        residency_claims: Mutex::new(HashMap::new()),
        registry: config.registry,
        cache_dir: config.cache_dir,
        downloader: config.downloader.with_serve_leases(peer.leases.clone()),
        jobs,
        models: Mutex::new(models),
        artifacts: Mutex::new(HashMap::new()),
        #[cfg(feature = "llm")]
        llm_plans: Default::default(),
        gpu: GpuCache::new(),
        vram_usable: residency::UsableVram::new(startup_usable_mb),
        front_secret: fleet_mode.as_ref().map(|m| m.front_secret.clone()),
        lan_listening: fleet_mode.is_some(),
        fleet_view: Mutex::new(Arc::new(crate::fleet_report::FleetView::default())),
        job_owners: Mutex::new(HashMap::new()),
        node_id,
        node_key,
        started_ms: crate::jobs::now_ms(),
        residency: ResidencyConfig::from_env(),
        holds: residency::Holds::default(),
        voice_pinned: Default::default(),
        last_used: Mutex::new(HashMap::new()),
        fleet: crate::discovery::normalize_fleet(&config.fleet),
        peer,
        realtime_sessions: Mutex::new(HashMap::new()),
        #[cfg(feature = "stt")]
        stt_sessions: Default::default(),
        ws_sessions: Mutex::new(HashMap::new()),
        web_sockets: Mutex::new(Some(HashMap::new())),
        backends: Mutex::new(HashMap::new()),
        exclusive_backends: Default::default(),
        stopped: std::sync::atomic::AtomicBool::new(false),
        routing_home: std::sync::OnceLock::new(),
    });
    // LAN autodiscovery: announce this node so clients pick it up without a
    // fleet-file edit. Frontends keep only beacons whose fleet matches.
    // A loopback node is found through ~/.makepad/run, not the LAN; a fleet
    // node announces itself with its signed beacon once its front is up.

    let (request_tx, request_rx) = mpsc::channel::<HttpServerRequest>();
    // Character chains relay self-contained GLBs between mesh, rig, and
    // motion nodes. Keep their existing bound; only job submission accepts
    // the larger stems envelope.
    let http_thread = start_http_server(HttpServer {
        listen_address: inner_addr,
        request: request_tx,
        post_max_size: POST_MAX_SIZE,
        post_max_size_overrides: job_body_size_overrides(),
        pre_admit_posts: false,
        // Behind the front every connection comes from loopback; the
        // per-address limits key on the client the front names.
        client_ip_resolver: fleet_mode.as_ref().map(|_| makepad_network::fleet::front::peer_from_headers as fn(&_) -> _),
        trusted_proxy: fleet_mode.as_ref().map(|_| makepad_network::fleet::front::is_loopback as fn(_) -> _),
        allowed_methods: None,
    })
    .ok_or_else(|| AssetAiError::Http(format!("cannot bind http server at {inner_addr}")))?;
    let (addr, fleet_run) = match fleet_mode {
        None => (addr, FleetRun::default()),
        Some(mode) => mode.start(node_id, inner_addr, &shared)?,
    };

    let activity_monitor = crate::activity::Monitor::start(activity, shared.jobs.clone())
        .map_err(|e| AssetAiError::Io(format!("start activity monitor: {e}")))?;
    let route_shared = shared.clone();
    let route_thread = std::thread::spawn(move || route_loop(route_shared, request_rx, addr));
    let fleet_shared = Arc::downgrade(&shared);
    let fleet_view_thread = std::thread::Builder::new().name("ai-hub-fleet-view".into()).spawn(move || loop {
        let Some(shared) = fleet_shared.upgrade() else { break };
        if shared.stopped.load(std::sync::atomic::Ordering::SeqCst) { break; }
        let view = Arc::new(crate::fleet_report::FleetView::refresh(&crate::discovery::start_listener()));
        let previous = std::mem::replace(&mut *shared.fleet_view.lock().unwrap_or_else(|e| e.into_inner()), view);
        drop(previous);
        drop(shared);
        std::thread::park_timeout(Duration::from_secs(5));
    }).expect("spawn fleet view worker");
    let reaper_shared = shared.clone();
    std::thread::Builder::new()
        .name("ai-hub-lease-reaper".into())
        .spawn(move || {
            while !reaper_shared.stopped.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(crate::lease::KEEPALIVE_INTERVAL);
                let _ = reap_lapsed_leases(&reaper_shared);
            }
        })
        .expect("spawn lease reaper");

    // One chat worker per lane. The store admits exactly this many chat turns,
    // so the two numbers are the same number by construction rather than by
    // two places agreeing: a worker with no lane to decode in would sit in the
    // session's queue where the job protocol cannot see it, and a lane with no
    // worker to feed it is capacity nobody can reach.
    //
    // No local chat worker at one lane: local turns use the heavy class there
    // (see `route_post`), so a worker would be a thread that only ever times
    // out. A box that has not opted into lanes stays exactly as it was.
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(prefetch) = crate::prefetch::PrefetchConfig::from_env() {
        crate::prefetch::start(shared.clone(), prefetch);
    }

    let chat_lanes = crate::llm_backend::configured_lane_count();
    let chat_lanes = if chat_lanes > 1 { chat_lanes } else { 0 };
    shared
        .jobs
        .with(|store| store.set_chat_slots(chat_lanes.max(1)));
    let mut lane_threads: Vec<JoinHandle<()>> = (0..chat_lanes)
        .map(|index| {
            let chat_shared = shared.clone();
            std::thread::Builder::new()
                .name(format!("asset-ai-chat-{index}"))
                .spawn(move || lane_worker_loop(chat_shared, crate::jobs::JobClass::Chat))
                .expect("spawn chat worker")
        })
        .collect();

    if shared.registry.models.iter().any(|spec| matches!(spec.domain, crate::registry::Domain::Stt | crate::registry::Domain::Speech)) {
        for index in 0..shared.jobs.with(|store| store.speech_slots()) {
            let worker = shared.clone();
            lane_threads.push(std::thread::Builder::new().name(format!("asset-ai-speech-{index}"))
                .spawn(move || lane_worker_loop(worker, crate::jobs::JobClass::SpeechRealtime))
                .expect("spawn speech worker"));
        }
    }

    if shared.registry.models.iter().any(|spec| spec.backend == crate::codex_hub::BACKEND) {
        let lanes = crate::codex_hub::worker_count();
        shared.jobs.with(|store| store.set_codex_slots(lanes));
        for index in 0..lanes {
            let worker = shared.clone();
            lane_threads.push(std::thread::Builder::new().name(format!("asset-ai-codex-{index}"))
                .spawn(move || lane_worker_loop(worker, crate::jobs::JobClass::Codex))
                .expect("spawn Codex worker"));
        }
    }

    let worker_shared = shared.clone();
    let worker_thread = std::thread::spawn(move || worker_loop(worker_shared, lane_threads));

    Ok(ServiceHandle {
        activity_monitor,
        addr,
        http_thread,
        route_thread,
        worker_thread,
        singleton,
        shared,
        fleet_run,
        fleet_view_thread,
        local_addr: inner_addr,
        node_entry: None,
    })
}

/// Fleet operation of a network-reachable node: its own TLS identity
/// (made on first start) and the fleet key that checks client proofs (all
/// under `<cache>/fleet`).
#[cfg(not(target_arch = "wasm32"))]
struct FleetMode {
    verifier: Arc<makepad_network::fleet::id::Verifier>,
    identity: makepad_network::tls::TlsIdentity,
    fleet: String,
    listen: SocketAddr,
    edge: Option<SocketAddr>,
    front_secret: String,
}

/// The node key (made on first use), this machine's fleet credential name
/// and the fingerprint of a TLS certificate as the node's front would
/// present it ([`makepad_network::fleet::id::server_identity`]; the
/// certificate gets a fresh serial per process, its key and credential stay).
#[cfg(not(target_arch = "wasm32"))]
pub fn fleet_identity(cache_dir: &Path) -> Result<(String, String, String), AssetAiError> {
    fs::create_dir_all(cache_dir).map_err(|e| AssetAiError::Io(format!("{}: {e}", cache_dir.display())))?;
    let node_key = load_or_create_node_key(cache_dir);
    let (identity, _verifier) = makepad_network::fleet::id::server_identity(&format!("makepad ai node {node_key}")).map_err(AssetAiError::Io)?;
    let name = makepad_network::fleet::id::me().map(|me| me.cred.name.clone()).unwrap_or_default();
    Ok((node_key, name, identity.fingerprint_hex()))
}

/// A browser cannot listen: no fleet mode on the web.
#[cfg(target_arch = "wasm32")]
struct FleetMode {
    front_secret: String,
}

#[cfg(target_arch = "wasm32")]
impl FleetMode {
    fn load(_cache_dir: &Path, _node_key: &str, _fleet: &str, addr: SocketAddr) -> Result<Self, AssetAiError> {
        Err(AssetAiError::Io(format!("cannot serve on {addr} from a browser")))
    }

    fn start(self, _node_id: u64, inner: SocketAddr, _shared: &Arc<ServiceShared>) -> Result<(SocketAddr, FleetRun), AssetAiError> {
        Ok((inner, FleetRun::default()))
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl FleetMode {
    fn load(_cache_dir: &Path, node_key: &str, fleet: &str, addr: SocketAddr) -> Result<Self, AssetAiError> {
        let refuse = |why: String| {
            AssetAiError::Io(format!(
                "this node listens on {addr} but {why}; a network-reachable node serves only to fleet credentials \
                 (see tools/fleet-identity.md)"
            ))
        };
        let (identity, verifier) = makepad_network::fleet::id::server_identity(&format!("makepad ai node {node_key}")).map_err(refuse)?;
        let edge = match std::env::var("MAKEPAD_AI_HUB_EDGE") {
            Ok(text) => Some(text.parse().map_err(|_| refuse(format!("MAKEPAD_AI_HUB_EDGE {text:?} is not an address:port")))?),
            Err(_) => None,
        };
        let mut secret = [0u8; 32];
        makepad_network::tls::os_random(&mut secret).map_err(|e| AssetAiError::Io(format!("random: {e}")))?;
        Ok(Self {
            verifier: Arc::new(verifier),
            identity,
            fleet: fleet.to_string(),
            listen: addr,
            edge,
            front_secret: makepad_network::tls::to_hex(&secret),
        })
    }

    /// Starts the TLS front (and the edge, when configured) and the
    /// beacon; returns the public address.
    fn start(self, node_id: u64, inner: SocketAddr, shared: &Arc<ServiceShared>) -> Result<(SocketAddr, FleetRun), AssetAiError> {
        for addr in std::iter::once(self.listen).chain(self.edge) {
            if !makepad_network::lan::hub_bind_ok(addr) {
                return Err(AssetAiError::Io(format!("{addr}: peer listeners need a fleet-server role (ai_hub_role = server) or Networked AI hub on a user machine (networked_ai_hub = on)")));
            }
        }
        let mut run = FleetRun::default();
        let server = |identity: makepad_network::tls::TlsIdentity| {
            makepad_network::tls::TlsServer::new(identity).map_err(|e| AssetAiError::Http(format!("TLS server: {e}")))
        };
        let fp = self.identity.fingerprint_hex();
        if let Some(edge) = self.edge {
            let identity = makepad_network::tls::TlsIdentity {
                key: self.identity.key,
                cert_der: self.identity.cert_der.clone(),
                fingerprint: self.identity.fingerprint,
                dir: self.identity.dir.clone(),
            };
            let front = makepad_network::fleet::front::start_front(makepad_network::fleet::front::FrontConfig {
                listen: edge,
                inner: std::sync::Arc::new(move |_: &str| inner),
                inner_headers: Vec::new(),
                tls: server(identity)?,
                verifier: self.verifier.clone(),
                front_secret: self.front_secret.clone(),
                policy: std::sync::Arc::new(|peer: &makepad_network::fleet::id::Peer, method: &str, path: &str| crate::fleet_routes::route_allowed(peer, true, method, path)),
                max_total: 64,
                max_per_ip: 8,
                label: "edge",
            })
            .map_err(|e| AssetAiError::Http(format!("edge bind {edge}: {e}")))?;
            run.fronts.push(front);
            eprintln!("fleet: edge (device routes only) on {edge}");
        }
        let front = makepad_network::fleet::front::start_front(makepad_network::fleet::front::FrontConfig {
            listen: self.listen,
            inner: std::sync::Arc::new(move |_: &str| inner),
            inner_headers: Vec::new(),
            tls: server(self.identity)?,
            verifier: self.verifier.clone(),
            front_secret: self.front_secret.clone(),
            policy: std::sync::Arc::new(|peer: &makepad_network::fleet::id::Peer, method: &str, path: &str| crate::fleet_routes::route_allowed(peer, false, method, control_policy_path(path))),
            max_total: makepad_network::fleet::front::LAN_MAX_TOTAL,
            max_per_ip: makepad_network::fleet::front::LAN_MAX_PER_IP,
            label: "front",
        })
        .map_err(|e| AssetAiError::Http(format!("TLS front bind {}: {e}", self.listen)))?;
        run.fronts.push(front);
        eprintln!("fleet: TLS front on {} (certificate {fp})", self.listen);
        // Every node beacons, a claude-cli hub too: the beacon only says where
        // the TLS front is (the front still wants a fleet credential), and the
        // fleet's apps find the hub's Claude the way they find its Qwen. No
        // automatic route ever picks claude-cli (fleet::is_explicit_only).
        let bind_ip = match self.listen.ip() {
            std::net::IpAddr::V4(ip) if !ip.is_unspecified() => Some(ip),
            _ => None,
        };
        run.beacon = crate::discovery::start_fleet_beacon_bound(bind_ip, node_id, self.listen.port(), self.fleet.clone(), shared.node_key.clone());
        Ok((self.listen, run))
    }
}

pub use crate::node_conf::load_or_create_node_key;

// ---------------------------------------------------------------------------
// Routing
// ---------------------------------------------------------------------------

/// Why a request is a web page's and not an app's or a fleet machine's, None when it is not.
/// A request the fleet front stamped has proved a fleet credential on its TLS link, which a
/// page cannot do; its Host is the name the fleet client dialled (a LAN address or name), so
/// the loopback rules do not apply to it. Every other request reached the hub from this
/// machine, and a browser on the machine is one of those ([`crate::page_gate`]).
fn foreign_page(shared: &ServiceShared, headers: &HttpServerHeaders) -> Option<String> {
    let through_front = shared
        .front_secret
        .as_deref()
        .is_some_and(|secret| makepad_network::fleet::front::caller_from_headers(&headers.lines, secret).is_some());
    if through_front {
        return None;
    }
    crate::page_gate::refusal(headers)
}

/// The gate in front of every route (GET, POST, the websocket upgrades, `/realtime`,
/// `/control/watch`, blobs, `/kernel`): the request back when it may go on, else answered
/// 403 here (an upgraded socket closed) and not seen by any route.
fn admit(shared: &ServiceShared, request: HttpServerRequest) -> Option<HttpServerRequest> {
    let (HttpServerRequest::Get { headers, .. }
    | HttpServerRequest::Post { headers, .. }
    | HttpServerRequest::PostPending { headers, .. }
    | HttpServerRequest::ConnectWebSocket { headers, .. }) = &request
    else {
        // a websocket message or its end: of a socket this gate let in, or one no route knows
        return Some(request);
    };
    let Some(why) = foreign_page(shared, headers) else {
        return Some(request);
    };
    let refusal = error_json(403, why);
    match request {
        HttpServerRequest::Get { response_sender: to, .. }
        | HttpServerRequest::Post { response: to, .. } => {
            let _ = to.send(refusal);
        }
        HttpServerRequest::PostPending { body, .. } => body.reject(refusal),
        HttpServerRequest::ConnectWebSocket { response_sender, .. } => {
            let _ = response_sender.send(WebSocketOut::Close);
        }
        _ => {}
    }
    None
}

type RouteJob = Box<dyn FnOnce() -> HttpServerResponse + Send>;
type RouteReply = mpsc::Sender<HttpServerResponse>;

/// Each route worker owns its FIFO. The response goes directly to the waiting connection.
pub(crate) struct RouteWorker {
    send: mpsc::Sender<(RouteJob, RouteReply)>,
    threads: Vec<JoinHandle<()>>,
    unavailable: &'static str,
}

impl RouteWorker {
    pub(crate) fn new(name: &str, unavailable: &'static str, threads: usize) -> Self {
        assert!(threads > 0, "a route worker needs at least one thread");
        let (send, rx) = mpsc::channel::<(RouteJob, RouteReply)>();
        let rx = Arc::new(Mutex::new(rx));
        let threads = (0..threads).map(|_| {
            let rx = Arc::clone(&rx);
            std::thread::Builder::new().name(name.into()).spawn(move || loop {
                // Release the receiver before running the job so another thread can take work.
                let next = rx.lock().unwrap().recv();
                let Ok((job, reply)) = next else { break };
                let _ = reply.send(job());
            }).expect("start HTTP route worker")
        }).collect();
        Self { send, threads, unavailable }
    }

    pub(crate) fn dispatch(&self, job: RouteJob, reply: RouteReply) {
        if let Err(mpsc::SendError((_, reply))) = self.send.send((job, reply)) {
            let _ = reply.send(error_json(503, self.unavailable.into()));
        }
    }

    pub(crate) fn close(self) {
        drop(self.send);
        for thread in self.threads {
            let _ = thread.join();
        }
    }
}

pub(crate) fn room_job(request: ChatRoomRequest) -> RouteJob {
    Box::new(move || match crate::llm_backend::chat_measure::measure(request) {
        Ok(room) => ok_json(room.serialize_json()),
        Err(reason) => error_json(400, reason),
    })
}

fn route_loop(shared: Arc<ServiceShared>, request_rx: mpsc::Receiver<HttpServerRequest>, addr: SocketAddr) {
    let scheme = if addr.ip().to_canonical().is_loopback() { "http" } else { "https" };
    let ip = match addr.ip() {
        std::net::IpAddr::V4(ip) if ip.is_unspecified() => std::net::Ipv4Addr::LOCALHOST.into(),
        std::net::IpAddr::V6(ip) if ip.is_unspecified() => std::net::Ipv6Addr::LOCALHOST.into(),
        ip => ip,
    };
    let home = format!("{scheme}://{}", SocketAddr::new(ip, addr.port()));
    let _ = shared.routing_home.set(home.clone());
    let room = RouteWorker::new("chat-room", "chat room worker unavailable", 1);
    // A bye must see every lease created by a generate ahead of it.
    let generate = RouteWorker::new("generate-payload", "generate worker unavailable", 1);
    let artifact = RouteWorker::new("artifact-body", "artifact worker unavailable", 1);
    let blob_pool = shared.peer.start_pool();
    let stages = Box::new(crate::talk::HubStages(home));
    let (mut talk, worker) = crate::talk::Talk::start(stages, shared.front_secret.clone());
    while let Ok(request) = request_rx.recv() {
        let Some(mut request) = admit(&shared, request) else {
            continue;
        };
        if let HttpServerRequest::ConnectWebSocket { web_socket_id, response_sender, .. } = &request {
            match shared.web_sockets.lock().unwrap().as_mut() {
                Some(open) => { open.insert(*web_socket_id, response_sender.clone()); }
                None => {
                    let _ = response_sender.send(WebSocketOut::Close);
                    continue;
                }
            }
        }
        if talk.handle(&mut request) { continue; }
        match request {
            HttpServerRequest::Get {
                headers,
                response_sender,
            } => {
                // Blob chunks go through their own bounded worker pool so a
                // 32 MiB read never stalls /health, job polling or submits.
                if headers.path.starts_with("/kernel") {
                    route_kernel(&shared, &headers, response_sender);
                } else if headers.path.split('?').next() == Some("/control/watch") {
                    if caller_of(&shared, &headers).is_none() {
                        let _ = response_sender.send(unauthorized_response());
                        continue;
                    }
                    route_control_watch(&shared, &headers.path, response_sender);
                } else if headers.path.starts_with(crate::peer_serve::BLOB_PATH_PREFIX) {
                    let Some(caller) = caller_of(&shared, &headers) else {
                        let _ = response_sender.send(unauthorized_response());
                        continue;
                    };
                    crate::peer_serve::route_blob(&shared, blob_pool.as_ref(), &headers, &caller, response_sender);
                } else {
                    let caller = match authorize_get(&shared, &headers) {
                        Ok(caller) => caller,
                        Err(refusal) => {
                            let _ = response_sender.send(refusal);
                            continue;
                        }
                    };
                    if let Some(id) = headers.path.strip_prefix("/artifact/") {
                        match artifact_job(&shared, &caller, id) {
                            Ok(job) => artifact.dispatch(job, response_sender),
                            Err(refusal) => { let _ = response_sender.send(refusal); }
                        }
                    } else {
                        let _ = response_sender.send(route_get(&shared, &headers.path));
                    }
                }
            }
            HttpServerRequest::Post {
                headers,
                body,
                response,
            } => {
                if headers.path == "/chat/room" {
                    let Some(caller) = caller_of(&shared, &headers) else {
                        let _ = response.send(unauthorized_response());
                        continue;
                    };
                    if crate::intake_scope::is_intake(&caller.client_id) {
                        let _ = response.send(error_json(403, "intake scope: route".into()));
                        continue;
                    }
                    match std::str::from_utf8(&body).map_err(|e| e.to_string()).and_then(|text|
                        crate::protocol::deserialize_chat_room_request_lenient(text).map_err(|e| e.to_string())
                    ) {
                        Ok(request) => room.dispatch(room_job(request), response),
                        Err(e) => { let _ = response.send(error_json(400, format!("bad chat room request: {e}"))); }
                    }
                    continue;
                }
                // the intake gate answers from its own worker: the route loop never waits on the
                // upstream Messages API
                if headers.path == "/v1/messages" {
                    let client = caller_of(&shared, &headers).map(|c| c.client_id);
                    let serving = intake_serving(&shared);
                    if serving && client.as_deref().is_some_and(crate::intake_scope::is_intake) {
                        shared.claude.used(true, crate::jobs::now_ms());
                    }
                    crate::intake_scope::route_messages(&shared.cache_dir, client.as_deref(), serving, &headers.lines, body, response);
                    continue;
                }
                if headers.path.starts_with("/kernel") {
                    let _ = response.send(error_json(404, "no such kernel route".into()));
                    continue;
                }
                let caller = match post_caller(&shared, &headers) {
                    Ok(caller) => caller,
                    Err(refusal) => { let _ = response.send(refusal); continue; }
                };
                if matches!(headers.path.as_str(), "/generate" | "/bye") {
                    let shared = Arc::clone(&shared);
                    generate.dispatch(Box::new(move || post_payload(&shared, &caller, &headers, &body)), response);
                } else {
                    let _ = response.send(post_payload(&shared, &caller, &headers, &body));
                }
            }
            HttpServerRequest::PostPending { body, .. } => {
                body.reject(error_json(503, "POST pre-admission is not configured".into()));
            }
            HttpServerRequest::ConnectWebSocket {
                web_socket_id,
                headers,
                response_sender,
            } => {
                if headers.path.split('?').next() == Some("/kernel/stream") {
                    route_kernel_stream(&shared, &headers, web_socket_id, response_sender);
                    continue;
                }
                if !caller_of(&shared, &headers).is_some_and(|caller| may_read(&shared, &caller, &headers.path)) {
                    let _ = response_sender.send(WebSocketOut::Close);
                    continue;
                }
                #[cfg(feature = "stt")]
                if stt::connect(&shared, &headers.path, web_socket_id, &response_sender) {
                    continue;
                }
                let session = headers
                    .path
                    .strip_prefix("/realtime/")
                    .and_then(|job_id| shared.realtime_sessions.lock().unwrap().get(job_id).cloned());
                match session {
                    // A session that ended meanwhile has already sent this socket its end
                    // and a close; only a socket it took is tracked.
                    Some(session) => {
                        if session.add_socket(web_socket_id, response_sender) {
                            shared.ws_sessions.lock().unwrap().insert(web_socket_id, session.job_id.clone());
                        }
                    }
                    None => {
                        let _ = response_sender.send(WebSocketOut::Close);
                    }
                }
            }
            HttpServerRequest::BinaryMessage {
                web_socket_id,
                response_sender,
                data,
            } => {
                #[cfg(feature = "kernel")]
                if crate::program_serve::service().is_stream(web_socket_id) {
                    crate::program_serve::service().stream_frame(web_socket_id, data);
                    continue;
                }
                #[cfg(feature = "stt")]
                if stt::binary(&shared, web_socket_id, &data) {
                    continue;
                }
                if let Some(session) = realtime_session_for_socket(&shared, web_socket_id) {
                    if let Err(e) = session.handle_binary(&data) {
                        let _ = response_sender
                            .send(WebSocketOut::Binary(crate::realtime_wire::encode_error_message(&e.to_string()).into_bytes()));
                    }
                }
            }
            HttpServerRequest::TextMessage {
                web_socket_id,
                response_sender,
                string,
            } => {
                #[cfg(feature = "stt")]
                if stt::text(&shared, web_socket_id, &string) {
                    continue;
                }
                if let Some(session) = realtime_session_for_socket(&shared, web_socket_id) {
                    if let Err(e) = session.handle_text(&string) {
                        let _ = response_sender
                            .send(WebSocketOut::Binary(crate::realtime_wire::encode_error_message(&e.to_string()).into_bytes()));
                    }
                }
            }
            HttpServerRequest::DisconnectWebSocket { web_socket_id } => {
                if let Some(open) = shared.web_sockets.lock().unwrap().as_mut() {
                    open.remove(&web_socket_id);
                }
                #[cfg(feature = "kernel")]
                crate::program_serve::service().stream_closed(web_socket_id);
                if let Some(job_id) = shared.ws_sessions.lock().unwrap().remove(&web_socket_id) {
                    if let Some(session) = shared.realtime_sessions.lock().unwrap().get(&job_id).cloned() {
                        session.remove_socket(web_socket_id);
                    }
                    // An utterance has one socket: without it nobody hears the answer.
                    #[cfg(feature = "stt")]
                    if shared.stt_sessions.lock().unwrap().contains_key(&job_id) {
                        cancel_job_with_teardown(&shared, &job_id);
                    }
                }
            }
        }
    }
    if let Some(pool) = blob_pool {
        pool.close();
    }
    generate.close();
    artifact.close();
    room.close();
    drop(talk);
    let _ = worker.join();
}



/// The `kernel` domain (`crate::kernel_wire`): compute programs on this node, for the callers
/// [`kernel_caller`] takes. `GET /kernel` is the node's info; the programs run over the stream.
fn route_kernel(shared: &Arc<ServiceShared>, headers: &HttpServerHeaders, response_sender: mpsc::Sender<HttpServerResponse>) {
    let Some(caller) = kernel_caller(shared, headers) else {
        let _ = response_sender.send(error_json(401, "compute programs need this machine's token or a fleet machine credential".into()));
        return;
    };
    // a machine held quiet runs no programs: a client that asks finds the node busy and goes
    // to another (or its own cores)
    if let Some(reason) = quiet_refusal(shared) {
        shared.activity.refused(&format!("GET /kernel from {}", caller.client_id));
        let _ = response_sender.send(error_json(503, reason));
        return;
    }
    let path = headers.path.split('?').next().unwrap_or_default();
    #[cfg(feature = "kernel")]
    let response = if path == "/kernel" {
        let body = crate::program_serve::service().info().serialize_json().into_bytes();
        let header = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nCache-Control: no-cache\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
        HttpServerResponse::new(header, body)
    } else {
        error_json(404, "no such kernel route".into())
    };
    #[cfg(not(feature = "kernel"))]
    let response = {
        let _ = path;
        error_json(404, "this node does not serve compute programs".into())
    };
    let _ = response_sender.send(response);
}

/// `GET /kernel/stream` (websocket): one long-lived stream per client and node for compute
/// programs (frames: `crate::kernel_wire`), for the callers [`kernel_caller`] takes.
fn route_kernel_stream(shared: &Arc<ServiceShared>, headers: &HttpServerHeaders, web_socket_id: u64, response_sender: mpsc::Sender<WebSocketOut>) {
    let caller = kernel_caller(shared, headers);
    #[cfg(feature = "kernel")]
    if let Some(caller) = caller {
        if quiet_refusal(shared).is_some() {
            shared.activity.refused(&format!("kernel stream from {}", caller.client_id));
            let _ = response_sender.send(WebSocketOut::Close);
            return;
        }
        crate::program_serve::service().stream_open(web_socket_id, &caller.client_id, response_sender);
        return;
    }
    #[cfg(not(feature = "kernel"))]
    let _ = (caller, web_socket_id);
    let _ = response_sender.send(WebSocketOut::Close);
}

/// The refusal while a timed run holds the machine quiet ([`crate::activity::ActivityGate::set_quiet`]):
/// compute programs, which the AI admission gate does not take part in otherwise, stop then too.
fn quiet_refusal(shared: &ServiceShared) -> Option<String> {
    let holder = shared.activity.quiet_holder();
    (!holder.is_empty()).then(|| format!("local-use: timed-lease ({holder})"))
}

/// Who may run compute programs here: an app on this machine, by the machine token on the
/// loopback surface, or a fleet machine credential through the fleet front.
fn kernel_caller(shared: &ServiceShared, headers: &HttpServerHeaders) -> Option<makepad_network::fleet::front::Caller> {
    if crate::machine::token_in_headers(&headers.lines) {
        return Some(makepad_network::fleet::front::Caller::local());
    }
    shared.front_secret.as_ref()?;
    caller_of(shared, headers).filter(|c| c.admin || c.role != makepad_network::fleet::id::Role::Paired)
}

/// An app on this machine at the hub's loopback surface: the connection's own peer address
/// (never a header) is loopback and, on a fleet node, where the TLS front connects over loopback
/// too, the request carries no front stamp and presents the machine token.
pub(crate) fn machine_app(front_secret: Option<&str>, headers: &HttpServerHeaders) -> bool {
    headers.addr.ip().to_canonical().is_loopback()
        && front_secret.is_none_or(|secret| {
            makepad_network::fleet::front::caller_from_headers(&headers.lines, secret).is_none()
                && crate::machine::token_in_headers(&headers.lines)
        })
}

/// The client id of an app on this machine that came in by the machine token on a fleet node:
/// not a credential name (those are `a-z 0-9 - _`), so it is no fleet machine's.
const MACHINE_APP_CLIENT: &str = "this.machine";

// Pacing has exactly the same host-only policy at the LAN front and
// the machine-token surface as the WM's other activity report.
fn control_policy_path(path: &str) -> &str {
    if path == "/control/pacing" { "/control/local-use" } else { path }
}

/// Who sent a request, or None when it is not allowed in at all.
fn caller_of(shared: &ServiceShared, headers: &HttpServerHeaders) -> Option<makepad_network::fleet::front::Caller> {
    let mut caller = match shared.front_secret.as_deref() {
        None => makepad_network::fleet::front::Caller::local(),
        Some(secret) => match makepad_network::fleet::front::caller_from_headers(&headers.lines, secret) {
            Some(caller) => caller,
            // An app on this machine by the machine token: this machine, not the admin, on the
            // routes this machine's own credential reaches through the front.
            None if crate::fleet_routes::this_machine_route_allowed(&headers.verb, control_policy_path(&headers.path)) && machine_app(Some(secret), headers) => {
                makepad_network::fleet::front::Caller {
                    client_id: MACHINE_APP_CLIENT.to_string(),
                    role: makepad_network::fleet::id::Role::Device,
                    admin: false,
                    this_machine: true,
                    app: None,
                }
            }
            None => return None,
        },
    };
    caller.app = crate::control::app_from_headers(&headers.lines);
    if shared.front_secret.is_some() {
        crate::control::note_caller(&caller.client_id, makepad_network::fleet::front::peer_from_headers(headers), caller.app.as_deref());
    }
    Some(caller)
}

fn unauthorized_response() -> HttpServerResponse {
    error_json(401, "unauthorized".to_string())
}

fn authorize_get(shared: &ServiceShared, headers: &HttpServerHeaders) -> Result<makepad_network::fleet::front::Caller, HttpServerResponse> {
    let caller = caller_of(shared, headers).ok_or_else(unauthorized_response)?;
    if !may_read(shared, &caller, &headers.path) {
        return Err(error_json(404, "no such job".to_string()));
    }
    Ok(caller)
}

fn post_caller(
    shared: &ServiceShared,
    headers: &HttpServerHeaders,
) -> Result<makepad_network::fleet::front::Caller, HttpServerResponse> {
    let caller = caller_of(shared, headers).ok_or_else(unauthorized_response)?;
    if control_policy_path(&headers.path) == "/control/local-use" {
        // Only the WM hosting this hub sets its mode and local use.
        if !caller.this_machine {
            return Err(error_json(403, format!("{} is set by this machine's window manager only", headers.path)));
        }
    } else if crate::intake_scope::is_intake(&caller.client_id)
        && !crate::intake_scope::route_allowed("POST", &headers.path)
    {
        return Err(error_json(403, "intake scope: route".to_string()));
    }
    Ok(caller)
}

fn post_payload(
    shared: &Arc<ServiceShared>,
    caller: &makepad_network::fleet::front::Caller,
    headers: &HttpServerHeaders,
    body: &[u8],
) -> HttpServerResponse {
    if headers.path == "/control/local-use" {
        return control_local_use(shared, body);
    }
    if headers.path == "/generate" && crate::intake_scope::is_intake(&caller.client_id) {
        if let Err(refusal) = crate::intake_scope::gate_generate(&shared.cache_dir, &caller.client_id, &headers.lines, body) {
            return refusal;
        }
    }
    route_post_by(shared, caller, &headers.path, body)
}

/// A control request from the host that runs this service in-process (the desktop AI Hub
/// app's panel: Load / Unload, context and KV, the compute mode): the same handlers as the
/// HTTP routes, as this machine. Ok(body) for a 2xx answer, Err(body) otherwise.
pub fn control_post(shared: &Arc<ServiceShared>, path: &str, body: &[u8]) -> Result<String, String> {
    let response = if path == "/control/local-use" {
        control_local_use(shared, body)
    } else if matches!(path, "/control/model" | "/control/yield" | "/control/pacing" | "/llm/context") {
        route_post_by(shared, &makepad_network::fleet::front::Caller::local(), path, body)
    } else {
        return Err(format!("{path} is not a control route"));
    };
    let text = String::from_utf8_lossy(&response.body).to_string();
    let ok = response.header.split_whitespace().nth(1).is_some_and(|code| code.starts_with('2'));
    if ok { Ok(text) } else { Err(text) }
}

/// Use a relative duration so a container need not share the WM's clock epoch.
fn control_pacing(pacing: &HostPacing, body: &[u8]) -> HttpServerResponse {
    let Some(ns) = json::parse(body).ok().and_then(|v| v.get("active_ns")?.as_u64())
        .filter(|&ns| ns <= ACTIVE_NS) else {
        return error_json(400, format!("active_ns must be between 0 and {ACTIVE_NS}"));
    };
    let page = pacing.page();
    page.ui_active_until_ns.store(monotonic_ns().saturating_add(ns), std::sync::atomic::Ordering::Relaxed);
    page.seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    ok_json(json::obj(vec![("active", Value::Bool(pacing.active()))]).to_json())
}

/// `POST /control/local-use {"mode": "auto"|"ui-first"|"ai-first"|"unavailable", "use": "gaming"|""}`:
/// the hosting WM's report (`crate::activity::ComputeMode`). Closing admission goes the way
/// of all local use: running jobs are cancelled as `local-use: …` (their clients reroute),
/// queued ones wait or reroute, and the model worker unloads. AI First drops the UI reserve:
/// it never yields GPU memory. `"quiet": "<holder>"` is the machine's lease hub instead: a timed
/// run holds the box, admission closes whatever the mode and the compute programs' streams end
/// (their clients go to other nodes); `"quiet": ""` ends it, and the answer says what it refused
/// meanwhile (`refused`, `refused_said`). A field left out is left as it is.
fn control_local_use(shared: &Arc<ServiceShared>, body: &[u8]) -> HttpServerResponse {
    let Ok(value) = json::parse(body) else {
        return error_json(400, "need {\"mode\": \"auto\"|\"ui-first\"|\"ai-first\"|\"unavailable\", \"use\": \"gaming\"|\"\"}".to_string());
    };
    let req_mode = match value.get("mode") {
        None => None,
        Some(v) => match v.as_str().and_then(crate::activity::ComputeMode::parse) {
            Some(mode) => Some(mode),
            None => return error_json(400, format!("unknown mode {}", v.to_json())),
        },
    };
    let req_gaming = match value.get("use") {
        None => None,
        Some(v) => match v.as_str() {
            Some("gaming") => Some(true),
            Some("") => Some(false),
            _ => return error_json(400, format!("unknown local use {}", v.to_json())),
        },
    };
    let ui_reserve_mb = match value.get("ui_reserve_mb") {
        None => None,
        Some(v) => match v.as_u64() {
            Some(mb) => Some(mb),
            None => return error_json(400, "ui_reserve_mb must be an unsigned integer".into()),
        },
    };
    let quiet = match value.get("quiet") {
        None => None,
        Some(v) => match v.as_str() {
            Some(holder) => Some(holder.trim().to_string()),
            None => return error_json(400, "\"quiet\" is who holds the machine quiet, or \"\"".to_string()),
        },
    };
    let guard = shared.local_use.lock().unwrap();
    let (was_mode, was_gaming) = (shared.activity.mode(), shared.activity.gaming());
    let mode = req_mode.unwrap_or(was_mode);
    let gaming = req_gaming.unwrap_or(was_gaming);
    if req_mode.is_some() || req_gaming.is_some() {
        shared.activity.set_local_use(mode, gaming);
        shared.pacing.ai_first.store(mode == crate::activity::ComputeMode::AiFirst, std::sync::atomic::Ordering::Relaxed);
    }
    let was_quiet = shared.activity.quiet_holder();
    let ended = quiet.as_deref().and_then(|holder| shared.activity.set_quiet(holder));
    let (prev_reserve, next_reserve) = crate::gpu_yield::apply_local_use_reserve(
        req_mode.map(|m| m == crate::activity::ComputeMode::AiFirst), ui_reserve_mb,
    );
    let mut snap = shared.activity.snapshot();
    drop(guard);
    shared.jobs.with(|store| store.interrupt_for_activity());
    if next_reserve != prev_reserve {
        crate::gpu_yield::emit_log(&format!("[local-use] UI reserve {prev_reserve} -> {next_reserve} MB"));
    }
    if let Some(holder) = quiet.as_deref().filter(|h| !h.is_empty() && *h != was_quiet) {
        #[cfg(feature = "kernel")]
        let streams = crate::program_serve::service().end_all();
        #[cfg(not(feature = "kernel"))]
        let streams = 0;
        eprintln!("[local-use] {holder} holds this machine quiet: admission closed, {streams} compute program stream(s) ended");
    }
    if let Some(e) = &ended {
        eprintln!("[local-use] the quiet of {} is over: it refused {} request(s){}", e.holder, e.refused, if e.said.is_empty() { String::new() } else { format!(" ({})", e.said.join("; ")) });
    }
    if let Some(e) = ended {
        snap.refused = Some(e.refused);
        snap.refused_said = Some(e.said);
    }
    if (was_mode, was_gaming) != (mode, gaming) {
        eprintln!(
            "[local-use] mode {} {}: admission {} ({})",
            mode.name(),
            if gaming { "gaming" } else { "no game" },
            if snap.admission_open { "open" } else { "closed" },
            snap.reason
        );
    }
    ok_json(snap.serialize_json())
}

/// Looks up the live session a connected websocket belongs to.
fn realtime_session_for_socket(shared: &Arc<ServiceShared>, web_socket_id: u64) -> Option<Arc<RealtimeSession>> {
    let job_id = shared.ws_sessions.lock().unwrap().get(&web_socket_id).cloned()?;
    shared.realtime_sessions.lock().unwrap().get(&job_id).cloned()
}

fn route_get(shared: &Arc<ServiceShared>, path: &str) -> HttpServerResponse {
    // "/" arrives as "/index.html" (the shared http server appends it).
    if path == "/health" || path == "/index.html" {
        return ok_json(health_json_wire(shared));
    }
    if path == "/fleet" {
        let view = shared.fleet_view.lock().unwrap_or_else(|e| e.into_inner()).clone();
        return ok_json(view.json(
            makepad_network::netconfig::serves_fleet(), shared.lan_listening,
            makepad_network::netconfig::networked_ai_hub(),
        ).serialize_json());
    }
    if path == "/models" {
        return ok_json(models_json(shared).serialize_json());
    }
    if path == "/loras" {
        return ok_json(loras_json(&shared.cache_dir).serialize_json());
    }
    if path == "/llm/context" {
        return ok_json(llm_context_json(shared));
    }
    if path == "/control" {
        return ok_json(control_json(shared));
    }
    #[cfg(feature = "speech")]
    if path == "/voices" {
        return ok_json(crate::speech::weights::voices_json().serialize_json());
    }
    if path == "/v1/model_inventory" {
        return ok_json(model_inventory_json(shared).serialize_json());
    }
    if path == "/jobs" {
        let jobs = shared.jobs.with(|store| store.active_status_json());
        return ok_json(crate::protocol::JobsJson { jobs }.serialize_json());
    }
    if let Some(job_id) = path.strip_prefix("/job/") {
        return match shared.jobs.with(|store| store.status_json(job_id)) {
            Some(status) => ok_json(status.serialize_json()),
            None => error_json(404, format!("no such job: {job_id}")),
        };
    }
    error_json(404, format!("no such endpoint: GET {path}"))
}

/// Take ownership of the bytes or open file before the next route can discard the artifact.
fn artifact_job(shared: &Arc<ServiceShared>, caller: &makepad_network::fleet::front::Caller, artifact_id: &str) -> Result<RouteJob, HttpServerResponse> {
    let (path, bytes, content_type, sha256, byte_len) = match shared.artifacts.lock().unwrap().get(artifact_id) {
        None => return Err(error_json(404, format!("no such artifact: {artifact_id}"))),
        Some(meta) if meta.local_only && !caller.this_machine => {
            return Err(error_json(403, "this result is for this machine's apps".to_string()));
        }
        Some(meta) => (meta.path.clone(), meta.bytes.clone(), meta.content_type.clone(), meta.sha256.clone(), meta.byte_len),
    };
    if let Some(bytes) = bytes {
        return Ok(Box::new(move || artifact_response(&content_type, &sha256, bytes.to_vec())));
    }
    let read_error = |e| error_json(500, format!("artifact read failed: {e}"));
    let mut file = fs::File::open(path).map_err(read_error)?;
    let artifact_id = artifact_id.to_owned();
    #[cfg(all(test, feature = "llm"))]
    let gate = shared.payload_gates.artifact.clone();
    Ok(Box::new(move || {
        use std::io::Read;
        #[cfg(all(test, feature = "llm"))]
        gate.hold();
        let mut bytes = Vec::new();
        if let Err(e) = file.read_to_end(&mut bytes) {
            return read_error(e);
        }
        // Length gate against on-disk truncation; the client re-verifies the full hash.
        if bytes.len() as u64 != byte_len {
            return error_json(500, format!(
                "artifact {artifact_id} corrupted on disk: {} bytes, expected {byte_len}", bytes.len()
            ));
        }
        artifact_response(&content_type, &sha256, bytes)
    }))
}

/// Cancel one job and, when it was still queued, tear down the realtime
/// session no worker ever ran. Shared by the cancel route and the lease
/// reaper — a lapsed lease must behave exactly like an explicit cancel.
fn cancel_job_with_teardown(
    shared: &Arc<ServiceShared>,
    job_id: &str,
) -> crate::jobs::CancelOutcome {
    use crate::jobs::CancelOutcome;
    let outcome = shared.jobs.with(|store| store.cancel(job_id));
    #[cfg(feature = "stt")]
    stt::cancelled(shared, job_id, outcome);
    if outcome == CancelOutcome::Cancelled {
        // A queued (not yet running) job was dropped outright — if it
        // was a live session, its `RealtimeSession` was created back at
        // `POST /realtime` time and no worker thread ever ran
        // `execute_live_job` to tear it down. Do that here instead: any
        // socket a client opened while the session sat queued still
        // gets its `stopped` notice and a clean close.
        if let Some(session) = shared.realtime_sessions.lock().unwrap().remove(job_id) {
            session.finish_and_close(vec![crate::realtime_wire::encode_stopped_message("cancelled").into_bytes()]);
        }
    }
    outcome
}

/// Cancel each lapsed lease's job through the ordinary teardown, and return the
/// ones cancelled. A job that already finished (done, error or cancelled) leaves
/// only its lease behind: the table has dropped the row, and the job keeps its result.
fn cancel_lapsed(
    shared: &Arc<ServiceShared>,
    mut lapsed: Vec<(String, crate::lease::Lapse)>,
) -> Vec<(String, crate::lease::Lapse)> {
    if lapsed.is_empty() {
        return lapsed;
    }
    shared.jobs.with(|store| lapsed.retain(|(job_id, _)| !store.is_finished(job_id)));
    for (job_id, _) in &lapsed {
        cancel_job_with_teardown(shared, job_id);
    }
    lapsed
}

/// Release leases whose origins went silent and count those that still require cancellation.
/// Called every ~2s from the reaper thread; also directly from tests.
pub(crate) fn reap_lapsed_leases(shared: &Arc<ServiceShared>) -> usize {
    let lapsed = shared
        .leases
        .lock()
        .unwrap()
        .reap(crate::jobs::now_ms());
    let cancelled = cancel_lapsed(shared, lapsed);
    for (job_id, why) in &cancelled {
        eprintln!("[lease] {job_id}: origin lapsed ({why:?}) — cancelling");
    }
    cancelled.len()
}

#[cfg(test)]
fn route_post(shared: &Arc<ServiceShared>, path: &str, body: &[u8]) -> HttpServerResponse {
    route_post_by(shared, &makepad_network::fleet::front::Caller::local(), path, body)
}

/// A paired phone, and an intake credential whatever its role, reads only
/// its own jobs and their artifacts (job and artifact ids are not secrets);
/// fleet machines read everything but the artifacts kept for this machine ([`artifact_job`]).
fn may_read(shared: &ServiceShared, caller: &makepad_network::fleet::front::Caller, path: &str) -> bool {
    if caller.role != makepad_network::fleet::id::Role::Paired && !crate::intake_scope::is_intake(&caller.client_id) {
        return true;
    }
    let job = if let Some(rest) = path.strip_prefix("/job/") {
        rest.split('/').next().unwrap_or("")
    } else if let Some(id) = path.strip_prefix("/artifact/") {
        id.rsplit_once('-').map(|(job, _)| job).unwrap_or("")
    } else if let Some(id) = path.strip_prefix("/realtime/") {
        id
    } else {
        return true;
    };
    shared.job_owners.lock().unwrap().get(job).is_some_and(|owner| *owner == caller.client_id)
}

/// A lease key scoped to the authenticated client: an origin key is only
/// meaningful within the client that holds it, so one client can neither
/// renew nor say goodbye for another's jobs.
fn scoped_origin(caller: &makepad_network::fleet::front::Caller, key: &str) -> String {
    if caller.client_id == "local" {
        key.to_string()
    } else {
        format!("{}/{key}", caller.client_id)
    }
}

fn active_chat_id(shared: &Arc<ServiceShared>) -> Option<String> {
    chat_model_id(shared).or_else(|| {
        shared.registry.models.iter().find(|s| s.backend == "llm" &&
            s.file_by_role("llm-gguf").is_some_and(|f| f.dest_path(&shared.cache_dir).is_file()))
            .map(|s| s.id.clone())
    })
}

fn ensure_llm_plan_for(shared: &ServiceShared, model_id: &str) -> Option<crate::gpu_yield::LlmMemory> {
    let (kv, lanes) = crate::llm_backend::load_key(model_id);
    let lookup = || crate::gpu_yield::llm_memory_for(model_id, kv.slug(), lanes);
    if let Some(memory) = lookup() { return Some(memory); }
    #[cfg(feature = "llm")]
    {
        let path = shared.registry.find(model_id)?.file_by_role("llm-gguf")?.dest_path(&shared.cache_dir);
        if !path.is_file() { return None; }
        let slot = shared.llm_plans.lock().unwrap().entry((model_id.into(), kv.slug().into(), lanes)).or_default().clone();
        slot.get_or_init(|| {
            let load = crate::llm_backend::llama_worker::LoadPlanConfig::for_model(model_id);
            match makepad_ai_llm::LlamaSession::plan_memory(&path, load.session) {
                Ok(plan) => crate::gpu_yield::note_llm_plan(crate::gpu_yield::LlmMemory::from_plan(model_id.into(), load.kv.slug().into(), &plan)),
                Err(e) => crate::gpu_yield::emit_log(&format!("[llm-context] {model_id}: could not plan session: {e}")),
            }
        });
        lookup()
    }
    #[cfg(not(feature = "llm"))]
    { let _ = shared; None }
}

fn active_llm_memory(shared: &Arc<ServiceShared>) -> Option<crate::gpu_yield::LlmMemory> {
    ensure_llm_plan_for(shared, &active_chat_id(shared)?)
}

fn llm_held_mb(shared: &ServiceShared) -> u64 {
    shared.models.lock().unwrap().iter()
        .filter(|(id, state)| matches!(state, ModelTrack::Loaded) && shared.registry.find(id).is_some_and(|s| s.backend == "llm"))
        .map(|(id, _)| crate::control::model_mb(id).or_else(|| crate::gpu_yield::llm_memory_of(id)?.load_cost_mb).unwrap_or(0))
        .sum()
}

fn reported_fit(memory: &crate::gpu_yield::LlmMemory, gpu: &crate::gpu::GpuInfo, held: u64) -> Option<u32> {
    crate::gpu_yield::context_fit(memory, gpu.vram_free_mb?, held, gpu.unified, crate::llm_context::MIN_CONTEXT)
}

/// Report the configured override, installed model's native limit and present fit.
fn llm_context_json(shared: &Arc<ServiceShared>) -> String {
    use crate::llm_context::KvPrecision;
    let num = |v: Option<u32>| v.map_or(Value::Null, |n| Value::Int(n as i64));
    let kv = |v: Option<KvPrecision>| v.map_or(Value::Null, |k| json::s(k.slug()));
    let gpu = shared.gpu.get();
    let memory = active_llm_memory(shared);
    let fit = memory.as_ref().and_then(|m| reported_fit(m, &gpu, llm_held_mb(shared)));
    let free = gpu.vram_free_mb.map_or(Value::Null, |n| Value::Int(n as i64));
    json::obj(vec![
        ("configured", num(crate::llm_backend::explicit_context_override())),
        ("loaded", num(crate::llm_context::loaded())),
        ("fit", num(fit)),
        ("model_max", num(memory.as_ref().map(|m| m.model_max_context).filter(|&n| n > 0))),
        ("ui_reserve_mb", Value::Int(crate::gpu_yield::ui_reserve_mb() as i64)),
        ("bytes_per_token", memory.as_ref().map_or(Value::Null, |m| Value::Int(m.bytes_per_lane_token() as i64))),
        ("min", Value::Int(crate::llm_context::MIN_CONTEXT as i64)),
        ("vram_free_mb", free),
        ("kv", json::s(crate::llm_context::kv_wanted().slug())),
        ("kv_configured", kv(crate::llm_context::kv_requested())),
        ("kv_loaded", kv(crate::llm_context::kv_loaded())),
        ("kv_options", Value::Arr(KvPrecision::ALL.iter().map(|k| json::s(k.slug())).collect())),
    ])
    .to_json()
}

fn context_change_log_line(
    caller: &makepad_network::fleet::front::Caller,
    context: Option<u32>,
    kv: Option<crate::llm_context::KvPrecision>,
    apply: bool,
    job_id: Option<&str>,
) -> String {
    let context = match context {
        Some(0) => "auto".to_owned(),
        Some(n) => n.to_string(),
        None => "unchanged".to_owned(),
    };
    let kv = kv.map_or("unchanged", |k| k.slug());
    let job = job_id.map_or_else(String::new, |id| format!(" (job={id})"));
    format!("[llm-context] change by {}: context={context}, kv={kv}, apply={apply}{job}", holder_name(caller))
}

/// `POST /llm/context {"context": N, "kv": "q8"|"f16"}` (either field alone).
fn set_llm_context(shared: &Arc<ServiceShared>, caller: &makepad_network::fleet::front::Caller, body: &[u8]) -> HttpServerResponse {
    let Ok(value) = json::parse(body) else {
        return error_json(400, "need a JSON body {\"context\": <tokens>, \"kv\": \"q8\"|\"f16\"}".to_string());
    };
    let context = match value.get("context") {
        None => None,
        Some(Value::Null) => Some(0),
        Some(v) => match v.as_u64() {
            Some(n) => Some(n.min(u64::from(u32::MAX)) as u32),
            None => return error_json(400, "context must be an unsigned token count or null".into()),
        }
    };
    let kv = match value.get("kv").and_then(Value::as_str) {
        Some(text) => match crate::llm_context::KvPrecision::parse(text) {
            Some(kv) => Some(kv),
            None => return error_json(400, format!("kv must be \"q8\" or \"f16\", not {text:?}")),
        },
        None => None,
    };
    if context.is_none() && kv.is_none() {
        return error_json(400, "need {\"context\": <tokens>} and/or {\"kv\": \"q8\"|\"f16\"}".to_string());
    }
    let context = context.map(|n| {
        if n == 0 {
            crate::llm_context::clear(&shared.cache_dir);
            0
        } else {
            let model_max = active_llm_memory(shared).map(|m| m.model_max_context).filter(|&n| n > 0);
            crate::llm_context::set(&shared.cache_dir, n, model_max)
        }
    });
    if let Some(kv) = kv {
        crate::llm_context::set_kv(&shared.cache_dir, kv);
    }
    let apply = value.get("apply").and_then(Value::as_bool) == Some(true);
    let job = if apply {
        active_chat_id(shared).map(|model| submit_control(shared, caller, &model, crate::backend::ModelControl::Load)).transpose()
    } else {
        Ok(None)
    };
    crate::gpu_yield::emit_log(&context_change_log_line(caller, context, kv, apply, job.as_ref().ok().and_then(|id| id.as_deref())));
    match job {
        Ok(Some(id)) => {
            let mut out = llm_context_json(shared);
            out.truncate(out.len() - 1);
            ok_json(format!("{out},\"job_id\":{}}}", json::s(id).to_json()))
        }
        Ok(None) => ok_json(llm_context_json(shared)),
        Err(e) => generate_refused(&e),
    }
}

/// The node's chat model: the loaded llm-backend model, else the first
/// pinned one.
fn chat_model_id(shared: &Arc<ServiceShared>) -> Option<String> {
    let models = shared.models.lock().unwrap();
    let is_llm = |id: &str| shared.registry.find(id).is_some_and(|spec| spec.backend == "llm");
    models
        .iter()
        .find(|(id, state)| is_llm(id) && matches!(state, ModelTrack::Loaded))
        .map(|(id, _)| id.clone())
        .or_else(|| {
            let mut pins: Vec<&String> =
                shared.residency.pins.iter().filter(|id| is_llm(id)).collect();
            pins.sort();
            pins.first().map(|id| id.to_string())
        })
}

/// The quantised variant a generation of `spec` runs on instead (`gpu_yield::use_variant`),
/// with why: `spec` cannot run on this card, or does not fit in the free memory plus
/// what idle residents give back, next to the UI's reserve. Only a variant whose files
/// are on disk (no surprise download), and never when `spec` is resident already.
fn fitting_variant(shared: &Arc<ServiceShared>, spec: &ModelSpec, gpu: &crate::gpu::GpuInfo) -> Option<(ModelSpec, String)> {
    let reserve_mb = crate::gpu_yield::admission_reserve_mb(shared.residency.reserve_mb);
    let variant = crate::gpu_yield::variant_ids(&spec.id).into_iter().find_map(|id| {
        shared.registry.find(&id).filter(|v| {
            v.files_present(&shared.cache_dir) && model_availability(v, gpu, shared.residency.reserve_mb).is_ok()
        }).cloned()
    })?;
    let variant_mb = residency::estimated_peak_mb(&variant);
    if let Err(reason) = model_availability(spec, gpu, shared.residency.reserve_mb) {
        return Some((variant, format!("{} cannot run here ({reason})", spec.id)));
    }
    let asked_mb = residency::estimated_peak_mb(spec);
    if asked_mb == 0 {
        return None;
    }
    let busy = shared.jobs.with(|store| store.running_models());
    let (resident, idle_mb) = with_backends(shared, |backends| {
        let resident = backends.get(&spec.id).is_some_and(|b| b.is_resident());
        let idle_mb: u64 = backends
            .iter()
            .filter(|(id, b)| *id != &spec.id && b.is_resident() && !voice_pinned(shared, id) && !busy.iter().any(|m| m == *id))
            .map(|(id, _)| crate::control::model_mb(id).unwrap_or(0))
            .sum();
        (resident, idle_mb)
    });
    if resident {
        return None;
    }
    let room_mb = residency::fresh_free_mb().map(|free| free + idle_mb);
    if !crate::gpu_yield::use_variant(Some(asked_mb), variant_mb, room_mb, reserve_mb) {
        return None;
    }
    Some((
        variant,
        format!(
            "{} needs {asked_mb} MB, {} MB can be free and the UI keeps {reserve_mb} MB",
            spec.id,
            room_mb.unwrap_or(0)
        ),
    ))
}

/// Queue a control job from the hub itself (a yield's reload).
fn queue_control(shared: &Arc<ServiceShared>, model: &str, action: crate::backend::ModelControl) -> Result<String, AssetAiError> {
    submit_control(shared, &makepad_network::fleet::front::Caller::local(), model, action)
}

/// Queue a load/unload job on the model worker (loads and unloads must run
/// on the thread that owns the device caches).
fn submit_control(
    shared: &Arc<ServiceShared>,
    caller: &makepad_network::fleet::front::Caller,
    model: &str,
    action: crate::backend::ModelControl,
) -> Result<String, AssetAiError> {
    let spec = shared
        .registry
        .find(model)
        .ok_or_else(|| AssetAiError::UnknownModel(model.to_string()))?;
    let request = GenerateRequestJson { model: model.to_string(), ..Default::default() };
    let mut params = crate::backend::GenerateParams::from_request(&request)?;
    params.control = Some(action);
    let job_id = shared.jobs.submit_as(
        JobParams::Generate(params),
        crate::jobs::QueuePolicy::Queue,
        crate::jobs::JobClass::Heavy,
    )?;
    crate::control::note_job(
        &job_id,
        &caller.client_id,
        caller.app.as_deref(),
        match action {
            crate::backend::ModelControl::Load => "load",
            crate::backend::ModelControl::Unload => "unload",
            crate::backend::ModelControl::Yield { .. } => "yield",
        },
    );
    let _ = spec;
    shared.job_owners.lock().unwrap().insert(job_id.clone(), caller.client_id.clone());
    Ok(job_id)
}

/// `POST /control/model {"model": "<id>", "action": "load"|"unload"}`, or
/// `{"model", "action": "hold", "for_s": N}` / `{"model", "action": "release"}`:
/// the caller keeps the model resident for N s (default 120, at most
/// [`residency::MAX_HOLD`]; renew to keep it longer) or lets it go. A hold
/// loads nothing (`load` does) and answers at once.
fn control_model(shared: &Arc<ServiceShared>, caller: &makepad_network::fleet::front::Caller, body: &[u8]) -> HttpServerResponse {
    let Ok(value) = json::parse(body) else {
        return error_json(400, "need {\"model\": <id>, \"action\": \"load\"|\"unload\"|\"hold\"|\"release\"}".to_string());
    };
    let Some(model) = value.get("model").and_then(Value::as_str) else {
        return error_json(400, "need \"model\"".to_string());
    };
    if shared.registry.find(model).is_none() {
        return error_json(404, format!("unknown model: {model}"));
    }
    let action = match value.get("action").and_then(Value::as_str) {
        Some("load") => crate::backend::ModelControl::Load,
        Some("unload") => crate::backend::ModelControl::Unload,
        Some("hold") => {
            let time = Duration::from_secs(value.get("for_s").and_then(Value::as_u64).unwrap_or(120)).min(residency::MAX_HOLD);
            let holder = holder_name(caller);
            if shared.holds.hold(model, &holder, time) {
                eprintln!("residency: {holder} holds {model} (for {} s at a time)", time.as_secs());
            }
            return ok_json(json::obj(vec![("held", Value::Bool(true)), ("for_s", Value::Int(time.as_secs() as i64))]).to_json());
        }
        Some("release") => {
            let holder = holder_name(caller);
            let released = shared.holds.release(model, &holder);
            if released {
                eprintln!("residency: {holder} let {model} go");
            }
            return ok_json(json::obj(vec![("released", Value::Bool(released))]).to_json());
        }
        _ => return error_json(400, "action must be \"load\", \"unload\", \"hold\" or \"release\"".to_string()),
    };
    match submit_control(shared, caller, model, action) {
        Ok(job_id) => ok_json(json::obj(vec![("job_id", json::s(job_id))]).to_json()),
        Err(e @ (AssetAiError::Busy | AssetAiError::Unavailable(_))) => {
            generate_refused(&e)
        }
        Err(e) => error_json(500, e.to_string()),
    }
}

/// Who a hold is by: the calling app and its fleet identity.
fn holder_name(caller: &makepad_network::fleet::front::Caller) -> String {
    match &caller.app {
        Some(app) => format!("{app} ({})", caller.client_id),
        None => caller.client_id.clone(),
    }
}

fn voice_pinned(shared: &ServiceShared, model: &str) -> bool {
    shared.voice_pinned.load(std::sync::atomic::Ordering::Relaxed)
        && shared.registry.find(model).is_some_and(|spec| spec.backend == "whisper")
}

/// Kept through an ordinary model switch and idle eviction: pinned, or held.
fn kept(shared: &ServiceShared, model: &str) -> bool {
    voice_pinned(shared, model) || shared.residency.pins.contains(model) || shared.holds.held(model)
}

/// `POST /control/yield {"mb": N, "unload": bool, "reserve_mb": R}`: the
/// desktop's window manager asks for GPU memory for the UI
/// (`crate::gpu_yield`). `reserve_mb` (optional) is what the UI keeps free
/// from now on: no later load may eat into it. Queued on the model worker
/// like a load; answers `{"job_id"}`, and the job's text is the report
/// (what was done, MB freed, MB free now).
/// `"voice_pinned": true|false` can also be sent alone to change Whisper residency.
/// `"mb": 0` says the UI's shortage is over: the chat model grows back
/// (`run_relief`) at its next idle moment.
fn control_yield(shared: &Arc<ServiceShared>, caller: &makepad_network::fleet::front::Caller, body: &[u8]) -> HttpServerResponse {
    let Ok(value) = json::parse(body) else {
        return error_json(400, "need {\"mb\": <MB wanted>, \"unload\": bool, \"reserve_mb\": <MB>}".to_string());
    };
    let mb = value.get("mb").and_then(Value::as_u64);
    if value.get("mb").is_some() && mb.is_none() {
        return error_json(400, "need a nonnegative MB count".to_string());
    }
    if let Some(value) = value.get("voice_pinned") {
        let Some(pin) = value.as_bool() else {
            return error_json(400, "voice_pinned must be a boolean".to_string());
        };
        shared.voice_pinned.store(pin, std::sync::atomic::Ordering::Relaxed);
        crate::control::changed();
        if mb.is_none() {
            return ok_json(json::obj(vec![("voice_pinned", Value::Bool(pin))]).to_json());
        }
    }
    let Some(mb) = mb else {
        return error_json(400, "need \"mb\"".to_string());
    };
    let unload = value.get("unload").and_then(Value::as_bool).unwrap_or(false);
    if shared.activity.mode() == crate::activity::ComputeMode::AiFirst {
        // The operator chose AI over the UI: nothing is given back.
        crate::gpu_yield::emit_log(&format!("[gpu-yield] AI First: not yielding {mb} MB to the UI"));
        return ok_json(json::obj(vec![("ai_first", Value::Bool(true))]).to_json());
    }
    if let Some(reserve) = value.get("reserve_mb").and_then(Value::as_u64) {
        crate::gpu_yield::set_ui_reserve_mb(reserve);
    }
    // The job needs a model to run under; the chat model when there is one.
    let model = chat_model_id(shared).or_else(|| shared.registry.models.first().map(|m| m.id.clone()));
    let Some(model) = model else {
        return error_json(404, "no model to yield from".to_string());
    };
    if mb == 0 {
        // Relief: the chat model grows back once the cooldown after the last
        // yield has passed, unless another yield comes first (a desktop that
        // is short again). The answer says when.
        let (at, epoch) = crate::gpu_yield::relief_schedule();
        let in_s = at.saturating_duration_since(Instant::now()).as_secs();
        let shared = shared.clone();
        let caller = caller.clone();
        let spawned = std::thread::Builder::new().name("gpu-relief".into()).spawn(move || {
            std::thread::sleep(at.saturating_duration_since(Instant::now()));
            if !crate::gpu_yield::relief_current(epoch) {
                crate::gpu_yield::emit_log(&format!("[gpu-yield] relief dropped: the UI was short again since"));
                return;
            }
            let model = chat_model_id(&shared).unwrap_or(model);
            if let Err(e) = submit_control(&shared, &caller, &model, crate::backend::ModelControl::Yield { mb: 0, unload: false, free_mb: None }) {
                crate::gpu_yield::emit_log(&format!("[gpu-yield] relief not queued: {e}"));
            }
        });
        if let Err(e) = spawned {
            return error_json(500, format!("relief: {e}"));
        }
        return ok_json(json::obj(vec![("relief_in_s", Value::Int(in_s as i64))]).to_json());
    }
    // A live loop holds the model worker for as long as it runs, so the
    // yield job waits for it; the working memory the loop keeps between its
    // frames is asked back now, and goes at its next phase end.
    #[cfg(feature = "ai-common")]
    makepad_ai_common::backend::gpu_pool_give_back(&format!("the desktop's UI asked for {mb} MB"));
    // The yield may wait (behind a live loop, a load): what is free now (a
    // reading at most two seconds old, as the routes read it) is what it
    // counts from when it runs.
    let free_mb = shared.gpu.get().vram_free_mb;
    match submit_control(shared, caller, &model, crate::backend::ModelControl::Yield { mb, unload, free_mb }) {
        Ok(job_id) => ok_json(json::obj(vec![("job_id", json::s(job_id))]).to_json()),
        Err(e @ (AssetAiError::Busy | AssetAiError::Unavailable(_))) => generate_refused(&e),
        Err(e) => error_json(500, e.to_string()),
    }
}

/// The UI's shortage ended: the chat model grows back toward its configured
/// window, in one rebuild, as far as the budget allows with the UI's reserve
/// kept. Nothing happens when it would not grow by at least one step.
fn run_relief(shared: &Arc<ServiceShared>, backends: &HashMap<String, Box<dyn ContentBackend>>) -> String {
    let mut gpu = shared.gpu.get();
    gpu.vram_free_mb = residency::fresh_free_mb();
    run_relief_with(shared, backends, &gpu)
}

fn run_relief_with(
    shared: &Arc<ServiceShared>,
    backends: &HashMap<String, Box<dyn ContentBackend>>,
    gpu: &crate::gpu::GpuInfo,
) -> String {
    let Some(chat) = chat_model_id(shared).filter(|id| backends.get(id).is_some_and(|b| b.is_resident())) else {
        crate::gpu_yield::set_context_ceiling(None);
        crate::gpu_yield::reset_relief_state();
        return "relief: no chat model loaded; its next load is sized by the budget".to_string();
    };
    let loaded = crate::llm_context::loaded().unwrap_or(0);
    let (kv, lanes) = crate::llm_backend::load_key(&chat);
    let Some(memory) = crate::gpu_yield::llm_memory_for(&chat, crate::llm_context::kv_loaded().unwrap_or(kv).slug(), lanes).filter(|m| m.model_max_context > 0) else {
        return format!("relief: {chat} stays at {loaded} (no model accounting)");
    };
    let Some(free) = gpu.vram_free_mb else {
        return format!("relief: {chat} stays at {loaded} (no free-memory reading)");
    };
    let configured = crate::llm_backend::explicit_context_override().unwrap_or(memory.model_max_context).min(memory.model_max_context);
    let held = crate::control::model_mb(&chat).or(memory.load_cost_mb).unwrap_or(0);
    let reserve = crate::gpu_yield::effective_reserve_mb(gpu.unified);
    let hysteresis = crate::gpu_yield::relief_hysteresis_mb();
    let Some(to) = crate::gpu_yield::grow_target_with_hysteresis(&memory, free, held, reserve, hysteresis, gpu.unified, configured, loaded, crate::llm_context::MIN_CONTEXT) else {
        return format!("relief: {chat} stays at {loaded} (target {configured})");
    };
    match queue_control(shared, &chat, crate::backend::ModelControl::Load) {
        Ok(job) => {
            crate::gpu_yield::hold_relief_target(to, configured);
            crate::llm_context::bump_generation();
            format!("relief: {chat} context {loaded} -> {to} (configured {configured}; reloading, {job})")
        }
        Err(e) => format!("relief: {chat} grow to {to} not queued: {e}"),
    }
}

fn yield_plan(
    shared: &Arc<ServiceShared>,
    job_id: &str,
    backends: &HashMap<String, Box<dyn ContentBackend>>,
    wanted: u64,
    allow_unload: bool,
) -> (crate::gpu_yield::Plan, bool) {
    use crate::gpu_yield::{ChatFacts, Resident};
    // The yield job can borrow any model's ID on a hub without chat.
    let busy = shared.jobs.with(|store| store.running_models_except(Some(job_id)));
    let chat_id = chat_model_id(shared).filter(|id| backends.get(id).is_some_and(|b| b.is_resident()));
    let chat_busy = chat_id.as_ref().is_some_and(|id| busy.contains(id));
    let memory = crate::gpu_yield::llm_memory();
    let chat = chat_id.as_ref().filter(|_| !chat_busy).map(|id| {
        let m = memory.as_ref().filter(|m| &m.model == id);
        ChatFacts {
            model: id.clone(),
            context: crate::llm_context::loaded().unwrap_or(0),
            min_context: crate::llm_context::MIN_CONTEXT,
            kv_bytes_per_token: m.map_or(0, |m| m.bytes_per_lane_token()),
            resident_mb: crate::control::model_mb(id).or(m.and_then(|m| m.load_cost_mb)).unwrap_or(0),
        }
    });
    let residents: Vec<Resident> = backends
        .iter()
        .filter(|(id, b)| Some(*id) != chat_id.as_ref() && b.is_resident())
        .map(|(id, _)| {
            let voice_pinned = voice_pinned(shared, id);
            let mb = crate::control::model_mb(id).unwrap_or(0);
            // A hard yield must still reach Whisper without a device probe.
            let mb = if voice_pinned && mb == 0 {
                shared.registry.find(id).map(residency::estimated_peak_mb).unwrap_or(0)
            } else {
                mb
            };
            Resident { model: id.clone(), mb, busy: busy.contains(id), held: shared.holds.held(id), voice_pinned }
        })
        .collect();
    let plan = crate::gpu_yield::plan(chat.as_ref(), &residents, wanted, allow_unload);
    (plan, chat_busy)
}

/// Runs a yield on the model worker: plan from what is resident, carry the
/// steps out (each eviction verified by fresh free-memory reads), and queue
/// the chat model's reload at its smaller window when the plan cut it.
fn run_yield(
    shared: &Arc<ServiceShared>,
    job_id: &str,
    backends: &mut HashMap<String, Box<dyn ContentBackend>>,
    mb: u64,
    free_when_asked: Option<u64>,
    allow_unload: bool,
    progress: &mut dyn FnMut(&str),
) -> Result<String, AssetAiError> {
    use crate::gpu_yield::Step;
    let free_before = residency::fresh_free_mb();
    // What came free since the UI asked counts toward its ask.
    let wanted = crate::gpu_yield::still_wanted_mb(mb, free_when_asked, free_before);
    let (plan, chat_busy) = yield_plan(shared, job_id, backends, wanted, allow_unload);
    if !plan.steps.is_empty() {
        crate::gpu_yield::note_yield();
    }
    let mut done = Vec::new();
    let mut reload = None;
    for step in &plan.steps {
        progress(&format!("yield: {}", step.line()));
        match step {
            Step::ShrinkContext { model, from, to, frees_mb } => {
                crate::gpu_yield::note_yield_shrink(*from, *to, *frees_mb);
                crate::gpu_yield::hold_ceiling(*to);
                crate::llm_context::bump_generation();
                evict_resident(shared, backends, model, progress)?;
                reload = Some(model.clone());
            }
            Step::Unload { model, .. } | Step::UnloadVoice { model, .. } => {
                evict_resident(shared, backends, model, progress)?;
            }
            Step::UnloadHeld { model, .. } => {
                crate::gpu_yield::emit_log(&format!("[gpu-yield] the UI needs the memory: unloading {model}, held by {}", shared.holds.holders(model).join(", ")));
                evict_resident(shared, backends, model, progress)?;
            }
            Step::UnloadChat { model, .. } => {
                evict_resident(shared, backends, model, progress)?;
                crate::gpu_yield::clear_pending_hold();
                crate::gpu_yield::reset_relief_state();
                reload = None;
            }
        }
        done.push(step.line());
    }
    let free_after = residency::fresh_free_mb();
    if let Some(after) = free_after {
        shared.gpu.note_fresh_free_mb(after);
    }
    let freed = free_before.zip(free_after).map(|(b, a)| a.saturating_sub(b));
    let mut report = crate::gpu_yield::yield_report(mb, allow_unload, wanted, &done, freed, free_after, plan.short_mb);
    if chat_busy && wanted > 0 {
        report.push_str("; the chat model is answering, left as is");
    }
    crate::gpu_yield::emit_log(&format!("[gpu-yield] {report}"));
    if let Some(model) = reload {
        // The model comes back at once at its smaller window (when the UI's
        // reserve allows; otherwise on the next chat request, if it does).
        match queue_control(shared, &model, crate::backend::ModelControl::Load) {
            Ok(job) => report.push_str(&format!("; {model} reloading ({job})")),
            Err(e) => report.push_str(&format!("; {model} reload not queued: {e}")),
        }
    }
    Ok(report)
}

/// `GET /control/watch?since=<seq>&timeout_ms=<ms>`: answered from its own
/// thread when something changed (or at the timeout), so a watcher never
/// holds the route loop.
fn route_control_watch(
    shared: &Arc<ServiceShared>,
    path: &str,
    response_sender: mpsc::Sender<HttpServerResponse>,
) {
    let query = path.split_once('?').map(|(_, q)| q).unwrap_or("");
    let param = |name: &str| {
        query.split('&').find_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            (k == name).then(|| v.parse::<u64>().ok()).flatten()
        })
    };
    let since = param("since").unwrap_or(0);
    let timeout = param("timeout_ms")
        .map(Duration::from_millis)
        .unwrap_or(crate::control::WATCH_TIMEOUT_DEFAULT)
        .min(crate::control::WATCH_TIMEOUT_MAX);
    let Some(slot) = crate::control::WatchSlot::take() else {
        let _ = response_sender.send(error_json(429, "too many control watchers; retry in 1 s".to_string()));
        return;
    };
    let shared = shared.clone();
    let spawned = std::thread::Builder::new()
        .name("control-watch".to_string())
        .spawn(move || {
            let _slot = slot;
            crate::control::wait_changed(since, timeout);
            let _ = response_sender.send(ok_json(control_json(&shared)));
        });
    if spawned.is_err() {
        // The sender moved into the closure that failed to spawn; the
        // client sees the connection close and retries.
    }
}

/// `GET /control`: the panel's whole picture (CONTROL_API.md).
/// `GET /control` for a host that runs the service in-process (the desktop AI Hub app's
/// panel reads it without a request).
pub fn control_snapshot(shared: &Arc<ServiceShared>) -> String {
    control_json(shared)
}

/// Fleet clients heard within this long show as connected (`GET /control` `clients`).
pub const CLIENT_SEEN_MS: u64 = 10 * 60 * 1000;

/// Whether the hub answers the intake credential's `/v1/messages`: it serves claude-cli and its
/// PR-review switch is on (the LAN switch is /generate's, [`route_generate`]). One flag a request.
fn intake_serving(shared: &ServiceShared) -> bool {
    shared.claude.intake() && shared.registry.models.iter().any(|spec| spec.backend == crate::claude_cli::BACKEND)
}

fn control_json(shared: &Arc<ServiceShared>) -> String {
    use crate::control::{job_meta, model_kind, model_mb};
    let seq = crate::control::seq();
    let gpu = shared.gpu.get();
    let now_ms = crate::jobs::now_ms();
    let num = |v: Option<u64>| v.map_or(Value::Null, |n| Value::Int(n as i64));
    let text = |v: Option<String>| v.map_or(Value::Null, json::s);
    let device_kind = if gpu.unified {
        "metal"
    } else if gpu.name.is_some() {
        "cuda"
    } else if cfg!(target_os = "macos") {
        "metal"
    } else {
        "cpu"
    };
    let device_name = gpu.name.clone().unwrap_or_else(|| device_kind.to_string());
    let hub_mb = crate::control::process_gpu_mb();
    let used = match (gpu.vram_total_mb, gpu.vram_free_mb) {
        (Some(total), Some(free)) => Some(total.saturating_sub(free)),
        _ => None,
    };

    let (running, queued, active, recent, gate) = shared.jobs.with(|store| {
        let (running, queued) = store.counts();
        (running, queued, store.active_status_json(), store.recent_finished(crate::control::RECENT), store.preempt_gate.clone())
    });
    let mut active_by_model: HashMap<String, usize> = HashMap::new();
    let mut swapping: Vec<String> = Vec::new();
    // Models a running job is still loading (weights, a download); a job past that
    // stage generates on a model that is in memory.
    let mut loading: Vec<String> = Vec::new();
    for job in &active {
        if job.state == JOB_STATE_RUNNING {
            if let Some(model) = &job.model {
                *active_by_model.entry(model.clone()).or_default() += 1;
                let stage = job.stage.as_deref().unwrap_or("");
                if stage.starts_with("evict") || stage.contains("switching models") || stage.starts_with("queued-for-memory") {
                    swapping.push(model.clone());
                }
                if crate::control::is_load_stage(stage) {
                    loading.push(model.clone());
                }
            }
        }
    }
    let job_json = |job: &JobStatusJson, finished: bool| {
        let meta = job_meta(&job.job_id).unwrap_or_default();
        let gen = job.serving.as_ref().and_then(|s| s.gen_tokens).or((meta.gen_tokens > 0).then_some(meta.gen_tokens));
        let mut fields = vec![
            ("job_id", json::s(job.job_id.clone())),
            ("model", text(job.model.clone())),
            ("kind", json::s(if meta.kind.is_empty() { "other".to_string() } else { meta.kind.clone() })),
            ("client", json::s(if meta.client.is_empty() { "?".to_string() } else { meta.client.clone() })),
            ("app", text(meta.app.clone())),
            ("state", json::s(job.state.clone())),
            ("gen_tokens", num(gen)),
            ("tok_s", meta.tok_s().map_or(Value::Null, |r| Value::F64((r * 10.0).round() / 10.0))),
        ];
        if finished {
            let wait = match (job.queued_ms, job.started_ms) {
                (Some(q), Some(s)) => Some(s.saturating_sub(q)),
                _ => None,
            };
            let run = match (job.started_ms, job.finished_ms) {
                (Some(s), Some(f)) => Some(f.saturating_sub(s)),
                _ => None,
            };
            fields.push(("wait_ms", num(wait)));
            fields.push(("run_ms", num(run)));
            fields.push(("error", text(job.error.clone())));
            fields.push(("finished_ms", num(job.finished_ms)));
        } else {
            fields.push(("stage", text(job.stage.clone())));
            fields.push(("progress", job.progress.map_or(Value::Null, Value::F64)));
            fields.push(("queued_ms", num(job.queued_ms)));
            fields.push(("started_ms", num(job.started_ms)));
        }
        json::obj(fields)
    };

    let tracker = shared.models.lock().unwrap().clone();
    let last_used = shared.last_used.lock().unwrap().clone();
    let now = Instant::now();
    let mut models: Vec<(String, Value)> = Vec::new();
    // The largest window each chat model could have now next to the UI's
    // reserve: free memory plus what the loaded chat model(s) would give back.
    let llm_held = llm_held_mb(shared);
    let active_id = active_chat_id(shared);
    let active_memory = active_id.as_deref().and_then(|id| ensure_llm_plan_for(shared, id));
    let active_model_max = active_memory.as_ref().map(|m| m.model_max_context).filter(|&n| n > 0);
    let active_fit = active_memory.as_ref().and_then(|m| reported_fit(m, &gpu, llm_held));
    let context_fit = |id: &str| -> Option<u64> {
        let memory = ensure_llm_plan_for(shared, id)?;
        // Zero explicitly disables larger windows when even the floor cannot fit.
        gpu.vram_free_mb?;
        Some(u64::from(reported_fit(&memory, &gpu, llm_held).unwrap_or(0)))
    };
    for spec in &shared.registry.models {
        let track = tracker.get(&spec.id).cloned();
        let pinned = shared.residency.pins.contains(&spec.id);
        let busy = active_by_model.get(&spec.id).copied().unwrap_or(0);
        let (state, error) = match &track {
            Some(ModelTrack::Loaded) => ("loaded", None),
            Some(ModelTrack::Downloading { .. }) => ("downloading", None),
            Some(ModelTrack::Error(message)) => ("error", Some(message.clone())),
            Some(ModelTrack::Ready) | Some(ModelTrack::Absent) | None => {
                let present = matches!(track, Some(ModelTrack::Ready)) || ((pinned || busy > 0 || active_id.as_ref() == Some(&spec.id)) && spec.files_present(&shared.cache_dir));
                if !present && busy == 0 {
                    continue;
                }
                if swapping.contains(&spec.id) {
                    ("swapping", None)
                } else if loading.contains(&spec.id) {
                    ("loading", None)
                } else if busy > 0 {
                    // A model that loads per job (not kept resident) is in memory
                    // while its job generates: "loading" here read as stuck loading
                    // for a whole song.
                    ("loaded", None)
                } else {
                    ("unloaded", None)
                }
            }
        };
        let loaded = state == "loaded";
        models.push((
            spec.id.clone(),
            json::obj(vec![
                ("id", json::s(spec.id.clone())),
                ("domain", json::s(spec.domain.as_str())),
                ("kind", json::s(model_kind(spec.domain.as_str()))),
                ("state", json::s(state)),
                ("resident_mb", num(if loaded { model_mb(&spec.id) } else { None })),
                ("device", json::s(device_name.clone())),
                ("pinned", Value::Bool(pinned)),
                ("held", Value::Bool(shared.holds.held(&spec.id))),
                // chat models only: the largest window the GPU budget allows
                // now (0 = not even the minimum; null = never loaded here yet)
                ("context_fit", if spec.backend == "llm" { num(context_fit(&spec.id)) } else { Value::Null }),
                ("active_jobs", Value::Int(busy as i64)),
                (
                    "last_used_ms",
                    num(last_used.get(&spec.id).map(|t| now_ms.saturating_sub(now.duration_since(*t).as_millis() as u64))),
                ),
                ("error", text(error)),
            ]),
        ));
    }
    models.sort_by(|a, b| a.0.cmp(&b.0));

    use crate::llm_context::{self as lc, KvPrecision};
    let options = crate::gpu_yield::context_options(active_model_max, active_fit, lc::MIN_CONTEXT)
        .into_iter().map(|n| Value::Int(n as i64)).collect();
    let llm = json::obj(vec![
        ("model", text(active_id)),
        ("context", num(lc::loaded().or_else(crate::llm_backend::explicit_context_override).or(active_fit).map(u64::from))),
        ("context_loaded", num(lc::loaded().map(u64::from))),
        ("context_max", num(active_model_max.map(u64::from))),
        ("context_min", Value::Int(lc::MIN_CONTEXT as i64)),
        ("context_options", Value::Arr(options)),
        ("kv", json::s(lc::kv_wanted().slug())),
        ("kv_loaded", text(lc::kv_loaded().map(|k| k.slug().to_string()))),
        ("kv_options", Value::Arr(KvPrecision::ALL.iter().map(|k| json::s(k.slug())).collect())),
        ("vision", json::s(crate::control::vision_mode_name())),
        ("vision_loaded", Value::Bool(crate::control::vision_loaded())),
        // A window under what is configured, set by the GPU budget (a yield
        // to the UI, or the room left at load); null when none.
        ("context_ceiling", num(crate::gpu_yield::context_ceiling().map(u64::from))),
        // The loaded session's own accounting (CONTROL_API.md v1 addition).
        ("memory", active_memory.map_or(Value::Null, |m| {
            json::obj(vec![
                ("model", json::s(m.model.clone())),
                ("context", Value::Int(m.context as i64)),
                ("kv", json::s(m.kv.clone())),
                ("model_max_context", Value::Int(m.model_max_context as i64)),
                ("lanes", Value::Int(m.lanes as i64)),
                ("mask_bytes_per_token", Value::Int(m.mask_bytes_per_token as i64)),
                ("measured", Value::Bool(m.measured)),
                ("weights_mb", Value::Int(m.weights_mb as i64)),
                ("kv_mb", Value::Int(m.kv_mb as i64)),
                ("kv_bytes_per_token", Value::Int(m.kv_bytes_per_token as i64)),
                ("state_mb", Value::Int(m.state_mb as i64)),
                ("activations_mb", Value::Int(m.activations_mb as i64)),
                ("runtime_scratch_mb", Value::Int(m.runtime_scratch_mb as i64)),
                ("load_cost_mb", num(m.load_cost_mb)),
            ])
        })),
    ]);

    let clients: Vec<Value> = crate::control::clients_seen(CLIENT_SEEN_MS)
        .into_iter()
        .map(|c| {
            json::obj(vec![
                ("client", json::s(c.client)),
                ("addr", json::s(c.addr)),
                ("app", text(c.app)),
                ("requests", Value::Int(c.requests as i64)),
                ("ago_ms", Value::Int(now_ms.saturating_sub(c.last_ms) as i64)),
            ])
        })
        .collect();
    json::obj(vec![
        ("v", Value::Int(1)),
        ("seq", Value::Int(seq as i64)),
        ("now_ms", Value::Int(now_ms as i64)),
        ("clients", Value::Arr(clients)),
        ("device", json::obj(vec![("name", json::s(device_name.clone())), ("kind", json::s(device_kind))])),
        (
            "gpu",
            json::obj(vec![
                ("total_mb", num(gpu.vram_total_mb)),
                ("used_mb", num(used)),
                ("free_mb", num(gpu.vram_free_mb)),
                ("hub_mb", num(hub_mb)),
                ("voice_pinned", Value::Bool(shared.voice_pinned.load(std::sync::atomic::Ordering::Relaxed))),
                ("preempt_count", Value::Int(gate.preempt_count() as i64)),
                ("total_pause_us", Value::Int(gate.total_pause_us() as i64)),
                // What the desktop's UI keeps free (POST /control/yield); 0 = none.
                ("ui_reserve_mb", Value::Int(crate::gpu_yield::ui_reserve_mb() as i64)),
            ]),
        ),
        ("llm", llm),
        ("activity", json::parse(shared.activity.snapshot().serialize_json().as_bytes()).unwrap_or(Value::Null)),
        (
            "policy",
            Value::Arr(
                crate::gpu_yield::policy_notes()
                    .into_iter()
                    .map(|(ago_ms, text)| json::obj(vec![("text", json::s(text)), ("ago_ms", Value::Int(ago_ms as i64))]))
                    .collect(),
            ),
        ),
        (
            "queue",
            json::obj(vec![
                ("running", Value::Int(running as i64)),
                ("queued", Value::Int(queued as i64)),
            ]),
        ),
        ("models", Value::Arr(models.into_iter().map(|(_, v)| v).collect())),
        // the claude-cli switches and the clock of each (its owner's idle turn-off reads them)
        (
            "claude",
            json::obj(
                [("lan", false), ("intake", true)]
                    .into_iter()
                    .map(|(name, intake)| {
                        let on = if intake { shared.claude.intake() } else { shared.claude.lan() };
                        (name, json::obj(vec![("on", Value::Bool(on)), ("last_used_ms", num(shared.claude.used_ms(intake)))]))
                    })
                    .collect(),
            ),
        ),
        ("active", Value::Arr(active.iter().map(|job| job_json(job, false)).collect())),
        ("recent", Value::Arr(recent.iter().map(|job| job_json(job, true)).collect())),
    ])
    .to_json()
}

fn route_post_by(shared: &Arc<ServiceShared>, caller: &makepad_network::fleet::front::Caller, path: &str, body: &[u8]) -> HttpServerResponse {
    // POST /llm/context {"context": 32768, "kv": "q8"} -- set the chat model's
    // window and/or KV precision. Applies at the next LLM job (a one-token
    // chat job applies it at once); persisted.
    if path == "/llm/context" {
        return set_llm_context(shared, caller, body);
    }
    if path == "/control/pacing" {
        return control_pacing(&shared.pacing, body);
    }
    if path == "/control/model" {
        return control_model(shared, caller, body);
    }
    if path == "/control/yield" {
        return control_yield(shared, caller, body);
    }
    // A routed request does no work here: it is taken before the local-use gate, and the node
    // it goes to applies its own.
    let mut generate = None;
    if path == "/generate" {
        match parse_generate(body) {
            Ok(request) if request.route.is_some() => return routed::submit(shared, caller, request),
            parsed => generate = Some(parsed),
        }
    }
    if matches!(path, "/generate" | "/jobs" | "/realtime") {
        if let Some(reason) = shared.activity.refusal() {
            shared.activity.refused(&format!("POST {path} from {}", caller.client_id));
            return generate_refused(&AssetAiError::Unavailable(reason));
        }
    }
    // POST /job/<id>/keepalive — one origin beat (aicore §8). 200 with
    // renewed:false + a reason tells the origin to re-pick rather than 404:
    // an already-reaped job is an ordinary outcome, not an error.
    if let Some(job_id) = path
        .strip_prefix("/job/")
        .and_then(|rest| rest.strip_suffix("/keepalive"))
    {
        let Ok(text) = std::str::from_utf8(body) else {
            return error_json(400, "request body is not utf-8".to_string());
        };
        let Ok(req) = KeepaliveRequestJson::deserialize_json(text) else {
            return error_json(400, "malformed keepalive body".to_string());
        };
        let origin = crate::lease::Origin {
            node_key: scoped_origin(caller, &req.origin_key),
            epoch: req.origin_epoch,
        };
        // A known key under a new epoch is the restart signal: the previous
        // incarnation's jobs die now, before this renewal is considered.
        let restarted = shared
            .leases
            .lock()
            .unwrap()
            .owner_restarted(&origin.node_key, origin.epoch);
        cancel_lapsed(shared, restarted);
        let outcome = shared
            .leases
            .lock()
            .unwrap()
            .renew(job_id, &origin, crate::jobs::now_ms());
        let (renewed, reason) = match outcome {
            crate::lease::Renew::Renewed => (true, None),
            crate::lease::Renew::UnknownJob => (false, Some("unknown-job".to_string())),
            crate::lease::Renew::WrongOwner => (false, Some("wrong-owner".to_string())),
        };
        return ok_json(KeepaliveResponseJson { renewed, reason }.serialize_json());
    }
    // POST /bye — graceful origin departure: release and cancel everything
    // this origin owns, immediately, instead of waiting out ~8s of silence.
    if path == "/bye" {
        let Ok(text) = std::str::from_utf8(body) else {
            return error_json(400, "request body is not utf-8".to_string());
        };
        let Ok(req) = ByeRequestJson::deserialize_json(text) else {
            return error_json(400, "malformed bye body".to_string());
        };
        let lapsed = shared.leases.lock().unwrap().bye(&scoped_origin(caller, &req.origin_key));
        let cancelled = cancel_lapsed(shared, lapsed);
        return ok_json(
            ByeResponseJson {
                cancelled: cancelled.len() as u64,
            }
            .serialize_json(),
        );
    }

    // POST /job/<id>/cancel — queued: dropped immediately; running: raises
    // the job's cancel flag (the backend unwinds at the next step/tile
    // boundary, usually within seconds). 409 only for finished jobs.
    if let Some(job_id) = path
        .strip_prefix("/job/")
        .and_then(|rest| rest.strip_suffix("/cancel"))
    {
        use crate::jobs::CancelOutcome;
        let owner = shared.job_owners.lock().unwrap().get(job_id).cloned();
        if owner.is_some_and(|owner| owner != caller.client_id) && caller.client_id != "local" {
            return error_json(403, format!("job {job_id} belongs to another client"));
        }
        // `{"free": true}`: the person wants the GPU back, not only the job
        // stopped. Marked before the cancel so the worker sees it when the
        // job unwinds.
        let free = std::str::from_utf8(body).ok().and_then(|b| crate::protocol::CancelRequestJson::deserialize_json(b).ok()).is_some_and(|r| r.free == Some(true));
        if free {
            shared.jobs.with(|store| store.set_free_on_cancel(job_id));
        }
        let outcome = cancel_job_with_teardown(shared, job_id);
        return match outcome {
            CancelOutcome::Cancelled | CancelOutcome::Cancelling => {
                match shared.jobs.with(|store| store.status_json(job_id)) {
                    Some(status) => ok_json(status.serialize_json()),
                    None => error_json(404, format!("no such job: {job_id}")),
                }
            }
            CancelOutcome::NotCancellable => {
                error_json(409, format!("job {job_id} already finished"))
            }
            CancelOutcome::Unknown => error_json(404, format!("no such job: {job_id}")),
        };
    }
    // POST /job/<id>/discard — the owner has what the finished job made: its record and artifacts
    // are deleted now instead of waiting out the retention ring (a job made of someone's
    // voice is not kept). 409 for a job that has not finished.
    if let Some(job_id) = path
        .strip_prefix("/job/")
        .and_then(|rest| rest.strip_suffix("/discard"))
    {
        let owner = shared.job_owners.lock().unwrap().get(job_id).cloned();
        if owner.is_some_and(|owner| owner != caller.client_id) && caller.client_id != "local" {
            return error_json(403, format!("job {job_id} belongs to another client"));
        }
        let gone = shared.jobs.with(|store| store.discard_finished(job_id));
        return match gone {
            Some(job) => {
                purge_jobs(shared, std::slice::from_ref(&job));
                ok_json(r#"{"discarded":true}"#.to_string())
            }
            None => error_json(409, format!("job {job_id} is unknown or has not finished")),
        };
    }
    if path == "/realtime" {
        #[cfg(feature = "stt")]
        if let Some(reply) = stt::open(shared, caller, body) {
            return reply;
        }
        return route_realtime_post(shared, body);
    }
    if let Some(parsed) = generate {
        return route_parsed_generate(shared, caller, parsed);
    }
    error_json(404, format!("no such endpoint: POST {path}"))
}

mod routed;
#[cfg(feature = "stt")]
mod stt;

/// A `/generate` body, or the 400 that answers it.
fn parse_generate(body: &[u8]) -> Result<GenerateRequestJson, HttpServerResponse> {
    let text = std::str::from_utf8(body).map_err(|_| error_json(400, "request body is not utf-8".to_string()))?;
    // Lenient: unknown fields are allowed so params can grow without
    // breaking older services.
    crate::protocol::deserialize_generate_request_lenient(text)
        .map_err(|e| error_json(400, format!("bad generate request: {e:?}")))
}

#[cfg(test)]
fn route_generate(shared: &Arc<ServiceShared>, caller: &makepad_network::fleet::front::Caller, body: &[u8]) -> HttpServerResponse {
    route_parsed_generate(shared, caller, parse_generate(body))
}

fn is_codex_turn(spec: &ModelSpec, params: &GenerateParams) -> bool {
    spec.backend == crate::codex_hub::BACKEND && params.target_domain == "chat" && !params.pull_only && params.control.is_none()
}

/// A Codex chat has its own cloud process. Local decode shares lanes only when the GPU
/// operator enabled them. Pulls and Codex model controls stay on the ordinary worker.
fn generate_class(spec: &ModelSpec, params: &GenerateParams, llm_lanes: usize) -> crate::jobs::JobClass {
    use crate::jobs::JobClass;
    use crate::registry::Domain;
    if !params.pull_only && params.control.is_none()
        && (spec.domain == Domain::Stt || (spec.domain == Domain::Speech && params.stream)) {
        JobClass::SpeechRealtime
    } else if is_codex_turn(spec, params) {
        JobClass::Codex
    } else if spec.backend == "llm" && llm_lanes > 1 && !params.pull_only {
        JobClass::Chat
    } else {
        JobClass::Heavy
    }
}

fn route_parsed_generate(shared: &Arc<ServiceShared>, caller: &makepad_network::fleet::front::Caller, parsed: Result<GenerateRequestJson, HttpServerResponse>) -> HttpServerResponse {
    let mut request = match parsed {
        Ok(request) => request,
        Err(refused) => return refused,
    };
    let spec = match shared.registry.find(&request.model) {
        Some(spec) => spec,
        None => return error_json(404, format!("unknown model: {}", request.model)),
    };
    // The operator may install the model from elsewhere: a pull that brings no picture.
    let install = request.pull_only == Some(true) && !request.carries_media();
    if spec.domain.stays_on_this_machine() && !caller.this_machine && !install {
        return error_json(403, format!("{} requests are for this machine's apps", spec.domain.as_str()));
    }
    if spec.backend == "llm" {
        crate::llm_backend::apply_chat_thinking_control(&mut request);
    }
    // claude-cli for the fleet: only with the LAN switch on (one flag), and its use stamps the
    // LAN clock alone (the PR-review switch is /v1/messages')
    if spec.backend == crate::claude_cli::BACKEND {
        if !shared.claude.lan() {
            return error_json(503, "claude-off-lan: this hub's Claude for the LAN switch is off".to_string());
        }
        shared.claude.used(false, crate::jobs::now_ms());
    }
    // claude-cli: every fleet caller (admin, node, paired) may USE it while the user has it
    // switched on on this hub (off by default, idle auto-off; the backend refuses otherwise);
    // only the admin CONTROLS it (the /control routes, fleet_routes.rs). Tool-less, sandboxed,
    // LAN bind only, never the internet edge (claude_cli::check_serving).
    let gpu = shared.gpu.get();
    if let Err(reason) = model_availability(spec, &gpu, shared.residency.reserve_mb) {
        return error_json(503, format!("model {} is unavailable: {reason}", spec.id));
    }
    if let Err(refused) = crate::disk_space::check_model(spec, &shared.cache_dir) {
        return generate_refused(&refused);
    }
    if let Some(refused) = host_never_fits(shared, spec) {
        eprintln!("host memory: refused: {refused}");
        return generate_refused(&refused);
    }
    let policy = match QueuePolicy::parse(request.queue_policy.as_deref()) {
        Ok(policy) => policy,
        Err(e) => return error_json(400, e.to_string()),
    };
    let params = match GenerateParams::from_request(&request) {
        Ok(params) => params,
        Err(e) => return error_json(400, e.to_string()),
    };
    // Tell chat clients what the prompt ACTUALLY did instead of making them
    // infer it from the model id. In particular, a Qwen3.8 node in `brief`
    // mode uses a closed prefill and its first token is already visible.
    let think_open = (spec.backend == "llm" && params.target_domain == "chat")
        .then(|| params.prompt.ends_with(crate::protocol::CHAT_THINK_PREFILL_OPEN));
    // Only the flux backend can apply LoRAs — refuse rather than render an
    // un-adapted image that looks like a broken adapter.
    if let Err(e) = validate_loras_for_backend(&spec.backend, &params.loras) {
        return error_json(400, e.to_string());
    }
    // The vision domain fails closed without an image: say so here, with a
    // 400, rather than queueing a job that can only fail on the worker.
    if spec.domain == crate::registry::Domain::Vision {
        if let Err(e) = crate::vision_backend::validate_vision_params(&params) {
            return error_json(400, e.to_string());
        }
    }
    // Validate before submission: a bad picture gets a 400 and leaves the resident session alone.
    if !params.chat_images.is_empty() {
        let sees = (spec.backend == "llm" && spec.file_by_role("mmproj").is_some()) || crate::chat_wire::is_fleet_cli(&spec.backend);
        if !sees {
            return error_json(400, format!("model {} cannot look at pictures", spec.id));
        }
        #[cfg(all(test, feature = "llm"))]
        shared.payload_gates.generate.hold();
        for image in &params.chat_images {
            if let Err(e) = crate::vision_backend::decode_image_rgb8(&image.bytes) {
                return error_json(400, format!("picture {}: {e}", image.key));
            }
        }
    }
    if spec.domain == crate::registry::Domain::Ocr {
        if let Err(e) = crate::ocr_backend::validate_ocr_params(&params) {
            return error_json(400, e.to_string());
        }
    }
    #[cfg(feature = "face-native")]
    if spec.domain == crate::registry::Domain::Face {
        if let Err(e) = crate::face_backend::validate_face_params(&params) {
            return error_json(400, e.to_string());
        }
    }
    // A claude-cli turn runs the Claude model it names, one of those this hub accepts: any
    // other is a 400 that lists them, never a queued job that can only fail.
    if spec.backend == crate::claude_cli::BACKEND {
        if let Err(e) = crate::claude_cli::accepted_model(&params.claude_model) {
            return error_json(400, e);
        }
    }
    let class = generate_class(spec, &params, crate::llm_backend::configured_lane_count());
    let origin = request.origin_key.clone().map(|node_key| crate::lease::Origin {
        node_key: scoped_origin(caller, &node_key),
        epoch: request.origin_epoch.unwrap_or(0),
    });
    let job_kind = crate::control::job_kind(
        spec.domain.as_str(),
        &spec.backend,
        &params.target_domain,
        !params.chat_images.is_empty(),
    );
    use crate::jobs::QueueClass;
    let chat_reply = !params.pull_only && params.target_domain == "chat"
        && (spec.backend == "llm" || crate::chat_wire::is_fleet_cli(&spec.backend));
    let queue_class = match request.queue_class.as_deref() {
        Some("realtime") => QueueClass::Realtime,
        Some("interactive") => QueueClass::Interactive,
        None if chat_reply => QueueClass::Interactive,
        Some("batch") | None => QueueClass::Batch,
        Some(other) => {
            return error_json(400, format!("unknown queue_class {other:?} (expected \"realtime\", \"interactive\" or \"batch\")"));
        }
    };
    match shared.jobs.with(|store| store.enqueue(JobParams::Generate(params), policy, class, queue_class)) {
        Ok(job_id) => {
            crate::control::note_job(
                &job_id,
                &caller.client_id,
                caller.app.as_deref(),
                &job_kind,
            );
            shared.job_owners.lock().unwrap().insert(job_id.clone(), caller.client_id.clone());
            if let Some(origin) = origin {
                let _ = shared.leases.lock().unwrap().register(
                    &job_id,
                    origin,
                    crate::jobs::now_ms(),
                );
            }
            ok_json(
                GenerateResponseJson {
                    job_id: Some(job_id),
                    error: None,
                    think_open,
                }
                .serialize_json(),
            )
        }
        Err(refused @ (AssetAiError::Busy | AssetAiError::Unavailable(_))) => {
            generate_refused(&refused)
        }
        Err(e) => error_json(500, e.to_string()),
    }
}

/// An admission refusal tells the caller why it can submit again safely.
fn generate_refused(refused: &AssetAiError) -> HttpServerResponse {
    // micro-serde omits None fields. Explicit null confirms that no job exists.
    json_response(409, format!("{{\"job_id\":null,\"ws_path\":null,\"error\":{}}}", refused.to_string().serialize_json()))
}

/// `POST /realtime` — admits a live session exactly like `POST /generate`
/// admits an ordinary job (same FIFO / `queue_policy=reject` gate); see the
/// "Realtime session wire protocol" doc block in `protocol.rs`.
fn route_realtime_post(shared: &Arc<ServiceShared>, body: &[u8]) -> HttpServerResponse {
    if let Some(reason) = shared.activity.refusal() {
        shared.activity.refused("POST /realtime");
        return generate_refused(&AssetAiError::Unavailable(reason));
    }
    let text = match std::str::from_utf8(body) {
        Ok(text) => text,
        Err(_) => return error_json(400, "request body is not utf-8".to_string()),
    };
    let request = match RealtimeRequestJson::deserialize_json_lenient(text) {
        Ok(request) => request,
        Err(e) => return error_json(400, format!("bad realtime request: {e:?}")),
    };
    let spec = match shared.registry.find(&request.model) {
        Some(spec) => spec,
        None => return error_json(404, format!("unknown model: {}", request.model)),
    };
    let gpu = shared.gpu.get();
    if let Err(reason) = model_availability(spec, &gpu, shared.residency.reserve_mb) {
        return error_json(503, format!("model {} is unavailable: {reason}", spec.id));
    }
    if !backend_live_supported(spec) {
        return error_json(400, format!("model {} has no live/realtime mode", spec.id));
    }
    if let Err(refused) = crate::disk_space::check_model(spec, &shared.cache_dir) {
        return generate_refused(&refused);
    }
    if let Some(refused) = host_never_fits(shared, spec) {
        eprintln!("host memory: refused: {refused}");
        return generate_refused(&refused);
    }
    let policy = match QueuePolicy::parse(request.queue_policy.as_deref()) {
        Ok(policy) => policy,
        Err(e) => return error_json(400, e.to_string()),
    };
    // An audio model's session streams audio frames: its encodings and its
    // `audio` block are checked here, before a job exists.
    let media_kind = crate::backend::backend_live_media_kind(spec);
    let live_params = match LiveParams::from_request_for(&request, media_kind) {
        Ok(params) => params,
        Err(e) => return error_json(400, e.to_string()),
    };
    // The session object is created here, synchronously with the response,
    // NOT when the worker thread eventually starts running the job — a
    // client is entitled to open the websocket and start sending control
    // updates the instant it has `ws_path`, which can race well ahead of
    // `execute_live_job` (the job may still be queued behind another job).
    // `execute_live_job` looks this same session up by job id instead of
    // constructing a new one. If the job is cancelled while still queued
    // (never reaches the worker), `route_post`'s cancel handler tears this
    // down directly since `execute_live_job` never runs to do it.
    let session_seed = live_params.clone();
    let submitted = shared.jobs.with(|store| {
        let job_id = store.submit(JobParams::Live(live_params), policy)?;
        let session = Arc::new(RealtimeSession::new(job_id.clone(), &session_seed));
        shared.realtime_sessions.lock().unwrap().insert(job_id.clone(), session);
        Ok::<_, AssetAiError>(job_id)
    });
    match submitted {
        Ok(job_id) => {
            ok_json(
                RealtimeResponseJson {
                    ws_path: Some(format!("/realtime/{job_id}")),
                    job_id: Some(job_id),
                    error: None,
                }
                .serialize_json(),
            )
        }
        Err(refused @ (AssetAiError::Busy | AssetAiError::Unavailable(_))) => {
            generate_refused(&refused)
        }
        Err(e) => error_json(500, e.to_string()),
    }
}

fn health_json(shared: &Arc<ServiceShared>) -> HealthJson {
    let gpu = shared.gpu.get();
    let models_loaded = {
        let models = shared.models.lock().unwrap();
        let mut loaded: Vec<String> = models
            .iter()
            .filter(|(_, state)| matches!(state, ModelTrack::Loaded))
            .map(|(id, _)| id.clone())
            .collect();
        loaded.sort();
        loaded
    };
    let jobs_pending = shared.jobs.with(|store| store.pending_count());
    let ram = crate::ram::query_ram();
    // What unloading this hub's idle models would free (a running job's model stays).
    let running = shared.jobs.with(|store| store.running_models());
    let ram_idle_mb = models_loaded
        .iter()
        .filter(|id| !running.contains(id))
        .filter_map(|id| shared.registry.find(id))
        .map(|spec| crate::ram::host_estimate(spec).mb)
        .fold(0u64, u64::saturating_add);
    // Honest capability snapshot: only domains with at least one model this
    // build + machine can actually serve.
    let mut capabilities: Vec<String> = shared
        .registry
        .models
        .iter()
        .filter(|spec| {
            model_availability(spec, &gpu, shared.residency.reserve_mb).is_ok()
                && (gpu.unified || shared.vram_usable.get().is_none_or(|usable_mb| {
                    residency::too_small_note(spec, shared.residency.reserve_mb, usable_mb)
                        .is_none()
                }))
        })
        .map(|spec| spec.advertised_domain().to_string())
        .collect();
    // Same llm weights serve conversational chat; advertise it so FleetQwen
    // stops treating every turn as a text-expander fallback.
    if capabilities.iter().any(|c| c == "text") {
        capabilities.push("chat".to_string());
    }
    capabilities.sort();
    capabilities.dedup();
    HealthJson {
        activity: Some(shared.activity.snapshot()),
        service: crate::SERVICE_NAME.to_string(),
        version: crate::SERVICE_VERSION.to_string(),
        serving_fleet: Some(makepad_network::netconfig::serves_fleet()),
        lan_listening: Some(shared.lan_listening),
        role: Some(if makepad_network::netconfig::serves_fleet() { "server" } else { "user" }.to_string()),
        gpu: gpu.name,
        vram_free_mb: gpu.vram_free_mb,
        vram_total_mb: gpu.vram_total_mb,
        vram_usable_mb: shared.vram_usable.get(),
        vram_unified: Some(gpu.unified),
        models_loaded,
        jobs_pending: Some(jobs_pending),
        node_id: Some(shared.node_id),
        node_key: Some(shared.node_key.clone()),
        started_ms: Some(shared.started_ms),
        capabilities: Some(capabilities),
        vram_reserve_mb: Some(shared.residency.reserve_mb),
        ram_free_mb: ram.map(|facts| facts.free_mb),
        ram_total_mb: ram.map(|facts| facts.total_mb),
        ram_reserve_mb: crate::ram::HOST_GATE.then(crate::ram::host_reserve_mb),
        ram_idle_mb: Some(ram_idle_mb),
        os: Some(crate::ram::OS.to_string()),
        llm_context_configured: crate::llm_backend::explicit_context_override().map(u64::from),
        llm_context_loaded: crate::llm_context::loaded().map(u64::from),
        llm_context_max: active_llm_memory(shared).map(|m| u64::from(m.model_max_context)).filter(|&n| n > 0),
        llm_kv: Some(crate::llm_context::kv_wanted().slug().to_string()),
        llm_kv_loaded: crate::llm_context::kv_loaded().map(|k| k.slug().to_string()),
        max_job_body_bytes: Some(MAX_JOB_BODY_BYTES),
        fleet: Some(shared.fleet.clone()),
        // What a live session on this build can be told. One entry today:
        // `seed_output`, a feed moving here from another box handing over the
        // trip it is on (see `crate::realtime_wire::SeedOutputMessageJson`).
        // `audio_stream`: this build has an audio live backend (`mrt3`), whose
        // sessions stream PCM16/F32 frames both ways (`crate::realtime_audio`).
        // `stt_stream`: an utterance's PCM goes up a socket as it is spoken and
        // partial and final transcripts come back (`crate::speech::remote`).
        realtime: Some({
            let mut realtime = vec!["seed_output".to_string(), "anchor_follow".to_string()];
            if cfg!(feature = "audio") {
                realtime.push("audio_stream".to_string());
            }
            #[cfg(feature = "stt")]
            if shared.registry.models.iter().any(|spec| spec.backend == "whisper") {
                realtime.push(crate::speech::remote::STT_STREAM.to_string());
            }
            realtime
        }),
        // Absent whenever no LLM is resident: a box with nothing loaded has no
        // lanes to describe, and "0 of 4 free" would read as busy rather than
        // as not serving this at all.
        lanes: crate::lane_advert::snapshot().map(|facts| crate::protocol::LanesJson {
            slots_free: facts.slots_free(),
            model: facts.model,
            slots_total: facts.slots_total,
            slots_claimed: facts.slots_claimed,
            lanes_active: facts.lanes_active,
            context_per_slot: facts.context_per_slot,
            queue_depth: jobs_pending,
        }),
    }
}

fn health_json_wire(shared: &Arc<ServiceShared>) -> String {
    let mut json = health_json(shared).serialize_json();
    if json.pop() == Some('}') {
        json.push_str(",\"auth_required\":");
        json.push_str(if shared.front_secret.is_some() {
            "true"
        } else {
            "false"
        });
        json.push('}');
    }
    json
}

/// GET /loras — the adapters this box has, for the `loras` field of
/// POST /generate. Names are file stems; sorted.
fn loras_json(cache_dir: &Path) -> LorasJson {
    LorasJson {
        loras: list_loras(&lora_dir(cache_dir))
            .into_iter()
            .map(|(name, bytes)| LoraInfoJson { name, bytes })
            .collect(),
    }
}

fn models_json(shared: &Arc<ServiceShared>) -> ModelsJson {
    let gpu = shared.gpu.get();
    let tracker = shared.models.lock().unwrap().clone();
    let local_use = shared.activity.refusal();
    let models: Vec<ModelInfoJson> = shared
        .registry
        .models
        .iter()
        .map(|spec| {
            let track = tracker.get(&spec.id).cloned().unwrap_or(ModelTrack::Absent);
            let (state, progress_done, progress_total, downloading_file, error) = match track {
                ModelTrack::Absent => (MODEL_STATE_ABSENT, None, None, None, None),
                ModelTrack::Downloading { done, total, file } => (
                    MODEL_STATE_DOWNLOADING,
                    Some(done),
                    total,
                    Some(file),
                    None,
                ),
                ModelTrack::Ready => (MODEL_STATE_READY, None, None, None, None),
                ModelTrack::Loaded => (MODEL_STATE_LOADED, None, None, None, None),
                ModelTrack::Error(message) => {
                    (MODEL_STATE_ERROR, None, None, None, Some(message))
                }
            };
            // This is the same compiled/provisioned/VRAM decision used by
            // POST /generate, so a scheduler never sees a routable model
            // that admission will deterministically reject.
            let unavailable_reason = model_availability(
                spec,
                &gpu,
                shared.residency.reserve_mb,
            )
            .err().or_else(||local_use.clone()).or_else(|| {
                crate::disk_space::check_model(spec, &shared.cache_dir).err().map(|error| {
                    match error {
                        AssetAiError::Unavailable(reason) => reason,
                        other => other.to_string(),
                    }
                })
            });
            let too_small_note = shared.vram_usable.get().filter(|_| !gpu.unified).and_then(|usable_mb| {
                residency::too_small_note(spec, shared.residency.reserve_mb, usable_mb)
            });
            let available = unavailable_reason.is_none() && too_small_note.is_none();
            let host = crate::ram::host_estimate(spec);
            ModelInfoJson {
                id: spec.id.clone(),
                domain: spec.advertised_domain().to_string(),
                backend: spec.backend.clone(),
                available,
                gated: spec.gated,
                vram_gb: spec.vram_gb,
                note: too_small_note.clone().or_else(|| spec.note.clone()),
                state: if too_small_note.is_some() {
                    MODEL_STATE_TOO_SMALL.to_string()
                } else {
                    state.to_string()
                },
                progress_done,
                progress_total,
                downloading_file,
                error,
                revision: model_revision(spec),
                unavailable_reason: unavailable_reason.or(too_small_note),
                license_name: spec.license.as_ref().map(|l| l.name.clone()),
                license_url: spec.license.as_ref().map(|l| l.url.clone()),
                license_summary: spec.license.as_ref().map(|l| l.summary.clone()),
                license_restriction: spec.license.as_ref().map(|l| l.restriction.as_str().to_string()),
                license_sha256: spec.license.as_ref().and_then(|l| l.sha256.clone()),
                ram_mb: (host.mb > 0).then_some(host.mb),
                ram_measured_ms: host.measured_ms,
            }
        })
        .collect();
    // Conversational alias: the same llm model, advertised as domain=chat so
    // FleetQwen can pick it without the text-expander fallback.
    let mut aliases = Vec::new();
    for model in &models {
        if model.domain == "text" && model.backend == "llm" {
            let mut chat = model.clone();
            chat.domain = "chat".to_string();
            aliases.push(chat);
        }
    }
    let mut models = models;
    models.extend(aliases);
    ModelsJson { models }
}

/// Live digest inventory for the coordinator: recomputed from the on-disk
/// verification receipts on every call, so a just-finished install (peer or
/// Hugging Face) is immediately selectable as a source.
fn model_inventory_json(shared: &Arc<ServiceShared>) -> ModelInventoryJson {
    let artifacts = crate::peer::build_inventory(&shared.registry, &shared.cache_dir)
        .into_iter()
        .map(|entry| ModelInventoryArtifactJson {
            digest: entry.digest,
            size: entry.size,
            cache_as: entry.cache_as,
            kind: entry.kind.to_string(),
            models: entry.models,
        })
        .collect();
    ModelInventoryJson {
        node_key: shared.node_key.clone(),
        peer_serving: shared.peer.serving_enabled(),
        chunk_bytes: shared.peer.chunk_max,
        serve_mbps: Some(shared.peer.throttle.as_ref().map_or(0.0, |t| t.mb_per_sec_value())),
        artifacts,
    }
}

/// Distinct pinned file revisions of a model, in first-seen registry order.
/// `None` when the registry pins nothing (files tracked on a mutable ref).
fn model_revision(spec: &ModelSpec) -> Option<String> {
    let mut revisions: Vec<&str> = Vec::new();
    for file in &spec.files {
        if let Some(revision) = file.revision.as_deref() {
            if !revisions.contains(&revision) {
                revisions.push(revision);
            }
        }
    }
    if revisions.is_empty() {
        None
    } else {
        Some(revisions.join(","))
    }
}

// ---------------------------------------------------------------------------
// Worker: executes one job at a time, keeps backends alive across jobs
// ---------------------------------------------------------------------------

/// One worker per speech, local decode or Codex slot. Each pool takes jobs
/// from its own admission class with shared job status and cancellation.
///
/// It never sweeps for idle eviction. Retiring a resident is the heavy
/// worker's business, and a chat worker doing it between turns could evict the
/// model its own next turn needs.
fn lane_worker_loop(shared: Arc<ServiceShared>, class: crate::jobs::JobClass) {
    #[cfg(target_os = "macos")]
    REALTIME.set(class == crate::jobs::JobClass::SpeechRealtime);
    #[cfg(all(any(target_os = "linux", windows), feature = "cuda"))]
    {
        use makepad_ai_cuda::CudaStreamPriority;
        makepad_ai_cuda::set_worker_priority(match class {
            crate::jobs::JobClass::SpeechRealtime => CudaStreamPriority::Realtime,
            crate::jobs::JobClass::Chat => CudaStreamPriority::Interactive,
            _ => CudaStreamPriority::Background,
        });
    }
    while !shared.stopped.load(std::sync::atomic::Ordering::SeqCst) {
        let Some(job_id) = shared
            .jobs
            .wait_take_next_of(class, Duration::from_millis(500))
        else {
            continue;
        };
        let is_live = shared.jobs.with(|store| store.is_live(&job_id));
        // An utterance's record is not kept: nobody polls it, and at one per utterance it
        // would push other jobs' results out of retention.
        #[cfg(feature = "stt")]
        let utterance = shared.stt_sessions.lock().unwrap().contains_key(&job_id);
        let result = if is_live {
            // A live session owns the device frame by frame; it is not a chat
            // turn and must not have been admitted here.
            Err(AssetAiError::Backend(
                "a live session requires the heavy admission class".to_string(),
            ))
        } else {
            execute_job(&shared, &job_id)
        };
        match result {
            Ok(artifacts) => shared.jobs.with(|store| store.finish(&job_id, artifacts)),
            Err(AssetAiError::Cancelled) => {
                if class != crate::jobs::JobClass::Codex { free_after_cancel(&shared, &job_id); }
                shared.jobs.with(|store| store.cancelled(&job_id))
            }
            Err(e) => shared.jobs.with(|store| store.fail(&job_id, e.to_string())),
        }
        #[cfg(feature = "stt")]
        if utterance {
            if let Some(job) = shared.jobs.with(|store| store.discard_finished(&job_id)) {
                purge_jobs(&shared, std::slice::from_ref(&job));
            }
        }
        apply_finished_retention(&shared);
    }
}

fn worker_loop(shared: Arc<ServiceShared>, lane_threads: Vec<JoinHandle<()>>) {
    let mut last_empty_vram_refresh = Instant::now();
    // Whether the device caches this thread owns have already been released
    // for the current idle stretch. Cleared the moment a job runs, so the
    // sweep below fires once per quiet period rather than every 500 ms.
    let mut caches_released = false;
    // Models that have RUN ON THIS THREAD since the last release. They are the
    // only ones that can have left anything in this thread's device caches, so
    // they are the only ones whose residency the sweep has to respect. A model
    // that owns its own execution thread — the LLM session is the one that
    // matters here — never appears, which is what lets a chat box that keeps a
    // 27B resident forever still reclaim what an image job left behind.
    let mut ran_here: std::collections::HashSet<String> = std::collections::HashSet::new();
    while !shared.stopped.load(std::sync::atomic::Ordering::SeqCst) {
        release_for_local_use(&shared);
        let Some(job_id) = shared.jobs.wait_take_next(Duration::from_millis(500)) else {
            // LLM teardown completes on its owning thread. Refresh again
            // after retirement so an early low sample cannot leave an empty
            // card permanently advertised as too small for the next job.
            if last_empty_vram_refresh.elapsed() >= Duration::from_secs(5) {
                with_backends(&shared, |backends| refresh_usable_vram_if_idle(&shared, backends));
                last_empty_vram_refresh = Instant::now();
            }
            if shared.activity.allows_work() { idle_evict_sweep(&shared); }
            if !caches_released
                && !ran_here.is_empty()
                && release_orphaned_device_caches(&shared, &ran_here)
            {
                caches_released = true;
                ran_here.clear();
            }
            continue;
        };
        caches_released = false;
        // THIS job's model only. `running_models` would also hand back a chat
        // turn running on the other worker, and a resident LLM landing in this
        // set would veto the sweep for the life of the process — on a chat box
        // that is every box, which would leave the fix inert exactly where the
        // leak was found.
        if let Some(model) = shared.jobs.with(|store| store.model_of(&job_id)) {
            ran_here.insert(model);
        }
        let is_live = shared.jobs.with(|store| store.is_live(&job_id));
        let result = if is_live {
            execute_live_job(&shared, &job_id)
        } else {
            execute_job(&shared, &job_id)
        };
        match result {
            Ok(artifacts) => shared.jobs.with(|store| store.finish(&job_id, artifacts)),
            Err(AssetAiError::Cancelled) => {
                free_after_cancel(&shared, &job_id);
                shared.jobs.with(|store| store.cancelled(&job_id))
            }
            Err(e) => shared.jobs.with(|store| store.fail(&job_id, e.to_string())),
        }
        apply_finished_retention(&shared);
    }
    // Chat turns can still access the backend map after their concurrent handle
    // drops. Join the lanes before unloading and clearing it on this worker.
    for thread in lane_threads {
        let _ = thread.join();
    }
    with_backends(&shared, |backends| {
        for (id, backend) in backends.iter_mut() {
            if let Err(error) = backend.unload() {
                eprintln!("{}: stop: unload {id}: {error}", crate::SERVICE_NAME);
            }
        }
        backends.clear();
    });
}

/// The process is told to stop (SIGTERM; a WM restarting its hub): admission closes as
/// `local-use: restarting` (the fleet routes elsewhere, a scheduler's next /health sees it
/// closed), running jobs are cancelled with that reason so their clients reroute them, and
/// this returns once they have unwound, or after `max`.
pub fn drain_for_stop(shared: &Arc<ServiceShared>, max: Duration) {
    shared.activity.begin_stop();
    shared.jobs.with(|store| store.interrupt_for_activity());
    let started = Instant::now();
    while started.elapsed() < max && !shared.jobs.with(|store| store.running_models().is_empty()) {
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Unloads a model's backend and hands what it freed back to the system
/// (`crate::ram::return_freed_heap`), so the box's available memory and the next load's measured
/// peak both see it. Every unload of a model goes through here but the one at shutdown.
fn unload_backend(id: &str, backend: &mut dyn ContentBackend) -> Result<(), AssetAiError> {
    let unloaded = backend.unload();
    crate::ram::return_freed_heap(&format!("{id} unloaded"));
    unloaded
}

/// Executed only by the heavy worker, after relevant execution has unwound.
/// The monitor never touches the backend lock or another thread's tensors.
fn release_for_local_use(shared: &Arc<ServiceShared>) {
    if shared.activity.allows_work() { return; }
    if !shared.jobs.with(|store|store.running_models().is_empty()) { return; }
    with_backends(shared, |backends| {
        if !shared.jobs.with(|store|store.running_models().is_empty()) { return; }
        let mut released = true;
        for (id, backend) in backends.iter_mut() {
            match unload_backend(id, backend.as_mut()) {
                Ok(()) => {
                    shared.residency_claims.lock().unwrap().remove(id);
                    set_model_state(shared, id, ModelTrack::Ready);
                }
                Err(error) => { released = false; set_model_state(shared, id, ModelTrack::Error(format!("local-use unload failed: {error}"))); }
            }
        }
        if released && !any_backend_resident(shared, backends) {
            trim_worker_thread_cached_pool(shared, backends, &mut |_| {});
            shared.activity.retirement_finished();
        }
    });
}

/// The recovery for device memory that no residency record points at any more.
///
/// This is the exact state the fleet node was found in: `models_loaded: []`,
/// no jobs, 43 GB of the card still gone. Nothing was resident, so no eviction
/// path had anything to evict — and the memory was not held by a backend at
/// all, it was sitting in this thread's weight cache and tensor pool where the
/// models that ran had left it. Retiring a model from the accounting is not the
/// same act as freeing what it ran on, and until now only the first one had an
/// owner.
///
/// Runs only when the box is genuinely idle AND none of the models that ran on
/// THIS thread still reports residency — so there is no live model whose
/// buffers a flush could pull out from under it. Scoping the guard to this
/// thread's own history is what makes the sweep useful on a chat box: the LLM
/// session is resident essentially forever, but it lives on a thread of its own
/// and has nothing in these caches, so it must not veto reclaiming what an
/// image or mesh job left here.
///
/// Returns whether it ran, so the caller can do it once per idle stretch.
fn release_orphaned_device_caches(
    shared: &Arc<ServiceShared>,
    ran_here: &std::collections::HashSet<String>,
) -> bool {
    // A queued or running job means the box is between pieces of work, not
    // idle; freeing caches under it would only make the next job slower.
    let busy = shared
        .jobs
        .with(|store| store.pending_count() > 0 || !store.running_models().is_empty());
    if busy {
        return false;
    }
    let still_resident = with_backends(shared, |backends| {
        ran_here
            .iter()
            .any(|id| backends.get(id).is_some_and(|backend| backend.is_resident()))
    });
    if still_resident {
        return false;
    }
    let mut said: Vec<String> = Vec::new();
    let trimmed = residency::trim_cached_pool_with(crate::gpu::query_gpu, || {
        release_worker_thread_device_caches(&mut |line| said.push(line.to_string()));
    });
    let before = trimmed.before_free_mb;
    let after = trimmed.after_free_mb();
    with_backends(shared, |backends| {
        if !any_backend_resident(shared, backends) {
            shared.vram_usable.refresh_from_gpu(&trimmed.after_gpu);
        }
    });
    if let (Some(before), Some(after)) = (before, after) {
        // Only worth a log line when it actually recovered something. A quiet
        // box that was already clean should stay quiet.
        if after > before + 64 {
            eprintln!(
                "[asset-ai] idle vram sweep: nothing resident, released orphaned device caches \
                 — vram free {before} -> {after} MB (+{} MB){}",
                after - before,
                said.iter()
                    .map(|line| format!(" [{line}]"))
                    .collect::<String>()
            );
        }
    }
    true
}

/// Applies the jobs retention policy: evicted finished records also drop
/// their artifact map entries and files (bounded disk on a durable node).
fn apply_finished_retention(shared: &Arc<ServiceShared>) {
    let evicted = shared.jobs.with(|store| store.evict_expired_finished());
    if evicted.is_empty() {
        return;
    }
    purge_jobs(shared, &evicted);
}

/// Release ownership and artifacts of jobs the store let go.
fn purge_jobs(shared: &Arc<ServiceShared>, jobs: &[crate::jobs::EvictedJob]) {
    {
        let mut owners = shared.job_owners.lock().unwrap();
        for job in jobs { owners.remove(&job.job_id); }
    }
    let mut artifacts = shared.artifacts.lock().unwrap();
    for job in jobs {
        for artifact_id in &job.artifact_ids {
            if let Some(meta) = artifacts.remove(artifact_id) {
                if meta.bytes.is_none() {
                    let _ = fs::remove_file(&meta.path);
                }
            }
        }
        let dir = shared.cache_dir.join("artifacts").join(&job.job_id);
        let _ = fs::remove_dir(&dir); // only if now empty
    }
}

/// Idle eviction (opt-in via `MAKEPAD_AI_IDLE_EVICT_SECS`): between jobs,
/// residents that have not served anything for the configured window are
/// retired so a quiet box returns its VRAM. Pins are exempt — that is what
/// a pin means.
/// A job a person cancelled with `{"free": true}` unwound: its model leaves
/// the device now, unless other work wants it. A plain cancel (a reroute, a
/// lapsed lease) keeps the model warm for the next job.
fn free_after_cancel(shared: &Arc<ServiceShared>, job_id: &str) {
    let Some(model_id) = shared.jobs.with(|store| store.model_to_free_after_cancel(job_id)) else {
        return;
    };
    let started = Instant::now();
    let result = with_backends(shared, |backends| evict_resident(shared, backends, &model_id, &mut |_| {}));
    match result {
        Ok(_) => {
            set_model_state(shared, &model_id, ModelTrack::Ready);
            eprintln!("[cancel] {job_id}: unloaded {model_id} in {} ms", started.elapsed().as_millis());
        }
        Err(e) => eprintln!("[cancel] {job_id}: unloading {model_id} failed: {e}"),
    }
}

fn idle_evict_sweep(shared: &Arc<ServiceShared>) {
    let Some(window) = shared.residency.idle_evict else {
        return;
    };
    let idle: Vec<String> = with_backends(shared, |backends| {
        let busy = shared.jobs.with(|store| store.running_models());
        let last_used = shared.last_used.lock().unwrap();
        backends
            .iter()
            .filter(|(model_id, backend)| {
                backend.is_resident()
                    && !kept(shared, model_id)
                    && !busy.contains(model_id)
                    && last_used
                        .get(*model_id)
                        .map(|at| at.elapsed() >= window)
                        .unwrap_or(true)
            })
            .map(|(model_id, _)| model_id.clone())
            .collect()
    });
    for model_id in idle {
        eprintln!("residency: idle-evicting {model_id}");
        // Re-taken per model rather than held across the sweep: an unload can
        // be slow, and a chat turn waiting to LOAD behind an eviction of a
        // model it does not care about is the queue this whole change removes.
        let result = with_backends(shared, |backends| {
            if kept(shared, &model_id) || shared.jobs.with(|store| store.running_models().contains(&model_id)) {
                return Ok(None);
            }
            evict_resident(shared, backends, &model_id, &mut |_| {})
        });
        match result {
            Ok(_) => {}
            Err(e) => eprintln!("residency: idle-evict {model_id} failed: {e}"),
        }
    }
}

/// Take the shared backend registry for the duration of `f`.
///
/// Everything that touches residency runs in here: constructing a backend,
/// preparing artifacts, admitting a load, evicting, unloading. Generation does
/// NOT — see `ConcurrentBackend`.
fn with_backends<R>(
    shared: &ServiceShared,
    f: impl FnOnce(&mut HashMap<String, Box<dyn ContentBackend>>) -> R,
) -> R {
    let mut guard = shared.backends.lock().unwrap();
    f(&mut guard)
}

/// The running slot keeps this model exclusive and off eviction lists.
/// Return it on both success and error before handling cancellation or OOM.
/// Holding the registry across a paused step would also block speech.
fn with_exclusive_backend<R>(
    shared: &ServiceShared,
    model: &str,
    run: impl FnOnce(&mut dyn ContentBackend) -> R,
) -> R {
    let (id, mut backend) = with_backends(shared, |backends| {
        let entry = backends.remove_entry(model).unwrap();
        shared.exclusive_backends.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        entry
    });
    let result = run(backend.as_mut());
    with_backends(shared, |backends| {
        let previous = backends.insert(id, backend);
        shared.exclusive_backends.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        debug_assert!(previous.is_none());
    });
    result
}

fn execute_job(
    shared: &Arc<ServiceShared>,
    job_id: &str,
) -> Result<Vec<ArtifactRefJson>, AssetAiError> {
    let params = match shared.jobs.with(|store| store.take_params(job_id)) {
        Some(JobParams::Generate(params)) => params,
        Some(JobParams::Live(_)) => {
            return Err(AssetAiError::Backend(format!(
                "job {job_id} is a live session, not an ordinary generate job"
            )))
        }
        #[cfg(feature = "stt")]
        Some(JobParams::Stt { .. }) => return stt::execute(shared, job_id),
        None => return Err(AssetAiError::Backend(format!("job {job_id} has no params"))),
    };
    run_generate(shared, job_id, params)
}

fn run_generate(
    shared: &Arc<ServiceShared>,
    job_id: &str,
    params: GenerateParams,
) -> Result<Vec<ArtifactRefJson>, AssetAiError> {
    // Where the job's time goes, logged once it is done (`[job]`).
    let began = Instant::now();
    let spec = shared
        .registry
        .find(&params.model)
        .ok_or_else(|| AssetAiError::UnknownModel(params.model.clone()))?
        .clone();
    let keep = Keep::new(spec.domain, params.memory_only);

    let gpu = shared.gpu.get();
    // A generation the model cannot fit next to the UI runs on the same family's
    // quantised variant when it is on disk; the job then reports that model.
    let spec = match (spec.backend != crate::codex_hub::BACKEND && params.control.is_none() && !params.pull_only).then(|| fitting_variant(shared, &spec, &gpu)).flatten() {
        Some((variant, why)) => {
            crate::gpu_yield::note_policy(format!("ran {} for {}: {why}", variant.id, spec.id));
            shared.jobs.with(|store| {
                store.set_model(job_id, &variant.id);
                store.set_progress(job_id, &format!("using {}: {why}", variant.id), 0.0);
            });
            variant
        }
        None => spec,
    };
    model_availability(&spec, &gpu, shared.residency.reserve_mb)
    .map_err(|reason| AssetAiError::Unavailable(format!("model {}: {reason}", spec.id)))?;
    crate::disk_space::check_model(&spec, &shared.cache_dir)?;

    // Cancellation participates in every lifecycle stage, including a
    // multi-gigabyte first pull and conversion. Fetch it before preparation.
    let (cancel, speech_gate) = shared.jobs.with(|store| {
        let speech = store.class_of(job_id) == crate::jobs::JobClass::SpeechRealtime;
        (store.cancel_token(job_id).unwrap_or_default(), speech.then(|| store.preempt_gate.clone()))
    });
    cancel.check()?;

    // The UI asked for GPU memory: give it back in steps (`crate::gpu_yield`).
    if let Some(crate::backend::ModelControl::Yield { mb, unload, free_mb }) = params.control {
        let job = job_id.to_string();
        let progress_shared = shared.clone();
        if mb == 0 {
            // The UI's shortage is over: grow the chat model back, at an idle
            // moment -- never under a generation (this job runs under the chat
            // model's id; any other job on it is a turn in progress).
            let chat = chat_model_id(shared);
            while chat.as_ref().is_some_and(|id| shared.jobs.with(|store| store.running_models_except(Some(job_id)).contains(id))) {
                cancel.check()?;
                shared.jobs.with(|store| store.set_progress(job_id, "relief: waiting for the chat model to be idle", 0.2));
                std::thread::sleep(Duration::from_millis(250));
            }
            let report = with_backends(shared, |backends| run_relief(shared, backends));
            crate::gpu_yield::emit_log(&format!("[gpu-yield] {report}"));
            shared.jobs.with(|store| {
                store.set_text(job_id, report.clone());
                store.set_progress(job_id, "relieved", 1.0)
            });
            return Ok(Vec::new());
        }
        let report = with_backends(shared, |backends| {
            run_yield(shared, job_id, backends, mb, free_mb, unload, &mut |stage| {
                progress_shared.jobs.with(|store| store.set_progress(&job, stage, 0.5))
            })
        })?;
        shared.jobs.with(|store| {
            store.set_text(job_id, report.clone());
            store.set_progress(job_id, "yielded", 1.0)
        });
        return Ok(Vec::new());
    }

    // A control-panel unload: retire the resident on this thread (its device
    // caches live here) and verify the memory came back.
    if params.control == Some(crate::backend::ModelControl::Unload) {
        if shared.jobs.with(|store| store.running_models_except(Some(job_id)).contains(&spec.id)) {
            return Err(AssetAiError::Busy);
        }
        let job = job_id.to_string();
        let progress_shared = shared.clone();
        with_backends(shared, |backends| {
            evict_resident(shared, backends, &spec.id, &mut |stage| {
                progress_shared.jobs.with(|store| store.set_progress(&job, stage, 0.5))
            })
        })?;
        if spec.backend == "llm" {
            crate::gpu_yield::clear_pending_hold();
            crate::gpu_yield::reset_relief_state();
        }
        if let Some(after) = residency::fresh_free_mb() {
            shared.gpu.note_fresh_free_mb(after);
        }
        shared.jobs.with(|store| store.set_progress(job_id, "unloaded", 1.0));
        return Ok(Vec::new());
    }

    // A Codex process owns no device or resident model and skips the registry.
    if is_codex_turn(&spec, &params) {
        let backend = create_backend(&spec)?.concurrent().ok_or_else(||
            AssetAiError::Backend("Codex backend did not supply an independent turn".into()))?;
        return execute_codex_turn(shared, job_id, &spec, &params, backend.as_ref(), &cancel, began);
    }

    // Backend construction is required only to select a backend-specific
    // artifact converter and MUST remain cheap. Resident model state belongs
    // exclusively to ensure_loaded below; pull_only never reaches it.
    with_backends(shared, |backends| -> Result<(), AssetAiError> {
        if !backends.contains_key(&spec.id) {
            backends.insert(spec.id.clone(), create_backend(&spec)?);
        }
        Ok(())
    })?;
    // Load (may download). Per-file byte progress is aggregated across the
    // registry file list into the model tracker, and mirrored into the job
    // as a "download" stage fraction.
    // Do not stamp "load 0%" here. Warm LLM jobs only verify a cache hit
    // and would otherwise flash a fake load/download on every chat turn.
    let mut per_file: HashMap<String, (u64, Option<u64>)> = HashMap::new();
    let progress_spec = spec.clone();
    let progress_shared = shared.clone();
    let progress_job = job_id.to_string();
    let mut download_progress = move |p: DownloadProgress| {
        per_file.insert(p.file.clone(), (p.done, p.total));
        let done: u64 = per_file.values().map(|(done, _)| *done).sum();
        let mut total = Some(0u64);
        for file in &progress_spec.files {
            let known = per_file
                .get(&file.path)
                .and_then(|(_, total)| *total)
                .or(file.size);
            match (known, &mut total) {
                (Some(bytes), Some(sum)) => *sum += bytes,
                _ => {
                    total = None;
                    break;
                }
            }
        }
        set_model_state(
            &progress_shared,
            &progress_spec.id,
            ModelTrack::Downloading {
                done,
                total,
                file: p.file.clone(),
            },
        );
        if let Some(total) = total {
            if total > 0 {
                progress_shared.jobs.with(|store| {
                    store.set_progress(&progress_job, "download", done as f64 / total as f64)
                });
            }
        }
    };
    let load_shared = shared.clone();
    let load_job = job_id.to_string();
    let mut load_progress = move |stage: &str, fraction: f64| {
        load_shared
            .jobs
            .with(|store| store.set_progress(&load_job, stage, fraction));
    };
    // Per-job downloader: the coordinator's peer sources/tickets (request
    // fields) plus operator-injected env sources ride into every download
    // this job performs; peers are tried before Hugging Face.
    let job_downloader = shared.downloader.clone().with_peer_plan(
        crate::peer::PeerPlan::for_job(
            &params.peer_sources,
            &params.peer_tickets,
            &crate::peer::roster_sources(
                &shared.peer.env_sources,
                &crate::discovery::start_listener()
                    .nodes()
                    .into_iter()
                    .map(|n| n.base_url)
                    .collect::<Vec<_>>(),
            ),
            &shared.node_key,
            shared.peer.secret.clone(),
        ),
    );
    // A chat turn with a picture needs the model's vision tower: when the registry fetches it on
    // demand and it isn't here yet, it comes in the background (peers first); this job runs
    // without it.
    if !params.chat_images.is_empty() {
        crate::backend::fetch_on_demand(&spec, "mmproj", &job_downloader, &shared.cache_dir);
    }
    let mut ctx = BackendCtx {
        spec: &spec,
        cache_dir: &shared.cache_dir,
        downloader: &job_downloader,
        download_progress: &mut download_progress,
        cancel: &cancel,
        progress: &mut load_progress,
    };
    // A long download must not lock speech out of a warm backend. Only
    // the LLM can have multiple lanes preparing the same resident.
    let mut prepare = |backend: &mut dyn ContentBackend| {
        (backend.prepare_artifacts(&mut ctx), backend.is_resident())
    };
    let (prepare, resident) = if spec.backend == "llm" {
        with_backends(shared, |backends| prepare(backends.get_mut(&spec.id).unwrap().as_mut()))
    } else {
        with_exclusive_backend(shared, &spec.id, prepare)
    };
    match prepare {
        Ok(()) => set_model_state(
            shared,
            &spec.id,
            if resident {
                ModelTrack::Loaded
            } else {
                ModelTrack::Ready
            },
        ),
        Err(e) => {
            if resident {
                // The weights in memory are untouched: this job fails, the
                // model stays Loaded. Marking it `error` took it out of every
                // client's routing (clients skip `error` rows), so no job ever
                // came to clear the state again.
                set_model_state(shared, &spec.id, ModelTrack::Loaded);
            } else if matches!(e, AssetAiError::Cancelled) {
                let state = if spec.files_present(&shared.cache_dir) {
                    ModelTrack::Ready
                } else {
                    ModelTrack::Absent
                };
                set_model_state(shared, &spec.id, state);
            } else {
                set_model_state(shared, &spec.id, ModelTrack::Error(e.to_string()));
            }
            return Err(e);
        }
    }
    cancel.check()?;

    let prepared = began.elapsed();
    // Pull jobs end at ready-on-disk. No worker/model load, GPU allocation or
    // subprocess warmup is allowed in this branch.
    if params.pull_only {
        shared
            .jobs
            .with(|store| store.set_progress(job_id, "pulled", 1.0));
        return Ok(Vec::new());
    }

    // All workers share device admission. Eviction skips running models
    // and checks fresh free memory before admitting the next load.
    cancel.check()?;
    admit_for_load(shared, &spec, job_id, &cancel)?;
    admit_host(shared, &spec, job_id, &cancel)?;
    cancel.check()?;
    let admitted = began.elapsed();
    let (mut loading, mut generating) = (Duration::ZERO, Duration::ZERO);
    shared
        .last_used
        .lock()
        .unwrap()
        .insert(spec.id.clone(), Instant::now());

    // Load + generate, with ONE evict-everything-and-retry on a classified
    // CUDA out-of-memory failure. Never a silent CPU/Python/other-node
    // fallback: the second failure is the job's explicit error.
    let mut oom_retried = false;
    // GPU memory the model takes, for the control panel: the free-memory
    // drop across a load from cold.
    let cold = with_backends(shared, |backends| {
        !backends.get(&spec.id).is_some_and(|backend| backend.is_resident())
    });
    let free_before_load = if cold { residency::fresh_free_mb() } else { None };
    // Host memory the model takes: its peak over the load and this first job.
    let mut host_window = if cold { crate::ram::PeakWindow::open() } else { None };
    let generated: Vec<crate::backend::ArtifactData> = loop {
        // Load under the registry lock. Each generation below runs outside it.
        let load_started = Instant::now();
        let model_mb_before = crate::control::model_mb(&spec.id);
        let (load_error, concurrent) = with_backends(shared, |backends| {
            let backend = backends.get_mut(&spec.id).unwrap();
            let error = match cancel.check().and_then(|()| backend.ensure_loaded(&mut ctx)) {
                Ok(()) => {
                    let resident = backend.is_resident();
                    set_model_state(
                        shared,
                        &spec.id,
                        if resident {
                            ModelTrack::Loaded
                        } else {
                            ModelTrack::Ready
                        },
                    );
                    None
                }
                Err(e) => {
                    // Another chat lane may still own this same resident.
                    // Activity cancellation retires it only after ALL lanes
                    // unwind, including cancellation while waiting to load.
                    if cancel.is_cancelled() || matches!(e, AssetAiError::Cancelled) {
                        Some(AssetAiError::Cancelled)
                    } else {
                        let _ = unload_backend(&spec.id, backend.as_mut());
                        Some(e)
                    }
                }
            };
            let concurrent = if error.is_none() { backend.concurrent() } else { None };
            (error, concurrent)
        });
        loading += load_started.elapsed();
        if let Some(error) = load_error {
            // The model is not broken: it stays eligible here and loads when there is room.
            if let Some(refused) = host_floor_refusal(&spec, job_id, &error) {
                set_model_state(shared, &spec.id, ModelTrack::Ready);
                return Err(refused);
            }
            if !oom_retried
                && residency::error_is_oom(&error)
                && residency::fresh_free_mb().is_some()
            {
                oom_retried = true;
                with_backends(shared, |backends| {
                    oom_evict_all_others(shared, backends, &spec.id, job_id, &error)
                })?;
                // What the evictions returned is not the model's: measure from here.
                if host_window.is_some() {
                    host_window = crate::ram::PeakWindow::open();
                }
                continue;
            }
            // Cancellation can precede load on one concurrent lane while
            // another still owns the resident. Preserve its truthful state
            // until the coordinated retirement sweep actually unloads it.
            // A load the GPU budget refused (the UI keeps its reserve) is not
            // a broken model: it stays on disk, eligible, and loads when there
            // is room. Marking it `error` made every client wait it out.
            if crate::gpu_yield::is_ui_priority_refusal(&error) {
                set_model_state(shared, &spec.id, ModelTrack::Ready);
            } else if !matches!(error, AssetAiError::Cancelled) {
                set_model_state(shared, &spec.id, ModelTrack::Error(error.to_string()));
            }
            return Err(error);
        }

        if free_before_load.is_some() || params.control == Some(crate::backend::ModelControl::Load)
            || crate::control::model_mb(&spec.id) != model_mb_before {
            if let Some(after) = residency::fresh_free_mb() {
                shared.gpu.note_fresh_free_mb(after);
                if let (Some(before), None) = (free_before_load, crate::control::model_mb(&spec.id)) {
                    crate::control::set_model_mb(&spec.id, Some(before.saturating_sub(after)));
                }
            }
        }
        // A cancel raised while the model was loading unwinds before generation.
        cancel.check()?;
        if params.control == Some(crate::backend::ModelControl::Load) {
            note_host_peak(&spec.id, host_window.take());
            shared.jobs.with(|store| store.set_progress(job_id, "loaded", 1.0));
            return Ok(Vec::new());
        }

        let gen_started = Instant::now();
        let gen_result = {
            let gen_shared = shared.clone();
            let gen_job = job_id.to_string();
            let mut progress_sink = move |stage: &str, progress: f64| {
                gen_shared
                    .jobs
                    .with(|store| store.set_progress(&gen_job, stage, progress));
            };
            // Streaming text lands as partial_text while the job runs, so
            // chat pollers see the reply grow instead of one burst at done.
            let text_shared = shared.clone();
            let text_job = job_id.to_string();
            let mut text_sink = move |text: &str| {
                let text = text.to_string();
                text_shared
                    .jobs
                    .with(|store| store.set_partial_text(&text_job, text));
            };
            // Chat serving facts land on the job as they become known, so a
            // poller sees warmth and the think phase while the turn is still
            // running rather than after it.
            let serving_shared = shared.clone();
            let serving_job = job_id.to_string();
            let mut serving_sink = move |update: crate::backend::ServingUpdate| {
                serving_shared.jobs.with(|store| {
                    store.update_serving(&serving_job, |serving| update.apply(serving));
                });
            };
            cancel.yield_if_preempted()?;
            match &concurrent {
                Some(handle) => {
                    let _voice = speech_gate.as_ref().map(|gate| shared.pacing.speech_burst(gate));
                    handle.generate_streamed(&params, &mut progress_sink, &mut text_sink, &mut serving_sink, &cancel)
                }
                None => with_exclusive_backend(shared, &spec.id, |backend| {
                    cancel.check()?;
                    // A streaming job publishes each finished piece (a speech clause)
                    // as a partial artifact the moment it exists.
                    if params.stream {
                        let chunk_shared = shared.clone();
                        let chunk_job = job_id.to_string();
                        let mut index = 0usize;
                        backend.set_chunk_sink(Some(Box::new(move |piece: crate::backend::ArtifactData| {
                            if let Ok(reference) = persist_partial_artifact(&chunk_shared, &chunk_job, index, piece, keep) {
                                chunk_shared.jobs.with(|store| store.push_partial_artifact(&chunk_job, reference));
                            }
                            index += 1;
                        })));
                    }
                    // Hold priority only for the burst, outside the backend
                    // registry, memory admission and artifact storage.
                    let _voice = speech_gate.as_ref().map(|gate| shared.pacing.speech_burst(gate));
                    let result = backend.generate_streamed_serving(
                        &params,
                        &mut progress_sink,
                        &mut text_sink,
                        &mut serving_sink,
                        &cancel,
                    );
                    backend.set_chunk_sink(None);
                    result
                }),
            }
        };
        // The turn's handle on the model's session thread goes now: an unload
        // below (a generation error, a cancel) waits for that thread to end,
        // and a handle still held here kept it alive -- the job worker then
        // waited on itself, holding the backends, and the hub answered nothing
        // more (a chat during a yield).
        drop(concurrent);
        generating += gen_started.elapsed();
        match gen_result {
            Ok(artifacts) => {
                let cancelled = cancel.check();
                let resident = with_backends(shared, |backends| {
                    let backend = backends.get_mut(&spec.id).unwrap();
                    if let Err(error) = &cancelled {
                        if !backend.resident_is_healthy_after_error(error) {
                            let _ = unload_backend(&spec.id, backend.as_mut());
                        }
                    }
                    backend.is_resident()
                });
                set_model_state(
                    shared,
                    &spec.id,
                    if resident {
                        ModelTrack::Loaded
                    } else {
                        ModelTrack::Ready
                    },
                );
                cancelled?;
                break artifacts;
            }
            Err(error) => {
                // A read stopped at the host-memory floor: what the model holds goes too.
                let refused = host_floor_refusal(&spec, job_id, &error);
                with_backends(shared, |backends| {
                    let backend = backends.get_mut(&spec.id).unwrap();
                    if refused.is_some() || !backend.resident_is_healthy_after_error(&error) {
                        let _ = unload_backend(&spec.id, backend.as_mut());
                    }
                });
                if let Some(refused) = refused {
                    set_model_state(shared, &spec.id, ModelTrack::Ready);
                    return Err(refused);
                }
                if !oom_retried
                    && !matches!(error, AssetAiError::Cancelled)
                    && residency::error_is_oom(&error)
                    && residency::fresh_free_mb().is_some()
                {
                    oom_retried = true;
                    with_backends(shared, |backends| {
                        oom_evict_all_others(shared, backends, &spec.id, job_id, &error)
                    })?;
                    // What the evictions returned is not the model's: measure from here.
                    if host_window.is_some() {
                        host_window = crate::ram::PeakWindow::open();
                    }
                    continue;
                }
                let resident = with_backends(shared, |backends| {
                    backends.get_mut(&spec.id).unwrap().is_resident()
                });
                // A failed GENERATION is the job's error, not the model's: a
                // backend that retired itself is simply not loaded (Ready) and
                // the next job loads it again. `Error` stays for loads that
                // fail -- clients treat it as "not eligible", and a model left
                // there by one bad request refused every later chat.
                let state = if resident { ModelTrack::Loaded } else { ModelTrack::Ready };
                set_model_state(shared, &spec.id, state);
                return Err(error);
            }
        }
    };
    let generated_at = began.elapsed();
    note_host_peak(&spec.id, host_window.take());
    // Some backends put their weights on the device at their first job, not
    // at load: measure again once that job is done, keep the larger figure.
    if let Some((before, after)) = free_before_load.and_then(|before| Some((before, residency::fresh_free_mb()?))) {
        shared.gpu.note_fresh_free_mb(after);
        if spec.backend != "llm" {
            let at_load = crate::control::model_mb(&spec.id).unwrap_or(0);
            let holds = with_backends(shared, |b| b.get(&spec.id).map_or(true, |b| b.holds_gpu_between_jobs()));
            // (a per-job backend's first job also creates the process's CUDA
            // context, which is not the model's)
            let mb = if holds { at_load.max(before.saturating_sub(after)) } else { 0 };
            crate::control::set_model_mb(&spec.id, Some(mb));
        }
    }
    shared
        .last_used
        .lock()
        .unwrap()
        .insert(spec.id.clone(), Instant::now());

    let refs = persist_generated(shared, job_id, generated, keep)?;
    log_job_times(shared, job_id, &spec.id, began.elapsed(), JobTimes {
        prepare: prepared, admit: admitted.saturating_sub(prepared), load: loading,
        generate: generating, store: began.elapsed().saturating_sub(generated_at),
    });
    Ok(refs)
}

struct JobTimes {
    prepare: Duration,
    admit: Duration,
    load: Duration,
    generate: Duration,
    store: Duration,
}

fn log_job_times(shared: &ServiceShared, job_id: &str, model: &str, total: Duration, times: JobTimes) {
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let caller = match crate::control::job_meta(job_id) {
        Some(meta) => match meta.app {
            Some(app) => format!("{} (app {app})", meta.client),
            None => meta.client,
        },
        None => "?".to_string(),
    };
    eprintln!(
        "[job] {job_id} {} for {caller}: queued {} ms, prepare {:.0} ms, admit {:.0} ms, load {:.0} ms, generate {:.0} ms, store {:.0} ms; {:.0} ms",
        model,
        shared.jobs.with(|store| store.waited_ms(job_id)).map_or("?".to_string(), |w| w.to_string()),
        ms(times.prepare),
        ms(times.admit),
        ms(times.load),
        ms(times.generate),
        ms(times.store),
        ms(total),
    );
}

fn execute_codex_turn(
    shared: &Arc<ServiceShared>, job_id: &str, spec: &ModelSpec, params: &GenerateParams,
    backend: &dyn crate::backend::ConcurrentBackend, cancel: &crate::backend::CancelToken, began: Instant,
) -> Result<Vec<ArtifactRefJson>, AssetAiError> {
    let prepared = began.elapsed();
    admit_host(shared, spec, job_id, cancel)?;
    cancel.check()?;
    let admitted = began.elapsed();
    set_model_state(shared, &spec.id, ModelTrack::Ready);
    let result = backend.generate_streamed(params,
        &mut |stage, fraction| shared.jobs.with(|store| store.set_progress(job_id, stage, fraction)),
        &mut |text| shared.jobs.with(|store| store.set_partial_text(job_id, text.to_string())),
        &mut |update| shared.jobs.with(|store| store.update_serving(job_id, |serving| update.apply(serving))),
        cancel)?;
    cancel.check()?;
    let generated = began.elapsed();
    shared.last_used.lock().unwrap().insert(spec.id.clone(), Instant::now());
    let refs = persist_generated(shared, job_id, result, Keep::new(spec.domain, params.memory_only))?;
    let total = began.elapsed();
    log_job_times(shared, job_id, &spec.id, total, JobTimes {
        prepare: prepared, admit: admitted - prepared, load: Duration::ZERO,
        generate: generated - admitted, store: total - generated,
    });
    Ok(refs)
}

fn persist_generated(shared: &Arc<ServiceShared>, job_id: &str, generated: Vec<crate::backend::ArtifactData>, keep: Keep)
    -> Result<Vec<ArtifactRefJson>, AssetAiError> {
    // Persist artifacts and hand out ids: files, or for a memory-only job
    // bytes in this map alone.
    let dir = shared.cache_dir.join("artifacts").join(job_id);
    if !keep.memory_only {
        fs::create_dir_all(&dir)
            .map_err(|e| AssetAiError::Io(format!("artifact dir {}: {e}", dir.display())))?;
    }
    let mut refs = Vec::new();
    if let Some(first) = generated.first() {
        if first.content_type.starts_with("text/plain") {
            if let Ok(text) = std::str::from_utf8(&first.bytes) {
                if !text.is_empty() {
                    shared.jobs.with(|store| {
                        // `partial_text` catches up to the final answer for a
                        // client that was streaming it; `text` is the answer
                        // itself, which is what a caller polling for a result
                        // reads (see JobStatusJson::text).
                        store.set_partial_text(job_id, text.to_string());
                        store.set_text(job_id, text.to_string());
                    });
                }
            }
        }
    }
    for (index, artifact) in generated.into_iter().enumerate() {
        let artifact_id = format!("{job_id}-{index}");
        let path = dir.join(format!("{index}.{}", artifact.ext));
        // Hash BEFORE the bytes leave this process: the digest in the job
        // status / artifact header is the handoff contract fetchers verify.
        let sha256 = crate::sha256::sha256_hex(&artifact.bytes);
        let byte_len = artifact.bytes.len() as u64;
        let (path, bytes) = if keep.memory_only {
            (PathBuf::new(), Some(Arc::<[u8]>::from(artifact.bytes)))
        } else {
            fs::write(&path, &artifact.bytes)
                .map_err(|e| AssetAiError::Io(format!("artifact write {}: {e}", path.display())))?;
            (path, None)
        };
        shared.artifacts.lock().unwrap().insert(
            artifact_id.clone(),
            ArtifactMeta {
                path,
                bytes,
                content_type: artifact.content_type.to_string(),
                sha256: sha256.clone(),
                byte_len,
                local_only: keep.local_only,
            },
        );
        refs.push(ArtifactRefJson {
            id: artifact_id.clone(),
            url: format!("/artifact/{artifact_id}"),
            content_type: artifact.content_type.to_string(),
            sha256: Some(sha256),
            byte_len: Some(byte_len),
        });
    }
    Ok(refs)
}

/// Store one streamed piece next to the final artifacts (`<job>-p<index>`).
fn persist_partial_artifact(
    shared: &Arc<ServiceShared>,
    job_id: &str,
    index: usize,
    artifact: crate::backend::ArtifactData,
    keep: Keep,
) -> Result<ArtifactRefJson, AssetAiError> {
    store_artifact(shared, job_id, &format!("p{index}"), artifact.content_type, artifact.ext, artifact.bytes, keep)
}

/// One artifact of job `job_id`, as `<job>-<name>`: the file `<name>.<ext>` in the job's
/// artifact folder, or for a memory-only job its bytes in the map alone.
fn store_artifact(
    shared: &Arc<ServiceShared>,
    job_id: &str,
    name: &str,
    content_type: &str,
    ext: &str,
    bytes: Vec<u8>,
    keep: Keep,
) -> Result<ArtifactRefJson, AssetAiError> {
    let artifact_id = format!("{job_id}-{name}");
    let sha256 = crate::sha256::sha256_hex(&bytes);
    let byte_len = bytes.len() as u64;
    let content_type = content_type.to_string();
    let (path, bytes) = if keep.memory_only {
        (PathBuf::new(), Some(Arc::<[u8]>::from(bytes)))
    } else {
        let dir = shared.cache_dir.join("artifacts").join(job_id);
        fs::create_dir_all(&dir).map_err(|e| AssetAiError::Io(format!("artifact dir {}: {e}", dir.display())))?;
        let path = dir.join(format!("{name}.{ext}"));
        fs::write(&path, &bytes).map_err(|e| AssetAiError::Io(format!("artifact write {}: {e}", path.display())))?;
        (path, None)
    };
    shared.artifacts.lock().unwrap().insert(
        artifact_id.clone(),
        ArtifactMeta { path, bytes, content_type: content_type.clone(), sha256: sha256.clone(), byte_len, local_only: keep.local_only },
    );
    Ok(ArtifactRefJson {
        id: artifact_id.clone(),
        url: format!("/artifact/{artifact_id}"),
        content_type,
        sha256: Some(sha256),
        byte_len: Some(byte_len),
    })
}

/// Runs a live session job: same download/admit/load prefix as
/// [`execute_job`] (model files may need a first pull, VRAM admission and
/// LRU eviction apply identically — a live session competes for the box's
/// single GPU slot exactly like an ordinary job), then hands the loaded
/// backend to `crate::realtime::run_live` instead of `generate` and loops
/// there until the session stops. Never persists artifacts (a live session
/// has none).
///
/// The `RealtimeSession` itself is looked up here, NOT constructed —
/// `route_realtime_post` already created and registered it synchronously
/// with the `POST /realtime` response, so a client racing ahead of this
/// worker (opening the websocket, sending control updates, while the job
/// still sits queued) is never refused. Every exit path below (admission
/// failure, load failure, a cancel raised before/while running, or a clean
/// stop) funnels through one teardown: broadcast `stopped`/`error`, close
/// every connected socket, remove the session from `shared.realtime_
/// sessions` (freeing the box's live slot for the next `POST /realtime`),
/// then fix up model residency state exactly like `execute_job` does.
fn execute_live_job(
    shared: &Arc<ServiceShared>,
    job_id: &str,
) -> Result<Vec<ArtifactRefJson>, AssetAiError> {
    let params = match shared.jobs.with(|store| store.take_params(job_id)) {
        Some(JobParams::Live(params)) => params,
        Some(JobParams::Generate(_)) => {
            return Err(AssetAiError::Backend(format!(
                "job {job_id} is an ordinary generate job, not a live session"
            )))
        }
        #[cfg(feature = "stt")]
        Some(JobParams::Stt { .. }) => {
            return Err(AssetAiError::Backend(format!("job {job_id} is an STT stream, not a live session")))
        }
        None => return Err(AssetAiError::Backend(format!("job {job_id} has no params"))),
    };
    let spec = shared
        .registry
        .find(&params.model)
        .ok_or_else(|| AssetAiError::UnknownModel(params.model.clone()))?
        .clone();

    // Missing here means the queued job was already cancelled — route_post's
    // cancel handler already ran this exact teardown directly since this
    // function never got a chance to. Nothing left to run or clean up.
    let Some(session) = shared.realtime_sessions.lock().unwrap().get(job_id).cloned() else {
        return Err(AssetAiError::Cancelled);
    };

    let cancel = shared
        .jobs
        .with(|store| store.cancel_token(job_id))
        .unwrap_or_default();

    let result: Result<(), AssetAiError> = (|| {
        admit_host(shared, &spec, job_id, &cancel)?;
        model_availability(&spec, &shared.gpu.get(), shared.residency.reserve_mb)
            .map_err(|reason| AssetAiError::Unavailable(format!("model {}: {reason}", spec.id)))?;
        crate::disk_space::check_model(&spec, &shared.cache_dir)?;
        cancel.check()?;

        let mut backends = shared.backends.lock().unwrap();
        if !backends.contains_key(&spec.id) {
            backends.insert(spec.id.clone(), create_backend(&spec)?);
        }
        if !backends.get(&spec.id).unwrap().live_supported() {
            return Err(AssetAiError::Unavailable(format!(
                "model {} has no live/realtime mode",
                spec.id
            )));
        }

        // Download/verify/convert + load progress — identical plumbing to
        // execute_job's (see there for the per-field byte aggregation
        // comment).
        let mut per_file: HashMap<String, (u64, Option<u64>)> = HashMap::new();
        let progress_spec = spec.clone();
        let progress_shared = shared.clone();
        let progress_job = job_id.to_string();
        let mut download_progress = move |p: DownloadProgress| {
            per_file.insert(p.file.clone(), (p.done, p.total));
            let done: u64 = per_file.values().map(|(done, _)| *done).sum();
            let mut total = Some(0u64);
            for file in &progress_spec.files {
                let known = per_file
                    .get(&file.path)
                    .and_then(|(_, total)| *total)
                    .or(file.size);
                match (known, &mut total) {
                    (Some(bytes), Some(sum)) => *sum += bytes,
                    _ => {
                        total = None;
                        break;
                    }
                }
            }
            set_model_state(
                &progress_shared,
                &progress_spec.id,
                ModelTrack::Downloading {
                    done,
                    total,
                    file: p.file.clone(),
                },
            );
            if let Some(total) = total {
                if total > 0 {
                    progress_shared.jobs.with(|store| {
                        store.set_progress(&progress_job, "download", done as f64 / total as f64)
                    });
                }
            }
        };
        let load_shared = shared.clone();
        let load_job = job_id.to_string();
        let mut load_progress = move |stage: &str, fraction: f64| {
            load_shared
                .jobs
                .with(|store| store.set_progress(&load_job, stage, fraction));
        };
        // A live session does not ride the request-level peer_sources/
        // tickets a one-shot GenerateParams carries — only operator-injected
        // env sources apply here.
        let job_downloader = shared.downloader.clone().with_peer_plan(crate::peer::PeerPlan::for_job(
            &[],
            &[],
            &shared.peer.env_sources,
            &shared.node_key,
            shared.peer.secret.clone(),
        ));
        let mut ctx = BackendCtx {
            spec: &spec,
            cache_dir: &shared.cache_dir,
            downloader: &job_downloader,
            download_progress: &mut download_progress,
            cancel: &cancel,
            progress: &mut load_progress,
        };
        drop(backends);
        with_exclusive_backend(shared, &spec.id, |backend| backend.prepare_artifacts(&mut ctx))?;
        cancel.check()?;

        admit_for_load(shared, &spec, job_id, &cancel)?;
        cancel.check()?;
        shared.last_used.lock().unwrap().insert(spec.id.clone(), Instant::now());

        let mut backends = shared.backends.lock().unwrap();
        let mut oom_retried = false;
        loop {
            let load_error = {
                let backend = backends.get_mut(&spec.id).unwrap();
                match cancel.check().and_then(|()| backend.ensure_loaded(&mut ctx)) {
                    Ok(()) => {
                        let resident = backend.is_resident();
                        set_model_state(
                            shared,
                            &spec.id,
                            if resident { ModelTrack::Loaded } else { ModelTrack::Ready },
                        );
                        None
                    }
                    Err(e) => {
                        if cancel.is_cancelled() || matches!(e, AssetAiError::Cancelled) {
                            Some(AssetAiError::Cancelled)
                        } else {
                            let _ = unload_backend(&spec.id, backend.as_mut());
                            Some(e)
                        }
                    }
                }
            };
            let Some(error) = load_error else { break };
            if !oom_retried && residency::error_is_oom(&error) && residency::fresh_free_mb().is_some() {
                oom_retried = true;
                oom_evict_all_others(shared, &mut backends, &spec.id, job_id, &error)?;
                continue;
            }
            set_model_state(
                shared,
                &spec.id,
                if matches!(error, AssetAiError::Cancelled) {
                    ModelTrack::Ready
                } else {
                    ModelTrack::Error(error.to_string())
                },
            );
            return Err(error);
        }
        cancel.check()?;
        shared.last_used.lock().unwrap().insert(spec.id.clone(), Instant::now());

        shared
            .jobs
            .with(|store| store.set_live_progress(job_id, "live", 0, 0, 0.0));
        let progress_shared = shared.clone();
        let progress_job = job_id.to_string();
        let mut progress_sink = move |stage: &str, frames_in: u64, frames_out: u64, fps: f64| {
            progress_shared
                .jobs
                .with(|store| store.set_live_progress(&progress_job, stage, frames_in, frames_out, fps));
        };
        drop(backends);
        cancel.yield_if_preempted()?;
        // A live loop runs the same phases frame after frame on this thread:
        // their GPU working memory stays between them for the session and is
        // freed when it ends (said in the log), rather than freed and taken
        // again each frame. It goes sooner when the UI asks for memory or an
        // allocation runs short (`gpu_pool_give_back`).
        #[cfg(feature = "ai-common")]
        let _keep = makepad_ai_common::backend::gpu_pool_keep();
        with_exclusive_backend(shared, &spec.id, |backend| {
            crate::realtime::run_live(&session, backend, &cancel, &mut progress_sink)
        })
    })();

    // Tell every connected client why the session ended, then close their
    // sockets from the server side and forget the session (before touching
    // residency, so a slow eviction below can never delay that
    // notification). One lock covers the end and the close, so a client
    // connecting meanwhile gets the same end at once.
    let terminal = match &result {
        Ok(()) => vec![crate::realtime_wire::encode_stopped_message("stopped").into_bytes()],
        Err(AssetAiError::Cancelled) => vec![crate::realtime_wire::encode_stopped_message("cancelled").into_bytes()],
        Err(e) => vec![
            crate::realtime_wire::encode_error_message(&e.to_string()).into_bytes(),
            crate::realtime_wire::encode_stopped_message("error").into_bytes(),
        ],
    };
    session.finish_and_close(terminal);
    shared.realtime_sessions.lock().unwrap().remove(job_id);

    let mut backends = shared.backends.lock().unwrap();
    if let Some(backend) = backends.get_mut(&spec.id) {
        if let Err(error) = &result {
            if !backend.resident_is_healthy_after_error(error) {
                let _ = unload_backend(&spec.id, backend.as_mut());
            }
        }
        set_model_state(
            shared,
            &spec.id,
            if backend.is_resident() { ModelTrack::Loaded } else { ModelTrack::Ready },
        );
    }

    result.map(|()| Vec::new())
}

/// A model whose files the prefetcher completed is Ready (not Absent) from now on.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn note_model_files_present(shared: &Arc<ServiceShared>, model_id: &str) {
    let absent = matches!(shared.models.lock().unwrap().get(model_id), Some(ModelTrack::Absent));
    if absent {
        set_model_state(shared, model_id, ModelTrack::Ready);
    }
}

fn set_model_state(shared: &Arc<ServiceShared>, model_id: &str, state: ModelTrack) {
    let loaded = matches!(state, ModelTrack::Loaded);
    shared
        .models
        .lock()
        .unwrap()
        .insert(model_id.to_string(), state);
    if !loaded {
        crate::control::set_model_mb(model_id, None);
    }
    reconcile_machine_claim(shared, model_id, loaded);
    crate::control::changed();
}

/// Keep the machine residency election (aicore §3) in step with residency:
/// a load acquires the model's advisory claim and publishes this service's
/// port so co-located apps route here instead of double-loading; an unload
/// drops the guard and reopens the election. Losing the election is only
/// logged — this process already carries the weights, and duplicate RAM is
/// the documented soft failure, never a refusal.
fn reconcile_machine_claim(shared: &Arc<ServiceShared>, model_id: &str, loaded: bool) {
    // Unit tests drive set_model_state constantly and must never write the
    // developer's real ~/.makepad/run; the election has its own tests.
    if cfg!(test) {
        return;
    }
    let key = machine_claim_key(&shared.registry, model_id);
    let mut claims = shared.residency_claims.lock().unwrap();
    if loaded {
        if claims.contains_key(&key) {
            return;
        }
        match crate::machine::claim(&key) {
            Ok(crate::machine::Claim::Won(mut guard)) => {
                let _ = guard.publish(crate::machine::ResidencyState::Ready {
                    port: shared.port,
                });
                claims.insert(key, guard);
            }
            Ok(_) => eprintln!(
                "[residency] {key}: another process already hosts this model on                  the machine (duplicate residency, continuing)"
            ),
            Err(e) => eprintln!("[residency] {key}: claim failed: {e}"),
        }
    } else {
        claims.remove(&key);
    }
}

/// The machine-wide election key for a model: the lowercase basename of its
/// primary (largest) weights file when the registry knows one, else the model
/// id. Apps loading a bare GGUF claim the same basename, so one file on disk
/// is one election regardless of which side names it.
pub(crate) fn machine_claim_key(registry: &Registry, model_id: &str) -> String {
    if let Some(spec) = registry.find(model_id) {
        if let Some(file) = spec.files.iter().max_by_key(|f| f.size.unwrap_or(0)) {
            if let Some(base) = file.cache_as.rsplit('/').next() {
                if !base.is_empty() {
                    return base.to_ascii_lowercase();
                }
            }
        }
    }
    model_id.to_ascii_lowercase()
}

/// Truthful other residents, least-recently-used first (never-used sorts
/// oldest; id order breaks ties for determinism).
fn resident_others_lru(
    shared: &Arc<ServiceShared>,
    backends: &HashMap<String, Box<dyn ContentBackend>>,
    keep: &str,
) -> Vec<String> {
    // A model with a job running on it is never a candidate. With one
    // admission class this was true for free: the only running job was the one
    // asking to load. With two classes a heavy job can admit itself while a
    // chat turn is mid-reply, and evicting under it tears down the session the
    // turn is talking to — the turn then fails with "llm worker dropped the
    // reply", which names neither the eviction nor the job that caused it.
    let busy = shared.jobs.with(|store| store.running_models());
    let last_used = shared.last_used.lock().unwrap();
    let mut out: Vec<(String, Option<Instant>)> = backends
        .iter()
        .filter(|(model_id, backend)| {
            model_id.as_str() != keep
                && backend.is_resident()
                && !voice_pinned(shared, model_id)
                && !busy.iter().any(|running| running == *model_id)
        })
        .map(|(model_id, _)| (model_id.clone(), last_used.get(model_id).copied()))
        .collect();
    out.sort_by(|a, b| match (a.1, b.1) {
        (None, None) => a.0.cmp(&b.0),
        (None, Some(_)) => std::cmp::Ordering::Less,
        (Some(_), None) => std::cmp::Ordering::Greater,
        (Some(x), Some(y)) => x.cmp(&y).then_with(|| a.0.cmp(&b.0)),
    });
    out.into_iter().map(|(model_id, _)| model_id).collect()
}

/// Workers transfer exclusive models under this same registry lock, so
/// an empty map alone does not mean we can flush the device caches.
fn any_backend_resident(shared: &ServiceShared, backends: &HashMap<String, Box<dyn ContentBackend>>) -> bool {
    shared.exclusive_backends.load(std::sync::atomic::Ordering::Relaxed) != 0
        || backends.values().any(|backend| backend.is_resident())
}

fn refresh_usable_vram_if_idle(
    shared: &Arc<ServiceShared>,
    backends: &HashMap<String, Box<dyn ContentBackend>>,
) {
    if !any_backend_resident(shared, backends)
        && shared.jobs.with(|store| store.running_models().is_empty())
    {
        shared.vram_usable.refresh();
    }
}

/// Release cached CUDA allocations on the worker that owns them, bracketed by
/// uncached NVML samples. An empty-card ceiling is published only from the
/// post-trim sample.
fn trim_worker_thread_cached_pool(
    shared: &Arc<ServiceShared>,
    backends: &HashMap<String, Box<dyn ContentBackend>>,
    progress: &mut dyn FnMut(&str),
) -> residency::CachedPoolTrim {
    let trimmed = residency::trim_cached_pool_with(crate::gpu::query_gpu, || {
        release_worker_thread_device_caches(progress);
    });
    if !any_backend_resident(shared, backends) {
        shared.vram_usable.refresh_from_gpu(&trimmed.after_gpu);
    }
    trimmed
}

/// Unloads one resident and VERIFIES the freed VRAM became visible through
/// fresh NVML reads before returning (serialized teardown — "do not assume
/// VRAM magically unloads"). Model state goes Ready on success; an unload
/// failure surfaces as the explicit `/models` error.
fn evict_resident(
    shared: &Arc<ServiceShared>,
    backends: &mut HashMap<String, Box<dyn ContentBackend>>,
    model_id: &str,
    progress: &mut dyn FnMut(&str),
) -> Result<Option<residency::CachedPoolTrim>, AssetAiError> {
    // What the model holds now, as measured after its load and first job;
    // the registry's peak only when it was never measured. A backend that
    // gives its device weights back after every job (Kokoro) holds nothing:
    // its 512 MB peak made each retire wait 15 s for memory it no longer held,
    // and cry 'freed nothing'.
    let between_jobs = backends.get(model_id).map_or(true, |b| b.holds_gpu_between_jobs());
    let est_mb = if !between_jobs {
        0
    } else {
        crate::control::model_mb(model_id).unwrap_or_else(|| {
            shared.registry.find(model_id).map(residency::estimated_peak_mb).unwrap_or(0)
        })
    };
    let before = residency::fresh_free_mb();
    progress(&format!("evict {model_id}"));
    // Unload whenever the backend EXISTS, not only when it admits residency.
    //
    // `is_resident()` is a self-report, and several backends under-report it:
    // one returns a hard-coded `false` while holding a full working set, others
    // never override it at all. Gating the unload on that self-report made
    // those models unreachable by every eviction path there is — the retire
    // said "done", the accounting said `models_loaded: []`, and the card stayed
    // 43 GB down. A backend that genuinely holds nothing gets a cheap no-op;
    // one that lied gets unloaded. Only the honest case was ever being served
    // by the old gate.
    match backends.get_mut(model_id) {
        Some(backend) => {
            unload_backend(model_id, backend.as_mut()).map_err(|error| {
                set_model_state(shared, model_id, ModelTrack::Error(error.to_string()));
                AssetAiError::Backend(format!(
                    "cannot unload resident model {model_id}: {error}"
                ))
            })?;
        }
        None => return Ok(None),
    }
    set_model_state(shared, model_id, ModelTrack::Ready);
    // A backend's `unload()` can only reach what it owns. The device memory it
    // actually ran on lives in THIS THREAD's weight cache and tensor pool
    // (`gpu_weight_cache_ensure` keys, the idle block pool), which no Drop
    // impl on a backend struct can see. So once nothing at all is resident,
    // release those too: with no live model there is nothing a cache flush can
    // invalidate, and re-uploading on the next miss is exactly what the cache
    // is designed for. This is the step whose absence left the card full while
    // the service reported it empty.
    let pool_trim = (!any_backend_resident(shared, backends))
        .then(|| trim_worker_thread_cached_pool(shared, backends, progress));
    if let (Some(before), true) = (before, est_mb > 0) {
        // Expect at least a quarter of the estimate back (estimates are
        // peaks; steady-resident footprints are smaller), capped under the
        // card total so an idle-worker eviction cannot wait on an
        // impossible target.
        let mut target = before.saturating_add((est_mb / 4).max(256));
        if let Some(total) = crate::gpu::query_gpu().vram_total_mb {
            target = target.min(total.saturating_sub(512));
        }
        if target > before {
            if let Some(seen) =
                residency::wait_free_settled(target, residency::EVICT_VERIFY_TIMEOUT, residency::ADMIT_PLATEAU)
            {
                if seen < target {
                    progress(&format!(
                        "evict {model_id}: freed VRAM not fully visible yet (free {seen} MB)"
                    ));
                }
            }
        }
    }
    // Say what the retire actually recovered, AFTER the visibility wait above.
    // A teardown is asynchronous — the LLM's arena is freed on the session's
    // own thread as it unwinds — so a reading taken the instant `unload()`
    // returns says `+0 MB` for a retire that is about to hand back 57 GB. Read
    // it once the driver has had its window, or the diagnostic cries wolf on
    // every eviction and stops meaning anything.
    if let (Some(before), Some(after)) = (before, residency::fresh_free_mb()) {
        let freed = after.saturating_sub(before);
        progress(&format!(
            "evict {model_id}: vram free {before} -> {after} MB (+{freed} MB, estimate {est_mb} MB)"
        ));
        // The empty-card ceiling was sampled by the pool trim above, which
        // ran before the asynchronous teardown handed the arena back: that
        // sample can be the PRE-eviction free space. Republish it from this
        // post-wait reading when nothing is resident, or the node keeps
        // advertising a card that "can free 2 GB" until its next restart and
        // lists a model it is running as too small.
        if !any_backend_resident(shared, backends) {
            shared.vram_usable.refresh();
        }
        // A retire that frees almost nothing is the failure this whole path
        // exists to prevent, and it used to leave no trace at all.
        if est_mb > 0 && freed * 4 < est_mb {
            eprintln!(
                "[asset-ai] RETIRE FREED ALMOST NOTHING: {model_id} released {freed} MB against \
                 an estimated {est_mb} MB footprint (vram free {before} -> {after} MB). The \
                 backend's unload path is not reaching its device allocations."
            );
        }
    }
    // The driver may publish more of the release during the verification
    // window above. This remains post-trim, so it is safe to raise the public
    // empty-card ceiling to the final sample.
    if pool_trim.is_some() {
        refresh_usable_vram_if_idle(shared, backends);
    }
    Ok(pool_trim)
}

/// Releases device memory cached on THIS worker thread outside any
/// backend's resident accounting: heavy pipelines that do not (yet)
/// implement `unload` (h3, sfx) leave ensure-style weight-cache namespaces
/// plus idle pool blocks behind after a job. Evicting them is always safe —
/// `gpu_weight_cache_ensure` re-uploads on the next miss — and is surfaced
/// in the job stage log, never silent. The flux cache lives on the flux
/// worker thread and is released by `FluxBackend::unload` instead. No-op on
/// builds without a GPU pipeline surface.
#[allow(unused_variables, unused_mut)]
fn release_worker_thread_device_caches(progress: &mut dyn FnMut(&str)) -> usize {
    let mut released_bytes = 0usize;
    #[cfg(feature = "ai-common")]
    {
        match makepad_ai_common::backend::gpu_weight_cache_evict_all_if_loaded() {
            Ok(count) => progress(&format!(
                "vram-release: evicted {count} cached weight buffers on the service worker thread"
            )),
            Err(error) => progress(&format!("vram-release: weight cache evict failed: {error}")),
        }
        match makepad_ai_common::backend::gpu_release_cached() {
            Ok(bytes) => {
                released_bytes = bytes;
                progress(&format!(
                    "vram-release: allocator released {} MB of cached pool on the service worker thread",
                    bytes / (1024 * 1024)
                ));
            }
            Err(error) => progress(&format!("vram-release: cached pool trim failed: {error}")),
        }
    }
    released_bytes
}

/// After reclaiming idle allocations, unified memory may exceed its advisory
/// working set. A note is also the admission decision; CUDA keeps its byte gate.
fn over_recommended_admission(unified: bool, need: u64, free: u64) -> Option<String> {
    (unified && free < need).then(|| {
        format!("admitted over the recommended working set (unified memory): need {need} MB, free {free} MB")
    })
}

/// The last words of the loader's floor refusal (`makepad_ai_loader::host_floor::check`).
const FLOOR_REFUSAL_END: &str = "drops what it had read";

/// A load or job that a weight read stopped at the host-memory floor
/// (`makepad_ai_loader::host_floor`: the box's available memory would have fallen under the
/// reserve) as the admission's own refusal, so a client moves the job to another box and the
/// model stays eligible here. The backend has unloaded what it held; one line in the log.
fn host_floor_refusal(spec: &ModelSpec, job_id: &str, error: &AssetAiError) -> Option<AssetAiError> {
    let text = error.to_string();
    let at = text.find("host-memory:")?;
    let why = &text[at + "host-memory:".len()..];
    // A backend may quote the loader's error (`Io("...")`): its message ends at the floor's last
    // words.
    let end = why.find(FLOOR_REFUSAL_END).map_or(why.len(), |end| end + FLOOR_REFUSAL_END.len());
    let why = why[..end].trim();
    eprintln!("host memory: job {job_id}: {} stopped at the floor: {why}", spec.id);
    Some(AssetAiError::Unavailable(format!(
        "host-memory: {} stopped loading before this box ran out of memory: {why}. Another box runs it (a routed job moves there)",
        spec.id
    )))
}

/// Host-memory admission (`crate::ram`), once the GPU admission has retired what it needed. Each
/// decision is a `host memory:` line in the log (and the job's stage while it waits):
///
/// - it fits the free memory: admitted;
/// - short: the idle models go first, least recently used first (held and pinned ones too, when
///   they are what stands in the way), measuring after each;
/// - still short with every idle model gone: it waits while another job runs here (its model
///   frees, or goes idle and is unloaded, when that job ends); with none, the rest is held outside
///   this hub's models, and the job is refused (`host-memory:`) saying why and what fits, so a
///   routed job moves to another box (`job::GenJob`).
///
/// No time limit: the job's cancel ends a wait. Outside the backends lock, so a wait here holds up
/// no chat turn. An estimate above the machine's whole memory: one measured or declared by the
/// registry is refused at submission ([`host_never_fits`]) and here; a guess from file sizes alone
/// (an older override registry) loads, to be measured. Whatever the estimate, the load's weight
/// reads keep the reserve free and stop it before the box runs out ([`host_floor_refusal`]).
fn admit_host(
    shared: &Arc<ServiceShared>,
    spec: &ModelSpec,
    job_id: &str,
    cancel: &crate::backend::CancelToken,
) -> Result<(), AssetAiError> {
    let estimate = crate::ram::host_estimate(spec);
    if estimate.mb == 0
        || (spec.backend != crate::codex_hub::BACKEND
            && with_backends(shared, |backends| backends.get(&spec.id).is_some_and(|backend| backend.is_resident())))
    {
        return Ok(());
    }
    let Some(mut facts) = crate::ram::query_ram() else {
        eprintln!("host memory: job {job_id}: {} loads unchecked: this system's free memory can't be read", spec.id);
        return Ok(());
    };
    let reserve = crate::ram::host_reserve_mb();
    let need = estimate.mb.saturating_add(reserve);
    let progress = |stage: &str| shared.jobs.with(|store| store.set_progress(job_id, stage, 0.0));
    let needs = |free: u64| {
        format!("{} needs {need} MB ({} MB {} + {reserve} MB reserve), {free} MB free", spec.id, estimate.mb, estimate.source())
    };
    let started = Instant::now();
    let admitted = |free: u64, how: &str| {
        eprintln!("host memory: job {job_id}: admitted{how}: {}", needs(free));
    };
    if facts.free_mb >= need {
        admitted(facts.free_mb, "");
        return Ok(());
    }
    if need > facts.total_mb {
        if estimate.known() && crate::ram::HOST_GATE {
            let instead = host_fits_instead(shared, spec, facts.total_mb, reserve);
            eprintln!("host memory: job {job_id}: refused: {}; more than this machine's {} MB; {instead}", needs(facts.free_mb), facts.total_mb);
            return Err(AssetAiError::Unavailable(format!(
                "host-memory: {}: more than this machine's {} MB. A box with more memory runs it (a routed job goes where it fits); {instead}",
                needs(facts.free_mb),
                facts.total_mb
            )));
        }
        let line = if estimate.known() {
            format!("{}; more than this machine's {} MB: loading it (this system compresses and swaps rather than ending the process)", needs(facts.free_mb), facts.total_mb)
        } else {
            format!(
                "{}; more than this machine's {} MB, but only by its files' size: loading it, and its measured peak replaces the estimate",
                needs(facts.free_mb),
                facts.total_mb
            )
        };
        eprintln!("host memory: job {job_id}: {line}");
        progress(&line);
        return Ok(());
    }
    if !crate::ram::HOST_GATE {
        eprintln!("host memory: job {job_id}: {}; loading (this system compresses and swaps rather than ending the process)", needs(facts.free_mb));
        return Ok(());
    }
    // While this job waits, it is no reason for another waiting job to wait.
    let _waiting = MemoryWaiter::enter(&spec.id);
    let mut said = None;
    loop {
        cancel.check()?;
        if !shared.activity.allows_work() {
            return Err(AssetAiError::Cancelled);
        }
        let idle = with_backends(shared, |backends| resident_others_lru(shared, backends, &spec.id));
        for model_id in idle {
            cancel.check()?;
            let line = format!("unloading idle {model_id}: {}", needs(facts.free_mb));
            eprintln!("host memory: job {job_id}: {line}");
            progress(&format!("waiting for host memory: {line}"));
            with_backends(shared, |backends| evict_resident(shared, backends, &model_id, &mut |_| {}))?;
            facts = crate::ram::query_ram().unwrap_or(facts);
            if facts.free_mb >= need {
                admitted(facts.free_mb, " after unloading idle models");
                return Ok(());
            }
        }
        let running = shared.jobs.with(|store| store.running_models());
        let others: Vec<String> = running.into_iter().filter(|model| model != &spec.id && !MemoryWaiter::waits(model)).collect();
        if others.is_empty() {
            let instead = host_fits_instead(shared, spec, facts.free_mb, reserve);
            eprintln!(
                "host memory: job {job_id}: refused: {}, with no idle model left and no other job running here; {instead}",
                needs(facts.free_mb)
            );
            return Err(AssetAiError::Unavailable(format!(
                "host-memory: {}: the rest is held outside this hub's models. Another box runs it (a routed job moves there); {instead}",
                needs(facts.free_mb)
            )));
        }
        if said.is_none_or(|said: u64| facts.free_mb.abs_diff(said) >= HOST_SAY_STEP_MB) {
            said = Some(facts.free_mb);
            let line = format!("waiting for host memory: {}, until {} here ends", needs(facts.free_mb), others.join(", "));
            eprintln!("host memory: job {job_id}: {line}");
            progress(&line);
        }
        std::thread::sleep(HOST_POLL);
        facts = crate::ram::query_ram().unwrap_or(facts);
        if facts.free_mb >= need {
            admitted(facts.free_mb, &format!(" after {:.0} s waiting", started.elapsed().as_secs_f64()));
            return Ok(());
        }
    }
}

/// Models queued for host or GPU memory must not wait on one another.
struct MemoryWaiter(String);

fn memory_waiters() -> &'static Mutex<Vec<String>> {
    static WAITERS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    WAITERS.get_or_init(Default::default)
}

impl MemoryWaiter {
    fn enter(model: &str) -> Self {
        memory_waiters().lock().unwrap_or_else(|e| e.into_inner()).push(model.to_string());
        Self(model.to_string())
    }

    fn waits(model: &str) -> bool {
        memory_waiters().lock().unwrap_or_else(|e| e.into_inner()).iter().any(|waiting| waiting == model)
    }
}

impl Drop for MemoryWaiter {
    fn drop(&mut self) {
        let mut waiters = memory_waiters().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = waiters.iter().position(|waiting| *waiting == self.0) {
            waiters.remove(at);
        }
    }
}

/// What fits instead, for a refusal: the installed models of `spec`'s domain whose host
/// estimate plus the reserve fits `room_mb`, largest first.
fn host_fits_instead(shared: &ServiceShared, spec: &ModelSpec, room_mb: u64, reserve: u64) -> String {
    let mut fits: Vec<(u64, &str)> = shared
        .registry
        .models
        .iter()
        .filter(|model| model.id != spec.id && model.domain == spec.domain && model.available)
        .filter(|model| model.files_present(&shared.cache_dir))
        .map(|model| (crate::ram::host_estimate(model).mb, model.id.as_str()))
        .filter(|(mb, _)| mb.saturating_add(reserve) <= room_mb)
        .collect();
    if fits.is_empty() {
        return format!("no other installed {} model fits {room_mb} MB here", spec.domain.as_str());
    }
    fits.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
    let listed: Vec<String> = fits.iter().map(|(mb, id)| format!("{id} (about {mb} MB)")).collect();
    format!("{room_mb} MB here fits {}", listed.join(", "))
}

/// Between two readings of free host memory while a load waits for it.
const HOST_POLL: Duration = Duration::from_secs(1);
/// A waiting job's stage is said again when free host memory moved this much.
const HOST_SAY_STEP_MB: u64 = 256;

/// A load's measured host peak replaces the model's estimate (`crate::ram::HostPeaks`).
fn note_host_peak(model: &str, window: Option<crate::ram::PeakWindow>) {
    let Some(window) = window else { return };
    let mb = window.close();
    let was = crate::ram::peaks().get(model, crate::ram::OS).map(|peak| peak.mb);
    crate::ram::peaks().record(model, crate::ram::Peak { mb, measured_ms: crate::jobs::now_ms() });
    match was {
        Some(was) => eprintln!("host memory: {model} took {mb} MB at its peak (load and first job; it was {was} MB)"),
        None => eprintln!("host memory: {model} took {mb} MB at its peak (load and first job; first measurement)"),
    }
}

/// A model whose host estimate plus the reserve is more than this machine has, measured or
/// declared by the registry: a load would end the hub with every job on it, and no wait can help. Refused at submission, before any job exists, saying why and what fits, so a
/// routed job's forwarder takes it to another box (`job::GenJob`). A guess from file sizes alone
/// is not refused: [`admit_host`] loads it to measure it.
fn host_never_fits(shared: &ServiceShared, spec: &ModelSpec) -> Option<AssetAiError> {
    if !crate::ram::HOST_GATE {
        return None;
    }
    let estimate = crate::ram::host_estimate(spec);
    if !estimate.known() || matches!(shared.models.lock().unwrap().get(&spec.id), Some(ModelTrack::Loaded)) {
        return None;
    }
    let facts = crate::ram::query_ram()?;
    let reserve = crate::ram::host_reserve_mb();
    let need = estimate.mb.saturating_add(reserve);
    if need <= facts.total_mb {
        return None;
    }
    let when = estimate.measured_ms.map_or(String::new(), |at| {
        format!(" {} min ago", crate::jobs::now_ms().saturating_sub(at) / 60_000)
    });
    let why = format!(
        "model {} takes about {} MB of host memory at its peak ({}{when}) and a load keeps {reserve} MB free beside it: more than this machine's {} MB",
        spec.id,
        estimate.mb,
        estimate.source(),
        facts.total_mb
    );
    let instead = host_fits_instead(shared, spec, facts.total_mb, reserve);
    eprintln!("host memory: refused at submission: {why}; {instead}");
    Some(AssetAiError::Unavailable(format!(
        "host-memory: {why}. A box with more memory runs it (a routed /generate goes where it fits); {instead}"
    )))
}

/// The admission gate run before a model loads: single-heavy default
/// (retire non-pinned residents, LRU first), then the byte gate
/// free >= estimate + reserve with fresh NVML reads, evicting pins too when
/// nothing else covers it. Machines without nvidia-smi keep the
/// deterministic retire semantics and skip byte gating. Waiting states are
/// visible to pollers as "queued-for-memory" stages.
fn admit_for_load(
    shared: &Arc<ServiceShared>,
    spec: &ModelSpec,
    job_id: &str,
    cancel: &crate::backend::CancelToken,
) -> Result<(), AssetAiError> {
    cancel.check()?;
    if !shared.activity.allows_work() { return Err(AssetAiError::Cancelled); }
    // The device's name, total and kind (the cached facts: a fresh read spawns a query, and free
    // memory is read fresh below only when a load needs it).
    let gpu = shared.gpu.get();
    model_availability(spec, &gpu, shared.residency.reserve_mb)
        .map_err(|reason| AssetAiError::Unavailable(format!("model {}: {reason}", spec.id)))?;

    let mut progress = |stage: &str| {
        shared
            .jobs
            .with(|store| store.set_progress(job_id, stage, 0.0))
    };
    let mut guard = shared.backends.lock().unwrap();
    let backends = &mut *guard;
    let already_resident = backends
        .get(&spec.id)
        .map(|backend| backend.is_resident())
        .unwrap_or(false);
    let mut pool_trim = None;
    // A warm speech burst needs no new residency. In particular it should
    // never retire the previous model before transcribing a short utterance.
    if already_resident && shared.jobs.with(|store| store.class_of(job_id) == crate::jobs::JobClass::SpeechRealtime) {
        return Ok(());
    }

    // A model switch always retires ordinary residents, including models
    // whose own estimate is zero. Pins survive this first pass and are only
    // considered below when the byte gate cannot otherwise be met.
    let chat = chat_model_id(shared);
    for model_id in resident_others_lru(shared, backends, &spec.id)
        .into_iter()
        .filter(|model_id| !kept(shared, model_id))
    {
        cancel.check()?;
        progress(&format!("switching models: evicting {model_id}"));
        if chat.as_deref() == Some(model_id.as_str()) {
            crate::gpu_yield::note_policy(format!("unloaded {model_id} for {} (it loads again on the next chat)", spec.id));
        }
        if let Some(trimmed) = evict_resident(shared, backends, &model_id, &mut progress)? {
            pool_trim = Some(trimmed);
        }
    }
    if already_resident {
        return Ok(());
    }
    // A chat model this hub has loaded before is sized by its own accounting
    // (its window is fitted to the room at load, down to the floor), not by
    // the registry's peak for the biggest window.
    let memory = if spec.backend == "llm" {
        let (kv, lanes) = crate::llm_backend::load_key(&spec.id);
        crate::gpu_yield::llm_memory_for(&spec.id, kv.slug(), lanes)
            .or_else(|| crate::gpu_yield::llm_memory_of(&spec.id))
    } else {
        None
    };
    let est_mb = memory.map_or_else(|| residency::estimated_peak_mb(spec), |m| crate::gpu_yield::smallest_load_mb(&m, gpu.unified));
    if est_mb == 0 {
        return Ok(());
    }
    let Some(mut free) = residency::fresh_free_mb() else {
        // No NVML: do not evict siblings speculatively on a 96GB box.
        return Ok(());
    };
    // UI first: the reserve the desktop asked for stays free too.
    let reserve_mb = crate::gpu_yield::admission_reserve_mb(shared.residency.reserve_mb);
    let need = est_mb.saturating_add(reserve_mb);
    if free >= need {
        return Ok(());
    }

    for model_id in resident_others_lru(shared, backends, &spec.id) {
        cancel.check()?;
        let holders = shared.holds.holders(&model_id);
        if holders.is_empty() {
            progress(&format!(
                "queued-for-memory: need {need} MB, free {free} MB — evicting pinned {model_id}"
            ));
        } else {
            let line = format!(
                "queued-for-memory: need {need} MB for {}, free {free} MB — evicting {model_id}, held by {}",
                spec.id,
                holders.join(", ")
            );
            eprintln!("residency: {line}");
            progress(&line);
        }
        if chat.as_deref() == Some(model_id.as_str()) {
            crate::gpu_yield::note_policy(format!("unloaded {model_id} for {} (it loads again on the next chat)", spec.id));
        }
        if let Some(trimmed) = evict_resident(shared, backends, &model_id, &mut progress)? {
            pool_trim = Some(trimmed);
        }
        free = residency::fresh_free_mb().unwrap_or(free);
        if free >= need {
            return Ok(());
        }
    }

    // No resident left to evict, still short: release this worker thread's
    // ensure-style device caches (weights parked by backends without unload
    // hooks, idle pool blocks), then give the driver a bounded window to
    // publish the freed memory (WDDM bookkeeping trails the allocator), and
    // only then refuse on discrete memory. Unified memory admits with a note.
    let pool_trim = pool_trim.unwrap_or_else(|| {
        trim_worker_thread_cached_pool(shared, backends, &mut progress)
    });
    let (post_trim_free, admitted) = residency::admission_after_trim(&pool_trim, free, need);
    free = post_trim_free;
    if admitted {
        return Ok(());
    }
    if let Some(note) = over_recommended_admission(gpu.unified, need, free) {
        progress(&note);
        return Ok(());
    }
    // The request can never fit when it is bigger than the device itself.
    if let Some(total) = gpu.vram_total_mb.filter(|total| need > *total) {
        return Err(AssetAiError::Backend(residency::insufficient_vram_message(
            &spec.id,
            est_mb,
            shared.residency.reserve_mb,
            free.min(total),
            pool_trim.released_mb_at(free),
        )));
    }
    // The UI keeps its reserve: waiting would only hold the request until the
    // desktop gives memory up, which it does not do for a model.
    if crate::gpu_yield::ui_reserve_mb() > 0 {
        return Err(AssetAiError::Unavailable(crate::gpu_yield::not_enough_message(&spec.id, free, reserve_mb, est_mb)));
    }
    progress(&format!(
        "queued-for-memory: waiting for {need} MB free (have {free} MB)"
    ));
    // A running generation needs the registry to return its backend. Do
    // not wait for it while holding that registry or count other waiters.
    drop(guard);
    let _waiting = MemoryWaiter::enter(&spec.id);
    let others_active = || shared.jobs.with(|store| store.running_models()).iter()
        .any(|model| !MemoryWaiter::waits(model));
    match residency::wait_for_admission(need, others_active, cancel, &mut progress)? {
        None => Ok(()),
        Some(seen) if seen >= need => {
            with_backends(shared, |backends| refresh_usable_vram_if_idle(shared, backends));
            Ok(())
        }
        Some(seen) => {
            with_backends(shared, |backends| refresh_usable_vram_if_idle(shared, backends));
            Err(AssetAiError::Backend(residency::insufficient_vram_message(
                &spec.id,
                est_mb,
                shared.residency.reserve_mb,
                seen,
                pool_trim.released_mb_at(seen),
            )))
        }
    }
}

/// The one OOM recovery step: evict idle residents except voice pins,
/// verified, so the retry runs against a maximally free card. Called at
/// most once per job.
fn oom_evict_all_others(
    shared: &Arc<ServiceShared>,
    backends: &mut HashMap<String, Box<dyn ContentBackend>>,
    keep: &str,
    job_id: &str,
    cause: &AssetAiError,
) -> Result<(), AssetAiError> {
    let mut progress = |stage: &str| {
        shared
            .jobs
            .with(|store| store.set_progress(job_id, stage, 0.0))
    };
    progress(&format!("oom-retry: evicting all residents after: {cause}"));
    // A live loop on another worker may keep working memory between its
    // frames: it gives that back at its next phase end.
    #[cfg(feature = "ai-common")]
    makepad_ai_common::backend::gpu_pool_give_back(&format!("{keep} ran short of GPU memory"));
    for model_id in resident_others_lru(shared, backends, keep) {
        evict_resident(shared, backends, &model_id, &mut progress)?;
    }
    release_worker_thread_device_caches(&mut progress);
    refresh_usable_vram_if_idle(shared, backends);
    Ok(())
}

#[cfg(test)]
pub(crate) mod lifecycle_tests {
    use super::*;
    use crate::backend::{ArtifactData, CancelToken, ProgressSink};
    use crate::registry::{Domain, FileSpec, ModelSpec};

    #[cfg(feature = "llm")]
    #[derive(Default)]
    pub(super) struct PayloadGates {
        pub(super) generate: Gate,
        pub(super) artifact: Arc<Gate>,
    }

    #[cfg(feature = "llm")]
    #[derive(Default)]
    pub(super) struct Gate(Mutex<Option<(mpsc::Sender<String>, mpsc::Receiver<()>)>>);

    #[cfg(feature = "llm")]
    impl Gate {
        fn arm(&self) -> (mpsc::Receiver<String>, mpsc::Sender<()>) {
            let (entered, at_gate) = mpsc::channel();
            let (release, wait) = mpsc::channel();
            *self.0.lock().unwrap() = Some((entered, wait));
            (at_gate, release)
        }

        pub(super) fn hold(&self) {
            let gate = self.0.lock().unwrap().take();
            if let Some((entered, wait)) = gate {
                let _ = entered.send(std::thread::current().name().unwrap_or_default().into());
                let _ = wait.recv();
            }
        }
    }

    #[test]
    fn unified_admission_reports_the_overage_without_bypassing_cuda() {
        let need = 30720;
        let free = 1;
        assert_eq!(
            over_recommended_admission(true, need, free).as_deref(),
            Some("admitted over the recommended working set (unified memory): need 30720 MB, free 1 MB")
        );
        assert!(over_recommended_admission(false, need, free).is_none());
        assert!(over_recommended_admission(true, need, need).is_none());
        let trimmed = residency::CachedPoolTrim {
            before_free_mb: Some(free),
            after_gpu: crate::gpu::GpuInfo {
                vram_free_mb: Some(free),
                vram_total_mb: Some(2),
                unified: false,
                ..Default::default()
            },
        };
        assert!(!residency::admission_after_trim(&trimmed, free, need).1);
    }

    #[test]
    fn networked_hub_off_keeps_the_listener_on_loopback() {
        assert_eq!(effective_listen_host("0.0.0.0", false), "127.0.0.1");
        assert_eq!(effective_listen_host("192.0.2.2", false), "127.0.0.1");
        assert_eq!(effective_listen_host("[::]", false), "[::1]");
        assert_eq!(effective_listen_host("0.0.0.0", true), "0.0.0.0");
    }

    struct ResidentFixture {
        resident: bool,
        loads: usize,
        generates: usize,
    }

    impl ContentBackend for ResidentFixture {
        fn model_id(&self) -> &str {
            "resident-fixture"
        }

        fn ensure_loaded(&mut self, _ctx: &mut BackendCtx) -> Result<(), AssetAiError> {
            self.loads += 1;
            self.resident = true;
            Ok(())
        }

        fn is_resident(&self) -> bool {
            self.resident
        }

        fn unload(&mut self) -> Result<(), AssetAiError> {
            self.resident = false;
            Ok(())
        }

        fn generate(
            &mut self,
            _params: &GenerateParams,
            _progress: ProgressSink,
            _cancel: &CancelToken,
        ) -> Result<Vec<ArtifactData>, AssetAiError> {
            self.generates += 1;
            Ok(Vec::new())
        }
    }

    struct ActivityFixture {
        gate: Arc<crate::activity::ActivityGate>,
        busy_at: &'static str,
        resident: bool,
        counts: Arc<[std::sync::atomic::AtomicUsize; 3]>,
    }
    impl ContentBackend for ActivityFixture {
        fn model_id(&self) -> &str { "testpattern" }
        fn prepare_artifacts(&mut self, _ctx: &mut BackendCtx) -> Result<(), AssetAiError> {
            if self.busy_at == "prepare" { self.gate.test_publish(false); }
            Ok(())
        }
        fn ensure_loaded(&mut self, _ctx: &mut BackendCtx) -> Result<(), AssetAiError> {
            self.counts[0].fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.resident = true;
            if self.busy_at == "load" { self.gate.test_publish(false); }
            Ok(())
        }
        fn is_resident(&self) -> bool { self.resident }
        fn live_supported(&self) -> bool { true }
        fn unload(&mut self) -> Result<(), AssetAiError> {
            self.counts[2].fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.resident = false;
            Ok(())
        }
        fn generate(&mut self, _: &GenerateParams, _: ProgressSink, _: &CancelToken) -> Result<Vec<ArtifactData>, AssetAiError> {
            self.counts[1].fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.busy_at == "return" { self.gate.test_publish(false); }
            Ok(Vec::new())
        }
    }

    /// Refuses prompts containing "long" the way the LLM refuses a prompt
    /// past its context (a `Params` error, nothing touched).
    struct OverflowFixture {
        resident: bool,
        loads: usize,
    }
    impl ContentBackend for OverflowFixture {
        fn model_id(&self) -> &str { "testpattern" }
        fn ensure_loaded(&mut self, _ctx: &mut BackendCtx) -> Result<(), AssetAiError> {
            if !self.resident { self.loads += 1; }
            self.resident = true;
            Ok(())
        }
        fn is_resident(&self) -> bool { self.resident }
        fn unload(&mut self) -> Result<(), AssetAiError> { self.resident = false; Ok(()) }
        fn generate(&mut self, params: &GenerateParams, _: ProgressSink, _: &CancelToken) -> Result<Vec<ArtifactData>, AssetAiError> {
            if params.prompt.contains("long") {
                return Err(AssetAiError::Params("context overflow: the prompt is 85827 tokens".into()));
            }
            if params.prompt.contains("transcribe") {
                return Ok(vec![ArtifactData { content_type: "application/json", ext: "json", bytes: br#"{"text":"a picnic"}"#.to_vec() }]);
            }
            Ok(Vec::new())
        }
    }

    #[test]
    fn an_over_long_prompt_fails_alone_and_the_next_request_is_served_warm() {
        let shared = activity_shared();
        shared.backends.lock().unwrap().insert("testpattern".into(), Box::new(OverflowFixture { resident: false, loads: 0 }));
        let run = |prompt: &str| {
            let mut params = crate::jobs::tests::generate_params("testpattern");
            params.prompt = prompt.to_string();
            let id = shared.jobs.submit(JobParams::Generate(params), QueuePolicy::Queue).unwrap();
            assert_eq!(shared.jobs.with(|store| store.take_next()), Some(id.clone()));
            let result = execute_job(&shared, &id);
            // What the worker loop does with the outcome.
            match &result {
                Ok(_) => shared.jobs.with(|store| store.finish(&id, Vec::new())),
                Err(e) => shared.jobs.with(|store| store.fail(&id, e.to_string())),
            }
            result
        };
        let refused = run("a very long prompt");
        assert!(matches!(&refused, Err(AssetAiError::Params(m)) if m.contains("85827")), "{refused:?}");
        assert!(shared.backends.lock().unwrap()["testpattern"].is_resident(), "the refusal kept the model");
        assert!(matches!(shared.models.lock().unwrap().get("testpattern"), Some(ModelTrack::Loaded)));
        assert!(run("a short prompt").is_ok());
        assert!(matches!(shared.models.lock().unwrap().get("testpattern"), Some(ModelTrack::Loaded)));
    }

    #[test]
    fn a_memory_only_job_keeps_its_results_off_the_disk() {
        let shared = activity_shared();
        shared.backends.lock().unwrap().insert("testpattern".into(), Box::new(OverflowFixture { resident: false, loads: 0 }));
        let mut params = crate::jobs::tests::generate_params("testpattern");
        params.prompt = "transcribe".into();
        params.memory_only = true;
        let id = shared.jobs.submit(JobParams::Generate(params), QueuePolicy::Queue).unwrap();
        assert_eq!(shared.jobs.with(|store| store.take_next()), Some(id.clone()));
        let refs = execute_job(&shared, &id).unwrap();
        {
            let artifacts = shared.artifacts.lock().unwrap();
            let meta = &artifacts[&refs[0].id];
            assert!(meta.path.as_os_str().is_empty() && meta.bytes.is_some(), "kept in memory, no file named");
        }
        let served = artifact_job(&shared, &makepad_network::fleet::front::Caller::local(), &refs[0].id).map(|read| read()).unwrap_or_else(|error| error);
        assert!(served.header.starts_with("HTTP/1.1 200"), "{}", served.header);
        assert_eq!(served.body, br#"{"text":"a picnic"}"#.to_vec(), "served from memory");
        purge_jobs(&shared, &[crate::jobs::EvictedJob { job_id: id.clone(), artifact_ids: vec![refs[0].id.clone()] }]);
        assert!(shared.artifacts.lock().unwrap().is_empty(), "discarded, it is gone");
    }

    /// Face requests run for this machine's apps alone: never routed to the fleet, never taken
    /// from it, and what they make is neither on disk nor readable from elsewhere, even when the
    /// request asks for ordinary results.
    #[test]
    fn face_work_stays_on_this_machine_and_off_the_disk() {
        let mut shared = activity_shared();
        let inner = Arc::get_mut(&mut shared).unwrap();
        // The test backend under the face domain: no weights and no `face-native` build needed.
        inner.registry.models[0].domain = Domain::Face;
        inner.routing_home.set("http://127.0.0.1:9".into()).unwrap();
        inner.cache_dir = std::env::temp_dir().join(format!("face-off-disk-{}", std::process::id()));
        let _ = fs::remove_dir_all(&inner.cache_dir);
        shared.backends.lock().unwrap().insert("testpattern".into(), Box::new(OverflowFixture { resident: false, loads: 0 }));
        let lan = makepad_network::fleet::front::Caller { client_id: "box".into(), role: makepad_network::fleet::id::Role::Node, admin: true, this_machine: false, app: None };
        let status = |response: HttpServerResponse| response.header.split(' ').nth(1).unwrap().to_string();
        let request = |edit: fn(&mut GenerateRequestJson)| {
            let mut request = GenerateRequestJson { model: "testpattern".into(), prompt: Some("a face".into()), input_b64: Some("iVBORw0KGgo=".into()), memory_only: Some(false), ..Default::default() };
            edit(&mut request);
            request.serialize_json().into_bytes()
        };
        let routes: [fn(&mut GenerateRequestJson); 3] = [
            |r| r.route = Some("fleet".into()),
            |r| { r.route = Some("fleet".into()); r.route_domain = Some("face".into()) },
            // A model only another hub knows.
            |r| { r.route = Some("fleet".into()); r.route_domain = Some("face".into()); r.model = "elsewhere".into() },
        ];
        for edit in routes { assert_eq!(status(route_post(&shared, "/generate", &request(edit))), "403") }
        assert_eq!(status(route_post_by(&shared, &lan, "/generate", &request(|_| {}))), "403");
        // An install brings no picture, wherever the request puts it.
        let pulls: [fn(&mut GenerateRequestJson); 3] = [
            |r| r.pull_only = Some(true),
            |r| {
                (r.pull_only, r.input_b64) = (Some(true), None);
                r.inputs = Some(vec![crate::protocol::NamedInputJson { name: "face".into(), content_type: "image/png".into(), data_b64: "iVBORw0KGgo=".into() }]);
            },
            |r| {
                (r.pull_only, r.input_b64) = (Some(true), None);
                r.chat_messages = Some(vec![crate::protocol::ChatMessageJson { role: "user".into(), text: String::new(), images: Some(vec!["iVBORw0KGgo=".into()]) }]);
            },
        ];
        for edit in pulls { assert_eq!(status(route_post_by(&shared, &lan, "/generate", &request(edit))), "403") }
        // A picture that cannot hold the face is refused before it is a job.
        #[cfg(feature = "face-native")]
        for (prompt, side) in [("box=70,10,120,60", 64), ("", 8)] {
            let png = crate::testpattern::encode_png_rgb8(&vec![90; side * side * 3], side, side).unwrap();
            let input = String::from_utf8(makepad_base64::base64_encode(&png, &makepad_base64::BASE64_STANDARD)).unwrap();
            let body = GenerateRequestJson { model: "testpattern".into(), prompt: Some(prompt.into()), input_b64: Some(input), ..Default::default() };
            assert_eq!(status(route_post(&shared, "/generate", body.serialize_json().as_bytes())), "400", "{prompt}");
        }
        assert_eq!(shared.jobs.with(|store| store.counts()), (0, 0), "a refusal leaves no job");
        assert_eq!(status(route_post_by(&shared, &lan, "/generate", &request(|r| (r.pull_only, r.input_b64) = (Some(true), None)))), "200");
        let pull = shared.jobs.with(|store| store.take_next()).unwrap();
        shared.jobs.with(|store| store.finish(&pull, Vec::new()));

        let read = |caller: &makepad_network::fleet::front::Caller, id: &str| status(artifact_job(&shared, caller, id).map_or_else(|refusal| refusal, |read| read()));
        let here = makepad_network::fleet::front::Caller::local();
        for cancelled in [false, true] {
            let mut params = crate::jobs::tests::generate_params("testpattern");
            params.prompt = "transcribe".into(); // what the fixture answers with a result
            params.memory_only = false;
            let id = shared.jobs.submit(JobParams::Generate(params), QueuePolicy::Queue).unwrap();
            assert_eq!(shared.jobs.with(|store| store.take_next()), Some(id.clone()));
            let refs = execute_job(&shared, &id).unwrap();
            {
                let artifacts = shared.artifacts.lock().unwrap();
                let meta = &artifacts[&refs[0].id];
                assert!(meta.path.as_os_str().is_empty() && meta.bytes.is_some(), "kept in memory, no file named");
            }
            assert!(!shared.cache_dir.join("artifacts").exists());
            assert!(may_read(&shared, &lan, &format!("/job/{id}")));
            assert_eq!((read(&lan, &refs[0].id), read(&here, &refs[0].id)), ("403".into(), "200".into()));
            // The record goes before the bytes: evicted, or cancelled after the result was kept.
            shared.jobs.with(|store| {
                if cancelled { store.cancel(&id); }
                store.finish(&id, refs.clone());
                for _ in 0..crate::jobs::FINISHED_RETAIN {
                    let later = store.insert_routed("testpattern");
                    store.finish(&later, Vec::new());
                }
                store.evict_expired_finished();
                assert_eq!(store.model_of(&id), None);
            });
            assert_eq!((read(&lan, &refs[0].id), read(&here, &refs[0].id)), ("403".into(), "200".into()), "cancelled: {cancelled}");
        }
        let _ = fs::remove_dir_all(&shared.cache_dir);
    }

    /// A backend that fails mid-generation and retires itself leaves its model
    /// unloaded (Ready), not in `error`: the next job loads it again.
    #[test]
    fn a_failed_generation_leaves_the_model_reloadable_not_in_error() {
        struct Broken(bool);
        impl ContentBackend for Broken {
            fn model_id(&self) -> &str { "testpattern" }
            fn ensure_loaded(&mut self, _ctx: &mut BackendCtx) -> Result<(), AssetAiError> { self.0 = true; Ok(()) }
            fn is_resident(&self) -> bool { self.0 }
            fn unload(&mut self) -> Result<(), AssetAiError> { self.0 = false; Ok(()) }
            fn generate(&mut self, _: &GenerateParams, _: ProgressSink, _: &CancelToken) -> Result<Vec<ArtifactData>, AssetAiError> {
                Err(AssetAiError::Backend("device fault".into()))
            }
        }
        let shared = activity_shared();
        shared.backends.lock().unwrap().insert("testpattern".into(), Box::new(Broken(false)));
        let id = shared.jobs.submit(JobParams::Generate(crate::jobs::tests::generate_params("testpattern")), QueuePolicy::Queue).unwrap();
        assert_eq!(shared.jobs.with(|store| store.take_next()), Some(id.clone()));
        assert!(execute_job(&shared, &id).is_err());
        assert!(matches!(shared.models.lock().unwrap().get("testpattern"), Some(ModelTrack::Ready)));
    }

    fn activity_shared() -> Arc<ServiceShared> {
        let mut shared = fixture_shared(&["testpattern"]);
        let inner = Arc::get_mut(&mut shared).unwrap();
        inner.activity = crate::activity::ActivityGate::new(crate::activity::Config { enabled:true, supported:true, ..Default::default() });
        inner.activity.test_publish(true);
        inner.jobs.with(|store|store.set_activity(inner.activity.clone()));
        inner.registry.models.push(ModelSpec { on_demand: Vec::new(), host_load: None, id:"testpattern".into(),domain:Domain::Image,backend:"testpattern".into(),available:true,gated:false,vram_gb:None,min_vram_gb:None,min_compute_cap:None,note:None,license:None,files:Vec::new() });
        shared
    }

    #[test]
    fn generate_classifies_stt_and_streaming_speech_as_realtime() {
        use crate::jobs::JobClass::{Heavy, SpeechRealtime};
        let mut shared = activity_shared();
        let models = &mut Arc::get_mut(&mut shared).unwrap().registry.models;
        for (id, domain) in [("recognizer", Domain::Stt), ("synth", Domain::Speech)] {
            models.push(ModelSpec { id: id.into(), domain, ..models[0].clone() });
        }
        let submit = |body: &[u8]| {
            let response = route_post(&shared, "/generate", body);
            let body = String::from_utf8(response.body).unwrap();
            assert!(response.header.starts_with("HTTP/1.1 200"), "{body}");
            GenerateResponseJson::deserialize_json(&body).unwrap().job_id.unwrap()
        };
        let batch = submit(br#"{"model":"synth"}"#);
        let interactive = submit(br#"{"model":"testpattern","queue_class":"interactive"}"#);
        let stt = submit(br#"{"model":"recognizer","queue_class":"batch"}"#);
        let tts = submit(br#"{"model":"synth","stream":true}"#);
        let priority = submit(br#"{"model":"testpattern","queue_class":"realtime"}"#);
        let bad = route_post(&shared, "/generate", br#"{"model":"recognizer","queue_class":"unknown"}"#);
        assert!(bad.header.starts_with("HTTP/1.1 400"));
        shared.jobs.with(|store| {
            assert_eq!(store.class_of(&stt), SpeechRealtime);
            assert_eq!(store.class_of(&tts), SpeechRealtime);
            assert_eq!(store.class_of(&batch), Heavy);
            assert_eq!(store.class_of(&priority), Heavy);
            let order: Vec<_> = store.active_status_json().into_iter().map(|j| j.job_id).collect();
            assert_eq!(order, [stt, tts, priority, interactive, batch]);
        });
    }

    #[test]
    fn speech_burst_pauses_a_synchronous_generation_without_owning_the_registry() {
        use crate::jobs::JobClass;
        use crate::gpu_qos::PreemptGate;
        enum Burst {
            Heavy(mpsc::Sender<()>, mpsc::Receiver<()>),
            Voice(mpsc::Sender<()>, Arc<PreemptGate>),
        }
        impl ContentBackend for Burst {
            fn model_id(&self) -> &str {
                match self { Self::Heavy(..) => "testpattern", Self::Voice(..) => "voice" }
            }
            fn ensure_loaded(&mut self, _: &mut BackendCtx) -> Result<(), AssetAiError> { Ok(()) }
            fn is_resident(&self) -> bool { true }
            fn generate(&mut self, _: &GenerateParams, _: ProgressSink, cancel: &CancelToken) -> Result<Vec<ArtifactData>, AssetAiError> {
                match self {
                    Self::Heavy(ready, step) => {
                        ready.send(()).unwrap();
                        step.recv_timeout(Duration::from_millis(500)).unwrap();
                        cancel.yield_if_preempted()?;
                    }
                    Self::Voice(step, gate) => {
                        assert!(gate.is_preempted());
                        step.send(()).unwrap();
                        crate::gpu_qos::tests::wait_for_pause(gate);
                    }
                }
                Ok(Vec::new())
            }
        }
        let mut shared = activity_shared();
        let models = &mut Arc::get_mut(&mut shared).unwrap().registry.models;
        models.push(ModelSpec { id: "voice".into(), domain: Domain::Stt, ..models[0].clone() });
        let gate = shared.jobs.with(|store| store.preempt_gate.clone());
        let (ready, entered) = mpsc::channel();
        let (step, resume) = mpsc::channel();
        with_backends(&shared, |backends| {
            backends.insert("testpattern".into(), Box::new(Burst::Heavy(ready, resume)));
            backends.insert("voice".into(), Box::new(Burst::Voice(step, gate.clone())));
        });
        let start = |model: &str, class| {
            let body = GenerateRequestJson { model: model.into(), memory_only: Some(true), ..Default::default() };
            let response = route_post(&shared, "/generate", body.serialize_json().as_bytes());
            assert!(response.header.starts_with("HTTP/1.1 200"));
            shared.jobs.with(|store| store.take_next_of(class).unwrap())
        };
        let heavy = start("testpattern", JobClass::Heavy);
        let voice = start("voice", JobClass::SpeechRealtime);
        let worker = shared.clone();
        let running = std::thread::spawn(move || execute_job(&worker, &heavy));
        entered.recv_timeout(Duration::from_millis(500)).unwrap();
        execute_job(&shared, &voice).unwrap();
        running.join().unwrap().unwrap();
        assert!(!gate.is_preempted());
        assert_eq!(gate.preempt_count(), 1);
        let page = shared.pacing.page();
        assert_eq!(page.seq.load(std::sync::atomic::Ordering::Acquire), 2);
        assert_eq!(page.realtime_ai_active.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert_eq!(shared.backends.lock().unwrap().len(), 2);
    }

    #[test]
    fn voice_pin_survives_model_switches_until_the_desktop_releases_it() {
        let mut shared = activity_shared();
        let models = &mut Arc::get_mut(&mut shared).unwrap().registry.models;
        models.push(ModelSpec { id: "voice".into(), domain: Domain::Stt, backend: "whisper".into(), ..models[0].clone() });
        let backends = HashMap::from([("voice".into(), fixture(true)), ("other".into(), fixture(true))]);
        let post = |body| route_post(&shared, "/control/yield", body);
        assert!(post(br#"{"voice_pinned":true}"#).header.starts_with("HTTP/1.1 200"));
        assert!(kept(&shared, "voice"));
        assert_eq!(resident_others_lru(&shared, &backends, "testpattern"), ["other"]);
        assert!(post(br#"{"voice_pinned":false}"#).header.starts_with("HTTP/1.1 200"));
        assert!(!kept(&shared, "voice"));
        assert_eq!(resident_others_lru(&shared, &backends, "testpattern"), ["other", "voice"]);
    }

    #[test]
    fn hard_yield_can_reclaim_the_only_model_on_a_voice_hub() {
        let mut shared = activity_shared();
        let spec = &mut Arc::get_mut(&mut shared).unwrap().registry.models[0];
        spec.id = "voice-only".into();
        spec.backend = "whisper".into();
        spec.domain = Domain::Stt;
        spec.vram_gb = Some(1.5);
        let backends = HashMap::from([("voice-only".into(), fixture(true))]);
        let request = br#"{"mb":500,"unload":true,"voice_pinned":true}"#;
        let reply = route_post(&shared, "/control/yield", request);
        assert!(reply.header.starts_with("HTTP/1.1 200"));
        let job = shared.jobs.with(|store| store.take_next().unwrap());
        let (soft, _) = yield_plan(&shared, &job, &backends, 500, false);
        assert_eq!(soft.short_mb, 500);
        let (hard, _) = yield_plan(&shared, &job, &backends, 500, true);
        assert_eq!(hard.steps, [crate::gpu_yield::Step::UnloadVoice { model: "voice-only".into(), frees_mb: 1536 }]);
    }

    #[test]
    fn activity_refuses_generate_and_realtime_without_accepting_any_job() {
        let shared = activity_shared();
        shared.activity.test_publish(false);
        for path in ["/generate", "/jobs", "/realtime"] {
            let response = route_post(&shared, path, br#"{"model":"testpattern"}"#);
            let text = String::from_utf8(response.body).unwrap();
            assert!(text.contains("\"job_id\":null"), "{text}");
            assert!(text.contains("local-use:"), "{text}");
            assert_eq!(shared.jobs.with(|store|store.pending_count()),0);
        }
        assert!(!shared.activity.snapshot().admission_open);
        let models = models_json(&shared);
        let model = models.models.iter().find(|m|m.id=="testpattern").unwrap();
        assert!(!model.available);
        assert!(model.unavailable_reason.as_deref().unwrap().starts_with("local-use:"));
    }

    #[test]
    fn uncached_required_file_blocks_admission_until_model_is_local() {
        let mut shared = activity_shared();
        let inner = Arc::get_mut(&mut shared).expect("fixture has one owner");
        let model = inner.registry.models.iter_mut().find(|model| model.id == "testpattern").unwrap();
        model.files.push(FileSpec {
            role: None,
            repo: "test/repo".into(),
            path: "weights/test.bin".into(),
            revision: None,
            cache_as: "weights/test.bin".into(),
            size: Some(u64::MAX),
            sha256: None,
            local: false,
            optional: false,
            converts_to: None,
            conversion: None,
        });
        let models = models_json(&shared);
        let model = models.models.iter().find(|model| model.id == "testpattern").unwrap();
        assert!(!model.available);
        assert!(model.unavailable_reason.as_deref().unwrap().starts_with("disk-space:"));
        for path in ["/generate", "/realtime"] {
            let response = route_post(&shared, path, br#"{"model":"testpattern"}"#);
            assert!(response.header.starts_with("HTTP/1.1 409"));
            assert!(String::from_utf8(response.body).unwrap().contains("\"job_id\":null"));
            assert_eq!(shared.jobs.with(|store| store.pending_count()), 0);
        }

        let inner = Arc::get_mut(&mut shared).expect("fixture has one owner");
        inner.registry.models.iter_mut().find(|model| model.id == "testpattern").unwrap().files.clear();
        assert!(models_json(&shared).models.iter().find(|model| model.id == "testpattern").unwrap().available);
    }

    #[test]
    fn activity_prepare_load_return_races_cancel_then_release_pins() {
        use std::sync::atomic::{AtomicUsize,Ordering};
        for busy_at in ["prepare", "load", "return"] {
            let shared = activity_shared();
            let counts = Arc::new([AtomicUsize::new(0),AtomicUsize::new(0),AtomicUsize::new(0)]);
            shared.backends.lock().unwrap().insert("testpattern".into(),Box::new(ActivityFixture {
                gate:shared.activity.clone(),busy_at,resident:false,counts:counts.clone(),
            }));
            let id = shared.jobs.submit(JobParams::Generate(crate::jobs::tests::generate_params("testpattern")),QueuePolicy::Queue).unwrap();
            assert_eq!(shared.jobs.with(|store|store.take_next()),Some(id.clone()));
            let result = execute_job(&shared,&id);
            assert!(matches!(result,Err(AssetAiError::Cancelled)),"{busy_at}: {result:?}");
            if busy_at=="prepare" { assert_eq!(counts[0].load(Ordering::SeqCst),0); }
            if busy_at!="return" { assert_eq!(counts[1].load(Ordering::SeqCst),0); }
            // Even if the backend has returned, the running slot protects its
            // resident until the worker reports complete unwind.
            release_for_local_use(&shared);
            assert_eq!(counts[2].load(Ordering::SeqCst),0);
            shared.jobs.with(|store|store.cancelled(&id));
            release_for_local_use(&shared);
            assert_eq!(counts[2].load(Ordering::SeqCst),1);
            assert!(!shared.backends.lock().unwrap()["testpattern"].is_resident());
            let status=shared.jobs.with(|store|store.status_json(&id)).unwrap();
            assert_eq!(status.state,"cancelled");
            assert!(status.error.unwrap().contains("local-use:"));
        }
    }

    #[test]
    fn activity_realtime_queue_registration_and_load_cancel_teardown() {
        use std::sync::atomic::{AtomicUsize,Ordering};
        let shared=activity_shared();
        let counts=Arc::new([AtomicUsize::new(0),AtomicUsize::new(0),AtomicUsize::new(0)]);
        shared.backends.lock().unwrap().insert("testpattern".into(),Box::new(ActivityFixture {
            gate:shared.activity.clone(),busy_at:"load",resident:false,counts:counts.clone(),
        }));
        let response=route_realtime_post(&shared,br#"{"model":"testpattern","width":64,"height":64}"#);
        let reply=RealtimeResponseJson::deserialize_json(std::str::from_utf8(&response.body).unwrap()).unwrap();
        let id=reply.job_id.expect("realtime admitted");
        assert!(shared.realtime_sessions.lock().unwrap().contains_key(&id));
        shared.activity.test_publish(false);
        assert!(shared.jobs.with(|store|store.take_next()).is_none());
        assert!(shared.realtime_sessions.lock().unwrap().contains_key(&id));
        release_for_local_use(&shared);
        shared.activity.test_publish(true);
        assert_eq!(shared.jobs.with(|store|store.take_next()),Some(id.clone()));
        let result=execute_live_job(&shared,&id);
        assert!(matches!(result,Err(AssetAiError::Cancelled)),"{result:?}");
        assert!(!shared.realtime_sessions.lock().unwrap().contains_key(&id));
        assert_eq!(counts[1].load(Ordering::SeqCst),0);
        shared.jobs.with(|store|store.cancelled(&id));
        release_for_local_use(&shared);
        assert!(!shared.backends.lock().unwrap()["testpattern"].is_resident());
    }

    #[test]
    fn activity_cancels_all_lanes_without_waiting_for_backend_lock() {
        use crate::jobs::JobClass;
        let shared=activity_shared();
        shared.jobs.with(|store|store.set_chat_slots(2));
        let mut ids=Vec::new();
        for class in [JobClass::Heavy,JobClass::Chat,JobClass::Chat] {
            let id=shared.jobs.submit_as(JobParams::Generate(crate::jobs::tests::generate_params("testpattern")),QueuePolicy::Queue,class).unwrap();
            assert_eq!(shared.jobs.with(|store|store.take_next_of(class)),Some(id.clone()));ids.push(id);
        }
        let _backend_lock=shared.backends.lock().unwrap();
        shared.activity.test_publish(false);
        shared.jobs.with(|store|store.interrupt_for_activity());
        for id in ids { assert!(shared.jobs.with(|store|store.cancel_token(&id)).unwrap().is_cancelled()); }
    }

    #[test]
    fn artifact_prepare_does_not_demote_existing_residency() {
        let spec = ModelSpec { on_demand: Vec::new(), host_load: None,
            id: "resident-fixture".into(),
            domain: Domain::Image,
            backend: "testpattern".into(),
            available: true,
            gated: false,
            vram_gb: None,
            min_vram_gb: None,
            min_compute_cap: None,
            note: None,
            license: None,
            files: Vec::new(),
        };
        let cache = std::env::temp_dir();
        let downloader = Downloader::new("http://127.0.0.1:1", None).unwrap();
        let cancel = CancelToken::new();
        let mut download_progress = |_| {};
        let mut progress = |_: &str, _: f64| {};
        let mut ctx = BackendCtx {
            spec: &spec,
            cache_dir: &cache,
            downloader: &downloader,
            download_progress: &mut download_progress,
            cancel: &cancel,
            progress: &mut progress,
        };
        let mut backend = ResidentFixture {
            resident: false,
            loads: 0,
            generates: 0,
        };
        backend.ensure_loaded(&mut ctx).unwrap();
        assert!(backend.is_resident());
        backend.prepare_artifacts(&mut ctx).unwrap();
        // This is exactly the pull_only-after-load branch: no load/generate
        // call and residency remains truthful.
        assert!(backend.is_resident());
        assert_eq!((backend.loads, backend.generates), (1, 0));
    }

    fn route_get_request(shared: &Arc<ServiceShared>, headers: &HttpServerHeaders) -> HttpServerResponse {
        match authorize_get(shared, headers) {
            Ok(_) => route_get(shared, &headers.path),
            Err(refusal) => refusal,
        }
    }

    fn route_post_request(shared: &Arc<ServiceShared>, headers: &HttpServerHeaders, body: &[u8]) -> HttpServerResponse {
        match post_caller(shared, headers) {
            Ok(caller) => post_payload(shared, &caller, headers, body),
            Err(refusal) => refusal,
        }
    }

    fn fixture_shared(pins: &[&str]) -> Arc<ServiceShared> {
        fixture_shared_with_secret(pins, None)
    }

    fn fixture_shared_with_secret(
        pins: &[&str],
        front_secret: Option<&str>,
    ) -> Arc<ServiceShared> {
        fixture_shared_serving(pins, front_secret, false)
    }

    pub(crate) fn fixture_shared_serving(
        pins: &[&str],
        front_secret: Option<&str>,
        serve: bool,
    ) -> Arc<ServiceShared> {
        let mut residency = ResidencyConfig::default();
        residency.pins = pins.iter().map(|s| s.to_string()).collect();
        let peer_options = crate::peer_serve::PeerOptions {
            serve: Some(serve),
            sources: Some(Vec::new()),
            ..Default::default()
        };
        Arc::new(ServiceShared {
            pacing: Default::default(),
            #[cfg(all(test, feature = "llm"))]
            payload_gates: Default::default(),
            local_use: Mutex::new(()),
            activity: crate::activity::ActivityGate::new(crate::activity::Config { enabled:false, supported:false, ..Default::default() }),
            claude: Default::default(),
            registry: Registry::default(),
            cache_dir: std::env::temp_dir(),
            downloader: Downloader::new("http://127.0.0.1:1", None).unwrap(),
            jobs: SharedJobs::new(),
            models: Mutex::new(HashMap::new()),
            artifacts: Mutex::new(HashMap::new()),
            // A discrete card with no figures, whatever this machine has: the routes' answers
            // must not depend on the host (a Mac reports unified memory).
            #[cfg(feature = "llm")]
            llm_plans: Default::default(),
            gpu: GpuCache::fixed(crate::gpu::GpuInfo::default()),
            vram_usable: residency::UsableVram::new(None),
            front_secret: front_secret.map(str::to_string),
            lan_listening: front_secret.is_some(),
            fleet_view: Mutex::new(Arc::new(crate::fleet_report::FleetView::default())),
            job_owners: Mutex::new(HashMap::new()),
            node_id: 1,
            node_key: "f".repeat(32),
            started_ms: 0,
            residency,
            holds: residency::Holds::default(),
            voice_pinned: Default::default(),
            last_used: Mutex::new(HashMap::new()),
            fleet: crate::discovery::DEFAULT_FLEET.to_string(),
            leases: Mutex::new(crate::lease::LeaseTable::new()),
            port: 0,
            residency_claims: Mutex::new(HashMap::new()),
            peer: crate::peer_serve::PeerRuntime::resolve(
                &peer_options,
                &std::env::temp_dir(),
            ),
            realtime_sessions: Mutex::new(HashMap::new()),
            #[cfg(feature = "stt")]
            stt_sessions: Default::default(),
            ws_sessions: Mutex::new(HashMap::new()),
            web_sockets: Mutex::new(Some(HashMap::new())),
            backends: Mutex::new(HashMap::new()),
            exclusive_backends: Default::default(),
            stopped: std::sync::atomic::AtomicBool::new(false),
            routing_home: std::sync::OnceLock::new(),
        })
    }

    fn chat_fixture(model: &str, free: u64) -> Arc<ServiceShared> {
        let mut shared = fixture_shared(&[model]);
        let inner = Arc::get_mut(&mut shared).unwrap();
        inner.registry = Registry::parse(&format!(r#"{{"models":[{{"id":"{model}","domain":"text","backend":"llm","available":true,"gated":false,"files":[]}}]}}"#)).unwrap();
        inner.gpu = GpuCache::fixed(crate::gpu::GpuInfo { vram_free_mb: Some(free), ..Default::default() });
        inner.models.get_mut().unwrap().insert(model.into(), ModelTrack::Ready);
        shared
    }

    #[test]
    fn control_local_use_updates_ui_reserve_and_respects_ai_first() {
        use crate::{activity::ComputeMode, gpu_yield as gy};
        let _guard = crate::llm_context::test_settings();
        let prev = gy::set_ui_reserve_state_for_test(0, 0, false);
        let shared = chat_fixture("reserve-chat", 8192);
        let post = |body: &[u8], code, reserve| {
            let r = control_local_use(&shared, body);
            assert!(r.header.starts_with(&format!("HTTP/1.1 {code} ")), "{}", r.header);
            assert_eq!(gy::ui_reserve_mb(), reserve);
        };
        post(br#"{"use":"","ui_reserve_mb":1536}"#, 200, 1536);
        post(br#"{"use":"","ui_reserve_mb":1024}"#, 200, 1536);
        post(br#"{"mode":"ai-first","ui_reserve_mb":1536}"#, 200, 0);
        post(br#"{"use":"","ui_reserve_mb":2048}"#, 200, 0);
        assert_eq!(shared.activity.mode(), ComputeMode::AiFirst);
        shared.pacing.page().stamp(monotonic_ns());
        assert!(!shared.pacing.active());
        gy::set_ui_reserve_mb(1536);
        assert_eq!(gy::ui_reserve_mb(), 0);
        post(br#"{"mode":"auto"}"#, 200, 1536);
        post(br#"{"mode":"ai-first","ui_reserve_mb":"bad"}"#, 400, 1536);
        assert_eq!(shared.activity.mode(), ComputeMode::Automatic);
        shared.pacing.page().stamp(monotonic_ns());
        assert!(shared.pacing.active());

        gy::set_ui_reserve_state_for_test(2048, 0, false);
        post(br#"{"use":"","ui_reserve_mb":1536}"#, 200, 2048);
        post(br#"{"mode":"ai-first"}"#, 200, 0);
        post(br#"{"mode":"auto"}"#, 200, 2048);
        post(br#"{"use":"","ui_reserve_mb":1536}"#, 200, 2048);
        gy::restore_ui_reserve_state_for_test(prev);
    }

    #[test]
    fn set_llm_context_formats_caller_and_change_audit_line() {
        let mut caller = makepad_network::fleet::front::Caller::local();
        caller.client_id = "operator".into();
        caller.app = Some("hub-control".into());
        assert_eq!(context_change_log_line(&caller, Some(0), None, true, Some("job-48")),
            "[llm-context] change by hub-control (operator): context=auto, kv=unchanged, apply=true (job=job-48)");
        caller.app = None;
        assert_eq!(context_change_log_line(&caller, Some(32768), Some(crate::llm_context::KvPrecision::Q8), false, None),
            "[llm-context] change by operator: context=32768, kv=q8, apply=false");
    }

    fn relief_test_memory(model: &str, loaded: u32) -> crate::gpu_yield::LlmMemory {
        use crate::llm_context as lc;
        crate::gpu_yield::LlmMemory {
            model: model.into(), model_max_context: 262_144, context: loaded, kv: lc::kv_wanted().slug().into(),
            lanes: crate::llm_backend::configured_lane_count() as u32,
            weights_mb: 15_702, state_mb: 789, activations_mb: 512, kv_mb: 1156,
            kv_bytes_per_token: 36_992, mask_bytes_per_token: 1_024, runtime_scratch_mb: 0,
            load_cost_mb: Some(18_600), measured: true,
        }
    }

    #[test]
    fn relief_grows_auto_fitted_model_toward_model_max_without_override() {
        use crate::{gpu_yield as gy, llm_context as lc};
        let _guard = lc::test_settings();
        let model = "relief-chat";
        let loaded = 32_768;
        let memory = relief_test_memory(model, loaded);
        let to = 114_688u32;
        let free = memory.fixed_mb_for(false) + (u64::from(to) * memory.bytes_per_lane_token()).div_ceil(1 << 20)
            + gy::effective_reserve_mb(false) + gy::HEADROOM_MB + gy::RELIEF_HYSTERESIS_MB - memory.load_cost_mb.unwrap();
        let shared = chat_fixture(model, free);
        gy::note_llm_memory(memory);
        lc::set_loaded(loaded);
        let backend: Box<dyn ContentBackend> = Box::new(ResidentFixture { resident: true, loads: 0, generates: 0 });
        let generation = lc::generation();
        let backends = HashMap::from([(model.to_string(), backend)]);
        let report = run_relief_with(&shared, &backends, &shared.gpu.get());
        let ceiling = gy::context_ceiling();
        gy::clear_pending_hold();
        gy::reset_relief_state();
        gy::set_context_ceiling(None);
        lc::set_loaded(0);
        assert_eq!(ceiling, Some(to), "{report}");
        assert_eq!(lc::generation(), generation + 1);
        assert_eq!(shared.jobs.with(|s| s.pending_count()), 1, "{report}");
    }

    #[test]
    fn run_relief_respects_hysteresis_and_holds_relief_target_on_queue() {
        use crate::{backend::ModelControl, gpu_yield as gy, llm_context as lc};
        let _guard = lc::test_settings();
        let model = "relief-target-chat";
        let loaded = 32_768;
        let to = 114_688;
        let upper = 262_144;
        let memory = relief_test_memory(model, loaded);
        let held = memory.load_cost_mb.unwrap();
        let reserve = gy::effective_reserve_mb(false);
        let room_at = |window| memory.fixed_mb_for(false)
            + (u64::from(window) * memory.bytes_per_lane_token()).div_ceil(1 << 20)
            + reserve + gy::HEADROOM_MB - held;
        let free_after_relief = room_at(to) + gy::RELIEF_HYSTERESIS_MB;
        let shared = chat_fixture(model, room_at(loaded) + 200);
        set_model_state(&shared, model, ModelTrack::Loaded);
        gy::note_llm_memory(memory.clone());
        crate::control::set_model_mb(model, Some(held));
        gy::reset_relief_state();
        gy::clear_pending_hold();
        gy::set_context_ceiling(None);
        lc::set_loaded(loaded);
        let generation = lc::generation();
        let backend: Box<dyn ContentBackend> = Box::new(ResidentFixture { resident: true, loads: 0, generates: 0 });
        let backends = HashMap::from([(model.to_string(), backend)]);

        let report = run_relief_with(&shared, &backends, &shared.gpu.get());
        assert_eq!(lc::loaded(), Some(loaded), "{report}");
        assert_eq!(lc::generation(), generation, "{report}");
        assert_eq!(shared.jobs.with(|s| s.pending_count()), 0, "{report}");

        shared.gpu.note_fresh_free_mb(free_after_relief);
        let report = run_relief_with(&shared, &backends, &shared.gpu.get());
        assert_eq!(gy::context_ceiling(), Some(to), "{report}");
        assert_eq!(lc::generation(), generation + 1);
        shared.jobs.with(|s| {
            assert_eq!(s.pending_count(), 1, "{report}");
            let id = s.take_next().unwrap();
            assert!(matches!(s.take_params(&id), Some(JobParams::Generate(p)) if p.control == Some(ModelControl::Load)));
        });
        assert_eq!(gy::settle_ceiling_detailed(131_072, upper), gy::SettledCeiling { window: to, source: Some(gy::FitSource::Relief) });

        // Page in the larger KV cache with the same total desktop budget.
        let new_kv = (u64::from(to) * u64::from(memory.lanes) * memory.kv_bytes_per_token).div_ceil(1 << 20);
        let delta = new_kv - memory.kv_mb;
        let recorded = gy::note_llm_memory(gy::LlmMemory {
            context: to, kv_mb: new_kv, load_cost_mb: Some(held + delta), ..memory
        });
        lc::set_loaded(to);
        let free = free_after_relief - delta;
        shared.gpu.note_fresh_free_mb(free);
        let view = || json::parse(llm_context_json(&shared).as_bytes()).unwrap();
        assert!(view().get("fit").and_then(Value::as_u64).unwrap() < u64::from(to), "stale held MB understates the new fit");
        crate::control::set_model_mb(model, recorded.load_cost_mb);
        let info = view();
        let fit = gy::context_fit(&recorded, free, held + delta, false, lc::MIN_CONTEXT).unwrap();
        assert!(fit >= to);
        assert_eq!(info.get("loaded").and_then(Value::as_u64), Some(u64::from(to)));
        assert_eq!(info.get("fit").and_then(Value::as_u64), Some(u64::from(fit)));

        // A closed admission gate rejects a further grow. Its proposed target
        // must leave neither a pending hold nor a change in burst history.
        shared.jobs.with(|s| s.set_activity(shared.activity.clone()));
        let _ = shared.activity.set_quiet("relief-test");
        let prev_state = gy::relief_state_snapshot();
        let prev_ceiling = gy::context_ceiling();
        let jobs = shared.jobs.with(|s| s.pending_count());
        shared.gpu.note_fresh_free_mb(free + 8_192);
        let generation = lc::generation();
        let refused = run_relief_with(&shared, &backends, &shared.gpu.get());
        assert!(refused.contains("not queued"), "{refused}");
        assert_eq!(shared.jobs.with(|s| s.pending_count()), jobs);
        assert_eq!(gy::relief_state_snapshot(), prev_state);
        assert_eq!(gy::context_ceiling(), prev_ceiling);
        assert_eq!(gy::settle_ceiling_detailed(upper, upper), gy::SettledCeiling { window: upper, source: None });
        assert_eq!(lc::generation(), generation);

        gy::hold_ceiling(49_152);
        let prev_ceiling = gy::context_ceiling();
        let refused = run_relief_with(&shared, &backends, &shared.gpu.get());
        assert!(refused.contains("not queued"), "{refused}");
        assert_eq!(lc::generation(), generation);
        assert_eq!(gy::relief_state_snapshot(), prev_state);
        assert_eq!(gy::context_ceiling(), prev_ceiling);
        assert_eq!(gy::settle_ceiling_detailed(upper, upper), gy::SettledCeiling {
            window: 49_152, source: Some(gy::FitSource::YieldHold),
        });
        crate::control::set_model_mb(model, None);
        lc::set_loaded(0);
        gy::set_context_ceiling(None);
        gy::clear_pending_hold();
        gy::reset_relief_state();
    }

    #[test]
    fn post_llm_context_null_clears_override_to_auto_fit() {
        let _guard = crate::llm_context::test_settings();
        let dir = std::env::temp_dir().join(format!("hub-post-context-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let model = "unknown-context-chat";
        let mut shared = chat_fixture(model, 96_000);
        Arc::get_mut(&mut shared).unwrap().cache_dir = dir.clone();
        crate::gpu_yield::note_llm_plan(crate::gpu_yield::LlmMemory {
            model: model.into(), kv: crate::llm_context::kv_wanted().slug().into(),
            lanes: crate::llm_backend::configured_lane_count() as u32, ..Default::default()
        });
        let post = |body| {
            let response = route_post(&shared, "/llm/context", body);
            assert!(response.header.starts_with("HTTP/1.1 200"), "{}", response.header);
            json::parse(&response.body).unwrap()
        };
        let info = post(br#"{"context":32768}"#);
        assert_eq!(info.get("configured").and_then(Value::as_u64), Some(32768));
        assert_eq!(info.get("model_max"), Some(&Value::Null));
        let control = json::parse(control_json(&shared).as_bytes()).unwrap();
        assert_eq!(control.get("llm").unwrap().get("context_max"), Some(&Value::Null));
        assert_eq!(health_json(&shared).llm_context_max, None);
        assert!(dir.join("llm-context.json").is_file());
        let rev = crate::llm_context::generation();
        assert_eq!(post(br#"{"context":null}"#).get("configured"), Some(&Value::Null));
        assert_eq!(crate::llm_context::generation(), rev + 1);
        assert!(!dir.join("llm-context.json").exists());
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn get_llm_context_and_control_expose_model_max_and_fit_without_32k_or_64k_defaults() {
        let _guard = crate::llm_context::test_settings();
        let model = "planned-chat";
        let shared = chat_fixture(model, 96_000);
        let before = json::parse(llm_context_json(&shared).as_bytes()).unwrap();
        assert_eq!(before.get("model_max"), Some(&Value::Null));
        assert_eq!(before.get("fit"), Some(&Value::Null));
        crate::gpu_yield::note_llm_plan(crate::gpu_yield::LlmMemory {
            model: model.into(), model_max_context: 262_144, lanes: crate::llm_backend::configured_lane_count() as u32,
            kv: crate::llm_context::kv_wanted().slug().into(), weights_mb: 5800, state_mb: 300,
            activations_mb: 512, kv_bytes_per_token: 17408, mask_bytes_per_token: 1024, ..Default::default()
        });
        let info = json::parse(llm_context_json(&shared).as_bytes()).unwrap();
        assert_eq!(info.get("configured"), Some(&Value::Null));
        assert_eq!(info.get("model_max").and_then(Value::as_u64), Some(262_144));
        assert_eq!(info.get("fit"), info.get("model_max"));
        assert!(info.get("max").is_none());
        let control = json::parse(control_json(&shared).as_bytes()).unwrap();
        let llm = control.get("llm").unwrap();
        assert_eq!(llm.get("context"), info.get("fit"));
        assert_eq!(llm.get("context_max"), info.get("model_max"));
        assert_eq!(llm.get("context_options").and_then(Value::as_arr).unwrap().last().and_then(Value::as_u64), Some(262_144));
        assert_eq!(health_json(&shared).llm_context_max, Some(262_144));
    }

    /// `front`: (secret, client id) as the TLS front would stamp them (a
    /// node credential: no admin; client `wm` proved this machine's own key).
    pub(crate) fn request_headers(verb: &str, path: &str, front: Option<(&str, &str)>) -> HttpServerHeaders {
        let mut lines = vec![
            format!("{verb} {path} HTTP/1.1\r\n"),
            "Host: 127.0.0.1\r\n".to_string(),
        ];
        if let Some((secret, client)) = front {
            lines.push(format!("X-Makepad-Front: {secret}\r\n"));
            lines.push(format!("X-Makepad-Client: {client}\r\n"));
            lines.push("X-Makepad-Role: node\r\n".to_string());
            lines.push("X-Makepad-Admin: 0\r\n".to_string());
            lines.push(format!("X-Makepad-This-Machine: {}\r\n", u8::from(client == "wm")));
        }
        HttpServerHeaders {
            addr: "127.0.0.1:1".parse().unwrap(),
            addr_text: "127.0.0.1:1".to_string(),
            lines,
            verb: verb.to_string(),
            path: path.to_string(),
            path_no_slash: path.trim_start_matches('/').to_string(),
            search: None,
            content_length: (verb == "POST").then_some(0),
            accept_encoding: None,
            sec_websocket_key: None,
        }
    }

    #[test]
    fn pacing_is_host_only_bounded_and_obeys_ai_first() {
        let shared = fixture_shared_with_secret(&[], Some("s3cret"));
        let path = "/control/pacing";
        let remote = request_headers("POST", path, Some(("s3cret", "peer-node")));
        let wm = request_headers("POST", path, Some(("s3cret", "wm")));
        let body = br#"{"active_ns":250000000}"#;
        assert!(route_post_request(&shared, &remote, body).header.starts_with("HTTP/1.1 403"));
        for bad in [b"{}".as_slice(), br#"{"active_ns":250000001}"#, br#"{"active_ns":-1}"#] {
            assert!(route_post_request(&shared, &wm, bad).header.starts_with("HTTP/1.1 400"));
        }
        assert!(!shared.pacing.active());
        assert!(route_post_request(&shared, &wm, body).header.starts_with("HTTP/1.1 200"));
        assert!(shared.pacing.active());
        shared.pacing.ai_first.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(!shared.pacing.active());
        assert!(control_post(&shared, path, br#"{"active_ns":0}"#).is_ok());
        assert!(!shared.pacing.page().is_ui_active(monotonic_ns()));
    }

    #[test]
    fn local_use_is_set_from_this_machine_only() {
        let shared = fixture_shared_with_secret(&[], Some("s3cret"));
        let body = br#"{"mode":"unavailable","use":""}"#;
        // A fleet credential of another machine, even stamped from this machine's address.
        let mut remote = request_headers("POST", "/control/local-use", Some(("s3cret", "peer-node")));
        remote.lines.push("X-Makepad-Peer: 127.0.0.1\r\n".to_string());
        assert!(route_post_request(&shared, &remote, body).header.starts_with("HTTP/1.1 403"));
        assert!(shared.activity.allows_work(), "a refused request changes nothing");
        // Without the front's secret it is no caller at all.
        let forged = request_headers("POST", "/control/local-use", Some(("guess", "wm")));
        assert!(route_post_request(&shared, &forged, body).header.starts_with("HTTP/1.1 401"));
        // The hosting WM (this machine's own credential), from its LAN address.
        let mut wm = request_headers("POST", "/control/local-use", Some(("s3cret", "wm")));
        wm.lines.push("X-Makepad-Peer: 192.0.2.89\r\n".to_string());
        assert!(route_post_request(&shared, &wm, br#"{"mode":"auto","use":"gaming"}"#).header.starts_with("HTTP/1.1 200"));
        assert_eq!(shared.activity.refusal().as_deref(), Some("local-use: gaming"));
        assert!(route_post_request(&shared, &wm, br#"{"mode":"nope"}"#).header.starts_with("HTTP/1.1 400"));
        assert!(route_post_request(&shared, &wm, br#"{"use":""}"#).header.starts_with("HTTP/1.1 200"));
        assert!(!shared.activity.gaming(), "the game ended");
        assert_eq!(shared.activity.mode(), crate::activity::ComputeMode::Automatic, "only `use` changed: the mode stayed");
    }

    #[test]
    fn loopback_node_serves_its_machine_without_credentials() {
        let shared = fixture_shared(&[]);
        let jobs = route_get_request(&shared, &request_headers("GET", "/jobs", None));
        assert!(jobs.header.starts_with("HTTP/1.1 200"));

        let post = request_headers("POST", "/not-an-endpoint", None);
        let response = route_post_request(&shared, &post, b"{}");
        assert!(response.header.starts_with("HTTP/1.1 404"));

        let health = route_get_request(&shared, &request_headers("GET", "/health", None));
        let health_text = String::from_utf8(health.body).unwrap();
        assert!(health_text.contains("\"auth_required\":false"));
        // LocalService uses lenient decoding, so older hubs and additive
        // fields remain interoperable.
        let health = HealthJson::deserialize_json_lenient(&health_text).unwrap();
        assert!(health.serving_fleet.is_some());
        assert_eq!(health.lan_listening, Some(false));
        assert!(matches!(health.role.as_deref(), Some("user" | "server")));

        use crate::fleet_report::{FleetJson, FleetModelJson, FleetPeerJson, FleetView};
        *shared.fleet_view.lock().unwrap() = Arc::new(FleetView {
            sampled_at: None,
            peers: vec![FleetPeerJson {
                name: "peer".into(), addr: "https://192.0.2.8:8123".into(), answers: true,
                models: vec![FleetModelJson { id: "trellis-2".into(), state: "ready".into() }], heard_s: 7,
            }, FleetPeerJson {
                name: "silent".into(), addr: "https://192.0.2.9:8123".into(), answers: false,
                models: vec![], heard_s: 9,
            }],
        });
        // Repeated GETs read only this injected cache; no listener or probe
        // is started by a request, even when a peer does not answer.
        for _ in 0..2 {
            let response = route_get_request(&shared, &request_headers("GET", "/fleet", None));
            assert!(response.header.starts_with("HTTP/1.1 200"));
            let view = FleetJson::deserialize_json(&String::from_utf8(response.body).unwrap()).unwrap();
            assert_eq!(Some(view.serving_fleet), health.serving_fleet);
            assert!(!view.lan_listening);
            assert_eq!(view.networked_ai_hub, makepad_network::netconfig::networked_ai_hub());
            assert_eq!(view.peers.len(), 2);
            assert_eq!(view.peers[0].name, "peer");
            assert_eq!(view.peers[0].addr, "https://192.0.2.8:8123");
            assert!(view.peers[0].answers);
            assert_eq!(view.peers[0].models[0].id, "trellis-2");
            assert_eq!(view.peers[0].models[0].state, "ready");
            assert_eq!(view.peers[0].heard_s, 7);
            assert!(!view.peers[1].answers);
            assert!(view.peers[1].models.is_empty());
        }
    }

    #[test]
    fn stems_sized_posts_are_admitted_only_on_job_endpoints() {
        use std::io::{Read, Write};
        use std::net::TcpStream;

        let wav_bytes = 44 + 44_100u64 * 60 * 20 * 4;
        let stems_body_bytes = wav_bytes.div_ceil(3) * 4 + 4096;
        assert!(stems_body_bytes > POST_MAX_SIZE);
        assert!(stems_body_bytes <= MAX_JOB_BODY_BYTES);

        // A port probed and released can be taken before the server binds it: try again on a fresh one.
        let (addr, request_rx, _server) = (0..50)
            .find_map(|_| {
                let probe = TcpListener::bind(("127.0.0.1", 0)).unwrap();
                let addr = probe.local_addr().unwrap();
                drop(probe);
                let (request_tx, request_rx) = mpsc::channel();
                start_http_server(HttpServer {
                    listen_address: addr,
                    request: request_tx,
                    post_max_size: POST_MAX_SIZE,
                    post_max_size_overrides: job_body_size_overrides(),
                    pre_admit_posts: true,
                    client_ip_resolver: None,
                    trusted_proxy: None,
                    allowed_methods: None,
                })
                .map(|server| (addr, request_rx, server))
            })
            .expect("no free port for the test server");

        let handler = std::thread::spawn(move || {
            let HttpServerRequest::PostPending { headers, body, .. } = request_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("large job POST was not admitted")
            else {
                panic!("job POST bypassed pre-admission");
            };
            assert_eq!(headers.path, "/generate");
            assert_eq!(body.content_length, stems_body_bytes as usize);
            body.reject(HttpServerResponse::new(
                "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string(),
                Vec::new(),
            ));
        });

        let request = |path: &str| {
            let mut stream = TcpStream::connect(addr).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            write!(
                stream,
                "POST {path} HTTP/1.1\r\nHost: test\r\nContent-Length: {stems_body_bytes}\r\n\r\n"
            )
            .unwrap();
            stream.flush().unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).unwrap();
            response
        };
        assert!(request("/generate").starts_with("HTTP/1.1 204"));
        handler.join().unwrap();
        assert!(request("/other").starts_with("HTTP/1.1 413"));
    }

    #[test]
    fn behind_the_front_only_stamped_requests_get_in() {
        const SECRET: &str = "front-secret";
        let shared = fixture_shared_with_secret(&[], Some(SECRET));
        // Nothing is open: health and blobs included.
        for path in ["/health", "/fleet", "/jobs"] {
            let r = route_get_request(&shared, &request_headers("GET", path, None));
            assert!(r.header.starts_with("HTTP/1.1 401 Unauthorized"), "{path}");
        }
        let blob = request_headers("GET", &format!("{}{}", crate::peer_serve::BLOB_PATH_PREFIX, "a".repeat(64)), None);
        assert!(caller_of(&shared, &blob).is_none());
        // A guessed front secret is not the front.
        let forged = route_get_request(&shared, &request_headers("GET", "/jobs", Some(("guess", "someone"))));
        assert!(forged.header.starts_with("HTTP/1.1 401 Unauthorized"));
        let ok = route_get_request(&shared, &request_headers("GET", "/jobs", Some((SECRET, "someone"))));
        assert!(ok.header.starts_with("HTTP/1.1 200 OK"));
        let health = route_get_request(&shared, &request_headers("GET", "/health", Some((SECRET, "someone"))));
        let health = String::from_utf8(health.body).unwrap();
        assert!(health.contains("\"auth_required\":true"));
        assert_eq!(HealthJson::deserialize_json_lenient(&health).unwrap().lan_listening, Some(true));
        let fleet = route_get_request(&shared, &request_headers("GET", "/fleet", Some((SECRET, "peer-node"))));
        assert!(fleet.header.starts_with("HTTP/1.1 200 OK"));
        assert!(crate::fleet_report::FleetJson::deserialize_json(&String::from_utf8(fleet.body).unwrap()).unwrap().lan_listening);
        let post = route_post_request(&shared, &request_headers("POST", "/not-an-endpoint", None), b"{}");
        assert!(post.header.starts_with("HTTP/1.1 401 Unauthorized"));
    }

    /// A real listener with the route loop behind it: `run` gets its port and a function that
    /// sends one raw request and returns the whole answer. Both stop when `run` returns.
    pub(super) fn with_served(shared: &Arc<ServiceShared>, run: impl FnOnce(u16, &dyn Fn(&str) -> String)) {
        use std::io::{Read, Write};
        // A port probed and released can be taken before the server binds it: try again on a fresh one.
        let (addr, request_rx, server) = (0..50)
            .find_map(|_| {
                let probe = TcpListener::bind(("127.0.0.1", 0)).unwrap();
                let addr = probe.local_addr().unwrap();
                drop(probe);
                let (request_tx, request_rx) = mpsc::channel();
                start_http_server(HttpServer {
                    listen_address: addr,
                    request: request_tx,
                    post_max_size: POST_MAX_SIZE,
                    post_max_size_overrides: job_body_size_overrides(),
                    pre_admit_posts: false,
                    client_ip_resolver: None,
                    trusted_proxy: None,
                    allowed_methods: None,
                })
                .map(|server| (addr, request_rx, server))
            })
            .expect("no free port for the test server");
        let route_shared = shared.clone();
        let route = std::thread::spawn(move || route_loop(route_shared, request_rx, addr));
        let exchange = |request: &str| {
            let mut stream = std::net::TcpStream::connect(addr).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            stream.write_all(request.as_bytes()).unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).unwrap();
            response
        };
        run(addr.port(), &exchange);
        server.stop();
        server.join().unwrap();
        route.join().unwrap();
    }

    /// A page in a browser on the machine can reach a loopback hub: a cross-site POST, a
    /// preflight, a name rebound to 127.0.0.1. Apps send no Origin and dial a loopback host.
    /// The lease table stands for a side effect: a refused `/bye` must leave it alone.
    #[test]
    fn a_web_page_cannot_drive_the_loopback_hub() {
        let shared = fixture_shared(&[]);
        let lease = crate::lease::Origin { node_key: "origin-a".into(), epoch: 1 };
        shared.leases.lock().unwrap().register("job-1", lease, crate::jobs::now_ms());
        with_served(&shared, |port, exchange| {
            let bye = |extra: &str| {
                let body = r#"{"origin_key":"origin-a"}"#;
                exchange(&format!("POST /bye HTTP/1.1\r\n{extra}Content-Type: text/plain\r\nContent-Length: {}\r\n\r\n{body}", body.len()))
            };
            let get = |extra: &str| exchange(&format!("GET /health HTTP/1.1\r\n{extra}\r\n"));
            let held = || shared.leases.lock().unwrap().len();

            let foreign = bye(&format!("Host: 127.0.0.1:{port}\r\nOrigin: https://evil.example\r\n"));
            assert!(foreign.starts_with("HTTP/1.1 403 Forbidden"), "a foreign page's POST: {foreign}");
            let sandboxed = bye(&format!("Host: 127.0.0.1:{port}\r\nOrigin: null\r\n"));
            assert!(sandboxed.starts_with("HTTP/1.1 403"), "a sandboxed frame's POST: {sandboxed}");
            let rebound = bye(&format!("Host: evil.example:{port}\r\n"));
            assert!(rebound.starts_with("HTTP/1.1 403"), "a rebound name's POST: {rebound}");
            assert_eq!(held(), 1, "no refused request reached /bye");

            let preflight = exchange(&format!(
                "OPTIONS /generate HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://evil.example\r\nAccess-Control-Request-Method: POST\r\nAccess-Control-Request-Headers: content-type\r\n\r\n"
            ));
            assert!(preflight.starts_with("HTTP/1.1 403"), "a foreign preflight: {preflight}");
            assert!(!preflight.to_ascii_lowercase().contains("access-control-allow"), "a foreign preflight is allowed nothing: {preflight}");
            assert!(get(&format!("Host: evil.example:{port}\r\n")).starts_with("HTTP/1.1 403"), "a rebound name's GET");
            assert!(get(&format!("Host: 127.0.0.1:{port}\r\nOrigin: https://evil.example\r\n")).starts_with("HTTP/1.1 403"), "a foreign page's GET");
            assert!(get("Connection: close\r\n").starts_with("HTTP/1.1 403"), "a request with no Host");

            // Apps: no Origin, a loopback Host; and a page the hub itself serves (a loopback Origin).
            for host in [format!("127.0.0.1:{port}"), format!("localhost:{port}"), "127.0.0.1".to_string(), format!("[::1]:{port}")] {
                let answer = get(&format!("Host: {host}\r\n"));
                assert!(answer.starts_with("HTTP/1.1 200"), "an app dialling {host}: {answer}");
            }
            assert!(get(&format!("Host: 127.0.0.1:{port}\r\nOrigin: http://localhost:{port}\r\n")).starts_with("HTTP/1.1 200"));
            let body = r#"{"model":"unloaded-room-test","domain":"chat","max_tokens":64,"chat_messages":[{"role":"user","text":"look","images":[{"key":"0000000000000001","w":1,"h":1}]}]}"#;
            let answer = exchange(&format!("POST /chat/room HTTP/1.1\r\nHost: localhost:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()));
            let (_, json) = answer.split_once("\r\n\r\n").expect("the room worker must answer the original HTTP request");
            let room = ChatMeasure::deserialize_json(json).expect("room must accept a job body with picture descriptors");
            assert_eq!((room.sees.as_str(), room.reserve, room.fits), ("unknown", 64, None), "an unloaded model must still report its reserve without guessing a fit");
            let app = bye(&format!("Host: localhost:{port}\r\n"));
            assert!(app.starts_with("HTTP/1.1 200") && app.contains("\"cancelled\":1"), "an app's /bye: {app}");
            assert_eq!(held(), 0, "the app's /bye ran");
        });
    }

    /// While a picture validates and an artifact reads, each on its own worker, light routes
    /// answer; a bye waits behind the generate whose lease it must see.
    #[cfg(feature = "llm")]
    #[test]
    fn health_answers_during_picture_validation_and_artifact_read_and_bye_follows_generate() {
        let mut shared = fixture_shared(&[]);
        Arc::get_mut(&mut shared).unwrap().registry = Registry::parse(r#"{"models":[{
            "id":"picture-chat","domain":"text","backend":"llm","available":true,"gated":false,
            "files":[{"repo":"","path":"","role":"mmproj","cache_as":"tower","local":true,"optional":true}]
        }]}"#).expect("the fixture must describe a chat model that admits pictures");

        let png = crate::testpattern::encode_png_rgb8(&[1, 2, 3], 1, 1).unwrap();
        let path = std::env::temp_dir().join(format!("hub-route-artifact-{}", std::process::id()));
        std::io::Write::write_all(&mut fs::File::create_new(&path).unwrap(), &png).unwrap();
        let digest = crate::sha256::sha256_hex(&png);
        shared.artifacts.lock().unwrap().insert("picture".into(), ArtifactMeta {
            path: path.clone(), bytes: None, content_type: "image/png".into(),
            sha256: digest.clone(), byte_len: png.len() as u64, local_only: false,
        });
        let (validating, allow_generate) = shared.payload_gates.generate.arm();
        let (reading, allow_read) = shared.payload_gates.artifact.arm();
        let (tx, rx) = mpsc::channel();
        let route_shared = shared.clone();
        let route = std::thread::spawn(move || route_loop(route_shared, rx, ([127, 0, 0, 1], 0).into()));
        let request = |path: &str, body: Option<Vec<u8>>| {
            let (reply, receive) = mpsc::channel();
            let message = match body {
                Some(body) => HttpServerRequest::Post { headers: request_headers("POST", path, None), body, response: reply },
                None => HttpServerRequest::Get { headers: request_headers("GET", path, None), response_sender: reply },
            };
            tx.send(message).unwrap();
            receive
        };
        let with_image = |image: &str| format!(
            r#"{{"model":"picture-chat","origin_key":"chat","chat_messages":[{{"role":"user","text":"describe","images":["{image}"]}}]}}"#
        ).into_bytes();
        let encode = |bytes: &[u8]| String::from_utf8(makepad_base64::base64_encode(bytes, &makepad_base64::BASE64_STANDARD)).unwrap();
        let generate = request("/generate", Some(with_image(&encode(&png))));
        assert_eq!(validating.recv().unwrap(), "generate-payload", "picture validation must run on its own worker");
        let artifact = request("/artifact/picture", None);
        assert_eq!(reading.recv().unwrap(), "artifact-body", "the disk read must run independently of picture validation");
        let bye = request("/bye", Some(br#"{"origin_key":"chat"}"#.to_vec()));
        let health = request("/health", None).recv().expect("health must answer with both payload workers held");
        assert!(health.header.starts_with("HTTP/1.1 200 OK"), "health must succeed with both payload workers held");
        assert!(matches!(generate.try_recv(), Err(mpsc::TryRecvError::Empty)), "the picture request must still be validating");
        assert!(matches!(artifact.try_recv(), Err(mpsc::TryRecvError::Empty)), "the artifact response must still be waiting for its read");
        assert!(matches!(bye.try_recv(), Err(mpsc::TryRecvError::Empty)), "bye must wait for the earlier generate to register its lease");

        // Discard unlinks the file. A GET already admitted must still serve its open handle.
        fs::remove_file(&path).unwrap();
        allow_read.send(()).unwrap();
        let check_reply = |actual: HttpServerResponse, expected: HttpServerResponse, property: &str| {
            assert_eq!(actual.header, expected.header, "{property}: response headers");
            assert_eq!(actual.body, expected.body, "{property}: response body");
        };
        check_reply(artifact.recv().unwrap(), artifact_response("image/png", &digest, png.clone()),
            "the open artifact must survive removal and retain its digest and bytes");
        allow_generate.send(()).unwrap();
        check_reply(generate.recv().unwrap(), ok_json(GenerateResponseJson {
            job_id: Some("job-1".into()), error: None, think_open: Some(false),
        }.serialize_json()), "a valid picture must receive the usual generate response");
        check_reply(bye.recv().unwrap(), ok_json(ByeResponseJson { cancelled: 1 }.serialize_json()),
            "bye must report the job created by the held generate");
        assert_eq!(shared.jobs.with(|store| store.status_json("job-1").unwrap().state), "cancelled",
            "bye must actually cancel the newly leased job");

        let broken = &png[..8]; // PNG signature, but no decodable frame.
        let b64 = encode(broken);
        let reason = crate::vision_backend::decode_image_rgb8(broken).unwrap_err();
        let refused = request("/generate", Some(with_image(&b64))).recv().unwrap();
        check_reply(refused, error_json(400, format!("picture {}: {reason}", chat_image_key(&b64))),
            "an undecodable picture must retain its validation 400 and decoder message");
        assert_eq!(shared.jobs.with(|store| store.pending_count()), 0, "a refused picture must never enqueue a job");
        drop(tx);
        route.join().expect("the route loop must drain and join its workers");
    }

    /// The gate covers the websocket upgrade, and a request the fleet front stamped keeps the
    /// Host the fleet client dialled and passes, where the same Host without the stamp does not.
    #[test]
    fn the_gate_covers_websockets_and_lets_the_fleet_front_through() {
        const SECRET: &str = "front-secret";
        // Sends GETs and websocket upgrades (id, whether a page's) through the route loop: the GETs'
        // status lines, and whether each upgrade was closed at once.
        let open = |shared: &Arc<ServiceShared>, headers: Vec<HttpServerHeaders>, sockets: Vec<(u64, bool)>| {
            let (tx, rx) = mpsc::channel();
            let route_shared = shared.clone();
            let addr = SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, shared.port));
            let route = std::thread::spawn(move || route_loop(route_shared, rx, addr));
            let mut answers = Vec::new();
            for headers in headers {
                let (to, from) = mpsc::channel();
                tx.send(HttpServerRequest::Get { headers, response_sender: to }).unwrap();
                answers.push(from.recv_timeout(Duration::from_secs(5)).expect("an answer").header);
            }
            let mut closed = Vec::new();
            for (id, from_page) in sockets {
                let (to, from) = mpsc::channel();
                let mut headers = request_headers("GET", "/realtime/job-1", None);
                if from_page {
                    headers.lines.push("Origin: https://evil.example\r\n".to_string());
                }
                tx.send(HttpServerRequest::ConnectWebSocket { web_socket_id: id, headers, response_sender: to }).unwrap();
                closed.push(from.recv_timeout(Duration::from_secs(5)).expect("a close") == WebSocketOut::Close);
            }
            drop(tx);
            route.join().unwrap();
            (answers, closed)
        };
        let host = |mut headers: HttpServerHeaders, host: &str| {
            headers.lines[1] = format!("Host: {host}\r\n");
            headers
        };

        // A loopback hub: the page's upgrade (id 2) is never registered; the app's (id 1) is.
        let shared = fixture_shared(&[]);
        let (_, closed) = open(&shared, Vec::new(), vec![(1, false), (2, true)]);
        assert_eq!(closed, [true, true], "both are closed: there is no session behind either");
        let registered = shared.web_sockets.lock().unwrap().as_ref().unwrap().keys().copied().collect::<Vec<_>>();
        assert_eq!(registered, [1], "only the app's upgrade reached the routes");

        // A fleet hub: the stamped request keeps its dialled Host and a fleet client's headers.
        let shared = fixture_shared_with_secret(&[], Some(SECRET));
        let stamped = |name: &str| request_headers("GET", "/jobs", Some((SECRET, name)));
        let (answers, _) = open(
            &shared,
            vec![
                host(stamped("someone"), "192.0.2.5:8765"),
                host(stamped("someone"), "mac.local:8765"),
                host(request_headers("GET", "/jobs", None), "192.0.2.5:8765"),
                host(request_headers("GET", "/jobs", Some(("guess", "someone"))), "192.0.2.5:8765"),
                request_headers("GET", "/jobs", None),
            ],
            Vec::new(),
        );
        let status = |header: &String| header.split_whitespace().nth(1).unwrap_or("").to_string();
        let statuses = answers.iter().map(status).collect::<Vec<_>>();
        assert_eq!(statuses, ["200", "200", "403", "403", "401"], "stamped: in whatever Host it dialled; unstamped or forged: a non-loopback Host is refused, a loopback one is unauthorised");
    }

    /// The blob endpoint's answer for `caller` (no peer ticket sent).
    fn blob_status(shared: &Arc<ServiceShared>, pool: Option<&RouteWorker>, caller: &makepad_network::fleet::front::Caller) -> String {
        let headers = request_headers("GET", &format!("{}{}", crate::peer_serve::BLOB_PATH_PREFIX, "a".repeat(64)), None);
        let (tx, rx) = std::sync::mpsc::channel();
        crate::peer_serve::route_blob(shared, pool, &headers, caller, tx);
        let response = rx.recv_timeout(std::time::Duration::from_secs(5)).expect("a response");
        response.header.lines().next().unwrap_or("").to_string()
    }

    #[test]
    fn paired_phones_fetch_blobs_without_a_peer_ticket_nodes_still_need_one() {
        let shared = fixture_shared_serving(&[], Some("front-secret"), true);
        let pool = shared.peer.start_pool();
        let status = |caller| blob_status(&shared, pool.as_ref(), caller);
        let phone = makepad_network::fleet::front::Caller { client_id: "phone".into(), role: makepad_network::fleet::id::Role::Paired, admin: false, this_machine: false, app: None };
        let lan = makepad_network::fleet::front::Caller { client_id: "someone".into(), role: makepad_network::fleet::id::Role::Device, admin: true, this_machine: false, app: None };
        let node = makepad_network::fleet::front::Caller { client_id: "box".into(), role: makepad_network::fleet::id::Role::Node, admin: false, this_machine: false, app: None };
        // The paired phone passes the gate and reaches the digest allow-list
        // (nothing verified in this fixture): 404, not 401/403.
        assert!(status(&phone).contains("404"), "{}", status(&phone));
        // Everyone else (the admin Mac included) still needs the node-to-node
        // transfer secret and a ticket: refused before the allow-list (this fixture has no secret).
        for caller in [&lan, &node] {
            let status = status(caller);
            assert!(status.contains("401") || status.contains("403"), "{status}");
        }
        pool.unwrap().close();
        // An operator who turned serving off turns it off for paired phones too.
        let off = fixture_shared_serving(&[], Some("front-secret"), false);
        assert!(blob_status(&off, off.peer.start_pool().as_ref(), &phone).contains("403"));
        // Without a front stamp (no fleet credential) nothing gets in.
        let headers = request_headers("GET", &format!("{}{}", crate::peer_serve::BLOB_PATH_PREFIX, "a".repeat(64)), None);
        assert!(caller_of(&shared, &headers).is_none());
    }

    /// The two claude-cli switches: each admits only its own scope, each request stamps only
    /// its own clock, and the control picture shows both.
    #[test]
    fn each_claude_switch_admits_only_its_own_scope() {
        let mut shared = fixture_shared(&[]);
        Arc::get_mut(&mut shared).unwrap().registry = Registry { models: vec![crate::claude_cli::model_spec()] };
        let node = makepad_network::fleet::front::Caller { client_id: "box".into(), role: makepad_network::fleet::id::Role::Node, admin: false, this_machine: false, app: None };
        let body = br#"{"model":"claude-cli","domain":"chat","chat_messages":[{"role":"user","text":"hi"}]}"#;
        let lan_refused = |shared: &Arc<ServiceShared>| {
            let r = route_generate(shared, &node, body);
            r.header.starts_with("HTTP/1.1 503") && String::from_utf8_lossy(&r.body).contains("claude-off-lan")
        };
        assert!(lan_refused(&shared) && !intake_serving(&shared), "both switches start off");
        shared.claude.set(false, true);
        assert!(intake_serving(&shared), "the PR-review switch lets the intake credential's reviews in");
        assert!(lan_refused(&shared), "and not the fleet's claude-cli use");
        shared.claude.set(true, false);
        assert!(!lan_refused(&shared), "the LAN switch lets the fleet's use past its gate");
        assert!(!intake_serving(&shared), "and not the PR reviews");
        assert_eq!((shared.claude.used_ms(false).is_some(), shared.claude.used_ms(true)), (true, None), "the LAN use stamped the LAN clock alone");
        shared.claude.used(true, 5);
        assert_eq!(shared.claude.used_ms(true), Some(5), "a review stamps its own clock");
        let control = json::parse(control_json(&shared).as_bytes()).unwrap();
        let switch = |name: &str| control.get("claude").and_then(|c| c.get(name)).and_then(|s| s.get("on")).and_then(Value::as_bool);
        assert_eq!((switch("lan"), switch("intake")), (Some(true), Some(false)), "the control picture shows both switches");
        let registry_without = fixture_shared(&[]);
        registry_without.claude.set(true, true);
        assert!(!intake_serving(&registry_without), "a hub that does not serve claude-cli answers no review, switch or not");
    }

    #[test]
    fn paired_phones_read_only_their_own_jobs() {
        let shared = fixture_shared(&[]);
        shared.job_owners.lock().unwrap().insert("job-7".into(), "phone".into());
        let phone = makepad_network::fleet::front::Caller { client_id: "phone".into(), role: makepad_network::fleet::id::Role::Paired, admin: false, this_machine: false, app: None };
        let other = makepad_network::fleet::front::Caller { client_id: "tablet".into(), role: makepad_network::fleet::id::Role::Paired, admin: false, this_machine: false, app: None };
        let lan = makepad_network::fleet::front::Caller { client_id: "someone".into(), role: makepad_network::fleet::id::Role::Device, admin: true, this_machine: false, app: None };
        for path in ["/job/job-7", "/artifact/job-7-0", "/realtime/job-7"] {
            assert!(may_read(&shared, &phone, path), "{path}");
            assert!(!may_read(&shared, &other, path), "{path}");
            assert!(may_read(&shared, &lan, path), "{path}");
        }
        assert!(!may_read(&shared, &phone, "/job/job-8"));
        assert!(may_read(&shared, &other, "/health"));
        // an intake credential reads only its own jobs, whatever role it was issued with
        shared.job_owners.lock().unwrap().insert("job-9".into(), "intake".into());
        let intake = makepad_network::fleet::front::Caller { client_id: "intake".into(), role: makepad_network::fleet::id::Role::Device, admin: false, this_machine: false, app: None };
        for path in ["/job/job-9", "/artifact/job-9-0", "/realtime/job-9"] {
            assert!(may_read(&shared, &intake, path), "intake reads its own {path}");
        }
        for path in ["/job/job-7", "/artifact/job-7-0", "/realtime/job-7"] {
            assert!(!may_read(&shared, &intake, path), "intake does not read another client's {path}");
        }
    }

    #[test]
    fn leases_and_cancel_belong_to_their_client() {
        let shared = fixture_shared(&[]);
        let alice = makepad_network::fleet::front::Caller { client_id: "alice".into(), role: makepad_network::fleet::id::Role::Node, admin: false, this_machine: false, app: None };
        let mallory = makepad_network::fleet::front::Caller { client_id: "mallory".into(), role: makepad_network::fleet::id::Role::Node, admin: false, this_machine: false, app: None };
        let origin = crate::lease::Origin { node_key: scoped_origin(&alice, "origin-a"), epoch: 1 };
        shared.leases.lock().unwrap().register("job-1", origin, crate::jobs::now_ms());
        shared.job_owners.lock().unwrap().insert("job-1".into(), "alice".into());
        // Mallory names Alice's origin key (it is public): nothing happens.
        let bye = route_post_by(&shared, &mallory, "/bye", br#"{"origin_key":"origin-a"}"#);
        assert!(String::from_utf8(bye.body).unwrap().contains("\"cancelled\":0"));
        let renew = route_post_by(&shared, &mallory, "/job/job-1/keepalive", br#"{"origin_key":"origin-a","origin_epoch":1}"#);
        assert!(String::from_utf8(renew.body).unwrap().contains("wrong-owner"));
        let cancel = route_post_by(&shared, &mallory, "/job/job-1/cancel", b"");
        assert!(cancel.header.starts_with("HTTP/1.1 403"));
        // Alice's own renewal still works.
        let renew = route_post_by(&shared, &alice, "/job/job-1/keepalive", br#"{"origin_key":"origin-a","origin_epoch":1}"#);
        assert!(String::from_utf8(renew.body).unwrap().contains("\"renewed\":true"));
    }

    fn fixture(resident: bool) -> Box<dyn ContentBackend> {
        Box::new(ResidentFixture {
            resident,
            loads: 0,
            generates: 0,
        })
    }

    /// The invariant that makes two admission classes on one GPU safe.
    ///
    /// With one class it held for free — the only running job was the one
    /// asking to load. With two, a heavy job can admit itself while a chat
    /// turn is mid-reply, and evicting under it tears down the session that
    /// turn is talking to. The turn then fails with "llm worker dropped the
    /// reply", which names neither the eviction nor the job that caused it.
    #[test]
    fn eviction_never_takes_a_model_with_a_job_running_on_it() {
        let shared = fixture_shared(&[]);
        let backends = HashMap::from([
            ("busy".to_string(), fixture(true)),
            ("idle".to_string(), fixture(true)),
        ]);

        // Nothing running: both are candidates, so the filter is not just
        // rejecting everything.
        let candidates = resident_others_lru(&shared, &backends, "keep");
        assert!(candidates.contains(&"busy".to_string()));
        assert!(candidates.contains(&"idle".to_string()));

        // A turn running on "busy" takes it off the table, and only it.
        let running = shared
            .jobs
            .with(|store| {
                store.submit_as(
                    crate::jobs::JobParams::Generate(crate::jobs::tests::generate_params("busy")),
                    crate::jobs::QueuePolicy::Queue,
                    crate::jobs::JobClass::Chat,
                )
            })
            .expect("submit");
        shared
            .jobs
            .with(|store| store.take_next_of(crate::jobs::JobClass::Chat));
        let candidates = resident_others_lru(&shared, &backends, "keep");
        assert!(
            !candidates.contains(&"busy".to_string()),
            "a model serving a turn must never be an eviction candidate"
        );
        assert!(
            candidates.contains(&"idle".to_string()),
            "and an idle resident must still be one"
        );

        // And it comes back the moment the turn ends.
        shared.jobs.with(|store| store.finish(&running, Vec::new()));
        assert!(resident_others_lru(&shared, &backends, "keep").contains(&"busy".to_string()));
    }

    #[test]
    fn admission_retires_every_other_truthful_resident() {
        let shared = fixture_shared(&[]);
        let backends = HashMap::from([
            ("keep".to_string(), fixture(true)),
            ("old-a".to_string(), fixture(true)),
            ("old-b".to_string(), fixture(true)),
            ("cold".to_string(), fixture(false)),
        ]);
        let spec = ModelSpec { on_demand: Vec::new(), host_load: None,
            id: "keep".into(),
            domain: crate::registry::Domain::Image,
            backend: "testpattern".into(),
            available: true,
            gated: false,
            vram_gb: None, // byte gate skipped: this pins the retire semantics
            min_vram_gb: None,
            min_compute_cap: None,
            note: None,
            license: None,
            files: Vec::new(),
        };
        let cancel = crate::backend::CancelToken::new();
        *shared.backends.lock().unwrap() = backends;
        admit_for_load(&shared, &spec, "job-x", &cancel).unwrap();
        let backends = shared.backends.lock().unwrap();
        assert!(backends["keep"].is_resident());
        assert!(!backends["old-a"].is_resident());
        assert!(!backends["old-b"].is_resident());
        assert!(!backends["cold"].is_resident());
        // Retired models are Ready (warm-from-disk), not errored.
        let models = shared.models.lock().unwrap();
        assert!(matches!(models.get("old-a"), Some(ModelTrack::Ready)));
        assert!(matches!(models.get("old-b"), Some(ModelTrack::Ready)));
    }

    #[test]
    fn models_marks_a_permanently_unadmittable_model_too_small() {
        let mut shared = fixture_shared(&[]);
        let inner = Arc::get_mut(&mut shared).unwrap();
        inner.registry.models.push(ModelSpec { on_demand: Vec::new(), host_load: None,
            id: "flux2-dev".into(),
            domain: crate::registry::Domain::Image,
            backend: "testpattern".into(),
            available: true,
            gated: false,
            vram_gb: Some(29.0),
            min_vram_gb: None,
            min_compute_cap: None,
            note: None,
            license: None,
            files: Vec::new(),
        });
        inner
            .models
            .get_mut()
            .unwrap()
            .insert("flux2-dev".into(), ModelTrack::Ready);
        inner.vram_usable = residency::UsableVram::new(Some(30_000));

        let model = |shared: &Arc<ServiceShared>| {
            models_json(shared).models.into_iter().find(|model| model.id == "flux2-dev").unwrap()
        };
        // The fixture's card is discrete: a model that needs more than it can ever free is
        // refused for good, and says why.
        let discrete = model(&shared);
        assert!(!discrete.available, "a discrete card too small for the model must not advertise it");
        assert_eq!(discrete.state, MODEL_STATE_TOO_SMALL, "a discrete card too small for the model: state");
        assert_eq!(
            discrete.note.as_deref(),
            Some("needs 31744 MB, this card can free 30000"),
            "a discrete card too small for the model: note"
        );
        // Unified memory's figures are advisory (they size and evict, never refuse): the same
        // model on the same figures stays available.
        Arc::get_mut(&mut shared).unwrap().gpu =
            GpuCache::fixed(crate::gpu::GpuInfo { unified: true, ..Default::default() });
        let unified = model(&shared);
        assert!(unified.available, "unified memory must not refuse the model: {:?}", unified.unavailable_reason);
        assert_eq!(unified.state, MODEL_STATE_READY, "unified memory: state");
        assert_eq!(unified.note, None, "unified memory: no too-small note");
    }

    /// The lease lifecycle over the wire (aicore §8): a renewed job stays,
    /// silence is reaped through the same teardown as an explicit cancel, a
    /// restarted origin kills its previous incarnation's leases, and bye
    /// releases everything at once.
    #[test]
    fn leases_renew_reap_restart_and_bye_over_the_routes() {
        use crate::lease::Origin;
        let shared = fixture_shared(&[]);
        let now = crate::jobs::now_ms();
        let origin = Origin { node_key: "origin-a".into(), epoch: 1 };
        shared.leases.lock().unwrap().register("job-1", origin, now);

        // One beat: renewed.
        let ok = route_post(
            &shared,
            "/job/job-1/keepalive",
            br#"{"origin_key":"origin-a","origin_epoch":1}"#,
        );
        let body = String::from_utf8(ok.body).unwrap();
        assert!(body.contains("\"renewed\":true"), "{body}");

        // Unknown job: an ordinary re-pick signal, not an HTTP error.
        let unknown = route_post(
            &shared,
            "/job/job-zz/keepalive",
            br#"{"origin_key":"origin-a","origin_epoch":1}"#,
        );
        let body = String::from_utf8(unknown.body).unwrap();
        assert!(body.contains("unknown-job"), "{body}");

        // A new epoch under the same key is the restart signal: the old
        // incarnation's lease dies before the new beat is considered.
        let restarted = route_post(
            &shared,
            "/job/job-1/keepalive",
            br#"{"origin_key":"origin-a","origin_epoch":2}"#,
        );
        let body = String::from_utf8(restarted.body).unwrap();
        assert!(body.contains("unknown-job"), "{body}");
        assert!(shared.leases.lock().unwrap().is_empty());

        // Bye releases everything the origin still owns, immediately.
        let origin2 = Origin { node_key: "origin-a".into(), epoch: 2 };
        shared.leases.lock().unwrap().register("job-2", origin2, now);
        let bye = route_post(&shared, "/bye", br#"{"origin_key":"origin-a"}"#);
        let body = String::from_utf8(bye.body).unwrap();
        assert!(body.contains("\"cancelled\":1"), "{body}");
        assert!(shared.leases.lock().unwrap().is_empty());

        // The reaper cancels what silence leaves behind. Register in the
        // past so the deadline has already lapsed.
        let origin3 = Origin { node_key: "origin-b".into(), epoch: 1 };
        shared
            .leases
            .lock()
            .unwrap()
            .register("job-3", origin3, now.saturating_sub(60_000));
        assert_eq!(reap_lapsed_leases(&shared), 1);
        assert!(shared.leases.lock().unwrap().is_empty());

        let finished_job = || {
            shared.jobs.with(|store| {
                use crate::jobs::{JobClass, JobParams, QueuePolicy};
                let id = store.submit_as(
                    JobParams::Generate(crate::jobs::tests::generate_params("m")),
                    QueuePolicy::Queue,
                    JobClass::Chat,
                ).expect("submit");
                assert_eq!(store.take_next_of(JobClass::Chat).as_ref(), Some(&id));
                store.finish(&id, Vec::new());
                id
            })
        };
        let id = finished_job();
        let origin = Origin { node_key: "origin-c".into(), epoch: 1 };
        shared.leases.lock().unwrap().register(&id, origin, now.saturating_sub(60_000));
        assert_eq!(
            reap_lapsed_leases(&shared), 0,
            "a finished job's leftover lease is released, not cancelled"
        );
        assert!(shared.leases.lock().unwrap().is_empty(), "and its row is gone");
        assert_eq!(
            shared.jobs.with(|store| store.status_json(&id)).unwrap().state, "done",
            "the finished job keeps its result"
        );

        let id = finished_job();
        let origin = Origin { node_key: "origin-d".into(), epoch: 1 };
        shared.leases.lock().unwrap().register(&id, origin, now);
        let bye = route_post(&shared, "/bye", br#"{"origin_key":"origin-d"}"#);
        let body = String::from_utf8(bye.body).unwrap();
        assert!(body.contains("\"cancelled\":0"), "{body}");
        assert!(shared.leases.lock().unwrap().is_empty());
    }

    #[test]
    fn actual_generate_refusals_preserve_typed_reject_results_over_http() {
        use crate::client::{ContentProvider, LocalService};
        use std::io::{Read, Write};

        for refused in [
            AssetAiError::Busy,
            AssetAiError::Unavailable("local-use: gpu-counter-unavailable".into()),
        ] {
            // Exercise the production serializer, including metadata shared
            // with /realtime. Hand-written client fixtures previously missed
            // ws_path:null and silently turned these refusals into Http errors.
            let response = generate_refused(&refused);
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let url = format!("http://{address}");
            let request = GenerateRequestJson {
                model: "flux1-schnell".into(),
                prompt: Some("old car".into()),
                seed: Some(u64::MAX),
                queue_policy: Some("reject".into()),
                origin_key: Some("server-refusal-contract".into()),
                origin_epoch: Some(1),
                ..Default::default()
            };
            let expected_body = request.serialize_json().into_bytes();
            std::thread::scope(|scope| {
                let server = scope.spawn(move || {
                    // Blocking accept and reads: the fixture waits for the
                    // client's POST itself, however long a loaded box takes.
                    // (A stream accepted from a non-blocking listener is
                    // non-blocking on macOS, so its reads saw WouldBlock
                    // whenever the POST had not arrived yet.)
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut head = Vec::new();
                    let mut byte = [0];
                    while !head.ends_with(b"\r\n\r\n") {
                        assert!(head.len() < 16 * 1024, "fixture request head too large");
                        stream.read_exact(&mut byte).expect("the client's POST head");
                        head.push(byte[0]);
                    }
                    let head = String::from_utf8(head).unwrap();
                    assert!(head.starts_with("POST /generate HTTP/1.1\r\n"));
                    let length: usize = head.lines()
                        .find_map(|line| line.strip_prefix("Content-Length: "))
                        .unwrap().parse().unwrap();
                    assert_eq!(length, expected_body.len());
                    let mut body = vec![0; length];
                    stream.read_exact(&mut body).unwrap();
                    assert_eq!(body, expected_body);
                    stream.write_all(response.header.as_bytes()).unwrap();
                    stream.write_all(&response.body).unwrap();
                    // Close the listener after one POST: reject must return
                    // its typed result, with no backoff or second submission.
                });
                let result = LocalService::new(&url).request_pending(
                    Domain::Image, &request, &|| false,
                    &mut |_| panic!("explicit reject must not wait for admission"),
                );
                // A client that returned without connecting must fail the
                // test, not leave the fixture in accept(): this connection
                // wakes it (EOF on the head). After a real POST it only
                // reaches the backlog of a listener that is done.
                drop(std::net::TcpStream::connect(address));
                server.join().unwrap();
                assert_eq!(result, Err(refused));
            });
        }
    }

    #[test]
    fn codex_turns_have_their_own_slots_alongside_local_chat_and_heavy_jobs() {
        use crate::jobs::{JobClass, JobParams, QueuePolicy};
        let spec = crate::codex_hub::model_spec();
        let mut params = crate::jobs::tests::generate_params(&spec.id);
        params.target_domain = "chat".into();
        assert_eq!(generate_class(&spec, &params, 1), JobClass::Codex);
        params.pull_only = true;
        assert_eq!(generate_class(&spec, &params, 8), JobClass::Heavy);
        params.pull_only = false;
        params.control = Some(crate::backend::ModelControl::Unload);
        assert_eq!(generate_class(&spec, &params, 8), JobClass::Heavy);
        params.control = None;

        let mut store = crate::jobs::JobStore::default();
        store.set_codex_slots(8);
        for class in [JobClass::Heavy, JobClass::Chat] {
            store.submit_as(JobParams::Generate(params.clone()), QueuePolicy::Queue, class).unwrap();
            assert!(store.take_next_of(class).is_some());
        }
        let ids: Vec<_> = (0..9).map(|_| store.submit_as(JobParams::Generate(params.clone()), QueuePolicy::Queue, JobClass::Codex).unwrap()).collect();
        for id in &ids[..8] {
            assert_eq!(store.take_next_of(JobClass::Codex).as_ref(), Some(id));
        }
        assert!(store.take_next_of(JobClass::Codex).is_none());
        assert_eq!(store.counts(), (10, 1));
        assert_eq!(store.status_json(&ids[8]).unwrap().state, JOB_STATE_QUEUED);
        assert!(matches!(store.submit_as(JobParams::Generate(params), QueuePolicy::Reject, JobClass::Codex), Err(AssetAiError::Busy)));
        store.cancel(&ids[0]);
        assert!(store.cancel_token(&ids[0]).unwrap().is_cancelled());
        assert!(!store.cancel_token(&ids[1]).unwrap().is_cancelled());
        store.cancelled(&ids[0]);
        assert_eq!(store.take_next_of(JobClass::Codex).as_ref(), Some(&ids[8]));
    }

    #[test]
    fn independent_codex_turns_overlap_while_a_device_worker_holds_the_registry() {
        use crate::backend::{ArtifactData, CancelToken, ConcurrentBackend, ProgressSink, ServingSink};
        use crate::jobs::{JobClass, JobParams, QueuePolicy};

        struct TestTurn {
            entered: mpsc::Sender<()>,
            release: mpsc::Receiver<()>,
        }

        impl ConcurrentBackend for TestTurn {
            fn generate_streamed(&self, params: &GenerateParams, progress: ProgressSink,
                on_text: &mut dyn FnMut(&str), _serving: ServingSink, cancel: &CancelToken,
            ) -> Result<Vec<ArtifactData>, AssetAiError> {
                progress("running", 0.5);
                on_text(&params.prompt);
                self.entered.send(()).unwrap();
                self.release.recv_timeout(Duration::from_secs(3)).unwrap();
                cancel.check()?;
                Ok(vec![ArtifactData { content_type: "text/plain", ext: "txt", bytes: params.prompt.as_bytes().to_vec() }])
            }
        }

        let shared = fixture_shared(&[]);
        shared.jobs.with(|store| store.set_codex_slots(2));
        let device = shared.backends.lock().unwrap();
        let (entered, ready) = mpsc::channel();
        let mut turns = Vec::new();
        for prompt in ["first room", "second room"] {
            let spec = crate::codex_hub::model_spec();
            let mut params = crate::jobs::tests::generate_params(&spec.id);
            params.prompt = prompt.into();
            params.memory_only = true;
            let (id, cancel) = shared.jobs.with(|store| {
                let id = store.submit_as(JobParams::Generate(params.clone()), QueuePolicy::Queue, JobClass::Codex).unwrap();
                assert_eq!(store.take_next_of(JobClass::Codex).as_ref(), Some(&id));
                let cancel = store.cancel_token(&id).unwrap();
                (id, cancel)
            });
            let (release, wait) = mpsc::channel();
            let backend = TestTurn { entered: entered.clone(), release: wait };
            let (worker, job) = (shared.clone(), id.clone());
            let task = std::thread::spawn(move || execute_codex_turn(&worker, &job, &spec, &params, &backend, &cancel, Instant::now()));
            turns.push((id, release, task));
        }
        for _ in 0..2 { ready.recv_timeout(Duration::from_secs(2)).unwrap(); }
        let (second, finish_second, task_second) = turns.pop().unwrap();
        let (first, finish_first, task_first) = turns.pop().unwrap();
        shared.jobs.with(|store| {
            assert_eq!(store.status_json(&first).unwrap().partial_text.as_deref(), Some("first room"));
            assert_eq!(store.status_json(&second).unwrap().partial_text.as_deref(), Some("second room"));
            store.cancel(&first);
        });
        finish_first.send(()).unwrap();
        finish_second.send(()).unwrap();
        assert!(matches!(task_first.join().unwrap(), Err(AssetAiError::Cancelled)));
        assert_eq!(task_second.join().unwrap().unwrap().len(), 1);
        assert_eq!(shared.jobs.with(|store| store.status_json(&second).unwrap().text).as_deref(), Some("second room"));
        drop(device);
    }

    /// The ordinary case, which must NOT be a refusal: more chat turns than
    /// lanes. They wait, they keep their job ids, and they say where they are
    /// in the line — that is the difference between a busy box and a lost
    /// request, and a client polling a job id can see it.
    #[test]
    fn chat_turns_past_the_lanes_wait_in_the_queue_instead_of_vanishing() {
        let shared = fixture_shared(&[]);
        shared.jobs.with(|store| store.set_chat_slots(2));
        let ids: Vec<String> = (0..4)
            .map(|_| {
                shared
                    .jobs
                    .with(|store| {
                        store.submit_as(
                            crate::jobs::JobParams::Generate(
                                crate::jobs::tests::generate_params("qwen"),
                            ),
                            crate::jobs::QueuePolicy::Queue,
                            crate::jobs::JobClass::Chat,
                        )
                    })
                    .expect("four turns on a two-lane box are all admitted")
            })
            .collect();
        // Two lanes, two runners, and the other two still queued rather than
        // dropped on the floor.
        for _ in 0..2 {
            assert!(shared
                .jobs
                .with(|store| store.take_next_of(crate::jobs::JobClass::Chat))
                .is_some());
        }
        assert!(
            shared
                .jobs
                .with(|store| store.take_next_of(crate::jobs::JobClass::Chat))
                .is_none(),
            "a third turn must not start on a two-lane box"
        );
        let waiting = shared.jobs.with(|store| {
            store
                .status_json(&ids[3])
                .expect("a queued turn is still a job with an id")
        });
        assert_eq!(waiting.state, crate::protocol::JOB_STATE_QUEUED);
        assert!(
            waiting.stage.unwrap_or_default().contains("ahead"),
            "a queued turn says how many are in front of it"
        );
        // And the line moves when a lane frees.
        shared.jobs.with(|store| store.finish(&ids[0], Vec::new()));
        assert_eq!(
            shared
                .jobs
                .with(|store| store.take_next_of(crate::jobs::JobClass::Chat)),
            Some(ids[2].clone()),
            "the next turn in the line takes the freed lane"
        );
    }

    #[test]
    fn admission_keeps_pinned_and_held_residents_through_ordinary_switches() {
        let mut shared = fixture_shared(&["hot-pin"]);
        let backends = HashMap::from([
            ("keep".to_string(), fixture(true)),
            ("hot-pin".to_string(), fixture(true)),
            ("held".to_string(), fixture(true)),
            ("old".to_string(), fixture(true)),
        ]);
        let spec = ModelSpec { on_demand: Vec::new(), host_load: None,
            id: "keep".into(),
            domain: crate::registry::Domain::Image,
            backend: "testpattern".into(),
            available: true,
            gated: false,
            vram_gb: None,
            min_vram_gb: None,
            min_compute_cap: None,
            note: None,
            license: None,
            files: Vec::new(),
        };
        Arc::get_mut(&mut shared).unwrap().registry.models.push(ModelSpec { on_demand: Vec::new(), host_load: None, id: "held".into(), ..spec.clone() });
        let app = makepad_network::fleet::front::Caller {
            client_id: "box".into(),
            role: makepad_network::fleet::id::Role::Node,
            admin: false,
            this_machine: true,
            app: Some("an app".into()),
        };
        let hold = route_post_by(&shared, &app, "/control/model", br#"{"model":"held","action":"hold","for_s":60}"#);
        assert!(String::from_utf8(hold.body).unwrap().contains("\"for_s\":60"), "a hold answers at once with its time");
        assert_eq!(shared.holds.holders("held"), vec!["an app (box)".to_string()], "held by the app, by name");
        let cancel = crate::backend::CancelToken::new();
        *shared.backends.lock().unwrap() = backends;
        admit_for_load(&shared, &spec, "job-x", &cancel).unwrap();
        let backends = shared.backends.lock().unwrap();
        assert!(backends["keep"].is_resident());
        assert!(backends["hot-pin"].is_resident(), "pins survive a switch");
        assert!(backends["held"].is_resident(), "a held model survives a switch");
        assert!(!backends["old"].is_resident());
        let release = route_post_by(&shared, &app, "/control/model", br#"{"model":"held","action":"release"}"#);
        assert!(String::from_utf8(release.body).unwrap().contains("\"released\":true"));
        drop(backends);
        admit_for_load(&shared, &spec, "job-y", &cancel).unwrap();
        let backends = shared.backends.lock().unwrap();
        assert!(!backends["held"].is_resident(), "released, it goes at the next switch");
    }

    #[test]
    fn lru_orders_never_used_first_then_oldest() {
        let shared = fixture_shared(&[]);
        let backends = HashMap::from([
            ("a".to_string(), fixture(true)),
            ("b".to_string(), fixture(true)),
            ("c".to_string(), fixture(true)),
            ("keep".to_string(), fixture(true)),
        ]);
        {
            let mut last_used = shared.last_used.lock().unwrap();
            let now = Instant::now();
            last_used.insert("b".to_string(), now - Duration::from_secs(60));
            last_used.insert("c".to_string(), now);
        }
        assert_eq!(
            resident_others_lru(&shared, &backends, "keep"),
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );
    }
}

// ---------------------------------------------------------------------------
// Response helpers (header format matches studio/hub gateway.rs)
// ---------------------------------------------------------------------------

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        401 => "Unauthorized",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    }
}

fn json_response(status: u16, json: String) -> HttpServerResponse {
    let body = json.into_bytes();
    let header = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nCache-Control: no-cache\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        status,
        status_reason(status),
        body.len()
    );
    HttpServerResponse::new(header, body)
}

pub(crate) fn ok_json(json: String) -> HttpServerResponse {
    json_response(200, json)
}

pub(crate) fn error_json(status: u16, message: String) -> HttpServerResponse {
    json_response(status, ErrorJson { error: message }.serialize_json())
}

fn artifact_response(content_type: &str, sha256: &str, body: Vec<u8>) -> HttpServerResponse {
    // X-Artifact-Sha256 lets any fetcher (curl included) verify the handoff
    // without a second JSON round trip; LocalService::fetch_artifact checks
    // it automatically.
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nCache-Control: no-cache\r\nX-Artifact-Sha256: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        content_type,
        sha256,
        body.len()
    );
    HttpServerResponse::new(header, body)
}
