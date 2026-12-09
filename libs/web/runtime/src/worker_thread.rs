#![forbid(unsafe_code)]
//! A dedicated worker's thread (HTML §10.2.4 "run a worker"): its own document-less session and
//! realm, the script fetch, and its event loop.
//!
//! The worker runs a `PageSession` of its own over a blank document at the script's URL (its
//! origin is the worker's: the page's for http(s) and blob:, opaque for data:). The session's
//! fetch pool shares the parent's client, so cookies, blob URLs, the transport and its limits
//! are the parent's; timers, `fetch`, XHR (synchronous too), WebSocket, Blob, URL, crypto and
//! the channels are the session's own. `worker_scope.rs` turns the realm into a
//! `DedicatedWorkerGlobalScope`.
//!
//! The loop blocks on the worker's mailbox until a message, a fetch answer, a port message or
//! the next timer; messages wait until the top-level script (or module graph) has run. Script
//! runs with no ops budget; `terminate()` stops it through the runtime's abort flag, which is
//! read every 4096 safepoints and by a blocking `Atomics.wait`.
use crate::fetch_worker::{DecodedPayload, FetchId, FetchJob, NavId, ResourceKind};
use crate::js_host::WebHost;
use crate::session::{Events, PageSession};
use crate::worker_js::{WorkerLink, WorkerSpawnSpec, WorkerType, MAX_WORKER_TASKS_PER_TURN};
use crate::worker_wire::{MainToWorker, WorkerToMain};
use crate::{RuntimeConfig, RuntimeEvent, WakeFn};
use makepad_web_net::{CredentialsMode, RedirectMode, RequestMode, Url};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How often a waiting worker looks at its pending `Atomics.waitAsync` promises.
const WAIT_ASYNC_POLL: Duration = Duration::from_millis(5);

pub(crate) fn spawn(spec: WorkerSpawnSpec) -> std::io::Result<()> {
    std::thread::Builder::new().name(format!("web-worker-{}", spec.id)).stack_size(4 * 1024 * 1024)
        .spawn(move || run(spec)).map(|_| ())
}

fn is_js_mime(content_type: Option<&str>) -> bool {
    let essence = content_type.unwrap_or("").split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    essence.is_empty() || essence.contains("javascript") || essence.contains("ecmascript")
        || matches!(&*essence, "text/jscript" | "text/livescript")
}

