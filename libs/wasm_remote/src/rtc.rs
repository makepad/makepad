//! The path from anywhere: a single-use link whose browser reaches this machine peer to peer.
//!
//! The link is a public page's address with a code in its fragment ([`crate::invite`]). The page
//! is static: it holds none of the app, and the site sees neither the code nor what passes. Its
//! one service is a mailbox for two sealed notes ([`crate::knock`]). Then a WebRTC data channel
//! opens between the browser and this machine, both ends prove themselves ([`crate::proof`]),
//! the bundle crosses in chunks, and the app gets the same [`Session`] as on the local network.
//!
//! A link lasts [`UNUSED_MS`]. The first browser to prove itself owns it: no other gets in, and
//! after [`AWAY_MS`] without that one it ends. Looking at the link (a chat's preview) does
//! nothing: only the page's button starts a connection.
//!
//! One thread owns every peer and all state. Three helpers block for it: on the socket, on the
//! mailbox and names, and on the bundle's files.

use crate::{
    bundle::{BundleEncoding, LoadedBundle},
    host::BundleHost,
    invite::{Derived, Hint, Invite, Labels, REMOTE_LABELS},
    knock::{self, Burst, Here, KnockKeys, Seen, NOTE_LEN},
    proof::{DeviceKey, Frames, HostProof, Mode, PublicKey, MORE, PART},
    session::{LinkOut, RemoteApp, Session, MAX_INCOMING_BYTES},
};
use makepad_network::{blocking_http::{self, CancelToken, Limits, Request}, p2p::reflect::{self, Query, Style}, tls::os_random};
use makepad_webrtc::{data::{DataEvent, DataPeer, GAME_UNREL_POLICY, GAME_UNREL_STREAM}, dtls12::ServerIdentity, stun};
use std::{
    collections::VecDeque, io, net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket},
    sync::{atomic::{AtomicBool, Ordering}, mpsc::{self, Receiver, RecvTimeoutError, SyncSender}, Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// How long a link waits for its first browser.
pub const UNUSED_MS: u64 = 10 * 60_000;
/// How long a used link waits for its browser to come back.
pub const AWAY_MS: u64 = 10 * 60_000;

/// The sealed messages of the ordered channel, by their type byte.
pub(crate) mod message {
    /// Host to browser: the bundle's state as JSON ([`crate::host::HostStatus`]).
    pub const STATUS: u8 = 1;
    /// Browser to host: chunk `rid` of the archive in encoding 0 (Brotli) or 1 (Gzip) with this hash.
    pub const GET: u8 = 2;
    /// Host to browser: chunk `rid`, or nothing when that archive is gone.
    pub const CHUNK: u8 = 3;
    /// Browser to host: the client runs, and the app's session may open.
    pub const READY: u8 = 4;
    /// Either way: a message of the app's on channel `rid`.
    pub const APP: u8 = 5;
}
use message::*;

/// The page a link opens, as files to serve at [`RtcConfig::page`], beside a `knock` mailbox.
pub const PEER_PAGE: &[(&str, &str)] = &[
    ("index.html", include_str!("../web/index.html")), ("sandbox.html", include_str!("../web/sandbox.html")),
    ("sandbox.js", include_str!("../web/sandbox.js")), ("open.js", include_str!("../web/open.js")), ("view.js", include_str!("../web/view.js")),
    ("link.js", include_str!("../web/link.js")), ("rtc.js", include_str!("../web/rtc.js")), ("peer.js", include_str!("../web/peer.js")),
];

#[derive(Clone, Copy)]
pub struct RtcConfig {
    pub labels: &'static Labels,
    /// The page's address, ending in `/`. The mailbox is `knock` under it.
    pub page: &'static str,
    /// The STUN servers that tell this machine its public address.
    pub stun: &'static [&'static str],
}

