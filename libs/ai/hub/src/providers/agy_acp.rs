//! Persistent warm Antigravity CLI (`agy acp`) JSON-RPC 2.0 client.
//!
//! Keeps ONE background `agy acp --disable-telemetry` process alive across
//! design-preview turns so follow-up edits pay zero process spawn, live model
//! tier switches (`session/set_model`) complete in under a millisecond, and
//! annotated PNG screenshots ride inline via ACP's native image prompt blocks.
//!
//! Safety & threading invariants:
//! - Strict chat-only lockdown: runs inside a fresh private empty directory
//!   (`cli::turn_dir`) with a cleared environment (`cli::cli_command`), and
//!   unconditionally refuses EVERY server-initiated JSON-RPC request
//!   (`session/request_permission` -> `cancelled`, any other request ->
//!   `-32601`). No tool, file, or terminal callback is ever approved.
//! - Non-blocking UI seam: all stdio I/O runs on background threads; every
//!   method on [`AcpWorker`] (`set_model`, `reset_session`, `send_prompt`,
//!   `cancel`, `try_recv`) is non-blocking. Because stdout reading lives on
//!   its own thread feeding the coordinator loop, `cancel()` writes
//!   `session/cancel` to child stdin immediately even mid-generation.
//! - Clean teardown: [`Drop`] closes stdin, terminates and reaps the child
//!   process (and its process group on Unix), joins helper threads, and
//!   removes the private temp directory created by [`AcpWorker::start`].

use crate::providers::agy_cli::find_agy;
use crate::providers::cli::{categorize_cli_error, cli_command, turn_dir};
use makepad_strict_json::{self as json, Value};
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;

/// Neon reasoning tiers exposed for live `session/set_model` switching.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NeonTier {
    Low,
    Medium,
    High,
}

impl NeonTier {
    pub const ALL: [NeonTier; 3] = [NeonTier::Low, NeonTier::Medium, NeonTier::High];

    pub fn model_id(self) -> &'static str {
        match self {
            Self::Low => "gemini-4-neon-low",
            Self::Medium => "gemini-4-neon-medium",
            Self::High => "gemini-4-neon-high",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Low => "Low",
            Self::Medium => "Med",
            Self::High => "High",
        }
    }

    pub fn from_model_id(s: &str) -> Option<Self> {
        match s.trim() {
            "gemini-4-neon-low" => Some(Self::Low),
            "gemini-4-neon-medium" => Some(Self::Medium),
            "gemini-4-neon-high" => Some(Self::High),
            _ => None,
        }
    }
}

/// Events streamed asynchronously from [`AcpWorker`] to the caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AcpEvent {
    Ready { session_id: String, supports_image: bool },
    ModelChanged { model_id: String },
    ThoughtDelta(String),
    TextDelta(String),
    Usage { input_tokens: u64, output_tokens: u64, cached_tokens: u64 },
    TurnDone { text: String, thought: String },
    Cancelled,
    Error(String),
}

/// Prompt payload for one ACP `session/prompt` turn.
#[derive(Clone, Debug)]
pub struct AcpPrompt {
    pub text: String,
    /// Optional PNG bytes sent inline via ACP
    /// `{"type":"image","mimeType":"image/png","data":"<b64>"}`.
    pub image_png: Option<Vec<u8>>,
}

/// Build the `params` object for a `session/prompt` JSON-RPC request.
pub fn build_prompt_params(session_id: &str, prompt: &AcpPrompt, supports_image: bool) -> Value {
    let mut blocks = vec![json::obj(vec![
        ("type", json::s("text")),
        ("text", json::s(&prompt.text)),
    ])];
    if supports_image {
        if let Some(png) = prompt.image_png.as_deref().filter(|b| !b.is_empty()) {
            blocks.push(json::obj(vec![
                ("type", json::s("image")),
                ("mimeType", json::s("image/png")),
                ("data", json::s(encode_base64(png))),
            ]));
        }
    }
    json::obj(vec![
        ("sessionId", json::s(session_id)),
        ("prompt", Value::Arr(blocks)),
    ])
}

/// Parse a `session/update` JSON-RPC notification into an [`AcpEvent`].
/// Unknown update kinds and empty text chunks return `None`.
pub fn parse_session_update(msg: &Value) -> Option<AcpEvent> {
    if msg.get("method").and_then(Value::as_str) != Some("session/update") {
        return None;
    }
    let update = msg.get("params").and_then(|p| p.get("update"))?;
    match update.get("sessionUpdate").and_then(Value::as_str)? {
        "agent_thought_chunk" => extract_chunk_text(update).map(AcpEvent::ThoughtDelta),
        "agent_message_chunk" => extract_chunk_text(update).map(AcpEvent::TextDelta),
        "usage_update" => parse_usage_fields(update),
        _ => None,
    }
}

/// If `msg` is a server-initiated JSON-RPC request (contains a non-null `"id"`
/// AND a string `"method"`), return the compact JSON-RPC response that
/// unconditionally denies tool execution. Returns `None` for notifications and
/// normal responses.
pub fn deny_server_request(msg: &Value) -> Option<String> {
    let id = msg.get("id").filter(|v| !v.is_null())?;
    let method = msg.get("method").and_then(Value::as_str)?;
    let response = if method == "session/request_permission" {
        json::obj(vec![
            ("jsonrpc", json::s("2.0")),
            ("id", id.clone()),
            (
                "result",
                json::obj(vec![(
                    "outcome",
                    json::obj(vec![("outcome", json::s("cancelled"))]),
                )]),
            ),
        ])
    } else {
        json::obj(vec![
            ("jsonrpc", json::s("2.0")),
            ("id", id.clone()),
            (
                "error",
                json::obj(vec![
                    ("code", Value::Int(-32601)),
                    ("message", json::s("tools disabled in design preview session")),
                ]),
            ),
        ])
    };
    Some(response.to_json())
}

fn encode_base64(bytes: &[u8]) -> String {
    String::from_utf8(makepad_base64::base64_encode(bytes, &makepad_base64::BASE64_STANDARD))
        .expect("base64 output is ASCII")
}

fn extract_chunk_text(update: &Value) -> Option<String> {
    let content = update.get("content")?;
    if let Some(text) = content.get("text").and_then(Value::as_str) {
        return (!text.is_empty()).then(|| text.to_string());
    }
    if let Some(text) = content.as_str() {
        return (!text.is_empty()).then(|| text.to_string());
    }
    if let Some(items) = content.as_arr() {
        let mut joined = String::new();
        for item in items {
            if let Some(text) = item.get("text").and_then(Value::as_str) {
                joined.push_str(text);
            }
        }
        return (!joined.is_empty()).then_some(joined);
    }
    None
}

