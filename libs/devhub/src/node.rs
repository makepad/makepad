//! The node role: a Linux WM's hub. It follows this machine's JITs ([`Local`]), serves them to
//! the master over the LAN, and talks to the other hubs.
//!
//! Two endpoints, chosen per connection by who the peer proved to be ([`crate::trust`]):
//! - the **master endpoint** (the master only; also this machine's own control socket, same
//!   user): the relay's `list` / `session` / `fwd` (any service of a local JIT: all of inspect),
//!   `watch` (this node's records, resumable), `ps`, `reply`, `peers`;
//! - the **peer endpoint** (other hubs): `peers` only. Hubs get no inspect rights on each other.
//!
//! DEVHUB2 adds `sync` to the master endpoint and `sync-peer` to the peer endpoint; leases add
//! `lease-*`, `policy`, `caps`, `disk`, `recover-*` to the master endpoint ([`crate::lease::exec`]).
//! `desk on|off|state` switches the Desk Link endpoint of a JIT host that embeds one
//! ([`crate::embed`]; its state rides in `caps`). `crashlog list|get|ack` serves the crash
//! reports a host keeps until the fleet acks them ([`Node::serve_crashlog`]).

use crate::local::Local;
use crate::proto::{self, hub_record, Record, Sev};
use crate::trust::{PeerRole, Trust};
use makepad_remote::json_str;
use makepad_remote::{lines, relay, Endpoint};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use makepad_devhub_conf::NodeConf;

/// A hub's start, timed step by step ([`start_step`]) on the thread that starts it, and said in
/// one line once it listens ([`start_said`]): a Windows hub's restart took 91 s, 65 of them
/// before it listened, and its log could not say where they went (11-26). Only a thread that
/// begins a hub's start ([`start_timing`]) records: a test's `Exec` of its own records nothing.
struct StartTimes {
    began: std::time::Instant,
    /// how long its process ran before its hub's start began, where a process's start is a time
    /// (macOS, Windows: a new process each start; Linux's is in ticks since boot, and a self-update
    /// starts its next image in the same process)
    before: Option<std::time::Duration>,
    steps: Vec<(&'static str, std::time::Duration)>,
}

thread_local! {
    static START: std::cell::RefCell<Option<StartTimes>> = const { std::cell::RefCell::new(None) };
}

/// A hub's start begins on this thread: its steps are timed from here ([`start_step`]).
pub fn start_timing() {
    #[cfg(not(target_os = "linux"))]
    let before = makepad_remote::group::start_time(std::process::id())
        .map(|us| std::time::Duration::from_millis(proto::wall_ms().saturating_sub(us / 1000)));
    #[cfg(target_os = "linux")]
    let before = None;
    START.with(|s| *s.borrow_mut() = Some(StartTimes { began: std::time::Instant::now(), before, steps: Vec::new() }));
}

/// Runs `f`, the step `what` of a hub's start: timed when this thread starts a hub.
pub fn start_step<T>(what: &'static str, f: impl FnOnce() -> T) -> T {
    let began = std::time::Instant::now();
    let r = f();
    START.with(|s| if let Some(t) = s.borrow_mut().as_mut() { t.steps.push((what, began.elapsed())); });
    r
}

/// The start's line, once: what it took, each step's time in order, and the rest (what no step
/// timed). None on a thread that started no hub.
pub fn start_said() -> Option<String> {
    let t = START.with(|s| s.borrow_mut().take())?;
    let total = t.began.elapsed();
    let rest = total.saturating_sub(t.steps.iter().map(|(_, d)| *d).sum());
    let before = t.before.map(|d| format!(", {:.1} s after its process began", d.as_secs_f64())).unwrap_or_default();
    let steps: Vec<String> = t.steps.iter().map(|(what, d)| format!("{what} {:.1} s", d.as_secs_f64())).collect();
    Some(format!("devhub: its start took {:.1} s{before}: {}; the rest {:.1} s", total.as_secs_f64(), steps.join(", "), rest.as_secs_f64()))
}

/// A hub this node knows: name, address, its fleet identity (the credential name its signed
/// announcement checked out under), when it was last heard.
#[derive(Clone, Debug)]
pub struct PeerInfo {
    pub name: String,
    pub addr: String,
    pub fleet: String,
    pub seen_ms: u64,
}

#[derive(Default)]
pub struct Peers {
    pub list: Vec<PeerInfo>,
}

impl Peers {
    /// One machine is one entry: keyed by its fleet identity (a box that announces on two
    /// addresses, or under a new hub name, stays one peer).
    pub fn saw(&mut self, name: &str, addr: &str, fleet: &str) {
        let now = proto::wall_ms();
        match self.list.iter_mut().find(|p| p.fleet == fleet) {
            Some(p) => {
                p.name = name.to_string();
                p.addr = addr.to_string();
                p.seen_ms = now;
            }
            None => self.list.push(PeerInfo { name: name.to_string(), addr: addr.to_string(), fleet: fleet.to_string(), seen_ms: now }),
        }
    }

    pub fn expire(&mut self, ms: u64) {
        let now = proto::wall_ms();
        self.list.retain(|p| now.saturating_sub(p.seen_ms) < ms);
    }

    pub fn lines(&self, out: &mut Vec<String>) {
        for p in &self.list {
            out.push(format!("{{\"hub\":{},\"addr\":{},\"fleet\":{},\"seen_ms\":{}}}", json_str(&p.name), json_str(&p.addr), json_str(&p.fleet), p.seen_ms));
        }
    }
}

pub struct Node {
    pub conf: NodeConf,
    pub local: Arc<Local>,
    pub master_ep: Endpoint,
    pub peers: Arc<Mutex<Peers>>,
    /// the LAN listener's address once it listens, else why not (yet): no LAN address, no fleet
    /// key, ...
    pub lan: Lan,
    sink: makepad_remote::watch::WatchSink,
    followers: Followers,
}

/// What runs each time the master starts following a node's records ([`Node::on_master_connected`]).
type Followers = Arc<Mutex<Vec<Arc<dyn Fn() + Send + Sync>>>>;

/// Serves `watch` on `ep` and calls each of `followers` once a channel follows, its cursor set:
/// what they emit then reaches it. A master's fresh watch starts from now, so what a node emits
/// as the master connects, before its watch opens, never reaches it.
fn watch_followed(ep: &Endpoint, followers: &Followers) {
    let watch = makepad_remote::watch::service(ep.ring().clone());
    let followers = followers.clone();
    let followed: makepad_remote::endpoint::Factory = Arc::new(move |conn: &makepad_remote::Conn, open| {
        watch(conn, open)?;
        let hooks = followers.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for hook in hooks {
            hook();
        }
        Ok(())
    });
    ep.register("watch", 1, followed);
}

/// A crash report a machine keeps until the fleet acks it ([`Node::serve_crashlog`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrashReport {
    /// its name on the machine, stable across uploads: the master's inbox takes each once
    pub id: String,
    /// the app its record names
    pub app: String,
    /// the whole report; its first line is its summary
    pub text: String,
}

/// Where a machine keeps its crash reports until the fleet acks them.
pub trait CrashLog: Send + Sync {
    /// The reports not acked yet, oldest first.
    fn pending(&self) -> Vec<String>;
    /// A report, acked or not.
    fn report(&self, id: &str) -> Option<CrashReport>;
    /// Acks a report: it is never uploaded again.
    fn ack(&self, id: &str) -> Result<(), String>;
}

