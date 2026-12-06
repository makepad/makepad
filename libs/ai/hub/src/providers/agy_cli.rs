//! The Antigravity CLI (`agy`) as a chat provider: one headless print-mode
//! process per turn, one stream-json user message on stdin, NDJSON events
//! back, `--conversation <id>` across turns (verified live, agy 1.5.20).
//!
//! Chat-only. agy has no "no tools" switch and advertises its whole tool set
//! on every run, so each turn is closed twice:
//! - a `PreToolUse` hook in the turn's private directory
//!   (`.agents/hooks.json`) denies every tool. It is the only one of the two
//!   that reaches web search, subagents and timers, and a hook that fails to
//!   run denies as well;
//! - session `--settings` with deny rules for commands, files, URLs and MCP.
//!
//! As a backstop, a tool step that reports anything but an error ends the
//! turn and kills the process: that call was not refused.
//!
//! What this does NOT isolate: agy runs on the person's own home (its login
//! is in the system keychain), so their global rules, plugins, hooks and MCP
//! servers still load, and agy keeps the conversation in its history. That is
//! enough for the person's own chat on their own machine and not for serving
//! anyone else.
//!
//! agy has no system prompt flag either: the system block heads the message,
//! on the first turn and again whenever it changes. Its stream input takes
//! text only, so pictures are refused (the trait's default).

use crate::chat_wire::{ProviderAvailability, ProviderKind};
use crate::providers::claude::build_prompt_only;
use crate::providers::cli::{categorize_cli_error, cli_command, find_cli, turn_dir, CliTurn};
use crate::providers::provider::{ChatProvider, ProviderEvent, TurnInput};
use makepad_strict_json::{self as json, Value};
use std::path::{Path, PathBuf};

/// Session settings for every turn (`--settings`, never saved by agy).
/// On Windows, terminal sandboxing requires AppContainer (Windows 11 24H2+) and
/// fails on older builds; every tool is still denied twice (below and by the
/// PreToolUse hook) and any non-error tool step kills the turn.
#[cfg(not(windows))]
pub const LOCKDOWN_SETTINGS: &str = concat!(
    r#"{"toolPermission":"strict","agentMode":"","enableTerminalSandbox":true,"allowNonWorkspaceAccess":false,"#,
    r#""permissions":{"allow":[],"deny":["command(*)","unsandboxed(*)","read_file(*)","read_file(/)","#,
    r#""write_file(*)","write_file(/)","read_url(*)","execute_url(*)","mcp(*)"]}}"#
);
#[cfg(windows)]
pub const LOCKDOWN_SETTINGS: &str = concat!(
    r#"{"toolPermission":"strict","agentMode":"","enableTerminalSandbox":false,"allowNonWorkspaceAccess":false,"#,
    r#""permissions":{"allow":[],"deny":["command(*)","unsandboxed(*)","read_file(*)","read_file(/)","#,
    r#""write_file(*)","write_file(/)","read_url(*)","execute_url(*)","mcp(*)"]}}"#
);

/// JSON body returned by the PreToolUse deny-every-tool hook.
const DENY_RESPONSE: &str = r#"{"decision":"deny","reason":"chat only: tools are disabled"}"#;

/// The hook command: print the refusal. On Windows, printing from a file via
/// `type` avoids `cmd /c` quote-mangling of inline JSON.
#[cfg(not(windows))]
const DENY_COMMAND: &str = r#"cat >/dev/null; printf %s '{"decision":"deny","reason":"chat only: tools are disabled"}'"#;
#[cfg(windows)]
const DENY_COMMAND: &str = r#"type .agents\deny.json"#;

/// Heads the system block, so the model does not spend the turn on tools
/// that will all be refused.
const CHAT_ONLY: &str = "This is a chat-only session: every built-in tool of yours is disabled, \
so never call one. Answer in your reply text, following the instructions below.";

/// The public error for a turn in which a tool call was not refused.
const TOOL_RAN: &str = "agy used a tool in a chat-only turn; the turn was stopped";

#[derive(Default)]
pub struct ParseState {
    pub collected: String,
    /// The CLI's conversation id, for `--conversation`.
    pub session_id: Option<String>,
    /// The step the collected text last came from.
    step: Option<u64>,
}

pub struct AgyCliChatProvider {
    cli: Option<PathBuf>,
    model: Option<String>,
    resume: Option<String>,
    /// The system block the resumed conversation already holds.
    sent_system: String,
    /// The turn, its parser, and the system block it runs under.
    turn: Option<(CliTurn, ParseState, String)>,
}

