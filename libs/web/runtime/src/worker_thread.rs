#![forbid(unsafe_code)]
//! Dedicated and shared worker startup and task dispatch. The same worker
//! event loop drives service worker promises, timers and network completions.
//! No turn invokes the navigation, style, layout or rendering path.
//!
//! The loop blocks on the worker's mailbox until a message, a fetch answer, a port message or
//! the next timer; messages wait until the top-level script (or module graph) has run. Script
//! runs with no ops budget; `terminate()` stops it through the runtime's abort flag, which is
//! read every 4096 safepoints and by a blocking `Atomics.wait`.
use crate::fetch_worker::{DecodedPayload, FetchId, FetchJob, NavId, ResourceKind};
use crate::js_host::{field, with_host, WebHost};
use crate::session::{Events, PageSession};
use crate::worker_js::{WorkerLink, WorkerSpawnSpec, WorkerType, MAX_WORKER_TASKS_PER_TURN};
use crate::worker_wire::{MainToWorker, WorkerToMain};
use crate::{RuntimeConfig, RuntimeEvent, WakeFn};
use makepad_web_net::{CredentialsMode, RedirectMode, RequestMode, Url};
use makepad_js::JsValue;
use makepad_web_types::{PageEvent, Size};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How often a waiting worker looks at its pending `Atomics.waitAsync` promises.
const WAIT_ASYNC_POLL: Duration = Duration::from_millis(5);
/// A worker has no display to follow: its `requestAnimationFrame` callbacks run at this interval.
const WORKER_FRAME: Duration = Duration::from_millis(16);

/// The stack of a thread that runs a worker's script.
pub(crate) const WORKER_STACK_BYTES: usize = 8 * 1024 * 1024;

/// How much of a thread's `stack` script may recurse through before it gets a `RangeError`: half.
/// The rest is for the host's calls around script and for what the deepest script calls natively.
pub(crate) fn script_stack_bytes(stack: usize) -> usize { stack / 2 }

/// A worker's own configuration on its own thread. The `max_native_stack_bytes` it was made with
/// suits its creator's thread: here it counts only where it is the stricter.
pub(crate) fn on_worker_stack(config: RuntimeConfig) -> RuntimeConfig {
    RuntimeConfig { max_native_stack_bytes: config.max_native_stack_bytes.min(script_stack_bytes(WORKER_STACK_BYTES)), ..config }
}