/// A crash report's record: kind `crash`, sev err, its summary as the line, and as much of its
/// text as a record holds (`crashlog get` has all of it). Its id is the report's, so each upload
/// of it is the same record to the master's inbox.
pub fn crash_record(machine: &str, report: &CrashReport) -> Record {
    let summary = report.text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("a crash report with no text");
    let mut r = hub_record(machine, &report.app, 0, "crash", Sev::Err, summary.to_string(), String::new());
    r.id = format!("{machine}.crash.{}", report.id);
    let mut keep = report.text.len();
    loop {
        let text = cut_middle(&report.text, keep, &report.id);
        r.detail = format!("{{\"crash\":{},\"bytes\":{},\"text\":{}}}", json_str(&report.id), report.text.len(), json_str(&text));
        // (a record past this is one the master drops)
        if keep == 0 || r.to_json().len() <= proto::MAX_RECORD {
            return r;
        }
        keep = keep * 3 / 4;
    }
}

/// `text` in `keep` bytes or fewer: its head (summary, registers) and its tail (the console's
/// last lines), with what was cut between them said.
fn cut_middle(text: &str, keep: usize, id: &str) -> String {
    if text.len() <= keep {
        return text.to_string();
    }
    let floor = |mut at: usize| { while !text.is_char_boundary(at) { at -= 1; } at };
    let (head, tail) = (floor(keep / 4), floor(text.len() - (keep - keep / 4)));
    format!("{}\n[{} bytes cut: `crashlog get {id}` has the whole report]\n{}", &text[..head], tail - head, &text[tail..])
}

/// Every pending report's record, oldest first.
fn upload_crashes(machine: &str, log: &dyn CrashLog, emit: &dyn Fn(Record)) {
    for id in log.pending() {
        if let Some(report) = log.report(&id) {
            emit(crash_record(machine, &report));
        }
    }
}

/// `crashlog [list] | get <id> | ack <id>`: the reports not acked yet, one whole report (a
/// header, then its lines), an ack.
fn crashlog(log: &dyn CrashLog, line: &str, out: &mut Vec<String>) {
    let mut w = line.split_whitespace().skip_while(|x| *x == "crashlog");
    match (w.next(), w.next(), w.next()) {
        (None | Some("list"), None, None) => {
            for id in log.pending() {
                let Some(r) = log.report(&id) else { continue };
                let summary = r.text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
                out.push(format!("{{\"id\":{},\"app\":{},\"bytes\":{},\"line\":{}}}", json_str(&r.id), json_str(&r.app), r.text.len(), json_str(summary)));
            }
        }
        (Some("get"), Some(id), None) => match log.report(id) {
            Some(r) => {
                out.push(format!("{{\"id\":{},\"app\":{},\"bytes\":{}}}", json_str(&r.id), json_str(&r.app), r.text.len()));
                out.extend(r.text.lines().map(|l| format!("{{\"line\":{}}}", json_str(l))));
            }
            None => out.push(format!("{{\"err\":{}}}", json_str(&format!("no crash report {id}")))),
        },
        (Some("ack"), Some(id), None) => match log.ack(id) {
            Ok(()) => out.push(format!("{{\"acked\":{},\"pending\":{}}}", json_str(id), log.pending().len())),
            Err(e) => out.push(format!("{{\"err\":{}}}", json_str(&e))),
        },
        _ => out.push(r#"{"err":"crashlog [list] | get <id> | ack <id>"}"#.into()),
    }
}

/// [`Node::serve_crashlog`] on `ep`: the service, its reports uploaded now and to each follower.
fn serve_crashlog(ep: &Endpoint, sink: &makepad_remote::watch::WatchSink, followers: &Followers, machine: &str, log: Arc<dyn CrashLog>) {
    let l = log.clone();
    ep.register("crashlog", 1, lines::service("crashlog", Arc::new(move |line, out| crashlog(&*l, line, out))));
    let (machine, sink) = (machine.to_string(), sink.clone());
    let upload = Arc::new(move || upload_crashes(&machine, &*log, &|r| { sink.emit(&r.to_json()); }));
    upload();
    followers.lock().unwrap_or_else(|e| e.into_inner()).push(upload);
}

/// Where a node listens on the LAN, or why it does not (yet).
pub type Lan = Arc<Mutex<Result<SocketAddr, String>>>;

/// What a [`Lan`] refused for good says first ([`refused`]).
const NOT_LISTENING: &str = "not listening on the LAN";

/// Why a node's LAN listener refused for good (its fleet TLS key, its bind), not a wait for its
/// address: the master can never dial it, so its hub ends ([`Node::start`]).
pub fn refused(lan: &Lan) -> Option<String> {
    match &*lan.lock().unwrap() {
        Err(why) if why.starts_with(NOT_LISTENING) => Some(why.clone()),
        _ => None,
    }
}

/// A [`Lan`] as a status line says it: `LAN <addr>`, or why not.
pub fn lan_said(lan: &Lan) -> String {
    match &*lan.lock().unwrap() {
        Ok(a) => format!("LAN {a}"),
        Err(why) => why.clone(),
    }
}

/// A node's fleet listener, on its LAN address once the machine has one. A box's hub starts with
/// its session, which can be before DHCP gave the box its address: it listened nowhere then, and
/// the box stayed out of the fleet for 30 min until its hub was restarted (11-07). A node with no
/// address yet (none private, or its conf's `host` not on the box yet) looks again on each tick
/// of its JIT scan ([`Local::on_scan`]) and listens once it has one. It looks on after that: a
/// machine that gets another address (a new lease, another link) listens there too, and the
/// listener on the old one serves again when that address comes back. A wildcard bind would need no
/// wait, but the fleet's bind rule refuses it (`check_lan_bind`): it serves every interface.
struct LanListener {
    host: Option<IpAddr>,
    port: u16,
    lan: Lan,
    listen: Box<dyn Fn(SocketAddr) -> std::io::Result<SocketAddr> + Send>,
    /// once it listens (the LAN beacon)
    listening: Option<Box<dyn FnOnce(SocketAddr) + Send>>,
    /// every address it listens on: a listener lasts as long as the node
    on: Vec<SocketAddr>,
}

impl LanListener {
    /// One look (`ip`: this machine's private LAN address, if it has one): whether it is done,
    /// listening on its conf's `host` or refused for good. Else it looks again, for its address or
    /// for the next one, and [`Lan`] says where it listens or what it waits for.
    fn tick(&mut self, ip: &dyn Fn() -> Option<IpAddr>) -> bool {
        let Some(ip) = self.host.or_else(ip) else {
            if self.on.is_empty() {
                *self.lan.lock().unwrap() = Err("no private LAN address yet: it listens once the machine has one".into());
            }
            return false;
        };
        if let Some(&a) = self.on.iter().find(|a| a.ip() == ip) {
            *self.lan.lock().unwrap() = Ok(a);
            return false;
        }
        match (self.listen)(SocketAddr::new(ip, self.port)) {
            Ok(a) => {
                *self.lan.lock().unwrap() = Ok(a);
                self.on.push(a);
                if let Some(listening) = self.listening.take() {
                    listening(a);
                }
                self.host.is_some()
            }
            Err(e) if e.kind() == std::io::ErrorKind::AddrNotAvailable => {
                *self.lan.lock().unwrap() = Err(format!("{ip} is not on this machine yet: it listens once it is"));
                false
            }
            // (a node that served an address goes on: only a first refusal is for good)
            Err(e) if !self.on.is_empty() => {
                *self.lan.lock().unwrap() = Err(format!("{ip} refused its listener: {e}: it tries again"));
                false
            }
            Err(e) => {
                *self.lan.lock().unwrap() = Err(format!("{NOT_LISTENING}: {e}"));
                true
            }
        }
    }
}

/// The endpoint the master (and this machine's own user, on the control socket) is served by.
pub fn master_endpoint(name: &str, launch: Vec<String>, local: &Arc<Local>, peers: &Arc<Mutex<Peers>>) -> (Endpoint, makepad_remote::watch::WatchSink) {
    // sessions the master launches run hidden and muted, like every agent launch
    let env = vec![("MAKEPAD_HIDE_WINDOWS".to_string(), "1".to_string()), ("MAKEPAD_MUTE".to_string(), "1".to_string())];
    let ep = relay::endpoint(relay::Config { name: format!("devhub {name}"), launch, env, ledger: relay::default_ledger() });
    let sink = ep.register_watch();
    crate::hot::register(&ep);
    let l = local.clone();
    ep.register("ps", 1, lines::service("ps", Arc::new(move |_, out| l.ps(out))));
    let l = local.clone();
    ep.register(
        "reply",
        1,
        lines::service(
            "reply",
            Arc::new(move |line, out| {
                let mut w = line.splitn(3, ' ');
                let (id, status, msg) = (w.next().unwrap_or(""), w.next().unwrap_or(""), w.next().unwrap_or(""));
                match l.reply(id, status, msg) {
                    Ok(ack) => out.push(ack),
                    Err(e) => out.push(format!("{{\"err\":{}}}", json_str(&e))),
                }
            }),
        ),
    );
    let p = peers.clone();
    ep.register("peers", 1, lines::service("peers", Arc::new(move |_, out| p.lock().unwrap().lines(out))));
    let machine = name.to_string();
    ep.register(
        "top",
        1,
        lines::service(
            "top",
            Arc::new(move |line, out| {
                let n = line.split_whitespace().find_map(|w| w.parse::<usize>().ok()).unwrap_or(12).min(100);
                out.extend(crate::top::top(&machine, n));
            }),
        ),
    );
    let l = local.clone();
    ep.register("jitlog", 1, lines::service("jitlog", Arc::new(move |line, out| jit_log(&l, line, out))));
    let l = local.clone();
    register_procview(&ep, move |app| find_jit(&l.jits(), app).map(|j| j.pid));
    // the Desk Link endpoint of a JIT host that embeds one (`crate::embed`)
    ep.register("desk", 1, lines::service("desk", Arc::new(|line, out| out.push(crate::embed::desk_service(line)))));
    // this machine's USB serial devices: listed always, offered to the fleet as serial.conf says
    crate::serial::Node::of_this_machine(name).register(&ep);
    (ep, sink)
}

/// The named pid, or the newest JIT of that app.
fn find_jit<'a>(jits: &'a [crate::local::Jit], who: &str) -> Option<&'a crate::local::Jit> {
    jits.iter().find(|j| j.pid.to_string() == who).or_else(|| jits.iter().filter(|j| j.app == who).max_by_key(|j| j.started_ms))
}