impl AgyCliChatProvider {
    pub fn new(model: Option<String>) -> AgyCliChatProvider {
        AgyCliChatProvider { cli: find_agy(), model, resume: None, sent_system: String::new(), turn: None }
    }
}

/// `AGY_CLI_PATH`, else `agy` on `$PATH` or in its installer's dir.
pub fn find_agy() -> Option<PathBuf> {
    find_cli(
        "AGY_CLI_PATH",
        "agy",
        &[
            "~/.local/bin/agy",
            "%LOCALAPPDATA%/agy/bin/agy",
            "%LOCALAPPDATA%/Programs/Antigravity/bin/agy",
            "%LOCALAPPDATA%/Antigravity/bin/agy",
            "%APPDATA%/npm/agy",
            "~/.antigravity/bin/agy",
        ],
    )
}

/// Path to the session settings file written by [`write_lockdown`]. Passing a
/// file path rather than inline JSON avoids `cmd.exe` mangling quotes/commas
/// when `agy` is launched through a Windows `.cmd` wrapper.
pub fn settings_path(cwd: &Path) -> PathBuf {
    cwd.join(".agents").join("session-settings.json")
}

/// argv after the executable, pure for testing. `-p=` is the empty prompt
/// flag: the message arrives on stdin as stream-json, so chat content never
/// shows in a process listing. Never `--agent`.
pub fn build_args(model: &Option<String>, resume: &Option<String>) -> Vec<String> {
    build_args_with_settings(model, resume, LOCKDOWN_SETTINGS)
}

/// [`build_args`] with an explicit `--settings` argument (either inline JSON or
/// [`settings_path`]).
pub fn build_args_with_settings(model: &Option<String>, resume: &Option<String>, settings: &str) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-p=".into(),
        "--input-format".into(),
        "stream-json".into(),
        "--output-format".into(),
        "stream-json".into(),
    ];
    #[cfg(not(windows))]
    args.push("--sandbox".into());
    args.push("--disable-slash-commands".into());
    args.push("--settings".into());
    args.push(settings.into());
    if let Some(m) = model {
        args.push("--model".into());
        args.push(m.clone());
    }
    if let Some(r) = resume {
        args.push("--conversation".into());
        args.push(r.clone());
    }
    args
}

/// Write the deny-every-tool hook and session settings file into the turn's directory.
pub fn write_lockdown(cwd: &Path) -> std::io::Result<()> {
    let handler = json::obj(vec![("type", json::s("command")), ("command", json::s(DENY_COMMAND))]);
    let group = json::obj(vec![("matcher", json::s("*")), ("hooks", Value::Arr(vec![handler]))]);
    let hooks = json::obj(vec![("chat-only", json::obj(vec![("PreToolUse", Value::Arr(vec![group]))]))]);
    let dir = cwd.join(".agents");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("deny.json"), DENY_RESPONSE)?;
    std::fs::write(dir.join("hooks.json"), hooks.to_json())?;
    std::fs::write(settings_path(cwd), LOCKDOWN_SETTINGS)
}

/// The turn's text: the system block when the conversation does not hold it
/// yet, the volatile context, then the new messages.
pub fn render_turn(input: &TurnInput, resuming: bool, sent_system: &str) -> String {
    let mut out = String::new();
    if !resuming || input.system != sent_system {
        out.push_str(&format!("[system]\n{CHAT_ONLY}\n{}\n\n", input.system));
    }
    if !input.dynamic_context.is_empty() {
        out.push_str(&format!("[context]\n{}\n\n", input.dynamic_context));
    }
    out.push_str(&build_prompt_only(input, resuming));
    out
}

/// The stdin line of one turn.
pub fn stdin_line(text: &str) -> String {
    let message = json::obj(vec![("content", json::s(text))]);
    let mut line = json::obj(vec![("event", json::s("user")), ("message", message)]).to_json();
    line.push('\n');
    line
}

