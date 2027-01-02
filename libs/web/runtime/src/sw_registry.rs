#![forbid(unsafe_code)]
//! The profile's service worker registrations (Service Workers §3.2, §8): one
//! `ServiceWorkerRegistry` shared by every tab, fetch pool and service worker thread.
//!
//! A registration is a scope URL (same origin, matched by longest prefix) with up to three
//! versions: `installing`, `waiting` and `active`. Each version runs on its own thread
//! (`sw_thread.rs`) while it has work, and sleeps (its thread ends) after 30 s idle; the next
//! event wakes it from the source kept here, with no network. Above the resident
//! thread target, evict idle agents without dropping a pending event.
//!
//! Window realms are clients, each with an inbox (job answers, messages, state changes) and a
//! wake. Active registrations persist in a small index and immutable per-script files.
//! Fetch interception runs on a fetch pool thread: an atomic count skips every lock while no
//! registration is active; else one lock queues the `FetchEvent`, and the pool thread waits for
//! its answer. A worker that answers nothing does not hold the page: its safe requests go to the
//! network after `SW_FETCH_DEADLINE / 2`, all together, and later ones at once until it answers
//! again (`FetchPatience`). A request whose response the worker accepted waits for its body.
use crate::fetch_worker::{DecodedPayload, FetchJob, WorkerFetchClient};
use crate::origin_storage::{atomic_write, quote, read_bounded, DebouncedWriter, Reader};
use crate::structured_wire::WirePayload;
use crate::sw_thread::{self, SwCaller, SwMailbox, SwReply, SwSpawn, SwTask, FETCH_EVENT_LIFETIME};
use crate::{RuntimeConfig, WakeFn};
use makepad_web_net::{CredentialsMode, FetchMetadata, Headers, Origin, RequestDestination, RequestMode, Url};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Target resident service worker threads per profile. In-flight events may temporarily exceed it.
pub const MAX_SW_THREADS: usize = 8;
/// The longest a fetch waits for a service worker's answer.
pub const SW_FETCH_DEADLINE: Duration = Duration::from_secs(10);
const MAX_INDEX_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwState { Parsed, Installing, Installed, Activating, Activated, Redundant }

impl SwState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Parsed => "parsed", Self::Installing => "installing", Self::Installed => "installed",
            Self::Activating => "activating", Self::Activated => "activated", Self::Redundant => "redundant",
        }
    }
}

pub struct SwFetchInterceptRequest {
    pub url: Url,
    pub method: String,
    pub headers: Headers,
    pub body: Vec<u8>,
    pub mode: RequestMode,
    pub credentials: CredentialsMode,
    pub destination: RequestDestination,
    pub client_id: String,
}

pub enum SwFetchInterceptResult {
    /// SW called `event.respondWith(response)`.
    Responded { status: u16, headers: Headers, body: Vec<u8>, final_url: Url },
    /// SW did not call `respondWith` (or had no fetch listener) — fall back to network.
    Fallthrough,
    /// SW called `respondWith(rejectedPromise)` -> network error!
    NetworkError(String),
}

/// How long the fetches queued to one version wait for it. It is the version's, not a request's:
/// requests queued to a stuck worker one after the other all stop waiting together.
struct FetchPatience {
    /// Requests the version has decided nothing about.
    waiting: usize,
    /// When the version last answered any request, or was asked the first of those waiting.
    heard: Instant,
    /// It let a request down and has answered none since: one request at a time tries it, briefly.
    silent: bool,
}

impl FetchPatience {
    fn new() -> Self { Self { waiting: 0, heard: Instant::now(), silent: false } }

    /// Whether a request waits for the version at all, counting it if so. A silent version only
    /// gets requests that can be sent again.
    fn ask(&mut self, now: Instant, safe: bool) -> bool {
        if self.silent && (self.waiting != 0 || !safe) { return false; }
        if self.waiting == 0 { self.heard = now; }
        self.waiting += 1;
        true
    }

    /// When a safe request asked at `asked` stops waiting.
    fn deadline(&self, asked: Instant, timeout: Duration) -> Instant {
        (asked + timeout).min(self.quiet_until(timeout))
    }

    /// When a version that still answers nothing counts as silent.
    fn quiet_until(&self, timeout: Duration) -> Instant {
        self.heard + if self.silent { timeout / 10 } else { timeout / 2 }
    }

    fn answered(&mut self, now: Instant) { (self.heard, self.silent) = (now, false); }
}

pub trait ServiceWorkerFetchHook: Send + Sync {
    fn intercept(&self, origin: &Origin, req: SwFetchInterceptRequest, timeout: Duration) -> SwFetchInterceptResult;
}

/// The profile's registrations; `Default` keeps them in memory.
#[derive(Default)]
pub struct ServiceWorkerRegistry {
    pub(crate) shared: Arc<RegShared>,
    /// Separate even for two tabs at exactly the same URL.
    client: Mutex<Option<String>>,
}

impl ServiceWorkerRegistry {
    pub(crate) fn for_pool(mut config: RuntimeConfig) -> RuntimeConfig {
        let shared = &config.shared_sw_registry.shared;
        let namespace = config.profile_id.0;
        let shared = if *shared.namespace.get_or_init(|| namespace) == namespace {
            shared.clone()
        } else {
            // A new namespace cannot inherit registrations or running agents.
            Arc::default()
        };
        config.shared_sw_registry = Arc::new(Self { shared, client: Mutex::default() });
        config
    }

    pub(crate) fn prepare_navigation(&self, pool: &crate::FetchPool) {
        if self.shared.active.load(Ordering::Acquire) > 0 {
            self.shared.lock().spawner.get_or_insert_with(|| pool.worker_client().for_service_worker());
        }
    }

