//! The blocking client: dials an endpoint (Unix socket, TCP, or a child process's pipes), runs
//! `cmd` requests, opens other services and follows `watch` / `stream` feeds. When the link is
//! lost the next call reconnects and sends RESUME with the last sequence number it saw per feed;
//! a request that was in flight when the link dropped returns [`Error::LinkLost`].

use crate::carrier::{self, Carrier};
use crate::conn::{Channel, Conn, Event, Hooks, Io, CLOSE_LINK_LOST, CLOSE_NORMAL};
use crate::hello::{self, Hello, Resume};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug)]
pub enum Error {
    /// The link dropped (or the carrier could not be reached); the next call reconnects.
    LinkLost(String),
    /// The endpoint refused: close code and reason (unsupported service, version mismatch, ...).
    Refused(u16, String),
    /// The answer did not finish within the client's timeout; the request's channel was closed
    /// and the connection stays usable.
    Timeout,
    Io(io::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::LinkLost(w) => write!(f, "link lost: {w}"),
            Error::Refused(_, w) => f.write_str(w),
            Error::Timeout => f.write_str("no answer within the timeout"),
            Error::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

/// Makes a fresh carrier for a [`Target::Dialer`] client (authenticated, before the HELLO).
pub type Dialer = dyn Fn() -> io::Result<Carrier> + Send + Sync;

/// A TCP target owns its authentication policy. Every new connection
/// presents fresh credentials before the remote protocol starts.
#[cfg(not(target_arch = "wasm32"))]
pub trait TcpCredentials: Send + Sync {
    fn dial(&self, addr: &str) -> io::Result<Carrier>;
}

#[cfg(not(target_arch = "wasm32"))]
impl TcpCredentials for makepad_network::tunnel::ClientCredentials {
    fn dial(&self, addr: &str) -> io::Result<Carrier> { carrier::tcp::dial(addr, self) }
}

/// Where a client dials.
#[derive(Clone)]
pub enum Target {
    Unix(PathBuf),
    /// `127.0.0.1:PORT` and the token of the discovery file (the local carrier where there are no
    /// Unix sockets)
    #[cfg(not(target_arch = "wasm32"))]
    Loopback(String, String),
    /// `host:port` and its authenticated TCP carrier
    #[cfg(not(target_arch = "wasm32"))]
    Tcp(String, Arc<dyn TcpCredentials>),
    /// a carrier made by the caller (its own transport and authentication); called on every dial
    Dialer(Arc<Dialer>),
    /// a command whose stdin/stdout speak makepad-remote (`ssh host makepad remote-relay`)
    Command(Vec<String>),
    /// an endpoint behind a hub (`<host>:<app|pid>`): every channel is the hub's `route` to it
    Routed(Client, String),
}

/// A dial that failed: when it ended, how many failed in a row, and why.
struct Failed {
    at: Instant,
    n: u32,
    why: String,
}

/// How long a remote endpoint whose last `n` dials failed waits before the next: 1 s, doubling,
/// at most 10 s (a hub's round of its hosts).
fn redial_pause(n: u32) -> Duration {
    Duration::from_millis((1000u64 << n.saturating_sub(1).min(4)).min(10_000))
}

struct Inner {
    target: Target,
    name: String,
    link_id: String,
    conn: Mutex<Option<Conn>>,
    failed: Mutex<Option<Failed>>,
    ever: Mutex<bool>,
    seqs: Mutex<HashMap<String, u64>>,
    caps: Mutex<Vec<String>>,
    timeout: Mutex<Option<Duration>>,
    /// each connection's [`Conn::set_ping_limit`] (zero: none)
    ping_limit: Mutex<Duration>,
}

#[derive(Clone)]
pub struct Client(Arc<Inner>);

/// The last handle of a client ends its connection: the connection's own threads hold it open
/// otherwise, and a process that makes a client per request (the devhub master) leaked the
/// descriptors of every one, on both ends, for good.
impl Drop for Inner {
    fn drop(&mut self) {
        if let Ok(Some(c)) = self.conn.get_mut() {
            c.close("client dropped");
        }
    }
}

fn link_id() -> String {
    format!("{}-{:x}", std::process::id(), crate::cmd::wall_ms())
}

impl Target {
    /// An endpoint across a network or another process, whose dial can take seconds to fail: its
    /// failed dials pause the next ones ([`redial_pause`]).
    fn remote(&self) -> bool {
        match self {
            Target::Dialer(_) | Target::Command(_) => true,
            #[cfg(not(target_arch = "wasm32"))]
            Target::Tcp(..) => true,
            _ => false,
        }
    }

    /// The endpoint a discovery file names: its Unix socket, or where there are none (Windows)
    /// its `tcp:` loopback port and the file's token.
    pub fn of(app: &crate::discovery::App) -> Target {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(addr) = app.socket.strip_prefix("tcp:") {
            return Target::Loopback(addr.to_string(), app.text("token").unwrap_or_default());
        }
        Target::Unix(PathBuf::from(&app.socket))
    }
}

/// The name a local client gives itself: a client an agent runs (`DEVHUB_AGENT`) says whose it
/// is, and the endpoint's log names the agent with the process as who asked
/// ([`crate::cmd::asked_by`]).
fn local_client_name() -> String {
    match std::env::var("DEVHUB_AGENT") {
        Ok(agent) if !agent.trim().is_empty() => format!("{}{}", crate::cmd::AGENT_CLIENT, agent.trim()),
        _ => "client".into(),
    }
}

impl Client {
    pub fn new(target: Target, name: &str) -> Client {
        Client(Arc::new(Inner { target, name: name.to_string(), link_id: link_id(), conn: Mutex::new(None), failed: Mutex::new(None), ever: Mutex::new(false), seqs: Mutex::new(HashMap::new()), caps: Mutex::new(Vec::new()), timeout: Mutex::new(None), ping_limit: Mutex::new(Duration::ZERO) }))
    }

    /// Dials a local endpoint: `spec` is a socket path, an endpoint file an app published
    /// ([`crate::discovery::publish`]), a discovery file's `tcp:` socket (Windows), a pid or the
    /// name of an app this program's lease started.
    pub fn connect(spec: &str) -> Result<Client, Error> {
        Client::connect_as(spec, &crate::discovery::Caller::program())
    }

    /// [`Client::connect`], with what an app name reaches decided for `caller`.
    pub fn connect_as(spec: &str, caller: &crate::discovery::Caller) -> Result<Client, Error> {
        let target = if crate::discovery::is_socket_path(spec) {
            Target::Unix(PathBuf::from(spec))
        } else {
            let app = crate::discovery::find(spec, caller).map_err(|why| Error::Refused(CLOSE_LINK_LOST, why))?;
            Target::of(&app)
        };
        let c = Client::new(target, &local_client_name());
        c.conn()?;
        Ok(c)
    }

    /// Dials a paired endpoint over TCP+TLS.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn connect_tcp(addr: &str, creds: makepad_network::tunnel::ClientCredentials) -> Result<Client, Error> {
        let c = Client::new(Target::Tcp(addr.to_string(), Arc::new(creds)), "client");
        c.conn()?;
        Ok(c)
    }

    /// Runs `command` and speaks makepad-remote over its stdin/stdout.
    pub fn connect_command(command: Vec<String>) -> Result<Client, Error> {
        let c = Client::new(Target::Command(command), "client");
        c.conn()?;
        Ok(c)
    }

    /// A fresh carrier, what ends its handshake timeout, and the token and own-process secret its
    /// HELLO carries (`Hello::own`: loopback only, to an endpoint of this process).
    fn carrier(&self) -> io::Result<(Carrier, Option<Box<dyn FnOnce() + Send>>, String, String)> {
        match &self.0.target {
            Target::Unix(p) => {
                #[cfg(unix)]
                {
                    let (c, keep) = carrier::unix::dial(p)?;
                    Ok((c, Some(Box::new(move || carrier::unix::settle(&keep))), String::new(), String::new()))
                }
                // no Unix sockets: the path is a file naming a loopback endpoint and its token
                #[cfg(windows)]
                {
                    let (addr, token) = carrier::unix::resolve(p)?;
                    let (c, keep) = carrier::loopback::dial(&addr)?;
                    Ok((c, Some(Box::new(move || carrier::loopback::settle(&keep))), token, carrier::loopback::own_secret_for(&addr)))
                }
                #[cfg(not(any(unix, windows)))]
                {
                    let _ = p;
                    Err(io::Error::new(io::ErrorKind::Unsupported, "no local carrier on this platform"))
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            Target::Loopback(addr, token) => {
                let (c, keep) = carrier::loopback::dial(addr)?;
                Ok((c, Some(Box::new(move || carrier::loopback::settle(&keep))), token.clone(), carrier::loopback::own_secret_for(addr)))
            }
            #[cfg(not(target_arch = "wasm32"))]
            Target::Tcp(addr, creds) => Ok((creds.dial(addr)?, None, String::new(), String::new())),
            Target::Dialer(dial) => Ok((dial()?, None, String::new(), String::new())),
            Target::Routed(..) => Err(io::Error::new(io::ErrorKind::Unsupported, "a routed client opens its channels through the hub")),
            Target::Command(argv) => {
                let (first, rest) = argv.split_first().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "empty command"))?;
                Ok((carrier::stdio::spawn(std::process::Command::new(first).args(rest))?, None, String::new(), String::new()))
            }
        }
    }

    /// The live connection, dialling (and resuming) when there is none. A call that waited behind
    /// a dial that failed answers with its failure, and a remote endpoint whose last dials failed
    /// is dialled again only after a pause ([`redial_pause`]): every caller of a down host queued
    /// behind one dial's 5 s connect and then dialled again itself (a devhub master held about 40
    /// connects a minute to four down hubs, a thread each, 11-13).
    pub fn conn(&self) -> Result<Conn, Error> {
        let asked = Instant::now();
        let mut slot = self.0.conn.lock().unwrap();
        if let Some(c) = slot.as_ref() {
            if c.is_usable() {
                return Ok(c.clone());
            }
        }
        if let Some(why) = self.no_redial(asked) {
            return Err(Error::LinkLost(why));
        }
        let opened = self.carrier().map_err(|e| {
            if e.kind() == io::ErrorKind::PermissionDenied {
                Error::Refused(crate::conn::CLOSE_REFUSED, e.to_string())
            } else {
                Error::LinkLost(e.to_string())
            }
        }).and_then(|(mut car, settle, token, own)| {
            car.reader.deadline = Some(Instant::now() + Duration::from_secs(10));
            let hello = Hello { name: self.0.name.clone(), link_id: self.0.link_id.clone(), token, own, ..Hello::default() };
            match hello::client_handshake(&mut car.reader, &mut *car.writer, &hello) {
                Ok(ok) => Ok((car, settle, ok)),
                Err(e) => {
                    (car.shutdown)();
                    Err(match e {
                        hello::HandshakeError::Refused(m) | hello::HandshakeError::Mismatch(m) => Error::Refused(CLOSE_NORMAL, m),
                        hello::HandshakeError::Io(e) => Error::LinkLost(e.to_string()),
                    })
                }
            }
        });
        let mut failed = self.0.failed.lock().unwrap();
        let (car, settle, ok) = match opened {
            Ok(opened) => {
                *failed = None;
                opened
            }
            Err(e) => {
                if let Error::LinkLost(why) = &e {
                    let n = failed.as_ref().map_or(0, |f| f.n) + 1;
                    *failed = Some(Failed { at: Instant::now(), n, why: why.clone() });
                }
                return Err(e);
            }
        };
        drop(failed);
        *self.0.caps.lock().unwrap() = ok.caps.clone();
        let conn = Conn::start(Io { reader: car.reader, writer: car.writer, shutdown: car.shutdown }, ok, true, None, Hooks::default());
        let limit = *self.0.ping_limit.lock().unwrap();
        if !limit.is_zero() {
            conn.set_ping_limit(limit);
        }
        if let Some(s) = settle {
            s();
        }
        let mut ever = self.0.ever.lock().unwrap();
        if *ever {
            let seqs: Vec<(String, u64)> = self.0.seqs.lock().unwrap().iter().map(|(k, v)| (k.clone(), *v)).collect();
            conn.send_control(hello::encode_resume(&Resume { link_id: self.0.link_id.clone(), seqs }));
        }
        *ever = true;
        *slot = Some(conn.clone());
        Ok(conn)
    }

    /// Why a call that asked at `asked` does not dial, if it does not: the dial it waited behind
    /// failed (its answer is this call's), or a remote endpoint's last dial failed within its pause.
    fn no_redial(&self, asked: Instant) -> Option<String> {
        let failed = self.0.failed.lock().unwrap();
        let f = failed.as_ref()?;
        if f.at >= asked {
            return Some(f.why.clone());
        }
        let (since, pause) = (f.at.elapsed(), redial_pause(f.n));
        (self.0.target.remote() && since < pause).then(|| format!("{} (its last dial failed {:.1} s ago: the next is {:.0} s after it)", f.why, since.as_secs_f32(), pause.as_secs_f32()))
    }

    /// Loses a connection whose ping goes `limit` unanswered ([`Conn::set_ping_limit`]): its open
    /// requests fail with [`Error::LinkLost`], and the next call dials again.
    pub fn set_ping_limit(&self, limit: Duration) {
        *self.0.ping_limit.lock().unwrap() = limit;
        if let Some(c) = self.0.conn.lock().unwrap().as_ref() {
            c.set_ping_limit(limit);
        }
    }

    /// True once the connection this client had has ended (its next call dials a new one): a
    /// call that failed then lost the link itself, not an answer from the far side.
    pub fn link_ended(&self) -> bool {
        self.0.conn.lock().unwrap().as_ref().is_some_and(|c| !c.is_usable())
    }

    /// The services the endpoint listed in HELLO_OK (`name/version`).
    pub fn caps(&self) -> Vec<String> {
        self.0.caps.lock().unwrap().clone()
    }

    /// A client of `target` (`<host>:<app|pid>`) through the hub `hub`: the same requests,
    /// grabs included, as on a local endpoint.
    pub fn routed(hub: &Client, target: &str) -> Client {
        Client::new(Target::Routed(hub.clone(), target.to_string()), "client")
    }

    /// Opens a channel against `service`.
    pub fn open(&self, service: &str, args: &str) -> Result<Channel, Error> {
        if let Target::Routed(hub, target) = &self.0.target {
            return hub.open("route", &format!("{target} {service} {args}"));
        }
        let conn = self.conn()?;
        match conn.open(service, args) {
            Ok(ch) => Ok(ch),
            Err((CLOSE_LINK_LOST, why)) => Err(Error::LinkLost(why)),
            Err((code, why)) => Err(Error::Refused(code, why)),
        }
    }

    /// Bounds how long a `cmd` answer (and each message of a `frames` stream, see
    /// [`Client::timeout`]) may take from now on: past it the request's channel is closed and
    /// the reader gets [`Error::Timeout`]. `None`: wait as long as the app takes.
    pub fn set_timeout(&self, timeout: Option<Duration>) {
        *self.0.timeout.lock().unwrap() = timeout;
    }

    pub fn timeout(&self) -> Option<Duration> {
        *self.0.timeout.lock().unwrap()
    }

    /// Sends one request line and returns the answer's lines (the `end` line excluded; read it
    /// with [`Lines::end`] after the iterator ends).
    pub fn cmd(&self, line: &str) -> Result<Lines, Error> {
        let ch = self.open("cmd", "")?;
        ch.send(line.as_bytes().to_vec()).map_err(|e| Error::LinkLost(e.to_string()))?;
        Ok(Lines { ch: Some(ch), join: LineJoin::default(), pending: VecDeque::new(), end: None, deadline: self.timeout().map(|t| std::time::Instant::now() + t) })
    }

    /// Follows the `watch` service (events) or `stream` service (chunks).
    pub fn feed(&self, service: &str) -> Feed {
        Feed { client: self.clone(), service: service.to_string(), ch: None, from: None }
    }

    /// [`Client::feed`] from record `from` on, as far as the endpoint's ring still holds them,
    /// instead of from now.
    pub fn feed_from(&self, service: &str, from: u64) -> Feed {
        Feed { client: self.clone(), service: service.to_string(), ch: None, from: Some(from) }
    }

    pub fn watch(&self) -> Feed {
        self.feed("watch")
    }

    pub fn stream(&self) -> Feed {
        self.feed("stream")
    }

    /// Ends the connection (the endpoint keeps running).
    pub fn close(&self) {
        if let Some(c) = self.0.conn.lock().unwrap().take() {
            c.close("client done");
        }
    }
}

/// Cuts an answer's messages into its lines. A message can end inside a line, even inside a
/// character (a sender flushes where its buffer fills): the rest comes with the next message.
#[derive(Default)]
pub(crate) struct LineJoin(Vec<u8>);

impl LineJoin {
    /// Gives `each` the lines `d` completes, empty ones left out, until it says false.
    pub(crate) fn feed(&mut self, d: &[u8], each: &mut dyn FnMut(&str) -> bool) -> bool {
        let Some(last) = d.iter().rposition(|b| *b == b'\n') else {
            self.0.extend_from_slice(d);
            return true;
        };
        let joined;
        let text: &[u8] = if self.0.is_empty() {
            &d[..last]
        } else {
            self.0.extend_from_slice(&d[..last]);
            joined = std::mem::take(&mut self.0);
            &joined
        };
        let go = text.split(|b| *b == b'\n').filter(|l| !l.is_empty()).all(|l| each(&String::from_utf8_lossy(l)));
        self.0.extend_from_slice(&d[last + 1..]);
        go
    }
}

/// The lines of one `cmd` answer.
pub struct Lines {
    ch: Option<Channel>,
    join: LineJoin,
    pending: VecDeque<String>,
    end: Option<String>,
    deadline: Option<std::time::Instant>,
}

impl Lines {
    /// The `{"end":...}` line, once the iterator has finished.
    pub fn end(&self) -> Option<&str> {
        self.end.as_deref()
    }
}

impl Iterator for Lines {
    type Item = Result<String, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(l) = self.pending.pop_front() {
                if l.starts_with("{\"end\":") {
                    self.end = Some(l);
                    self.pending.clear();
                    self.ch = None;
                    return None;
                }
                return Some(Ok(l));
            }
            let ch = self.ch.as_ref()?;
            let event = match self.deadline {
                None => ch.recv(),
                Some(deadline) => match ch.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) {
                    Ok(e) => Some(e),
                    Err(true) => {
                        // dropping the channel closes it; the connection goes on
                        self.ch = None;
                        return Some(Err(Error::Timeout));
                    }
                    Err(false) => None,
                },
            };
            match event {
                Some(Event::Data(d)) => {
                    let pending = &mut self.pending;
                    self.join.feed(&d, &mut |l| {
                        pending.push_back(l.to_string());
                        true
                    });
                }
                Some(Event::Closed(code, why)) => {
                    self.ch = None;
                    return match code {
                        CLOSE_LINK_LOST => Some(Err(Error::LinkLost(why))),
                        CLOSE_NORMAL => None,
                        _ => Some(Err(Error::Refused(code, why))),
                    };
                }
                Some(Event::Opened(_)) => {}
                None => {
                    self.ch = None;
                    return Some(Err(Error::LinkLost("channel closed".into())));
                }
            }
        }
    }
}