/// `procview <pid|app>` on a machine's control endpoint. A numeric pid need not be a JIT.
pub(crate) fn register_procview(ep: &Endpoint, named: impl Fn(&str) -> Option<u32> + Send + Sync + 'static) {
    ep.register("procview", 1, lines::service("procview", Arc::new(move |line, out| {
        let mut words = line.split_whitespace();
        let (Some("procview"), Some(who), None) = (words.next(), words.next(), words.next()) else {
            return out.push(r#"{"err":"procview <pid|app>"}"#.into());
        };
        let Some(pid) = who.parse::<u32>().ok().or_else(|| named(who)) else {
            return out.push(format!("{{\"err\":{}}}", json_str(&format!("no app `{who}` here"))));
        };
        // Unix kill(pid, 0) treats zero and negative signed pids as process groups.
        if pid == 0 || (cfg!(unix) && pid > i32::MAX as u32) || !crate::procinfo::exists(pid) {
            return out.push(format!("{{\"err\":\"pid {pid} is not a live process\"}}"));
        }
        out.extend(crate::os::processes_view(&[pid]).lines().map(str::to_string));
    })));
}

/// `jitlog <pid|app> [n]`: the last `n` lines of a JIT's log: its launch log when devhub launched
/// it, the WM's log of it when the WM did (a dock app, a node show), else its session log. The
/// first two outlive the run (a clean exit deletes the session log): a show's end reads why it
/// ended from them.
fn jit_log(local: &Local, line: &str, out: &mut Vec<String>) {
    let mut w = line.split_whitespace().skip_while(|x| *x == "jitlog");
    let who = w.next().unwrap_or("");
    let n = w.next().and_then(|x| x.parse::<usize>().ok()).unwrap_or(40).min(2000);
    let jits = local.jits();
    let jit = find_jit(&jits, who);
    let pid = jit.map(|j| j.pid).or_else(|| who.parse().ok());
    let path = pid.and_then(crate::sync::launch_log)
        .or_else(|| pid.and_then(|p| wm_client_log(&std::env::temp_dir(), p)))
        .or_else(|| jit.and_then(|j| j.session_log.clone()).filter(|p| !p.is_empty()).map(PathBuf::from))
        // a JIT that panicked and ended: its log under its kept name
        .or_else(|| pid.and_then(|p| local.kept_log(p)));
    let Some(path) = path else {
        return out.push(format!("{{\"err\":{}}}", json_str(&format!("no Relax app or launch `{who}` with a log here"))));
    };
    let text = read_tail(&path, 512 << 10);
    let lines: Vec<&str> = text.lines().collect();
    out.push(format!("{{\"log\":{},\"pid\":{}}}", json_str(&path.display().to_string()), pid.unwrap_or(0)));
    for l in &lines[lines.len().saturating_sub(n)..] {
        out.push(format!("{{\"line\":{}}}", json_str(&proto::clean(l, 1000))));
    }
}

/// The WM's log of the client process `pid` (`<dir>/wm-client-<id>.log`, the WM's temp dir): the
/// one whose program announced that pid near its start. None
/// once the WM reused the client's id for another run.
pub(crate) fn wm_client_log(dir: &std::path::Path, pid: u32) -> Option<PathBuf> {
    use std::io::Read;
    std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).filter(|p| {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        name.strip_prefix("wm-client-").and_then(|r| r.strip_suffix(".log")).is_some_and(|id| id.bytes().all(|b| b.is_ascii_digit()))
    }).find(|p| {
        let mut head = Vec::new();
        std::fs::File::open(p).and_then(|f| f.take(256 << 10).read_to_end(&mut head)).is_ok()
            && String::from_utf8_lossy(&head).lines().filter_map(makepad_remote::parse_startup_line).any(|(app_pid, _, _)| app_pid == pid)
    })
}