    pub(crate) fn bind(&self, id: Option<String>) {
        *self.client.lock().unwrap_or_else(|e| e.into_inner()) = id;
    }

    pub fn set_timezone(&self, timezone: Option<String>) { self.shared.lock().timezone = timezone; }

    /// Updates the JIT switch for every running service worker thread and any thread started next.
    pub fn set_jit_enabled(&self, enabled: bool) {
        let mut st = self.shared.lock();
        st.jit_enabled = Some(enabled);
        for reg in &st.regs {
            for v in reg.installing.iter().chain(&reg.waiting).chain(&reg.active) {
                if let Some(m) = &v.thread { m.tasks.push(SwTask::SetJitEnabled(enabled)); }
            }
        }
    }

    pub fn memory() -> Self { Self::default() }

    /// Registrations persisted in `<profile_dir>/sw_registrations.json`.
    pub fn profile(profile_dir: PathBuf) -> Self {
        let file = profile_dir.join("sw_registrations.json");
        let state = RegShared::load(&file);
        let active = AtomicUsize::new(state.regs.len());
        let st = Arc::new(Mutex::new(state));
        let snapshot = st.clone();
        let writer = DebouncedWriter::new("web-sw-registry", move || RegShared::save(&file, &snapshot));
        let shared = RegShared { st, active, writer: Some(writer), broadcasts: Default::default(), worker_quota: Arc::default(), namespace: Default::default() };
        Self { shared: Arc::new(shared), client: Mutex::default() }
    }
}

impl ServiceWorkerFetchHook for ServiceWorkerRegistry {
    fn intercept(&self, origin: &Origin, req: SwFetchInterceptRequest, timeout: Duration) -> SwFetchInterceptResult {
        self.shared.intercept(origin, req, timeout)
    }
}

/// `SharedFetchClient::execute`'s hook: the service worker's response to an http(s) `job`, or
/// `None` to go to the network. A navigation chooses a registration by URL.
/// A subresource goes only to the requesting client's active controller,
/// including for cross-origin URLs. A service worker bypasses this hook.
pub(crate) fn intercept_job(job: &FetchJob, meta: &FetchMetadata, config: &RuntimeConfig) -> Result<Option<DecodedPayload>, String> {
    let shared = &config.shared_sw_registry.shared;
    if config.skip_service_worker || shared.active.load(Ordering::Acquire) == 0 || !matches!(job.url.scheme(), "http" | "https")
        || (job.mode == RequestMode::SameOrigin && job.origin.as_ref().is_some_and(|o| !o.same_origin(&job.url.origin()))) {
        return Ok(None);
    }
    let (origin, client_id) = if job.mode == RequestMode::Navigate {
        (job.url.origin(), String::new())
    } else {
        let Some(origin) = job.origin.clone() else { return Ok(None) };
        let Some(client) = config.shared_sw_registry.client.lock().unwrap_or_else(|e| e.into_inner()).clone() else { return Ok(None) };
        (origin, client)
    };
    let req = SwFetchInterceptRequest {
        url: job.url.clone(), method: job.method.clone(), headers: job.headers.clone(), body: job.body.clone(),
        mode: job.mode, credentials: job.credentials, destination: meta.destination, client_id,
    };
    match config.shared_sw_registry.intercept(&origin, req, SW_FETCH_DEADLINE) {
        SwFetchInterceptResult::Fallthrough => Ok(None),
        SwFetchInterceptResult::NetworkError(e) => Err(e),
        SwFetchInterceptResult::Responded { status, headers, body, final_url } => {
            let content_type = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-type")).map(|(_, v)| v.to_string());
            Ok(Some(DecodedPayload::Bytes { bytes: body, headers, content_type, final_url, status, status_text: None, redirected: false, manual_redirect: false, same_origin_chain: true }))
        }
    }
}

/// One version of a registration's worker; `thread` while it runs (not asleep).
pub(crate) struct Ver {
    id: u64, script_url: Url, source: Arc<str>, state: SwState, thread: Option<Arc<SwMailbox>>, skip_waiting: bool, last_used: Instant,
    patience: FetchPatience,
}

pub(crate) struct Reg {
    id: u64, origin: Origin, scope: Url, installing: Option<Ver>, waiting: Option<Ver>, active: Option<Ver>,
}

impl Reg {
    fn versions_mut(&mut self) -> impl Iterator<Item = &mut Ver> {
        self.installing.iter_mut().chain(self.waiting.iter_mut()).chain(self.active.iter_mut())
    }
    fn newest(&self) -> Option<&Ver> { self.installing.as_ref().or(self.waiting.as_ref()).or(self.active.as_ref()) }
}

/// What a window realm learns from the registry.
pub(crate) enum ClientNote {
    /// A `register()`/`update()` answer: the registration, or a DOMException name and message.
    Job { job: u64, result: Result<u64, (String, String)> },
    Message { payload: WirePayload },
    /// Some version changed state, or the client's controller changed.
    Changed,
}

/// A window realm: its URL, the registration controlling it, its inbox and wake.
struct ClientRec { origin: Origin, url: Url, controller: Option<u64>, inbox: VecDeque<ClientNote>, wake: Option<WakeFn> }

#[derive(Clone)]
pub(crate) struct VerInfo { pub id: u64, pub script_url: String, pub state: SwState }

pub(crate) struct RegInfo { pub scope: String, pub installing: Option<VerInfo>, pub waiting: Option<VerInfo>, pub active: Option<VerInfo> }

