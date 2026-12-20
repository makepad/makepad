//! Fleet-sticky backend abstraction, slot-headroom tracker, `HubFleetBackend`,
//! `MockSwarmBackend`, and dry-run slot allocation planner.

use crate::task::SwarmTask;
use crate::tools::ToolCall;
use makepad_ai_hub::client::{ContentProvider, LocalService};
use makepad_ai_hub::error::AssetAiError;
use makepad_ai_hub::fleet::{
    gpu_rank, pick_sticky_box, slot_headroom, BoxSnapshot, FleetConfig, SlotHeadroom,
    StickySessionRouter,
};
use makepad_ai_hub::protocol::{
    ChatMessageJson, GenerateRequestJson, ModelInfoJson, ReasoningEffort, JOB_STATE_CANCELLED,
    JOB_STATE_DONE, JOB_STATE_ERROR, MODEL_STATE_LOADED, MODEL_STATE_READY,
};
use makepad_ai_hub::registry::Domain;
use makepad_strict_json::{self as json, Value};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Single chat turn request sent by the swarm runner to a backend.
#[derive(Clone, Debug)]
pub struct TurnRequest {
    pub task_id: String,
    pub session_id: String,
    pub prefix_id: Option<String>,
    pub model_family: String,
    pub reasoning_effort: ReasoningEffort,
    pub system_prompt: String,
    pub messages: Vec<ChatMessageJson>,
    pub turn_index: usize,
    pub cycle: usize,
    pub max_tokens: Option<u32>,
    pub temperature: f64,
    pub seed: u64,
}

/// Completed assistant response for one turn, including routing provenance.
#[derive(Clone, Debug)]
pub struct TurnResponse {
    pub raw_text: String,
    pub structured_tool_calls: Vec<ToolCall>,
    pub node_url: String,
    pub model_id: String,
    pub sticky_hit: bool,
    pub failover_occurred: bool,
}

/// Typed backend errors so the dispatcher distinguishes backpressure, failover,
/// and permanent capability gaps cleanly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BackendError {
    /// Healthy fleet nodes exist, but every decode slot is currently occupied.
    FleetSaturated(String),
    /// No healthy fleet node can serve the requested model family.
    NoEligibleNode(String),
    /// A node failed mid-turn and no healthy failover peer could serve it.
    NodeUnavailable { node_url: String, reason: String },
    /// The model backend returned an error while generating.
    GenerationFailed(String),
}

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FleetSaturated(msg) => write!(f, "fleet saturated: {msg}"),
            Self::NoEligibleNode(msg) => write!(f, "no eligible node: {msg}"),
            Self::NodeUnavailable { node_url, reason } => {
                write!(f, "node '{node_url}' unavailable: {reason}")
            }
            Self::GenerationFailed(msg) => write!(f, "generation failed: {msg}"),
        }
    }
}

impl std::error::Error for BackendError {}

/// Backend seam implemented by [`HubFleetBackend`] (real HTTP fleet) and
/// [`MockSwarmBackend`] (deterministic in-memory fleet for tests).
pub trait SwarmBackend: Send + Sync {
    fn fleet_snapshots(&self) -> Vec<BoxSnapshot>;

    fn refresh_fleet(&self) -> Result<(), BackendError> {
        Ok(())
    }

    fn execute_turn(&self, request: &TurnRequest) -> Result<TurnResponse, BackendError>;

    fn release_session(&self, session_id: &str);

    fn wait_for_slot(&self, timeout: Duration) -> bool;

    fn total_slot_capacity(&self, model_family: &str) -> usize;

    fn local_claimed_total(&self) -> u64;
}

// ---------------------------------------------------------------------------
// Shared FleetSlotTracker: StickySessionRouter + SlotHeadroom + Balancing
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlotRoute {
    pub node_url: String,
    pub model_id: String,
    pub sticky_hit: bool,
    pub failover_occurred: bool,
}

#[derive(Default)]
struct TrackerState {
    snapshots: Vec<BoxSnapshot>,
    router: StickySessionRouter,
    /// `session_id -> base_url` currently holding a local slot reservation.
    session_nodes: HashMap<String, String>,
    /// `base_url -> locally claimed sessions`.
    node_claimed: HashMap<String, u64>,
    /// `base_url -> currently executing turns`.
    node_active_turns: HashMap<String, u64>,
    /// `base_url -> peak concurrent claimed sessions observed`.
    node_peak_claimed: HashMap<String, u64>,
}

/// Thread-safe fleet router and slot-reservation tracker wrapping
/// [`StickySessionRouter`] and [`slot_headroom`].
///
/// Enforces three invariants:
/// 1. Existing healthy sessions always stay sticky on their pinned node.
/// 2. Cold sessions spread across eligible nodes proportional to decode-slot
///    capacity and never oversubscribe a node past its `SlotHeadroom`.
/// 3. Node failures invalidate the dead node via
///    [`StickySessionRouter::invalidate_node`] and release its local slots.
pub struct FleetSlotTracker {
    state: Mutex<TrackerState>,
    slot_freed: Condvar,
}

impl Default for FleetSlotTracker {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

impl FleetSlotTracker {
    pub fn new(snapshots: Vec<BoxSnapshot>) -> Self {
        Self {
            state: Mutex::new(TrackerState {
                snapshots,
                router: StickySessionRouter::new(),
                ..Default::default()
            }),
            slot_freed: Condvar::new(),
        }
    }

    pub fn snapshots(&self) -> Vec<BoxSnapshot> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshots
            .clone()
    }

    pub fn update_snapshots(&self, snapshots: Vec<BoxSnapshot>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.snapshots = snapshots;
        self.slot_freed.notify_all();
    }

    pub fn mark_node_offline(&self, base_url: &str) {
        let target = normalize_url(base_url);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for snap in &mut guard.snapshots {
            if normalize_url(&snap.base_url) == target {
                snap.health = None;
            }
        }
        guard.router.invalidate_node(target);
        // Release local slot claims on the dead node so failover sessions acquire fresh peers.
        guard
            .session_nodes
            .retain(|_, url| normalize_url(url) != target);
        guard.node_claimed.remove(target);
        guard.node_active_turns.remove(target);
        self.slot_freed.notify_all();
    }

