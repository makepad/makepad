//! Persistent warm Codex (`codex app-server`) JSON-RPC 2.0 client.
//!
//! Keeps ONE background `codex app-server` process alive across design-preview
//! turns with `gpt-6.2-astra` + `serviceTier: "fast"`, so follow-up UI edits
//! pay zero process spawn, `thread/start` session resets complete in ~17 ms,
//! effort switches (`low | medium | high`) take 0 ms, and annotated PNG
//! screenshots ride through private staged `localImage` files cleaned up as
//! soon as each turn finishes. Chat turns can also resume an exec thread with
//! its current instructions, pictures and private `localAudio` WAVs.
//!
//! Safety & threading invariants:
//! - Strict read-only chat lockdown: runs inside a fresh private empty
//!   directory (`cli::turn_dir`) with `sandbox_mode="read-only"`,
//!   `shell_environment_policy.inherit=none`, `approvalPolicy: "never"`, a
//!   cleared environment (`cli::cli_command`), and unconditionally denies
//!   EVERY server-initiated JSON-RPC approval or tool callback request.
//! - Non-blocking UI seam: all stdio I/O runs on background threads; every
//!   method on [`CodexAppWorker`] (`set_effort`, `reset_session`,
//!   `send_prompt`, `cancel`, `try_recv`) is non-blocking. Because stdout
//!   reading lives on its own thread feeding the coordinator loop, `cancel()`
//!   writes `turn/interrupt` to child stdin immediately even mid-generation.
//! - Clean teardown: [`Drop`] removes any staged PNG, closes stdin, terminates
//!   and reaps the child process (and its process group on Unix), joins helper
//!   threads, and removes the private temp directory created by
//!   [`CodexAppWorker::start`].

use crate::providers::cli::{categorize_cli_error, cli_command, turn_dir};
use crate::providers::codex_cli::find_codex;
use crate::providers::provider::{tool_image_media_type, ToolAudio, ToolImage};
use makepad_strict_json::{self as json, Value};
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;

/// Default Codex model for interactive UI iteration.
pub const ASTRA_MODEL: &str = "gpt-6.2-astra";

/// Priority fast serving tier verified on `codex app-server`.
pub const FAST_SERVICE_TIER: &str = "fast";

/// Reasoning effort levels passed on `turn/start`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodexEffort {
    Low,
    Medium,
    High,
}

impl CodexEffort {
    pub const ALL: [CodexEffort; 3] = [CodexEffort::Low, CodexEffort::Medium, CodexEffort::High];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Low => "Low",
            Self::Medium => "Med",
            Self::High => "High",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s.trim() {
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            _ => None,
        }
    }
}

/// Events streamed asynchronously from [`CodexAppWorker`] to the caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodexEvent {
    Ready { thread_id: String },
    EffortChanged { effort: CodexEffort },
    ThoughtDelta(String),
    TextDelta(String),
    Usage { input_tokens: u64, output_tokens: u64, cached_tokens: u64 },
    TurnDone { text: String, thought: String },
    Cancelled,
    Error(String),
}

/// Prompt payload for one Codex `turn/start` turn.
#[derive(Clone, Debug)]
pub struct CodexPrompt {
    pub text: String,
    /// Optional PNG bytes staged into the private temp dir and referenced via
    /// `{"type":"localImage","path":"..."}`, removed when the turn finishes.
    pub image_png: Option<Vec<u8>>,
}

/// Chat shares the app-server protocol with previews, but uses the chat model
/// and rebinds the tool table and volatile instructions on every resume.
pub(super) struct ChatTurn {
    pub resume: Option<String>,
    pub system: String,
    pub images: Vec<ToolImage>,
    pub audio: Vec<ToolAudio>,
}

impl ChatTurn {
    fn thread_params(&self, cwd: &Path) -> (&'static str, Value) {
        let mut params = vec![
            ("model", json::s(crate::codex_hub::CHAT_MODEL)),
            ("cwd", json::s(cwd.to_string_lossy())),
            ("approvalPolicy", json::s("never")),
            ("sandbox", json::s("read-only")),
            ("developerInstructions", json::s(&self.system)),
        ];
        if let Some(thread) = &self.resume {
            params.push(("threadId", json::s(thread)));
            params.push(("excludeTurns", Value::Bool(true)));
            ("thread/resume", json::obj(params))
        } else {
            ("thread/start", json::obj(params))
        }
    }
}

/// Own each path before writing, so even a partial write or failed RPC is cleaned up.
#[derive(Default)]
struct StagedFiles(Vec<PathBuf>);

impl StagedFiles {
    fn write(&mut self, cwd: &Path, id: u64, ext: &str, bytes: &[u8]) -> Result<&Path, String> {
        let path = cwd.join(format!("turn-{id}-{}.{ext}", self.0.len()));
        self.0.push(path);
        let path = self.0.last().unwrap();
        std::fs::write(path, bytes).map_err(|e| format!("failed to stage {ext} for codex: {e}"))?;
        Ok(path)
    }

    fn chat_params(&mut self, cwd: &Path, id: u64, tid: &str, text: &str, chat: &ChatTurn) -> Result<Value, String> {
        let mut input = vec![text_input(text)];
        for image in &chat.images {
            let ext = if tool_image_media_type(&image.png) == Some("image/jpeg") { "jpg" } else { "png" };
            input.push(text_input(&image.label));
            input.push(local_input("localImage", self.write(cwd, id, ext, &image.png)?));
        }
        for clip in &chat.audio {
            input.push(text_input(&clip.label));
            input.push(local_input("localAudio", self.write(cwd, id, "wav", &clip.wav)?));
        }
        Ok(json::obj(vec![
            ("threadId", json::s(tid)), ("model", json::s(crate::codex_hub::CHAT_MODEL)),
            ("input", Value::Arr(input)),
        ]))
    }
}

impl Drop for StagedFiles {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn text_input(text: &str) -> Value {
    json::obj(vec![("type", json::s("text")), ("text", json::s(text))])
}

fn local_input(kind: &str, path: &Path) -> Value {
    json::obj(vec![("type", json::s(kind)), ("path", json::s(path.to_string_lossy()))])
}

/// Locked-down argv passed to `codex`.
pub fn build_args() -> Vec<String> {
    vec![
        "app-server".to_string(),
        "-c".to_string(),
        r#"sandbox_mode="read-only""#.to_string(),
        "-c".to_string(),
        "shell_environment_policy.inherit=none".to_string(),
    ]
}

/// Build the `params` object for `thread/start`.
pub fn build_thread_start_params(cwd: &Path, model: &str, service_tier: &str) -> Value {
    json::obj(vec![
        ("model", json::s(model)),
        ("cwd", json::s(cwd.to_string_lossy().into_owned())),
        ("approvalPolicy", json::s("never")),
        ("sandbox", json::s("read-only")),
        ("serviceTier", json::s(service_tier)),
    ])
}

/// Build the `params` object for `turn/start`.
pub fn build_turn_start_params(
    thread_id: &str,
    model: &str,
    effort: CodexEffort,
    service_tier: &str,
    text: &str,
    local_image: Option<&Path>,
) -> Value {
    let mut input = vec![text_input(text)];
    if let Some(path) = local_image {
        input.push(local_input("localImage", path));
    }
    json::obj(vec![
        ("threadId", json::s(thread_id)),
        ("model", json::s(model)),
        ("effort", json::s(effort.as_str())),
        ("serviceTier", json::s(service_tier)),
        ("input", Value::Arr(input)),
    ])
}

/// Parse streaming `codex app-server` notifications (`item/agentMessage/delta`,
/// `item/reasoning/summaryTextDelta`, `item/reasoning/textDelta`,
/// `thread/tokenUsage/updated`) into a [`CodexEvent`].
/// `turn/completed` is handled by the coordinator because it finalizes the
/// active turn's accumulated text and thought buffers.
pub fn parse_stream_notification(msg: &Value) -> Option<CodexEvent> {
    let method = msg.get("method").and_then(Value::as_str)?;
    let params = msg.get("params")?;
    match method {
        "item/agentMessage/delta" => {
            let delta = params.get("delta").and_then(Value::as_str)?;
            (!delta.is_empty()).then(|| CodexEvent::TextDelta(delta.to_string()))
        }
        "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
            let delta = params.get("delta").and_then(Value::as_str)?;
            (!delta.is_empty()).then(|| CodexEvent::ThoughtDelta(delta.to_string()))
        }
        "thread/tokenUsage/updated" => parse_token_usage(params),
        _ => None,
    }
}

