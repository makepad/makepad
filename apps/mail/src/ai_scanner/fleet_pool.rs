//! One scanner worker per GPU of the AI Hub fleet. The coordinator owns the
//! store, the workbooks and the rules, none of which can leave its thread;
//! each worker thread runs the model turns of its GPU: Stage 1 batches, and
//! Stage 2 extraction with its mail and PDF reads. A Stage 2 worker reaches
//! the sheet through `ToolRpc` messages on the one channel that also
//! carries job results, so the coordinator answers them from the loop that
//! takes results and never waits for a worker.
use super::{
    agent::{run_stage2_email, stage2_user_prompt, HubToolAgent, ScanAgentBackend},
    classifier::{email_block, AiClassifier, ClassifyBatchOutput, ClassifyError, HubQwenClassifier},
    date_range::ScanDateRange,
    engine::ScanMailSource,
    rules::{RuleField, RuleScope},
    templates::{compose_stage1_system_prompt, compose_stage2_system_prompt},
    tools::{extractor_tool_specs, CoordPort, ToolDispatcher},
    ScanEnvelope, LLM_BATCH_SIZE, MAX_BATCH_PROMPT_BYTES,
};
use crate::{attachment_cache::AttachmentCache, gmail::GmailError};
use makepad_ai_hub::hub_chat::{probe_fleet_nodes, ChatReach, FleetNodeOffer};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender, SyncSender},
        Arc,
    },
    time::{Duration, Instant},
};

pub const MAX_FLEET_WORKERS: usize = 8;
pub const DEFAULT_PARALLEL_GPUS: bool = true;
pub const FLEET_REDISCOVERY_SECS: u64 = 60;
pub const WORKER_BACKOFF_INITIAL_SECS: u64 = 15;
/// 15 s, 30 s, then 60 s.
pub const WORKER_BACKOFF_MAX_SECS: u64 = 60;
pub const STAGE1_TURN_TIMEOUT_SECS: u64 = 90;
pub const STAGE2_TURN_TIMEOUT_SECS: u64 = super::agent::STAGE2_TURN_TIMEOUT_SECS;
/// How long a turn may wait for its node to start on it before another
/// GPU takes it. Not applied yet: the hub does not say when it admits a
/// turn, so a slow start cannot be told from a long answer.
pub const ADMISSION_STEAL_TIMEOUT_SECS: u64 = 12;
pub const MAX_EMAIL_ATTEMPTS: u32 = 4;
/// A discovery that never answered is asked again after this long.
const DISCOVERY_GIVE_UP_SECS: u64 = 300;
const STOPPED: &str = "The scanner stopped.";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WorkerId(pub u64);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FleetGpuNode {
    /// `Some(base)` for a pinned GPU node; `None` for the single worker that lets the hub elect.
    pub pinned_base: Option<String>,
    /// What tells two nodes apart; `"auto"` for the elected worker.
    pub node_identity: String,
    pub model: String,
    /// For the status line: the GPU's name and its host, or the host alone.
    pub label: String,
    pub loaded: bool,
}

#[derive(Clone, Debug)]
pub enum WorkerHealth {
    Idle,
    Busy { job_id: u64, started: Instant },
    Backoff { until: Instant, consecutive_failures: u8, reason: String },
    Retiring,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkerFailure {
    /// The node's desktop took its GPU (`"UI has priority"`, `"local-use:"`).
    GpuYielded(String),
    /// A 503 or 429, a dropped connection, a stall, a timeout.
    Transient(String),
    /// The node's model did not pass the hub's tool check.
    ToolsUnsupported(String),
    /// The node does not serve the model.
    ModelUnavailable(String),
    /// The model answered, but not in the agreed form, or the turn ended
    /// without an answer (a full context, an empty completion). The GPU is
    /// healthy: it does not rest, and the try counts against the message.
    MalformedOutput(String),
    /// Reading the mail failed in a way that ends the job (quota, sign-in, a deleted message).
    Mail(GmailError),
    Cancelled,
}

#[derive(Clone, Debug)]
pub enum WorkerJob {
    Stage1 {
        job_id: u64,
        mailbox_id: String,
        model_id: String,
        /// The person's editable instructions; the worker wraps them.
        system_prompt: String,
        user_query: String,
        date_range: ScanDateRange,
        batch: Vec<ScanEnvelope>,
        allow_rule_proposals: bool,
    },
    Stage2 {
        job_id: u64,
        mailbox_id: String,
        model_id: String,
        system_prompt: String,
        user_query: String,
        date_range: ScanDateRange,
        envelope: ScanEnvelope,
        /// Row 1 as it is now, which saves the model a `sheet_summary` round.
        current_columns: Vec<String>,
        has_managed_totals_row: bool,
    },
}

#[derive(Clone, Debug)]
pub enum WorkerCmd {
    Run(WorkerJob),
    CancelActive,
    Shutdown,
}

/// What a Stage 2 worker asks of the coordinator, which alone holds the
/// workbook, the store and the compiled rules.
#[derive(Clone, Debug)]
pub enum CoordToolOp {
    SheetSummary,
    SheetReadRange { range: String },
    SheetSetHeaders { columns: Vec<String>, sheet_name: Option<String>, formats: Vec<(String, String)> },
    SheetAppendRow { cells: Vec<String>, attachment_id: String, attachment_name: String, local_pdf_path: String, reason: String },
    SheetWriteCell { cell: String, input: String },
    SheetSetRange { range: String, rows: Vec<Vec<String>> },
    AddSkipRule { field: RuleField, pattern: String, scope: RuleScope, reason: String, trigger_env: ScanEnvelope },
}

#[derive(Clone, Debug)]
pub enum JobOutcome {
    Stage1(Result<ClassifyBatchOutput, WorkerFailure>),
    Stage2(Result<Stage2EmailOutcome, WorkerFailure>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stage2EmailOutcome {
    pub msg_key: String,
    pub matched: bool,
    pub reason: String,
    pub rows_appended: usize,
    pub workbook_mutated: bool,
    pub route_label: String,
}

/// Everything a worker (or the discovery thread) sends the coordinator.
pub enum PoolToCoord {
    ToolRpc {
        worker_id: WorkerId,
        job_id: u64,
        mailbox_id: String,
        msg_key: String,
        op: CoordToolOp,
        /// The answer and whether it is an error.
        reply: SyncSender<(String, bool)>,
    },
    /// A Stage 2 job read its email in full; the store keeps it.
    FullEnvelopeFetched(ScanEnvelope),
    JobFinished { worker_id: WorkerId, job_id: u64, outcome: JobOutcome },
    DiscoverySnapshot(Vec<FleetGpuNode>),
}

pub struct FleetWorkerHandle {
    pub worker_id: WorkerId,
    pub node: FleetGpuNode,
    pub health: WorkerHealth,
    pub supports_tools: bool,
    pub missed_probes: u8,
    pub cmd_tx: Sender<WorkerCmd>,
    pub cancel_flag: Arc<AtomicBool>,
    pub join: Option<std::thread::JoinHandle<()>>,
}

/// Where the GPUs come from: the AI Hub fleet in the app, scripted nodes in tests.
pub trait FleetBackend: Send + Sync {
    /// The nodes that serve `preferred_model`, the loaded ones first.
    /// `quick` is one sweep of what is known now. Runs on a thread of its own.
    fn discover_nodes(&self, preferred_model: &str, parallel_gpus: bool, max_workers: usize, quick: bool) -> Vec<FleetGpuNode>;

    fn spawn_worker(
        &self,
        worker_id: WorkerId,
        node: FleetGpuNode,
        coord_tx: Sender<PoolToCoord>,
        multi_gpu_active: Arc<AtomicBool>,
        mail_source: Arc<dyn ScanMailSource>,
        attachment_cache: Arc<AttachmentCache>,
    ) -> FleetWorkerHandle;
}

/// What a worker thread is given.
pub struct WorkerSeat {
    pub worker_id: WorkerId,
    pub cmd_rx: Receiver<WorkerCmd>,
    pub coord_tx: Sender<PoolToCoord>,
    pub cancel_flag: Arc<AtomicBool>,
    pub mail_source: Arc<dyn ScanMailSource>,
    pub attachment_cache: Arc<AttachmentCache>,
}

/// The coordinator as a Stage 2 job on a worker thread reaches it.
struct RpcPort<'a> {
    seat: &'a WorkerSeat,
    job_id: u64,
    mailbox_id: String,
    msg_key: String,
    rows_appended: usize,
    mutated: bool,
}

impl CoordPort for RpcPort<'_> {
    fn call(&mut self, op: CoordToolOp) -> (String, bool) {
        let appends = matches!(op, CoordToolOp::SheetAppendRow { .. });
        let writes = appends || matches!(op, CoordToolOp::SheetSetHeaders { .. } | CoordToolOp::SheetWriteCell { .. } | CoordToolOp::SheetSetRange { .. });
        let (reply, answer) = mpsc::sync_channel(1);
        let ask = PoolToCoord::ToolRpc { worker_id: self.seat.worker_id, job_id: self.job_id, mailbox_id: self.mailbox_id.clone(), msg_key: self.msg_key.clone(), op, reply };
        if self.seat.coord_tx.send(ask).is_err() {
            return (STOPPED.to_owned(), true);
        }
        // The coordinator answers from the loop that takes job results, or drops the ask when it ends.
        let (text, is_error) = answer.recv().unwrap_or_else(|_| (STOPPED.to_owned(), true));
        if !is_error {
            self.mutated |= writes;
            self.rows_appended += usize::from(appends && text.starts_with("Appended row"));
        }
        (text, is_error)
    }
    fn envelope_fetched(&mut self, env: &ScanEnvelope) {
        let _ = self.seat.coord_tx.send(PoolToCoord::FullEnvelopeFetched(env.clone()));
    }
}

/// Reports a job as failed when its worker thread ends under it.
struct JobGuard<'a> {
    seat: &'a WorkerSeat,
    job: Option<(u64, bool)>,
}