    pub fn mark_node_busy(&self, base_url: &str, session_id: &str, was_sticky: bool) {
        let target = normalize_url(base_url);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for snap in &mut guard.snapshots {
            if normalize_url(&snap.base_url) == target {
                if let Some(health) = snap.health.as_mut() {
                    if let Some(lanes) = health.lanes.as_mut() {
                        lanes.slots_free = 0;
                        lanes.slots_claimed = lanes.slots_total;
                    } else {
                        health.jobs_pending = Some(health.jobs_pending.unwrap_or(0).max(1));
                    }
                }
            }
        }
        if !was_sticky {
            guard.router.forget_session(session_id);
            if let Some(prev) = guard.session_nodes.remove(session_id) {
                decrement_counter(&mut guard.node_claimed, &prev);
            }
        }
    }

    /// Invalidates a failed node via `StickySessionRouter::invalidate_node`,
    /// drops its local reservation for `session_id`, and wakes waiting workers.
    pub fn invalidate_node(&self, base_url: &str, session_id: Option<&str>) {
        let target = normalize_url(base_url);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.router.invalidate_node(target);
        for snap in &mut guard.snapshots {
            if normalize_url(&snap.base_url) == target {
                snap.health = None;
            }
        }
        if let Some(session) = session_id {
            if let Some(prev) = guard.session_nodes.remove(session) {
                decrement_counter(&mut guard.node_claimed, &prev);
            }
        }
        guard
            .session_nodes
            .retain(|_, url| normalize_url(url) != target);
        guard.node_claimed.remove(target);
        guard.node_active_turns.remove(target);
        self.slot_freed.notify_all();
    }

    pub fn pinned_node(&self, session_id: &str) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .router
            .pinned_node(session_id)
    }

    pub fn peak_claimed_by_node(&self) -> BTreeMap<String, u64> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .node_peak_claimed
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect()
    }

    pub fn local_claimed_total(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .node_claimed
            .values()
            .copied()
            .sum()
    }

    pub fn total_slot_capacity(&self, model_family: &str) -> usize {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let filtered = filter_snapshots_for_family(&guard.snapshots, model_family);
        filtered
            .iter()
            .filter(|snap| {
                pick_sticky_box(std::slice::from_ref(*snap), None, "chat", None, None, None)
                    .is_some()
            })
            .map(|snap| slot_headroom(snap).slots_total as usize)
            .sum()
    }

    /// Routes `session_id` to its sticky node if still healthy, or claims a
    /// slot on the best eligible node with free decode-slot headroom.
    pub fn acquire_route(
        &self,
        session_id: &str,
        prefix_id: Option<&str>,
        model_family: &str,
    ) -> Result<SlotRoute, BackendError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let filtered = filter_snapshots_for_family(&guard.snapshots, model_family);
        if filtered.is_empty() {
            return Err(BackendError::NoEligibleNode(format!(
                "no healthy fleet node advertises model family '{model_family}'"
            )));
        }

        let had_prior_pin = guard.session_nodes.contains_key(session_id)
            || guard.router.pinned_node(session_id).is_some();

        // 1. Honor an existing healthy session pin unconditionally for KV/DeltaNet affinity.
        if guard.router.pinned_node(session_id).is_some() {
            if let Some(route) =
                guard
                    .router
                    .route(&filtered, Some(session_id), prefix_id, None, "chat", None)
            {
                if route.sticky_hit {
                    if !guard.session_nodes.contains_key(session_id) {
                        record_claim(&mut guard, session_id, &route.base_url);
                    }
                    *guard
                        .node_active_turns
                        .entry(route.base_url.clone())
                        .or_insert(0) += 1;
                    return Ok(SlotRoute {
                        node_url: route.base_url,
                        model_id: route.model,
                        sticky_hit: true,
                        failover_occurred: false,
                    });
                }
            }
            // Previously pinned node is gone/unhealthy; release its old slot before failing over.
            if let Some(prev) = guard.session_nodes.remove(session_id) {
                decrement_counter(&mut guard.node_claimed, &prev);
            }
            guard.router.forget_session(session_id);
        }

        // 2. Cold placement (or failover): evaluate every eligible node's effective SlotHeadroom.
        let mut eligible_count = 0usize;
        let mut best: Option<(
            u32,                 // model residency rank (loaded=4 > ready=3 > other)
            u64,                 // effective_claimed
            u64,                 // slots_total
            u64,                 // effective_free
            u64,                 // effective_active
            u64,                 // queue_depth
            u32,                 // gpu_rank
            u64,                 // deterministic tiebreak
            usize,               // index into filtered
        )> = None;

        for (idx, snap) in filtered.iter().enumerate() {
            let Some(probe) = pick_sticky_box(
                std::slice::from_ref(snap),
                None,
                "chat",
                None,
                Some(session_id),
                None,
            ) else {
                continue;
            };
            eligible_count += 1;

            let headroom = slot_headroom(snap);
            let local_claimed = *guard.node_claimed.get(&snap.base_url).unwrap_or(&0);
            let local_active = *guard.node_active_turns.get(&snap.base_url).unwrap_or(&0);
            let slots_total = headroom.slots_total.max(1);
            let effective_free = headroom
                .slots_free
                .min(slots_total.saturating_sub(local_claimed));
            if effective_free == 0 {
                continue;
            }
            let effective_claimed = slots_total.saturating_sub(effective_free);
            let effective_active = headroom.lanes_active.max(local_active);
            let residency = model_residency_rank(snap, &probe.model);
            let speed = gpu_rank(snap);
            let tiebreak = fnv1a_pair(session_id, &snap.base_url);

            let is_better = match best {
                None => true,
                Some((
                    b_res,
                    b_claimed,
                    b_total,
                    b_free,
                    b_active,
                    b_queue,
                    b_speed,
                    b_hash,
                    _,
                )) => {
                    if residency != b_res {
                        residency > b_res
                    } else {
                        // Exact fractional utilization comparison: claimed/total < b_claimed/b_total.
                        let lhs = u128::from(effective_claimed) * u128::from(b_total);
                        let rhs = u128::from(b_claimed) * u128::from(slots_total);
                        if lhs != rhs {
                            lhs < rhs
                        } else {
                            (
                                effective_free,
                                std::cmp::Reverse(effective_active),
                                std::cmp::Reverse(headroom.queue_depth),
                                speed,
                                tiebreak,
                            ) > (
                                b_free,
                                std::cmp::Reverse(b_active),
                                std::cmp::Reverse(b_queue),
                                b_speed,
                                b_hash,
                            )
                        }
                    }
                }
            };
            if is_better {
                best = Some((
                    residency,
                    effective_claimed,
                    slots_total,
                    effective_free,
                    effective_active,
                    headroom.queue_depth,
                    speed,
                    tiebreak,
                    idx,
                ));
            }
        }

        if eligible_count == 0 {
            return Err(BackendError::NoEligibleNode(format!(
                "no admitted fleet node can serve model family '{model_family}'"
            )));
        }

        let Some((_, _, _, _, _, _, _, _, chosen_idx)) = best else {
            return Err(BackendError::FleetSaturated(format!(
                "all decode slots across {eligible_count} eligible '{model_family}' node(s) are occupied"
            )));
        };

        let chosen_snap = filtered[chosen_idx].clone();
        let route = guard
            .router
            .route(
                std::slice::from_ref(&chosen_snap),
                Some(session_id),
                prefix_id,
                None,
                "chat",
                None,
            )
            .ok_or_else(|| {
                BackendError::NoEligibleNode(format!(
                    "failed to bind session '{session_id}' to '{}'",
                    chosen_snap.base_url
                ))
            })?;

        record_claim(&mut guard, session_id, &route.base_url);
        *guard
            .node_active_turns
            .entry(route.base_url.clone())
            .or_insert(0) += 1;

        Ok(SlotRoute {
            node_url: route.base_url,
            model_id: route.model,
            sticky_hit: false,
            failover_occurred: had_prior_pin,
        })
    }

    pub fn finish_turn(&self, node_url: &str) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        decrement_counter(&mut guard.node_active_turns, node_url);
    }

    pub fn release_session(&self, session_id: &str) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.router.forget_session(session_id);
        if let Some(node_url) = guard.session_nodes.remove(session_id) {
            decrement_counter(&mut guard.node_claimed, &node_url);
        }
        self.slot_freed.notify_all();
    }

    pub fn wait_for_slot(&self, timeout: Duration) -> bool {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (_guard, _) = self
            .slot_freed
            .wait_timeout(guard, timeout)
            .unwrap_or_else(|e| e.into_inner());
        true
    }
}