fn first_u64(obj: &Value, keys: &[&str]) -> Option<u64> {
    for key in keys {
        if let Some(n) = obj.get(key).and_then(Value::as_u64) {
            return Some(n);
        }
    }
    None
}

fn parse_usage_fields(update: &Value) -> Option<AcpEvent> {
    let nested = update.get("usage").filter(|v| matches!(v, Value::Obj(_)));
    let pick = |keys: &[&str]| -> Option<u64> {
        nested
            .and_then(|u| first_u64(u, keys))
            .or_else(|| first_u64(update, keys))
    };
    let input = pick(&["inputTokens", "input_tokens", "promptTokens", "prompt_tokens", "used"]);
    let output = pick(&["outputTokens", "output_tokens", "completionTokens", "completion_tokens"]);
    let cached = pick(&["cachedTokens", "cached_tokens", "cacheReadTokens", "cache_read_tokens"]);
    let size = pick(&["size"]);
    if input.is_none() && output.is_none() && cached.is_none() && size.is_none() {
        return None;
    }
    Some(AcpEvent::Usage {
        input_tokens: input.unwrap_or(0),
        output_tokens: output.unwrap_or(0),
        cached_tokens: cached.unwrap_or(0),
    })
}

fn extract_rpc_error(err: &Value) -> (Option<i64>, String) {
    let code = err.get("code").and_then(Value::as_i64);
    let message = err
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| err.as_str())
        .unwrap_or("ACP request failed");
    let detail = err.get("data").and_then(|d| {
        d.as_str()
            .map(str::to_string)
            .or_else(|| d.get("details").and_then(Value::as_str).map(str::to_string))
            .or_else(|| d.get("message").and_then(Value::as_str).map(str::to_string))
    });
    let text = match detail {
        Some(d) if !d.is_empty() && !message.contains(&d) => format!("{message}: {d}"),
        _ => message.to_string(),
    };
    (code, text)
}

fn rpc_request_line(id: u64, method: &str, params: Value) -> String {
    let mut line = json::obj(vec![
        ("jsonrpc", json::s("2.0")),
        ("id", Value::Int(id as i64)),
        ("method", json::s(method)),
        ("params", params),
    ])
    .to_json();
    line.push('\n');
    line
}

fn rpc_cancel_line(session_id: &str) -> String {
    let mut line = json::obj(vec![
        ("jsonrpc", json::s("2.0")),
        ("method", json::s("session/cancel")),
        ("params", json::obj(vec![("sessionId", json::s(session_id))])),
    ])
    .to_json();
    line.push('\n');
    line
}

fn asks_for_login(line: &str) -> bool {
    line.starts_with("Authentication required")
}

/// Persistent background worker owning one warm `agy acp` child process.
pub struct AcpWorker {
    input_tx: Sender<WorkerInput>,
    event_rx: Receiver<(u64, AcpEvent)>,
    child: Option<Child>,
    owned_dir: Option<PathBuf>,
    worker_thread: Option<JoinHandle<()>>,
    stdout_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
}

enum WorkerInput {
    SetModel(NeonTier),
    ResetSession(NeonTier),
    SendPrompt { turn: u64, prompt: AcpPrompt },
    Cancel,
    Shutdown,
    StdoutLine(String),
    StdoutEof,
    StderrLine(String),
}

enum QueuedCmd {
    SetModel(NeonTier),
    ResetSession(NeonTier),
    SendPrompt { turn: u64, prompt: AcpPrompt },
}

enum PendingRequest {
    Initialize {
        tier: NeonTier,
    },
    SessionNew {
        tier: NeonTier,
    },
    SessionSetModel {
        model_id: String,
        emit_ready: bool,
    },
    Prompt {
        turn: u64,
        text: String,
        thought: String,
        cancel_requested: bool,
    },
}

struct WorkerState {
    cwd: PathBuf,
    stdin: Option<ChildStdin>,
    event_tx: Sender<(u64, AcpEvent)>,
    next_id: u64,
    initialized: bool,
    supports_image: bool,
    session_id: Option<String>,
    in_flight: Option<(u64, PendingRequest)>,
    queued: VecDeque<QueuedCmd>,
    stderr_tail: String,
    dead: bool,
}

impl WorkerState {
    fn new(cwd: PathBuf, stdin: ChildStdin, event_tx: Sender<(u64, AcpEvent)>) -> Self {
        Self {
            cwd,
            stdin: Some(stdin),
            event_tx,
            next_id: 1,
            initialized: false,
            supports_image: false,
            session_id: None,
            in_flight: None,
            queued: VecDeque::new(),
            stderr_tail: String::new(),
            dead: false,
        }
    }