impl Drop for JobGuard<'_> {
    fn drop(&mut self) {
        if let Some((job_id, stage2)) = self.job.take() {
            let failure = WorkerFailure::Transient("the GPU worker stopped unexpectedly".into());
            let outcome = if stage2 { JobOutcome::Stage2(Err(failure)) } else { JobOutcome::Stage1(Err(failure)) };
            let _ = self.seat.coord_tx.send(PoolToCoord::JobFinished { worker_id: self.seat.worker_id, job_id, outcome });
        }
    }
}

/// The loop of one GPU's worker thread: one job at a time, until `Shutdown`
/// or until the pool is gone.
pub fn run_worker(seat: WorkerSeat, mut classifier: Box<dyn AiClassifier>, mut agent: Box<dyn ScanAgentBackend>) {
    let tools = extractor_tool_specs();
    let mut guard = JobGuard { seat: &seat, job: None };
    while let Ok(cmd) = seat.cmd_rx.recv() {
        let job = match cmd {
            WorkerCmd::Run(job) => job,
            // The cancel flag is what stops a turn; this only wakes an idle worker.
            WorkerCmd::CancelActive => continue,
            WorkerCmd::Shutdown => break,
        };
        let (job_id, outcome) = match job {
            WorkerJob::Stage1 { job_id, model_id, system_prompt, user_query, date_range, batch, allow_rule_proposals, .. } => {
                guard.job = Some((job_id, false));
                let composed = compose_stage1_system_prompt(&system_prompt, &user_query, date_range, allow_rule_proposals);
                let batch: Vec<&ScanEnvelope> = batch.iter().collect();
                let result = classifier.classify_batch(&composed, &user_query, &model_id, &batch, allow_rule_proposals, &seat.cancel_flag).map_err(|error| match error {
                    ClassifyError::Transient(why) => WorkerFailure::Transient(why),
                    ClassifyError::GpuYielded(why) => WorkerFailure::GpuYielded(why),
                    ClassifyError::Unavailable(why) => WorkerFailure::ModelUnavailable(why),
                    ClassifyError::MalformedOutput(why) => WorkerFailure::MalformedOutput(why),
                    ClassifyError::Cancelled => WorkerFailure::Cancelled,
                });
                (job_id, JobOutcome::Stage1(result))
            }
            WorkerJob::Stage2 { job_id, mailbox_id, model_id, system_prompt, user_query, date_range, envelope, current_columns, has_managed_totals_row } => {
                guard.job = Some((job_id, true));
                let composed = compose_stage2_system_prompt(&system_prompt, &user_query, date_range, &current_columns, has_managed_totals_row);
                let prompt = stage2_user_prompt(&envelope);
                let msg_key = envelope.msg_key.clone();
                let mut port = RpcPort { seat: &seat, job_id, mailbox_id, msg_key: msg_key.clone(), rows_appended: 0, mutated: false };
                let mut dispatcher = ToolDispatcher::new(envelope, &*seat.mail_source, &seat.attachment_cache, &mut port);
                let run = run_stage2_email(&mut *agent, &model_id, &composed, &tools, &prompt, &mut dispatcher, &seat.cancel_flag);
                drop(dispatcher);
                let outcome = run.map(|run| Stage2EmailOutcome { msg_key, matched: run.matched, reason: run.reason, rows_appended: port.rows_appended, workbook_mutated: port.mutated, route_label: run.route_label });
                (job_id, JobOutcome::Stage2(outcome))
            }
        };
        guard.job = None;
        if seat.coord_tx.send(PoolToCoord::JobFinished { worker_id: seat.worker_id, job_id, outcome }).is_err() {
            break;
        }
    }
}

/// Start the thread of one GPU's worker. `make` builds its model backends
/// on that thread.
pub fn spawn_worker_thread(
    worker_id: WorkerId,
    node: FleetGpuNode,
    coord_tx: Sender<PoolToCoord>,
    mail_source: Arc<dyn ScanMailSource>,
    attachment_cache: Arc<AttachmentCache>,
    make: impl FnOnce() -> (Box<dyn AiClassifier>, Box<dyn ScanAgentBackend>) + Send + 'static,
) -> FleetWorkerHandle {
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let seat = WorkerSeat { worker_id, cmd_rx, coord_tx, cancel_flag: cancel_flag.clone(), mail_source, attachment_cache };
    // A thread that cannot start drops its command channel, and the pool retires the worker at its first job.
    let join = std::thread::Builder::new()
        .name(format!("mail-ai-gpu-{}", worker_id.0))
        .spawn(move || {
            let (classifier, agent) = make();
            run_worker(seat, classifier, agent)
        })
        .ok();
    FleetWorkerHandle { worker_id, node, health: WorkerHealth::Idle, supports_tools: true, missed_probes: 0, cmd_tx, cancel_flag, join }
}

fn host_of(base: &str) -> &str {
    let rest = base.split_once("://").map_or(base, |(_, rest)| rest);
    let rest = rest.split('/').next().unwrap_or(rest);
    match rest.strip_prefix('[').and_then(|v6| v6.split_once(']')) {
        Some((v6, _)) => v6,
        None => rest.rsplit_once(':').map_or(rest, |(host, _)| host),
    }
}

fn node_of_offer(offer: FleetNodeOffer) -> FleetGpuNode {
    let host = host_of(&offer.base).to_owned();
    let label = match offer.gpu.as_deref().map(str::trim).filter(|gpu| !gpu.is_empty()) {
        Some(gpu) => format!("{gpu} @ {host}"),
        None => host,
    };
    let node_identity = if offer.node_identity.trim().is_empty() { offer.base.clone() } else { offer.node_identity };
    FleetGpuNode { pinned_base: Some(offer.base), node_identity, model: offer.model, label, loaded: offer.state == "loaded" }
}

fn auto_node(model: &str) -> FleetGpuNode {
    FleetGpuNode { pinned_base: None, node_identity: "auto".into(), model: model.to_owned(), label: "AI Hub".into(), loaded: false }
}

/// The AI Hub's fleet: every node that serves the model gets a worker
/// pinned to it.
pub struct HubFleetBackend;