fn record_claim(state: &mut TrackerState, session_id: &str, base_url: &str) {
    if let Some(prev) = state
        .session_nodes
        .insert(session_id.to_string(), base_url.to_string())
    {
        if prev == base_url {
            return;
        }
        decrement_counter(&mut state.node_claimed, &prev);
    }
    let count = state.node_claimed.entry(base_url.to_string()).or_insert(0);
    *count += 1;
    let peak = state
        .node_peak_claimed
        .entry(base_url.to_string())
        .or_insert(0);
    if *count > *peak {
        *peak = *count;
    }
}

fn decrement_counter(map: &mut HashMap<String, u64>, key: &str) {
    if let Some(v) = map.get_mut(key) {
        *v = v.saturating_sub(1);
        if *v == 0 {
            map.remove(key);
        }
    }
}

fn normalize_url(url: &str) -> &str {
    url.trim().trim_end_matches('/')
}

fn model_matches_family(model: &ModelInfoJson, family: &str) -> bool {
    let domain_ok =
        model.domain == "chat" || (model.domain == "text" && model.backend == "llm");
    if !domain_ok {
        return false;
    }
    let family = family.trim().to_ascii_lowercase();
    if family.is_empty() {
        return true;
    }
    let id = model.id.to_ascii_lowercase();
    id == family
        || id.starts_with(&format!("{family}-"))
        || id.starts_with(&format!("{family}_"))
}

fn filter_snapshots_for_family(snapshots: &[BoxSnapshot], model_family: &str) -> Vec<BoxSnapshot> {
    snapshots
        .iter()
        .filter_map(|snap| {
            if !snap.is_up() {
                return None;
            }
            let models: Vec<ModelInfoJson> = snap
                .models
                .iter()
                .filter(|m| model_matches_family(m, model_family))
                .cloned()
                .collect();
            if models.is_empty() {
                return None;
            }
            Some(BoxSnapshot {
                base_url: snap.base_url.clone(),
                health: snap.health.clone(),
                models,
            })
        })
        .collect()
}

fn model_residency_rank(snap: &BoxSnapshot, model_id: &str) -> u32 {
    match snap
        .models
        .iter()
        .find(|m| m.id == model_id)
        .map(|m| m.state.as_str())
    {
        Some(MODEL_STATE_LOADED) => 4,
        Some(MODEL_STATE_READY) => 3,
        Some("downloading") => 2,
        Some("absent") => 1,
        _ => 0,
    }
}

fn fnv1a_pair(a: &str, b: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in a
        .as_bytes()
        .iter()
        .chain(b"|")
        .chain(normalize_url(b).as_bytes())
    {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x1000_0000_01b3);
    }
    hash
}

// ---------------------------------------------------------------------------
// HubFleetBackend: Live aihub HTTP fleet over LocalService
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct HubFleetConfig {
    pub fleet: FleetConfig,
    pub bearer_secret: Option<String>,
    pub poll_interval: Duration,
    pub snapshot_ttl: Duration,
    pub max_poll_errors: usize,
}

impl HubFleetConfig {
    pub fn new(fleet: FleetConfig) -> Self {
        let bearer_secret = std::env::var("MAKEPAD_AI_HUB_SECRET")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        Self {
            fleet,
            bearer_secret,
            poll_interval: Duration::from_millis(50),
            snapshot_ttl: Duration::from_secs(15),
            max_poll_errors: 6,
        }
    }
}