impl RtcConfig {
    pub const fn new(page: &'static str) -> Self { Self { labels: &REMOTE_LABELS, page, stun: &reflect::DEFAULT_SERVERS } }
}

/// Where a link stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkPhase {
    /// There is none.
    Off,
    /// This machine's public address is being asked for.
    Finding,
    /// It waits for its first browser until this time.
    Waiting { until: Instant },
    /// Its browser is here.
    Connected { browser: String },
    /// Its browser left, and may come back until this time.
    Away { browser: String, until: Instant },
    /// It ran out.
    Expired,
    Failed(&'static str),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkState {
    pub phase: LinkPhase,
    /// The text of the QR code, while the link still waits for its first browser.
    pub url: Option<String>,
}

enum Want { Link(Option<Ipv4Addr>), Off }

struct Shared {
    state: Mutex<LinkState>,
    want: Mutex<Option<Want>>,
    stop: AtomicBool,
    /// A wake is in the queue already.
    woken: AtomicBool,
    changed: Box<dyn Fn() + Send + Sync>,
}

enum Event {
    Wake,
    Datagram(SocketAddr, Vec<u8>),
    Servers(Vec<SocketAddr>),
    Knock(WaitEnd),
    Status(Vec<u8>, [Option<Arc<LoadedBundle>>; 2]),
}

#[derive(Clone)]
struct Waker { shared: Arc<Shared>, events: SyncSender<Event> }

impl Waker {
    // A full queue needs no wake: the thread is busy with it, and looks at everything after.
    fn wake(&self) { if !self.shared.woken.swap(true, Ordering::AcqRel) { let _ = self.events.try_send(Event::Wake); } }
}

/// The peer-to-peer host of one app. Dropping it ends its link and its connections.
pub struct RtcHost { waker: Waker }

impl RtcHost {
    /// `changed` is called, on a thread of this host, whenever [`RtcHost::state`] has news.
    pub fn start(host: Arc<BundleHost>, app: Arc<dyn RemoteApp>, config: RtcConfig, changed: Box<dyn Fn() + Send + Sync>) -> io::Result<Self> {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        let (events, inbox) = mpsc::sync_channel(1024);
        let shared = Arc::new(Shared { state: Mutex::new(LinkState { phase: LinkPhase::Off, url: None }), want: Mutex::new(None),
            stop: AtomicBool::new(false), woken: AtomicBool::new(false), changed });
        let waker = Waker { shared: shared.clone(), events: events.clone() };
        let thread = |name: &str, run: Box<dyn FnOnce() + Send>| std::thread::Builder::new().name(name.into()).spawn(run).map(drop);

        let (from, stop, datagrams) = (socket.try_clone()?, shared.clone(), events.clone());
        from.set_read_timeout(Some(Duration::from_millis(500)))?;
        thread("web link socket", Box::new(move || {
            let mut buf = [0; 2048];
            while !stop.stop.load(Ordering::Acquire) {
                match from.recv_from(&mut buf) {
                    // UDP loses datagrams anyway; both ends send again.
                    Ok((n, from)) => if let Err(mpsc::TrySendError::Disconnected(_)) = datagrams.try_send(Event::Datagram(from, buf[..n].to_vec())) { return },
                    Err(error) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {}
                    // An ICMP error of an earlier send.
                    Err(_) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
        }))?;
        let (mailbox, jobs) = mpsc::sync_channel::<Job>(2);
        let ends = events.clone();
        thread("web link mailbox", Box::new(move || while let Ok(job) = jobs.recv() {
            if ends.send(job.run()).is_err() { return }
        }))?;
        let (ask_status, asked) = mpsc::sync_channel::<()>(1);
        let bundle_host = host;
        thread("web link bundle", Box::new(move || while asked.recv().is_ok() {
            // The page is on HTTPS: it says nothing of threads, and picks from both.
            let status = bundle_host.status(true);
            let json = status.to_value(&bundle_host).to_json().into_bytes();
            if events.send(Event::Status(json, [status.bundle, status.threaded])).is_err() { return }
        }))?;
        let mut worker = Worker {
            identity: ServerIdentity::generate()?, key: Arc::new(DeviceKey::generate()?), socket, epoch: Instant::now(), config, app,
            waker: waker.clone(), mailbox, ask_status, status_out: false, servers: Vec::new(), resolving: false, query: None, asked_at: 0, public: None, lan: None,
            link: None, burst: None, wait: None, wait_at: 0, wait_delay: 0, viewers: Vec::new(),
        };
        thread("web link", Box::new(move || worker.run(inbox)))?;
        Ok(Self { waker })
    }

    /// Makes a new link, which ends the one before and its connection. `lan` is this machine's
    /// own address, for a browser on the same network.
    pub fn new_link(&self, lan: Option<Ipv4Addr>) { self.want(Want::Link(lan)) }
    /// Ends the link and its connection.
    pub fn end_link(&self) { self.want(Want::Off) }

    fn want(&self, want: Want) {
        *self.waker.shared.want.lock().unwrap() = Some(want);
        self.waker.wake();
    }

    pub fn state(&self) -> LinkState { self.waker.shared.state.lock().unwrap().clone() }
}

impl Drop for RtcHost {
    fn drop(&mut self) {
        self.waker.shared.stop.store(true, Ordering::Release);
        self.waker.shared.woken.store(false, Ordering::Release);
        self.waker.wake();
    }
}

/// How one wait at the mailbox ended.
enum WaitEnd { Note([u8; 16], [u8; NOTE_LEN]), Again, Backoff }

enum Job { Resolve(&'static [&'static str]), Wait { url: String, body: Vec<u8>, cancel: CancelToken } }

/// The mailbox holds a wait for most of a minute.
const WAIT: Duration = Duration::from_secs(60);

impl Job {
    fn run(self) -> Event {
        match self {
            Self::Resolve(servers) => Event::Servers(reflect::resolve(servers).unwrap_or_default()),
            Self::Wait { url, body, cancel } => {
                let start = Instant::now();
                let answer = (|| {
                    if cancel.is_cancelled() { return None }
                    let limits = Limits { max_body_bytes: 16 + NOTE_LEN, idle_timeout: WAIT, ..Limits::default() };
                    let request = Request::post(url).header("Content-Type", "application/octet-stream").ok()?;
                    let reply = blocking_http::request_no_redirect(request.body(body).cancel_token(cancel).limits(limits)).ok()?;
                    Some((reply.status, reply.body))
                })();
                Event::Knock(match answer {
                    Some((200, body)) => knock::read_wait_reply(&body).map_or(WaitEnd::Backoff, |(slot, note)| WaitEnd::Note(slot, note)),
                    // Held to its end with nobody there. An early end is a busy or broken mailbox.
                    Some((204, _)) if start.elapsed() >= WAIT * 2 / 3 => WaitEnd::Again,
                    _ => WaitEnd::Backoff,
                })
            }
        }
    }
}

struct Link {
    invite: Invite,
    derived: Derived,
    knock: KnockKeys,
    seen: Seen,
    /// The browser that used the link, and its name for people.
    owner: Option<(PublicKey, String)>,
    ends_at: u64,
    /// The code's text, once the addresses in it are known.
    url: Option<String>,
}

/// One browser's connection, from its first check.
struct Viewer {
    /// Its half of the ICE user name: what tells attempts apart.
    ufrag: Vec<u8>,
    peer: DataPeer,
    stage: Stage,
}

enum Stage { Proof(HostProof), Linked(Box<Linked>), Over }

struct Linked {
    frames: Frames,
    /// The message being sent, by its parts.
    out: Option<(u8, u32, Vec<u8>, usize)>,
    status: Option<Vec<u8>>,
    told: Vec<u8>,
    status_at: u64,
    gets: VecDeque<(u32, BundleEncoding, [u8; 32])>,
    /// The archives last told of, and those before: a download may still be of one.
    bundles: Vec<Arc<LoadedBundle>>,
    session: Option<(LinkOut, Box<dyn Session>)>,
    /// The send buffer's room with nothing in it, and the bytes of the last live message.
    room: usize,
    live_bytes: usize,
}

const MAX_GETS: usize = 16;
/// Attempts that have not proved themselves, at a time.
const MAX_UNPROVED: usize = 4;
/// Room kept in the send buffer, so that a download never delays the app's own messages long.
const KEEP_FREE: usize = 64 << 10;
const REFLECT_EVERY_MS: u64 = 20_000;
/// With no public address by then, the link is for this network only.
const REFLECT_MS: u64 = 5_000;

struct Worker {
    identity: ServerIdentity,
    key: Arc<DeviceKey>,
    socket: UdpSocket,
    epoch: Instant,
    config: RtcConfig,
    app: Arc<dyn RemoteApp>,
    waker: Waker,
    mailbox: SyncSender<Job>,
    ask_status: SyncSender<()>,
    status_out: bool,
    servers: Vec<SocketAddr>,
    resolving: bool,
    query: Option<Query>,
    asked_at: u64,
    public: Option<SocketAddrV4>,
    lan: Option<SocketAddrV4>,
    link: Option<Link>,
    burst: Option<Burst>,
    /// The wait at the mailbox, ended by its token.
    wait: Option<CancelToken>,
    wait_at: u64,
    wait_delay: u64,
    viewers: Vec<Viewer>,
}

impl Worker {
    fn now(&self) -> u64 { self.epoch.elapsed().as_millis() as u64 }

