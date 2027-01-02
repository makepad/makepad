//! Fleet/local Qwen chat provider — the adapter seam onto the
//! `libs/asset/ai` service wire.
//!
//! ## The proposed additive chat contract (for the fleet backend owner)
//!
//! This adapter speaks the existing job protocol (`POST /generate`,
//! `GET /job/<id>`, `POST /job/<id>/cancel`) plus the following ADDITIVE
//! fields, chosen so the service's lenient JSON parsing accepts them today
//! and a `chat` backend can implement them without breaking any existing
//! client:
//!
//! - `/health.capabilities` gains `"chat"` when at least one chat-capable
//!   model passes the existing honest `model_availability` gate.
//! - `/models` entries for chat models carry `"domain": "chat"` and the
//!   existing `available` / `unavailable_reason` fields.
//! - `POST /generate` accepts `{"model", "domain": "chat", "chat_system",
//!   "chat_messages": [{"role", "text", "images"?}...], "max_tokens"?, "thinking"?}`. `prompt` is
//!   also set (last user text) for forward compatibility.
//! - `GET /job/<id>` gains `"partial_text"`: the assistant text so far, a
//!   monotonically growing prefix of the final text. The final text is the
//!   terminal `partial_text` — no separate artifact fetch is required for
//!   chat.
//! - The `/generate` response optionally carries `"think_open"`, saying
//!   whether the node's generation prefill opened a think block. Older nodes
//!   omit it, in which case the client retains its model-id inference.
//!
//! Until a fleet node implements this, `availability()` honestly reports
//! `Unavailable` with the per-node reasons — which is exactly what the UI
//! shows. There is no fallback from here to any other provider.
//!
//! Qwen3.8 (`qwen3.8-27b`) is preferred when a node reports it ready;
//! any other advertised chat model is used otherwise, and the picked model
//! id is surfaced in `Available.model` so the UI can label the row
//! honestly.

use crate::chat_wire::{ChatMessage, ChatRole, ProviderAvailability, ProviderKind, ServingFacts};
use crate::client::RequestPolicy;
use crate::hub_chat::{no_machine_model, ChatReach};
use crate::providers::fleet_http;
use crate::protocol::ChatFormat;
use crate::providers::provider::{ChatProvider, ProviderEvent, TurnInput};
use makepad_strict_json::{self as json, Value};
use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Transport seam so the provider is deterministic under test. The real
/// implementation is [`HttpFleetTransport`]; tests script one.
pub trait FleetTransport {
    fn get_json(&mut self, url: &str) -> Result<Value, String>;
    fn post_json(&mut self, url: &str, body: &Value) -> Result<Value, String>;

    /// Legacy transports remain source compatible. An untyped error cannot
    /// establish admission safety, so it is never grounds for POST replay.
    fn get_json_detailed(&mut self, url: &str) -> Result<Value, FleetError> {
        self.get_json(url).map_err(FleetError::Other)
    }
    fn post_json_detailed(&mut self, url: &str, body: &Value) -> Result<Value, FleetError> {
        self.post_json(url, body).map_err(FleetError::Other)
    }
    /// Retry scheduling clock; scripted transports can advance fake time.
    fn now(&self) -> Instant { Instant::now() }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FleetError {
    /// DNS/connect failed before any request could be sent.
    Connection(String),
    /// A complete rejection. `no_job` requires an absent/null job id and an
    /// explicit JSON error, or the typed low-level empty 503 refusal.
    Http { status: u16, reason: String, no_job: bool },
    /// Transport failed without proving whether a request reached the hub.
    Transport(String),
    Other(String),
}

impl std::fmt::Display for FleetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http { status, reason, .. } => write!(f, "http {status}: {reason}"),
            Self::Connection(s) | Self::Transport(s) | Self::Other(s) => f.write_str(s),
        }
    }
}

pub struct HttpFleetTransport;

impl HttpFleetTransport {
    fn request(method: &str, url: &str, body: Option<&Value>) -> Result<Value, FleetError> {
        let secret = std::env::var("MAKEPAD_AI_HUB_SECRET").ok();
        let (status, value) = fleet_http::request_json_detailed(method, url, body, secret.as_deref().map(str::trim))
            .map_err(Self::request_error)?;
        Self::response(status, value, body, secret.as_deref())
    }

    fn request_error(error: fleet_http::RequestError) -> FleetError {
        match error {
            fleet_http::RequestError::Connection(s) => FleetError::Connection(s),
            e @ fleet_http::RequestError::Empty503 => FleetError::Http {
                status: 503, reason: e.to_string(), no_job: true,
            },
            fleet_http::RequestError::Other(s) => FleetError::Other(s),
        }
    }

    fn response(status: u16, value: Value, body: Option<&Value>, secret: Option<&str>) -> Result<Value, FleetError> {
        if (200..300).contains(&status) { return Ok(value); }
        let error = value.get("error").and_then(|e| {
            e.as_str().or_else(|| e.get("message").and_then(Value::as_str))
        }).filter(|s| !s.trim().is_empty());
        let no_job = matches!(value.get("job_id"), None | Some(Value::Null)) && error.is_some();
        let mut reason = error.unwrap_or("server rejected request without a reason").to_string();
        // Only the error field is shown, never the response/request object or
        // headers. Redact echoed credentials and request text before bounding.
        for text in secret.into_iter().map(str::trim).filter(|s| !s.is_empty()) {
            reason = reason.replace(text, "[redacted]");
        }
        if let Some(body) = body {
            for key in ["prompt", "chat_system"] {
                if let Some(text) = body.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    reason = reason.replace(text, "[request text]");
                }
            }
            if let Some(messages) = body.get("chat_messages").and_then(Value::as_arr) {
                for message in messages {
                    if let Some(text) = message.get("text").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        reason = reason.replace(text, "[request text]");
                    }
                }
            }
        }
        let reason = reason.lines().map(|line| {
            if line.to_ascii_lowercase().contains("authorization:") {
                "[redacted header]"
            } else { line }
        }).collect::<Vec<_>>().join(" ");
        Err(FleetError::Http { status, reason: bounded_reason(&reason), no_job })
    }
}

impl FleetTransport for HttpFleetTransport {
    fn get_json(&mut self, url: &str) -> Result<Value, String> {
        self.get_json_detailed(url).map_err(|e| e.to_string())
    }
    fn post_json(&mut self, url: &str, body: &Value) -> Result<Value, String> {
        self.post_json_detailed(url, body).map_err(|e| e.to_string())
    }
    fn get_json_detailed(&mut self, url: &str) -> Result<Value, FleetError> {
        Self::request("GET", url, None)
    }
    fn post_json_detailed(&mut self, url: &str, body: &Value) -> Result<Value, FleetError> {
        Self::request("POST", url, Some(body))
    }
}

impl RequestPolicy {
    fn chat_request(&self, method: &str, url: &str, body: Option<&Value>) -> Result<Value, FleetError> {
        if !self.is_on_device() {
            return HttpFleetTransport::request(method, url, body);
        }
        use crate::http_client::{BearerAuth, HttpClientRequest};
        let secret = std::env::var("MAKEPAD_AI_HUB_SECRET").ok();
        let token = secret.as_deref().map(str::trim);
        if token.is_some_and(|s| s.contains(['\r', '\n'])) {
            return Err(FleetError::Other("bearer credential contains a newline".into()));
        }
        let text = body.map(Value::to_json);
        let mut request = match &text {
            Some(text) => HttpClientRequest::post(url, "application/json", text.as_bytes()),
            None => HttpClientRequest::get(url),
        };
        request.bearer = token.map(|token| BearerAuth { host_suffix: "127.0.0.1", token });
        let transport_error = |e: crate::error::AssetAiError| match e {
            crate::error::AssetAiError::HttpTransport(_) => FleetError::Transport(e.to_string()),
            _ => FleetError::Other(e.to_string()),
        };
        let reply = self.fetch(&request).map_err(transport_error)?;
        let status = reply.status;
        let value = reply.read_body_to_vec(crate::client::MAX_JSON_BODY).map_err(transport_error)
            .and_then(|bytes| if bytes.is_empty() { Ok(Value::Null) } else {
                json::parse(&bytes).map_err(|e| FleetError::Other(format!("response json: {e}")))
            });
        // The status still applies when the error body is missing or unreadable.
        // Without a complete refusal it cannot authorize another POST.
        let value = if (200..300).contains(&status) { value? } else { value.unwrap_or(Value::Null) };
        HttpFleetTransport::response(status, value, body, token)
    }
}

impl FleetTransport for RequestPolicy {
    fn get_json(&mut self, url: &str) -> Result<Value, String> {
        self.get_json_detailed(url).map_err(|e| e.to_string())
    }
    fn post_json(&mut self, url: &str, body: &Value) -> Result<Value, String> {
        self.post_json_detailed(url, body).map_err(|e| e.to_string())
    }
    fn get_json_detailed(&mut self, url: &str) -> Result<Value, FleetError> {
        self.chat_request("GET", url, None)
    }
    fn post_json_detailed(&mut self, url: &str, body: &Value) -> Result<Value, FleetError> {
        self.chat_request("POST", url, Some(body))
    }
}

fn bounded_reason(reason: &str) -> String {
    let mut out: String = reason.chars().take(384).map(|c| if c.is_control() { ' ' } else { c }).collect();
    if reason.chars().count() > 384 { out.push('…'); }
    out
}

#[derive(Default)]
struct ProbeNotes {
    reasons: Vec<String>,
    waiting: bool,
}

struct PendingSubmission {
    base: String,
    model: String,
    body: Value,
    inferred_open_think: bool,
    retries: u8,
    retry_at: Instant,
    last_refusal: String,
    note: Option<String>,
    excluded_bases: HashSet<String>,
    interrupted_bases: HashSet<String>,
}

/// Model ids preferred in order when several chat models are available.
const PREFERRED: &[&str] = &[
    "qwen4-35b-a3b-q8",
    "qwen4-35b-a3b-fp8",
    "qwen4-35b-a3b-q4",
    "qwen4-35b-a3b-iq4xs",
    "qwen3.8-27b",
    "qwen3.6-27b",
    "qwen3.5-9b",
];
/// Reuse a live pick so send() does not wait on dead fleet boxes again.
const PICK_TTL: Duration = Duration::from_secs(60);
/// Skip a node that just failed connect/read for this long.
const DEAD_TTL: Duration = Duration::from_secs(30);

struct ActiveJob {
    submitted_at: Instant,
    submission: PendingSubmission,
    base: String,
    job: String,
    delivered: usize,
    finished: bool,
    last_note: String,
    /// Tokens the box reports having generated for THIS job, read off its
    /// `decode k/n` stage. Per job, so it restarts every tool round.
    gen_tokens: u32,
    /// Last serving facts forwarded, so a poll that changed nothing does not
    /// re-emit. Compared as a whole: warmth arrives before any token exists,
    /// so keying only on the token count would swallow it.
    think_tokens: Option<u32>,
    /// We emitted a synthetic `<think>` for this turn. The service's chat
    /// template opens the think block ITSELF, so the streamed text starts
    /// inside it with no tag: clients rendered the whole chain-of-thought
    /// as the visible answer until `</think>` arrived (the "bouncy,
    /// second-guessing" reply). The box's `think_tokens` says when the
    /// model is reasoning; we open the block the client can see.
    think_opened: bool,
    /// The model's template opens `<think>` on every turn (qwen3.8): every
    /// token before a `</think>` is think content, structurally.
    open_think: bool,
    visible_tokens: Option<u32>,
    prefix_ingested: Option<u32>,
    /// Consecutive failed polls. A single dropped TCP connect must not
    /// kill a long generation turn; the job keeps running server-side.
    poll_fails: u8,
    retry_at: Option<Instant>,
}

const MACHINE_WAIT_NOTE: &str = "waiting for this computer's AI Hub";

fn backoff(retries: u8, first: Duration, ceiling: Duration) -> Duration {
    first.saturating_mul(2u32.saturating_pow(retries.into())).min(ceiling)
}

fn machine_backoff(retries: u8) -> Duration {
    // Ten seconds is the retry pace for a busy hub, not a limit on the wait.
    backoff(retries, Duration::from_millis(250), Duration::from_secs(10))
}

/// Consecutive LAN poll failures tolerated before the turn is declared dead.
/// Connect timeouts run ~3 s each, so this rides out a ~1 minute node
/// stall (a busy box mid-import evicts and reloads the LLM; the job
/// itself survives server-side).
const MAX_POLL_FAILS: u8 = 20;

#[derive(Clone)]
struct CachedPick {
    base: String,
    model: String,
    text_fallback: bool,
    at: Instant,
}

