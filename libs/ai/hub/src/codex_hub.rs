//! Codex as a fleet chat model. Each request gets an ephemeral app-server thread in a
//! private macOS sandbox. Its only inputs from the game are conversation text and images.
//! App tool calls travel back as text for the client to execute in its own game.
use crate::backend::{ArtifactData, BackendCtx, CancelToken, ContentBackend, GenerateParams, ProgressSink};
use crate::claude_cli::{self, Block};
use crate::claude_cli_calls;
use crate::providers::{cli::{CliTurn, Drained}, codex_cli::find_codex};
use crate::registry::{Domain, ModelSpec};
use crate::AssetAiError;
use makepad_strict_json::{self as json, Value};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{mpsc::Sender, OnceLock};
use std::time::{Duration, Instant};

pub const MODEL_ID: &str = "codex-cli";
pub const BACKEND: &str = MODEL_ID;
pub const CHAT_MODEL: &str = "gpt-6.3-astra";
pub const EFFORT: &str = "xhigh";
static EXE: OnceLock<PathBuf> = OnceLock::new();

pub fn enabled() -> bool {
    EXE.get().is_some()
}

pub fn model_spec() -> ModelSpec {
    ModelSpec {
        id: MODEL_ID.into(), domain: Domain::Text, backend: BACKEND.into(), available: true,
        note: Some(format!("Codex on this hub ({CHAT_MODEL}, {EFFORT}). The caller executes app tool calls.")),
        gated: false, vram_gb: None, min_vram_gb: None, min_compute_cap: None,
        license: None, files: Vec::new(), on_demand: Vec::new(), host_load: None,
    }
}

fn check_bind(addr: SocketAddr) -> Result<(), String> {
    makepad_network::fleet::lan::check_lan_bind("the Codex backend", addr)?;
    if std::env::var_os("MAKEPAD_AI_HUB_EDGE").is_some() {
        return Err("the Codex backend cannot serve the internet edge".into());
    }
    Ok(())
}

pub fn check_serving(addr: SocketAddr) -> Result<(), String> {
    check_bind(addr)?;
    enabled().then_some(()).ok_or_else(|| "Codex is not enabled on this hub".into())
}

pub fn enable(addr: SocketAddr) -> Result<ModelSpec, String> {
    check_bind(addr)?;
    if !cfg!(target_os = "macos") || !Path::new(claude_cli::SANDBOX_EXEC).is_file() {
        return Err("Codex for the LAN requires the macOS process sandbox".into());
    }
    let exe = find_app_server().ok_or("Codex CLI not found on the hub")?;
    let exe = exe.canonicalize().map_err(|e| format!("the Codex executable: {e}"))?;
    login()?;
    let _ = EXE.set(exe);
    Ok(model_spec())
}

const SIGN_IN: &str = "Sign in to Codex on the hub using its ChatGPT file login";

/// Only these two values cross the app-server's private stdio pipe. In particular a
/// refresh token, API key, ID token and login file never enter the child or its directory.
fn external_login(bytes: &[u8]) -> Result<Value, String> {
    let source = json::parse(bytes).map_err(|_| SIGN_IN)?;
    let tokens = source.get("tokens").ok_or(SIGN_IN)?;
    let field = |key| tokens.get(key).and_then(Value::as_str)
        .filter(|s| !s.is_empty() && !s.chars().any(|c| c.is_whitespace() || c.is_control())).ok_or(SIGN_IN);
    Ok(json::obj(vec![
        ("type", json::s("chatgptAuthTokens")),
        ("accessToken", json::s(field("access_token")?)),
        ("chatgptAccountId", json::s(field("account_id")?)),
    ]))
}

fn codex_home() -> Option<PathBuf> {
    std::env::var_os("CODEX_HOME").filter(|p| !p.is_empty()).map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").filter(|p| !p.is_empty()).map(|home| PathBuf::from(home).join(".codex")))
}

pub fn auth_file() -> Option<PathBuf> {
    codex_home().map(|dir| dir.join("auth.json"))
}

