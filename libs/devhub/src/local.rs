//! This machine's JITs. A JIT announces itself with its discovery file (written when it starts,
//! removed when it exits: `makepad_remote::discovery`); the hub rescans the registry every
//! [`SCAN`] and follows each JIT's `observe` feed over its local Unix socket. `observe` is the
//! JIT's event ring WITHOUT counting as a watcher, so a hub never arms the costly detectors.
//! A parked panic waits for devhub to decide, just as it waits for a watcher.
//!
//! A JIT that goes away is reported: its discovery file still there with the process gone means
//! it never ran its exit cleanup (a crash, with the tail of its session log as detail); the file
//! removed means it exited.

use crate::embed::{EmbeddedApp, EmbeddedInspectHost};
use crate::explorer::AiHub;
use crate::procinfo::{self, CpuMeter};
use crate::proto::{self, hub_record, Record, Sev};
use makepad_remote::discovery;
use makepad_remote::json_str;
use makepad_remote::link::{Client, Target};
use makepad_strict_json::Value;
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const SCAN: Duration = Duration::from_millis(500);
/// The registry directory is read again at least this often even when its mtime says nothing
/// changed (an entry written in the same mtime tick as the last read).
const RESCAN: Duration = Duration::from_secs(10);
const CMD_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a `ps` keeps a JIT's state answer.
const STATE_TTL: Duration = Duration::from_secs(5);
const AI_HUB_TTL: Duration = Duration::from_secs(5);
const AI_HUB_TIMEOUT: Duration = Duration::from_secs(5);
const LOG_TAIL: usize = 4 << 10;
const RECENT: usize = 8;
/// A program's line that says its settings are wrong (printed once by the program to stderr,
/// which the session log keeps): a `config` record.
pub const CONFIG_ERROR: &str = "config error:";

pub type Publish = Arc<dyn Fn(Record) + Send + Sync>;

#[derive(Clone)]
pub struct Jit {
    pub pid: u32,
    pub app: String,
    pub socket: String,
    pub started_ms: u64,
    /// a Relax run (its discovery file names the JIT's provenance)
    pub run: Option<String>,
    pub session_log: Option<String>,
    /// serves the passive event feed
    pub observe: bool,
    /// `makepad test`'s run: its result is its verdict
    pub test_run: bool,
    /// the mark of the lease it runs in (its discovery file's `lease`)
    pub lease: Option<String>,
    endpoint: JitEndpoint,
}

#[derive(Clone)]
enum JitEndpoint {
    Remote(Client),
    Domain(EmbeddedApp),
}

/// What a JIT is up to, from its own answers (`jit`, `code`, `panics`, `session`), asked only
/// when someone looks and kept for [`STATE_TTL`].
#[derive(Clone, Debug, Default)]
pub struct Detail {
    /// `idle` / `busy …`, what runs, the queues
    pub state: String,
    /// `session: compiled … first, O2 n, O3 n; warm links n; UI blocked …`
    pub session: String,
    pub fps: Option<f64>,
    /// started from stored code (warm links) or compiled everything (cold)
    pub warm: Option<bool>,
    pub code_mb: Option<f64>,
    /// panics parked, waiting for a decision
    pub panics: u32,
    /// edits that wait for a restart (`session pending`)
    pub restart_pending: u32,
    /// the oldest of them, as the JIT says it (`pending`; a JIT before it names none)
    pub restart_first: String,
}

struct State {
    jits: BTreeMap<u32, Jit>,
    /// pid -> (when, its detail)
    jit_state: BTreeMap<u32, (Instant, Detail)>,
    /// pid -> its recent records (at_ms, kind, line), newest last, at most [`RECENT`]
    recent: BTreeMap<u32, std::collections::VecDeque<(u64, String, String)>>,
    cpu: CpuMeter,
    /// JITs seen gone with their discovery file still there (a lister removes stale files, so
    /// the scan records it before it lists)
    crashed: std::collections::HashSet<u32>,
    /// pid -> a second name of its session log, made at its first panic ([`kept_name`])
    kept: BTreeMap<u32, std::path::PathBuf>,
}

pub struct Local {
    pub machine: String,
    /// observe this process too: devhub embedded in a JIT host (a phone, a headset), where the
    /// programs run in the hub's own process
    embedded: Option<Arc<dyn EmbeddedInspectHost>>,
    include_self: bool,
    hitch_ms: f64,
    /// When this hub started: which JITs' first records nobody has seen.
    started_ms: u64,
    publish: Publish,
    state: Mutex<State>,
    /// Serialized by the scanner, outside the lock; `ps` never waits on the HTTP probe.
    ai_hub: Mutex<Option<String>>,
    stop: AtomicBool,
    hot_ready: AtomicBool,
    /// Run on each scan tick until each says it is done ([`Local::on_scan`]).
    scan_tasks: Mutex<Vec<ScanTask>>,
}

/// Work the scan does on its tick until it says it is done.
pub type ScanTask = Box<dyn FnMut() -> bool + Send>;

/// Each of `tasks` once, outside the lock: a task that asks for another ([`Local::on_scan`]) adds
/// it for the next tick instead of waiting on the lock it runs under, and `on_scan` never waits
/// on a task's tick.
fn run_scan_tasks(tasks: &Mutex<Vec<ScanTask>>) {
    let mut ran = std::mem::take(&mut *tasks.lock().unwrap());
    ran.retain_mut(|task| !task());
    let mut held = tasks.lock().unwrap();
    ran.append(&mut held);
    *held = ran;
}

fn registry_file(pid: u32) -> PathBuf {
    discovery::registry_dir().join(format!("makepad-remote-{pid}.json"))
}

impl Local {
    /// Starts following this machine's JITs; every record goes to `publish`.
    pub fn start(machine: &str, hitch_ms: f64, include_self: bool, publish: Publish) -> Arc<Local> {
        let local = Self::new(machine, hitch_ms, include_self, publish, crate::embed::inspect_host().cloned());
        let l = local.clone();
        let _ = std::thread::Builder::new().name("devhub-scan".into()).spawn(move || l.scan_loop());
        if local.embedded.is_none() {
            let l = local.clone();
            let _ = std::thread::Builder::new().name("devhub-ai-probe".into()).spawn(move || l.ai_probe_loop());
        }
        local
    }

    fn new(machine: &str, hitch_ms: f64, include_self: bool, publish: Publish, embedded: Option<Arc<dyn EmbeddedInspectHost>>) -> Arc<Local> {
        Arc::new(Local {
            machine: machine.to_string(),
            include_self,
            hitch_ms,
            started_ms: proto::wall_ms(),
            publish,
            state: Mutex::new(State { jits: BTreeMap::new(), jit_state: BTreeMap::new(), recent: BTreeMap::new(), cpu: CpuMeter::default(), crashed: Default::default(), kept: BTreeMap::new() }),
            ai_hub: Mutex::new(if embedded.is_some() { None } else { ai_hub_endpoint().map(|_| AiHub { why: "health probe pending".into(), ..AiHub::default() }.to_json()) }),
            embedded,
            stop: AtomicBool::new(false),
            hot_ready: AtomicBool::new(false),
            scan_tasks: Mutex::new(Vec::new()),
        })
    }

    pub fn ready(&self) { self.hot_ready.store(true, Ordering::Release); }

    /// `task` on each tick of the scan ([`SCAN`]) until it says it is done: the hub's own tick, no
    /// thread or sleep of its own (the node's LAN listener waiting for the machine's address).
    pub fn on_scan(&self, task: ScanTask) {
        self.scan_tasks.lock().unwrap().push(task);
    }

    /// Publishes a JIT's record and keeps it in that JIT's recent list (the explorer's events).
    fn emit(&self, r: Record) {
        if r.pid != 0 && r.kind != "exit" {
            let mut st = self.state.lock().unwrap();
            let q = st.recent.entry(r.pid).or_default();
            q.push_back((r.at_ms, r.kind.clone(), proto::clean(&r.line, 200)));
            while q.len() > RECENT {
                q.pop_front();
            }
        }
        (self.publish)(r);
    }