/// The last `max` bytes of a file, from a line start.
fn read_tail(path: &std::path::Path, max: u64) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else { return String::new() };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let _ = f.seek(SeekFrom::Start(len.saturating_sub(max)));
    let mut b = Vec::new();
    let _ = f.read_to_end(&mut b);
    let s = String::from_utf8_lossy(&b).into_owned();
    if len > max { s.split_once('\n').map_or(s.clone(), |(_, r)| r.to_string()) } else { s }
}

/// The endpoint other hubs are served by.
pub fn peer_endpoint(name: &str, peers: &Arc<Mutex<Peers>>) -> Endpoint {
    let ep = Endpoint::new(&format!("devhub {name}"));
    let p = peers.clone();
    ep.register("peers", 1, lines::service("peers", Arc::new(move |_, out| p.lock().unwrap().lines(out))));
    ep
}

/// The control socket's listener, kept open over the master's exec into its next build
/// ([`keep_control_over_exec`]): a client that dials meanwhile queues on it and is served once the
/// new build listens, where the closed socket refused it and every holder said "master not
/// reachable" (11-05). `<pid>:<fd>`: an exec keeps the pid, so a child, which inherits the
/// environment but not the descriptor, takes nothing.
#[cfg(unix)]
const CONTROL_FD: &str = "DEVHUB_CONTROL_FD";
/// The control socket's listener in this process, once [`listen_control`] has it.
#[cfg(unix)]
static CONTROL: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// The descriptor of the control socket's listener at `path` that this process's previous image
/// kept open for it, if there is one.
#[cfg(unix)]
fn kept_control(path: &std::path::Path) -> Option<i32> {
    use std::os::unix::io::FromRawFd;
    let kept = std::env::var(CONTROL_FD).ok()?;
    let (pid, fd) = kept.split_once(':')?;
    let fd: i32 = fd.parse().ok().filter(|_| pid.parse() == Ok(std::process::id()))?;
    // only looked at: ManuallyDrop leaves the descriptor as it is, whatever it turns out to be
    // SAFETY: a socket call on a descriptor number; one that is no socket fails (ENOTSOCK, EBADF)
    let listener = std::mem::ManuallyDrop::new(unsafe { std::os::unix::net::UnixListener::from_raw_fd(fd) });
    (listener.local_addr().ok()?.as_pathname() == Some(path)).then_some(fd)
}