/// A classic script, fetched synchronously through the document's pool: its text and final URL.
/// Gives up when `stop` is set or `timeout` passes.
pub(crate) fn fetch_script(h: &WebHost, url: &Url, mode: RequestMode, credentials: CredentialsMode,
    stop: &AtomicBool) -> Result<(String, Url), String> {
    let (tx, rx) = channel();
    let job = FetchJob {
        nav_id: NavId(u64::MAX), fetch_id: FetchId(h.worker.handle()), kind: ResourceKind::Script { script_id: 0 },
        url: url.clone(), origin: Some(h.page.origin.clone()), allow_file: h.page.is_file, method: "GET".into(),
        headers: vec![], body: vec![], mode, credentials, redirect: RedirectMode::Follow,
    };
    h.worker.submit_with_reply(job, Some(tx), None)?;
    let deadline = Instant::now() + h.config.sync_xhr_timeout;
    let done = loop {
        if stop.load(Ordering::Acquire) { return Err("The worker was terminated".into()); }
        match rx.recv_timeout(Duration::from_millis(25)) {
            Ok(done) => break done,
            Err(RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
            Err(_) => return Err(format!("Timed out loading the script {url}")),
        }
    };
    match done.result {
        Ok(DecodedPayload::Bytes { bytes, content_type, status, final_url, .. }) => {
            if !(200..300).contains(&status) { return Err(format!("Failed to load the script {url}: HTTP {status}")); }
            if !is_js_mime(content_type.as_deref()) {
                return Err(format!("Refused to run the script {url}: its MIME type '{}' is not JavaScript", content_type.unwrap_or_default()));
            }
            Ok((String::from_utf8_lossy(&bytes).into_owned(), final_url))
        }
        Ok(_) => Err(format!("Failed to load the script {url}")),
        Err(e) => Err(format!("Failed to load the script {url}: {e}")),
    }
}

fn attr_escape(s: &str) -> String { s.replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;") }

/// Runs a classic script's top level, reporting what it throws at the global.
fn run_classic(session: &mut PageSession, source: &str, url: &str, events: &mut Events) {
    session.set_fuel(session.config.script_ops_budget);
    let Some(js) = &mut session.js else { return };
    let result = js.with_context(Some(&mut session.host), |cx| crate::worker_scope::eval_classic(cx, source, url));
    session.record_ops();
    if let Err(e) = result { session.report_script_error(e, url, 1, 1); }
    session.microtasks(events);
}

/// Sends the turn's console lines to the document. When script threw (`js_errors` grew), the
/// last error line is the uncaught exception: it goes as an `error` for the `Worker`.
fn forward(link: &WorkerLink, filename: &str, js_errors: usize, errors_seen: &mut usize, events: &mut Events) {
    let console = |e: &RuntimeEvent| matches!(e, RuntimeEvent::Page(PageEvent::Console { level: 3, .. }));
    let uncaught = (js_errors > *errors_seen).then(|| events.iter().rposition(console)).flatten();
    *errors_seen = js_errors;
    for (i, e) in events.drain(..).enumerate() {
        let RuntimeEvent::Page(PageEvent::Console { level, message }) = e else { continue };
        link.send_to_main(if Some(i) == uncaught {
            WorkerToMain::Error { message, filename: filename.into(), lineno: 0, colno: 0 }
        } else {
            WorkerToMain::Console { level, message }
        });
    }
}

fn run(spec: WorkerSpawnSpec) {
    let WorkerSpawnSpec { timezone, scope, fetch_client, config, quota_lease, .. } = spec;
    let link = scope.link.clone();
    let weak = Arc::downgrade(&link);
    let wake: WakeFn = Arc::new(move || if let Some(l) = weak.upgrade() { l.to_worker.notify() });
    let mut session = PageSession::new(Size::new(1., 1.), RuntimeConfig { wake: Some(wake.clone()), fetch_workers: 1, ..config });
    let pool = Rc::new(fetch_client.spawn_pool(Some(wake)));
    session.worker = pool.clone();
    session.host.worker = pool;
    let url = scope.script_url.clone();
    let href = url.to_string();
    let html = match scope.worker_type {
        WorkerType::Module => {
            let cors = if scope.credentials == CredentialsMode::Include { r#" crossorigin="use-credentials""# } else { "" };
            format!(r#"<script type="module"{cors} src="{}"></script>"#, attr_escape(&href))
        }
        WorkerType::Classic => String::new(),
    };
    session.set_timezone(timezone);
    let mut events = session.handle_command(PageCommand::LoadHtml { base_url: href.clone(), html }, &mut FixedTextMeasurer);
    let mut errors_seen = session.host.js_errors;
    let global = match &mut session.js {
        Some(js) => {
            js.set_can_block(true);
            js.set_abort_flag(Some(link.terminate.clone()));
            js.with_context(None, |cx| Ok(cx.vm.global)).ok()
        }
        None => None,
    };
    let Some(global) = global else { return };
    if scope.worker_type == WorkerType::Classic {
        let mode = if matches!(url.scheme(), "http" | "https") { RequestMode::SameOrigin } else { RequestMode::NoCors };
        match fetch_script(&session.host, &url, mode, CredentialsMode::SameOrigin, &link.terminate) {
            Ok((source, final_url)) => run_classic(&mut session, &source, &final_url.to_string(), &mut events),
            Err(message) => {
                link.send_to_main(WorkerToMain::Error { message, filename: href, lineno: 0, colno: 0 });
                link.send_to_main(WorkerToMain::Closed);
                return;
            }
        }
    }
    let stopped = || link.terminate.load(Ordering::Acquire) || scope.closing.load(Ordering::Acquire);
    while !stopped() {
        // Messages wait for the top-level script or module graph (HTML §10.2.4 step 12).
        let ready = !session.loading;
        if ready {
            for _ in 0..MAX_WORKER_TASKS_PER_TURN {
                let Some(MainToWorker::Message(payload)) = link.to_worker.pop() else { break };
                session.deliver_worker_message(global, payload, &mut events);
                if stopped() { break; }
            }
        }
        let waiting = session.js.as_ref().is_some_and(|js| js.has_pending_atomic_waiters());
        if waiting && session.js.as_mut().is_some_and(|js| js.poll_async_waiters()) { session.microtasks(&mut events); }
        if !stopped() { events.extend(session.poll(&mut FixedTextMeasurer)); }
        events.append(&mut session.host.events_out);
        forward(&link, &href, session.host.js_errors, &mut errors_seen, &mut events);
        if stopped() || (ready && !link.to_worker.is_empty()) { continue; }
        let mut wait = session.next_wakeup().map(|d| d.max(Duration::from_millis(1)));
        if waiting { wait = Some(wait.map_or(WAIT_ASYNC_POLL, |d| d.min(WAIT_ASYNC_POLL))); }
        link.to_worker.wait(wait);
    }
    let closed_itself = !link.terminate.load(Ordering::Acquire);
    link.to_worker.clear();
    // Dropping the session tears down its nested workers, ports, sockets and fetches.
    drop(session);
    if closed_itself { link.send_to_main(WorkerToMain::Closed); }
    drop(quota_lease);
}