/// One stream-json line → events; `done` when the turn ended.
pub fn parse_line(v: &Value, state: &mut ParseState) -> (Vec<ProviderEvent>, bool) {
    let mut events = Vec::new();
    match v.get("event").and_then(Value::as_str) {
        Some("init") => {
            if let Some(id) = v.get("conversation_id").and_then(Value::as_str).filter(|id| !id.is_empty()) {
                state.session_id = Some(id.to_string());
            }
        }
        Some("step_update") => {
            let Some(step) = v.get("step_update") else { return (events, false) };
            let field = |name: &str| step.get(name).and_then(Value::as_str).unwrap_or("");
            let tool = matches!(field("step_type"), "tool" | "subagent")
                || step.get("tool_name").is_some()
                || step.get("subagent_info").is_some();
            if tool {
                if !matches!(field("state"), "ACTIVE" | "ERROR") {
                    eprintln!("chat agy: tool {:?} was not refused; stopping the turn", field("tool_name"));
                    events.push(ProviderEvent::Error(TOOL_RAN.to_string()));
                    return (events, true);
                }
            } else if field("step_type") == "agent_response" && !field("text_delta").is_empty() {
                let index = step.get("step_index").and_then(Value::as_u64);
                let mut text = String::new();
                // A reply after a refused tool call starts on its own line.
                if state.step != index && !state.collected.is_empty() && !state.collected.ends_with('\n') {
                    text.push('\n');
                }
                state.step = index;
                text.push_str(field("text_delta"));
                state.collected.push_str(&text);
                events.push(ProviderEvent::Delta(text));
            }
        }
        Some("result") => {
            let result = v.get("result");
            let field = |name: &str| result.and_then(|r| r.get(name)).and_then(Value::as_str).unwrap_or("");
            if field("status") == "SUCCESS" {
                if !field("conversation_id").is_empty() {
                    state.session_id = Some(field("conversation_id").to_string());
                }
                let text = if state.collected.is_empty() { field("response").to_string() } else { state.collected.clone() };
                events.push(ProviderEvent::Done { text });
            } else {
                let error = field("error");
                events.push(ProviderEvent::Error(if error.is_empty() { "agy turn failed" } else { error }.to_string()));
            }
            return (events, true);
        }
        _ => {}
    }
    (events, false)
}

/// A signed-out agy prints this as plain text, then waits a minute for a
/// pasted code that cannot come.
fn asks_for_login(line: &str) -> bool {
    line.starts_with("Authentication required")
}

impl ChatProvider for AgyCliChatProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::AgyCli
    }

    fn availability(&mut self) -> ProviderAvailability {
        match &self.cli {
            Some(p) => ProviderAvailability::Available {
                model: self.model.clone().unwrap_or_else(|| "agy".to_string()),
                detail: p.display().to_string(),
            },
            None => ProviderAvailability::Unavailable {
                reason: super::unavailable_reason("agy CLI not found on this host (set AGY_CLI_PATH or install agy)"),
            },
        }
    }

    fn begin_turn(&mut self, input: &TurnInput) -> Result<(), String> {
        if self.turn.is_some() {
            return Err("a turn is already in flight".to_string());
        }
        let Some(cli) = self.cli.clone() else {
            return Err(super::unavailable_reason("agy CLI not found"));
        };
        let prompt = render_turn(input, self.resume.is_some(), &self.sent_system);
        let cwd = turn_dir("agy");
        // No hook, no turn.
        if let Err(e) = write_lockdown(&cwd) {
            let _ = std::fs::remove_dir_all(&cwd);
            return Err(format!("failed to lock down agy: {e}"));
        }
        let mut command = cli_command(&cli, &cwd);
        let settings = settings_path(&cwd).to_string_lossy().into_owned();
        command.args(build_args_with_settings(&self.model, &self.resume, &settings));
        let turn = CliTurn::spawn(command, Some(stdin_line(&prompt)), "agy", Some(cwd))?;
        self.turn = Some((turn, ParseState::default(), input.system.clone()));
        Ok(())
    }

    fn poll(&mut self) -> Vec<ProviderEvent> {
        let Some((cli, parse, _)) = self.turn.as_mut() else {
            return Vec::new();
        };
        let mut events = Vec::new();
        let mut succeeded = false;
        // The process must not run on: a tool got through, or it waits for a login.
        let mut kill = false;
        let drained = cli.drain();
        for line in drained.lines {
            if cli.finished {
                break;
            }
            let (mut evs, done) = match json::parse(line.as_bytes()) {
                Ok(v) => parse_line(&v, parse),
                Err(_) if asks_for_login(&line) => {
                    kill = true;
                    (vec![ProviderEvent::Error("authentication required".to_string())], true)
                }
                Err(_) => continue,
            };
            for ev in &mut evs {
                match ev {
                    ProviderEvent::Error(raw) if raw == TOOL_RAN => kill = true,
                    // Vendor error text → fixed public category; the raw
                    // message goes to the server log only.
                    ProviderEvent::Error(raw) => *raw = categorize_cli_error("agy", raw, false),
                    ProviderEvent::Done { .. } => succeeded = true,
                    _ => {}
                }
            }
            events.append(&mut evs);
            if done {
                cli.finished = true;
            }
        }
        if drained.exited && !cli.finished {
            events.push(ProviderEvent::Error(cli.exit_error("agy")));
            cli.finished = true;
        }
        if cli.finished {
            if let Some((cli, parse, system)) = self.turn.take() {
                if succeeded {
                    self.resume = parse.session_id;
                    self.sent_system = system;
                } else {
                    // The next turn starts over from the whole history.
                    self.resume = None;
                }
                if kill {
                    cli.kill_group();
                } else {
                    cli.wait();
                }
            }
        }
        events
    }

    fn cancel(&mut self) {
        if let Some((cli, ..)) = self.turn.take() {
            cli.kill_group();
        }
    }

    fn reset_conversation(&mut self) {
        self.cancel();
        self.resume = None;
    }
}