    fn run(&mut self, inbox: Receiver<Event>) {
        loop {
            let left = self.next_wake().saturating_sub(self.now());
            let mut event = match inbox.recv_timeout(Duration::from_millis(left)) {
                Ok(event) => Some(event),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            };
            self.waker.shared.woken.store(false, Ordering::Release);
            if self.waker.shared.stop.load(Ordering::Acquire) {
                self.end("the host closed");
                return
            }
            // A burst of datagrams is taken before anything is answered.
            for _ in 0..64 {
                let Some(next) = event.take() else { break };
                self.take(next);
                event = inbox.try_recv().ok();
            }
            if let Some(last) = event { self.take(last) }
            self.tick();
        }
    }

    fn next_wake(&self) -> u64 {
        let now = self.now();
        let mut at = now + 1_000;
        if let Some(query) = &self.query { at = at.min(query.next_wake().unwrap_or(at)); }
        if let Some(burst) = &self.burst { at = at.min(burst.next_wake().unwrap_or(at)); }
        for viewer in &self.viewers {
            at = at.min(viewer.peer.next_timeout().unwrap_or(at));
            if let Stage::Linked(linked) = &viewer.stage { at = at.min(linked.status_at.max(now + 5)); }
        }
        at
    }

    /// Ends the link and every connection.
    fn end(&mut self, why: &'static str) {
        self.link = None;
        self.burst = None;
        self.leave_mailbox();
        for viewer in &mut self.viewers { viewer.close(why) }
        self.send();
        self.viewers.clear();
    }

