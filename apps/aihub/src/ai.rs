//! The AI Hub as the desktop assistant sees it: what is switched on, what
//! serves and which models are here, plus the panel's own switches. Answers
//! never carry addresses, client names, paths, account details or the hub's
//! error texts.

use crate::serve::{Phase, Published};
use crate::settings::{Backend, Settings};
use makepad_ai_hub::activity::ComputeMode;
use makepad_ai_hub::catalogue::DownloadState;
use makepad_ai_services::wire::{Risk, ServiceCall, ServiceManifest, ToolDef, ToolResult};
use makepad_strict_json::{self as json, Value};

/// The most models one `list_models` answer lists (keeps it inside the wire's data limit).
const MODELS: usize = 120;

/// What a confirmed call asks the app to do.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    Enabled(bool),
    Service(Backend, bool),
    Compute(ComputeMode),
}

pub fn manifest() -> ServiceManifest {
    let tool = |name: &str, description: &str, schema: &str, risk| ToolDef::new(name, description, schema, risk);
    ServiceManifest::new(
        "aihub",
        "AI Hub",
        "This machine's AI service: what serves, which models are downloaded, and the switches of the control panel.",
    )
    .with_tool(tool(
        "state",
        "Whether the hub is on and serving, which backends are switched on, the compute mode and any backend needing attention.",
        r#"{"type":"object","properties":{}}"#,
        Risk::Read,
    ))
    .with_tool(tool(
        "list_models",
        "The models this machine can run: kind, size, whether downloaded, downloading or busy.",
        r#"{"type":"object","properties":{"downloaded_only":{"type":"boolean"}}}"#,
        Risk::Read,
    ))
    .with_tool(tool(
        "set_enabled",
        "Turn the whole hub on or off. On starts serving every switched-on backend to the network.",
        r#"{"type":"object","properties":{"on":{"type":"boolean"}},"required":["on"]}"#,
        Risk::Destructive,
    ))
    .with_tool(tool(
        "set_service",
        "Switch one backend on or off. On shares it with other machines.",
        r#"{"type":"object","properties":{"backend":{"type":"string","enum":["claude_lan","codex_lan","claude_intake","local"]},"on":{"type":"boolean"}},"required":["backend","on"]}"#,
        Risk::Destructive,
    ))
    .with_tool(tool(
        "set_compute",
        "Choose how local models share the GPU with the person's own use.",
        r#"{"type":"object","properties":{"mode":{"type":"string","enum":["auto","ui-first","ai-first","unavailable"]}},"required":["mode"]}"#,
        Risk::Request,
    ))
}

fn backend_key(backend: Backend) -> &'static str {
    match backend {
        Backend::ClaudeLan => "claude_lan",
        Backend::CodexLan => "codex_lan",
        Backend::ClaudeIntake => "claude_intake",
        Backend::Local => "local",
    }
}

fn phase_word(phase: &Phase) -> &'static str {
    match phase {
        Phase::Off => "off",
        Phase::Starting => "starting",
        Phase::Serving => "serving",
        Phase::Stopping => "stopping",
        Phase::Failed(_) => "failed to start",
    }
}

/// The line the assistant sees beside the hub.
pub fn context_line(settings: &Settings, published: &Published) -> String {
    let on: Vec<&str> = Backend::ALL.into_iter().filter(|b| settings.service(*b).on).map(Backend::label).collect();
    format!(
        "AI Hub: {}{}; switched on: {}; {} models downloaded",
        phase_word(&published.phase),
        if settings.enabled { "" } else { " (disabled)" },
        if on.is_empty() { "nothing".into() } else { on.join(", ") },
        published.catalogue.entries.iter().filter(|e| e.on_disk).count(),
    )
}