impl FleetBackend for HubFleetBackend {
    fn discover_nodes(&self, preferred_model: &str, parallel_gpus: bool, max_workers: usize, quick: bool) -> Vec<FleetGpuNode> {
        let model = Some(preferred_model.trim()).filter(|model| !model.is_empty());
        // No node, a hub that is still starting, a model nobody serves: the pool falls back to one elected worker.
        let offers = probe_fleet_nodes(ChatReach::Lan, model, quick.then_some(Duration::ZERO), |_| {}).unwrap_or_default();
        let cap = if parallel_gpus { max_workers.max(1) } else { 1 };
        offers.into_iter().take(cap).map(node_of_offer).collect()
    }

    fn spawn_worker(
        &self,
        worker_id: WorkerId,
        node: FleetGpuNode,
        coord_tx: Sender<PoolToCoord>,
        multi_gpu_active: Arc<AtomicBool>,
        mail_source: Arc<dyn ScanMailSource>,
        attachment_cache: Arc<AttachmentCache>,
    ) -> FleetWorkerHandle {
        let base = node.pinned_base.clone();
        spawn_worker_thread(worker_id, node, coord_tx, mail_source, attachment_cache, move || {
            let classifier = HubQwenClassifier::new(base.clone(), multi_gpu_active.clone(), Duration::from_secs(STAGE1_TURN_TIMEOUT_SECS));
            (Box::new(classifier), Box::new(HubToolAgent::new(base, multi_gpu_active)))
        })
    }
}

/// What a job in flight holds, kept by the coordinator until its result.
pub enum JobWork {
    Stage1 { batch: Vec<ScanEnvelope>, forced_single: bool },
    Stage2 { envelope: ScanEnvelope },
}

pub struct InFlightJob {
    pub worker: WorkerId,
    pub work: JobWork,
    /// The rule set the job was sent under.
    pub rules_version: u64,
    /// Jobs the pool had completed when this one was sent.
    pub successes_at_dispatch: u64,
}

struct DiscoveryAsk {
    model: String,
    parallel_gpus: bool,
    quick: bool,
}

/// The seconds a worker rests after its `consecutive_failures`-th failure in a row.
pub fn backoff_secs(consecutive_failures: u8) -> u64 {
    (WORKER_BACKOFF_INITIAL_SECS << consecutive_failures.saturating_sub(1).min(4)).min(WORKER_BACKOFF_MAX_SECS)
}

/// The coordinator's side of the fleet: its workers, what each has in
/// hand, what waits to be tried again, and who rests after a failure.
pub struct FleetPool {
    backend: Arc<dyn FleetBackend>,
    workers: Vec<FleetWorkerHandle>,
    next_worker_id: u64,
    next_job_id: u64,
    in_flight_jobs: HashMap<u64, InFlightJob>,
    in_flight_keys: HashSet<String>,
    /// Envelopes to screen again; `true` means alone, not in a batch.
    retry_stage1: VecDeque<(ScanEnvelope, bool)>,
    retry_stage2: VecDeque<ScanEnvelope>,
    queued_retry_keys: HashSet<String>,
    multi_gpu_active: Arc<AtomicBool>,
    last_discovery_started: Option<Instant>,
    discovery_in_flight: bool,
    coord_tx: Sender<PoolToCoord>,
    coord_rx: Receiver<PoolToCoord>,
    discovery_tx: Option<Sender<DiscoveryAsk>>,
    mail_source: Arc<dyn ScanMailSource>,
    attachment_cache: Arc<AttachmentCache>,
    model: String,
    parallel_gpus: bool,
    consecutive_failures: HashMap<WorkerId, u8>,
    /// Workers that leave the pool as soon as they are idle.
    retiring: HashSet<WorkerId>,
    /// Workers whose node said it does not serve the model.
    unavailable: HashSet<WorkerId>,
    successes: u64,
    /// Every rest a worker was sent to: its label, its failures in a row, the seconds.
    #[cfg(test)]
    pub backoff_log: Vec<(String, u8, u64)>,
}

impl FleetPool {
    pub fn new(backend: Arc<dyn FleetBackend>, mail_source: Arc<dyn ScanMailSource>, attachment_cache: Arc<AttachmentCache>) -> Self {
        let (coord_tx, coord_rx) = mpsc::channel();
        Self {
            backend,
            workers: Vec::new(),
            next_worker_id: 0,
            next_job_id: 0,
            in_flight_jobs: HashMap::new(),
            in_flight_keys: HashSet::new(),
            retry_stage1: VecDeque::new(),
            retry_stage2: VecDeque::new(),
            queued_retry_keys: HashSet::new(),
            multi_gpu_active: Arc::new(AtomicBool::new(false)),
            last_discovery_started: None,
            discovery_in_flight: false,
            coord_tx,
            coord_rx,
            discovery_tx: None,
            mail_source,
            attachment_cache,
            model: String::new(),
            parallel_gpus: DEFAULT_PARALLEL_GPUS,
            consecutive_failures: HashMap::new(),
            retiring: HashSet::new(),
            unavailable: HashSet::new(),
            successes: 0,
            #[cfg(test)]
            backoff_log: Vec::new(),
        }
    }

    /// Set the pool up for a scan that is about to start (nothing is in flight).
    pub fn configure(&mut self, model: &str, parallel_gpus: bool, now: Instant) {
        if self.model != model || self.parallel_gpus != parallel_gpus {
            self.model = model.to_owned();
            self.parallel_gpus = parallel_gpus;
            self.retiring.extend(self.workers.iter().map(|worker| worker.worker_id));
            self.retire_idle();
        }
        // The person may have changed the node's model since a failed tool check.
        for worker in &mut self.workers {
            worker.supports_tools = true;
        }
        self.unavailable.clear();
        self.ask_discovery(self.live_count() > 0, now);
    }

    /// The channel workers and the discovery thread report on.
    pub fn sender(&self) -> Sender<PoolToCoord> {
        self.coord_tx.clone()
    }
    pub fn try_recv(&self) -> Option<PoolToCoord> {
        self.coord_rx.try_recv().ok()
    }
    pub fn recv_timeout(&self, wait: Duration) -> Option<PoolToCoord> {
        self.coord_rx.recv_timeout(wait).ok()
    }

    fn ask_discovery(&mut self, quick: bool, now: Instant) {
        if self.discovery_tx.is_none() {
            let (ask_tx, ask_rx) = mpsc::channel::<DiscoveryAsk>();
            let (backend, coord_tx) = (self.backend.clone(), self.coord_tx.clone());
            // One thread for the life of the pool; it ends when the pool drops its sender.
            let spawned = std::thread::Builder::new().name("mail-ai-fleet-discovery".into()).spawn(move || {
                for ask in ask_rx {
                    let nodes = backend.discover_nodes(&ask.model, ask.parallel_gpus, MAX_FLEET_WORKERS, ask.quick);
                    if coord_tx.send(PoolToCoord::DiscoverySnapshot(nodes)).is_err() {
                        break;
                    }
                }
            });
            if spawned.is_ok() {
                self.discovery_tx = Some(ask_tx);
            }
        }
        let asked = self.discovery_tx.as_ref().is_some_and(|tx| tx.send(DiscoveryAsk { model: self.model.clone(), parallel_gpus: self.parallel_gpus, quick }).is_ok());
        if asked {
            self.discovery_in_flight = true;
            self.last_discovery_started = Some(now);
        } else {
            // No discovery thread: one elected worker still scans.
            self.discovery_tx = None;
            self.reconcile_nodes(Vec::new());
        }
    }

    /// Look for nodes again when that is due, and let retired workers go.
    pub fn maintain(&mut self, now: Instant) {
        self.retire_idle();
        let since = self.last_discovery_started.map_or(Duration::MAX, |started| now.saturating_duration_since(started));
        let due = if self.discovery_in_flight { since >= Duration::from_secs(DISCOVERY_GIVE_UP_SECS) } else { since >= Duration::from_secs(FLEET_REDISCOVERY_SECS) || self.live_count() == 0 };
        if due {
            self.ask_discovery(true, now);
        }
    }

