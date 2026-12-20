//! The oracle behind an AI Hub: one chat job per round over the hub's job protocol.
//!
//! `GET /models` picks the hub (when there is more than one candidate), `POST /generate` submits
//! the dossier as a `chat` job of queue class `batch`, `GET /job/<id>` is polled until the job
//! ends (the reply is its `text`, else its text artifact) and `POST /job/<id>/cancel` gives the
//! job up on a timeout. It runs on the superoptimiser's background thread only.
//!
//! - `RELAX_SUPEROPT_AIHUB`: a hub's base URL, several separated by commas, or `auto` (the hubs
//!   this machine publishes in `~/.makepad/run/*.node`, then the default loopback ports). Plain
//!   `http://` is taken for loopback only; `https://` needs a certificate the system trusts.
//! - `RELAX_SUPEROPT_MODEL`: a text model of the hub (default `codex-cli`).
//! - `RELAX_SUPEROPT_TOKEN`: a bearer token; `RELAX_SUPEROPT_TIMEOUT_SECS` (600).
//!
//! Secrets go only where they belong: the bearer token to the URLs the user named and to the
//! hubs this machine publishes (never to a guessed port), the machine token to loopback ports a
//! hub of this machine publishes. Neither is ever printed.

use super::dossier::OptDossier;
use super::driver::SuperoptOracle;
use super::verify::VerifyFailure;
use makepad_strict_json::{self as json, Value};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const DEFAULT_MODEL: &str = "codex-cli";
/// The hub's default port, and the port of a fleet node's hub.
const DEFAULT_PORTS: [u16; 2] = [8765, 8123];
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// One submit, poll or cancel request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// A job status carries the reply and the job's log: far more than either.
const MAX_REPLY_BYTES: u64 = 64 << 20;
/// The hub's default reply budget (512 tokens) cuts a kernel off; the hub clamps this to what
/// the model's context leaves.
const MAX_TOKENS: i64 = 65_536;
/// Polls in a row that may fail (a busy hub, a dropped connection) before the job is given up.
const MAX_POLL_FAILS: u32 = 8;
const SYSTEM: &str = "You write native assembly for one function. Answer with one asm fence and optionally one JSON fence for rules and lessons. Use no tools.";

#[derive(Clone)]
struct Hub {
    base: String,
    /// named by the user or published by a hub of this machine (not a guessed port)
    trusted: bool,
}

/// An AI Hub's text model as the oracle.
pub struct AiHubOracle {
    /// None: `auto`, found at each request (the worker thread does that reading)
    bases: Option<Vec<String>>,
    model: String,
    token: Option<String>,
    timeout: Duration,
}

/// Where this machine's hubs publish their ports and their machine token.
fn run_dir() -> Option<PathBuf> {
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    env("MAKEPAD_HOME").or_else(|| env("USERPROFILE").or_else(|| env("HOME")).map(|h| h.join(".makepad"))).map(|h| h.join("run"))
}

fn published_ports() -> Vec<u16> {
    let Some(dir) = run_dir().and_then(|d| std::fs::read_dir(d).ok()) else { return Vec::new() };
    let mut ports: Vec<u16> = dir
        .flatten()
        .filter(|f| f.file_name().to_string_lossy().ends_with(".node"))
        .filter_map(|f| json::parse(&std::fs::read(f.path()).ok()?).ok()?.get("port")?.as_u64())
        .filter_map(|p| u16::try_from(p).ok().filter(|&p| p != 0))
        .collect();
    ports.sort_unstable();
    ports.dedup();
    ports
}

/// The port of a plain-http loopback URL.
fn loopback_port(base: &str) -> Option<u16> {
    let authority = base.strip_prefix("http://")?.split('/').next()?;
    let (host, port) = authority.rsplit_once(':')?;
    matches!(host, "127.0.0.1" | "localhost" | "[::1]").then(|| port.parse().ok()).flatten()
}

/// The machine token, when its file is the user's alone (it is never minted here).
fn machine_token() -> Option<String> {
    let path = run_dir()?.join("machine-token");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::metadata(&path).ok()?.permissions().mode() & 0o077 != 0 {
            return None;
        }
    }
    let token = std::fs::read_to_string(path).ok()?.trim().to_string();
    (token.len() >= 32).then_some(token)
}

/// A hub's own words, cut to one line's worth.
fn said(text: &str) -> String {
    text.chars().take(300).map(|c| if c.is_control() { ' ' } else { c }).collect()
}

struct Reply {
    status: u16,
    body: Vec<u8>,
}