    fn leave_mailbox(&mut self) {
        if let Some(cancel) = &self.wait { cancel.cancel() }
        (self.wait_at, self.wait_delay) = (0, 0);
    }

    fn say(&self, phase: LinkPhase) {
        let url = match phase { LinkPhase::Waiting { .. } => self.link.as_ref().and_then(|link| link.url.clone()), _ => None };
        let state = LinkState { phase, url };
        let mut shown = self.waker.shared.state.lock().unwrap();
        if *shown == state { return }
        *shown = state;
        drop(shown);
        (self.waker.shared.changed)();
    }

    fn take(&mut self, event: Event) {
        match event {
            Event::Wake => {}
            Event::Datagram(from, bytes) => self.datagram(from, &bytes),
            Event::Servers(servers) => {
                self.resolving = false;
                self.servers = servers;
                self.reflect();
            }
            Event::Knock(end) => {
                let cancelled = self.wait.take().is_none_or(|cancel| cancel.is_cancelled());
                if cancelled { return }
                match end {
                    WaitEnd::Backoff => {
                        self.wait_delay = (self.wait_delay * 2).clamp(2_000, 60_000);
                        self.wait_at = self.now() + self.wait_delay;
                    }
                    WaitEnd::Again => self.wait_delay = 0,
                    WaitEnd::Note(slot, note) => {
                        self.wait_delay = 0;
                        self.knocked(&slot, &note);
                    }
                }
            }
            Event::Status(json, bundles) => {
                self.status_out = false;
                let now = self.now();
                for viewer in &mut self.viewers {
                    let Stage::Linked(linked) = &mut viewer.stage else { continue };
                    linked.status_at = now + if linked.session.is_some() { 5_000 } else { 400 };
                    for bundle in bundles.iter().flatten() {
                        if !linked.bundles.iter().any(|told| told.manifest.sha256 == bundle.manifest.sha256) {
                            linked.bundles.insert(0, bundle.clone());
                            linked.bundles.truncate(4);
                        }
                    }
                    if linked.told != json { linked.status = Some(json.clone()); }
                }
            }
        }
    }