    pub fn on_discovery(&mut self, nodes: Vec<FleetGpuNode>) {
        self.discovery_in_flight = false;
        self.reconcile_nodes(nodes);
    }

    /// Bring the workers in line with the nodes a discovery found: a worker
    /// per new node up to the pool's size, the elected worker gone once
    /// pinned nodes exist, and a node gone after two discoveries without it.
    pub fn reconcile_nodes(&mut self, nodes: Vec<FleetGpuNode>) {
        let capacity = if self.parallel_gpus { MAX_FLEET_WORKERS } else { 1 };
        for worker in &mut self.workers {
            if worker.node.pinned_base.is_none() {
                continue;
            }
            match nodes.iter().find(|node| node.node_identity == worker.node.node_identity) {
                Some(node) => {
                    worker.missed_probes = 0;
                    worker.node.loaded = node.loaded;
                }
                None => worker.missed_probes = worker.missed_probes.saturating_add(1),
            }
        }
        let gone: Vec<WorkerId> = self.workers.iter().filter(|worker| worker.missed_probes >= 2 || (!nodes.is_empty() && worker.node.pinned_base.is_none())).map(|worker| worker.worker_id).collect();
        self.retiring.extend(gone);
        for node in nodes {
            if self.live_count() >= capacity {
                break;
            }
            if !self.workers.iter().any(|worker| worker.node.node_identity == node.node_identity) {
                self.spawn(node);
            }
        }
        if self.live_count() == 0 {
            self.spawn(auto_node(&self.model));
        }
        self.retire_idle();
        self.update_multi_gpu();
    }

    fn spawn(&mut self, node: FleetGpuNode) {
        let worker_id = WorkerId(self.next_worker_id);
        self.next_worker_id += 1;
        let handle = self.backend.spawn_worker(worker_id, node, self.coord_tx.clone(), self.multi_gpu_active.clone(), self.mail_source.clone(), self.attachment_cache.clone());
        self.workers.push(handle);
    }

    fn retire_idle(&mut self) {
        let retiring = &mut self.retiring;
        let failures = &mut self.consecutive_failures;
        let unavailable = &mut self.unavailable;
        self.workers.retain_mut(|worker| {
            if !retiring.contains(&worker.worker_id) || matches!(worker.health, WorkerHealth::Busy { .. }) {
                return true;
            }
            worker.health = WorkerHealth::Retiring;
            let _ = worker.cmd_tx.send(WorkerCmd::Shutdown);
            retiring.remove(&worker.worker_id);
            failures.remove(&worker.worker_id);
            unavailable.remove(&worker.worker_id);
            false
        });
    }

    fn live(&self) -> impl Iterator<Item = &FleetWorkerHandle> {
        self.workers.iter().filter(|worker| !self.retiring.contains(&worker.worker_id))
    }
    /// The workers of the pool that are not on their way out.
    pub fn live_count(&self) -> usize {
        self.live().count()
    }
    /// The workers that can take work now or are doing some.
    pub fn healthy_gpu_count(&self) -> usize {
        self.live().filter(|worker| matches!(worker.health, WorkerHealth::Idle | WorkerHealth::Busy { .. })).count()
    }
    /// The workers that can take work at `now` or are doing some: what
    /// `healthy_gpu_count` is once the next dispatch has ended every rest
    /// that is over.
    pub fn able_gpu_count(&self, now: Instant) -> usize {
        self.live()
            .filter(|worker| match &worker.health {
                WorkerHealth::Idle | WorkerHealth::Busy { .. } => true,
                WorkerHealth::Backoff { until, .. } => *until <= now,
                WorkerHealth::Retiring => false,
            })
            .count()
    }
    fn update_multi_gpu(&self) {
        self.multi_gpu_active.store(self.healthy_gpu_count() > 1, Ordering::Relaxed);
    }
    pub fn workers(&self) -> &[FleetWorkerHandle] {
        &self.workers
    }
    /// Healthy, busy and all live workers, and the labels of the live ones.
    pub fn telemetry(&self) -> (usize, usize, usize, Vec<String>) {
        let busy = self.live().filter(|worker| matches!(worker.health, WorkerHealth::Busy { .. })).count();
        (self.healthy_gpu_count(), busy, self.live_count(), self.live().map(|worker| worker.node.label.clone()).collect())
    }
    /// How long until the first resting worker is back.
    pub fn earliest_backoff(&self, now: Instant) -> Option<Duration> {
        self.live().filter_map(|worker| match worker.health {
            WorkerHealth::Backoff { until, .. } => Some(until.saturating_duration_since(now)),
            _ => None,
        })
        .min()
    }

    /// The workers free for a job, and whether each can run tools. A worker
    /// whose rest is over is free again.
    pub fn idle_workers(&mut self, now: Instant) -> Vec<(WorkerId, bool)> {
        for worker in &mut self.workers {
            if matches!(worker.health, WorkerHealth::Backoff { until, .. } if until <= now) {
                worker.health = WorkerHealth::Idle;
            }
        }
        self.update_multi_gpu();
        self.live().filter(|worker| matches!(worker.health, WorkerHealth::Idle)).map(|worker| (worker.worker_id, worker.supports_tools)).collect()
    }

    pub fn next_job_id(&mut self) -> u64 {
        self.next_job_id += 1;
        self.next_job_id
    }

    /// Hand `job` to an idle worker and lease its messages to it.
    pub fn dispatch(&mut self, worker_id: WorkerId, job: WorkerJob, forced_single: bool, rules_version: u64, now: Instant) {
        let (job_id, work) = match &job {
            WorkerJob::Stage1 { job_id, batch, .. } => (*job_id, JobWork::Stage1 { batch: batch.clone(), forced_single }),
            WorkerJob::Stage2 { job_id, envelope, .. } => (*job_id, JobWork::Stage2 { envelope: envelope.clone() }),
        };
        let stage2 = matches!(work, JobWork::Stage2 { .. });
        match &work {
            JobWork::Stage1 { batch, .. } => self.in_flight_keys.extend(batch.iter().map(|env| env.msg_key.clone())),
            JobWork::Stage2 { envelope } => self.in_flight_keys.extend([envelope.msg_key.clone()]),
        }
        self.in_flight_jobs.insert(job_id, InFlightJob { worker: worker_id, work, rules_version, successes_at_dispatch: self.successes });
        let sent = self.workers.iter_mut().find(|worker| worker.worker_id == worker_id).is_some_and(|worker| {
            worker.cancel_flag.store(false, Ordering::Relaxed);
            worker.health = WorkerHealth::Busy { job_id, started: now };
            worker.cmd_tx.send(WorkerCmd::Run(job)).is_ok()
        });
        if !sent {
            // Its thread is gone: the job comes back as failed and the worker leaves the pool.
            self.retiring.insert(worker_id);
            let failure = WorkerFailure::Transient("the GPU worker is gone".into());
            let outcome = if stage2 { JobOutcome::Stage2(Err(failure)) } else { JobOutcome::Stage1(Err(failure)) };
            let _ = self.coord_tx.send(PoolToCoord::JobFinished { worker_id, job_id, outcome });
        }
    }

    /// Take a finished job off the books: its messages are no longer leased
    /// and its worker is idle. `None` for a job the pool does not know.
    pub fn finish(&mut self, worker_id: WorkerId, job_id: u64) -> Option<InFlightJob> {
        let job = self.in_flight_jobs.remove(&job_id)?;
        match &job.work {
            JobWork::Stage1 { batch, .. } => self.in_flight_keys.retain(|key| !batch.iter().any(|env| env.msg_key == *key)),
            JobWork::Stage2 { envelope } => self.in_flight_keys.retain(|key| *key != envelope.msg_key),
        }
        if let Some(worker) = self.workers.iter_mut().find(|worker| worker.worker_id == worker_id) {
            if matches!(worker.health, WorkerHealth::Busy { job_id: busy_with, .. } if busy_with == job_id) {
                worker.health = WorkerHealth::Idle;
            }
        }
        Some(job)
    }