/// This process holds the control socket's listener from its previous image: no other hub
/// serves it, however a dial to it goes now (it queues until this one listens).
pub fn control_kept() -> bool {
    #[cfg(unix)]
    {
        kept_control(&proto::control_socket()).is_some()
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Sets or clears close-on-exec on `fd`: fcntl only (F_GETFD 1, F_SETFD 2, FD_CLOEXEC 1 on Linux
/// and macOS), so an exec's pre_exec hook may call it.
#[cfg(unix)]
pub(crate) fn close_on_exec(fd: i32, on: bool) -> std::io::Result<()> {
    extern "C" {
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    }
    // SAFETY: descriptor flags only; a bad descriptor fails (EBADF)
    let flags = unsafe { fcntl(fd, 1) };
    if flags < 0 || unsafe { fcntl(fd, 2, if on { flags | 1 } else { flags & !1 }) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Keeps the control socket's listener open over `cmd`'s exec of this process ([`exec`]):
/// [`listen_control`] in the new image serves it.
#[cfg(unix)]
pub fn keep_control_over_exec(cmd: &mut std::process::Command) {
    keep_over_exec(cmd, CONTROL.load(std::sync::atomic::Ordering::Relaxed));
}

#[cfg(unix)]
fn keep_over_exec(cmd: &mut std::process::Command, fd: i32) {
    use std::os::unix::process::CommandExt;
    if fd < 0 {
        cmd.env_remove(CONTROL_FD);
        return;
    }
    cmd.env(CONTROL_FD, format!("{}:{fd}", std::process::id()));
    // close-on-exec off at the exec itself (an exec runs these hooks in place, last), so no child
    // started before it gets the listener; the new image sets it again as it takes the listener
    // SAFETY: close_on_exec is fcntl only
    unsafe {
        cmd.pre_exec(move || close_on_exec(fd, false));
    }
}

/// Execs `cmd` in place of this process, the control listener ([`keep_control_over_exec`]), the
/// log's stamper ([`crate::logstamp::keep_over_exec`]) and [`keep_fds`]'s descriptors kept over
/// it, every connection shut down last ([`makepad_remote::conn::shut_down_all`]). Returns only
/// when the exec failed, with its error: the hooks ran in this process, so close-on-exec is set
/// again and no child this image starts inherits the listener, the log or those descriptors; the
/// connections' peers dial again.
#[cfg(unix)]
pub fn exec(cmd: &mut std::process::Command) -> std::io::Error {
    crate::logstamp::keep_over_exec(cmd);
    let kept = keep_kept_fds(cmd);
    let hooks = EXEC_HOOKS.get();
    if let Some((before, _)) = hooks { before(); }
    // each connection ends for its peer, even where a child holds a copy of its socket: in the last
    // hook, as this image serves on until the exec replaces it, and under the JIT an exec writes
    // the disk cache before its hooks. Shut down ahead of that, a call asked again reached this
    // image once more, on a connection nothing ended (12-22)
    // SAFETY: an exec runs its hooks in this process, not in a forked child
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(cmd, || {
            makepad_remote::conn::shut_down_all();
            Ok(())
        });
    }
    let e = exec_keeping(cmd, CONTROL.load(std::sync::atomic::Ordering::Relaxed));
    if let Some((_, failed)) = hooks { failed(); }
    crate::logstamp::exec_failed();
    for fd in kept {
        let _ = close_on_exec(fd, true);
    }
    e
}

/// Descriptors kept over [`exec`] besides the control listener and the log's: each with the
/// environment variable that tells the new image where they are ([`keep_fds`]); `None`: the
/// variable is cleared.
#[cfg(unix)]
static KEPT_FDS: std::sync::Mutex<Vec<(&'static str, Option<(String, Vec<i32>)>)>> = std::sync::Mutex::new(Vec::new());

/// Keeps `fds` open over this process's [`exec`] in place, with `env=value` in the new image's
/// environment (a helper process's pipes, [`crate::helper`]); `None` keeps nothing under `env` and
/// clears it.
#[cfg(unix)]
pub fn keep_fds(env: &'static str, kept: Option<(String, Vec<i32>)>) {
    let mut all = KEPT_FDS.lock().unwrap_or_else(|e| e.into_inner());
    all.retain(|(e, _)| *e != env);
    all.push((env, kept));
}

/// [`keep_fds`]'s descriptors and variables on `cmd`: close-on-exec off at the exec itself, as
/// the control listener's. Returns the descriptors, to close on exec again should it fail.
#[cfg(unix)]
fn keep_kept_fds(cmd: &mut std::process::Command) -> Vec<i32> {
    use std::os::unix::process::CommandExt;
    let all = KEPT_FDS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut fds = Vec::new();
    for (env, kept) in all {
        match kept {
            Some((value, kept)) => {
                cmd.env(env, value);
                fds.extend(kept);
            }
            None => {
                cmd.env_remove(env);
            }
        }
    }
    let open = fds.clone();
    // SAFETY: close_on_exec is fcntl only
    unsafe {
        cmd.pre_exec(move || open.iter().try_for_each(|&fd| close_on_exec(fd, false)));
    }
    fds
}

/// What the app hosting this process lets go before an exec in place, and takes back when it
/// failed ([`set_exec_hooks`]).
static EXEC_HOOKS: std::sync::OnceLock<(fn(), fn())> = std::sync::OnceLock::new();

/// The host app's `before` and `failed` around [`exec`]: what its platform holds by the pid,
/// which the exec keeps (the macOS App Nap activity: each self-update of the master left its
/// power assertion behind, 11-13). Set once, at start.
pub fn set_exec_hooks(before: fn(), failed: fn()) {
    let _ = EXEC_HOOKS.set((before, failed));
}

#[cfg(unix)]
fn exec_keeping(cmd: &mut std::process::Command, fd: i32) -> std::io::Error {
    let e = std::os::unix::process::CommandExt::exec(cmd);
    if fd >= 0 {
        if let Err(again) = close_on_exec(fd, true) {
            return std::io::Error::new(e.kind(), format!("{e}; the control listener (fd {fd}) stays open over a child's exec: {again}"));
        }
    }
    e
}

/// Who serves the control socket at `path`, once a dial there has had its answer: the process
/// its HELLO_OK names. A listener a child inherited from a hub that is gone queues the dial and
/// answers nothing, so it is never taken for a hub (a bare connect was: a takeover measured
/// 0.15 s where the next master listened 24 s later, 11-08).
pub fn who_serves(path: &std::path::Path) -> Option<Serving> {
    let c = makepad_remote::link::Client::new(makepad_remote::link::Target::Unix(path.to_path_buf()), "probe");
    let conn = c.conn().ok()?;
    let who = conn.peer();
    Some(Serving { pid: who.serving_pid, since_ms: who.serving_since_ms })
}

/// The process that answers a control socket ([`who_serves`]) and when its endpoint began (ms
/// since the epoch): an exec keeps the pid, not the start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Serving {
    pub pid: u32,
    pub since_ms: u64,
}

impl std::fmt::Display for Serving {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "pid={} since_ms={}", self.pid, self.since_ms)
    }
}

/// Listens on the control socket unless a live hub already serves it; the listener this
/// process's previous image kept open for it ([`keep_control_over_exec`]) is served as it is.
pub fn listen_control(ep: &Endpoint) -> Result<PathBuf, String> {
    let path = proto::control_socket();
    #[cfg(unix)]
    if let Some(fd) = kept_control(&path) {
        use std::os::unix::io::FromRawFd;
        // close-on-exec again first: the exec cleared it to hand the listener over, and every
        // child this image started inherited it, so a master that was gone still had its socket
        // held open by its runs, and a dial there queued unanswered (11-08)
        close_on_exec(fd, true).map_err(|e| format!("{}: the kept listener (fd {fd}): {e}", path.display()))?;
        // SAFETY: kept_control found the listening socket at `path` there, and nothing else owns it
        makepad_remote::carrier::unix::serve_listener(ep, unsafe { std::os::unix::net::UnixListener::from_raw_fd(fd) });
        CONTROL.store(fd, std::sync::atomic::Ordering::Relaxed);
        return Ok(path);
    }
    if let Some(who) = who_serves(&path) {
        return Err(format!("a devhub ({who}) already serves {}", path.display()));
    }
    std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| format!("{}: {e}", path.display()))?;
    let listening = makepad_remote::carrier::unix::listen_at(ep, &path).map_err(|e| format!("{}: {e}", path.display()))?;
    #[cfg(unix)]
    CONTROL.store(listening, std::sync::atomic::Ordering::Relaxed);
    #[cfg(not(unix))]
    let () = listening;
    Ok(path)
}

impl Node {
    /// Starts the node: local JITs, the standalone hub's control socket, and the LAN listener
    /// when `trust` allows it.
    pub fn start(conf: NodeConf, trust: Option<Arc<dyn Trust>>, log: crate::trust::Log) -> Result<Node, String> {
        // (its caller's own steps, its conf and trust, are timed when it began the start)
        if START.with(|s| s.borrow().is_none()) { start_timing(); }
        let node = Self::start_steps(conf, trust, &log);
        if let Some(line) = start_said() { log(&line); }
        node
    }

    fn start_steps(conf: NodeConf, trust: Option<Arc<dyn Trust>>, log: &crate::trust::Log) -> Result<Node, String> {
        let log = log.clone();
        // now, the commit it was built at: a lease this hub takes back moves the tree to its pin
        let _ = start_step("its commit", crate::lease::caps::hub_rev);
        // what holds its memory, by call site (`devhub heap <node>`)
        start_step("its heap sample", crate::heap::sample);
        if !conf.embedded { crate::os::raise_fd_limit(); }
        let peers = Arc::new(Mutex::new(Peers::default()));
        let sink_slot: Arc<Mutex<Option<makepad_remote::watch::WatchSink>>> = Arc::new(Mutex::new(None));
        let s = sink_slot.clone();
        let local = start_step("its Relax apps' watch", || Local::start(
            &conf.name,
            conf.hitch_ms,
            conf.embedded,
            Arc::new(move |r| {
                if let Some(sink) = s.lock().unwrap().as_ref() {
                    sink.emit(&r.to_json());
                }
            }),
        ));
        let (master_ep, sink) = start_step("its master endpoint", || master_endpoint(&conf.name, conf.launch.clone(), &local, &peers));
        let followers = Followers::default();
        watch_followed(&master_ep, &followers);
        *sink_slot.lock().unwrap() = Some(sink.clone());
        local.ready();
        let s2 = sink.clone();
        let sync_ctx = Arc::new(crate::sync::NodeCtx { machine: conf.name.clone(), publish: Arc::new(move |r| { s2.emit(&r.to_json()); }) });
        start_step("its sync", || crate::sync::register_master(&master_ep, &sync_ctx));
        // (its steps are its own: `Exec::new`'s)
        crate::lease::exec::register(&master_ep, &sync_ctx);
        let (machine, s3) = (conf.name.clone(), sink.clone());
        master_ep.register(
            "jitcache",
            1,
            lines::service("jitcache", Arc::new(move |line, out| crate::jitcache::service(&machine, line, out, &|r| { s3.emit(&r.to_json()); }))),
        );
        if !conf.embedded {
            start_step("its control socket", || listen_control(&master_ep))?;
        }
        let node = Node { conf, local, master_ep, peers, lan: Arc::new(Mutex::new(Err("local only".into()))), sink: sink.clone(), followers };
        let Some(trust) = trust else {
            *node.lan.lock().unwrap() = Err("no fleet trust on this machine: local only".into());
            return Ok(node);
        };
        // a box the fleet manages is a developer computer: its apps open their remote endpoint as
        // an ordinary launch (makepad_remote::ask's per-user setting), which devhub's sessions,
        // the WM and agents reach them by. Asserted at each start: a box holds no state of its own.
        match start_step("its apps' remote setting", makepad_remote::ask::turn_on) {
            Ok(true) => log("devhub: this box's apps open their remote endpoint now (the per-user setting)"),
            Ok(false) => {}
            Err(e) => log(&format!("devhub: this box's apps' remote endpoint could not be turned on: {e}")),
        }
        let peer_ep = peer_endpoint(&node.conf.name, &node.peers);
        crate::sync::register_peer(&peer_ep, &sync_ctx);
        let (mep, pep) = (node.master_ep.clone(), peer_ep);
        let pick: crate::trust::Pick = Arc::new(move |p| match p.role {
            PeerRole::Master => Ok(mep.clone()),
            PeerRole::Node => Ok(pep.clone()),
            PeerRole::Other => Err(format!("credential `{}` has no rights on this hub", p.id)),
        });
        let (machine, sink2, log2) = (node.conf.name.clone(), sink, log.clone());
        let accepted: crate::trust::Accepted = Arc::new(move |p, _conn| {
            match p.role {
                PeerRole::Master => {
                    sink2.emit(&hub_record(&machine, "", 0, "hub", Sev::Info, format!("hub: master `{}` connected from {}", p.id, p.addr.ip()), String::new()).to_json());
                }
                PeerRole::Node => {}
                PeerRole::Other => {}
            }
            log2(&format!("devhub: {} `{}` ({}) connected from {}", match p.role { PeerRole::Master => "master", PeerRole::Node => "hub", PeerRole::Other => "peer" }, p.name, p.id, p.addr));
        });
        let (name, discovery, peers, beacon_log, listen_log) = (node.conf.name.clone(), node.conf.discovery, node.peers.clone(), log.clone(), log.clone());
        let mut listener = LanListener {
            host: node.conf.host,
            port: node.conf.port,
            lan: node.lan.clone(),
            listen: Box::new(move |bind| trust.listen(bind, pick.clone(), Some(accepted.clone()), listen_log.clone())),
            listening: Some(Box::new(move |a: SocketAddr| {
                if !discovery {
                    beacon_log("devhub: discovery off: no LAN beacon (the master dials this node from its nodes.conf)");
                } else if let Err(e) = crate::cluster::start(&name, a.port(), peers, beacon_log.clone()) {
                    beacon_log(&format!("devhub: {e}"));
                }
            })),
            on: Vec::new(),
        };
        // A node that cannot listen ends, loudly: the master can never dial it, so it serves
        // nothing. A Windows box's hub could not load its TLS key (NCryptImportKey: NTE_PERM), said so
        // once in its log and ran on, and the box stayed out of the fleet two days with nothing
        // reporting it (11-14).
        let lan_ip = || makepad_devhub_conf::lan_ipv4().map(IpAddr::V4);
        if start_step("listening", || listener.tick(&lan_ip)) {
            if let Some(why) = refused(&node.lan) {
                return Err(format!("{why}: the master cannot dial this node, so its hub ends"));
            }
        } else {
            let lan = node.lan.clone();
            let embedded = node.conf.embedded;
            let mut said = lan.lock().unwrap().clone();
            node.local.on_scan(Box::new(move || {
                let done = listener.tick(&lan_ip);
                let now = lan.lock().unwrap().clone();
                if now != said {
                    said = now;
                    log(&format!("devhub: {}", lan_said(&lan)));
                }
                if let Some(why) = refused(&lan).filter(|_| done && !embedded) {
                    log(&format!("devhub: {why}: the master cannot dial this node, so its hub ends"));
                    std::process::exit(2);
                }
                done
            }));
        }
        Ok(node)
    }

    /// Publishes `r` among this node's records: the master's `watch` of it, and its inbox when
    /// `r` is inbox material (err, warn, req).
    pub fn emit_record(&self, r: Record) {
        self.sink.emit(&r.to_json());
    }

    /// Calls `f` each time the master (re)connects, once it follows this node's records: what
    /// `f` emits then reaches it.
    pub fn on_master_connected(&self, f: impl Fn() + Send + Sync + 'static) {
        self.followers.lock().unwrap_or_else(|e| e.into_inner()).push(Arc::new(f));
    }

    /// Serves `log` as `crashlog` and uploads its pending reports ([`crash_record`]) now and
    /// each time the master connects, until each is acked.
    pub fn serve_crashlog(&self, log: Arc<dyn CrashLog>) {
        serve_crashlog(&self.master_ep, &self.sink, &self.followers, &self.conf.name, log);
    }
}


#[cfg(test)]
mod tests {
    /// A hub's start says in one line what it took and each step's time, in order, with what no
    /// step timed: a Windows hub's 65 s before it listened could not be placed (11-26). The line
    /// is said once, and a thread that began no hub's start (a test's own `Exec`) records nothing.
    #[test]
    fn a_hubs_start_says_where_its_time_went() {
        use super::{start_said, start_step, start_timing};
        assert_eq!(start_step("a step outside a start", || 7), 7, "a step runs alike");
        assert_eq!(start_said(), None, "no start began on this thread");
        start_timing();
        start_step("its conf", || ());
        start_step("its ledger", || std::thread::sleep(std::time::Duration::from_millis(120)));
        let line = start_said().expect("its start's line");
        let (head, steps) = line.split_once(": ").and_then(|(_, rest)| rest.split_once(": ")).expect(&line);
        assert!(head.starts_with("its start took ") && line.starts_with("devhub: "), "{line}");
        // (a process start is a time on macOS and Windows: how long it ran before is said there)
        assert_eq!(head.contains(" after its process began"), cfg!(not(target_os = "linux")), "{line}");
        let (steps, rest) = steps.split_once("; the rest ").expect(&line);
        let named: Vec<&str> = steps.split(", ").map(|s| s.rsplit_once(' ').and_then(|(s, _)| s.rsplit_once(' ')).map_or(s, |(n, _)| n)).collect();
        assert_eq!(named, ["its conf", "its ledger"], "each step in order: {line}");
        assert!(!steps.contains("its ledger 0.0 s"), "a step's time is its own: {line}");
        assert!(rest.ends_with(" s"), "{line}");
        assert_eq!(start_said(), None, "the line is said once");
        let other = std::thread::spawn(|| { start_step("another thread's step", || ()); start_said() }).join().unwrap();
        assert_eq!(other, None, "a thread that began no start records nothing");
    }

    /// A hub started before its machine has its LAN address listens once the address appears: a
    /// box's hub came up 4 s before DHCP gave the box its address and listened nowhere for 30 min
    /// (11-07). Each look before says why it waits, an address its conf names that is not on the
    /// box yet waits the same, the beacon starts once it listens, and any other refusal is for
    /// good. A box that gets another address listens there too, on each address once.
    #[test]
    fn a_hub_started_before_its_lan_address_listens_once_it_appears() {
        use super::{Lan, LanListener};
        use std::net::{IpAddr, SocketAddr};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        let lan: Lan = Arc::new(Mutex::new(Err(String::new())));
        let (bindable, beacons) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicUsize::new(0)));
        let (b, n) = (bindable.clone(), beacons.clone());
        let mut listener = LanListener {
            host: None,
            port: 8797,
            lan: lan.clone(),
            listen: Box::new(move |bind: SocketAddr| -> std::io::Result<SocketAddr> { if b.load(Ordering::Relaxed) { Ok(bind) } else { Err(std::io::ErrorKind::AddrNotAvailable.into()) } }),
            listening: Some(Box::new(move |_: SocketAddr| { n.fetch_add(1, Ordering::Relaxed); })),
            on: Vec::new(),
        };
        let addr: Arc<Mutex<Option<IpAddr>>> = Arc::new(Mutex::new(None));
        let a = addr.clone();
        let ip = move || *a.lock().unwrap();
        let why = || lan.lock().unwrap().clone().unwrap_err();
        assert!(!listener.tick(&ip), "no address yet");
        assert!(why().starts_with("no private LAN address yet"), "{}", why());
        *addr.lock().unwrap() = Some("10.77.0.5".parse().unwrap());
        assert!(!listener.tick(&ip), "its address, not yet bindable");
        assert!(why().starts_with("10.77.0.5 is not on this machine yet"), "{}", why());
        assert_eq!(super::refused(&lan), None, "a wait for its address is no refusal: the hub stays");
        bindable.store(true, Ordering::Relaxed);
        assert!(!listener.tick(&ip), "it listens once the address is there, and looks on");
        assert_eq!(*lan.lock().unwrap(), Ok("10.77.0.5:8797".parse::<SocketAddr>().unwrap()));
        assert_eq!(super::lan_said(&lan), "LAN 10.77.0.5:8797");
        assert_eq!(super::refused(&lan), None, "listening: no refusal");
        assert_eq!(beacons.load(Ordering::Relaxed), 1, "the beacon starts once it listens");
        // a new lease: it listens there too; no address for a while keeps what it has
        for (next, on) in [(Some("10.77.0.9"), "10.77.0.9:8797"), (None, "10.77.0.9:8797"), (Some("10.77.0.5"), "10.77.0.5:8797"), (Some("10.77.0.9"), "10.77.0.9:8797")] {
            *addr.lock().unwrap() = next.map(|a| a.parse().unwrap());
            assert!(!listener.tick(&ip));
            assert_eq!(*lan.lock().unwrap(), Ok(on.parse::<SocketAddr>().unwrap()));
        }
        assert_eq!(listener.on.len(), 2, "one listener for each address");
        assert_eq!(beacons.load(Ordering::Relaxed), 1, "and one beacon");
        // a conf's own address waits for the box the same; another refusal ends the looks
        let refused: Lan = Arc::new(Mutex::new(Err(String::new())));
        let mut listener = LanListener {
            host: Some("10.77.0.6".parse().unwrap()),
            port: 8797,
            lan: refused.clone(),
            listen: Box::new(|_: SocketAddr| -> std::io::Result<SocketAddr> { Err(std::io::ErrorKind::PermissionDenied.into()) }),
            listening: None,
            on: Vec::new(),
        };
        assert!(listener.tick(&|| None));
        assert!(super::lan_said(&refused).starts_with("not listening on the LAN"), "{}", super::lan_said(&refused));
        assert!(super::refused(&refused).is_some(), "refused for good: the hub ends");
    }

    /// A node show's log is the WM's log of its client: found by the pid its program announced, the
    /// build's log and another client's aside, after the run ended too (11-06: a Fab show's close
    /// on a node read "names no close or quit" from an empty log path).
    #[test]
    fn a_wm_clients_log_is_found_by_the_pid_its_program_announced() {
        let dir = std::env::temp_dir().join(format!("devhub-wm-client-log-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("wm-client-3.log"), "booting\n[makepad-remote] pid=4242 app=makepad-fab socket=/x\nwindow 0: the app asks to close it at a.rs:1:1\n").unwrap();
        std::fs::write(dir.join("wm-client-3-build.log"), "[makepad-remote] pid=77 app=makepad-fab socket=/x\n").unwrap();
        std::fs::write(dir.join("wm-client-4.log"), "[makepad-remote] pid=424 app=makepad-scope socket=/y\n").unwrap();
        assert_eq!(super::wm_client_log(&dir, 4242), Some(dir.join("wm-client-3.log")));
        assert_eq!(super::wm_client_log(&dir, 424), Some(dir.join("wm-client-4.log")), "a pid is a whole word");
        assert_eq!(super::wm_client_log(&dir, 77), None, "a build's log is no client's");
        assert_eq!(super::wm_client_log(&dir, 42), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// An exec that fails leaves the control listener this image's again: close-on-exec on, so no
    /// child it starts later inherits it (the exec's hook had cleared it in this process). Its
    /// exec runs in a child of its own: a failed exec resets the process's signal handling.
    #[cfg(unix)]
    #[test]
    fn a_failed_exec_closes_the_listener_on_exec_again() {
        use std::os::unix::io::AsRawFd;
        let Some(base) = std::env::var_os("DEVHUB_FAILED_EXEC_BASE").map(std::path::PathBuf::from) else {
            let base = std::env::temp_dir().join(format!("devhub-failed-exec-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(&base).unwrap();
            let mut role = crate::testenv::role("node::tests::a_failed_exec_closes_the_listener_on_exec_again", &base);
            let ran = role.args(["--nocapture", "--test-threads=1"]).env("DEVHUB_FAILED_EXEC_BASE", &base).output().unwrap();
            let _ = std::fs::remove_dir_all(&base);
            assert!(ran.status.success() && String::from_utf8_lossy(&ran.stdout).contains("1 passed"), "{}{}", String::from_utf8_lossy(&ran.stdout), String::from_utf8_lossy(&ran.stderr));
            return;
        };
        extern "C" {
            fn fcntl(fd: i32, cmd: i32, ...) -> i32;
        }
        let listener = std::os::unix::net::UnixListener::bind(base.join("c.sock")).unwrap();
        let fd = listener.as_raw_fd();
        let mut cmd = std::process::Command::new(base.join("no-such-build"));
        super::keep_over_exec(&mut cmd, fd);
        let e = super::exec_keeping(&mut cmd, fd);
        assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "{e}");
        // SAFETY: F_GETFD on this test's own listener
        assert_eq!(unsafe { fcntl(fd, 1) } & 1, 1, "close-on-exec again");
    }

    /// Crash reports in memory, each with whether it is acked.
    struct Reports(std::sync::Mutex<Vec<(super::CrashReport, bool)>>);

    impl super::CrashLog for Reports {
        fn pending(&self) -> Vec<String> {
            self.0.lock().unwrap().iter().filter(|(_, acked)| !acked).map(|(r, _)| r.id.clone()).collect()
        }

        fn report(&self, id: &str) -> Option<super::CrashReport> {
            self.0.lock().unwrap().iter().find(|(r, _)| r.id == id).map(|(r, _)| r.clone())
        }

        fn ack(&self, id: &str) -> Result<(), String> {
            let mut all = self.0.lock().unwrap();
            let (_, acked) = all.iter_mut().find(|(r, _)| r.id == id).ok_or_else(|| format!("no crash report {id}"))?;
            *acked = true;
            Ok(())
        }
    }

    fn crash_text(id: &str) -> String {
        format!("MakepadOS crash: panic in {id}\nrip 0xffffffff81000000\n")
    }

    fn reports(ids: &[&str]) -> std::sync::Arc<Reports> {
        let report = |id: &str| super::CrashReport { id: id.into(), app: "makepados".into(), text: crash_text(id) };
        std::sync::Arc::new(Reports(std::sync::Mutex::new(ids.iter().map(|id| (report(id), false)).collect())))
    }

    /// `crashlog` lists the reports not acked yet, gets any one whole (a header, then its lines),
    /// acks one for good; an unknown report or a malformed line is an error.
    #[test]
    fn crashlog_lists_gets_and_acks_reports() {
        let log = reports(&["00000000000000a1", "vm-17-1"]);
        let ask = |line: &str| {
            let mut out = Vec::new();
            super::crashlog(&*log, line, &mut out);
            out
        };
        let listed = |id: &str| format!(r#"{{"id":"{id}","app":"makepados","bytes":{},"line":"MakepadOS crash: panic in {id}"}}"#, crash_text(id).len());
        assert_eq!(ask("crashlog list"), [listed("00000000000000a1"), listed("vm-17-1")]);
        assert_eq!(ask("crashlog"), ask("crashlog list"));
        let header = format!(r#"{{"id":"vm-17-1","app":"makepados","bytes":{}}}"#, crash_text("vm-17-1").len());
        assert_eq!(ask("crashlog get vm-17-1"), [header.as_str(), r#"{"line":"MakepadOS crash: panic in vm-17-1"}"#, r#"{"line":"rip 0xffffffff81000000"}"#]);
        assert_eq!(ask("crashlog ack 00000000000000a1"), [r#"{"acked":"00000000000000a1","pending":1}"#]);
        assert_eq!(ask("crashlog list"), [listed("vm-17-1")]);
        assert_eq!(ask("crashlog get 00000000000000a1").len(), 3, "an acked report is still there to read");
        assert_eq!(ask("crashlog ack nope"), [r#"{"err":"no crash report nope"}"#]);
        assert_eq!(ask("crashlog get nope"), [r#"{"err":"no crash report nope"}"#]);
        for bad in ["crashlog get", "crashlog ack", "crashlog drop vm-17-1", "crashlog list all"] {
            assert_eq!(ask(bad), [r#"{"err":"crashlog [list] | get <id> | ack <id>"}"#], "{bad}");
        }
    }

    /// A crash record holds as much of its report as the master takes (a record past
    /// MAX_RECORD it drops): the report's head and its console's last lines, and what was cut
    /// between them; its id is the report's, the same at each upload.
    #[test]
    fn a_crash_record_fits_the_master_and_keeps_both_ends() {
        use crate::proto::{Record, Sev, MAX_RECORD};
        let console: String = (0..6000).map(|n| format!("console line {n}\u{1b}[0m\n")).collect();
        let text = format!("MakepadOS VM crash: vCPU 0: guest shutdown (power-off or triple fault)\nregs\n{console}the last words\n");
        let report = super::CrashReport { id: "vm-1700000000000-1".into(), app: "makepados-vm".into(), text: text.clone() };
        let r = super::crash_record("box-a", &report);
        let json = r.to_json();
        assert!(json.len() <= MAX_RECORD, "{} bytes", json.len());
        let back = Record::parse(&json).expect("the master parses it");
        assert_eq!((back.id.as_str(), back.kind.as_str(), back.sev, back.app.as_str()), ("box-a.crash.vm-1700000000000-1", "crash", Sev::Err, "makepados-vm"));
        assert_eq!(back.line, "MakepadOS VM crash: vCPU 0: guest shutdown (power-off or triple fault)");
        let detail = makepad_strict_json::parse(back.detail.as_bytes()).unwrap();
        assert_eq!(detail.get("bytes").and_then(|b| b.as_u64()), Some(text.len() as u64));
        let kept = detail.get("text").and_then(|t| t.as_str()).unwrap().to_string();
        assert!(kept.starts_with("MakepadOS VM crash: vCPU 0") && kept.ends_with("the last words\n"), "{}", &kept[..200]);
        assert!(kept.contains(" bytes cut: `crashlog get vm-1700000000000-1` has the whole report]"));
        assert!(kept.len() > MAX_RECORD / 2, "it keeps what fits: {}", kept.len());
        assert_eq!(super::crash_record("box-a", &report).id, r.id, "the same record at each upload");
        let small = super::CrashReport { text: "MakepadOS crash: panic\n".into(), ..report };
        assert!(super::crash_record("box-a", &small).detail.contains(r#""text":"MakepadOS crash: panic\n""#));
    }

    /// Each pending crash report reaches every master that starts following this node, the same
    /// record each time, until it is acked: a master's fresh watch starts from now, so the upload
    /// at the node's start alone never reaches a master that connects after it.
    #[cfg(unix)]
    #[test]
    fn pending_crash_reports_reach_each_master_that_connects_until_acked() {
        use crate::proto::{Record, Sev};
        use makepad_remote::link::{Client, Target};
        use std::time::Duration;
        let ep = makepad_remote::Endpoint::new("devhub crashlog-test");
        let sink = ep.register_watch();
        let followers = super::Followers::default();
        super::watch_followed(&ep, &followers);
        let log = reports(&["00000000000000a1", "vm-17-1"]);
        super::serve_crashlog(&ep, &sink, &followers, "box-a", log.clone());
        let sock = std::env::temp_dir().join(format!("devhub-crashlog-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        makepad_remote::carrier::unix::listen_at(&ep, &sock).unwrap();
        // a master connects and follows: the crash records it gets before a mark sent after
        let connect = || {
            let c = Client::new(Target::Unix(sock.clone()), "crashlog-master");
            let mut feed = c.watch();
            let mut got = feed.next(Duration::from_millis(1), 1).unwrap();
            sink.emit(&super::hub_record("box-a", "", 0, "hub", Sev::Info, "mark".into(), String::new()).to_json());
            let mut ids = Vec::new();
            loop {
                let (_, line) = got.take().or_else(|| feed.next(Duration::from_secs(3), 1).unwrap()).expect("the mark");
                let r = Record::parse(&String::from_utf8_lossy(&line)).expect("a record");
                if r.kind == "hub" {
                    break;
                }
                assert_eq!((r.kind.as_str(), r.sev, r.app.as_str()), ("crash", Sev::Err, "makepados"));
                ids.push(r.id);
            }
            c.close();
            ids
        };
        let both = ["box-a.crash.00000000000000a1", "box-a.crash.vm-17-1"];
        assert_eq!(connect(), both, "the first master gets each pending report once");
        assert_eq!(connect(), both, "a master that connects again gets them again: the same records");
        let c = Client::new(Target::Unix(sock.clone()), "crashlog-cli");
        assert_eq!(crate::cli::ask(&c, None, "crashlog", "crashlog ack 00000000000000a1").unwrap(), [r#"{"acked":"00000000000000a1","pending":1}"#]);
        c.close();
        assert_eq!(connect(), ["box-a.crash.vm-17-1"], "an acked report is never uploaded again");
        let c = Client::new(Target::Unix(sock.clone()), "crashlog-cli");
        assert_eq!(crate::cli::ask(&c, None, "crashlog", "crashlog ack vm-17-1").unwrap(), [r#"{"acked":"vm-17-1","pending":0}"#]);
        c.close();
        assert_eq!(connect(), Vec::<String>::new(), "nothing pending: a connect sends nothing");
        let _ = std::fs::remove_file(&sock);
    }
}