/// The managed app-server and standalone CLI update independently and can
/// expose different model catalogs. Both hub readers use the same server.
pub fn find_app_server() -> Option<PathBuf> {
    if std::env::var_os("CODEX_CLI_PATH").is_some() || crate::providers::no_model().is_some() {
        return find_codex();
    }
    codex_home().map(|dir| dir.join("packages/app-server-daemon/current/bin/codex"))
        .filter(|server| server.is_absolute() && server.is_file()).or_else(find_codex)
}

fn login() -> Result<Value, String> {
    external_login(&std::fs::read(auth_file().ok_or(SIGN_IN)?).map_err(|_| SIGN_IN)?)
}

fn command(exe: &Path, dir: &Path) -> Command {
    let mut cmd = Command::new(claude_cli::SANDBOX_EXEC);
    cmd.arg("-p").arg(claude_cli::SANDBOX_PROFILE)
        .arg("-D").arg(format!("TURN_DIR={}", dir.display()))
        .arg("-D").arg(format!("CLAUDE_BIN={}", exe.display()))
        .arg(exe).arg("app-server")
        .current_dir(dir.join("work")).env_clear()
        .env("HOME", dir.join("home")).env("CODEX_HOME", dir.join("home"))
        .env("TMPDIR", dir.join("tmp")).env("PATH", "/usr/bin:/bin").env("TERM", "dumb")
        // The sandbox can read the system CA bundle directly. The user keychain is outside it.
        .env("CODEX_CA_CERTIFICATE", "/etc/ssl/cert.pem");
    for setting in [
        r#"approval_policy="never""#, r#"sandbox_mode="read-only""#,
        r#"cli_auth_credentials_store="ephemeral""#, r#"web_search="disabled""#,
        r#"shell_environment_policy.inherit="none""#,
        "features.shell_tool=false", "features.view_image=false", "features.apps=false",
        "features.multi_agent=false", "features.plugins=false", "features.shell_snapshot=false",
        "check_for_update_on_startup=false",
    ] {
        cmd.arg("-c").arg(setting);
    }
    cmd
}

fn input(blocks: Vec<Block>) -> Value {
    Value::Arr(blocks.into_iter().map(|block| match block {
        Block::Text(text) => json::obj(vec![("type", json::s("text")), ("text", json::s(text))]),
        Block::Image { media_type, data } => json::obj(vec![
            ("type", json::s("image")), ("url", json::s(format!("data:{media_type};base64,{data}"))),
        ]),
    }).collect())
}

fn send(pipe: &Sender<String>, id: Option<i64>, method: &str, params: Value) -> Result<(), AssetAiError> {
    let mut fields = vec![("method", json::s(method)), ("params", params)];
    if let Some(id) = id { fields.push(("id", Value::Int(id))); }
    let mut line = json::obj(fields).to_json();
    line.push('\n');
    pipe.send(line).map_err(|_| AssetAiError::Backend("Codex closed its input".into()))
}

fn failed(message: &str) -> AssetAiError {
    AssetAiError::Backend(message.to_string())
}

/// Keep transport and account failures actionable without returning upstream text, which
/// can include conversation content, credentials, or the user's filesystem paths.
fn turn_error(error: Option<&Value>) -> AssetAiError {
    let Some(error) = error else { return failed("Codex did not complete the turn") };
    let info = error.get("codexErrorInfo");
    let reason = error.get("message").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| reason.contains(w));
    let class = match info.and_then(Value::as_str) {
        Some("usageLimitExceeded") => "The hub's Codex account has reached its usage limit",
        Some("contextWindowExceeded") => "The game conversation exceeds the Codex context window",
        Some("unauthorized") => SIGN_IN,
        Some("sandboxError") => "Codex could not start the turn in the hub sandbox",
        _ if has(&["certificate", "trust anchor", "unknownissuer", "tls handshake"]) => "Codex could not verify the provider's TLS certificate",
        _ if has(&["dns", "name resolution", "resolve host", "lookup address"]) => "Codex could not resolve the provider's address",
        _ if has(&["model"]) && has(&["not supported", "not available", "not found", "does not exist"]) => "The selected model is unavailable to this Codex app-server or account",
        _ if has(&["usage limit", "rate limit", "429"]) => "The hub's Codex account has reached a usage limit",
        _ if has(&["401", "authentication", "unauthorized"]) => SIGN_IN,
        _ if has(&["403", "forbidden"]) => "The provider refused this Codex account's request",
        _ if has(&["permission denied", "operation not permitted"]) => "The Codex runtime was refused a required operation",
        _ if has(&["connection", "connect error", "sending request", "stream disconnected"]) => "Codex could not connect to the provider",
        Some("badRequest") => "The provider refused the Codex request",
        _ => "Codex did not complete the turn",
    };
    if let Some(Value::Obj(fields)) = info {
        for (kind, details) in fields {
            if matches!(kind.as_str(), "httpConnectionFailed" | "responseStreamConnectionFailed" | "responseStreamDisconnected" | "responseTooManyFailedAttempts") {
                if let Some(status @ 100..=599) = details.get("httpStatusCode").and_then(Value::as_u64) {
                    return failed(&format!("{class} (HTTP {status})"));
                }
            }
        }
    }
    failed(class)
}