/// The picked node/model and the dead-node marks, behind one lock so MANY
/// providers can share them.
///
/// One provider per chat session is the design (a provider owns exactly one
/// conversation lane), but the fleet ROSTER is a fact about the LAN, not
/// about a session: without sharing, N concurrent sessions each run their
/// own `/health` + `/models` scan and each pays its own 3 s connect timeouts
/// on a box that just went dark. Sharing turns that into one scan per
/// [`PICK_TTL`] for the whole process, and a node that goes dark is skipped
/// by every session at once.
///
/// [`FleetQwenChatProvider::new`] gives a provider a private cache, so a
/// standalone provider (and every test) behaves exactly as before.
#[derive(Default)]
pub struct FleetPickCache {
    state: std::sync::Mutex<PickState>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LaneSample {
    active: u32,
    total: u32,
    free: u32,
    queue_depth: u32,
}

#[derive(Default)]
struct PickState {
    pick: Option<CachedPick>,
    /// Per-session sticky home picks (`session_id` -> pinned worker), so
    /// concurrent conversations sharing one [`FleetPickCache`] stay pinned to
    /// their own GPU slot instead of collapsing onto a single global pick.
    session_picks: std::collections::HashMap<String, CachedPick>,
    /// Warm prefix homes (`prefix_id` -> preferred base URL) used to bias
    /// cold sessions sharing a prompt prefix onto a warm worker with free slots.
    prefix_picks: std::collections::HashMap<String, String>,
    dead_until: Vec<(String, Instant)>,
    /// Decode lanes advertised by each probed box on `/health`, keyed by its
    /// base URL. Absent for a box that advertises no lanes — which that
    /// protocol defines as ONE lane, never as "unknown".
    lanes_by_base: std::collections::HashMap<String, LaneSample>,
}

impl FleetPickCache {
    pub fn new() -> FleetPickCache {
        FleetPickCache::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PickState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_dead(&self, base: &str) -> bool {
        self.lock()
            .dead_until
            .iter()
            .any(|(b, until)| b == base && Instant::now() < *until)
    }

    /// Forget which nodes failed: the network changed (another Wi-Fi, a
    /// hotspot), so what was unreachable a moment ago may answer now.
    pub fn forget_dead(&self) {
        self.lock().dead_until.clear();
    }

    fn mark_dead(&self, base: &str) {
        let until = Instant::now() + DEAD_TTL;
        let mut state = self.lock();
        if let Some(slot) = state.dead_until.iter_mut().find(|(b, _)| b == base) {
            slot.1 = until;
        } else {
            state.dead_until.push((base.to_string(), until));
        }
        // Evict sticky session/prefix pins pointing at the unreachable node so
        // the next turn fails over cleanly to a healthy worker.
        state.session_picks.retain(|_, pick| pick.base != base);
        state.prefix_picks.retain(|_, pinned| pinned != base);
        // Deliberately KEEP the cached global pick even when it names this base:
        // the dead-list already stops its EARLY reuse (the TTL fast path
        // checks is_dead), while the scan's last-resort stale fallback
        // needs it — clearing it here turned one flaky probe into a dead
        // turn on a single-node fleet, mid-burst.
    }

    fn remember(&self, base: String, model: String, text_fallback: bool) {
        self.lock().pick =
            Some(CachedPick { base, model, text_fallback, at: Instant::now() });
    }

    fn remember_session(
        &self,
        session: &str,
        prefix: Option<&str>,
        base: String,
        model: String,
        text_fallback: bool,
    ) {
        let at = Instant::now();
        let entry = CachedPick {
            base: base.clone(),
            model: model.clone(),
            text_fallback,
            at,
        };
        let mut state = self.lock();
        state.pick = Some(entry.clone());
        if !session.is_empty() {
            state.session_picks.insert(session.to_string(), entry);
        }
        if let Some(prefix) = prefix.filter(|p| !p.is_empty()) {
            state.prefix_picks.entry(prefix.to_string()).or_insert(base);
        }
    }

    fn fresh_for_session(&self, session: &str) -> Option<(String, String, bool)> {
        if session.is_empty() {
            return None;
        }
        let pick = self.lock().session_picks.get(session).cloned()?;
        if pick.at.elapsed() < PICK_TTL && !self.is_dead(&pick.base) {
            Some((pick.base, pick.model, pick.text_fallback))
        } else {
            None
        }
    }

    fn prefix_home(&self, prefix: Option<&str>) -> Option<String> {
        let prefix = prefix.filter(|p| !p.is_empty())?;
        let base = self.lock().prefix_picks.get(prefix).cloned()?;
        (!self.is_dead(&base)).then_some(base)
    }

    /// The base URL currently pinned for `session_id`, if warm and healthy.
    pub fn pinned_base_for_session(&self, session_id: &str) -> Option<String> {
        self.fresh_for_session(session_id.trim()).map(|(base, _, _)| base)
    }

    /// Forget any sticky binding for `session_id`.
    pub fn forget_session(&self, session_id: &str) {
        let key = session_id.trim();
        if !key.is_empty() {
            self.lock().session_picks.remove(key);
        }
    }

    /// The pick if it is still warm AND its node is not on the dead list.
    fn fresh(&self) -> Option<(String, String, bool)> {
        let pick = self.lock().pick.clone()?;
        if pick.at.elapsed() < PICK_TTL && !self.is_dead(&pick.base) {
            Some((pick.base, pick.model, pick.text_fallback))
        } else {
            None
        }
    }

    fn last_base(&self) -> Option<String> {
        self.lock().pick.as_ref().map(|p| p.base.clone())
    }

    /// Record what `base`'s `/health` said about its decode lanes (`None`
    /// clears an earlier advert: a box that stopped advertising is a box
    /// with nothing to say, not one that kept its old numbers).
    fn remember_lanes(&self, base: &str, lanes: Option<LaneSample>) {
        let mut state = self.lock();
        match lanes {
            Some(sample) => {
                state.lanes_by_base.insert(base.to_string(), sample);
            }
            None => {
                state.lanes_by_base.remove(base);
            }
        }
    }

    /// Lane facts for `base`, if that box advertised decode lanes on its last probe.
    fn lanes_for(&self, base: &str) -> Option<(u32, u32)> {
        let state = self.lock();
        state.lanes_by_base.get(base).map(|s| (s.active, s.total))
    }

    /// Inspect the stale pick for the scan's last-resort fallback. A caller
    /// looking for another model must not remove the shared last-good pick.
    fn stale(&self) -> Option<(String, String, bool)> {
        let pick = self.lock().pick.clone()?;
        Some((pick.base, pick.model, pick.text_fallback))
    }
}

pub struct FleetQwenChatProvider<T: FleetTransport> {
    transport: T,
    reach: ChatReach,
    /// Node base URLs from LAN discovery, e.g. `http://192.0.2.80:8123`.
    bases: Vec<String>,
    /// Exact fleet model requested by the caller. `None` keeps the normal
    /// provider preference order.
    preferred_model: Option<String>,
    /// The bases whose last probe listed `preferred_model` (available or
    /// not): an unavailable pinned model reports those nodes' reasons, and
    /// one no node offers says so in one line.
    wanted_listed: Vec<String>,
    /// Why this process has the local network off, if it has
    /// ([`makepad_network::lan::off_why`]): a model no hub offers then says so, since no LAN
    /// hub was heard or reachable (a lane's live app, MAKEPAD_LAN=0, 11-24).
    lan_off: fn() -> Option<String>,
    /// `None` leaves the field off the wire so the serving node chooses its
    /// own default. A positive value is forwarded without alteration.
    max_tokens: Option<u32>,
    /// `None` preserves the serving model's default thinking mode.
    thinking: Option<bool>,
    /// Optional explicit reasoning effort (`off` / `low` / `high` / `xhigh`).
    /// Takes precedence over `thinking` when supplied.
    reasoning_effort: Option<crate::protocol::ReasoningEffort>,
    /// The Claude model a turn on a hub's Claude (`claude-cli`) runs, sent as the request's
    /// `claude_model`; the hub refuses such a turn without one.
    claude_model: Option<String>,
    /// Models the election leaves out unless they are asked for by name.
    excluded_models: Vec<String>,
    /// See [`Self::set_uncalled`].
    uncalled: BTreeSet<usize>,
    /// Every logical turn gets a fresh sample; admission attempts reuse it.
    sample_seed: u64,
    active: Option<ActiveJob>,
    pending: Option<PendingSubmission>,
    cancel_signal: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Private by default; the broker hands EVERY session's provider the
    /// same one so the fleet is probed once, not once per session.
    picks: std::sync::Arc<FleetPickCache>,
    /// The worker that accepted this conversation, independent of the
    /// process-wide discovery cache and other conversations' choices.
    home: Option<(String, String, bool)>,
    /// Each probed node's per-conversation token ceiling (its /health
    /// `lanes.context_per_slot`, else the loaded context), so a session can
    /// keep its prompt inside it instead of being refused.
    contexts: std::collections::HashMap<String, u64>,
    /// Conversation identity for lane stickiness — one per provider
    /// instance, or caller-supplied via [`Self::with_session_id`]. Travels as
    /// `chat_session`.
    conversation: String,
    /// Optional shared-prefix key for swarm routing and cross-slot KV/DeltaNet
    /// prefix reuse. Travels as `prefix_id`.
    prefix_id: Option<String>,
    /// True when the caller explicitly requested sticky-session routing via
    /// [`Self::with_session_id`].
    explicit_sticky: bool,
    /// The WIRE transcript: every turn exactly as this provider sent it,
    /// raw replies echoed verbatim — which is precisely what the node's
    /// lane KV holds, so each new prompt token-extends the resident state
    /// and the box prefills only the delta (aicore §7). The session's own
    /// history strips thinking for storage and display; this mirror exists
    /// because the KV cannot (the recurrent layers never rewind).
    wire: Vec<Arc<WireTurn>>,
    /// Pictures for the next turn's newest row, labelled.
    pending_images: Vec<RowPicture>,
    /// Re-send pictures on their original history rows to preserve the KV prefix.
    row_images: Vec<PictureRow>,
}

/// Text alone is ambiguous when several calls return identical metadata.
#[derive(Clone)]
struct PictureRow {
    index: usize,
    role: ChatRole,
    text: Arc<String>,
    pictures: Vec<RowPicture>,
}

impl PictureRow {
    fn present(&self, input: &TurnInput) -> bool {
        input.messages.get(self.index).is_some_and(|m| m.role == self.role && self.text.as_str() == m.text)
    }
}

/// A turn can evict earlier pictures and clear the wire mirror. Keep the
/// original rows, sharing their text and encoded picture buffers.
pub(crate) struct FleetTranscriptMark {
    wire: Vec<Arc<WireTurn>>,
    row_images: Vec<PictureRow>,
    pending_images: Vec<RowPicture>,
}

/// A picture riding on one history row: what it shows (from the tool or
/// the person) and the PNG or JPEG as base64.
#[derive(Clone, Debug, PartialEq)]
struct RowPicture {
    label: String,
    b64: Arc<String>,
}

/// What an older tool result's pictures leave behind once a newer result
/// brought its own.
fn superseded_note(pictures: &[RowPicture]) -> String {
    let labels: Vec<&str> = pictures.iter().map(|picture| picture.label.trim()).filter(|label| !label.is_empty()).collect();
    format!("\n[{} earlier picture(s) no longer attached (a newer result has its own){}{}]", pictures.len(), if labels.is_empty() { "" } else { ": " }, labels.join("; "))
}

/// The line a row's text gains for its pictures, so the model reads what
/// each one shows right where they arrive (the pictures follow the text).
fn pictures_note(pictures: &[RowPicture]) -> String {
    let mut note = String::new();
    let count = pictures.len();
    for (index, picture) in pictures.iter().enumerate() {
        let label = picture.label.trim();
        note.push_str(&format!("\n[attached picture {} of {count}{}{label}]", index + 1, if label.is_empty() { "" } else { ": " }));
    }
    note
}

/// One wire turn: the session-history role it mirrors, and the exact text
/// that went to the node.
struct WireTurn {
    role: ChatRole,
    /// The format the text was written in.
    format: ChatFormat,
    wire_role: &'static str,
    text: String,
}

impl<T: FleetTransport> FleetQwenChatProvider<T> {
    pub(crate) fn checkpoint(&self) -> FleetTranscriptMark {
        FleetTranscriptMark {
            wire: self.wire.clone(),
            row_images: self.row_images.clone(),
            pending_images: self.pending_images.clone(),
        }
    }

    pub(crate) fn restore(&mut self, mark: FleetTranscriptMark) {
        self.cancel();
        self.wire = mark.wire;
        self.row_images = mark.row_images;
        self.pending_images = mark.pending_images;
    }

    /// The last reply as the history has it, when that is not what the node wrote.
    pub(crate) fn correct_reply(&mut self, reply: &str) {
        if let Some(last) = self.wire.last_mut().filter(|turn| turn.role == ChatRole::Assistant) {
            let (wire_role, text) = crate::local_llm::wire_turn(last.format, last.role, reply);
            *last = Arc::new(WireTurn { role: last.role, format: last.format, wire_role, text });
        }
    }

    pub fn new(transport: T, bases: Vec<String>) -> FleetQwenChatProvider<T> {
        Self::for_reach(transport, bases, ChatReach::Lan)
    }

    fn conversation_id() -> String {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!("{:016x}{:08x}{:x}", t as u64, std::process::id(), seq)
    }

    pub(crate) fn for_reach(transport: T, bases: Vec<String>, reach: ChatReach) -> Self {
        Self::with_cache(transport, bases, std::sync::Arc::default(), reach)
    }

    /// Share one node/model pick (and one dead-node list) across providers.
    pub fn with_pick_cache(
        transport: T,
        bases: Vec<String>,
        picks: std::sync::Arc<FleetPickCache>,
    ) -> FleetQwenChatProvider<T> {
        Self::with_cache(transport, bases, picks, ChatReach::Lan)
    }

    fn with_cache(transport: T, mut bases: Vec<String>, picks: std::sync::Arc<FleetPickCache>, reach: ChatReach) -> Self {
        match reach {
            ChatReach::Machine => {
                bases.retain(|base| RequestPolicy::check_on_device_url(base).is_ok());
                bases.sort();
                bases.dedup();
            }
            ChatReach::Lan => crate::hub_order::order(&mut bases),
        }
        FleetQwenChatProvider {
            transport,
            reach,
            bases,
            preferred_model: None,
            wanted_listed: Vec::new(),
            lan_off: makepad_network::lan::off_why,
            // NOT a policy number: the client requests the maximum and the
            // serving lane clamps to its physics (context minus prompt).
            // Every policy cap tried here got observed cutting a real
            // level-building turn mid-source (2048, then 3072 on 2026-08-27,
            // dog-shop interior). Boxes serving an older build clamp this to
            // their fixed ceiling, which is merely what they did before.
            max_tokens: Some(u32::MAX),
            thinking: None,
            reasoning_effort: None,
            claude_model: None,
            excluded_models: Vec::new(),
            uncalled: BTreeSet::new(),
            sample_seed: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0)
                ^ std::process::id() as u64,
            active: None,
            pending: None,
            cancel_signal: None,
            picks,
            home: None,
            contexts: std::collections::HashMap::new(),
            conversation: Self::conversation_id(),
            prefix_id: None,
            explicit_sticky: false,
            wire: Vec::new(),
            pending_images: Vec::new(),
            row_images: Vec::new(),
        }
    }

    /// `fresh_reader`: the model reads the whole conversation anew each turn
    /// (the hub's Claude, no resident KV). It then gets only the newest tool
    /// result's pictures: with every earlier render re-sent it took the
    /// oldest for the current state. Earlier tool pictures keep their
    /// labels as a note; the person's own pictures (references) stay.
    fn remember_images(&mut self, input: &TurnInput, fresh_reader: bool) -> Result<(), String> {
        self.row_images.retain(|row| row.present(input));
        if self.pending_images.is_empty() { return Ok(()); }
        // Pictures belong to the row they came with: the person's newest line,
        // or the tool result that produced them. Hanging a tool's render on an
        // older user line put it far above the result that names it, and the
        // model reported the render "came back without any image".
        let row = input.messages.last()
            .filter(|m| matches!(m.role, ChatRole::User | ChatRole::Tool))
            .ok_or("pictures go with a user line or a tool result")?;
        let index = input.messages.len() - 1;
        if self.row_images.last().is_none_or(|saved| saved.index != index) {
            self.row_images.push(PictureRow {
                index, role: row.role, text: Arc::new(row.text.clone()), pictures: Vec::new(),
            });
        }
        if fresh_reader && row.role == ChatRole::Tool {
            for saved in &mut self.row_images {
                if saved.role == ChatRole::Tool {
                    saved.pictures.iter_mut().for_each(|picture| picture.b64 = Arc::default());
                }
            }
        }
        let images = &mut self.row_images.last_mut().unwrap().pictures;
        images.retain(|picture| !picture.b64.is_empty());
        for image in std::mem::take(&mut self.pending_images) {
            if !images.contains(&image) { images.push(image); }
        }
        let mut trimmed = false;
        // A row re-sent with more pictures keeps the newest.
        if images.len() > crate::protocol::MAX_CHAT_IMAGES {
            images.drain(..images.len() - crate::protocol::MAX_CHAT_IMAGES);
            trimmed = true;
        }
        let mut distinct = HashSet::new();
        let mut oldest = 0;
        for (index, saved) in self.row_images.iter().enumerate().rev() {
            distinct.extend(saved.pictures.iter().filter(|picture| !picture.b64.is_empty()).map(|picture| picture.b64.as_str()));
            if distinct.len() > crate::protocol::MAX_CHAT_IMAGES {
                oldest = index + 1;
                break;
            }
        }
        drop(distinct);
        self.row_images.drain(..oldest);
        if trimmed || oldest > 0 {
            eprintln!("[fleet-qwen] dropped oldest pictures to fit the chat image limit");
        }
        Ok(())
    }

    /// Require this exact advertised fleet model id when supplied.
    pub fn with_preferred_model(mut self, model: Option<String>) -> Self {
        self.preferred_model = model.map(|model| model.trim().to_string()).filter(|model| !model.is_empty());
        self
    }

    pub fn with_max_tokens(mut self, max_tokens: Option<u32>) -> Self {
        self.max_tokens = max_tokens.filter(|tokens| *tokens > 0);
        self
    }

    pub fn with_excluded_models(mut self, models: Vec<String>) -> Self {
        self.excluded_models = models;
        self
    }

    pub fn with_thinking(mut self, thinking: Option<bool>) -> Self {
        self.thinking = thinking;
        self
    }

    /// Set Qwen4 / Qwen3.8 configurable reasoning effort (`Off`, `Low`,
    /// `High`, `XHigh`). Takes precedence over [`Self::with_thinking`].
    pub fn with_reasoning_effort(
        mut self,
        effort: Option<crate::protocol::ReasoningEffort>,
    ) -> Self {
        self.reasoning_effort = effort;
        self
    }

    /// Pin this provider to an explicit sticky session id (sent as
    /// `chat_session`). When multiple workers share a [`FleetPickCache`], each
    /// session keeps its own GPU-node pin and cold sessions spread across the
    /// healthiest workers with the most free decode slots.
    pub fn with_session_id(mut self, session_id: Option<String>) -> Self {
        if let Some(id) = session_id.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
            self.conversation = id;
            self.explicit_sticky = true;
        }
        self
    }

    /// Attach an optional shared-prefix key (sent as `prefix_id`) for swarm
    /// routing and cross-slot KV/DeltaNet prefix sharing.
    pub fn with_prefix_id(mut self, prefix_id: Option<String>) -> Self {
        self.prefix_id = prefix_id.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        self
    }

    pub fn session_id(&self) -> &str {
        &self.conversation
    }

