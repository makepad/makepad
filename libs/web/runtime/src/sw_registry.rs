#![forbid(unsafe_code)]
//! The profile's service worker registrations (Service Workers §3.2, §8): one
//! `ServiceWorkerRegistry` shared by every tab, fetch pool and service worker thread.
//!
//! A registration is a scope URL (same origin, matched by longest prefix) with up to three
//! versions: `installing`, `waiting` and `active`. Each version runs on its own thread
//! (`sw_thread.rs`) while it has work, and sleeps (its thread ends) after 30 s idle; the next
//! event wakes it from the source kept here, with no network. At most `MAX_SW_THREADS` threads
//! live per profile: a new one first stops the least recently used active thread.
//!
//! Window realms are clients, each with an inbox (job answers, messages, state changes) and a
//! wake. Registrations with an active version persist in `<profile>/sw_registrations.json`.
//! Fetch interception runs on a fetch pool thread: an atomic count skips every lock while no
//! registration is active; else one lock queues the `FetchEvent`, and the pool thread waits for
//! its answer (10 s deadline).
use crate::fetch_worker::{DecodedPayload, FetchJob, WorkerFetchClient};
use crate::structured_wire::WirePayload;
use crate::sw_thread::{self, SwMailbox, SwSpawn, SwTask};
use crate::{RuntimeConfig, WakeFn};
use makepad_web_net::{CredentialsMode, FetchMetadata, Origin, RequestDestination, RequestMode, Url};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Live service worker threads per profile.
pub const MAX_SW_THREADS: usize = 8;
/// How long a fetch waits for a service worker's answer.
pub const SW_FETCH_DEADLINE: Duration = Duration::from_secs(10);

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
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub mode: RequestMode,
    pub credentials: CredentialsMode,
    pub destination: RequestDestination,
    pub client_id: String,
}

pub enum SwFetchInterceptResult {
    /// SW called `event.respondWith(response)`.
    Responded { status: u16, headers: Vec<(String, String)>, body: Vec<u8>, final_url: Url },
    /// SW did not call `respondWith` (or had no fetch listener) — fall back to network.
    Fallthrough,
    /// SW called `respondWith(rejectedPromise)` -> network error!
    NetworkError(String),
}

pub trait ServiceWorkerFetchHook: Send + Sync {
    fn intercept(&self, origin: &Origin, req: SwFetchInterceptRequest, timeout: Duration) -> SwFetchInterceptResult;
}

/// The profile's registrations; `Default` keeps them in memory.
#[derive(Default)]
pub struct ServiceWorkerRegistry {
    pub(crate) shared: Arc<RegShared>,
}

impl ServiceWorkerRegistry {
    pub fn set_timezone(&self, timezone: Option<String>) { self.shared.lock().timezone = timezone; }

    pub fn memory() -> Self { Self::default() }

    /// Registrations persisted in `<profile_dir>/sw_registrations.json`.
    pub fn profile(profile_dir: PathBuf) -> Self {
        let shared = RegShared { file: Some(profile_dir.join("sw_registrations.json")), ..Default::default() };
        Self { shared: Arc::new(shared) }
    }
}

impl ServiceWorkerFetchHook for ServiceWorkerRegistry {
    fn intercept(&self, origin: &Origin, req: SwFetchInterceptRequest, timeout: Duration) -> SwFetchInterceptResult {
        self.shared.intercept(origin, req, timeout)
    }
}

/// `SharedFetchClient::execute`'s hook: the service worker's response to an http(s) `job`, or
/// `None` to go to the network. Skipped for a service worker's own fetches and for requests a
/// document makes to another origin (that origin's worker never sees them).
pub(crate) fn intercept_job(job: &FetchJob, meta: &FetchMetadata, config: &RuntimeConfig) -> Result<Option<DecodedPayload>, String> {
    let shared = &config.shared_sw_registry.shared;
    if config.skip_service_worker || shared.active.load(Ordering::Acquire) == 0 || !matches!(job.url.scheme(), "http" | "https")
        || job.origin.as_ref().is_some_and(|o| !o.same_origin(&job.url.origin())) {
        return Ok(None);
    }
    let req = SwFetchInterceptRequest {
        url: job.url.clone(), method: job.method.clone(), headers: job.headers.clone(), body: job.body.clone(),
        mode: job.mode, credentials: job.credentials, destination: meta.destination, client_id: String::new(),
    };
    match config.shared_sw_registry.intercept(&job.url.origin(), req, SW_FETCH_DEADLINE) {
        SwFetchInterceptResult::Fallthrough => Ok(None),
        SwFetchInterceptResult::NetworkError(e) => Err(e),
        SwFetchInterceptResult::Responded { status, headers, body, final_url } => {
            let content_type = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-type")).map(|(_, v)| v.clone());
            Ok(Some(DecodedPayload::Bytes { bytes: body, headers, content_type, final_url, status, redirected: false, manual_redirect: false, same_origin_chain: true }))
        }
    }
}