    pub fn in_flight(&self, job_id: u64) -> Option<&InFlightJob> {
        self.in_flight_jobs.get(&job_id)
    }
    pub fn in_flight_count(&self) -> usize {
        self.in_flight_jobs.len()
    }
    pub fn active_stage2(&self) -> usize {
        self.in_flight_jobs.values().filter(|job| matches!(job.work, JobWork::Stage2 { .. })).count()
    }
    /// Jobs completed since the pool began.
    pub fn successes(&self) -> u64 {
        self.successes
    }

    pub fn note_success(&mut self, worker_id: WorkerId) {
        self.successes += 1;
        self.consecutive_failures.remove(&worker_id);
        self.unavailable.remove(&worker_id);
    }

    /// Rest a worker after a failure of its GPU: 15 s, 30 s, then 60 s.
    pub fn note_failure(&mut self, worker_id: WorkerId, reason: &str, now: Instant) {
        let failures = self.consecutive_failures.entry(worker_id).or_insert(0);
        *failures = failures.saturating_add(1);
        let (failures, secs) = (*failures, backoff_secs(*failures));
        self.rest(worker_id, failures, secs, reason, now);
    }

    /// Rest a worker whose node does not serve the model.
    pub fn mark_unavailable(&mut self, worker_id: WorkerId, reason: &str, now: Instant) {
        self.unavailable.insert(worker_id);
        let failures = self.consecutive_failures.get(&worker_id).copied().unwrap_or(0);
        self.rest(worker_id, failures, WORKER_BACKOFF_MAX_SECS, reason, now);
    }

    fn rest(&mut self, worker_id: WorkerId, consecutive_failures: u8, secs: u64, reason: &str, now: Instant) {
        if let Some(worker) = self.workers.iter_mut().find(|worker| worker.worker_id == worker_id) {
            worker.health = WorkerHealth::Backoff { until: now + Duration::from_secs(secs), consecutive_failures, reason: reason.to_owned() };
            #[cfg(test)]
            self.backoff_log.push((worker.node.label.clone(), consecutive_failures, secs));
        }
        self.update_multi_gpu();
    }

    /// True when every worker's node said it does not serve the model.
    pub fn all_unavailable(&self) -> bool {
        self.live_count() > 0 && self.live().all(|worker| self.unavailable.contains(&worker.worker_id))
    }

    pub fn set_tools_unsupported(&mut self, worker_id: WorkerId) {
        if let Some(worker) = self.workers.iter_mut().find(|worker| worker.worker_id == worker_id) {
            worker.supports_tools = false;
        }
    }
    /// False when the pool has workers and none can run tools.
    pub fn any_tool_capable(&self) -> bool {
        self.live_count() == 0 || self.live().any(|worker| worker.supports_tools)
    }
    pub fn label_of(&self, worker_id: WorkerId) -> String {
        self.workers.iter().find(|worker| worker.worker_id == worker_id).map(|worker| worker.node.label.clone()).unwrap_or_default()
    }

    /// Stop every job in flight; each still reports, as cancelled.
    pub fn cancel_all(&mut self) {
        for worker in &self.workers {
            if matches!(worker.health, WorkerHealth::Busy { .. }) {
                worker.cancel_flag.store(true, Ordering::Relaxed);
                let _ = worker.cmd_tx.send(WorkerCmd::CancelActive);
            }
        }
    }

    // --- what waits for another try ---

    /// True while `msg_key` is with a worker or waits for another try.
    pub fn leased(&self, msg_key: &str) -> bool {
        self.in_flight_keys.contains(msg_key) || self.queued_retry_keys.contains(msg_key)
    }
    pub fn leased_count(&self) -> usize {
        self.in_flight_keys.len() + self.queued_retry_keys.len()
    }
    pub fn has_retries(&self) -> bool {
        !self.retry_stage1.is_empty() || !self.retry_stage2.is_empty()
    }
    pub fn has_retry_stage1(&self) -> bool {
        !self.retry_stage1.is_empty()
    }
    pub fn clear_retries(&mut self) {
        self.retry_stage1.clear();
        self.retry_stage2.clear();
        self.queued_retry_keys.clear();
    }

    /// Queue envelopes for another screening, in their order, ahead of or behind what waits.
    pub fn push_retry_stage1(&mut self, envelopes: Vec<ScanEnvelope>, forced_single: bool, front: bool) {
        self.queued_retry_keys.extend(envelopes.iter().map(|env| env.msg_key.clone()));
        if front {
            envelopes.into_iter().rev().for_each(|env| self.retry_stage1.push_front((env, forced_single)));
        } else {
            self.retry_stage1.extend(envelopes.into_iter().map(|env| (env, forced_single)));
        }
    }

    pub fn push_retry_stage2(&mut self, envelope: ScanEnvelope, front: bool) {
        self.queued_retry_keys.insert(envelope.msg_key.clone());
        if front {
            self.retry_stage2.push_front(envelope);
        } else {
            self.retry_stage2.push_back(envelope);
        }
    }

    /// The next batch to screen again: one envelope that must go alone, or
    /// up to a batch of those that need not.
    pub fn take_retry_stage1_batch(&mut self) -> Option<(Vec<ScanEnvelope>, bool)> {
        let (first, forced_single) = self.retry_stage1.pop_front()?;
        let mut bytes = email_block(&first).len();
        let mut batch = vec![first];
        while !forced_single && batch.len() < LLM_BATCH_SIZE {
            let Some(size) = self.retry_stage1.front().filter(|(_, forced)| !forced).map(|(env, _)| email_block(env).len()) else {
                break;
            };
            if bytes + size > MAX_BATCH_PROMPT_BYTES {
                break;
            }
            bytes += size;
            batch.extend(self.retry_stage1.pop_front().map(|(env, _)| env));
        }
        for env in &batch {
            self.queued_retry_keys.remove(&env.msg_key);
        }
        Some((batch, forced_single))
    }

    pub fn pop_retry_stage2(&mut self) -> Option<ScanEnvelope> {
        let envelope = self.retry_stage2.pop_front()?;
        self.queued_retry_keys.remove(&envelope.msg_key);
        Some(envelope)
    }

    /// Drop from the screening retries what `keep` turns down (a rule skips it now).
    pub fn retain_retry_stage1(&mut self, mut keep: impl FnMut(&ScanEnvelope) -> bool) {
        let keys = &mut self.queued_retry_keys;
        self.retry_stage1.retain(|(env, _)| {
            let kept = keep(env);
            if !kept {
                keys.remove(&env.msg_key);
            }
            kept
        });
    }

    /// End every worker. A job in flight ends at its next step; nothing waits for it.
    pub fn shutdown(&mut self) {
        for worker in self.workers.drain(..) {
            worker.cancel_flag.store(true, Ordering::Relaxed);
            let _ = worker.cmd_tx.send(WorkerCmd::Shutdown);
        }
        self.discovery_tx = None;
        self.clear_retries();
    }
}

impl Drop for FleetPool {
    fn drop(&mut self) {
        // A worker that waits for a tool answer gets it as an error when the channel goes with the pool.
        self.shutdown();
    }
}

/// A fleet of scripted nodes for offline tests.
#[cfg(test)]
pub struct MockFleetBackend {
    /// What a discovery finds, changed by the test at any time.
    pub nodes: Arc<std::sync::Mutex<Vec<FleetGpuNode>>>,
    #[allow(clippy::type_complexity)]
    pub make_classifier: Arc<std::sync::Mutex<Box<dyn Fn(&FleetGpuNode) -> Box<dyn AiClassifier> + Send>>>,
    #[allow(clippy::type_complexity)]
    pub make_agent: Arc<std::sync::Mutex<Box<dyn Fn(&FleetGpuNode) -> Box<dyn ScanAgentBackend> + Send>>>,
}

/// The `index`-th scripted node, labelled `gpu-<index>`.
#[cfg(test)]
pub fn mock_node(index: usize) -> FleetGpuNode {
    FleetGpuNode { pinned_base: Some(format!("http://192.0.2.{}:8123", 10 + index)), node_identity: format!("node-{index}"), model: "qwen3.8-27b".into(), label: format!("gpu-{index}"), loaded: true }
}