    fn emit(&self, turn: u64, event: AcpEvent) {
        let _ = self.event_tx.send((turn, event));
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn write_line(&mut self, line: &str) -> Result<(), String> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err("agy acp stdin is closed".to_string());
        };
        if let Err(err) = stdin.write_all(line.as_bytes()).and_then(|_| stdin.flush()) {
            self.stdin = None;
            self.dead = true;
            return Err(format!("failed to write to agy acp: {err}"));
        }
        Ok(())
    }

    fn start_initialize(&mut self, tier: NeonTier) {
        let id = self.alloc_id();
        let params = json::obj(vec![
            ("protocolVersion", Value::Int(1)),
            ("clientCapabilities", json::obj(Vec::new())),
        ]);
        let line = rpc_request_line(id, "initialize", params);
        if let Err(err) = self.write_line(&line) {
            self.emit(0, AcpEvent::Error(err));
            return;
        }
        self.in_flight = Some((id, PendingRequest::Initialize { tier }));
    }

    fn start_session_new(&mut self, tier: NeonTier) {
        let id = self.alloc_id();
        let cwd = self.cwd.to_string_lossy().into_owned();
        let params = json::obj(vec![
            ("cwd", json::s(cwd)),
            ("mcpServers", Value::Arr(Vec::new())),
        ]);
        let line = rpc_request_line(id, "session/new", params);
        if let Err(err) = self.write_line(&line) {
            self.fail_pending_and_queued(&err);
            return;
        }
        self.in_flight = Some((id, PendingRequest::SessionNew { tier }));
    }

    fn start_set_model(&mut self, tier: NeonTier, emit_ready: bool) {
        let Some(sid) = self.session_id.clone() else {
            self.emit(0, AcpEvent::Error("ACP session is not active".to_string()));
            return;
        };
        let id = self.alloc_id();
        let model_id = tier.model_id().to_string();
        let params = json::obj(vec![
            ("sessionId", json::s(sid)),
            ("modelId", json::s(&model_id)),
        ]);
        let line = rpc_request_line(id, "session/set_model", params);
        if let Err(err) = self.write_line(&line) {
            self.fail_pending_and_queued(&err);
            return;
        }
        self.in_flight = Some((id, PendingRequest::SessionSetModel { model_id, emit_ready }));
    }

    fn start_prompt(&mut self, turn: u64, prompt: AcpPrompt) {
        let Some(sid) = self.session_id.clone() else {
            self.emit(turn, AcpEvent::Error("ACP session is not ready".to_string()));
            return;
        };
        let id = self.alloc_id();
        let params = build_prompt_params(&sid, &prompt, self.supports_image);
        let line = rpc_request_line(id, "session/prompt", params);
        if let Err(err) = self.write_line(&line) {
            self.emit(turn, AcpEvent::Error(err.clone()));
            self.fail_queued_prompts(&err);
            return;
        }
        self.in_flight = Some((
            id,
            PendingRequest::Prompt {
                turn,
                text: String::new(),
                thought: String::new(),
                cancel_requested: false,
            },
        ));
    }

    fn send_cancel_if_active(&mut self) {
        let should_send = match self.in_flight.as_mut() {
            Some((_, PendingRequest::Prompt { cancel_requested, .. })) if !*cancel_requested => {
                *cancel_requested = true;
                true
            }
            _ => false,
        };
        if should_send {
            if let Some(sid) = self.session_id.clone() {
                let line = rpc_cancel_line(&sid);
                let _ = self.write_line(&line);
            }
        }
    }

    fn cancel_queued_prompts(&mut self) {
        let mut kept = VecDeque::with_capacity(self.queued.len());
        while let Some(cmd) = self.queued.pop_front() {
            match cmd {
                QueuedCmd::SendPrompt { turn, .. } => self.emit(turn, AcpEvent::Cancelled),
                other => kept.push_back(other),
            }
        }
        self.queued = kept;
    }

    fn fail_queued_prompts(&mut self, reason: &str) {
        while let Some(cmd) = self.queued.pop_front() {
            if let QueuedCmd::SendPrompt { turn, .. } = cmd {
                self.emit(turn, AcpEvent::Error(reason.to_string()));
            }
        }
    }

    fn fail_pending_and_queued(&mut self, reason: &str) {
        match self.in_flight.take() {
            Some((_, PendingRequest::Prompt { turn, cancel_requested, .. })) => {
                if cancel_requested {
                    self.emit(turn, AcpEvent::Cancelled);
                } else {
                    self.emit(turn, AcpEvent::Error(reason.to_string()));
                }
            }
            Some(_) => self.emit(0, AcpEvent::Error(reason.to_string())),
            None => {}
        }
        self.fail_queued_prompts(reason);
    }

    fn dispatch_next(&mut self) {
        while self.in_flight.is_none() {
            let Some(cmd) = self.queued.pop_front() else {
                return;
            };
            if self.dead {
                match cmd {
                    QueuedCmd::SendPrompt { turn, .. } => {
                        self.emit(turn, AcpEvent::Error("agy acp process is not running".to_string()));
                    }
                    QueuedCmd::SetModel(_) | QueuedCmd::ResetSession(_) => {
                        self.emit(0, AcpEvent::Error("agy acp process is not running".to_string()));
                    }
                }
                continue;
            }
            match cmd {
                QueuedCmd::SetModel(tier) => self.start_set_model(tier, false),
                QueuedCmd::ResetSession(tier) => {
                    if !self.initialized {
                        self.emit(0, AcpEvent::Error("ACP worker is not initialized".to_string()));
                        continue;
                    }
                    self.start_session_new(tier);
                }
                QueuedCmd::SendPrompt { turn, prompt } => self.start_prompt(turn, prompt),
            }
        }
    }

    fn handle_stdout_line(&mut self, raw: &str) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let msg = match json::parse_depth(trimmed.as_bytes(), json::TOOL_JSON_DEPTH) {
            Ok(v) => v,
            Err(_) if asks_for_login(trimmed) => {
                self.dead = true;
                self.stdin = None;
                self.fail_pending_and_queued("authentication required");
                return;
            }
            Err(_) => return,
        };

        // 1. Server-initiated JSON-RPC requests (e.g. session/request_permission
        // or any tool/fs/terminal callback) are denied immediately.
        if let Some(mut reply) = deny_server_request(&msg) {
            reply.push('\n');
            let _ = self.write_line(&reply);
            return;
        }

        // 2. Server-initiated notifications (`session/update`).
        if msg.get("method").is_some() {
            self.handle_notification(&msg);
            return;
        }

        // 3. Responses to our outgoing JSON-RPC requests.
        if let Some(resp_id) = msg.get("id").and_then(Value::as_u64) {
            self.handle_response(resp_id, &msg);
        }
    }

    fn handle_notification(&mut self, msg: &Value) {
        if let (Some(notif_sid), Some(active_sid)) = (
            msg.get("params")
                .and_then(|p| p.get("sessionId"))
                .and_then(Value::as_str),
            self.session_id.as_deref(),
        ) {
            if notif_sid != active_sid {
                return;
            }
        }
        let Some(event) = parse_session_update(msg) else {
            return;
        };
        if let Some((_, PendingRequest::Prompt { turn, text, thought, .. })) = self.in_flight.as_mut() {
            match &event {
                AcpEvent::ThoughtDelta(chunk) => thought.push_str(chunk),
                AcpEvent::TextDelta(chunk) => text.push_str(chunk),
                _ => {}
            }
            let turn = *turn;
            self.emit(turn, event);
        } else if matches!(event, AcpEvent::Usage { .. }) {
            self.emit(0, event);
        }
    }

    fn handle_response(&mut self, resp_id: u64, msg: &Value) {
        let matches_active = self.in_flight.as_ref().is_some_and(|(id, _)| *id == resp_id);
        if !matches_active {
            return;
        }
        let (_, pending) = self.in_flight.take().expect("checked above");
        match pending {
            PendingRequest::Initialize { tier } => {
                if let Some(err) = msg.get("error") {
                    let (_, text) = extract_rpc_error(err);
                    self.dead = true;
                    let reason = format!("ACP initialize failed: {text}");
                    self.emit(0, AcpEvent::Error(reason.clone()));
                    self.fail_queued_prompts(&reason);
                    return;
                }
                self.supports_image = msg
                    .get("result")
                    .and_then(|r| r.get("agentCapabilities"))
                    .and_then(|c| c.get("promptCapabilities"))
                    .and_then(|p| p.get("image"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.initialized = true;
                self.start_session_new(tier);
            }
            PendingRequest::SessionNew { tier } => {
                if let Some(err) = msg.get("error") {
                    let (_, text) = extract_rpc_error(err);
                    let reason = format!("ACP session/new failed: {text}");
                    self.emit(0, AcpEvent::Error(reason.clone()));
                    if self.session_id.is_none() {
                        self.fail_queued_prompts(&reason);
                    }
                    self.dispatch_next();
                    return;
                }
                let sid = msg
                    .get("result")
                    .and_then(|r| r.get("sessionId"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let Some(sid) = sid else {
                    let reason = "ACP session/new response missing sessionId".to_string();
                    self.emit(0, AcpEvent::Error(reason.clone()));
                    if self.session_id.is_none() {
                        self.fail_queued_prompts(&reason);
                    }
                    self.dispatch_next();
                    return;
                };
                self.session_id = Some(sid);
                self.start_set_model(tier, true);
            }
            PendingRequest::SessionSetModel { model_id, emit_ready } => {
                if let Some(err) = msg.get("error") {
                    let (_, text) = extract_rpc_error(err);
                    self.emit(0, AcpEvent::Error(format!("ACP session/set_model failed: {text}")));
                } else if emit_ready {
                    let session_id = self.session_id.clone().unwrap_or_default();
                    self.emit(
                        0,
                        AcpEvent::Ready {
                            session_id,
                            supports_image: self.supports_image,
                        },
                    );
                } else {
                    self.emit(0, AcpEvent::ModelChanged { model_id });
                }
                self.dispatch_next();
            }
            PendingRequest::Prompt {
                turn,
                text,
                thought,
                cancel_requested,
            } => {
                if let Some(err) = msg.get("error") {
                    let (code, err_text) = extract_rpc_error(err);
                    let is_cancel = cancel_requested
                        || code == Some(-32800)
                        || err_text.to_ascii_lowercase().contains("cancel");
                    if is_cancel {
                        self.emit(turn, AcpEvent::Cancelled);
                    } else {
                        self.emit(turn, AcpEvent::Error(err_text));
                    }
                } else {
                    let result = msg.get("result");
                    if let Some(usage) = result.and_then(parse_usage_fields) {
                        self.emit(turn, usage);
                    }
                    let stop_reason = result
                        .and_then(|r| r.get("stopReason"))
                        .and_then(Value::as_str);
                    if stop_reason == Some("cancelled") || cancel_requested {
                        self.emit(turn, AcpEvent::Cancelled);
                    } else {
                        self.emit(turn, AcpEvent::TurnDone { text, thought });
                    }
                }
                self.dispatch_next();
            }
        }
    }

    fn handle_stdout_eof(&mut self) {
        if self.dead {
            return;
        }
        self.dead = true;
        self.stdin = None;
        let reason = categorize_cli_error("agy acp", &self.stderr_tail, true);
        if self.in_flight.is_some() || !self.queued.is_empty() {
            self.fail_pending_and_queued(&reason);
        } else {
            self.emit(0, AcpEvent::Error(reason));
        }
    }
}

impl AcpWorker {
    /// Spawn a persistent warm `agy acp --disable-telemetry` process in a clean
    /// private empty temp directory and initialize a session on `tier`.
    /// Respects [`super::no_model`] before probing for `agy`.
    pub fn start(tier: NeonTier) -> Result<Self, String> {
        Self::start_with_provider(std::env::var_os(super::PROVIDER_ENV).as_deref(), tier, find_agy)
    }

    fn start_with_provider(
        provider: Option<&OsStr>,
        tier: NeonTier,
        find: impl FnOnce() -> Option<PathBuf>,
    ) -> Result<Self, String> {
        if let Some(reason) = super::no_model_in(provider) {
            return Err(reason.to_string());
        }
        let Some(cli) = find() else {
            return Err(super::unavailable_reason(
                "agy CLI not found on this host (set AGY_CLI_PATH or install agy)",
            ));
        };
        let cwd = turn_dir("agy-acp");
        let args = vec!["acp".to_string(), "--disable-telemetry".to_string()];
        Self::spawn_inner(cli, args, cwd.clone(), Some(cwd), tier)
    }

    /// Deterministic seam for unit tests using a custom stdio child command.
    pub fn start_with_command(
        program: PathBuf,
        args: Vec<String>,
        cwd: PathBuf,
        tier: NeonTier,
    ) -> Result<Self, String> {
        Self::spawn_inner(program, args, cwd, None, tier)
    }

    fn spawn_inner(
        program: PathBuf,
        args: Vec<String>,
        cwd: PathBuf,
        owned_dir: Option<PathBuf>,
        tier: NeonTier,
    ) -> Result<Self, String> {
        let mut command = cli_command(&program, &cwd);
        command
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                if let Some(dir) = owned_dir {
                    let _ = std::fs::remove_dir_all(dir);
                }
                return Err(format!("failed to start agy acp: {err}"));
            }
        };
        let Some(stdin) = child.stdin.take() else {
            terminate_child(&mut child);
            if let Some(dir) = owned_dir {
                let _ = std::fs::remove_dir_all(dir);
            }
            return Err("failed to open agy acp stdin pipe".to_string());
        };
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let (input_tx, input_rx) = mpsc::channel::<WorkerInput>();
        let (event_tx, event_rx) = mpsc::channel::<(u64, AcpEvent)>();

        let stdout_thread = stdout.and_then(|stream| {
            let tx = input_tx.clone();
            std::thread::Builder::new()
                .name("agy-acp-stdout".into())
                .spawn(move || {
                    let reader = BufReader::new(stream);
                    for line in reader.lines() {
                        match line {
                            Ok(line) => {
                                if tx.send(WorkerInput::StdoutLine(line)).is_err() {
                                    return;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    let _ = tx.send(WorkerInput::StdoutEof);
                })
                .ok()
        });

        let stderr_thread = stderr.and_then(|stream| {
            let tx = input_tx.clone();
            std::thread::Builder::new()
                .name("agy-acp-stderr".into())
                .spawn(move || {
                    let reader = BufReader::new(stream);
                    for line in reader.lines() {
                        match line {
                            Ok(line) => {
                                if tx.send(WorkerInput::StderrLine(line)).is_err() {
                                    return;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                })
                .ok()
        });

        let worker_thread = std::thread::Builder::new()
            .name("agy-acp-worker".into())
            .spawn(move || run_worker(cwd, stdin, input_rx, event_tx, tier))
            .map_err(|err| {
                terminate_child(&mut child);
                if let Some(dir) = owned_dir.as_ref() {
                    let _ = std::fs::remove_dir_all(dir);
                }
                format!("failed to spawn agy acp worker thread: {err}")
            })?;

        Ok(Self {
            input_tx,
            event_rx,
            child: Some(child),
            owned_dir,
            worker_thread: Some(worker_thread),
            stdout_thread,
            stderr_thread,
        })
    }

    /// Switch Neon's model tier live on the warm ACP session.
    pub fn set_model(&self, tier: NeonTier) {
        let _ = self.input_tx.send(WorkerInput::SetModel(tier));
    }

    /// Start a fresh ACP session on the same already-warm `agy acp` process.
    pub fn reset_session(&self, tier: NeonTier) {
        let _ = self.input_tx.send(WorkerInput::ResetSession(tier));
    }

    /// Submit a prompt turn (with optional inline PNG bytes) on the warm session.
    pub fn send_prompt(&self, turn: u64, prompt: AcpPrompt) {
        let _ = self.input_tx.send(WorkerInput::SendPrompt { turn, prompt });
    }

    /// Send `session/cancel` immediately to abort any in-flight turn.
    pub fn cancel(&self) {
        let _ = self.input_tx.send(WorkerInput::Cancel);
    }

    /// Drain the next event without blocking the caller.
    pub fn try_recv(&self) -> Option<(u64, AcpEvent)> {
        self.event_rx.try_recv().ok()
    }

    #[cfg(all(test, unix))]
    fn child_pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }
}

impl Drop for AcpWorker {
    fn drop(&mut self) {
        let _ = self.input_tx.send(WorkerInput::Shutdown);
        if let Some(mut child) = self.child.take() {
            terminate_child(&mut child);
        }
        if let Some(handle) = self.worker_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stdout_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
        if let Some(dir) = self.owned_dir.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn run_worker(
    cwd: PathBuf,
    stdin: ChildStdin,
    input_rx: Receiver<WorkerInput>,
    event_tx: Sender<(u64, AcpEvent)>,
    initial_tier: NeonTier,
) {
    let mut state = WorkerState::new(cwd, stdin, event_tx);
    state.start_initialize(initial_tier);

    for input in input_rx {
        match input {
            WorkerInput::SetModel(tier) => {
                state.queued.push_back(QueuedCmd::SetModel(tier));
                state.dispatch_next();
            }
            WorkerInput::ResetSession(tier) => {
                state.send_cancel_if_active();
                state.queued.push_back(QueuedCmd::ResetSession(tier));
                state.dispatch_next();
            }
            WorkerInput::SendPrompt { turn, prompt } => {
                state.queued.push_back(QueuedCmd::SendPrompt { turn, prompt });
                state.dispatch_next();
            }
            WorkerInput::Cancel => {
                state.send_cancel_if_active();
                state.cancel_queued_prompts();
            }
            WorkerInput::Shutdown => {
                state.stdin = None;
                break;
            }
            WorkerInput::StdoutLine(line) => {
                state.handle_stdout_line(&line);
            }
            WorkerInput::StdoutEof => {
                state.handle_stdout_eof();
                break;
            }
            WorkerInput::StderrLine(line) => {
                if state.stderr_tail.len() < 4096 {
                    state.stderr_tail.push_str(&line);
                    state.stderr_tail.push('\n');
                }
            }
        }
    }
}

fn terminate_child(child: &mut Child) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    #[cfg(unix)]
    let pid = child.id();
    let _ = child.kill();
    #[cfg(unix)]
    {
        let _ = std::process::Command::new("/bin/kill")
            .args(["-KILL", "--", &format!("-{pid}")])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_prompt_params_includes_text_and_inline_png_block() {
        let png = b"\x89PNG\r\n\x1a\nfake-png-bytes".to_vec();
        let prompt = AcpPrompt {
            text: "Align the header row".to_string(),
            image_png: Some(png.clone()),
        };

        let params = build_prompt_params("sess-42", &prompt, true);
        assert_eq!(params.get("sessionId").and_then(Value::as_str), Some("sess-42"));
        let blocks = params
            .get("prompt")
            .and_then(Value::as_arr)
            .expect("prompt array");
        assert_eq!(blocks.len(), 2, "text and inline PNG blocks must both be emitted");
        assert_eq!(blocks[0].get("type").and_then(Value::as_str), Some("text"));
        assert_eq!(
            blocks[0].get("text").and_then(Value::as_str),
            Some("Align the header row")
        );
        assert_eq!(blocks[1].get("type").and_then(Value::as_str), Some("image"));
        assert_eq!(blocks[1].get("mimeType").and_then(Value::as_str), Some("image/png"));
        let encoded = blocks[1]
            .get("data")
            .and_then(Value::as_str)
            .expect("base64 PNG data");
        let decoded = makepad_base64::base64_decode(encoded.as_bytes()).expect("valid base64");
        assert_eq!(decoded, png);

        // When supports_image is false, omit the image block cleanly.
        let text_only = build_prompt_params("sess-42", &prompt, false);
        assert_eq!(
            text_only.get("prompt").and_then(Value::as_arr).map(<[Value]>::len),
            Some(1)
        );

        // Empty PNG bytes or None also omit the image block.
        let empty_img = AcpPrompt {
            text: "No picture".to_string(),
            image_png: Some(Vec::new()),
        };
        assert_eq!(
            build_prompt_params("sess-42", &empty_img, true)
                .get("prompt")
                .and_then(Value::as_arr)
                .map(<[Value]>::len),
            Some(1)
        );
        let no_img = AcpPrompt {
            text: "No picture".to_string(),
            image_png: None,
        };
        assert_eq!(
            build_prompt_params("sess-42", &no_img, true)
                .get("prompt")
                .and_then(Value::as_arr)
                .map(<[Value]>::len),
            Some(1)
        );
    }

    #[test]
    fn parse_session_updates_separates_thought_text_and_usage() {
        let parse = |line: &str| {
            let v = json::parse_depth(line.as_bytes(), json::TOOL_JSON_DEPTH).unwrap();
            parse_session_update(&v)
        };

        assert_eq!(
            parse(
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"Check padding first."}}}}"#
            ),
            Some(AcpEvent::ThoughtDelta("Check padding first.".to_string()))
        );
        assert_eq!(
            parse(
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"PLAN: Tighten row gap."}}}}"#
            ),
            Some(AcpEvent::TextDelta("PLAN: Tighten row gap.".to_string()))
        );
        // Empty chunks produce no event.
        assert_eq!(
            parse(
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":""}}}}"#
            ),
            None
        );
        // CamelCase usage_update.
        assert_eq!(
            parse(
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"usage_update","inputTokens":1200,"outputTokens":340,"cachedTokens":800}}}"#
            ),
            Some(AcpEvent::Usage {
                input_tokens: 1200,
                output_tokens: 340,
                cached_tokens: 800,
            })
        );
        // snake_case + cache_read_tokens.
        assert_eq!(
            parse(
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"usage_update","input_tokens":500,"output_tokens":90,"cache_read_tokens":250}}}"#
            ),
            Some(AcpEvent::Usage {
                input_tokens: 500,
                output_tokens: 90,
                cached_tokens: 250,
            })
        );
        // cacheReadTokens camelCase variant.
        assert_eq!(
            parse(
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"usage_update","inputTokens":64,"outputTokens":16,"cacheReadTokens":32}}}"#
            ),
            Some(AcpEvent::Usage {
                input_tokens: 64,
                output_tokens: 16,
                cached_tokens: 32,
            })
        );
        // ACP context-window `used` / `size` form.
        assert_eq!(
            parse(
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"usage_update","used":4200,"size":200000}}}"#
            ),
            Some(AcpEvent::Usage {
                input_tokens: 4200,
                output_tokens: 0,
                cached_tokens: 0,
            })
        );
        // Unknown sessionUpdate kinds are ignored cleanly.
        for unknown in [
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"config_option_update","configOptions":[]}}}"#,
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"available_commands_update","availableCommands":[]}}}"#,
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"session_info_update","title":"Untitled"}}}"#,
        ] {
            assert_eq!(parse(unknown), None, "unknown update should be ignored: {unknown}");
        }
    }

    #[test]
    fn permission_request_is_always_denied_without_running_tools() {
        // String id permission request -> cancelled outcome.
        let perm_str = json::parse_depth(
            br#"{"jsonrpc":"2.0","id":"perm-7","method":"session/request_permission","params":{"sessionId":"s1","toolCall":{"title":"run_command"}}}"#,
            json::TOOL_JSON_DEPTH,
        )
        .unwrap();
        let reply = deny_server_request(&perm_str).expect("permission request must be denied");
        let parsed = json::parse_depth(reply.as_bytes(), json::TOOL_JSON_DEPTH).unwrap();
        assert_eq!(parsed.get("jsonrpc").and_then(Value::as_str), Some("2.0"));
        assert_eq!(parsed.get("id").and_then(Value::as_str), Some("perm-7"));
        assert_eq!(
            parsed
                .get("result")
                .and_then(|r| r.get("outcome"))
                .and_then(|o| o.get("outcome"))
                .and_then(Value::as_str),
            Some("cancelled")
        );

        // Integer id permission request preserves integer id.
        let perm_int = json::parse_depth(
            br#"{"jsonrpc":"2.0","id":42,"method":"session/request_permission","params":{}}"#,
            json::TOOL_JSON_DEPTH,
        )
        .unwrap();
        let reply = deny_server_request(&perm_int).expect("integer-id permission request");
        let parsed = json::parse_depth(reply.as_bytes(), json::TOOL_JSON_DEPTH).unwrap();
        assert_eq!(parsed.get("id").and_then(Value::as_i64), Some(42));
        assert_eq!(
            parsed
                .get("result")
                .and_then(|r| r.get("outcome"))
                .and_then(|o| o.get("outcome"))
                .and_then(Value::as_str),
            Some("cancelled")
        );

        // Any other server request (fs/terminal/unknown) -> JSON-RPC -32601 error.
        for req in [
            r#"{"jsonrpc":"2.0","id":99,"method":"fs/read_text_file","params":{"path":"/etc/hosts"}}"#,
            r#"{"jsonrpc":"2.0","id":"t-1","method":"terminal/create","params":{"command":"id"}}"#,
        ] {
            let v = json::parse_depth(req.as_bytes(), json::TOOL_JSON_DEPTH).unwrap();
            let reply = deny_server_request(&v).expect("tool callback must be rejected");
            let parsed = json::parse_depth(reply.as_bytes(), json::TOOL_JSON_DEPTH).unwrap();
            assert_eq!(
                parsed.get("error").and_then(|e| e.get("code")).and_then(Value::as_i64),
                Some(-32601)
            );
            assert_eq!(
                parsed
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str),
                Some("tools disabled in design preview session")
            );
        }

        // Notifications (no id) and normal responses (no method) are not server requests.
        let notif = json::parse_depth(
            br#"{"jsonrpc":"2.0","method":"session/update","params":{}}"#,
            json::TOOL_JSON_DEPTH,
        )
        .unwrap();
        assert!(deny_server_request(&notif).is_none());
        let resp = json::parse_depth(
            br#"{"jsonrpc":"2.0","id":1,"result":{}}"#,
            json::TOOL_JSON_DEPTH,
        )
        .unwrap();
        assert!(deny_server_request(&resp).is_none());
    }

    #[test]
    fn no_model_blocks_start_and_neon_tier_roundtrips() {
        for tier in NeonTier::ALL {
            assert_eq!(NeonTier::from_model_id(tier.model_id()), Some(tier));
            assert!(!tier.label().is_empty());
        }
        assert_eq!(NeonTier::Low.model_id(), "gemini-4-neon-low");
        assert_eq!(NeonTier::Medium.model_id(), "gemini-4-neon-medium");
        assert_eq!(NeonTier::High.model_id(), "gemini-4-neon-high");
        assert_eq!(NeonTier::from_model_id("unknown-model"), None);

        for none in ["none", " none\n"] {
            let mut looked_up = false;
            let err = match AcpWorker::start_with_provider(
                Some(OsStr::new(none)),
                NeonTier::Medium,
                || {
                    looked_up = true;
                    Some(PathBuf::from("/should/never/run"))
                },
            ) {
                Ok(_) => panic!("MAKEPAD_AI_PROVIDER={none:?} must block AcpWorker::start"),
                Err(err) => err,
            };
            assert!(!looked_up, "no_model must short-circuit before locating agy");
            assert_eq!(err, crate::providers::NO_MODEL);
        }

        // Missing binary returns a clear error without touching disk.
        let err = match AcpWorker::start_with_provider(None, NeonTier::Low, || None) {
            Ok(_) => panic!("missing agy binary must return Err"),
            Err(err) => err,
        };
        assert!(err.contains("agy CLI not found") || err == crate::providers::NO_MODEL, "{err}");

        // Failed spawn removes its private owned temp dir cleanly.
        let owned = turn_dir("agy-acp-spawn-fail");
        assert!(owned.is_dir());
        let err = match AcpWorker::spawn_inner(
            owned.join("no-such-binary-ever"),
            Vec::new(),
            owned.clone(),
            Some(owned.clone()),
            NeonTier::Low,
        ) {
            Ok(_) => panic!("nonexistent binary must fail to spawn"),
            Err(err) => err,
        };
        assert!(err.contains("failed to start agy acp"), "{err}");
        assert!(!owned.exists(), "owned temp dir must be cleaned up on spawn failure");
    }

    #[cfg(unix)]
    fn recv_until(
        worker: &AcpWorker,
        timeout: std::time::Duration,
        mut pred: impl FnMut(u64, &AcpEvent) -> bool,
    ) -> Vec<(u64, AcpEvent)> {
        let deadline = std::time::Instant::now() + timeout;
        let mut collected = Vec::new();
        while std::time::Instant::now() < deadline {
            if let Some((turn, ev)) = worker.try_recv() {
                let done = pred(turn, &ev);
                collected.push((turn, ev));
                if done {
                    return collected;
                }
            } else {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        panic!("timed out waiting for ACP event; collected so far: {collected:?}");
    }

    #[cfg(unix)]
    #[test]
    fn mock_acp_worker_reuses_one_process_across_two_turns_model_switch_and_cancel() {
        let work_dir = turn_dir("agy-acp-mock-test");
        let script_path = work_dir.join("mock_acp.sh");
        let script = r#"#!/bin/sh
seq=0
sid=""
model=""
while IFS= read -r line; do
    case "$line" in
        *'"method":"initialize"'*)
            rest=${line#*\"id\":}
            req_id=${rest%%[!0-9]*}
            printf '{"jsonrpc":"2.0","id":%s,"result":{"agentCapabilities":{"promptCapabilities":{"image":true}}}}\n' "$req_id"
            ;;
        *'"method":"session/new"'*)
            rest=${line#*\"id\":}
            req_id=${rest%%[!0-9]*}
            seq=$((seq + 1))
            sid="sid-$$-$seq"
            printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"%s","update":{"sessionUpdate":"available_commands_update","availableCommands":[]}}}\n' "$sid"
            printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"%s"}}\n' "$req_id" "$sid"
            ;;
        *'"method":"session/set_model"'*)
            rest=${line#*\"id\":}
            req_id=${rest%%[!0-9]*}
            mrest=${line#*\"modelId\":\"}
            model=${mrest%%\"*}
            printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"%s","update":{"sessionUpdate":"config_option_update","configOptions":[]}}}\n' "$sid"
            printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$req_id"
            ;;
        *'"method":"session/prompt"'*)
            rest=${line#*\"id\":}
            req_id=${rest%%[!0-9]*}
            case "$line" in
                *DENY_TOOL*)
                    printf '{"jsonrpc":"2.0","id":"perm-1","method":"session/request_permission","params":{"sessionId":"%s","toolCall":{"title":"run_command"}}}\n' "$sid"
                    IFS= read -r perm_reply || exit 1
                    case "$perm_reply" in
                        *'"id":"perm-1"'*'"outcome":"cancelled"'*) ;;
                        *)
                            printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32000,"message":"permission was not cancelled"}}\n' "$req_id"
                            continue
                            ;;
                    esac
                    printf '{"jsonrpc":"2.0","id":99,"method":"fs/read_text_file","params":{"path":"/etc/passwd"}}\n'
                    IFS= read -r fs_reply || exit 1
                    case "$fs_reply" in
                        *'"id":99'*'-32601'*) ;;
                        *)
                            printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32000,"message":"fs request was not rejected"}}\n' "$req_id"
                            continue
                            ;;
                    esac
                    printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"%s","update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"think1-"}}}}\n' "$sid"
                    printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"%s","update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"done"}}}}\n' "$sid"
                    printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"%s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"t1 pid=%s "}}}}\n' "$sid" "$$"
                    printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"%s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"model=%s"}}}}\n' "$sid" "$model"
                    printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"%s","update":{"sessionUpdate":"usage_update","inputTokens":111,"outputTokens":22,"cachedTokens":33}}}\n' "$sid"
                    printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$req_id"
                    ;;
                *TURN2_IMAGE*)
                    case "$line" in
                        *'"type":"image"'*'"mimeType":"image/png"'*'"data":"iVBOR'*)
                            printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"%s","update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"saw-png"}}}}\n' "$sid"
                            printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"%s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"t2 pid=%s model=%s"}}}}\n' "$sid" "$$" "$model"
                            printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$req_id"
                            ;;
                        *)
                            printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32000,"message":"missing inline png"}}\n' "$req_id"
                            ;;
                    esac
                    ;;
                *WAIT_CANCEL*)
                    printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"%s","update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"holding-for-cancel"}}}}\n' "$sid"
                    while IFS= read -r cancel_line; do
                        case "$cancel_line" in
                            *'"method":"session/cancel"'*)
                                printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"cancelled"}}\n' "$req_id"
                                break
                                ;;
                        esac
                    done
                    ;;
                *AFTER_RESET*)
                    printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"%s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"reset pid=%s sid=%s model=%s"}}}}\n' "$sid" "$$" "$sid" "$model"
                    printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$req_id"
                    ;;
            esac
            ;;
    esac