    pub fn prefix_id(&self) -> Option<&str> {
        self.prefix_id.as_deref()
    }

    /// The Claude model to run when the turn goes to a hub's Claude (`claude-cli`): one of
    /// [`crate::claude_cli::CLAUDE_MODELS`], the model the person picked.
    pub fn with_claude_model(mut self, model: Option<String>) -> Self {
        self.claude_model = model.map(|model| model.trim().to_string()).filter(|model| !model.is_empty());
        self
    }

    pub(crate) fn with_cancel_signal(mut self, signal: std::sync::Arc<std::sync::atomic::AtomicBool>) -> Self {
        self.cancel_signal = Some(signal);
        self
    }

    /// The rows of the next turns' messages that are outcomes of no call the
    /// history has. A changed row needs [`ChatProvider::history_pruned`] too.
    pub(crate) fn set_uncalled(&mut self, uncalled: &BTreeSet<usize>) {
        self.uncalled.clone_from(uncalled);
    }

    /// Whether the reply to the turn just begun can hold reasoning.
    pub(crate) fn may_think(&self) -> bool {
        if self.active.as_ref().is_some_and(|active| active.open_think) {
            return true;
        }
        match crate::protocol::effective_reasoning_effort(self.thinking, self.reasoning_effort) {
            Some(effort) => effort.is_thinking_enabled(),
            // Gemma 4 thinks only when asked.
            None => !self.is_gemma4(),
        }
    }

    /// Whether a Gemma 4 model answers the turn just begun.
    pub(crate) fn is_gemma4(&self) -> bool {
        let submission = self.active.as_ref().map(|active| &active.submission).or(self.pending.as_ref());
        submission.is_some_and(|s| ChatFormat::for_model(&s.model) == ChatFormat::Gemma4)
    }

    pub(crate) fn waiting_for_machine(&self) -> bool {
        self.reach == ChatReach::Machine
            && (self.pending.is_some() || self.active.as_ref().is_some_and(|job| job.retry_at.is_some()))
    }

    fn cancelled(&self) -> bool {
        self.cancel_signal.as_ref().is_some_and(|s| s.load(std::sync::atomic::Ordering::Relaxed))
    }

    fn mark_dead(&mut self, base: &str) {
        self.picks.mark_dead(base);
    }

    /// Probe fleet nodes; pick the best available chat model.
    /// Prefer an advertised `chat` domain; otherwise a live `text` Qwen
    /// model (current fleet) is an honest fallback.
    ///
    /// A warm pick is reused for [`PICK_TTL`] so `availability` + `begin_turn`
    /// (both called on every send) do not pay connect-timeouts on dead boxes
    /// twice. Recently-failed bases are skipped for [`DEAD_TTL`], and the
    /// scan stops at the first usable node (last-good first).
    /// The token ceiling of the node this conversation runs on (or, before
    /// it has one, the smallest probed), when its health said.
    pub fn context_tokens(&self) -> Option<usize> {
        let at_home = self.home.as_ref().and_then(|home| self.contexts.get(&home.0));
        at_home.or_else(|| self.contexts.values().min()).map(|n| *n as usize)
    }

    fn probe(&mut self) -> Result<(String, String, bool), String> {
        // A launch with no model (`super::no_model`) asks no hub.
        if let Some(reason) = super::no_model() {
            return Err(reason.to_string());
        }
        // The cached pick holds only a model id. On-device turns verify the current backend.
        if let Some(home) = self.home.as_ref().filter(|_| self.reach == ChatReach::Lan) {
            if self.bases.contains(&home.0) && !self.picks.is_dead(&home.0)
                && crate::fleet::role_allows(&home.0, "chat")
                && self.preferred_model.as_deref().is_none_or(|wanted| wanted == home.1)
            {
                return Ok(home.clone());
            }
        }
        let sticky_mode = self.explicit_sticky || self.prefix_id.is_some();
        if self.reach == ChatReach::Lan {
            if let Some(pick) = self.picks.fresh_for_session(&self.conversation) {
                if self.bases.contains(&pick.0)
                    && crate::fleet::role_allows(&pick.0, "chat")
                    && self.preferred_model.as_deref().is_none_or(|wanted| wanted == pick.1)
                {
                    self.home = Some(pick.clone());
                    return Ok(pick);
                }
            }
        }
        if !sticky_mode {
            if let Some(pick) = self.picks.fresh().filter(|_| self.reach == ChatReach::Lan) {
                if self.bases.contains(&pick.0)
                    && crate::fleet::role_allows(&pick.0, "chat")
                    && self.preferred_model.as_deref().is_none_or(|wanted| wanted == pick.1) {
                    return Ok(pick);
                }
            }
        }
        if self.bases.is_empty() {
            if self.reach == ChatReach::Machine { return Err(no_machine_model(self.preferred_model.as_deref())); }
            return Err(format!(
                "no fleet nodes heard on the LAN yet (listening for fleet '{}')",
                crate::discovery::wanted_fleet()
            ));
        }
        let mut notes = ProbeNotes::default();
        self.wanted_listed.clear();
        let mut order = self.bases.clone();
        let sticky_key: Option<String> = sticky_mode.then(|| {
            if self.explicit_sticky {
                self.conversation.clone()
            } else {
                self.prefix_id.clone().unwrap_or_else(|| self.conversation.clone())
            }
        });
        let warm_prefix_base = self.picks.prefix_home(self.prefix_id.as_deref());
        if !sticky_mode {
            if let Some(last) = self.picks.last_base() {
                // The last good node goes first, but never ahead of a better tier
                // (this machine's hub, a pinned hub): the ranking is the election.
                let better_tier_exists = self.reach == ChatReach::Lan
                    && order.first().is_some_and(|f| crate::hub_order::tier(f) < crate::hub_order::tier(&last));
                if let Some(i) = order.iter().position(|b| b == &last).filter(|_| !better_tier_exists) {
                    let good = order.remove(i);
                    order.insert(0, good);
                }
            }
        }
        // One scan, three tiers. A chat HOME — a box whose /health
        // advertises decode lanes — beats a box that merely holds the
        // weights (that one reloads and re-prefills the whole context on
        // every visit; the old stop-at-first-usable rule kept chat exactly
        // there, "it just keeps running prefill"). And a home WITH A FREE
        // LANE beats a home whose every lane is mid-generation: a full
        // home queues the turn behind whatever those lanes are doing —
        // measured tonight as one runaway think-loop starving every other
        // conversation on the box.
        // The hub tiers (this machine, pinned, LAN) are the outer loop: the ladder
        // below only chooses WITHIN a tier, so a busy-but-local hub is never passed
        // over for a lane-rich LAN node. A tier that yields nothing falls to the next.
        let mut tiers: Vec<(u8, Vec<String>)> = Vec::new();
        for base in order {
            let t = if self.reach == ChatReach::Machine { 0 } else { crate::hub_order::tier(&base) };
            match tiers.last_mut() {
                Some((last, group)) if *last == t => group.push(base),
                _ => tiers.push((t, vec![base])),
            }
        }
        for (_, group) in tiers {
        let mut preferred = PickLadder::new(sticky_key.as_deref(), warm_prefix_base.as_deref());
        let mut fallback = PickLadder::new(sticky_key.as_deref(), warm_prefix_base.as_deref());
        for base in group {
            if self.picks.is_dead(&base) {
                notes.reasons.push(format!("{base}: skipped (recently unreachable)"));
                continue;
            }
            if let Some(hit) = self.probe_one(&base, &mut notes, self.preferred_model.clone().as_deref()) {
                if let Some((model, text_fallback)) = hit.preferred {
                    let pick = (base.clone(), model, text_fallback);
                    if !sticky_mode && hit.tier == HomeTier::FreeLane {
                        self.picks.remember_session(
                            &self.conversation,
                            self.prefix_id.as_deref(),
                            pick.0.clone(),
                            pick.1.clone(),
                            pick.2,
                        );
                        return Ok(pick);
                    }
                    preferred.offer(pick, hit.tier, hit.lanes);
                }
                if let Some((model, text_fallback)) = hit.fallback {
                    fallback.offer((base, model, text_fallback), hit.tier, hit.lanes);
                }
            }
        }
        if let Some((base, model, text_fallback)) = preferred.best().or_else(|| self.preferred_model.is_none().then(|| fallback.best()).flatten()) {
            self.picks.remember_session(
                &self.conversation,
                self.prefix_id.as_deref(),
                base.clone(),
                model.clone(),
                text_fallback,
            );
            return Ok((base, model, text_fallback));
        }
        }
        if self.reach == ChatReach::Machine {
            return Err(if notes.reasons.is_empty() {
                no_machine_model(self.preferred_model.as_deref())
            } else {
                notes.reasons.join("; ")
            });
        }
        // STALE-OK: the LAN to a busy GPU box drops the odd connect, and a
        // probe window can catch two drops in a row. A node that served
        // this session seconds ago is better evidence than one failed
        // probe — fall back to the stale pick and let the actual generate
        // POST decide (it has its own connect handling). Without this the
        // FINAL round of a long successful turn died at the re-probe and
        // the user saw an error after their level had already built.
        if let Some((base, model, text_fallback)) = self.picks.stale().filter(|(base, model, _)| {
            self.bases.contains(base) && crate::fleet::role_allows(base, "chat")
                && self.preferred_model.as_deref().is_none_or(|wanted| wanted == model)
                && self.picks.is_dead(base)
        }) {
            self.picks.remember(base.clone(), model.clone(), text_fallback);
            return Ok((base, model, text_fallback));
        }
        if let Some(wanted) = &self.preferred_model {
            if self.wanted_listed.is_empty() {
                return Err(no_offer(wanted, self.bases.len(), &notes.reasons, (self.lan_off)()));
            }
            let listed = &self.wanted_listed;
            notes.reasons.retain(|r| listed.iter().any(|base| r.starts_with(&format!("{base}:"))));
        }
        Err(if notes.reasons.is_empty() {
            "no fleet node advertises a chat or Qwen text model".to_string()
        } else {
            notes.reasons.join("; ")
        })
    }

    /// One immediate retry on idempotent GETs: the LAN path to a busy GPU
    /// box drops the odd connect, and a single lost packet must not mark
    /// the node dead for [`DEAD_TTL`].
    fn get_json_retry(&mut self, url: &str) -> Result<Value, FleetError> {
        match self.transport.get_json_detailed(url) {
            Ok(v) => Ok(v),
            Err(e @ FleetError::Http { status, .. }) if !matches!(status, 429 | 503) => Err(e),
            Err(_) => self.transport.get_json_detailed(url),
        }
    }

    /// The third element of a hit places this box on the scan's ladder
    /// (see `probe`).
    fn probe_one(&mut self, base: &str, notes: &mut ProbeNotes, wanted: Option<&str>) -> Option<NodePicks> {
        let reasons = &mut notes.reasons;
        if self.cancelled() { return None; }
        if !crate::fleet::role_allows(base, "chat") {
            reasons.push(format!("{base}: role excludes chat"));
            return None;
        }
        let health = match self.get_json_retry(&format!("{base}/health")) {
            Ok(v) => {
                self.picks.lock().dead_until.retain(|(b, _)| b != base);
                v
            }
            Err(e) => {
                if matches!(e, FleetError::Connection(_)) { self.mark_dead(base); }
                reasons.push(format!("{base}: probe failed ({e})"));
                return None;
            }
        };
        let has_chat = health
            .get("capabilities")
            .and_then(Value::as_arr)
            .map(|caps| caps.iter().any(|c| c.as_str() == Some("chat")))
            .unwrap_or(false);
        // 0.2 nodes advertise chat/lanes but rebuild the Qwen reasoning
        // prefix on continuation. A live failover repeatedly ingested 16k
        // tokens there. Do not route conversations back to that protocol.
        if legacy_chat_cache(&health) {
            reasons.push(format!("{base}: AIHub 0.3 or newer is required for conversation cache reuse; update this node"));
            return None;
        }
        // Lane contention rides along with the probe we already pay for —
        // never its own request. Absence is meaningful (one lane), so it is
        // recorded as absence.
        let context = health.get("lanes").and_then(|lanes| lanes.get("context_per_slot")).and_then(Value::as_u64).filter(|n| *n > 0)
            .or_else(|| health.get("llm_context_loaded").and_then(Value::as_u64).filter(|n| *n > 0));
        if let Some(context) = context {
            self.contexts.insert(base.to_string(), context);
        }
        let lanes = parse_lanes_sample(&health);
        let tier = match lanes {
            Some(sample) if sample.free > 0 && sample.active < sample.total => HomeTier::FreeLane,
            Some(_) => HomeTier::FullLanes,
            None => HomeTier::NoLanes,
        };
        self.picks.remember_lanes(base, lanes);
        let models = match self.get_json_retry(&format!("{base}/models")) {
            Ok(v) => v,
            Err(e) => {
                if matches!(e, FleetError::Connection(_)) { self.mark_dead(base); }
                reasons.push(format!("{base}: models probe failed ({e})"));
                return None;
            }
        };
        let Some(rows) = models.get("models").and_then(Value::as_arr) else {
            reasons.push(format!("{base}: malformed models response"));
            return None;
        };
        if !has_chat && self.reach == ChatReach::Lan {
            reasons.push(format!("{base}: no chat capability (will try text models)"));
        }
        let mut preferred_chat: Option<String> = None;
        let mut preferred_text: Option<String> = None;
        let mut chat_id: Option<String> = None;
        let mut text_id: Option<String> = None;
        for row in rows {
            let domain = row.get("domain").and_then(Value::as_str).unwrap_or("");
            let Some(id) = row.get("id").and_then(Value::as_str) else {
                continue;
            };
            if !matches!(domain, "chat" | "text") { continue; }
            if !self.reach.allows_backend(row.get("backend").and_then(Value::as_str).unwrap_or("")) { continue; }
            if wanted == Some(id) && !self.wanted_listed.iter().any(|b| b == base) {
                self.wanted_listed.push(base.to_string());
            }
            // claude-cli (a hub's own Claude Code) is never a fallback pick:
            // only a client that names it gets it.
            if (row.get("backend").and_then(Value::as_str).is_some_and(crate::chat_wire::is_fleet_cli) || crate::chat_wire::is_fleet_cli(id)) && wanted != Some(id) {
                continue;
            }
            if !crate::fleet::role_allows(base, domain) || (domain == "chat" && !has_chat) {
                reasons.push(format!("{base}: {id} is excluded by role or capability"));
                continue;
            }
            if wanted != Some(id) && self.excluded_models.iter().any(|model| model == id) {
                reasons.push(format!("{base}: {id} did not pass the tool check"));
                continue;
            }
            if row.get("available").and_then(Value::as_bool) != Some(true) {
                let why = row
                    .get("unavailable_reason")
                    .and_then(Value::as_str)
                    .unwrap_or("unavailable");
                if wanted == Some(id) && crate::error::AssetAiError::paused_model(why) {
                    notes.waiting = true;
                }
                reasons.push(format!("{base}: {id} {}", bounded_reason(why)));
                continue;
            }
            if let Some(state) = row.get("state").and_then(Value::as_str) {
                if !matches!(state, "loaded" | "ready") {
                    reasons.push(format!("{base}: {id} not ready ({})", bounded_reason(state)));
                    continue;
                }
            }
            if let Some(wanted) = wanted {
                if id == wanted {
                    if domain == "chat" {
                        preferred_chat = Some(id.to_string());
                    } else if domain == "text" {
                        preferred_text = Some(id.to_string());
                    }
                }
            }
            if domain == "chat" {
                if better_pick(chat_id.as_deref(), id, row) {
                    chat_id = Some(id.to_string());
                }
            } else if domain == "text" && id.to_ascii_lowercase().contains("qwen") {
                if better_pick(text_id.as_deref(), id, row) {
                    text_id = Some(id.to_string());
                }
            }
        }
        if let Some(wanted) = wanted {
            if preferred_chat.is_none() && preferred_text.is_none() && self.wanted_listed.iter().any(|b| b == base) {
                reasons.push(format!("{base}: {wanted} is not eligible"));
            }
        }
        let preferred = preferred_chat
            .map(|model| (model, false))
            .or_else(|| preferred_text.map(|model| (model, true)));
        let fallback = chat_id
            .map(|model| (model, false))
            .or_else(|| text_id.map(|model| (model, true)));
        (preferred.is_some() || fallback.is_some()).then_some(NodePicks {
            preferred,
            fallback,
            tier,
            lanes,
        })
    }