/// Live fleet backend talking to `aihub` nodes via [`LocalService`] and
/// routing stickily through [`FleetSlotTracker`].
pub struct HubFleetBackend {
    config: HubFleetConfig,
    tracker: FleetSlotTracker,
    last_refresh: Mutex<Option<Instant>>,
}

impl HubFleetBackend {
    pub fn new(config: HubFleetConfig) -> Self {
        Self {
            config,
            tracker: FleetSlotTracker::default(),
            last_refresh: Mutex::new(None),
        }
    }

    pub fn from_snapshots(config: HubFleetConfig, snapshots: Vec<BoxSnapshot>) -> Self {
        Self {
            config,
            tracker: FleetSlotTracker::new(snapshots),
            last_refresh: Mutex::new(Some(Instant::now())),
        }
    }

    fn service_for(&self, base_url: &str) -> LocalService {
        let svc = LocalService::new(base_url);
        match &self.config.bearer_secret {
            Some(secret) => svc.with_secret(secret.clone()),
            None => svc,
        }
    }

    fn ensure_fresh_snapshots(&self) -> Result<(), BackendError> {
        let needs_refresh = {
            let guard = self.last_refresh.lock().unwrap_or_else(|e| e.into_inner());
            guard.is_none_or(|at| at.elapsed() >= self.config.snapshot_ttl)
        };
        if needs_refresh {
            self.refresh_fleet()?;
        }
        Ok(())
    }

    fn submit_and_poll(
        &self,
        route: &SlotRoute,
        request: &TurnRequest,
    ) -> Result<String, ServiceTurnError> {
        let service = self.service_for(&route.node_url);
        let gen_req = build_generate_request(route, request);
        let job_id = service
            .try_request(Domain::Text, &gen_req)
            .map_err(|err| match err {
                AssetAiError::Busy => ServiceTurnError::Busy(err.to_string()),
                AssetAiError::Http(m) | AssetAiError::HttpTransport(m) => {
                    ServiceTurnError::NodeDropped(m)
                }
                AssetAiError::Unavailable(m) => ServiceTurnError::NodeDropped(m),
                other => ServiceTurnError::GenerationFailed(other.to_string()),
            })?;

        let mut consecutive_poll_errors = 0usize;
        loop {
            match service.poll(&job_id) {
                Ok(status) => {
                    consecutive_poll_errors = 0;
                    match status.state.as_str() {
                        JOB_STATE_DONE => {
                            if let Some(text) = status.text.or(status.partial_text) {
                                return Ok(text);
                            }
                            if let Some(art) = status.artifacts.first() {
                                if let Ok(bytes) = service.fetch_artifact(&art.id) {
                                    return Ok(String::from_utf8_lossy(&bytes.bytes).into_owned());
                                }
                            }
                            return Ok(String::new());
                        }
                        JOB_STATE_ERROR => {
                            let msg = status
                                .error
                                .unwrap_or_else(|| "aihub generation failed".to_string());
                            return Err(ServiceTurnError::GenerationFailed(msg));
                        }
                        JOB_STATE_CANCELLED => {
                            let msg = status
                                .error
                                .unwrap_or_else(|| "aihub job cancelled".to_string());
                            if msg.starts_with("local-use:") {
                                return Err(ServiceTurnError::NodeDropped(msg));
                            }
                            return Err(ServiceTurnError::GenerationFailed(msg));
                        }
                        _ => std::thread::sleep(self.config.poll_interval),
                    }
                }
                Err(err) => {
                    consecutive_poll_errors += 1;
                    if consecutive_poll_errors >= self.config.max_poll_errors {
                        return Err(ServiceTurnError::NodeDropped(format!(
                            "lost node while polling job '{job_id}': {err}"
                        )));
                    }
                    std::thread::sleep(self.config.poll_interval);
                }
            }
        }
    }
}

enum ServiceTurnError {
    Busy(String),
    NodeDropped(String),
    GenerationFailed(String),
}

fn build_generate_request(route: &SlotRoute, request: &TurnRequest) -> GenerateRequestJson {
    let last_user = request
        .messages
        .iter()
        .rev()
        .find(|m| m.role == "user")
        .map(|m| m.text.clone())
        .unwrap_or_default();

    GenerateRequestJson {
        model: route.model_id.clone(),
        domain: Some("chat".to_string()),
        prompt: Some(last_user),
        chat_system: Some(request.system_prompt.clone()),
        chat_messages: Some(request.messages.clone()),
        chat_session: Some(request.session_id.clone()),
        prefix_id: request.prefix_id.clone(),
        reasoning_effort: Some(request.reasoning_effort),
        thinking: if request.reasoning_effort == ReasoningEffort::Off {
            Some(false)
        } else {
            None
        },
        max_tokens: request.max_tokens,
        temperature: Some(request.temperature),
        seed: Some(request.seed),
        queue_policy: Some("queue".to_string()),
        ..Default::default()
    }
}

impl SwarmBackend for HubFleetBackend {
    fn fleet_snapshots(&self) -> Vec<BoxSnapshot> {
        self.tracker.snapshots()
    }