    fn reflect(&mut self) {
        self.asked_at = self.now();
        let mut random = Ok(());
        let query = Query::new(&self.servers, Style::Plain, &mut |bytes| if let Err(error) = os_random(bytes) { random = Err(error) }, self.asked_at);
        self.query = random.is_ok().then_some(query);
    }

    fn new_link(&mut self, lan: Option<Ipv4Addr>) {
        self.end("a new link was made");
        let Ok(invite) = Invite::random() else { return self.say(LinkPhase::Failed("This device has no randomness to make a link with.")) };
        self.lan = lan.zip(self.socket.local_addr().ok()).map(|(ip, own)| SocketAddrV4::new(ip, own.port()));
        self.public = None;
        self.asked_at = self.now();
        let derived = invite.derive(self.config.labels);
        self.link = Some(Link { knock: KnockKeys::new(&derived), invite, derived, seen: Seen::default(), owner: None, ends_at: self.now() + UNUSED_MS, url: None });
        self.say(LinkPhase::Finding);
        if self.config.stun.is_empty() { self.query = None; }
        else if !self.servers.is_empty() { self.reflect(); }
        else if !self.resolving { self.resolving = self.mailbox.try_send(Job::Resolve(self.config.stun)).is_ok(); }
    }

    /// Writes the code once it can hold an address.
    fn finish_link(&mut self) {
        let ends_at = self.now() + UNUSED_MS;
        let waited = self.now() - self.asked_at >= REFLECT_MS || self.config.stun.is_empty();
        let Some(link) = self.link.as_mut().filter(|link| link.url.is_none()) else { return };
        let hint = match (self.public, self.lan) {
            (Some(public), lan) => Hint { public, lan, knock: true, fingerprint: self.identity.fingerprint() },
            (None, Some(lan)) if waited => Hint { public: lan, lan: None, knock: false, fingerprint: self.identity.fingerprint() },
            (None, None) if waited => {
                self.link = None;
                return self.say(LinkPhase::Failed("This device has no network connection."))
            }
            _ => return,
        };
        link.url = Some(link.invite.link(self.config.labels, self.config.page, &hint));
        link.ends_at = ends_at;
        let until = self.epoch + Duration::from_millis(ends_at);
        self.say(LinkPhase::Waiting { until });
    }

    fn knocked(&mut self, slot: &[u8; 16], note: &[u8; NOTE_LEN]) {
        let now = self.now();
        let Some(link) = self.link.as_mut().filter(|link| link.knock.slot == *slot) else { return };
        // The secret is this link's alone and every note's nonce is remembered, so a note played
        // back opens nothing. Its time is not held against a clock that may never have been set.
        let Some(knock) = knock::open_knock(&link.knock, note).filter(knock::Knock::public_candidates) else { return };
        let mut random = [0; 12];
        if !link.seen.remember(note[..12].try_into().unwrap()) || os_random(&mut random).is_err() { return }
        self.burst = Some(Burst::new(&knock.candidates, random, now));
    }