#[derive(Default)]
pub(crate) struct RegState {
    timezone: Option<String>,
    jit_enabled: Option<bool>,
    regs: Vec<Reg>,
    next_id: u64,
    clients: HashMap<String, ClientRec>,
    /// A client to spawn threads with when a sleeping version wakes; any window's will do.
    spawner: Option<WorkerFetchClient>,
    /// Threads still fetching a script, before they have a version.
    fetching: usize,
    /// One running update per scope. The entry stays present through
    /// install.waitUntil, even when no further job has arrived yet.
    updates: HashMap<String, VecDeque<SwSpawn>>,
}

#[derive(Default)]
pub(crate) struct RegShared {
    pub(crate) worker_quota: Arc<crate::OriginWorkerQuota>,
    namespace: std::sync::OnceLock<crate::StorageNamespace>,
    // When the embedder supplies no hub, a worker spawned from the fetch client's
    // earlier configuration still needs to reach the registering document.
    broadcasts: std::sync::OnceLock<Arc<crate::BroadcastHub>>,
    writer: Option<DebouncedWriter>,
    st: Arc<Mutex<RegState>>,
    /// Registrations with an active version: zero lets every fetch skip the lock.
    active: AtomicUsize,
}

impl Drop for RegShared {
    fn drop(&mut self) {
        // A context teardown must interrupt running JS and wake idle agents.
        // Keep registrations intact for the final background writer snapshot.
        for reg in &mut self.lock().regs {
            for version in reg.versions_mut() {
                if let Some(mailbox) = version.thread.take() { mailbox.stop(); }
            }
        }
    }
}

fn info(v: &Ver) -> VerInfo { VerInfo { id: v.id, script_url: v.script_url.to_string(), state: v.state } }

/// Whether `url` is under `scope` (same origin, path prefix).
pub(crate) fn in_scope(scope: &Url, url: &Url) -> bool {
    url.origin().same_origin(&scope.origin()) && url.to_string().starts_with(&scope.to_string())
}

/// Ends a version: redundant, its thread told to stop.
fn retire(v: &mut Ver) {
    v.state = SwState::Redundant;
    if let Some(m) = v.thread.take() { m.stop(); }
}

impl RegShared {
    pub(crate) fn broadcasts(&self) -> Arc<crate::BroadcastHub> {
        self.broadcasts.get_or_init(crate::BroadcastHub::new).clone()
    }

    pub(crate) fn jit_enabled(&self) -> Option<bool> { self.lock().jit_enabled }