pub(crate) fn spawn(spec: WorkerSpawnSpec) -> std::io::Result<()> {
    std::thread::Builder::new().name(format!("web-worker-{}", spec.id)).stack_size(WORKER_STACK_BYTES)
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

/// Web APIs currently require a shared binding host. The worker drives
/// only the script task sources and never creates a browsing history entry.
pub(crate) struct WorkerRuntime {
    pub(crate) bindings: PageSession,
    last_frame: Instant,
}

impl WorkerRuntime {
    pub(crate) fn new(timezone: Option<String>, config: RuntimeConfig, pool: crate::FetchWorkerHandle) -> Self {
        let mut bindings = PageSession::with_worker(Size::default(), config, pool);
        bindings.set_timezone(timezone);
        Self { bindings, last_frame: Instant::now() }
    }

    pub(crate) fn turn(&mut self, events: &mut Events) {
        let s = &mut self.bindings;
        let mut tasks = s.service_realm(None);
        if s.host.media_playback.has_pending_work() {
            s.host.media_playback.scanned_initial_media = true;
            s.step_media(&mut tasks, false);
        }
        s.step_wiz(&mut tasks);
        s.step_crypto(&mut tasks);
        s.step_workers(&mut tasks);
        s.step_idb(&mut tasks);
        s.step_sw_cache(&mut tasks);
        s.step_locks(&mut tasks);
        s.run_timers(&mut tasks);
        if !s.host.raf_queue.is_empty() && self.last_frame.elapsed() >= WORKER_FRAME {
            self.last_frame = Instant::now();
            s.run_raf(&mut tasks);
        }
        if let Some(js) = &mut s.js { js.poll_async_waiters(); }
        s.microtasks(&mut tasks);
        if !s.host.actions.is_empty() { s.after_turn(&mut tasks); }
        // Workers have no page paint phase. Publish transferred canvases here,
        // including a pending frame when the document wakes a blocked producer.
        if s.host.gpu3d.offscreen.has_bound_canvases() {
            crate::elem_bindings::upload_canvases(&mut s.host, &mut tasks);
        }
        s.host.xhrs.submit_pending(&s.worker);
        events.append(&mut tasks);
        events.append(&mut s.host.events_out);
    }

    pub(crate) fn next_wakeup(&self) -> Option<Duration> {
        let s = &self.bindings;
        let mut wait = s.next_wakeup();
        if s.js.as_ref().is_some_and(|js| js.has_pending_atomic_waiters()) {
            wait = Some(wait.map_or(WAIT_ASYNC_POLL, |d| d.min(WAIT_ASYNC_POLL)));
        }
        if !s.host.raf_queue.is_empty() {
            let left = WORKER_FRAME.saturating_sub(self.last_frame.elapsed());
            wait = Some(wait.map_or(left, |d| d.min(left)));
        }
        wait
    }

    fn connect(&mut self, port: Arc<crate::messaging_js::PortEndpoint>, client: std::sync::Weak<WorkerLink>, events: &mut Events) {
        if client.strong_count() == 0 { return; }
        let s = &mut self.bindings;
        s.set_fuel(s.config.turn_ops_budget);
        let Some(js) = &mut s.js else { return };
        let result = js.with_context(Some(&mut s.host), |cx| {
            let ev = with_host(cx, |vm, h| {
                let id = port.id;
                let port = crate::messaging_js::adopt_transfer(vm, h, port);
                vm.temp_roots.push(port);
                crate::worker_js::track_connection(vm, h, port, crate::worker_js::Connection::Remote(client));
                let ports = crate::messaging_js::take_ports(h, &[id]);
                let (_, ev) = h.new_event(vm, "MessageEvent", crate::events_js::LiveEvent::new("connect", false, false, JsValue::NULL));
                vm.temp_roots.push(ev);
                let o = ev.as_obj().unwrap();
                let empty = vm.new_string("");
                field(vm, o, "data", empty);
                field(vm, o, "lastEventId", empty);
                let origin = vm.new_string(&h.page.origin.to_string());
                field(vm, o, "origin", origin);
                field(vm, o, "source", port);
                let ports = crate::messaging_js::frozen_ports(vm, &ports);
                field(vm, o, "ports", ports);
                vm.temp_roots.pop();
                vm.temp_roots.pop();
                Ok(ev)
            })?;
            crate::events_js::dispatch(cx, JsValue::from_obj(cx.vm.global), ev).map(|_| ())
        });
        s.record_ops();
        if let Err(e) = result { s.report_error(e); }
        s.microtasks(events);
    }
}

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
    let WorkerSpawnSpec { timezone, scope, fetch_client, config, quota_lease, created_ms, .. } = spec;
    let link = scope.link.clone();
    let weak = Arc::downgrade(&link);
    let wake: WakeFn = Arc::new(move || if let Some(l) = weak.upgrade() { l.to_worker.notify() });
    let jit_enabled = config.effective_jit_enabled();
    let url = scope.script_url.clone();
    let href = url.to_string();
    let config = RuntimeConfig { wake: Some(wake.clone()), fetch_workers: 1, jit_enabled, ..on_worker_stack(config) };
    let mut runtime = WorkerRuntime::new(timezone, config, fetch_client.spawn_pool(Some(wake)));
    let session = &mut runtime.bindings;
    let mut events = Events::new();
    session.host.clock.start_after(created_ms);
    let mut errors_seen = session.host.js_errors;
    let global = match &mut session.js {
        Some(js) => {
            js.set_can_block(true);
            js.with_context(None, |cx| Ok(cx.vm.global)).ok()
        }
        None => None,
    };
    let Some(global) = global else { return };
    if scope.worker_type == WorkerType::Module {
        // The module graph loader associates its external script callbacks
        // with a detached script node, without parsing a document.
        let dom = &mut session.host.page.dom;
        let node = dom.create_element(makepad_web_dom::Namespace::Html, "script");
        if scope.credentials == CredentialsMode::Include { dom.set_attr(node, "crossorigin", "use-credentials"); }
        session.prepare_module_script(node, false, true, Some(&href), &mut events);
    } else {
        let mode = if matches!(url.scheme(), "http" | "https") { RequestMode::SameOrigin } else { RequestMode::NoCors };
        match fetch_script(&session.host, &url, mode, CredentialsMode::SameOrigin, &link.terminate) {
            Ok((source, final_url)) => {
                let desired = session.config.effective_jit_enabled();
                if desired != session.jit_enabled() { session.set_local_jit_enabled(desired); }
                // A redirected script's requests are made from where it was found.
                if final_url.to_string() != href { session.host.set_document_url(final_url.clone()); }
                run_classic(session, &source, &final_url.to_string(), &mut events);
            }
            Err(message) => {
                link.send_to_main(WorkerToMain::Error { message, filename: href, lineno: 0, colno: 0 });
                link.send_to_main(WorkerToMain::Closed);
                return;
            }
        }
    }
    let stopped = || link.terminate.load(Ordering::Acquire) || scope.closing.load(Ordering::Acquire);
    let mut pending_messages: VecDeque<_> = VecDeque::new();
    while !stopped() {
        while let Some(cmd) = link.to_worker.pop() {
            match cmd {
                task @ (MainToWorker::Message(_) | MainToWorker::Connect { .. }) => pending_messages.push_back(task),
                MainToWorker::SetJitEnabled(enabled) => { runtime.bindings.set_local_jit_enabled(enabled); }
                MainToWorker::Terminate => break,
            }
        }
        if stopped() { break; }
        // Messages wait for the top-level script or module graph (HTML §10.2.4 step 12).
        let ready = !runtime.bindings.host.modules.has_script_loads();
        if ready {
            for _ in 0..MAX_WORKER_TASKS_PER_TURN {
                let Some(payload) = pending_messages.pop_front() else { break };
                match payload {
                    MainToWorker::Connect { port, client } => runtime.connect(port, client, &mut events),
                    MainToWorker::Message(payload) => runtime.bindings.deliver_worker_message(global, payload, &mut events),
                    _ => unreachable!("only message tasks wait for module startup"),
                }
                if stopped() { break; }
            }
        }
        if !stopped() { runtime.turn(&mut events); }
        events.append(&mut runtime.bindings.host.events_out);
        forward(&link, &href, runtime.bindings.host.js_errors, &mut errors_seen, &mut events);
        // A module graph may have finished, leaving messages ready to run.
        if stopped() || (!runtime.bindings.host.modules.has_script_loads() && !pending_messages.is_empty()) { continue; }
        link.to_worker.wait(runtime.next_wakeup());
    }
    let closed_itself = !link.terminate.load(Ordering::Acquire);
    link.to_worker.clear();
    // Dropping the session tears down its nested workers, ports, sockets and fetches.
    drop(runtime);
    if closed_itself { link.send_to_main(WorkerToMain::Closed); }
    drop(quota_lease);
}