/// A `watch` or `stream` subscription that survives link loss: on a drop it reconnects, RESUME
/// continues after the last record seen and a gap shows up as the service's DROP record.
pub struct Feed {
    client: Client,
    service: String,
    ch: Option<Channel>,
    /// where the first channel starts (a reconnect goes on from the last record read)
    from: Option<u64>,
}

impl Feed {
    /// The next `(seq, record)`; `Ok(None)` after `wait` with nothing new. Reconnects (with
    /// backoff) when the link is lost, and fails with the error of the last try after
    /// `retries` unsuccessful ones.
    pub fn next(&mut self, wait: Duration, retries: u32) -> Result<Option<(u64, Vec<u8>)>, Error> {
        let mut tries = 0u32;
        loop {
            if self.ch.is_none() {
                let args = self.from.map_or(String::new(), |from| format!("from={from}"));
                match self.client.open(&self.service, &args) {
                    Ok(ch) => {
                        self.ch = Some(ch);
                        self.from = None;
                    }
                    Err(Error::LinkLost(w)) => {
                        tries += 1;
                        if tries > retries {
                            return Err(Error::LinkLost(w));
                        }
                        std::thread::sleep(Duration::from_millis(200 * u64::from(tries.min(10))));
                        continue;
                    }
                    Err(e) => return Err(e),
                }
            }
            let Some(ch) = self.ch.as_ref() else { continue };
            match ch.recv_timeout(wait) {
                Ok(Event::Data(d)) if d.len() >= 8 => {
                    let seq = u64::from_le_bytes([d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]]);
                    self.client.0.seqs.lock().unwrap().insert(self.service.clone(), seq);
                    return Ok(Some((seq, d[8..].to_vec())));
                }
                Ok(Event::Closed(code, why)) => {
                    self.ch = None;
                    if code != CLOSE_LINK_LOST {
                        return Err(Error::Refused(code, why));
                    }
                }
                Ok(_) => {}
                Err(true) => return Ok(None),
                Err(false) => self.ch = None,
            }
        }
    }
}
