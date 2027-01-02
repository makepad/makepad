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
use crate::js_host::{with_host, WebHost};
use crate::session::{Events, PageSession};
use crate::worker_js::{WorkerCreator, WorkerLink, WorkerSpawnSpec, WorkerType, MAX_WORKER_TASKS_PER_TURN};
use crate::worker_wire::{MainToWorker, WorkerToMain};
use crate::{RuntimeConfig, RuntimeEvent, WakeFn};
use makepad_compact_str::CompactStr;
use makepad_web_net::{CredentialsMode, FetchMetadata, Headers, RedirectMode, RequestDestination, RequestMode, Url};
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

pub(crate) struct ClassicScript {
    pub source: String,
    pub url: Url,
    pub muted: bool,
    headers: Headers,
}

impl WebHost {
    /// Once the global script is fetched, the worker's own URL and response policies
    /// govern relative URLs, dynamic imports, timers and Trusted Types sinks.
    pub(crate) fn adopt_worker_script(&mut self, url: &Url, headers: &[(CompactStr, CompactStr)]) {
        self.set_document_url(url.clone());
        if matches!(url.scheme(), "http" | "https") {
            self.adopt(Some(crate::page::DocMeta::from_response(headers, crate::charset::Charset::Utf8, None, None, Default::default(), url)));
        }
    }
}