/// The answer to `call`, and what the app is to do for it.
pub fn answer(call: &ServiceCall, settings: &Settings, published: &Published) -> (ToolResult, Option<Action>) {
    let id = call.call_id.as_str();
    let refused = |why: &str| (ToolResult::refused(id, why), None);
    let Ok(args) = json::parse(call.args.as_bytes()) else {
        return refused("arguments must be a JSON object");
    };
    let flag = |key: &str| args.get(key).and_then(Value::as_bool);
    let data = |value: Value| {
        let text = value.to_json();
        (ToolResult::ok(id, text.clone(), "").with_data(text), None)
    };
    let act = |action: Action, note: String| (ToolResult::ok(id, note, ""), Some(action));
    match call.tool.as_str() {
        "state" => {
            let services = Backend::ALL
                .into_iter()
                .map(|b| {
                    json::obj(vec![
                        ("backend", json::s(backend_key(b))),
                        ("on", Value::Bool(settings.service(b).on)),
                        ("serving", Value::Bool(published.serving.contains(&b))),
                        ("needs_attention", Value::Bool(published.notes.iter().any(|(x, _)| *x == b))),
                    ])
                })
                .collect();
            data(json::obj(vec![
                ("enabled", Value::Bool(settings.enabled)),
                ("phase", json::s(phase_word(&published.phase))),
                ("compute", json::s(settings.compute.name())),
                ("services", Value::Arr(services)),
                ("recent_clients", Value::Int(published.clients.len() as i64)),
                ("recent_failures", Value::Int(published.failed.len() as i64)),
            ]))
        }
        "list_models" => {
            let downloaded_only = flag("downloaded_only").unwrap_or(false);
            let entries: Vec<_> = published.catalogue.entries.iter().filter(|e| e.on_disk || !downloaded_only).collect();
            let models = entries
                .iter()
                .take(MODELS)
                .map(|e| {
                    let download = published.downloads.iter().find(|d| d.id == e.id).map(|d| &d.state);
                    let status = match download {
                        Some(DownloadState::Queued) => "queued",
                        Some(DownloadState::Fetching { .. }) => "downloading",
                        Some(DownloadState::Failed(_)) => "download failed",
                        None if published.working(&e.id) => "busy",
                        None if e.on_disk => "downloaded",
                        None => "not downloaded",
                    };
                    json::obj(vec![
                        ("id", json::s(e.id.clone())),
                        ("kind", json::s(e.kind)),
                        ("status", json::s(status)),
                        ("bytes", Value::Int(e.download_bytes as i64)),
                    ])
                })
                .collect();
            data(json::obj(vec![("total", Value::Int(entries.len() as i64)), ("models", Value::Arr(models))]))
        }
        "set_enabled" => match flag("on") {
            Some(on) => act(Action::Enabled(on), format!("hub switched {}", if on { "on" } else { "off" })),
            None => refused("on must be true or false"),
        },
        "set_service" => {
            let wanted = args.get("backend").and_then(Value::as_str);
            let Some(backend) = Backend::ALL.into_iter().find(|b| Some(backend_key(*b)) == wanted) else {
                return refused("backend must be claude_lan, codex_lan, claude_intake or local");
            };
            match flag("on") {
                Some(on) => act(Action::Service(backend, on), format!("{} switched {}", backend.label(), if on { "on" } else { "off" })),
                None => refused("on must be true or false"),
            }
        }
        "set_compute" => match args.get("mode").and_then(Value::as_str).and_then(ComputeMode::parse) {
            Some(mode) => act(Action::Compute(mode), format!("compute mode set to {}", mode.name())),
            None => refused("mode must be auto, ui-first, ai-first or unavailable"),
        },
        other => (ToolResult::unavailable(id, format!("aihub has no tool called {other}")), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(tool: &str, args: &str) -> ServiceCall {
        ServiceCall { call_id: "c1".into(), tool: tool.into(), args: args.into(), caller: None, origin: makepad_ai_services::CallOrigin::Conversation }
    }

    #[test]
    fn manifest_guards_the_sharing_switches() {
        let manifest = manifest();
        manifest.validate().unwrap();
        assert_eq!(manifest.tool("state").unwrap().risk, Risk::Read);
        for name in ["set_enabled", "set_service"] {
            assert_eq!(manifest.tool(name).unwrap().risk, Risk::Destructive);
        }
    }

    #[test]
    fn switches_need_exact_arguments_and_answers_keep_private_text_out() {
        let settings = Settings::default();
        let mut published = Published::default();
        published.phase = Phase::Failed("cannot bind 192.0.2.7".into());
        published.notes = vec![(Backend::Local, "no models in /tmp/cache".into())];
        published.nodes = vec!["http://192.0.2.8".into()];
        let (result, action) = answer(&call("state", "{}"), &settings, &published);
        assert!(action.is_none());
        let said = format!("{result:?}{}", context_line(&settings, &published));
        assert!(said.contains("failed to start") && !said.contains("192.0.2") && !said.contains("/tmp"), "{said}");
        let (_, action) = answer(&call("set_service", r#"{"backend":"local","on":true}"#), &settings, &published);
        assert_eq!(action, Some(Action::Service(Backend::Local, true)));
        for (tool, args) in [("set_service", r#"{"backend":"all","on":true}"#), ("set_enabled", "{}"), ("set_compute", r#"{"mode":"max"}"#)] {
            assert!(answer(&call(tool, args), &settings, &published).1.is_none(), "{tool}");
        }
    }
}