/// One version of a registration's worker; `thread` while it runs (not asleep).
pub(crate) struct Ver {
    id: u64, script_url: Url, source: Arc<str>, state: SwState, thread: Option<Arc<SwMailbox>>, skip_waiting: bool, last_used: Instant,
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
    loaded: bool,
    regs: Vec<Reg>,
    next_id: u64,
    clients: HashMap<String, ClientRec>,
    /// A client to spawn threads with when a sleeping version wakes; any window's will do.
    spawner: Option<WorkerFetchClient>,
    /// Threads still fetching a script, before they have a version.
    fetching: usize,
}

#[derive(Default)]
pub(crate) struct RegShared {
    file: Option<PathBuf>,
    st: Mutex<RegState>,
    /// Registrations with an active version: zero lets every fetch skip the lock.
    active: AtomicUsize,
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
    fn lock(&self) -> MutexGuard<'_, RegState> {
        let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        if !st.loaded { st.loaded = true; self.load(&mut st); }
        st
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

    /// Stops the least recently used active threads until a new one fits.
    fn make_room(st: &mut RegState) {
        while Self::live_threads(st) >= MAX_SW_THREADS {
            let lru = st.regs.iter_mut().filter_map(|r| r.active.as_mut()).filter(|v| v.thread.is_some())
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
        let reg = Self::matching(&st, &req.url).filter(|&i| st.regs[i].origin.same_origin(origin));
        let Some(ver) = reg.and_then(|i| st.regs[i].active.as_ref()).map(|v| v.id)
            else { return SwFetchInterceptResult::Fallthrough };
        let Some(mailbox) = self.ensure_thread(&mut st, ver) else { return SwFetchInterceptResult::Fallthrough };
        let (tx, rx) = channel();
        mailbox.tasks.push(SwTask::Fetch(req, tx));
        drop(st);
        match rx.recv_timeout(timeout) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => SwFetchInterceptResult::NetworkError("The service worker did not answer in time".into()),
            // The worker stopped without answering (evicted, terminated): the network answers.
            Err(RecvTimeoutError::Disconnected) => SwFetchInterceptResult::Fallthrough,
        }
    }