    fn here(&self) -> bool { self.viewers.iter().any(|viewer| matches!(viewer.stage, Stage::Linked(_))) }

    fn wait_for_knock(&mut self) {
        let wanted = self.link.as_ref().is_some_and(|link| link.url.is_some()) && !self.here();
        if !wanted { if self.wait.is_some() { self.leave_mailbox(); } return }
        let (Some(public), Some(link)) = (self.public, &self.link) else { return };
        if self.wait.is_some() || self.now() < self.wait_at { return }
        let at_ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |at| at.as_millis() as u64);
        let mut nonce = [0; 12];
        let note = os_random(&mut nonce).and_then(|()| knock::seal_here(&link.knock, &Here { public, lan: self.lan, knock: true, at_ms }, nonce));
        let cancel = CancelToken::new();
        let sent = note.is_ok_and(|note| {
            let body = knock::wait_body(&[(vec![link.knock.slot], note)]);
            self.mailbox.try_send(Job::Wait { url: format!("{}knock", self.config.page), body, cancel: cancel.clone() }).is_ok()
        });
        if sent { self.wait = Some(cancel); } else { self.wait_at = self.now() + 2_000; }
    }

    fn datagram(&mut self, from: SocketAddr, bytes: &[u8]) {
        let now = self.now();
        if let Some(query) = &mut self.query {
            if query.handle(from, bytes) {
                if let Some(SocketAddr::V4(public)) = query.result().mapped() {
                    // A new address of the network's: the note at the mailbox names the old one.
                    if self.public.replace(public).is_some_and(|old| old != public) { self.leave_mailbox(); }
                }
                return
            }
        }
        let Some(user) = stun::binding_username(bytes) else {
            if let Some(viewer) = self.viewers.iter_mut().find(|viewer| viewer.peer.addresses().contains(&from)) { viewer.peer.receive(from, bytes, now); }
            return
        };
        let Some(link) = &self.link else { return };
        let Some(ufrag) = user.strip_prefix(link.derived.ice_ufrag.as_bytes()).and_then(|rest| rest.strip_prefix(b":")) else { return };
        let at = match self.viewers.iter().position(|viewer| viewer.ufrag == ufrag) {
            Some(at) => at,
            None => {
                // Only a browser with the secret costs this machine a connection's state.
                if !stun::check_integrity(bytes, link.derived.ice_pwd.as_bytes()) { return }
                if self.viewers.iter().filter(|viewer| matches!(viewer.stage, Stage::Proof(_))).count() >= MAX_UNPROVED { return }
                let mode = Mode { byte: 1, gate: link.derived.gate, device: link.owner.as_ref().map(|(device, _)| *device) };
                let Ok(proof) = HostProof::new(self.config.labels, self.key.clone(), mode, self.identity.fingerprint()) else { return };
                let Ok(peer) = DataPeer::new(&link.derived.ice_ufrag, &link.derived.ice_pwd, &self.identity, now) else { return };
                self.viewers.push(Viewer { ufrag: ufrag.to_vec(), peer, stage: Stage::Proof(proof) });
                self.viewers.len() - 1
            }
        };
        self.viewers[at].peer.receive(from, bytes, now);
    }