    /// New lines of a JIT's session log since `off` that report a config error.
    fn config_errors(&self, jit: &Jit, off: &mut u64) {
        use std::io::{Read, Seek, SeekFrom};
        let Some(path) = jit.session_log.as_deref().filter(|p| !p.is_empty()) else { return };
        let Ok(mut f) = std::fs::File::open(path) else { return };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        if len <= *off {
            *off = len.min(*off);
            return;
        }
        let from = (*off).max(len.saturating_sub(256 << 10));
        let _ = f.seek(SeekFrom::Start(from));
        let mut b = Vec::new();
        let _ = f.take(len - from).read_to_end(&mut b);
        *off = len;
        for line in String::from_utf8_lossy(&b).lines() {
            if let Some(i) = line.find(CONFIG_ERROR) {
                let what = proto::clean(line[i + CONFIG_ERROR.len()..].trim(), 300);
                self.emit(hub_record(&self.machine, &jit.app, jit.pid, "config", Sev::Warn, format!("config error: {what}"), String::new()));
            }
        }
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    pub fn jits(&self) -> Vec<Jit> {
        if let Some(host) = &self.embedded {
            let now = proto::wall_ms();
            return host.list_apps().into_iter().map(|app| Jit {
                pid: app.id, app: app.app.clone(), socket: format!("domain://{}", app.id),
                started_ms: now.saturating_sub(app.uptime_ms), run: Some(app.app.clone()),
                session_log: None, observe: false, test_run: false, lease: app.lease.clone(),
                endpoint: JitEndpoint::Domain(app),
            }).collect();
        }
        self.state.lock().unwrap().jits.values().cloned().collect()
    }

    /// The session log `pid` panicked with, kept past its end ([`kept_name`]), while it is there.
    pub fn kept_log(&self, pid: u32) -> Option<std::path::PathBuf> {
        self.state.lock().unwrap().kept.get(&pid).filter(|p| p.exists()).cloned()
    }

    /// At `jit`'s first panic: a second name for its session log, which its clean exit does not
    /// remove. The panic's record names the pid, and its log is what says what led to it: a job
    /// whose test went on past a panic ended with the log gone (J13633, 11-13). It sits beside the
    /// log, in the JIT's temp dir: a lease's goes with the lease.
    fn keep_log(&self, jit: &Jit) {
        let Some(log) = jit.session_log.as_deref().filter(|p| !p.is_empty()).map(std::path::Path::new) else { return };
        if self.state.lock().unwrap().kept.contains_key(&jit.pid) {
            return;
        }
        let kept = kept_name(log);
        match std::fs::hard_link(log, &kept) {
            Ok(()) => {
                self.state.lock().unwrap().kept.insert(jit.pid, kept);
            }
            Err(e) => eprintln!("devhub: {}#{}: its session log {} is not kept: {e}", jit.app, jit.pid, log.display()),
        }
    }

    /// The AI hub's health, on its own thread: three fleet TLS requests never stall the JIT scan.
    fn ai_probe_loop(self: Arc<Self>) {
        let mut watch = AiHubWatch::default();
        while !self.stop.load(Ordering::Acquire) {
            let hub = ai_hub_endpoint().map(probe_ai_hub);
            let json = hub.as_ref().map(AiHub::to_json);
            *self.ai_hub.lock().unwrap() = json;
            if let Some(hub) = hub {
                if let Some((down, usual)) = watch.observe(hub.serving, proto::wall_ms()) {
                    self.emit(hub_record(&self.machine, "", 0, "ai_hub", Sev::Warn, format!("{} for {} s, past its usual start ({} s)", hub.line(), down / 1000, usual / 1000), String::new()));
                }
            } else {
                watch = AiHubWatch::default();
            }
            std::thread::sleep(AI_HUB_TTL);
        }
    }

    fn scan_loop(self: Arc<Self>) {
        // The domain table is live. Read it on demand, leaving just the node's
        // periodic work (e.g. bringing up its listener) on this thread.
        if self.embedded.is_some() {
            while !self.stop.load(Ordering::Acquire) {
                run_scan_tasks(&self.scan_tasks);
                std::thread::sleep(SCAN);
            }
            return;
        }
        let me = std::process::id();
        let mut tick = 0u64;
        let mut hot_replayed = false;
        // the registry is the temp dir on macOS: tens of thousands of entries on a busy Mac, so
        // it is listed only when it changed (a JIT starting or ending adds or removes its file)
        let (mut seen_mtime, mut last_read) = (None, Instant::now());
        while !self.stop.load(Ordering::Acquire) {
            run_scan_tasks(&self.scan_tasks);
            if self.hot_ready.load(Ordering::Acquire) {
                if !hot_replayed {
                    match crate::hot::replay_failures(&|r| self.emit(r)) {
                        Ok(()) => hot_replayed = true,
                        Err(e) => eprintln!("devhub hot: inbox replay pending: {e}"),
                    }
                }
                crate::hot::collect(&self.machine, &|r| self.emit(r));
            }
            tick += 1;
            if tick % 4 == 0 {
                // keep a CPU baseline per JIT so `ps` has a rate at once
                let mut st = self.state.lock().unwrap();
                let pids: Vec<u32> = st.jits.keys().copied().collect();
                for pid in pids {
                    let _ = st.cpu.sample(pid);
                }
            }
            {
                let mut st = self.state.lock().unwrap();
                let gone: Vec<u32> = st.jits.keys().copied().filter(|p| !procinfo::alive(*p) && registry_file(*p).exists()).collect();
                st.crashed.extend(gone);
            }
            let mtime = std::fs::metadata(discovery::registry_dir()).and_then(|m| m.modified()).ok();
            let changed = mtime.is_none() || mtime != seen_mtime || last_read.elapsed() >= RESCAN;
            let apps = if changed {
                seen_mtime = mtime;
                last_read = Instant::now();
                discovery::apps()
            } else {
                Vec::new()
            };
            for app in apps {
                if app.pid == me && !self.include_self {
                    continue;
                }
                let mut st = self.state.lock().unwrap();
                if st.jits.contains_key(&app.pid) {
                    continue;
                }
                // a Windows JIT announces its loopback port and token (no Unix sockets there)
                let client = Client::new(Target::of(&app), "devhub");
                client.set_timeout(Some(CMD_TIMEOUT));
                let jit = Jit {
                    pid: app.pid,
                    app: proto::clean(&app.app, 64),
                    socket: app.socket.clone(),
                    started_ms: app.started_ms,
                    run: app.text("run"),
                    session_log: app.text("session_log"),
                    observe: app.serves("observe"),
                    test_run: app.fields.iter().any(|f| f.0 == "test_run" && f.1 == "true"),
                    lease: app.text("lease"),
                    endpoint: JitEndpoint::Remote(client),
                };
                st.jits.insert(app.pid, jit.clone());
                drop(st);
                // the cache it runs on, for a later JIT cache clear (crate::jitcache)
                if let Some(dir) = app.text("run_dir") {
                    crate::jitcache::remember(&dir);
                }
                let l = self.clone();
                let _ = std::thread::Builder::new().name("devhub-observe".into()).spawn(move || l.follow(jit));
            }
            std::thread::sleep(SCAN);
        }
    }

    /// One JIT's life: its events while it runs, then how it ended.
    fn follow(self: Arc<Self>, jit: Jit) {
        let JitEndpoint::Remote(client) = &jit.endpoint else { return };
        if jit.observe {
            // A JIT that started under this hub: the scan finds it up to `SCAN` late, after its first
            // records (a compile error parks 0.3 s in), and no hub has seen those: its feed starts at
            // its first record. An older JIT's were another hub's: the feed starts now.
            let born_here = jit.started_ms >= self.started_ms;
            // requests posted before an older JIT's feed: the JIT keeps them
            if !born_here {
                if let Ok(lines) = client.cmd("engine-requests after=0") {
                    for l in lines.flatten() {
                        let Some(body) = l.strip_prefix('{').filter(|_| l.contains("\"summary\"")) else { continue };
                        let ev = format!("{{\"event\":\"engine_request\",{body}");
                        if let Some(r) = proto::from_jit_event(&self.machine, &jit.app, jit.pid, &ev, self.hitch_ms) {
                            self.emit(r);
                        }
                    }
                }
            }
            let mut feed = if born_here { client.feed_from("observe", 0) } else { client.feed("observe") };
            let mut log_off = 0u64;
            let mut log_look = Instant::now();
            // the panic it parked on in a lease's run, until its `panics` no longer lists it
            let mut parked: Option<String> = None;
            let mut park_look = Instant::now();
            loop {
                if self.stop.load(Ordering::Acquire) {
                    return;
                }
                if log_look.elapsed() >= Duration::from_secs(3) {
                    log_look = Instant::now();
                    self.config_errors(&jit, &mut log_off);
                }
                if let (Some(id), Some(mark)) = (parked.as_deref(), jit.lease.as_deref()) {
                    if park_look.elapsed() >= Duration::from_secs(5) {
                        park_look = Instant::now();
                        let held = format!("\"id\":{}", json_str(id));
                        if let Ok(lines) = client.cmd("panics") {
                            if !lines.flatten().any(|l| l.contains(&held)) {
                                crate::lease::exec::app_unparked(mark, jit.pid);
                                parked = None;
                            }
                        }
                    }
                }
                match feed.next(Duration::from_secs(1), 3) {
                    Ok(Some((_, line))) => {
                        let line = String::from_utf8_lossy(&line);
                        if let Some(r) = proto::from_jit_event(&self.machine, &jit.app, jit.pid, &line, self.hitch_ms) {
                            if r.kind == "panic" {
                                self.keep_log(&jit);
                                // parked in a lease's run: its beats say so while it is (a crash its
                                // process said it expects is its test's own)
                                if let (Some(mark), Some((id, text))) = (jit.lease.as_deref(), crate::lease::exec::parked_panic(&r.detail, &r.line)) {
                                    if crate::lease::exec::app_panicked(mark, jit.pid, &text) {
                                        // nobody attends its lease: it ends as an unattended run's
                                        // would, and the lease's command goes on (exec.rs `app_panicked`)
                                        let how = crate::lease::exec::unattended_release(&r.detail);
                                        let answer = client.cmd(&format!("resume {id} {how}")).map(|lines| lines.flatten().find(|l| l.starts_with("{\"err\":")));
                                        let said = match answer {
                                            Ok(Some(e)) => format!("{id} parked in a run of a lease nobody attends: its release ({how}) was refused: {e}; the master ends the lease once it is quiet"),
                                            Ok(None) => format!("{id} parked in a run of a lease nobody attends (a `makepad run` its command started, not `--unattended`): released ({how}), as an unattended run is"),
                                            Err(e) => format!("{id} parked in a run of a lease nobody attends: its release ({how}) failed: {e}; the master ends the lease once it is quiet"),
                                        };
                                        self.emit(hub_record(&self.machine, &jit.app, jit.pid, "panic", Sev::Info, said, String::new()));
                                    }
                                    (parked, park_look) = (Some(id), Instant::now());
                                }
                            }
                            self.emit(r);
                        }
                    }
                    Ok(None) => {
                        if !procinfo::alive(jit.pid) {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        }
        // no feed (an endpoint that is not a JIT, or an older build): watch the pid only
        while procinfo::alive(jit.pid) {
            if self.stop.load(Ordering::Acquire) {
                return;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        self.ended(&jit);
    }

    fn ended(&self, jit: &Jit) {
        let crashed = {
            let mut st = self.state.lock().unwrap();
            st.jits.remove(&jit.pid);
            st.jit_state.remove(&jit.pid);
            st.recent.remove(&jit.pid);
            st.crashed.remove(&jit.pid) || registry_file(jit.pid).exists()
        };
        let up = proto::wall_ms().saturating_sub(jit.started_ms) / 1000;
        // the hub stopped it (its lease ended, a prewarm got what it wanted): no exit cleanup, and
        // no crash either
        let stopped = crashed.then(|| crate::lease::exec::stopped_with(jit.pid, jit.lease.as_deref(), &jit.socket)).flatten();
        // a test's program: some end on purpose (crash injection kills its writers at each durable
        // write, a CI leg kills the app it checks), and the test's result is the verdict: 56 such
        // "crashes" of one passing test in 8 min buried the real ones in the inbox (11-04)
        let tested = crashed && (jit.test_run || crate::lease::exec::in_test_lease(jit.lease.as_deref()));
        if crashed {
            // what its exit cleanup did not remove: its discovery file, and its socket in the
            // user's socket dir (a lease's scratch dir no longer takes it along)
            let _ = std::fs::remove_file(registry_file(jit.pid));
            if jit.socket.ends_with(&format!("makepad-remote-{}.sock", jit.pid)) {
                let _ = std::fs::remove_file(&jit.socket);
            }
        }
        let rec = if let Some(by) = stopped {
            hub_record(&self.machine, &jit.app, jit.pid, "exit", Sev::Info, format!("stopped {by} after {up} s"), String::new())
        } else if tested {
            hub_record(&self.machine, &jit.app, jit.pid, "exit", Sev::Info, format!("ended without its exit cleanup after {up} s: a test's program, its result says"), String::new())
        } else if crashed {
            let tail = jit.session_log.as_deref().map(log_tail).unwrap_or_default();
            let last = tail.lines().rev().find(|l| !l.trim().is_empty()).map(|l| proto::clean(l, 200)).unwrap_or_default();
            let at = proto::wall_ms();
            let end = crate::lease::exec::jit_end(jit.pid, jit.lease.as_deref());
            // what the kernel logged of its end: its run's waiter read that for a SIGKILL; a JIT
            // no run of its lease's own was, or whose waiter read nothing, reads it once here
            let cause = end.as_ref().and_then(|e| e.cause.clone()).or_else(|| {
                end.as_ref().is_none_or(|e| e.exit.is_none_or(|x| x == 137)).then(|| crate::lease::exec::kernel_cause(&[jit.pid], at)).flatten()
            });
            let detail = format!("{{\"socket\":{},\"session_log\":{},\"log_tail\":{},\"run_tail\":{}}}", json_str(&jit.socket), json_str(jit.session_log.as_deref().unwrap_or("")), json_str(&tail), json_str(end.as_ref().map_or("", |e| e.stderr.as_str())));
            hub_record(&self.machine, &jit.app, jit.pid, "crash", Sev::Err, crate::lease::exec::jit_crash_said(up, end.as_ref(), &last, cause.as_deref()), detail)
        } else {
            hub_record(&self.machine, &jit.app, jit.pid, "exit", Sev::Info, format!("exit after {up} s"), String::new())
        };
        (self.publish)(rec);
    }

    /// `ps`: the machine line, then one line per JIT (JSON objects).
    pub fn ps(&self, out: &mut Vec<String>) {
        let m = procinfo::machine();
        let jits = self.jits();
        let ai_hub = self.ai_hub.lock().unwrap().clone().map_or(String::new(), |json| format!(",\"ai_hub\":{json}"));
        out.push(format!(
            "{{\"machine\":{},\"os\":{},\"cpus\":{},\"load1\":{:.2},\"mem_total_mb\":{},\"mem_avail_mb\":{},\"uptime_s\":{},\"jits\":{}{}{ai_hub}}}",
            json_str(&self.machine),
            json_str(&m.os),
            m.cpus,
            m.load1,
            m.mem_total_mb,
            m.mem_avail_mb,
            m.uptime_s,
            jits.len(),
            m.battery.map_or(String::new(), |(level, charging)| format!(",\"battery\":{level},\"charging\":{charging}"))
        ));
        // every JIT's detail at once (each `jit` answer samples 250 ms)
        let details: Vec<Detail> = if self.embedded.is_some() {
            jits.iter().map(|j| self.detail(j)).collect()
        } else {
            std::thread::scope(|sc| {
                let hs: Vec<_> = jits.iter().map(|j| sc.spawn(move || if j.run.is_some() { self.detail(j) } else { Detail::default() })).collect();
                hs.into_iter().map(|h| h.join().unwrap_or_default()).collect()
            })
        };
        let now = proto::wall_ms();
        for (j, d) in jits.iter().zip(details) {
            let (p, pct, up, replaced, extra) = match &j.endpoint {
                JitEndpoint::Domain(a) => (
                    procinfo::Proc { rss_bytes: a.resident_bytes, threads: a.threads, ..Default::default() },
                    None, a.uptime_ms, false, format!(",\"windows\":{},\"socket\":{}", a.windows, json_str(&j.socket)),
                ),
                JitEndpoint::Remote(_) => (procinfo::proc(j.pid).unwrap_or_default(), self.state.lock().unwrap().cpu.rate(j.pid),
                    now.saturating_sub(j.started_ms), exe_replaced(j.pid), String::new()),
            };
            let recent: Vec<String> = self
                .state
                .lock()
                .unwrap()
                .recent
                .get(&j.pid)
                .map(|q| q.iter().rev().map(|(at, k, l)| format!("{{\"kind\":{},\"line\":{},\"age_s\":{}}}", json_str(k), json_str(l), now.saturating_sub(*at) / 1000)).collect())
                .unwrap_or_default();
            let opt = |v: Option<f64>| v.map_or("null".to_string(), |x| format!("{x:.1}"));
            out.push(format!(
                "{{\"pid\":{},\"app\":{},\"lease\":{},\"up_s\":{},\"cpu_pct\":{},\"rss_mb\":{},\"threads\":{},\"jit\":{},\"observe\":{},\"run\":{},\"state\":{},\"session\":{},\"fps\":{},\"warm\":{},\"code_mb\":{},\"panics\":{},\"restart_pending\":{},\"restart_first\":{},\"exe_replaced\":{},\"recent\":[{}]{extra}}}",
                j.pid,
                json_str(&j.app),
                // the lease that started it ("": none, a person's app or the node's own: `devhub inspect` leaves it alone)
                json_str(j.lease.as_deref().unwrap_or("")),
                up / 1000,
                pct.map_or("null".to_string(), |p| format!("{p:.1}")),
                p.rss_bytes >> 20,
                p.threads,
                j.run.is_some(),
                j.observe,
                json_str(j.run.as_deref().unwrap_or("")),
                json_str(&d.state),
                json_str(&d.session),
                opt(d.fps),
                d.warm.map_or("null".to_string(), |w| w.to_string()),
                opt(d.code_mb),
                d.panics,
                d.restart_pending,
                json_str(&d.restart_first),
                replaced,
                recent.join(",")
            ));
        }
        let mut st = self.state.lock().unwrap();
        let live: Vec<u32> = st.jits.keys().copied().collect();
        st.cpu.forget(&|pid| live.contains(&pid));
    }

    /// A JIT's detail, cached for a few seconds: a JIT is asked only when someone looks.
    fn detail(&self, j: &Jit) -> Detail {
        let client = match &j.endpoint {
            JitEndpoint::Domain(a) => return Detail { state: a.state.clone(), ..Default::default() },
            JitEndpoint::Remote(c) => c,
        };
        if let Some((at, d)) = self.state.lock().unwrap().jit_state.get(&j.pid) {
            if at.elapsed() < STATE_TTL {
                return d.clone();
            }
        }
        let ask = |cmd: &str| -> Vec<String> { client.cmd(cmd).map(|l| l.flatten().filter(|l| !l.starts_with("{\"measured\"")).collect()).unwrap_or_default() };
        let mut d = Detail::default();
        let jit = ask("jit");
        d.state = jit.first().map(|l| proto::clean(l, 400)).unwrap_or_default();
        if let Some(sess) = jit.iter().find(|l| l.starts_with("session:")) {
            d.session = proto::clean(sess, 300);
            d.warm = sess.split("warm links ").nth(1).and_then(|n| n.split(';').next()?.trim().parse::<u64>().ok()).map(|n| n > 0);
        }
        d.fps = jit.iter().find_map(|l| l.strip_prefix("frames: ")).and_then(|r| r.split_whitespace().next()).and_then(|f| f.parse().ok());
        d.code_mb = ask("code n=0").iter().find_map(|l| l.strip_prefix("code installed ")).and_then(|r| r.split_whitespace().next()).and_then(|m| m.parse().ok());
        d.panics = ask("panics").iter().filter(|l| l.starts_with('{') && !l.starts_with("{\"err\"")).count() as u32;
        let session = ask("session").iter().find_map(|l| makepad_strict_json::parse(l.as_bytes()).ok().filter(|v| v.get("restart_pending").is_some()));
        d.restart_pending = session.as_ref().and_then(|v| v.get("restart_pending")?.as_u64()).unwrap_or(0) as u32;
        d.restart_first = session.as_ref().and_then(|v| v.get("pending")?.as_arr()?.first()?.as_str().map(str::to_string)).unwrap_or_default();
        self.state.lock().unwrap().jit_state.insert(j.pid, (Instant::now(), d.clone()));
        d
    }

    /// Hands an answer to the JIT that posted engine request `id` (`<machine>.<pid>.<seq>`).
    pub fn reply(&self, id: &str, status: &str, message: &str) -> Result<String, String> {
        if !proto::STATUSES.contains(&status) {
            return Err(format!("status {status}: one of {}", proto::STATUSES.join(", ")));
        }
        if id.is_empty() || id.len() > 128 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)) {
            return Err("not a request id".into());
        }
        let pid: u32 = id.rsplitn(3, '.').nth(1).and_then(|p| p.parse().ok()).ok_or_else(|| format!("{id}: not <machine>.<pid>.<seq>"))?;
        let message: String = message.chars().filter(|c| *c != '\0').take(2048).collect();
        let line = format!("{{\"cmd\":\"engine-reply\",\"id\":{},\"status\":{},\"message\":{}}}", json_str(id), json_str(status), json_str(&message));
        let first = if let Some(host) = &self.embedded {
            host.call(pid, "cmd", &line)?.into_iter().next().unwrap_or_default()
        } else {
            let jit = self.state.lock().unwrap().jits.get(&pid).cloned().ok_or_else(|| format!("no Relax app with pid {pid} on {}", self.machine))?;
            let JitEndpoint::Remote(client) = jit.endpoint else { return Err("domain host unavailable".into()) };
            client.cmd(&line).map_err(|e| format!("pid {pid} did not answer: {e}"))?.next().transpose().map_err(|e| format!("pid {pid} did not answer: {e}"))?.unwrap_or_default()
        };
        if first.starts_with("{\"err\":") {
            return Err(proto::clean(&first, 400));
        }
        Ok(first)
    }
}

fn domain_id(host: &dyn EmbeddedInspectHost, who: &str) -> Result<u32, String> {
    let id = match who.strip_prefix("domain://") {
        Some(id) => Some(id.parse::<u32>().map_err(|_| "invalid domain id")?),
        None => who.parse().ok(),
    };
    let mut apps = host.list_apps().into_iter().filter(|a| id.map_or(a.app == who, |i| a.id == i));
    let app = apps.next().ok_or_else(|| format!("no active domain {who}"))?;
    if apps.next().is_some() { return Err(format!("multiple domains named {who}, specify the id")); }
    Ok(app.id)
}

/// A finite PNG request, paced on the service thread. Never queue another
/// readback while a slow client is still accepting the previous image.
fn domain_frames(host: &dyn EmbeddedInspectHost, id: u32, args: &str,
    mut wait: impl FnMut(Duration) -> bool, mut send: impl FnMut(Vec<u8>) -> Result<(), String>) -> Result<(), String> {
    let req = makepad_remote::Req::parse(&format!("frames {args}"));
    if !req.pos.is_empty() || req.kv.iter().any(|(k, _)| !matches!(k.as_str(), "once" | "n" | "window" | "scale" | "codec" | "fps")) {
        return Err("unsupported frame option".into());
    }
    if req.get("codec").unwrap_or("png") != "png" { return Err("domain capture requires PNG".into()); }
    let count = match (req.get("once"), req.get("n")) {
        (Some("1"), None) => 1,
        (None, Some(n)) => n.parse::<u64>().ok().filter(|n| *n > 0).ok_or("invalid frame count")?,
        _ => return Err("use once=1 or n=<count>".into()),
    };
    let window = req.get("window").map(str::parse).transpose().map_err(|_| "invalid window")?;
    let scale: f64 = req.get("scale").unwrap_or("1").parse().map_err(|_| "invalid scale")?;
    if !(scale > 0.0 && scale <= 1.0) { return Err("scale must be in (0, 1]".into()); }
    let fps: f64 = req.get("fps").unwrap_or("20").parse().map_err(|_| "invalid fps")?;
    let period = Duration::try_from_secs_f64(1.0 / fps).ok().filter(|d| !d.is_zero()).ok_or("invalid fps")?;
    let mut due = Instant::now();
    for seq in 1..=count {
        if seq > 1 {
            due = due.checked_add(period).ok_or("frame interval too long")?;
            if !wait(due.saturating_duration_since(Instant::now())) { break; }
        }
        let start = Instant::now();
        let t_ns = proto::wall_ms().saturating_mul(1_000_000);
        let f = host.grab(id, window, scale)?;
        let header = format!(r#"{{"seq":{seq},"window":{},"w":{},"h":{},"t_ns":{t_ns},"codec":"png","frame":{},"patch":{},"capture_ms":{:.3}}}"#,
            f.window, f.width, f.height, f.frame, f.patch, start.elapsed().as_secs_f64() * 1000.0);
        send(makepad_remote::frames::encode_record(&header, &f.png))?;
    }
    Ok(())
}

fn gpu_rows(hw: &crate::embed::Hardware, out: &mut Vec<String>) {
    if !hw.shared_gpu.is_empty() {
        let busy = hw.gpu_busy_pct.filter(|_| hw.gpus.is_empty())
            .map_or(String::new(), |pct| format!(r#","util_pct":{pct:.1}"#));
        out.push(format!(r#"{{"gpu":0,"name":{}{busy}}}"#, json_str(&hw.shared_gpu)));
    }
    let shared = usize::from(!hw.shared_gpu.is_empty());
    for (i, (name, gb)) in hw.gpus.iter().enumerate() {
        let busy = hw.gpu_busy_pct.filter(|_| shared == 0 && hw.gpus.len() == 1)
            .map_or(String::new(), |pct| format!(r#","util_pct":{pct:.1}"#));
        out.push(format!(r#"{{"gpu":{},"name":{},"mem_total_mb":{}{busy}}}"#, i + shared, json_str(name), (gb * 1024.0) as u64));
    }
}

/// Replace the desktop relay services before the node accepts a connection. Pin an open
/// channel to one domain id, even if a different domain later takes the same name.
pub(crate) fn register_embedded(ep: &makepad_remote::Endpoint, machine: &str, host: Arc<dyn EmbeddedInspectHost>) {
    use makepad_remote::{conn::CLOSE_REFUSED, lines};
    let h = host.clone();
    ep.register("list", 1, lines::service("list", Arc::new(move |_, out| {
        let now = proto::wall_ms();
        for a in h.list_apps() {
            out.push(format!(r#"{{"pid":{},"app":{},"socket":"domain://{}","started_ms":{},"caps":["cmd/1","frames/1","app/1","jit/1"]}}"#,
                a.id, json_str(&a.app), a.id, now.saturating_sub(a.uptime_ms)));
        }
    })));
    ep.register("session", 1, Arc::new(|_, _| Err((CLOSE_REFUSED, "use a domain lease".into()))));
    let h = host.clone();
    ep.register("procview", 1, lines::service("procview", Arc::new(move |line, out| {
        let who = line.strip_prefix("procview ").unwrap_or("").trim();
        match domain_id(&*h, who).and_then(|id| h.call(id, "cmd", "why-hung")) {
            Ok(lines) => out.extend(lines),
            Err(e) => out.push(format!(r#"{{"err":{}}}"#, json_str(&e))),
        }
    })));
    let h = host.clone();
    let name = json_str(machine);
    ep.register("top", 1, lines::service("top", Arc::new(move |_, out| {
        let Some(hw) = crate::embed::hardware() else { return };
        out.push(format!(r#"{{"machine":{name},"cpu_pct":{:.1},"cores":{},"load1":{:.2},"mem_total_mb":{},"mem_avail_mb":{},"disk_free_gb":{:.1},"disk_total_gb":{:.1}}}"#,
            100.0 * hw.load1 / hw.cores.max(1) as f64, hw.cores, hw.load1, (hw.ram_gb * 1024.0) as u64,
            (hw.ram_avail_gb * 1024.0) as u64, hw.disk_free_gb, hw.disk_total_gb));
        gpu_rows(&hw, out);
        for a in h.list_apps() {
            out.push(format!(r#"{{"pid":{},"name":{},"rss_mb":{}}}"#, a.id, json_str(&a.app), a.resident_bytes >> 20));
        }
    })));
    ep.register("fwd", 1, forward_embedded(host));
}

fn forward_embedded(host: Arc<dyn EmbeddedInspectHost>) -> makepad_remote::endpoint::Factory {
    use makepad_remote::{conn::{CLOSE_NORMAL, CLOSE_REFUSED}, lines};
    Arc::new(move |conn, open| {
        let mut words = open.args.splitn(3, ' ');
        let who = words.next().unwrap_or("");
        let service = words.next().unwrap_or("");
        let args = words.next().unwrap_or("").to_string();
        let host = host.clone();
        let id = domain_id(&*host, who).map_err(|e| (CLOSE_REFUSED, e))?;
        match service {
            "cmd" => lines::service("cmd", Arc::new(move |line, out| {
                match host.call(id, "cmd", line) {
                    Ok(lines) => out.extend(lines),
                    Err(e) => out.push(format!(r#"{{"err":{}}}"#, json_str(&e))),
                }
            }))(conn, open),
            "app" | "frames" if service == "app" || args.split_whitespace().any(|a| a == "cap=1") => {
                let factory = host.service(id, service).ok_or_else(|| (CLOSE_REFUSED, format!("no {service} service in domain {id}")))?;
                factory(conn, makepad_remote::conn::Open { service: service.into(), args, channel: open.channel })
            }
            "frames" => {
                let hooks = conn.hooks();
                std::thread::Builder::new().name("devhub-grab".into()).spawn(move || {
                    (hooks.enter)();
                    let ch = open.channel;
                    match domain_frames(&*host, id, &args,
                        |delay| matches!(ch.recv_timeout(delay), Err(true)),
                        |data| ch.send(data).map_err(|e| e.to_string())) {
                        Ok(()) => ch.close(CLOSE_NORMAL, ""),
                        Err(e) => ch.close(CLOSE_REFUSED, &e),
                    }
                    (hooks.exit)();
                }).map(|_| ()).map_err(|e| (CLOSE_REFUSED, e.to_string()))
            }
            _ => Err((CLOSE_REFUSED, format!("unsupported domain service {service}"))),
        }
    })
}

struct AiHubEndpoint {
    host: Option<String>,
    port: u16,
}

/// Explicit settings, then the WM's config, then the AI Hub app's config, without an AI
/// dependency. A disabled but configured hub still belongs in health reporting; a WM state
/// file identifies a hub started with defaults before any settings file was written.
fn ai_hub_endpoint() -> Option<AiHubEndpoint> {
    let explicit = ["MAKEPAD_AI_HUB_NODE_CONF", "MAKEPAD_WM_AI_HUB_CONF"].into_iter().find_map(|key| std::env::var_os(key).filter(|p| !p.is_empty()));
    let home = makepad_network::fleet::makepad_home();
    let wm = home.join("wm");
    let path = explicit.map(PathBuf::from).or_else(|| [wm.join("ai-hub.conf"), home.join("ai-hub/app.conf")].into_iter().find(|p| p.exists()));
    if let Some(path) = path {
        return Some(ai_hub_config(&std::fs::read_to_string(path).unwrap_or_default()));
    }
    wm.join("ai-hub.state").exists().then(|| ai_hub_config(""))
}

/// Both settings files use `key = value # comment`; invalid ports leave the current value.
fn ai_hub_config(text: &str) -> AiHubEndpoint {
    let mut endpoint = AiHubEndpoint { host: None, port: 8123 };
    for line in text.lines() {
        let Some((key, value)) = line.split('#').next().unwrap_or("").split_once('=') else { continue };
        let value = value.trim();
        match key.trim() {
            "host" => endpoint.host = (!value.is_empty()).then(|| value.to_string()),
            "port" => {
                if let Ok(port) = value.parse::<u16>() {
                    endpoint.port = port;
                }
            }
            _ => {}
        }
    }
    endpoint
}

/// Where this node's AI hub's fleet front listens: its settings' host when it names one; for the
/// wildcard (`0.0.0.0`, `::`, a WM's default) the address the hub binds for it, this machine's
/// first private IPv4 (libs/ai/hub/src/node_conf.rs `lan_host`); with none set, the primary
/// outgoing interface's address.
fn ai_hub_host(host: Option<String>) -> io::Result<String> {
    if matches!(host.as_deref().map(str::trim), Some("0.0.0.0" | "::")) {
        return makepad_core_util::netif::interfaces().into_iter().map(|i| i.addr).find(|ip| ip.is_private()).map(|ip| ip.to_string()).ok_or_else(|| {
            io::Error::new(io::ErrorKind::AddrNotAvailable, "the hub's host is the wildcard and this machine has no private IPv4 address for it")
        });
    }
    host.map(Ok).unwrap_or_else(|| {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        // UDP connect sends nothing; TEST-NET-1 selects the primary outgoing interface.
        socket.connect("192.0.2.1:9")?;
        socket.local_addr().map(|addr| addr.ip().to_string())
    })
}

/// Has this node's AI hub hold the machine quiet for a timed run (`holder`, as the lease hub
/// names it) or end that (`""`): `POST /control/local-use {"quiet": …}` through its fleet front
/// as this machine, the route its WM reports games on. Ok(its activity answer: `reason`
/// `timed-lease` once it holds; `refused`, `refused_said` in the answer that ended one), or
/// Ok(None) when there is nothing to hold: no AI hub is set up here, or its front is not up (a
/// hub with networking off, or stopped, takes no remote work).
pub fn ai_hub_quiet(holder: &str) -> Result<Option<Value>, String> {
    use makepad_network::fleet::id::connect;
    use makepad_network::SocketStream;
    let Some(endpoint) = ai_hub_endpoint() else { return Ok(None) };
    let deadline = Instant::now() + AI_HUB_TIMEOUT;
    let host = ai_hub_host(endpoint.host).map_err(|e| format!("its address: {e}"))?;
    let port = endpoint.port;
    let (stream, _, authorization) = match ai_hub_remaining(deadline).and_then(|_| connect(&host, &port.to_string())) {
        Ok(c) => c,
        Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => return Ok(None),
        Err(e) => return Err(format!("its fleet front: {}", proto::clean(&e.to_string(), 300))),
    };
    let authority = if host.contains(':') && !host.starts_with('[') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
    let body = format!("{{\"quiet\":{}}}", json_str(holder));
    let request = format!("POST /control/local-use HTTP/1.0\r\nHost: {authority}\r\nAuthorization: {authorization}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    ai_hub_get(stream, &request, deadline, SocketStream::set_read_timeout, SocketStream::set_write_timeout).map(Some).map_err(|e| proto::clean(&e.to_string(), 300))
}

fn ai_hub_remaining(deadline: Instant) -> io::Result<Duration> {
    deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()).ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "health probe timed out"))
}

/// HTTP over either stream, with one deadline shared by all three endpoints. Reapplying the
/// remaining timeout to each write/read prevents a slow trickle from extending the exchange.
fn ai_hub_get<S: Read + Write>(
    mut stream: S, request: &str, deadline: Instant,
    read_timeout: impl Fn(&S, Option<Duration>) -> io::Result<()>,
    write_timeout: impl Fn(&S, Option<Duration>) -> io::Result<()>,
) -> io::Result<Value> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid hub HTTP response");
    let mut pending = request.as_bytes();
    while !pending.is_empty() {
        write_timeout(&stream, Some(ai_hub_remaining(deadline)?))?;
        let n = stream.write(pending)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "hub connection closed"));
        }
        pending = &pending[n..];
    }
    let mut bytes = Vec::new();
    let mut body = None;
    let mut length = None;
    loop {
        read_timeout(&stream, Some(ai_hub_remaining(deadline)?))?;
        let mut buf = [0; 4096];
        let n = stream.read(&mut buf)?;
        if n == 0 {
            break;
        }
        bytes.extend_from_slice(&buf[..n]);
        if body.is_none() {
            if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                let headers = std::str::from_utf8(&bytes[..end]).map_err(|_| invalid())?;
                let status = headers.lines().next().and_then(|s| s.split_whitespace().nth(1));
                if status != Some("200") {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, format!("the hub answered {}", status.unwrap_or("no status"))));
                }
                for line in headers.lines().skip(1) {
                    if let Some((key, value)) = line.split_once(':') {
                        if key.eq_ignore_ascii_case("content-length") {
                            length = Some(value.trim().parse::<usize>().map_err(|_| invalid())?);
                        }
                    }
                }
                body = Some(end + 4);
            }
        }
        if let (Some(start), Some(len)) = (body, length) {
            if bytes.len() - start >= len {
                break;
            }
        }
    }
    let start = body.ok_or_else(invalid)?;
    let payload = &bytes[start..];
    if length.is_some_and(|len| len != payload.len()) {
        return Err(invalid());
    }
    makepad_strict_json::parse(payload).map_err(|_| invalid())
}

/// Whether this node's AI hub answers its /health now (None: no AI hub is set up here).
pub fn ai_hub_answers() -> Option<bool> {
    ai_hub_endpoint().map(|e| probe_ai_hub(e).running == Some(true))
}

/// The local AI hub's generation jobs, queued and running, as its health says them (None: no hub
/// set up, or none that answers with a count).
pub fn ai_hub_jobs() -> Option<u64> {
    ai_hub_endpoint().and_then(|e| probe_ai_hub(e).jobs)
}

/// Reach the TLS front as a fleet peer. Only a refused front connection permits plain
/// loopback HTTP (networking off); only two refused connections mean the hub is stopped.
fn probe_ai_hub(endpoint: AiHubEndpoint) -> AiHub {
    use makepad_network::fleet::id::connect;
    use makepad_network::SocketStream;

    let deadline = Instant::now() + AI_HUB_TIMEOUT;
    let fleet_failed = |e: io::Error| AiHub { why: format!("fleet probe failed: {}", proto::clean(&e.to_string(), 300)), ..AiHub::default() };
    let host = match ai_hub_host(endpoint.host) {
        Ok(host) => host,
        Err(e) => return fleet_failed(e),
    };
    let port = endpoint.port;
    let authority = if host.contains(':') && !host.starts_with('[') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
    let fleet_get = |path: &str, stream: SocketStream, authorization: String| {
        let request = format!("GET {path} HTTP/1.0\r\nHost: {authority}\r\nAuthorization: {authorization}\r\nConnection: close\r\n\r\n");
        ai_hub_get(stream, &request, deadline, SocketStream::set_read_timeout, SocketStream::set_write_timeout)
    };
    let loopback_get = |path: &str, stream: TcpStream| {
        let request = format!("GET {path} HTTP/1.0\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n");
        ai_hub_get(stream, &request, deadline, TcpStream::set_read_timeout, TcpStream::set_write_timeout)
    };
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    // The fleet connector owns its TCP/TLS timeouts; never renew our HTTP deadline after it.
    let (loopback, health) = match ai_hub_remaining(deadline).and_then(|_| connect(&host, &port.to_string())) {
        Ok((stream, _, authorization)) => (false, fleet_get("/health", stream, authorization)),
        Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
            match ai_hub_remaining(deadline).and_then(|remaining| TcpStream::connect_timeout(&addr, remaining)) {
                Ok(stream) => (true, loopback_get("/health", stream)),
                Err(e) => {
                    let stopped = e.kind() == io::ErrorKind::ConnectionRefused;
                    return AiHub {
                        running: stopped.then_some(false),
                        serving: stopped.then_some(false),
                        why: if stopped { "hub not running" } else { "health probe failed (status unknown)" }.into(),
                        ..AiHub::default()
                    };
                }
            }
        }
        Err(e) => return fleet_failed(e),
    };
    let health = match health {
        Ok(v) if matches!(v, Value::Obj(_)) => v,
        Ok(_) => return AiHub { why: "health response unknown".into(), ..AiHub::default() },
        Err(e) if !loopback => return fleet_failed(e),
        Err(_) => return AiHub { why: "health probe failed (status unknown)".into(), ..AiHub::default() },
    };
    let get = |path| -> io::Result<Value> {
        let remaining = ai_hub_remaining(deadline)?;
        if loopback {
            loopback_get(path, TcpStream::connect_timeout(&addr, remaining)?)
        } else {
            let (stream, _, authorization) = connect(&host, &port.to_string())?;
            fleet_get(path, stream, authorization)
        }
    };
    let fleet = get("/fleet").ok();
    let models = get("/models").ok();
    ai_hub_status(&health, models.as_ref(), fleet.as_ref())
}

/// Pure projection of the HTTP API; absent additive fields are never guessed from config.
pub(crate) fn ai_hub_status(health: &Value, models: Option<&Value>, fleet: Option<&Value>) -> AiHub {
    let flag = |key| health.get(key).and_then(Value::as_bool).or_else(|| fleet.and_then(|v| v.get(key)).and_then(Value::as_bool));
    let serving_fleet = flag("serving_fleet");
    let lan = flag("lan_listening");
    let serving = match (serving_fleet, lan) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    };
    let entries = models.and_then(Value::as_arr);
    let models = entries.and_then(|a| a.iter().map(|m| {
        Some(format!("{} {}", m.get("id")?.as_str()?, m.get("state").and_then(Value::as_str).unwrap_or("unknown")))
    }).collect());
    let peers = fleet.and_then(|v| v.get("peers")).and_then(Value::as_arr);
    let peers_ok = peers.and_then(|peers| peers.iter().map(|p| p.get("answers").and_then(Value::as_bool).map(u64::from)).collect::<Option<Vec<u64>>>().map(|ok| ok.iter().sum::<u64>()));
    let mut reasons = Vec::new();
    if lan == Some(false) {
        reasons.push(if flag("networked_ai_hub") == Some(false) {
            "listening on loopback only (networking off on this node)".to_string()
        } else {
            "listening on loopback only".to_string()
        });
    } else if serving_fleet == Some(false) {
        let role = health.get("role").and_then(Value::as_str).unwrap_or("unknown");
        reasons.push(format!("not serving peers (role: {role})"));
    } else if serving.is_none() {
        reasons.push("fleet serving status unknown".to_string());
    }
    if entries.is_some_and(|a| a.iter().all(|m| m.get("state").and_then(Value::as_str) == Some("absent"))) {
        reasons.push("no models installed".to_string());
    }
    AiHub {
        running: Some(true), serving, models,
        peers: peers.map(|p| p.len() as u64), peers_ok,
        jobs: health.get("jobs_pending").and_then(Value::as_u64),
        why: reasons.join("; "),
    }
}

/// Unknown probes neither invent a transition nor rearm a warning; recovery does.
/// The AI hub's service as the probe sees it. A loss of service warns once, and only when it
/// outlasts the hub's usual start: a planned restart (a roll's, a WM replacing it) is back within
/// it and says nothing.
#[derive(Default)]
pub(crate) struct AiHubWatch {
    serving: Option<bool>,
    down_since: Option<u64>,
    warned: bool,
    /// the hub's recent starts here (down until serving again), ms
    starts: std::collections::VecDeque<u64>,
}

/// The shortest usual start: a build and a CUDA kernel build before its models load.
const AI_HUB_START_MS: u64 = 3 * 60 * 1000;
const AI_HUB_STARTS: usize = 8;

impl AiHubWatch {
    /// What the probe saw at `now_ms`: (down for, its usual start) once a loss outlasts that.
    pub(crate) fn observe(&mut self, serving: Option<bool>, now_ms: u64) -> Option<(u64, u64)> {
        let mut warn = None;
        match serving {
            Some(true) => {
                if let Some(since) = self.down_since.take() {
                    // an outage that warned was no start
                    if !std::mem::take(&mut self.warned) {
                        if self.starts.len() == AI_HUB_STARTS { self.starts.pop_front(); }
                        self.starts.push_back(now_ms.saturating_sub(since));
                    }
                }
            }
            Some(false) if self.serving == Some(true) || self.down_since.is_some() => {
                let down = now_ms.saturating_sub(*self.down_since.get_or_insert(now_ms));
                let usual = self.usual_start();
                if !self.warned && down > usual {
                    self.warned = true;
                    warn = Some((down, usual));
                }
            }
            _ => {}
        }
        if serving.is_some() { self.serving = serving; }
        warn
    }

    /// Half again its longest recent start, never under [`AI_HUB_START_MS`].
    fn usual_start(&self) -> u64 {
        self.starts.iter().max().map_or(0, |m| m * 3 / 2).max(AI_HUB_START_MS)
    }
}

/// The program's binary was replaced on disk since it started (a rebuild it has not restarted
/// into).
fn exe_replaced(pid: u32) -> bool {
    std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|p| p.to_string_lossy().ends_with(" (deleted)"))
}

/// The second name a panicked JIT's session log keeps ([`Local::keep_log`]): `x.log` -> `x.kept.log`.
fn kept_name(log: &std::path::Path) -> std::path::PathBuf {
    let stem = log.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    log.with_file_name(format!("{stem}.kept.log"))
}

fn log_tail(path: &str) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else { return String::new() };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let _ = f.seek(SeekFrom::Start(len.saturating_sub(LOG_TAIL as u64)));
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

#[cfg(test)]
mod tests {
    use super::{ai_hub_config, run_scan_tasks, ScanTask};
    use std::sync::{Arc, Mutex};

    #[test]
    fn discrete_gpu_rows_keep_memory_and_do_not_spread_a_single_busy_value() {
        let mut hw = crate::embed::Hardware { gpus: vec![("gpu".into(), 1.5)], gpu_busy_pct: Some(33.0), ..Default::default() };
        let mut out = Vec::new();
        super::gpu_rows(&hw, &mut out);
        assert_eq!(out, [r#"{"gpu":0,"name":"gpu","mem_total_mb":1536,"util_pct":33.0}"#]);
        out.clear();
        hw.gpus.push(("another".into(), 1.0));
        super::gpu_rows(&hw, &mut out);
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|l| !l.contains("util_pct")));
        out.clear();
        hw.shared_gpu = "integrated".into();
        super::gpu_rows(&hw, &mut out);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0], r#"{"gpu":0,"name":"integrated"}"#);
        assert!(out[2].contains(r#""gpu":2"#));
        assert!(out.iter().all(|l| !l.contains("util_pct")));
    }

    #[test]
    fn native_domains_are_live_targets_without_desktop_discovery() {
        use crate::embed::{EmbeddedApp, EmbeddedFrame, EmbeddedInspectHost};
        struct Host(Mutex<Vec<EmbeddedApp>>);
        impl EmbeddedInspectHost for Host {
            fn list_apps(&self) -> Vec<EmbeddedApp> { self.0.lock().unwrap().clone() }
            fn call(&self, id: u32, service: &str, line: &str) -> Result<Vec<String>, String> {
                if !self.list_apps().iter().any(|a| a.id == id) { return Err("gone".into()); }
                Ok(vec![match line {
                    "status" => r#"{"w":[{"i":2,"pass_dpi":1}]}"#.into(),
                    "quit" => r#"{"ok":1}"#.into(),
                    _ => format!("{id} {service} {line}"),
                }])
            }
            fn service(&self, id: u32, name: &str) -> Option<crate::embed::EmbeddedService> {
                if id != 7 || name != "app" { return None; }
                Some(Arc::new(|_, open| {
                    let text = format!("{} {}", open.service, open.args);
                    std::thread::spawn(move || {
                        open.channel.send(text.into_bytes()).unwrap();
                        open.channel.close(makepad_remote::conn::CLOSE_NORMAL, "");
                    });
                    Ok(())
                }))
            }
            fn grab(&self, id: u32, window: Option<u32>, scale: f64) -> Result<EmbeddedFrame, String> {
                assert_eq!((id, window, scale), (7, Some(2), 0.5));
                Ok(EmbeddedFrame { window: 2, width: 3, height: 4, png: vec![0,255], frame: 9, patch: 3 })
            }
        }
        let host = Arc::new(Host(Mutex::new(vec![
            EmbeddedApp { app: "shell".into(), ..Default::default() },
            EmbeddedApp { id: 7, app: "editor".into(), lease: Some("L".into()), uptime_ms: 5042, state: "running".into(),
                threads: 2, resident_bytes: 3 << 20, windows: 1 },
        ])));
        let local = super::Local::new("test", 0.0, true, Arc::new(|_| {}), Some(host.clone()));
        crate::embed::with_hardware(crate::embed::Hardware { os: "makepados".into(), ..Default::default() }, || {
            let mut rows = Vec::new();
            local.ps(&mut rows);
            assert_eq!(rows.len(), 3);
            assert!(rows[0].contains(r#""os":"makepados""#));
            assert!(rows[1].contains("domain://0"));
            for field in [r#""lease":"L""#, r#""up_s":5"#, r#""threads":2"#, r#""rss_mb":3"#, r#""windows":1"#, r#""state":"running""#] {
                assert!(rows[2].contains(field), "{}", rows[2]);
            }
            assert_eq!(crate::cli::whose_of_ps(&rows).len(), 2);
        });
        let resolve = |who| super::domain_id(&*host, who);
        assert_eq!(resolve("shell"), Ok(0));
        assert_eq!(resolve("domain://7"), Ok(7));
        assert!(resolve("domain://shell").is_err());
        assert_eq!(resolve("editor"), Ok(7));
        assert!(local.reply("test.7.1", crate::proto::STATUSES[0], "answer").unwrap().starts_with("7 cmd "));
        let frames = |args: &str, connected| {
            let mut records = Vec::new();
            super::domain_frames(&*host, 7, args, |_| connected, |data| {
                records.push(makepad_remote::frames::decode_record(&data)?);
                Ok(())
            }).map(|()| records)
        };
        let single = frames("once=1 window=2 scale=0.5 codec=png", true).unwrap();
        assert_eq!(single.len(), 1);
        let record = &single[0];
        assert_eq!(record.num("w"), Some(3.0));
        assert_eq!(record.bytes, [0,255]);
        assert_eq!((record.num("frame"), record.num("patch")), (Some(9.0), Some(3.0)));
        let sequence = "n=3 fps=50 window=2 scale=0.5";
        let records = frames(sequence, true).unwrap();
        assert_eq!(records.iter().map(|r| r.num("seq").unwrap()).collect::<Vec<_>>(), [1., 2., 3.]);
        assert_eq!(frames(sequence, false).unwrap().len(), 1);
        for args in ["once=1 scale=NaN", "n=0", "n=2 fps=NaN", "n=2 fps=0", "once=1 n=2", "once=1 codec=raw", "once=1 window=x"] {
            assert!(frames(args, true).is_err(), "{args}");
        }
        #[cfg(unix)]
        {
            use makepad_remote::{app, carrier::Carrier, frame::FrameReader, link::{Client, Target}, Endpoint};
            use std::os::unix::net::UnixStream;
            // A hub strips the node prefix and opens this same factory as 'fwd'.
            let ep = Endpoint::new("domain test");
            ep.register("route", 1, super::forward_embedded(host.clone()));
            let hub = Client::new(Target::Dialer(Arc::new(move || {
                let carrier = |s: UnixStream| -> std::io::Result<Carrier> {
                    Ok(Carrier {
                        reader: FrameReader::new(Box::new(s.try_clone()?)), writer: Box::new(s.try_clone()?),
                        shutdown: Box::new(move || { let _ = s.shutdown(std::net::Shutdown::Both); }),
                    })
                };
                let (a, b) = UnixStream::pair()?;
                let ep = ep.clone();
                let io = carrier(a)?;
                std::thread::spawn(move || ep.serve(io.reader, io.writer, io.shutdown).unwrap());
                carrier(b)
            })), "test");
            let client = Client::routed(&hub, "7");
            client.set_timeout(Some(std::time::Duration::from_secs(2)));
            assert_eq!(client.cmd("click x=12").unwrap().next().unwrap().unwrap(), "7 cmd click x=12");
            for (cmd, reply) in [("tools", vec!["app list"]), ("call tree.read {}", vec!["app call tree.read", "{}"])] {
                let mut lines = Vec::new();
                let argv = cmd.split_whitespace().map(str::to_string).collect::<Vec<_>>();
                assert!(!app::run(&client, &argv, &mut |s| { lines.push(s.to_string()); true }).unwrap());
                assert_eq!(lines, reply);
            }
            for (cmd, count) in [("grab w=2", 1), ("tweak grab w=2", 1), ("gseq n=2 every_ms=8 w=2", 2), ("gq", 1)] {
                let mut saved = 0;
                let mut lines = Vec::new();
                let argv = format!("{cmd} scale=0.5").split_whitespace().map(str::to_string).collect::<Vec<_>>();
                let failed = app::run_capture(&client, &argv, &mut |record| {
                    assert_eq!((record.num("frame"), record.num("patch")), (Some(9.0), Some(3.0)));
                    assert_eq!(record.bytes, [0,255]);
                    saved += 1;
                    Ok(format!("frame-{saved}.png").into())
                }, &mut |s| { lines.push(s.to_string()); true }).unwrap();
                assert!(!failed, "{cmd}: {lines:?}");
                assert_eq!(saved, count, "{cmd}");
                if cmd == "gq" { assert!(lines[0].contains(r#""quit":1"#)); }
            }
        }
        host.0.lock().unwrap().push(EmbeddedApp { id: 8, app: "editor".into(), ..Default::default() });
        assert!(resolve("editor").is_err());
        host.0.lock().unwrap().remove(1);
        assert!(resolve("7").is_err());
        assert_eq!(local.reply("test.7.1", crate::proto::STATUSES[0], "answer").unwrap_err(), "gone");
        assert_eq!(local.jits()[1].socket, "domain://8");
    }

    /// A scan task that asks for another runs on, and the new one runs from the next tick: the
    /// tick ran its tasks under the lock `on_scan` takes, so such a task hung the scan (11-07).
    #[test]
    fn a_scan_task_may_add_a_task() {
        let tasks: Arc<Mutex<Vec<ScanTask>>> = Arc::new(Mutex::new(Vec::new()));
        let ran = Arc::new(Mutex::new(Vec::new()));
        let (t, r) = (tasks.clone(), ran.clone());
        tasks.lock().unwrap().push(Box::new(move || {
            r.lock().unwrap().push("first");
            let r = r.clone();
            t.lock().unwrap().push(Box::new(move || {
                r.lock().unwrap().push("added");
                true
            }));
            true
        }));
        run_scan_tasks(&tasks);
        assert_eq!(*ran.lock().unwrap(), ["first"]);
        run_scan_tasks(&tasks);
        assert_eq!(*ran.lock().unwrap(), ["first", "added"]);
        assert!(tasks.lock().unwrap().is_empty(), "each said it was done");
    }

    #[test]
    fn ai_hub_config_reads_host_and_app_port() {
        let endpoint = ai_hub_config("# port = 9000\n enabled = off\n host = hub.local  # fleet front\n port = 8124 # app port\n");
        assert_eq!(endpoint.host.as_deref(), Some("hub.local"));
        assert_eq!(endpoint.port, 8124);
    }
}