    pub(crate) fn add_client(&self, id: &str, url: &Url, wake: Option<WakeFn>, spawner: WorkerFetchClient) {
        let mut st = self.lock();
        let controller = Self::matching(&st, url).filter(|&i| st.regs[i].active.is_some()).map(|i| st.regs[i].id);
        st.spawner = Some(spawner);
        st.clients.insert(id.into(), ClientRec { origin: url.origin(), url: url.clone(), controller, inbox: VecDeque::new(), wake });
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
            Some(url) => Self::matching(&st, url).map(|i| st.regs[i].id).into_iter().collect(),
            None => st.regs.iter().filter(|r| r.origin.same_origin(origin)).map(|r| r.id).collect(),
        }
    }

    /// Starts an update job (Service Workers §3.2.4): a thread fetches the script and answers
    /// `client`'s `job` with the registration or an error.
    pub(crate) fn register(self: &Arc<Self>, client: &str, job: u64, script_url: Url, scope: Url, spawner: WorkerFetchClient) {
        let mut st = self.lock();
        Self::make_room(&mut st);
        st.next_id += 1;
        let ver_id = st.next_id;
        let mailbox = Arc::new(SwMailbox::default());
        let spec = SwSpawn { timezone: st.timezone.clone(), shared: Arc::downgrade(self), ver_id, script_url, scope, source: None,
            job: Some((job, client.into())), client: spawner, mailbox };
        st.fetching += 1;
        if let Err(e) = sw_thread::spawn(spec) {
            st.fetching -= 1;
            Self::notify(&mut st, client, ClientNote::Job { job, result: Err(("AbortError".into(), e.to_string())) });
        }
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
        self.recount(&st);
        Self::notify_origin(&mut st, &r.origin, || ClientNote::Changed);
        self.save(&st);
        true
    }

    pub(crate) fn job_failed(&self, job: (u64, String), name: &str, message: String) {
        let mut st = self.lock();
        st.fetching = st.fetching.saturating_sub(1);
        Self::notify(&mut st, &job.1, ClientNote::Job { job: job.0, result: Err((name.into(), message)) });
    }

    /// The script fetched for `job` is byte-identical to the registration's newest: the job
    /// resolves with the registration and the thread ends (`true`).
    pub(crate) fn unchanged(&self, job: &(u64, String), scope: &Url, script_url: &Url, source: &str) -> bool {
        let mut st = self.lock();
        let same = st.regs.iter().find(|r| r.scope.to_string() == scope.to_string())
            .filter(|r| r.newest().is_some_and(|v| v.script_url.to_string() == script_url.to_string() && &*v.source == source)).map(|r| r.id);
        if let Some(id) = same {
            st.fetching = st.fetching.saturating_sub(1);
            Self::notify(&mut st, &job.1, ClientNote::Job { job: job.0, result: Ok(id) });
        }
        same.is_some()
    }

    /// The new version's script ran: it becomes the registration's `installing` worker (the
    /// registration made first if new), and the job resolves (Service Workers §3.2.6 step 4).
    pub(crate) fn begin_install(&self, job: &(u64, String), ver_id: u64, scope: &Url, script_url: &Url, source: Arc<str>, mailbox: Arc<SwMailbox>) {
        let mut st = self.lock();
        st.fetching = st.fetching.saturating_sub(1);
        let i = st.regs.iter().position(|r| r.scope.to_string() == scope.to_string()).unwrap_or_else(|| {
            st.next_id += 1;
            let id = st.next_id;
            st.regs.push(Reg { id, origin: scope.origin(), scope: scope.clone(), installing: None, waiting: None, active: None });
            st.regs.len() - 1
        });
        let ver = Ver { id: ver_id, script_url: script_url.clone(), source, state: SwState::Installing, thread: Some(mailbox),
            skip_waiting: false, last_used: Instant::now() };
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
        if st.regs[i].newest().is_none() { st.regs.remove(i); } else { self.try_activate(&mut st, i); }
        Self::notify_origin(&mut st, &origin, || ClientNote::Changed);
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
        self.save(&st);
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

    pub(crate) fn post_to_client(&self, client: &str, payload: WirePayload) {
        Self::notify(&mut self.lock(), client, ClientNote::Message { payload });
    }

    /// A page's `ServiceWorker.postMessage`: a `message` event in version `ver`, waking it.
    pub(crate) fn post_to_worker(self: &Arc<Self>, ver: u64, client: &str, payload: WirePayload) -> bool {
        let mut st = self.lock();
        let url = st.clients.get(client).map(|c| c.url.to_string()).unwrap_or_default();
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

    fn load(&self, st: &mut RegState) {
        let Some(file) = &self.file else { return };
        let Ok(text) = std::fs::read_to_string(file) else { return };
        let Some(strings) = json_strings(&text) else { eprintln!("ServiceWorker: ignoring a corrupt registration index"); return };
        for rec in strings.chunks_exact(6) {
            let [_, scope, _, script, _, source] = rec else { continue };
            let (Ok(scope), Ok(script_url)) = (Url::parse(scope), Url::parse(script)) else { continue };
            st.next_id += 2;
            let ver = Ver { id: st.next_id, script_url, source: source.as_str().into(), state: SwState::Activated, thread: None, skip_waiting: false, last_used: Instant::now() };
            st.regs.push(Reg { id: st.next_id - 1, origin: scope.origin(), scope, installing: None, waiting: None, active: Some(ver) });
        }
        self.recount(st);
    }

    fn save(&self, st: &RegState) {
        let Some(file) = &self.file else { return };
        let mut out = String::from("[");
        for (r, v) in st.regs.iter().filter_map(|r| r.active.as_ref().map(|v| (r, v))) {
            if out.len() > 1 { out.push(','); }
            out.push_str(&format!("\n{{\"scope\":{},\"script\":{},\"source\":{}}}",
                json_quote(&r.scope.to_string()), json_quote(&v.script_url.to_string()), json_quote(&v.source)));
        }
        out.push_str("\n]\n");
        let tmp = file.with_extension("json.tmp");
        let written = file.parent().map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|_| std::fs::write(&tmp, out)).and_then(|_| std::fs::rename(&tmp, file));
        if let Err(e) = written { eprintln!("ServiceWorker: could not save registrations: {e}"); }
    }
}

/// A JSON string literal: quotes and backslashes escaped, control characters as `\\uXXXX`.
fn json_quote(s: &str) -> String {
    let mut out = String::from('"');
    for c in s.chars() {
        match c {
            '"' | '\\' => { out.push('\\'); out.push(c); }
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Every string literal of a JSON text, in order (the index holds only string fields).
fn json_strings(text: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '"' { continue; }
        let mut s = String::new();
        loop {
            match chars.next()? {
                '"' => break,
                '\\' => match chars.next()? {
                    'u' => { let hex: String = chars.by_ref().take(4).collect(); s.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?); }
                    'n' => s.push('\n'), 'r' => s.push('\r'), 't' => s.push('\t'),
                    other => s.push(other),
                },
                c => s.push(c),
            }
        }
        out.push(s);
    }
    Some(out)
}