impl Reply {
    /// The JSON of a 200 answer; otherwise the hub's error text.
    fn json(&self) -> Result<Value, String> {
        let value = json::parse(&self.body);
        if self.status != 200 {
            let why = value.ok().and_then(|v| v.get("error")?.as_str().map(said)).unwrap_or_default();
            return Err(format!("HTTP {} {}", self.status, why));
        }
        value.map_err(|_| "the answer is not JSON".to_string())
    }
}

impl AiHubOracle {
    /// `bases`: hub base URLs, or the single word `auto`. None: no URL at all.
    pub fn new(bases: &str, model: &str, token: Option<String>, timeout: Duration) -> Option<AiHubOracle> {
        let list: Vec<String> = bases.split(',').map(|b| b.trim().trim_end_matches('/').to_string()).filter(|b| !b.is_empty()).collect();
        if list.is_empty() {
            return None;
        }
        let auto = list.iter().any(|b| b.eq_ignore_ascii_case("auto"));
        Some(AiHubOracle { bases: (!auto).then_some(list), model: model.to_string(), token, timeout })
    }

    pub fn from_env() -> Option<AiHubOracle> {
        let var = |k: &str| std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let secs = var("RELAX_SUPEROPT_TIMEOUT_SECS").and_then(|s| s.parse().ok()).unwrap_or(600);
        AiHubOracle::new(&var("RELAX_SUPEROPT_AIHUB")?, var("RELAX_SUPEROPT_MODEL").as_deref().unwrap_or(DEFAULT_MODEL), var("RELAX_SUPEROPT_TOKEN"), Duration::from_secs(secs))
    }

    fn hubs(&self) -> Vec<Hub> {
        if let Some(bases) = &self.bases {
            return bases.iter().map(|b| Hub { base: b.clone(), trusted: true }).collect();
        }
        let published = published_ports();
        let hub = |port: u16, trusted: bool| Hub { base: format!("http://127.0.0.1:{}", port), trusted };
        let mut hubs: Vec<Hub> = published.iter().map(|&p| hub(p, true)).collect();
        hubs.extend(DEFAULT_PORTS.iter().filter(|p| !published.contains(p)).map(|&p| hub(p, false)));
        hubs
    }

    /// One request to `hub` (`body`: a POST). Err: no HTTP answer.
    fn call(&self, hub: &Hub, path: &str, body: Option<&[u8]>, timeout: Duration) -> Result<Reply, String> {
        let url = format!("{}{}", hub.base, path);
        let mut headers: Vec<(&str, String)> = vec![("Content-Type", "application/json".to_string())];
        if let Some(token) = self.token.as_ref().filter(|_| hub.trusted) {
            headers.push(("Authorization", format!("Bearer {}", token)));
        }
        if loopback_port(&hub.base).is_some_and(|port| published_ports().contains(&port)) {
            if let Some(token) = machine_token() {
                headers.push(("X-Makepad-Machine-Token", token));
            }
        }
        let headers: Vec<(&str, &str)> = headers.iter().map(|(n, v)| (*n, v.as_str())).collect();
        let request = relax_light_http::Request {
            method: if body.is_some() { "POST" } else { "GET" },
            url: &url,
            headers: &headers,
            body: body.unwrap_or(&[]),
            timeout: timeout.max(Duration::from_millis(100)),
            max_body: MAX_REPLY_BYTES,
        };
        let (response, body) = relax_light_http::fetch(&request).map_err(|e| format!("{}: {}", url, said(&e)))?;
        Ok(Reply { status: response.status, body })
    }

    /// Whether `hub` lists the model as usable.
    fn serves(&self, hub: &Hub) -> Result<(), String> {
        let models = self.call(hub, "/models", None, PROBE_TIMEOUT)?.json().map_err(|e| format!("{}: {}", hub.base, e))?;
        let model = models.get("models").and_then(Value::as_arr).and_then(|list| list.iter().find(|m| m.get("id").and_then(Value::as_str) == Some(&self.model)));
        match model {
            None => Err(format!("{}: no model `{}`", hub.base, self.model)),
            Some(m) if m.get("available").and_then(Value::as_bool) == Some(false) => Err(format!("{}: `{}` is unavailable: {}", hub.base, self.model, m.get("unavailable_reason").and_then(Value::as_str).map(said).unwrap_or_default())),
            Some(_) => Ok(()),
        }
    }

    fn pick(&self) -> Result<Hub, String> {
        let mut hubs = self.hubs();
        if hubs.len() == 1 {
            return Ok(hubs.remove(0));
        }
        let mut why = Vec::new();
        for hub in hubs {
            match self.serves(&hub) {
                Ok(()) => return Ok(hub),
                Err(e) => why.push(e),
            }
        }
        Err(format!("no AI Hub serves `{}`: {}", self.model, why.join("; ")))
    }