    fn lock(&self) -> MutexGuard<'_, RegState> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn notify_origin(st: &mut RegState, origin: &Origin, note: impl Fn() -> ClientNote) {
        let ids: Vec<String> = st.clients.iter().filter(|(_, c)| c.origin.same_origin(origin)).map(|(k, _)| k.clone()).collect();
        for id in ids { Self::notify(st, &id, note()); }
    }

    fn notify(st: &mut RegState, client: &str, note: ClientNote) {
        if let Some(c) = st.clients.get_mut(client) {
            c.inbox.push_back(note);
            if let Some(w) = &c.wake { w(); }
        }
    }

    fn recount(&self, st: &RegState) {
        let n = st.regs.iter().filter(|r| r.active.is_some()).count();
        self.active.store(n, Ordering::Release);
    }

    /// The registration whose scope is the longest prefix of `url`.
    fn matching(st: &RegState, url: &Url) -> Option<usize> {
        st.regs.iter().enumerate().filter(|(_, r)| in_scope(&r.scope, url))
            .max_by_key(|(_, r)| r.scope.to_string().len()).map(|(i, _)| i)
    }

    fn find_ver(st: &mut RegState, ver: u64) -> Option<(usize, &mut Ver)> {
        st.regs.iter_mut().enumerate().find_map(|(i, r)| r.versions_mut().find(|v| v.id == ver).map(|v| (i, v)))
    }

    fn live_threads(st: &RegState) -> usize {
        st.fetching + st.regs.iter().map(|r| [&r.installing, &r.waiting, &r.active].iter()
            .filter(|v| v.as_ref().is_some_and(|v| v.thread.is_some())).count()).sum::<usize>()
    }

    /// Stops the least recently used idle threads until a new one fits.
    fn make_room(st: &mut RegState) {
        while Self::live_threads(st) >= MAX_SW_THREADS {
            let lru = st.regs.iter_mut().filter_map(|r| r.active.as_mut())
                .filter(|v| v.thread.as_ref().is_some_and(|m| m.can_sleep()))
                .min_by_key(|v| v.last_used);
            let Some(v) = lru else { break };
            if let Some(m) = v.thread.take() { m.stop(); }
        }
    }

    /// The thread of version `ver`, woken from its kept source if it sleeps.
    fn ensure_thread(self: &Arc<Self>, st: &mut RegState, ver: u64) -> Option<Arc<SwMailbox>> {
        let (i, v) = Self::find_ver(st, ver)?;
        v.last_used = Instant::now();
        if let Some(m) = &v.thread { return Some(m.clone()); }
        let (script_url, source) = (v.script_url.clone(), v.source.clone());
        let client = st.spawner.clone()?;
        Self::make_room(st);
        let mailbox = Arc::new(SwMailbox::default());
        let scope = st.regs[i].scope.clone();
        let spec = SwSpawn { timezone: st.timezone.clone(), shared: Arc::downgrade(self), ver_id: ver, script_url, scope, source: Some(source), job: None,
            client, mailbox: mailbox.clone() };
        sw_thread::spawn(spec).ok()?;
        Self::find_ver(st, ver)?.1.thread = Some(mailbox.clone());
        Some(mailbox)
    }

    fn intercept(self: &Arc<Self>, origin: &Origin, req: SwFetchInterceptRequest, timeout: Duration) -> SwFetchInterceptResult {
        let mut st = self.lock();
        let reg = if req.client_id.is_empty() {
            Self::matching(&st, &req.url).map(|i| &st.regs[i])
        } else {
            st.clients.get(&req.client_id).filter(|c| c.origin.same_origin(origin))
                .and_then(|c| c.controller).and_then(|id| st.regs.iter().find(|r| r.id == id))
        };
        let Some(ver) = reg.filter(|r| r.origin.same_origin(origin)).and_then(|r| r.active.as_ref()).map(|v| v.id)
            else { return SwFetchInterceptResult::Fallthrough };
        // The worker may already have sent the request on. Only a safe one can be sent again.
        let safe = matches!(req.method.as_str(), "GET" | "HEAD" | "OPTIONS");
        let asked = Instant::now();
        let Some(mailbox) = self.ensure_thread(&mut st, ver) else { return SwFetchInterceptResult::Fallthrough };
        let Some((_, v)) = Self::find_ver(&mut st, ver) else { return SwFetchInterceptResult::Fallthrough };
        if !v.patience.ask(asked, safe) { return SwFetchInterceptResult::Fallthrough; }
        let mut deadline = if safe { v.patience.deadline(asked, timeout) } else { asked + timeout };
        let (reply, rx) = channel();
        let waiting = Arc::new(());
        mailbox.tasks.push(SwTask::Fetch(req, SwCaller { reply, waits: Arc::downgrade(&waiting) }));
        drop(st);
        let mut accepted = false;
        loop {
            let reply = rx.recv_timeout(deadline.saturating_duration_since(Instant::now()));
            let (now, mut st) = (Instant::now(), self.lock());
            let mut patience = Self::find_ver(&mut st, ver).map(|(_, v)| &mut v.patience);
            let timed_out = matches!(reply, Err(RecvTimeoutError::Timeout));
            let result = match reply {
                Ok(SwReply::Settled(result)) => result,
                Ok(SwReply::Accepted) => {
                    // The worker has decided: this request no longer tells whether it is stuck.
                    if let Some(p) = patience.filter(|_| !accepted) { p.waiting -= 1; }
                    (accepted, deadline) = (true, now + FETCH_EVENT_LIFETIME);
                    continue;
                }
                Err(_) if accepted => SwFetchInterceptResult::NetworkError("The service worker did not finish its response".into()),
                Err(RecvTimeoutError::Timeout) if safe => {
                    if let Some(p) = &mut patience {
                        // It may have answered others meanwhile.
                        deadline = p.deadline(asked, timeout);
                        if deadline > now { continue; }
                        p.silent |= now >= p.quiet_until(timeout);
                    }
                    SwFetchInterceptResult::Fallthrough
                }
                // The worker stopped without answering (unregistered, replaced): the network answers.
                Err(RecvTimeoutError::Disconnected) if safe => SwFetchInterceptResult::Fallthrough,
                Err(RecvTimeoutError::Disconnected) => SwFetchInterceptResult::NetworkError("The service worker stopped without answering".into()),
                Err(RecvTimeoutError::Timeout) => SwFetchInterceptResult::NetworkError("The service worker did not answer in time".into()),
            };
            if let Some(p) = patience.filter(|_| !accepted) { p.waiting -= 1; }
            drop(st);
            if timed_out {
                // Take back what the worker has not begun, so that a stuck one's queue does not grow.
                drop(waiting);
                mailbox.tasks.retain(SwTask::wanted);
            }
            return result;
        }
    }

    /// Version `ver` decided about a fetch, perhaps one nobody waits for any more.
    pub(crate) fn fetch_answered(&self, ver: u64) {
        if let Some((_, v)) = Self::find_ver(&mut self.lock(), ver) { v.patience.answered(Instant::now()); }
    }

    pub(crate) fn add_client(&self, id: [u8; 16], url: &Url, wake: Option<WakeFn>, spawner: WorkerFetchClient) -> String {
        let mut st = self.lock();
        // A deterministic or unavailable entropy source must never let a tab
        // replace another client's controller or receive its port transfers.
        let mut token = u128::from_be_bytes(id);
        let mut id = format!("{token:032x}");
        while st.clients.contains_key(&id) {
            token = token.wrapping_add(1);
            id = format!("{token:032x}");
        }
        let controller = Self::matching(&st, url).filter(|&i| st.regs[i].active.is_some()).map(|i| st.regs[i].id);
        st.spawner = Some(spawner);
        st.clients.insert(id.clone(), ClientRec { origin: url.origin(), url: url.clone(), controller, inbox: VecDeque::new(), wake });
        id
    }

    pub(crate) fn remove_client(self: &Arc<Self>, id: &str) {
        let mut st = self.lock();
        if st.clients.remove(id).and_then(|c| c.controller).is_some() {
            for i in 0..st.regs.len() { self.try_activate(&mut st, i); }
        }
    }

    pub(crate) fn take_notes(&self, client: &str) -> Vec<ClientNote> {
        self.lock().clients.get_mut(client).map_or_else(Vec::new, |c| c.inbox.drain(..).collect())
    }

    pub(crate) fn has_notes(&self, client: &str) -> bool {
        self.lock().clients.get(client).is_some_and(|c| !c.inbox.is_empty())
    }

    /// The client's controller: the active version of its registration.
    pub(crate) fn controller_of(&self, client: &str) -> Option<VerInfo> {
        let st = self.lock();
        let reg = st.clients.get(client)?.controller?;
        st.regs.iter().find(|r| r.id == reg)?.active.as_ref().map(info)
    }

    pub(crate) fn info(&self, reg: u64) -> Option<RegInfo> {
        let st = self.lock();
        let r = st.regs.iter().find(|r| r.id == reg)?;
        Some(RegInfo { scope: r.scope.to_string(), installing: r.installing.as_ref().map(info),
            waiting: r.waiting.as_ref().map(info), active: r.active.as_ref().map(info) })
    }

    pub(crate) fn version_state(&self, ver: u64) -> Option<SwState> {
        Self::find_ver(&mut self.lock(), ver).map(|(_, v)| v.state)
    }

    /// The registration for `url` (`getRegistration`), or every one of `origin`.
    pub(crate) fn lookup(&self, origin: &Origin, url: Option<&Url>) -> Vec<u64> {
        let st = self.lock();
        match url {
            Some(url) => Self::matching(&st, url).filter(|&i| st.regs[i].origin.same_origin(origin))
                .map(|i| st.regs[i].id).into_iter().collect(),
            None => st.regs.iter().filter(|r| r.origin.same_origin(origin)).map(|r| r.id).collect(),
        }
    }

    /// Starts an update job (Service Workers §3.2.4): a thread fetches the script and answers
    /// `client`'s `job` with the registration or an error.
    pub(crate) fn register(self: &Arc<Self>, client: &str, job: u64, script_url: Url, scope: Url, spawner: WorkerFetchClient) {
        let mut st = self.lock();
        st.next_id += 1;
        let ver_id = st.next_id;
        let mailbox = Arc::new(SwMailbox::default());
        let key = scope.to_string();
        let spec = SwSpawn { timezone: st.timezone.clone(), shared: Arc::downgrade(self), ver_id, script_url, scope, source: None,
            job: Some((job, client.into())), client: spawner, mailbox };
        if let Some(q) = st.updates.get_mut(&key) { q.push_back(spec); return; }
        st.updates.insert(key.clone(), VecDeque::from([spec]));
        Self::next_update(&mut st, &key);
    }

    fn next_update(st: &mut RegState, key: &str) {
        while let Some(spec) = st.updates.get_mut(key).and_then(VecDeque::pop_front) {
            let (job, client) = spec.job.clone().expect("only registration jobs are queued");
            Self::make_room(st);
            match sw_thread::spawn(spec) {
                Ok(()) => { st.fetching += 1; return; }
                Err(e) => Self::notify(st, &client, ClientNote::Job { job, result: Err(("AbortError".into(), e.to_string())) }),
            }
        }
        st.updates.remove(key);
    }

    /// The scope and newest script of `reg`, for `update()`.
    pub(crate) fn update_target(&self, reg: u64) -> Option<(Url, Url)> {
        let st = self.lock();
        let r = st.regs.iter().find(|r| r.id == reg)?;
        Some((r.newest()?.script_url.clone(), r.scope.clone()))
    }

    pub(crate) fn unregister(&self, reg: u64) -> bool {
        let mut st = self.lock();
        let Some(i) = st.regs.iter().position(|r| r.id == reg) else { return false };
        let mut r = st.regs.remove(i);
        r.versions_mut().for_each(retire);
        if r.installing.is_some() { Self::next_update(&mut st, &r.scope.to_string()); }
        self.recount(&st);
        Self::notify_origin(&mut st, &r.origin, || ClientNote::Changed);
        self.schedule_save();
        true
    }

    pub(crate) fn job_failed(&self, scope: &Url, job: (u64, String), name: &str, message: String) {
        let mut st = self.lock();
        st.fetching = st.fetching.saturating_sub(1);
        Self::notify(&mut st, &job.1, ClientNote::Job { job: job.0, result: Err((name.into(), message)) });
        Self::next_update(&mut st, &scope.to_string());
    }

    /// The script fetched for `job` is byte-identical to the registration's newest: the job
    /// resolves with the registration and the thread ends (`true`).
    pub(crate) fn unchanged(&self, job: &(u64, String), scope: &Url, script_url: &Url, source: &str) -> bool {
        let mut st = self.lock();
        let same = st.regs.iter().find(|r| &r.scope == scope)
            .filter(|r| r.newest().is_some_and(|v| &v.script_url == script_url && &*v.source == source)).map(|r| r.id);
        if let Some(id) = same {
            st.fetching = st.fetching.saturating_sub(1);
            Self::notify(&mut st, &job.1, ClientNote::Job { job: job.0, result: Ok(id) });
            Self::next_update(&mut st, &scope.to_string());
        }
        same.is_some()
    }

    /// The new version's script ran: it becomes the registration's `installing` worker (the
    /// registration made first if new), and the job resolves (Service Workers §3.2.6 step 4).
    pub(crate) fn begin_install(&self, job: &(u64, String), ver_id: u64, scope: &Url, script_url: &Url, source: Arc<str>, mailbox: Arc<SwMailbox>) {
        let mut st = self.lock();
        st.fetching = st.fetching.saturating_sub(1);
        let i = st.regs.iter().position(|r| &r.scope == scope).unwrap_or_else(|| {
            st.next_id += 1;
            let id = st.next_id;
            st.regs.push(Reg { id, origin: scope.origin(), scope: scope.clone(), installing: None, waiting: None, active: None });
            st.regs.len() - 1
        });
        let ver = Ver { id: ver_id, script_url: script_url.clone(), source, state: SwState::Installing, thread: Some(mailbox),
            skip_waiting: false, last_used: Instant::now(), patience: FetchPatience::new() };
        if let Some(mut old) = st.regs[i].installing.replace(ver) { retire(&mut old); }
        let (reg, origin) = (st.regs[i].id, st.regs[i].origin.clone());
        Self::notify(&mut st, &job.1, ClientNote::Job { job: job.0, result: Ok(reg) });
        Self::notify_origin(&mut st, &origin, || ClientNote::Changed);
    }

    /// The `install` event settled: the version waits, or activates at once.
    pub(crate) fn install_done(self: &Arc<Self>, ver: u64, ok: bool) {
        let mut st = self.lock();
        let Some(i) = st.regs.iter().position(|r| r.installing.as_ref().is_some_and(|v| v.id == ver)) else { return };
        let mut v = st.regs[i].installing.take().unwrap();
        v.state = SwState::Installed;
        if !ok { retire(&mut v); } else if let Some(mut old) = st.regs[i].waiting.replace(v) { retire(&mut old); }
        let origin = st.regs[i].origin.clone();
        let scope = st.regs[i].scope.to_string();
        if st.regs[i].newest().is_none() { st.regs.remove(i); } else { self.try_activate(&mut st, i); }
        Self::notify_origin(&mut st, &origin, || ClientNote::Changed);
        Self::next_update(&mut st, &scope);
    }

    /// Promotes the waiting version when nothing holds it back: no active version, `skipWaiting()`,
    /// or no client the active one controls.
    fn try_activate(self: &Arc<Self>, st: &mut RegState, i: usize) {
        let Some(r) = st.regs.get(i) else { return };
        let Some(w) = &r.waiting else { return };
        let controlled = st.clients.values().any(|c| c.controller == Some(r.id));
        if r.active.is_some() && !w.skip_waiting && controlled { return; }
        let r = &mut st.regs[i];
        let mut v = r.waiting.take().unwrap();
        v.state = SwState::Activating;
        let id = v.id;
        if let Some(mut old) = r.active.replace(v) { retire(&mut old); }
        if let Some(m) = self.ensure_thread(st, id) { m.tasks.push(SwTask::Activate); }
        self.recount(st);
    }

    pub(crate) fn activate_done(&self, ver: u64) {
        let mut st = self.lock();
        let Some((i, v)) = Self::find_ver(&mut st, ver) else { return };
        if v.state != SwState::Activating { return; }
        v.state = SwState::Activated;
        let origin = st.regs[i].origin.clone();
        self.recount(&st);
        self.schedule_save();
        Self::notify_origin(&mut st, &origin, || ClientNote::Changed);
    }

    pub(crate) fn skip_waiting(self: &Arc<Self>, ver: u64) {
        let mut st = self.lock();
        let Some((i, v)) = Self::find_ver(&mut st, ver) else { return };
        v.skip_waiting = true;
        if st.regs[i].waiting.as_ref().is_some_and(|w| w.id == ver) {
            self.try_activate(&mut st, i);
            let origin = st.regs[i].origin.clone();
            Self::notify_origin(&mut st, &origin, || ClientNote::Changed);
        }
    }

    /// `clients.claim()`: the active version `ver` controls every client in its scope.
    pub(crate) fn claim(&self, ver: u64) {
        let mut st = self.lock();
        let Some(r) = st.regs.iter().find(|r| r.active.as_ref().is_some_and(|v| v.id == ver)) else { return };
        let id = r.id;
        let claimed: Vec<String> = st.clients.iter()
            .filter(|(_, c)| c.controller != Some(id) && Self::matching(&st, &c.url).is_some_and(|i| st.regs[i].id == id))
            .map(|(k, _)| k.clone()).collect();
        for c in &claimed {
            st.clients.get_mut(c).unwrap().controller = Some(id);
            Self::notify(&mut st, c, ClientNote::Changed);
        }
    }

    /// `clients.matchAll()`: the id and URL of the clients `ver` controls (or of its origin).
    pub(crate) fn clients_of(&self, ver: u64, include_uncontrolled: bool) -> Vec<(String, String)> {
        let mut st = self.lock();
        let Some((i, _)) = Self::find_ver(&mut st, ver) else { return vec![] };
        let (id, origin) = (st.regs[i].id, st.regs[i].origin.clone());
        let mut out: Vec<_> = st.clients.iter()
            .filter(|(_, c)| c.controller == Some(id) || (include_uncontrolled && c.origin.same_origin(&origin)))
            .map(|(k, c)| (k.clone(), c.url.to_string())).collect();
        out.sort();
        out
    }

    fn message_client<'a>(st: &'a mut RegState, ver: u64, client: &str) -> Option<&'a mut ClientRec> {
        let (i, _) = Self::find_ver(st, ver)?;
        let c = st.clients.get_mut(client)?;
        c.origin.same_origin(&st.regs[i].origin).then_some(c)
    }

    pub(crate) fn post_to_client(&self, ver: u64, client: &str, payload: WirePayload) {
        let wake = {
            let mut st = self.lock();
            let Some(c) = Self::message_client(&mut st, ver, client) else { return };
            c.inbox.push_back(ClientNote::Message { payload });
            c.wake.clone()
        };
        if let Some(w) = wake { w(); }
    }

    /// A page's `ServiceWorker.postMessage`: a `message` event in version `ver`, waking it.
    pub(crate) fn post_to_worker(self: &Arc<Self>, ver: u64, client: &str, payload: WirePayload) -> bool {
        let mut st = self.lock();
        let Some(c) = Self::message_client(&mut st, ver, client) else { return false };
        let url = c.url.to_string();
        let Some(m) = self.ensure_thread(&mut st, ver) else { return false };
        m.tasks.push(SwTask::Message { payload, client_id: client.into(), client_url: url });
        true
    }

    /// A version's thread has been idle: it may end unless work came meanwhile.
    pub(crate) fn idle_exit(&self, ver: u64, mailbox: &Arc<SwMailbox>) -> bool {
        let mut st = self.lock();
        if !mailbox.tasks.is_empty() { return false; }
        let mine = |v: &&mut Ver| v.thread.as_ref().is_some_and(|m| Arc::ptr_eq(m, mailbox));
        if let Some(v) = Self::find_ver(&mut st, ver).map(|(_, v)| v).filter(mine) { v.thread = None; }
        true
    }

    // ----- persistence -----

    fn load(file: &Path) -> RegState {
        let text = match read_bounded(file, MAX_INDEX_BYTES) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return RegState::default(),
            Err(e) => { eprintln!("ServiceWorker: could not read registration index: {e}"); return RegState::default(); }
        };
        Self::decode(file, &text).unwrap_or_else(|| {
            eprintln!("ServiceWorker: ignoring a corrupt registration index");
            RegState::default()
        })
    }

    fn digest(source: &str) -> String {
        makepad_web_crypto::digest(makepad_web_crypto::HashAlg::Sha256, source.as_bytes())
            .iter().map(|b| format!("{b:02x}")).collect()
    }

    fn script_file(file: &Path, digest: &str) -> Option<PathBuf> {
        (digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| file.with_file_name("sw").join(digest))
    }

    fn decode(file: &Path, text: &str) -> Option<RegState> {
        let mut st = RegState::default();
        let mut r = Reader(text);
        if !r.token('[') { return None; }
        if !r.token(']') {
            loop {
                let (mut scope, mut script, mut source, mut digest) = (None, None, None, None);
                r.object(|r, key| {
                    let slot = match key.as_str() {
                        "scope" => &mut scope, "script" => &mut script, "source" => &mut source, "sha256" => &mut digest,
                        _ => return None,
                    };
                    if slot.replace(r.string()?).is_some() { return None; }
                    Some(())
                })?;
                let (scope, script_url) = (Url::parse(&scope?).ok()?, Url::parse(&script?).ok()?);
                // Legacy inline scripts move to individual files at the next save.
                // A missing or corrupt script invalidates just its own registration.
                let source = match (source, digest) {
                    (Some(source), None) => Some(source),
                    (None, Some(digest)) => Self::script_file(file, &digest)
                        .and_then(|path| read_bounded(&path, MAX_INDEX_BYTES).ok())
                        .filter(|text| Self::digest(text) == digest),
                    _ => return None,
                };
                if let Some(source) = source.filter(|_| scope.origin().same_origin(&script_url.origin())) {
                    st.next_id += 2;
                    let ver = Ver { id: st.next_id, script_url, source: source.into(), state: SwState::Activated, thread: None,
                        skip_waiting: false, last_used: Instant::now(), patience: FetchPatience::new() };
                    st.regs.push(Reg { id: st.next_id - 1, origin: scope.origin(), scope, installing: None, waiting: None, active: Some(ver) });
                }
                if r.token(']') { break; }
                if !r.token(',') { return None; }
            }
        }
        r.0.trim().is_empty().then_some(st)
    }

    fn schedule_save(&self) {
        let Some(writer) = &self.writer else { return };
        if let Err(e) = writer.schedule() { eprintln!("ServiceWorker: could not queue registrations: {e}"); }
    }

    fn save(file: &Path, st: &Mutex<RegState>) -> io::Result<()> {
        let active: Vec<_> = st.lock().unwrap_or_else(|e| e.into_inner()).regs.iter().filter_map(|r| {
            let v = r.active.as_ref()?;
            Some((r.scope.clone(), v.script_url.clone(), v.source.clone()))
        }).collect();
        let mut out = String::from("[");
        let mut live = std::collections::HashSet::new();
        for (scope, script, source) in active {
            if out.len() > 1 { out.push(','); }
            out.push_str("\n{\"scope\":");
            quote(&mut out, &scope.to_string(), MAX_INDEX_BYTES)?;
            out.push_str(",\"script\":");
            quote(&mut out, &script.to_string(), MAX_INDEX_BYTES)?;
            let digest = Self::digest(&source);
            let path = Self::script_file(file, &digest).unwrap();
            if !path.try_exists()? { atomic_write(&path, source.as_bytes())?; }
            out.push_str(",\"sha256\":");
            quote(&mut out, &digest, MAX_INDEX_BYTES)?;
            live.insert(digest);
            out.push('}');
            if out.len() > MAX_INDEX_BYTES - 3 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "service worker registration index too large"));
            }
        }
        out.push_str("\n]\n");
        atomic_write(file, out.as_bytes())?;
        // Never retire the previous revision's bodies before committing the index.
        if let Ok(files) = std::fs::read_dir(file.with_file_name("sw")) {
            for entry in files.flatten() {
                let Ok(name) = entry.file_name().into_string() else { continue };
                if !live.contains(&name) && Self::script_file(file, &name).is_some() {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// A version nothing answers for: its thread is only a mailbox. One stuck worker costs the
    /// requests waiting for it half a deadline in all, not each its own, and those after it nothing.
    #[test]
    fn a_silent_worker_gives_its_requests_to_the_network_and_gets_them_back_once_it_answers() {
        const TIMEOUT: Duration = Duration::from_millis(600);
        let url = Url::parse("https://a.test/").unwrap();
        let registry = ServiceWorkerRegistry::memory();
        let mailbox = Arc::new(SwMailbox::default());
        registry.shared.lock().regs.push(Reg { id: 1, origin: url.origin(), scope: url.clone(), installing: None, waiting: None, active: Some(Ver {
            id: 2, script_url: url.clone(), source: "".into(), state: SwState::Activated, thread: Some(mailbox.clone()), skip_waiting: false,
            last_used: Instant::now(), patience: FetchPatience::new() }) });
        let ask = |method: &str| {
            let start = Instant::now();
            let req = SwFetchInterceptRequest { url: url.clone(), method: method.into(), headers: Vec::new(), body: vec![], mode: RequestMode::Navigate,
                credentials: CredentialsMode::Include, destination: RequestDestination::Document, client_id: String::new() };
            (registry.intercept(&url.origin(), req, TIMEOUT), start.elapsed())
        };
        let next_caller = || loop {
            match mailbox.tasks.pop() {
                Some(SwTask::Fetch(_, caller)) => break caller,
                Some(_) => panic!("expected a fetch"),
                None => std::thread::yield_now(),
            }
        };
        let network = |(result, took): (SwFetchInterceptResult, Duration)| {
            assert!(matches!(result, SwFetchInterceptResult::Fallthrough));
            took
        };
        std::thread::scope(|s| {
            let first = s.spawn(|| network(ask("GET")));
            std::thread::sleep(TIMEOUT / 4);
            let later: Vec<_> = (0..4).map(|_| s.spawn(|| network(ask("GET")))).collect();
            assert!(first.join().unwrap() >= TIMEOUT / 2);
            for request in later { assert!(request.join().unwrap() < TIMEOUT / 2, "they stop waiting with the first"); }
        });
        // One request at a time tries the worker, briefly; one that cannot be sent twice never does.
        assert!(network(ask("POST")) < TIMEOUT / 2);
        for _ in 0..3 { assert!(network(ask("GET")) < TIMEOUT / 2); }
        assert!(mailbox.tasks.is_empty(), "a request that stopped waiting leaves nothing queued");
        // It answers, if late: requests wait for it again.
        registry.shared.fetch_answered(2);
        std::thread::scope(|s| {
            let request = s.spawn(|| ask("POST").0);
            next_caller().reply.send(SwReply::Settled(SwFetchInterceptResult::NetworkError("rejected".into()))).unwrap();
            assert!(matches!(request.join().unwrap(), SwFetchInterceptResult::NetworkError(_)), "a rejected respondWith() stays an error");
        });
        // A request the worker may have sent on is never sent again, whether it is stuck or gone.
        assert!(matches!(ask("POST").0, SwFetchInterceptResult::NetworkError(_)));
        for (method, resent) in [("POST", false), ("GET", true)] {
            std::thread::scope(|s| {
                let request = s.spawn(|| ask(method).0);
                drop(next_caller());
                assert_eq!(matches!(request.join().unwrap(), SwFetchInterceptResult::Fallthrough), resent, "{method}");
            });
        }
        // Once the worker accepted a response, the network never replaces it, however slow its body.
        for finishes in [true, false] {
            std::thread::scope(|s| {
                let request = s.spawn(|| ask("GET").0);
                let caller = next_caller();
                caller.reply.send(SwReply::Accepted).unwrap();
                std::thread::sleep(TIMEOUT * 5 / 4);
                assert!(!request.is_finished());
                if finishes {
                    let answer = SwFetchInterceptResult::Responded { status: 200, headers: Vec::new(), body: b"slow".to_vec(), final_url: url.clone() };
                    caller.reply.send(SwReply::Settled(answer)).unwrap();
                }
                drop(caller);
                match request.join().unwrap() {
                    SwFetchInterceptResult::Responded { body, .. } => assert!(finishes && body == b"slow"),
                    SwFetchInterceptResult::NetworkError(_) => assert!(!finishes),
                    SwFetchInterceptResult::Fallthrough => panic!("the network replaced an accepted response"),
                }
            });
        }
        assert_eq!(registry.shared.lock().regs[0].active.as_ref().unwrap().patience.waiting, 0);
    }

    #[test]
    fn registry_loads_before_first_fetch_and_drains_unregister_on_shutdown() {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("makepad-sw-{}-{nonce}", std::process::id()));
        let path = dir.join("sw_registrations.json");
        let text = br#"[{"scope":"https://a.test/","script":"https://a.test/sw.js","source":"call(\"ok\");\n"},
            {"scope":"https://a.test/private/","script":"https://b.test/sw.js","source":"rejected"}]"#;
        atomic_write(&path, text).unwrap();
        let registry = ServiceWorkerRegistry::profile(dir.clone());
        assert_eq!(registry.shared.active.load(Ordering::Acquire), 1);
        {
            let mut st = registry.shared.lock();
            assert_eq!(st.regs.len(), 1);
            let worker = st.regs[0].active.as_ref().unwrap();
            assert_eq!(&*worker.source, "call(\"ok\");\n");
            let ver = worker.id;
            for (id, host) in [("local", "a"), ("remote", "b")] {
                let url = Url::parse(&format!("https://{host}.test/")).unwrap();
                st.clients.insert(id.into(), ClientRec { origin: url.origin(), url, controller: None,
                    inbox: VecDeque::new(), wake: None });
            }
            assert!(RegShared::message_client(&mut st, ver, "local").is_some());
            assert!(RegShared::message_client(&mut st, ver, "remote").is_none());
            assert!(RegShared::message_client(&mut st, ver + 1, "local").is_none());
        }
        RegShared::save(&path, &registry.shared.st).unwrap();
        let index = read_bounded(&path, MAX_INDEX_BYTES).unwrap();
        assert!(index.contains("sha256") && !index.contains("call("));
        assert_eq!(&*RegShared::load(&path).regs[0].active.as_ref().unwrap().source, "call(\"ok\");\n");
        let reg = registry.shared.lock().regs[0].id;
        assert!(registry.shared.unregister(reg));
        drop(registry);
        assert!(RegShared::load(&path).regs.is_empty());
        assert_eq!(read_bounded(&path, MAX_INDEX_BYTES).unwrap(), "[\n]\n");
        assert!(read_bounded(&path, 3).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