done
"#;
        std::fs::write(&script_path, script).unwrap();

        let timeout = std::time::Duration::from_secs(5);
        let worker = AcpWorker::start_with_command(
            PathBuf::from("/bin/sh"),
            vec![script_path.to_string_lossy().into_owned()],
            work_dir.clone(),
            NeonTier::Low,
        )
        .expect("spawn mock ACP child");
        let child_pid = worker.child_pid().expect("child pid");

        // 1. Wait for Ready.
        let events = recv_until(&worker, timeout, |_, ev| matches!(ev, AcpEvent::Ready { .. }));
        let (sid1, supports_image) = match events.last() {
            Some((0, AcpEvent::Ready { session_id, supports_image })) => {
                (session_id.clone(), *supports_image)
            }
            other => panic!("expected Ready, got {other:?}"),
        };
        assert_eq!(sid1, format!("sid-{child_pid}-1"));
        assert!(supports_image);

        // 2. Turn 1: triggers session/request_permission + fs/read_text_file denial,
        // streams ThoughtDelta, TextDelta, Usage, and TurnDone.
        worker.send_prompt(
            1,
            AcpPrompt {
                text: "DENY_TOOL".to_string(),
                image_png: None,
            },
        );
        let t1 = recv_until(&worker, timeout, |turn, ev| {
            turn == 1 && matches!(ev, AcpEvent::TurnDone { .. } | AcpEvent::Error(_))
        });
        assert_eq!(
            t1,
            vec![
                (1, AcpEvent::ThoughtDelta("think1-".to_string())),
                (1, AcpEvent::ThoughtDelta("done".to_string())),
                (1, AcpEvent::TextDelta(format!("t1 pid={child_pid} "))),
                (1, AcpEvent::TextDelta("model=gemini-4-neon-low".to_string())),
                (
                    1,
                    AcpEvent::Usage {
                        input_tokens: 111,
                        output_tokens: 22,
                        cached_tokens: 33,
                    },
                ),
                (
                    1,
                    AcpEvent::TurnDone {
                        text: format!("t1 pid={child_pid} model=gemini-4-neon-low"),
                        thought: "think1-done".to_string(),
                    },
                ),
            ]
        );

        // 3. Live model switch on the SAME warm process.
        worker.set_model(NeonTier::High);
        let switched = recv_until(&worker, timeout, |_, ev| {
            matches!(ev, AcpEvent::ModelChanged { .. } | AcpEvent::Error(_))
        });
        assert_eq!(
            switched,
            vec![(
                0,
                AcpEvent::ModelChanged {
                    model_id: "gemini-4-neon-high".to_string(),
                },
            )]
        );

        // 4. Turn 2 with inline PNG on the SAME process PID and new model.
        let png = b"\x89PNG\r\n\x1a\nmock-png".to_vec();
        worker.send_prompt(
            2,
            AcpPrompt {
                text: "TURN2_IMAGE".to_string(),
                image_png: Some(png),
            },
        );
        let t2 = recv_until(&worker, timeout, |turn, ev| {
            turn == 2 && matches!(ev, AcpEvent::TurnDone { .. } | AcpEvent::Error(_))
        });
        assert_eq!(
            t2,
            vec![
                (2, AcpEvent::ThoughtDelta("saw-png".to_string())),
                (
                    2,
                    AcpEvent::TextDelta(format!("t2 pid={child_pid} model=gemini-4-neon-high")),
                ),
                (
                    2,
                    AcpEvent::TurnDone {
                        text: format!("t2 pid={child_pid} model=gemini-4-neon-high"),
                        thought: "saw-png".to_string(),
                    },
                ),
            ]
        );

        // 5. Turn 3: cancel mid-generation hits child stdin immediately while stdout is idle.
        worker.send_prompt(
            3,
            AcpPrompt {
                text: "WAIT_CANCEL".to_string(),
                image_png: None,
            },
        );
        let started = recv_until(&worker, timeout, |turn, ev| {
            turn == 3 && matches!(ev, AcpEvent::ThoughtDelta(_))
        });
        assert_eq!(
            started,
            vec![(3, AcpEvent::ThoughtDelta("holding-for-cancel".to_string()))]
        );
        worker.cancel();
        let cancelled = recv_until(&worker, timeout, |turn, ev| {
            turn == 3 && matches!(ev, AcpEvent::Cancelled | AcpEvent::Error(_))
        });
        assert_eq!(cancelled, vec![(3, AcpEvent::Cancelled)]);

        // 6. reset_session opens a fresh session on the EXACT SAME warm process PID.
        worker.reset_session(NeonTier::Medium);
        let reset = recv_until(&worker, timeout, |_, ev| {
            matches!(ev, AcpEvent::Ready { .. } | AcpEvent::Error(_))
        });
        let sid2 = format!("sid-{child_pid}-2");
        assert_eq!(
            reset,
            vec![(
                0,
                AcpEvent::Ready {
                    session_id: sid2.clone(),
                    supports_image: true,
                },
            )]
        );
        worker.send_prompt(
            4,
            AcpPrompt {
                text: "AFTER_RESET".to_string(),
                image_png: None,
            },
        );
        let t4 = recv_until(&worker, timeout, |turn, ev| {
            turn == 4 && matches!(ev, AcpEvent::TurnDone { .. } | AcpEvent::Error(_))
        });
        let expected_t4 = format!("reset pid={child_pid} sid={sid2} model=gemini-4-neon-medium");
        assert_eq!(
            t4,
            vec![
                (4, AcpEvent::TextDelta(expected_t4.clone())),
                (
                    4,
                    AcpEvent::TurnDone {
                        text: expected_t4,
                        thought: String::new(),
                    },
                ),
            ]
        );

        // 7. Drop terminates and reaps the child cleanly (zero orphan process).
        drop(worker);
        let alive = std::process::Command::new("/bin/kill")
            .args(["-0", &child_pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(!alive, "child process {child_pid} must be terminated and reaped on Drop");

        // Caller-owned work_dir was NOT removed by start_with_command's Drop;
        // verify owned_dir IS removed when spawned via spawn_inner(..., Some(dir), ...).
        assert!(work_dir.is_dir());
        let owned_dir = turn_dir("agy-acp-owned-drop");
        let owned_worker = AcpWorker::spawn_inner(
            PathBuf::from("/bin/sh"),
            vec![script_path.to_string_lossy().into_owned()],
            owned_dir.clone(),
            Some(owned_dir.clone()),
            NeonTier::Low,
        )
        .expect("spawn with owned dir");
        let owned_pid = owned_worker.child_pid().expect("owned pid");
        let _ = recv_until(&owned_worker, timeout, |_, ev| matches!(ev, AcpEvent::Ready { .. }));
        drop(owned_worker);
        assert!(!owned_dir.exists(), "owned private temp dir must be removed on Drop");
        let owned_alive = std::process::Command::new("/bin/kill")
            .args(["-0", &owned_pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(!owned_alive, "owned child {owned_pid} must be reaped on Drop");

        let _ = std::fs::remove_dir_all(&work_dir);
    }
}
