//! Port 5004: [`AiosGate`], the guest's only way to the host's AI services (the AiBus broker).
//!
//! Wire, both ways: a 4-byte little-endian length, then that many bytes of UTF-8 JSON. A
//! length of zero or above [`MAX_AIOS_FRAME_BYTES`] resets the stream from the length alone.
//!
//! A request is one object with exactly these members:
//! `{"req_id":"1","bearer_token":"..","service":"files","tool":"list","args":{..}}`.
//! A reply is `{"req_id":"1","ok":<value>}` or `{"req_id":"1","err":"<message>","code":"<code>"}`,
//! with `req_id` null when the request had none the gate could read.
//!
//! The gate lets through only the services of [`ALLOWED_AIOS_SERVICES`], and forwards its own
//! re-serialization of the arguments it checked (keys sorted), never the guest's text. Its
//! error messages are fixed strings, so none of them can carry the bearer token. It does not
//! verify the token or grant anything: that is the [`AiosTarget`]'s job.
//!
//! A call may wait on the user (a confirmation), so it runs on the stream's own worker thread,
//! never on the thread that pumps the VM's devices. A stream has one call in flight; further
//! requests wait in the guest's credit window. At most [`MAX_AIOS_WORKERS`] workers per VM
//! exist at once, and a call past that is answered `busy`.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TryRecvError};
use std::sync::Arc;

use crate::vsock_bridge::{Notify, Service};
use crate::vsock_gate::{json_str, Json};

pub use crate::vsock_bridge::PORT_AIOS;

/// The longest request or reply body.
pub const MAX_AIOS_FRAME_BYTES: usize = 256 * 1024;
/// The closed set of services the guest may name.
pub const ALLOWED_AIOS_SERVICES: &[&str] = &["os", "files", "clipboard", "settings", "print", "msh"];
/// Call workers one VM may have alive, counting those still in a call on a closed stream.
pub const MAX_AIOS_WORKERS: usize = 8;

const MAX_REQ_ID_CHARS: usize = 128;
const MAX_TOKEN_CHARS: usize = 512;
const MAX_TOOL_BYTES: usize = 128;
const HEADER_LEN: usize = 4;

/// One call the gate lets through. `Debug` never shows the token.
#[derive(Clone, PartialEq, Eq)]
pub struct AiosCall {
    pub req_id: String,
    pub bearer_token: String,
    /// One of [`ALLOWED_AIOS_SERVICES`].
    pub service: String,
    pub tool: String,
    /// A JSON object: the gate's serialization of the arguments it checked.
    pub args_json: String,
}