    fn wait_submission(&mut self, mut pending: PendingSubmission, reason: String) {
        let delay = if self.reach == ChatReach::Machine {
            if pending.retries == 0 {
                pending.note = Some(MACHINE_WAIT_NOTE.into());
            }
            machine_backoff(pending.retries)
        } else {
            let reason = bounded_reason(&reason);
            let jitter = pending.body.get("seed").and_then(Value::as_u64).unwrap_or(0) % 251;
            let delay = backoff(pending.retries, Duration::from_millis(500), Duration::from_secs(8))
                + Duration::from_millis(jitter);
            pending.note = Some(format!("waiting for {} admission (retry in {:.1}s): {reason}",
                pending.model, delay.as_secs_f64()));
            pending.last_refusal = reason;
            delay
        };
        pending.retry_at = self.transport.now() + delay;
        pending.retries = pending.retries.saturating_add(1);
        self.pending = Some(pending);
    }

    fn submit(&mut self, mut pending: PendingSubmission) -> Result<(), String> {
        // The proxy's atomic also covers cancellation during a slow probe,
        // and Drop of the consumer while this worker is between requests.
        if self.cancelled() {
            self.cancel();
            return Ok(());
        }
        let url = format!("{}/generate", pending.base);
        let resp = match self.transport.post_json_detailed(&url, &pending.body) {
            Ok(value) => value,
            Err(error) => {
                match &error {
                    FleetError::Http { status: 429 | 503, no_job: true, .. } if self.reach == ChatReach::Machine => {}
                    _ if self.reach == ChatReach::Machine => return Err(format!("{}: {error}", pending.base)),
                    FleetError::Http { status: 409 | 429 | 503, reason, no_job: true }
                        if crate::error::AssetAiError::admission_refusal(reason).is_some() => {}
                    // A model disabled at this peer can still run at another peer.
                    FleetError::Http { status: 503, reason, no_job: true }
                        if reason.starts_with("model ") && reason.contains(" is unavailable:") => {
                            pending.excluded_bases.insert(pending.base.clone());
                        }
                    FleetError::Connection(_) => {
                        self.mark_dead(&pending.base);
                    }
                    _ => return Err(format!("{}: {error}", pending.base)),
                }
                let reason = format!("{}: {error}", pending.base);
                if pending.retries == 0 {
                    eprintln!("waiting for {} admission: {}", pending.model, bounded_reason(&reason));
                }
                self.wait_submission(pending, reason);
                return Ok(());
            }
        };
        let job = resp.get("job_id").and_then(Value::as_str).filter(|s| !s.is_empty())
            .ok_or_else(|| "generate response missing job_id (submission outcome unknown)".to_string())?
            .to_string();
        let open_think = resp.get("think_open").and_then(Value::as_bool)
            .unwrap_or(pending.inferred_open_think);
        let text_fallback = pending.body.get("domain").and_then(Value::as_str) == Some("text");
        self.home = Some((pending.base.clone(), pending.model.clone(), text_fallback));
        self.picks.remember_session(
            &self.conversation,
            self.prefix_id.as_deref(),
            pending.base.clone(),
            pending.model.clone(),
            text_fallback,
        );
        if self.reach == ChatReach::Machine { pending.retries = 0; }
        self.active = Some(ActiveJob {
            submitted_at: self.transport.now(),
            base: pending.base.clone(), submission: pending, job, delivered: 0, finished: false,
            last_note: String::new(), gen_tokens: 0, think_tokens: None,
            think_opened: false, open_think, visible_tokens: None,
            prefix_ingested: None, poll_fails: 0, retry_at: None,
        });
        if self.cancelled() { self.cancel(); }
        Ok(())
    }

    fn pick_submission_base(
        &mut self,
        bases: Vec<String>,
        pending: &PendingSubmission,
        notes: &mut ProbeNotes,
    ) -> Option<(String, String, bool)> {
        let sticky_mode = self.explicit_sticky || self.prefix_id.is_some();
        let sticky_key: Option<String> = sticky_mode.then(|| {
            if self.explicit_sticky {
                self.conversation.clone()
            } else {
                self.prefix_id.clone().unwrap_or_else(|| self.conversation.clone())
            }
        });
        let warm_prefix_base = self.picks.prefix_home(self.prefix_id.as_deref());
        let mut ladder = PickLadder::new(sticky_key.as_deref(), warm_prefix_base.as_deref());
        for base in bases {
            if self.cancelled() {
                return None;
            }
            if let Some(hit) = self.probe_one(&base, notes, Some(&pending.model)) {
                if let Some((model, text_fallback)) = hit.preferred {
                    let domain = if text_fallback { "text" } else { "chat" };
                    if pending.body.get("domain").and_then(Value::as_str) == Some(domain) {
                        ladder.offer((base, model, text_fallback), hit.tier, hit.lanes);
                        if !sticky_mode && hit.tier == HomeTier::FreeLane { break; }
                    } else {
                        notes.reasons.push(format!("{base}: {} has incompatible domain {domain}", pending.model));
                    }
                } else {
                    notes.reasons.push(format!("{base}: {} is not eligible", pending.model));
                }
            }
        }
        ladder.best()
    }

    fn poll_submission(&mut self) -> Vec<ProviderEvent> {
        let mut pending = self.pending.take().expect("pending submission");
        if let Some(note) = pending.note.take() {
            self.pending = Some(pending);
            return vec![ProviderEvent::Status { note, permille: 0 }];
        }
        let now = self.transport.now();
        if now < pending.retry_at {
            self.pending = Some(pending);
            return Vec::new();
        }
        if self.reach == ChatReach::Machine {
            return match self.submit(pending) {
                Ok(()) => Vec::new(),
                Err(error) => {
                    self.wire.clear();
                    vec![ProviderEvent::Error(error)]
                }
            };
        }
        // Revalidate the SAME model; no cached/stale pick may override a
        // current refusal or send this logical turn to a different model.
        // Alternatives go first, with the usual free/full/laneless ranking.
        let mut order = self.bases.clone();
        order.retain(|b| b != &pending.base);
        order.push(pending.base.clone());
        let (untried, interrupted) = order.into_iter()
            .filter(|base| !pending.excluded_bases.contains(base))
            .partition(|base| !pending.interrupted_bases.contains(base));
        let mut notes = ProbeNotes::default();
        let pick = self.pick_submission_base(untried, &pending, &mut notes).or_else(|| {
            // The backoff has elapsed. An owner who interrupted us may be idle again.
            pending.interrupted_bases.clear();
            self.pick_submission_base(interrupted, &pending, &mut notes)
        });
        if self.cancelled() {
            self.cancel();
            return Vec::new();
        }
        let result = if let Some((base, model, text_fallback)) = pick {
            self.picks.remember_session(
                &self.conversation,
                self.prefix_id.as_deref(),
                base.clone(),
                model,
                text_fallback,
            );
            pending.base = base;
            self.submit(pending)
        } else {
            let reason = notes.reasons.join("; ");
            if notes.waiting {
                self.wait_submission(pending, reason);
                Ok(())
            } else {
                Err(format!("{}; no eligible peer for {}: {reason}", pending.last_refusal, pending.model))
            }
        };
        match result {
            Err(error) => {
                self.wire.clear();
                vec![ProviderEvent::Error(error)]
            }
            Ok(()) => {
                // Deliver each waiting note once, as soon as the refusal is
                // known. Accepted jobs are polled on the next worker tick.
                self.pending.as_mut().and_then(|p| p.note.take())
                    .map(|note| vec![ProviderEvent::Status { note, permille: 0 }])
                    .unwrap_or_default()
            }
        }
    }

}

struct NodePicks {
    preferred: Option<(String, bool)>,
    fallback: Option<(String, bool)>,
    tier: HomeTier,
    lanes: Option<LaneSample>,
}

type LadderScore = (bool, u32, std::cmp::Reverse<u32>, std::cmp::Reverse<u32>, u64);

struct PickLadder<'a> {
    sticky_key: Option<&'a str>,
    warm_prefix_base: Option<&'a str>,
    seen: u64,
    free: Option<(LadderScore, (String, String, bool))>,
    full: Option<(LadderScore, (String, String, bool))>,
    laneless: Option<(LadderScore, (String, String, bool))>,
}

fn sticky_node_hash(key: &str, base: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in key.as_bytes().iter().chain(b"|").chain(base.trim_end_matches('/').as_bytes()) {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x1000_0000_01b3);
    }
    hash
}

impl<'a> PickLadder<'a> {
    fn new(sticky_key: Option<&'a str>, warm_prefix_base: Option<&'a str>) -> Self {
        Self {
            sticky_key,
            warm_prefix_base,
            seen: 0,
            free: None,
            full: None,
            laneless: None,
        }
    }

    fn score(&mut self, base: &str, tier: HomeTier, lanes: Option<LaneSample>) -> LadderScore {
        let order = self.seen;
        self.seen = self.seen.saturating_add(1);
        let prefix_warm = tier == HomeTier::FreeLane
            && self
                .warm_prefix_base
                .is_some_and(|warm| warm.trim_end_matches('/') == base.trim_end_matches('/'));
        let (free, active, queue_depth) = lanes.map_or((0, 0, 0), |s| (s.free, s.active, s.queue_depth));
        let tiebreak = match self.sticky_key {
            Some(key) => sticky_node_hash(key, base),
            None => u64::MAX - order,
        };
        (
            prefix_warm,
            free,
            std::cmp::Reverse(active),
            std::cmp::Reverse(queue_depth),
            tiebreak,
        )
    }

    fn offer(&mut self, pick: (String, String, bool), tier: HomeTier, lanes: Option<LaneSample>) {
        let score = self.score(&pick.0, tier, lanes);
        let slot = match tier {
            HomeTier::FreeLane => &mut self.free,
            HomeTier::FullLanes => &mut self.full,
            HomeTier::NoLanes => &mut self.laneless,
        };
        if slot.as_ref().is_none_or(|(best, _)| score > *best) {
            *slot = Some((score, pick));
        }
    }

    fn best(self) -> Option<(String, String, bool)> {
        self.free
            .or(self.full)
            .or(self.laneless)
            .map(|(_, pick)| pick)
    }
}

/// Where a usable node sits on the scan's ladder: a lane home with a slot
/// to give, a lane home mid-generation on every slot, or a box that merely
/// holds the weights.
#[derive(Clone, Copy, PartialEq)]
enum HomeTier {
    FreeLane,
    FullLanes,
    NoLanes,
}

pub(crate) fn preferred_rank(id: &str) -> usize {
    PREFERRED
        .iter()
        .position(|w| *w == id)
        .unwrap_or(PREFERRED.len())
}

/// Why no hub offers `wanted`, in one line that reads as the cause: how many hubs were heard, each
/// unreachable one with its reason (a pin's port, the local-network gate's refusal), and the local
/// network being off for this process (`lan_off`), which leaves only this machine's hub to hear.
fn no_offer(wanted: &str, heard: usize, reasons: &[String], lan_off: Option<String>) -> String {
    let unreachable: Vec<String> = reasons.iter().filter(|r| r.contains("probe failed") || r.contains("recently unreachable")).map(|r| {
        let base = r.split(": ").next().unwrap_or("");
        match crate::hub_order::bare_pin_port(base) {
            Some(port) => format!("{r} (a pin without a port means :{port}; the AI Hub app serves on :{})", crate::hub_order::APP_PORT),
            None => r.clone(),
        }
    }).collect();
    let hubs = if heard == 1 { "hub" } else { "hubs" };
    let mut line = if unreachable.is_empty() {
        format!("no fleet hub offers {wanted} ({heard} {hubs} heard)")
    } else {
        format!("no fleet hub offers {wanted} ({heard} {hubs} heard, {} unreachable: {})", unreachable.len(), unreachable.join("; "))
    };
    if let Some(off) = lan_off {
        line.push_str(&format!("; {off}"));
    }
    line
}

/// One chat model a hub offers, as its `/models` lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatOffer {
    /// The registry id a client names to get it (`qwen3.5-4b`, `claude-cli`).
    pub model: String,
    /// The backend that serves it (`claude-cli` is the hub's own Claude Code).
    pub backend: String,
}

/// The chat models `base` would serve a client that names them: the rows the
/// election's probe (`probe_one`) accepts there — role and capability allow
/// chat, available, resident or ready; a text model only when it is a Qwen —
/// including the hub's Claude (`claude-cli`), which the election only gives a
/// client that names it. Two GETs (`/health`, `/models`), nothing loaded.
pub fn chat_offers<T: FleetTransport>(transport: &mut T, base: &str) -> Result<Vec<ChatOffer>, String> {
    chat_offers_for(transport, base, ChatReach::Lan)
}

pub(crate) fn chat_offers_for<T: FleetTransport>(transport: &mut T, base: &str, reach: ChatReach) -> Result<Vec<ChatOffer>, String> {
    let probe = probe_node_chat_offers(transport, base, reach)?;
    Ok(probe.offers.into_iter().map(|o| ChatOffer { model: o.model, backend: o.backend }).collect())
}

/// One eligible model advertised by a specific hub.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NodeModelOffer {
    pub model: String,
    pub backend: String,
    pub state: String,
}

/// Node identity and telemetry from the same probe as the model inventory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NodeChatProbe {
    pub node_identity: String,
    pub gpu: Option<String>,
    pub lanes: Option<(u32, u32)>,
    pub offers: Vec<NodeModelOffer>,
}

pub(crate) fn probe_node_chat_offers<T: FleetTransport>(transport: &mut T, base: &str, reach: ChatReach) -> Result<NodeChatProbe, String> {
    if !crate::fleet::role_allows(base, "chat") {
        return Err(format!("{base}: role excludes chat"));
    }
    let health = transport.get_json(&format!("{base}/health"))?;
    if legacy_chat_cache(&health) {
        return Err(format!("{base}: AIHub 0.3 or newer is required"));
    }
    let has_chat = health.get("capabilities").and_then(Value::as_arr)
        .is_some_and(|caps| caps.iter().any(|c| c.as_str() == Some("chat")));
    let models = transport.get_json(&format!("{base}/models"))?;
    let rows = models.get("models").and_then(Value::as_arr).ok_or_else(|| format!("{base}: malformed models response"))?;
    let mut offers = Vec::new();
    for row in rows {
        let domain = row.get("domain").and_then(Value::as_str).unwrap_or("");
        let Some(id) = row.get("id").and_then(Value::as_str) else { continue };
        let eligible = match domain {
            "chat" => has_chat,
            "text" => {
                let lower = id.to_ascii_lowercase();
                lower.contains("qwen") || lower.starts_with("minimax-m3")
            }
            _ => false,
        };
        if !eligible || !crate::fleet::role_allows(base, domain) || row.get("available").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        // Older hubs omit state on available models. Only an explicit "loaded" confirms residency.
        let state = row.get("state").and_then(Value::as_str).unwrap_or("ready");
        if !matches!(state, "loaded" | "ready") {
            continue;
        }
        let backend = row.get("backend").and_then(Value::as_str).unwrap_or("");
        if !reach.allows_backend(backend) || offers.iter().any(|o: &NodeModelOffer| o.model == id) {
            continue;
        }
        offers.push(NodeModelOffer { model: id.to_string(), backend: backend.to_string(), state: state.into() });
    }
    let health_text = |field| health.get(field).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let node_identity = health_text("node_key").map(|key| format!("key:{key}"))
        .or_else(|| health.get("node_id").and_then(Value::as_u64).map(|id| format!("id:{id}")))
        .unwrap_or_else(|| format!("url:{}", base.trim_end_matches('/')));
    Ok(NodeChatProbe { node_identity, gpu: health_text("gpu").map(str::to_string), lanes: parse_lanes(&health), offers })
}

fn legacy_chat_cache(health: &Value) -> bool {
    let Some(version) = health.get("version").and_then(Value::as_str) else { return false; };
    let mut parts = version.split('.').filter_map(|part| part.parse::<u32>().ok());
    matches!((parts.next(), parts.next()), (Some(0), Some(0..=2)))
}