/// If `msg` is a server-initiated JSON-RPC request (non-null `"id"` AND string
/// `"method"`), return the compact JSON-RPC response that unconditionally
/// refuses approval / tool execution. Never approves commands, file changes,
/// extra permissions, or dynamic tool calls.
pub fn deny_server_request(msg: &Value) -> Option<String> {
    let id = msg.get("id").filter(|v| !v.is_null())?;
    let method = msg.get("method").and_then(Value::as_str)?;
    let response = match method {
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => json::obj(vec![
            ("jsonrpc", json::s("2.0")),
            ("id", id.clone()),
            ("result", json::obj(vec![("decision", json::s("decline"))])),
        ]),
        "item/permissions/requestApproval" => json::obj(vec![
            ("jsonrpc", json::s("2.0")),
            ("id", id.clone()),
            ("result", json::obj(vec![("permissions", json::obj(Vec::new()))])),
        ]),
        _ => json::obj(vec![
            ("jsonrpc", json::s("2.0")),
            ("id", id.clone()),
            (
                "error",
                json::obj(vec![
                    ("code", Value::Int(-32601)),
                    ("message", json::s("tools disabled in design preview session")),
                ]),
            ),
        ]),
    };
    Some(response.to_json())
}

fn first_u64(obj: &Value, keys: &[&str]) -> Option<u64> {
    for key in keys {
        if let Some(n) = obj.get(key).and_then(Value::as_u64) {
            return Some(n);
        }
    }
    None
}

fn parse_token_usage(params: &Value) -> Option<CodexEvent> {
    let usage = params
        .get("tokenUsage")
        .or_else(|| params.get("token_usage"))
        .unwrap_or(params);
    let breakdown = usage
        .get("last")
        .filter(|v| matches!(v, Value::Obj(_)))
        .or_else(|| usage.get("total").filter(|v| matches!(v, Value::Obj(_))))
        .unwrap_or(usage);
    let pick = |keys: &[&str]| -> Option<u64> {
        first_u64(breakdown, keys)
            .or_else(|| first_u64(usage, keys))
            .or_else(|| first_u64(params, keys))
    };
    let input = pick(&["inputTokens", "input_tokens", "promptTokens", "prompt_tokens"]);
    let output = pick(&["outputTokens", "output_tokens", "completionTokens", "completion_tokens"]);
    let cached = pick(&[
        "cachedInputTokens",
        "cached_input_tokens",
        "cachedTokens",
        "cached_tokens",
        "cacheReadTokens",
        "cache_read_tokens",
    ]);
    if input.is_none() && output.is_none() && cached.is_none() {
        return None;
    }
    Some(CodexEvent::Usage {
        input_tokens: input.unwrap_or(0),
        output_tokens: output.unwrap_or(0),
        cached_tokens: cached.unwrap_or(0),
    })
}

fn extract_rpc_error(err: &Value) -> String {
    let message = err
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| err.as_str())
        .unwrap_or("Codex app-server request failed");
    let detail = err.get("data").and_then(|d| {
        d.as_str()
            .map(str::to_string)
            .or_else(|| d.get("details").and_then(Value::as_str).map(str::to_string))
            .or_else(|| d.get("message").and_then(Value::as_str).map(str::to_string))
    });
    match detail {
        Some(d) if !d.is_empty() && !message.contains(&d) => format!("{message}: {d}"),
        _ => message.to_string(),
    }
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

fn rpc_notification_line(method: &str, params: Value) -> String {
    let mut line = json::obj(vec![
        ("jsonrpc", json::s("2.0")),
        ("method", json::s(method)),
        ("params", params),
    ])
    .to_json();
    line.push('\n');
    line
}

/// Persistent background worker owning one warm `codex app-server` process.
pub struct CodexAppWorker {
    input_tx: Sender<WorkerInput>,
    event_rx: Receiver<(u64, CodexEvent)>,
    child: Option<Child>,
    owned_dir: Option<PathBuf>,
    worker_thread: Option<JoinHandle<()>>,
    stdout_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
}

enum WorkerInput {
    SetEffort(CodexEffort),
    ResetSession,
    SendPrompt { turn: u64, prompt: CodexPrompt },
    Cancel,
    Shutdown,
    StdoutLine(String),
    StdoutEof,
    StderrLine(String),
}

enum QueuedCmd {
    SetEffort(CodexEffort),
    ResetSession,
    SendPrompt { turn: u64, prompt: CodexPrompt },
}

enum PendingRpc {
    Initialize,
    ThreadStart,
}

struct ActiveTurn {
    turn: u64,
    start_rpc_id: u64,
    codex_turn_id: Option<String>,
    text: String,
    thought: String,
    cancel_requested: bool,
    interrupt_sent: bool,
    staged: StagedFiles,
}

struct WorkerState {
    cwd: PathBuf,
    stdin: Option<ChildStdin>,
    event_tx: Sender<(u64, CodexEvent)>,
    next_id: u64,
    chat: Option<ChatTurn>,
    effort: CodexEffort,
    initialized: bool,
    thread_id: Option<String>,
    pending_rpc: Option<(u64, PendingRpc)>,
    active_turn: Option<ActiveTurn>,
    queued: VecDeque<QueuedCmd>,
    stderr_tail: String,
    dead: bool,
}

impl WorkerState {
    fn new(
        cwd: PathBuf,
        stdin: ChildStdin,
        event_tx: Sender<(u64, CodexEvent)>,
        effort: CodexEffort,
    ) -> Self {
        Self {
            cwd,
            stdin: Some(stdin),
            event_tx,
            next_id: 1,
            chat: None,
            effort,
            initialized: false,
            thread_id: None,
            pending_rpc: None,
            active_turn: None,
            queued: VecDeque::new(),
            stderr_tail: String::new(),
            dead: false,
        }
    }