fn thread_params(work: &Path, system: &str) -> Value {
    json::obj(vec![
        ("model", json::s(CHAT_MODEL)), ("cwd", json::s(work.to_string_lossy())),
        ("config", json::obj(vec![("model_reasoning_effort", json::s(EFFORT))])),
        ("approvalPolicy", json::s("never")), ("sandbox", json::s("read-only")),
        ("ephemeral", Value::Bool(true)), ("baseInstructions", json::s(claude_cli::system_prompt(system))),
    ])
}

/// Consume only assistant answer items. In particular, intermediate reasoning and
/// commentary are never part of a game tool call. Any native action ends the turn.
fn item_text(item: &Value) -> Result<Option<&str>, AssetAiError> {
    match item.get("type").and_then(Value::as_str) {
        Some("agentMessage") if item.get("phase").and_then(Value::as_str) != Some("commentary") =>
            Ok(item.get("text").and_then(Value::as_str)),
        Some("agentMessage" | "userMessage" | "reasoning") => Ok(None),
        _ => Err(failed("Codex attempted a native action; game tools must be returned as text")),
    }
}

fn conversation(
    mut read: impl FnMut() -> Drained, pipe: &Sender<String>, dir: &Path, system: &str, blocks: Vec<Block>,
    login: Value, progress: ProgressSink, cancel: &CancelToken,
) -> Result<String, AssetAiError> {
    let init = json::obj(vec![
        ("clientInfo", json::obj(vec![("name", json::s("makepad-aihub")), ("version", json::s(env!("CARGO_PKG_VERSION")))])),
        ("capabilities", json::obj(vec![("experimentalApi", Value::Bool(true))])),
    ]);
    send(pipe, Some(1), "initialize", init)?;
    let mut login = Some(login);
    let mut blocks = Some(blocks);
    let mut expected = 1;
    let mut deadline = Instant::now() + Duration::from_secs(60);
    let mut answer = String::new();
    loop {
        cancel.check()?;
        if expected <= 4 && Instant::now() >= deadline {
            return Err(failed("Codex timed out starting the turn"));
        }
        let drained = read();
        for line in drained.lines {
            let msg = json::parse_depth(line.as_bytes(), json::TOOL_JSON_DEPTH).map_err(|_| failed("Invalid Codex app-server response"))?;
            let method = msg.get("method").and_then(Value::as_str);
            if let Some(id) = msg.get("id").filter(|id| !id.is_null()) {
                if method.is_some() {
                    return Err(failed(if method == Some("account/chatgptAuthTokens/refresh") { SIGN_IN } else {
                        "Codex requested a native tool or permission"
                    }));
                }
                if id.as_i64() != Some(expected) {
                    return Err(failed("Unexpected Codex app-server response"));
                }
                let result = msg.get("result").ok_or_else(|| failed(match expected {
                    1 => "Codex could not initialize",
                    2 => SIGN_IN,
                    3 => "Codex could not open the isolated thread",
                    _ => "Codex could not start the turn",
                }))?;
                match expected {
                    1 => {
                        send(pipe, None, "initialized", json::obj(Vec::new()))?;
                        send(pipe, Some(2), "account/login/start", login.take().ok_or_else(|| failed("Duplicate Codex login"))?)?;
                    }
                    2 => send(pipe, Some(3), "thread/start", thread_params(&dir.join("work"), system))?,
                    3 => {
                        let thread = result.get("thread").and_then(|v| v.get("id")).and_then(Value::as_str)
                            .ok_or_else(|| failed("Codex did not open a thread"))?;
                        let input = input(blocks.take().ok_or_else(|| failed("Duplicate Codex turn"))?);
                        send(pipe, Some(4), "turn/start", json::obj(vec![
                            ("threadId", json::s(thread)), ("input", input),
                            ("model", json::s(CHAT_MODEL)), ("effort", json::s(EFFORT)),
                        ]))?;
                    }
                    4 => progress(&format!("codex: {CHAT_MODEL} · {EFFORT}"), 0.1),
                    _ => return Err(failed("Unexpected Codex response after turn start")),
                }
                expected += 1;
                deadline = Instant::now() + Duration::from_secs(60);
                continue;
            }
            let Some(params) = msg.get("params") else { continue };
            match method {
                Some("item/started" | "item/completed") => {
                    let item = params.get("item").ok_or_else(|| failed("Missing Codex item"))?;
                    let text = item_text(item)?;
                    if method == Some("item/completed") {
                        if let Some(text) = text {
                            if !answer.is_empty() { answer.push('\n'); }
                            answer.push_str(text);
                        }
                    }
                }
                Some("turn/completed") => {
                    if params.get("turn").and_then(|v| v.get("status")).and_then(Value::as_str) != Some("completed") {
                        return Err(turn_error(params.get("turn").and_then(|t| t.get("error"))));
                    }
                    if answer.trim().is_empty() { return Err(failed("Codex returned an empty answer")); }
                    return Ok(if claude_cli_calls::app_has_tools(system) { claude_cli_calls::to_app_format(&answer) } else { answer });
                }
                _ => {}
            }
        }
        if drained.exited { return Err(failed("The sandboxed Codex app-server exited")); }
        std::thread::sleep(Duration::from_millis(15));
    }
}