fn residency_rank(row: &Value) -> u8 {
    match row.get("state").and_then(Value::as_str).unwrap_or("") {
        "loaded" => 0,
        "ready" => 1,
        "downloading" => 2,
        _ => 3,
    }
}

/// Prefer a strictly better model id, then a more resident copy of the same
/// rank. Being *on* the preferred list is not enough — otherwise the last
/// listed Qwen (3.6 after 3.8) wins and we start a download.
fn better_pick(have: Option<&str>, id: &str, row: &Value) -> bool {
    match have {
        None => true,
        Some(have) if have == id => false,
        Some(have) => {
            let id_rank = preferred_rank(id);
            let have_rank = preferred_rank(have);
            id_rank < have_rank
                || (id_rank == have_rank && residency_rank(row) == 0)
        }
    }
}

impl<T: FleetTransport> ChatProvider for FleetQwenChatProvider<T> {
    fn history_pruned(&mut self, _removed: usize) {
        // A compacted context no longer extends the exact KV prefix. Rebuild
        // once on the next request; do not re-elect or reset the provider.
        self.wire.clear();
    }

    /// Pinned to the hub's Claude (`claude-cli`), the model reasons on
    /// its own channel; the fleet's Qwen reasons in text.
    fn reasons_natively(&self) -> bool {
        self.preferred_model.as_deref().is_some_and(crate::chat_wire::is_fleet_cli)
    }

    /// Pinned to a hub's Claude, this is the fleet's Claude: a cloud model
    /// (it runs at Anthropic), whatever route reaches it.
    fn kind(&self) -> ProviderKind {
        match self.preferred_model.as_deref() {
            Some(crate::claude_cli::MODEL_ID) => ProviderKind::FleetClaude,
            Some(crate::codex_hub::MODEL_ID) => ProviderKind::FleetCodex,
            _ => ProviderKind::FleetQwen,
        }
    }

    fn availability(&mut self) -> ProviderAvailability {
        match self.probe() {
            Ok((base, model, _)) => ProviderAvailability::Available { model, detail: base },
            Err(reason) => ProviderAvailability::Unavailable { reason },
        }
    }

    fn attach_tool_images(&mut self, images: Vec<crate::providers::provider::ToolImage>) -> Result<(), String> {
        crate::providers::provider::validate_tool_images(&images)?;
        self.pending_images = images.into_iter().map(|image| RowPicture {
            label: image.label,
            b64: String::from_utf8(makepad_base64::base64_encode(&image.png, &makepad_base64::BASE64_STANDARD))
                .expect("base64 is ASCII").into(),
        }).collect();
        Ok(())
    }

    fn begin_turn(&mut self, input: &TurnInput) -> Result<(), String> {
        if self.active.is_some() || self.pending.is_some() {
            return Err("a turn is already in flight".to_string());
        }
        if self.reach == ChatReach::Lan { tap_turn_input(input); }
        let (base, model, text_fallback) = self.probe()?;
        if text_fallback && (!self.pending_images.is_empty() || self.row_images.iter().any(|row| row.present(input))) {
            return Err("this node's model cannot look at pictures".into());
        }
        self.remember_images(input, self.reasons_natively() || crate::chat_wire::is_fleet_cli(&model))?;
        // Older nodes do not advertise the prefill shape, so retain the
        // historical model/request inference only as a compatibility fallback.
        let thinking_disabled = self.reasoning_effort == Some(crate::protocol::ReasoningEffort::Off)
            || (self.reasoning_effort.is_none() && self.thinking == Some(false));
        let inferred_open_think = !thinking_disabled
            && crate::protocol::model_uses_open_think(&model);
        // The WIRE transcript is append-only, mirroring the lane's KV: turns
        // already sent are reused byte-for-byte (raw assistant replies
        // included — the node's own tokens), and only the tail the session
        // added since last turn is rendered fresh. When the session's
        // history no longer extends the mirror (a resume, a seal, an edit),
        // the mirror rebuilds cold and the node re-prefills once.
        //
        // Fresh rendering follows the model's TRAINED shape (harness law):
        // - An assistant turn with no raw on record (resume/cold) closes the
        //   think block immediately — an open `<think>` followed by the
        //   answer reads as unfinished reasoning.
        // - Tool outcomes travel as user-role turns wrapped in the trained
        //   `<tool_response>` tags.
        // - The volatile dynamic context (a game's world manifest) rides
        //   INSIDE the newest user turn, where it extends the prefix; baked
        //   into the system block it would invalidate the whole KV on every
        //   world edit.
        let format = ChatFormat::for_model(&model);
        let mirrored = self.wire.len();
        let extends = input.messages.len() >= mirrored
            && input.messages[..mirrored]
                .iter()
                .zip(self.wire.iter())
                .all(|(m, w)| m.role == w.role && w.format == format);
        if !extends {
            self.wire.clear();
        }
        let start = self.wire.len();
        let last_index = input.messages.len().saturating_sub(1);
        for (index, m) in input.messages.iter().enumerate().skip(start) {
            let (wire_role, text) = match m.role {
                ChatRole::Tool if format == ChatFormat::Gemma4 && self.uncalled.contains(&index) => {
                    (crate::protocol::TOOL_NOTE, m.text.clone())
                }
                ChatRole::User if index == last_index && !input.dynamic_context.is_empty() => {
                    (m.role.slug(), format!("{}\n\n{}", input.dynamic_context, m.text))
                }
                role => crate::local_llm::wire_turn(format, role, &m.text),
            };
            self.wire.push(Arc::new(WireTurn { role: m.role, format, wire_role, text }));
        }
        // Picture rows are ordered by transcript index. Walk them once
        // alongside the wire rows, including superseded references.
        let mut rows = self.row_images.iter().peekable();
        let messages: Vec<Value> = self
            .wire
            .iter()
            .enumerate()
            .map(|(index, w)| {
                match rows.next_if(|row| row.index == index).map(|row| &row.pictures) {
                    Some(pictures) if pictures.iter().all(|picture| picture.b64.is_empty()) => json::obj(vec![
                        ("role", json::s(w.wire_role)),
                        ("text", json::s(format!("{}{}", w.text, superseded_note(pictures)))),
                    ]),
                    // The same row renders the same text every turn, so the
                    // node's KV prefix holds.
                    Some(pictures) => json::obj(vec![
                        ("role", json::s(w.wire_role)),
                        ("text", json::s(format!("{}{}", w.text, pictures_note(pictures)))),
                        ("images", Value::Arr(pictures.iter().map(|picture| json::s(picture.b64.as_str())).collect())),
                    ]),
                    None => json::obj(vec![("role", json::s(w.wire_role)), ("text", json::s(w.text.clone()))]),
                }
            })
            .collect();
        let last_user = input
            .messages
            .iter()
            .rev()
            .find(|m| m.role == ChatRole::User)
            .map(|m| m.text.clone())
            .unwrap_or_default();
        let prompt = if text_fallback {
            flatten_text_prompt(&input.system, &input.messages)
        } else {
            last_user
        };
        let domain = if text_fallback { "text" } else { "chat" };
        let seed = self.sample_seed & i64::MAX as u64;
        self.sample_seed = self.sample_seed.wrapping_add(1);
        let mut fields = vec![
            ("model", json::s(model.clone())),
            ("domain", json::s(domain)),
            ("seed", Value::Int(seed as i64)),
            ("prompt", json::s(prompt)),
            ("chat_system", json::s(input.system.clone())),
            ("chat_session", json::s(self.conversation.clone())),
            ("chat_messages", Value::Arr(messages)),
        ];
        if let Some(prefix_id) = self.prefix_id.as_ref() {
            fields.push(("prefix_id", json::s(prefix_id.clone())));
        }
        if let Some(max_tokens) = self.max_tokens {
            fields.push(("max_tokens", Value::Int(max_tokens as i64)));
        }
        if let Some(thinking) = self.thinking {
            fields.push(("thinking", Value::Bool(thinking)));
        } else if self.reasoning_effort == Some(crate::protocol::ReasoningEffort::Off) {
            // Preserve compatibility with older nodes that only inspect `thinking`.
            fields.push(("thinking", Value::Bool(false)));
        }
        if let Some(effort) = self.reasoning_effort {
            fields.push(("reasoning_effort", json::s(effort.as_str())));
        }
        if let Some(claude) = self.claude_model.as_ref().filter(|_| model == crate::claude_cli::MODEL_ID) {
            fields.push(("claude_model", json::s(claude.clone())));
        }
        let body = json::obj(fields);
        let now = self.transport.now();
        let pending = PendingSubmission {
            base, model, body, inferred_open_think,
            retries: 0, retry_at: now, last_refusal: String::new(),
            note: None, excluded_bases: HashSet::new(), interrupted_bases: HashSet::new(),
        };
        let result = self.submit(pending);
        if result.is_err() { self.wire.clear(); }
        result
    }

    fn poll(&mut self) -> Vec<ProviderEvent> {
        if self.cancelled() {
            self.cancel();
            return Vec::new();
        }
        if self.pending.is_some() {
            return self.poll_submission();
        }
        let Some(active) = &mut self.active else {
            return Vec::new();
        };
        if active.finished {
            self.active = None;
            return Vec::new();
        }
        if active.retry_at.is_some_and(|at| self.transport.now() < at) {
            return Vec::new();
        }
        let url = format!("{}/job/{}", active.base, active.job);
        let status = match self.transport.get_json_detailed(&url) {
            Ok(v) => {
                active.poll_fails = 0;
                active.retry_at = None;
                v
            }
            Err(e) => {
                let busy = matches!(e, FleetError::Http { status: 429 | 503, .. });
                let previous_fails = active.poll_fails;
                active.poll_fails = previous_fails.saturating_add(1);
                match self.reach {
                    ChatReach::Machine if busy || matches!(e, FleetError::Connection(_) | FleetError::Transport(_)) => {
                        active.retry_at = Some(self.transport.now() + machine_backoff(previous_fails));
                        if previous_fails == 0 {
                            active.last_note.clear();
                            return vec![ProviderEvent::Status { note: MACHINE_WAIT_NOTE.into(), permille: 0 }];
                        }
                        return Vec::new();
                    }
                    ChatReach::Lan if active.poll_fails < MAX_POLL_FAILS
                        && (busy || !matches!(e, FleetError::Http { .. })) => return Vec::new(),
                    _ => {}
                }
                self.active = None;
                return vec![ProviderEvent::Error(format!("fleet job poll failed: {e}"))];
            }
        };
        // A terminal local-use interruption proves the old job stopped. Keep
        // its request intact and pick another worker; neither a lost poll nor
        // an ordinary/user cancellation is proof that replay is appropriate.
        if status.get("state").and_then(Value::as_str) == Some("cancelled") {
            let reason = status.get("error").and_then(Value::as_str)
                .filter(|reason| !reason.trim().is_empty()).unwrap_or("fleet job cancelled");
            let active = self.active.take().unwrap();
            if reason.starts_with("local-use:") {
                let note = format!("{} interrupted: {}", active.base, bounded_reason(reason));
                eprintln!("[fleet-qwen] {note}");
                if active.delivered == 0 {
                    let mut pending = active.submission;
                    pending.interrupted_bases.insert(active.base);
                    self.wait_submission(pending, note);
                    return self.poll_submission();
                }
            }
            self.wire.clear();
            return vec![ProviderEvent::Error(format!("{}: {}", active.base, bounded_reason(reason)))];
        }
        let mut events = Vec::new();
        // A fleet CLI can withhold the whole reply until the final tool call.
        // Report elapsed time only on a successful, running job response.
        // The proxy's silence watchdog still covers a lost connection.
        let progress = job_status_note(&status).or_else(|| {
            let model = active.submission.model.as_str();
            if !crate::chat_wire::is_fleet_cli(model) || status.get("state").and_then(Value::as_str) != Some("running") {
                return None;
            }
            let elapsed = self.transport.now().saturating_duration_since(active.submitted_at);
            let name = if model == crate::codex_hub::MODEL_ID { "Codex" } else { "Claude" };
            Some((format!("{name} working · {} s", elapsed.as_secs()), 0))
        });
        if let Some((note, permille)) = progress {
            if note != active.last_note {
                active.last_note = note.clone();
                events.push(ProviderEvent::Status { note, permille });
            }
        }
        // The box's own account of the turn, when it offers one: how much it
        // had to ingest (warmth) and how much of what it generated the user
        // will never see (the think block). Absent from an older service, and
        // then simply not forwarded.
        let serving = status.get("serving");
        if let Some(window) = serving.and_then(|s| s.get("measure"))
            .and_then(|m| m.get("window")).and_then(Value::as_u64).filter(|n| *n > 0)
        {
            self.contexts.insert(active.base.clone(), window);
        }
        // How many tokens the turn has generated. `serving.gen_tokens` is the
        // box REPORTING a count; the `decode k/n` stage is a progress LABEL we
        // scrape when the box is too old to report one.
        //
        // Preferring the count matters because the label is only the current
        // one some of the time: while the stage reads `starting`, `prefill k/n
        // tok` or `encode`, the scrape yields nothing — and the think/visible
        // counters keep moving, so `moved` fires anyway and the facts go out
        // carrying `gen_tokens: 0`. A client meter that trusts that reads an
        // exact-looking `0 tok/s` for the rest of the turn.
        let generated = serving
            .and_then(|s| s.get("gen_tokens"))
            .and_then(Value::as_u64)
            .map(|n| n.min(u32::MAX as u64) as u32)
            .or_else(|| {
                status
                    .get("stage")
                    .and_then(Value::as_str)
                    .and_then(parse_decode_tokens)
            });
        let field = |key: &str| {
            serving
                .and_then(|s| s.get(key))
                .and_then(Value::as_u64)
                .map(|n| n as u32)
        };
        let think_tokens = field("think_tokens");
        let visible_tokens = field("visible_tokens");
        let prefix_ingested = field("prefix_ingested");
        let prefix_resumed = serving
            .and_then(|s| s.get("prefix_resumed"))
            .and_then(|b| match b {
                Value::Bool(value) => Some(*value),
                _ => None,
            });
        // Emit when ANY of it moved, not only the token count: warmth is known
        // at prefill, before a single token exists, and it is the fact that
        // explains the wait the user is sitting through right then.
        let moved = generated.is_some_and(|g| g != active.gen_tokens)
            || think_tokens != active.think_tokens
            || visible_tokens != active.visible_tokens
            || prefix_ingested != active.prefix_ingested;
        if moved {
            if let Some(generated) = generated {
                active.gen_tokens = generated;
            }
            active.think_tokens = think_tokens;
            active.visible_tokens = visible_tokens;
            active.prefix_ingested = prefix_ingested;
            let base = active.base.clone();
            let lanes = self.picks.lanes_for(&base);
            events.push(ProviderEvent::Serving(ServingFacts {
                gen_tokens: active.gen_tokens,
                lanes_active: lanes.map(|(active, _)| active),
                slots_total: lanes.map(|(_, total)| total),
                think_tokens,
                visible_tokens,
                prefix_ingested,
                prefix_resumed,
            }));
        }
        let Some(active) = &mut self.active else {
            return events;
        };
        let partial = status.get("partial_text").and_then(Value::as_str).unwrap_or("");
        if !active.think_opened
            && active.delivered == 0
            && active.open_think
            && !partial.is_empty()
            && !partial.starts_with("<think>")
        {
            // First tokens of a reasoning turn, template-opened: give the
            // client the tag the template swallowed.
            events.push(ProviderEvent::Delta("<think>".to_string()));
            active.think_opened = true;
        }
        if partial.len() > active.delivered {
            events.push(ProviderEvent::Delta(partial[active.delivered..].to_string()));
            active.delivered = partial.len();
        }
        let unclosed_think = active.think_opened && !partial.contains("</think>");
        match status.get("state").and_then(Value::as_str) {
            Some("done") => {
                if unclosed_think {
                    // The model never closed what the template opened;
                    // close it so the client's split sees a finished block.
                    events.push(ProviderEvent::Delta("</think>\n".to_string()));
                }
                // Done.text is what the session PERSISTS (it prefers a
                // non-empty Done text over accumulated deltas), so the
                // synthetic tags must be in it too: without them a
                // template-opened think block reads as visible answer and
                // reasoning lands in the durable history.
                let mut full = String::with_capacity(partial.len() + 20);
                if active.think_opened {
                    full.push_str("<think>");
                }
                full.push_str(partial);
                if unclosed_think {
                    full.push_str("</think>\n");
                }
                if self.reach == ChatReach::Lan { tap_completion(&full); }
                // Mirror the RAW reply — without the synthetic tags — onto
                // the wire transcript: the lane's KV holds exactly these
                // tokens after the open `<think>\n` the template laid down,
                // so echoing them verbatim next turn is what lets the node
                // resume instead of re-prefilling the conversation. An
                // unclosed think (budget ran out mid-reasoning) is echoed
                // as-is and simply re-prefills once.
                let raw = partial.to_string();
                let format = ChatFormat::for_model(&active.submission.model);
                events.push(ProviderEvent::Done { text: full });
                self.active = None;
                self.wire.push(Arc::new(WireTurn {
                    role: ChatRole::Assistant,
                    format,
                    wire_role: "assistant",
                    text: raw,
                }));
            }
            Some("error") => {
                let msg =
                    status.get("error").and_then(Value::as_str).unwrap_or("fleet job failed");
                if let Some((_, max)) = crate::llm_context::overflow_counts(msg).filter(|&(_, max)| max > 0) {
                    self.contexts.insert(active.base.clone(), max as u64);
                }
                events.push(ProviderEvent::Error(msg.to_string()));
                self.active = None;
            }
            _ => {}
        }
        events
    }