    fn emit(&self, turn: u64, event: CodexEvent) {
        let _ = self.event_tx.send((turn, event));
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn write_line(&mut self, line: &str) -> Result<(), String> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err("codex app-server stdin is closed".to_string());
        };
        if let Err(err) = stdin.write_all(line.as_bytes()).and_then(|_| stdin.flush()) {
            self.stdin = None;
            self.dead = true;
            return Err(format!("failed to write to codex app-server: {err}"));
        }
        Ok(())
    }

    fn start_initialize(&mut self) {
        let id = self.alloc_id();
        let params = json::obj(vec![(
            "clientInfo",
            json::obj(vec![
                ("name", json::s("makepad-town")),
                ("version", json::s("0.1")),
            ]),
        )]);
        let line = rpc_request_line(id, "initialize", params);
        if let Err(err) = self.write_line(&line) {
            self.emit(0, CodexEvent::Error(err));
            return;
        }
        self.pending_rpc = Some((id, PendingRpc::Initialize));
    }

    fn start_thread(&mut self) {
        let id = self.alloc_id();
        let (method, params) = match &self.chat {
            Some(chat) => chat.thread_params(&self.cwd),
            None => ("thread/start", build_thread_start_params(&self.cwd, ASTRA_MODEL, FAST_SERVICE_TIER)),
        };
        let line = rpc_request_line(id, method, params);
        if let Err(err) = self.write_line(&line) {
            self.fail_pending_and_queued(&err);
            return;
        }
        self.pending_rpc = Some((id, PendingRpc::ThreadStart));
    }

    fn start_turn(&mut self, turn: u64, prompt: CodexPrompt) {
        let Some(tid) = self.thread_id.clone() else {
            self.emit(turn, CodexEvent::Error("Codex thread is not ready".to_string()));
            return;
        };
        let id = self.alloc_id();
        let mut staged = StagedFiles::default();
        let params = if let Some(chat) = &self.chat {
            staged.chat_params(&self.cwd, id, &tid, &prompt.text, chat)
        } else {
            prompt.image_png.as_deref().filter(|b| !b.is_empty())
                .map(|bytes| staged.write(&self.cwd, id, "png", bytes)).transpose()
                .map(|image| build_turn_start_params(&tid, ASTRA_MODEL, self.effort, FAST_SERVICE_TIER, &prompt.text, image))
        };
        let params = match params {
            Ok(params) => params,
            Err(err) => {
                self.emit(turn, CodexEvent::Error(err));
                return;
            }
        };
        let line = rpc_request_line(id, "turn/start", params);
        if let Err(err) = self.write_line(&line) {
            self.emit(turn, CodexEvent::Error(err.clone()));
            self.fail_queued_prompts(&err);
            return;
        }
        self.active_turn = Some(ActiveTurn {
            turn,
            start_rpc_id: id,
            codex_turn_id: None,
            text: String::new(),
            thought: String::new(),
            cancel_requested: false,
            interrupt_sent: false,
            staged,
        });
    }

    fn send_interrupt_if_possible(&mut self) {
        let to_send = match self.active_turn.as_mut() {
            Some(active) => {
                active.cancel_requested = true;
                if !active.interrupt_sent {
                    if let (Some(tid), Some(turn_id)) =
                        (self.thread_id.clone(), active.codex_turn_id.clone())
                    {
                        active.interrupt_sent = true;
                        Some((tid, turn_id))
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            None => None,
        };
        if let Some((tid, turn_id)) = to_send {
            let id = self.alloc_id();
            let params = json::obj(vec![
                ("threadId", json::s(tid)),
                ("turnId", json::s(turn_id)),
            ]);
            let line = rpc_request_line(id, "turn/interrupt", params);
            let _ = self.write_line(&line);
        }
    }

    fn cancel_queued_prompts(&mut self) {
        let mut kept = VecDeque::with_capacity(self.queued.len());
        while let Some(cmd) = self.queued.pop_front() {
            match cmd {
                QueuedCmd::SendPrompt { turn, .. } => self.emit(turn, CodexEvent::Cancelled),
                other => kept.push_back(other),
            }
        }
        self.queued = kept;
    }

    fn fail_queued_prompts(&mut self, reason: &str) {
        while let Some(cmd) = self.queued.pop_front() {
            if let QueuedCmd::SendPrompt { turn, .. } = cmd {
                self.emit(turn, CodexEvent::Error(reason.to_string()));
            }
        }
    }

    fn fail_pending_and_queued(&mut self, reason: &str) {
        if let Some(active) = self.active_turn.take() {
            drop(active.staged);
            if active.cancel_requested {
                self.emit(active.turn, CodexEvent::Cancelled);
            } else {
                self.emit(active.turn, CodexEvent::Error(reason.to_string()));
            }
        }
        if self.pending_rpc.take().is_some() {
            self.emit(0, CodexEvent::Error(reason.to_string()));
        }
        self.fail_queued_prompts(reason);
    }

    fn dispatch_next(&mut self) {
        while self.pending_rpc.is_none() && self.active_turn.is_none() {
            let Some(cmd) = self.queued.pop_front() else {
                return;
            };
            if self.dead {
                match cmd {
                    QueuedCmd::SendPrompt { turn, .. } => {
                        self.emit(
                            turn,
                            CodexEvent::Error("codex app-server process is not running".to_string()),
                        );
                    }
                    QueuedCmd::SetEffort(_) | QueuedCmd::ResetSession => {
                        self.emit(
                            0,
                            CodexEvent::Error("codex app-server process is not running".to_string()),
                        );
                    }
                }
                continue;
            }
            match cmd {
                QueuedCmd::SetEffort(effort) => {
                    self.effort = effort;
                    self.emit(0, CodexEvent::EffortChanged { effort });
                }
                QueuedCmd::ResetSession => {
                    if !self.initialized {
                        self.emit(
                            0,
                            CodexEvent::Error("Codex worker is not initialized".to_string()),
                        );
                        continue;
                    }
                    self.start_thread();
                }
                QueuedCmd::SendPrompt { turn, prompt } => self.start_turn(turn, prompt),
            }
        }
    }

    fn handle_stdout_line(&mut self, raw: &str) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let Ok(msg) = json::parse_depth(trimmed.as_bytes(), json::TOOL_JSON_DEPTH) else {
            return;
        };

        // 1. Unconditionally deny any server-initiated JSON-RPC request.
        if let Some(mut reply) = deny_server_request(&msg) {
            reply.push('\n');
            let _ = self.write_line(&reply);
            return;
        }

        // 2. Notifications (`item/*`, `thread/tokenUsage/updated`, `turn/completed`).
        if msg.get("method").is_some() {
            self.handle_notification(&msg);
            return;
        }

        // 3. Responses to outgoing JSON-RPC requests.
        if let Some(resp_id) = msg.get("id").and_then(Value::as_u64) {
            self.handle_response(resp_id, &msg);
        }
    }

    fn handle_notification(&mut self, msg: &Value) {
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            return;
        };
        let params = msg.get("params");
        if let (Some(notif_tid), Some(active_tid)) = (
            params.and_then(|p| p.get("threadId")).and_then(Value::as_str),
            self.thread_id.as_deref(),
        ) {
            if notif_tid != active_tid {
                return;
            }
        }

        if method == "turn/completed" {
            self.handle_turn_completed(params);
            return;
        }

        // An app-server turn can contain commentary before the answer. Only
        // the answer may be interpreted as a tool call by the chat engine.
        if self.chat.is_some() && method == "item/completed" {
            if let (Some(active), Some(item)) = (&mut self.active_turn, params.and_then(|p| p.get("item"))) {
                if item.get("type").and_then(Value::as_str) == Some("agentMessage") {
                    active.text.clear();
                    if item.get("phase").and_then(Value::as_str) != Some("commentary") {
                        active.text.push_str(item.get("text").and_then(Value::as_str).unwrap_or(""));
                    }
                }
            }
            return;
        }

        let Some(event) = parse_stream_notification(msg) else {
            return;
        };
        if let Some(active) = self.active_turn.as_mut() {
            match &event {
                CodexEvent::ThoughtDelta(chunk) => active.thought.push_str(chunk),
                CodexEvent::TextDelta(chunk) => active.text.push_str(chunk),
                _ => {}
            }
            let turn = active.turn;
            if self.chat.is_none() { self.emit(turn, event); }
        } else if matches!(event, CodexEvent::Usage { .. }) {
            self.emit(0, event);
        }
    }

    fn handle_turn_completed(&mut self, params: Option<&Value>) {
        let turn_obj = params.and_then(|p| p.get("turn"));
        let completed_id = turn_obj.and_then(|t| t.get("id")).and_then(Value::as_str);
        if let (Some(cid), Some(expected)) = (
            completed_id,
            self.active_turn
                .as_ref()
                .and_then(|a| a.codex_turn_id.as_deref()),
        ) {
            if cid != expected {
                return;
            }
        }
        let Some(active) = self.active_turn.take() else {
            return;
        };
        drop(active.staged);

        let status = turn_obj
            .and_then(|t| t.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("completed");
        match status {
            "interrupted" | "cancelled" => self.emit(active.turn, CodexEvent::Cancelled),
            "failed" => {
                if active.cancel_requested {
                    self.emit(active.turn, CodexEvent::Cancelled);
                } else {
                    let message = turn_obj
                        .and_then(|t| t.get("error"))
                        .and_then(|e| e.get("message"))
                        .and_then(Value::as_str)
                        .unwrap_or("Codex turn failed");
                    self.emit(active.turn, CodexEvent::Error(message.to_string()));
                }
            }
            _ => {
                if active.cancel_requested {
                    self.emit(active.turn, CodexEvent::Cancelled);
                } else {
                    self.emit(
                        active.turn,
                        CodexEvent::TurnDone {
                            text: active.text,
                            thought: active.thought,
                        },
                    );
                }
            }
        }
        self.dispatch_next();
    }

    fn handle_response(&mut self, resp_id: u64, msg: &Value) {
        if self.pending_rpc.as_ref().is_some_and(|(id, _)| *id == resp_id) {
            let (_, pending) = self.pending_rpc.take().expect("checked above");
            match pending {
                PendingRpc::Initialize => {
                    if let Some(err) = msg.get("error") {
                        let reason = format!("Codex initialize failed: {}", extract_rpc_error(err));
                        self.dead = true;
                        self.emit(0, CodexEvent::Error(reason.clone()));
                        self.fail_queued_prompts(&reason);
                        return;
                    }
                    let notif = rpc_notification_line("initialized", json::obj(Vec::new()));
                    if let Err(err) = self.write_line(&notif) {
                        self.fail_pending_and_queued(&err);
                        return;
                    }
                    self.initialized = true;
                    self.start_thread();
                }
                PendingRpc::ThreadStart => {
                    if let Some(err) = msg.get("error") {
                        let reason = format!("Codex thread/start failed: {}", extract_rpc_error(err));
                        self.emit(0, CodexEvent::Error(reason.clone()));
                        if self.thread_id.is_none() {
                            self.fail_queued_prompts(&reason);
                        }
                        self.dispatch_next();
                        return;
                    }
                    let tid = msg
                        .get("result")
                        .and_then(|r| {
                            r.get("thread")
                                .and_then(|t| t.get("id"))
                                .and_then(Value::as_str)
                                .or_else(|| r.get("threadId").and_then(Value::as_str))
                        })
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let Some(tid) = tid else {
                        let reason = "Codex thread/start response missing thread.id".to_string();
                        self.emit(0, CodexEvent::Error(reason.clone()));
                        if self.thread_id.is_none() {
                            self.fail_queued_prompts(&reason);
                        }
                        self.dispatch_next();
                        return;
                    };
                    self.thread_id = Some(tid.clone());
                    self.emit(0, CodexEvent::Ready { thread_id: tid });
                    self.dispatch_next();
                }
            }
            return;
        }

        if self
            .active_turn
            .as_ref()
            .is_some_and(|a| a.start_rpc_id == resp_id)
        {
            if let Some(err) = msg.get("error") {
                let active = self.active_turn.take().expect("checked above");
                drop(active.staged);
                if active.cancel_requested {
                    self.emit(active.turn, CodexEvent::Cancelled);
                } else {
                    self.emit(active.turn, CodexEvent::Error(extract_rpc_error(err)));
                }
                self.dispatch_next();
                return;
            }
            let turn_id = msg
                .get("result")
                .and_then(|r| {
                    r.get("turn")
                        .and_then(|t| t.get("id"))
                        .and_then(Value::as_str)
                        .or_else(|| r.get("turnId").and_then(Value::as_str))
                })
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let needs_interrupt = if let Some(active) = self.active_turn.as_mut() {
                active.codex_turn_id = turn_id;
                active.cancel_requested && !active.interrupt_sent && active.codex_turn_id.is_some()
            } else {
                false
            };
            if needs_interrupt {
                self.send_interrupt_if_possible();
            }
        }
    }

    fn handle_stdout_eof(&mut self) {
        if self.dead {
            return;
        }
        self.dead = true;
        self.stdin = None;
        let reason = categorize_cli_error("codex app-server", &self.stderr_tail, true);
        if self.pending_rpc.is_some() || self.active_turn.is_some() || !self.queued.is_empty() {
            self.fail_pending_and_queued(&reason);
        } else {
            self.emit(0, CodexEvent::Error(reason));
        }
    }

    fn cleanup_on_shutdown(&mut self) {
        self.stdin = None;
        if let Some(active) = self.active_turn.take() {
            drop(active.staged);
        }
    }
}

impl CodexAppWorker {
    /// Spawn a persistent warm `codex app-server` process in a clean private
    /// empty temp directory and initialize a read-only `gpt-6.2-astra` fast
    /// thread. Respects [`super::no_model`] before probing for `codex`.
    pub fn start(effort: CodexEffort) -> Result<Self, String> {
        Self::start_with_provider(
            std::env::var_os(super::PROVIDER_ENV).as_deref(),
            effort,
            find_codex,
        )
    }

    fn start_with_provider(
        provider: Option<&OsStr>,
        effort: CodexEffort,
        find: impl FnOnce() -> Option<PathBuf>,
    ) -> Result<Self, String> {
        if let Some(reason) = super::no_model_in(provider) {
            return Err(reason.to_string());
        }
        let Some(cli) = find() else {
            return Err(super::unavailable_reason(
                "codex CLI not found on this host (set CODEX_CLI_PATH or install codex)",
            ));
        };
        let cwd = turn_dir("codex-app");
        Self::spawn_inner(cli, build_args(), cwd.clone(), Some(cwd), effort, None)
    }

    pub(super) fn start_chat(cli: PathBuf, chat: ChatTurn, text: String) -> Result<Self, String> {
        let mut args = build_args();
        for setting in [
            r#"web_search="disabled""#, "features.shell_tool=false", "features.view_image=false",
            "features.apps=false", "features.multi_agent=false", "features.plugins=false",
            "features.shell_snapshot=false", "mcp_servers={}", "project_doc_max_bytes=0",
        ] {
            args.extend(["-c".into(), setting.into()]);
        }
        let cwd = turn_dir("codex-chat");
        let worker = Self::spawn_inner(cli, args, cwd.clone(), Some(cwd), CodexEffort::Low, Some(chat))?;
        worker.send_prompt(1, CodexPrompt { text, image_png: None });
        Ok(worker)
    }

    /// The chat polls on the UI thread, which must never join the process or its readers.
    pub(super) fn retire(self) {
        static REAPER: std::sync::OnceLock<Option<Sender<CodexAppWorker>>> = std::sync::OnceLock::new();
        let reaper = REAPER.get_or_init(|| {
            let (tx, rx) = mpsc::channel();
            std::thread::Builder::new().name("codex-app-reaper".into()).spawn(move || {
                for worker in rx { drop(worker); }
            }).map(|_| tx).map_err(|why| eprintln!("cannot start Codex cleanup thread: {why}")).ok()
        });
        if let Some(tx) = reaper { let _ = tx.send(self); }
    }

    /// Deterministic seam for unit tests using a custom stdio child command.
    pub fn start_with_command(
        program: PathBuf,
        args: Vec<String>,
        cwd: PathBuf,
        effort: CodexEffort,
    ) -> Result<Self, String> {
        Self::spawn_inner(program, args, cwd, None, effort, None)
    }

    fn spawn_inner(
        program: PathBuf,
        args: Vec<String>,
        cwd: PathBuf,
        owned_dir: Option<PathBuf>,
        effort: CodexEffort,
        chat: Option<ChatTurn>,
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
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                if let Some(dir) = owned_dir {
                    let _ = std::fs::remove_dir_all(dir);
                }
                return Err(format!("failed to start codex app-server: {err}"));
            }
        };
        let Some(stdin) = child.stdin.take() else {
            terminate_child(&mut child);
            if let Some(dir) = owned_dir {
                let _ = std::fs::remove_dir_all(dir);
            }
            return Err("failed to open codex app-server stdin pipe".to_string());
        };
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let (input_tx, input_rx) = mpsc::channel::<WorkerInput>();
        let (event_tx, event_rx) = mpsc::channel::<(u64, CodexEvent)>();

        let stdout_thread = stdout.and_then(|stream| {
            let tx = input_tx.clone();
            std::thread::Builder::new()
                .name("codex-app-stdout".into())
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
                .name("codex-app-stderr".into())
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
            .name("codex-app-worker".into())
            .spawn(move || run_worker(cwd, stdin, input_rx, event_tx, effort, chat))
            .map_err(|err| {
                terminate_child(&mut child);
                if let Some(dir) = owned_dir.as_ref() {
                    let _ = std::fs::remove_dir_all(dir);
                }
                format!("failed to spawn codex app-server worker thread: {err}")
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

    /// Update the reasoning effort used on subsequent turns (0 ms, no respawn).
    pub fn set_effort(&self, effort: CodexEffort) {
        let _ = self.input_tx.send(WorkerInput::SetEffort(effort));
    }

    /// Open a fresh thread (`thread/start`) on the same warm `codex app-server`
    /// process (~17 ms, zero process respawn).
    pub fn reset_session(&self) {
        let _ = self.input_tx.send(WorkerInput::ResetSession);
    }

    /// Submit a prompt turn (staging optional PNG bytes as a private
    /// `localImage` file cleaned up when the turn ends).
    pub fn send_prompt(&self, turn: u64, prompt: CodexPrompt) {
        let _ = self.input_tx.send(WorkerInput::SendPrompt { turn, prompt });
    }

    /// Send `turn/interrupt` immediately to abort any in-flight turn.
    pub fn cancel(&self) {
        let _ = self.input_tx.send(WorkerInput::Cancel);
    }

    /// Drain the next event without blocking the caller.
    pub fn try_recv(&self) -> Option<(u64, CodexEvent)> {
        self.event_rx.try_recv().ok()
    }

    #[cfg(all(test, unix))]
    fn child_pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }
}

impl Drop for CodexAppWorker {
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
    event_tx: Sender<(u64, CodexEvent)>,
    initial_effort: CodexEffort,
    chat: Option<ChatTurn>,
) {
    let mut state = WorkerState::new(cwd, stdin, event_tx, initial_effort);
    state.chat = chat;
    state.start_initialize();

    for input in input_rx {
        match input {
            WorkerInput::SetEffort(effort) => {
                state.queued.push_back(QueuedCmd::SetEffort(effort));
                state.dispatch_next();
            }
            WorkerInput::ResetSession => {
                state.send_interrupt_if_possible();
                state.queued.push_back(QueuedCmd::ResetSession);
                state.dispatch_next();
            }
            WorkerInput::SendPrompt { turn, prompt } => {
                state.queued.push_back(QueuedCmd::SendPrompt { turn, prompt });
                state.dispatch_next();
            }
            WorkerInput::Cancel => {
                state.send_interrupt_if_possible();
                state.cancel_queued_prompts();
            }
            WorkerInput::Shutdown => {
                state.cleanup_on_shutdown();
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
    fn chat_resumes_with_current_instructions_and_stages_both_media_until_completion() {
        let dir = turn_dir("chat-media");
        let mut chat = ChatTurn {
            resume: None, system: "current tools".into(),
            images: super::super::provider::six_cli_pictures(),
            audio: vec![super::super::provider::test_clip()],
        };
        assert_eq!(chat.thread_params(&dir).0, "thread/start");
        chat.resume = Some("previous".into());
        let (method, params) = chat.thread_params(&dir);
        assert_eq!(method, "thread/resume");
        assert_eq!(params.get("threadId").and_then(Value::as_str), Some("previous"));
        assert_eq!(params.get("developerInstructions").and_then(Value::as_str), Some("current tools"));
        assert_eq!(params.get("sandbox").and_then(Value::as_str), Some("read-only"));
        let mut staged = StagedFiles::default();
        let params = staged.chat_params(&dir, 1, "previous", "result", &chat).unwrap();
        assert_eq!(params.get("model").and_then(Value::as_str), Some("gpt-6.3-astra"));
        let input = params.get("input").unwrap().as_arr().unwrap();
        assert_eq!(input.len(), 15);
        assert_eq!(input[2].get("type").and_then(Value::as_str), Some("localImage"));
        assert_eq!(input[13].get("text").and_then(Value::as_str), Some("stereo"));
        assert_eq!(input[14].get("type").and_then(Value::as_str), Some("localAudio"));
        let path = Path::new(input[14].get("path").unwrap().as_str().unwrap());
        assert_eq!(path.parent(), Some(dir.as_path()));
        assert_eq!(path.extension().unwrap(), "wav");
        assert_eq!(std::fs::read(path).unwrap().as_slice(), &*chat.audio[0].wav);
        drop(staged);
        std::fs::remove_dir(dir).expect("no media may remain after the turn");
    }

    #[test]
    fn codex_args_and_turn_params_include_lockdown_and_local_image() {
        let args = build_args();
        assert_eq!(args[0], "app-server");
        assert!(args.windows(2).any(|w| w == ["-c", r#"sandbox_mode="read-only""#]));
        assert!(args
            .windows(2)
            .any(|w| w == ["-c", "shell_environment_policy.inherit=none"]));

        let thread_params =
            build_thread_start_params(Path::new("/tmp/empty"), ASTRA_MODEL, FAST_SERVICE_TIER);
        assert_eq!(thread_params.get("model").and_then(Value::as_str), Some(ASTRA_MODEL));
        assert_eq!(thread_params.get("approvalPolicy").and_then(Value::as_str), Some("never"));
        assert_eq!(thread_params.get("sandbox").and_then(Value::as_str), Some("read-only"));
        assert_eq!(thread_params.get("serviceTier").and_then(Value::as_str), Some("fast"));

        let turn_params = build_turn_start_params(
            "thr-9",
            ASTRA_MODEL,
            CodexEffort::Low,
            FAST_SERVICE_TIER,
            "Tighten sidebar spacing",
            Some(Path::new("/tmp/empty/turn-1-1.png")),
        );
        assert_eq!(turn_params.get("threadId").and_then(Value::as_str), Some("thr-9"));
        assert_eq!(turn_params.get("effort").and_then(Value::as_str), Some("low"));
        assert_eq!(turn_params.get("serviceTier").and_then(Value::as_str), Some("fast"));
        let input = turn_params.get("input").and_then(Value::as_arr).expect("input array");
        assert_eq!(input.len(), 2);
        assert_eq!(input[0].get("type").and_then(Value::as_str), Some("text"));
        assert_eq!(
            input[0].get("text").and_then(Value::as_str),
            Some("Tighten sidebar spacing")
        );
        assert_eq!(input[1].get("type").and_then(Value::as_str), Some("localImage"));
        assert_eq!(
            input[1].get("path").and_then(Value::as_str),
            Some("/tmp/empty/turn-1-1.png")
        );

        let text_only = build_turn_start_params(
            "thr-9",
            ASTRA_MODEL,
            CodexEffort::Medium,
            FAST_SERVICE_TIER,
            "No image",
            None,
        );
        assert_eq!(
            text_only.get("input").and_then(Value::as_arr).map(<[Value]>::len),
            Some(1)
        );
    }

    #[test]
    fn parse_codex_notifications_separates_thought_text_and_usage() {
        let parse = |line: &str| {
            let v = json::parse_depth(line.as_bytes(), json::TOOL_JSON_DEPTH).unwrap();
            parse_stream_notification(&v)
        };

        assert_eq!(
            parse(
                r#"{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"threadId":"t1","turnId":"u1","itemId":"i1","delta":"PLAN: Align buttons."}}"#
            ),
            Some(CodexEvent::TextDelta("PLAN: Align buttons.".to_string()))
        );
        assert_eq!(
            parse(
                r#"{"jsonrpc":"2.0","method":"item/reasoning/summaryTextDelta","params":{"threadId":"t1","turnId":"u1","itemId":"i1","summaryIndex":0,"delta":"Checking alignment."}}"#
            ),
            Some(CodexEvent::ThoughtDelta("Checking alignment.".to_string()))
        );
        assert_eq!(
            parse(
                r#"{"jsonrpc":"2.0","method":"item/reasoning/textDelta","params":{"threadId":"t1","turnId":"u1","itemId":"i1","contentIndex":0,"delta":"Row needs y: 0.5."}}"#
            ),
            Some(CodexEvent::ThoughtDelta("Row needs y: 0.5.".to_string()))
        );
        assert_eq!(
            parse(
                r#"{"jsonrpc":"2.0","method":"thread/tokenUsage/updated","params":{"threadId":"t1","turnId":"u1","tokenUsage":{"last":{"inputTokens":900,"cachedInputTokens":600,"outputTokens":140,"reasoningOutputTokens":30,"totalTokens":1040},"total":{"inputTokens":1800,"cachedInputTokens":1200,"outputTokens":280,"reasoningOutputTokens":60,"totalTokens":2080}}}}"#
            ),
            Some(CodexEvent::Usage {
                input_tokens: 900,
                output_tokens: 140,
                cached_tokens: 600,
            })
        );
        assert_eq!(
            parse(
                r#"{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"threadId":"t1","turnId":"u1","itemId":"i1","delta":""}}"#
            ),
            None
        );
        assert_eq!(
            parse(r#"{"jsonrpc":"2.0","method":"thread/status/changed","params":{"threadId":"t1"}}"#),
            None
        );
    }

    #[test]
    fn codex_approval_and_tool_requests_are_always_denied() {
        for method in [
            "item/commandExecution/requestApproval",
            "item/fileChange/requestApproval",
        ] {
            let line = format!(r#"{{"jsonrpc":"2.0","id":7,"method":"{method}","params":{{}}}}"#);
            let v = json::parse_depth(line.as_bytes(), json::TOOL_JSON_DEPTH).unwrap();
            let reply = deny_server_request(&v).expect("approval must be declined");
            let parsed = json::parse_depth(reply.as_bytes(), json::TOOL_JSON_DEPTH).unwrap();
            assert_eq!(parsed.get("id").and_then(Value::as_i64), Some(7));
            assert_eq!(
                parsed
                    .get("result")
                    .and_then(|r| r.get("decision"))
                    .and_then(Value::as_str),
                Some("decline")
            );
        }

        let perms = json::parse_depth(
            br#"{"jsonrpc":"2.0","id":"p-1","method":"item/permissions/requestApproval","params":{}}"#,
            json::TOOL_JSON_DEPTH,
        )
        .unwrap();
        let reply = deny_server_request(&perms).expect("permissions request must grant nothing");
        let parsed = json::parse_depth(reply.as_bytes(), json::TOOL_JSON_DEPTH).unwrap();
        assert_eq!(parsed.get("id").and_then(Value::as_str), Some("p-1"));
        assert_eq!(
            parsed
                .get("result")
                .and_then(|r| r.get("permissions"))
                .map(Value::to_json)
                .as_deref(),
            Some("{}")
        );

        let tool_call = json::parse_depth(
            br#"{"jsonrpc":"2.0","id":19,"method":"item/tool/call","params":{"tool":"shell"}}"#,
            json::TOOL_JSON_DEPTH,
        )
        .unwrap();
        let reply = deny_server_request(&tool_call).expect("dynamic tool call must be rejected");
        let parsed = json::parse_depth(reply.as_bytes(), json::TOOL_JSON_DEPTH).unwrap();
        assert_eq!(
            parsed.get("error").and_then(|e| e.get("code")).and_then(Value::as_i64),
            Some(-32601)
        );

        let notif = json::parse_depth(
            br#"{"jsonrpc":"2.0","method":"turn/completed","params":{}}"#,
            json::TOOL_JSON_DEPTH,
        )
        .unwrap();
        assert!(deny_server_request(&notif).is_none());
    }

    #[test]
    fn no_model_blocks_codex_start_and_effort_roundtrips() {
        for effort in CodexEffort::ALL {
            assert_eq!(CodexEffort::from_str(effort.as_str()), Some(effort));
            assert!(!effort.label().is_empty());
        }
        assert_eq!(CodexEffort::from_str("turbo"), None);

        for none in ["none", " none\n"] {
            let mut looked_up = false;
            let err = match CodexAppWorker::start_with_provider(
                Some(OsStr::new(none)),
                CodexEffort::Low,
                || {
                    looked_up = true;
                    Some(PathBuf::from("/should/never/run"))
                },
            ) {
                Ok(_) => panic!("MAKEPAD_AI_PROVIDER={none:?} must block CodexAppWorker::start"),
                Err(err) => err,
            };
            assert!(!looked_up, "no_model must short-circuit before locating codex");
            assert_eq!(err, crate::providers::NO_MODEL);
        }

        let owned = turn_dir("codex-app-spawn-fail");
        assert!(owned.is_dir());
        let err = match CodexAppWorker::spawn_inner(
            owned.join("no-such-codex"),
            Vec::new(),
            owned.clone(),
            Some(owned.clone()),
            CodexEffort::Low,
            None,
        ) {
            Ok(_) => panic!("nonexistent binary must fail to spawn"),
            Err(err) => err,
        };
        assert!(err.contains("failed to start codex app-server"), "{err}");
        assert!(!owned.exists(), "owned temp dir must be cleaned up on spawn failure");
    }

    #[cfg(unix)]
    fn recv_until(
        worker: &CodexAppWorker,
        timeout: std::time::Duration,
        mut pred: impl FnMut(u64, &CodexEvent) -> bool,
    ) -> Vec<(u64, CodexEvent)> {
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
        panic!("timed out waiting for Codex event; collected so far: {collected:?}");
    }

    #[cfg(unix)]
    #[test]
    fn mock_codex_worker_reuses_one_process_across_turns_effort_image_cancel_and_reset() {
        let work_dir = turn_dir("codex-app-mock-test");
        let script_path = work_dir.join("mock_codex.sh");
        let script = r#"#!/bin/sh
seq=0
tseq=0
tid=""
initialized=0
while IFS= read -r line; do
    case "$line" in
        *'"method":"initialize"'*)
            rest=${line#*\"id\":}
            req_id=${rest%%[!0-9]*}
            printf '{"jsonrpc":"2.0","id":%s,"result":{"userAgent":"codex-mock/0.172"}}\n' "$req_id"
            ;;
        *'"method":"initialized"'*)
            initialized=1
            ;;
        *'"method":"thread/start"'*)
            rest=${line#*\"id\":}
            req_id=${rest%%[!0-9]*}
            if [ "$initialized" != "1" ]; then
                printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32000,"message":"missing initialized notification"}}\n' "$req_id"
                continue
            fi
            seq=$((seq + 1))
            tid="thr-$$-$seq"
            printf '{"jsonrpc":"2.0","id":%s,"result":{"thread":{"id":"%s"}}}\n' "$req_id" "$tid"
            ;;
        *'"method":"turn/start"'*)
            rest=${line#*\"id\":}
            req_id=${rest%%[!0-9]*}
            erest=${line#*\"effort\":\"}
            effort=${erest%%\"*}
            tseq=$((tseq + 1))
            turn_id="turn-$$-$tseq"
            printf '{"jsonrpc":"2.0","id":%s,"result":{"turn":{"id":"%s","status":"inProgress","items":[]}}}\n' "$req_id" "$turn_id"
            case "$line" in
                *DENY_APPROVAL*)
                    printf '{"jsonrpc":"2.0","id":"cmd-1","method":"item/commandExecution/requestApproval","params":{"threadId":"%s","turnId":"%s"}}\n' "$tid" "$turn_id"
                    IFS= read -r cmd_reply || exit 1
                    case "$cmd_reply" in
                        *'"id":"cmd-1"'*'"decision":"decline"'*) ;;
                        *)
                            printf '{"jsonrpc":"2.0","method":"turn/completed","params":{"threadId":"%s","turn":{"id":"%s","status":"failed","error":{"message":"approval was not declined"}}}}\n' "$tid" "$turn_id"
                            continue
                            ;;
                    esac
                    printf '{"jsonrpc":"2.0","id":88,"method":"item/tool/call","params":{"tool":"shell"}}\n'
                    IFS= read -r tool_reply || exit 1
                    case "$tool_reply" in
                        *'"id":88'*'-32601'*) ;;
                        *)
                            printf '{"jsonrpc":"2.0","method":"turn/completed","params":{"threadId":"%s","turn":{"id":"%s","status":"failed","error":{"message":"tool call was not rejected"}}}}\n' "$tid" "$turn_id"
                            continue
                            ;;
                    esac
                    printf '{"jsonrpc":"2.0","method":"item/reasoning/summaryTextDelta","params":{"threadId":"%s","turnId":"%s","itemId":"r1","summaryIndex":0,"delta":"plan-"}}\n' "$tid" "$turn_id"
                    printf '{"jsonrpc":"2.0","method":"item/reasoning/textDelta","params":{"threadId":"%s","turnId":"%s","itemId":"r1","contentIndex":0,"delta":"ok"}}\n' "$tid" "$turn_id"
                    printf '{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"threadId":"%s","turnId":"%s","itemId":"m1","delta":"t1 pid=%s "}}\n' "$tid" "$turn_id" "$$"
                    printf '{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"threadId":"%s","turnId":"%s","itemId":"m1","delta":"effort=%s"}}\n' "$tid" "$turn_id" "$effort"
                    printf '{"jsonrpc":"2.0","method":"thread/tokenUsage/updated","params":{"threadId":"%s","turnId":"%s","tokenUsage":{"last":{"inputTokens":210,"cachedInputTokens":120,"outputTokens":45,"reasoningOutputTokens":10,"totalTokens":255},"total":{"inputTokens":210,"cachedInputTokens":120,"outputTokens":45,"reasoningOutputTokens":10,"totalTokens":255}}}}\n' "$tid" "$turn_id"
                    printf '{"jsonrpc":"2.0","method":"turn/completed","params":{"threadId":"%s","turn":{"id":"%s","status":"completed","items":[]}}}\n' "$tid" "$turn_id"
                    ;;
                *TURN2_IMAGE*)
                    prest=${line#*\"localImage\",\"path\":\"}
                    img_path=${prest%%\"*}
                    if [ -n "$img_path" ] && [ -s "$img_path" ]; then
                        printf '{"jsonrpc":"2.0","method":"item/reasoning/summaryTextDelta","params":{"threadId":"%s","turnId":"%s","itemId":"r2","summaryIndex":0,"delta":"saw-local-png"}}\n' "$tid" "$turn_id"
                        printf '{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"threadId":"%s","turnId":"%s","itemId":"m2","delta":"t2 pid=%s effort=%s path=%s"}}\n' "$tid" "$turn_id" "$$" "$effort" "$img_path"
                        printf '{"jsonrpc":"2.0","method":"turn/completed","params":{"threadId":"%s","turn":{"id":"%s","status":"completed","items":[]}}}\n' "$tid" "$turn_id"
                    else
                        printf '{"jsonrpc":"2.0","method":"turn/completed","params":{"threadId":"%s","turn":{"id":"%s","status":"failed","error":{"message":"missing staged localImage file"}}}}\n' "$tid" "$turn_id"
                    fi
                    ;;
                *WAIT_INTERRUPT*)
                    printf '{"jsonrpc":"2.0","method":"item/reasoning/summaryTextDelta","params":{"threadId":"%s","turnId":"%s","itemId":"r3","summaryIndex":0,"delta":"waiting-interrupt"}}\n' "$tid" "$turn_id"
                    while IFS= read -r int_line; do
                        case "$int_line" in
                            *'"method":"turn/interrupt"'*)
                                irest=${int_line#*\"id\":}
                                int_id=${irest%%[!0-9]*}
                                printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$int_id"
                                printf '{"jsonrpc":"2.0","method":"turn/completed","params":{"threadId":"%s","turn":{"id":"%s","status":"interrupted","items":[]}}}\n' "$tid" "$turn_id"
                                break
                                ;;
                        esac
                    done
                    ;;
                *AFTER_RESET*)
                    printf '{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"threadId":"%s","turnId":"%s","itemId":"m4","delta":"reset pid=%s tid=%s effort=%s"}}\n' "$tid" "$turn_id" "$$" "$tid" "$effort"
                    printf '{"jsonrpc":"2.0","method":"turn/completed","params":{"threadId":"%s","turn":{"id":"%s","status":"completed","items":[]}}}\n' "$tid" "$turn_id"
                    ;;
            esac
            ;;
    esac
done
"#;
        std::fs::write(&script_path, script).unwrap();

        let timeout = std::time::Duration::from_secs(5);
        let worker = CodexAppWorker::start_with_command(
            PathBuf::from("/bin/sh"),
            vec![script_path.to_string_lossy().into_owned()],
            work_dir.clone(),
            CodexEffort::Low,
        )
        .expect("spawn mock Codex child");
        let child_pid = worker.child_pid().expect("child pid");

        // 1. Wait for Ready after initialize -> initialized -> thread/start.
        let ready = recv_until(&worker, timeout, |_, ev| {
            matches!(ev, CodexEvent::Ready { .. } | CodexEvent::Error(_))
        });
        assert_eq!(
            ready,
            vec![(
                0,
                CodexEvent::Ready {
                    thread_id: format!("thr-{child_pid}-1"),
                },
            )]
        );

        // 2. Turn 1: denies approval & dynamic tool call, streams thought, text, usage, TurnDone.
        worker.send_prompt(
            1,
            CodexPrompt {
                text: "DENY_APPROVAL".to_string(),
                image_png: None,
            },
        );
        let t1 = recv_until(&worker, timeout, |turn, ev| {
            turn == 1 && matches!(ev, CodexEvent::TurnDone { .. } | CodexEvent::Error(_))
        });
        assert_eq!(
            t1,
            vec![
                (1, CodexEvent::ThoughtDelta("plan-".to_string())),
                (1, CodexEvent::ThoughtDelta("ok".to_string())),
                (1, CodexEvent::TextDelta(format!("t1 pid={child_pid} "))),
                (1, CodexEvent::TextDelta("effort=low".to_string())),
                (
                    1,
                    CodexEvent::Usage {
                        input_tokens: 210,
                        output_tokens: 45,
                        cached_tokens: 120,
                    },
                ),
                (
                    1,
                    CodexEvent::TurnDone {
                        text: format!("t1 pid={child_pid} effort=low"),
                        thought: "plan-ok".to_string(),
                    },
                ),
            ]
        );

        // 3. Effort switch (0 ms, no respawn) -> Turn 2 with staged localImage PNG.
        worker.set_effort(CodexEffort::Medium);
        let changed = recv_until(&worker, timeout, |_, ev| {
            matches!(ev, CodexEvent::EffortChanged { .. } | CodexEvent::Error(_))
        });
        assert_eq!(
            changed,
            vec![(
                0,
                CodexEvent::EffortChanged {
                    effort: CodexEffort::Medium,
                },
            )]
        );

        let png = b"\x89PNG\r\n\x1a\ncodex-local-image".to_vec();
        worker.send_prompt(
            2,
            CodexPrompt {
                text: "TURN2_IMAGE".to_string(),
                image_png: Some(png),
            },
        );
        let t2 = recv_until(&worker, timeout, |turn, ev| {
            turn == 2 && matches!(ev, CodexEvent::TurnDone { .. } | CodexEvent::Error(_))
        });
        let staged_path = match t2.last() {
            Some((2, CodexEvent::TurnDone { text, thought })) => {
                assert_eq!(thought, "saw-local-png");
                let prefix = format!("t2 pid={child_pid} effort=medium path=");
                assert!(text.starts_with(&prefix), "unexpected t2 text: {text}");
                PathBuf::from(&text[prefix.len()..])
            }
            other => panic!("expected TurnDone for turn 2, got {other:?}"),
        };
        assert!(
            !staged_path.exists(),
            "staged localImage PNG {} must be removed once turn completes",
            staged_path.display()
        );

        // 4. Turn 3: cancel mid-turn sends turn/interrupt immediately.
        worker.send_prompt(
            3,
            CodexPrompt {
                text: "WAIT_INTERRUPT".to_string(),
                image_png: None,
            },
        );
        let waiting = recv_until(&worker, timeout, |turn, ev| {
            turn == 3 && matches!(ev, CodexEvent::ThoughtDelta(_))
        });
        assert_eq!(
            waiting,
            vec![(3, CodexEvent::ThoughtDelta("waiting-interrupt".to_string()))]
        );
        worker.cancel();
        let cancelled = recv_until(&worker, timeout, |turn, ev| {
            turn == 3 && matches!(ev, CodexEvent::Cancelled | CodexEvent::Error(_))
        });
        assert_eq!(cancelled, vec![(3, CodexEvent::Cancelled)]);

        // 5. reset_session opens a new thread on the SAME warm process PID.
        worker.reset_session();
        let tid2 = format!("thr-{child_pid}-2");
        let reset = recv_until(&worker, timeout, |_, ev| {
            matches!(ev, CodexEvent::Ready { .. } | CodexEvent::Error(_))
        });
        assert_eq!(
            reset,
            vec![(
                0,
                CodexEvent::Ready {
                    thread_id: tid2.clone(),
                },
            )]
        );
        worker.send_prompt(
            4,
            CodexPrompt {
                text: "AFTER_RESET".to_string(),
                image_png: None,
            },
        );
        let t4 = recv_until(&worker, timeout, |turn, ev| {
            turn == 4 && matches!(ev, CodexEvent::TurnDone { .. } | CodexEvent::Error(_))
        });
        let expected_t4 = format!("reset pid={child_pid} tid={tid2} effort=medium");
        assert_eq!(
            t4,
            vec![
                (4, CodexEvent::TextDelta(expected_t4.clone())),
                (
                    4,
                    CodexEvent::TurnDone {
                        text: expected_t4,
                        thought: String::new(),
                    },
                ),
            ]
        );

        // 6. Drop terminates and reaps the child cleanly (zero orphans).
        drop(worker);
        let alive = std::process::Command::new("/bin/kill")
            .args(["-0", &child_pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(!alive, "child process {child_pid} must be reaped on Drop");

        let _ = std::fs::remove_dir_all(&work_dir);
    }
}