// This handle owns no session. Each call creates its own child, pipes, private home and work tree.
struct CodexBackend;

/// The cloud service supplies the compute; the LAN hub runs one isolated process per turn.
#[cfg(feature = "server")]
pub(crate) fn worker_count() -> usize {
    std::env::var("MAKEPAD_ASSET_AI_CODEX_LANES").ok()
        .and_then(|v| v.trim().parse::<std::num::NonZeroUsize>().ok())
        .map_or(8, |n| n.get())
}

pub fn create_backend(model_id: &str) -> Result<Box<dyn ContentBackend>, AssetAiError> {
    if model_id != MODEL_ID || !enabled() {
        return Err(AssetAiError::Unavailable("Codex is not enabled on this hub".into()));
    }
    Ok(Box::new(CodexBackend))
}

impl ContentBackend for CodexBackend {
    fn model_id(&self) -> &str { MODEL_ID }

    fn ensure_loaded(&mut self, _ctx: &mut BackendCtx) -> Result<(), AssetAiError> {
        enabled().then_some(()).ok_or_else(|| AssetAiError::Unavailable("Codex is not enabled on this hub".into()))
    }

    fn holds_gpu_between_jobs(&self) -> bool { false }

    #[cfg(feature = "server")]
    fn concurrent(&self) -> Option<Box<dyn crate::backend::ConcurrentBackend>> { Some(Box::new(CodexBackend)) }

    fn generate(&mut self, params: &GenerateParams, progress: ProgressSink, cancel: &CancelToken) -> Result<Vec<ArtifactData>, AssetAiError> {
        self.generate_streamed(params, progress, &mut |_| {}, cancel)
    }

    fn generate_streamed(&mut self, params: &GenerateParams, progress: ProgressSink, on_text: &mut dyn FnMut(&str), cancel: &CancelToken) -> Result<Vec<ArtifactData>, AssetAiError> {
        run_turn(params, progress, on_text, cancel)
    }
}

#[cfg(feature = "server")]
impl crate::backend::ConcurrentBackend for CodexBackend {
    fn generate_streamed(&self, params: &GenerateParams, progress: ProgressSink, on_text: &mut dyn FnMut(&str), _serving: crate::backend::ServingSink, cancel: &CancelToken) -> Result<Vec<ArtifactData>, AssetAiError> {
        run_turn(params, progress, on_text, cancel)
    }
}