    fn cancel(&mut self) {
        self.pending_images.clear();
        self.pending = None;
        // The next history can replace the unsubmitted user/tool tail.
        // Rebuild it cold instead of reusing that tail by role alone.
        self.wire.clear();
        if let Some(active) = self.active.take() {
            let url = format!("{}/job/{}/cancel", active.base, active.job);
            let _ = self.transport.post_json(&url, &Value::Obj(Vec::new()));
        }
    }

    /// Start a fresh conversation on the elected node, keeping its picks and context ceiling.
    fn reset_conversation(&mut self) {
        self.cancel();
        self.row_images.clear();
        self.conversation = Self::conversation_id();
    }
}

fn job_status_note(status: &Value) -> Option<(String, u16)> {
    let state = status.get("state").and_then(Value::as_str).unwrap_or("");
    let stage = status
        .get("stage")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let permille = match status.get("progress") {
        Some(Value::F64(p)) => (*p).clamp(0.0, 1.0) * 1000.0,
        Some(Value::Int(p)) if *p >= 0 && *p <= 1 => *p as f64 * 1000.0,
        Some(Value::Int(p)) if *p > 1 && *p <= 1000 => *p as f64,
        _ => 0.0,
    } as u16;
    let stage_l = stage.to_ascii_lowercase();
    // Name WHAT is loading. A bare "loading 42%" is the least informative
    // thing a two-minute wait can say: the person watching it wants to know
    // that a 17 GB model is being paged onto a GPU, not that some percentage
    // exists. The job carries the model id, so use it.
    let what = status
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(|m| format!(" {m}"))
        .unwrap_or_default();
    let note = match state {
        "queued" => "queued behind another GPU job".to_string(),
        "running" if stage_l.contains("not responding") => stage.to_string(),
        "running" if stage_l.starts_with("waiting for gpu memory") => stage.to_string(),
        "running" if is_active_download(&stage_l, permille) => {
            format!("downloading{what} {pct}%", pct = permille / 10)
        }
        "running" if is_active_load(&stage_l, permille) => {
            format!("loading{what} {pct}%", pct = permille / 10)
        }
        "running" if stage_l.starts_with("prefill") || stage_l.starts_with("kv reuse") => {
            let pct = prefill_own_pct(&stage_l).unwrap_or(permille / 10);
            let resumed = stage_l.starts_with("kv reuse") || status.get("serving")
                .and_then(|s| s.get("prefix_resumed")).and_then(Value::as_bool) == Some(true);
            let action = if resumed { "reading new input" }
                else if stage_l.contains("session switch") || stage_l.contains("context full") { "restoring conversation cache" }
                else { "processing conversation" };
            format!("{action} {pct}%")
        }
        "running" if stage_l.starts_with("decode") => "generating".to_string(),
        _ => return None,
    };
    Some((note, permille))
}

/// Tokens generated so far, off an asset-ai LLM job's `decode k/n` stage.
/// Anything else — prefill, load, download, a stage string this service
/// does not have — is not a token count and reads as `None`.
/// Prefill completion out of the stage's own counts: "prefill 32/256 tok"
/// -> 12. `None` when the stage carries no pair of numbers.
fn prefill_own_pct(stage: &str) -> Option<u16> {
    let mut nums = stage
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|p| p.parse::<u64>().ok());
    let done = nums.next()?;
    let total = nums.next()?.max(1);
    Some(((done.min(total) * 100) / total) as u16)
}