impl Drop for AgyCliChatProvider {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat_wire::{ChatMessage, ChatRole};

    #[test]
    fn argv_is_locked_down_and_carries_no_prompt() {
        let args = build_args(&Some("gemini-3.8-flash-low".into()), &Some("c9".into()));
        // The empty `-p=`: the message is stdin's, never a process listing's.
        assert_eq!(args[0], "-p=");
        for pair in [
            ["--input-format", "stream-json"],
            ["--output-format", "stream-json"],
            ["--settings", LOCKDOWN_SETTINGS],
            ["--model", "gemini-3.8-flash-low"],
            ["--conversation", "c9"],
        ] {
            assert!(args.windows(2).any(|w| w == pair), "{pair:?} is missing");
        }
        assert!(args.iter().any(|a| a == "--disable-slash-commands"));
        #[cfg(not(windows))]
        assert!(args.iter().any(|a| a == "--sandbox"));
        #[cfg(windows)]
        assert!(!args.iter().any(|a| a == "--sandbox"));
        for banned in ["--agent", "--dangerously-skip-permissions", "--add-dir", "--mode"] {
            assert!(!args.iter().any(|a| a == banned), "{banned} must never be passed");
        }
        let bare = build_args(&None, &None);
        assert!(!bare.iter().any(|a| a == "--model" || a == "--conversation"));
        let settings = json::parse(LOCKDOWN_SETTINGS.as_bytes()).expect("agy must be able to read the settings");
        assert_eq!(settings.get("toolPermission").and_then(Value::as_str), Some("strict"));
        #[cfg(windows)]
        assert_eq!(settings.get("enableTerminalSandbox").and_then(Value::as_bool), Some(false));
        #[cfg(not(windows))]
        assert_eq!(settings.get("enableTerminalSandbox").and_then(Value::as_bool), Some(true));
        let file_args = build_args_with_settings(&None, &None, "/tmp/session-settings.json");
        assert!(file_args.windows(2).any(|w| w == ["--settings", "/tmp/session-settings.json"]));
    }