fn run_turn(params: &GenerateParams, progress: ProgressSink, on_text: &mut dyn FnMut(&str), cancel: &CancelToken) -> Result<Vec<ArtifactData>, AssetAiError> {
    cancel.check()?;
    if params.target_domain != "chat" { return Err(AssetAiError::Params("Codex takes chat turns only".into())); }
    let exe = EXE.get().ok_or_else(|| AssetAiError::Unavailable("Codex is not enabled on this hub".into()))?;
    let blocks = claude_cli::render_blocks(&params.chat_messages).map_err(AssetAiError::Params)?;
    let login = login().map_err(AssetAiError::Unavailable)?;
    let dir = claude_cli::make_turn_dir(BACKEND).map_err(AssetAiError::Io)?;
    progress("codex: starting", 0.02);
    let (mut child, pipe) = CliTurn::spawn_live(command(exe, &dir), "Codex", Some(dir.clone())).map_err(AssetAiError::Backend)?;
    let reply = conversation(|| child.drain(), &pipe, &dir, &params.chat_system, blocks, login, progress, cancel);
    drop(pipe);
    child.kill_group();
    let reply = reply?;
    on_text(&reply);
    progress("done", 1.0);
    Ok(vec![ArtifactData { content_type: "text/plain; charset=utf-8", ext: "txt", bytes: reply.into_bytes() }])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_short_lived_chatgpt_login_goes_to_the_ephemeral_server() {
        let spec = model_spec();
        assert_eq!(spec.id, "codex-cli");
        let note = spec.note.unwrap();
        assert!(note.contains(CHAT_MODEL) && note.contains(EFFORT));
        let auth = br#"{"OPENAI_API_KEY":"unused","tokens":{"access_token":"access","account_id":"account","refresh_token":"unused","id_token":"unused"}}"#;
        assert_eq!(external_login(auth).unwrap(), json::obj(vec![
            ("type", json::s("chatgptAuthTokens")), ("accessToken", json::s("access")), ("chatgptAccountId", json::s("account")),
        ]));
        for invalid in [br#"{"OPENAI_API_KEY":"unused"}"#.as_slice(), br#"{"tokens":{"access_token":"access","account_id":""}}"#] {
            assert!(external_login(invalid).is_err());
        }
    }

    #[test]
    fn hub_turn_uses_only_its_private_home_and_app_controlled_text_tools() {
        let dir = Path::new("turn");
        let cmd = command(Path::new("codex"), dir);
        assert_eq!(cmd.get_program(), claude_cli::SANDBOX_EXEC);
        assert_eq!(cmd.get_current_dir(), Some(dir.join("work").as_path()));
        let args = cmd.get_args().map(|arg| arg.to_string_lossy()).collect::<Vec<_>>();
        for required in ["app-server", "features.shell_tool=false", "features.view_image=false", "features.apps=false", r#"web_search="disabled""#] {
            assert!(args.iter().any(|arg| arg == required));
        }
        let vars = cmd.get_envs().filter_map(|(name, val)| val.map(|v| (name.to_str().unwrap(), PathBuf::from(v)))).collect::<std::collections::BTreeMap<_,_>>();
        assert_eq!(vars.get("CODEX_HOME"), Some(&dir.join("home")));
        assert_eq!(vars.get("HOME"), Some(&dir.join("home")));
        assert_eq!(vars.get("CODEX_CA_CERTIFICATE"), Some(&PathBuf::from("/etc/ssl/cert.pem")));
        assert_eq!(vars.len(), 6);
        let params = thread_params(dir, "You can emit <tool_call> blocks.");
        assert_eq!(params.get("ephemeral").and_then(Value::as_bool), Some(true));
        assert_eq!(params.get("sandbox").and_then(Value::as_str), Some("read-only"));
        assert!(params.get("baseInstructions").and_then(Value::as_str).unwrap().contains(claude_cli_calls::CONTRACT));
    }

    #[test]
    fn one_turn_sends_the_game_history_and_converts_only_the_final_tool_call() {
        let lines = [
            r#"{"id":1,"result":{}}"#, r#"{"id":2,"result":{"type":"chatgptAuthTokens"}}"#,
            r#"{"id":3,"result":{"thread":{"id":"fresh"}}}"#, r#"{"id":4,"result":{"turn":{"id":"turn"}}}"#,
            r#"{"method":"item/completed","params":{"item":{"type":"agentMessage","phase":"commentary","text":"planning"}}}"#,
            r#"{"method":"item/completed","params":{"item":{"type":"agentMessage","phase":"final_answer","text":"<tool_call>{\"name\":\"world.spawn\",\"arguments\":{\"x\":3}}</tool_call>"}}}"#,
            r#"{"method":"turn/completed","params":{"turn":{"status":"completed"}}}"#,
        ];
        let read = || Drained { lines: lines.iter().map(|line| line.to_string()).collect(), exited: true };
        let (send, receive) = std::sync::mpsc::channel();
        let reply = conversation(read, &send, Path::new("turn"), "Use <tool_call> blocks.", vec![Block::Text("Build".into())],
            json::obj(Vec::new()), &mut |_, _| {}, &CancelToken::new()).unwrap();
        assert_eq!(crate::local_llm::parse_tool_call(&reply).unwrap(), ("world.spawn".to_owned(), vec![("x".into(), "3".into())]));
        assert!(!reply.contains("planning"));
        let requests: Vec<_> = receive.try_iter().map(|line| json::parse(line.as_bytes()).unwrap()).collect();
        let methods: Vec<_> = requests.iter().map(|r| r.get("method").unwrap().as_str().unwrap()).collect();
        assert_eq!(methods, ["initialize", "initialized", "account/login/start", "thread/start", "turn/start"]);
        let thread = requests[3].get("params").unwrap();
        assert_eq!(thread.get("model").and_then(Value::as_str), Some("gpt-6.3-astra"));
        assert_eq!(thread.get("config").unwrap().get("model_reasoning_effort").and_then(Value::as_str), Some("xhigh"));
        let turn = requests[4].get("params").unwrap();
        assert_eq!(turn.get("model"), thread.get("model"));
        assert_eq!(turn.get("effort").and_then(Value::as_str), Some("xhigh"));
        assert_eq!(turn.get("threadId").and_then(Value::as_str), Some("fresh"));
        assert_eq!(turn.get("input").and_then(Value::as_arr).unwrap()[0].get("text").and_then(Value::as_str), Some("Build"));
    }

    #[test]
    fn provider_failures_identify_the_problem_without_echoing_upstream_data() {
        let error = json::parse(br#"{"message":"sending request with private content","codexErrorInfo":{"httpConnectionFailed":{"httpStatusCode":503}}}"#).unwrap();
        assert_eq!(turn_error(Some(&error)), failed("Codex could not connect to the provider (HTTP 503)"));
        let error = json::parse(br#"{"message":"private content","codexErrorInfo":"usageLimitExceeded"}"#).unwrap();
        assert_eq!(turn_error(Some(&error)), failed("The hub's Codex account has reached its usage limit"));
    }

    #[test]
    fn game_images_follow_their_history_and_native_items_are_refused() {
        let content = input(vec![
            Block::Text("[user]\nbuild".into()), Block::Image { media_type: "image/png", data: "aA==".into() },
            Block::Text("[tool result]\na car".into()),
        ]);
        let items = content.as_arr().unwrap();
        assert_eq!(items[1].get("url").and_then(Value::as_str), Some("data:image/png;base64,aA=="));
        assert_eq!(items[2].get("text").and_then(Value::as_str), Some("[tool result]\na car"));
        for native in ["commandExecution", "fileChange", "mcpToolCall", "dynamicToolCall", "webSearch", "collabAgentToolCall"] {
            assert!(item_text(&json::obj(vec![("type", json::s(native))])).is_err());
        }
        let item = |kind, phase| json::obj(vec![("type", json::s(kind)), ("phase", json::s(phase)), ("text", json::s("answer"))]);
        assert_eq!(item_text(&item("agentMessage", "final_answer")).unwrap(), Some("answer"));
        assert_eq!(item_text(&item("reasoning", "")).unwrap(), None);
        assert_eq!(item_text(&item("agentMessage", "commentary")).unwrap(), None);
    }
}