    fn tick(&mut self) {
        let want = self.waker.shared.want.lock().unwrap().take();
        match want {
            Some(Want::Link(lan)) => self.new_link(lan),
            Some(Want::Off) => { self.end("the link was ended"); self.say(LinkPhase::Off); }
            None => {}
        }
        for at in 0..self.viewers.len() { self.events(at) }
        self.viewers.retain(|viewer| !matches!(viewer.stage, Stage::Over) || viewer.peer.readable() || viewer.peer.next_timeout() == Some(0));
        let now = self.now();
        self.finish_link();
        self.age(now);
        self.wait_for_knock();
        if self.link.is_some() && !self.servers.is_empty() && now >= self.asked_at + REFLECT_EVERY_MS { self.reflect(); }
        let due = self.viewers.iter().any(|viewer| matches!(&viewer.stage, Stage::Linked(linked) if now >= linked.status_at));
        if due && !self.status_out { self.status_out = self.ask_status.try_send(()).is_ok(); }
        if self.here() { self.burst = None; }
        for (to, bytes) in self.query.as_mut().map(|query| query.poll(now)).unwrap_or_default().into_iter()
            .chain(self.burst.as_mut().map(|burst| burst.poll(now)).unwrap_or_default().into_iter().map(|(to, bytes)| (to.into(), bytes))) {
            let _ = self.socket.send_to(&bytes, to);
        }
        for viewer in &mut self.viewers { viewer.pump() }
        self.send();
    }

    fn send(&mut self) {
        let now = self.now();
        for viewer in &mut self.viewers {
            // An unreachable address is no different from a lost datagram.
            while let Some((to, bytes)) = viewer.peer.transmit(now) { let _ = self.socket.send_to(&bytes, to); }
        }
    }

    /// Moves the link along with its browser's coming and going, and with time.
    fn age(&mut self, now: u64) {
        let here = self.here();
        let Some(link) = &mut self.link else { return };
        if link.url.is_none() { return }
        let Some((_, browser)) = &link.owner else {
            if now >= link.ends_at { self.end("the link ran out"); self.say(LinkPhase::Expired); }
            return
        };
        let browser = browser.clone();
        if here {
            link.ends_at = now + AWAY_MS;
            self.say(LinkPhase::Connected { browser });
        } else if now >= link.ends_at {
            self.end("the link ran out");
            self.say(LinkPhase::Expired);
        } else {
            let until = self.epoch + Duration::from_millis(link.ends_at);
            self.say(LinkPhase::Away { browser, until });
        }
    }

    fn events(&mut self, at: usize) {
        while let Some(event) = self.viewers[at].peer.poll() {
            match event {
                DataEvent::Open => {}
                // The browser sends nothing on the live stream.
                DataEvent::StreamMessage { .. } => {}
                DataEvent::Closed(_) => self.viewers[at].stage = Stage::Over,
                DataEvent::Message(bytes) => {
                    let viewer = &mut self.viewers[at];
                    let kept = match &mut viewer.stage {
                        Stage::Over => true,
                        Stage::Proof(proof) => match proof.receive(&bytes) {
                            Ok(Some(reply)) => viewer.peer.send(&reply).is_ok(),
                            Ok(None) => self.proved(at),
                            Err(_) => false,
                        },
                        Stage::Linked(linked) => linked.receive(&bytes, &*self.app, &self.waker),
                    };
                    if !kept { self.viewers[at].close("refused"); }
                }
            }
        }
    }

    /// The browser at `at` has proved that it holds the secret. The first one gets the link.
    fn proved(&mut self, at: usize) -> bool {
        let now = self.now();
        let viewer = &mut self.viewers[at];
        let Stage::Proof(proof) = &mut viewer.stage else { return false };
        let (Some(proved), Some(link)) = (proof.done(), &mut self.link) else { return false };
        match &link.owner {
            Some((owner, _)) if *owner != proved.device => return false,
            Some(_) => {}
            None => link.owner = Some((proved.device, proved.label.chars().filter(|c| !c.is_control()).collect())),
        }
        viewer.stage = Stage::Linked(Box::new(Linked {
            frames: Frames::new(&proved, true, MAX_INCOMING_BYTES), out: None, status: None, told: Vec::new(), status_at: now, gets: VecDeque::new(),
            bundles: Vec::new(), session: None, room: viewer.peer.writable(), live_bytes: 0,
        }));
        // Its earlier connection, and every attempt of another.
        for (other, viewer) in self.viewers.iter_mut().enumerate() { if other != at { viewer.close("the link's browser is here") } }
        true
    }
}

impl Viewer {
    fn close(&mut self, why: &'static str) {
        self.stage = Stage::Over;
        self.peer.close(why);
    }