    #[test]
    fn every_turn_directory_denies_every_tool() {
        let dir = turn_dir("agy-lockdown-test");
        write_lockdown(&dir).unwrap();
        let text = std::fs::read(dir.join(".agents/hooks.json")).unwrap();
        let hooks = json::parse(&text).unwrap();
        let Some(Value::Arr(groups)) = hooks.get("chat-only").and_then(|h| h.get("PreToolUse")) else {
            panic!("no PreToolUse group")
        };
        assert_eq!(groups[0].get("matcher").and_then(Value::as_str), Some("*"), "the hook must match every tool");
        let saved_settings = std::fs::read(settings_path(&dir)).unwrap();
        let parsed_settings = json::parse(&saved_settings).expect("session-settings.json must parse");
        assert_eq!(parsed_settings.get("toolPermission").and_then(Value::as_str), Some("strict"));
        // What the hook prints is what agy obeys.
        #[cfg(unix)]
        {
            let out = std::process::Command::new("/bin/sh").args(["-c", DENY_COMMAND]).stdin(std::process::Stdio::null()).output().unwrap();
            let answer = json::parse(&out.stdout).expect("the hook must print JSON");
            assert_eq!(answer.get("decision").and_then(Value::as_str), Some("deny"));
        }
        #[cfg(windows)]
        {
            let out = std::process::Command::new("cmd")
                .current_dir(&dir)
                .args(["/c", DENY_COMMAND])
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            let answer = json::parse(&out.stdout).expect("Windows cmd /c hook must print valid JSON");
            assert_eq!(answer.get("decision").and_then(Value::as_str), Some("deny"));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_system_block_travels_once_until_it_changes() {
        let mut input = TurnInput::new("be terse", vec![ChatMessage::new(ChatRole::User, "hi")]);
        input.dynamic_context = "world: empty".into();
        let first = render_turn(&input, false, "");
        assert!(first.starts_with("[system]\n") && first.contains("be terse") && first.contains(CHAT_ONLY));
        assert!(first.ends_with("[context]\nworld: empty\n\n[user]\nhi\n"));
        input.messages.push(ChatMessage::new(ChatRole::Assistant, "hello"));
        input.messages.push(ChatMessage::new(ChatRole::User, "again"));
        let next = render_turn(&input, true, "be terse");
        assert_eq!(next, "[context]\nworld: empty\n\n[user]\nagain\n");
        assert!(render_turn(&input, true, "be verbose").starts_with("[system]\n"), "a changed system block is sent again");
        let line = stdin_line(&first);
        assert_eq!(line.matches('\n').count(), 1, "one message is one line");
        let v = json::parse(line.trim_end().as_bytes()).unwrap();
        assert_eq!(v.get("event").and_then(Value::as_str), Some("user"));
        assert_eq!(v.get("message").and_then(|m| m.get("content")).and_then(Value::as_str), Some(first.as_str()));
    }

    fn feed(lines: &[&str]) -> (Vec<ProviderEvent>, bool, ParseState) {
        let mut state = ParseState::default();
        let (mut all, mut ended) = (Vec::new(), false);
        for line in lines {
            let (events, done) = parse_line(&json::parse(line.as_bytes()).unwrap(), &mut state);
            all.extend(events);
            ended |= done;
        }
        (all, ended, state)
    }

    #[test]
    fn the_live_event_shapes_parse() {
        // Trimmed from agy 1.5.20.
        let (events, ended, state) = feed(&[
            r#"{"event":"init","conversation_id":"c-1","init":{"model":"m","tools":["run_command"]}}"#,
            r#"{"event":"step_update","step_update":{"conversation_id":"c-1","step_index":0,"state":"DONE","step_type":"user_input"}}"#,
            r#"{"event":"step_update","step_update":{"step_index":1,"state":"ACTIVE","step_type":"agent_response","text_delta":"Looking."}}"#,
            r#"{"event":"step_update","step_update":{"step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"search_web"}}"#,
            r#"{"event":"step_update","step_update":{"step_index":2,"state":"ERROR","step_type":"tool","tool_name":"search_web"}}"#,
            r#"{"event":"step_update","step_update":{"step_index":3,"state":"ACTIVE","step_type":"agent_response","text_delta":"po"}}"#,
            r#"{"event":"step_update","step_update":{"step_index":3,"state":"DONE","step_type":"agent_response","text_delta":"ng"}}"#,
            r#"{"event":"result","result":{"conversation_id":"c-1","status":"SUCCESS","response":"pong\n"}}"#,
        ]);
        assert!(ended);
        assert_eq!(state.session_id.as_deref(), Some("c-1"));
        let text: String = events.iter().filter_map(|e| match e {
            ProviderEvent::Delta(t) => Some(t.as_str()),
            _ => None,
        }).collect();
        assert_eq!(text, "Looking.\npong", "a refused tool call is silent and the replies stay apart");
        assert!(matches!(events.last(), Some(ProviderEvent::Done { text }) if text == "Looking.\npong"));
        let (events, ended, _) = feed(&[r#"{"event":"result","result":{"status":"SUCCESS","response":"whole"}}"#]);
        assert!(ended && matches!(&events[..], [ProviderEvent::Done { text }] if text == "whole"));
        let (events, ended, _) = feed(&[r#"{"event":"result","result":{"status":"ERROR","error":"quota"}}"#]);
        assert!(ended && matches!(&events[..], [ProviderEvent::Error(e)] if e == "quota"));
        assert!(asks_for_login("Authentication required. Please visit the URL to log in:"));
    }

    #[test]
    fn a_tool_that_was_not_refused_ends_the_turn() {
        for line in [
            r#"{"event":"step_update","step_update":{"step_index":2,"state":"DONE","step_type":"tool","tool_name":"search_web"}}"#,
            r#"{"event":"step_update","step_update":{"step_index":3,"state":"DONE","step_type":"subagent","tool_name":"invoke_subagent"}}"#,
            r#"{"event":"step_update","step_update":{"step_index":4,"state":"DONE","step_type":"new_kind","tool_name":"run_command"}}"#,
        ] {
            let (events, ended, _) = feed(&[line]);
            assert!(ended && matches!(&events[..], [ProviderEvent::Error(e)] if e == TOOL_RAN), "{line}");
        }
    }
}