    fn submit(&self, hub: &Hub, prompt: String) -> Result<String, String> {
        let body = json::obj(vec![
            ("model", json::s(self.model.clone())),
            ("domain", json::s("chat")),
            ("chat_system", json::s(SYSTEM)),
            ("chat_messages", Value::Arr(vec![json::obj(vec![("role", json::s("user")), ("text", json::s(prompt))])])),
            ("max_tokens", Value::Int(MAX_TOKENS)),
            // nobody waits on this: the hub's interactive chats go first
            ("queue_class", json::s("batch")),
        ])
        .to_json();
        let reply = self.call(hub, "/generate", Some(body.as_bytes()), REQUEST_TIMEOUT)?.json().map_err(|e| format!("{}/generate: {}", hub.base, e))?;
        let id = reply.get("job_id").and_then(Value::as_str).unwrap_or_default();
        // (it goes into the next requests' paths)
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) {
            return Err(format!("{}/generate: no job: {}", hub.base, reply.get("error").and_then(Value::as_str).map(said).unwrap_or_default()));
        }
        Ok(id.to_string())
    }

    fn cancel(&self, hub: &Hub, job: &str) {
        let _ = self.call(hub, &format!("/job/{}/cancel", job), Some(b"{}"), PROBE_TIMEOUT);
    }

    /// The finished job's reply: its `text`, else its first text artifact.
    fn answer(&self, hub: &Hub, status: &Value) -> Result<String, String> {
        if let Some(text) = status.get("text").and_then(Value::as_str) {
            return Ok(text.to_string());
        }
        let path = status
            .get("artifacts")
            .and_then(Value::as_arr)
            .and_then(|all| all.iter().find(|a| a.get("content_type").and_then(Value::as_str).is_some_and(|t| t.starts_with("text/"))))
            .and_then(|a| a.get("url")?.as_str())
            .filter(|url| url.starts_with("/artifact/"))
            .ok_or("the job ended without text")?;
        let reply = self.call(hub, path, None, REQUEST_TIMEOUT)?;
        if reply.status != 200 {
            return Err(format!("{}{}: HTTP {}", hub.base, path, reply.status));
        }
        String::from_utf8(reply.body).map_err(|_| "the text artifact is not UTF-8".to_string())
    }

    /// Polls job `job` to its end, at most `self.timeout`.
    fn wait(&self, hub: &Hub, job: &str) -> Result<String, String> {
        let deadline = Instant::now() + self.timeout;
        let path = format!("/job/{}", job);
        let mut pause = Duration::from_millis(50);
        let mut fails = 0;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                self.cancel(hub, job);
                return Err(format!("no answer within {} s (job {} cancelled)", self.timeout.as_secs(), job));
            }
            std::thread::sleep(pause.min(left));
            pause = (pause * 2).min(Duration::from_secs(5));
            let reply = self.call(hub, &path, None, REQUEST_TIMEOUT.min(left));
            // a hub that did not answer, or is too busy to, is asked again
            let transient = match &reply {
                Err(e) => Some(e.clone()),
                Ok(r) if matches!(r.status, 429 | 503) => Some(format!("HTTP {}", r.status)),
                Ok(_) => None,
            };
            if let Some(why) = transient {
                fails += 1;
                if fails >= MAX_POLL_FAILS {
                    self.cancel(hub, job);
                    return Err(format!("job {} lost: {}", job, why));
                }
                continue;
            }
            fails = 0;
            let status = reply?.json().map_err(|e| format!("job {}: {}", job, e))?;
            match status.get("state").and_then(Value::as_str) {
                Some("done") => return self.answer(hub, &status),
                Some(state @ ("error" | "cancelled")) => return Err(format!("job {} {}: {}", job, state, status.get("error").and_then(Value::as_str).map(said).unwrap_or_default())),
                Some("queued" | "running" | "live") => {}
                _ => {
                    self.cancel(hub, job);
                    return Err(format!("job {}: an unknown job state", job));
                }
            }
        }
    }
}

impl SuperoptOracle for AiHubOracle {
    fn model_name(&self) -> &str {
        &self.model
    }

    fn optimize(&self, dossier: &OptDossier, feedback: Option<&VerifyFailure>) -> Result<String, String> {
        let hub = self.pick()?;
        let job = self.submit(&hub, dossier.render_prompt(feedback))?;
        self.wait(&hub, &job)
    }
}