    fn pump(&mut self) {
        let Stage::Linked(linked) = &mut self.stage else { return };
        if !linked.pump(&mut self.peer) { self.close("the browser fell behind") }
    }
}

impl Drop for Linked {
    fn drop(&mut self) { if let Some((link, _)) = &self.session { link.close() } }
}

impl Linked {
    /// One sealed message of the browser's. `false` ends the connection.
    fn receive(&mut self, bytes: &[u8], app: &dyn RemoteApp, waker: &Waker) -> bool {
        let (ty, rid, payload) = match self.frames.open(bytes) {
            Ok(Some((ty, _, rid, payload))) => (ty, rid, payload),
            Ok(None) => return true,
            Err(_) => return false,
        };
        match ty {
            GET => {
                let Some((encoding, hash)) = payload.split_first() else { return false };
                let (encoding, Ok(hash)) = (if *encoding == 0 { BundleEncoding::Br } else { BundleEncoding::Gz }, hash.try_into()) else { return false };
                if self.gets.len() == MAX_GETS { return false }
                self.gets.push_back((rid, encoding, hash));
                true
            }
            READY if self.session.is_none() => {
                let waker = waker.clone();
                let link = LinkOut::new(Box::new(move || waker.wake()));
                self.session = app.open(link.clone()).map(|session| (link, session));
                self.session.is_some()
            }
            APP => match (&mut self.session, u8::try_from(rid)) {
                (Some((_, session)), Ok(channel)) => { session.message(channel, &payload); true }
                _ => false,
            },
            _ => false,
        }
    }

    /// Fills the send buffer. `false` when the browser no longer keeps up.
    fn pump(&mut self, peer: &mut DataPeer) -> bool {
        self.room = self.room.max(peer.writable());
        while peer.writable() > KEEP_FREE + PART {
            if self.out.is_none() { self.out = self.next_out(); }
            let Some((ty, rid, bytes, at)) = &mut self.out else { break };
            let end = bytes.len().min(*at + PART);
            let more = end < bytes.len();
            let sealed = self.frames.seal_part(*ty, if more { MORE } else { 0 }, *rid, &bytes[*at..end]);
            if peer.send(&sealed).is_err() { return false }
            *at = end;
            if !more { self.out = None; }
        }
        let Some((link, _)) = &self.session else { return true };
        // At most about two live messages are on their way: a third would only be older.
        while self.room - peer.writable() <= self.live_bytes * 2 + PART {
            let Some((channel, bytes)) = link.try_latest() else { break };
            self.live_bytes = bytes.len();
            for piece in self.frames.seal_live(channel, &bytes) {
                if peer.send_stream(GAME_UNREL_STREAM, GAME_UNREL_POLICY, &piece).is_err() { break }
            }
        }
        !link.is_closed()
    }

    /// The next message of the ordered channel: the app's before the bundle's.
    fn next_out(&mut self) -> Option<(u8, u32, Vec<u8>, usize)> {
        if let Some((channel, bytes)) = self.session.as_ref().and_then(|(link, _)| link.try_ordered()) { return Some((APP, channel.into(), bytes, 0)) }
        if let Some(status) = self.status.take() {
            self.told.clone_from(&status);
            return Some((STATUS, 0, status, 0))
        }
        let (index, encoding, hash) = self.gets.pop_front()?;
        let chunk = self.bundles.iter().find_map(|bundle| bundle.read_chunk(encoding, &hash, index)).unwrap_or_default();
        Some((CHUNK, index, chunk.to_vec(), 0))
    }
}