impl fmt::Debug for AiosCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AiosCall")
            .field("req_id", &self.req_id)
            .field("bearer_token", &"<redacted>")
            .field("service", &self.service)
            .field("tool", &self.tool)
            .field("args_json", &self.args_json)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AiosReply {
    Ok { value_json: String },
    /// `code`: `unauthorized`, `permission_denied`, `rate_limited`, `denied_by_user`, `busy`
    /// or `bad_request`.
    Err { code: &'static str, message: String },
}

/// The host broker behind the gate.
pub trait AiosTarget: Send + Sync {
    /// Runs on a stream's worker thread and may block.
    fn handle_call(&self, vm_id: &str, call: AiosCall) -> AiosReply;
    /// One of this VM's streams is gone. Runs on the device thread, so it must not block; a
    /// `handle_call` of that stream may still be running, and its reply is dropped.
    fn on_stream_close(&self, vm_id: &str);
}

/// One VM's way to its [`AiosTarget`], shared by its streams.
pub struct AiosGate {
    vm_id: String,
    target: Arc<dyn AiosTarget>,
    workers: Arc<AtomicUsize>,
}

impl AiosGate {
    /// `vm_id` is what the target hears; the guest cannot set it.
    pub fn new(vm_id: &str, target: Arc<dyn AiosTarget>) -> Self {
        Self { vm_id: vm_id.to_string(), target, workers: Arc::default() }
    }

    pub(crate) fn service(self: &Arc<Self>, notify: Arc<Notify>) -> Box<dyn Service> {
        Box::new(AiosService { gate: self.clone(), notify, rx: Vec::new(), tx: Vec::new(), worker: None, in_flight: false, failed: false, closed: Arc::default() })
    }
}

/// Why the gate answered a request itself.
#[derive(Debug)]
struct Refusal {
    req_id: Option<String>,
    code: &'static str,
    message: &'static str,
}

fn has_smuggled_control(text: &str) -> bool {
    text.chars().any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
}

/// Whether `text` names a `secrets` entry under some `/` (`/secrets`, `a/../secrets/key`).
fn names_secrets(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.match_indices("/secrets").any(|(at, hit)| {
        !lower[at + hit.len()..].starts_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'))
    })
}

/// Sorts every object's keys and refuses strings the host must never see.
fn check_args(value: &mut Json) -> Result<(), (&'static str, &'static str)> {
    let check = |text: &str| {
        if has_smuggled_control(text) {
            Err(("bad_request", "control character in `args`"))
        } else if names_secrets(text) {
            Err(("permission_denied", "the secrets vault is not reachable from a VM"))
        } else {
            Ok(())
        }
    };
    match value {
        Json::Str(text) => check(text),
        Json::Arr(items) => items.iter_mut().try_for_each(check_args),
        Json::Obj(fields) => {
            fields.sort_by(|a, b| a.0.cmp(&b.0));
            fields.iter_mut().try_for_each(|(key, value)| {
                check(key)?;
                check_args(value)
            })
        }
        Json::Null | Json::Bool(_) | Json::Num(_) => Ok(()),
    }
}

/// Reads one request body.
fn parse_call(body: &[u8]) -> Result<AiosCall, Refusal> {
    let anonymous = |message| Refusal { req_id: None, code: "bad_request", message };
    let text = std::str::from_utf8(body).map_err(|_| anonymous("request is not UTF-8"))?;
    let Json::Obj(mut fields) = Json::parse(text).map_err(anonymous)? else {
        return Err(anonymous("a request is one JSON object"));
    };
    let mut take = |name: &str| fields.iter().position(|(k, _)| k == name).map(|i| fields.swap_remove(i).1);
    let [req_id, token, service, tool, args] = ["req_id", "bearer_token", "service", "tool", "args"].map(&mut take);
    let req_id = match req_id {
        Some(Json::Str(id)) if !id.is_empty() && id.chars().count() <= MAX_REQ_ID_CHARS && !id.chars().any(char::is_control) => id,
        _ => return Err(anonymous("`req_id` must be a string of 1 to 128 characters")),
    };
    let refuse = |code, message| Refusal { req_id: Some(req_id.clone()), code, message };
    let bad = |message| refuse("bad_request", message);
    if !fields.is_empty() {
        return Err(bad("unknown request member"));
    }
    let bearer_token = match token {
        Some(Json::Str(t)) if !t.is_empty() && t.chars().count() <= MAX_TOKEN_CHARS && !t.chars().any(char::is_control) => t,
        _ => return Err(bad("`bearer_token` must be a string of 1 to 512 characters")),
    };
    let Some(Json::Str(service)) = service else { return Err(bad("`service` must be a string")) };
    if !ALLOWED_AIOS_SERVICES.contains(&service.as_str()) {
        return Err(refuse("permission_denied", "service is not available to the VM"));
    }
    let tool = match tool {
        Some(Json::Str(t)) if !t.is_empty() && t.len() <= MAX_TOOL_BYTES && t.bytes().all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-')) => t,
        _ => return Err(bad("`tool` must be 1 to 128 of a-z, 0-9, `_`, `.` and `-`")),
    };
    let Some(mut args @ Json::Obj(_)) = args else { return Err(bad("`args` must be a JSON object")) };
    check_args(&mut args).map_err(|(code, message)| refuse(code, message))?;
    Ok(AiosCall { req_id, bearer_token, service, tool, args_json: args.to_text() })
}

fn reply_body(req_id: &str, reply: &AiosReply) -> String {
    let error = |code: &str, message: &str| format!("{{\"req_id\":{req_id},\"err\":{},\"code\":{}}}", json_str(message), json_str(code));
    let body = match reply {
        AiosReply::Ok { value_json } => match Json::parse(value_json) {
            Ok(value) => format!("{{\"req_id\":{req_id},\"ok\":{}}}", value.to_text()),
            Err(_) => error("bad_request", "the host's reply is not JSON"),
        },
        AiosReply::Err { code, message } => error(code, message),
    };
    if body.len() > MAX_AIOS_FRAME_BYTES {
        return error("bad_request", "the reply is over the frame limit");
    }
    body
}

/// Appends the reply frame; `req_id` is `None` when the request's could not be read.
fn push_reply(out: &mut Vec<u8>, req_id: Option<&str>, reply: &AiosReply) {
    let req_id = req_id.map_or_else(|| "null".to_string(), json_str);
    let body = reply_body(&req_id, reply);
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(body.as_bytes());
}

fn busy() -> AiosReply {
    AiosReply::Err { code: "busy", message: "too many calls are still running".to_string() }
}

/// One live worker of a gate's [`MAX_AIOS_WORKERS`].
struct WorkerSlot(Arc<AtomicUsize>);

impl WorkerSlot {
    fn take(live: &Arc<AtomicUsize>) -> Option<Self> {
        // Over the cap the slot is dropped at once, which gives the count back.
        let taken = live.fetch_add(1, Ordering::AcqRel);
        let slot = Self(live.clone());
        (taken < MAX_AIOS_WORKERS).then_some(slot)
    }
}

impl Drop for WorkerSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The pump's ends of a stream's worker; dropping them ends it.
struct Worker {
    calls: SyncSender<AiosCall>,
    replies: Receiver<(String, AiosReply)>,
}

/// Port 5004's framing around the gate, one per stream.
struct AiosService {
    gate: Arc<AiosGate>,
    notify: Arc<Notify>,
    /// The request frame being received: at most `HEADER_LEN + MAX_AIOS_FRAME_BYTES`.
    rx: Vec<u8>,
    /// A finished call's reply frame not yet handed to the device.
    tx: Vec<u8>,
    worker: Option<Worker>,
    in_flight: bool,
    failed: bool,
    closed: Arc<AtomicBool>,
}

impl AiosService {
    /// The length the header claims, once it is all here.
    fn frame_len(&self) -> Option<usize> {
        self.rx.first_chunk::<HEADER_LEN>().map(|head| u32::from_le_bytes(*head) as usize)
    }

    fn start_worker(&self) -> Option<Worker> {
        let slot = WorkerSlot::take(&self.gate.workers)?;
        let (calls, call_rx) = sync_channel::<AiosCall>(1);
        let (reply_tx, replies) = sync_channel(1);
        let (vm_id, target) = (self.gate.vm_id.clone(), self.gate.target.clone());
        let (closed, notify) = (self.closed.clone(), self.notify.clone());
        std::thread::Builder::new()
            .name("vmm-aios".into())
            .spawn(move || {
                let _slot = slot;
                while let Ok(call) = call_rx.recv() {
                    if closed.load(Ordering::Acquire) {
                        break;
                    }
                    let req_id = call.req_id.clone();
                    let reply = target.handle_call(&vm_id, call);
                    if reply_tx.try_send((req_id, reply)).is_err() {
                        break;
                    }
                    notify.notify();
                }
            })
            .ok()?;
        Some(Worker { calls, replies })
    }

    fn dispatch(&mut self, call: AiosCall, out: &mut Vec<u8>) {
        if self.worker.is_none() {
            self.worker = self.start_worker();
        }
        let req_id = call.req_id.clone();
        match &self.worker {
            Some(worker) if worker.calls.try_send(call).is_ok() => self.in_flight = true,
            _ => push_reply(out, Some(&req_id), &busy()),
        }
    }
}

impl Service for AiosService {
    /// Only what the current frame still lacks, so at most one frame is ever held.
    fn room(&self) -> usize {
        if self.in_flight || !self.tx.is_empty() {
            return 0;
        }
        match self.frame_len() {
            Some(len) => HEADER_LEN + len - self.rx.len(),
            None => HEADER_LEN - self.rx.len(),
        }
    }

    fn on_data(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result<(), &'static str> {
        if data.len() > self.room() {
            return Err("AIOS bytes past the frame");
        }
        self.rx.extend_from_slice(data);
        let Some(len) = self.frame_len() else { return Ok(()) };
        if len == 0 || len > MAX_AIOS_FRAME_BYTES {
            return Err("AIOS frame length out of range");
        }
        if self.rx.len() < HEADER_LEN + len {
            return Ok(());
        }
        let parsed = parse_call(&self.rx[HEADER_LEN..]);
        self.rx = Vec::new();
        match parsed {
            Ok(call) => self.dispatch(call, out),
            Err(refusal) => {
                let reply = AiosReply::Err { code: refusal.code, message: refusal.message.to_string() };
                push_reply(out, refusal.req_id.as_deref(), &reply);
            }
        }
        Ok(())
    }

    fn poll_out(&mut self, out: &mut Vec<u8>, max: usize) {
        if let Some(worker) = self.worker.as_ref().filter(|_| self.in_flight) {
            match worker.replies.try_recv() {
                Ok((req_id, reply)) => {
                    push_reply(&mut self.tx, Some(&req_id), &reply);
                    self.in_flight = false;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => self.failed = true,
            }
        }
        let n = max.min(self.tx.len());
        out.extend(self.tx.drain(..n));
    }

    /// The target panicked: nothing will answer the call.
    fn finished(&self) -> bool {
        self.failed
    }

    fn on_close(&mut self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            self.worker = None;
            self.gate.target.on_stream_close(&self.gate.vm_id);
        }
    }
}

/// A bridge dropped without `shutdown` still tells the target.
impl Drop for AiosService {
    fn drop(&mut self) {
        self.on_close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(req_id: &str, token: &str, service: &str, tool: &str, args: &str) -> String {
        format!(r#"{{"req_id":"{req_id}","bearer_token":"{token}","service":"{service}","tool":"{tool}","args":{args}}}"#)
    }

    #[test]
    fn the_gate_forwards_only_checked_and_reserialized_requests() {
        let call = parse_call(request("r1", "zq9-private", "files", "list", r#" { "b" : [ 1.5e3 , "a\/b" ] , "a" : "x\ny" } "#).as_bytes()).unwrap();
        assert_eq!(call.args_json, r#"{"a":"x\ny","b":[1.5e3,"a/b"]}"#);
        assert!(!format!("{call:?}").contains("zq9-private"), "Debug redacts the token");
        for service in ALLOWED_AIOS_SERVICES {
            assert!(parse_call(request("r", "t", service, "a_b.c-1", "{}").as_bytes()).is_ok(), "{service}");
        }
        assert!(parse_call(request("r", "t", "files", "read", r#"{"path":"src/secrets_test.rs"}"#).as_bytes()).is_ok());

        let token = "s3cret-token";
        let code = |body: String| {
            let refusal = parse_call(body.as_bytes()).expect_err(&body);
            assert!(!format!("{refusal:?}").contains(token), "{body}");
            refusal.code
        };
        for service in ["kernel", "vault", "", "OS", "files "] {
            assert_eq!(code(request("r", token, service, "t", "{}")), "permission_denied", "{service:?}");
        }
        for path in ["/secrets", "/secrets/key", "/SECRETS", "/workspace/../secrets/k", "file:///secrets", r#"\/secrets"#] {
            assert_eq!(code(request("r", token, "files", "read", &format!(r#"{{"p":["{path}"]}}"#))), "permission_denied", "{path}");
            assert_eq!(code(request("r", token, "files", "read", &format!(r#"{{"{path}":1}}"#))), "permission_denied", "{path} as a key");
        }
        let long = "x".repeat(513);
        for body in [
            request("", token, "os", "t", "{}"),
            request(&long[..129], token, "os", "t", "{}"),
            request("r", "", "os", "t", "{}"),
            request("r", &long, "os", "t", "{}"),
            request("r", token, "os", "", "{}"),
            request("r", token, "os", "Read", "{}"),
            request("r", token, "os", "a b", "{}"),
            request("r", token, "os", &long[..129], "{}"),
            request("r", token, "os", "t", "[]"),
            request("r", token, "os", "t", r#""{}""#),
            request("r", token, "os", "t", r#"{"a":1,"a":2}"#),
            request("r", token, "os", "t", r#"{"a":01}"#),
            request("r", token, "os", "t", r#"{"a":"\u0000"}"#),
            request("r", token, "os", "t", r#"{"a":"\ud800A"}"#),
            request("r", token, "os", "t", "{}").replace("\"args\"", "\"caller\":1,\"args\""),
            format!(r#"{{"bearer_token":"{token}","#),
            format!(r#"["{token}"]"#),
        ] {
            assert_eq!(code(body.clone()), "bad_request", "{body}");
        }
        assert!(parse_call(b"{\"req_id\":\"\xff\"}").is_err());
    }

    #[test]
    fn replies_are_valid_and_bounded() {
        let body = |reply| reply_body("\"r\"", &reply);
        assert_eq!(body(AiosReply::Ok { value_json: " [ 1 ] ".into() }), r#"{"req_id":"r","ok":[1]}"#);
        assert!(body(AiosReply::Ok { value_json: "1},\"x\":{".into() }).contains("\"code\":\"bad_request\""));
        let huge = format!("\"{}\"", "x".repeat(MAX_AIOS_FRAME_BYTES));
        assert!(body(AiosReply::Ok { value_json: huge }).contains("over the frame limit"));
    }
}