#[cfg(test)]
impl FleetBackend for MockFleetBackend {
    fn discover_nodes(&self, _preferred_model: &str, _parallel_gpus: bool, _max_workers: usize, _quick: bool) -> Vec<FleetGpuNode> {
        self.nodes.lock().unwrap().clone()
    }
    fn spawn_worker(
        &self,
        worker_id: WorkerId,
        node: FleetGpuNode,
        coord_tx: Sender<PoolToCoord>,
        _multi_gpu_active: Arc<AtomicBool>,
        mail_source: Arc<dyn ScanMailSource>,
        attachment_cache: Arc<AttachmentCache>,
    ) -> FleetWorkerHandle {
        let classifier = (self.make_classifier.lock().unwrap())(&node);
        let agent = (self.make_agent.lock().unwrap())(&node);
        spawn_worker_thread(worker_id, node, coord_tx, mail_source, attachment_cache, move || (classifier, agent))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai_scanner::{
        agent::{call, AgentError, AgentTurnOutcome, MockToolAgent, MockTurn},
        classifier::MockClassifier,
        engine::{
            testkit::{invoice_mail, line_after, list_mail, plain_mail, run_until, run_until_idle, standard_screen, wait_for, InvoiceBot, Rig, TestMail},
            ThreeStageScanner,
        },
        templates::QueryTemplateId,
        workbook_bridge::MailboxBook,
        AiScanReply, AiScanRequest, ItemDisposition, ScanRunStatus,
    };
    use std::sync::Mutex;

    /// Closed until the test opens it: a scripted model waits behind it.
    type Gate = Arc<AtomicBool>;

    fn open(gate: &Gate) {
        gate.store(true, Ordering::Relaxed);
    }
    /// The `N` of a node labelled `gpu-N`.
    fn gpu_index(node: &FleetGpuNode) -> usize {
        node.label.trim_start_matches("gpu-").parse().expect("a scripted node")
    }
    fn note(key: &str, date: &str) -> TestMail {
        plain_mail(key, date, "Carol <carol@company.example>", "Notes")
    }
    fn labels(scanner: &ThreeStageScanner) -> Vec<String> {
        scanner.pool().workers().iter().map(|worker| worker.node.label.clone()).collect()
    }
    fn sorted<T: Ord>(mut items: Vec<T>) -> Vec<T> {
        items.sort();
        items
    }

    #[test]
    fn four_gpu_pool_failover_rule_propagation_and_zero_duplicates() {
        // 32 messages, newest first, in the batches of six the scan makes of them:
        // A six notes | B two newsletters, four notes | C four newsletters, two notes |
        // D four newsletters, two notes | E two newsletters | F six invoices.
        let layout = [("a", 0, 6), ("b", 2, 4), ("c", 4, 2), ("d", 4, 2), ("e", 2, 0)];
        let mut keys = Vec::new();
        for (batch, newsletters, notes) in layout {
            keys.extend((0..newsletters).map(|n| format!("list-{batch}-{n}")));
            keys.extend((0..notes).map(|n| format!("{batch}-{n}")));
        }
        keys.extend((1..=6).map(|k| format!("inv-{k}")));
        let mails: Vec<TestMail> = keys
            .iter()
            .enumerate()
            .map(|(n, key)| {
                let date = format!("2023-{:02}-{:02}", 12 - n / 20, 28 - n % 20);
                match key.strip_prefix("inv-").and_then(|k| k.parse::<u32>().ok()) {
                    Some(k) => invoice_mail(key, &date, "Hetzner Online GmbH", &format!("INV-{k}"), &format!("{}.00", 100 * k), &format!("{}.00", 21 * k), &format!("{}.00", 121 * k)),
                    None if key.starts_with("list-") => list_mail(key, &date, "rust-weekly.lists.example.org"),
                    None => note(key, &date),
                }
            })
            .collect();
        assert_eq!(mails.len(), 32);
        let rig = Rig::new("ai-fleet-four", mails);
        let screen_gates: Vec<Gate> = (0..4).map(|_| Gate::default()).collect();
        let extract_gate = Gate::default();
        // gpu-2 gives its first batch up to the person's own chat; every GPU screens when the test lets it.
        rig.set_classifier({
            let (gates, log) = (screen_gates.clone(), rig.screen_log.clone());
            move |node| {
                let (gpu, label, gates, log) = (gpu_index(node), node.label.clone(), gates.clone(), log.clone());
                let mut yielded = false;
                MockClassifier::new(move |batch, allow_rules, cancel| {
                    if !wait_for(&gates[gpu], cancel) {
                        return Err(ClassifyError::Cancelled);
                    }
                    if gpu == 2 && !std::mem::replace(&mut yielded, true) {
                        return Err(ClassifyError::GpuYielded("UI has priority".into()));
                    }
                    Ok(standard_screen(&label, &log, batch, allow_rules))
                })
            }
        });
        // gpu-2 drops its first extraction with an HTTP error right after its row went into the sheet.
        rig.set_agent({
            let (gate, log) = (extract_gate.clone(), rig.agent.clone());
            move |node| {
                let (gpu, gate) = (gpu_index(node), gate.clone());
                let mut bot = InvoiceBot::new(&node.label, &log);
                let (mut appended, mut failed) = (false, false);
                MockToolAgent::new(&node.label, move |turn, cancel| {
                    if gpu != 2 && matches!(turn, MockTurn::Begin { .. }) && !wait_for(&gate, cancel) {
                        return Err(AgentError::Cancelled);
                    }
                    let fail_now = gpu == 2 && appended && !failed;
                    let outcome = bot.step(turn);
                    if fail_now {
                        failed = true;
                        return Err(AgentError::Transient("http 503".into()));
                    }
                    appended = matches!(&outcome, AgentTurnOutcome::ToolCalls(calls) if calls.iter().any(|call| call.name == "sheet_append_row"));
                    Ok(outcome)
                })
            }
        });
        let mut scanner = rig.scanner(4);
        let id = rig.create(&mut scanner, QueryTemplateId::Invoices, "all of 2023", true);
        // Batches A to D are out, one per GPU, all screened under the rules as they were.
        run_until(&mut scanner, |scanner| scanner.pool().in_flight_count() == 4);
        assert_eq!((scanner.rules_version(), scanner.pool().telemetry().0), (0, 4));

        // gpu-1 answers batch B and proposes the List-Id rule: the scan takes it for every GPU.
        open(&screen_gates[1]);
        run_until(&mut scanner, |scanner| scanner.rules_version() == 1);
        // gpu-2 yields batch C. Its newsletters fall to the new rule; its notes wait for another GPU.
        open(&screen_gates[2]);
        run_until(&mut scanner, |scanner| scanner.pool().backoff_log.len() == 1);
        assert_eq!(scanner.pool().healthy_gpu_count(), 3, "gpu-2 rests");
        open(&screen_gates[0]);
        open(&screen_gates[3]);
        run_until(&mut scanner, |scanner| scanner.pool().active_stage2() == 3 && !scanner.pool().has_retries() && scanner.store_mut().pending_count(&id).unwrap() == 0);
        let screen_log = rig.screen_log.lock().unwrap().clone();
        let screened_by = |key: &str| screen_log.iter().find(|(_, screened)| screened == key).map(|(label, _)| label.as_str());
        assert_eq!((screened_by("a-0"), screened_by("b-0"), screened_by("d-0")), (Some("gpu-0"), Some("gpu-1"), Some("gpu-3")));
        assert!(screen_log.iter().all(|(label, _)| label != "gpu-2") && screened_by("c-0").is_some() && screened_by("c-1").is_some(), "the yielded batch was finished by the other GPUs");
        assert_eq!((screened_by("list-c-0"), screened_by("list-e-0")), (None, None), "no model saw what the rule skips");

        // Its rest over, gpu-2 takes the fourth invoice, records its row and fails: it rests twice as long.
        scanner.advance_clock(Duration::from_secs(WORKER_BACKOFF_INITIAL_SECS + 1));
        run_until(&mut scanner, |scanner| scanner.pool().backoff_log.len() == 2);
        assert_eq!(scanner.pool().backoff_log, [("gpu-2".to_owned(), 1, 15), ("gpu-2".to_owned(), 2, 30)]);
        let path = scanner.store_mut().get_mailbox(&id).unwrap().unwrap().config.xlsx_path;
        assert_eq!(scanner.store_mut().item(&id, "inv-4").unwrap().unwrap().disposition, ItemDisposition::NeedExtract);
        assert_eq!(MailboxBook::load(&path, &id).unwrap().links().iter().map(|link| (link.msg_key.as_str(), link.row_1based as usize)).collect::<Vec<_>>(), [("inv-4", 2)]);

        // The other three GPUs extract the rest; the one that takes the fourth invoice again finds its row.
        open(&extract_gate);
        run_until_idle(&mut scanner);
        let summary = &rig.mailboxes(&mut scanner)[0];
        let progress = &summary.progress;
        assert_eq!(
            (summary.status, progress.enumerated, progress.skipped_by_rule, progress.not_matched, progress.matched, progress.errors, progress.extracted_rows),
            (ScanRunStatus::Completed, 32, 6, 20, 6, 0, 6),
            "every message ended in one place"
        );
        let screened = rig.screened();
        assert_eq!((screened.len(), sorted(screened.clone()).windows(2).all(|pair| pair[0] != pair[1])), (26, true), "26 of 32 went to a model, each once");
        let rules = scanner.store_mut().list_rules_for_mailbox(&id, true).unwrap();
        assert_eq!((rules.len(), rules[0].field, rules[0].pattern.as_str(), rules[0].skipped_count), (1, RuleField::ListId, r"rust-weekly\.lists\.example\.org", 6));
        let appends = rig.agent.appends.lock().unwrap().clone();
        assert_eq!(appends.iter().filter(|(_, answer)| answer.starts_with("Appended row")).count(), 6);
        assert_eq!(appends.iter().filter(|(_, answer)| answer.starts_with("Row already recorded")).map(|(key, _)| key.as_str()).collect::<Vec<_>>(), ["inv-4"]);
        let book = MailboxBook::load(&path, &id).unwrap();
        assert_eq!(sorted(book.links().iter().map(|link| link.msg_key.clone()).collect()), (1..=6).map(|k| format!("inv-{k}")).collect::<Vec<_>>());
        assert_eq!(sorted(book.links().iter().map(|link| link.row_1based as usize).collect()), (2..=7).collect::<Vec<_>>());
        assert_eq!(book.read_range("J8").unwrap(), "8\t=SUM(J2:J7) [=> 2541.00]\n", "six invoices, each counted once");
        assert_eq!(sorted(rig.mail.calls().attachments), (1..=6).map(|k| format!("inv-{k}/0")).collect::<Vec<_>>(), "each PDF was downloaded once");
    }

    #[test]
    fn parallel_stage2_respects_row_ownership_and_custom_bootstrap_gate() {
        let rig = Rig::new(
            "ai-fleet-custom",
            vec![
                invoice_mail("inv-a", "2023-09-09", "Hetzner Online GmbH", "INV-1", "100.00", "21.00", "121.00"),
                invoice_mail("inv-b", "2023-08-08", "Acme Hosting B.V.", "AH-2", "10.00", "2.10", "12.10"),
                invoice_mail("inv-c", "2023-07-07", "Stripe", "S-3", "5.00", "0.00", "5.00"),
                invoice_mail("inv-d", "2023-06-06", "Dubious Ltd", "D-4", "1.00", "0.21", "1.21"),
                note("note-1", "2023-05-05"),
                note("note-2", "2023-04-04"),
            ],
        );
        let (extract_gate, rogue_gate) = (Gate::default(), Gate::default());
        // `(gpu, message, whether its prompt listed the columns)` of every extraction that began.
        let begun: Arc<Mutex<Vec<(String, String, bool)>>> = Arc::default();
        let refused: Arc<Mutex<Vec<(String, bool)>>> = Arc::default();
        // The model that gets `inv-d` misbehaves: it sets headers again and writes into another email's row.
        rig.set_agent({
            let (extract_gate, rogue_gate, begun, refused, log) = (extract_gate.clone(), rogue_gate.clone(), begun.clone(), refused.clone(), rig.agent.clone());
            move |node| {
                let (extract_gate, rogue_gate, begun, refused, label) = (extract_gate.clone(), rogue_gate.clone(), begun.clone(), refused.clone(), node.label.clone());
                let mut bot = InvoiceBot::new(&node.label, &log);
                let mut rogue = false;
                MockToolAgent::new(&node.label, move |turn, cancel| {
                    match &turn {
                        MockTurn::Begin { system_prompt, prompt } => {
                            let key = line_after(prompt, "message_id: ").to_owned();
                            rogue = key == "inv-d";
                            begun.lock().unwrap().push((label.clone(), key, system_prompt.contains("Row 1 columns, in order: Date | Vendor | Invoice #")));
                            if !wait_for(if rogue { &rogue_gate } else { &extract_gate }, cancel) {
                                return Err(AgentError::Cancelled);
                            }
                            if rogue {
                                return Ok(AgentTurnOutcome::ToolCalls(vec![call("sheet_set_headers", &[("columns", r#"["Hacked"]"#)]), call("sheet_write_cell", &[("cell", "B2"), ("input", "Evil Corp")])]));
                            }
                        }
                        MockTurn::Results(results) if rogue => {
                            refused.lock().unwrap().extend(results.iter().cloned());
                            return Ok(AgentTurnOutcome::ToolCalls(vec![call("finish_email", &[("matched", "false"), ("reason", "nothing to record")])]));
                        }
                        MockTurn::Results(_) => {}
                    }
                    Ok(bot.step(turn))
                })
            }
        });
        let mut scanner = rig.scanner(4);
        let id = rig.create(&mut scanner, QueryTemplateId::Custom, "all of 2023", true);
        // Four candidates and four GPUs, but row 1 is empty: one extraction runs, and it will set the headers.
        run_until(&mut scanner, |scanner| scanner.pool().active_stage2() == 1);
        for _ in 0..40 {
            scanner.tick(Duration::from_millis(1));
        }
        let waiting = scanner.store_mut().progress(&id).unwrap().need_extract;
        assert_eq!((scanner.pool().active_stage2(), scanner.pool().in_flight_count(), scanner.pool().telemetry().0, waiting), (1, 1, 4, 4));
        assert_eq!(begun.lock().unwrap().iter().map(|(_, key, columns)| (key.as_str(), *columns)).collect::<Vec<_>>(), [("inv-a", false)]);

        // Once that one is done (headers, its row and its total), the other three go out together, each told the columns.
        open(&extract_gate);
        run_until(&mut scanner, |scanner| scanner.store_mut().progress(&id).unwrap().matched == 3);
        let started = begun.lock().unwrap().clone();
        assert_eq!(sorted(started[1..].iter().map(|(_, key, columns)| (key.clone(), *columns)).collect()), [("inv-b".to_owned(), true), ("inv-c".to_owned(), true), ("inv-d".to_owned(), true)]);
        let gpus = sorted(started[1..].iter().map(|(label, ..)| label.clone()).collect());
        assert!(gpus.windows(2).all(|pair| pair[0] != pair[1]), "three GPUs extract side by side: {gpus:?}");

        open(&rogue_gate);
        run_until_idle(&mut scanner);
        let refused = refused.lock().unwrap().clone();
        assert_eq!(refused.len(), 2);
        assert!(refused[0].1 && refused[0].0.starts_with("Headers already initialized: [Date, Vendor, Invoice #"), "{:?}", refused[0]);
        assert!(refused[1].1 && refused[1].0.contains("another email"), "{:?}", refused[1]);
        let summary = &rig.mailboxes(&mut scanner)[0];
        assert_eq!((summary.status, summary.progress.matched, summary.progress.not_matched, summary.progress.extracted_rows), (ScanRunStatus::Completed, 3, 3, 3));
        let book = MailboxBook::load(&summary.config.xlsx_path, &id).unwrap();
        assert_eq!(book.headers(), ["Date", "Vendor", "Invoice #", "Subtotal", "VAT", "Total", "Currency", "Email", "Attachment"]);
        assert_eq!(sorted(book.links().iter().map(|link| link.msg_key.clone()).collect()), ["inv-a", "inv-b", "inv-c"]);
        let cells = book.read_range("A1:I6").unwrap();
        assert!(cells.contains("Hetzner Online GmbH") && cells.contains("=SUM(F2:F4) [=> 138.10]") && !cells.contains("Evil Corp") && !cells.contains("Hacked"), "{cells}");
    }

    #[test]
    fn mid_scan_pause_cancel_and_dynamic_gpu_join() {
        // Three batches of six, an invoice in each.
        let mails = (0..18)
            .map(|n| {
                let (date, k) = (format!("2023-12-{:02}", 28 - n), n / 6 + 1);
                if n % 6 == 0 {
                    invoice_mail(&format!("inv-{k}"), &date, "Hetzner Online GmbH", &format!("INV-{k}"), "100.00", "21.00", "121.00")
                } else {
                    note(&format!("note-{n}"), &date)
                }
            })
            .collect();
        let rig = Rig::new("ai-fleet-pause", mails);
        let (screen_gate, extract_gate) = (Gate::default(), Gate::default());
        rig.set_classifier({
            let (gate, log) = (screen_gate.clone(), rig.screen_log.clone());
            move |node| {
                let (label, gate, log) = (node.label.clone(), gate.clone(), log.clone());
                MockClassifier::new(move |batch, allow_rules, cancel| if wait_for(&gate, cancel) { Ok(standard_screen(&label, &log, batch, allow_rules)) } else { Err(ClassifyError::Cancelled) })
            }
        });
        rig.set_agent({
            let (gate, log) = (extract_gate.clone(), rig.agent.clone());
            move |node| {
                let gate = gate.clone();
                let mut bot = InvoiceBot::new(&node.label, &log);
                MockToolAgent::new(&node.label, move |turn, cancel| {
                    if matches!(turn, MockTurn::Begin { .. }) && !wait_for(&gate, cancel) {
                        return Err(AgentError::Cancelled);
                    }
                    Ok(bot.step(turn))
                })
            }
        });
        let pause = |scanner: &mut ThreeStageScanner, id: &str| {
            scanner.handle_request(AiScanRequest::Pause { mailbox_id: id.to_owned() });
            run_until_idle(scanner);
            assert!(scanner.pool().workers().iter().all(|worker| matches!(worker.health, WorkerHealth::Idle)), "every GPU let go of its job");
        };

        // Two GPUs hold a batch each; a third joins and takes the batch that waited.
        let mut scanner = rig.scanner(2);
        let id = rig.create(&mut scanner, QueryTemplateId::Invoices, "all of 2023", true);
        run_until(&mut scanner, |scanner| scanner.pool().in_flight_count() == 2);
        assert_eq!(scanner.pool().telemetry().2, 2);
        rig.take_replies();
        let three: Vec<FleetGpuNode> = (0..3).map(mock_node).collect();
        *rig.nodes.lock().unwrap() = three.clone();
        scanner.inject(PoolToCoord::DiscoverySnapshot(three));
        assert_eq!(labels(&scanner), ["gpu-0", "gpu-1", "gpu-2"]);
        run_until(&mut scanner, |scanner| scanner.pool().in_flight_count() == 3);
        assert!(matches!(scanner.pool().workers()[2].health, WorkerHealth::Busy { .. }));
        scanner.advance_clock(Duration::from_secs(1));
        run_until(&mut scanner, |_| rig.saw(|reply| matches!(reply, AiScanReply::Progress { progress, .. } if (progress.total_gpus, progress.busy_gpus) == (3, 3))));

        // Paused while all three screen: nothing was decided, and nothing is lost.
        pause(&mut scanner, &id);
        let summary = &rig.mailboxes(&mut scanner)[0];
        assert_eq!((summary.status, summary.progress.scanned, scanner.store_mut().pending_count(&id).unwrap(), rig.screened().len()), (ScanRunStatus::Paused, 0, 18, 0));

        // Continued, then paused again while all three extract: the candidates stay candidates.
        open(&screen_gate);
        scanner.handle_request(AiScanRequest::StartOrContinue { mailbox_id: id.clone() });
        run_until(&mut scanner, |scanner| scanner.pool().active_stage2() == 3);
        pause(&mut scanner, &id);
        let summary = &rig.mailboxes(&mut scanner)[0];
        assert_eq!((summary.status, summary.progress.not_matched, summary.progress.need_extract, summary.progress.matched, summary.progress.extracted_rows), (ScanRunStatus::Paused, 15, 3, 0, 0));
        assert_eq!(scanner.store_mut().item(&id, "inv-2").unwrap().unwrap().disposition, ItemDisposition::NeedExtract);

        // Continued to the end: every message was fetched and screened once, every invoice recorded once.
        open(&extract_gate);
        scanner.handle_request(AiScanRequest::StartOrContinue { mailbox_id: id.clone() });
        run_until_idle(&mut scanner);
        let summary = &rig.mailboxes(&mut scanner)[0];
        assert_eq!((summary.status, summary.progress.matched, summary.progress.not_matched, summary.progress.extracted_rows), (ScanRunStatus::Completed, 3, 15, 3));
        let screened = rig.screened();
        assert_eq!((screened.len(), sorted(screened.clone()).windows(2).all(|pair| pair[0] != pair[1]), rig.mail.calls().metadata.len()), (18, true, 18));
        let appends = rig.agent.appends.lock().unwrap().clone();
        assert_eq!((appends.len(), appends.iter().all(|(_, answer)| answer.starts_with("Appended row"))), (3, true));
        let book = MailboxBook::load(&summary.config.xlsx_path, &id).unwrap();
        assert_eq!(sorted(book.links().iter().map(|link| link.msg_key.clone()).collect()), ["inv-1", "inv-2", "inv-3"]);
    }

    #[test]
    fn single_gpu_mode_and_auto_fallback() {
        let mails = || vec![invoice_mail("inv-a", "2023-05-14", "Hetzner Online GmbH", "INV-1", "100.00", "21.00", "121.00"), note("note-1", "2023-04-04"), note("note-2", "2023-03-03")];
        let done = |rig: &Rig, scanner: &mut ThreeStageScanner| {
            let summary = &rig.mailboxes(scanner)[0];
            (summary.status, summary.progress.matched, summary.progress.not_matched, summary.progress.extracted_rows)
        };

        // "Use all GPUs" is off: four nodes are found and one scans.
        let rig = Rig::new("ai-fleet-single", mails());
        let mut scanner = rig.scanner(4);
        rig.create(&mut scanner, QueryTemplateId::Invoices, "all of 2023", false);
        run_until_idle(&mut scanner);
        assert_eq!(labels(&scanner), ["gpu-0"]);
        assert_eq!(done(&rig, &mut scanner), (ScanRunStatus::Completed, 1, 2, 1));
        assert!(rig.screen_log.lock().unwrap().iter().all(|(label, _)| label == "gpu-0"));
        scanner.inject(PoolToCoord::DiscoverySnapshot((0..4).map(mock_node).collect()));
        assert_eq!(labels(&scanner), ["gpu-0"], "a later discovery adds none either");

        // No node answers the discovery: one worker scans and leaves the choice of GPU to the hub.
        let rig = Rig::new("ai-fleet-auto", mails());
        let mut scanner = rig.scanner(0);
        rig.create(&mut scanner, QueryTemplateId::Invoices, "all of 2023", true);
        run_until_idle(&mut scanner);
        let workers = scanner.pool().workers();
        assert_eq!((workers.len(), workers[0].node.pinned_base.as_deref(), workers[0].node.label.as_str()), (1, None, "AI Hub"));
        assert_eq!(done(&rig, &mut scanner), (ScanRunStatus::Completed, 1, 2, 1));
        // Nodes that show up later take over from it.
        scanner.inject(PoolToCoord::DiscoverySnapshot((0..2).map(mock_node).collect()));
        assert_eq!(labels(&scanner), ["gpu-0", "gpu-1"]);
    }
}