    fn refresh_fleet(&self) -> Result<(), BackendError> {
        let boxes = &self.config.fleet.boxes;
        if boxes.is_empty() {
            return Err(BackendError::NoEligibleNode(
                "fleet config contains no box URLs".to_string(),
            ));
        }

        let snapshots: Vec<BoxSnapshot> = std::thread::scope(|scope| {
            let handles: Vec<_> = boxes
                .iter()
                .map(|url| {
                    scope.spawn(move || {
                        let service = self.service_for(url);
                        let mut snap = BoxSnapshot::new(url);
                        if let Ok(health) = service.health() {
                            snap.health = Some(health);
                            if let Ok(models) = service.list_models() {
                                snap.models = models;
                            }
                        }
                        snap
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or_else(|_| BoxSnapshot::new("")))
                .filter(|s| !s.base_url.is_empty())
                .collect()
        });

        self.tracker.update_snapshots(snapshots);
        *self.last_refresh.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        Ok(())
    }

    fn execute_turn(&self, request: &TurnRequest) -> Result<TurnResponse, BackendError> {
        self.ensure_fresh_snapshots()?;
        let max_attempts = self.config.fleet.boxes.len().max(1);
        let mut failover_occurred = false;

        for _ in 0..max_attempts {
            let route = self.tracker.acquire_route(
                &request.session_id,
                request.prefix_id.as_deref(),
                &request.model_family,
            )?;
            failover_occurred |= route.failover_occurred;

            let result = self.submit_and_poll(&route, request);
            self.tracker.finish_turn(&route.node_url);

            match result {
                Ok(raw_text) => {
                    return Ok(TurnResponse {
                        raw_text,
                        structured_tool_calls: Vec::new(),
                        node_url: route.node_url,
                        model_id: route.model_id,
                        sticky_hit: route.sticky_hit,
                        failover_occurred,
                    });
                }
                Err(ServiceTurnError::Busy(msg)) => {
                    self.tracker
                        .mark_node_busy(&route.node_url, &request.session_id, route.sticky_hit);
                    if route.sticky_hit {
                        return Err(BackendError::FleetSaturated(msg));
                    }
                    // Cold placement hit a stale snapshot on a busy peer; loop to try another peer.
                }
                Err(ServiceTurnError::NodeDropped(reason)) => {
                    self.tracker
                        .invalidate_node(&route.node_url, Some(&request.session_id));
                    failover_occurred = true;
                    // Loop to fail over onto the next healthy peer; if none remain,
                    // `acquire_route` returns `NoEligibleNode` or we return `NodeUnavailable`.
                    if self.tracker.total_slot_capacity(&request.model_family) == 0 {
                        return Err(BackendError::NodeUnavailable {
                            node_url: route.node_url,
                            reason,
                        });
                    }
                }
                Err(ServiceTurnError::GenerationFailed(msg)) => {
                    return Err(BackendError::GenerationFailed(msg));
                }
            }
        }

        Err(BackendError::NoEligibleNode(format!(
            "exhausted failover peers for session '{}'",
            request.session_id
        )))
    }

    fn release_session(&self, session_id: &str) {
        self.tracker.release_session(session_id);
    }

    fn wait_for_slot(&self, timeout: Duration) -> bool {
        self.tracker.wait_for_slot(timeout)
    }

    fn total_slot_capacity(&self, model_family: &str) -> usize {
        self.tracker.total_slot_capacity(model_family)
    }

    fn local_claimed_total(&self) -> u64 {
        self.tracker.local_claimed_total()
    }
}

// ---------------------------------------------------------------------------
// MockSwarmBackend: Zero-network deterministic fleet using real FleetSlotTracker
// ---------------------------------------------------------------------------

/// Specification for one simulated node in [`MockSwarmBackend`].
#[derive(Clone, Debug)]
pub struct MockFleetNode {
    pub base_url: String,
    pub model_id: String,
    pub vram_total_mb: u64,
    pub slots_total: u64,
    pub context_per_slot: u64,
    pub gpu_label: String,
}

impl MockFleetNode {
    pub fn into_snapshot(self) -> BoxSnapshot {
        use makepad_ai_hub::protocol::{HealthJson, LanesJson};

        let mut snap = BoxSnapshot::new(&self.base_url);
        let vram_gb = (self.vram_total_mb as f64 / 1024.0 * 0.65).max(16.0);
        snap.health = Some(HealthJson {
            service: "makepad-asset-ai".to_string(),
            version: "0.3.0".to_string(),
            serving_fleet: Some(true),
            lan_listening: Some(true),
            role: Some("server".to_string()),
            gpu: Some(self.gpu_label),
            vram_free_mb: Some(self.vram_total_mb / 2),
            vram_total_mb: Some(self.vram_total_mb),
            vram_unified: Some(false),
            vram_usable_mb: Some(self.vram_total_mb),
            models_loaded: vec![self.model_id.clone()],
            jobs_pending: Some(0),
            node_id: None,
            node_key: None,
            started_ms: None,
            capabilities: Some(vec!["chat".to_string(), "text".to_string()]),
            vram_reserve_mb: Some(2048),
            ram_free_mb: Some(64 * 1024),
            ram_total_mb: Some(128 * 1024),
            ram_reserve_mb: None,
            ram_idle_mb: None,
            os: Some("linux".to_string()),
            llm_context_configured: Some(self.context_per_slot),
            llm_context_loaded: Some(self.context_per_slot),
            llm_context_max: Some(1_048_576),
            llm_kv: Some("q8".to_string()),
            llm_kv_loaded: Some("q8".to_string()),
            max_job_body_bytes: None,
            fleet: Some("default".to_string()),
            realtime: None,
            lanes: Some(LanesJson {
                model: self.model_id.clone(),
                slots_total: self.slots_total,
                slots_claimed: 0,
                slots_free: self.slots_total,
                lanes_active: 0,
                context_per_slot: self.context_per_slot,
                queue_depth: 0,
            }),
            activity: None,
        });
        snap.models = vec![ModelInfoJson {
            id: self.model_id,
            domain: "text".to_string(),
            backend: "llm".to_string(),
            available: true,
            gated: false,
            vram_gb: Some(vram_gb.min(self.vram_total_mb as f64 / 1024.0 - 2.0)),
            note: None,
            state: MODEL_STATE_LOADED.to_string(),
            progress_done: None,
            progress_total: None,
            downloading_file: None,
            error: None,
            revision: None,
            unavailable_reason: None,
            license_name: None,
            license_url: None,
            license_summary: None,
            license_restriction: None,
            license_sha256: None,
            ram_mb: None,
            ram_measured_ms: None,
        }];
        snap
    }
}

/// Telemetry record captured by [`MockSwarmBackend`] for every turn executed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedTurn {
    pub task_id: String,
    pub session_id: String,
    pub prefix_id: Option<String>,
    pub node_url: String,
    pub model_id: String,
    pub reasoning_effort: ReasoningEffort,
    pub cycle: usize,
    pub turn_index: usize,
    pub sticky_hit: bool,
    pub failover_occurred: bool,
}

/// Output produced by a [`MockTurnHandler`].
#[derive(Clone, Debug)]
pub enum MockTurnReply {
    Text(String),
    Structured(Vec<ToolCall>),
    NodeDropped(String),
    GenerationError(String),
}

pub type MockTurnHandler =
    Arc<dyn Fn(&TurnRequest, &SlotRoute) -> MockTurnReply + Send + Sync + 'static>;

/// Zero-network backend using the real [`FleetSlotTracker`] (`StickySessionRouter`
/// + `SlotHeadroom` + failover) with a programmable turn handler.
pub struct MockSwarmBackend {
    tracker: FleetSlotTracker,
    handler: MockTurnHandler,
    recorded: Mutex<Vec<RecordedTurn>>,
    node_count: usize,
}

impl MockSwarmBackend {
    pub fn new(nodes: Vec<MockFleetNode>, handler: MockTurnHandler) -> Self {
        let node_count = nodes.len();
        let snapshots: Vec<BoxSnapshot> = nodes.into_iter().map(MockFleetNode::into_snapshot).collect();
        Self {
            tracker: FleetSlotTracker::new(snapshots),
            handler,
            recorded: Mutex::new(Vec::new()),
            node_count,
        }
    }

    pub fn from_snapshots(snapshots: Vec<BoxSnapshot>, handler: MockTurnHandler) -> Self {
        let node_count = snapshots.len();
        Self {
            tracker: FleetSlotTracker::new(snapshots),
            handler,
            recorded: Mutex::new(Vec::new()),
            node_count,
        }
    }

    pub fn drop_node(&self, base_url: &str) {
        self.tracker.mark_node_offline(base_url);
    }

    pub fn recorded_turns(&self) -> Vec<RecordedTurn> {
        self.recorded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn peak_claimed_by_node(&self) -> BTreeMap<String, u64> {
        self.tracker.peak_claimed_by_node()
    }

    pub fn pinned_node(&self, session_id: &str) -> Option<String> {
        self.tracker.pinned_node(session_id)
    }
}

impl SwarmBackend for MockSwarmBackend {
    fn fleet_snapshots(&self) -> Vec<BoxSnapshot> {
        self.tracker.snapshots()
    }

    fn execute_turn(&self, request: &TurnRequest) -> Result<TurnResponse, BackendError> {
        let max_attempts = self.node_count.max(1);
        let mut failover_occurred = false;

        for _ in 0..max_attempts {
            let route = self.tracker.acquire_route(
                &request.session_id,
                request.prefix_id.as_deref(),
                &request.model_family,
            )?;
            failover_occurred |= route.failover_occurred;

            let reply = (self.handler)(request, &route);
            self.tracker.finish_turn(&route.node_url);

            match reply {
                MockTurnReply::Text(raw_text) => {
                    self.recorded
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(RecordedTurn {
                            task_id: request.task_id.clone(),
                            session_id: request.session_id.clone(),
                            prefix_id: request.prefix_id.clone(),
                            node_url: route.node_url.clone(),
                            model_id: route.model_id.clone(),
                            reasoning_effort: request.reasoning_effort,
                            cycle: request.cycle,
                            turn_index: request.turn_index,
                            sticky_hit: route.sticky_hit,
                            failover_occurred,
                        });
                    return Ok(TurnResponse {
                        raw_text,
                        structured_tool_calls: Vec::new(),
                        node_url: route.node_url,
                        model_id: route.model_id,
                        sticky_hit: route.sticky_hit,
                        failover_occurred,
                    });
                }
                MockTurnReply::Structured(calls) => {
                    self.recorded
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(RecordedTurn {
                            task_id: request.task_id.clone(),
                            session_id: request.session_id.clone(),
                            prefix_id: request.prefix_id.clone(),
                            node_url: route.node_url.clone(),
                            model_id: route.model_id.clone(),
                            reasoning_effort: request.reasoning_effort,
                            cycle: request.cycle,
                            turn_index: request.turn_index,
                            sticky_hit: route.sticky_hit,
                            failover_occurred,
                        });
                    return Ok(TurnResponse {
                        raw_text: String::new(),
                        structured_tool_calls: calls,
                        node_url: route.node_url,
                        model_id: route.model_id,
                        sticky_hit: route.sticky_hit,
                        failover_occurred,
                    });
                }
                MockTurnReply::NodeDropped(reason) => {
                    self.tracker
                        .invalidate_node(&route.node_url, Some(&request.session_id));
                    failover_occurred = true;
                    if self.tracker.total_slot_capacity(&request.model_family) == 0 {
                        return Err(BackendError::NodeUnavailable {
                            node_url: route.node_url,
                            reason,
                        });
                    }
                }
                MockTurnReply::GenerationError(msg) => {
                    return Err(BackendError::GenerationFailed(msg));
                }
            }
        }

        Err(BackendError::NoEligibleNode(format!(
            "exhausted failover peers for session '{}'",
            request.session_id
        )))
    }

    fn release_session(&self, session_id: &str) {
        self.tracker.release_session(session_id);
    }

    fn wait_for_slot(&self, timeout: Duration) -> bool {
        self.tracker.wait_for_slot(timeout)
    }

    fn total_slot_capacity(&self, model_family: &str) -> usize {
        self.tracker.total_slot_capacity(model_family)
    }

    fn local_claimed_total(&self) -> u64 {
        self.tracker.local_claimed_total()
    }
}

// ---------------------------------------------------------------------------
// Dry-Run Slot Allocation Planner (used by `local-swarm plan` & `--dry-run`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodePlanSummary {
    pub node_url: String,
    pub online: bool,
    pub headroom: SlotHeadroom,
    pub assigned_tasks: usize,
    pub model_ids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskPlanEntry {
    pub task_id: String,
    pub title: String,
    pub session_id: String,
    pub model_family: String,
    pub prefix_id: Option<String>,
    pub assigned_node: Option<String>,
    pub assigned_model: Option<String>,
    pub status: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlotAllocationPlan {
    pub total_fleet_slots: u64,
    pub nodes: Vec<NodePlanSummary>,
    pub assignments: Vec<TaskPlanEntry>,
    pub queued_for_backpressure: usize,
    pub unroutable: usize,
}

impl SlotAllocationPlan {
    pub fn to_json_value(&self) -> Value {
        json::obj(vec![
            ("total_fleet_slots", Value::Int(self.total_fleet_slots as i64)),
            (
                "queued_for_backpressure",
                Value::Int(self.queued_for_backpressure as i64),
            ),
            ("unroutable", Value::Int(self.unroutable as i64)),
            (
                "nodes",
                Value::Arr(
                    self.nodes
                        .iter()
                        .map(|n| {
                            json::obj(vec![
                                ("node_url", json::s(&n.node_url)),
                                ("online", Value::Bool(n.online)),
                                ("slots_total", Value::Int(n.headroom.slots_total as i64)),
                                ("slots_free", Value::Int(n.headroom.slots_free as i64)),
                                ("lanes_active", Value::Int(n.headroom.lanes_active as i64)),
                                ("assigned_tasks", Value::Int(n.assigned_tasks as i64)),
                                (
                                    "models",
                                    Value::Arr(
                                        n.model_ids.iter().map(|m| json::s(m.as_str())).collect(),
                                    ),
                                ),
                            ])
                        })
                        .collect(),
                ),
            ),
            (
                "assignments",
                Value::Arr(
                    self.assignments
                        .iter()
                        .map(|a| {
                            json::obj(vec![
                                ("task_id", json::s(&a.task_id)),
                                ("title", json::s(&a.title)),
                                ("session_id", json::s(&a.session_id)),
                                ("model_family", json::s(&a.model_family)),
                                (
                                    "prefix_id",
                                    a.prefix_id.as_deref().map_or(Value::Null, json::s),
                                ),
                                (
                                    "assigned_node",
                                    a.assigned_node.as_deref().map_or(Value::Null, json::s),
                                ),
                                (
                                    "assigned_model",
                                    a.assigned_model.as_deref().map_or(Value::Null, json::s),
                                ),
                                ("status", json::s(&a.status)),
                            ])
                        })
                        .collect(),
                ),
            ),
        ])
    }

    pub fn format_human(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "Local Swarm Slot Plan: {} task(s), {} total fleet slot(s), {} queued, {} unroutable\n",
            self.assignments.len(),
            self.total_fleet_slots,
            self.queued_for_backpressure,
            self.unroutable
        ));
        out.push_str("Fleet nodes:\n");
        for node in &self.nodes {
            let state = if node.online { "online" } else { "offline" };
            out.push_str(&format!(
                "  - {} [{}] free={}/{} active={} planned={} models=[{}]\n",
                node.node_url,
                state,
                node.headroom.slots_free,
                node.headroom.slots_total,
                node.headroom.lanes_active,
                node.assigned_tasks,
                node.model_ids.join(", ")
            ));
        }
        out.push_str("Task assignments:\n");
        for item in &self.assignments {
            out.push_str(&format!(
                "  - {} ({}) -> node={} model={} [{}]\n",
                item.task_id,
                item.title,
                item.assigned_node.as_deref().unwrap_or("-"),
                item.assigned_model.as_deref().unwrap_or("-"),
                item.status
            ));
        }
        out
    }
}

/// Computes a dry-run initial slot allocation plan for `tasks` over `snapshots`
/// using the exact same [`FleetSlotTracker`] placement logic as live runs.
pub fn plan_allocations(snapshots: &[BoxSnapshot], tasks: &[SwarmTask]) -> SlotAllocationPlan {
    let tracker = FleetSlotTracker::new(snapshots.to_vec());
    let mut assigned_per_node: HashMap<String, usize> = HashMap::new();
    let mut assignments = Vec::with_capacity(tasks.len());
    let mut queued_for_backpressure = 0usize;
    let mut unroutable = 0usize;

    for task in tasks {
        let session_id = task.session_id();
        match tracker.acquire_route(&session_id, task.prefix_id.as_deref(), &task.model_family) {
            Ok(route) => {
                *assigned_per_node.entry(route.node_url.clone()).or_insert(0) += 1;
                assignments.push(TaskPlanEntry {
                    task_id: task.id.clone(),
                    title: task.title.clone(),
                    session_id,
                    model_family: task.model_family.clone(),
                    prefix_id: task.prefix_id.clone(),
                    assigned_node: Some(route.node_url),
                    assigned_model: Some(route.model_id),
                    status: "immediate".to_string(),
                });
            }
            Err(BackendError::FleetSaturated(_)) => {
                queued_for_backpressure += 1;
                assignments.push(TaskPlanEntry {
                    task_id: task.id.clone(),
                    title: task.title.clone(),
                    session_id,
                    model_family: task.model_family.clone(),
                    prefix_id: task.prefix_id.clone(),
                    assigned_node: None,
                    assigned_model: None,
                    status: "queued_backpressure".to_string(),
                });
            }
            Err(err) => {
                unroutable += 1;
                assignments.push(TaskPlanEntry {
                    task_id: task.id.clone(),
                    title: task.title.clone(),
                    session_id,
                    model_family: task.model_family.clone(),
                    prefix_id: task.prefix_id.clone(),
                    assigned_node: None,
                    assigned_model: None,
                    status: format!("unroutable: {err}"),
                });
            }
        }
    }

    let mut total_fleet_slots = 0u64;
    let nodes: Vec<NodePlanSummary> = snapshots
        .iter()
        .map(|snap| {
            let headroom = slot_headroom(snap);
            if snap.is_up() {
                total_fleet_slots = total_fleet_slots.saturating_add(headroom.slots_total);
            }
            NodePlanSummary {
                node_url: snap.base_url.clone(),
                online: snap.is_up(),
                headroom,
                assigned_tasks: *assigned_per_node.get(&snap.base_url).unwrap_or(&0),
                model_ids: snap.models.iter().map(|m| m.id.clone()).collect(),
            }
        })
        .collect();

    SlotAllocationPlan {
        total_fleet_slots,
        nodes,
        assignments,
        queued_for_backpressure,
        unroutable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn seven_node_fleet() -> Vec<BoxSnapshot> {
        let mut nodes = vec![
            MockFleetNode {
                base_url: "http://192.0.2.1:8123".to_string(),
                model_id: "qwen4-35b-a3b-q8".to_string(),
                vram_total_mb: 96 * 1024,
                slots_total: 16,
                context_per_slot: 65_536,
                gpu_label: "96 GB card".to_string(),
            },
            MockFleetNode {
                base_url: "http://192.0.2.2:8123".to_string(),
                model_id: "qwen4-35b-a3b-q4".to_string(),
                vram_total_mb: 32 * 1024,
                slots_total: 6,
                context_per_slot: 65_536,
                gpu_label: "32 GB card".to_string(),
            },
        ];
        for i in 3..=7 {
            nodes.push(MockFleetNode {
                base_url: format!("http://192.0.2.{i}:8123"),
                model_id: "qwen4-35b-a3b-iq4xs".to_string(),
                vram_total_mb: 24 * 1024,
                slots_total: 2,
                context_per_slot: 65_536,
                gpu_label: "24 GB card".to_string(),
            });
        }
        nodes.into_iter().map(MockFleetNode::into_snapshot).collect()
    }

    #[test]
    fn plan_allocations_spreads_across_all_seven_nodes_without_oversubscribing() {
        let fleet = seven_node_fleet();
        let tasks: Vec<SwarmTask> = (1..=12)
            .map(|i| {
                SwarmTask::new(
                    format!("task-{i:02}"),
                    format!("Task {i}"),
                    "Fix unit test",
                    PathBuf::from("."),
                    vec![PathBuf::from("src/lib.rs")],
                )
                .with_prefix_id("repo-shared-prefix")
            })
            .collect();

        let plan = plan_allocations(&fleet, &tasks);
        assert_eq!(plan.total_fleet_slots, 32);
        assert_eq!(plan.queued_for_backpressure, 0);
        assert_eq!(plan.unroutable, 0);
        assert_eq!(plan.nodes.len(), 7);
        for node in &plan.nodes {
            assert!(
                node.assigned_tasks >= 1,
                "expected every node to receive work, {} got 0",
                node.node_url
            );
            assert!(
                node.assigned_tasks as u64 <= node.headroom.slots_total,
                "node {} oversubscribed: {} > {}",
                node.node_url,
                node.assigned_tasks,
                node.headroom.slots_total
            );
        }
    }

    #[test]
    fn tracker_reports_saturation_when_all_slots_claimed() {
        let snaps = vec![MockFleetNode {
            base_url: "http://192.0.2.10:8123".to_string(),
            model_id: "qwen4-35b-a3b-iq4xs".to_string(),
            vram_total_mb: 24 * 1024,
            slots_total: 2,
            context_per_slot: 65_536,
            gpu_label: "24 GB card".to_string(),
        }
        .into_snapshot()];

        let tracker = FleetSlotTracker::new(snaps);
        let r1 = tracker
            .acquire_route("s1", Some("p1"), "qwen4-35b-a3b")
            .unwrap();
        let r2 = tracker
            .acquire_route("s2", Some("p1"), "qwen4-35b-a3b")
            .unwrap();
        assert_eq!(r1.node_url, "http://192.0.2.10:8123");
        assert_eq!(r2.node_url, "http://192.0.2.10:8123");

        // 3rd cold session sees saturation, while sticky turn for s1 still succeeds.
        assert!(matches!(
            tracker.acquire_route("s3", Some("p1"), "qwen4-35b-a3b"),
            Err(BackendError::FleetSaturated(_))
        ));
        let r1_t2 = tracker
            .acquire_route("s1", Some("p1"), "qwen4-35b-a3b")
            .unwrap();
        assert!(r1_t2.sticky_hit);

        // Releasing s1 frees a slot for s3.
        tracker.release_session("s1");
        let r3 = tracker
            .acquire_route("s3", Some("p1"), "qwen4-35b-a3b")
            .unwrap();
        assert_eq!(r3.node_url, "http://192.0.2.10:8123");
    }

    #[test]
    fn build_generate_request_wires_sticky_session_prefix_and_reasoning_effort() {
        let route = SlotRoute {
            node_url: "http://192.0.2.1:8123".to_string(),
            model_id: "qwen4-35b-a3b-q8".to_string(),
            sticky_hit: true,
            failover_occurred: false,
        };
        let req = TurnRequest {
            task_id: "t1".to_string(),
            session_id: "local-swarm-t1".to_string(),
            prefix_id: Some("shared-prefix-42".to_string()),
            model_family: "qwen4-35b-a3b".to_string(),
            reasoning_effort: ReasoningEffort::High,
            system_prompt: "system prompt".to_string(),
            messages: vec![ChatMessageJson {
                role: "user".to_string(),
                text: "fix bug".to_string(),
                images: None,
            }],
            turn_index: 3,
            cycle: 2,
            max_tokens: Some(4096),
            temperature: 0.2,
            seed: 99,
        };

        let wire = build_generate_request(&route, &req);
        assert_eq!(wire.model, "qwen4-35b-a3b-q8");
        assert_eq!(wire.domain.as_deref(), Some("chat"));
        assert_eq!(wire.chat_session.as_deref(), Some("local-swarm-t1"));
        assert_eq!(wire.prefix_id.as_deref(), Some("shared-prefix-42"));
        assert_eq!(wire.reasoning_effort, Some(ReasoningEffort::High));
        assert_eq!(wire.thinking, None);
        assert_eq!(wire.prompt.as_deref(), Some("fix bug"));
        assert_eq!(wire.max_tokens, Some(4096));
    }
}