/// A classic worker script or import, fetched synchronously on the worker thread.
pub(crate) fn fetch_script(h: &WebHost, url: &Url, blob: Option<crate::blob_js::BlobData>,
    creator: Option<&WorkerCreator>, stop: &AtomicBool) -> Result<ClassicScript, String> {
    use crate::csp::{Destination, RedirectCheck, Request};
    let (meta, origin, mode, credentials, policy, destination) = if let Some(creator) = creator {
        (creator.meta.clone(), creator.origin.clone(), RequestMode::SameOrigin, CredentialsMode::SameOrigin,
            Some(&creator.csp), Destination::Worker)
    } else {
        if !h.csp_allows_request(h.page.doc, &Request::new(url, Destination::Script), None) {
            return Err("Content-Security-Policy refused the imported script".into());
        }
        let meta = FetchMetadata { destination: RequestDestination::Script, referrer: Some(h.page.url.clone()),
            top_level: h.fetch_top_level(h.page.doc), referrer_policy: h.page.referrer_policy, embedder_policy: h.page.coep, ..Default::default() };
        (meta, h.page.origin.clone(), RequestMode::NoCors, CredentialsMode::Include, h.csp(h.page.doc), Destination::Script)
    };
    if let Some(blob) = blob {
        if creator.is_none() && !crate::modules_js::is_js_mime(Some(&blob.mime), "blob") {
            return Err("The imported blob has a non-JavaScript MIME type".into());
        }
        let bytes = blob.read_all_bytes().map_err(|e| e.to_string())?;
        return Ok(ClassicScript { source: String::from_utf8_lossy(&bytes).into_owned(), url: url.clone(), muted: false, headers: Vec::new() });
    }
    let (tx, rx) = channel();
    let job = FetchJob {
        nav_id: NavId(u64::MAX), fetch_id: FetchId(h.worker.handle()), kind: ResourceKind::Script { script_id: 0 },
        url: url.clone(), origin: Some(origin), allow_file: false, method: "GET".into(),
        headers: vec![], body: vec![], mode, credentials, redirect: RedirectMode::Follow,
    };
    let redirects = policy.map(|csp| RedirectCheck::new(csp, &Request::new(url, destination)));
    h.worker.submit_checked_with_reply(job, meta, redirects, Some(tx))?;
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
        Ok(DecodedPayload::Bytes { bytes, content_type, status, final_url, same_origin_chain, headers, .. }) => {
            if !(200..300).contains(&status) { return Err(format!("Failed to load the script {url}: HTTP {status}")); }
            // Only the classic worker's own non-HTTP script is exempt from strict MIME checking.
            if (creator.is_none() || matches!(final_url.scheme(), "http" | "https"))
                && !crate::modules_js::is_js_mime(content_type.as_deref(), final_url.scheme()) {
                return Err(format!("Refused to run the script {url}: its MIME type '{}' is not JavaScript", content_type.unwrap_or_default()));
            }
            Ok(ClassicScript { source: String::from_utf8_lossy(&bytes).into_owned(), url: final_url, muted: !same_origin_chain, headers })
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
        s.begin_task_slice();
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
        s.report_violations(&mut tasks);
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
                let empty = vm.new_string("");
                let fields = crate::events_js::MessageFields::received(vm, empty, &h.page.origin.to_string(), port, &ports);
                let (_, ev) = h.new_message_event(vm, "connect", fields);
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
    let result = js.with_context(Some(&mut session.host), |cx| {
        let script = match crate::worker_scope::compile_classic(cx.vm, source, url) {
            Ok(script) => script,
            Err(makepad_js::JsException::Thrown(_)) => {
                session.config.worker_scope.as_ref().expect("classic worker").fail_startup();
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        cx.call(script, JsValue::from_obj(cx.vm.global), &[]).map(|_| ())
    });
    session.record_ops();
    if let Err(e) = result { session.report_script_error(e, url, 1, 1); }
    session.microtasks(events);
}

/// Runtime exceptions are reported directly while their source locations are available.
fn forward(link: &WorkerLink, events: &mut Events) {
    for e in events.drain(..) {
        if let RuntimeEvent::Page(PageEvent::Console { level, message }) = e {
            link.send_to_main(WorkerToMain::Console { level, message });
        }
    }
}

fn run(spec: WorkerSpawnSpec) {
    let WorkerSpawnSpec { timezone, scope, blob, fetch_client, config, quota_lease, created_ms, .. } = spec;
    let link = scope.link.clone();
    let weak = Arc::downgrade(&link);
    let wake: WakeFn = Arc::new(move || if let Some(l) = weak.upgrade() { l.to_worker.notify() });
    let jit_enabled = config.effective_jit_enabled();
    let url = scope.script_url.clone();
    let config = RuntimeConfig { wake: Some(wake.clone()), fetch_workers: 1, jit_enabled, ..on_worker_stack(config) };
    let mut runtime = WorkerRuntime::new(timezone, config, fetch_client.spawn_pool(Some(wake)));
    let session = &mut runtime.bindings;
    let mut events = Events::new();
    session.host.clock.start_after(created_ms);
    let global = match &mut session.js {
        Some(js) => {
            js.set_can_block(true);
            js.with_context(None, |cx| Ok(cx.vm.global)).ok()
        }
        None => None,
    };
    let Some(global) = global else { return };
    if matches!(url.scheme(), "data" | "blob") {
        let creator = scope.creator.as_ref().expect("worker creator");
        if let Some(policy) = session.host.documents.policies.get_mut(&session.host.page.doc) {
            policy.csp = blob.as_ref().map_or_else(|| creator.csp.clone(), |entry| entry.creator_csp.clone());
        }
    }
    let blob = blob.map(|entry| entry.blob);
    if scope.worker_type == WorkerType::Module {
        session.prepare_worker_module(url, scope.credentials, blob, &mut events);
    } else {
        match fetch_script(&session.host, &url, blob, scope.creator.as_ref(), &link.terminate) {
            Ok(script) => {
                let desired = session.config.effective_jit_enabled();
                if desired != session.jit_enabled() { session.set_local_jit_enabled(desired); }
                session.host.adopt_worker_script(&script.url, &script.headers);
                run_classic(session, &script.source, &script.url.to_string(), &mut events);
            }
            Err(message) => {
                link.send_to_main(WorkerToMain::Console { level: 3, message });
                scope.fail_startup();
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
                    MainToWorker::Message(payload) => runtime.bindings.deliver_worker_message(runtime.bindings.host.page.doc, global, payload, &mut events),
                    _ => unreachable!("only message tasks wait for module startup"),
                }
                if stopped() { break; }
            }
        }
        if !stopped() { runtime.turn(&mut events); }
        events.append(&mut runtime.bindings.host.events_out);
        forward(&link, &mut events);
        // A module graph may have finished, leaving messages ready to run.
        if stopped() || (!runtime.bindings.host.modules.has_script_loads() && !pending_messages.is_empty()) { continue; }
        link.to_worker.wait(runtime.next_wakeup());
    }
    let closed_itself = !link.terminate.load(Ordering::Acquire);
    link.to_worker.clear();
    runtime.bindings.flush_keepalive_fetches(&mut events);
    // Dropping the session tears down its nested workers, ports, sockets and fetches.
    drop(runtime);
    if closed_itself { link.send_to_main(WorkerToMain::Closed); }
    drop(quota_lease);
}