fn parse_decode_tokens(stage: &str) -> Option<u32> {
    let rest = stage.trim().strip_prefix("decode")?;
    let digits: String = rest.trim_start().chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

fn parse_lanes_sample(health: &Value) -> Option<LaneSample> {
    let lanes = health.get("lanes")?;
    let total = lanes.get("slots_total").and_then(Value::as_u64)?;
    let active = lanes.get("lanes_active").and_then(Value::as_u64)?;
    if total == 0 {
        return None;
    }
    let claimed = lanes.get("slots_claimed").and_then(Value::as_u64);
    let free = lanes
        .get("slots_free")
        .and_then(Value::as_u64)
        .map(|f| f.min(total))
        .unwrap_or_else(|| total.saturating_sub(claimed.unwrap_or(active).max(active)));
    let queue_depth = lanes.get("queue_depth").and_then(Value::as_u64).unwrap_or(0);
    Some(LaneSample {
        active: active.min(u32::MAX as u64) as u32,
        total: total.min(u32::MAX as u64) as u32,
        free: free.min(u32::MAX as u64) as u32,
        queue_depth: queue_depth.min(u32::MAX as u64) as u32,
    })
}

/// `(lanes_active, slots_total)` from an asset-ai `/health.lanes` block.
/// The block's ABSENCE is that protocol's way of saying "one lane"; this
/// returns `None` there too, so a consumer shows nothing rather than a
/// meaningless "1/1".
fn parse_lanes(health: &Value) -> Option<(u32, u32)> {
    parse_lanes_sample(health).map(|s| (s.active, s.total))
}

fn is_active_download(stage: &str, permille: u16) -> bool {
    stage.contains("download") && permille > 0 && permille < 1000 && !stage.contains("100%")
}

fn is_active_load(stage: &str, permille: u16) -> bool {
    if stage.contains("download") {
        return false;
    }
    // The load walks through named phases now — parse, vocab, plan, mmap,
    // device, cache, reserve k/n, gguf upload, compile k/n — so match the
    // family rather than one label. A phase this filter does not recognise
    // shows the user NOTHING while the box is visibly busy, which is the
    // failure this list exists to prevent; err on the side of recognising.
    let loading = stage.contains("gguf")
        || stage.contains("loading")
        || stage.contains("load llm")
        || stage.contains("load weights")
        || stage.contains("compile")
        || stage.contains("reserve")
        || stage.contains("upload");
    loading && permille < 1000
}

/// Iteration tap: `MAKEPAD_CHAT_TAP=/path/file.log` appends EXACTLY what
/// goes into the model (system + full history) before every provider turn
/// and the raw completion after it. The autonomous-iteration instrument —
/// reading this file replaces screengrab-based transcript archaeology.
fn tap_file() -> Option<std::path::PathBuf> {
    std::env::var("MAKEPAD_CHAT_TAP").ok().filter(|p| !p.is_empty()).map(Into::into)
}

fn tap_write(text: &str) {
    let Some(path) = tap_file() else { return };
    use std::io::Write;
    if let Ok(mut f) =
        std::fs::OpenOptions::new().create(true).append(true).open(path)
    {
        let _ = f.write_all(text.as_bytes());
    }
}

fn tap_turn_input(input: &TurnInput) {
    if tap_file().is_none() {
        return;
    }
    let mut out = String::from("\n==== TURN INPUT ====\n---- system ----\n");
    out.push_str(&input.system);
    for m in &input.messages {
        out.push_str(&format!("\n---- {} ----\n", m.role.slug()));
        out.push_str(&m.text);
    }
    out.push('\n');
    tap_write(&out);
}

fn tap_completion(text: &str) {
    if tap_file().is_none() {
        return;
    }
    tap_write(&format!("\n==== COMPLETION ====\n{text}\n"));
}

fn flatten_text_prompt(system: &str, messages: &[ChatMessage]) -> String {
    let mut out = String::new();
    if !system.is_empty() {
        out.push_str(system);
        out.push_str("\n\n");
    }
    for m in messages {
        out.push_str(m.role.slug());
        out.push_str(": ");
        // A Gemma 4 reply's escapes are for its own node.
        out.push_str(&crate::local_llm::unescape_reply(&m.text));
        out.push('\n');
    }
    // Trailing "assistant: " (space, no newline) matches how a completed
    // assistant turn is flattened (`assistant: {text}\n`), so the next
    // prompt is a strict string prefix extension and the fleet worker can
    // keep the KV cache.
    out.push_str("assistant: ");
    out
}

#[cfg(test)]
mod preload_note_tests {
    use super::*;
    use makepad_strict_json::Value;

    /// The preload note percents the PREFILL, not the whole job: a job bar
    /// that gives prefill a 2-8% sliver must still read 0..100 while the
    /// conversation loads (the "3%… 5%… done" bug, live-test 2026-09-01).
    #[test]
    fn preload_note_uses_the_prefills_own_counts() {
        let status = Value::Obj(vec![
            ("state".into(), Value::Str("running".into())),
            ("stage".into(), Value::Str("prefill 128/256 tok".into())),
            ("progress".into(), Value::F64(0.05)),
        ]);
        let (note, _) = job_status_note(&status).expect("prefill notes");
        assert_eq!(note, "processing conversation 50%");

        // No counts in the stage: fall back to the job bar rather than lie.
        let status = Value::Obj(vec![
            ("state".into(), Value::Str("running".into())),
            ("stage".into(), Value::Str("prefill".into())),
            ("progress".into(), Value::F64(0.04)),
        ]);
        let (note, _) = job_status_note(&status).expect("prefill notes");
        assert_eq!(note, "processing conversation 4%");
    }
}

#[cfg(test)]
mod wire_transcript_tests {
    use super::*;
    use crate::providers::provider::{ChatProvider, TurnInput};
    use makepad_strict_json as json;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    /// Scripted transport: answers probe/health/models generically, records
    /// every /generate body, and replies each job poll from a queue.
    #[derive(Clone, Default)]
    struct Scripted {
        clock: Option<Instant>,
        generates: Rc<RefCell<Vec<Value>>>,
        cancels: Rc<RefCell<Vec<String>>>,
        gets: Rc<RefCell<Vec<String>>>,
        health_context: Option<u64>,
        replies: Rc<RefCell<VecDeque<String>>>,
        polls: Rc<RefCell<VecDeque<Value>>>,
        think_open: Rc<RefCell<Option<bool>>>,
        /// Restrict this node to a single fleet CLI model.
        cli_only: Option<&'static str>,
    }

    impl FleetTransport for Scripted {
        fn now(&self) -> Instant { self.clock.unwrap_or_else(Instant::now) }

        fn post_json(&mut self, url: &str, body: &Value) -> Result<Value, String> {
            if url.ends_with("/cancel") {
                self.cancels.borrow_mut().push(url.to_string());
                return Ok(Value::Null);
            }
            assert!(url.ends_with("/generate"), "{url}");
            self.generates.borrow_mut().push(body.clone());
            let n = self.generates.borrow().len();
            let mut fields = vec![("job_id", json::s(format!("j{n}")))];
            if let Some(think_open) = *self.think_open.borrow() {
                fields.push(("think_open", Value::Bool(think_open)));
            }
            Ok(json::obj(fields))
        }
        fn get_json(&mut self, url: &str) -> Result<Value, String> {
            self.gets.borrow_mut().push(url.to_string());
            if url.ends_with("/health") {
                let lanes = self.health_context.map_or(Value::Null, |context| json::obj(vec![
                    ("context_per_slot", Value::Int(context.try_into().unwrap())),
                    ("lanes_active", Value::Int(0)),
                    ("slots_total", Value::Int(2)),
                ]));
                return Ok(json::obj(vec![
                    ("capabilities", Value::Arr(vec![json::s("chat")])),
                    ("lanes", lanes),
                    ("llm_context_loaded", Value::Null),
                ]));
            }
            if url.ends_with("/models") {
                let cli_row = |id| json::obj(vec![
                    ("id", json::s(id)),
                    ("domain", json::s("chat")),
                    ("backend", json::s(id)),
                    ("available", Value::Bool(true)),
                    ("state", json::s("ready")),
                ]);
                if let Some(id) = self.cli_only {
                    return Ok(json::obj(vec![("models", Value::Arr(vec![cli_row(id)]))]));
                }
                return Ok(json::obj(vec![(
                    "models",
                    Value::Arr(vec![
                        cli_row("claude-cli"),
                        cli_row("codex-cli"),
                        json::obj(vec![
                            ("id", json::s("qwen3.8-27b")),
                            ("domain", json::s("chat")),
                            ("available", Value::Bool(true)),
                            ("state", json::s("loaded")),
                        ]),
                        json::obj(vec![
                            ("id", json::s("qwen3.6-27b")),
                            ("domain", json::s("chat")),
                            ("available", Value::Bool(true)),
                            ("state", json::s("loaded")),
                        ]),
                    ]),
                )]));
            }
            if let Some(status) = self.polls.borrow_mut().pop_front() {
                return Ok(status);
            }
            // A job poll: pop the scripted raw reply.
            let raw = self
                .replies
                .borrow_mut()
                .pop_front()
                .expect("unexpected job poll");
            Ok(json::obj(vec![
                ("state", json::s("done")),
                ("partial_text", json::s(raw)),
                ("text", json::s("")),
            ]))
        }
    }

    fn user(text: &str) -> ChatMessage {
        ChatMessage { role: ChatRole::User, text: text.to_string() }
    }

    fn assistant(text: &str) -> ChatMessage {
        ChatMessage { role: ChatRole::Assistant, text: text.to_string() }
    }

    fn drain_done(p: &mut FleetQwenChatProvider<Scripted>) {
        for _ in 0..10 {
            let events = p.poll();
            if events
                .iter()
                .any(|e| matches!(e, ProviderEvent::Done { .. } | ProviderEvent::Error(_)))
            {
                return;
            }
        }
        panic!("turn never finished");
    }

    fn wire_messages(body: &Value) -> Vec<(String, String)> {
        body.get("chat_messages")
            .and_then(Value::as_arr)
            .expect("chat_messages")
            .iter()
            .map(|m| {
                (
                    m.get("role").and_then(Value::as_str).unwrap().to_string(),
                    m.get("text").and_then(Value::as_str).unwrap().to_string(),
                )
            })
            .collect()
    }

    #[test]
    fn reset_conversation_cancels_active_rotates_session_clears_images_and_keeps_home_picks_contexts() {
        let base = "http://n1:1";
        let node = Scripted { health_context: Some(65_536), ..Scripted::default() };
        let mut provider = FleetQwenChatProvider::new(node.clone(), vec![base.into()]);
        let picture = crate::providers::provider::ToolImage {
            label: "red".into(),
            png: crate::testpattern::encode_png_rgb8(&[255, 0, 0], 1, 1).unwrap().into(),
        };
        let question = "what colour is it?";
        let first = TurnInput::new("SYS", vec![user(question)]);
        provider.attach_tool_images(vec![picture.clone()]).unwrap();
        node.replies.borrow_mut().push_back("red".into());
        provider.begin_turn(&first).unwrap();
        assert!(provider.poll().iter().any(|e| matches!(e, ProviderEvent::Done { .. })));
        let home = provider.home.clone();
        assert_eq!(home.as_ref().map(|h| h.0.as_str()), Some(base));
        assert_eq!(provider.context_tokens(), Some(65_536));
        let old_session = node.generates.borrow()[0].get("chat_session").and_then(Value::as_str).unwrap().to_string();

        let second = TurnInput::new("SYS", vec![user(question), assistant("red"), user("what shape?")]);
        provider.begin_turn(&second).unwrap();
        provider.attach_tool_images(vec![picture]).unwrap();
        let gets_before = node.gets.borrow().len();
        provider.reset_conversation();
        assert_eq!(node.cancels.borrow().as_slice(), ["http://n1:1/job/j2/cancel"]);
        assert!(provider.active.is_none());
        assert!(provider.wire.is_empty());
        assert!(provider.row_images.is_empty());
        assert!(provider.pending_images.is_empty());
        assert_eq!(provider.home, home);
        assert_eq!(provider.picks.stale(), home);
        assert_eq!(provider.picks.lanes_for(base), Some((0, 2)));
        assert_eq!(provider.context_tokens(), Some(65_536));
        assert_ne!(provider.conversation, old_session);

        provider.begin_turn(&first).unwrap();
        assert_eq!(node.gets.borrow().len(), gets_before, "the elected LAN node needs no new probe");
        let generates = node.generates.borrow();
        let fresh = &generates[2];
        assert_eq!(fresh.get("chat_session").and_then(Value::as_str), Some(provider.conversation.as_str()));
        let messages = fresh.get("chat_messages").and_then(Value::as_arr).unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].get("text").and_then(Value::as_str), Some(question));
        assert!(messages[0].get("images").is_none());
    }

    #[test]
    fn cold_hub_learns_fitted_window_from_serving_measure_and_tracks_resize() {
        let node = Scripted::default();
        let mut provider = FleetQwenChatProvider::new(node.clone(), vec!["http://192.0.2.1".into()]);
        let mut history = Vec::new();
        for window in [262_144, 114_688] {
            history.push(user("hello"));
            node.polls.borrow_mut().push_back(json::obj(vec![
                ("state", json::s("done")),
                ("partial_text", json::s("ok")),
                ("serving", json::obj(vec![("measure", json::obj(vec![("window", Value::Int(window))]))])),
            ]));
            provider.begin_turn(&TurnInput::new("SYS", history.clone())).unwrap();
            if history.len() == 1 { assert_eq!(provider.context_tokens(), None); }
            drain_done(&mut provider);
            assert_eq!(provider.context_tokens(), Some(window as usize));
            history.push(assistant("ok"));
        }
    }

    #[cfg(all(test, feature = "server"))]
    #[test]
    fn overflow_refusal_updates_known_context_window() {
        let node = Scripted::default();
        let msg = crate::llm_backend::overflow_message(120_000, crate::llm_backend::DECODE_RESERVE, 114_688).unwrap();
        node.polls.borrow_mut().push_back(json::obj(vec![("state", json::s("error")), ("error", json::s(msg))]));
        let mut provider = FleetQwenChatProvider::new(node, vec!["http://192.0.2.1".into()]);
        provider.begin_turn(&TurnInput::new("SYS", vec![user("hello")])).unwrap();
        assert!(provider.poll().iter().any(|e| matches!(e, ProviderEvent::Error(_))));
        assert_eq!(provider.context_tokens(), Some(114_688));
    }

    #[test]
    fn an_exact_preferred_model_overrides_the_default_rank() {
        let transport = Scripted::default();
        let mut provider = FleetQwenChatProvider::new(transport.clone(), vec!["http://n1:1".into()])
            .with_preferred_model(Some("qwen3.6-27b".into()));
        assert!(matches!(
            provider.availability(),
            ProviderAvailability::Available { model, .. } if model == "qwen3.6-27b"
        ));
        provider
            .begin_turn(&TurnInput::new("SYS", vec![user("hello")]))
            .unwrap();
        assert_eq!(
            transport.generates.borrow()[0].get("model").and_then(Value::as_str),
            Some("qwen3.6-27b")
        );
    }

    #[test]
    fn fleet_cli_is_picked_only_when_named() {
        for id in ["codex-cli", "claude-cli"] {
            let transport = Scripted { cli_only: Some(id), ..Scripted::default() };
            let mut provider = FleetQwenChatProvider::new(transport, vec!["http://n1:1".into()]);
            assert!(matches!(provider.availability(), ProviderAvailability::Unavailable { .. }));
        }
        let transport = Scripted::default();
        // A picked Claude model rides only on a turn to the hub's Claude.
        let mut provider = FleetQwenChatProvider::new(transport.clone(), vec!["http://n1:1".into()])
            .with_claude_model(Some("claude-fable-5-2".into()));
        provider.begin_turn(&TurnInput::new("SYS", vec![user("hello")])).unwrap();
        assert_eq!(transport.generates.borrow()[0].get("model").and_then(Value::as_str), Some("qwen3.8-27b"));
        assert!(transport.generates.borrow()[0].get("claude_model").is_none());
        let transport = Scripted::default();
        let mut provider = FleetQwenChatProvider::new(transport.clone(), vec!["http://n1:1".into()])
            .with_preferred_model(Some("claude-cli".into()))
            .with_claude_model(Some("claude-fable-5-2".into()));
        provider.begin_turn(&TurnInput::new("SYS", vec![user("hello")])).unwrap();
        let body = &transport.generates.borrow()[0];
        assert_eq!(body.get("model").and_then(Value::as_str), Some("claude-cli"));
        assert_eq!(body.get("claude_model").and_then(Value::as_str), Some("claude-fable-5-2"));
        assert_eq!(body.get("domain").and_then(Value::as_str), Some("chat"));
        assert_eq!(body.get("chat_system").and_then(Value::as_str), Some("SYS"));
        // Claude reasons natively (no <think> instructions); the fleet Qwen does not.
        assert!(provider.reasons_natively());
        assert!(!FleetQwenChatProvider::new(Scripted::default(), vec![]).reasons_natively());
    }

    #[test]
    fn the_hubs_claude_is_the_cloud_fleet_claude_kind() {
        let qwen = FleetQwenChatProvider::new(Scripted::default(), vec![]);
        assert_eq!(qwen.kind(), ProviderKind::FleetQwen);
        let claude = FleetQwenChatProvider::new(Scripted::default(), vec![])
            .with_preferred_model(Some(crate::claude_cli::MODEL_ID.into()));
        assert_eq!(claude.kind(), ProviderKind::FleetClaude);
        assert_eq!(claude.kind().locality(), crate::chat_wire::Locality::Cloud);
        assert_eq!(ProviderKind::from_slug("fleet-claude"), Some(ProviderKind::FleetClaude));
    }

    #[test]
    fn quiet_codex_turn_reports_elapsed_time_only_while_the_hub_confirms_it_runs() {
        let start = Instant::now();
        let transport = Scripted { clock: Some(start), cli_only: Some("codex-cli"), ..Scripted::default() };
        let mut provider = FleetQwenChatProvider::new(transport.clone(), vec!["http://n1:1".into()])
            .with_preferred_model(Some("codex-cli".into()));
        provider.begin_turn(&TurnInput::new("tools", vec![user("draw")])).unwrap();
        let running = json::obj(vec![("state", json::s("running")), ("stage", json::s("codex: generating"))]);
        for seconds in [0, 20, 40, 61] {
            transport.polls.borrow_mut().push_back(running.clone());
            provider.transport.clock = Some(start + Duration::from_secs(seconds));
            assert!(matches!(&provider.poll()[..], [ProviderEvent::Status { note, .. }]
                if note == &format!("Codex working · {seconds} s")));
        }
        transport.polls.borrow_mut().push_back(running);
        assert!(provider.poll().is_empty());
        transport.replies.borrow_mut().push_back("ready".to_string());
        assert!(provider.poll().iter().any(|e| matches!(e, ProviderEvent::Done { text } if text == "ready")));
        assert!(transport.cancels.borrow().is_empty());
        assert_eq!(transport.generates.borrow().len(), 1);
    }

    #[test]
    fn fleet_codex_sends_game_context_to_the_explicit_cloud_model() {
        let transport = Scripted { cli_only: Some("codex-cli"), ..Scripted::default() };
        let mut provider = FleetQwenChatProvider::new(transport.clone(), vec!["http://n1:1".into()])
            .with_preferred_model(Some("codex-cli".into()));
        assert_eq!(provider.kind(), ProviderKind::FleetCodex);
        assert!(provider.reasons_natively());
        assert_eq!(provider.kind().locality(), crate::chat_wire::Locality::Cloud);
        provider.begin_turn(&TurnInput::new("game tools", vec![user("make a two-player game")])).unwrap();
        let requests = transport.generates.borrow();
        let body = &requests[0];
        assert_eq!(body.get("model").and_then(Value::as_str), Some("codex-cli"));
        assert_eq!(body.get("chat_system").and_then(Value::as_str), Some("game tools"));
        assert!(body.get("claude_model").is_none());
    }

    /// A hub without Claude says nothing per node: the picker gets one line.
    #[derive(Clone, Default)]
    struct QwenOnly;
    impl FleetTransport for QwenOnly {
        fn post_json(&mut self, url: &str, _body: &Value) -> Result<Value, String> { Err(format!("no post {url}")) }
        fn get_json(&mut self, url: &str) -> Result<Value, String> {
            if url.ends_with("/health") {
                return Ok(json::obj(vec![("capabilities", Value::Arr(vec![json::s("chat")]))]));
            }
            if url.contains("down") { return Err("connect refused".into()); }
            let available = !url.contains("tired");
            let mut models = vec![json::obj(vec![
                ("id", json::s("qwen3.8-27b")), ("domain", json::s("chat")),
                ("available", Value::Bool(true)), ("state", json::s("loaded")),
            ])];
            if url.contains("claude") || url.contains("tired") {
                let mut row = vec![
                    ("id", json::s("claude-cli")), ("domain", json::s("chat")),
                    ("backend", json::s("claude-cli")), ("available", Value::Bool(available)), ("state", json::s("ready")),
                ];
                if !available { row.push(("unavailable_reason", json::s("Claude Code login expired"))); }
                models.push(json::obj(row));
            }
            Ok(json::obj(vec![("models", Value::Arr(models))]))
        }
    }

    #[test]
    fn fleet_claude_reasons_name_only_the_hubs_that_offer_it() {
        let claude = || Some(crate::claude_cli::MODEL_ID.to_string());
        let mut none = FleetQwenChatProvider::new(QwenOnly, vec!["http://n1:1".into(), "http://n2:1".into()])
            .with_preferred_model(claude());
        none.lan_off = || None;
        assert_eq!(none.availability(), ProviderAvailability::Unavailable {
            reason: "no fleet hub offers claude-cli (2 hubs heard)".into(),
        });
        // A process with the local network off (a lane's live app) hears only its own hub, and an
        // unreachable hub gives its reason: the line reads as the cause, not as the hubs' (11-24)
        let mut off = FleetQwenChatProvider::new(QwenOnly, vec!["http://n1:1".into(), "http://down:1".into()])
            .with_preferred_model(claude());
        off.lan_off = || Some("the local network is off for this process (a lane's test instance)".into());
        match off.availability() {
            ProviderAvailability::Unavailable { reason } => {
                assert!(reason.starts_with("no fleet hub offers claude-cli (2 hubs heard, 1 unreachable: http://down:1: "), "the unreachable hub, by name: {reason}");
                assert!(reason.contains("connect refused"), "with its reason: {reason}");
                assert!(reason.ends_with("; the local network is off for this process (a lane's test instance)"), "and the process's local network: {reason}");
            }
            other => panic!("{other:?}"),
        }
        let mut tired = FleetQwenChatProvider::new(QwenOnly, vec!["http://n1:1".into(), "http://tired:1".into()])
            .with_preferred_model(claude());
        match tired.availability() {
            ProviderAvailability::Unavailable { reason } => {
                assert!(reason.starts_with("http://tired:1: claude-cli"), "{reason}");
                assert!(reason.contains("login expired"), "{reason}");
                assert!(!reason.contains("n1"), "{reason}");
            }
            other => panic!("{other:?}"),
        }
        let mut found = FleetQwenChatProvider::new(QwenOnly, vec!["http://n1:1".into(), "http://claude:1".into()])
            .with_preferred_model(claude());
        assert!(matches!(found.availability(),
            ProviderAvailability::Available { model, detail } if model == "claude-cli" && detail == "http://claude:1"));
        // The fleet's Qwen never lands on the hub's Claude.
        let mut qwen = FleetQwenChatProvider::new(QwenOnly, vec!["http://claude:1".into()]);
        assert!(matches!(qwen.availability(), ProviderAvailability::Available { model, .. } if model == "qwen3.8-27b"));
    }

    #[test]
    fn a_missing_preferred_model_is_unavailable() {
        let transport = Scripted::default();
        let mut provider = FleetQwenChatProvider::new(transport, vec!["http://n1:1".into()])
            .with_preferred_model(Some("qwen-does-not-exist".into()));
        assert!(matches!(
            provider.availability(),
            ProviderAvailability::Unavailable { .. }
        ));
    }

    #[test]
    fn authoritative_closed_think_keeps_tagless_short_answers() {
        for answer in ["x", "7", "✅"] {
            let transport = Scripted::default();
            *transport.think_open.borrow_mut() = Some(false);
            transport.replies.borrow_mut().push_back(answer.to_string());
            let mut provider = FleetQwenChatProvider::new(
                transport,
                vec!["http://n1:1".into()],
            );
            provider
                .begin_turn(&TurnInput::new("SYS", vec![user("hello")]))
                .unwrap();
            let events = provider.poll();
            assert!(events.iter().any(
                |event| matches!(event, ProviderEvent::Delta(text) if text == answer)
            ));
            assert!(events.iter().any(
                |event| matches!(event, ProviderEvent::Done { text } if text == answer)
            ));
        }
    }

    #[test]
    fn tagless_visible_text_streams_incrementally_when_think_is_closed() {
        let transport = Scripted::default();
        *transport.think_open.borrow_mut() = Some(false);
        transport.polls.borrow_mut().extend([
            json::obj(vec![
                ("state", json::s("running")),
                ("partial_text", json::s("✅")),
                (
                    "serving",
                    json::obj(vec![("think_tokens", Value::Int(1))]),
                ),
            ]),
            json::obj(vec![
                ("state", json::s("done")),
                ("partial_text", json::s("✅7")),
            ]),
        ]);
        let mut provider = FleetQwenChatProvider::new(
            transport,
            vec!["http://n1:1".into()],
        );
        provider
            .begin_turn(&TurnInput::new("SYS", vec![user("hello")]))
            .unwrap();
        let first = provider.poll();
        assert!(first
            .iter()
            .any(|event| matches!(event, ProviderEvent::Delta(text) if text == "✅")));
        assert!(first
            .iter()
            .all(|event| !matches!(event, ProviderEvent::Delta(text) if text.contains("<think>"))));
        let second = provider.poll();
        assert!(second.iter().any(
            |event| matches!(event, ProviderEvent::Delta(text) if text == "7")
        ));
        assert!(second.iter().any(
            |event| matches!(event, ProviderEvent::Done { text } if text == "✅7")
        ));
    }

    #[test]
    fn generation_options_are_additive_and_token_caps_are_exact() {
        let omitted = Scripted::default();
        let mut provider = FleetQwenChatProvider::new(
            omitted.clone(),
            vec!["http://n1:1".into()],
        )
        .with_max_tokens(None)
        .with_thinking(Some(false));
        provider
            .begin_turn(&TurnInput::new("SYS", vec![user("hello")]))
            .unwrap();
        let body = &omitted.generates.borrow()[0];
        assert!(body.get("max_tokens").is_none());
        assert_eq!(body.get("thinking").and_then(Value::as_bool), Some(false));

        let capped = Scripted::default();
        let mut provider = FleetQwenChatProvider::new(
            capped.clone(),
            vec!["http://n1:1".into()],
        )
        .with_max_tokens(Some(73));
        provider
            .begin_turn(&TurnInput::new("SYS", vec![user("hello")]))
            .unwrap();
        let body = &capped.generates.borrow()[0];
        assert_eq!(body.get("max_tokens").and_then(Value::as_u64), Some(73));
        assert!(body.get("thinking").is_none());
    }

    #[test]
    fn repeated_tool_text_does_not_move_the_latest_picture_to_an_earlier_row() {
        let transport = Scripted::default();
        let mut provider = FleetQwenChatProvider::new(transport.clone(), vec!["http://n1:1".into()]);
        let result = || ChatMessage { role: ChatRole::Tool, text: "One rendered frame".into() };
        let mut draft = TurnInput::new("SYS", vec![user("Compare"), assistant("First"), result()]);
        let picture = |label: &str| RowPicture { label: label.to_string(), b64: Arc::new("AQID".into()) };
        provider.pending_images.push(picture("reference"));
        provider.remember_images(&draft, true).unwrap();
        draft.messages.extend([assistant("Second"), result()]);
        provider.pending_images.push(picture("revision"));
        provider.remember_images(&draft, true).unwrap();
        provider.begin_turn(&draft).unwrap();
        let sent = transport.generates.borrow();
        let rows = sent[0].get("chat_messages").and_then(Value::as_arr).unwrap();
        assert!(rows[2].get("images").is_none());
        assert!(rows[2].get("text").and_then(Value::as_str).unwrap().contains("reference"));
        assert!(rows[4].get("images").is_some());
        assert!(rows[4].get("text").and_then(Value::as_str).unwrap().contains("revision"));
    }

    #[test]
    fn inline_images_follow_their_user_row_into_later_turns() {
        let transport = Scripted::default();
        transport.replies.borrow_mut().push_back("\n</think>\n\nA red coaster.".into());
        let mut provider = FleetQwenChatProvider::new(transport.clone(), vec!["http://n1:1".into()]);
        let b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+/l9sAAAAASUVORK5CYII=";
        let png = makepad_base64::base64_decode(b64.as_bytes()).unwrap();
        provider.attach_tool_images(vec![crate::providers::provider::ToolImage {
            label: "coaster".into(),
            png: png.into(),
        }]).unwrap();
        let question = "what colour is the coaster?";
        let mut input = TurnInput::new("SYS", vec![user(question)]);
        input.dynamic_context = "current scene".into();
        provider.begin_turn(&input).unwrap();
        let first = transport.generates.borrow()[0].clone();
        let first_user = first.get("chat_messages").and_then(Value::as_arr).unwrap().last().unwrap();
        assert_eq!(first_user.get("role").and_then(Value::as_str), Some("user"));
        assert_eq!(first_user.get("images"), Some(&Value::Arr(vec![json::s(b64)])));
        drain_done(&mut provider);

        let later = TurnInput::new("SYS", vec![user(question), assistant("A red coaster."), user("what shape is it?")]);
        provider.begin_turn(&later).unwrap();
        let generated = transport.generates.borrow();
        let messages = generated[1].get("chat_messages").and_then(Value::as_arr).unwrap();
        assert_eq!(messages[0], *first_user, "the original wire row and pictures stay unchanged");
        let last = messages.last().unwrap();
        assert_eq!(last.get("role").and_then(Value::as_str), Some("user"));
        assert_eq!(last.get("text").and_then(Value::as_str), Some("what shape is it?"));
        assert!(last.get("images").is_none());
    }

    #[test]
    fn a_new_map_conversation_sends_its_first_turn_tools_and_current_manifest() {
        let transport = Scripted::default();
        transport.replies.borrow_mut().extend([
            "\n</think>\n\nold response".into(),
            "\n</think>\n\nfirst response".into(),
            "\n</think>\n\nsecond response".into(),
        ]);
        let tools = "sandbox tools: world.get_source, world.get_plan, world.place, world.add_addon";
        let mut old = FleetQwenChatProvider::new(transport.clone(), vec!["http://n1:1".into()]);
        let mut input = TurnInput::new(tools, vec![user("old map instruction")]);
        input.dynamic_context = "WORLD MANIFEST: map A; revision 1".into();
        old.begin_turn(&input).unwrap();
        drain_done(&mut old);
        drop(old);

        let mut current = FleetQwenChatProvider::new(transport.clone(), vec!["http://n1:1".into()]);
        let mut input = TurnInput::new(tools, vec![user("please add tons of houses")]);
        input.dynamic_context = "WORLD MANIFEST: map B; revision 42".into();
        current.begin_turn(&input).unwrap();
        drain_done(&mut current);
        let generated = transport.generates.borrow();
        assert_eq!(generated.len(), 2);
        assert_ne!(generated[0].get("chat_session"), generated[1].get("chat_session"));
        assert_eq!(generated[1].get("chat_system").and_then(Value::as_str), Some(tools));
        assert_eq!(wire_messages(&generated[1]), vec![("user".into(),
            "WORLD MANIFEST: map B; revision 42\n\nplease add tons of houses".into())]);
        drop(generated);

        input.messages.push(assistant("first response"));
        input.messages.push(user("add another house"));
        input.dynamic_context = "WORLD MANIFEST: map B; revision 43".into();
        current.begin_turn(&input).unwrap();
        drain_done(&mut current);
        let generated = transport.generates.borrow();
        let messages = wire_messages(&generated[2]);
        assert!(messages.last().unwrap().1.starts_with(&input.dynamic_context));
        assert!(!messages.iter().any(|(_, text)| text.contains("map A")));
        assert_eq!(generated[1].get("chat_session"), generated[2].get("chat_session"));
    }

    /// The wire mirror echoes the RAW reply and carries a stable
    /// conversation id, and the volatile dynamic context rides inside the
    /// newest user turn — the three client-side halves of KV warmth.
    #[test]
    fn the_wire_transcript_echoes_raw_and_stays_appended() {
        let t = Scripted::default();
        let raw1 = "door is at x=3\n</think>\n\nplace(lamp)";
        t.replies.borrow_mut().push_back(raw1.to_string());
        let mut p = FleetQwenChatProvider::new(t.clone(), vec!["http://n1:1".into()]);

        // Turn 1, with a world manifest in the dynamic layer.
        let mut input = TurnInput::new("SYS", vec![user("put a lamp by the door")]);
        input.dynamic_context = "world: {door: x3}".to_string();
        p.begin_turn(&input).expect("turn 1");
        drain_done(&mut p);

        let g1 = t.generates.borrow()[0].clone();
        assert_eq!(
            g1.get("chat_session").and_then(Value::as_str),
            Some(p.conversation.as_str()),
            "the conversation id travels"
        );
        let m1 = wire_messages(&g1);
        assert_eq!(m1.len(), 1);
        assert!(
            m1[0].1.starts_with("world: {door: x3}\n\n"),
            "dynamic context rides inside the user turn: {:?}",
            m1[0].1
        );

        // Turn 2: the session stored the STRIPPED reply; the wire echoes RAW.
        t.replies.borrow_mut().push_back("ok\n</think>\n\ndone".to_string());
        let input2 = TurnInput::new(
            "SYS",
            vec![user("put a lamp by the door"), assistant("place(lamp)"), user("move it left")],
        );
        p.begin_turn(&input2).expect("turn 2");
        drain_done(&mut p);

        let g2 = t.generates.borrow()[1].clone();
        assert_eq!(
            g2.get("chat_session").and_then(Value::as_str),
            Some(p.conversation.as_str()),
            "same conversation, same id"
        );
        let m2 = wire_messages(&g2);
        assert_eq!(m2.len(), 3);
        assert_eq!(m2[0].1, m1[0].1, "turn 1's wire text is reused byte-for-byte");
        assert_eq!(m2[1].0, "assistant");
        assert_eq!(m2[1].1, raw1, "the assistant turn is the RAW reply, not the stripped one");
        assert_eq!(m2[2].1, "move it left");

        // A history that no longer extends the mirror rebuilds cold.
        let input3 = TurnInput::new("SYS", vec![user("fresh start")]);
        t.replies.borrow_mut().push_back("hi\n</think>\n\nhello".to_string());
        p.begin_turn(&input3).expect("turn 3");
        drain_done(&mut p);
        let g3 = t.generates.borrow()[2].clone();
        assert_eq!(wire_messages(&g3).len(), 1, "mirror rebuilt from the new history");
    }

    #[test]
    fn reasoning_effort_and_prefix_id_forward_cleanly_with_backwards_compat() {
        use crate::protocol::ReasoningEffort;

        let t = Scripted::default();
        let mut p = FleetQwenChatProvider::new(t.clone(), vec!["http://n1:1".into()])
            .with_reasoning_effort(Some(ReasoningEffort::Low))
            .with_session_id(Some("swarm-agent-7".into()))
            .with_prefix_id(Some("workspace-prefix-1".into()));
        p.begin_turn(&TurnInput::new("SYS", vec![user("fix test")])).unwrap();
        let body = &t.generates.borrow()[0];
        assert_eq!(body.get("reasoning_effort").and_then(Value::as_str), Some("low"));
        assert!(body.get("thinking").is_none());
        assert_eq!(body.get("chat_session").and_then(Value::as_str), Some("swarm-agent-7"));
        assert_eq!(body.get("prefix_id").and_then(Value::as_str), Some("workspace-prefix-1"));

        // Off emits both reasoning_effort="off" and legacy thinking=false for older hubs.
        let t_off = Scripted::default();
        let mut p_off = FleetQwenChatProvider::new(t_off.clone(), vec!["http://n1:1".into()])
            .with_reasoning_effort(Some(ReasoningEffort::Off));
        p_off.begin_turn(&TurnInput::new("SYS", vec![user("ping")])).unwrap();
        let body_off = &t_off.generates.borrow()[0];
        assert_eq!(body_off.get("reasoning_effort").and_then(Value::as_str), Some("off"));
        assert_eq!(body_off.get("thinking").and_then(Value::as_bool), Some(false));
    }

    #[test]
    fn sticky_session_providers_pick_highest_free_slots_stay_pinned_and_fail_over() {
        #[derive(Clone)]
        struct FleetCluster {
            state: Rc<RefCell<ClusterState>>,
        }
        struct ClusterState {
            lanes: std::collections::HashMap<String, (u64, u64, u64)>, // (active, claimed, total)
            models: std::collections::HashMap<String, String>,
            down: HashSet<String>,
            posts: Vec<(String, Value)>,
            gets: Vec<String>,
        }
        impl FleetTransport for FleetCluster {
            fn post_json_detailed(&mut self, url: &str, body: &Value) -> Result<Value, FleetError> {
                let base = url.trim_end_matches("/generate").to_string();
                let mut st = self.state.borrow_mut();
                if st.down.contains(&base) {
                    return Err(FleetError::Connection("node down".into()));
                }
                st.posts.push((base, body.clone()));
                let id = st.posts.len();
                Ok(json::obj(vec![("job_id", json::s(format!("job-{id}")))]))
            }
            fn post_json(&mut self, url: &str, body: &Value) -> Result<Value, String> {
                self.post_json_detailed(url, body).map_err(|e| e.to_string())
            }
            fn get_json_detailed(&mut self, url: &str) -> Result<Value, FleetError> {
                let mut st = self.state.borrow_mut();
                st.gets.push(url.to_string());
                let base = url.split("/health").next()
                    .and_then(|s| s.split("/models").next())
                    .and_then(|s| s.split("/job/").next())
                    .unwrap_or("")
                    .to_string();
                if st.down.contains(&base) {
                    return Err(FleetError::Connection("connect refused".into()));
                }
                if url.ends_with("/health") {
                    let (active, claimed, total) = st.lanes[&base];
                    return Ok(json::obj(vec![
                        ("capabilities", Value::Arr(vec![json::s("chat")])),
                        ("lanes", json::obj(vec![
                            ("lanes_active", Value::Int(active as i64)),
                            ("slots_claimed", Value::Int(claimed as i64)),
                            ("slots_free", Value::Int(total.saturating_sub(claimed) as i64)),
                            ("slots_total", Value::Int(total as i64)),
                            ("context_per_slot", Value::Int(65_536)),
                        ])),
                    ]));
                }
                if url.ends_with("/models") {
                    let model_id = st.models[&base].clone();
                    return Ok(json::obj(vec![("models", Value::Arr(vec![
                        json::obj(vec![
                            ("id", json::s(model_id)),
                            ("domain", json::s("chat")),
                            ("available", Value::Bool(true)),
                            ("state", json::s("loaded")),
                        ]),
                        json::obj(vec![
                            ("id", json::s("qwen3.8-27b")),
                            ("domain", json::s("chat")),
                            ("available", Value::Bool(true)),
                            ("state", json::s("loaded")),
                        ]),
                    ]))]));
                }
                Ok(json::obj(vec![
                    ("state", json::s("done")),
                    ("partial_text", json::s("\n</think>\n\nok")),
                    ("text", json::s("")),
                ]))
            }
            fn get_json(&mut self, url: &str) -> Result<Value, String> {
                self.get_json_detailed(url).map_err(|e| e.to_string())
            }
        }

        let n1 = "http://192.0.2.31:8123".to_string();
        let n2 = "http://192.0.2.32:8123".to_string();
        let n3 = "http://192.0.2.33:8123".to_string();
        let cluster = FleetCluster {
            state: Rc::new(RefCell::new(ClusterState {
                lanes: std::collections::HashMap::from([
                    (n1.clone(), (1, 1, 2)),  // 1 free slot
                    (n2.clone(), (1, 2, 12)), // 10 free slots (highest!)
                    (n3.clone(), (0, 1, 4)),  // 3 free slots
                ]),
                models: std::collections::HashMap::from([
                    (n1.clone(), "qwen4-35b-a3b-iq4xs".into()),
                    (n2.clone(), "qwen4-35b-a3b-q8".into()),
                    (n3.clone(), "qwen4-35b-a3b-q4".into()),
                ]),
                down: HashSet::new(),
                posts: Vec::new(),
                gets: Vec::new(),
            })),
        };
        let bases = vec![n1.clone(), n2.clone(), n3.clone()];
        let cache = Arc::new(FleetPickCache::new());

        // Turn 1: picks n2 (most free slots) and chooses Qwen4 ahead of Qwen3.8.
        let mut p1 = FleetQwenChatProvider::with_pick_cache(cluster.clone(), bases.clone(), cache.clone())
            .with_session_id(Some("coder-alpha".into()));
        p1.begin_turn(&TurnInput::new("SYS", vec![user("turn 1")])).unwrap();
        assert_eq!(cluster.state.borrow().posts[0].0, n2);
        assert_eq!(
            cluster.state.borrow().posts[0].1.get("model").and_then(Value::as_str),
            Some("qwen4-35b-a3b-q8")
        );
        assert_eq!(cache.pinned_base_for_session("coder-alpha").as_deref(), Some(n2.as_str()));

        // Turn 2 from a reconstructed provider with the same session_id + shared cache hits n2 with ZERO re-probes!
        let gets_before = cluster.state.borrow().gets.len();
        let mut p1_resumed = FleetQwenChatProvider::with_pick_cache(cluster.clone(), bases.clone(), cache.clone())
            .with_session_id(Some("coder-alpha".into()));
        p1_resumed.begin_turn(&TurnInput::new("SYS", vec![user("turn 2")])).unwrap();
        assert_eq!(cluster.state.borrow().gets.len(), gets_before, "sticky cache avoids re-probing");
        assert_eq!(cluster.state.borrow().posts[1].0, n2);

        // Failover: when n2 goes down and is marked dead, coder-alpha moves to n3 (next most free slots: 3 > 1).
        cluster.state.borrow_mut().down.insert(n2.clone());
        cache.mark_dead(&n2);
        assert_eq!(cache.pinned_base_for_session("coder-alpha"), None);
        let mut p1_failover = FleetQwenChatProvider::with_pick_cache(cluster.clone(), bases, cache.clone())
            .with_session_id(Some("coder-alpha".into()));
        p1_failover.begin_turn(&TurnInput::new("SYS", vec![user("turn 3")])).unwrap();
        assert_eq!(cluster.state.borrow().posts[2].0, n3);
        assert_eq!(
            cluster.state.borrow().posts[2].1.get("model").and_then(Value::as_str),
            Some("qwen4-35b-a3b-q4")
        );
        assert_eq!(cache.pinned_base_for_session("coder-alpha").as_deref(), Some(n3.as_str()));
    }
}

#[cfg(test)]
#[path = "qwen_admission_tests.rs"]
mod admission_tests;
